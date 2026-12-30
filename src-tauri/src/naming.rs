use std::{fs, io::Write, path::Path};

use anyhow::{ensure, Result};
use parcel_core::valid_name;
use tauri::AppHandle;

const FILE: &str = "device-name";

pub fn load(dir: &Path, default: &str) -> String {
    fs::read_to_string(dir.join(FILE))
        .ok()
        .filter(|name| valid_name(name))
        .unwrap_or_else(|| default.to_owned())
}

pub fn save(dir: &Path, name: &str, default: &str) -> Result<()> {
    ensure!(
        valid_name(name),
        "Choose a shorter name without control characters."
    );
    let path = dir.join(FILE);
    if name == default {
        return match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        };
    }
    let mut pending = tempfile::NamedTempFile::new_in(dir)?;
    pending.write_all(name.as_bytes())?;
    pending.persist(path)?;
    Ok(())
}

#[cfg(any(target_os = "ios", test))]
fn apple_name(name: &str, family: &str, hardware: &str) -> (String, &'static str) {
    let kind = if hardware.starts_with("iPad") || family == "iPad" {
        "tablet"
    } else {
        "iphone"
    };
    let name = name.trim();
    let display = if valid_name(name) && !matches!(name, "iPhone" | "iPad" | "iPod touch") {
        name
    } else {
        crate::apple_model::model(hardware).unwrap_or(if kind == "tablet" {
            "iPad"
        } else {
            "iPhone"
        })
    };
    (display.to_owned(), kind)
}

#[cfg(target_os = "ios")]
pub fn system(_: &AppHandle) -> (String, &'static str) {
    let device = objc2_ui_kit::UIDevice::currentDevice(
        objc2::MainThreadMarker::new().expect("UIKit main thread"),
    );
    let mut sys = std::mem::MaybeUninit::<libc::utsname>::uninit();
    let hardware = if unsafe { libc::uname(sys.as_mut_ptr()) } == 0 {
        let sys = unsafe { sys.assume_init() };
        unsafe { std::ffi::CStr::from_ptr(sys.machine.as_ptr()) }
            .to_string_lossy()
            .into_owned()
    } else {
        String::new()
    };
    apple_name(
        &device.name().to_string(),
        &device.model().to_string(),
        &hardware,
    )
}

#[cfg(target_os = "android")]
pub fn system(app: &AppHandle) -> (String, &'static str) {
    let name = crate::android::name(app).unwrap_or_default();
    let name = name.trim();
    let kind = if crate::android::is_tablet(app) {
        "tablet"
    } else {
        "smartphone"
    };
    (
        if valid_name(name) {
            name.to_owned()
        } else {
            parcel_core::device_name()
        },
        kind,
    )
}

#[cfg(desktop)]
pub fn system(_: &AppHandle) -> (String, &'static str) {
    let name = parcel_core::device_name();
    let lower = name.to_lowercase();
    let portable = ["book", "laptop", "thinkpad"]
        .iter()
        .any(|word| lower.contains(word));
    (name, if portable { "laptop" } else { "monitor" })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overrides_are_local_and_reset_to_the_latest_system_name() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let dir = dir.path();
        save(dir, "Río’s phone", "iPhone")?;
        assert!(save(dir, "invalid\nname", "iPhone").is_err());
        assert!(save(dir, &"📦".repeat(25), "iPhone").is_err());
        assert_eq!(load(dir, "iPhone"), "Río’s phone");
        save(dir, "iPhone", "iPhone")?;
        assert_eq!(load(dir, "New name"), "New name");
        fs::write(dir.join(FILE), "\n")?;
        assert_eq!(load(dir, "New name"), "New name");
        Ok(())
    }

    #[test]
    fn user_names_win_and_device_type_is_independent() {
        assert_eq!(
            apple_name("  Juniper ", "iPhone", "iPhone13,4"),
            ("Juniper".into(), "iphone")
        );
        assert_eq!(
            apple_name("iPhone", "iPhone", "iPhone13,4"),
            ("iPhone 12 Pro Max".into(), "iphone")
        );
        assert_eq!(
            apple_name("Library", "iPad", "iPad15,7"),
            ("Library".into(), "tablet")
        );
        assert_eq!(apple_name("iPad", "iPad", "iPad15,7").0, "iPad (A16)");
        assert_eq!(apple_name("", "iPad", "arm64").0, "iPad");
    }
}
