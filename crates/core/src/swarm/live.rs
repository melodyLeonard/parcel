use std::{
    fs::File,
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use iroh::{
    EndpointId, Signature,
    endpoint::{Connection, RecvStream, SendStream},
};
use parcel_network::{Network, NetworkMode};
use parcel_torrent::{self as wire, Torrent};
use parking_lot::Mutex;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, BufReader, BufWriter},
    sync::{OwnedSemaphorePermit, mpsc, oneshot, watch},
    time::timeout,
};
use tokio_util::task::AbortOnDropHandle;

use super::{LIFETIME, MAX_HELPERS, now};
use crate::{Job, Service, activity::Activity};

pub(crate) const LIVE_REQUEST: u16 = 0xfffb;
pub(crate) const BATCH: usize = 64;

pub(crate) struct Grant {
    helper: EndpointId,
    issued: u64,
    signature: Signature,
}

fn message(
    group: &[u8; 16],
    issued: u64,
    helper: EndpointId,
    recipient: EndpointId,
    digest: &[u8; 32],
) -> Vec<u8> {
    let mut bytes = b"parcel/live/v1\0".to_vec();
    bytes.extend_from_slice(group);
    bytes.extend_from_slice(&issued.to_be_bytes());
    bytes.extend_from_slice(helper.as_bytes());
    bytes.extend_from_slice(recipient.as_bytes());
    bytes.extend_from_slice(digest);
    bytes
}

pub(crate) struct LivePeer {
    pub conn: Connection,
    _worker: OwnedSemaphorePermit,
    _finished: Option<oneshot::Sender<()>>,
}

impl Drop for LivePeer {
    fn drop(&mut self) {
        self.conn.close(0u32.into(), b"finished");
    }
}

pub(crate) struct Live {
    group: [u8; 16],
    author: EndpointId,
    digest: [u8; 32],
    start: u32,
    claimed: Vec<AtomicU8>,
    verified: Mutex<Vec<u32>>,
    changes: watch::Sender<()>,
    limit: usize,
    members: Mutex<Vec<EndpointId>>,
    tx: mpsc::Sender<LivePeer>,
    rx: Mutex<Option<mpsc::Receiver<LivePeer>>>,
    _probes: Vec<AbortOnDropHandle<()>>,
}

impl Service {
    pub(crate) async fn write_live_grants(
        &self,
        tx: &mut SendStream,
        group: [u8; 16],
        recipient: EndpointId,
        helpers: &[EndpointId],
        digest: &[u8; 32],
    ) -> Result<()> {
        ensure!(helpers.len() <= MAX_HELPERS, "Too many live helpers");
        let issued = now()?;
        let key = self.network().endpoint.secret_key();
        let mut bytes = Vec::with_capacity(9 + helpers.len() * 96);
        bytes.extend_from_slice(&issued.to_be_bytes());
        bytes.push(helpers.len() as u8);
        for &helper in helpers {
            let data = message(&group, issued, helper, recipient, digest);
            bytes.extend_from_slice(helper.as_bytes());
            bytes.extend_from_slice(&key.sign(&data).to_bytes());
        }
        tx.write_all(&bytes).await?;
        Ok(())
    }

    pub(crate) async fn read_live_grants(
        &self,
        rx: &mut RecvStream,
        group: [u8; 16],
        author: EndpointId,
        digest: &[u8; 32],
    ) -> Result<Vec<Grant>> {
        let recipient = self.network().endpoint.id();
        let issued = rx.read_u64().await?;
        let count = usize::from(rx.read_u8().await?);
        ensure!(count <= MAX_HELPERS, "Too many live helpers");
        let mut grants = Vec::with_capacity(count);
        for _ in 0..count {
            let mut key = [0; 32];
            let mut proof = [0; 64];
            rx.read_exact(&mut key).await?;
            rx.read_exact(&mut proof).await?;
            let Ok(helper) = EndpointId::from_bytes(&key) else {
                continue;
            };
            let signature = Signature::from_bytes(&proof);
            let data = message(&group, issued, helper, recipient, digest);
            if helper != recipient
                && helper != author
                && issued.abs_diff(now()?) <= LIFETIME
                && author.verify(&data, &signature).is_ok()
                && !grants.iter().any(|g: &Grant| g.helper == helper)
            {
                grants.push(Grant {
                    helper,
                    issued,
                    signature,
                });
            }
        }
        Ok(grants)
    }

    pub(crate) fn join_live(
        &self,
        job: &Arc<Job>,
        author: EndpointId,
        group: [u8; 16],
        grants: Vec<Grant>,
        digest: &[u8; 32],
        meta: &Torrent,
    ) -> Arc<Live> {
        let (tx, rx) = mpsc::channel(MAX_HELPERS);
        let members: Vec<_> = grants.iter().map(|g| g.helper).collect();
        let pieces = meta.piece_count();
        let start = [0, pieces / 2, pieces / 4, 3 * pieces / 4][members.len()];
        let mut probes = Vec::new();
        for grant in grants {
            let net = self.network().clone();
            let workers = self.0.workers.clone();
            let send = tx.clone();
            probes.push(AbortOnDropHandle::new(tokio::spawn(async move {
                let attempt = async {
                    if let Ok(conn) = dial(&net, &grant).await {
                        return Ok(conn);
                    }
                    // The prior recipient may still be processing its manifest.
                    tokio::time::sleep(Duration::from_millis(120)).await;
                    dial(&net, &grant).await
                };
                if let Ok(Ok(conn)) = timeout(Duration::from_secs(8), attempt).await
                    && let Ok(worker) = workers.try_acquire_owned()
                {
                    let _ = send.try_send(LivePeer {
                        conn,
                        _worker: worker,
                        _finished: None,
                    });
                }
            })));
        }
        let (id, group_size) = {
            let info = job.info.lock();
            (info.id, info.group_size)
        };
        let live = Arc::new(Live {
            group,
            author,
            digest: *digest,
            start,
            claimed: (0..pieces.div_ceil(8)).map(|_| AtomicU8::new(0)).collect(),
            verified: Mutex::default(),
            changes: watch::Sender::default(),
            limit: group_size.saturating_sub(1).min(MAX_HELPERS),
            members: Mutex::new(members),
            tx,
            rx: Mutex::new(Some(rx)),
            _probes: probes,
        });
        let mut active = self.0.live.lock();
        active.retain(|_, session| session.strong_count() > 0);
        active.insert(id, Arc::downgrade(&live));
        live
    }

    pub(crate) async fn serve_live(
        &self,
        conn: &Connection,
        mut tx: SendStream,
        mut rx: RecvStream,
    ) -> Result<()> {
        let net = self.network();
        ensure!(
            net.mode() != NetworkMode::InternetOnly && !net.usb_only(),
            "Live sharing disabled"
        );
        let (issued, signature) = timeout(Duration::from_secs(4), async {
            let issued = rx.read_u64().await?;
            let mut proof = [0; 64];
            rx.read_exact(&mut proof).await?;
            anyhow::Ok((issued, Signature::from_bytes(&proof)))
        })
        .await??;
        ensure!(issued.abs_diff(now()?) <= LIFETIME, "Expired grant");
        let helper = net.endpoint.id();
        let recipient = conn.remote_id();
        let live = self
            .0
            .live
            .lock()
            .values()
            .filter_map(|weak| weak.upgrade())
            .find(|live| {
                let data = message(&live.group, issued, helper, recipient, &live.digest);
                recipient != helper
                    && live.author != recipient
                    && live.author.verify(&data, &signature).is_ok()
            })
            .context("No active group grant")?;
        let worker = self.0.workers.clone().try_acquire_owned()?;
        {
            let mut members = live.members.lock();
            ensure!(
                members.len() < live.limit && !members.contains(&recipient),
                "Duplicate helper"
            );
            members.push(recipient);
        }
        let (finished, wait) = oneshot::channel();
        live.tx
            .try_send(LivePeer {
                conn: conn.clone(),
                _worker: worker,
                _finished: Some(finished),
            })
            .map_err(|_| anyhow::anyhow!("Live transfer closed"))?;
        drop(live);
        tx.write_u8(1).await?;
        tx.finish()?;
        tokio::select! {
            _ = wait => {}
            _ = conn.closed() => {}
        }
        Ok(())
    }
}

async fn dial(net: &Network, grant: &Grant) -> Result<Connection> {
    ensure!(
        net.mode() != NetworkMode::InternetOnly && !net.usb_only(),
        "Live sharing disabled"
    );
    let id = grant.helper.to_string();
    let conn = if net.mode() == NetworkMode::Automatic
        && !net.direct_only()
        && !net.peers().iter().any(|p| p.id == id)
    {
        net.endpoint
            .connect(grant.helper, parcel_network::ALPN)
            .await?
    } else {
        net.dial(&id).await?
    };
    ensure!(
        conn.remote_id() == grant.helper && net.prefer_direct(&conn, Duration::from_secs(2)).await,
        "No direct peer path"
    );
    let (mut tx, mut rx) = conn.open_bi().await?;
    tx.write_u16(LIVE_REQUEST).await?;
    tx.write_u64(grant.issued).await?;
    tx.write_all(&grant.signature.to_bytes()).await?;
    tx.finish()?;
    ensure!(rx.read_u8().await? == 1, "Live helper unavailable");
    Ok(conn)
}

impl Live {
    pub fn peers(&self) -> mpsc::Receiver<LivePeer> {
        self.rx
            .lock()
            .take()
            .expect("one worker plan per group transfer")
    }

    pub fn rotate(&self, index: u32, count: u32) -> u32 {
        (index + self.start) % count
    }

    pub fn claim(&self, index: u32) -> bool {
        let bit = 1 << (index % 8);
        self.claimed[index as usize / 8].fetch_or(bit, Ordering::Relaxed) & bit == 0
    }

    pub fn published(&self, index: u32) {
        self.verified.lock().push(index);
        self.changes.send_replace(());
    }

    pub async fn publish(
        &self,
        conn: &Connection,
        meta: &Torrent,
        file: Arc<File>,
        activity: &Activity,
    ) -> Result<()> {
        let (tx, rx) = conn.open_bi().await?;
        let mut tx = BufWriter::with_capacity(128 << 10, activity.observe(tx));
        let mut rx = BufReader::new(activity.observe(rx));
        let mut changes = self.changes.subscribe();
        let mut start = 0;
        loop {
            let batch = {
                let verified = self.verified.lock();
                verified[start..verified.len().min(start + BATCH)].to_vec()
            };
            if batch.is_empty() {
                changes.changed().await?;
                continue;
            }
            start += batch.len();
            tx.write_u8(batch.len() as u8).await?;
            for &index in &batch {
                tx.write_u32(index).await?;
            }
            tx.flush().await?;
            wire::serve_available(&mut rx, &mut tx, meta, file.clone(), 2, |i| {
                batch.contains(&i)
            })
            .await?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grant_binds_sender_group_recipient_helper_file_and_time() {
        let sender = iroh::SecretKey::generate();
        let a = iroh::SecretKey::generate().public();
        let b = iroh::SecretKey::generate().public();
        let data = message(&[4; 16], 1, a, b, &[9; 32]);
        let signature = sender.sign(&data);
        sender.public().verify(&data, &signature).unwrap();
        assert!(a.verify(&data, &signature).is_err());
        for different in [
            message(&[5; 16], 1, a, b, &[9; 32]),
            message(&[4; 16], 2, a, b, &[9; 32]),
            message(&[4; 16], 1, b, a, &[9; 32]),
            message(&[4; 16], 1, a, b, &[8; 32]),
        ] {
            assert!(sender.public().verify(&different, &signature).is_err());
        }
    }

    #[tokio::test]
    async fn live_upload_rejects_replay_expiry_extra_members_and_unpublished_pieces() -> Result<()>
    {
        let root = tempfile::tempdir()?;
        let state = root.path().join("helper");
        let net = Network::loopback(&state, "Helper").await?;
        let a = Network::loopback(&root.path().join("a"), "Recipient A").await?;
        let b = Network::loopback(&root.path().join("b"), "Recipient B").await?;
        a.add(&net.invite())?;
        b.add(&net.invite())?;
        let helper = net.endpoint.id();
        let service =
            Service::from_network(&state, Some(&root.path().join("downloads")), &[], net).await?;
        let author = iroh::SecretKey::generate();
        let file = Arc::new(tempfile::tempfile()?);
        file.set_len(super::super::MIN_SIZE)?;
        let (meta, digest) = wire::prepare(file.clone(), "private.bin".into()).await?;
        let job = service.track(
            author.public().to_string(),
            "Sender".into(),
            meta.name().into(),
            meta.len(),
            Some(oneshot::channel().0),
            crate::Payload::Group {
                count: 2,
                folder: false,
            },
        );
        let live = service.join_live(&job, author.public(), [1; 16], vec![], &digest, &meta);
        let mut peers = live.peers();
        let grant = |net: &Network, group: u8, issued: u64| Grant {
            helper,
            issued,
            signature: author.sign(&message(
                &[group; 16],
                issued,
                helper,
                net.endpoint.id(),
                &digest,
            )),
        };
        let issued = now()?;
        let valid = grant(&a, 1, issued);
        let exercise = async {
            assert!(dial(&a, &grant(&a, 2, issued)).await.is_err());
            assert!(
                dial(&a, &grant(&a, 1, issued - LIFETIME - 1))
                    .await
                    .is_err()
            );
            assert!(dial(&b, &valid).await.is_err());
            assert!(peers.try_recv().is_err());
            let receiver = dial(&a, &valid).await?;
            let peer = peers.recv().await.context("Missing authorized helper")?;
            assert!(dial(&a, &valid).await.is_err());
            assert!(dial(&b, &grant(&b, 1, issued)).await.is_err());
            assert!(peers.try_recv().is_err());
            let activity = Activity::new();
            let upload = live.publish(&peer.conn, &meta, file, &activity);
            tokio::pin!(upload);
            assert!(
                timeout(Duration::from_millis(15), &mut upload)
                    .await
                    .is_err()
            );
            live.published(1);
            let request = async {
                let (mut tx, mut rx) = receiver.accept_bi().await?;
                assert_eq!(rx.read_u8().await?, 1);
                assert_eq!(rx.read_u32().await?, 1);
                wire::download_piece(&mut rx, &mut tx, &meta, Arc::new(tempfile::tempfile()?), 0)
                    .await
            };
            tokio::select! {
                result = &mut upload => assert_eq!(result.unwrap_err().to_string(), "Unverified piece"),
                result = request => panic!("unpublished request completed: {result:?}"),
            }
            anyhow::Ok(())
        };
        timeout(Duration::from_secs(10), exercise).await??;
        tokio::join!(service.close(), a.close(), b.close());
        Ok(())
    }
}
