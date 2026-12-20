#[cfg(target_os = "linux")]
mod linux {
    use std::sync::Arc;

    use ksni::menu::{MenuItem, StandardItem};
    use ksni::{Category, Icon, Status, Tray, TrayMethods};
    use md_core::DownloadManager;
    use slint::ComponentHandle;

    use crate::MainWindow;

    pub struct MdTray {
        manager: DownloadManager,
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
            "folder-download".to_string()
        }

        fn icon_pixmap(&self) -> Vec<Icon> {
            // Simple 16x16 ARGB accent badge fallback in case icon theme lacks `folder-download`.
            let size = 16usize;
            let mut data = vec![0u8; size * size * 4];
            for y in 0..size {
                for x in 0..size {
                    let idx = (y * size + x) * 4;
                    let inside = (2..14).contains(&x) && (2..14).contains(&y);
                    let arrow = (x == 7 || x == 8) && (4..10).contains(&y)
                        || (y == 9 && (5..11).contains(&x))
                        || (y == 10 && (6..10).contains(&x))
                        || (y == 11 && (7..9).contains(&x));
                    if arrow {
                        data[idx] = 255;     // A
                        data[idx + 1] = 255; // R
                        data[idx + 2] = 255; // G
                        data[idx + 3] = 255; // B
                    } else if inside {
                        data[idx] = 255;     // A
                        data[idx + 1] = 79;  // R
                        data[idx + 2] = 140; // G
                        data[idx + 3] = 255; // B
                    }
                }
            }
            vec![Icon {
                width: size as i32,
                height: size as i32,
                data,
            }]
        }

        fn status(&self) -> Status {
            if self.active_count > 0 {
                Status::Active
            } else {
                Status::Passive
            }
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
                    label: "Show Window".to_string(),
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
                    label: "Pause All".to_string(),
                    activate: Box::new(|this: &mut Self| {
                        let _guard = this.runtime.enter();
                        let _ = this.manager.pause_all();
                    }),
                    ..Default::default()
                }
                .into(),
                StandardItem {
                    label: "Resume All".to_string(),
                    activate: Box::new(|this: &mut Self| {
                        let _guard = this.runtime.enter();
                        let _ = this.manager.resume_all();
                    }),
                    ..Default::default()
                }
                .into(),
                MenuItem::Separator,
                StandardItem {
                    label: "Quit".to_string(),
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
        ui_weak: slint::Weak<MainWindow>,
        runtime: Arc<tokio::runtime::Runtime>,
    ) -> Option<TrayHandle> {
        let tray = MdTray {
            manager,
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
    _ui_weak: slint::Weak<crate::MainWindow>,
    _runtime: std::sync::Arc<tokio::runtime::Runtime>,
) -> Option<TrayHandle> {
    None
}
