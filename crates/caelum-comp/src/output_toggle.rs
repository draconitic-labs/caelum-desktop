//! Turning outputs off and on (the Display page's "Enabled", KWin's
//! `Capability::Disable`).
//!
//! An output turned off leaves the layout and loses its wl_output global;
//! its CRTC goes dark (udev) or its swapchain goes (headless), and the
//! config keeps `enabled = false`. It stays known as a dormant `Output` in
//! `State::outputs_off` (modes, make, model, last mode and position), so
//! the Display page still lists it and can turn it on again. A connected
//! monitor the config turns off starts out dormant.

use caelum_config::OutputConfig;
use smithay::output::Output;

use crate::state::State;

impl State {
    /// Records a connected output that is kept off.
    pub fn output_off_add(&mut self, output: Output) {
        let name = output.name();
        self.outputs_off.retain(|o| o.name() != name);
        self.outputs_off.push(output);
        self.kde_output_changed();
    }

    /// Forgets a dormant output (lit again, or its monitor went).
    pub fn output_off_remove(&mut self, name: &str) {
        let before = self.outputs_off.len();
        self.outputs_off.retain(|o| o.name() != name);
        if self.outputs_off.len() != before {
            self.kde_output_changed();
        }
    }

    /// Every output the Display page lists, with whether it is on: the lit
    /// ones in order, then the dormant ones.
    pub fn outputs_known(&self) -> Vec<(Output, bool)> {
        let lit = self.outputs.iter().map(|o| (o.output.clone(), true));
        let off = self.outputs_off.iter().map(|o| (o.clone(), false));
        lit.chain(off).collect()
    }

    /// `name`'s `[[output]]` entry, added with the defaults if missing.
    pub fn output_config_mut(&mut self, name: &str) -> &mut OutputConfig {
        let outputs = &mut self.config.outputs;
        let i = match outputs.iter().position(|o| o.name == name) {
            Some(i) => i,
            None => {
                outputs.push(OutputConfig {
                    name: name.to_owned(),
                    ..OutputConfig::default()
                });
                outputs.len() - 1
            }
        };
        &mut outputs[i]
    }

    /// Turns a lit output off. The last one stays on (KWin: "Disabling all
    /// outputs through configuration changes is not allowed").
    pub fn output_turn_off(&mut self, output: &Output) -> Result<(), String> {
        if !self.outputs.iter().any(|o| &o.output == output) {
            return Err(format!("{} is not on", output.name()));
        }
        if self.outputs.len() < 2 {
            return Err("Disabling all outputs through configuration changes is not allowed".into());
        }
        let name = output.name();
        // Where it was, for when it comes back.
        let position = self.space.output_geometry(output).map(|g| g.loc);
        self.output_config_mut(&name).enabled = false;
        crate::backend::output_off(self, output);
        self.remove_output(output);
        output.change_current_state(None, None, None, position);
        self.output_off_add(output.clone());
        tracing::info!(output = name, "output turned off");
        Ok(())
    }

    /// Turns the dormant output `name` on; returns it lit.
    pub fn output_turn_on(&mut self, name: &str) -> Result<Output, String> {
        if let Some(o) = self.outputs.iter().find(|o| o.output.name() == name) {
            return Ok(o.output.clone());
        }
        if !self.outputs_off.iter().any(|o| o.name() == name) {
            return Err(format!("no output {name}"));
        }
        self.output_config_mut(name).enabled = true;
        match crate::backend::output_on(self, name) {
            Ok(o) => {
                self.output_off_remove(name);
                tracing::info!(output = name, "output turned on");
                Ok(o)
            }
            Err(e) => {
                self.output_config_mut(name).enabled = false;
                Err(e)
            }
        }
    }
}
