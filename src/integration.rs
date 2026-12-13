//! Optional OS integration: `.qdit` file associations and thumbnail handlers.
//!
//! Everything here is best-effort and user initiated. The editor itself works
//! without any of it; these helpers only make double-clicking and file-manager
//! previews behave like a native document format.

use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};

#[allow(dead_code)]
pub const QDIT_EXTENSION: &str = "qdit";
#[allow(dead_code)]
pub const QDIT_MIME: &str = "application/x-qdit";
#[allow(dead_code)]
pub const QDIT_UTI: &str = "rs.qdit.project";
#[allow(dead_code)]
pub const QDIT_BUNDLE_ID: &str = "rs.qdit.editor";

#[derive(Debug, Clone, Copy, Default)]
pub struct IntegrationStatus {
    pub file_association: bool,
    pub thumbnail_handler: bool,
}

pub fn status() -> IntegrationStatus {
    IntegrationStatus {
        file_association: file_association_installed(),
        thumbnail_handler: thumbnail_handler_installed(),
    }
}

pub fn platform_note() -> &'static str {
    #[cfg(windows)]
    {
        "Registers .qdit for the current Windows user and restarts Explorer so the thumbnail handler is loaded. Windows may still ask you to confirm the default app."
    }
    #[cfg(target_os = "macos")]
    {
        "Registers Qdit with LaunchServices and installs a Quick Look generator in your user Library."
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        "Installs a desktop entry, MIME type and thumbnailer in your user data directory."
    }
    #[cfg(not(any(windows, unix)))]
    {
        "System integration is not available on this platform."
    }
}

pub fn install_file_association() -> Result<()> {
    platform_install_file_association()
}

pub fn install_thumbnail_handler() -> Result<()> {
    platform_install_thumbnail_handler()
}

/// Remove every Qdit shell integration this user installed.
pub fn uninstall_integrations() -> Result<String> {
    platform_uninstall_integrations()
}

pub fn file_association_installed() -> bool {
    platform_file_association_installed()
}

pub fn thumbnail_handler_installed() -> bool {
    platform_thumbnail_handler_installed()
}

/// Extract the embedded BMP thumbnail from a `.qdit` file without parsing the
/// project JSON. Used by the Linux thumbnailer and the standalone CLI.
pub fn embedded_thumbnail(path: &Path) -> Result<Option<Vec<u8>>> {
    crate::model::Project::read_embedded_thumbnail(path)
}

// ---------------------------------------------------------------- Windows

#[cfg(windows)]
const PROG_ID: &str = "Qdit.Project";
#[cfg(windows)]
const THUMB_CLSID: &str = "{4C9B2F6E-7A3D-4F1B-9E52-8C6A1D2B7E30}";
#[cfg(windows)]
const THUMB_SHELLEX: &str = "{e357fccd-a995-4576-b01f-234630154e96}";

#[cfg(windows)]
fn hidden_command(program: &str) -> std::process::Command {
    use std::os::windows::process::CommandExt;
    let mut command = std::process::Command::new(program);
    command.creation_flags(0x0800_0000);
    command
}

#[cfg(windows)]
fn run(program: &str, args: &[&str]) -> Result<()> {
    let output = hidden_command(program)
        .args(args)
        .output()
        .with_context(|| format!("could not run {program}"))?;
    if output.status.success() {
        Ok(())
    } else {
        bail!(
            "{} failed: {}",
            program,
            String::from_utf8_lossy(&output.stderr).trim()
        )
    }
}

#[cfg(windows)]
fn reg(args: &[&str]) -> Result<()> {
    run("reg.exe", args)
}

#[cfg(windows)]
fn exe_path() -> Result<PathBuf> {
    std::env::current_exe().context("could not locate the Qdit executable")
}

#[cfg(windows)]
fn install_prog_id() -> Result<()> {
    let exe = exe_path()?;
    let exe = exe.to_string_lossy();
    reg(&[
        "add",
        "HKCU\\Software\\Classes\\.qdit",
        "/ve",
        "/d",
        PROG_ID,
        "/f",
    ])?;
    reg(&[
        "add",
        "HKCU\\Software\\Classes\\.qdit\\OpenWithProgids",
        "/v",
        PROG_ID,
        "/t",
        "REG_NONE",
        "/d",
        "",
        "/f",
    ])?;
    reg(&[
        "add",
        "HKCU\\Software\\Classes\\Qdit.Project",
        "/ve",
        "/d",
        "Qdit Project",
        "/f",
    ])?;
    reg(&[
        "add",
        "HKCU\\Software\\Classes\\Qdit.Project\\DefaultIcon",
        "/ve",
        "/d",
        &format!("\"{exe}\",0"),
        "/f",
    ])?;
    reg(&[
        "add",
        "HKCU\\Software\\Classes\\Qdit.Project\\shell\\open\\command",
        "/ve",
        "/d",
        &format!("\"{exe}\" \"%1\""),
        "/f",
    ])?;
    Ok(())
}

#[cfg(windows)]
fn platform_install_file_association() -> Result<()> {
    install_prog_id()
}

#[cfg(windows)]
fn thumbnail_dll() -> Result<PathBuf> {
    let path = crate::dirs::config_dir().join("qdit-thumbnail.dll");
    let bytes: &[u8] = include_bytes!(env!("QDIT_WINDOWS_THUMBNAIL"));
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&path, bytes).with_context(|| format!("could not write {}", path.display()))?;
    Ok(path)
}

#[cfg(windows)]
fn platform_install_thumbnail_handler() -> Result<()> {
    install_prog_id()?;
    let dll = thumbnail_dll()?;
    let dll = dll.to_string_lossy();
    let clsid = format!("HKCU\\Software\\Classes\\CLSID\\{THUMB_CLSID}");
    reg(&["add", &clsid, "/ve", "/d", "Qdit Project Thumbnail", "/f"])?;
    reg(&[
        "add",
        &format!("{clsid}\\InprocServer32"),
        "/ve",
        "/d",
        &dll,
        "/f",
    ])?;
    reg(&[
        "add",
        &format!("{clsid}\\InprocServer32"),
        "/v",
        "ThreadingModel",
        "/d",
        "Apartment",
        "/f",
    ])?;
    reg(&[
        "add",
        &format!("HKCU\\Software\\Classes\\Qdit.Project\\ShellEx\\{THUMB_SHELLEX}"),
        "/ve",
        "/d",
        THUMB_CLSID,
        "/f",
    ])?;
    reg(&[
        "add",
        &format!("HKCU\\Software\\Classes\\.qdit\\ShellEx\\{THUMB_SHELLEX}"),
        "/ve",
        "/d",
        THUMB_CLSID,
        "/f",
    ])?;
    let _ = reg(&[
        "add",
        &format!(
            "HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Shell Extensions\\Approved\\{THUMB_CLSID}"
        ),
        "/ve",
        "/d",
        "Qdit Project Thumbnail",
        "/f",
    ]);
    // Nudge Explorer so the new handler is picked up without a sign-out.
    let _ = run("ie4uinit.exe", &["-show"]);
    Ok(())
}

#[cfg(windows)]
fn delete_windows_thumbnail_cache() {
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        let explorer = PathBuf::from(local)
            .join("Microsoft")
            .join("Windows")
            .join("Explorer");
        if let Ok(entries) = std::fs::read_dir(explorer) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if name.starts_with("thumbcache_") && name.ends_with(".db") {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }
    }
    let _ = std::fs::remove_dir_all(crate::dirs::cache_dir().join("recents"));
}

#[cfg(windows)]
fn refresh_windows_shell() {
    // Thumbnail handlers are loaded by Explorer, and its thumbnail database
    // keeps stale results. Restart Explorer so the new registration and empty
    // cache take effect immediately. This is best-effort: a locked desktop
    // (for example during a policy-managed session) just falls back to the
    // icon refresh below.
    let stopped = hidden_command("taskkill.exe")
        .args(["/f", "/im", "explorer.exe"])
        .output()
        .map(|out| out.status.success())
        .unwrap_or(false);
    if stopped {
        std::thread::sleep(std::time::Duration::from_millis(350));
    }
    delete_windows_thumbnail_cache();
    let _ = hidden_command("explorer.exe").spawn();
    let _ = run("ie4uinit.exe", &["-show"]);
}

#[cfg(windows)]
fn platform_uninstall_integrations() -> Result<String> {
    let mut removed = Vec::new();
    for key in [
        "HKCU\\Software\\Classes\\.qdit",
        "HKCU\\Software\\Classes\\Qdit.Project",
        "HKCU\\Software\\Classes\\CLSID\\{4C9B2F6E-7A3D-4F1B-9E52-8C6A1D2B7E30}",
        "HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Shell Extensions\\Approved\\{4C9B2F6E-7A3D-4F1B-9E52-8C6A1D2B7E30}",
    ] {
        if reg(&["delete", key, "/f"]).is_ok() {
            removed.push(key);
        }
    }
    let dll = crate::dirs::config_dir().join("qdit-thumbnail.dll");
    let _ = std::fs::remove_file(&dll);
    refresh_windows_shell();
    Ok(if removed.is_empty() {
        "No Windows integration keys were present.".to_string()
    } else {
        format!("Removed {} Windows integration key(s).", removed.len())
    })
}

#[cfg(windows)]
fn platform_file_association_installed() -> bool {
    hidden_command("reg.exe")
        .args(["query", "HKCU\\Software\\Classes\\.qdit", "/ve"])
        .output()
        .map(|out| out.status.success())
        .unwrap_or(false)
}

#[cfg(windows)]
fn platform_thumbnail_handler_installed() -> bool {
    let dll = crate::dirs::config_dir().join("qdit-thumbnail.dll");
    dll.is_file()
        && hidden_command("reg.exe")
            .args([
                "query",
                &format!("HKCU\\Software\\Classes\\CLSID\\{THUMB_CLSID}\\InprocServer32"),
                "/ve",
            ])
            .output()
            .map(|out| out.status.success())
            .unwrap_or(false)
}

// ------------------------------------------------------------------ macOS

#[cfg(target_os = "macos")]
fn mac_home() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .context("HOME is not set")
}

#[cfg(target_os = "macos")]
fn app_bundle() -> Result<PathBuf> {
    let exe = std::env::current_exe()?;
    let mut cursor = exe.as_path();
    while let Some(parent) = cursor.parent() {
        if parent.extension().and_then(|ext| ext.to_str()) == Some("app") {
            return Ok(parent.to_path_buf());
        }
        cursor = parent;
    }
    bail!("Qdit is not running from a .app bundle")
}

#[cfg(target_os = "macos")]
fn run(program: &str, args: &[&str]) -> Result<()> {
    let output = std::process::Command::new(program)
        .args(args)
        .output()
        .with_context(|| format!("could not run {program}"))?;
    if output.status.success() {
        Ok(())
    } else {
        bail!(
            "{} failed: {}",
            program,
            String::from_utf8_lossy(&output.stderr).trim()
        )
    }
}

#[cfg(target_os = "macos")]
fn platform_install_file_association() -> Result<()> {
    let bundle = app_bundle()?;
    let _ = run(
        "/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister",
        &["-f", &bundle.to_string_lossy()],
    );
    // The secure LaunchServices handler list is the modern per-user default.
    run(
        "defaults",
        &[
            "write",
            "com.apple.LaunchServices/com.apple.launchservices.secure",
            "LSHandlers",
            "-array-add",
            &format!("{{LSHandlerContentType={QDIT_UTI};LSHandlerRoleAll={QDIT_BUNDLE_ID};}}"),
        ],
    )?;
    Ok(())
}

#[cfg(target_os = "macos")]
fn quicklook_bundle() -> Result<PathBuf> {
    Ok(mac_home()?
        .join("Library")
        .join("QuickLook")
        .join("Qdit.qlgenerator"))
}

#[cfg(target_os = "macos")]
fn platform_install_thumbnail_handler() -> Result<()> {
    let bundle = quicklook_bundle()?;
    let macos = bundle.join("Contents").join("MacOS");
    std::fs::create_dir_all(&macos)?;
    let executable = macos.join("qdit-thumbnail");
    #[cfg(qdit_macos_thumbnail)]
    {
        let bytes: &[u8] = include_bytes!(env!("QDIT_MACOS_THUMBNAIL"));
        std::fs::write(&executable, bytes)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = std::fs::metadata(&executable)?.permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(&executable, permissions)?;
        }
    }
    #[cfg(not(qdit_macos_thumbnail))]
    {
        bail!("this build does not contain the Quick Look thumbnail generator");
    }
    let plist = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleName</key><string>Qdit Thumbnail</string>
<key>CFBundleIdentifier</key><string>rs.qdit.thumbnail</string>
<key>CFBundlePackageType</key><string>QLGT</string>
<key>CFBundleExecutable</key><string>qdit-thumbnail</string>
<key>CFBundleVersion</key><string>1</string>
<key>CFBundleShortVersionString</key><string>1.0</string>
<key>QLThumbnailGenerationEnabled</key><true/>
<key>QLSupportsConcurrentRequests</key><true/>
<key>CFBundleDocumentTypes</key><array><dict>
<key>CFBundleTypeRole</key><string>QLGenerator</string>
<key>LSItemContentTypes</key><array><string>rs.qdit.project</string></array>
</dict></array>
</dict></plist>
"#;
    std::fs::write(bundle.join("Contents").join("Info.plist"), plist)?;
    let _ = run("qlmanage", &["-r"]);
    let _ = run("qlmanage", &["-r", "cache"]);
    Ok(())
}

#[cfg(target_os = "macos")]
fn platform_uninstall_integrations() -> Result<String> {
    let mut removed = 0usize;
    if let Ok(bundle) = quicklook_bundle()
        && std::fs::remove_dir_all(&bundle).is_ok()
    {
        removed += 1;
    }
    if let Ok(app) = app_bundle() {
        let _ = run(
            "/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister",
            &["-u", &app.to_string_lossy()],
        );
    }
    remove_mac_handler();
    Ok(format!(
        "Removed {removed} macOS integration bundle(s) and the LaunchServices handler."
    ))
}

#[cfg(target_os = "macos")]
fn platform_file_association_installed() -> bool {
    std::process::Command::new("defaults")
        .args([
            "read",
            "com.apple.LaunchServices/com.apple.launchservices.secure",
            "LSHandlers",
        ])
        .output()
        .map(|out| String::from_utf8_lossy(&out.stdout).contains(QDIT_BUNDLE_ID))
        .unwrap_or(false)
}

#[cfg(target_os = "macos")]
fn platform_thumbnail_handler_installed() -> bool {
    quicklook_bundle()
        .map(|bundle| {
            bundle
                .join("Contents")
                .join("MacOS")
                .join("qdit-thumbnail")
                .is_file()
        })
        .unwrap_or(false)
}

// ------------------------------------------------------------------ Linux

#[cfg(all(unix, not(target_os = "macos")))]
fn data_home() -> PathBuf {
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share")))
        .unwrap_or_else(|| PathBuf::from(".local/share"))
}

#[cfg(all(unix, not(target_os = "macos")))]
fn desktop_file() -> PathBuf {
    data_home().join("applications").join("qdit.desktop")
}

#[cfg(all(unix, not(target_os = "macos")))]
fn mime_file() -> PathBuf {
    data_home().join("mime/packages/qdit.xml")
}

#[cfg(all(unix, not(target_os = "macos")))]
fn thumbnailer_file() -> PathBuf {
    data_home().join("thumbnailers").join("qdit.thumbnailer")
}

#[cfg(all(unix, not(target_os = "macos")))]
fn run_quiet(program: &str, args: &[&str]) {
    let _ = std::process::Command::new(program).args(args).output();
}

#[cfg(all(unix, not(target_os = "macos")))]
fn platform_install_file_association() -> Result<()> {
    let exe = std::env::current_exe()?;
    let exe = exe.to_string_lossy();
    let desktop = desktop_file();
    if let Some(parent) = desktop.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(
        &desktop,
        format!(
            "[Desktop Entry]\nType=Application\nName=Qdit\nGenericName=Video Editor\nComment=Multi-track video editor with hardware accelerated encoding\nExec=\"{exe}\" %F\nIcon=qdit\nTerminal=false\nCategories=AudioVideo;Video;AudioVideoEditing;\nMimeType={QDIT_MIME};\n"
        ),
    )?;
    let mime = mime_file();
    if let Some(parent) = mime.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(
        &mime,
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<mime-info xmlns=\"http://www.freedesktop.org/standards/shared-mime-info\">\n  <mime-type type=\"{QDIT_MIME}\">\n    <comment>Qdit project</comment>\n    <glob pattern=\"*.qdit\"/>\n  </mime-type>\n</mime-info>\n"
        ),
    )?;
    run_quiet(
        "update-mime-database",
        &[&data_home().join("mime").to_string_lossy()],
    );
    run_quiet(
        "update-desktop-database",
        &[&data_home().join("applications").to_string_lossy()],
    );
    run_quiet("xdg-mime", &["default", "qdit.desktop", QDIT_MIME]);
    Ok(())
}

#[cfg(all(unix, not(target_os = "macos")))]
fn platform_install_thumbnail_handler() -> Result<()> {
    let exe = std::env::current_exe()?;
    let exe = exe.to_string_lossy();
    let file = thumbnailer_file();
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(
        &file,
        format!(
            "[Thumbnailer Entry]\nTryExec=\"{exe}\"\nExec=\"{exe}\" --thumbnail %i %o\nMimeType={QDIT_MIME};\n"
        ),
    )?;
    Ok(())
}

#[cfg(all(unix, not(target_os = "macos")))]
fn config_home() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .unwrap_or_else(|| PathBuf::from(".config"))
}

#[cfg(all(unix, not(target_os = "macos")))]
fn remove_mimeapps_entries(file: &Path) {
    let Ok(text) = std::fs::read_to_string(file) else {
        return;
    };
    let filtered: String = text
        .lines()
        .filter(|line| !line.contains(QDIT_MIME) && !line.contains("qdit.desktop"))
        .map(|line| format!("{line}\n"))
        .collect();
    let _ = std::fs::write(file, filtered);
}

#[cfg(all(unix, not(target_os = "macos")))]
fn platform_uninstall_integrations() -> Result<String> {
    let mut removed = 0usize;
    for file in [desktop_file(), mime_file(), thumbnailer_file()] {
        if std::fs::remove_file(&file).is_ok() {
            removed += 1;
        }
    }
    remove_mimeapps_entries(&config_home().join("mimeapps.list"));
    remove_mimeapps_entries(&data_home().join("applications").join("mimeapps.list"));
    run_quiet(
        "update-mime-database",
        &[&data_home().join("mime").to_string_lossy()],
    );
    run_quiet(
        "update-desktop-database",
        &[&data_home().join("applications").to_string_lossy()],
    );
    Ok(format!("Removed {removed} Linux integration file(s)."))
}

#[cfg(all(unix, not(target_os = "macos")))]
fn platform_file_association_installed() -> bool {
    std::process::Command::new("xdg-mime")
        .args(["query", "default", QDIT_MIME])
        .output()
        .map(|out| String::from_utf8_lossy(&out.stdout).contains("qdit.desktop"))
        .unwrap_or(false)
}

#[cfg(all(unix, not(target_os = "macos")))]
fn platform_thumbnail_handler_installed() -> bool {
    thumbnailer_file().is_file()
}

// --------------------------------------------------------------- fallback

#[cfg(not(any(windows, unix)))]
fn platform_install_file_association() -> Result<()> {
    bail!("file associations are not supported on this platform")
}
#[cfg(not(any(windows, unix)))]
fn platform_install_thumbnail_handler() -> Result<()> {
    bail!("thumbnail handlers are not supported on this platform")
}
#[cfg(not(any(windows, unix)))]
fn platform_file_association_installed() -> bool {
    false
}
#[cfg(not(any(windows, unix)))]
fn platform_thumbnail_handler_installed() -> bool {
    false
}
