use std::path::Path;
use std::process::Command;

use tracing::warn;

/// Open a file with the OS default application.
pub fn open_file(path: &Path) {
    if !path.exists() {
        warn!("cannot open missing file: {}", path.display());
        return;
    }
    #[cfg(target_os = "linux")]
    {
        if let Err(err) = Command::new("xdg-open").arg(path).spawn() {
            warn!("failed to open file {}: {err}", path.display());
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Err(err) = Command::new("open").arg(path).spawn() {
            warn!("failed to open file {}: {err}", path.display());
        }
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::ffi::OsStrExt;

        #[link(name = "shell32")]
        unsafe extern "system" {
            fn ShellExecuteW(
                hwnd: *mut std::ffi::c_void,
                lp_operation: *const u16,
                lp_file: *const u16,
                lp_parameters: *const u16,
                lp_directory: *const u16,
                n_show_cmd: i32,
            ) -> isize;
        }

        const SW_SHOWNORMAL: i32 = 1;
        let op: Vec<u16> = std::ffi::OsStr::new("open")
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let file: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let rc = unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                op.as_ptr(),
                file.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            )
        };
        if rc <= 32 {
            warn!("failed to open file {} (ShellExecuteW code {rc})", path.display());
        }
    }
}

/// Open a directory in the OS file manager.
pub fn open_directory(dir: &Path) {
    #[cfg(target_os = "linux")]
    {
        if let Err(err) = Command::new("xdg-open").arg(dir).spawn() {
            warn!("failed to open directory {}: {err}", dir.display());
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Err(err) = Command::new("open").arg(dir).spawn() {
            warn!("failed to open directory {}: {err}", dir.display());
        }
    }
    #[cfg(target_os = "windows")]
    {
        if let Err(err) = Command::new("explorer").arg(dir).spawn() {
            warn!("failed to open directory {}: {err}", dir.display());
        }
    }
}

/// Reveal a specific file in the OS file manager (highlights the item when supported).
pub fn show_in_folder(path: &Path) {
    if !path.exists() {
        if let Some(parent) = path.parent() {
            open_directory(parent);
        }
        return;
    }

    #[cfg(target_os = "linux")]
    {
        // Try FreeDesktop FileManager1 DBus ShowItems first so the file is highlighted.
        let file_uri = path_to_file_uri(path);
        let dbus_ok = Command::new("gdbus")
            .args([
                "call",
                "--session",
                "--dest",
                "org.freedesktop.FileManager1",
                "--object-path",
                "/org/freedesktop/FileManager1",
                "--method",
                "org.freedesktop.FileManager1.ShowItems",
                &format!("['{file_uri}']"),
                "",
            ])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);

        if !dbus_ok
            && let Some(parent) = path.parent() {
                open_directory(parent);
            }
    }
    #[cfg(target_os = "macos")]
    {
        if let Err(err) = Command::new("open").args(["-R"]).arg(path).spawn() {
            warn!("failed to reveal {}: {err}", path.display());
        }
    }
    #[cfg(target_os = "windows")]
    {
        let arg = format!("/select,{}", path.display());
        if let Err(err) = Command::new("explorer").arg(arg).spawn() {
            warn!("failed to reveal {}: {err}", path.display());
        }
    }
}

#[cfg(target_os = "linux")]
fn path_to_file_uri(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let mut encoded = String::from("file://");
    for b in raw.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                encoded.push(b as char);
            }
            b'\'' => encoded.push_str("%27"),
            _ => {
                use std::fmt::Write;
                let _ = write!(&mut encoded, "%{b:02X}");
            }
        }
    }
    encoded
}

/// Send an OS desktop notification without blocking the UI thread.
pub fn send_notification(summary: &str, body: &str) {
    let summary = summary.to_string();
    let body = body.to_string();
    std::thread::spawn(move || {
        let res = notify_rust::Notification::new()
            .appname("MD Download Manager")
            .summary(&summary)
            .body(&body)
            .show();
        if let Err(err) = res {
            warn!("desktop notification failed: {err}");
        }
    });
}

/// Detect whether the OS is currently using dark mode (defaults to true for Warm Coal).
pub fn is_system_dark_mode() -> bool {
    #[cfg(target_os = "linux")]
    {
        if let Ok(out) = Command::new("gsettings")
            .args(["get", "org.gnome.desktop.interface", "color-scheme"])
            .output()
            && out.status.success() {
                let s = String::from_utf8_lossy(&out.stdout).to_ascii_lowercase();
                if s.contains("prefer-light") {
                    return false;
                }
                if s.contains("prefer-dark") {
                    return true;
                }
            }
        true
    }
    #[cfg(target_os = "macos")]
    {
        Command::new("defaults")
            .args(["read", "-g", "AppleInterfaceStyle"])
            .output()
            .map(|o| {
                o.status.success()
                    && String::from_utf8_lossy(&o.stdout)
                        .to_ascii_lowercase()
                        .contains("dark")
            })
            .unwrap_or(false)
    }
    #[cfg(target_os = "windows")]
    {
        Command::new("reg")
            .args([
                "query",
                r"HKCU\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize",
                "/v",
                "AppsUseLightTheme",
            ])
            .output()
            .map(|o| {
                let s = String::from_utf8_lossy(&o.stdout);
                s.contains("0x0")
            })
            .unwrap_or(true)
    }
}

/// Check whether autostart-on-login is currently enabled.
pub fn is_autostart_enabled() -> bool {
    #[cfg(target_os = "linux")]
    {
        if let Some(cfg) = dirs::config_dir() {
            return cfg
                .join("autostart")
                .join("md-download-manager.desktop")
                .exists();
        }
        false
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = dirs::home_dir() {
            return home
                .join("Library/LaunchAgents/com.mddownloadmanager.app.plist")
                .exists();
        }
        false
    }
    #[cfg(target_os = "windows")]
    {
        Command::new("reg")
            .args([
                "query",
                r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
                "/v",
                "MDDownloadManager",
            ])
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }
}

/// Enable or disable autostart-on-login for the current user.
pub fn set_autostart_enabled(enabled: bool) {
    let exe = std::env::current_exe().ok();

    #[cfg(target_os = "linux")]
    {
        let Some(cfg) = dirs::config_dir() else {
            return;
        };
        let path = cfg.join("autostart").join("md-download-manager.desktop");
        if enabled {
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let raw_exec = std::env::var_os("APPIMAGE")
                .filter(|v| !v.is_empty())
                .map(|v| v.to_string_lossy().into_owned())
                .or_else(|| exe.as_deref().map(|p| p.to_string_lossy().to_string()))
                .unwrap_or_else(|| "md-download-manager".to_string());
            let escaped = raw_exec
                .replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('`', "\\`")
                .replace('$', "\\$")
                .replace('%', "%%");
            let exec_path = if raw_exec.contains(' ') {
                format!("\"{escaped}\"")
            } else {
                escaped
            };
            let content = format!(
                "[Desktop Entry]\nType=Application\nName=MD Download Manager\nComment=Fast native multi-connection download manager\nExec={exec_path} --minimized\nIcon=md-download-manager\nCategories=Network;FileTransfer;\nTerminal=false\nStartupWMClass=md-download-manager\nX-GNOME-Autostart-enabled=true\n"
            );
            if let Err(err) = std::fs::write(&path, content) {
                warn!("failed to write autostart desktop entry: {err}");
            }
        } else if path.exists() {
            let _ = std::fs::remove_file(&path);
        }
    }

    #[cfg(target_os = "macos")]
    {
        let Some(home) = dirs::home_dir() else {
            return;
        };
        let path = home.join("Library/LaunchAgents/com.mddownloadmanager.app.plist");
        if enabled {
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let exec_path = exe
                .as_deref()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_default()
                .replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;")
                .replace('"', "&quot;")
                .replace('\'', "&apos;");
            let content = format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\"><dict><key>Label</key><string>com.mddownloadmanager.app</string><key>ProgramArguments</key><array><string>{exec_path}</string><string>--minimized</string></array><key>RunAtLoad</key><true/></dict></plist>\n"
            );
            let _ = std::fs::write(&path, content);
        } else if path.exists() {
            let _ = std::fs::remove_file(&path);
        }
    }

    #[cfg(target_os = "windows")]
    {
        if enabled {
            if let Some(p) = exe {
                let val = format!("\"{}\" --minimized", p.display());
                let _ = Command::new("reg")
                    .args([
                        "add",
                        r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
                        "/v",
                        "MDDownloadManager",
                        "/t",
                        "REG_SZ",
                        "/d",
                        &val,
                        "/f",
                    ])
                    .status();
            }
        } else {
            let _ = Command::new("reg")
                .args([
                    "delete",
                    r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
                    "/v",
                    "MDDownloadManager",
                    "/f",
                ])
                .status();
        }
    }
}
