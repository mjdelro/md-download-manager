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
pub struct TrayHandle;

#[cfg(not(target_os = "linux"))]
impl TrayHandle {
    pub async fn update(&self, _active_count: usize, _speed_label: String) {}
}

#[cfg(not(target_os = "linux"))]
pub async fn spawn_tray(
    _manager: md_core::DownloadManager,
    _download_dir: std::path::PathBuf,
    _ui_weak: slint::Weak<crate::MainWindow>,
    _runtime: std::sync::Arc<tokio::runtime::Runtime>,
) -> Option<TrayHandle> {
    None
}
