use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use md_core::DEFAULT_API_PORT;
use serde_json::{json, Value};

pub const NATIVE_HOST_NAME: &str = "com.mjdelro.md_download_manager";
const FIREFOX_EXT_ID: &str = "md-download-manager@local";
const MAX_MSG_BYTES: usize = 1024 * 1024;
const START_TIMEOUT: Duration = Duration::from_secs(8);

/// Run the browser Native Messaging host loop over stdin/stdout (4-byte LE length-prefixed JSON).
/// Must be called before initializing any logger that writes to stdout.
pub fn run_native_host() -> Result<(), Box<dyn std::error::Error>> {
    let mut stdin = io::stdin().lock();
    let mut stdout = io::stdout().lock();

    while let Some(msg) = read_message(&mut stdin)? {
        let action = msg
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("start");
        let resp = match action {
            "ping" => json!({
                "ok": true,
                "online": is_desktop_online(DEFAULT_API_PORT),
            }),
            "start" | "ensure_running" => handle_start(DEFAULT_API_PORT),
            other => json!({
                "ok": false,
                "error": format!("unknown action: {other}"),
            }),
        };
        write_message(&mut stdout, &resp)?;
    }
    Ok(())
}

fn handle_start(port: u16) -> Value {
    if is_desktop_online(port) {
        return json!({ "ok": true, "already_running": true });
    }
    let exe = std::env::var_os("APPIMAGE")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::current_exe().ok());
    let Some(exe) = exe else {
        return json!({ "ok": false, "error": "could not resolve executable path" });
    };
    let mut cmd = Command::new(&exe);
    cmd.arg("--minimized")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    if let Err(err) = cmd.spawn() {
        return json!({ "ok": false, "error": format!("failed to launch app: {err}") });
    }

    let deadline = Instant::now() + START_TIMEOUT;
    while Instant::now() < deadline {
        if is_desktop_online(port) {
            return json!({ "ok": true, "started": true });
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    json!({ "ok": false, "error": "app launched but loopback API did not come up in time" })
}

fn is_desktop_online(port: u16) -> bool {
    let addr: SocketAddr = ([127, 0, 0, 1], port).into();
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_millis(150)) else {
        return false;
    };
    let _ = stream.set_write_timeout(Some(Duration::from_millis(300)));
    let _ = stream.set_read_timeout(Some(Duration::from_millis(300)));
    if stream
        .write_all(b"GET /ping HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
        .is_err()
    {
        return false;
    }
    let _ = stream.flush();
    let mut resp = String::new();
    let _ = stream.read_to_string(&mut resp);
    resp.contains("\"md-download-manager\"")
}

fn read_message(reader: &mut impl Read) -> io::Result<Option<Value>> {
    let mut len_buf = [0u8; 4];
    match reader.read_exact(&mut len_buf) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_le_bytes(len_buf) as usize;
    if len == 0 || len > MAX_MSG_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid native message length: {len}"),
        ));
    }
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body)?;
    let val = serde_json::from_slice(&body)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    Ok(Some(val))
}

fn write_message(writer: &mut impl Write, val: &Value) -> io::Result<()> {
    let body = serde_json::to_vec(val)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let len = u32::try_from(body.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "message too large"))?;
    writer.write_all(&len.to_le_bytes())?;
    writer.write_all(&body)?;
    writer.flush()
}

/// Idempotently install the native messaging host wrapper script and browser host manifest(s).
pub fn install_native_host_manifests() {
    let exe = std::env::var_os("APPIMAGE")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::current_exe().ok());
    let Some(exe) = exe else {
        return;
    };
    let Some(data_dir) = dirs::data_local_dir().map(|d| d.join("md-download-manager")) else {
        return;
    };
    if std::fs::create_dir_all(&data_dir).is_err() {
        return;
    }

    let Some(wrapper_path) = write_wrapper_script(&data_dir, &exe) else {
        return;
    };
    let manifest_json = serde_json::to_string_pretty(&json!({
        "name": NATIVE_HOST_NAME,
        "description": "MD Download Manager native launcher host",
        "path": wrapper_path.to_string_lossy(),
        "type": "stdio",
        "allowed_extensions": [FIREFOX_EXT_ID]
    }))
    .unwrap_or_default();

    #[cfg(target_os = "linux")]
    {
        if let Some(home) = dirs::home_dir() {
            let candidates = [
                home.join(".mozilla/native-messaging-hosts"),
                home.join(".librewolf/native-messaging-hosts"),
                home.join(".zen/native-messaging-hosts"),
            ];
            for (idx, dir) in candidates.iter().enumerate() {
                if idx == 0 || dir.parent().is_some_and(|p| p.exists()) {
                    write_if_changed(&dir.join(format!("{NATIVE_HOST_NAME}.json")), &manifest_json);
                }
            }
        }
    }

    #[cfg(target_os = "macos")]
    {
        if let Some(home) = dirs::home_dir() {
            let dir = home.join("Library/Application Support/Mozilla/NativeMessagingHosts");
            write_if_changed(&dir.join(format!("{NATIVE_HOST_NAME}.json")), &manifest_json);
        }
    }

    #[cfg(target_os = "windows")]
    {
        let manifest_path = data_dir.join(format!("{NATIVE_HOST_NAME}.json"));
        write_if_changed(&manifest_path, &manifest_json);
        let key = format!(r"HKCU\Software\Mozilla\NativeMessagingHosts\{NATIVE_HOST_NAME}");
        let _ = Command::new("reg")
            .args([
                "add",
                &key,
                "/ve",
                "/t",
                "REG_SZ",
                "/d",
                &manifest_path.to_string_lossy(),
                "/f",
            ])
            .status();
    }
}

fn write_wrapper_script(data_dir: &Path, exe: &Path) -> Option<PathBuf> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let path = data_dir.join("native-host.sh");
        let escaped = exe.to_string_lossy().replace('\'', "'\\''");
        let content = format!("#!/bin/sh\nexec '{escaped}' --native-host \"$@\"\n");
        write_if_changed(&path, &content);
        if let Ok(meta) = std::fs::metadata(&path) {
            let mut perms = meta.permissions();
            perms.set_mode(0o755);
            let _ = std::fs::set_permissions(&path, perms);
        }
        Some(path)
    }
    #[cfg(windows)]
    {
        let path = data_dir.join("native-host.cmd");
        let content = format!("@echo off\r\n\"{}\" --native-host %*\r\n", exe.display());
        write_if_changed(&path, &content);
        Some(path)
    }
}

fn write_if_changed(path: &Path, content: &str) {
    if std::fs::read_to_string(path).ok().as_deref() == Some(content) {
        return;
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(path, content);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn framing_roundtrip() {
        let msg = json!({ "action": "ping", "ok": true });
        let mut buf = Vec::new();
        write_message(&mut buf, &msg).unwrap();
        let mut cursor = io::Cursor::new(buf);
        let decoded = read_message(&mut cursor).unwrap().unwrap();
        assert_eq!(decoded, msg);
        assert!(read_message(&mut cursor).unwrap().is_none());
    }
}
