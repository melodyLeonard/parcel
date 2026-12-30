use std::{
    fs::File,
    io::{Read, Seek, Write},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
#[path = "../../../tests/support/link.rs"]
mod link;
use parcel_torrent::{PIECE_LEN, Torrent, prepare, request_pieces, serve_requests};
use tempfile::tempfile;
use tokio::{
    io::{AsyncWriteExt, BufReader, BufWriter, duplex, split},
    time::{Instant, timeout},
};

const ONE_WAY: Duration = Duration::from_millis(50);
const CHUNK: usize = 128 << 10;
const SIZE: usize = 64 << 20;

async fn measure(source: &Arc<File>, torrent: &Torrent, window: usize) -> Result<Duration> {
    let destination = Arc::new(tempfile()?);
    destination.set_len(torrent.len())?;
    let (seed, left) = duplex(CHUNK);
    let (peer, right) = duplex(CHUNK);
    let (sr, sw) = split(seed);
    let mut sr = BufReader::new(sr);
    let mut sw = BufWriter::with_capacity(CHUNK, sw);
    let (pr, mut pw) = split(peer);
    let mut pr = BufReader::with_capacity(CHUNK, pr);
    let (lr, lw) = split(left);
    let (rr, rw) = split(right);
    let mut confirmed = 0;
    let mut written = 0;
    let upload = async {
        serve_requests(&mut sr, &mut sw, torrent, source.clone(), window, |index| {
            assert_eq!(index, confirmed);
            confirmed += 1;
            Ok(())
        })
        .await?;
        sw.shutdown().await?;
        anyhow::Ok(())
    };
    let download = async {
        request_pieces(
            &mut pr,
            &mut pw,
            torrent,
            destination.clone(),
            0..torrent.piece_count(),
            || window,
            |index| {
                assert_eq!(index, written);
                written += 1;
                Ok(())
            },
        )
        .await?;
        pw.shutdown().await?;
        anyhow::Ok(())
    };
    let start = Instant::now();
    timeout(Duration::from_secs(45), async {
        tokio::try_join!(
            upload,
            download,
            link::delayed(lr, rw, ONE_WAY),
            link::delayed(rr, lw, ONE_WAY)
        )
    })
    .await
    .context("Data channel stalled")??;
    let elapsed = start.elapsed();

    assert_eq!(written, torrent.piece_count());
    assert_eq!(confirmed, written);
    assert_eq!(destination.metadata()?.len(), torrent.len());
    let mut original = source.as_ref();
    let mut received = destination.as_ref();
    original.rewind()?;
    received.rewind()?;
    let (mut a, mut b) = (vec![0; PIECE_LEN], vec![0; PIECE_LEN]);
    for index in 0..torrent.piece_count() {
        original.read_exact(&mut a)?;
        received.read_exact(&mut b)?;
        ensure!(a == b, "Piece {index} differs");
    }
    println!(
        "100 ms RTT, window {window}, {:.3} s, {:.2} MiB/s",
        elapsed.as_secs_f64(),
        SIZE as f64 / (1 << 20) as f64 / elapsed.as_secs_f64()
    );
    Ok(elapsed)
}

#[tokio::test]
#[ignore = "64 MiB per run, simulated 100 ms RTT, run in release mode"]
async fn single_stream_request_window() -> Result<()> {
    let mut source = tempfile()?;
    let mut data = vec![0; PIECE_LEN];
    for index in 0..SIZE / PIECE_LEN {
        blake3::Hasher::new()
            .update(&index.to_le_bytes())
            .finalize_xof()
            .fill(&mut data);
        source.write_all(&data)?;
    }
    source.sync_all()?;
    let source = Arc::new(source);
    let (torrent, _) = prepare(source.clone(), "sample.bin".into()).await?;
    let serial = measure(&source, &torrent, 1).await?;
    let pipelined = measure(&source, &torrent, 16).await?;
    println!(
        "{:.2}× faster",
        serial.as_secs_f64() / pipelined.as_secs_f64()
    );
    assert!(serial >= ONE_WAY * 2 * torrent.piece_count());
    assert!(pipelined * 2 < serial, "Request window failed to hide RTT");
    Ok(())
}
