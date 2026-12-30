use std::{
    fs::File,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::Job;
use anyhow::{Result, bail, ensure};
use parcel_torrent::{PIECE_LEN, Torrent};
use parking_lot::Mutex;
use std::io::{Read, Seek};
use tempfile::{Builder, NamedTempFile, TempPath};

struct Resume {
    marker: PathBuf,
    job: Arc<Job>,
}

impl Drop for Destination {
    fn drop(&mut self) {
        if let Some(point) = &self.resume {
            if point.job.control.flags() != (false, false)
                && let Some(temp) = self.temp.as_mut()
            {
                temp.disable_cleanup(true);
                return;
            }
            let _ = std::fs::remove_file(&point.marker);
        }
    }
}

struct Reservation {
    total: Arc<Mutex<u64>>,
    size: u64,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        *self.total.lock() -= self.size;
    }
}

pub struct Destination {
    temp: Option<NamedTempFile>,
    resume: Option<Resume>,
    _reservation: Reservation,
}

impl Destination {
    pub fn new(dir: &Path, size: u64, total: Arc<Mutex<u64>>) -> Result<Self> {
        let mut used = total.lock();
        let required = if cfg!(target_os = "android") {
            size.saturating_mul(2)
        } else {
            size
        };
        let free = fs2::available_space(dir)?;
        ensure!(
            free.saturating_sub(*used) >= required.saturating_add(8 << 20),
            "Not enough free space to receive this file"
        );
        let temp = Builder::new()
            .prefix(".parcel-")
            .suffix(".part")
            .tempfile_in(dir)?;
        temp.as_file().set_len(size)?;
        *used += required;
        drop(used);
        Ok(Self {
            temp: Some(temp),
            resume: None,
            _reservation: Reservation {
                total,
                size: required,
            },
        })
    }

    pub fn restore(
        &mut self,
        state: &Path,
        downloads: &Path,
        torrent: &Torrent,
        digest: &[u8; 32],
        job: Arc<Job>,
    ) -> Result<Vec<u8>> {
        std::fs::create_dir_all(state)?;
        let mut key = blake3::Hasher::new();
        key.update(job.info.lock().peer_id.as_bytes());
        key.update(&torrent.info_hash());
        key.update(digest);
        let marker = state.join(key.finalize().to_hex().as_str());
        let temp = self.temp.as_mut().unwrap();
        let mut bits = Vec::new();
        if let Ok(data) = std::fs::read(&marker) {
            let (name, stamp): (String, crate::received::Stamp) = serde_json::from_slice(&data)?;
            ensure!(
                name.starts_with(".parcel-")
                    && name.ends_with(".part")
                    && !name.contains(['/', '\\']),
                "Invalid checkpoint"
            );
            let mut path = temp.path().with_file_name(&name);
            if !path.exists() {
                path = downloads.join(name);
            }
            if path.exists() && stamp.same_file(&path)? {
                let file = File::options().read(true).write(true).open(&path)?;
                fs2::FileExt::try_lock_exclusive(&file)
                    .map_err(|_| anyhow::anyhow!("This file is already transferring"))?;
                ensure!(stamp.same_file(&path)?, "Partial file changed");
                *temp = NamedTempFile::from_parts(file, TempPath::try_from_path(path)?);
                bits.resize((torrent.piece_count() as usize).div_ceil(8), 0);
                let mut data = vec![0; PIECE_LEN];
                let file = temp.as_file_mut();
                file.rewind()?;
                for index in 0..torrent.piece_count() {
                    ensure!(!job.stop.is_cancelled(), "Cancelled");
                    let piece = &mut data[..torrent.piece_len(index)?];
                    file.read_exact(piece)?;
                    if torrent.check_piece(index, piece).is_ok() {
                        bits[index as usize / 8] |= 1 << (index % 8);
                    }
                }
            }
        }
        if bits.is_empty() {
            fs2::FileExt::try_lock_exclusive(temp.as_file())?;
        }
        let stamp = crate::received::Stamp::read(temp.path())?;
        let mut record = NamedTempFile::new_in(state)?;
        let name = temp.path().file_name().unwrap().to_string_lossy();
        serde_json::to_writer(&mut record, &(name, stamp))?;
        record.persist(&marker)?;
        self.resume = Some(Resume { marker, job });
        Ok(bits)
    }

    pub fn staged_in(&self, dir: &Path) -> bool {
        self.temp
            .as_ref()
            .is_some_and(|file| file.path().parent() == Some(dir))
    }

    pub fn handle(&self) -> Result<Arc<File>> {
        Ok(Arc::new(self.temp.as_ref().unwrap().as_file().try_clone()?))
    }

    pub fn commit(mut self, dir: &Path, name: &str) -> Result<PathBuf> {
        let mut temp = self.temp.take().unwrap();
        let (stem, ext) = match name.rfind('.') {
            Some(index) if index > 0 => name.split_at(index),
            _ => (name, ""),
        };
        for n in 0..1000 {
            let dest = if n == 0 {
                dir.join(name)
            } else {
                dir.join(format!("{stem} ({n}){ext}"))
            };
            match temp.persist_noclobber(&dest) {
                Ok(_) => return Ok(dest),
                Err(e) if e.error.kind() == ErrorKind::AlreadyExists => temp = e.file,
                Err(e) => return Err(e.error.into()),
            }
        }
        bail!("Too many files with the same name")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserve_release_and_keep_original() -> Result<()> {
        let root = tempfile::tempdir()?;
        let dir = root.path();
        let reserved = Arc::new(Mutex::new(0));
        assert!(Destination::new(dir, u64::MAX, reserved.clone()).is_err());
        let dst = Destination::new(dir, 42, reserved.clone())?;
        assert_eq!(*reserved.lock(), 42);
        std::fs::write(dir.join("a.txt"), b"first")?;
        assert_eq!(dst.commit(dir, "a.txt")?, dir.join("a (1).txt"));
        assert_eq!(*reserved.lock(), 0);
        assert_eq!(std::fs::read(dir.join("a.txt"))?, b"first");
        Ok(())
    }
}
