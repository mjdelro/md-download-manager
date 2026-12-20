use std::path::{Path, PathBuf};
use std::process::Command;

use tracing::warn;

const FIREFOX_EXT_ID: &str = "md-download-manager@local";
const SIGNED_XPI_NAME: &str = "md-download-manager-0.1.0-signed.xpi";
const UNSIGNED_XPI_NAME: &str = "md-download-manager-0.1.0.xpi";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowserKind {
    Chromium,
    Firefox,
}

#[derive(Debug, Clone)]
pub struct BrowserTarget {
    pub id: String,
    pub name: String,
    pub kind: BrowserKind,
    pub executable: Option<PathBuf>,
    pub detected: bool,
    pub default_checked: bool,
    pub detail: String,
}

/// Detect installed system browsers, always keeping Chrome and Firefox as default checklist entries.
pub fn detect_browsers() -> Vec<BrowserTarget> {
    let mut targets = Vec::new();

    // Default entry 1: Google Chrome
    let chrome_exe = find_browser_exe(&[
        "google-chrome",
        "google-chrome-stable",
    ]);
    #[cfg(target_os = "macos")]
    let chrome_exe = chrome_exe.or_else(|| {
        find_macos_app("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome")
    });
    #[cfg(target_os = "windows")]
    let chrome_exe = chrome_exe.or_else(|| {
        find_windows_exe(&[
            r"Google\Chrome\Application\chrome.exe",
        ])
    });
    targets.push(BrowserTarget {
        id: "chrome".to_string(),
        name: "Google Chrome".to_string(),
        kind: BrowserKind::Chromium,
        detected: chrome_exe.is_some(),
        executable: chrome_exe,
        default_checked: true,
        detail: String::new(),
    });

    // Default entry 2: Mozilla Firefox
    let firefox_exe = find_browser_exe(&["firefox", "firefox-esr"]);
    #[cfg(target_os = "macos")]
    let firefox_exe = firefox_exe.or_else(|| {
        find_macos_app("/Applications/Firefox.app/Contents/MacOS/firefox")
    });
    #[cfg(target_os = "windows")]
    let firefox_exe = firefox_exe.or_else(|| {
        find_windows_exe(&[r"Mozilla Firefox\firefox.exe"])
    });
    targets.push(BrowserTarget {
        id: "firefox".to_string(),
        name: "Mozilla Firefox".to_string(),
        kind: BrowserKind::Firefox,
        detected: firefox_exe.is_some(),
        executable: firefox_exe,
        default_checked: true,
        detail: String::new(),
    });

    // Additional detected system browsers
    let extras: &[(&str, &str, BrowserKind, &[&str])] = &[
        ("chromium", "Chromium", BrowserKind::Chromium, &["chromium", "chromium-browser"]),
        ("brave", "Brave", BrowserKind::Chromium, &["brave-browser", "brave"]),
        ("edge", "Microsoft Edge", BrowserKind::Chromium, &["microsoft-edge", "microsoft-edge-stable"]),
        ("vivaldi", "Vivaldi", BrowserKind::Chromium, &["vivaldi", "vivaldi-stable"]),
        ("opera", "Opera", BrowserKind::Chromium, &["opera"]),
        ("librewolf", "LibreWolf", BrowserKind::Firefox, &["librewolf"]),
        ("zen", "Zen Browser", BrowserKind::Firefox, &["zen-browser", "zen"]),
    ];

    for (id, name, kind, bins) in extras {
        let exe = find_browser_exe(bins);
        #[cfg(target_os = "macos")]
        let exe = exe.or_else(|| match *id {
            "chromium" => find_macos_app("/Applications/Chromium.app/Contents/MacOS/Chromium"),
            "brave" => find_macos_app("/Applications/Brave Browser.app/Contents/MacOS/Brave Browser"),
            "edge" => find_macos_app("/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge"),
            "vivaldi" => find_macos_app("/Applications/Vivaldi.app/Contents/MacOS/Vivaldi"),
            "opera" => find_macos_app("/Applications/Opera.app/Contents/MacOS/Opera"),
            "librewolf" => find_macos_app("/Applications/LibreWolf.app/Contents/MacOS/librewolf"),
            "zen" => find_macos_app("/Applications/Zen Browser.app/Contents/MacOS/zen"),
            _ => None,
        });
        #[cfg(target_os = "windows")]
        let exe = exe.or_else(|| match *id {
            "chromium" => find_windows_exe(&[r"Chromium\Application\chrome.exe"]),
            "brave" => find_windows_exe(&[r"BraveSoftware\Brave-Browser\Application\brave.exe"]),
            "edge" => find_windows_exe(&[r"Microsoft\Edge\Application\msedge.exe"]),
            "vivaldi" => find_windows_exe(&[r"Vivaldi\Application\vivaldi.exe"]),
            "opera" => find_windows_exe(&[r"Opera\launcher.exe"]),
            "librewolf" => find_windows_exe(&[r"LibreWolf\librewolf.exe"]),
            _ => None,
        });

        if exe.is_some() {
            targets.push(BrowserTarget {
                id: (*id).to_string(),
                name: (*name).to_string(),
                kind: *kind,
                executable: exe,
                detected: true,
                default_checked: false,
                detail: "Detected on this system".to_string(),
            });
        }
    }

    for t in &mut targets {
        if t.detail.is_empty() {
            t.detail = if t.detected {
                "Detected on this system".to_string()
            } else {
                "Default option (not detected)".to_string()
            };
        }
    }

    targets
}

/// Sideload the browser extension into the selected browsers and return a concise summary.
pub fn sideload_selected(selected: &[BrowserTarget]) -> (bool, String) {
    if selected.is_empty() {
        return (false, "No browsers selected.".to_string());
    }

    let mut lines = Vec::new();
    let mut all_ok = true;

    for target in selected {
        let (ok, msg) = match target.kind {
            BrowserKind::Firefox => sideload_firefox(target),
            BrowserKind::Chromium => sideload_chromium(target),
        };
        if !ok {
            all_ok = false;
        }
        let icon = if ok { "✓" } else { "!" };
        lines.push(format!("{icon} {}: {msg}", target.name));
    }

    (all_ok, lines.join("\n"))
}

fn sideload_firefox(target: &BrowserTarget) -> (bool, String) {
    let xpi_src = find_signed_xpi().or_else(find_unsigned_xpi);
    let Some(xpi_path) = xpi_src else {
        return (
            false,
            format!("Extension package ({SIGNED_XPI_NAME}) not found."),
        );
    };

    // Copy to persistent app data folder so it stays available.
    let staged = stage_file(&xpi_path, SIGNED_XPI_NAME).unwrap_or(xpi_path);

    // Copy into any discovered profile extensions/ directories using the gecko addon ID.
    let mut copied_profiles = 0usize;
    for profile_dir in find_firefox_profiles(&target.id) {
        let ext_dir = profile_dir.join("extensions");
        if std::fs::create_dir_all(&ext_dir).is_ok() {
            let dest = ext_dir.join(format!("{FIREFOX_EXT_ID}.xpi"));
            if std::fs::copy(&staged, &dest).is_ok() {
                copied_profiles += 1;
            }
        }
    }

    // Launch browser with the XPI so Firefox prompts/confirms the sideloaded add-on.
    if let Some(exe) = &target.executable {
        if let Err(err) = Command::new(exe).arg(&staged).spawn() {
            warn!("failed to launch {} with xpi: {err}", target.name);
        }
        if copied_profiles > 0 {
            return (
                true,
                format!("Copied to {copied_profiles} profile(s) and opened in {}.", target.name),
            );
        }
        return (
            true,
            format!("Opened XPI in {} to finish installation.", target.name),
        );
    }

    if copied_profiles > 0 {
        (
            true,
            format!("Copied XPI to {copied_profiles} profile(s)."),
        )
    } else {
        (
            false,
            format!("Browser not found. Signed XPI saved at {}", staged.display()),
        )
    }
}

fn sideload_chromium(target: &BrowserTarget) -> (bool, String) {
    let Some(src_dir) = find_extension_dir() else {
        return (false, "Unpacked extension folder not found.".to_string());
    };

    let staged_dir = match stage_extension_dir(&src_dir) {
        Ok(d) => d,
        Err(err) => {
            warn!("failed to stage chromium extension: {err}");
            src_dir
        }
    };

    let ext_url = match target.id.as_str() {
        "brave" => "brave://extensions",
        "edge" => "edge://extensions",
        "vivaldi" => "vivaldi://extensions",
        "opera" => "opera://extensions",
        _ => "chrome://extensions",
    };

    if let Some(exe) = &target.executable {
        let load_arg = format!("--load-extension={}", staged_dir.display());
        let res = Command::new(exe).arg(&load_arg).arg(ext_url).spawn();
        if let Err(err) = res {
            warn!("failed to launch {}: {err}", target.name);
            return (
                false,
                format!("Failed to launch {}. Load unpacked from {}", target.name, staged_dir.display()),
            );
        }
        return (
            true,
            format!(
                "Staged at {} and launched {} (enable Developer Mode / Load unpacked if prompted).",
                staged_dir.display(),
                target.name
            ),
        );
    }

    (
        false,
        format!(
            "Browser not found. Extension staged at {} — load unpacked via {}.",
            staged_dir.display(),
            ext_url
        ),
    )
}

fn app_data_dir() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("md-download-manager")
}

fn paths_refer_to_same(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

fn stage_file(src: &Path, dest_name: &str) -> std::io::Result<PathBuf> {
    let data_dir = app_data_dir();
    std::fs::create_dir_all(&data_dir)?;
    let dest = data_dir.join(dest_name);
    if !paths_refer_to_same(src, &dest) {
        std::fs::copy(src, &dest)?;
    }
    Ok(dest)
}

fn stage_extension_dir(src: &Path) -> std::io::Result<PathBuf> {
    let dest = app_data_dir().join("extension");
    if paths_refer_to_same(src, &dest) {
        return Ok(dest);
    }
    copy_dir_recursive(src, &dest)?;
    Ok(dest)
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    if paths_refer_to_same(src, dst) {
        return Ok(());
    }
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        if paths_refer_to_same(&src_path, &dst_path) {
            continue;
        }
        if file_type.is_dir() {
            copy_dir_recursive(&src_path, &dst_path)?;
        } else {
            std::fs::copy(&src_path, &dst_path)?;
        }
    }
    Ok(())
}

fn find_extension_dir() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("extension"));
            candidates.push(dir.join("../share/md-download-manager/extension"));
            candidates.push(dir.join("../Resources/extension"));
            // Dev cargo layout: target/{debug,release}/md-download-manager
            if let Some(root) = dir.parent().and_then(|p| p.parent()) {
                candidates.push(root.join("extension"));
            }
        }
    }
    candidates.push(app_data_dir().join("extension"));
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("extension"));
    }

    candidates
        .into_iter()
        .find(|p| p.join("manifest.json").exists())
}

fn find_signed_xpi() -> Option<PathBuf> {
    find_xpi_by_name(SIGNED_XPI_NAME)
}

fn find_unsigned_xpi() -> Option<PathBuf> {
    find_xpi_by_name(UNSIGNED_XPI_NAME)
}

fn find_xpi_by_name(name: &str) -> Option<PathBuf> {
    let mut candidates = Vec::new();
    candidates.push(app_data_dir().join(name));
    if let Some(home) = dirs::home_dir() {
        candidates.push(home.join(name));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join(name));
            candidates.push(dir.join("../share/md-download-manager").join(name));
            candidates.push(dir.join("../Resources").join(name));
            if let Some(root) = dir.parent().and_then(|p| p.parent()) {
                candidates.push(root.join("dist").join(name));
            }
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("dist").join(name));
        candidates.push(cwd.join(name));
    }

    candidates.into_iter().find(|p| p.is_file())
}

fn find_firefox_profiles(browser_id: &str) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(home) = dirs::home_dir() {
        match browser_id {
            "librewolf" => {
                roots.push(home.join(".librewolf"));
                roots.push(home.join(".var/app/io.gitlab.librewolf-community/.librewolf"));
            }
            "zen" => {
                roots.push(home.join(".zen"));
                roots.push(home.join(".var/app/io.github.zen_browser.zen/.zen"));
            }
            _ => {
                roots.push(home.join(".mozilla/firefox"));
                roots.push(home.join(".config/mozilla/firefox"));
                roots.push(home.join(".var/app/org.mozilla.firefox/.mozilla/firefox"));
                #[cfg(target_os = "macos")]
                roots.push(home.join("Library/Application Support/Firefox/Profiles"));
            }
        }
    }
    #[cfg(target_os = "windows")]
    if let Some(roaming) = dirs::config_dir() {
        roots.push(roaming.join("Mozilla/Firefox/Profiles"));
    }

    let mut profiles = Vec::new();
    for root in roots {
        let Ok(entries) = std::fs::read_dir(&root) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.contains(".default") || path.join("prefs.js").exists() {
                    profiles.push(path);
                }
            }
        }
    }
    profiles
}

fn find_browser_exe(candidates: &[&str]) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        for bin in candidates {
            let full = dir.join(bin);
            if full.is_file() {
                return Some(full);
            }
            #[cfg(target_os = "windows")]
            {
                let exe = dir.join(format!("{bin}.exe"));
                if exe.is_file() {
                    return Some(exe);
                }
            }
        }
    }
    None
}

#[cfg(target_os = "macos")]
fn find_macos_app(path: &str) -> Option<PathBuf> {
    let p = PathBuf::from(path);
    if p.is_file() { Some(p) } else { None }
}

#[cfg(target_os = "windows")]
fn find_windows_exe(rel_paths: &[&str]) -> Option<PathBuf> {
    let mut bases = Vec::new();
    if let Some(pf) = std::env::var_os("PROGRAMFILES") {
        bases.push(PathBuf::from(pf));
    }
    if let Some(pfx86) = std::env::var_os("PROGRAMFILES(X86)") {
        bases.push(PathBuf::from(pfx86));
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        bases.push(PathBuf::from(local));
    }
    for base in bases {
        for rel in rel_paths {
            let full = base.join(rel);
            if full.is_file() {
                return Some(full);
            }
        }
    }
    None
}
