use std::{
    future::poll_fn,
    task::Poll,
    time::{Duration, Instant},
};

use anyhow::{Result, ensure};
use iroh::endpoint::Connection;
use parking_lot::RwLock;
use tokio::{sync::watch, time::Instant as Clock};

use crate::activity::Activity;

#[derive(Copy, Clone, Default)]
struct State {
    local: bool,
    remote: bool,
    since: Option<Instant>,
    paused: Duration,
}

pub(crate) struct Control {
    state: watch::Sender<State>,
    polling: RwLock<()>,
}

impl Default for Control {
    fn default() -> Self {
        Self {
            state: watch::channel(State::default()).0,
            polling: RwLock::new(()),
        }
    }
}

impl Control {
    pub fn flags(&self) -> (bool, bool) {
        let s = self.state.borrow();
        (s.local, s.remote)
    }

    pub fn clock(&self) -> (Instant, Duration) {
        let s = self.state.borrow();
        (s.since.unwrap_or_else(Instant::now), s.paused)
    }

    pub fn set(&self, local: bool, paused: bool) {
        // Finish active polls before publishing a pause, without serializing lanes.
        let _guard = self.polling.write();
        self.state.send_if_modified(|s| {
            let side = if local { &mut s.local } else { &mut s.remote };
            if *side == paused {
                return false;
            }
            *side = paused;
            if s.local || s.remote {
                s.since.get_or_insert_with(Instant::now);
            } else if let Some(at) = s.since.take() {
                s.paused += at.elapsed();
            }
            true
        });
    }

    pub async fn run_lane<T>(
        &self,
        activity: &Activity,
        stall: Duration,
        buffered: Option<&Connection>,
        work: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        let mut state = self.state.subscribe();
        let counters = || {
            buffered.map(|conn| {
                let stats = conn.stats();
                (
                    stats.frame_tx.stream,
                    stats.frame_rx.acks + stats.frame_rx.path_acks,
                )
            })
        };
        let mut previous = counters();
        tokio::pin!(work);
        let mut lane = poll_fn(|cx| {
            let _guard = self.polling.read();
            if self.state.borrow().since.is_some() {
                return Poll::Pending;
            }
            work.as_mut().poll(cx)
        });
        loop {
            if state.borrow_and_update().since.is_some() {
                let start = Clock::now();
                state.wait_for(|s| s.since.is_none()).await?;
                activity.exclude(start.elapsed());
                previous = counters();
            }
            let mut deadline = activity.last() + stall;
            if buffered.is_some() {
                deadline = deadline.min(Clock::now() + stall / 4);
            }
            tokio::select! {
                biased;
                changed = state.changed() => changed?,
                value = &mut lane => return value,
                _ = tokio::time::sleep_until(deadline) => {
                    // A single QUIC stream can still be draining after write_all returned.
                    if let Some((frames, acks)) = counters()
                        && let Some((sent, received)) = previous.replace((frames, acks))
                        && frames > sent && acks > received
                    {
                        activity.record();
                    }
                    ensure!(activity.last().elapsed() < stall, "Transfer stream stalled");
                }
            }
        }
    }

    pub async fn supervise<T>(
        &self,
        conn: &Connection,
        work: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        let send = async {
            let mut state = self.state.subscribe();
            let mut tx = conn.open_uni().await?;
            let mut last = false;
            loop {
                let paused = state.borrow_and_update().local;
                if paused != last {
                    tx.write_all(&[u8::from(paused)]).await?;
                    last = paused;
                }
                state.changed().await?;
            }
        };
        let receive = async {
            let mut rx = conn.accept_uni().await?;
            let mut flag = [0];
            loop {
                if rx.read_exact(&mut flag).await.is_err() {
                    return std::future::pending().await;
                }
                ensure!(flag[0] <= 1, "Invalid pause message");
                self.set(false, flag[0] == 1);
            }
        };
        tokio::select! {
            biased;
            result = work => result,
            result = send => result,
            result = receive => result,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::poll;

    #[tokio::test]
    async fn ready_lane_stays_frozen_until_both_sides_resume() -> Result<()> {
        let control = Control::default();
        let activity = Activity::new();
        let lane = control.run_lane(&activity, Duration::from_secs(10), None, async {
            assert!(control.polling.try_write().is_none());
            tokio::task::yield_now().await;
            Ok(())
        });
        tokio::pin!(lane);
        assert!(poll!(lane.as_mut()).is_pending());
        control.set(true, true);
        let paused = control.clock();
        assert!(poll!(lane.as_mut()).is_pending());
        control.set(false, true);
        control.set(true, false);
        assert!(poll!(lane.as_mut()).is_pending());
        assert_eq!(control.clock(), paused);
        control.set(false, false);
        lane.await
    }
}
