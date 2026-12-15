//! The `StatusNotifierItem` itself (`ksni`): icon, tooltip and menu drawn
//! from a [`Status`]; picks run on the engine runtime or go to the window.

use std::sync::Arc;

use ksni::menu::{RadioGroup, RadioItem, StandardItem, SubMenu};
use ksni::{MenuItem, ToolTip, TrayMethods};
use tokio::runtime::Handle;
use tokio::sync::Notify;

use super::status::{QUANTA, Status, quantum_label};
use super::{UiAsk, ask_ui};

/// The tray's state, owned by ksni's service task.
pub struct PatchbayTray {
    status: Status,
    runtime: Handle,
    refresh: Arc<Notify>,
}

impl PatchbayTray {
    pub const fn new(runtime: Handle, refresh: Arc<Notify>) -> Self {
        Self {
            status: Status {
                engine: super::status::Engine::Unknown,
                clock: None,
                devices: None,
                health: None,
                units: Vec::new(),
            },
            runtime,
            refresh,
        }
    }

    pub fn set_status(&mut self, status: Status) {
        self.status = status;
    }

    /// Runs `work` on the engine runtime, then reads the engine again.
    fn run(&self, work: impl Future<Output = ()> + Send + 'static) {
        let refresh = Arc::clone(&self.refresh);
        self.runtime.spawn(async move {
            work.await;
            refresh.notify_one();
        });
    }
}

/// Puts the item on the session bus.
///
/// # Errors
/// No session bus, or the item could not be registered there.
pub async fn spawn(tray: PatchbayTray) -> Result<ksni::Handle<PatchbayTray>, String> {
    tray.spawn()
        .await
        .map_err(|e| format!("the tray item could not be served: {e}"))
}

/// A line of text in the menu, not a command.
fn line(label: String) -> MenuItem<PatchbayTray> {
    StandardItem {
        label,
        enabled: false,
        ..StandardItem::default()
    }
    .into()
}

impl ksni::Tray for PatchbayTray {
    // A left click opens the window; the menu is the right click's.
    const MENU_ON_ACTIVATE: bool = false;

    fn id(&self) -> String {
        "fts-patchbay".to_owned()
    }

    fn title(&self) -> String {
        "Patchbay".to_owned()
    }

    fn category(&self) -> ksni::Category {
        ksni::Category::Hardware
    }

    fn status(&self) -> ksni::Status {
        if self.status.needs_attention() {
            ksni::Status::NeedsAttention
        } else {
            ksni::Status::Active
        }
    }

    fn icon_name(&self) -> String {
        self.status.icon().to_owned()
    }

    fn attention_icon_name(&self) -> String {
        "dialog-warning".to_owned()
    }

    fn tool_tip(&self) -> ToolTip {
        ToolTip {
            icon_name: self.status.icon().to_owned(),
            icon_pixmap: Vec::new(),
            title: "Patchbay".to_owned(),
            description: self.status.tooltip(),
        }
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        ask_ui(UiAsk::Show);
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let mut menu: Vec<MenuItem<Self>> = vec![
            StandardItem {
                label: "Open Patchbay".to_owned(),
                icon_name: "audio-card".to_owned(),
                activate: Box::new(|_: &mut Self| ask_ui(UiAsk::Show)),
                ..StandardItem::default()
            }
            .into(),
            MenuItem::Separator,
        ];
        menu.extend(self.status.lines().into_iter().map(line));
        menu.push(MenuItem::Separator);

        let online = self.status.engine == super::status::Engine::Online;
        menu.push(
            SubMenu {
                label: "Quantum".to_owned(),
                enabled: online,
                submenu: vec![
                    RadioGroup {
                        // usize::MAX selects nothing: forced to a value the
                        // menu does not offer.
                        selected: self.status.quantum_choice().unwrap_or(usize::MAX),
                        select: Box::new(|this: &mut Self, i| {
                            if let Some(frames) = QUANTA.get(i).copied() {
                                this.run(super::set_quantum(frames));
                            }
                        }),
                        options: QUANTA
                            .iter()
                            .map(|q| RadioItem {
                                label: quantum_label(*q),
                                ..RadioItem::default()
                            })
                            .collect(),
                    }
                    .into(),
                ],
                ..SubMenu::default()
            }
            .into(),
        );
        menu.push(
            SubMenu {
                label: "Restart service".to_owned(),
                enabled: online && !self.status.units.is_empty(),
                submenu: self
                    .status
                    .units
                    .iter()
                    .map(|u| {
                        let unit = u.unit.clone();
                        StandardItem {
                            label: u.label.clone(),
                            activate: Box::new(move |this: &mut Self| {
                                this.run(super::restart(unit.clone()));
                            }),
                            ..StandardItem::default()
                        }
                        .into()
                    })
                    .collect(),
                ..SubMenu::default()
            }
            .into(),
        );
        menu.push(MenuItem::Separator);
        menu.push(
            StandardItem {
                label: "Quit Patchbay".to_owned(),
                icon_name: "application-exit".to_owned(),
                activate: Box::new(|_: &mut Self| {
                    // The tray and its window; the engine is the service's.
                    tracing::info!("patchbay tray: quit");
                    let _ = std::fs::remove_file(super::instance::socket_path());
                    std::process::exit(0);
                }),
                ..StandardItem::default()
            }
            .into(),
        );
        menu
    }
}
