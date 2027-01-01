use slint::winit_030::winit::window::WindowLevel;
use slint::winit_030::WinitWindowAccessor;
use slint::ComponentHandle;

use crate::MainWindow;

/// Show, unminimize, move to the primary monitor, focus, and raise the main window to the top.
pub fn bring_to_front(ui: &MainWindow) {
    let _ = ui.show();
    let _ = ui.window().with_winit_window(|w| {
        w.set_minimized(false);
        if let Some(monitor) = w.primary_monitor().or_else(|| w.current_monitor()) {
            let m_pos = monitor.position();
            let m_size = monitor.size();
            let w_size = w.outer_size();
            let x = m_pos.x + (m_size.width as i32 - w_size.width as i32).max(0) / 2;
            let y = m_pos.y + (m_size.height as i32 - w_size.height as i32).max(0) / 2;
            w.set_outer_position(slint::winit_030::winit::dpi::PhysicalPosition::new(x, y));
        }
        w.set_visible(true);
        w.set_window_level(WindowLevel::AlwaysOnTop);
        w.focus_window();
    });

    // Pulse AlwaysOnTop briefly so compositors raise the window completely to the front
    // without leaving it permanently pinned above everything else.
    let ui_weak = ui.as_weak();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(250));
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let _ = ui.window().with_winit_window(|w| {
                    w.set_window_level(WindowLevel::Normal);
                    w.focus_window();
                });
            }
        });
    });
}

#[cfg(target_os = "linux")]
mod linux {
    use std::path::PathBuf;
    use std::sync::Arc;

    use ksni::menu::{MenuItem, StandardItem};
    use ksni::{Category, Icon, Status, Tray, TrayMethods};
    use md_core::DownloadManager;
    use slint::ComponentHandle;

    use crate::{platform, MainWindow};

    pub struct MdTray {
        manager: DownloadManager,
        download_dir: PathBuf,
        ui_weak: slint::Weak<MainWindow>,
        runtime: Arc<tokio::runtime::Runtime>,
        active_count: usize,
        speed_label: String,
    }

    impl Tray for MdTray {
        fn id(&self) -> String {
            "md-download-manager".to_string()
        }

        fn category(&self) -> Category {
            Category::ApplicationStatus
        }

        fn title(&self) -> String {
            if self.active_count > 0 {
                format!("MD Download Manager ({} active • {})", self.active_count, self.speed_label)
            } else {
                "MD Download Manager".to_string()
            }
        }

        fn icon_name(&self) -> String {
            "md-download-manager".to_string()
        }

        fn icon_pixmap(&self) -> Vec<Icon> {
            // Exact 32x32 ARGB32 app logo so the tray icon always matches even inside AppImage.
            const ARGB_32: &[u8] = include_bytes!("../../../assets/logo-32.argb");
            vec![Icon {
                width: 32,
                height: 32,
                data: ARGB_32.to_vec(),
            }]
        }

        fn status(&self) -> Status {
            Status::Active
        }

        fn activate(&mut self, _x: i32, _y: i32) {
            let ui_weak = self.ui_weak.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui_weak.upgrade() {
                    let _ = ui.show();
                }
            });
        }

        fn menu(&self) -> Vec<MenuItem<Self>> {
            let status_line = if self.active_count > 0 {
                format!("{} active • {}", self.active_count, self.speed_label)
            } else {
                "Idle".to_string()
            };

            vec![
                StandardItem {
                    label: status_line,
                    enabled: false,
                    ..Default::default()
                }
                .into(),
                MenuItem::Separator,
                StandardItem {
                    label: "Open".to_string(),
                    activate: Box::new(|this: &mut Self| {
                        let ui_weak = this.ui_weak.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = ui_weak.upgrade() {
                                let _ = ui.show();
                            }
                        });
                    }),
                    ..Default::default()
                }
                .into(),
                StandardItem {
                    label: "Bring to front".to_string(),
                    activate: Box::new(|this: &mut Self| {
                        let ui_weak = this.ui_weak.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = ui_weak.upgrade() {
                                super::bring_to_front(&ui);
                            }
                        });
                    }),
                    ..Default::default()
                }
                .into(),
                StandardItem {
                    label: "Show Downloads".to_string(),
                    activate: Box::new(|this: &mut Self| {
                        platform::open_directory(&this.download_dir);
                    }),
                    ..Default::default()
                }
                .into(),
                MenuItem::Separator,
                StandardItem {
                    label: "Pause Downloads".to_string(),
                    activate: Box::new(|this: &mut Self| {
                        let _guard = this.runtime.enter();
                        let _ = this.manager.pause_all();
                    }),
                    ..Default::default()
                }
                .into(),
                StandardItem {
                    label: "Resume".to_string(),
                    activate: Box::new(|this: &mut Self| {
                        let _guard = this.runtime.enter();
                        let _ = this.manager.resume_all();
                    }),
                    ..Default::default()
                }
                .into(),
                MenuItem::Separator,
                StandardItem {
                    label: "Exit".to_string(),
                    activate: Box::new(|_this: &mut Self| {
                        let _ = slint::invoke_from_event_loop(|| {
                            let _ = slint::quit_event_loop();
                        });
                    }),
                    ..Default::default()
                }
                .into(),
            ]
        }
    }

    pub struct TrayHandle {
        handle: ksni::Handle<MdTray>,
    }

    impl TrayHandle {
        pub async fn update(&self, active_count: usize, speed_label: String) {
            self.handle
                .update(|tray| {
                    tray.active_count = active_count;
                    tray.speed_label = speed_label;
                })
                .await;
        }
    }

    pub async fn spawn_tray(
        manager: DownloadManager,
        download_dir: PathBuf,
        ui_weak: slint::Weak<MainWindow>,
        runtime: Arc<tokio::runtime::Runtime>,
    ) -> Option<TrayHandle> {
        let tray = MdTray {
            manager,
            download_dir,
            ui_weak,
            runtime,
            active_count: 0,
            speed_label: "0 B/s".to_string(),
        };
        match tray.spawn().await {
            Ok(handle) => Some(TrayHandle { handle }),
            Err(err) => {
                tracing::warn!("system tray unavailable: {err}");
                None
            }
        }
    }
}

#[cfg(target_os = "linux")]
pub use linux::{spawn_tray, TrayHandle};

#[cfg(not(target_os = "linux"))]
mod desktop {
    use std::cell::RefCell;
    use std::path::PathBuf;
    use std::sync::Arc;

    use md_core::DownloadManager;
    use slint::ComponentHandle;
    use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
    use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

    use crate::{platform, MainWindow};

    struct MainThreadTray {
        tray: TrayIcon,
        status_item: MenuItem,
    }

    thread_local! {
        static TRAY_STATE: RefCell<Option<MainThreadTray>> = const { RefCell::new(None) };
    }

    fn load_icon() -> Option<Icon> {
        const ARGB_32: &[u8] = include_bytes!("../../../assets/logo-32.argb");
        let mut rgba = Vec::with_capacity(ARGB_32.len());
        for px in ARGB_32.chunks_exact(4) {
            // ARGB -> RGBA
            rgba.extend_from_slice(&[px[1], px[2], px[3], px[0]]);
        }
        Icon::from_rgba(rgba, 32, 32).ok()
    }

    pub struct TrayHandle;

    impl TrayHandle {
        pub async fn update(&self, active_count: usize, speed_label: String) {
            let status_text = if active_count > 0 {
                format!("{active_count} active • {speed_label}")
            } else {
                "Idle".to_string()
            };
            let tooltip = if active_count > 0 {
                format!("MD Download Manager ({active_count} active • {speed_label})")
            } else {
                "MD Download Manager".to_string()
            };
            let _ = slint::invoke_from_event_loop(move || {
                TRAY_STATE.with(|slot| {
                    if let Some(ref st) = *slot.borrow() {
                        st.status_item.set_text(&status_text);
                        let _ = st.tray.set_tooltip(Some(&tooltip));
                    }
                });
            });
        }
    }

    /// Create the native tray icon on the **main thread** (required on macOS & Windows).
    pub fn spawn_tray_main_thread(
        manager: DownloadManager,
        download_dir: PathBuf,
        ui_weak: slint::Weak<MainWindow>,
        runtime: Arc<tokio::runtime::Runtime>,
    ) -> Option<TrayHandle> {
        let menu = Menu::new();
        let status_item = MenuItem::new("Idle", false, None);
        let open_id = MenuId::new("md-open");
        let front_id = MenuId::new("md-bring-to-front");
        let downloads_id = MenuId::new("md-downloads");
        let pause_id = MenuId::new("md-pause");
        let resume_id = MenuId::new("md-resume");
        let exit_id = MenuId::new("md-exit");

        let open_item = MenuItem::with_id(open_id.clone(), "Open", true, None);
        let front_item = MenuItem::with_id(front_id.clone(), "Bring to front", true, None);
        let downloads_item =
            MenuItem::with_id(downloads_id.clone(), "Show Downloads", true, None);
        let pause_item = MenuItem::with_id(pause_id.clone(), "Pause Downloads", true, None);
        let resume_item = MenuItem::with_id(resume_id.clone(), "Resume", true, None);
        let exit_item = MenuItem::with_id(exit_id.clone(), "Exit", true, None);

        let _ = menu.append(&status_item);
        let _ = menu.append(&PredefinedMenuItem::separator());
        let _ = menu.append(&open_item);
        let _ = menu.append(&front_item);
        let _ = menu.append(&downloads_item);
        let _ = menu.append(&PredefinedMenuItem::separator());
        let _ = menu.append(&pause_item);
        let _ = menu.append(&resume_item);
        let _ = menu.append(&PredefinedMenuItem::separator());
        let _ = menu.append(&exit_item);

        let mut builder = TrayIconBuilder::new()
            .with_id("md-download-manager")
            .with_tooltip("MD Download Manager")
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(cfg!(target_os = "macos"));

        if let Some(icon) = load_icon() {
            builder = builder.with_icon(icon);
        }

        let tray = match builder.build() {
            Ok(t) => t,
            Err(err) => {
                tracing::warn!("system tray unavailable: {err}");
                return None;
            }
        };

        TRAY_STATE.with(|slot| {
            *slot.borrow_mut() = Some(MainThreadTray { tray, status_item });
        });

        let ui_weak_menu = ui_weak.clone();
        std::thread::spawn(move || {
            let rx = MenuEvent::receiver();
            while let Ok(event) = rx.recv() {
                let id = event.id();
                if *id == open_id {
                    let ui_w = ui_weak_menu.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = ui_w.upgrade() {
                            let _ = ui.show();
                        }
                    });
                } else if *id == front_id {
                    let ui_w = ui_weak_menu.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = ui_w.upgrade() {
                            super::bring_to_front(&ui);
                        }
                    });
                } else if *id == downloads_id {
                    platform::open_directory(&download_dir);
                } else if *id == pause_id {
                    let _guard = runtime.enter();
                    let _ = manager.pause_all();
                } else if *id == resume_id {
                    let _guard = runtime.enter();
                    let _ = manager.resume_all();
                } else if *id == exit_id {
                    let _ = slint::invoke_from_event_loop(|| {
                        let _ = slint::quit_event_loop();
                    });
                    break;
                }
            }
        });

        std::thread::spawn(move || {
            let rx = TrayIconEvent::receiver();
            while let Ok(event) = rx.recv() {
                let should_show = matches!(
                    event,
                    TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } | TrayIconEvent::DoubleClick {
                        button: MouseButton::Left,
                        ..
                    }
                );
                if should_show && !cfg!(target_os = "macos") {
                    let ui_w = ui_weak.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = ui_w.upgrade() {
                            let _ = ui.show();
                        }
                    });
                }
            }
        });

        Some(TrayHandle)
    }
}

#[cfg(not(target_os = "linux"))]
pub use desktop::{spawn_tray_main_thread, TrayHandle};
