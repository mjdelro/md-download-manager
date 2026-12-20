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
        use std::os::windows::ffi::OsStrExt;

        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetDiskFreeSpaceExW(
                lp_directory_name: *const u16,
                lp_free_bytes_available_to_caller: *mut u64,
                lp_total_number_of_bytes: *mut u64,
                lp_total_number_of_free_bytes: *mut u64,
            ) -> i32;
        }

        let wide: Vec<u16> = check_dir
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut free_avail: u64 = 0;
        let ok = unsafe {
            GetDiskFreeSpaceExW(
                wide.as_ptr(),
                &mut free_avail,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if ok != 0 {
            Some(free_avail)
        } else {
            None
        }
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
