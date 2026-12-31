//! The compositor's state as the shell knows it, kept current from the IPC
//! event stream.

use caelum_ipc::{ActivityInfo, DesktopInfo, Event, OutputInfo, WindowInfo};

/// Windows, virtual desktops and outputs, for the pager, the window list
/// and every other widget that shows them.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Desktop {
    /// Whether the compositor is connected and has sent its snapshot.
    pub connected: bool,
    /// In stacking order as the compositor reported them (oldest first).
    pub windows: Vec<WindowInfo>,
    pub desktops: Vec<DesktopInfo>,
    pub current_desktop: u32,
    pub active_window: Option<u64>,
    pub outputs: Vec<OutputInfo>,
    pub show_desktop: bool,
    pub locked: bool,
    /// The activities and the current one (`Event::ActivitiesChanged`,
    /// sent right after the snapshot).
    pub activities: Vec<ActivityInfo>,
    pub current_activity: String,
    /// Outputs whose background layer the compositor reported hidden or
    /// shown (`Event::BackgroundVisible`); an output not listed counts as
    /// shown.
    pub background: Vec<(String, bool)>,
}

impl Desktop {
    /// Applies one event. Returns whether anything the shell shows changed.
    pub fn apply(&mut self, ev: &Event) -> bool {
        match ev.clone() {
            Event::Snapshot {
                windows,
                desktops,
                current_desktop,
                active_window,
                outputs,
                show_desktop,
                locked,
                ..
            } => {
                *self = Desktop {
                    connected: true,
                    windows,
                    desktops,
                    current_desktop,
                    active_window,
                    outputs,
                    show_desktop,
                    locked,
                    activities: std::mem::take(&mut self.activities),
                    current_activity: std::mem::take(&mut self.current_activity),
                    background: Vec::new(),
                };
            }
            Event::WindowAdded { window } | Event::WindowChanged { window } => {
                match self.windows.iter_mut().find(|w| w.id == window.id) {
                    Some(w) => *w = window,
                    None => self.windows.push(window),
                }
            }
            Event::WindowRemoved { id } => {
                self.windows.retain(|w| w.id != id);
                if self.active_window == Some(id) {
                    self.active_window = None;
                }
            }
            Event::ActiveWindow { id } => self.active_window = id,
            Event::DesktopsChanged { desktops, current } => {
                self.desktops = desktops;
                self.current_desktop = current;
            }
            Event::OutputsChanged { outputs } => self.outputs = outputs,
            Event::ShowDesktopChanged { shown } => self.show_desktop = shown,
            Event::Locked { locked } => self.locked = locked,
            Event::ActivitiesChanged {
                activities,
                current,
                ..
            } => {
                self.activities = activities;
                self.current_activity = current;
            }
            Event::BackgroundVisible { output, visible } => {
                match self.background.iter_mut().find(|(o, _)| *o == output) {
                    Some(b) => b.1 = visible,
                    None => self.background.push((output, visible)),
                }
            }
            // Actions, clipboard, replies, and events added to the protocol
            // later that the model does not hold.
            _ => return false,
        }
        true
    }

    /// Whether the desktop itself has the user's attention: Show Desktop is
    /// on, or no window is active, or the active one is minimized or on
    /// another virtual desktop. Wallpapers can read it (`cDesktop.z`).
    pub fn desktop_active(&self) -> bool {
        self.show_desktop
            || self
                .active_window
                .and_then(|id| self.window(id))
                .is_none_or(|w| w.minimized || w.desktop.is_some_and(|d| d != self.current_desktop))
    }

    /// Whether `output`'s wallpaper is on screen, as far as the compositor
    /// said (shown until it says otherwise).
    pub fn background_visible(&self, output: &str) -> bool {
        self.background
            .iter()
            .find(|(o, _)| o == output)
            .is_none_or(|(_, v)| *v)
    }

    /// The connection dropped: forget the compositor's state.
    pub fn disconnect(&mut self) {
        *self = Desktop::default();
    }

    pub fn window(&self, id: u64) -> Option<&WindowInfo> {
        self.windows.iter().find(|w| w.id == id)
    }

    /// Windows shown on desktop `index` (including those on all desktops)
    /// by the task widgets (window list, pager): as in Plasma's task
    /// models, not those that skip the taskbar nor transients of a window
    /// in the list.
    pub fn windows_on(&self, index: u32) -> impl Iterator<Item = &WindowInfo> {
        self.windows.iter().filter(move |w| {
            !w.skip_taskbar
                && w.parent.is_none_or(|p| self.window(p).is_none())
                && w.desktop.is_none_or(|d| d == index)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn win(id: u64, title: &str, desktop: Option<u32>) -> WindowInfo {
        WindowInfo {
            id,
            title: title.into(),
            desktop,
            ..WindowInfo::default()
        }
    }

    #[test]
    fn events_keep_the_model_current() {
        let mut d = Desktop::default();
        assert!(d.apply(&Event::Snapshot {
            version: 1,
            windows: vec![win(1, "a", Some(0))],
            desktops: vec![DesktopInfo {
                index: 0,
                name: "Desktop 1".into()
            }],
            current_desktop: 0,
            active_window: Some(1),
            outputs: vec![],
            show_desktop: false,
            locked: false
        }));
        assert!(d.connected);
        d.apply(&Event::WindowAdded {
            window: win(2, "b", None),
        });
        d.apply(&Event::WindowChanged {
            window: win(1, "a2", Some(1)),
        });
        assert_eq!(d.window(1).unwrap().title, "a2");
        assert_eq!(d.windows_on(0).map(|w| w.id).collect::<Vec<_>>(), vec![2]);
        assert_eq!(
            d.windows_on(1).map(|w| w.id).collect::<Vec<_>>(),
            vec![1, 2]
        );
        // A window that skips the taskbar leaves the task widgets.
        d.apply(&Event::WindowChanged {
            window: WindowInfo {
                skip_taskbar: true,
                ..win(2, "b", None)
            },
        });
        assert_eq!(d.windows_on(1).map(|w| w.id).collect::<Vec<_>>(), vec![1]);
        // So does a transient of a window in the list, until that window
        // goes.
        d.apply(&Event::WindowAdded {
            window: WindowInfo {
                parent: Some(1),
                ..win(3, "dialog", Some(1))
            },
        });
        assert_eq!(d.windows_on(1).map(|w| w.id).collect::<Vec<_>>(), vec![1]);
        d.apply(&Event::WindowRemoved { id: 1 });
        assert_eq!(d.windows_on(1).map(|w| w.id).collect::<Vec<_>>(), vec![3]);
        assert_eq!(d.active_window, None);
        assert!(!d.apply(&Event::Reply {
            ok: true,
            message: None
        }));
        d.disconnect();
        assert_eq!(d, Desktop::default());
    }

    #[test]
    fn desktop_active_follows_the_active_window() {
        let mut d = Desktop {
            connected: true,
            windows: vec![win(1, "a", Some(0)), win(2, "b", Some(1))],
            ..Desktop::default()
        };
        assert!(d.desktop_active(), "no active window");
        d.active_window = Some(1);
        assert!(!d.desktop_active(), "a window on this desktop is active");
        d.windows[0].minimized = true;
        assert!(d.desktop_active(), "the active window is minimized");
        d.active_window = Some(2);
        assert!(
            d.desktop_active(),
            "the active window is on another desktop"
        );
        d.current_desktop = 1;
        assert!(!d.desktop_active());
        d.show_desktop = true;
        assert!(d.desktop_active(), "Show Desktop");
    }
}
