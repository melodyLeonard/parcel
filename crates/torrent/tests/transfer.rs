use std::{cell::Cell, fs::File, io::Write, sync::Arc, time::Duration};

use anyhow::Result;
use bytes::BufMut;
use parcel_torrent::{
    MAX_WINDOW, PIECE_LEN, Progress, Torrent, download_handshake, download_piece, finish, prepare,
    request_pieces, request_pieces_with_progress, serve_requests, serve_requests_with_progress,
    upload_handshake, upload_piece, validate_name, verify,
};
use tempfile::tempfile;
use tokio::{
    io::{AsyncReadExt, duplex, sink, split},
    time::timeout,
};

fn file(data: &[u8]) -> Arc<File> {
    let mut file = tempfile().unwrap();
    file.write_all(data).unwrap();
    file.into()
}

#[tokio::test]
async fn known_info_hash_and_canonical_metainfo() -> Result<()> {
    let (torrent, digest) = prepare(file(b"abc"), "a.bin".into()).await?;
    let expected = [
        b"d4:infod6:lengthi3e4:name5:a.bin12:piece lengthi1048576e6:pieces20:".as_slice(),
        b"\xa9\x99\x3e\x36\x47\x06\x81\x6a\xba\x3e\x25\x71\x78\x50\xc2\x6c\x9c\xd0\xd8\x9d",
        b"7:privatei1eee",
    ]
    .concat();
    assert_eq!(torrent.as_bytes(), expected);
    assert_eq!(
        torrent.info_hash(),
        [
            87, 209, 140, 206, 95, 242, 95, 83, 127, 104, 209, 165, 72, 247, 248, 79, 216, 26, 99,
            52
        ]
    );
    assert_eq!(digest, *blake3::hash(b"abc").as_bytes());
    assert_eq!(Torrent::parse(&expected)?.name(), "a.bin");
    assert!(verify(file(b"abd"), digest).await.is_err());
    for short in 0..expected.len() {
        assert!(Torrent::parse(&expected[..short]).is_err());
    }
    Ok(())
}

#[test]
fn rejects_invalid_metadata_and_names() {
    for name in [
        "",
        "..",
        "C:file",
        "a/b",
        r"..\b",
        "NUL.txt",
        "com1",
        "LPT³.dat",
        "bad\0",
        "x\u{202e}exe",
        "name.",
    ] {
        assert!(validate_name(name).is_err(), "accepted {name:?}");
    }
    assert!(validate_name("L'été (1).mp4").is_ok());
    for (length, name, private, suffix) in [
        ("1", "abc", 1, ""),
        ("000", "abc", 1, ""),
        ("0", "abc", 0, ""),
        ("0", "abc", 1, "e"),
        ("0", "../", 1, ""),
        ("18446744073709551615", "abc", 1, ""),
    ] {
        let bytes = format!(
            "d4:infod6:lengthi{length}e4:name3:{name}12:piece lengthi1048576e6:pieces0:7:privatei{private}eee{suffix}"
        );
        assert!(
            Torrent::parse(bytes.as_bytes()).is_err(),
            "accepted {bytes}"
        );
    }
}

async fn transfer(
    torrent: &Torrent,
    source: &Arc<File>,
    dest: &Arc<File>,
    order: &[u32],
) -> Result<()> {
    let (seed, peer) = duplex(379);
    let (mut sr, mut sw) = split(seed);
    let (mut pr, mut pw) = split(peer);
    let send = async {
        upload_handshake(&mut sr, &mut sw, torrent, [0; 20]).await?;
        for &index in order {
            assert_eq!(
                upload_piece(&mut sr, &mut sw, torrent, source.clone()).await?,
                Some(index)
            );
        }
        assert_eq!(
            upload_piece(&mut sr, &mut sw, torrent, source.clone()).await?,
            None
        );
        anyhow::Ok(())
    };
    let receive = async {
        download_handshake(&mut pr, &mut pw, torrent, [1; 20]).await?;
        for &index in order {
            download_piece(&mut pr, &mut pw, torrent, dest.clone(), index).await?;
        }
        finish(&mut pw).await
    };
    timeout(Duration::from_secs(15), async {
        tokio::try_join!(send, receive)
    })
    .await??;
    Ok(())
}

#[tokio::test]
async fn parallel_out_of_order_pieces_over_fragmented_streams() -> Result<()> {
    let mut data = vec![0; PIECE_LEN * 3 + 16_385];
    for (n, byte) in data.iter_mut().enumerate() {
        *byte = (n % 251) as u8;
    }
    let source = file(&data);
    let dest = file(&[]);
    let (torrent, digest) = prepare(source.clone(), "电影.mp4".into()).await?;
    assert_eq!(torrent.piece_count(), 4);
    assert_eq!(torrent.piece_len(3)?, 16_385);
    assert!(torrent.piece_len(4).is_err());
    tokio::try_join!(
        transfer(&torrent, &source, &dest, &[2, 0]),
        transfer(&torrent, &source, &dest, &[3, 1])
    )?;
    verify(dest, digest).await
}

#[tokio::test]
async fn shrinking_window_drains_before_refilling_on_a_fragmented_stream() -> Result<()> {
    let mut data = vec![0; 7 * PIECE_LEN + 16_385];
    for (i, piece) in data.chunks_mut(PIECE_LEN).enumerate() {
        piece.fill(i as u8 + 1);
    }
    let src = file(&data);
    let dest = file(&[]);
    let (torrent, digest) = prepare(src.clone(), "sample.mp4".into()).await?;
    let (seed, peer) = duplex(379);
    let (mut sr, mut sw) = split(seed);
    let (mut pr, mut pw) = split(peer);
    let issued = Cell::new(0);
    let mut trace = vec![];
    let mut confirmed = vec![];
    let mut written = vec![];
    let upload = serve_requests(&mut sr, &mut sw, &torrent, src, 4, |index| {
        confirmed.push(index);
        Ok(())
    });
    let download = request_pieces(
        &mut pr,
        &mut pw,
        &torrent,
        dest.clone(),
        (0..torrent.piece_count()).inspect(|_| issued.set(issued.get() + 1)),
        || {
            trace.push(issued.get());
            match trace.len() {
                1 => 3,
                2..=4 => 1,
                _ => 4,
            }
        },
        |index| {
            written.push(index);
            Ok(())
        },
    );
    timeout(Duration::from_secs(15), async {
        tokio::try_join!(upload, download)
    })
    .await??;
    assert!(trace.starts_with(&[0, 3, 3, 3, 4, 8]), "{trace:?}");
    assert_eq!(written, (0..8).collect::<Vec<_>>());
    assert_eq!(confirmed, written);
    verify(dest, digest).await
}

fn requests(index: u32, length: usize) -> Vec<u8> {
    let mut frames = vec![];
    for begin in (0..length).step_by(16_384) {
        frames.put_u32(13);
        frames.put_u8(6);
        frames.put_u32(index);
        frames.put_u32(begin as u32);
        frames.put_u32((length - begin).min(16_384) as u32);
    }
    frames
}

#[tokio::test]
async fn block_progress_counts_only_payload_on_both_ends() -> Result<()> {
    for size in [351_697, PIECE_LEN * 2 + 351_697] {
        let data = vec![0x42; size];
        let source = file(&data);
        let dest = file(&[]);
        let (torrent, digest) = prepare(source.clone(), "document.pdf".into()).await?;
        let (seed, peer) = duplex(4096);
        let (mut sr, mut sw) = split(seed);
        let (mut pr, mut pw) = split(peer);
        let (mut sent, mut received) = (vec![], vec![]);
        let upload = serve_requests_with_progress(&mut sr, &mut sw, &torrent, source, 4, |event| {
            sent.push(event);
            Ok(())
        });
        let download = request_pieces_with_progress(
            &mut pr,
            &mut pw,
            &torrent,
            dest.clone(),
            0..torrent.piece_count(),
            || 4,
            |event| {
                received.push(event);
                Ok(())
            },
        );
        timeout(Duration::from_secs(5), async {
            tokio::try_join!(upload, download)
        })
        .await??;
        for events in [sent, received] {
            let mut blocks = data.chunks(16_384);
            let (mut pending, mut verified) = (0usize, 0u32);
            for event in events {
                match event {
                    Progress::Block(bytes) => {
                        assert_eq!(bytes, blocks.next().unwrap().len());
                        pending += bytes;
                    }
                    Progress::Verified(index) => {
                        assert_eq!(index, verified);
                        pending = pending.checked_sub(torrent.piece_len(index)?).unwrap();
                        verified += 1;
                    }
                }
            }
            assert!(blocks.next().is_none());
            assert_eq!(pending, 0);
            assert_eq!(verified, torrent.piece_count());
        }
        verify(dest, digest).await?;
    }
    Ok(())
}

#[tokio::test]
async fn unacknowledged_or_corrupt_blocks_never_become_verified() -> Result<()> {
    let source = file(&vec![42; 16_385]);
    let (torrent, _) = prepare(source.clone(), "sample.bin".into()).await?;
    let mut input = requests(0, 16_385);
    finish(&mut input).await?;
    let mut response = vec![];
    let mut sent = vec![];
    let result = serve_requests_with_progress(
        &mut input.as_slice(),
        &mut response,
        &torrent,
        source,
        1,
        |event| {
            sent.push(event);
            Ok(())
        },
    )
    .await;
    assert!(result.is_err());
    assert_eq!(sent, [Progress::Block(16_384), Progress::Block(1)]);
    *response.last_mut().unwrap() ^= 1;
    let mut received = vec![];
    let result = request_pieces_with_progress(
        &mut response.as_slice(),
        &mut sink(),
        &torrent,
        file(&[]),
        0..1,
        || 1,
        |event| {
            received.push(event);
            Ok(())
        },
    )
    .await;
    assert!(result.is_err());
    assert_eq!(sent, received);
    Ok(())
}

#[tokio::test]
async fn sender_rejects_invalid_confirmations_and_excess_requests() -> Result<()> {
    let src = file(&vec![0x42; PIECE_LEN + 3]);
    let (torrent, _) = prepare(src.clone(), "sample.bin".into()).await?;
    let first = &requests(0, PIECE_LEN)[..];
    let last = &requests(1, 3)[..];
    let have0: &[u8] = &[0, 0, 0, 5, 4, 0, 0, 0, 0];
    let have1: &[u8] = &[0, 0, 0, 5, 4, 0, 0, 0, 1];
    let end: &[u8] = &[0, 0, 0, 1, 3];
    let unexpected = "Unexpected piece confirmation";
    for (limit, frames, error, expected) in [
        (2, vec![have0, end], unexpected, vec![]),
        (2, vec![first, last, have1, have0, end], unexpected, vec![]),
        (2, vec![last, have1, have1, end], unexpected, vec![1]),
        (2, vec![last, end], "Missing piece confirmation", vec![]),
        (
            1,
            vec![first, last, have0, have1, end],
            "Too many outstanding requests",
            vec![],
        ),
        (
            2,
            vec![last, have1, last, have1, end],
            "Repeated or unordered request",
            vec![1],
        ),
    ] {
        let mut confirmed = vec![];
        let input = frames.concat();
        let result = serve_requests(
            &mut input.as_slice(),
            &mut sink(),
            &torrent,
            src.clone(),
            limit,
            |index| {
                confirmed.push(index);
                Ok(())
            },
        )
        .await;
        assert_eq!(result.unwrap_err().to_string(), error);
        assert_eq!(confirmed, expected);
    }
    Ok(())
}

#[tokio::test]
async fn window_one_interoperates_with_legacy_peers_in_both_directions() -> Result<()> {
    let src = file(&vec![0x57; PIECE_LEN + 1]);
    let (torrent, digest) = prepare(src.clone(), "legacy.bin".into()).await?;
    for legacy_sender in [true, false] {
        let dest = file(&[]);
        let (seed, peer) = duplex(379);
        let (mut sr, mut sw) = split(seed);
        let (mut pr, mut pw) = split(peer);
        let upload = async {
            if !legacy_sender {
                return serve_requests(&mut sr, &mut sw, &torrent, src.clone(), MAX_WINDOW, |_| {
                    Ok(())
                })
                .await;
            }
            for index in 0..torrent.piece_count() {
                assert_eq!(
                    upload_piece(&mut sr, &mut sw, &torrent, src.clone()).await?,
                    Some(index)
                );
                let mut have = [0; 9];
                sr.read_exact(&mut have).await?;
                assert_eq!(&have[..5], &[0, 0, 0, 5, 4]);
                assert_eq!(have[5..], index.to_be_bytes());
            }
            assert_eq!(
                upload_piece(&mut sr, &mut sw, &torrent, src.clone()).await?,
                None
            );
            Ok(())
        };
        let download = async {
            if legacy_sender {
                return request_pieces(
                    &mut pr,
                    &mut pw,
                    &torrent,
                    dest.clone(),
                    0..torrent.piece_count(),
                    || 1,
                    |_| Ok(()),
                )
                .await;
            }
            for index in 0..torrent.piece_count() {
                download_piece(&mut pr, &mut pw, &torrent, dest.clone(), index).await?;
            }
            finish(&mut pw).await
        };
        timeout(Duration::from_secs(15), async {
            tokio::try_join!(upload, download)
        })
        .await??;
        verify(dest, digest).await?;
    }
    Ok(())
}

#[tokio::test]
async fn empty_file() -> Result<()> {
    let source = file(&[]);
    let dest = file(&[]);
    let (torrent, digest) = prepare(source.clone(), "empty".into()).await?;
    assert!(torrent.is_empty());
    assert_eq!(torrent.piece_count(), 0);
    transfer(&torrent, &source, &dest, &[]).await?;
    verify(dest, digest).await
}

#[tokio::test]
async fn rejects_corrupt_download_before_writing_and_changed_upload_before_sending() -> Result<()> {
    let (torrent, _) = prepare(file(b"abc"), "test".into()).await?;
    let dest = file(b"old");
    let mut request = vec![];
    let bad = b"\0\0\0\x0c\x07\0\0\0\0\0\0\0\0xyz";
    assert!(
        download_piece(&mut &bad[..], &mut request, &torrent, dest.clone(), 0)
            .await
            .is_err()
    );
    assert_eq!(request, b"\0\0\0\x0d\x06\0\0\0\0\0\0\0\0\0\0\0\x03");
    let mut pipelined = vec![];
    let result = request_pieces(
        &mut &bad[..],
        &mut pipelined,
        &torrent,
        dest.clone(),
        0..1,
        || MAX_WINDOW,
        |_| panic!("Corrupt piece reported as written"),
    )
    .await;
    assert!(result.is_err());
    assert_eq!(pipelined, request, "Corrupt piece acknowledged");
    verify(dest, blake3::hash(b"old").into()).await?;
    let mut response = vec![];
    assert!(
        upload_piece(
            &mut request.as_slice(),
            &mut response,
            &torrent,
            file(b"xyz")
        )
        .await
        .is_err()
    );
    request[16] = 4;
    assert!(
        upload_piece(
            &mut request.as_slice(),
            &mut response,
            &torrent,
            file(b"abc")
        )
        .await
        .is_err()
    );
    assert!(response.is_empty());
    Ok(())
}

#[tokio::test]
async fn rejects_unrelated_info_hash_and_checks_seed_bitfield() -> Result<()> {
    let (torrent, _) = prepare(file(b"abc"), "test".into()).await?;
    let mut input = [
        b"\x13BitTorrent protocol".as_slice(),
        &[0; 8],
        &[0; 20],
        &[1; 20],
        &[0, 0, 0, 0],
        &[0, 0, 0, 1, 2],
    ]
    .concat();
    let mut response = vec![];
    assert!(
        upload_handshake(&mut input.as_slice(), &mut response, &torrent, [2; 20])
            .await
            .is_err()
    );
    assert!(response.is_empty());
    input[28..48].copy_from_slice(&torrent.info_hash());
    upload_handshake(&mut input.as_slice(), &mut response, &torrent, [2; 20]).await?;
    assert_eq!(&response[68..], &[0, 0, 0, 2, 5, 0x80, 0, 0, 0, 1, 1]);
    Ok(())
}

#[tokio::test]
async fn parallel_scan_matches_single_pass_for_full_and_partial_batches() -> Result<()> {
    let mut data = vec![0; PIECE_LEN * 10 + 13];
    for (i, piece) in data.chunks_mut(PIECE_LEN).enumerate() {
        piece.fill(i as u8 + 1);
    }
    for bytes in [&data[..8 * PIECE_LEN], &data] {
        let src = file(bytes);
        let (torrent, digest) = prepare(src.clone(), "test.bin".into()).await?;
        assert_eq!(digest, *blake3::hash(bytes).as_bytes());
        for (i, piece) in bytes.chunks(PIECE_LEN).enumerate() {
            torrent.check_piece(i as u32, piece)?;
        }
        verify(src, digest).await?;
    }
    Ok(())
}

#[tokio::test]
#[ignore = "profiles preparation and verification with a 512 MiB temporary file"]
async fn scan_speed() -> Result<()> {
    use std::time::Instant;
    let mut src = tempfile()?;
    let mut block = vec![0u8; PIECE_LEN];
    for (n, b) in block.iter_mut().enumerate() {
        *b = (n % 251) as u8;
    }
    for i in 0..512u32 {
        block[..4].copy_from_slice(&i.to_be_bytes());
        src.write_all(&block)?;
    }
    src.write_all(b"tail")?;
    src.sync_all()?;
    let src = Arc::new(src);
    for _ in 0..5 {
        let start = Instant::now();
        let (_, digest) = prepare(src.clone(), "test.mov".into()).await?;
        let ready = start.elapsed();
        let start = Instant::now();
        verify(src.clone(), digest).await?;
        println!("prepare {ready:.1?}, verify {:.1?}", start.elapsed());
    }
    Ok(())
}

#[tokio::test]
async fn group_serving_requires_verified_pieces_and_permits_only_one_rotation() -> Result<()> {
    let src = file(&vec![0x6b; PIECE_LEN + 3]);
    let (torrent, _) = prepare(src.clone(), "sample.bin".into()).await?;
    let first = requests(0, PIECE_LEN);
    let last = requests(1, 3);
    let mut output = vec![];
    let error = parcel_torrent::serve_available(
        &mut last.as_slice(),
        &mut output,
        &torrent,
        src.clone(),
        2,
        |index| index == 0,
    )
    .await
    .unwrap_err();
    assert_eq!(error.to_string(), "Unverified piece");
    assert!(output.is_empty());

    let have0: &[u8] = &[0, 0, 0, 5, 4, 0, 0, 0, 0];
    let have1: &[u8] = &[0, 0, 0, 5, 4, 0, 0, 0, 1];
    let end: &[u8] = &[0, 0, 0, 1, 3];
    let rotation = [last.as_slice(), have1, &first, have0].concat();
    let valid = [rotation.as_slice(), end].concat();
    let repeated = [rotation.as_slice(), &last, have1, end].concat();
    let mut confirmed = vec![];
    parcel_torrent::serve_rotated(
        &mut valid.as_slice(),
        &mut sink(),
        &torrent,
        src.clone(),
        2,
        |p| {
            if let Progress::Verified(i) = p {
                confirmed.push(i);
            }
            Ok(())
        },
    )
    .await?;
    assert_eq!(confirmed, [1, 0]);
    assert!(
        serve_requests(
            &mut valid.as_slice(),
            &mut sink(),
            &torrent,
            src.clone(),
            2,
            |_| Ok(())
        )
        .await
        .is_err()
    );
    assert!(
        parcel_torrent::serve_rotated(
            &mut repeated.as_slice(),
            &mut sink(),
            &torrent,
            src,
            2,
            |_| Ok(())
        )
        .await
        .is_err()
    );
    Ok(())
}
