//! Caelum's xdg-desktop-portal backend for Screenshot, ScreenCast and
//! RemoteDesktop.
//!
//! The compositor does the capturing (screenshots to PNG files, screen casts
//! as PipeWire streams it produces itself, see `caelum-screencast`); this
//! process brokers: it answers xdg-desktop-portal, lets the user choose what
//! to share, and asks the compositor over `caelum-ipc`.

pub mod chooser;
pub mod files;
pub mod input_prompt;
pub mod not_responding;
pub mod portal;
