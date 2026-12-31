//! Caelum's desktop shell: the panel, its widgets and their popups.

#[cfg(not(target_os = "wasi"))]
pub mod app;
pub mod apps;
#[cfg(not(target_os = "wasi"))]
pub mod bus;
pub mod desktop;
pub mod desktop_icons;
#[cfg_attr(target_os = "wasi", path = "web/ending.rs")]
pub mod ending;
pub mod files;
pub mod glyphs;
pub mod icons;
#[cfg_attr(target_os = "wasi", path = "web/ipc.rs")]
pub mod ipc;
pub mod leave;
pub mod osd;
pub mod panel;
pub mod popup;
pub mod press;
#[cfg(not(target_os = "wasi"))]
pub mod ready;
pub mod sensors;
#[cfg_attr(target_os = "wasi", path = "web/session_bus.rs")]
pub mod session_bus;
pub mod shortcuts;
#[cfg_attr(target_os = "wasi", path = "web/sound.rs")]
pub mod sound;
#[cfg(test)]
mod test_support;
pub mod theme;
pub mod tooltip;
#[cfg(not(target_os = "wasi"))]
pub mod wallpaper;
#[cfg(target_os = "wasi")]
#[path = "web/wallpaper.rs"]
pub mod wallpaper;
#[cfg(target_os = "wasi")]
pub mod web;
#[cfg(not(target_os = "wasi"))]
pub(crate) use std::thread;
#[cfg(target_os = "wasi")]
#[path = "web/thread.rs"]
pub(crate) mod thread;
#[cfg(not(target_os = "wasi"))]
pub mod weather;
pub mod widget;
pub mod widgets;
pub mod wm;

pub use app::Shell;
pub use widget::{Context, Msg, ViewCx, Widget, WidgetCx, WidgetProxy};
