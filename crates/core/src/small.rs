use std::{
    fs::File,
    io::Write,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use anyhow::{Result, ensure};
use futures_util::StreamExt;
use iroh::endpoint::{Connection, RecvStream, SendStream};
use parcel_network::bulk;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    task::spawn_blocking,
    time::timeout,
};

use crate::{Job, Phase, activity::Activity, session::COMMITTED, workers};

pub(super) const VERSION: u8 = 1;
pub(super) const LIMIT: u64 = 1 << 20;
// Legacy acceptance encodes 1–16 workers in the low five bits.
pub(super) const ACCEPT: u8 = 0x9e;
pub(super) const NEARBY: u8 = 0x9f;

fn progress(job: &Job, n: usize, size: usize) {
    let previous = job.in_flight.fetch_add(n as u64, Ordering::Relaxed);
    if previous == 0 || previous + n as u64 == size as u64 {
        job.mark_block();
    }
}

async fn upload(
    mut stream: impl AsyncWrite + Unpin,
    job: &Job,
    file: Arc<File>,
    size: usize,
) -> Result<[u8; 32]> {
    let (data, digest) = spawn_blocking(move || {
        let mut data = vec![0; size];
        parcel_torrent::read_exact_at(&file, &mut data, 0)?;
        ensure!(file.metadata()?.len() == size as u64, "File size changed");
        let digest = *blake3::hash(&data).as_bytes();
        anyhow::Ok((data, digest))
    })
    .await??;
    stream.write_all(&digest).await?;
    for block in data.chunks(32 << 10) {
        stream.write_all(block).await?;
        progress(job, block.len(), size);
    }
    stream.shutdown().await?;
    Ok(digest)
}

async fn download(
    mut stream: impl AsyncRead + Unpin,
    job: &Job,
    file: Arc<File>,
    size: usize,
) -> Result<[u8; 32]> {
    let mut digest = [0; 32];
    stream.read_exact(&mut digest).await?;
    let mut data = vec![0; size];
    let mut offset = 0;
    while offset < size {
        let n = stream.read(&mut data[offset..]).await?;
        ensure!(n > 0, "Incomplete file");
        offset += n;
        progress(job, n, size);
    }
    ensure!(
        stream.read(&mut [0]).await? == 0,
        "Unexpected trailing data"
    );
    spawn_blocking(move || (&*file).write_all(&data)).await??;
    Ok(digest)
}

pub(super) async fn transfer(
    conn: &Connection,
    job: &Job,
    tx: &mut SendStream,
    rx: &mut RecvStream,
    file: Arc<File>,
    nearby: bool,
    prepared: Option<Box<bulk::Lane>>,
) -> Result<[u8; 32]> {
    let (size, incoming) = {
        let info = job.info.lock();
        ensure!(info.size <= LIMIT, "Oversized inline file");
        (info.size as usize, info.incoming)
    };
    let mut lane = if nearby {
        timeout(
            Duration::from_secs(8),
            bulk::nearby(conn, tx, rx, incoming, 1),
        )
        .await??
        .pop()
        .map(Box::new)
    } else {
        prepared
    };
    let quic = lane.is_none();
    {
        let mut info = job.info.lock();
        info.workers = 1;
        info.can_pause = true;
        info.phase = Phase::Transferring;
        info.quic_connections = usize::from(quic);
        if !quic {
            info.route = "Apple direct TLS";
        }
    }
    job.mark_ready();
    let activity = Activity::new();
    let payload = async {
        if incoming {
            return match &mut lane {
                Some(lane) => download(activity.observe(lane), job, file, size).await,
                None => download(activity.observe(rx), job, file, size).await,
            };
        }
        let digest = if let Some(lane) = &mut lane {
            tx.finish()?;
            upload(activity.observe(lane), job, file, size).await?
        } else {
            upload(activity.observe(tx), job, file, size).await?
        };
        ensure!(
            activity.observe(rx).read_u8().await? == COMMITTED,
            "Missing delivery receipt"
        );
        Ok(digest)
    };
    let transfer = job.control.run_lane(
        &activity,
        Duration::from_secs(90),
        (!incoming && quic).then_some(conn),
        payload,
    );
    let transfer = job.control.supervise(conn, transfer);
    if !quic {
        return transfer.await;
    }
    let mut paths = conn.paths_stream();
    tokio::pin!(transfer);
    loop {
        tokio::select! {
            result = &mut transfer => {
                workers::selected_path(job, conn);
                return result;
            }
            Some(_) = paths.next() => workers::selected_path(job, conn),
        }
    }
}
