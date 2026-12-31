//! The page shows the wallpaper itself, behind every window.

#[path = "../wallpaper/image.rs"]
pub mod image;

use crate::desktop::Desktop;
use crate::widget::Msg;
use caelum_config::{Config, Wallpaper};
use client::Note;

pub mod client {
    pub enum Note {
        Banner(Option<String>),
    }
    impl Clone for Note {
        fn clone(&self) -> Self {
            let Note::Banner(b) = self;
            Note::Banner(b.clone())
        }
    }
}

#[derive(Default)]
pub struct Wall {
    pub banner: Option<String>,
}

impl Wall {
    pub fn start(&mut self, _: &Wallpaper, _: &Desktop, _: wisp::Proxy<Msg>) {}
    pub fn engine(&mut self, _: &Config, _: &Desktop) {}
    pub fn sync(&self, _: &Desktop) {}
    pub fn set(&self, _: &Wallpaper) {}
    pub fn note(&mut self, _: Note) {}
    pub fn pointer_sink(&self, _: &str) -> Option<crate::desktop_icons::view::PointerSink> {
        None
    }
}
