use anyhow::{ensure, Result};
use std::path::Path;

const LIMIT: u64 = 1024 * 1024;

pub fn thumbnail(path: &Path) -> Result<Vec<u8>> {
    #[cfg(target_os = "windows")]
    {
        use std::path::{Component, Prefix};
        ensure!(
            matches!(path.components().next(), Some(Component::Prefix(p))
                if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))),
            "Only local previews are supported"
        );
    }
    ensure!(
        path.is_absolute() && path.symlink_metadata()?.is_file(),
        "Invalid preview path"
    );
    let ext = path
        .extension()
        .and_then(|v| v.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let kind = match ext.as_str() {
        "jpg" | "jpeg" | "png" | "gif" | "webp" | "heic" | "avif" | "tif" | "tiff" | "bmp" => {
            Kind::Image
        }
        "mp4" | "m4v" | "mov" | "mkv" | "avi" | "webm" | "mp3" | "m4a" | "flac" | "ogg"
        | "opus" | "wav" => Kind::Media,
        "pdf" | "epub" | "cbz" | "djvu" => Kind::Book,
        _ => anyhow::bail!("No preview for this file type"),
    };
    preview(path, kind, &ext)
}

enum Kind {
    Image,
    Media,
    Book,
}

#[cfg(target_os = "windows")]
fn preview(path: &Path, _: Kind, _: &str) -> Result<Vec<u8>> {
    use windows::{
        core::HSTRING,
        Storage::{
            FileProperties::{ThumbnailMode, ThumbnailOptions, ThumbnailType},
            StorageFile,
            Streams::{Buffer, DataReader, InputStreamOptions},
        },
        Win32::System::WinRT::{RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED},
    };

    struct Apartment;
    impl Drop for Apartment {
        fn drop(&mut self) {
            unsafe { RoUninitialize() };
        }
    }
    unsafe { RoInitialize(RO_INIT_MULTITHREADED)? };
    let _apartment = Apartment;
    let file = StorageFile::GetFileFromPathAsync(&HSTRING::from(path.as_os_str()))?.join()?;
    let thumb = file
        .GetThumbnailAsync(
            ThumbnailMode::SingleItem,
            256,
            ThumbnailOptions::ResizeThumbnail,
        )?
        .join()?;
    ensure!(
        thumb.Type()? == ThumbnailType::Image,
        "No thumbnail available"
    );
    let size = thumb.Size()?;
    ensure!((1..=LIMIT).contains(&size), "Unexpected thumbnail size");
    let buf = thumb
        .ReadAsync(
            &Buffer::Create(size as u32)?,
            size as u32,
            InputStreamOptions::None,
        )?
        .join()?;
    ensure!(u64::from(buf.Length()?) == size, "Incomplete thumbnail");
    let mut bytes = vec![0; size as usize];
    DataReader::FromBuffer(&buf)?.ReadBytes(&mut bytes)?;
    Ok(bytes)
}

#[cfg(target_os = "linux")]
fn preview(path: &Path, kind: Kind, ext: &str) -> Result<Vec<u8>> {
    use image::{ImageFormat, ImageReader, Limits};
    use std::{
        io::Cursor,
        process::{Command, Stdio},
        sync::Mutex,
        time::{Duration, Instant},
    };

    static DECODER: Mutex<()> = Mutex::new(());
    let _decoder = DECODER.lock().unwrap_or_else(|e| e.into_inner());

    if matches!(ext, "png" | "jpeg" | "jpg") {
        ensure!(
            path.metadata()?.len() <= 64 * LIMIT,
            "Image too large to preview"
        );
        let mut limits = Limits::default();
        limits.max_alloc = Some(96 * LIMIT);
        limits.max_image_width = Some(16384);
        limits.max_image_height = Some(16384);
        let mut reader = ImageReader::open(path)?;
        reader.limits(limits);
        let mut out = Cursor::new(Vec::new());
        reader
            .decode()?
            .thumbnail(256, 256)
            .write_to(&mut out, ImageFormat::Png)?;
        return Ok(out.into_inner());
    }

    let input = format!("/input.{ext}");
    let output = "/out/thumb.png";
    let args: &[&str] = match kind {
        Kind::Image => &[
            "/usr/bin/gdk-pixbuf-thumbnailer",
            "-s",
            "256",
            &input,
            output,
        ],
        Kind::Book if ext == "epub" && Path::new("/usr/bin/gnome-epub-thumbnailer").is_file() => &[
            "/usr/bin/gnome-epub-thumbnailer",
            "-s",
            "256",
            &input,
            output,
        ],
        Kind::Book if ext == "pdf" && Path::new("/usr/bin/pdftoppm").is_file() => &[
            "/usr/bin/pdftoppm",
            "-singlefile",
            "-scale-to",
            "256",
            "-png",
            &input,
            "/out/thumb",
        ],
        Kind::Book => &["/usr/bin/evince-thumbnailer", "-s", "256", &input, output],
        Kind::Media
            if matches!(ext, "mp4" | "m4v" | "mov" | "mkv" | "avi" | "webm")
                && Path::new("/usr/bin/ffmpegthumbnailer").is_file() =>
        {
            &[
                "/usr/bin/ffmpegthumbnailer",
                "-s",
                "256",
                "-i",
                &input,
                "-o",
                output,
            ]
        }
        Kind::Media if Path::new("/usr/bin/ffmpeg").is_file() => &[
            "/usr/bin/ffmpeg",
            "-nostdin",
            "-protocol_whitelist",
            "file",
            "-i",
            &input,
            "-frames:v",
            "1",
            "-vf",
            "scale=256:256:force_original_aspect_ratio=decrease",
            output,
        ],
        Kind::Media => &[
            "/usr/bin/totem-video-thumbnailer",
            "-s",
            "256",
            &input,
            output,
        ],
    };
    ensure!(Path::new(args[0]).is_file(), "Thumbnailer unavailable");
    let dir = tempfile::tempdir()?;
    // Expose one input and an empty output directory to the decoder, with no network.
    let mut child = Command::new("/usr/bin/bwrap")
        .env_clear()
        .env("PATH", "/usr/bin")
        .env("HOME", "/tmp")
        .args([
            "--unshare-all",
            "--die-with-parent",
            "--new-session",
            "--ro-bind",
            "/usr",
            "/usr",
            "--ro-bind-try",
            "/lib",
            "/lib",
            "--ro-bind-try",
            "/lib64",
            "/lib64",
            "--ro-bind-try",
            "/etc/fonts",
            "/etc/fonts",
            "--proc",
            "/proc",
            "--dev",
            "/dev",
            "--tmpfs",
            "/tmp",
            "--chdir",
            "/",
            "--ro-bind",
        ])
        .arg(path)
        .arg(&input)
        .arg("--bind")
        .arg(dir.path())
        .arg("/out")
        .args([
            "--",
            "/usr/bin/prlimit",
            "--as=1073741824",
            "--fsize=1048576",
            "--cpu=4",
            "--",
        ])
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            ensure!(status.success(), "No preview available");
            break;
        }
        if start.elapsed() >= Duration::from_secs(6) {
            let _ = child.kill();
            let _ = child.wait();
            anyhow::bail!("Preview timed out");
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    let png = dir.path().join("thumb.png");
    let meta = png.symlink_metadata()?;
    ensure!(meta.is_file() && meta.len() <= LIMIT, "Invalid preview");
    let bytes = std::fs::read(png)?;
    ensure!(bytes.starts_with(b"\x89PNG\r\n\x1a\n"), "Invalid preview");
    Ok(bytes)
}
