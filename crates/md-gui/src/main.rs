#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod extensions;
mod native_host;
mod platform;
mod player;
mod tray;

use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use md_core::{
    check_for_update_with_extensions, download_update, expand_batch_urls, AddDownloadRequest,
    Category, Database, DownloadManager, DownloadSnapshot, DownloadStatus, EngineConfig,
    EtaTracker, RedownloadMode, SegmentState, UpdateInfo, VerificationStatus, CURRENT_VERSION,
    DEFAULT_API_PORT,
};
use slint::{Model, ModelRc, SharedString, VecModel};

slint::include_modules!();

const SPEED_PRESETS: [Option<u64>; 5] = [
    None,
    Some(1024 * 1024),
    Some(5 * 1024 * 1024),
    Some(10 * 1024 * 1024),
    Some(25 * 1024 * 1024),
];

const AUTO_RETRY_PRESETS: [Option<u64>; 6] = [
    None,
    Some(30),
    Some(60),
    Some(300),
    Some(1800),
    Some(3600),
];

struct UiModels {
    downloads: Rc<VecModel<DownloadItem>>,
    download_ids: Vec<String>,
    row_sigs: Vec<u64>,
    segments: Rc<VecModel<SegmentItem>>,
    last_seg_sig: u64,
    eta_tracker: EtaTracker,
}

impl UiModels {
    fn new() -> Self {
        Self {
            downloads: Rc::new(VecModel::default()),
            download_ids: Vec::new(),
            row_sigs: Vec::new(),
            segments: Rc::new(VecModel::default()),
            last_seg_sig: 0,
            eta_tracker: EtaTracker::new(),
        }
    }

    fn bind(&self, ui: &MainWindow) {
        ui.set_downloads(ModelRc::from(self.downloads.clone()));
        ui.set_selected_segments(ModelRc::from(self.segments.clone()));
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Handle browser Native Messaging before initializing logging so stdout stays clean.
    if std::env::args().any(|a| a == "--native-host") {
        return native_host::run_native_host();
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("md_core=info,md_gui=info")),
        )
        .init();

    let start_minimized = std::env::args().any(|a| a == "--minimized");
    let cli_url = std::env::args()
        .skip(1)
        .find(|a| a.starts_with("http://") || a.starts_with("https://"));

    // Single-instance check: if an instance is already running on the loopback port,
    // raise its window (and forward any CLI URL) instead of spawning a duplicate tray icon.
    if notify_existing_instance(DEFAULT_API_PORT, cli_url.as_deref()) {
        return Ok(());
    }

    let runtime = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?,
    );

    let data_dir = dirs::data_local_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("md-download-manager");
    install_panic_hook(data_dir.clone());
    let _ = md_core::cleanup_stale_extension_tmp(&data_dir.join("extension"));
    let db_path = data_dir.join("md.sqlite3");

    let db = Database::open(&db_path)?;
    let default_save_dir = db
        .get_setting("default_save_dir")
        .ok()
        .flatten()
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .or_else(dirs::download_dir)
        .unwrap_or_else(|| PathBuf::from("."));
    let mgr = {
        let _guard = runtime.enter();
        DownloadManager::new(db, EngineConfig::default())?
    };
    let _ = mgr.cleanup_orphaned_partials(&default_save_dir, Duration::from_secs(7 * 24 * 3600));
    native_host::install_native_host_manifests();
    if mgr.get_setting("autostart_initialized").ok().flatten().is_none() {
        platform::set_autostart_enabled(true);
        let _ = mgr.set_setting("autostart_initialized", "1");
    }
    let _sched = {
        let _guard = runtime.enter();
        mgr.spawn_scheduler_loop(Duration::from_secs(5))
    };

    #[cfg(target_os = "linux")]
    {
        use slint::winit_030::winit::platform::wayland::WindowAttributesExtWayland;
        use slint::winit_030::winit::platform::x11::WindowAttributesExtX11;
        let _ = slint::BackendSelector::new()
            .with_winit_window_attributes_hook(|attrs| {
                let attrs = WindowAttributesExtWayland::with_name(
                    attrs,
                    "md-download-manager",
                    "md-download-manager",
                );
                WindowAttributesExtX11::with_name(
                    attrs,
                    "md-download-manager",
                    "md-download-manager",
                )
            })
            .select();
        let _ = slint::set_xdg_app_id("md-download-manager");
    }

    let ui = MainWindow::new()?;
    let _api = {
        let _guard = runtime.enter();
        let ui_weak = ui.as_weak();
        let on_show: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            let ui_w = ui_weak.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui_w.upgrade() {
                    let _ = ui.show();
                }
            });
        });
        md_core::spawn_loopback_with_show(
            mgr.clone(),
            default_save_dir.clone(),
            DEFAULT_API_PORT,
            Some(on_show),
        )
    };
    ui.set_input_save_dir(SharedString::from(default_save_dir.to_string_lossy().as_ref()));
    if let Some(idx) = SPEED_PRESETS
        .iter()
        .position(|p| *p == mgr.speed_limit_bps())
    {
        ui.set_speed_limit_index(idx as i32);
    }
    if let Some(idx) = AUTO_RETRY_PRESETS
        .iter()
        .position(|p| *p == mgr.auto_retry_secs())
    {
        ui.set_auto_retry_index(idx as i32);
    }
    ui.set_open_on_boot(platform::is_autostart_enabled());
    ui.set_dark_mode(platform::is_system_dark_mode());
    ui.set_update_current_version(SharedString::from(CURRENT_VERSION));
    ui.set_update_sidebar_label(SharedString::from(format!("{CURRENT_VERSION} - latest version")));

    let models = Rc::new(std::cell::RefCell::new(UiModels::new()));
    models.borrow().bind(&ui);

    let music_player = player::MusicPlayer::new();
    let _player_timer = {
        let timer = slint::Timer::default();
        let ui_weak = ui.as_weak();
        let player_c = music_player.clone();
        timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(250),
            move || {
                let Some(ui) = ui_weak.upgrade() else {
                    return;
                };
                let snap = player_c.snapshot();
                if !snap.active && !ui.get_player_active() {
                    return;
                }
                ui.set_player_active(snap.active);
                ui.set_player_playing(snap.playing);
                ui.set_player_title(SharedString::from(snap.title.as_str()));
                ui.set_player_track_label(SharedString::from(snap.track_label()));
                ui.set_player_time_label(SharedString::from(snap.time_label()));
                ui.set_player_can_seek(snap.can_seek);
                if !ui.get_player_seeking() {
                    ui.set_player_progress(snap.progress());
                }
            },
        );
        timer
    };
    {
        let player_c = music_player.clone();
        ui.on_player_toggle_pause(move || {
            player_c.toggle_pause();
        });
    }
    {
        let player_c = music_player.clone();
        ui.on_player_stop(move || {
            player_c.stop();
        });
    }
    {
        let player_c = music_player.clone();
        ui.on_player_next(move || {
            player_c.next();
        });
    }
    {
        let player_c = music_player.clone();
        ui.on_player_prev(move || {
            player_c.prev();
        });
    }
    {
        let player_c = music_player.clone();
        ui.on_player_seek(move |frac| {
            player_c.seek_fraction(frac);
        });
    }
    {
        let player_c = music_player.clone();
        ui.on_player_volume_changed(move |vol| {
            player_c.set_volume(vol);
        });
    }

    let tray_handle: Arc<Mutex<Option<Arc<tray::TrayHandle>>>> = Arc::new(Mutex::new(None));
    #[cfg(target_os = "linux")]
    {
        let mgr_clone = mgr.clone();
        let dl_dir = default_save_dir.clone();
        let ui_weak = ui.as_weak();
        let rt = Arc::clone(&runtime);
        let tray_slot = Arc::clone(&tray_handle);
        runtime.spawn(async move {
            if let Some(handle) = tray::spawn_tray(mgr_clone, dl_dir, ui_weak, rt).await {
                *tray_slot.lock().unwrap() = Some(Arc::new(handle));
            }
        });
    }
    #[cfg(not(target_os = "linux"))]
    {
        if let Some(handle) = tray::spawn_tray_main_thread(
            mgr.clone(),
            default_save_dir.clone(),
            ui.as_weak(),
            Arc::clone(&runtime),
        ) {
            *tray_handle.lock().unwrap() = Some(Arc::new(handle));
        }
    }

    let latest_snapshots: Arc<Mutex<Vec<DownloadSnapshot>>> =
        Arc::new(Mutex::new(mgr.list_snapshots()));

    {
        let player_c = music_player.clone();
        let snaps_cache = Arc::clone(&latest_snapshots);
        ui.on_play_all_music(move || {
            let tracks = collect_music_tracks(&snaps_cache.lock().unwrap());
            player_c.play_queue(tracks, 0);
        });
    }
    {
        let player_c = music_player.clone();
        let snaps_cache = Arc::clone(&latest_snapshots);
        ui.on_play_track(move |id| {
            let id_str = id.to_string();
            let snaps = snaps_cache.lock().unwrap();
            let tracks = collect_music_tracks(&snaps);
            let start_idx = snaps
                .iter()
                .find(|s| s.id == id_str && s.status == DownloadStatus::Completed && s.category == Category::Music)
                .and_then(|target| {
                    let target_path = target.save_dir.join(&target.filename);
                    tracks.iter().position(|t| t.path == target_path)
                })
                .unwrap_or(0);
            player_c.play_queue(tracks, start_idx);
        });
    }

    let prev_statuses: Arc<Mutex<HashMap<String, DownloadStatus>>> = Arc::new(Mutex::new(
        latest_snapshots
            .lock()
            .unwrap()
            .iter()
            .map(|s| (s.id.clone(), s.status))
            .collect(),
    ));

    refresh_ui(&ui, &models, &latest_snapshots.lock().unwrap());

    if let Some(url) = cli_url {
        ui.set_input_url(SharedString::from(url));
        ui.set_show_add_dialog(true);
    }

    // Persist in system tray by default when closing the window (Exit from tray menu quits cleanly).
    {
        let tray_slot = Arc::clone(&tray_handle);
        ui.window().on_close_requested(move || {
            let has_tray = tray_slot.lock().unwrap().is_some();
            if has_tray {
                slint::CloseRequestResponse::HideWindow
            } else {
                let _ = slint::quit_event_loop();
                slint::CloseRequestResponse::HideWindow
            }
        });
    }

    // Push coalesced Arc<DownloadSnapshot> updates from tokio runtime onto Slint event loop.
    {
        let mut rx = mgr.subscribe_arc();
        let ui_weak = ui.as_weak();
        let snaps_cache = Arc::clone(&latest_snapshots);
        let tray_slot = Arc::clone(&tray_handle);
        let statuses_map = Arc::clone(&prev_statuses);
        let refresh_pending = Arc::new(AtomicBool::new(false));
        thread_local! {
            static UI_MODELS: std::cell::RefCell<Option<Rc<std::cell::RefCell<UiModels>>>> = const { std::cell::RefCell::new(None) };
        }
        UI_MODELS.with(|c| *c.borrow_mut() = Some(models.clone()));

        runtime.spawn(async move {
            let (tray_tx, mut tray_rx) =
                tokio::sync::watch::channel((0usize, "0 B/s".to_string()));
            let tray_slot_bg = Arc::clone(&tray_slot);
            tokio::spawn(async move {
                while tray_rx.changed().await.is_ok() {
                    let (count, speed_str) = tray_rx.borrow().clone();
                    let tray_opt = tray_slot_bg.lock().unwrap().clone();
                    if let Some(tray) = tray_opt {
                        tray.update(count, speed_str).await;
                    }
                }
            });

            let mut last_tray_update = Instant::now() - Duration::from_secs(10);
            let mut last_tray_active: usize = usize::MAX;

            loop {
                if rx.changed().await.is_err() {
                    break;
                }
                let arc_snaps = rx.borrow().clone();

                {
                    let mut prev = statuses_map.lock().unwrap();
                    let live_ids: std::collections::HashSet<&str> =
                        arc_snaps.iter().map(|s| s.id.as_str()).collect();
                    prev.retain(|id, _| live_ids.contains(id.as_str()));
                    for s in &arc_snaps {
                        let old = prev.insert(s.id.clone(), s.status);
                        if let Some(old_status) = old {
                            if old_status != DownloadStatus::Completed
                                && s.status == DownloadStatus::Completed
                            {
                                let body = match s.verification_status {
                                    VerificationStatus::ChecksumVerified => {
                                        format!("{} (SHA-256 verified)", s.filename)
                                    }
                                    VerificationStatus::Verified => {
                                        format!("{} (verified)", s.filename)
                                    }
                                    VerificationStatus::Failed => {
                                        format!("{} (verification failed!)", s.filename)
                                    }
                                    _ => s.filename.clone(),
                                };
                                platform::send_notification("Download Complete", &body);
                            } else if old_status != DownloadStatus::Failed
                                && s.status == DownloadStatus::Failed
                            {
                                let msg = s.error_message.as_deref().unwrap_or("Unknown error");
                                platform::send_notification(
                                    "Download Failed",
                                    &format!("{}: {msg}", s.filename),
                                );
                            }
                        }
                    }
                }

                let active_count = arc_snaps
                    .iter()
                    .filter(|s| matches!(s.status, DownloadStatus::Probing | DownloadStatus::Downloading))
                    .count();
                let total_speed: u64 = arc_snaps
                    .iter()
                    .filter(|s| matches!(s.status, DownloadStatus::Probing | DownloadStatus::Downloading))
                    .map(|s| s.speed_bps)
                    .sum();

                if active_count != last_tray_active || last_tray_update.elapsed() >= Duration::from_secs(1) {
                    last_tray_active = active_count;
                    last_tray_update = Instant::now();
                    let _ = tray_tx.send((active_count, format_speed(total_speed)));
                }

                *snaps_cache.lock().unwrap() = arc_snaps.iter().map(|s| (**s).clone()).collect();

                if !refresh_pending.swap(true, Ordering::AcqRel) {
                    let ui_weak = ui_weak.clone();
                    let snaps_cache = Arc::clone(&snaps_cache);
                    let flag = Arc::clone(&refresh_pending);
                    let _ = slint::invoke_from_event_loop(move || {
                        flag.store(false, Ordering::Release);
                        if let Some(ui) = ui_weak.upgrade() {
                            UI_MODELS.with(|c| {
                                if let Some(ref m) = *c.borrow() {
                                    let latest = snaps_cache.lock().unwrap().clone();
                                    refresh_ui(&ui, m, &latest);
                                }
                            });
                        }
                    });
                }
            }
        });
    }

    // Open Add Download dialog with clipboard URL auto-fill.
    {
        let ui_weak = ui.as_weak();
        ui.on_open_add_dialog(move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            if ui.get_input_url().trim().is_empty()
                && let Ok(mut cb) = arboard::Clipboard::new()
                    && let Ok(text) = cb.get_text() {
                        let t = text.trim();
                        if t.starts_with("http://") || t.starts_with("https://") {
                            ui.set_input_url(SharedString::from(t));
                        }
                    }
            ui.set_dialog_error(SharedString::from(""));
            ui.set_show_add_dialog(true);
        });
    }

    // Global speed limiter
    {
        let mgr_clone = mgr.clone();
        ui.on_speed_limit_changed(move |idx| {
            let limit = SPEED_PRESETS.get(idx as usize).copied().flatten();
            mgr_clone.set_speed_limit_bps(limit);
        });
    }
    {
        let mgr_clone = mgr.clone();
        ui.on_auto_retry_changed(move |idx| {
            let secs = AUTO_RETRY_PRESETS.get(idx as usize).copied().flatten();
            mgr_clone.set_auto_retry_secs(secs);
        });
    }

    // Open on boot (XDG autostart on Linux, LaunchAgent on macOS, Run key on Windows)
    {
        ui.on_autostart_toggled(move |enabled| {
            platform::set_autostart_enabled(enabled);
        });
    }

    // Software update checker & in-modal automatic updater
    let update_info_slot: Arc<Mutex<Option<UpdateInfo>>> = Arc::new(Mutex::new(None));
    let downloaded_update_path: Arc<Mutex<Option<PathBuf>>> = Arc::new(Mutex::new(None));

    let spawn_update_check = {
        let rt = Arc::clone(&runtime);
        let ui_weak = ui.as_weak();
        let info_slot = Arc::clone(&update_info_slot);
        let ext_data_dir = data_dir.clone();
        move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_update_checking(true);
                ui.set_update_error(SharedString::from(""));
                ui.set_update_sidebar_label(SharedString::from("Checking updates…"));
            }
            let ui_w = ui_weak.clone();
            let slot = Arc::clone(&info_slot);
            let ext_dir = ext_data_dir.clone();
            rt.spawn(async move {
                let (res, ext_note) = check_for_update_with_extensions(&ext_dir).await;
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = ui_w.upgrade() else {
                        return;
                    };
                    ui.set_update_checking(false);
                    match res {
                        Ok(info) => {
                            let avail = info.update_available;
                            ui.set_update_available(avail);
                            ui.set_update_latest_version(SharedString::from(info.latest_version.as_str()));
                            let suffix = ext_note
                                .as_deref()
                                .map(|n| format!("\n{n}"))
                                .unwrap_or_default();
                            if avail {
                                ui.set_update_sidebar_label(SharedString::from("Update available"));
                                ui.set_update_status_text(SharedString::from(format!(
                                    "Version {} is available and ready to install.{suffix}",
                                    info.latest_version
                                )));
                                if let Some(ref asset) = info.asset {
                                    ui.set_update_asset_name(SharedString::from(asset.name.as_str()));
                                    ui.set_update_asset_size(SharedString::from(format_bytes(asset.size)));
                                } else {
                                    ui.set_update_asset_name(SharedString::from(""));
                                    ui.set_update_asset_size(SharedString::from(""));
                                }
                            } else {
                                ui.set_update_sidebar_label(SharedString::from(format!(
                                    "{} - latest version",
                                    info.current_version
                                )));
                                ui.set_update_status_text(SharedString::from(format!(
                                    "You are running the latest version ({}).{suffix}",
                                    info.current_version
                                )));
                                ui.set_update_asset_name(SharedString::from(""));
                                ui.set_update_asset_size(SharedString::from(""));
                            }
                            *slot.lock().unwrap() = Some(info);
                        }
                        Err(err) => {
                            let suffix = ext_note
                                .as_deref()
                                .map(|n| format!("\n{n}"))
                                .unwrap_or_default();
                            ui.set_update_sidebar_label(SharedString::from(format!(
                                "{} - latest version",
                                CURRENT_VERSION
                            )));
                            ui.set_update_status_text(SharedString::from(format!(
                                "Could not check for updates right now.{suffix}"
                            )));
                            ui.set_update_error(SharedString::from(err.to_string()));
                        }
                    }
                });
            });
        }
    };

    // Check automatically once at startup.
    spawn_update_check();

    {
        let ui_weak = ui.as_weak();
        let check = spawn_update_check.clone();
        ui.on_open_update_dialog(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_show_update_dialog(true);
                if !ui.get_update_available() && !ui.get_update_checking() && !ui.get_update_ready() {
                    check();
                }
            }
        });
    }
    {
        let check = spawn_update_check;
        ui.on_check_for_updates(move || {
            check();
        });
    }
    {
        let ui_weak = ui.as_weak();
        let rt = Arc::clone(&runtime);
        let info_slot = Arc::clone(&update_info_slot);
        let dl_path_slot = Arc::clone(&downloaded_update_path);
        let updates_dir = data_dir.join("updates");
        ui.on_start_update_download(move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let asset = info_slot
                .lock()
                .unwrap()
                .as_ref()
                .and_then(|i| i.asset.clone());
            let Some(asset) = asset else {
                ui.set_update_error(SharedString::from(
                    "No direct installer asset found for this platform yet. Click Check Again or Release Page.",
                ));
                return;
            };

            ui.set_update_downloading(true);
            ui.set_update_ready(false);
            ui.set_update_progress(0.0);
            ui.set_update_progress_text(SharedString::from("Starting download…"));
            ui.set_update_error(SharedString::from(""));

            let ui_w = ui_weak.clone();
            let path_slot = Arc::clone(&dl_path_slot);
            let dir = updates_dir.clone();
            rt.spawn(async move {
                let mut last_pct: i32 = -1;
                let ui_prog = ui_w.clone();
                let res = download_update(&asset, &dir, move |done, total| {
                    let frac = if total > 0 {
                        (done as f64 / total as f64).clamp(0.0, 1.0) as f32
                    } else {
                        0.0
                    };
                    let pct = (frac * 100.0) as i32;
                    if pct != last_pct {
                        last_pct = pct;
                        let text = if total > 0 {
                            format!("{} / {} ({pct}%)", format_bytes(done), format_bytes(total))
                        } else {
                            format_bytes(done)
                        };
                        let u = ui_prog.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = u.upgrade() {
                                ui.set_update_progress(frac);
                                ui.set_update_progress_text(SharedString::from(text));
                            }
                        });
                    }
                })
                .await;

                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = ui_w.upgrade() else {
                        return;
                    };
                    ui.set_update_downloading(false);
                    match res {
                        Ok(path) => {
                            *path_slot.lock().unwrap() = Some(path.clone());
                            ui.set_update_progress(1.0);
                            ui.set_update_ready(true);
                            ui.set_update_progress_text(SharedString::from(format!(
                                "Downloaded: {}",
                                path.display()
                            )));
                            ui.set_update_status_text(SharedString::from(
                                "Update downloaded and ready to apply.",
                            ));
                        }
                        Err(err) => {
                            ui.set_update_error(SharedString::from(err.to_string()));
                            ui.set_update_progress_text(SharedString::from("Download failed."));
                        }
                    }
                });
            });
        });
    }
    {
        let dl_path_slot = Arc::clone(&downloaded_update_path);
        ui.on_apply_update(move || {
            let Some(path) = dl_path_slot.lock().unwrap().clone() else {
                return;
            };
            apply_downloaded_update(&path);
        });
    }
    {
        let info_slot = Arc::clone(&update_info_slot);
        ui.on_open_update_release_page(move || {
            let url = info_slot
                .lock()
                .unwrap()
                .as_ref()
                .map(|i| i.release_url.clone())
                .unwrap_or_else(|| {
                    "https://github.com/mjdelro/md-download-manager/releases".to_string()
                });
            open_url_in_browser(&url);
        });
    }

    // Install Browser Extensions modal
    let ext_targets: Arc<Mutex<Vec<(extensions::BrowserTarget, bool)>>> =
        Arc::new(Mutex::new(Vec::new()));

    {
        let ui_weak = ui.as_weak();
        let mgr_clone = mgr.clone();
        ui.on_open_host_settings_dialog(move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            ui.set_host_settings_error(SharedString::from(""));
            push_host_settings(&ui, &mgr_clone);
            ui.set_show_host_settings_dialog(true);
        });
    }
    {
        let ui_weak = ui.as_weak();
        let mgr_clone = mgr.clone();
        ui.on_clear_host_backoff(move |host| {
            let _ = mgr_clone.clear_host_limit(host.as_str());
            if let Some(ui) = ui_weak.upgrade() {
                push_host_settings(&ui, &mgr_clone);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let mgr_clone = mgr.clone();
        ui.on_clear_all_host_backoffs(move || {
            let _ = mgr_clone.clear_all_host_limits();
            if let Some(ui) = ui_weak.upgrade() {
                push_host_settings(&ui, &mgr_clone);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let mgr_clone = mgr.clone();
        ui.on_save_host_rule(move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let host = ui.get_host_rule_input().trim().to_ascii_lowercase();
            if host.is_empty() {
                ui.set_host_settings_error(SharedString::from("Enter a host name."));
                return;
            }
            let conns = match ui.get_host_conns_input().trim().parse::<u32>() {
                Ok(v) if (1..=32).contains(&v) => v,
                _ => {
                    ui.set_host_settings_error(SharedString::from(
                        "Connections must be a number from 1 to 32.",
                    ));
                    return;
                }
            };
            let mut rule = mgr_clone
                .get_host_rule(&host)
                .ok()
                .flatten()
                .unwrap_or_else(|| md_core::HostRule {
                    host: host.clone(),
                    ..Default::default()
                });
            rule.max_connections_per_file = Some(conns);
            if let Err(err) = mgr_clone.set_host_rule(&rule) {
                ui.set_host_settings_error(SharedString::from(err.to_string()));
                return;
            }
            ui.set_host_rule_input(SharedString::from(""));
            ui.set_host_settings_error(SharedString::from(""));
            push_host_settings(&ui, &mgr_clone);
        });
    }
    {
        let ui_weak = ui.as_weak();
        let mgr_clone = mgr.clone();
        ui.on_delete_host_rule(move |host| {
            let _ = mgr_clone.delete_host_rule(host.as_str());
            if let Some(ui) = ui_weak.upgrade() {
                push_host_settings(&ui, &mgr_clone);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let targets_slot = Arc::clone(&ext_targets);
        ui.on_open_ext_install_dialog(move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let detected: Vec<(extensions::BrowserTarget, bool)> = extensions::detect_browsers()
                .into_iter()
                .map(|b| {
                    let checked = b.default_checked;
                    (b, checked)
                })
                .collect();
            *targets_slot.lock().unwrap() = detected.clone();
            push_browser_items(&ui, &detected);
            ui.set_ext_install_status(SharedString::from(""));
            ui.set_ext_install_done(false);
            ui.set_ext_install_ok(true);
            ui.set_show_ext_install_dialog(true);
        });
    }
    {
        let ui_weak = ui.as_weak();
        let targets_slot = Arc::clone(&ext_targets);
        ui.on_toggle_ext_browser(move |idx, checked| {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let mut list = targets_slot.lock().unwrap();
            if let Some(entry) = list.get_mut(idx as usize) {
                entry.1 = checked;
            }
            push_browser_items(&ui, &list);
            ui.set_ext_install_done(false);
        });
    }
    {
        let ui_weak = ui.as_weak();
        let targets_slot = Arc::clone(&ext_targets);
        let rt = Arc::clone(&runtime);
        let ui_weak_cb = ui_weak.clone();
        ui.on_submit_ext_install(move || {
            let Some(ui) = ui_weak_cb.upgrade() else {
                return;
            };
            let selected: Vec<extensions::BrowserTarget> = targets_slot
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, checked)| *checked)
                .map(|(b, _)| b.clone())
                .collect();
            if selected.is_empty() {
                ui.set_ext_install_ok(false);
                ui.set_ext_install_status(SharedString::from("No browsers selected."));
                ui.set_ext_install_done(true);
                return;
            }
            ui.set_ext_install_done(false);
            ui.set_ext_install_ok(true);
            ui.set_ext_install_status(SharedString::from(
                "Downloading latest extensions from GitHub…",
            ));
            let ui_w = ui_weak_cb.clone();
            rt.spawn(async move {
                let (ok, summary) = extensions::sideload_selected_latest(&selected).await;
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_w.upgrade() {
                        ui.set_ext_install_ok(ok);
                        ui.set_ext_install_status(SharedString::from(summary));
                        ui.set_ext_install_done(true);
                    }
                });
            });
        });
    }

    // Category right-click context menu & pill-based Extension Editor
    let cat_ext_draft: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

    {
        let default_dir = default_save_dir.clone();
        ui.on_cat_open_folder(move |cat_key| {
            let cat = Category::parse(cat_key.as_str());
            let dir = cat.save_dir_for(&default_dir);
            let _ = std::fs::create_dir_all(&dir);
            platform::open_directory(&dir);
        });
    }
    {
        let mgr_clone = mgr.clone();
        let ui_weak = ui.as_weak();
        let draft = Arc::clone(&cat_ext_draft);
        ui.on_cat_open_extensions(move |cat_key| {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let cat = Category::parse(cat_key.as_str());
            let exts = mgr_clone.get_category_extensions(cat);
            *draft.lock().unwrap() = exts.clone();
            ui.set_cat_ext_key(cat_key);
            ui.set_cat_ext_title(SharedString::from(cat.display_name()));
            ui.set_cat_ext_input(SharedString::from(""));
            push_pill_rows(&ui, &exts);
            ui.set_show_cat_ext_dialog(true);
        });
    }
    {
        let ui_weak = ui.as_weak();
        let draft = Arc::clone(&cat_ext_draft);
        ui.on_cat_ext_commit(move |raw| {
            let s = raw.to_string();
            if !s.contains(' ') && !s.contains(',') && !s.contains(';') {
                return;
            }
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let parts: Vec<&str> = s.split([' ', ',', ';']).collect();
            let trailing = if s.ends_with(' ') || s.ends_with(',') || s.ends_with(';') {
                ""
            } else {
                parts.last().copied().unwrap_or("")
            };
            let complete_count = if trailing.is_empty() {
                parts.len()
            } else {
                parts.len().saturating_sub(1)
            };

            let mut list = draft.lock().unwrap();
            for p in &parts[..complete_count] {
                if let Some(ext) = Category::normalize_extension(p)
                    && !list.contains(&ext) {
                        list.push(ext);
                    }
            }
            push_pill_rows(&ui, &list);
            ui.set_cat_ext_input(SharedString::from(trailing));
        });
    }
    {
        let ui_weak = ui.as_weak();
        let draft = Arc::clone(&cat_ext_draft);
        ui.on_cat_ext_remove(move |ext| {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let target = ext.to_string();
            let mut list = draft.lock().unwrap();
            list.retain(|e| e != &target);
            push_pill_rows(&ui, &list);
        });
    }
    {
        let mgr_clone = mgr.clone();
        let ui_weak = ui.as_weak();
        let draft = Arc::clone(&cat_ext_draft);
        ui.on_cat_ext_save(move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let cat = Category::parse(ui.get_cat_ext_key().as_str());
            let mut list = draft.lock().unwrap().clone();
            let leftover = ui.get_cat_ext_input().to_string();
            for part in leftover.split([' ', ',', ';']) {
                if let Some(ext) = Category::normalize_extension(part)
                    && !list.contains(&ext) {
                        list.push(ext);
                    }
            }
            let _ = mgr_clone.set_category_extensions(cat, list);
            ui.set_cat_ext_input(SharedString::from(""));
            ui.set_show_cat_ext_dialog(false);
        });
    }
    {
        let mgr_clone = mgr.clone();
        let ui_weak = ui.as_weak();
        let snaps_cache = Arc::clone(&latest_snapshots);
        let models_c = models.clone();
        let rt = Arc::clone(&runtime);
        ui.on_cat_delete(move |cat_key, delete_files| {
            let cat = Category::parse(cat_key.as_str());
            {
                let mut snaps = snaps_cache.lock().unwrap();
                snaps.retain(|s| s.category != cat);
                if let Some(ui) = ui_weak.upgrade() {
                    let sel = ui.get_selected_id().to_string();
                    if !snaps.iter().any(|s| s.id == sel) {
                        ui.set_selected_id(SharedString::from(""));
                    }
                    refresh_ui(&ui, &models_c, &snaps);
                }
            }
            let _guard = rt.enter();
            let _ = mgr_clone.delete_category(cat, delete_files);
        });
    }

    // Copy full SHA-256
    {
        let ui_weak = ui.as_weak();
        let snaps_cache = Arc::clone(&latest_snapshots);
        let rt = Arc::clone(&runtime);
        ui.on_copy_sha256(move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let selected = ui.get_selected_id().to_string();
            let full_hash = snaps_cache
                .lock()
                .unwrap()
                .iter()
                .find(|s| s.id == selected)
                .and_then(|s| s.actual_sha256.clone());
            if let Some(hash) = full_hash
                && let Ok(mut cb) = arboard::Clipboard::new() {
                    let _ = cb.set_text(hash);
                    ui.set_copy_feedback(SharedString::from("Copied!"));
                    let ui_weak_reset = ui.as_weak();
                    rt.spawn(async move {
                        tokio::time::sleep(Duration::from_secs(2)).await;
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = ui_weak_reset.upgrade() {
                                ui.set_copy_feedback(SharedString::from(""));
                            }
                        });
                    });
                }
        });
    }

    // Filter / Search / Sort / Select
    {
        let ui_weak = ui.as_weak();
        let snaps_cache = Arc::clone(&latest_snapshots);
        let models_c = models.clone();
        ui.on_filter_changed(move |filter| {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_active_filter(filter);
                refresh_ui(&ui, &models_c, &snaps_cache.lock().unwrap());
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let snaps_cache = Arc::clone(&latest_snapshots);
        let models_c = models.clone();
        ui.on_search_changed(move |query| {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_search_query(query);
                refresh_ui(&ui, &models_c, &snaps_cache.lock().unwrap());
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let snaps_cache = Arc::clone(&latest_snapshots);
        let models_c = models.clone();
        ui.on_sort_changed(move |col| {
            if let Some(ui) = ui_weak.upgrade() {
                if ui.get_sort_by() == col {
                    ui.set_sort_asc(!ui.get_sort_asc());
                } else {
                    ui.set_sort_by(col.clone());
                    ui.set_sort_asc(col != "date");
                }
                refresh_ui(&ui, &models_c, &snaps_cache.lock().unwrap());
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let snaps_cache = Arc::clone(&latest_snapshots);
        let models_c = models.clone();
        ui.on_select_download(move |id| {
            if let Some(ui) = ui_weak.upgrade() {
                if ui.get_selected_id() == id {
                    ui.set_selected_id(SharedString::from(""));
                } else {
                    ui.set_selected_id(id);
                }
                models_c.borrow_mut().last_seg_sig = 0;
                refresh_ui(&ui, &models_c, &snaps_cache.lock().unwrap());
            }
        });
    }

    // Optimistic Pause / Resume / Verify / Clear Completed / Remove / Redownload
    {
        let mgr_clone = mgr.clone();
        let ui_weak = ui.as_weak();
        let snaps_cache = Arc::clone(&latest_snapshots);
        let models_c = models.clone();
        let rt = Arc::clone(&runtime);
        ui.on_pause_download(move |id| {
            let id_str = id.to_string();
            {
                let mut snaps = snaps_cache.lock().unwrap();
                if let Some(s) = snaps.iter_mut().find(|s| s.id == id_str) {
                    if matches!(s.status, DownloadStatus::Downloading | DownloadStatus::Probing | DownloadStatus::Queued) {
                        s.status = DownloadStatus::Paused;
                        s.speed_bps = 0;
                        s.active_connections = 0;
                    } else if matches!(s.status, DownloadStatus::Paused | DownloadStatus::Failed) {
                        s.status = DownloadStatus::Probing;
                        drop(snaps);
                        let _guard = rt.enter();
                        let _ = mgr_clone.resume_download(&id_str);
                        if let Some(ui) = ui_weak.upgrade() {
                            refresh_ui(&ui, &models_c, &snaps_cache.lock().unwrap());
                        }
                        return;
                    }
                }
                if let Some(ui) = ui_weak.upgrade() {
                    refresh_ui(&ui, &models_c, &snaps);
                }
            }
            let _guard = rt.enter();
            let _ = mgr_clone.pause_download(&id_str);
        });
    }
    {
        let mgr_clone = mgr.clone();
        let ui_weak = ui.as_weak();
        let snaps_cache = Arc::clone(&latest_snapshots);
        let models_c = models.clone();
        let rt = Arc::clone(&runtime);
        ui.on_resume_download(move |id| {
            let id_str = id.to_string();
            {
                let mut snaps = snaps_cache.lock().unwrap();
                if let Some(s) = snaps.iter_mut().find(|s| s.id == id_str) {
                    s.status = DownloadStatus::Probing;
                    s.error_message = None;
                }
                if let Some(ui) = ui_weak.upgrade() {
                    refresh_ui(&ui, &models_c, &snaps);
                }
            }
            let _guard = rt.enter();
            let _ = mgr_clone.resume_download(&id_str);
        });
    }
    {
        let mgr_clone = mgr.clone();
        let ui_weak = ui.as_weak();
        let snaps_cache = Arc::clone(&latest_snapshots);
        let models_c = models.clone();
        let rt = Arc::clone(&runtime);
        ui.on_verify_download(move |id| {
            let id_str = id.to_string();
            {
                let mut snaps = snaps_cache.lock().unwrap();
                if let Some(s) = snaps.iter_mut().find(|s| s.id == id_str) {
                    s.verification_status = VerificationStatus::Verifying;
                    s.error_message = None;
                }
                if let Some(ui) = ui_weak.upgrade() {
                    refresh_ui(&ui, &models_c, &snaps);
                }
            }
            let _guard = rt.enter();
            let _ = mgr_clone.verify_download(&id_str);
        });
    }
    {
        let mgr_clone = mgr.clone();
        let ui_weak = ui.as_weak();
        let snaps_cache = Arc::clone(&latest_snapshots);
        let models_c = models.clone();
        let rt = Arc::clone(&runtime);
        ui.on_clear_completed(move || {
            let category = ui_weak.upgrade().and_then(|ui| {
                let filter = ui.get_active_filter().to_string();
                filter
                    .strip_prefix("cat:")
                    .and_then(|key| Category::ALL.into_iter().find(|c| c.as_str() == key))
            });
            {
                let mut snaps = snaps_cache.lock().unwrap();
                match category {
                    Some(cat) => snaps
                        .retain(|s| !(s.status == DownloadStatus::Completed && s.category == cat)),
                    None => snaps.retain(|s| s.status != DownloadStatus::Completed),
                }
                if let Some(ui) = ui_weak.upgrade() {
                    let sel = ui.get_selected_id().to_string();
                    if !snaps.iter().any(|s| s.id == sel) {
                        ui.set_selected_id(SharedString::from(""));
                    }
                    refresh_ui(&ui, &models_c, &snaps);
                }
            }
            let _guard = rt.enter();
            let _ = match category {
                Some(cat) => mgr_clone.clear_completed_in_category(cat),
                None => mgr_clone.clear_completed(),
            };
        });
    }
    {
        let default_dir = default_save_dir.clone();
        ui.on_open_download_dir(move || {
            platform::open_directory(&default_dir);
        });
    }
    {
        let snaps_cache = Arc::clone(&latest_snapshots);
        ui.on_open_file(move |id| {
            let target = snaps_cache
                .lock()
                .unwrap()
                .iter()
                .find(|s| s.id == id.as_str())
                .map(|s| s.save_dir.join(&s.filename));
            if let Some(path) = target {
                platform::open_file(&path);
            }
        });
    }
    {
        let snaps_cache = Arc::clone(&latest_snapshots);
        let default_dir = default_save_dir.clone();
        ui.on_show_in_folder(move |id| {
            let target = snaps_cache
                .lock()
                .unwrap()
                .iter()
                .find(|s| s.id == id.as_str())
                .map(|s| s.save_dir.join(&s.filename));
            if let Some(path) = target {
                platform::show_in_folder(&path);
            } else {
                platform::open_directory(&default_dir);
            }
        });
    }
    {
        let mgr_clone = mgr.clone();
        let ui_weak = ui.as_weak();
        let snaps_cache = Arc::clone(&latest_snapshots);
        let models_c = models.clone();
        let rt = Arc::clone(&runtime);
        ui.on_remove_download(move |id| {
            let id_str = id.to_string();
            {
                let mut snaps = snaps_cache.lock().unwrap();
                snaps.retain(|s| s.id != id_str);
                if let Some(ui) = ui_weak.upgrade() {
                    if ui.get_selected_id() == id {
                        ui.set_selected_id(SharedString::from(""));
                    }
                    refresh_ui(&ui, &models_c, &snaps);
                }
            }
            let _guard = rt.enter();
            let _ = mgr_clone.remove_download(&id_str, false);
        });
    }
    {
        let mgr_clone = mgr.clone();
        let ui_weak = ui.as_weak();
        let snaps_cache = Arc::clone(&latest_snapshots);
        let models_c = models.clone();
        let rt = Arc::clone(&runtime);
        let player_c = music_player.clone();
        ui.on_remove_download_with_file(move |id| {
            let id_str = id.to_string();
            {
                let mut snaps = snaps_cache.lock().unwrap();
                if let Some(target) = snaps.iter().find(|s| s.id == id_str) {
                    player_c.stop_if_playing(&target.save_dir.join(&target.filename));
                }
                snaps.retain(|s| s.id != id_str);
                if let Some(ui) = ui_weak.upgrade() {
                    if ui.get_selected_id() == id {
                        ui.set_selected_id(SharedString::from(""));
                    }
                    refresh_ui(&ui, &models_c, &snaps);
                }
            }
            let _guard = rt.enter();
            let _ = mgr_clone.remove_download(&id_str, true);
        });
    }
    {
        let mgr_clone = mgr.clone();
        let ui_weak = ui.as_weak();
        let snaps_cache = Arc::clone(&latest_snapshots);
        let rt = Arc::clone(&runtime);
        ui.on_redownload(move |id| {
            let id_str = id.to_string();
            let existing = snaps_cache
                .lock()
                .unwrap()
                .iter()
                .find(|s| s.id == id_str)
                .map(|s| (s.filename.clone(), s.save_dir.join(&s.filename)));

            if let Some((filename, path)) = existing
                && path.exists() {
                    if let Some(ui) = ui_weak.upgrade() {
                        ui.set_redownload_id(SharedString::from(id_str));
                        ui.set_redownload_filename(SharedString::from(filename));
                        ui.set_show_redownload_dialog(true);
                    }
                    return;
                }

            let _guard = rt.enter();
            let _ = mgr_clone.redownload_with_mode(&id_str, RedownloadMode::Overwrite);
        });
    }
    {
        let mgr_clone = mgr.clone();
        let rt = Arc::clone(&runtime);
        ui.on_confirm_redownload(move |id, overwrite| {
            let mode = if overwrite {
                RedownloadMode::Overwrite
            } else {
                RedownloadMode::Rename
            };
            let _guard = rt.enter();
            let _ = mgr_clone.redownload_with_mode(id.as_str(), mode);
        });
    }

    // Refresh expired URL modal
    {
        let ui_weak = ui.as_weak();
        let snaps_cache = Arc::clone(&latest_snapshots);
        ui.on_open_refresh_dialog(move |id| {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let current_url = snaps_cache
                .lock()
                .unwrap()
                .iter()
                .find(|s| s.id == id.as_str())
                .map(|s| s.url.clone())
                .unwrap_or_default();
            ui.set_refresh_id(id);
            ui.set_refresh_url_input(SharedString::from(current_url));
            ui.set_refresh_error(SharedString::from(""));
            ui.set_show_refresh_dialog(true);
        });
    }
    {
        let mgr_clone = mgr.clone();
        let ui_weak = ui.as_weak();
        let rt = Arc::clone(&runtime);
        ui.on_submit_refresh_url(move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let id = ui.get_refresh_id().to_string();
            let new_url = ui.get_refresh_url_input().trim().to_string();
            if new_url.is_empty() {
                ui.set_refresh_error(SharedString::from("Please enter a valid URL."));
                return;
            }
            let _guard = rt.enter();
            match mgr_clone.refresh_url(&id, &new_url) {
                Ok(()) => {
                    ui.set_show_refresh_dialog(false);
                    ui.set_refresh_error(SharedString::from(""));
                }
                Err(err) => {
                    ui.set_refresh_error(SharedString::from(err.to_string()));
                }
            }
        });
    }

    // Batch link import modal
    {
        let mgr_clone = mgr.clone();
        let ui_weak = ui.as_weak();
        let default_dir = default_save_dir.clone();
        let rt = Arc::clone(&runtime);
        ui.on_submit_batch(move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let raw = ui.get_batch_urls().to_string();
            let urls = expand_batch_urls(&raw);
            if urls.is_empty() {
                ui.set_batch_error(SharedString::from("No valid http:// or https:// URLs found."));
                return;
            }
            let base_dir_str = ui.get_input_save_dir().trim().to_string();
            let save_dir = if base_dir_str.is_empty() {
                default_dir.clone()
            } else {
                PathBuf::from(base_dir_str)
            };

            let _guard = rt.enter();
            for url in urls {
                let _ = mgr_clone.add_download(AddDownloadRequest {
                    url,
                    save_dir: save_dir.clone(),
                    filename: None,
                    queue_id: None,
                    max_connections: None,
                    expected_sha256: None,
                    referer: None,
                    cookie: None,
                    user_agent: None,
                    mirror_urls: Vec::new(),
                    allow_duplicate: false,
                    start_immediately: false,
                });
            }
            let _ = mgr_clone.tick_scheduler();
            ui.set_batch_urls(SharedString::from(""));
            ui.set_batch_error(SharedString::from(""));
            ui.set_show_batch_dialog(false);
        });
    }

    // Native folder picker (persists default save directory)
    {
        let ui_weak = ui.as_weak();
        let mgr_clone = mgr.clone();
        ui.on_pick_folder(move || {
            if let Some(folder) = rfd::FileDialog::new().pick_folder() {
                let s = folder.to_string_lossy().to_string();
                let _ = mgr_clone.set_setting("default_save_dir", &s);
                if let Some(ui) = ui_weak.upgrade() {
                    ui.set_input_save_dir(SharedString::from(s));
                }
            }
        });
    }

    // Add Download submission
    {
        let ui_weak = ui.as_weak();
        let mgr_clone = mgr.clone();
        let rt = Arc::clone(&runtime);
        ui.on_submit_download(move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let url = ui.get_input_url().trim().to_string();
            let save_dir = ui.get_input_save_dir().trim().to_string();
            let filename = ui.get_input_filename().trim().to_string();
            let expected_sha256 = ui.get_input_sha256().trim().to_string();
            let max_conn = ui.get_input_max_connections().max(1) as u32;
            let start_now = ui.get_input_start_now();

            if url.is_empty() {
                ui.set_dialog_error(SharedString::from("Please enter a valid HTTP/HTTPS URL."));
                return;
            }
            if save_dir.is_empty() {
                ui.set_dialog_error(SharedString::from("Please choose a save directory."));
                return;
            }

            let req = AddDownloadRequest {
                url,
                save_dir: PathBuf::from(save_dir),
                filename: if filename.is_empty() { None } else { Some(filename) },
                queue_id: None,
                max_connections: Some(max_conn),
                expected_sha256: if expected_sha256.is_empty() {
                    None
                } else {
                    Some(expected_sha256)
                },
                referer: None,
                cookie: None,
                user_agent: None,
                mirror_urls: Vec::new(),
                allow_duplicate: false,
                start_immediately: start_now,
            };

            let _guard = rt.enter();
            match mgr_clone.add_download(req) {
                Ok(rec) => {
                    ui.set_selected_id(SharedString::from(rec.id));
                    ui.set_input_url(SharedString::from(""));
                    ui.set_input_filename(SharedString::from(""));
                    ui.set_input_sha256(SharedString::from(""));
                    ui.set_dialog_error(SharedString::from(""));
                    ui.set_show_add_dialog(false);
                }
                Err(err) => {
                    ui.set_dialog_error(SharedString::from(err.to_string()));
                }
            }
        });
    }

    if start_minimized {
        if tray_handle.lock().unwrap().is_some() {
            // Keep running hidden in the system tray when launched with --minimized.
        } else {
            ui.show()?;
            ui.window().set_minimized(true);
        }
    } else {
        ui.show()?;
    }
    slint::run_event_loop_until_quit()?;
    music_player.stop();
    mgr.shutdown(Duration::from_millis(1500));
    Ok(())
}

fn install_panic_hook(data_dir: PathBuf) {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = std::fs::create_dir_all(&data_dir);
        let log_path = data_dir.join("crash.log");
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
        {
            use std::io::Write;
            let _ = writeln!(
                file,
                "[{} v{CURRENT_VERSION}] {info}",
                chrono::Utc::now().to_rfc3339()
            );
        }
        default_hook(info);
    }));
}

fn refresh_ui(
    ui: &MainWindow,
    models: &Rc<std::cell::RefCell<UiModels>>,
    snaps: &[DownloadSnapshot],
) {
    let filter = ui.get_active_filter().to_string();
    let query = ui.get_search_query().trim().to_ascii_lowercase();
    let selected_id = ui.get_selected_id().to_string();

    let mut count_all = 0;
    let mut count_downloading = 0;
    let mut count_completed = 0;
    let mut count_paused = 0;
    let mut count_failed = 0;
    let mut total_speed: u64 = 0;

    let mut cat_compressed = 0;
    let mut cat_documents = 0;
    let mut cat_music = 0;
    let mut cat_programs = 0;
    let mut cat_video = 0;
    let mut cat_general = 0;

    for s in snaps {
        count_all += 1;
        match s.status {
            DownloadStatus::Probing | DownloadStatus::Downloading => {
                count_downloading += 1;
                total_speed += s.speed_bps;
            }
            DownloadStatus::Completed => count_completed += 1,
            DownloadStatus::Paused | DownloadStatus::Queued => count_paused += 1,
            DownloadStatus::Failed => count_failed += 1,
        }
        match s.category {
            Category::Compressed => cat_compressed += 1,
            Category::Documents => cat_documents += 1,
            Category::Music => cat_music += 1,
            Category::Programs => cat_programs += 1,
            Category::Video => cat_video += 1,
            Category::General => cat_general += 1,
        }
    }

    ui.set_count_all(count_all);
    ui.set_count_downloading(count_downloading);
    ui.set_count_completed(count_completed);
    ui.set_count_paused(count_paused);
    ui.set_count_failed(count_failed);
    ui.set_cat_compressed(cat_compressed);
    ui.set_cat_documents(cat_documents);
    ui.set_cat_music(cat_music);
    ui.set_cat_programs(cat_programs);
    ui.set_cat_video(cat_video);
    ui.set_cat_general(cat_general);
    ui.set_active_count(count_downloading);
    ui.set_total_speed_text(SharedString::from(format_speed(total_speed)));

    let mut filtered_snaps: Vec<&DownloadSnapshot> = snaps
        .iter()
        .filter(|s| {
            let status_match = if let Some(cat_key) = filter.strip_prefix("cat:") {
                s.category.as_str() == cat_key
            } else {
                match filter.as_str() {
                    "downloading" => matches!(s.status, DownloadStatus::Probing | DownloadStatus::Downloading),
                    "completed" => s.status == DownloadStatus::Completed,
                    "paused" => matches!(s.status, DownloadStatus::Paused | DownloadStatus::Queued),
                    "failed" => s.status == DownloadStatus::Failed,
                    _ => true,
                }
            };
            if !status_match {
                return false;
            }
            if query.is_empty() {
                return true;
            }
            s.filename.to_ascii_lowercase().contains(&query)
                || s.url.to_ascii_lowercase().contains(&query)
                || s.category.display_name().to_ascii_lowercase().contains(&query)
        })
        .collect();

    let sort_by = ui.get_sort_by().to_string();
    let sort_asc = ui.get_sort_asc();
    filtered_snaps.sort_by(|a, b| {
        let ord = match sort_by.as_str() {
            "name" => a.filename.to_ascii_lowercase().cmp(&b.filename.to_ascii_lowercase()),
            "type" => {
                let ext = |name: &str| {
                    std::path::Path::new(name)
                        .extension()
                        .and_then(|e| e.to_str())
                        .unwrap_or("")
                        .to_ascii_lowercase()
                };
                ext(&a.filename)
                    .cmp(&ext(&b.filename))
                    .then_with(|| a.filename.to_ascii_lowercase().cmp(&b.filename.to_ascii_lowercase()))
            }
            _ => a.created_at.cmp(&b.created_at),
        };
        if sort_asc { ord } else { ord.reverse() }
    });

    let mut m = models.borrow_mut();

    let now = Instant::now();
    let active_ids: std::collections::HashSet<&str> = filtered_snaps
        .iter()
        .filter(|s| s.status == DownloadStatus::Downloading)
        .map(|s| s.id.as_str())
        .collect();
    m.eta_tracker.prune(&active_ids);

    use std::hash::{Hash, Hasher};
    let new_ids: Vec<String> = filtered_snaps.iter().map(|s| s.id.clone()).collect();
    let eta_values: Vec<Option<u64>> = filtered_snaps
        .iter()
        .map(|s| {
            if s.status == DownloadStatus::Downloading {
                m.eta_tracker
                    .update(&s.id, s.downloaded_bytes, s.total_bytes, now)
            } else {
                None
            }
        })
        .collect();
    let new_sigs: Vec<u64> = filtered_snaps
        .iter()
        .zip(eta_values.iter())
        .map(|(s, eta)| {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            s.id.hash(&mut h);
            s.filename.hash(&mut h);
            s.status.as_str().hash(&mut h);
            s.downloaded_bytes.hash(&mut h);
            s.total_bytes.hash(&mut h);
            s.speed_bps.hash(&mut h);
            eta.hash(&mut h);
            s.active_connections.hash(&mut h);
            s.verification_status.as_str().hash(&mut h);
            s.error_message.hash(&mut h);
            h.finish()
        })
        .collect();

    let to_item = |s: &DownloadSnapshot, eta_secs: Option<u64>| DownloadItem {
        id: SharedString::from(s.id.as_str()),
        filename: SharedString::from(s.filename.as_str()),
        url: SharedString::from(s.url.as_str()),
        category: SharedString::from(s.category.display_name()),
        status: SharedString::from(s.status.as_str()),
        status_label: SharedString::from(status_label(s.status)),
        size_text: SharedString::from(match s.total_bytes {
            Some(total) => format!("{} / {}", format_bytes(s.downloaded_bytes), format_bytes(total)),
            None => format_bytes(s.downloaded_bytes),
        }),
        speed_text: SharedString::from(format_speed(s.speed_bps)),
        eta_text: SharedString::from(format_eta(eta_secs)),
        connections: s.active_connections as i32,
        progress: s.progress_fraction(),
        error_message: SharedString::from(s.error_message.as_deref().unwrap_or("")),
        can_pause: matches!(
            s.status,
            DownloadStatus::Queued | DownloadStatus::Probing | DownloadStatus::Downloading
        ),
        can_resume: matches!(s.status, DownloadStatus::Paused | DownloadStatus::Failed),
        can_verify: s.status == DownloadStatus::Completed
            && s.verification_status != VerificationStatus::Verifying,
    };

    // O(active) diffing: skip allocating SharedStrings and calling set_row_data for unchanged rows.
    if m.download_ids == new_ids && m.downloads.row_count() == filtered_snaps.len() {
        for (idx, ((s, &eta), &sig)) in filtered_snaps
            .iter()
            .zip(eta_values.iter())
            .zip(new_sigs.iter())
            .enumerate()
        {
            if m.row_sigs.get(idx).copied() != Some(sig) {
                m.downloads.set_row_data(idx, to_item(s, eta));
            }
        }
        m.row_sigs = new_sigs;
    } else {
        let items: Vec<DownloadItem> = filtered_snaps
            .into_iter()
            .zip(eta_values)
            .map(|(s, eta)| to_item(s, eta))
            .collect();
        m.download_ids = new_ids;
        m.row_sigs = new_sigs;
        m.downloads.set_vec(items);
    }

    if let Some(sel) = snaps.iter().find(|s| s.id == selected_id) {
        ui.set_selected_filename(SharedString::from(sel.filename.as_str()));
        ui.set_selected_error(SharedString::from(sel.error_message.as_deref().unwrap_or("")));
        ui.set_selected_verify_status(SharedString::from(sel.verification_status.as_str()));
        ui.set_selected_verify_label(SharedString::from(match sel.verification_status {
            VerificationStatus::None => "",
            VerificationStatus::Verifying => "VERIFYING…",
            VerificationStatus::Verified => "VERIFIED (SIZE + SEGMENTS)",
            VerificationStatus::ChecksumVerified => "SHA-256 VERIFIED",
            VerificationStatus::Failed => "VERIFY FAILED",
        }));
        let sha_short = sel
            .actual_sha256
            .as_deref()
            .map(|h| {
                if h.len() > 16 {
                    format!("{}…{}", &h[..10], &h[h.len() - 6..])
                } else {
                    h.to_string()
                }
            })
            .unwrap_or_default();
        ui.set_selected_sha256(SharedString::from(sha_short));

        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        sel.id.hash(&mut hasher);
        sel.segments.len().hash(&mut hasher);
        for seg in &sel.segments {
            seg.id.hash(&mut hasher);
            seg.cursor_byte.hash(&mut hasher);
            seg.end_byte.hash(&mut hasher);
            seg.speed_bps.hash(&mut hasher);
            seg.state.as_str().hash(&mut hasher);
        }
        let sig = hasher.finish();

        if sig != m.last_seg_sig {
            m.last_seg_sig = sig;
            let total = sel.total_bytes.unwrap_or(0).max(1) as f64;
            let seg_items: Vec<SegmentItem> = sel
                .segments
                .iter()
                .enumerate()
                .map(|(i, seg)| {
                    let seg_total = seg.total();
                    let progress = match seg_total {
                        Some(t) if t > 0 => (seg.downloaded() as f64 / t as f64).clamp(0.0, 1.0) as f32,
                        _ if seg.state == SegmentState::Completed => 1.0,
                        _ => 0.0,
                    };
                    let start_frac = if sel.total_bytes.is_some() {
                        (seg.start_byte as f64 / total).clamp(0.0, 1.0) as f32
                    } else {
                        0.0
                    };
                    let width_frac = match (sel.total_bytes, seg_total) {
                        (Some(_), Some(t)) => (t as f64 / total).clamp(0.0, 1.0) as f32,
                        _ => 1.0,
                    };
                    let range_text = match seg.end_byte {
                        Some(end) => format!("{} – {}", format_bytes(seg.start_byte), format_bytes(end)),
                        None => format!("{} – ?", format_bytes(seg.start_byte)),
                    };
                    SegmentItem {
                        id: seg.id as i32,
                        label: SharedString::from(format!("Part {}", i + 1)),
                        range_text: SharedString::from(range_text),
                        speed_text: SharedString::from(match seg.state {
                            SegmentState::Completed => "Done".to_string(),
                            SegmentState::Active => format_speed(seg.speed_bps),
                            SegmentState::Failed => "Failed".to_string(),
                            SegmentState::Pending => "Pending".to_string(),
                        }),
                        progress,
                        start_frac,
                        width_frac,
                        state: SharedString::from(seg.state.as_str()),
                    }
                })
                .collect();

            if m.segments.row_count() == seg_items.len() {
                for (idx, seg) in seg_items.into_iter().enumerate() {
                    m.segments.set_row_data(idx, seg);
                }
            } else {
                m.segments.set_vec(seg_items);
            }
        }
    } else if m.segments.row_count() > 0 || !ui.get_selected_filename().is_empty() {
        m.last_seg_sig = 0;
        ui.set_selected_filename(SharedString::from(""));
        ui.set_selected_error(SharedString::from(""));
        ui.set_selected_verify_status(SharedString::from("none"));
        ui.set_selected_verify_label(SharedString::from(""));
        ui.set_selected_sha256(SharedString::from(""));
        m.segments.set_vec(Vec::new());
    }
}

fn status_label(status: DownloadStatus) -> &'static str {
    match status {
        DownloadStatus::Queued => "QUEUED",
        DownloadStatus::Probing => "PROBING",
        DownloadStatus::Downloading => "ACTIVE",
        DownloadStatus::Paused => "PAUSED",
        DownloadStatus::Completed => "DONE",
        DownloadStatus::Failed => "FAILED",
    }
}

fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

fn format_speed(bps: u64) -> String {
    format!("{}/s", format_bytes(bps))
}

fn notify_existing_instance(port: u16, cli_url: Option<&str>) -> bool {
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpStream};

    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let Ok(mut ping) = TcpStream::connect_timeout(&addr, Duration::from_millis(150)) else {
        return false;
    };
    let _ = ping.set_write_timeout(Some(Duration::from_millis(300)));
    let _ = ping.set_read_timeout(Some(Duration::from_millis(300)));
    if ping
        .write_all(b"GET /ping HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
        .is_err()
    {
        return false;
    }
    let _ = ping.flush();
    let mut ping_resp = String::new();
    let _ = ping.read_to_string(&mut ping_resp);
    if !ping_resp.contains("\"md-download-manager\"") {
        return false;
    }

    if let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_millis(150)) {
        let _ = stream.set_write_timeout(Some(Duration::from_millis(300)));
        let _ = stream.write_all(
            b"POST /show HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
        let _ = stream.flush();
    }

    if let Some(url) = cli_url
        && let Ok(mut s2) = TcpStream::connect_timeout(&addr, Duration::from_millis(150))
    {
        let escaped = json_escape_string(url);
        let body = format!("{{\"url\":\"{escaped}\",\"start_immediately\":true}}");
        let req = format!(
            "POST /add HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = s2.write_all(req.as_bytes());
        let _ = s2.flush();
    }
    true
}

fn json_escape_string(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write;
                let _ = write!(&mut out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

fn open_url_in_browser(url: &str) {
    let trimmed = url.trim();
    if trimmed.is_empty()
        || trimmed.chars().any(|c| c.is_control() || c.is_whitespace())
        || !(trimmed.starts_with("https://") || trimmed.starts_with("http://"))
    {
        return;
    }
    #[cfg(target_os = "windows")]
    if trimmed.chars().any(|c| matches!(c, '&' | '|' | '^' | '%' | '"' | '<' | '>')) {
        return;
    }
    #[cfg(target_os = "linux")]
    let _ = std::process::Command::new("xdg-open").arg(trimmed).spawn();
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(trimmed).spawn();
    #[cfg(target_os = "windows")]
    let _ = std::process::Command::new("cmd").args(["/C", "start", "", trimmed]).spawn();
}

fn apply_downloaded_update(path: &std::path::Path) {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::PermissionsExt;

        let make_executable = |p: &std::path::Path| {
            if let Ok(meta) = std::fs::metadata(p) {
                let mut perms = meta.permissions();
                perms.set_mode(0o755);
                let _ = std::fs::set_permissions(p, perms);
            }
        };

        // Only replace in-place when actually running from an AppImage;
        // never overwrite a locally-built ELF binary with a downloaded AppImage.
        if let Some(target_path) = std::env::var("APPIMAGE")
            .ok()
            .filter(|s| !s.is_empty())
            .map(std::path::PathBuf::from)
            && let Some(parent) = target_path.parent()
        {
            let tmp = parent.join(format!(
                ".{}.update-tmp",
                target_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("md-download-manager")
            ));
            if std::fs::copy(path, &tmp).is_ok() {
                make_executable(&tmp);
                if std::fs::rename(&tmp, &target_path).is_ok() {
                    // Wait briefly so this process exits and frees port 15151 before relaunching.
                    let _ = std::process::Command::new("sh")
                        .args(["-c", "sleep 1; exec \"$1\"", "_", &target_path.to_string_lossy()])
                        .spawn();
                    let _ = slint::quit_event_loop();
                    return;
                }
                let _ = std::fs::remove_file(&tmp);
            }
        }
        if path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|s| s.eq_ignore_ascii_case("appimage"))
        {
            make_executable(path);
            let _ = std::process::Command::new("sh")
                .args(["-c", "sleep 1; exec \"$1\"", "_", &path.to_string_lossy()])
                .spawn();
            let _ = slint::quit_event_loop();
            return;
        }
        platform::show_in_folder(path);
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(path).spawn();
    }
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("msiexec").args(["/i"]).arg(path).spawn();
        let _ = slint::quit_event_loop();
    }
}

fn collect_music_tracks(snaps: &[DownloadSnapshot]) -> Vec<player::TrackEntry> {
    let mut items: Vec<&DownloadSnapshot> = snaps
        .iter()
        .filter(|s| s.status == DownloadStatus::Completed && s.category == Category::Music)
        .collect();
    items.sort_by_key(|a| std::cmp::Reverse(a.created_at));
    items
        .into_iter()
        .filter_map(|s| {
            let path = s.save_dir.join(&s.filename);
            path.exists().then(|| player::TrackEntry {
                title: s.filename.clone(),
                path,
            })
        })
        .collect()
}

fn push_host_settings(ui: &MainWindow, mgr: &DownloadManager) {
    let now = chrono::Utc::now();
    let backoffs: Vec<HostBackoffItem> = mgr
        .list_host_limits()
        .unwrap_or_default()
        .into_iter()
        .map(|l| {
            let mins = (l.expires_at - now).num_minutes().max(0);
            HostBackoffItem {
                host: SharedString::from(l.host.as_str()),
                detail: SharedString::from(format!(
                    "Capped at {} conns • resets in {}m",
                    l.effective_max_connections, mins
                )),
            }
        })
        .collect();
    ui.set_host_backoffs(ModelRc::from(Rc::new(VecModel::from(backoffs))));

    let rules: Vec<HostRuleItem> = mgr
        .list_host_rules()
        .unwrap_or_default()
        .into_iter()
        .map(|r| {
            let mut parts = Vec::new();
            if let Some(c) = r.max_connections_per_file {
                parts.push(format!("{c} conns/file"));
            }
            if let Some(d) = r.max_concurrent_downloads {
                parts.push(format!("{d} concurrent"));
            }
            if r.referer.is_some() {
                parts.push("referer".to_string());
            }
            if r.cookie.is_some() {
                parts.push("cookie".to_string());
            }
            let detail = if parts.is_empty() {
                "Default settings".to_string()
            } else {
                parts.join(" • ")
            };
            HostRuleItem {
                host: SharedString::from(r.host.as_str()),
                detail: SharedString::from(detail),
            }
        })
        .collect();
    ui.set_host_rules(ModelRc::from(Rc::new(VecModel::from(rules))));
}

fn push_browser_items(ui: &MainWindow, list: &[(extensions::BrowserTarget, bool)]) {
    let items: Vec<BrowserItem> = list
        .iter()
        .map(|(b, checked)| BrowserItem {
            id: SharedString::from(b.id.as_str()),
            name: SharedString::from(b.name.as_str()),
            detail: SharedString::from(b.detail.as_str()),
            checked: *checked,
            detected: b.detected,
        })
        .collect();
    ui.set_ext_browsers(ModelRc::from(Rc::new(VecModel::from(items))));
}

fn push_pill_rows(ui: &MainWindow, exts: &[String]) {
    let mut sorted = exts.to_vec();
    sorted.sort_by_key(|a| a.to_ascii_lowercase());
    let rows: Vec<ModelRc<SharedString>> = sorted
        .chunks(6)
        .map(|chunk| {
            let items: Vec<SharedString> =
                chunk.iter().map(|s| SharedString::from(s.as_str())).collect();
            ModelRc::from(Rc::new(VecModel::from(items)))
        })
        .collect();
    ui.set_cat_ext_rows(ModelRc::from(Rc::new(VecModel::from(rows))));
}

fn format_eta(secs: Option<u64>) -> String {
    let Some(s) = secs else {
        return "--".to_string();
    };
    if s >= 3600 {
        format!("{}h {}m", s / 3600, (s % 3600) / 60)
    } else if s >= 60 {
        format!("{}m {}s", s / 60, s % 60)
    } else {
        format!("{s}s")
    }
}
