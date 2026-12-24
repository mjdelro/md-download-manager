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
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let c_path = CString::new(check_dir.as_os_str().as_bytes()).ok()?;
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) };
        if rc != 0 {
            return None;
        }
        // f_bavail = blocks available to unprivileged user; f_frsize = fragment size.
        Some((stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64))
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

/// Pre-reserve contiguous disk blocks for `total_bytes` on `file` to reduce fragmentation
/// and catch out-of-space conditions upfront. Falls back to `set_len` when unsupported.
pub fn preallocate_file(file: &std::fs::File, total_bytes: u64) -> std::io::Result<()> {
    if total_bytes == 0 {
        return Ok(());
    }

    #[cfg(target_os = "linux")]
    {
        use std::os::unix::io::AsRawFd;
        let len = libc::off_t::try_from(total_bytes).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "preallocation size exceeds off_t range",
            )
        })?;
        let rc = unsafe { libc::fallocate(file.as_raw_fd(), 0, 0, len) };
        if rc == 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        let raw = err.raw_os_error();
        // Fall back gracefully on filesystems that don't support fallocate (e.g. FAT32, some FUSE).
        if raw == Some(libc::EOPNOTSUPP) || raw == Some(libc::ENOSYS) {
            return file.set_len(total_bytes);
        }
        // For ENOSPC or real I/O errors, fail fast.
        Err(err)
    }

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::io::AsRawHandle;

        #[repr(C)]
        struct FileAllocationInfo {
            allocation_size: i64,
        }

        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn SetFileInformationByHandle(
                h_file: *mut std::ffi::c_void,
                file_information_class: u32,
                lp_file_information: *const std::ffi::c_void,
                dw_buffer_size: u32,
            ) -> i32;
        }

        const FILE_ALLOCATION_INFO_CLASS: u32 = 5;
        let info = FileAllocationInfo {
            allocation_size: total_bytes.min(i64::MAX as u64) as i64,
        };
        let _ = unsafe {
            SetFileInformationByHandle(
                file.as_raw_handle(),
                FILE_ALLOCATION_INFO_CLASS,
                (&raw const info).cast(),
                std::mem::size_of::<FileAllocationInfo>() as u32,
            )
        };
        file.set_len(total_bytes)
    }

    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        file.set_len(total_bytes)
    }
}
