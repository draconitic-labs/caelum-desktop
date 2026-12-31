//! A page has no graphics driver to read.

pub enum Reading {
    Celsius(f32),
    NotNow,
    GiveUp,
}

pub struct Device;

impl Device {
    pub fn open(_: &str) -> Option<Device> {
        None
    }
    pub fn read(&mut self) -> Reading {
        Reading::GiveUp
    }
}
