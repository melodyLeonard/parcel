use std::{collections::VecDeque, fs::File, sync::Arc};

use anyhow::{Context, Result, bail, ensure};
use bytes::BufMut;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::mpsc,
    task::spawn_blocking,
};

use crate::{Torrent, offset, storage};

const HELLO: &[u8; 20] = b"\x13BitTorrent protocol";
const UNCHOKE: u8 = 1;
const INTERESTED: u8 = 2;
const NOT_INTERESTED: u8 = 3;
const HAVE: u8 = 4;
const BITFIELD: u8 = 5;
const REQUEST: u8 = 6;
const PIECE: u8 = 7;
const BLOCK: usize = 16 * 1024;
const PIECE_HEADER: usize = 13;
pub const MAX_WINDOW: usize = 16;

#[derive(Debug, PartialEq, Eq)]
pub enum Progress {
    Block(usize),
    Verified(u32),
}

fn pieces_only(mut callback: impl FnMut(u32) -> Result<()>) -> impl FnMut(Progress) -> Result<()> {
    move |event| match event {
        Progress::Block(_) => Ok(()),
        Progress::Verified(index) => callback(index),
    }
}

async fn header(r: &mut (impl AsyncRead + Unpin)) -> Result<(u8, usize)> {
    loop {
        let len = r.read_u32().await?;
        if len != 0 {
            return Ok((r.read_u8().await?, (len - 1) as usize));
        }
    }
}

async fn send_hello(
    w: &mut (impl AsyncWrite + Unpin),
    torrent: &Torrent,
    local: [u8; 20],
) -> Result<()> {
    let mut hello = [0; 68];
    hello[..20].copy_from_slice(HELLO);
    hello[28..48].copy_from_slice(&torrent.info_hash());
    hello[48..].copy_from_slice(&local);
    w.write_all(&hello).await?;
    Ok(())
}

async fn read_hello(
    r: &mut (impl AsyncRead + Unpin),
    torrent: &Torrent,
    local: [u8; 20],
) -> Result<()> {
    let mut hello = [0; 68];
    r.read_exact(&mut hello).await?;
    ensure!(&hello[..20] == HELLO, "Invalid peer handshake");
    ensure!(hello[28..48] == torrent.info_hash(), "Wrong torrent");
    ensure!(hello[48..] != local, "Loopback peer ID");
    Ok(())
}

fn bitfield(torrent: &Torrent) -> Vec<u8> {
    let count = torrent.piece_count() as usize;
    let mut bits = vec![0xff; count.div_ceil(8)];
    if let Some(last) = bits.last_mut() {
        *last <<= (8 - count % 8) % 8;
    }
    bits
}

pub async fn upload_handshake(
    r: &mut (impl AsyncRead + Unpin),
    w: &mut (impl AsyncWrite + Unpin),
    torrent: &Torrent,
    peer_id: [u8; 20],
) -> Result<()> {
    read_hello(r, torrent, peer_id).await?;
    send_hello(w, torrent, peer_id).await?;
    let bits = bitfield(torrent);
    w.write_u32(1 + bits.len() as u32).await?;
    w.write_u8(BITFIELD).await?;
    w.write_all(&bits).await?;
    w.flush().await?;
    ensure!(
        header(r).await? == (INTERESTED, 0),
        "Expected interested peer"
    );
    w.write_all(&[0, 0, 0, 1, UNCHOKE]).await?;
    w.flush().await?;
    Ok(())
}

pub async fn download_handshake(
    r: &mut (impl AsyncRead + Unpin),
    w: &mut (impl AsyncWrite + Unpin),
    torrent: &Torrent,
    peer_id: [u8; 20],
) -> Result<()> {
    send_hello(w, torrent, peer_id).await?;
    w.flush().await?;
    read_hello(r, torrent, peer_id).await?;
    let bits = bitfield(torrent);
    ensure!(
        header(r).await? == (BITFIELD, bits.len()),
        "Invalid bitfield length"
    );
    let mut remote = vec![0; bits.len()];
    r.read_exact(&mut remote).await?;
    ensure!(bits == remote, "Incomplete seed");
    w.write_all(&[0, 0, 0, 1, INTERESTED]).await?;
    w.flush().await?;
    ensure!(header(r).await? == (UNCHOKE, 0), "Peer did not unchoke");
    Ok(())
}

async fn next_request(r: &mut (impl AsyncRead + Unpin), torrent: &Torrent) -> Result<Option<u32>> {
    let mut message = header(r).await?;
    if message == (HAVE, 4) {
        torrent.piece_len(r.read_u32().await?)?;
        message = header(r).await?;
    }
    if message == (NOT_INTERESTED, 0) {
        return Ok(None);
    }
    ensure!(message == (REQUEST, 12), "Invalid request frame");
    Ok(Some(r.read_u32().await?))
}

async fn check_range(r: &mut (impl AsyncRead + Unpin), begin: usize, size: usize) -> Result<()> {
    ensure!(
        r.read_u32().await? as usize == begin && r.read_u32().await? as usize == size,
        "Invalid block range"
    );
    Ok(())
}

pub async fn upload_piece(
    r: &mut (impl AsyncRead + Unpin),
    w: &mut (impl AsyncWrite + Unpin),
    torrent: &Torrent,
    file: Arc<File>,
) -> Result<Option<u32>> {
    let Some(index) = next_request(r, torrent).await? else {
        return Ok(None);
    };
    send_piece(r, w, torrent, file, index, |_| Ok(())).await?;
    Ok(Some(index))
}

async fn send_piece(
    r: &mut (impl AsyncRead + Unpin),
    w: &mut (impl AsyncWrite + Unpin),
    torrent: &Torrent,
    file: Arc<File>,
    index: u32,
    mut progress: impl FnMut(Progress) -> Result<()>,
) -> Result<()> {
    let length = torrent.piece_len(index)?;
    check_range(r, 0, BLOCK.min(length)).await?;
    let meta = torrent.clone();
    let mut buf = spawn_blocking(move || -> Result<_> {
        let mut buf = vec![0; PIECE_HEADER + length];
        let data = &mut buf[PIECE_HEADER..];
        storage::read(&file, data, offset(index))?;
        meta.check_piece(index, data)?;
        Ok(buf)
    })
    .await??;

    for begin in (0..length).step_by(BLOCK) {
        let size = BLOCK.min(length - begin);
        if begin != 0 {
            ensure!(
                header(r).await? == (REQUEST, 12),
                "Expected a block request"
            );
            ensure!(r.read_u32().await? == index, "Piece index changed");
            check_range(r, begin, size).await?;
        }
        // Reuse the tail of the previous block for the next header.
        let frame = &mut buf[begin..begin + PIECE_HEADER + size];
        let mut head = &mut frame[..PIECE_HEADER];
        head.put_u32(9 + size as u32);
        head.put_u8(PIECE);
        head.put_u32(index);
        head.put_u32(begin as u32);
        w.write_all(frame).await?;
        progress(Progress::Block(size))?;
    }
    w.flush().await?;
    Ok(())
}

pub async fn serve_requests(
    r: &mut (impl AsyncRead + Unpin),
    w: &mut (impl AsyncWrite + Unpin),
    torrent: &Torrent,
    file: Arc<File>,
    limit: usize,
    confirmed: impl FnMut(u32) -> Result<()>,
) -> Result<()> {
    serve_requests_with_progress(r, w, torrent, file, limit, pieces_only(confirmed)).await
}

pub async fn serve_requests_with_progress(
    r: &mut (impl AsyncRead + Unpin),
    w: &mut (impl AsyncWrite + Unpin),
    torrent: &Torrent,
    file: Arc<File>,
    limit: usize,
    progress: impl FnMut(Progress) -> Result<()>,
) -> Result<()> {
    serve::<false>(r, w, torrent, file, limit, |_| true, progress).await
}

pub async fn serve_rotated(
    r: &mut (impl AsyncRead + Unpin),
    w: &mut (impl AsyncWrite + Unpin),
    torrent: &Torrent,
    file: Arc<File>,
    limit: usize,
    progress: impl FnMut(Progress) -> Result<()>,
) -> Result<()> {
    serve::<true>(r, w, torrent, file, limit, |_| true, progress).await
}

pub async fn serve_available(
    r: &mut (impl AsyncRead + Unpin),
    w: &mut (impl AsyncWrite + Unpin),
    torrent: &Torrent,
    file: Arc<File>,
    limit: usize,
    allow: impl FnMut(u32) -> bool,
) -> Result<()> {
    serve::<false>(r, w, torrent, file, limit, allow, |_| Ok(())).await
}

async fn serve<const ROTATED: bool>(
    r: &mut (impl AsyncRead + Unpin),
    w: &mut (impl AsyncWrite + Unpin),
    torrent: &Torrent,
    file: Arc<File>,
    limit: usize,
    mut allow: impl FnMut(u32) -> bool,
    mut progress: impl FnMut(Progress) -> Result<()>,
) -> Result<()> {
    let limit = limit.clamp(1, MAX_WINDOW);
    let mut pending = VecDeque::with_capacity(limit);
    let mut origin = (!ROTATED).then_some(0);
    let mut last = None;
    loop {
        match header(r).await? {
            (REQUEST, 12) => {
                ensure!(pending.len() < limit, "Too many outstanding requests");
                let index = r.read_u32().await?;
                ensure!(index < torrent.piece_count(), "Invalid piece index");
                // Group downloads can start mid-file and wrap once to piece zero.
                let rank = index.wrapping_sub(*origin.get_or_insert(index));
                ensure!(
                    last.is_none_or(|previous| rank > previous),
                    "Repeated or unordered request"
                );
                ensure!(allow(index), "Unverified piece");
                send_piece(r, w, torrent, file.clone(), index, &mut progress).await?;
                pending.push_back(index);
                last = Some(rank);
            }
            (HAVE, 4) => {
                let index = r.read_u32().await?;
                ensure!(
                    pending.pop_front() == Some(index),
                    "Unexpected piece confirmation"
                );
                progress(Progress::Verified(index))?;
            }
            (NOT_INTERESTED, 0) => {
                ensure!(pending.is_empty(), "Missing piece confirmation");
                return Ok(());
            }
            _ => bail!("Invalid request frame"),
        }
    }
}

pub async fn download_piece(
    r: &mut (impl AsyncRead + Unpin),
    w: &mut (impl AsyncWrite + Unpin),
    torrent: &Torrent,
    file: Arc<File>,
    index: u32,
) -> Result<()> {
    tokio::try_join!(
        send_request(w, torrent, index),
        read_piece(r, torrent, file, index, |_| Ok(()))
    )?;
    have(w, index).await
}

async fn send_request(
    w: &mut (impl AsyncWrite + Unpin),
    torrent: &Torrent,
    index: u32,
) -> Result<()> {
    let length = torrent.piece_len(index)?;
    let mut requests = Vec::with_capacity(length.div_ceil(BLOCK) * 17);
    for begin in (0..length).step_by(BLOCK) {
        requests.put_u32(13);
        requests.put_u8(REQUEST);
        requests.put_u32(index);
        requests.put_u32(begin as u32);
        requests.put_u32(BLOCK.min(length - begin) as u32);
    }
    w.write_all(&requests).await?;
    w.flush().await?;
    Ok(())
}

async fn read_piece(
    r: &mut (impl AsyncRead + Unpin),
    torrent: &Torrent,
    file: Arc<File>,
    index: u32,
    mut progress: impl FnMut(Progress) -> Result<()>,
) -> Result<()> {
    let mut data = vec![0; torrent.piece_len(index)?];
    for (block, dst) in data.chunks_mut(BLOCK).enumerate() {
        ensure!(
            header(r).await? == (PIECE, 8 + dst.len()),
            "Invalid piece frame"
        );
        ensure!(r.read_u32().await? == index, "Wrong piece index");
        ensure!(
            r.read_u32().await? as usize == block * BLOCK,
            "Wrong block position"
        );
        r.read_exact(dst).await?;
        progress(Progress::Block(dst.len()))?;
    }
    let meta = torrent.clone();
    spawn_blocking(move || -> Result<()> {
        meta.check_piece(index, &data)?;
        storage::write(&file, &data, offset(index))?;
        Ok(())
    })
    .await??;
    Ok(())
}

async fn have(w: &mut (impl AsyncWrite + Unpin), index: u32) -> Result<()> {
    let mut have = [0, 0, 0, 5, HAVE, 0, 0, 0, 0];
    have[5..].copy_from_slice(&index.to_be_bytes());
    w.write_all(&have).await?;
    Ok(())
}

pub async fn request_pieces(
    r: &mut (impl AsyncRead + Unpin),
    w: &mut (impl AsyncWrite + Unpin),
    torrent: &Torrent,
    file: Arc<File>,
    indices: impl Iterator<Item = u32>,
    window: impl FnMut() -> usize,
    written: impl FnMut(u32) -> Result<()>,
) -> Result<()> {
    request_pieces_with_progress(r, w, torrent, file, indices, window, pieces_only(written)).await
}

pub async fn request_pieces_with_progress(
    r: &mut (impl AsyncRead + Unpin),
    w: &mut (impl AsyncWrite + Unpin),
    torrent: &Torrent,
    file: Arc<File>,
    indices: impl Iterator<Item = u32>,
    mut window: impl FnMut() -> usize,
    mut progress: impl FnMut(Progress) -> Result<()>,
) -> Result<()> {
    // Queue indices only. Read concurrently so small duplex buffers cannot deadlock.
    let (requested, mut requests) = mpsc::channel(MAX_WINDOW);
    let (completed, mut completions) = mpsc::channel(MAX_WINDOW);
    let issue = async {
        let mut indices = indices.fuse();
        let mut outstanding = 0;
        loop {
            let capacity = window().clamp(1, MAX_WINDOW);
            while outstanding < capacity {
                let Some(index) = indices.next() else { break };
                requested.send(index).await?;
                send_request(w, torrent, index).await?;
                outstanding += 1;
            }
            if outstanding == 0 {
                drop(requested);
                return finish(w).await;
            }
            let index = completions.recv().await.context("Piece reader stopped")?;
            have(w, index).await?;
            w.flush().await?;
            outstanding -= 1;
        }
    };
    let receive = async {
        while let Some(index) = requests.recv().await {
            read_piece(r, torrent, file.clone(), index, &mut progress).await?;
            progress(Progress::Verified(index))?;
            completed.send(index).await?;
        }
        anyhow::Ok(())
    };
    tokio::try_join!(issue, receive)?;
    Ok(())
}

pub async fn finish(w: &mut (impl AsyncWrite + Unpin)) -> Result<()> {
    w.write_all(&[0, 0, 0, 1, NOT_INTERESTED]).await?;
    w.flush().await?;
    Ok(())
}
