use futures_lite::future;
use std::{
    sync::{Condvar, Mutex},
    time::Duration,
};

#[derive(Default)]
struct ClockState {
    now: Duration,
    observed: Duration,
}

/// Command-response clock only: socket handshakes retain real deadlines.
#[derive(Default)]
pub(super) struct ResponseClock {
    state: Mutex<ClockState>,
    changed: event_listener::Event,
    observed: Condvar,
}

impl ResponseClock {
    pub(super) fn now(&self) -> Duration {
        self.state.lock().unwrap().now
    }

    pub(super) fn advance_and_wait_for_poll(&self, now: Duration) {
        let mut state = self.state.lock().unwrap();
        assert!(now > state.now);
        state.now = now;
        self.changed.notify(usize::MAX);
        // This is a stuck-test watchdog, not the response deadline. The
        // server cannot reply until the client has checked the new time.
        let (_state, watchdog) = self
            .observed
            .wait_timeout_while(state, Duration::from_secs(5), |state| state.observed < now)
            .unwrap();
        assert!(!watchdog.timed_out(), "response deadline was not polled");
    }

    pub(super) async fn timeout_at<T>(
        &self,
        deadline: Duration,
        operation: impl Future<Output = T>,
    ) -> Result<T, rivu_protocol::transport::Elapsed> {
        future::or(async { Ok(operation.await) }, async {
            loop {
                let listener = self.changed.listen();
                let expired = {
                    let mut state = self.state.lock().unwrap();
                    state.observed = state.now;
                    self.observed.notify_all();
                    state.now >= deadline
                };
                if expired {
                    return Err(rivu_protocol::transport::Elapsed);
                }
                listener.await;
            }
        })
        .await
    }
}
