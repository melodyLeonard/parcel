mod common;

use std::{
    fs::File,
    io::{Read, Write},
    path::Path,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use parcel_core::{Phase, Service, Transfer};
use parcel_torrent::PIECE_LEN;
use serde_json::json;
use tempfile::tempdir;
use tokio::{
    sync::Mutex,
    time::{sleep, timeout},
};

const SIZE: usize = 384 << 20;
const COUNTS: [usize; 6] = [1, 2, 4, 8, 16, 32];
static EXCLUSIVE: Mutex<()> = Mutex::const_new(());

#[derive(Clone, Copy)]
enum Transport {
    Quic,
    LanTls,
}

impl Transport {
    fn name(self) -> &'static str {
        match self {
            Self::Quic => "quic",
            Self::LanTls => "lan_tls",
        }
    }

    fn configure(self, peer: &Service, count: usize) -> Result<()> {
        match self {
            Self::Quic => peer.set_virtual_helpers(count),
            Self::LanTls => peer.set_virtual_lanes(count),
        }
    }
}

fn generate(path: &Path) -> Result<()> {
    let mut source = File::create(path)?;
    let mut bytes = blake3::Hasher::new()
        .update(b"Parcel virtual transfer")
        .finalize_xof();
    let mut block = vec![0; PIECE_LEN];
    for _ in 0..SIZE / PIECE_LEN {
        bytes.fill(&mut block);
        source.write_all(&block)?;
    }
    source.sync_all()?;
    Ok(())
}

fn verify(source: &Path, destination: &Path) -> Result<()> {
    let mut original = File::open(source)?;
    let mut saved = File::open(destination)?;
    ensure!(
        original.metadata()?.len() == SIZE as u64,
        "Source size changed"
    );
    ensure!(
        saved.metadata()?.len() == SIZE as u64,
        "Unexpected output length"
    );
    let (mut a, mut b) = (vec![0; PIECE_LEN], vec![0; PIECE_LEN]);
    for index in 0..SIZE / PIECE_LEN {
        original.read_exact(&mut a)?;
        saved.read_exact(&mut b)?;
        ensure!(a == b, "Received piece {index} differs");
    }
    Ok(())
}

async fn completed(peer: &Service, id: u64) -> Result<Transfer> {
    loop {
        let transfer = peer
            .transfers()
            .into_iter()
            .find(|t| t.id == id)
            .context("Missing transfer")?;
        if transfer.phase == Phase::Complete {
            return Ok(transfer);
        }
        ensure!(!transfer.phase.finished(), "Transfer failed: {transfer:?}");
        sleep(Duration::from_millis(2)).await;
    }
}

struct Sample {
    elapsed: Duration,
    accepted: Duration,
    actual: usize,
    route: &'static str,
}

impl Sample {
    fn mb_per_second(&self) -> f64 {
        SIZE as f64 / 1e6 / self.elapsed.as_secs_f64()
    }
}

async fn measure(transport: Transport, count: usize, source: &Path) -> Result<Sample> {
    let sender_dir = tempdir()?;
    let receiver_dir = tempdir()?;
    let local = async |dir: &Path, name: &str| {
        common::local(&dir.join("state"), &dir.join("in"), name).await
    };
    let (sender, receiver) = tokio::try_join!(
        local(sender_dir.path(), "Sender"),
        local(receiver_dir.path(), "Receiver")
    )?;
    sender.network().add(&receiver.network().invite())?;
    for peer in [&sender, &receiver] {
        transport.configure(peer, count)?;
    }

    let file = File::open(source)?;
    let target = receiver.network().id();
    let origin = sender.network().id();
    let start = Instant::now();
    let outgoing = sender.send(&target, file, "sample.bin".into())?;
    let incoming = timeout(Duration::from_secs(15), async {
        loop {
            if let Some(t) = receiver
                .transfers()
                .into_iter()
                .find(|t| t.incoming && t.peer_id == origin && t.phase == Phase::Offered)
            {
                return t.id;
            }
            sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .with_context(|| format!("Missing offer. Sender {:?}", sender.transfers()))?;
    let accepted = Instant::now();
    receiver.decide(incoming, true)?;
    let (sent, received) =
        tokio::try_join!(completed(&sender, outgoing), completed(&receiver, incoming))?;
    let elapsed = start.elapsed();
    let accepted = accepted.elapsed();
    tokio::join!(sender.close(), receiver.close());

    for (peer, t) in [(&sender, &sent), (&receiver, &received)] {
        ensure!(
            t.size == SIZE as u64 && t.bytes == t.size && t.resumed_bytes == 0,
            "Incomplete trial: {t:?}"
        );
        ensure!(
            t.virtual_helpers == count && t.workers == count,
            "Expected {count} workers: {t:?}"
        );
        let direct = match transport {
            Transport::Quic => t.route.starts_with("Direct QUIC"),
            Transport::LanTls => t.route == "LAN TLS",
        };
        ensure!(direct && t.relay.is_none(), "Unexpected route: {t:?}");
        let socket = &peer.network().endpoint.metrics().socket;
        ensure!(
            socket.send_relay.get() == 0 && socket.recv_data_relay.get() == 0,
            "Relay traffic detected"
        );
    }
    verify(
        source,
        received.saved_as.as_deref().context("Missing output")?,
    )?;
    Ok(Sample {
        elapsed,
        accepted,
        actual: received.virtual_helpers,
        route: received.route,
    })
}

async fn benchmark(transport: Transport) -> Result<()> {
    let _guard = EXCLUSIVE.lock().await;
    let dir = tempdir()?;
    let source = dir.path().join("source");
    generate(&source)?;
    let mut trials = COUNTS.map(|_| Vec::with_capacity(3));
    println!();
    for round in 0..3 {
        for slot in 0..COUNTS.len() {
            let index = (slot + round * 2) % COUNTS.len();
            let count = COUNTS[index];
            let sample = timeout(Duration::from_secs(180), measure(transport, count, &source))
                .await
                .with_context(|| {
                    format!("Timed out at {count} helpers in round {}", round + 1)
                })??;
            println!(
                "{}",
                json!({
                    "event": "sample", "transport": transport.name(), "round": round + 1,
                    "requested": count, "actual": sample.actual, "route": sample.route,
                    "verified_bytes": SIZE, "elapsed_us": sample.elapsed.as_micros(),
                    "accepted_to_complete_us": sample.accepted.as_micros(),
                    "verified_mb_s": sample.mb_per_second()
                })
            );
            trials[index].push(sample);
        }
    }
    for (count, mut samples) in COUNTS.into_iter().zip(trials) {
        samples.sort_unstable_by_key(|s| s.elapsed);
        let median = &samples[1];
        println!(
            "{}",
            json!({
                "event": "median", "transport": transport.name(), "runs": samples.len(),
                "requested": count, "actual": median.actual, "route": median.route,
                "verified_bytes": SIZE, "median_us": median.elapsed.as_micros(),
                "median_mb_s": median.mb_per_second()
            })
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "18 local QUIC transfers of 384 MiB each, run in release mode"]
async fn virtual_quic() -> Result<()> {
    benchmark(Transport::Quic).await
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "18 local LAN TLS transfers of 384 MiB each, run in release mode"]
async fn virtual_lan_tls() -> Result<()> {
    benchmark(Transport::LanTls).await
}
