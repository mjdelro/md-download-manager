use std::path::Path;

/// Return available free bytes on the filesystem containing `dir`, if determinable.
pub fn available_disk_bytes(dir: &Path) -> Option<u64> {
    let check_dir = if dir.exists() {
        dir
    } else {
        dir.ancestors().find(|p| p.exists()).unwrap_or(dir)
    };

    #[cfg(unix)]
    {
        let out = std::process::Command::new("df")
            .arg("-Pk")
            .arg(check_dir)
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let line = text.lines().nth(1)?;
        let cols: Vec<&str> = line.split_whitespace().collect();
        // POSIX `df -Pk`: Filesystem 1024-blocks Used Available Capacity Mounted
        let avail_kb = cols.get(3)?.parse::<u64>().ok()?;
        Some(avail_kb.saturating_mul(1024))
    }

    #[cfg(windows)]
    {
        let target = check_dir.to_string_lossy();
        let drive = target.chars().next()?;
        if !drive.is_ascii_alphabetic() {
            return None;
        }
        let script = format!("(Get-PSDrive -Name '{drive}').Free");
        let out = std::process::Command::new("powershell")
            .args(["-NoProfile", "-Command", &script])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        String::from_utf8_lossy(&out.stdout).trim().parse::<u64>().ok()
    }
}

/// Check whether `dir` has enough free space for `required_bytes` (with a small 1 MiB margin).
pub fn check_disk_space(dir: &Path, required_bytes: u64) -> std::result::Result<(), (u64, u64)> {
    const MARGIN: u64 = 1024 * 1024;
    if required_bytes == 0 {
        return Ok(());
    }
    if let Some(avail) = available_disk_bytes(dir) {
        let needed = required_bytes.saturating_add(MARGIN);
        if avail < needed {
            return Err((required_bytes, avail));
        }
    }
    Ok(())
}
