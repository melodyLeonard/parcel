use crate::{Job, Phase, Service, session::read_manifest, tuning::COUNTS, workers};
use anyhow::{Context, Result, ensure};
use iroh::endpoint::{Connection, RecvStream, SendStream};
use parcel_network::bulk;
use parcel_torrent as wire;
use std::{
    fs::File,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    time::timeout,
};

pub(super) const ACCEPT: u8 = 0xad;
const READY: Duration = Duration::from_secs(30);

pub(super) fn validate(conn: &Connection, size: u64) -> Result<()> {
    ensure!(
        bulk::can_compare(conn, size) && size <= 4u64 << 30,
        "Apple direct requires two nearby Apple devices and a file between 128 MiB and 4 GiB"
    );
    Ok(())
}

pub(super) struct Series<'a> {
    pub service: &'a Service,
    pub conn: &'a Connection,
    pub job: &'a Arc<Job>,
    pub file: Arc<File>,
    pub tx: &'a mut SendStream,
    pub rx: &'a mut RecvStream,
}

fn winner(rates: &[u64; 6]) -> Result<usize> {
    COUNTS
        .into_iter()
        .zip(rates)
        .rev()
        .filter(|(_, rate)| **rate != 0)
        .max_by_key(|(_, rate)| **rate)
        .map(|(n, _)| n)
        .context("No Apple direct configuration completed")
}

impl Series<'_> {
    pub async fn run(self) -> Result<[u8; 32]> {
        let info = self.job.snapshot();
        let incoming = info.incoming;
        let _slots = self
            .service
            .0
            .virtuals
            .reserve(self.conn)
            .filter(|p| p.num_permits() == 32)
            .context("Another transfer is using helpers")?;
        self.job.info.lock().can_pause = true;
        let mut rates = [0u64; 6];
        let mut original = None;
        for (round, choice) in COUNTS.into_iter().map(Some).chain([None]).enumerate() {
            let count = match choice {
                Some(n) => n,
                None => winner(&rates)?,
            };
            let trial = round as u8 + 1;
            if incoming {
                self.file.set_len(0)?;
                self.file.set_len(info.size)?;
            } else {
                ensure!(
                    timeout(READY, self.rx.read_u8()).await?? == count as u8,
                    "Mismatched Apple trial"
                );
            }
            self.job.start_clock();
            let start = Instant::now();
            if incoming {
                self.tx.write_u8(count as u8).await?;
            }
            {
                let mut t = self.job.info.lock();
                t.apple_trial = trial;
                t.workers = 0;
                t.virtual_helpers = count;
                t.phase = Phase::Preparing;
                t.bytes = 0;
                t.route = "Apple direct TLS";
            }
            let first = bulk::start_apple_trial(self.conn, incoming, count, u32::from(trial) * 2);
            let (torrent, digest) = if incoming {
                let (n, hash, meta) = timeout(
                    Duration::from_secs(90),
                    read_manifest(self.rx, count, info.size),
                )
                .await??;
                ensure!(
                    n == count && meta.name() == info.file && meta.len() == info.size,
                    "Manifest differs from test offer"
                );
                (meta, hash)
            } else {
                let (meta, hash) = wire::prepare(self.file.clone(), info.file.clone()).await?;
                ensure!(meta.len() == info.size, "File size changed");
                self.tx.write_u8(count as u8).await?;
                self.tx.write_all(&hash).await?;
                self.tx.write_u32(meta.as_bytes().len() as u32).await?;
                self.tx.write_all(meta.as_bytes()).await?;
                (meta, hash)
            };
            ensure!(
                *original.get_or_insert(digest) == digest,
                "File changed during test"
            );
            let mut lanes = timeout(
                READY,
                bulk::apple_trial(self.conn, self.tx, self.rx, incoming, count, first),
            )
            .await??;
            if lanes.is_empty() {
                let retry =
                    bulk::start_apple_trial(self.conn, incoming, count, u32::from(trial) * 2 + 1);
                lanes = timeout(
                    READY,
                    bulk::apple_trial(self.conn, self.tx, self.rx, incoming, count, retry),
                )
                .await??;
            }
            if lanes.is_empty() {
                ensure!(round != 6, "Selected Apple direct connection unavailable");
                if !incoming {
                    eprintln!("Apple trial {trial} helpers={count} unavailable");
                }
                continue;
            }
            ensure!(
                lanes.len() == count,
                "Incorrect number of Apple direct connections"
            );
            let setup = start.elapsed();
            let verifier = incoming.then(|| wire::Verifier::new(self.file.clone(), &torrent, &[]));
            let plan = workers::Plan {
                torrent,
                file: self.file.clone(),
                count,
                request_window: 2,
                private_relay: false,
                skip: vec![],
                lanes,
                links: None,
                verifier: verifier.clone(),
                helpers: vec![],
                live: None,
                assisted: false,
            };
            let result = workers::run(&self.service.0.node, self.conn, self.job, plan).await;
            self.job.phase(Phase::Verifying);
            let payload = start.elapsed().saturating_sub(setup);
            self.tx.write_u8(u8::from(result.is_ok())).await?;
            let remote = timeout(Duration::from_secs(110), self.rx.read_u8()).await??;
            if remote != 1 || result.is_err() {
                ensure!(round != 6, "Final Apple transfer interrupted");
                if !incoming {
                    eprintln!("Apple trial {trial} helpers={count} incomplete {result:?}");
                }
                continue;
            }
            let ms = if let Some(verify) = verifier {
                let f = self.file.clone();
                let sync = async {
                    tokio::task::spawn_blocking(move || f.sync_all()).await??;
                    anyhow::Ok(())
                };
                tokio::try_join!(verify.finish(digest), sync)?;
                let ms = self.job.elapsed_ms().unwrap_or(1).max(1);
                self.tx.write_u64(ms).await?;
                ms
            } else {
                timeout(Duration::from_secs(120), self.rx.read_u64()).await??
            };
            ensure!(ms != 0, "Invalid trial timing");
            let rate = info.size * 1000 / ms;
            if !incoming {
                eprintln!(
                    "Apple trial {trial} helpers={count} setup_ms={} payload_ms={} verified_ms={ms} bytes={} mb_s={:.3}",
                    setup.as_millis(),
                    payload.as_millis(),
                    info.size,
                    rate as f64 / 1e6
                );
            }
            if let Some(sample) = rates.get_mut(round) {
                *sample = rate;
            } else if !incoming
                && let Err(err) = self.service.0.virtuals.save_apple(&info.peer_id, rates)
            {
                eprintln!("Could not save connection settings: {err}");
            }
        }
        original.context("No trial file")
    }
}

#[test]
fn fastest_available_trial_wins() {
    assert_eq!(winner(&[0, 10, 70, 93, 91, 0]).unwrap(), 8);
    assert_eq!(winner(&[8, 18, 80, 80, 78, 75]).unwrap(), 4);
    assert!(winner(&[0; 6]).is_err());
}
