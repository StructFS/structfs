//! One absolute deadline and cancellation token for a fresh execution session.
use std::time::Instant;
use std::{future::Future, time::Duration};
use structfs_core_store::Error;
use structfs_service::handles::CancelToken;

#[derive(Clone)]
pub struct ExecutionScope {
    deadline: Instant,
    cancel: CancelToken,
}
impl ExecutionScope {
    pub fn new(timeout: Duration) -> Self {
        Self {
            deadline: structfs_service::now() + timeout,
            cancel: CancelToken::new(),
        }
    }
    /// Cancel in-flight work under this scope. Not a stop verb: a scope owns
    /// no resources, so there is no cleanup to request (`close`) or wait
    /// for (`join`); every operation run under it fails `Cancelled`.
    pub fn cancel(&self) {
        self.cancel.cancel();
    }
    pub(crate) fn cancellation(&self) -> CancelToken {
        self.cancel.clone()
    }
    /// The scope's absolute deadline: a `std::time::Instant` on Tokio's
    /// clock (the same as `std`'s unless a test pauses it;
    /// `structfs_service::now`).
    pub fn deadline(&self) -> Instant {
        self.deadline
    }
    pub async fn ended(&self) -> Error {
        let deadline = tokio::time::Instant::from_std(self.deadline);
        tokio::select! { biased;
            _ = self.cancel.cancelled() => Error::cancelled("execution cancelled"),
            _ = tokio::time::sleep_until(deadline) => Error::deadline_exceeded("execution deadline exceeded"),
        }
    }
    pub(crate) async fn run<T>(
        &self,
        work: impl Future<Output = Result<T, Error>>,
    ) -> Result<T, Error> {
        tokio::select! { biased;
            error = self.ended() => Err(error),
            result = work => result,
        }
    }
}
pub(crate) struct Watch(pub tokio::task::JoinHandle<()>);
impl Drop for Watch {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn work_finishing_in_time_returns_its_result() {
        let scope = ExecutionScope::new(Duration::from_secs(60));
        assert!(scope.deadline() > Instant::now());
        assert_eq!(scope.run(async { Ok(7) }).await.unwrap(), 7);
    }

    #[tokio::test]
    async fn cancellation_fails_pending_work() {
        let scope = ExecutionScope::new(Duration::from_secs(60));
        let token = scope.cancellation();
        scope.cancel();
        assert!(token.is_cancelled());
        let result = scope.run(std::future::pending::<Result<(), Error>>()).await;
        assert!(matches!(result, Err(Error::Cancelled { .. })), "{result:?}");
    }

    #[tokio::test]
    async fn the_deadline_fails_pending_work() {
        let scope = ExecutionScope::new(Duration::from_millis(10));
        let result = scope.run(std::future::pending::<Result<(), Error>>()).await;
        assert!(
            matches!(result, Err(Error::DeadlineExceeded { .. })),
            "{result:?}"
        );
        assert!(matches!(
            scope.ended().await,
            Error::DeadlineExceeded { .. }
        ));
    }

    #[tokio::test]
    async fn dropping_a_watch_aborts_its_task() {
        let task = tokio::spawn(std::future::pending::<()>());
        let abort = task.abort_handle();
        drop(Watch(task));
        tokio::task::yield_now().await;
        assert!(abort.is_finished());
    }
}
