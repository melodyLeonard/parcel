use std::{sync::Arc, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use iroh::{
    TransportAddr,
    endpoint::{Connection, RecvStream, SendStream},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::oneshot,
    time::timeout,
};

use crate::{Job, NetworkMode, Phase, Service, session, virtuals, wan_probe};

pub(super) const REQUEST: u16 = 0xfffd;
const ACCEPT: u8 = 0xb1;
const TITLE: &str = "Internet speed test";
const WINDOW: Duration = if cfg!(test) {
    Duration::from_millis(700)
} else {
    Duration::from_secs(15)
};

fn public(addr: &TransportAddr) -> bool {
    matches!(addr, TransportAddr::Ip(a) if cfg!(test) || parcel_network::public_address(a))
}

async fn require_direct(conn: &Connection) -> Result<()> {
    timeout(
        Duration::from_secs(18),
        conn.paths_stream()
            .wait_any(|p| p.is_selected() && public(p.remote_addr())),
    )
    .await
    .context("No direct public IP path. Check that the devices are on different networks")?
    .context("Device disconnected")?;
    Ok(())
}

impl Service {
    pub fn benchmark_internet(&self, id: &str) -> Result<u64> {
        ensure!(
            self.network().mode() != NetworkMode::InternetOnly,
            "Speed tests require a direct connection"
        );
        let peer = self
            .network()
            .peers()
            .into_iter()
            .find(|p| p.id == id)
            .context("Device no longer available")?;
        let slot = self
            .0
            .outgoing
            .clone()
            .try_acquire_owned()
            .context("Please wait for a transfer to finish")?;
        let job = self.track(
            peer.id,
            peer.name,
            TITLE.into(),
            wan_probe::MAX_BYTES,
            None,
            crate::Payload::InternetTrial,
        );
        let transfer = job.info.lock().id;
        let service = self.clone();
        tokio::spawn(async move {
            let _slot = slot;
            let result = service.send_internet(&job).await;
            job.finish(result);
        });
        Ok(transfer)
    }

    async fn send_internet(&self, job: &Arc<Job>) -> Result<Phase> {
        let net = self.network();
        let peer = job.info.lock().peer_id.clone();
        let conn = tokio::select! {
            _ = job.stop.cancelled() => return Ok(Phase::Cancelled),
            conn = net.dial_internet(&peer) => conn?,
        };
        session::connected(&conn, job, net.mode(), async {
            let (mut tx, mut rx) = conn.open_bi().await?;
            tx.write_u16(REQUEST).await?;
            tx.write_u8(net.name().len() as u8).await?;
            tx.write_all(net.name().as_bytes()).await?;
            require_direct(&conn).await?;
            net.remember_direct(&conn);
            job.phase(Phase::Waiting);
            let response = timeout(session::OFFER_TTL + Duration::from_secs(20), rx.read_u8())
                .await
                .context("Speed test request expired")??;
            ensure!(response == ACCEPT, "Update Parcel on the receiving device");
            self.internet_series(&conn, &mut tx, &mut rx, job).await?;
            ensure!(
                timeout(Duration::from_secs(8), rx.read_u8()).await?? == session::COMMITTED,
                "Missing test receipt"
            );
            conn.close(0u32.into(), b"test complete");
            Ok(Phase::Complete)
        })
        .await
    }

    pub(super) async fn receive_internet(
        &self,
        conn: &Connection,
        mut tx: SendStream,
        mut rx: RecvStream,
    ) -> Result<()> {
        let net = self.network();
        ensure!(
            net.mode() != NetworkMode::InternetOnly,
            "Direct connection required"
        );
        let name = timeout(Duration::from_secs(5), async {
            let n = usize::from(rx.read_u8().await?);
            ensure!(n <= 96, "Invalid sender");
            let mut name = vec![0; n];
            rx.read_exact(&mut name).await?;
            let name = String::from_utf8(name)?;
            ensure!(parcel_network::valid_name(&name), "Invalid sender");
            anyhow::Ok(name)
        })
        .await??;
        require_direct(conn).await?;
        let id = conn.remote_id().to_string();
        let peer = net
            .peers()
            .into_iter()
            .find(|p| p.id == id && p.saved)
            .map(|p| p.name)
            .unwrap_or(name);
        let (answer, decision) = oneshot::channel();
        let job = self.track(
            id,
            peer,
            TITLE.into(),
            wan_probe::MAX_BYTES,
            Some(answer),
            crate::Payload::InternetTrial,
        );
        let result = session::connected(conn, &job, net.mode(), async {
            match timeout(session::OFFER_TTL, decision).await {
                Ok(Ok(false)) => return Ok(Phase::Declined),
                Ok(Ok(true)) => {}
                _ => bail!("Request expired"),
            }
            tx.write_u8(ACCEPT).await?;
            self.internet_series(conn, &mut tx, &mut rx, &job).await?;
            Ok(Phase::Complete)
        })
        .await;
        let complete = matches!(result, Ok(Phase::Complete));
        job.finish(result);
        if complete {
            let _ = timeout(Duration::from_secs(8), session::acknowledge(&mut tx)).await;
        }
        Ok(())
    }

    async fn internet_series(
        &self,
        conn: &Connection,
        tx: &mut SendStream,
        rx: &mut RecvStream,
        job: &Arc<Job>,
    ) -> Result<()> {
        let incoming = job.info.lock().incoming;
        require_direct(conn).await?;
        let mut paths = conn.paths_stream();
        let _slots = self
            .0
            .virtuals
            .reserve(conn)
            .filter(|s| s.num_permits() >= 8)
            .context("Eight helpers are not available")?;
        let run = async {
            for (index, count) in [1, 8].into_iter().enumerate() {
                *job.started.lock() = None;
                {
                    let mut info = job.info.lock();
                    info.internet_trial = index as u8 + 1;
                    info.phase = Phase::Preparing;
                    info.route = "Direct QUIC (public IP)";
                    info.bytes = 0;
                    info.workers = count;
                    info.virtual_helpers = count;
                }
                let extra =
                    virtuals::shared_links(&self.network().endpoint, conn, tx, rx, incoming, count)
                        .await?;
                job.info.lock().quic_connections = 1 + extra.len();
                job.phase(Phase::Transferring);
                let report = wan_probe::run(conn, &extra, count, incoming, job, WINDOW).await?;
                timeout(Duration::from_secs(6), async {
                    for &bytes in &report.lanes {
                        tx.write_u64(bytes).await?;
                    }
                    for &bytes in &report.lanes {
                        ensure!(rx.read_u64().await? == bytes, "Mismatched verified bytes");
                    }
                    anyhow::Ok(())
                })
                .await
                .context("Missing helper results")??;
                let bytes: u64 = report.lanes.iter().sum();
                let rtt = conn
                    .paths()
                    .iter()
                    .find(|p| p.is_selected() && public(p.remote_addr()))
                    .context("Direct internet path lost")?
                    .stats()
                    .rtt
                    .as_millis();
                let ms = report.elapsed.as_millis().max(1) as u64;
                if !incoming {
                    eprintln!(
                        "Internet trial helpers={count} connections={} elapsed_ms={ms} bytes={bytes} MB/s={:.4} rtt_ms={rtt} lanes={:?}",
                        report.connections,
                        bytes as f64 / ms as f64 / 1000.0,
                        report.lanes
                    );
                }
                if count == 8 {
                    let mut info = job.info.lock();
                    info.elapsed_ms = Some(ms);
                    info.size = bytes;
                }
            }
            anyhow::Ok(())
        };
        tokio::select! {
            biased;
            _ = paths.wait_any(|p| p.is_selected() && !public(p.remote_addr())) => bail!("Direct internet path changed during test"),
            result = run => result,
        }
    }
}

#[cfg(test)]
mod tests;
