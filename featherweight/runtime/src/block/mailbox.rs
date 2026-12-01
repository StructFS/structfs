//! The block's unified mailbox: server-protocol requests, signals,
//! timers, and fired watches queued for the block, and the response correlation that resolves
//! each caller's parked operation.

use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use structfs_core_store::{path, Error, Path, Value};
use structfs_service::handles::CancelToken;
use tokio::sync::oneshot;

use super::{BlockCell, BlockState};

/// A server-protocol request queued for a block
/// ([spec 07](https://github.com/StructFS/structfs/blob/main/isotope/spec/07-server-protocol.md)).
#[derive(Debug, Clone)]
pub(crate) struct ServerRequest {
    /// `"read"` or `"write"`.
    pub(crate) op: &'static str,
    /// Path relative to the block's store root.
    pub(crate) path: Path,
    /// Data for writes; `Value::Null` for reads.
    pub(crate) data: Value,
    /// Correlation token; the block responds by writing to
    /// `iso/server/responses/{token}`.
    pub(crate) token: u64,
}

impl ServerRequest {
    /// Encode as the spec's request envelope.
    pub(crate) fn to_value(&self) -> Value {
        Value::Map(BTreeMap::from([
            ("op".to_string(), Value::from(self.op)),
            ("path".to_string(), Value::String(self.path.to_string())),
            ("data".to_string(), self.data.clone()),
            (
                "respond_to".to_string(),
                Value::String(format!("iso/server/responses/{}", self.token)),
            ),
        ]))
    }
}

/// One event on the block's unified mailbox
/// ([spec 09](https://github.com/StructFS/structfs/blob/main/isotope/spec/09-posix-closure.md)):
/// served requests interleaved
/// with runtime notifications.
#[derive(Debug, Clone)]
pub(crate) enum BlockEvent {
    /// A server-protocol request (carries `respond_to`).
    Request(ServerRequest),
    /// A runtime- or host-originated signal. Fire-and-forget.
    Signal { name: String, data: Value },
    /// A delivery for a timer the block registered.
    Timer { tag: Value },
    /// A watch the block armed at `iso/watches` fired: the watched read
    /// returned (`error: None`) or failed (`error`: the spec 07 error map,
    /// `{type, message, retryable, ...}`). One-shot either way.
    Ready {
        tag: Value,
        path: Path,
        error: Option<Value>,
    },
}

impl BlockEvent {
    /// Encode as the mailbox envelope; `op` distinguishes event kinds.
    pub(crate) fn to_value(&self) -> Value {
        match self {
            BlockEvent::Request(request) => request.to_value(),
            BlockEvent::Signal { name, data } => Value::Map(BTreeMap::from([
                ("op".to_string(), Value::from("signal")),
                ("signal".to_string(), Value::String(name.clone())),
                ("data".to_string(), data.clone()),
            ])),
            BlockEvent::Timer { tag } => Value::Map(BTreeMap::from([
                ("op".to_string(), Value::from("timer")),
                ("tag".to_string(), tag.clone()),
            ])),
            BlockEvent::Ready { tag, path, error } => {
                let mut map = BTreeMap::from([
                    ("op".to_string(), Value::from("ready")),
                    ("tag".to_string(), tag.clone()),
                    ("path".to_string(), Value::String(path.to_string())),
                ]);
                if let Some(error) = error {
                    map.insert("error".to_string(), error.clone());
                }
                Value::Map(map)
            }
        }
    }
}

/// Owns queue/correlation cleanup when a caller finishes, times out, or drops.
pub(crate) struct PendingCall {
    cell: Arc<BlockCell>,
    token: u64,
    receiver: oneshot::Receiver<ResponseDelivery>,
    _charge: crate::admission::CallCharge,
}
impl std::future::Future for PendingCall {
    type Output = Result<Value, oneshot::error::RecvError>;
    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        std::pin::Pin::new(&mut self.receiver)
            .poll(cx)
            .map(|result| result.map(|delivery| delivery.value))
    }
}
impl Drop for PendingCall {
    fn drop(&mut self) {
        let mut cell = self.cell.lock();
        cell.responses.remove(&self.token);
        if let Some(cancel) = cell.request_cancels.remove(&self.token) {
            cancel.cancel();
        }
        cell.callers.remove(&self.token);
        cell.inside.remove(&self.token);
        cell.served.remove(&self.token);
        cell.queue.retain(
            |event| !matches!(&event.event, BlockEvent::Request(request) if request.token == self.token),
        );
    }
}

pub(super) struct ResponseDelivery {
    value: Value,
    _charge: Option<crate::admission::CallCharge>,
}
pub(super) struct QueuedEvent {
    pub(super) event: BlockEvent,
    _charge: Option<crate::admission::CallCharge>,
    /// The timer or watch that posted it, so a cancel that comes after it
    /// fired can still withdraw it.
    origin: Option<EventOrigin>,
}

/// Which armed timer or watch (`iso/timers/{id}`, `iso/watches/{id}`)
/// posted a queued event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EventOrigin {
    Timer(u64),
    Watch(u64),
}

impl BlockCell {
    // === Server protocol: caller side ===

    /// Queue a request for this block and return the response receiver.
    ///
    /// The caller awaits the receiver; a dropped receiver (block reached a
    /// terminal state) means the store is unavailable.
    #[cfg(test)]
    pub(crate) fn enqueue(
        &self,
        op: &'static str,
        path: Path,
        data: Value,
    ) -> impl std::future::Future<Output = std::result::Result<Value, oneshot::error::RecvError>>
    {
        let receiver = self.enqueue_inner(op, path, data).1;
        async move { receiver.await.map(|delivery| delivery.value) }
    }

    fn enqueue_inner(
        &self,
        op: &'static str,
        path: Path,
        data: Value,
    ) -> (u64, oneshot::Receiver<ResponseDelivery>) {
        let token = self.next_token.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        {
            let mut cell = self.lock();
            if cell.state.is_terminal() || cell.shutdown.requested {
                return (token, rx);
            }
            cell.responses.insert(token, tx);
            cell.request_cancels.insert(token, CancelToken::new());
            // A turn of this block's own instance is calling it: while the
            // instance is held, the request is owed a serve turn (spec 16).
            let inside = match (crate::hold::caller(), self.holds()) {
                (Some((caller, _)), Some((mine, _))) => Arc::ptr_eq(&caller, mine),
                _ => false,
            };
            if inside {
                cell.inside.insert(token);
            }
            if self.sim.is_some() {
                // Remember who parks on this token, so the response can
                // make them runnable during the responder's turn.
                if let Some(caller) = crate::turnstile::current_block() {
                    cell.callers.insert(token, caller);
                }
            }
            cell.queue.push_back(QueuedEvent {
                event: BlockEvent::Request(ServerRequest {
                    op,
                    path,
                    data,
                    token,
                }),
                _charge: None,
                origin: None,
            });
        }
        self.gate.notify();
        // A mailbox event landed: under simulation the owner, if idle,
        // is now runnable (delivered during the caller's turn, so the
        // runnable set stays a function of the run).
        if let Some((key, turnstile)) = &self.sim {
            turnstile.wake_mailbox(key);
        }
        (token, rx)
    }

    pub(crate) fn enqueue_owned(
        self: &Arc<Self>,
        op: &'static str,
        path: Path,
        data: Value,
        charge: crate::admission::CallCharge,
    ) -> PendingCall {
        let (token, receiver) = self.enqueue_inner(op, path, data);
        PendingCall {
            cell: self.clone(),
            token,
            receiver,
            _charge: charge,
        }
    }

    /// Outstanding response identities and queued events, for overload diagnostics.
    pub(crate) fn pending_counts(&self) -> (usize, usize) {
        let cell = self.lock();
        (cell.responses.len(), cell.queue.len())
    }

    /// Deliver a signal, failing explicitly if the event budget is full.
    /// The charge is the logical weight of the envelope the block reads.
    pub(crate) fn deliver_signal(&self, name: impl Into<String>, data: Value) -> Result<(), Error> {
        let event = BlockEvent::Signal {
            name: name.into(),
            data,
        };
        let charge = self.reserve_event(&event.to_value())?;
        self.deliver_event(event, charge)
    }

    pub(crate) fn reserve_event(
        &self,
        data: &Value,
    ) -> Result<crate::admission::CallCharge, Error> {
        self.events.acquire(&self.admission_id, &path!(""), data)
    }

    /// Reserve the one event a timer tagged `tag` will deliver, charged
    /// (like signals and watches) by the envelope the block reads.
    pub(crate) fn reserve_timer(&self, tag: &Value) -> Result<crate::admission::CallCharge, Error> {
        self.reserve_event(&BlockEvent::Timer { tag: tag.clone() }.to_value())
    }

    /// Reserve at registration, not expiry: an admitted timer cannot be lost
    /// because signals fill the mailbox while the timer is sleeping.
    pub(crate) fn deliver_event(
        &self,
        event: BlockEvent,
        charge: crate::admission::CallCharge,
    ) -> Result<(), Error> {
        self.deliver_event_from(event, charge, None)
    }

    /// [`Self::deliver_event`] for the timer or watch `origin`, which
    /// [`Self::withdraw`] can take back while it is still queued.
    pub(crate) fn deliver_event_from(
        &self,
        event: BlockEvent,
        charge: crate::admission::CallCharge,
        origin: Option<EventOrigin>,
    ) -> Result<(), Error> {
        let mut cell = self.lock();
        if cell.state.is_terminal() || cell.shutdown.requested {
            return Err(Error::cancelled("event target stopped"));
        }
        cell.queue.push_back(QueuedEvent {
            event,
            _charge: Some(charge),
            origin,
        });
        drop(cell);
        self.gate.notify();
        if let Some((key, turnstile)) = &self.sim {
            turnstile.wake_mailbox(key);
        }
        Ok(())
    }

    /// Take back the event `origin` posted, if the block has not read it
    /// yet (its reservation is refunded): a cancel that comes after its
    /// timer or watch fired still wins.
    pub(crate) fn withdraw(&self, origin: EventOrigin) -> bool {
        let mut cell = self.lock();
        match cell
            .queue
            .iter()
            .position(|queued| queued.origin == Some(origin))
        {
            Some(at) => {
                cell.queue.remove(at);
                true
            }
            None => false,
        }
    }

    #[cfg(test)]
    pub(crate) fn deliver_timer(&self, tag: Value) -> Result<(), Error> {
        let charge = self.reserve_timer(&tag)?;
        self.deliver_event(BlockEvent::Timer { tag }, charge)
    }

    // === Server protocol: block side ===

    /// Take the next mailbox event, parking until one arrives or shutdown
    /// is requested (which yields `None`, the spec's null-unblock).
    pub(crate) async fn next_event(&self) -> Result<Option<BlockEvent>, Error> {
        // First read of the mailbox marks the block Running (the spec's
        // Starting -> Running transition: "begins reading").
        {
            let mut cell = self.lock();
            if cell.state == BlockState::Starting {
                cell.state = BlockState::Running;
            }
        }
        // Under simulation the park goes through the turnstile: the
        // empty-check runs while holding the turn (no producer can be
        // mid-enqueue), and the wake that refills the queue marks this
        // block runnable during the producer's turn.
        if let Some((key, turnstile)) = &self.sim {
            loop {
                if self.cancel.is_cancelled() {
                    return Err(structfs_core_store::Error::cancelled(
                        "block shutdown (immediate)",
                    ));
                }
                {
                    let mut cell = self.lock();
                    if let Some(event) = cell.queue.pop_front() {
                        return Ok(Some(event.event));
                    }
                    if cell.shutdown.requested {
                        return Ok(None);
                    }
                }
                // Idle on the mailbox: quiescence, not a dependency.
                turnstile.park(key, crate::turnstile::ParkKind::Mailbox);
                turnstile.wait_turn(key).await;
            }
        }
        self.gate
            .wait_until_cancellable(&self.cancel, || {
                let mut cell = self.lock();
                if let Some(event) = cell.queue.pop_front() {
                    return Some(Some(event.event));
                }
                if cell.shutdown.requested {
                    return Some(None);
                }
                None
            })
            .await
            .map_err(|c| c.into_error("block shutdown (immediate)"))
    }

    /// Whether an event waits in the mailbox (nothing is taken).
    pub(crate) fn has_events(&self) -> bool {
        !self.lock().queue.is_empty()
    }

    /// Park until an event waits in the mailbox or a shutdown is
    /// requested: a turn-driven Block's implicit wakes (spec 16). Nothing
    /// is taken.
    pub(crate) async fn wait_mailbox_or_shutdown(&self) {
        self.gate
            .wait_until(|| {
                let cell = self.lock();
                (!cell.queue.is_empty() || cell.shutdown.requested).then_some(())
            })
            .await
    }

    /// Drain all pending mailbox events without blocking.
    /// The timer and watch events delivered and not yet read, with the
    /// timer or watch that posted each (a checkpoint re-arms them, spec 16,
    /// *What a checkpoint holds*).
    pub(crate) fn unread_arms(&self) -> Vec<(EventOrigin, BlockEvent)> {
        self.lock()
            .queue
            .iter()
            .filter_map(|queued| queued.origin.map(|origin| (origin, queued.event.clone())))
            .collect()
    }

    pub(crate) fn pending_events(&self) -> Vec<BlockEvent> {
        let mut cell = self.lock();
        cell.queue.drain(..).map(|queued| queued.event).collect()
    }

    /// Cooperative cancellation for one served request. Missing/finished
    /// identities return an already-cancelled token, never a new live scope.
    pub(crate) fn request_cancellation(&self, token: u64) -> CancelToken {
        self.lock()
            .request_cancels
            .get(&token)
            .cloned()
            .unwrap_or_else(|| {
                let cancel = CancelToken::new();
                cancel.cancel();
                cancel
            })
    }

    /// Fulfill a response for a correlation token. Unknown tokens are
    /// ignored (the caller may have timed out and gone away).
    pub(crate) fn respond(&self, token: u64, response: Value) {
        let (sender, caller) = {
            let mut cell = self.lock();
            if let Some(cancel) = cell.request_cancels.remove(&token) {
                cancel.cancel();
            }
            cell.inside.remove(&token);
            cell.served.remove(&token);
            (cell.responses.remove(&token), cell.callers.remove(&token))
        };
        if let Some(sender) = sender {
            let delivery = match self
                .replies
                .acquire(&self.admission_id, &path!(""), &response)
            {
                Ok(charge) => ResponseDelivery {
                    value: response,
                    _charge: Some(charge),
                },
                Err(error) => ResponseDelivery {
                    value: crate::protocol::error_to_response(&error),
                    _charge: None,
                },
            };
            let _ = sender.send(delivery);
        }
        // The parked caller's answer exists: runnable, during this
        // (the responder's) turn.
        if let (Some((_, turnstile)), Some(caller)) = (&self.sim, caller) {
            turnstile.wake_response(&caller);
        }
    }

    /// Whether [`Self::owed_serve`] would name a Request (nothing is marked).
    pub(crate) fn owes_serve(&self) -> bool {
        let cell = self.lock();
        cell.inside
            .iter()
            .any(|token| !cell.served.contains(token) && cell.responses.contains_key(token))
    }

    /// The unanswered Requests a turn of this block's own instance made of
    /// it that have not had their serve turn yet (spec 16, *Holds*): each
    /// is marked served, so it gets exactly one.
    pub(crate) fn owed_serve(&self) -> Vec<u64> {
        let mut cell = self.lock();
        let owed: Vec<u64> = cell
            .inside
            .iter()
            .filter(|token| !cell.served.contains(token) && cell.responses.contains_key(token))
            .copied()
            .collect();
        cell.served.extend(owed.iter().copied());
        owed
    }

    /// A serve turn returned: each of `tokens` still unanswered fails its
    /// caller at once with `conflict` — nothing else can answer it while
    /// the instance is held — and leaves the mailbox if it was never read.
    pub(crate) fn fail_unserved(&self, tokens: &[u64]) {
        let unanswered: Vec<u64> = {
            let mut cell = self.lock();
            let unanswered: Vec<u64> = tokens
                .iter()
                .filter(|token| cell.responses.contains_key(token))
                .copied()
                .collect();
            cell.queue.retain(|event| {
                !matches!(&event.event, BlockEvent::Request(request)
                    if unanswered.contains(&request.token))
            });
            unanswered
        };
        let error =
            Error::conflict("callee is held or stopped and did not answer in its serve turn");
        for token in unanswered {
            self.respond(token, crate::protocol::error_to_response(&error));
        }
    }

    /// Drop every in-flight response sender, failing callers awaiting
    /// this block, and wake them so their calls return an error. Used
    /// when the schedule wedges: a caller stuck in a call `.await` is
    /// freed by its response never coming, and this makes "never" now.
    pub(crate) fn fail_in_flight(&self) {
        let callers = {
            let mut cell = self.lock();
            cell.responses.clear();
            for (_, cancel) in std::mem::take(&mut cell.request_cancels) {
                cancel.cancel();
            }
            std::mem::take(&mut cell.callers)
        };
        if let Some((_, turnstile)) = &self.sim {
            for caller in callers.into_values() {
                turnstile.wake_response(&caller);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::block::{event_limits, FailurePolicy, ShutdownMode};

    #[tokio::test]
    async fn replies_are_charged_until_consumed_and_oversize_is_typed() {
        let cell = BlockCell::new("replies", FailurePolicy::FailFast);
        let reply = cell.enqueue("read", path!("x"), Value::Null);
        let event = cell.next_event().await.unwrap().unwrap();
        let BlockEvent::Request(request) = event else {
            panic!("not a request")
        };
        cell.respond(
            request.token,
            crate::protocol::ok_value(Value::from("answer")),
        );
        assert_eq!(cell.replies.usage().calls, 1);
        reply.await.unwrap();
        assert_eq!(cell.replies.usage().calls, 0);
        cell.replies
            .set_limits(crate::CallLimits::default().with_bytes(1));
        let reply = cell.enqueue("read", path!("x"), Value::Null);
        let BlockEvent::Request(request) = cell.next_event().await.unwrap().unwrap() else {
            panic!("not a request")
        };
        cell.respond(request.token, Value::Bytes(vec![0; 100]));
        let response = reply.await.unwrap();
        assert!(matches!(
            crate::protocol::decode_read_response(response),
            Err(Error::Overloaded { .. })
        ));
        assert_eq!(cell.replies.usage().calls, 0);
    }

    #[tokio::test]
    async fn enqueue_and_serve_round_trip() {
        let cell = Arc::new(BlockCell::new("test", FailurePolicy::FailFast));
        cell.set_state(BlockState::Starting);

        let rx = cell.enqueue("read", path!("users/1"), Value::Null);

        let event = cell.next_event().await.unwrap().unwrap();
        let request = match event {
            BlockEvent::Request(request) => request,
            other => panic!("expected request, got {other:?}"),
        };
        assert_eq!(request.op, "read");
        assert_eq!(request.path, path!("users/1"));
        assert_eq!(cell.state(), BlockState::Running);

        cell.respond(request.token, Value::from("response"));
        assert_eq!(rx.await.unwrap(), Value::from("response"));
    }

    #[tokio::test]
    async fn next_event_parks_until_enqueue() {
        let cell = Arc::new(BlockCell::new("test", FailurePolicy::FailFast));
        let server = {
            let cell = cell.clone();
            tokio::spawn(async move { cell.next_event().await })
        };
        tokio::task::yield_now().await;
        let _rx = cell.enqueue("write", path!("k"), Value::from(1i64));
        assert!(server.await.unwrap().unwrap().is_some());
    }

    #[tokio::test]
    async fn mailbox_interleaves_signals_and_timers() {
        let cell = Arc::new(BlockCell::new("test", FailurePolicy::FailFast));
        cell.set_state(BlockState::Running);
        let _rx = cell.enqueue("read", path!("a"), Value::Null);
        cell.deliver_signal("usr1", Value::from(1i64)).unwrap();
        cell.deliver_timer(Value::from("flush")).unwrap();

        assert!(matches!(
            cell.next_event().await.unwrap().unwrap(),
            BlockEvent::Request(_)
        ));
        assert!(matches!(
            cell.next_event().await.unwrap().unwrap(),
            BlockEvent::Signal { ref name, .. } if name == "usr1"
        ));
        assert!(matches!(
            cell.next_event().await.unwrap().unwrap(),
            BlockEvent::Timer { ref tag } if *tag == Value::from("flush")
        ));
    }

    #[test]
    fn signals_charge_their_envelope_and_refund_on_consumption() {
        let cell = BlockCell::new("test", FailurePolicy::FailFast);
        cell.deliver_signal("usr1", Value::from("payload")).unwrap();
        let charged = cell.events.usage().bytes;
        assert!(charged > "usr1payload".len(), "{charged}");
        assert_eq!(cell.pending_events().len(), 1);
        assert_eq!(cell.events.usage().bytes, 0);
        cell.events.set_limits(event_limits().with_bytes(1));
        assert!(cell.deliver_signal("big", Value::Null).is_err());
    }

    #[tokio::test]
    async fn signal_wakes_parked_mailbox_read() {
        let cell = Arc::new(BlockCell::new("test", FailurePolicy::FailFast));
        let server = {
            let cell = cell.clone();
            tokio::spawn(async move { cell.next_event().await })
        };
        tokio::task::yield_now().await;
        cell.deliver_signal("wake", Value::Null).unwrap();
        assert!(matches!(
            server.await.unwrap().unwrap(),
            Some(BlockEvent::Signal { .. })
        ));
    }

    #[tokio::test]
    async fn terminal_state_fails_inflight_callers() {
        let cell = Arc::new(BlockCell::new("test", FailurePolicy::FailFast));
        let rx = cell.enqueue("read", path!("x"), Value::Null);
        cell.set_state(BlockState::Failed);
        assert!(rx.await.is_err());
    }

    #[test]
    fn pending_drains_queue() {
        let cell = BlockCell::new("test", FailurePolicy::FailFast);
        let _r1 = cell.enqueue("read", path!("a"), Value::Null);
        let _r2 = cell.enqueue("read", path!("b"), Value::Null);
        assert_eq!(cell.pending_events().len(), 2);
        assert_eq!(cell.pending_events().len(), 0);
    }

    #[test]
    fn request_envelope_shape() {
        let request = ServerRequest {
            op: "write",
            path: path!("users/1"),
            data: Value::from(5i64),
            token: 9,
        };
        match request.to_value() {
            Value::Map(map) => {
                assert_eq!(map.get("op"), Some(&Value::from("write")));
                assert_eq!(map.get("path"), Some(&Value::from("users/1")));
                assert_eq!(map.get("data"), Some(&Value::Integer(5)));
                assert_eq!(
                    map.get("respond_to"),
                    Some(&Value::from("iso/server/responses/9"))
                );
            }
            _ => panic!("expected map"),
        }
    }

    #[test]
    fn stopped_cells_refuse_events_and_requests() {
        let cell = BlockCell::new("test", FailurePolicy::FailFast);
        cell.request_shutdown(ShutdownMode::Graceful);
        assert!(cell.deliver_signal("late", Value::Null).is_err());
        let _rx = cell.enqueue("read", path!("a"), Value::Null);
        assert_eq!(cell.pending_counts(), (0, 0));
    }

    #[test]
    fn request_cancellation_is_live_until_answered() {
        let cell = BlockCell::new("test", FailurePolicy::FailFast);
        let _rx = cell.enqueue("read", path!("a"), Value::Null);
        let live = cell.request_cancellation(0);
        assert!(!live.is_cancelled());
        cell.respond(0, Value::Null);
        assert!(live.is_cancelled());
        assert!(cell.request_cancellation(0).is_cancelled());
        assert!(cell.request_cancellation(99).is_cancelled());
    }

    #[tokio::test]
    async fn fail_in_flight_fails_callers_and_cancels_their_requests() {
        let cell = BlockCell::new("test", FailurePolicy::FailFast);
        let rx = cell.enqueue("read", path!("a"), Value::Null);
        let cancel = cell.request_cancellation(0);
        cell.fail_in_flight();
        assert!(cancel.is_cancelled());
        assert!(rx.await.is_err());
    }

    #[test]
    fn dropping_a_pending_call_clears_its_correlation() {
        let cell = Arc::new(BlockCell::new("test", FailurePolicy::FailFast));
        let budget = crate::CallBudget::shared(crate::CallLimits::default());
        let charge = budget
            .acquire(&cell.admission_id, &path!("a"), &Value::Null)
            .unwrap();
        let call = cell.enqueue_owned("read", path!("a"), Value::Null, charge);
        let cancel = cell.request_cancellation(0);
        assert_eq!(cell.pending_counts(), (1, 1));
        drop(call);
        assert_eq!(cell.pending_counts(), (0, 0));
        assert!(cancel.is_cancelled());
        assert_eq!(budget.usage().calls, 0);
    }

    #[test]
    fn event_envelopes_carry_their_kind() {
        let signal = BlockEvent::Signal {
            name: "usr1".into(),
            data: Value::from(1i64),
        };
        let Value::Map(map) = signal.to_value() else {
            panic!("expected map")
        };
        assert_eq!(map.get("op"), Some(&Value::from("signal")));
        assert_eq!(map.get("signal"), Some(&Value::from("usr1")));
        let timer = BlockEvent::Timer {
            tag: Value::from("t"),
        };
        let Value::Map(map) = timer.to_value() else {
            panic!("expected map")
        };
        assert_eq!(map.get("op"), Some(&Value::from("timer")));
        assert_eq!(map.get("tag"), Some(&Value::from("t")));
        let ready = BlockEvent::Ready {
            tag: Value::from("w"),
            path: path!("services/net/ready"),
            error: None,
        };
        assert_eq!(
            ready.to_value(),
            Value::Map(BTreeMap::from([
                ("op".to_string(), Value::from("ready")),
                ("tag".to_string(), Value::from("w")),
                ("path".to_string(), Value::from("services/net/ready")),
            ]))
        );
        let failed = BlockEvent::Ready {
            tag: Value::Null,
            path: path!("x/ready"),
            error: Some(Value::from("e")),
        };
        let Value::Map(map) = failed.to_value() else {
            panic!("expected map")
        };
        assert_eq!(map.get("error"), Some(&Value::from("e")));
    }
}
