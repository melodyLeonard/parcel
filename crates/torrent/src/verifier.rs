use std::{
    fs::File,
    sync::{Arc, Mutex},
    time::SystemTime,
};

use anyhow::Result;
use tokio::{
    sync::watch,
    task::{JoinHandle, spawn_blocking},
};

use crate::{PIECE_LEN, Torrent, storage, verify};

const BATCH: usize = 4 * PIECE_LEN;

#[derive(PartialEq)]
struct Stamp {
    modified: SystemTime,
    #[cfg(unix)]
    changed: (i64, i64),
}

fn stamp(file: &File, length: u64) -> Option<Stamp> {
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    let meta = file.metadata().ok()?;
    if meta.len() != length || !meta.is_file() {
        return None;
    }
    Some(Stamp {
        modified: meta.modified().ok()?,
        #[cfg(unix)]
        changed: (meta.ctime(), meta.ctime_nsec()),
    })
}

#[derive(Clone, Copy, Default)]
struct Ready {
    bytes: u64,
    finishing: bool,
}

struct State {
    bits: Vec<u8>,
    count: u32,
    next: u32,
    stamp: Option<Stamp>,
    ready: watch::Sender<Ready>,
    task: JoinHandle<Option<[u8; 32]>>,
}

impl State {
    fn advance(&mut self, file: &File, length: u64) {
        while self.next < self.count
            && self.bits[self.next as usize / 8] & (1 << (self.next % 8)) != 0
        {
            self.next += 1;
        }
        if self.next == self.count {
            self.stamp = stamp(file, length);
        }
        let bytes = length.min(self.next as u64 * PIECE_LEN as u64);
        self.ready.send_replace(Ready {
            bytes,
            finishing: false,
        });
    }
}

/// Only use for a private destination with exclusive access until commit.
#[derive(Clone)]
pub struct Verifier {
    file: Arc<File>,
    length: u64,
    state: Arc<Mutex<Option<State>>>,
}

impl Verifier {
    pub fn new(file: Arc<File>, torrent: &Torrent, skip: &[u8]) -> Self {
        let length = torrent.len();
        let count = torrent.piece_count();
        let n = (count as usize).div_ceil(8);
        let state = if length >= 8 << 20 && (skip.is_empty() || skip.len() == n) {
            let (ready, progress) = watch::channel(Ready::default());
            let mut state = State {
                bits: if skip.is_empty() {
                    vec![0; n]
                } else {
                    skip.to_vec()
                },
                count,
                next: 0,
                stamp: None,
                ready,
                task: tokio::spawn(readback(file.clone(), length, progress)),
            };
            state.advance(&file, length);
            Some(state)
        } else {
            None
        };
        Self {
            file,
            length,
            state: Arc::new(Mutex::new(state)),
        }
    }

    pub fn written(&self, index: u32) {
        let mut guard = self.state.lock().unwrap();
        let Some(state) = guard.as_mut() else { return };
        let bit = 1 << (index % 8);
        let slot = index as usize / 8;
        if index >= state.count || state.bits[slot] & bit != 0 {
            *guard = None;
            return;
        }
        state.bits[slot] |= bit;
        state.advance(&self.file, self.length);
    }

    async fn checked_digest(&self) -> Option<[u8; 32]> {
        let state = self.state.lock().unwrap().take()?;
        let before = state.stamp?;
        state.ready.send_replace(Ready {
            bytes: self.length,
            finishing: true,
        });
        let digest = state.task.await.ok()??;
        (stamp(&self.file, self.length)? == before).then_some(digest)
    }

    pub async fn finish(self, expected: [u8; 32]) -> Result<()> {
        if self.checked_digest().await == Some(expected) {
            return Ok(());
        }
        verify(self.file, expected).await
    }
}

async fn readback(
    file: Arc<File>,
    length: u64,
    mut progress: watch::Receiver<Ready>,
) -> Option<[u8; 32]> {
    let mut offset = 0;
    let mut digest = blake3::Hasher::new();
    let mut buf = Vec::new();
    while offset < length {
        progress.has_changed().ok()?;
        let ready = *progress.borrow_and_update();
        let n = (length - offset).min(BATCH as u64);
        if offset + n <= ready.bytes {
            let source = file.clone();
            (buf, digest) = spawn_blocking(move || {
                buf.resize(n as usize, 0);
                storage::read(&source, &mut buf, offset).ok()?;
                if ready.finishing && n == BATCH as u64 {
                    storage::hash_tail(&mut digest, &buf);
                } else {
                    digest.update(&buf);
                }
                Some((buf, digest))
            })
            .await
            .ok()??;
            offset += n;
        }
        // Consume at most one batch per wake while transfers may be paused.
        if offset < length && !ready.finishing {
            progress.changed().await.ok()?;
        }
    }
    Some(digest.finalize().into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prepare;
    use std::{io::Write, time::Duration};
    use tempfile::tempfile;
    use tokio::time::timeout;

    async fn sample() -> Result<(Arc<File>, Torrent, [u8; 32])> {
        let mut f = tempfile()?;
        for i in 0..8 {
            f.write_all(&vec![i; PIECE_LEN])?;
        }
        f.write_all(b"last")?;
        let file = Arc::new(f);
        let (meta, digest) = prepare(file.clone(), "sample".into()).await?;
        Ok((file, meta, digest))
    }

    #[tokio::test]
    async fn out_of_order_and_resumed_pieces_match_whole_file() -> Result<()> {
        let (file, meta, expected) = sample().await?;
        let check = Verifier::new(file.clone(), &meta, &[0b0010_1111, 0]);
        for i in [8, 6, 4, 7] {
            check.clone().written(i);
        }
        assert_eq!(check.checked_digest().await, Some(expected));
        let check = Verifier::new(file, &meta, &[255, 1]);
        assert_eq!(check.checked_digest().await, Some(expected));
        Ok(())
    }

    #[tokio::test]
    async fn late_change_invalidates_the_incremental_result() -> Result<()> {
        let (file, meta, expected) = sample().await?;
        let check = Verifier::new(file.clone(), &meta, &[]);
        for i in 0..meta.piece_count() {
            check.written(i);
        }
        let second = Verifier::new(file.clone(), &meta, &[255, 1]);
        storage::write(&file, b"changed", 0)?;
        file.set_modified(SystemTime::UNIX_EPOCH)?;
        assert!(check.checked_digest().await.is_none());
        assert!(second.finish(expected).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn missing_duplicate_or_invalid_reports_require_full_verification() -> Result<()> {
        let (file, meta, expected) = sample().await?;
        for reports in [&[0, 2][..], &[1, 1], &[u32::MAX]] {
            let check = Verifier::new(file.clone(), &meta, &[]);
            for &i in reports {
                check.written(i);
            }
            check.finish(expected).await?;
        }
        let check = Verifier::new(file.clone(), &meta, &[255, 1]);
        assert!(check.finish([0; 32]).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn drop_stops_an_incomplete_readback() -> Result<()> {
        let (file, meta, _) = sample().await?;
        let check = Verifier::new(file.clone(), &meta, &[15, 0]);
        tokio::task::yield_now().await;
        drop(check);
        timeout(Duration::from_secs(2), async {
            while Arc::strong_count(&file) > 1 {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        Ok(())
    }
}
