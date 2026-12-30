use std::{
    fs::File,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, ensure};
use futures_util::{StreamExt, stream::FuturesUnordered};
use iroh::{
    EndpointId, Signature,
    endpoint::{Connection, RecvStream, SendStream},
};
use parcel_torrent::{self as wire, Torrent};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, BufReader, BufWriter},
    sync::{OnceCell, OwnedSemaphorePermit},
    time::timeout,
};
use tokio_util::sync::CancellationToken;

use crate::{NetworkMode, Phase, Service, activity::Activity, control::Control, received::Stamp};

pub const MIN_SIZE: u64 = 8 << 20;
pub const MAX_HELPERS: usize = 3;
const MAX_SEEDS: usize = 8;
const MAX_GRANTS: usize = 128;
const LIFETIME: u64 = 180;

pub(super) struct Seed {
    author: EndpointId,
    digest: [u8; 32],
    meta: OnceCell<Torrent>,
    pub stop: CancellationToken,
}

pub struct Helper {
    pub conn: Connection,
    pub tx: SendStream,
    pub rx: RecvStream,
    pub permit: OwnedSemaphorePermit,
}

fn now() -> Result<u64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())
}

// A grant is valid only for this file, helper and authenticated recipient.
fn message(issued: u64, helper: EndpointId, recipient: EndpointId, digest: &[u8; 32]) -> Vec<u8> {
    let mut msg = b"parcel/seed/v1\0".to_vec();
    msg.extend_from_slice(&issued.to_be_bytes());
    msg.extend_from_slice(helper.as_bytes());
    msg.extend_from_slice(recipient.as_bytes());
    msg.extend_from_slice(digest);
    msg
}

fn tag(issued: u64, helper: EndpointId, digest: &[u8; 32]) -> [u8; 16] {
    let mut h = blake3::Hasher::new_keyed(digest);
    h.update(b"parcel/seed-hint/v1\0");
    h.update(&issued.to_be_bytes());
    h.update(helper.as_bytes());
    h.finalize().as_bytes()[..16].try_into().unwrap()
}

impl Service {
    fn saved(&self, id: EndpointId) -> bool {
        let id = id.to_string();
        self.network().peers().iter().any(|p| p.saved && p.id == id)
    }

    fn partners(&self, primary: EndpointId) -> Vec<EndpointId> {
        if !self.saved(primary) {
            return vec![];
        }
        self.network()
            .peers()
            .into_iter()
            .filter(|p| p.saved)
            .filter_map(|p| p.id.parse().ok())
            .filter(|id| *id != primary)
            .take(MAX_GRANTS)
            .collect()
    }

    pub(super) fn can_swarm(&self, peer: EndpointId, size: u64) -> bool {
        size >= MIN_SIZE
            && self.network().mode() != NetworkMode::InternetOnly
            && !self.partners(peer).is_empty()
    }

    pub(super) fn stop_seed(&self, id: u64) {
        if let Some(seed) = self.0.seeds.lock().remove(&id) {
            seed.stop.cancel();
        }
    }

    pub fn set_seeding(&self, id: u64, enabled: bool) -> Result<()> {
        let job = self.job(id)?;
        let mut info = job.info.lock();
        ensure!(
            info.incoming && info.phase == Phase::Complete && info.can_seed,
            "Only received files of at least 8 MiB can be shared"
        );
        if !enabled {
            self.stop_seed(id);
            info.seeding = false;
            return Ok(());
        }
        let path = info.saved_as.as_deref().context("File unavailable")?;
        ensure!(
            job.stamp.lock().as_ref() == Some(&Stamp::read(path)?),
            "File changed since delivery"
        );
        let author = info.peer_id.parse()?;
        ensure!(
            self.saved(author),
            "Save the original sender as a device first"
        );
        let digest = *job.digest.get().context("Verify the file before sharing")?;
        let mut seeds = self.0.seeds.lock();
        if !seeds.contains_key(&id) {
            ensure!(seeds.len() < MAX_SEEDS, "Stop sharing another file first");
            seeds.insert(
                id,
                Arc::new(Seed {
                    author,
                    digest,
                    meta: OnceCell::new(),
                    stop: CancellationToken::new(),
                }),
            );
        }
        info.seeding = true;
        Ok(())
    }

    pub async fn enable_seeding(&self, id: u64) -> Result<()> {
        let job = self.job(id)?;
        let path = self.received_path(id)?;
        let name = {
            let info = job.info.lock();
            ensure!(
                info.can_seed,
                "Only received files of at least 8 MiB can be shared"
            );
            ensure!(
                self.saved(info.peer_id.parse()?),
                "Save the original sender as a device first"
            );
            info.file.clone()
        };
        let _slot = self
            .0
            .workers
            .clone()
            .try_acquire_owned()
            .context("All workers are busy")?;
        let (meta, digest) = wire::prepare(Arc::new(File::open(path)?), name).await?;
        ensure!(
            job.digest.get_or_init(|| digest) == &digest,
            "File changed since delivery"
        );
        self.set_seeding(id, true)?;
        if let Some(seed) = self.0.seeds.lock().get(&id) {
            let _ = seed.meta.set(meta);
        }
        Ok(())
    }

    pub(super) async fn write_grants(
        &self,
        tx: &mut SendStream,
        recipient: EndpointId,
        digest: &[u8; 32],
    ) -> Result<()> {
        let issued = now()?;
        let partners = self.partners(recipient);
        let key = self.network().endpoint.secret_key();
        let mut bytes = Vec::with_capacity(9 + 80 * partners.len());
        bytes.extend_from_slice(&issued.to_be_bytes());
        bytes.push(partners.len() as u8);
        for helper in partners {
            bytes.extend_from_slice(&tag(issued, helper, digest));
            bytes.extend_from_slice(
                &key.sign(&message(issued, helper, recipient, digest))
                    .to_bytes(),
            );
        }
        tx.write_all(&bytes).await?;
        Ok(())
    }

    pub(super) async fn read_helpers(
        &self,
        rx: &mut RecvStream,
        author: EndpointId,
        digest: &[u8; 32],
    ) -> Result<Vec<Helper>> {
        let issued = rx.read_u64().await?;
        let n = usize::from(rx.read_u8().await?);
        ensure!(n <= MAX_GRANTS, "Too many grants");
        let mut grants = std::collections::HashMap::new();
        for _ in 0..n {
            let mut hint = [0; 16];
            let mut sig = [0; 64];
            rx.read_exact(&mut hint).await?;
            rx.read_exact(&mut sig).await?;
            grants.insert(hint, sig);
        }
        let recipient = self.network().endpoint.id();
        let mut probes = FuturesUnordered::new();
        for helper in self.partners(author) {
            let Some(sig) = grants.remove(&tag(issued, helper, digest)) else {
                continue;
            };
            if author
                .verify(
                    &message(issued, helper, recipient, digest),
                    &Signature::from_bytes(&sig),
                )
                .is_err()
            {
                continue;
            }
            probes.push(self.probe(helper, issued, sig));
            if probes.len() >= MAX_HELPERS * 2 {
                break;
            }
        }
        let mut helpers = Vec::new();
        let deadline = tokio::time::sleep(Duration::from_millis(
            if self.network().mode() == NetworkMode::LocalOnly {
                500
            } else {
                1500
            },
        ));
        tokio::pin!(deadline);
        while !probes.is_empty() && helpers.len() < MAX_HELPERS {
            tokio::select! {
                _ = &mut deadline => break,
                Some(result) = probes.next() => {
                    let Ok(helper) = result else {continue};
                    if helpers.is_empty() {
                        let until=tokio::time::Instant::now() + Duration::from_millis(200);
                        if until < deadline.deadline() {deadline.as_mut().reset(until);}
                    }
                    helpers.push(helper);
                },
            }
        }
        Ok(helpers)
    }

    async fn probe(&self, helper: EndpointId, issued: u64, sig: [u8; 64]) -> Result<Helper> {
        let conn = self.network().dial(&helper.to_string()).await?;
        ensure!(
            self.network()
                .prefer_direct(&conn, Duration::from_millis(750))
                .await,
            "No direct path to helper"
        );
        let (mut tx, mut rx) = conn.open_bi().await?;
        let mut header = [0; 74];
        header[2..10].copy_from_slice(&issued.to_be_bytes());
        header[10..].copy_from_slice(&sig);
        tx.write_all(&header).await?;
        ensure!(
            rx.read_u8().await? == 1 && self.saved(helper),
            "Helper unavailable"
        );
        let permit = self.0.workers.clone().try_acquire_owned()?;
        Ok(Helper {
            conn,
            tx,
            rx,
            permit,
        })
    }

    pub(super) async fn serve_helper(
        &self,
        conn: &Connection,
        mut tx: SendStream,
        mut rx: RecvStream,
    ) -> Result<()> {
        let requester = conn.remote_id();
        ensure!(
            self.network().mode() != NetworkMode::InternetOnly && self.saved(requester),
            "Unpaired peer"
        );
        let (issued, signature) = timeout(Duration::from_secs(5), async {
            let issued = rx.read_u64().await?;
            let mut signature = [0; 64];
            rx.read_exact(&mut signature).await?;
            anyhow::Ok((issued, Signature::from_bytes(&signature)))
        })
        .await??;
        ensure!(issued.abs_diff(now()?) <= LIFETIME, "Expired grant");
        let own = self.network().endpoint.id();
        let (id, seed) = self
            .0
            .seeds
            .lock()
            .iter()
            .find_map(|(&id, seed)| {
                seed.author
                    .verify(&message(issued, own, requester, &seed.digest), &signature)
                    .ok()
                    .map(|()| (id, seed.clone()))
            })
            .context("No matching grant")?;
        ensure!(self.saved(seed.author), "Unpaired sender");
        let _upload = self.0.outgoing.clone().try_acquire_owned()?;
        let _slot = self.0.workers.clone().try_acquire_owned()?;
        let path = self.received_path(id)?;
        let file = Arc::new(File::open(&path)?);
        ensure!(self.received_path(id)? == path, "Changed file");
        tx.write_u8(1).await?;
        let upload = async {
            let meta = seed
                .meta
                .get_or_try_init(|| async {
                    let (meta, digest) = wire::prepare(file.clone(), "seed".into()).await?;
                    ensure!(digest == seed.digest, "Changed file");
                    anyhow::Ok(meta)
                })
                .await?;
            let active = Activity::new();
            let mut r = BufReader::new(active.observe(rx));
            let mut w = BufWriter::with_capacity(128 << 10, active.observe(tx));
            let control = Control::default();
            control
                .run_lane(&active, Duration::from_secs(60), Some(conn), async {
                    wire::serve_requests(&mut r, &mut w, meta, file, wire::MAX_WINDOW, |_| Ok(()))
                        .await?;
                    w.shutdown().await?;
                    anyhow::Ok(())
                })
                .await
        };
        let mut check = tokio::time::interval(Duration::from_secs(1));
        tokio::pin!(upload);
        loop {
            tokio::select! {
                biased;
                _ = seed.stop.cancelled() => return Ok(()),
                _ = conn.closed() => return Ok(()),
                result = &mut upload => return result,
                _ = check.tick() => {
                    ensure!(self.saved(requester) && self.saved(seed.author),"Device forgotten");
                    self.received_path(id)?;
                }
            }
        }
    }
}

mod live;
pub(crate) use live::{BATCH, LIVE_REQUEST, Live, LivePeer};
