use std::path::{Path, PathBuf};

use anyhow::{ensure, Context, Result};
use cap_fs_ext::DirExt;
use cap_std::fs::Dir;
use serde::Serialize;
use tauri::{AppHandle, State};

use crate::{apple, message, Device};

#[derive(Serialize)]
pub struct Member {
    name: String,
    folder: bool,
    size: u64,
}

fn directory(root: &Path, relative: &str) -> Result<Dir> {
    let mut dir = crate::folders::open_root(root)?;
    if !relative.is_empty() {
        for name in relative.split('/') {
            parcel_torrent::validate_name(name)?;
            dir = dir.open_dir_nofollow(name)?;
        }
    }
    Ok(dir)
}

fn list(root: &Path, relative: &str) -> Result<Vec<Member>> {
    let dir = directory(root, relative)?;
    let mut items = Vec::new();
    for entry in dir.entries()? {
        let entry = entry?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let metadata = entry.metadata()?;
        if !(metadata.is_dir() || metadata.is_file())
            || parcel_torrent::validate_name(&name).is_err()
        {
            continue;
        }
        items.push(Member {
            name,
            folder: metadata.is_dir(),
            size: if metadata.is_dir() { 0 } else { metadata.len() },
        });
    }
    items.sort_by_cached_key(|m| (!m.folder, m.name.to_lowercase()));
    Ok(items)
}

fn member_path(root: &Path, path: &str) -> Result<PathBuf> {
    let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
    ensure!(!path.starts_with('/'), "Invalid path");
    parcel_torrent::validate_name(name)?;
    let dir = directory(root, parent)?;
    let metadata = dir.symlink_metadata(name).context("File unavailable")?;
    ensure!(metadata.is_file(), "Choose a regular file");
    Ok(root.join(path))
}

#[tauri::command]
pub async fn prepare_folder_delete(device: State<'_, Device>, id: u64) -> Result<String, String> {
    device.service.prepare_folder_delete(id).map_err(message)
}

#[tauri::command]
pub fn cancel_folder_delete(device: State<'_, Device>, id: u64, token: String) {
    device.service.cancel_folder_delete(id, &token);
}

#[tauri::command]
pub async fn delete_folder(
    device: State<'_, Device>,
    id: u64,
    token: String,
) -> Result<(), String> {
    let service = device.service.clone();
    tokio::task::spawn_blocking(move || service.delete_folder(id, &token))
        .await
        .map_err(message)?
        .map_err(message)
}

#[tauri::command]
pub async fn list_folder(
    device: State<'_, Device>,
    id: u64,
    path: String,
) -> Result<Vec<Member>, String> {
    let root = device.service.received_folder(id).map_err(message)?;
    tokio::task::spawn_blocking(move || list(&root, &path))
        .await
        .map_err(message)?
        .map_err(message)
}

#[tauri::command]
pub async fn open_member(
    app: AppHandle,
    device: State<'_, Device>,
    id: u64,
    path: String,
) -> Result<(), String> {
    let root = device.service.received_folder(id).map_err(message)?;
    let file = member_path(&root, &path).map_err(message)?;
    apple::open(app, file).await.map_err(message)
}

#[tauri::command]
pub async fn share_member(
    app: AppHandle,
    device: State<'_, Device>,
    id: u64,
    path: String,
) -> Result<(), String> {
    let root = device.service.received_folder(id).map_err(message)?;
    let file = member_path(&root, &path).map_err(message)?;
    apple::share(app, file).await.map_err(message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    #[test]
    fn browse_only_regular_members_of_this_folder() -> Result<()> {
        let base = tempfile::tempdir()?;
        let root = base.path().join("Film");
        fs::create_dir_all(root.join("Subtitles"))?;
        fs::write(root.join("Video.mp4"), b"test")?;
        fs::write(root.join("Subtitles/en.srt"), b"caption")?;
        fs::write(base.path().join("outside"), b"outside")?;
        symlink("../outside", root.join("link"))?;
        symlink("..", root.join("up"))?;
        let entries = list(&root, "")?;
        assert_eq!(entries.len(), 2);
        assert!(entries[0].folder);
        assert_eq!(entries[1].name, "Video.mp4");
        assert_eq!(list(&root, "Subtitles")?[0].size, 7);
        assert_eq!(
            member_path(&root, "Subtitles/en.srt")?,
            root.join("Subtitles/en.srt")
        );
        for path in [
            "../outside",
            "up/outside",
            "/Video.mp4",
            "Subtitles",
            "link",
            "./Video.mp4",
            "Subtitles//en.srt",
        ] {
            assert!(member_path(&root, path).is_err(), "{path}");
        }
        assert!(list(&root, "up").is_err());
        Ok(())
    }
}
