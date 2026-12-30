use std::{
    fs::File,
    io,
    sync::{Arc, LazyLock},
};

use anyhow::{Result, ensure};
use rayon::{ThreadPool, ThreadPoolBuilder, prelude::*};
use sha1::{Digest, Sha1};
use tokio::{sync::oneshot, task::spawn_blocking};

use crate::{PIECE_LEN, piece_count};

const BATCH: usize = 4;
const THREAD_LIMIT: usize = if cfg!(any(target_os = "ios", target_os = "android")) {
    4
} else {
    8
};

static POOL: LazyLock<Option<ThreadPool>> = LazyLock::new(|| {
    let cpus = std::thread::available_parallelism().ok()?.get();
    if cpus < 2 {
        return None;
    }
    ThreadPoolBuilder::new()
        .num_threads(cpus.min(THREAD_LIMIT))
        .build()
        .ok()
});

type Scan = (u64, Vec<u8>, [u8; 32]);

pub async fn scan(file: Arc<File>, collect_pieces: bool) -> Result<Scan> {
    let (tx, rx) = oneshot::channel();
    spawn_blocking(move || {
        let result = scan_file(&file, collect_pieces, || tx.is_closed());
        let _ = tx.send(result);
    });
    rx.await?
}

fn scan_file(file: &File, collect_pieces: bool, cancelled: impl Fn() -> bool) -> Result<Scan> {
    let meta = file.metadata()?;
    ensure!(meta.is_file(), "Expected a regular file");
    let length = meta.len();
    let count = piece_count(length)?;
    let pool = if length >= 8 << 20 {
        POOL.as_ref()
    } else {
        None
    };
    let batch = if pool.is_some() { BATCH } else { 1 };
    let mut hashes = vec![0; if collect_pieces { count * 20 } else { 0 }];
    let mut digest = blake3::Hasher::new();
    let size = PIECE_LEN * batch;
    let mut pieces = hashes.chunks_mut(batch * 20);
    let mut buf = vec![0; length.min(size as u64) as usize];
    let mut next = vec![0; if pool.is_some() { size } else { 0 }];
    if pool.is_some() {
        ensure!(!cancelled(), "Cancelled");
        read(file, &mut buf, 0)?;
    }
    for index in (0..count).step_by(batch) {
        ensure!(!cancelled(), "Cancelled");
        let offset = index as u64 * PIECE_LEN as u64;
        let len = (length - offset).min(size as u64) as usize;
        let data = &mut buf[..len];
        let out = pieces.next().unwrap_or_default();
        if let Some(pool) = pool {
            // Read the next batch while hashing the current one in file order.
            let start = offset + len as u64;
            let n = (length - start).min(size as u64) as usize;
            pool.install(|| {
                rayon::join(
                    || read(file, &mut next[..n], start),
                    || hash_batch(data, &mut digest, out),
                )
                .0
            })?;
            std::mem::swap(&mut buf, &mut next);
        } else {
            read(file, data, offset)?;
            digest.update(data);
            if !out.is_empty() {
                out.copy_from_slice(&Sha1::digest(&*data));
            }
        }
    }
    ensure!(file.metadata()?.len() == length, "File size changed");
    Ok((length, hashes, digest.finalize().into()))
}

pub(super) fn hash_tail(digest: &mut blake3::Hasher, bytes: &[u8]) {
    if let Some(pool) = POOL.as_ref() {
        pool.install(|| digest.update_rayon(bytes));
    } else {
        digest.update(bytes);
    }
}

fn hash_batch(data: &[u8], digest: &mut blake3::Hasher, pieces: &mut [u8]) {
    if pieces.is_empty() {
        digest.update_rayon(data);
        return;
    }
    rayon::join(
        || digest.update_rayon(data),
        || {
            pieces
                .par_chunks_mut(20)
                .zip(data.par_chunks(PIECE_LEN))
                .for_each(|(hash, piece)| hash.copy_from_slice(&Sha1::digest(piece)));
        },
    );
}

#[cfg(unix)]
pub fn read(file: &File, buf: &mut [u8], offset: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(file, buf, offset)
}

#[cfg(unix)]
pub fn write(file: &File, buf: &[u8], offset: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::write_all_at(file, buf, offset)
}

#[cfg(windows)]
pub fn read(file: &File, buf: &mut [u8], offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    fill(buf.len(), io::ErrorKind::UnexpectedEof, |done| {
        file.seek_read(&mut buf[done..], offset + done as u64)
    })
}

#[cfg(windows)]
pub fn write(file: &File, buf: &[u8], offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    fill(buf.len(), io::ErrorKind::WriteZero, |done| {
        file.seek_write(&buf[done..], offset + done as u64)
    })
}

#[cfg(windows)]
fn fill(
    len: usize,
    short: io::ErrorKind,
    mut op: impl FnMut(usize) -> io::Result<usize>,
) -> io::Result<()> {
    let mut done = 0;
    while done < len {
        match op(done) {
            Ok(0) => return Err(short.into()),
            Ok(n) => done += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}
