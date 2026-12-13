//! Platform specific (but optional) helpers.
//!
//! Nothing here is required for the editor to work: these only improve device
//! reporting, hardware decode device selection, and console-window behaviour.
//! Every function is `cfg`-gated per OS so the crate builds everywhere.

#[cfg(target_os = "linux")]
use std::path::PathBuf;

/// Best-effort list of GPU names for the status bar.
pub fn detect_gpus() -> Vec<String> {
    let mut gpus = platform_gpus();
    gpus.retain(|g| !g.trim().is_empty());
    gpus.sort();
    gpus.dedup();
    gpus
}

#[cfg(windows)]
fn platform_gpus() -> Vec<String> {
    let mut cmd = crate::ff::app_cmd(std::path::Path::new("powershell"));
    cmd.args([
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        "Get-CimInstance Win32_VideoController | Select-Object -ExpandProperty Name",
    ]);
    cmd.stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .map(|out| {
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(target_os = "linux")]
fn platform_gpus() -> Vec<String> {
    let mut gpus = Vec::new();
    if let Ok(entries) = std::fs::read_dir("/sys/class/drm") {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.starts_with("card") || name.contains('-') {
                continue;
            }
            let vendor_path = entry.path().join("device/vendor");
            let Ok(vendor) = std::fs::read_to_string(vendor_path) else {
                continue;
            };
            let vendor = vendor.trim().to_ascii_lowercase();
            let label = match vendor.as_str() {
                "0x10de" => "NVIDIA",
                "0x1002" => "AMD",
                "0x8086" => "Intel",
                "0x13b5" => "ARM",
                _ => continue,
            };
            // GL renderer is more descriptive than the vendor id when available.
            let renderer = std::fs::read_to_string(entry.path().join("device/uevent"))
                .ok()
                .and_then(|text| {
                    text.lines()
                        .find(|l| l.starts_with("DRIVER="))
                        .map(|l| l.trim_start_matches("DRIVER=").to_string())
                });
            gpus.push(match renderer {
                Some(driver) => format!("{label} ({driver})"),
                None => label.to_string(),
            });
        }
    }
    gpus
}

#[cfg(target_os = "macos")]
fn platform_gpus() -> Vec<String> {
    let mut cmd = std::process::Command::new("system_profiler");
    cmd.args(["SPDisplaysDataType", "-detailLevel", "mini"]);
    cmd.output()
        .map(|out| {
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .filter_map(|line| {
                    line.trim()
                        .strip_prefix("Chipset Model:")
                        .map(|v| v.trim().to_string())
                })
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn platform_gpus() -> Vec<String> {
    Vec::new()
}

/// A DRM render node suitable for VAAPI, on Linux only.
#[cfg(target_os = "linux")]
pub fn vaapi_device() -> Option<PathBuf> {
    for index in 128..192 {
        let path = PathBuf::from(format!("/dev/dri/renderD{index}"));
        if path.exists() {
            return Some(path);
        }
    }
    None
}

#[cfg(not(target_os = "linux"))]
pub fn vaapi_device() -> Option<std::path::PathBuf> {
    None
}

/// Reveal a file in the platform file manager.
pub fn reveal_in_file_manager(path: &std::path::Path) {
    #[cfg(windows)]
    {
        let target = path.parent().unwrap_or(std::path::Path::new("."));
        let _ = std::process::Command::new("explorer").arg(target).spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open")
            .args(["-R", &path.to_string_lossy()])
            .spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let parent = path.parent().unwrap_or(std::path::Path::new("."));
        let _ = std::process::Command::new("xdg-open").arg(parent).spawn();
    }
}
