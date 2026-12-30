use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use futures_util::future::try_join_all;
use iroh::endpoint::{Connection, ReadError, ReadExactError, RecvStream, SendStream};
use pangolin::{ExitReason, Node, Pid};
use parcel_network::helpers::Helper;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::oneshot,
    time::{Instant, sleep_until, timeout, timeout_at},
};

use crate::Job;

pub(super) const MAX_BYTES: u64 = 64 << 20;
const BLOCK: usize = 32 << 10;
const TIME_UP: u32 = 0x5042;

pub(super) struct Report {
    pub lanes: Vec<u64>,
    pub connections: usize,
    pub elapsed: Duration,
}

struct Lane {
    id: usize,
    tx: SendStream,
    rx: RecvStream,
}

async fn prepare(links: &[&Connection], incoming: bool) -> Result<Vec<Lane>> {
    let mut lanes = try_join_all(links.iter().enumerate().map(|(id, link)| async move {
        ensure!(link.close_reason().is_none(), "Probe connection closed");
        let (mut tx, mut rx) = if incoming {
            link.accept_bi().await?
        } else {
            link.open_bi().await?
        };
        let id = if incoming {
            let id = usize::from(rx.read_u8().await?);
            ensure!(
                links
                    .get(id)
                    .is_some_and(|c| c.stable_id() == link.stable_id()),
                "Probe lane on wrong connection"
            );
            id
        } else {
            tx.write_u8(id as u8).await?;
            id
        };
        anyhow::Ok(Lane { id, tx, rx })
    }))
    .await?;
    lanes.sort_unstable_by_key(|lane| lane.id);
    ensure!(
        lanes.iter().enumerate().all(|(i, lane)| i == lane.id),
        "Duplicate probe lane"
    );
    try_join_all(lanes.iter_mut().map(|lane| async move {
        if incoming {
            lane.tx.write_u8(lane.id as u8).await?;
        } else {
            ensure!(
                lane.rx.read_u8().await? == lane.id as u8,
                "Wrong probe lane"
            );
        }
        anyhow::Ok(())
    }))
    .await?;
    Ok(lanes)
}

struct Run {
    deadline: Instant,
    window: usize,
    remaining: AtomicUsize,
}

impl Run {
    fn new(count: usize, deadline: Instant) -> Self {
        Self {
            deadline,
            window: (1 << 20) / BLOCK / count,
            remaining: AtomicUsize::new(MAX_BYTES as usize / BLOCK - count),
        }
    }

    fn claim(&self, index: usize) -> bool {
        // Reserve each lane's first block. Faster lanes share the rest.
        index == 0
            || self
                .remaining
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
                .is_ok()
    }
}

impl Lane {
    fn payload(&self) -> blake3::OutputReader {
        let mut hash = blake3::Hasher::new();
        hash.update(b"Parcel WAN probe v1");
        hash.update(&[self.id as u8]);
        hash.finalize_xof()
    }

    async fn receive(mut self, run: &Run, progress: impl Fn()) -> Result<u64> {
        let mut source = self.payload();
        let mut block = vec![0; BLOCK];
        let mut expected = vec![0; BLOCK];
        let mut received = 0;
        loop {
            match self.rx.read_exact(&mut block).await {
                Ok(()) => {}
                Err(ReadExactError::FinishedEarly(0)) => break,
                Err(ReadExactError::ReadError(ReadError::Reset(code)))
                    if code == TIME_UP.into() =>
                {
                    break;
                }
                Err(e) => return Err(e.into()),
            }
            ensure!(run.claim(received), "Probe payload exceeds limit");
            source.fill(&mut expected);
            ensure!(block == expected, "Incorrect probe payload");
            received += 1;
            self.tx.write_u16(received as u16).await?;
            progress();
        }
        self.tx.finish()?;
        Ok((received * BLOCK) as u64)
    }

    async fn send(mut self, run: &Run, progress: impl Fn()) -> Result<u64> {
        let mut source = self.payload();
        let mut block = vec![0; BLOCK];
        let mut offset = BLOCK;
        let mut ack = [0; 2];
        let mut used = 0;
        let mut sent = 0;
        let mut confirmed = 0;
        let mut sending = true;
        let timer = sleep_until(run.deadline);
        tokio::pin!(timer);
        loop {
            if sending && offset == BLOCK && sent - confirmed < run.window {
                if run.claim(sent) {
                    source.fill(&mut block);
                    offset = 0;
                } else if sent == confirmed {
                    self.tx.finish()?;
                    sending = false;
                }
            }
            tokio::select! {
                biased;
                _ = &mut timer, if sending => {
                    // Discard queued data at the cutoff. The reverse stream still drains its ACKs.
                    self.tx.reset(TIME_UP.into())?;
                    sending = false;
                }
                result = self.rx.read(&mut ack[used..]) => {
                    let Some(n) = result? else {
                        ensure!(!sending && used == 0, "Premature probe end");
                        return Ok((confirmed * BLOCK) as u64);
                    };
                    used += n;
                    if used == ack.len() {
                        confirmed += 1;
                        ensure!(confirmed <= sent && usize::from(u16::from_be_bytes(ack)) == confirmed,
                            "Unexpected probe acknowledgement");
                        used = 0;
                        progress();
                    }
                }
                result = self.tx.write(&block[offset..]), if sending && offset < BLOCK => {
                    offset += result?;
                    if offset == BLOCK {
                        sent += 1;
                    }
                }
            }
        }
    }
}

struct Processes(Vec<(Node, Pid)>);

impl Drop for Processes {
    fn drop(&mut self) {
        for (node, pid) in self.0.drain(..) {
            node.exit(pid, ExitReason::Kill);
        }
    }
}

pub(super) async fn run(
    conn: &Connection,
    extra: &[Helper],
    count: usize,
    incoming: bool,
    job: &Arc<Job>,
    duration: Duration,
) -> Result<Report> {
    ensure!(
        matches!(count, 1 | 8) && extra.len() < count,
        "Invalid probe lanes"
    );
    ensure!(
        !duration.is_zero() && duration <= Duration::from_secs(15),
        "Invalid probe duration"
    );
    let mut links = vec![conn; count];
    for (i, helper) in extra.iter().enumerate() {
        ensure!(
            !links[..=i]
                .iter()
                .any(|c| c.stable_id() == helper.conn.stable_id()),
            "Duplicate probe connection"
        );
        links[i + 1] = &helper.conn;
    }
    let probe = async {
        let lanes = timeout(Duration::from_secs(5), prepare(&links, incoming))
            .await
            .context("Probe setup timed out")??;
        let nodes = (1..=count)
            .map(|i| Node::with_id(i as u16))
            .collect::<Vec<_>>();
        let mut processes = Processes(Vec::with_capacity(count));
        let mut results = Vec::with_capacity(count);
        job.start_clock();
        let start = Instant::now();
        let run = Arc::new(Run::new(count, start + duration));
        for (node, lane) in nodes.into_iter().zip(lanes) {
            let (tx, rx) = oneshot::channel();
            let job = job.clone();
            let run = run.clone();
            let process = node.spawn(move |_: pangolin::Context<()>| async move {
                let progress = || job.info.lock().bytes += BLOCK as u64;
                let result = if incoming {
                    lane.receive(&run, progress).await
                } else {
                    lane.send(&run, progress).await
                };
                let _ = tx.send(result);
                Ok(())
            });
            processes.0.push((node, process.pid()));
            results.push(async move { rx.await.context("Probe worker stopped")? });
        }
        let lanes = timeout_at(run.deadline + Duration::from_secs(3), try_join_all(results))
            .await
            .context("Probe acknowledgement timed out")??;
        ensure!(!lanes.contains(&0), "Probe lane delivered no verified data");
        Ok(Report {
            lanes,
            connections: 1 + extra.len(),
            elapsed: start.elapsed().min(duration),
        })
    };
    tokio::select! {
        biased;
        _ = job.stop.cancelled() => anyhow::bail!("Probe cancelled"),
        result = probe => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh::{
        Endpoint, EndpointAddr,
        endpoint::{NetReportConfig, PortmapperConfig, presets},
    };

    const ALPN: &[u8] = b"parcel/probe/test";
    const LIMIT: Duration = Duration::from_secs(5);

    async fn pair() -> Result<(Endpoint, Endpoint, Connection, Connection)> {
        let bind = || async {
            anyhow::Ok(
                Endpoint::builder(presets::Minimal)
                    .clear_ip_transports()
                    .bind_addr("127.0.0.1:0")?
                    .alpns(vec![ALPN.to_vec()])
                    .net_report_config(NetReportConfig::minimal())
                    .portmapper_config(PortmapperConfig::Disabled)
                    .bind()
                    .await?,
            )
        };
        let (a, b) = tokio::try_join!(bind(), bind())?;
        let addr = EndpointAddr::new(b.id()).with_ip_addr(b.bound_sockets()[0]);
        let (x, y) = timeout(LIMIT, async {
            tokio::try_join!(async { anyhow::Ok(a.connect(addr, ALPN).await?) }, async {
                anyhow::Ok(b.accept().await.context("Endpoint closed")?.await?)
            })
        })
        .await??;
        Ok((a, b, x, y))
    }

    #[tokio::test]
    async fn multiplexed_lanes_agree_at_shared_cap() -> Result<()> {
        let (_a, _b, x, y) = pair().await?;
        let left = [&x; 8];
        let right = [&y; 8];
        timeout(LIMIT, async {
            let (send, recv) = tokio::try_join!(prepare(&left, false), prepare(&right, true))?;
            let outbound = Run::new(8, Instant::now() + LIMIT);
            let inbound = Run::new(8, outbound.deadline);
            outbound.remaining.store(24, Ordering::Relaxed);
            let (sent, got) = tokio::try_join!(
                try_join_all(send.into_iter().map(|lane| lane.send(&outbound, || {}))),
                try_join_all(recv.into_iter().map(|lane| lane.receive(&inbound, || {})))
            )?;
            assert_eq!(sent, got);
            assert!(!got.contains(&0));
            assert_eq!(got.iter().sum::<u64>(), (32 * BLOCK) as u64);
            Ok(())
        })
        .await?
    }

    #[tokio::test]
    async fn blocked_sender_stops_and_drains_final_ack() -> Result<()> {
        let (_a, _b, x, y) = pair().await?;
        let left = [&x];
        let right = [&y];
        timeout(LIMIT, async {
            let (mut send, mut recv) =
                tokio::try_join!(prepare(&left, false), prepare(&right, true))?;
            let mut run = Run::new(1, Instant::now() + Duration::from_millis(300));
            run.window = 1;
            let mut peer = recv.pop().unwrap();
            let (sent, ()) = tokio::try_join!(send.pop().unwrap().send(&run, || {}), async {
                peer.rx.read_exact(&mut vec![0; BLOCK]).await?;
                let error = peer.rx.read(&mut [0]).await.unwrap_err();
                assert!(matches!(error, ReadError::Reset(code) if code == TIME_UP.into()));
                peer.tx.write_u16(1).await?;
                peer.tx.finish()?;
                anyhow::Ok(())
            })?;
            assert_eq!(sent, BLOCK as u64);
            Ok(())
        })
        .await?
    }

    #[tokio::test]
    async fn corrupt_block_is_never_acknowledged() -> Result<()> {
        let (_a, _b, x, y) = pair().await?;
        let left = [&x];
        let right = [&y];
        timeout(LIMIT, async {
            let (mut send, mut recv) =
                tokio::try_join!(prepare(&left, false), prepare(&right, true))?;
            let run = Run::new(1, Instant::now() + LIMIT);
            send[0].tx.write_all(&vec![0; BLOCK]).await?;
            let result = recv
                .pop()
                .unwrap()
                .receive(&run, || panic!("Invalid data acknowledged"))
                .await;
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("Incorrect probe payload")
            );
            Ok(())
        })
        .await?
    }
}
