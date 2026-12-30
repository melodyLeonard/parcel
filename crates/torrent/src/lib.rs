#![forbid(unsafe_code)]

mod storage;
mod verifier;
mod wire;

use std::{fs::File, sync::Arc};

use anyhow::{Context, Result, ensure};
use bendy::serde::{Deserializer, to_bytes};
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};

pub use storage::read as read_exact_at;
pub use verifier::Verifier;
pub use wire::{
    MAX_WINDOW, Progress, download_handshake, download_piece, finish, request_pieces,
    request_pieces_with_progress, serve_available, serve_requests, serve_requests_with_progress,
    serve_rotated, upload_handshake, upload_piece,
};

pub const PIECE_LEN: usize = 1 << 20;
const MAX_PIECES: u64 = 1 << 20;
pub const MAX_TORRENT_SIZE: usize = MAX_PIECES as usize * 20 + 512;
const PREFIX: &[u8] = b"d4:info";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Info<'a> {
    length: u64,
    name: &'a str,
    #[serde(rename = "piece length")]
    piece_length: usize,
    #[serde(with = "serde_bytes")]
    pieces: &'a [u8],
    private: bool,
}

#[derive(Clone)]
pub struct Torrent {
    bytes: Bytes,
    info_hash: [u8; 20],
    name: Arc<str>,
    len: u64,
    pieces: Bytes,
}

impl Torrent {
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        ensure!(bytes.len() <= MAX_TORRENT_SIZE, "Torrent is too large");
        Self::decode(Bytes::copy_from_slice(bytes))
    }

    fn decode(bytes: Bytes) -> Result<Self> {
        let raw = bytes
            .strip_prefix(PREFIX)
            .and_then(|b| b.strip_suffix(b"e"))
            .context("Expected a trackerless, single-file torrent")?;
        let info: Info<'_> = Deserializer::from_bytes(raw)
            .with_forbid_trailing_bytes(true)
            .deserialize()?;
        validate_name(info.name)?;
        ensure!(info.private, "Torrent must be private");
        ensure!(info.piece_length == PIECE_LEN, "Unexpected piece size");
        let count = piece_count(info.length)?;
        ensure!(info.pieces.len() == count * 20, "Invalid piece hash count");

        Ok(Self {
            info_hash: Sha1::digest(raw).into(),
            name: info.name.into(),
            len: info.length,
            pieces: bytes.slice_ref(info.pieces),
            bytes,
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }
    pub fn len(&self) -> u64 {
        self.len
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }
    pub fn info_hash(&self) -> [u8; 20] {
        self.info_hash
    }
    pub fn piece_count(&self) -> u32 {
        (self.pieces.len() / 20) as u32
    }

    pub fn piece_len(&self, index: u32) -> Result<usize> {
        ensure!(index < self.piece_count(), "Invalid piece index");
        Ok((self.len - offset(index)).min(PIECE_LEN as u64) as usize)
    }

    pub fn check_piece(&self, index: u32, piece: &[u8]) -> Result<()> {
        ensure!(piece.len() == self.piece_len(index)?, "Wrong piece length");
        let start = index as usize * 20;
        ensure!(
            Sha1::digest(piece)[..] == self.pieces[start..start + 20],
            "Piece {index} failed verification"
        );
        Ok(())
    }
}

fn piece_count(len: u64) -> Result<usize> {
    let count = len.div_ceil(PIECE_LEN as u64);
    ensure!(count <= MAX_PIECES, "File exceeds 1 TiB");
    Ok(count as usize)
}

fn offset(index: u32) -> u64 {
    u64::from(index) * PIECE_LEN as u64
}

pub fn validate_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name.len() <= 255
            && !name.ends_with(['.', ' '])
            && !name.contains(['<', '>', ':', '"', '/', '\\', '|', '?', '*'])
            && !name.chars().any(|c| c.is_control()
                || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')),
        "Invalid file name"
    );
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    ensure!(
        !matches!(
            stem.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
        ) && !matches!(
            stem.strip_prefix("COM")
                .or_else(|| stem.strip_prefix("LPT")),
            Some("0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³")
        ),
        "Reserved file name"
    );
    Ok(())
}

pub async fn prepare(file: Arc<File>, name: String) -> Result<(Torrent, [u8; 32])> {
    validate_name(&name)?;
    let (length, pieces, digest) = storage::scan(file, true).await?;
    let info = Info {
        length,
        name: &name,
        piece_length: PIECE_LEN,
        pieces: &pieces,
        private: true,
    };
    let mut bytes = Vec::with_capacity(pieces.len() + 512);
    bytes.extend_from_slice(PREFIX);
    bytes.extend_from_slice(&to_bytes(&info)?);
    bytes.push(b'e');
    Ok((Torrent::decode(bytes.into())?, digest))
}

pub async fn verify(file: Arc<File>, expected: [u8; 32]) -> Result<()> {
    let (_, _, digest) = storage::scan(file, false).await?;
    ensure!(digest == expected, "File failed verification");
    Ok(())
}
