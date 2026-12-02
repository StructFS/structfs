//! The observation path's Requests
//! ([spec 16](https://github.com/StructFS/structfs/blob/main/isotope/spec/16-turns-and-checkpoints.md),
//! *Observation*).
//!
//! Observation Requests do not use the working mailbox. The management
//! side posts one (`<inst>/blocks/<b>/observe/<path>`) and awaits its
//! answer; the Block takes it only in an **observation turn**, at
//! `iso/server/observe` (or `observe/pending`), and answers it by writing
//! to its `respond_to`, `iso/server/observe/responses/{token}`. Outside an
//! observation turn nothing is delivered: a read answers absent, and a
//! response to a token the Block was not given is acknowledged and dropped.
//!
//! A Request taken and not answered by the turn that took it fails
//! `deadline_exceeded` when that turn ends: nothing could answer it later
//! (the turn's memory is rolled back, or its arena restored), so it is
//! never redelivered. One a turn did not take is offered again, in another
//! observation turn, as long as each turn takes or answers something; it
//! fails `deadline_exceeded` after a turn that took nothing, so a Block
//! that never takes one costs one turn.
//!
//! A turn is offered only the Requests pending when it began — at a
//! running Block's boundary, those pending when the boundary began (its
//! batch). One posted meanwhile waits for the next turn, or boundary.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;

use structfs_core_store::{Error, Path, Value};
use tokio::sync::oneshot;

use super::BlockCell;

/// What an observation Request's requester is answered.
type Answer = Result<Option<Value>, Error>;

/// The same error again (kind and message), for each Request it fails.
fn again(error: &Error) -> Error {
    crate::protocol::ErrorParts::of(error).into_error("observe", "turn")
}

/// One Block's observation Requests.
#[derive(Default)]
pub(crate) struct Observations {
    next_token: u64,
    /// Posted, not yet taken by an observation turn, in arrival order.
    pending: VecDeque<(u64, Path)>,
    /// Each Request's requester, until it is answered or failed.
    replies: BTreeMap<u64, oneshot::Sender<Answer>>,
    /// Taken in the current observation turn and not yet answered.
    taken: BTreeSet<u64>,
    /// Answered in the current observation turn: sent when the turn ends
    /// well (a turn rolled back after a trap, or failing verification,
    /// fails them instead).
    answered: BTreeMap<u64, Value>,
    /// The Requests the current observation turn was offered.
    offered: BTreeSet<u64>,
    /// An observation turn is in progress: Requests are delivered.
    observing: bool,
    /// Why no more Requests are taken (the Block's run is over).
    closed: Option<String>,
}

impl Observations {
    fn fail(&mut self, token: u64, error: Error) {
        self.pending.retain(|(t, _)| *t != token);
        self.taken.remove(&token);
        if let Some(reply) = self.replies.remove(&token) {
            let _ = reply.send(Err(error));
        }
    }
}

/// The requester's side of one observation Request: its answer. Dropping
/// it withdraws the Request.
pub(crate) struct ObservationCall {
    cell: Arc<BlockCell>,
    token: u64,
    answer: oneshot::Receiver<Answer>,
}

impl ObservationCall {
    /// The Block's answer, or why it gave none.
    pub(crate) async fn answer(mut self) -> Answer {
        match (&mut self.answer).await {
            Ok(answer) => answer,
            Err(_) => Err(Error::conflict(
                "the block ended before it answered the observation",
            )),
        }
    }
}

impl Drop for ObservationCall {
    fn drop(&mut self) {
        let mut observations = self.cell.observations();
        observations.pending.retain(|(t, _)| *t != self.token);
        observations.replies.remove(&self.token);
    }
}

/// An observation Request as the Block reads it: a Server Protocol read
/// (spec 07) whose `respond_to` is an observation token.
fn request_value(token: u64, path: &Path) -> Value {
    Value::Map(BTreeMap::from([
        ("op".to_string(), Value::from("read")),
        ("path".to_string(), Value::String(path.to_string())),
        ("data".to_string(), Value::Null),
        (
            "respond_to".to_string(),
            Value::String(format!("iso/server/observe/responses/{token}")),
        ),
    ]))
}

impl BlockCell {
    pub(crate) fn observations(&self) -> std::sync::MutexGuard<'_, Observations> {
        self.observations.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Post an observation Request for `path`: answered by an observation
    /// turn at the Block's next boundary. `conflict` once the Block's run
    /// is over.
    pub(crate) fn post_observation(self: &Arc<Self>, path: Path) -> Result<ObservationCall, Error> {
        let (reply, answer) = oneshot::channel();
        let token = {
            let mut observations = self.observations();
            if let Some(why) = &observations.closed {
                return Err(Error::conflict(format!(
                    "cannot observe block '{}': {why}",
                    self.name
                )));
            }
            let token = observations.next_token;
            observations.next_token += 1;
            observations.pending.push_back((token, path));
            observations.replies.insert(token, reply);
            token
        };
        self.gate.notify();
        // Under `Simulation` a parked Block is granted its observation turn
        // without a draw, at the scheduler's next scheduling point.
        if let Some((_, turnstile)) = &self.sim {
            turnstile.poke();
        }
        Ok(ObservationCall {
            cell: self.clone(),
            token,
            answer,
        })
    }

    /// Whether observation Requests wait for an observation turn.
    pub(crate) fn observations_pending(&self) -> bool {
        !self.observations().pending.is_empty()
    }

    /// An observation turn begins: it is offered the Requests pending now
    /// (of `batch`, when given: a running Block's boundary serves only what
    /// was pending when the boundary began). Requests posted meanwhile wait
    /// for the next turn.
    pub(crate) fn begin_observing(&self, batch: Option<&BTreeSet<u64>>) {
        let mut observations = self.observations();
        observations.observing = true;
        observations.offered = observations
            .pending
            .iter()
            .map(|(t, _)| *t)
            .filter(|t| batch.is_none_or(|batch| batch.contains(t)))
            .collect();
    }

    /// The tokens pending now: a boundary's batch.
    pub(crate) fn pending_tokens(&self) -> BTreeSet<u64> {
        self.observations()
            .pending
            .iter()
            .map(|(t, _)| *t)
            .collect()
    }

    /// Whether any Request of `batch` is still pending.
    pub(crate) fn pending_among(&self, batch: &BTreeSet<u64>) -> bool {
        self.observations()
            .pending
            .iter()
            .any(|(t, _)| batch.contains(t))
    }

    /// Whether an observation turn is in progress.
    pub(crate) fn observing(&self) -> bool {
        self.observations().observing
    }

    /// `iso/server/observe`: the next observation Request, taken; none
    /// outside an observation turn.
    pub(crate) fn take_observation(&self) -> Option<Value> {
        let mut observations = self.observations();
        if !observations.observing {
            return None;
        }
        let at = observations
            .pending
            .iter()
            .position(|(t, _)| observations.offered.contains(t))?;
        let (token, path) = observations.pending.remove(at)?;
        observations.taken.insert(token);
        Some(request_value(token, &path))
    }

    /// `iso/server/observe/pending`: every pending observation Request the
    /// turn was offered, taken; none outside an observation turn.
    pub(crate) fn take_observations(&self) -> Vec<Value> {
        let mut observations = self.observations();
        if !observations.observing {
            return Vec::new();
        }
        let mut taken = Vec::new();
        let mut left = VecDeque::new();
        for (token, path) in std::mem::take(&mut observations.pending) {
            match observations.offered.contains(&token) {
                true => taken.push((token, path)),
                false => left.push_back((token, path)),
            }
        }
        observations.pending = left;
        taken
            .into_iter()
            .map(|(token, path)| {
                observations.taken.insert(token);
                request_value(token, &path)
            })
            .collect()
    }

    /// A response to observation token `token`: its requester is answered
    /// (a Server Protocol read response, spec 07) when the turn ends. A
    /// token the Block was not given in this turn is acknowledged and
    /// dropped.
    pub(crate) fn respond_observation(&self, token: u64, response: Value) {
        let mut observations = self.observations();
        if !observations.observing || !observations.taken.remove(&token) {
            return;
        }
        observations.answered.insert(token, response);
    }

    /// The observation turn ended. `failed`: it trapped, or failed its
    /// checks, and every Request it was offered or took fails with that
    /// error, answered or not. Otherwise each answered one is answered,
    /// and each one it did not take, or took and did not answer, fails
    /// `deadline_exceeded`: it is never redelivered.
    pub(crate) fn end_observing(&self, failed: Option<&Error>) {
        let mut observations = self.observations();
        observations.observing = false;
        let offered = std::mem::take(&mut observations.offered);
        let mut taken = std::mem::take(&mut observations.taken);
        // A turn that took (or answered) something made progress: what it
        // did not take is offered again, in another observation turn at
        // the same boundary. One that took nothing never will.
        let progress = !taken.is_empty() || !observations.answered.is_empty();
        for (token, response) in std::mem::take(&mut observations.answered) {
            match failed {
                Some(_) => {
                    taken.insert(token);
                }
                None => {
                    if let Some(reply) = observations.replies.remove(&token) {
                        let _ = reply.send(crate::protocol::decode_read_response(response));
                    }
                }
            }
        }
        for token in taken {
            let error = failed.map(again).unwrap_or_else(|| {
                Error::deadline_exceeded("the block took the observation and did not answer it")
            });
            observations.fail(token, error);
        }
        if progress && failed.is_none() {
            return;
        }
        for token in offered {
            if observations.replies.contains_key(&token) {
                let error = failed.map(again).unwrap_or_else(|| {
                    Error::deadline_exceeded(
                        "the block did not take the observation in its observation turn",
                    )
                });
                observations.fail(token, error);
            }
        }
    }

    /// Fail every pending observation Request with `error` (the Block cannot
    /// serve them now).
    pub(crate) fn fail_observations(&self, error: &Error) {
        let mut observations = self.observations();
        let pending: Vec<u64> = observations.pending.iter().map(|(t, _)| *t).collect();
        for token in pending {
            observations.fail(token, again(error));
        }
    }

    /// The Block's run is over: what is pending fails `conflict`, and no
    /// more Requests are taken.
    pub(crate) fn close_observations(&self, why: &str) {
        let error = Error::conflict(format!("cannot observe block '{}': {why}", self.name));
        self.fail_observations(&error);
        let mut observations = self.observations();
        observations.closed = Some(why.to_string());
        for (_, reply) in std::mem::take(&mut observations.replies) {
            let _ = reply.send(Err(again(&error)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::block::FailurePolicy;
    use structfs_core_store::path;

    fn ok(value: i64) -> Value {
        Value::Map(BTreeMap::from([
            ("present".to_string(), Value::Bool(true)),
            ("result".to_string(), Value::from("ok")),
            ("value".to_string(), Value::Integer(value)),
        ]))
    }

    #[tokio::test]
    async fn requests_are_delivered_only_in_observation_turns() {
        let cell = Arc::new(BlockCell::new("c", FailurePolicy::FailFast));
        let call = cell.post_observation(path!("count")).unwrap();
        assert!(cell.observations_pending());
        // Outside an observation turn: nothing delivered, responses dropped.
        assert_eq!(cell.take_observation(), None);
        cell.respond_observation(0, ok(1));
        cell.begin_observing(None);
        let request = cell.take_observation().unwrap();
        assert_eq!(
            request.get(&path!("respond_to")),
            Some(&Value::from("iso/server/observe/responses/0"))
        );
        cell.respond_observation(0, ok(7));
        cell.end_observing(None);
        assert_eq!(call.answer().await.unwrap(), Some(Value::Integer(7)));
    }

    #[tokio::test]
    async fn untaken_and_unanswered_requests_fail_when_the_turn_ends() {
        let cell = Arc::new(BlockCell::new("c", FailurePolicy::FailFast));
        let untaken = cell.post_observation(path!("a")).unwrap();
        cell.begin_observing(None);
        let late = cell.post_observation(path!("b")).unwrap();
        // The turn takes `a` and answers nothing; `b`, posted during the
        // turn, was not offered: it waits for the next turn.
        assert_eq!(cell.take_observations().len(), 1);
        assert_eq!(cell.take_observation(), None);
        cell.end_observing(None);
        assert!(matches!(
            untaken.answer().await,
            Err(Error::DeadlineExceeded { .. })
        ));
        assert!(cell.observations_pending());
        cell.begin_observing(None);
        cell.end_observing(None);
        assert!(matches!(
            late.answer().await,
            Err(Error::DeadlineExceeded { .. })
        ));
        assert!(!cell.observations_pending());
    }

    /// Review R2-N5: a boundary's batch is the Requests pending as it
    /// begins; one posted while it is served is offered to none of its
    /// turns, and waits for the next boundary.
    #[tokio::test]
    async fn a_batch_offers_only_what_was_pending_when_it_began() {
        let cell = Arc::new(BlockCell::new("c", FailurePolicy::FailFast));
        let first = cell.post_observation(path!("a")).unwrap();
        let batch = cell.pending_tokens();
        // Re-offered, a turn each, as long as turns make progress.
        let second = cell.post_observation(path!("b")).unwrap();
        cell.begin_observing(Some(&batch));
        let request = cell.take_observation().unwrap();
        assert_eq!(request.get(&path!("path")), Some(&Value::from("a")));
        assert_eq!(cell.take_observation(), None, "b is not of the batch");
        cell.respond_observation(0, ok(1));
        cell.end_observing(None);
        assert!(!cell.pending_among(&batch));
        assert!(cell.observations_pending());
        assert_eq!(first.answer().await.unwrap(), Some(Value::Integer(1)));
        // A turn of the batch that took nothing fails none of the rest.
        cell.begin_observing(Some(&batch));
        assert!(cell.take_observations().is_empty());
        cell.end_observing(None);
        assert!(cell.observations_pending());
        let next = cell.pending_tokens();
        cell.begin_observing(Some(&next));
        assert_eq!(cell.take_observations().len(), 1);
        cell.respond_observation(1, ok(2));
        cell.end_observing(None);
        assert_eq!(second.answer().await.unwrap(), Some(Value::Integer(2)));
    }

    /// Review S4: a Block that takes one Request per observation turn
    /// (`iso/server/observe`) serves every pending one, a turn each; a
    /// Request is failed for being untaken only after a turn took nothing.
    #[tokio::test]
    async fn untaken_requests_are_offered_again_while_turns_make_progress() {
        let cell = Arc::new(BlockCell::new("c", FailurePolicy::FailFast));
        let first = cell.post_observation(path!("a")).unwrap();
        let second = cell.post_observation(path!("b")).unwrap();
        for answer in [1, 2] {
            cell.begin_observing(None);
            let request = cell.take_observation().unwrap();
            let token = match request.get(&path!("respond_to")) {
                Some(Value::String(to)) => to.rsplit('/').next().unwrap().parse().unwrap(),
                other => panic!("{other:?}"),
            };
            cell.respond_observation(token, ok(answer));
            cell.end_observing(None);
        }
        assert_eq!(first.answer().await.unwrap(), Some(Value::Integer(1)));
        assert_eq!(second.answer().await.unwrap(), Some(Value::Integer(2)));
        // A turn that takes nothing ends the offers.
        let third = cell.post_observation(path!("c")).unwrap();
        cell.begin_observing(None);
        cell.end_observing(None);
        assert!(matches!(
            third.answer().await,
            Err(Error::DeadlineExceeded { .. })
        ));
    }

    #[tokio::test]
    async fn a_closed_block_refuses_observations() {
        let cell = Arc::new(BlockCell::new("c", FailurePolicy::FailFast));
        let pending = cell.post_observation(path!("a")).unwrap();
        cell.close_observations("it has finished");
        assert!(matches!(
            pending.answer().await,
            Err(Error::Conflict { .. })
        ));
        assert!(matches!(
            cell.post_observation(path!("a")),
            Err(Error::Conflict { .. })
        ));
    }
}
