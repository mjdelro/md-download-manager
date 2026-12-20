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
        if let Err(err) = Command::new("cmd")
            .args(["/C", "start", ""])
            .arg(path)
            .spawn()
        {
            warn!("failed to open file {}: {err}", path.display());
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

        if !dbus_ok {
            if let Some(parent) = path.parent() {
                open_directory(parent);
            }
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
