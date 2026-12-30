mod common;

use std::{
    fs::{self, File},
    io::{Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use parcel_core::{Phase, Service, Transfer};
use parcel_torrent::PIECE_LEN;
use tempfile::{TempDir, tempdir};
use tokio::time::{sleep, timeout};

struct Swarm {
    a: Service,
    b: Service,
    c: Service,
    source: PathBuf,
    dir: TempDir,
}

fn pair(left: &Service, right: &Service) -> Result<()> {
    left.network().add(&right.network().invite())?;
    right.network().add(&left.network().invite())?;
    Ok(())
}

impl Swarm {
    async fn new(pieces: usize) -> Result<Self> {
        let dir = tempdir()?;
        let root = dir.path();
        let a = common::local(&root.join("a"), &root.join("out"), "Sender").await?;
        let b = common::local(&root.join("b"), &root.join("seed"), "Helper").await?;
        let c = common::local(&root.join("c"), &root.join("in"), "Receiver").await?;
        for (left, right) in [(&a, &b), (&a, &c), (&b, &c)] {
            pair(left, right)?;
        }
        let source = root.join("source");
        let mut file = File::create(&source)?;
        let mut block = vec![0; PIECE_LEN];
        for index in 0..pieces {
            block.fill((index + 1) as u8);
            file.write_all(&block)?;
        }
        file.write_all(b"partial final piece")?;
        Ok(Self {
            a,
            b,
            c,
            source,
            dir,
        })
    }

    async fn send(&self, to: &Service) -> Result<Transfer> {
        let offer = Offer::new(&self.a, to, &self.source).await?;
        to.decide(offer.incoming, true)?;
        offer.complete().await
    }

    async fn close(&self) {
        tokio::join!(self.a.close(), self.b.close(), self.c.close());
    }
}

struct Offer<'a> {
    from: &'a Service,
    to: &'a Service,
    source: &'a Path,
    outgoing: u64,
    incoming: u64,
}

impl<'a> Offer<'a> {
    async fn new(from: &'a Service, to: &'a Service, source: &'a Path) -> Result<Self> {
        let peer_id = from.network().id();
        let outgoing = from.send(&to.network().id(), File::open(source)?, "sample.mov".into())?;
        let offer = timeout(Duration::from_secs(15), async {
            loop {
                if let Some(t) = to
                    .transfers()
                    .into_iter()
                    .find(|t| t.incoming && t.peer_id == peer_id && t.phase == Phase::Offered)
                {
                    return t;
                }
                sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .with_context(|| format!("Missing offer. Sender {:?}", from.transfers()))?;
        assert_eq!(offer.bytes, 0);
        assert_eq!(offer.helper_bytes, 0);
        assert!(offer.saved_as.is_none());
        Ok(Self {
            from,
            to,
            source,
            outgoing,
            incoming: offer.id,
        })
    }

    async fn complete(self) -> Result<Transfer> {
        let (sent, received) = tokio::try_join!(
            wait(self.from, self.outgoing, Phase::Complete),
            wait(self.to, self.incoming, Phase::Complete),
        )?;
        let path = received
            .saved_as
            .as_deref()
            .context("Missing received file")?;
        let size = self.source.metadata()?.len();
        assert_eq!(sent.bytes, size);
        assert_eq!(received.bytes, size);
        assert_eq!(received.resumed_bytes, 0);
        assert_eq!(path.metadata()?.len(), size);
        let digest = |file: &Path| -> Result<_> {
            Ok(blake3::Hasher::new()
                .update_reader(File::open(file)?)?
                .finalize())
        };
        assert_eq!(digest(path)?, digest(self.source)?);
        Ok(received)
    }
}

async fn wait(service: &Service, id: u64, phase: Phase) -> Result<Transfer> {
    timeout(Duration::from_secs(60), async {
        loop {
            let t = service
                .transfers()
                .into_iter()
                .find(|t| t.id == id)
                .context("Missing transfer")?;
            if t.phase == phase {
                return Ok(t);
            }
            ensure!(!t.phase.finished(), "Expected {phase:?}, got {t:?}");
            sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .with_context(|| {
        format!(
            "Waiting for {id} to reach {phase:?}. {:?}",
            service.transfers()
        )
    })?
}

fn primary_only(t: &Transfer) {
    assert_eq!(t.helper_bytes, 0);
    assert_eq!(t.sources, 1);
}

fn combined(t: &Transfer) {
    assert!(t.helper_bytes > 0 && t.helper_bytes < t.size, "{t:?}");
    assert_eq!(t.sources, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn seeding_requires_consent_and_can_be_disabled() -> Result<()> {
    let s = Swarm::new(12).await?;
    let offer = Offer::new(&s.a, &s.b, &s.source).await?;
    assert!(s.b.set_seeding(offer.incoming, true).is_err());
    s.b.decide(offer.incoming, true)?;
    let outgoing = offer.outgoing;
    let received = offer.complete().await?;
    assert!(received.can_seed && !received.seeding);
    assert!(s.a.set_seeding(outgoing, true).is_err());
    primary_only(&s.send(&s.c).await?);

    s.b.set_seeding(received.id, true)?;
    assert!(wait(&s.b, received.id, Phase::Complete).await?.seeding);
    let declined = Offer::new(&s.a, &s.c, &s.source).await?;
    s.c.decide(declined.incoming, false)?;
    wait(&s.a, declined.outgoing, Phase::Declined).await?;
    let rejected = wait(&s.c, declined.incoming, Phase::Declined).await?;
    assert_eq!(rejected.helper_bytes, 0);
    assert_eq!(fs::read_dir(s.c.inbox())?.count(), 1);

    combined(&s.send(&s.c).await?);
    s.b.set_seeding(received.id, false)?;
    assert!(!wait(&s.b, received.id, Phase::Complete).await?.seeding);
    primary_only(&s.send(&s.c).await?);
    s.close().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_helpers_and_the_primary_contribute_to_one_file() -> Result<()> {
    let s = Swarm::new(32).await?;
    let root = s.dir.path();
    let d = common::local(&root.join("d"), &root.join("second"), "Second helper").await?;
    for other in [&s.a, &s.b, &s.c] {
        pair(&d, other)?;
    }
    let first = s.send(&s.b).await?;
    let second = s.send(&d).await?;
    s.b.set_seeding(first.id, true)?;
    d.set_seeding(second.id, true)?;
    let received = s.send(&s.c).await?;
    assert_eq!(received.sources, 3, "{received:?}");
    assert!(received.helper_bytes > PIECE_LEN as u64 && received.helper_bytes < received.size);
    tokio::join!(s.close(), d.close());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn same_name_and_length_do_not_authorize_different_content() -> Result<()> {
    let s = Swarm::new(12).await?;
    let seed = s.send(&s.b).await?;
    s.b.set_seeding(seed.id, true)?;
    let mut source = File::options().write(true).open(&s.source)?;
    source.seek(SeekFrom::End(-1))?;
    source.write_all(b"!")?;
    drop(source);
    primary_only(&s.send(&s.c).await?);
    s.close().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replacing_a_seeded_file_invalidates_the_helper() -> Result<()> {
    let s = Swarm::new(12).await?;
    let seed = s.send(&s.b).await?;
    s.b.set_seeding(seed.id, true)?;
    let path = seed.saved_as.context("Missing seed")?;
    fs::rename(&path, path.with_extension("original"))?;
    File::create(&path)?.set_len(seed.size)?;
    primary_only(&s.send(&s.c).await?);
    s.close().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn helper_requires_the_original_sender_and_mutually_saved_devices() -> Result<()> {
    let s = Swarm::new(12).await?;
    let seed = s.send(&s.b).await?;
    s.b.set_seeding(seed.id, true)?;
    let reversed = Offer::new(&s.c, &s.a, &s.source).await?;
    s.a.decide(reversed.incoming, true)?;
    primary_only(&reversed.complete().await?);

    for (device, forgotten) in [
        (&s.c, &s.b),
        (&s.b, &s.c),
        (&s.a, &s.b),
        (&s.c, &s.a),
        (&s.b, &s.a),
    ] {
        device.network().forget(&forgotten.network().id())?;
        let received = s.send(&s.c).await?;
        assert_eq!(
            (received.sources, received.helper_bytes),
            (1, 0),
            "{} forgot {}",
            device.network().name(),
            forgotten.network().name()
        );
        device.network().add(&forgotten.network().invite())?;
    }
    // Dial before forgetting the receiver so the test never depends on discovery.
    let pending = Offer::new(&s.a, &s.c, &s.source).await?;
    s.a.network().forget(&s.c.network().id())?;
    s.c.decide(pending.incoming, true)?;
    primary_only(&pending.complete().await?);
    s.close().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn primary_finishes_when_an_active_helper_disconnects() -> Result<()> {
    let s = Swarm::new(64).await?;
    let seed = s.send(&s.b).await?;
    s.b.enable_seeding(seed.id).await?;
    let offer = Offer::new(&s.a, &s.c, &s.source).await?;
    s.c.decide(offer.incoming, true)?;
    timeout(Duration::from_secs(30), async {
        loop {
            let t =
                s.c.transfers()
                    .into_iter()
                    .find(|t| t.id == offer.incoming)
                    .context("Missing receiver")?;
            ensure!(
                !t.phase.finished(),
                "Helper did not join before completion: {t:?}"
            );
            if t.helper_bytes > 0 && t.bytes < t.size {
                return s.c.set_paused(offer.incoming, true);
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .context("No helper progress")??;
    wait(&s.a, offer.outgoing, Phase::Paused).await?;
    s.b.close().await;
    s.c.set_paused(offer.incoming, false)?;
    combined(&offer.complete().await?);
    tokio::join!(s.a.close(), s.c.close());
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "three local sources with 2 GB of synthetic data, needs 8 GB free"]
async fn two_gb_private_swarm() -> Result<()> {
    let s = Swarm::new(0).await?;
    let root = s.dir.path();
    let d = common::local(&root.join("d"), &root.join("second"), "Second helper").await?;
    for other in [&s.a, &s.b, &s.c] {
        pair(&d, other)?;
    }
    let mut data = blake3::Hasher::new()
        .update(&rand::random::<[u8; 32]>())
        .finalize_xof();
    let mut block = vec![0; 1_000_000];
    let mut file = File::create(&s.source)?;
    for _ in 0..2000 {
        data.fill(&mut block);
        file.write_all(&block)?;
    }
    file.sync_all()?;
    drop(file);
    let first = s.send(&s.b).await?;
    let second = s.send(&d).await?;
    tokio::try_join!(s.b.enable_seeding(first.id), d.enable_seeding(second.id))?;
    let received = s.send(&s.c).await?;
    assert_eq!(received.sources, 3);
    assert!(received.helper_bytes > 0 && received.helper_bytes < received.size);
    let seconds = received.elapsed_ms.unwrap() as f64 / 1000.;
    println!(
        "{} verified bytes from 3 local sources in {:.3} s, {:.2} MB/s. Original {} B, helpers {} B",
        received.size,
        seconds,
        received.size as f64 / seconds / 1e6,
        received.size - received.helper_bytes,
        received.helper_bytes
    );
    tokio::join!(s.close(), d.close());
    Ok(())
}

async fn group_offer(to: &Service, recipients: usize) -> Result<u64> {
    timeout(Duration::from_secs(10), async {
        loop {
            if let Some(t) = to
                .transfers()
                .into_iter()
                .find(|t| t.phase == Phase::Offered)
            {
                assert_eq!((t.group_size, t.bytes, t.helper_bytes), (recipients, 0, 0));
                assert!(!t.seeding && t.saved_as.is_none());
                return t.id;
            }
            sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .context("Group offer missing")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn group_peers_share_verified_pieces_only_during_the_same_send() -> Result<()> {
    let s = Swarm::new(128).await?;
    s.a.set_virtual_lanes(4)?;
    let outgoing = s.a.send_many(
        &[s.b.network().id(), s.c.network().id()],
        File::open(&s.source)?,
        "sample.mov".into(),
    )?;
    let (b, c) = tokio::try_join!(group_offer(&s.b, 2), group_offer(&s.c, 2))?;
    s.b.decide(b, true)?;
    wait(&s.b, b, Phase::Transferring).await?;
    s.c.decide(c, true)?;
    let (first, second) = tokio::try_join!(
        wait(&s.b, b, Phase::Complete),
        wait(&s.c, c, Phase::Complete)
    )?;
    ensure!(
        first.helper_bytes + second.helper_bytes > 0,
        "No group pieces: {first:?}, {second:?}"
    );
    for (id, received) in outgoing.into_iter().zip([first, second]) {
        let sent = wait(&s.a, id, Phase::Complete).await?;
        assert_eq!(sent.virtual_helpers, 4);
        assert_eq!(sent.helper_bytes, received.helper_bytes);
        assert_eq!(sent.bytes, received.size);
        eprintln!(
            "{} of {} bytes from group peers",
            received.helper_bytes, received.size
        );
        assert_eq!(received.bytes, received.size);
        assert!(!received.seeding);
        let path = received.saved_as.context("Missing group file")?;
        let digest = |path: &Path| -> Result<_> {
            Ok(blake3::Hasher::new()
                .update_reader(File::open(path)?)?
                .finalize())
        };
        assert_eq!(digest(&path)?, digest(&s.source)?);
    }
    primary_only(&s.send(&s.c).await?);
    s.close().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn group_selection_is_atomic_and_inline_copies_do_not_share_a_cursor() -> Result<()> {
    let s = Swarm::new(0).await?;
    let data = vec![0x38; 351_697];
    fs::write(&s.source, &data)?;
    let b = s.b.network().id();
    let c = s.c.network().id();
    let send = |peers: &[String]| {
        s.a.send_many(peers, File::open(&s.source)?, "small.pdf".into())
    };
    assert!(send(&[]).is_err());
    assert!(send(&[b.clone(), b.clone()]).is_err());
    assert!(send(&[b.clone(), "unavailable".into()]).is_err());
    assert!(s.a.transfers().is_empty());
    let ids = send(&[b.clone(), c])?;
    let (one, two) = tokio::try_join!(group_offer(&s.b, 0), group_offer(&s.c, 0))?;
    s.b.decide(one, true)?;
    s.c.decide(two, true)?;
    for (i, (peer, offer)) in [(&s.b, one), (&s.c, two)].into_iter().enumerate() {
        let sent = wait(&s.a, ids[i], Phase::Complete).await?;
        assert_eq!(sent.peer_id, peer.network().id());
        let received = wait(peer, offer, Phase::Complete).await?;
        primary_only(&received);
        assert_eq!(fs::read(received.saved_as.unwrap())?, data);
    }
    let single = send(&[b])?;
    assert_eq!(single.len(), 1);
    let offer = group_offer(&s.b, 0).await?;
    s.b.decide(offer, false)?;
    wait(&s.a, single[0], Phase::Declined).await?;
    s.close().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn group_decline_and_cancellation_leave_other_transfers_intact() -> Result<()> {
    let s = Swarm::new(40).await?;
    let root = s.dir.path();
    let d = common::local(&root.join("d"), &root.join("third"), "Third").await?;
    let e = common::local(&root.join("e"), &root.join("fourth"), "Fourth").await?;
    for other in [&s.a, &s.b, &s.c] {
        pair(&d, other)?;
        pair(&e, other)?;
    }
    let peers = [&s.b, &s.c, &d, &e];
    let ids = peers.map(|p| p.network().id());
    let send = |list: &[String]| {
        s.a.send_many(list, File::open(&s.source)?, "sample.mov".into())
    };
    assert!(send(&[&ids[..], &ids[..1]].concat()).is_err());
    let outgoing = send(&ids)?;
    assert!(send(&ids).is_err());
    let (b, c, third, fourth) = tokio::try_join!(
        group_offer(&s.b, 4),
        group_offer(&s.c, 4),
        group_offer(&d, 4),
        group_offer(&e, 4),
    )?;
    d.decide(third, false)?;
    for (service, id) in [(&s.b, b), (&s.c, c), (&e, fourth)] {
        service.decide(id, true)?;
    }
    wait(&e, fourth, Phase::Transferring).await?;
    e.cancel(fourth)?;
    wait(&s.a, outgoing[2], Phase::Declined).await?;
    wait(&s.a, outgoing[3], Phase::Cancelled).await?;
    assert!(wait(&d, third, Phase::Declined).await?.saved_as.is_none());
    assert!(wait(&e, fourth, Phase::Cancelled).await?.saved_as.is_none());
    for (i, (peer, id)) in [(&s.b, b), (&s.c, c)].into_iter().enumerate() {
        let sent = wait(&s.a, outgoing[i], Phase::Complete).await?;
        let received = wait(peer, id, Phase::Complete).await?;
        assert_eq!(sent.helper_bytes, received.helper_bytes);
        assert_eq!(received.bytes, s.source.metadata()?.len());
    }
    tokio::join!(s.close(), d.close(), e.close());
    Ok(())
}

#[cfg(target_vendor = "apple")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn group_folder_preserves_members_and_per_device_extraction() -> Result<()> {
    use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};
    let s = Swarm::new(0).await?;
    let mut archive = ZipWriter::new(tempfile::tempfile()?);
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    archive.add_directory("Film/", options)?;
    archive.start_file("Film/movie.mp4", options)?;
    let bytes = vec![0x53; 9 * PIECE_LEN];
    archive.write_all(&bytes)?;
    archive.start_file("Film/subtitles.srt", options)?;
    archive.write_all(b"captions")?;
    let file = archive.finish()?;
    s.b.enable_folder_extraction();
    let peers = [s.b.network().id(), s.c.network().id()];
    assert!(
        s.a.send_folder_many(&peers, file.try_clone()?, "Film".into())
            .is_err()
    );
    let ids = s.a.send_folder_many(&peers, file, "Film.zip".into())?;
    let (b, c) = tokio::try_join!(group_offer(&s.b, 2), group_offer(&s.c, 2))?;
    s.b.decide(b, true)?;
    s.c.decide(c, true)?;
    let first = wait(&s.b, b, Phase::Complete).await?;
    assert!(first.folder);
    let root = first.saved_as.context("Missing extracted folder")?;
    assert_eq!(fs::read(root.join("subtitles.srt"))?, b"captions");
    assert!(fs::read(root.join("movie.mp4"))? == bytes);
    let second = wait(&s.c, c, Phase::Complete).await?;
    assert!(!second.folder);
    let path = second.saved_as.context("Missing ZIP")?;
    assert_eq!(zip::ZipArchive::new(File::open(path)?)?.len(), 3);
    for id in ids {
        assert!(wait(&s.a, id, Phase::Complete).await?.folder);
    }
    s.close().await;
    Ok(())
}
