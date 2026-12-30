use std::{
    ffi::OsStr,
    fs::File,
    io::{BufWriter, Read, Seek, Write},
    path::{Path, PathBuf},
};

use anyhow::{ensure, Context, Result};
use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::fs::{Dir, OpenOptions};
use parcel_torrent::validate_name;
use tokio::sync::oneshot;
use zip::{write::SimpleFileOptions, CompressionMethod, ZipWriter};

pub(super) async fn prepare(path: PathBuf) -> Result<(File, String)> {
    let (tx, rx) = oneshot::channel();
    tokio::task::spawn_blocking(move || {
        let result = pack(&path, &|| tx.is_closed());
        let _ = tx.send(result);
    });
    rx.await.context("Folder preparation stopped")?
}

fn component(name: &OsStr) -> Result<&str> {
    let name = name.to_str().context("A filename isn't valid UTF-8")?;
    validate_name(name).with_context(|| format!("Unsupported filename “{name}”"))?;
    Ok(name)
}

pub(super) fn open_root(path: &Path) -> Result<Dir> {
    let mut options = File::options();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        };
        options.custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0 | FILE_FLAG_OPEN_REPARSE_POINT.0);
    }
    let file = options.open(path)?;
    let meta = file.metadata()?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        ensure!(
            meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0,
            "Select the original folder"
        );
    }
    ensure!(meta.is_dir(), "Choose a folder");
    Ok(Dir::from_std_file(file))
}

fn pack(path: &Path, cancelled: &dyn Fn() -> bool) -> Result<(File, String)> {
    let name = component(path.file_name().context("Choose a named folder")?)?;
    let output = format!("{name}.zip");
    validate_name(&output).context("Folder name is too long for a ZIP file")?;
    let root = open_root(&path.components().collect::<PathBuf>())?;
    let cache = std::env::temp_dir();
    let space = fs2::available_space(&cache)?.saturating_sub(8 << 20);
    let mut archive = Archive {
        zip: ZipWriter::new(BufWriter::new(tempfile::tempfile_in(cache)?)),
        buffer: vec![0; 256 << 10],
        cancelled,
        index_budget: 32 << 20,
        remaining: space.min(1 << 40),
    };
    archive.visit(root, name, 0)?;
    let mut file = archive
        .zip
        .finish()?
        .into_inner()
        .map_err(|e| e.into_error())?;
    ensure!(file.metadata()?.len() <= 1 << 40, "Folder exceeds 1 TiB");
    file.rewind()?;
    Ok((file, output))
}

struct Archive<'a> {
    zip: ZipWriter<BufWriter<File>>,
    buffer: Vec<u8>,
    cancelled: &'a dyn Fn() -> bool,
    index_budget: usize,
    remaining: u64,
}

impl Archive<'_> {
    fn visit(&mut self, dir: Dir, prefix: &str, depth: usize) -> Result<()> {
        ensure!(depth < 64, "Folder hierarchy is too deep");
        self.zip
            .add_directory(prefix, SimpleFileOptions::default())?;
        let mut options = OpenOptions::new();
        options.read(true).follow(FollowSymlinks::No);
        #[cfg(unix)]
        cap_fs_ext::OpenOptionsExt::custom_flags(&mut options, libc::O_NONBLOCK);
        for entry in dir.entries()? {
            ensure!(!(self.cancelled)(), "Cancelled");
            let entry = entry?;
            let meta = entry.metadata()?;
            #[cfg(windows)]
            {
                use cap_fs_ext::OsMetadataExt;
                use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
                if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
                    continue;
                }
            }
            if !meta.is_dir() && !meta.is_file() {
                continue;
            }
            let name = entry.file_name();
            let member = format!("{prefix}/{}", component(&name)?);
            // The ZIP writer retains one central-directory record per entry.
            self.index_budget = self
                .index_budget
                .checked_sub(512 + member.len())
                .context("Too many files or long paths in this folder")?;
            if meta.is_dir() {
                self.visit(dir.open_dir_nofollow(&name)?, &member, depth + 1)?;
            } else {
                self.add_file(entry.open_with(&options)?.into_std(), &member)?;
            }
        }
        Ok(())
    }

    fn add_file(&mut self, mut file: File, name: &str) -> Result<()> {
        let before = file.metadata()?;
        ensure!(before.is_file(), "File changed while preparing the folder");
        let mut left = before.len();
        self.remaining = self.remaining.checked_sub(left).context(
            "Folder is too large for the available temporary space or the 1 TiB transfer limit",
        )?;
        let options = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Stored)
            .large_file(left >= u64::from(u32::MAX));
        self.zip.start_file(name, options)?;
        while left > 0 {
            ensure!(!(self.cancelled)(), "Cancelled");
            let n = left.min(self.buffer.len() as u64) as usize;
            file.read_exact(&mut self.buffer[..n])?;
            self.zip.write_all(&self.buffer[..n])?;
            left -= n as u64;
        }
        let after = file.metadata()?;
        ensure!(
            before.len() == after.len() && before.modified().ok() == after.modified().ok(),
            "File changed while preparing the folder"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use parcel_core::{Phase, Service, Transfer};
    use parcel_network::{Network, NetworkMode};
    use std::{fs, time::Duration};
    use tempfile::tempdir;
    use tokio::time::{sleep, timeout};
    use zip::ZipArchive;

    async fn loopback(state: &Path, inbox: Option<&Path>) -> Result<Service> {
        let net = Network::loopback(state, "Folder test").await?;
        let sockets = net.endpoint.bound_sockets();
        ensure!(net.mode() == NetworkMode::LocalOnly && !net.can_discover());
        ensure!(!sockets.is_empty() && sockets.iter().all(|s| s.ip().is_loopback()));
        let service = Service::from_network(state, inbox, &[], net).await?;
        service.set_virtual_lanes(2)?;
        Ok(service)
    }

    async fn wait(service: &Service, phase: Phase) -> Result<Transfer> {
        loop {
            if let Some(t) = service.transfers().into_iter().next() {
                if t.phase == phase {
                    return Ok(t);
                }
                ensure!(
                    !t.phase.finished(),
                    "Unexpected transfer phase {:?}",
                    t.phase
                );
            }
            sleep(Duration::from_millis(5)).await;
        }
    }

    fn compare_tree(archive: &mut ZipArchive<File>, dir: &Path, prefix: &str) -> Result<usize> {
        ensure!(archive.by_name(&format!("{prefix}/"))?.is_dir());
        let mut count = 1;
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            let name = format!("{prefix}/{}", entry.file_name().to_string_lossy());
            if kind.is_dir() {
                count += compare_tree(archive, &entry.path(), &name)?;
            } else if kind.is_file() {
                let mut member = archive.by_name(&name)?;
                ensure!(
                    member.is_file() && !member.is_symlink() && member.enclosed_name().is_some()
                );
                ensure!(member.compression() == CompressionMethod::Stored);
                let mut original = File::open(entry.path())?;
                ensure!(member.size() == original.metadata()?.len());
                let mut expected = vec![0; 256 << 10];
                let mut actual = vec![0; expected.len()];
                loop {
                    let n = original.read(&mut expected)?;
                    if n == 0 {
                        break;
                    }
                    member.read_exact(&mut actual[..n])?;
                    ensure!(
                        actual[..n] == expected[..n],
                        "ZIP content differs from source"
                    );
                }
                ensure!(member.read(&mut [0])? == 0);
                count += 1;
            }
        }
        Ok(count)
    }

    #[cfg(target_vendor = "apple")]
    fn compare_folder(original: &Path, received: &Path) -> Result<()> {
        let mut count = 0;
        for entry in fs::read_dir(original)? {
            let entry = entry?;
            let target = received.join(entry.file_name());
            let kind = entry.file_type()?;
            if kind.is_dir() {
                compare_folder(&entry.path(), &target)?;
            } else if kind.is_file() {
                let mut input = File::open(entry.path())?;
                let mut output = File::open(target)?;
                ensure!(input.metadata()?.len() == output.metadata()?.len());
                let mut expected = vec![0; 1 << 20];
                let mut actual = vec![0; expected.len()];
                loop {
                    let n = input.read(&mut expected)?;
                    if n == 0 {
                        break;
                    }
                    output.read_exact(&mut actual[..n])?;
                    ensure!(
                        expected[..n] == actual[..n],
                        "Folder content differs from source"
                    );
                }
            } else {
                continue;
            }
            count += 1;
        }
        ensure!(count == fs::read_dir(received)?.count());
        Ok(())
    }

    #[cfg(target_vendor = "apple")]
    async fn deliver_folder(root: &Path) -> Result<()> {
        let temp = tempdir()?;
        let inbox = temp.path().join("downloads");
        let sender = loopback(&temp.path().join("mac"), None).await?;
        let receiver = loopback(&temp.path().join("tablet"), Some(&inbox)).await?;
        receiver.enable_folder_extraction();
        let peer = sender.network().add(&receiver.network().invite())?;
        let (file, name) = prepare(root.to_owned()).await?;
        let size = file.metadata()?.len();
        let id = sender.send_folder(&peer.id, file, name)?;
        let path = timeout(Duration::from_secs(30 + (size >> 22)), async {
            let offer = wait(&receiver, Phase::Offered).await?;
            ensure!(offer.incoming && offer.folder && offer.size == size);
            ensure!(fs::read_dir(&inbox)?.next().is_none());
            receiver.decide(offer.id, true)?;
            let (sent, received) = tokio::try_join!(
                wait(&sender, Phase::Complete),
                wait(&receiver, Phase::Complete)
            )?;
            ensure!(
                sent.id == id && sent.folder && received.folder,
                "Folder was saved as a ZIP: {:?}",
                received.error
            );
            ensure!(received.id == offer.id && received.bytes == size);
            ensure!(receiver.received_path(offer.id).is_err());
            let folder = receiver.received_folder(offer.id)?;
            ensure!(folder == inbox.join(root.file_name().unwrap()));
            ensure!(
                fs::read_dir(&inbox)?.count() == 1,
                "Staged ZIP still present"
            );
            anyhow::Ok(folder)
        })
        .await??;
        tokio::join!(sender.close(), receiver.close());
        compare_folder(root, &path)
    }

    #[cfg(target_vendor = "apple")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn automatic_folder_delivery() -> Result<()> {
        let base = tempdir()?;
        let root = base.path().join("Festival 夏");
        fs::create_dir_all(root.join("Captions/Empty"))?;
        fs::write(root.join("Captions/en.srt"), b"captions")?;
        fs::write(root.join("Poster.jpg"), b"cover")?;
        deliver_folder(&root).await?;
        fs::write(root.join("Movie.mp4"), vec![9; 8 << 20])?;
        deliver_folder(&root).await
    }

    #[cfg(target_vendor = "apple")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn incompatible_folder_keeps_zip_without_replacing_existing_files() -> Result<()> {
        let temp = tempdir()?;
        let inbox = temp.path().join("inbox");
        let sender = loopback(&temp.path().join("sender"), None).await?;
        let receiver = loopback(&temp.path().join("receiver"), Some(&inbox)).await?;
        receiver.enable_folder_extraction();
        let peer = sender.network().add(&receiver.network().invite())?;
        let data = b"unrecognized folder contents";
        fs::write(inbox.join("Clip.zip"), b"original")?;
        let mut file = tempfile::tempfile()?;
        file.write_all(data)?;
        file.rewind()?;
        sender.send_folder(&peer.id, file, "Clip.zip".into())?;
        let received = timeout(Duration::from_secs(10), async {
            let offer = wait(&receiver, Phase::Offered).await?;
            receiver.decide(offer.id, true)?;
            wait(&receiver, Phase::Complete).await
        })
        .await??;
        ensure!(!received.folder && received.error.is_some());
        ensure!(fs::read(receiver.received_path(received.id)?)? == data);
        ensure!(fs::read(inbox.join("Clip.zip"))? == b"original");
        ensure!(fs::read_dir(&inbox)?.count() == 2);
        tokio::join!(sender.close(), receiver.close());
        Ok(())
    }

    async fn send_and_compare(root: &Path) -> Result<()> {
        let temp = tempdir()?;
        let inbox = temp.path().join("inbox");
        let prefix = root
            .file_name()
            .and_then(OsStr::to_str)
            .context("Missing folder name")?;
        let (file, name) = prepare(root.to_owned()).await?;
        ensure!(name == format!("{prefix}.zip"), "Wrong archive name");
        let size = file.metadata()?.len();
        let sender = loopback(&temp.path().join("sender"), None).await?;
        let receiver = loopback(&temp.path().join("receiver"), Some(&inbox)).await?;
        #[cfg(target_vendor = "apple")]
        receiver.enable_folder_extraction();
        let transfer = async {
            let peer = sender.network().add(&receiver.network().invite())?;
            let id = sender.send(&peer.id, file, name.clone())?;
            let offer = wait(&receiver, Phase::Offered).await?;
            ensure!(offer.incoming && offer.file == name && offer.size == size);
            ensure!(offer.bytes == 0 && fs::read_dir(&inbox)?.next().is_none());
            receiver.decide(offer.id, true)?;
            let (sent, received) = tokio::try_join!(
                wait(&sender, Phase::Complete),
                wait(&receiver, Phase::Complete)
            )?;
            ensure!(sent.id == id && received.id == offer.id);
            ensure!(sent.bytes == size && received.bytes == size);
            let path = receiver.received_path(received.id)?;
            ensure!(path == inbox.join(name), "Unexpected archive destination");
            anyhow::Ok(path)
        };
        let result = timeout(Duration::from_secs(30 + (size >> 22)), transfer).await;
        tokio::join!(sender.close(), receiver.close());
        let mut archive = ZipArchive::new(File::open(result??)?)?;
        ensure!(
            compare_tree(&mut archive, root, prefix)? == archive.len(),
            "Unexpected ZIP entries"
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn folder_delivery_loopback() -> Result<()> {
        let temp = tempdir()?;
        let root = temp.path().join("Festival 夏");
        fs::create_dir_all(root.join("Film/Captions"))?;
        fs::create_dir_all(root.join("Extras/Empty"))?;
        let mut movie = File::create(root.join("Film/Movie.mp4"))?;
        for block in 0..33 {
            movie.write_all(&vec![block; 256 << 10])?;
        }
        movie.write_all(b"end")?;
        drop(movie);
        fs::write(
            root.join("Film/Captions/en.srt"),
            b"1\n00:00:01,000 --> 00:00:02,000\nHello\n",
        )?;
        fs::write(root.join("Poster.jpg"), [0xff, 0xd8, 0xff, 0xd9])?;
        fs::write(root.join("Info.txt"), "Film metadata\n")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            fs::write(temp.path().join("outside"), b"excluded")?;
            symlink("../outside", root.join("shortcut"))?;
            symlink("..", root.join("Film/loop"))?;
        }
        send_and_compare(&root).await
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "set PARCEL_FOLDER_TEST_DIR to a local folder for an isolated transfer"]
    async fn local_folder_delivery_loopback() -> Result<()> {
        let path =
            std::env::var_os("PARCEL_FOLDER_TEST_DIR").context("Set PARCEL_FOLDER_TEST_DIR")?;
        #[cfg(target_vendor = "apple")]
        deliver_folder(Path::new(&path)).await?;
        send_and_compare(Path::new(&path)).await
    }

    #[tokio::test]
    async fn stored_archive_round_trips_contents_and_empty_directories() -> Result<()> {
        let dir = tempdir()?;
        let root = dir.path().join("Trip 夏");
        fs::create_dir_all(root.join("Day 1/empty"))?;
        let bytes: Vec<u8> = (0..600_003).map(|i| (i % 251) as u8).collect();
        fs::write(root.join("Day 1/clip.bin"), &bytes)?;
        fs::write(root.join("notes.txt"), [])?;
        let (mut file, name) = prepare(root).await?;
        assert_eq!(name, "Trip 夏.zip");
        assert_eq!(file.stream_position()?, 0);
        #[cfg(unix)]
        assert_eq!(std::os::unix::fs::MetadataExt::nlink(&file.metadata()?), 0);
        let mut archive = ZipArchive::new(file)?;
        assert_eq!(archive.len(), 5);
        for path in ["Trip 夏/", "Trip 夏/Day 1/", "Trip 夏/Day 1/empty/"] {
            assert!(archive.by_name(path)?.is_dir());
        }
        assert_eq!(archive.by_name("Trip 夏/notes.txt")?.size(), 0);
        let mut clip = archive.by_name("Trip 夏/Day 1/clip.bin")?;
        assert_eq!(clip.compression(), CompressionMethod::Stored);
        let mut received = Vec::new();
        clip.read_to_end(&mut received)?;
        assert_eq!(received, bytes);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn links_and_sockets_are_never_followed() -> Result<()> {
        use std::os::unix::{fs::symlink, net::UnixListener};
        let dir = tempdir()?;
        let root = dir.path().join("selected");
        fs::create_dir(&root)?;
        fs::write(dir.path().join("private.txt"), b"outside")?;
        symlink("../private.txt", root.join("link"))?;
        symlink("..", root.join("parent"))?;
        symlink(".", root.join("loop"))?;
        let _socket = UnixListener::bind(root.join("socket"))?;
        let (file, _) = prepare(root.clone()).await?;
        let mut archive = ZipArchive::new(file)?;
        assert_eq!(archive.len(), 1);
        assert!(archive.by_index(0)?.is_dir());
        let alias = dir.path().join("alias");
        symlink(&root, &alias)?;
        assert!(prepare(alias.join(".")).await.is_err());
        fs::write(root.join("..\\escape.txt"), b"unsafe")?;
        assert!(prepare(root).await.is_err());
        Ok(())
    }

    #[test]
    fn cancellation_stops_inside_a_large_file() -> Result<()> {
        let dir = tempdir()?;
        let root = dir.path().join("selected");
        fs::create_dir(&root)?;
        File::create(root.join("large.bin"))?.set_len(2 << 20)?;
        let calls = std::cell::Cell::new(0);
        let err = pack(&root, &|| {
            calls.set(calls.get() + 1);
            calls.get() > 2
        })
        .unwrap_err();
        assert_eq!(err.to_string(), "Cancelled");
        Ok(())
    }
}
