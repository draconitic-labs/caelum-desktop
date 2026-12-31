//! Actions from shortcuts and `Request::RunAction`.
//!
//! The compositor runs window and session actions itself and forwards the
//! shell's (launcher, clipboard, screenshots, audio, media, brightness,
//! logout prompts, launching desktop files, the keyboard backlight, power
//! profiles, task entries, panel focus, the tile editor and the activities
//! panel) to IPC subscribers as `Event::Action`. Window-management actions
//! go to `wm/actions.rs`.

use std::io;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};

use caelum_config::Action;
use caelum_ipc::Event;

use crate::state::State;

impl State {
    /// A shortcut's action. Leaving the session without a prompt goes
    /// through the shell when it runs, as Plasma's shortcuts go through
    /// ksmserver: it saves the open apps for the next login and closes
    /// them before the session ends. `Request::RunAction` (the shell's
    /// last step, `caelum-msg`) still acts at once.
    pub fn run_shortcut(&mut self, action: Action) -> Result<(), String> {
        use Action as A;
        if matches!(action, A::Logout | A::Reboot | A::PowerOff)
            && self.ipc_has_subscriber("caelum-shell")
        {
            self.ipc_broadcast(&Event::Action { action });
            return Ok(());
        }
        self.run_action(action)
    }

    pub fn run_action(&mut self, action: Action) -> Result<(), String> {
        use Action as A;
        match action {
            A::Spawn { command } => self.spawn(&command),
            A::ReloadConfig => self.reload_config(),
            A::Lock => {
                self.lock_session(false);
                Ok(())
            }
            // As `Request::Quit`: the session ends with the compositor.
            A::Logout => {
                self.loop_signal.stop();
                Ok(())
            }
            A::CloseWindow => {
                let w = self.active_window.clone().ok_or("no active window")?;
                self.wm_close(&w);
                Ok(())
            }
            A::ToggleLauncher
            | A::ClipboardMenu
            | A::Screenshot { .. }
            | A::VolumeUp { .. }
            | A::VolumeDown { .. }
            | A::MuteToggle
            | A::MicVolumeUp
            | A::MicVolumeDown
            | A::MicMuteToggle
            | A::MediaPlayPause
            | A::MediaPause
            | A::MediaStop
            | A::MediaNext
            | A::MediaPrevious
            | A::MediaSeek { .. }
            | A::BrightnessUp { .. }
            | A::BrightnessDown { .. }
            | A::LogoutPrompt
            | A::Launch { .. }
            | A::KeyboardBrightnessUp
            | A::KeyboardBrightnessDown
            | A::KeyboardBacklightToggle
            | A::CyclePowerProfile
            | A::ActivateTaskEntry { .. }
            | A::CyclePanelFocus
            | A::ToggleActivityManager
            | A::LogoutConfirm
            | A::RebootConfirm
            | A::PowerOffConfirm
            | A::SearchClipboard => {
                self.ipc_broadcast(&Event::Action { action });
                Ok(())
            }
            // The tiles editor effect's shortcut, while Plasma has it on.
            A::EditTiles => {
                if self.config.effects.tileseditor {
                    self.ipc_broadcast(&Event::Action { action });
                }
                Ok(())
            }
            A::WalkActivities { reverse } => {
                let m = self
                    .seat
                    .get_keyboard()
                    .map(|k| k.modifier_state())
                    .unwrap_or_default();
                self.wm_walk_activities(reverse, [m.alt, m.logo, m.ctrl]);
                Ok(())
            }
            A::ReleaseInputCapture => {
                self.release_input_capture();
                Ok(())
            }
            A::ToggleNightLight => {
                self.night_light_toggle();
                Ok(())
            }
            other => self.wm_run_action(other),
        }
    }

    /// Starts `argv` in this session, detached: a double fork, so the
    /// program is not the compositor's child and never becomes a zombie.
    pub fn spawn(&self, argv: &[String]) -> Result<(), String> {
        self.spawn_with(argv, &[])
    }

    /// [`State::spawn`] with variables added to the session's.
    pub fn spawn_with(&self, argv: &[String], env: &[(&str, String)]) -> Result<(), String> {
        let (prog, args) = argv.split_first().ok_or("empty command")?;
        let mut cmd = Command::new(prog);
        cmd.args(args)
            .envs(self.child_env())
            .envs(env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::null());
        let files = crate::nofile::inherited();
        // SAFETY: only async-signal-safe calls (fork, setsid, setrlimit, _exit) run between fork and exec.
        unsafe {
            cmd.pre_exec(move || match libc::fork() {
                -1 => Err(io::Error::last_os_error()),
                0 => {
                    libc::setsid();
                    if let Some(l) = &files {
                        libc::setrlimit(libc::RLIMIT_NOFILE, l);
                    }
                    Ok(())
                }
                _ => libc::_exit(0),
            });
        }
        let mut child = cmd.spawn().map_err(|e| format!("{prog}: {e}"))?;
        // Reaps the intermediate process, which exits at once.
        child.wait().map_err(|e| format!("{prog}: {e}"))?;
        Ok(())
    }

    /// Re-reads the config and applies what can change at runtime:
    /// keyboard layout and repeat, cursor theme, colours and decorations.
    pub fn reload_config(&mut self) -> Result<(), String> {
        crate::stats::part("reading the config");
        let config = crate::load_config(self.config_path.as_deref())?;
        let kb = &config.input.keyboard;
        if let Some(keyboard) = self.seat.get_keyboard() {
            let keymap = |k: &caelum_config::Keyboard| {
                let k = [&k.model, &k.layout, &k.variant, &k.options];
                k.map(String::clone)
            };
            // A new keymap starts with Num Lock and Caps Lock off, so the
            // same one is not loaded again.
            if keymap(kb) != keymap(&self.config.input.keyboard) {
                let xkb = smithay::input::keyboard::XkbConfig {
                    rules: "",
                    model: &kb.model,
                    layout: &kb.layout,
                    variant: &kb.variant,
                    options: (!kb.options.is_empty()).then(|| kb.options.clone()),
                };
                keyboard
                    .set_xkb_config(self, xkb)
                    .map_err(|e| format!("keyboard: {e:?}"))?;
            }
            keyboard.change_repeat_info(kb.repeat_rate_hz as i32, kb.repeat_delay_ms as i32);
        }
        self.cursor
            .set_theme(&config.theme.cursor_theme, config.theme.cursor_size);
        // `blendchanges`: the old look, held, fades into the new one.
        if config.theme != self.config.theme {
            self.fx_blend_changes(config.effects.blendchanges);
        }
        let effects = self.config.effects.clone();
        self.config = config;
        self.fx_effects_reloaded(&effects);
        self.wm.keys.invalidate();
        self.wm_rules_reloaded();
        self.backend.config_reloaded(&self.config);
        self.queue_redraw_all();
        self.protocols_config_reloaded();
        self.wm_activities_config_reloaded();
        self.wm_desktops_config_reloaded();
        // Tiled windows follow a changed tile layout or desktop.
        self.wm_tiles_follow_desktop();
        self.ipc_broadcast(&caelum_ipc::Event::ConfigReloaded);
        Ok(())
    }
}
