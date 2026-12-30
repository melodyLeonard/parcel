use std::{
    io,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};

use parking_lot::Mutex;
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    time::Instant,
};

pub(crate) struct Activity(Mutex<Instant>);

impl Activity {
    pub fn new() -> Self {
        Self(Mutex::new(Instant::now()))
    }

    pub fn observe<T>(&self, stream: T) -> Observed<'_, T> {
        Observed {
            stream,
            activity: self,
        }
    }

    pub fn record(&self) {
        *self.0.lock() = Instant::now();
    }

    pub fn exclude(&self, pause: Duration) {
        *self.0.lock() += pause;
    }

    pub fn last(&self) -> Instant {
        *self.0.lock()
    }
}

pub(crate) struct Observed<'a, T> {
    stream: T,
    activity: &'a Activity,
}

impl<T: AsyncRead + Unpin> AsyncRead for Observed<'_, T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let result = Pin::new(&mut self.stream).poll_read(cx, buf);
        if buf.filled().len() > before {
            self.activity.record();
        }
        result
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for Observed<'_, T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.stream).poll_write(cx, data);
        if matches!(result, Poll::Ready(Ok(n)) if n > 0) {
            self.activity.record();
        }
        result
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::Control;
    use anyhow::Result;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt, duplex},
        time::sleep,
    };

    const LIMIT: Duration = Duration::from_millis(40);
    const STEP: Duration = Duration::from_millis(25);

    #[tokio::test(start_paused = true)]
    async fn slow_reads_and_writes_keep_a_lane_alive() -> Result<()> {
        let (left, right) = duplex(1);
        let control = Control::default();
        let activity = Activity::new();
        let mut io = activity.observe(left);
        let start = Instant::now();
        let peer = async {
            let mut io = right;
            for byte in 0..8 {
                sleep(STEP).await;
                assert_eq!(io.read_u8().await?, byte);
            }
            for byte in 0..8 {
                io.write_u8(byte).await?;
                sleep(STEP).await;
            }
            Ok(())
        };
        let worker = control.run_lane(&activity, LIMIT, None, async {
            let data = [0, 1, 2, 3, 4, 5, 6, 7];
            io.write_all(&data).await?;
            let mut reply = [0; 8];
            io.read_exact(&mut reply).await?;
            assert_eq!(reply, data);
            Ok(())
        });
        tokio::try_join!(worker, peer)?;
        assert!(start.elapsed() >= LIMIT * 8);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn pause_freezes_the_remaining_idle_budget() {
        let (left, _peer) = duplex(1);
        let control = Control::default();
        let activity = Activity::new();
        let mut io = activity.observe(left);
        let start = Instant::now();
        let worker = control.run_lane(&activity, LIMIT, None, async {
            io.read_u8().await?;
            Ok(())
        });
        let pause = async {
            sleep(STEP).await;
            control.set(true, true);
            control.set(false, true);
            sleep(LIMIT * 3).await;
            control.set(true, false);
            sleep(LIMIT * 3).await;
            control.set(false, false);
        };
        let (result, ()) = tokio::join!(worker, pause);
        assert_eq!(result.unwrap_err().to_string(), "Transfer stream stalled");
        assert_eq!(start.elapsed(), LIMIT * 7);
    }

    #[tokio::test(start_paused = true)]
    async fn silence_after_progress_still_times_out() -> Result<()> {
        let (left, mut right) = duplex(1);
        let activity = Activity::new();
        let control = Control::default();
        let mut io = activity.observe(left);
        let start = Instant::now();
        let worker = control.run_lane(&activity, LIMIT, None, async {
            io.read_exact(&mut [0; 2]).await?;
            Ok(())
        });
        let peer = async {
            sleep(STEP).await;
            right.write_u8(42).await
        };
        let (result, sent) = tokio::join!(worker, peer);
        sent?;
        assert_eq!(result.unwrap_err().to_string(), "Transfer stream stalled");
        assert_eq!(start.elapsed(), STEP + LIMIT);
        Ok(())
    }
}
