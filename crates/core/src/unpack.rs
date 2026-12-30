use std::{
    ffi::CString,
    fs::{self, File, Permissions},
    io::{BufReader, ErrorKind, Read, Seek, SeekFrom, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{FileExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use cap_std::fs::{Dir, OpenOptions};
use parcel_torrent::validate_name;
use zip::{CompressionMethod, ZipArchive, ZipReadOptions};

const INDEX_LIMIT: u64 = 32 << 20;
type Archive = ZipArchive<BufReader<File>>;

// Bound the index before ZipArchive allocates it. Parcel writes no archive
// comment and uses the fixed-length ZIP64 footer for offsets above 4 GiB.
fn open(file: File, cancelled: &impl Fn() -> bool) -> Result<Archive> {
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && (98..=1 << 40).contains(&meta.len()),
        "Invalid folder archive"
    );
    let mut tail = [0; 98];
    file.read_exact_at(&mut tail, meta.len() - 98)?;
    let end = &tail[76..];
    ensure!(
        &end[..8] == b"PK\x05\x06\0\0\0\0" && end[20..] == [0, 0],
        "Invalid ZIP footer"
    );
    let count = u16::from_le_bytes(end[10..12].try_into()?) as usize;
    ensure!(
        (1..65535).contains(&count) && end[8..10] == end[10..12],
        "Invalid entry count"
    );
    let size = u32::from_le_bytes(end[12..16].try_into()?);
    let offset = u32::from_le_bytes(end[16..20].try_into()?);
    let (start, bytes, footer) = if size == u32::MAX {
        let field = |i: usize| u64::from_le_bytes(tail[i..i + 8].try_into().unwrap());
        ensure!(
            &tail[..4] == b"PK\x06\x06"
                && field(4) == 44
                && field(16) == 0
                && field(24) == count as u64
                && field(32) == count as u64
                && &tail[56..64] == b"PK\x06\x07\0\0\0\0"
                && field(64) == meta.len() - 98
                && tail[72..76] == 1u32.to_le_bytes()
                && field(48).min(u32::MAX as u64) == u64::from(offset),
            "Invalid ZIP64 footer"
        );
        (field(48), field(40), 98)
    } else {
        (u64::from(offset), u64::from(size), 22)
    };
    ensure!(
        (46 * count as u64..=INDEX_LIMIT).contains(&bytes)
            && start.checked_add(bytes) == Some(meta.len() - footer),
        "Invalid folder index"
    );
    let mut reader = BufReader::new(file);
    reader.seek(SeekFrom::Start(start))?;
    let mut left = bytes;
    for _ in 0..count {
        ensure!(!cancelled(), "Cancelled");
        let mut header = [0; 46];
        reader.read_exact(&mut header)?;
        let name = u16::from_le_bytes(header[28..30].try_into()?);
        let extra = u16::from_le_bytes(header[30..32].try_into()?);
        ensure!(
            &header[..4] == b"PK\x01\x02" && name > 0 && extra <= 32 && header[32..36] == [0; 4],
            "Invalid folder index entry"
        );
        let skip = u64::from(name) + u64::from(extra);
        left = left
            .checked_sub(46 + skip)
            .context("Truncated folder index")?;
        reader.seek_relative(skip as i64)?;
    }
    ensure!(left == 0, "Unexpected folder index data");
    let archive = ZipArchive::new(reader)?;
    ensure!(
        archive.offset() == 0
            && archive.central_directory_start() == start
            && archive.len() == count
            && !archive.has_duplicate_names(),
        "Invalid or duplicate ZIP entries"
    );
    Ok(archive)
}

fn check(archive: &Archive, prefix: &str, cancelled: &impl Fn() -> bool) -> Result<u64> {
    let mut budget = INDEX_LIMIT;
    let mut bytes = 0u64;
    for i in 0..archive.len() {
        ensure!(!cancelled(), "Cancelled");
        let member = archive.by_index_data(i)?;
        let name = std::str::from_utf8(member.name_raw())?;
        let directory = name.ends_with('/');
        let kind = if directory { 0o040000 } else { 0o100000 };
        ensure!(
            member.name()? == name
                && member.compression() == CompressionMethod::Stored
                && member.flags().as_u16() & !0x0800 == 0
                && member.compressed_size() == member.size()
                && member.external_attributes() >> 16 & 0o170000 == kind
                && (!directory || member.size() == 0 && member.crc32() == 0),
            "Unsupported folder entry"
        );
        if i == 0 {
            ensure!(name == prefix, "Folder does not match the offer");
            continue;
        }
        budget = budget
            .checked_sub(512 + name.len() as u64 - u64::from(directory))
            .context("Folder index too large")?;
        let relative = name
            .strip_prefix(prefix)
            .context("File outside offered folder")?;
        let path = relative.strip_suffix('/').unwrap_or(relative);
        for (depth, part) in path.split('/').enumerate() {
            ensure!(
                depth < 64 - usize::from(directory),
                "Folder hierarchy too deep"
            );
            validate_name(part)?;
        }
        let slash = name
            .trim_end_matches('/')
            .rfind('/')
            .context("Missing parent folder")?;
        ensure!(
            archive
                .index_for_name_raw(&name.as_bytes()[..=slash])
                .is_some_and(|j| j < i),
            "Missing parent folder"
        );
        bytes = bytes
            .checked_add(member.size())
            .context("Folder too large")?;
    }
    ensure!(
        bytes <= archive.central_directory_start(),
        "Invalid folder size"
    );
    Ok(bytes + archive.len() as u64 * 4096)
}

fn publish(stage: tempfile::TempDir, dir: &Path, expected: &str) -> Result<PathBuf> {
    let source = CString::new(stage.path().as_os_str().as_bytes())?;
    for i in 0..1000 {
        let target = if i == 0 {
            dir.join(expected)
        } else {
            dir.join(format!("{expected} ({i})"))
        };
        let destination = CString::new(target.as_os_str().as_bytes())?;
        // Both C strings live for the call. Never replace even an empty directory.
        if unsafe { libc::renamex_np(source.as_ptr(), destination.as_ptr(), libc::RENAME_EXCL) }
            == 0
        {
            let _ = stage.keep();
            return Ok(target);
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != ErrorKind::AlreadyExists {
            return Err(error.into());
        }
    }
    bail!("Too many folders with the same name")
}

pub(super) fn extract(
    archive: File,
    dir: &Path,
    expected: &str,
    cancelled: impl Fn() -> bool,
) -> Result<PathBuf> {
    validate_name(expected)?;
    ensure!(!cancelled(), "Cancelled");
    let prefix = format!("{expected}/");
    let mut archive = open(archive, &cancelled)?;
    let required = check(&archive, &prefix, &cancelled)?;
    ensure!(
        fs2::available_space(dir)? >= required + (8 << 20),
        "Not enough space to unpack this folder"
    );
    let stage = tempfile::Builder::new()
        .prefix(".parcel-")
        .permissions(Permissions::from_mode(0o700))
        .tempdir_in(dir)?;
    let handle = File::options()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(stage.path())?;
    let identity = handle.metadata()?;
    let root = Dir::from_std_file(handle);
    let mut create = OpenOptions::new();
    create.write(true).create_new(true);
    let mut buffer = vec![0; 1 << 20];
    let mut next = 0;
    for i in 0..archive.len() {
        ensure!(!cancelled(), "Cancelled");
        let options = ZipReadOptions::new().enforce_header_consistency(true);
        let mut member = archive.by_index_with_options(i, options)?;
        ensure!(
            member.header_start() == next,
            "Overlapping or unlisted folder entry"
        );
        next = member
            .data_start()
            .context("Missing file offset")?
            .checked_add(member.size())
            .context("Invalid file size")?;
        let path = std::str::from_utf8(member.name_raw())?
            .strip_prefix(&prefix)
            .context("Wrong folder")?;
        if i == 0 {
            continue;
        }
        if let Some(folder) = path.strip_suffix('/') {
            root.create_dir(folder)?;
            continue;
        }
        let mut out = root.open_with(path, &create)?.into_std();
        let mut bytes = 0;
        loop {
            ensure!(!cancelled(), "Cancelled");
            let n = member.read(&mut buffer)?;
            if n == 0 {
                break;
            }
            out.write_all(&buffer[..n])?;
            bytes += n as u64;
        }
        ensure!(bytes == member.size(), "Incomplete file");
        out.sync_data()?;
    }
    ensure!(
        next == archive.central_directory_start(),
        "Incomplete folder archive"
    );
    let current = fs::symlink_metadata(stage.path())?;
    ensure!(
        identity.dev() == current.dev() && identity.ino() == current.ino(),
        "Staging folder changed"
    );
    ensure!(!cancelled(), "Cancelled");
    publish(stage, dir, expected)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use zip::{ZipWriter, write::SimpleFileOptions};

    fn make(entries: &[(&str, &[u8])], zip64: bool) -> Result<Vec<u8>> {
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        if zip64 {
            writer.set_raw_zip64_extensible_data_sector(Box::default());
        }
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        for &(name, data) in entries {
            if name.ends_with('/') {
                writer.add_directory(name, options)?;
            } else {
                writer.start_file(name, options.large_file(zip64))?;
                writer.write_all(data)?;
            }
        }
        Ok(writer.finish()?.into_inner())
    }

    fn input(bytes: &[u8]) -> Result<File> {
        let mut archive = tempfile::tempfile()?;
        archive.write_all(bytes)?;
        Ok(archive)
    }

    #[test]
    fn publishes_complete_folder_without_replacing_files_or_directories() -> Result<()> {
        let root = tempfile::tempdir()?;
        let dir = root.path();
        fs::write(dir.join("Film"), b"original")?;
        fs::create_dir(dir.join("Film (1)"))?;
        let movie = vec![0x89; (2 << 20) + 7];
        for (index, wide) in [false, true].into_iter().enumerate() {
            let bytes = make(
                &[
                    ("Film/", b""),
                    ("Film/Extras/", b""),
                    ("Film/Extras/Empty/", b""),
                    ("Film/Extras/夏.srt", b"captions"),
                    ("Film/clip.mp4", &movie),
                    ("Film/empty", b""),
                ],
                wide,
            )?;
            let archive = input(&bytes)?;
            let result = extract(archive.try_clone()?, dir, "Film", || false)?;
            assert_eq!(result, dir.join(format!("Film ({})", index + 2)));
            assert_eq!(fs::read(result.join("clip.mp4"))?, movie);
            assert_eq!(fs::read(result.join("Extras/夏.srt"))?, b"captions");
            assert!(result.join("Extras/Empty").is_dir());
            assert_eq!(result.join("empty").metadata()?.len(), 0);
            assert_eq!(archive.metadata()?.len(), bytes.len() as u64);
        }
        assert_eq!(fs::read(dir.join("Film"))?, b"original");
        assert_eq!(fs::read_dir(dir.join("Film (1)"))?.count(), 0);
        Ok(())
    }

    fn reject(data: &[u8]) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let archive = input(data)?;
        ensure!(
            extract(archive, dir.path(), "Film", || false).is_err(),
            "Unsafe ZIP was accepted"
        );
        ensure!(
            fs::read_dir(dir.path())?.next().is_none(),
            "Orphaned staging folder"
        );
        Ok(())
    }

    #[test]
    fn rejects_unsafe_paths_wrong_root_and_missing_parents() -> Result<()> {
        reject(&make(&[("Different/", b"")], false)?)?;
        for name in [
            "Film/../escape",
            "Film//double",
            "Film/./path",
            "Film/back\\slash",
            "Film/missing/file",
            "Other/file",
            "Film/C:drive",
        ] {
            reject(&make(&[("Film/", b""), (name, b"data")], false)?)?;
        }
        Ok(())
    }

    #[test]
    fn rejects_links_special_files_duplicates_and_corruption() -> Result<()> {
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        writer.add_directory("Film", SimpleFileOptions::default())?;
        writer.add_symlink("Film/link", "..", SimpleFileOptions::default())?;
        reject(&writer.finish()?.into_inner())?;

        let valid = make(
            &[("Film/", b""), ("Film/a", b"hello"), ("Film/b", b"movie")],
            false,
        )?;
        let mut zip = ZipArchive::new(Cursor::new(&valid))?;
        let member = zip.by_index(2)?;
        let header = member.central_header_start() as usize;
        let data = member.data_start().unwrap() as usize;
        let local = member.header_start() as usize;
        for offset in [data, local + 30, header + 42, header + 20] {
            let mut bad = valid.clone();
            bad[offset] ^= 1;
            reject(&bad)?;
        }
        let mut duplicate = valid.clone();
        duplicate[local + 35] = b'a';
        duplicate[header + 51] = b'a';
        reject(&duplicate)?;
        let mut fifo = valid.clone();
        fifo[header + 40..header + 42].copy_from_slice(&0o010600u16.to_le_bytes());
        reject(&fifo)?;
        reject(&valid[..valid.len() - 1])?;
        Ok(())
    }

    #[test]
    fn cancellation_removes_partial_output() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let bytes = make(
            &[("Film/", b""), ("Film/clip.mp4", &vec![7; 3 << 20])],
            false,
        )?;
        let result = extract(input(&bytes)?, dir.path(), "Film", || {
            fs::read_dir(dir.path()).unwrap().flatten().any(|entry| {
                entry
                    .path()
                    .join("clip.mp4")
                    .metadata()
                    .is_ok_and(|m| m.len() > 0)
            })
        });
        assert_eq!(result.unwrap_err().to_string(), "Cancelled");
        assert_eq!(fs::read_dir(dir.path())?.count(), 0);
        Ok(())
    }
}
