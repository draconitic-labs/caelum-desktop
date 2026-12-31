//! A page cannot change a monitor's brightness.

use crate::osd::Osd;
use caelum_config::OutputConfig;
use caelum_ipc::OutputInfo;

#[derive(Default)]
pub struct Brightness;

pub fn screens(_: &[OutputInfo], _: &[OutputConfig]) {}

impl Brightness {
    pub fn press(&mut self, _: (), _: bool, _: u32, _: impl Fn(Osd) + Send + Sync + 'static) {}
    pub fn outputs(&mut self, _: ()) {}
}
