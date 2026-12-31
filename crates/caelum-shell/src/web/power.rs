//! No power profiles and no keyboard light to change.

use crate::osd::Osd;

#[derive(Clone, Copy)]
pub enum Kbd {
    Up,
    Down,
    Toggle,
}

#[derive(Default)]
pub struct Power;

impl Power {
    pub fn cycle_profile(&self, _: impl Fn(Osd) + Send + Sync + 'static) {}
    pub fn keyboard(&self, _: Kbd, _: impl Fn(Osd) + Send + Sync + 'static) {}
}
