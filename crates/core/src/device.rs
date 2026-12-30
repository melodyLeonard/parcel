#[cfg(target_os = "macos")]
fn local_name() -> Option<String> {
    let out = std::process::Command::new("/usr/sbin/scutil")
        .args(["--get", "ComputerName"])
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

#[cfg(target_os = "windows")]
fn local_name() -> Option<String> {
    std::env::var("COMPUTERNAME").ok()
}

#[cfg(target_os = "linux")]
fn local_name() -> Option<String> {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .map(|v| v.trim().into())
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
fn local_name() -> Option<String> {
    None
}

pub fn device_name() -> String {
    local_name()
        .filter(|name| parcel_network::valid_name(name))
        .unwrap_or_else(|| {
            match std::env::consts::OS {
                "macos" => "Mac",
                "windows" => "Windows PC",
                "linux" => "Linux PC",
                "android" => "Android",
                _ => "Parcel",
            }
            .to_owned()
        })
}
