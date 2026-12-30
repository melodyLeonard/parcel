use std::io::{Cursor, Read};

use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits};
use parcel_core::Network;
use qrcode::{Color, QrCode};
use tauri::{AppHandle, State};
use tauri_plugin_dialog::DialogExt;

use crate::Device;

const MAX_INPUT: u64 = 16 << 20;
const MAX_DECODED: u64 = 64 << 20;
const MAX_SIDE: u32 = 8192;
const MAX_PIXELS: u64 = 16_000_000;
const INVALID: &str = "This isn’t a valid Parcel invite.";
const UNREADABLE: &str = "Choose a PNG or JPEG image of a Parcel QR code.";
const TOO_LARGE: &str = "Image too large. Crop it around the QR code and try again.";

fn preview(text: &str, local: &str) -> Result<(String, String), String> {
    let (id, name) = Network::inspect_invite(text).map_err(|_| INVALID)?;
    if id == local {
        return Err("This code belongs to this device.".into());
    }
    Ok((id, name))
}

#[tauri::command]
pub fn preview_invite(
    device: State<'_, Device>,
    invite: String,
) -> Result<(String, String), String> {
    preview(&invite, &device.service.network().id())
}

pub fn validate_invite(text: &str) -> Result<String, String> {
    Network::inspect_invite(text).map_err(|_| INVALID)?;
    Ok(text.trim().to_owned())
}

fn matrix(invite: &str) -> Result<Vec<Vec<bool>>, String> {
    let code = QrCode::new(invite).map_err(|_| "Couldn’t create a QR code.")?;
    let side = code.width();
    Ok(code
        .into_colors()
        .chunks_exact(side)
        .map(|row| row.iter().map(|&color| color == Color::Dark).collect())
        .collect())
}

#[tauri::command]
pub async fn invite_qr(device: State<'_, Device>) -> Result<Vec<Vec<bool>>, String> {
    let invite = device.service.network().invite();
    tokio::task::spawn_blocking(move || matrix(&invite))
        .await
        .map_err(|_| "Couldn’t create a QR code.")?
}

fn decode(input: impl Read) -> Result<String, String> {
    let mut bytes = Vec::new();
    input
        .take(MAX_INPUT + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| UNREADABLE)?;
    if bytes.len() as u64 > MAX_INPUT {
        return Err(TOO_LARGE.into());
    }
    let format = image::guess_format(&bytes).map_err(|_| UNREADABLE)?;
    if !matches!(format, ImageFormat::Png | ImageFormat::Jpeg) {
        return Err(UNREADABLE.into());
    }
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_SIDE);
    limits.max_image_height = Some(MAX_SIDE);
    limits.max_alloc = Some(MAX_DECODED);
    let mut image = ImageReader::with_format(Cursor::new(bytes), format);
    image.limits(limits);
    let decoder = image.into_decoder().map_err(|e| match e {
        image::ImageError::Limits(_) => TOO_LARGE,
        _ => UNREADABLE,
    })?;
    let (w, h) = decoder.dimensions();
    if u64::from(w) * u64::from(h) > MAX_PIXELS || decoder.total_bytes() > MAX_DECODED {
        return Err(TOO_LARGE.into());
    }
    if w < 21 || h < 21 {
        return Err(UNREADABLE.into());
    }
    let gray = DynamicImage::from_decoder(decoder)
        .map_err(|_| UNREADABLE)?
        .into_luma8();
    let mut scanner = quircs::Quirc::new();
    let mut found = None;
    for code in scanner.identify(w as usize, h as usize, &gray).flatten() {
        let Ok(data) = code.decode() else { continue };
        let Ok(text) = std::str::from_utf8(&data.payload) else {
            continue;
        };
        let Ok(invite) = validate_invite(text) else {
            continue;
        };
        if found.as_ref().is_some_and(|other| other != &invite) {
            return Err("This image contains multiple Parcel invites. Crop it to one code.".into());
        }
        found = Some(invite);
    }
    found.ok_or_else(|| "No Parcel invite found. Try a clearer image of the QR code.".into())
}

#[tauri::command]
pub async fn import_invite_qr(app: AppHandle) -> Result<Option<String>, String> {
    tokio::task::spawn_blocking(move || {
        let Some(path) = app
            .dialog()
            .file()
            .set_title("Choose a Parcel QR code")
            .add_filter("QR images", &["png", "jpg", "jpeg"])
            .blocking_pick_file()
        else {
            return Ok(None);
        };
        #[cfg(target_os = "ios")]
        let _scope = crate::share::Scope::new(&app, &path);
        let (file, _) = crate::read_file(&app, &path).map_err(|_| UNREADABLE)?;
        if file.metadata().map_err(|_| UNREADABLE)?.len() > MAX_INPUT {
            return Err(TOO_LARGE.into());
        }
        decode(file).map(Some)
    })
    .await
    .map_err(|_| UNREADABLE)?
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{GrayImage, Luma};

    fn render(text: &str) -> GrayImage {
        let rows = matrix(text).unwrap();
        let n = rows.len() as u32;
        assert!(rows.iter().all(|row| row.len() == rows.len()));
        let side = (n + 8) * 6;
        GrayImage::from_fn(side, side, |x, y| {
            let (x, y) = (x / 6, y / 6);
            let dark = (4..n + 4).contains(&x)
                && (4..n + 4).contains(&y)
                && rows[y as usize - 4][x as usize - 4];
            Luma([if dark { 0 } else { 255 }])
        })
    }

    fn encoded(image: &GrayImage, format: ImageFormat) -> Vec<u8> {
        let mut data = Cursor::new(Vec::new());
        image.write_to(&mut data, format).unwrap();
        data.into_inner()
    }

    #[cfg(not(target_os = "android"))]
    #[tokio::test]
    async fn round_trip_preview_does_not_save_or_connect() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let sender = Network::loopback(&dir.path().join("a"), "Rémi’s iPad").await?;
        let receiver = Network::loopback(&dir.path().join("b"), "Mac").await?;
        let invite = sender.invite();
        let qr = render(&invite);
        for format in [ImageFormat::Png, ImageFormat::Jpeg] {
            let text = decode(&encoded(&qr, format)[..]).unwrap();
            assert_eq!(text, invite);
            assert_eq!(
                preview(&text, &receiver.id()).unwrap(),
                (sender.id(), sender.name().to_owned())
            );
            assert!(preview(&text, &sender.id()).is_err());
        }
        let other = render(&receiver.invite());
        let mut both = GrayImage::from_pixel(
            qr.width() + other.width(),
            qr.height().max(other.height()),
            Luma([255]),
        );
        image::imageops::replace(&mut both, &qr, 0, 0);
        image::imageops::replace(&mut both, &other, qr.width().into(), 0);
        let error = decode(&encoded(&both, ImageFormat::Png)[..]).unwrap_err();
        assert!(error.contains("multiple"));
        assert!(receiver.peers().is_empty() && sender.peers().is_empty());
        tokio::join!(sender.close(), receiver.close());
        Ok(())
    }

    #[test]
    fn rejects_unrelated_or_malformed_codes_and_oversized_images() {
        for text in [
            "https://example.org/",
            "parcel1-invalid",
            "parcel-direct1-x",
        ] {
            assert!(validate_invite(text).is_err());
            assert!(decode(&encoded(&render(text), ImageFormat::Png)[..]).is_err());
        }
        assert!(decode(&b"not an image"[..]).is_err());
        assert_eq!(decode(std::io::repeat(0)).unwrap_err(), TOO_LARGE);
        let too_wide = GrayImage::new(MAX_SIDE + 1, 1);
        assert_eq!(
            decode(&encoded(&too_wide, ImageFormat::Png)[..]).unwrap_err(),
            TOO_LARGE
        );
    }
}
