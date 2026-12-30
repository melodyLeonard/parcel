use std::time::Duration;

use anyhow::{Context, Result};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::mpsc,
    time::{Instant, sleep_until},
};

pub async fn delayed(
    mut input: impl AsyncRead + Unpin,
    mut output: impl AsyncWrite + Unpin,
    delay: Duration,
) -> Result<()> {
    let (tx, mut rx) = mpsc::channel::<(Instant, Vec<u8>)>(256);
    let enqueue = async move {
        loop {
            let mut data = Vec::with_capacity(128 << 10);
            if input.read_buf(&mut data).await? == 0 {
                return anyhow::Ok(());
            }
            // Each chunk travels while earlier chunks are still in flight.
            tx.send((Instant::now() + delay, data))
                .await
                .context("Link closed")?;
        }
    };
    let deliver = async move {
        while let Some((arrival, data)) = rx.recv().await {
            if arrival > Instant::now() {
                sleep_until(arrival).await;
            }
            output.write_all(&data).await?;
        }
        output.shutdown().await?;
        anyhow::Ok(())
    };
    tokio::try_join!(enqueue, deliver)?;
    Ok(())
}
