//! The widget kinds, by the `kind` names the config uses. Each kind lives
//! in its own file with `pub fn new(cx: &Context) -> Box<dyn Widget>`.

pub mod activity_pager;
#[cfg(not(target_os = "wasi"))]
pub mod catwalk;
pub mod clock;
pub mod launcher;
pub mod pager;
pub mod placeholder;
pub mod separator;
pub mod show_desktop;
pub mod spacer;
pub mod system_monitor;
#[cfg(not(target_os = "wasi"))]
pub mod system_tray;
pub mod thermal_monitor;
#[cfg(not(target_os = "wasi"))]
pub mod weather;
pub mod window_list;

use crate::widget::{Context, Widget};

/// Makes a widget from its config entry.
pub type Constructor = fn(&Context) -> Box<dyn Widget>;

/// Every kind the shell knows.
pub const KINDS: &[(&str, Constructor)] = &[
    ("activity_pager", activity_pager::new),
    #[cfg(not(target_os = "wasi"))]
    ("catwalk", catwalk::new),
    ("clock", clock::new),
    ("launcher", launcher::new),
    ("pager", pager::new),
    ("separator", separator::new),
    ("show_desktop", show_desktop::new),
    ("spacer", spacer::new),
    ("system_monitor", system_monitor::new),
    #[cfg(not(target_os = "wasi"))]
    ("system_tray", system_tray::new),
    ("thermal_monitor", thermal_monitor::new),
    #[cfg(not(target_os = "wasi"))]
    ("weather", weather::new),
    ("window_list", window_list::new),
];

/// The widget for `cx.widget.kind`; an unknown kind gets a placeholder
/// showing its name with a question mark.
pub fn build(cx: &Context) -> Box<dyn Widget> {
    match KINDS.iter().find(|(kind, _)| *kind == cx.widget.kind) {
        Some((_, new)) => new(cx),
        None => Box::new(placeholder::Placeholder::unknown(cx)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_are_unique_and_sorted() {
        assert!(KINDS.windows(2).all(|w| w[0].0 < w[1].0));
    }
}
