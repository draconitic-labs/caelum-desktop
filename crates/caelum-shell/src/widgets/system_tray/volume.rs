//! `volume`: the default output and input, their volume and mute, a device
//! chooser, per-application streams, and the user's volume and microphone
//! keys with the on-screen display. Plasma's `org.kde.plasma.volume`.
//!
//! The service side is [`pa`]: the PulseAudio protocol to pipewire-pulse,
//! as a loop source on the UI thread. This file is the item: Plasma's
//! volume semantics, the icon and the popup.

pub mod pa;
pub mod services;

use super::{Category, Icon, ItemContext, ItemCx, ItemView, Status, Tooltip, TrayItem};
use crate::osd::Osd;
use crate::widget::Msg;
use caelum_config::Action;
use pa::{Client, Device, Model, Stream, Target};
use serde::Deserialize;
use services::Emit;
use std::any::Any;
use std::cell::RefCell;
use std::rc::Rc;
use wisp::prelude::*;

/// The tray's constructor: options from the tray's `volume` table (the
/// importer fills it from `plasmaparc`).
pub fn new(cx: &ItemContext) -> Box<dyn TrayItem> {
    let options = cx
        .widget
        .options
        .get("volume")
        .cloned()
        .and_then(|v| v.try_into().ok())
        .unwrap_or_default();
    Box::new(Volume::new(options))
}

/// The item's options (Plasma's `plasmaparc`: `VolumeStep`,
/// `RaiseMaximumVolume`, `AudioFeedback`).
#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub struct Options {
    /// Percent per wheel notch and per microphone key.
    pub step: u32,
    /// Allow up to 150 % (Plasma's "Raise maximum volume").
    pub raise_maximum: bool,
    /// Play the theme's `audio-volume-change` when the output volume
    /// changes (Plasma's "Audio feedback for volume changes", on by
    /// default).
    pub audio_feedback: bool,
}

impl Default for Options {
    fn default() -> Options {
        Options {
            step: 5,
            raise_maximum: false,
            audio_feedback: true,
        }
    }
}

impl Options {
    pub fn max_percent(&self) -> u32 {
        if self.raise_maximum { 150 } else { 100 }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Tab {
    #[default]
    Devices,
    Applications,
}

/// The item's messages.
#[derive(Clone, Debug, PartialEq)]
pub enum VolMsg {
    /// The model changed (from the loop source).
    Changed,
    Tab(Tab),
    /// A slider moved to this percent.
    SetPercent(Target, f32),
    /// A slider was let go, or stepped by a key.
    Released(Target),
    /// Another process asked for a KNotification event's sound
    /// (`org.caelum.Sounds1`): component, event.
    Event(String, String),
    ToggleMute(Target),
    SetDefault {
        sink: bool,
        name: String,
    },
    SetPort(Target, String),
    Move {
        input: u32,
        sink: u32,
    },
}

pub struct Volume {
    options: Options,
    client: Rc<RefCell<Client>>,
    tab: Tab,
    started: bool,
    /// Whether the popup shows (between `activate` and `popup_closed`).
    open: bool,
}

impl Volume {
    pub fn new(options: Options) -> Volume {
        Volume::with_client(options, Client::new(None))
    }

    /// An item over a given client (tests attach it to a fake server).
    pub fn with_client(options: Options, client: Client) -> Volume {
        Volume {
            options,
            client: Rc::new(RefCell::new(client)),
            tab: Tab::Devices,
            started: false,
            open: false,
        }
    }

    pub fn client(&self) -> &Rc<RefCell<Client>> {
        &self.client
    }

    /// Moves the default sink (`sink`) or source by `delta` percent, as
    /// Plasma does: from the shown percent of the loudest channel, clamped
    /// to `0..=max`, balance kept, muted exactly at 0, and the on-screen
    /// display updated before the server answers.
    fn step(&mut self, sink: bool, delta: i32, cx: &mut ItemCx) {
        let max = self.options.max_percent();
        let (osd, index) = {
            let mut c = self.client.borrow_mut();
            let dev = if sink {
                c.model.default_sink()
            } else {
                c.model.default_source()
            };
            let Some(d) = dev.cloned() else {
                return;
            };
            let target = (d.percent() as i32 + delta).clamp(0, max as i32) as u32;
            let t = if sink {
                Target::Sink(d.index)
            } else {
                Target::Source(d.index)
            };
            c.set_volume(t, pa::scale_channels(&d.volume, pa::to_raw(target)));
            let mute = target == 0;
            if mute != d.muted {
                c.set_mute(t, mute);
            }
            (level_osd(sink, target, mute, max), d.index)
        };
        services::show_osd(cx, osd);
        // plasma-pa's volume keys and wheel: every output step, even one
        // stopped at the limit; microphone steps are silent.
        if sink {
            self.feedback(index);
        }
    }

    /// plasma-pa's `playFeedback` (the client must not be borrowed).
    fn feedback(&self, sink: u32) {
        if self.options.audio_feedback {
            crate::sound::volume_feedback(sink);
        }
    }

    fn toggle_default_mute(&mut self, sink: bool, cx: &mut ItemCx) {
        let max = self.options.max_percent();
        let (osd, unmuted) = {
            let mut c = self.client.borrow_mut();
            let dev = if sink {
                c.model.default_sink()
            } else {
                c.model.default_source()
            };
            let Some(d) = dev.cloned() else {
                return;
            };
            let t = if sink {
                Target::Sink(d.index)
            } else {
                Target::Source(d.index)
            };
            let mute = !d.muted;
            c.set_mute(t, mute);
            if !mute && d.percent() == 0 {
                // Unmuting at 0 % would still be silent: Plasma restores a
                // step.
                let v = pa::to_raw(self.options.step);
                c.set_volume(t, pa::scale_channels(&d.volume, v));
            }
            let osd = if sink {
                level_osd(true, if mute { 0 } else { d.percent() }, mute, max)
            } else if mute {
                Osd::text("microphone-sensitivity-muted", "Microphone muted")
            } else {
                Osd::text(mic_icon(d.percent(), false), "Microphone unmuted")
            };
            (osd, (sink && !mute).then_some(d.index))
        };
        services::show_osd(cx, osd);
        // plasma-pa's `muteVolume`: a sound when the output unmutes.
        if let Some(i) = unmuted {
            self.feedback(i);
        }
    }

    fn model(&self) -> std::cell::Ref<'_, Model> {
        std::cell::Ref::map(self.client.borrow(), |c| &c.model)
    }
}

/// Plasma's speaker icon for a percent.
pub fn speaker_icon(percent: u32, muted: bool) -> &'static str {
    match percent {
        _ if muted => "audio-volume-muted",
        0 => "audio-volume-muted",
        1..=25 => "audio-volume-low",
        26..=75 => "audio-volume-medium",
        _ => "audio-volume-high",
    }
}

/// Plasma's microphone icon for a percent.
pub fn mic_icon(percent: u32, muted: bool) -> &'static str {
    match percent {
        _ if muted => "microphone-sensitivity-muted",
        0 => "microphone-sensitivity-muted",
        1..=25 => "microphone-sensitivity-low",
        26..=75 => "microphone-sensitivity-medium",
        _ => "microphone-sensitivity-high",
    }
}

fn level_osd(sink: bool, percent: u32, muted: bool, max: u32) -> Osd {
    let icon = if sink {
        speaker_icon(percent, muted)
    } else {
        mic_icon(percent, muted)
    };
    let shown = if muted { 0 } else { percent };
    if max > 100 {
        Osd::level_up_to(icon, shown, max)
    } else {
        Osd::level(icon, shown)
    }
}

impl TrayItem for Volume {
    fn title(&self) -> String {
        "Audio Volume".into()
    }

    fn icon(&self) -> Icon {
        let m = self.model();
        Icon::name(match m.default_sink() {
            Some(d) => speaker_icon(d.percent(), d.muted),
            None => "audio-volume-muted",
        })
    }

    fn category(&self) -> Category {
        Category::Hardware
    }

    fn status(&self) -> Status {
        if self.model().connected {
            Status::Active
        } else {
            Status::Passive
        }
    }

    fn tooltip(&self) -> Option<Tooltip> {
        let m = self.model();
        let (title, text) = match m.default_sink() {
            Some(d) if d.muted => ("Muted".into(), d.description.clone()),
            Some(d) => (format!("Volume at {}%", d.percent()), d.description.clone()),
            None if m.connected => ("No output device".into(), String::new()),
            None => ("Audio service not running".into(), String::new()),
        };
        Some(Tooltip { title, text })
    }

    fn init(&mut self, cx: &mut ItemCx) {
        if std::mem::replace(&mut self.started, true) {
            return;
        }
        let proxy = cx.proxy();
        self.client
            .borrow_mut()
            .on_change(move || proxy.send(VolMsg::Changed));
        crate::sound::attach(&self.client);
        wisp::ext::add_loop_source(pa::Source(self.client.clone()));
        let proxy = cx.proxy();
        crate::bus::spawn(crate::sound::bus::run(move |c, e| {
            proxy.send(VolMsg::Event(c, e))
        }))
        .detach();
    }

    fn update(&mut self, msg: &(dyn Any + Send + Sync), _cx: &mut ItemCx) {
        let Some(msg) = msg.downcast_ref::<VolMsg>() else {
            return;
        };
        // The popup's output sliders, when let go or stepped by a key
        // (plasma-pa's `ListItemBase`: sinks only).
        match msg {
            VolMsg::Released(Target::Sink(i)) => return self.feedback(*i),
            VolMsg::Released(_) => return,
            VolMsg::Event(component, event) => return crate::sound::event(component, event),
            _ => {}
        }
        let mut c = self.client.borrow_mut();
        match msg {
            VolMsg::Changed | VolMsg::Released(_) | VolMsg::Event(..) => {}
            VolMsg::Tab(t) => self.tab = *t,
            VolMsg::SetPercent(t, p) => {
                let p = p.round().clamp(0.0, self.options.max_percent() as f32) as u32;
                if let Some(cur) = current_volume(&c.model, *t) {
                    c.set_volume(*t, pa::scale_channels(&cur, pa::to_raw(p)));
                }
            }
            VolMsg::ToggleMute(t) => {
                if let Some(m) = current_mute(&c.model, *t) {
                    c.set_mute(*t, !m);
                }
            }
            VolMsg::SetDefault { sink, name } => c.set_default(*sink, name),
            VolMsg::SetPort(t, port) => c.set_port(*t, port),
            VolMsg::Move { input, sink } => c.move_sink_input(*input, *sink),
        }
    }

    fn action(&mut self, action: &Action, cx: &mut ItemCx) -> bool {
        let mic = self.options.step as i32;
        match action {
            Action::VolumeUp { step } => self.step(true, *step as i32, cx),
            Action::VolumeDown { step } => self.step(true, -(*step as i32), cx),
            Action::MuteToggle => self.toggle_default_mute(true, cx),
            Action::MicVolumeUp => self.step(false, mic, cx),
            Action::MicVolumeDown => self.step(false, -mic, cx),
            Action::MicMuteToggle => self.toggle_default_mute(false, cx),
            _ => return false,
        }
        true
    }

    fn activate(&mut self, cx: &mut ItemCx) {
        // Opening: follow application streams while the popup shows.
        if !self.open {
            self.open = true;
            self.client.borrow_mut().set_streams(true);
        }
        cx.toggle_popup();
    }

    fn secondary_activate(&mut self, cx: &mut ItemCx) {
        self.toggle_default_mute(true, cx);
    }

    fn scroll(&mut self, steps: f32, horizontal: bool, cx: &mut ItemCx) {
        let delta = (steps * self.options.step as f32).round() as i32;
        if delta != 0 && !horizontal {
            self.step(true, delta, cx);
        }
    }

    fn popup(&self, v: &ItemView) -> Option<Element<Msg>> {
        Some(popup(&self.model(), self.tab, &self.options, v))
    }

    fn popup_size(&self) -> Option<(f32, f32)> {
        Some((400.0, 460.0))
    }

    fn popup_closed(&mut self) {
        self.open = false;
        self.client.borrow_mut().set_streams(false);
        self.tab = Tab::Devices;
    }
}

fn current_volume(m: &Model, t: Target) -> Option<Vec<u32>> {
    match t {
        Target::Sink(i) => m.sinks.get(&i).map(|d| d.volume.clone()),
        Target::Source(i) => m.sources.get(&i).map(|d| d.volume.clone()),
        Target::SinkInput(i) => m.sink_inputs.get(&i).map(|s| s.volume.clone()),
        Target::SourceOutput(i) => m.source_outputs.get(&i).map(|s| s.volume.clone()),
    }
}

fn current_mute(m: &Model, t: Target) -> Option<bool> {
    match t {
        Target::Sink(i) => m.sinks.get(&i).map(|d| d.muted),
        Target::Source(i) => m.sources.get(&i).map(|d| d.muted),
        Target::SinkInput(i) => m.sink_inputs.get(&i).map(|s| s.muted),
        Target::SourceOutput(i) => m.source_outputs.get(&i).map(|s| s.muted),
    }
}

fn popup(m: &Model, tab: Tab, o: &Options, v: &ItemView) -> Element<Msg> {
    let e = Emit::of(v);
    let muted_text = crate::theme::color(v.palette.text_inactive);
    if !m.connected {
        return col![
            text("Audio service not running").bold(),
            text("Waiting for pipewire-pulse (PulseAudio protocol).").color(muted_text),
        ]
        .gap(6.0)
        .into();
    }
    let tab_button = |t: Tab, label: &'static str| {
        let b = button(text(label)).on_press(e.msg(VolMsg::Tab(t)));
        if t == tab { b.secondary() } else { b.ghost() }
    };
    let tabs = row![
        tab_button(Tab::Devices, "Devices"),
        tab_button(Tab::Applications, "Applications")
    ]
    .gap(4.0);
    let body: Element<Msg> = match tab {
        Tab::Devices => devices(m, o, v, e),
        Tab::Applications => applications(m, o, v, e),
    };
    col![tabs, scroll(body).fill()].gap(8.0).fill()
}

fn devices(m: &Model, o: &Options, v: &ItemView, e: Emit) -> Element<Msg> {
    let mut c = column(Vec::new()).gap(10.0);
    c = c.push(heading("Playback Devices", v));
    for d in m.sinks.values() {
        c = c.push(device_row(d, true, d.name == m.default_sink, o, v, e));
    }
    let inputs: Vec<&Device> = m.sources.values().filter(|d| !d.monitor).collect();
    if !inputs.is_empty() {
        c = c.push(heading("Recording Devices", v));
        for d in inputs {
            c = c.push(device_row(d, false, d.name == m.default_source, o, v, e));
        }
    }
    c.into()
}

fn heading(s: &'static str, v: &ItemView) -> Element<Msg> {
    text(s)
        .semibold()
        .color(crate::theme::color(v.palette.text_inactive))
        .into()
}

fn device_row(
    d: &Device,
    sink: bool,
    is_default: bool,
    o: &Options,
    v: &ItemView,
    e: Emit,
) -> Element<Msg> {
    let t = if sink {
        Target::Sink(d.index)
    } else {
        Target::Source(d.index)
    };
    let icon_name = if sink {
        speaker_icon(d.percent(), d.muted)
    } else {
        mic_icon(d.percent(), d.muted)
    };
    let name = if d.description.is_empty() {
        d.name.clone()
    } else {
        d.description.clone()
    };
    let select = radio::<Msg>(is_default, name).on_change({
        let name = d.name.clone();
        move |_| {
            e.msg(VolMsg::SetDefault {
                sink,
                name: name.clone(),
            })
        }
    });
    let mut col = column(Vec::new()).gap(4.0).push(select);
    col = col.push(level_row(icon_name, d.percent(), d.muted, t, o, v, e));
    if d.ports.len() > 1 {
        let mut ports = row(Vec::new()).gap(4.0).wrap();
        for (i, p) in d.ports.iter().enumerate() {
            let label = if p.description.is_empty() {
                p.name.clone()
            } else {
                p.description.clone()
            };
            let b = button(text(label).size(12.0)).padding((6.0, 3.0));
            let b = if Some(i) == d.active_port {
                b.secondary()
            } else if p.available {
                b.ghost()
                    .on_press(e.msg(VolMsg::SetPort(t, p.name.clone())))
            } else {
                b.ghost()
            };
            ports = ports.push(b);
        }
        col = col.push(ports);
    }
    col.into()
}

/// Mute button, slider and percent.
fn level_row(
    icon_name: &str,
    percent: u32,
    muted: bool,
    t: Target,
    o: &Options,
    v: &ItemView,
    e: Emit,
) -> Element<Msg> {
    let fg = crate::theme::color(v.palette.text);
    let mute = button(crate::glyphs::icon(icon_name, 18.0, fg))
        .ghost()
        .padding(4.0)
        .on_press(e.msg(VolMsg::ToggleMute(t)));
    let s = slider::<Msg>(0.0, o.max_percent() as f32, percent as f32)
        .step(1.0)
        .on_change(move |p| e.msg(VolMsg::SetPercent(t, p)))
        .on_release(move |_| e.msg(VolMsg::Released(t)));
    let label = text(format!("{percent}%")).size(12.0);
    let label = if muted {
        label.color(crate::theme::color(v.palette.text_inactive))
    } else {
        label
    };
    row![
        mute,
        Element::new(s).fill_width(),
        Element::new(label).width(40.0)
    ]
    .gap(6.0)
    .into()
}

fn applications(m: &Model, o: &Options, v: &ItemView, e: Emit) -> Element<Msg> {
    let muted_text = crate::theme::color(v.palette.text_inactive);
    let mut c = column(Vec::new()).gap(10.0);
    let playing: Vec<&Stream> = m.sink_inputs.values().collect();
    let recording: Vec<&Stream> = m.source_outputs.values().collect();
    if playing.is_empty() && recording.is_empty() {
        return text("No applications playing or recording audio")
            .color(muted_text)
            .into();
    }
    if !playing.is_empty() {
        c = c.push(heading("Playback Streams", v));
        for s in playing {
            c = c.push(stream_row(s, true, m, o, v, e));
        }
    }
    if !recording.is_empty() {
        c = c.push(heading("Recording Streams", v));
        for s in recording {
            c = c.push(stream_row(s, false, m, o, v, e));
        }
    }
    c.into()
}

fn stream_row(
    s: &Stream,
    playback: bool,
    m: &Model,
    o: &Options,
    v: &ItemView,
    e: Emit,
) -> Element<Msg> {
    let accent = crate::theme::color(v.palette.accent);
    let muted_text = crate::theme::color(v.palette.text_inactive);
    let t = if playback {
        Target::SinkInput(s.index)
    } else {
        Target::SourceOutput(s.index)
    };
    let title = if s.title.is_empty() || s.title == s.app {
        text(s.app.clone()).semibold()
    } else {
        text(format!("{}: {}", s.app, s.title)).semibold()
    };
    let head = row![
        crate::glyphs::app_icon(
            if s.icon.is_empty() { &s.app } else { &s.icon },
            20.0,
            accent
        ),
        Element::new(title.no_wrap()).fill_width()
    ]
    .gap(6.0);
    let icon_name = if playback {
        speaker_icon(s.percent(), s.muted)
    } else {
        mic_icon(s.percent(), s.muted)
    };
    let mut col = column(Vec::new()).gap(4.0).push(head);
    if s.has_volume {
        col = col.push(level_row(icon_name, s.percent(), s.muted, t, o, v, e));
    }
    if playback && m.sinks.len() > 1 {
        let mut to = row(Vec::new()).gap(4.0).wrap();
        for d in m.sinks.values() {
            let label = if d.description.is_empty() {
                &d.name
            } else {
                &d.description
            };
            let b = button(text(label.clone()).size(12.0)).padding((6.0, 3.0));
            to = to.push(if d.index == s.device {
                b.secondary()
            } else {
                b.ghost().on_press(e.msg(VolMsg::Move {
                    input: s.index,
                    sink: d.index,
                }))
            });
        }
        col = col.push(to);
    }
    if s.corked {
        col = col.push(text("Paused").size(12.0).color(muted_text));
    }
    col.into()
}

#[cfg(test)]
mod tests {
    use super::pa::fake::{Server, pair, pump};
    use super::services::host::{Host, act, deliver, shot};
    use super::*;

    fn item() -> (Volume, Server) {
        let (c, s) = pair();
        let o = Options {
            step: 5,
            raise_maximum: true,
            audio_feedback: true,
        };
        (Volume::with_client(o, c), s)
    }

    /// Feedback plays: (sink, role) of each `PLAY_SAMPLE` since `from`.
    fn feedback(s: &Server, from: usize) -> Vec<Option<u32>> {
        s.log[from..]
            .iter()
            .filter_map(|c| match c {
                pulseaudio::protocol::Command::PlaySample(p) => Some(p.sink_index),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn output_changes_play_the_volume_tick_as_plasma_pa_does() {
        let _home = crate::sound::testing::Home::new("volume-item");
        let (v, mut s) = item();
        crate::sound::attach(v.client());
        let (mut h, _) = Host::new(v).headless();
        fn pump_all(h: &mut Headless<Host<Volume>>, s: &mut Server) {
            let mut c = h.app().item.client.borrow_mut();
            for _ in 0..4 {
                pump(&mut c, s);
            }
        }
        let from = s.log.len();
        // Keys (even stopped at a limit) and the wheel: each output step.
        act(&mut h, |i, cx| {
            assert!(i.action(&Action::VolumeUp { step: 5 }, cx))
        });
        act(&mut h, |i, cx| {
            assert!(i.action(&Action::VolumeDown { step: 1 }, cx))
        });
        act(&mut h, |i, cx| i.scroll(1.0, false, cx));
        pump_all(&mut h, &mut s);
        assert_eq!(feedback(&s, from), vec![Some(0); 3]);
        // Microphone keys and muting: silent. Unmuting: a tick.
        let from = s.log.len();
        act(&mut h, |i, cx| assert!(i.action(&Action::MicVolumeUp, cx)));
        act(&mut h, |i, cx| assert!(i.action(&Action::MuteToggle, cx)));
        pump_all(&mut h, &mut s);
        assert_eq!(feedback(&s, from), vec![]);
        act(&mut h, |i, cx| i.secondary_activate(cx));
        pump_all(&mut h, &mut s);
        assert_eq!(feedback(&s, from), vec![Some(0)]);
        // The popup: an output slider let go; a stream's slider is silent.
        let from = s.log.len();
        deliver(&mut h, VolMsg::Released(Target::Sink(0)));
        deliver(&mut h, VolMsg::Released(Target::SinkInput(4)));
        pump_all(&mut h, &mut s);
        assert_eq!(feedback(&s, from), vec![Some(0)]);
        // One upload for all of it.
        assert_eq!(
            s.count(0, |c| matches!(
                c,
                pulseaudio::protocol::Command::CreateUploadStream(_)
            )),
            1
        );
    }

    #[test]
    fn audio_feedback_off_plays_nothing() {
        let _home = crate::sound::testing::Home::new("volume-off");
        let (c, mut s) = pair();
        let o = Options {
            audio_feedback: false,
            ..Options::default()
        };
        let v = Volume::with_client(o, c);
        crate::sound::attach(v.client());
        let (mut h, _) = Host::new(v).headless();
        let from = s.log.len();
        act(&mut h, |i, cx| {
            assert!(i.action(&Action::VolumeUp { step: 5 }, cx))
        });
        deliver(&mut h, VolMsg::Released(Target::Sink(0)));
        {
            let app = h.app();
            let mut c = app.item.client.borrow_mut();
            pump(&mut c, &mut s);
        }
        assert_eq!(feedback(&s, from), vec![]);
    }

    fn sink_percent(s: &Server) -> Vec<u32> {
        s.sinks[0]
            .cvolume
            .channels()
            .iter()
            .map(|v| pa::percent(v.as_u32()))
            .collect()
    }

    #[test]
    fn volume_keys_step_from_the_shown_percent_and_show_the_osd() {
        let (v, mut s) = item();
        let (mut h, _) = Host::new(v).headless();
        for _ in 0..3 {
            act(&mut h, |i, cx| {
                assert!(i.action(&Action::VolumeUp { step: 5 }, cx));
            });
        }
        let osd = h.app().osd.last().cloned().unwrap();
        assert_eq!(osd, Osd::level_up_to("audio-volume-medium", 55, 150));
        {
            let app = h.app();
            let mut c = app.item.client.borrow_mut();
            pump(&mut c, &mut s);
        }
        assert_eq!(
            sink_percent(&s),
            vec![55, 55],
            "three presses add 15 %, not 5 %"
        );
        for _ in 0..30 {
            act(&mut h, |i, cx| {
                i.action(&Action::VolumeUp { step: 5 }, cx);
            });
        }
        let osd = h.app().osd.last().cloned().unwrap();
        assert_eq!(
            osd,
            Osd::level_up_to("audio-volume-high", 150, 150),
            "clamped at 150 %"
        );
        for _ in 0..40 {
            act(&mut h, |i, cx| {
                i.action(&Action::VolumeDown { step: 5 }, cx);
            });
        }
        {
            let app = h.app();
            let mut c = app.item.client.borrow_mut();
            pump(&mut c, &mut s);
        }
        assert_eq!(sink_percent(&s), vec![0, 0]);
        assert!(s.sinks[0].muted, "muted exactly at 0 %, as Plasma does");
        let osd = h.app().osd.last().cloned().unwrap();
        assert_eq!(osd, Osd::level_up_to("audio-volume-muted", 0, 150));
    }

    #[test]
    fn mute_and_mic_keys() {
        let (v, mut s) = item();
        let (mut h, _) = Host::new(v).headless();
        act(&mut h, |i, cx| assert!(i.action(&Action::MuteToggle, cx)));
        act(&mut h, |i, cx| {
            assert!(i.action(&Action::MicMuteToggle, cx))
        });
        act(&mut h, |i, cx| {
            assert!(!i.action(&Action::MediaNext, cx), "not ours")
        });
        let osd = h.app().osd.clone();
        assert_eq!(osd[0], Osd::level_up_to("audio-volume-muted", 0, 150));
        assert_eq!(
            osd[1],
            Osd::text("microphone-sensitivity-muted", "Microphone muted")
        );
        {
            let app = h.app();
            let mut c = app.item.client.borrow_mut();
            pump(&mut c, &mut s);
        }
        assert!(s.sinks[0].muted);
        act(&mut h, |i, cx| {
            i.action(&Action::MicVolumeDown, cx);
        });
        let osd = h.app().osd.last().cloned().unwrap();
        assert_eq!(
            osd,
            Osd::level_up_to("microphone-sensitivity-medium", 75, 150)
        );
    }

    #[test]
    fn popup_renders_devices_and_applications() {
        let (v, mut s) = item();
        s.sinks.push(pa::fake::sink(3, c"hdmi", 100, 2));
        s.inputs = vec![pulseaudio::protocol::SinkInputInfo {
            index: 9,
            sink_index: 0,
            name: c"Playback".into(),
            has_volume: true,
            volume_writable: true,
            cvolume: {
                let mut cv = pulseaudio::protocol::ChannelVolume::empty();
                cv.push(pulseaudio::protocol::Volume::from_u32_clamped(pa::to_raw(
                    65,
                )));
                cv
            },
            props: {
                let mut p = pulseaudio::protocol::Props::new();
                p.set(pulseaudio::protocol::Prop::ApplicationName, c"Firefox");
                p.set(pulseaudio::protocol::Prop::MediaName, c"A song");
                p
            },
            ..Default::default()
        }];
        let (mut h, w) = Host::new(v).headless();
        {
            let app = h.app();
            let mut c = app.item.client.borrow_mut();
            c.prepare();
            s.serve();
            c.dispatch(0x1);
            // A new sink appears: the event brings it in.
            s.events(&[(
                pulseaudio::protocol::SubscriptionEventFacility::Sink,
                pulseaudio::protocol::SubscriptionEventType::New,
                3,
            )]);
            c.dispatch(0x1);
            pump(&mut c, &mut s);
            c.set_streams(true);
            pump(&mut c, &mut s);
            assert_eq!(c.model.sinks.len(), 2);
            assert_eq!(c.model.sink_inputs.len(), 1);
        }
        deliver(&mut h, VolMsg::Changed);
        shot(&mut h, w, "volume-devices.png");
        deliver(&mut h, VolMsg::Tab(Tab::Applications));
        shot(&mut h, w, "volume-applications.png");
        assert_eq!(h.app().item.tab, Tab::Applications);
    }

    #[test]
    fn streams_are_followed_only_while_the_popup_shows() {
        let (v, mut s) = item();
        let (mut h, _) = Host::new(v).headless();
        {
            let app = h.app();
            pump(&mut app.item.client.borrow_mut(), &mut s);
        }
        let subscribed = |s: &Server| {
            s.count(0, |c| {
                matches!(c, pulseaudio::protocol::Command::Subscribe(_))
            })
        };
        let before = subscribed(&s);
        act(&mut h, |i, cx| i.activate(cx));
        act(&mut h, |i, _| i.popup_closed());
        {
            let app = h.app();
            pump(&mut app.item.client.borrow_mut(), &mut s);
            assert!(app.item.client.borrow().model.sink_inputs.is_empty());
        }
        assert_eq!(h.app().popup_asks, ["toggle"]);
        assert_eq!(
            subscribed(&s),
            before + 2,
            "one subscribe on open, one on close"
        );
    }

    #[test]
    fn options_come_from_the_trays_volume_table() {
        let w = caelum_config::WidgetConfig::new("system_tray").with(
            "volume",
            toml::Table::from_iter([("raise_maximum".to_owned(), true.into())]),
        );
        let cx = ItemContext {
            kind: "volume",
            widget: &w,
            config: &caelum_config::Config::default(),
        };
        let item = new(&cx);
        assert_eq!(item.title(), "Audio Volume");
        let o: Options = w.options["volume"].clone().try_into().unwrap();
        assert_eq!((o.step, o.max_percent()), (5, 150));
    }
}
