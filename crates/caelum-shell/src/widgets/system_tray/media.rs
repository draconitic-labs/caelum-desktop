//! `media`: the tray's Media Player item (Plasma's `org.kde.plasma.mediacontroller`):
//! MPRIS players, the current track with album art, play/pause, next,
//! previous and seek, and the media keys.
//!
//! The service side is [`mpris`] (one bus task, signals only). Which
//! player the item follows is Plasma's multiplexer: the one picked in the
//! popup while it exists, else the one that most recently started playing,
//! else the one that played last. The position is extrapolated from the
//! last value the player gave and its rate; while the popup shows and the
//! track plays, the item redraws on whole wall-clock seconds (the shell's
//! sensor ticks, so the two share wakeups) and on nothing else.

pub mod art;
pub mod mpris;

use super::volume::services::{self, Emit};
use super::{Category, Icon, ItemContext, ItemCx, ItemView, Status, Tooltip, TrayItem};
use crate::bus::Task;
use crate::widget::Msg;
use caelum_config::Action;
use mpris::{Ev, Found, Meta, Playback, Props};
use std::any::Any;
use std::time::Instant;
use wisp::prelude::*;

/// Album art is decoded at this many pixels (twice the 96 px it is drawn at).
const ART_PX: u32 = 192;
/// Wheel notch: player volume step.
const VOLUME_STEP: f64 = 0.05;

pub fn new(_cx: &ItemContext) -> Box<dyn TrayItem> {
    Box::new(Media::default())
}

/// One player, as the item knows it.
#[derive(Clone, Debug, Default)]
pub struct Player {
    pub name: String,
    pub owner: String,
    pub identity: String,
    pub desktop: String,
    pub can_raise: bool,
    pub status: Playback,
    pub meta: Meta,
    pub rate: f64,
    pub volume: Option<f64>,
    pub can_next: bool,
    pub can_prev: bool,
    pub can_play: bool,
    pub can_pause: bool,
    pub can_seek: bool,
    pub can_control: bool,
    /// Last known position and when it was true.
    pub position_us: i64,
    pub position_at: Option<Instant>,
    /// When it last started playing (a counter; 0 = never).
    pub played: u64,
    /// Bumped by every position the player reports, so a `Position` read
    /// overtaken by a `Seeked` is dropped.
    pub epoch: u64,
}

impl Player {
    /// The position now: extrapolated while playing, clamped to the track.
    pub fn position(&self, now: Instant) -> i64 {
        let mut p = self.position_us;
        if self.status == Playback::Playing
            && let Some(at) = self.position_at
        {
            p += (now.saturating_duration_since(at).as_micros() as f64 * self.rate) as i64;
        }
        if self.meta.length_us > 0 {
            p = p.min(self.meta.length_us);
        }
        p.max(0)
    }

    fn set_position(&mut self, us: i64, now: Instant) {
        self.position_us = us;
        self.position_at = Some(now);
        self.epoch += 1;
    }

    /// Applies a partial update; true if the track changed.
    fn apply(&mut self, p: &Props, now: Instant, seq: &mut u64) -> bool {
        // Freeze the extrapolated position before the rate or status moves.
        if p.status.is_some() || p.rate.is_some() {
            let here = self.position(now);
            self.set_position(here, now);
        }
        if let Some(s) = p.status {
            if s == Playback::Playing && self.status != Playback::Playing {
                *seq += 1;
                self.played = *seq;
            }
            self.status = s;
        }
        let mut new_track = false;
        if let Some(m) = &p.meta {
            new_track = m.track != self.meta.track || m.title != self.meta.title;
            if new_track {
                self.set_position(0, now);
            }
            self.meta = m.clone();
        }
        if let Some(r) = p.rate {
            self.rate = r;
        }
        if p.volume.is_some() {
            self.volume = p.volume;
        }
        if let Some(us) = p.position_us {
            self.set_position(us, now);
        }
        let set = |f: &mut bool, v: Option<bool>| {
            if let Some(v) = v {
                *f = v;
            }
        };
        set(&mut self.can_next, p.can_next);
        set(&mut self.can_prev, p.can_prev);
        set(&mut self.can_play, p.can_play);
        set(&mut self.can_pause, p.can_pause);
        set(&mut self.can_seek, p.can_seek);
        set(&mut self.can_control, p.can_control);
        new_track
    }

    fn from_found(f: &Found, now: Instant, seq: &mut u64) -> Player {
        let mut p = Player {
            name: f.name.clone(),
            owner: f.owner.clone(),
            identity: f.identity.clone(),
            desktop: f.desktop.clone(),
            can_raise: f.can_raise,
            rate: 1.0,
            ..Player::default()
        };
        p.apply(&f.props, now, seq);
        p
    }

    /// What to call the player: `Identity`, else its bus name's last part.
    pub fn label(&self) -> String {
        if !self.identity.is_empty() {
            return self.identity.clone();
        }
        let short = self.name.strip_prefix(mpris::PREFIX).unwrap_or(&self.name);
        short.split('.').next().unwrap_or(short).to_owned()
    }
}

/// One-in-flight, latest-value mailbox (`mailbox_correct` in
/// `TrayServices.lean`): while one command is unanswered, newer values
/// replace each other; the last one is always sent.
#[derive(Debug, Default)]
struct Mailbox<T> {
    inflight: bool,
    pending: Option<T>,
}

impl<T> Mailbox<T> {
    /// The value to send now, if nothing is in flight.
    fn offer(&mut self, v: T) -> Option<T> {
        if self.inflight {
            self.pending = Some(v);
            None
        } else {
            self.inflight = true;
            Some(v)
        }
    }

    /// The answer came: the value to send next, if any.
    fn done(&mut self) -> Option<T> {
        let next = self.pending.take();
        self.inflight = next.is_some();
        next
    }
}

/// The item's messages.
pub enum MediaMsg {
    Bus(Ev),
    /// `Position` as read for the popup, with the player's epoch then.
    Position {
        owner: String,
        epoch: u64,
        us: Option<i64>,
    },
    Art {
        url: String,
        img: Option<Image>,
    },
    /// A wall-clock second while the popup shows a playing track.
    Tick,
    Choose(String),
    /// A `Player` method on the current player.
    Control(&'static str),
    Raise,
    /// The seek slider, in seconds.
    SeekTo(f32),
    SeekDone,
}

#[derive(Default)]
pub struct Media {
    players: Vec<Player>,
    /// The player picked in the popup (its bus name).
    chosen: Option<String>,
    seq: u64,
    task: Option<Task<()>>,
    open: bool,
    tick_armed: bool,
    /// The last art decoded: its URL and the image (`None`: unreadable).
    art: Option<(String, Option<Image>)>,
    seek: Mailbox<i64>,
}

impl Media {
    /// The player the item follows.
    pub fn current(&self) -> Option<&Player> {
        if let Some(c) = &self.chosen
            && let Some(p) = self.players.iter().find(|p| &p.name == c)
        {
            return Some(p);
        }
        let playing = self
            .players
            .iter()
            .filter(|p| p.status == Playback::Playing)
            .max_by_key(|p| p.played);
        playing.or_else(|| self.players.iter().max_by_key(|p| p.played))
    }

    fn current_mut(&mut self) -> Option<&mut Player> {
        let name = self.current()?.name.clone();
        self.players.iter_mut().find(|p| p.name == name)
    }

    fn on_bus(&mut self, ev: &Ev, cx: &mut ItemCx) {
        let now = Instant::now();
        let before = self
            .current()
            .map(|p| (p.name.clone(), p.meta.track.clone()));
        match ev {
            Ev::Found(f) => {
                let p = Player::from_found(f, now, &mut self.seq);
                match self.players.iter_mut().find(|q| q.name == f.name) {
                    Some(q) => *q = p,
                    None => self.players.push(p),
                }
            }
            Ev::Gone { name } => self.players.retain(|p| &p.name != name),
            Ev::Changed { owner, props } => {
                for p in self.players.iter_mut().filter(|p| &p.owner == owner) {
                    p.apply(props, now, &mut self.seq);
                }
            }
            Ev::Seeked { owner, position_us } => {
                for p in self.players.iter_mut().filter(|p| &p.owner == owner) {
                    p.set_position(*position_us, now);
                }
            }
        }
        if self.open {
            let after = self
                .current()
                .map(|p| (p.name.clone(), p.meta.track.clone()));
            if after != before {
                self.refresh_open(cx);
            }
            self.arm_tick(cx);
        }
    }

    /// What the open popup needs for the current player: its position
    /// (never signalled while it advances) and its art.
    fn refresh_open(&mut self, cx: &mut ItemCx) {
        let Some(p) = self.current() else {
            return;
        };
        let (owner, epoch) = (p.owner.clone(), p.epoch);
        let proxy = cx.proxy();
        mpris::position(&p.owner, move |us| {
            proxy.send(MediaMsg::Position { owner, epoch, us })
        });
        let url = p.meta.art.clone();
        if !url.is_empty() && self.art.as_ref().is_none_or(|(u, _)| *u != url) {
            cx.spawn(move || MediaMsg::Art {
                img: art::load(&url, ART_PX),
                url,
            });
        }
    }

    /// One timer at the next whole second while the popup shows a playing
    /// track.
    fn arm_tick(&mut self, cx: &mut ItemCx) {
        let playing = self
            .current()
            .is_some_and(|p| p.status == Playback::Playing);
        if self.open && playing && !self.tick_armed {
            self.tick_armed = true;
            cx.after(services::to_next_second(), MediaMsg::Tick);
        }
    }

    fn control(&self, method: &'static str) -> bool {
        match self.current() {
            Some(p) if p.can_control => {
                mpris::call(&p.owner, method);
                true
            }
            Some(_) => true,
            None => false,
        }
    }

    fn seek_to(&mut self, us: i64, cx: &mut ItemCx) {
        let now = Instant::now();
        let Some(p) = self.current_mut() else {
            return;
        };
        let from = p.position(now);
        p.set_position(us, now);
        let (owner, track) = (p.owner.clone(), p.meta.track.clone());
        if let Some(us) = self.seek.offer(us) {
            let proxy = cx.proxy();
            mpris::set_position(&owner, &track, us, from, move || {
                proxy.send(MediaMsg::SeekDone)
            });
        }
    }
}

impl TrayItem for Media {
    fn title(&self) -> String {
        "Media Player".into()
    }

    fn icon(&self) -> Icon {
        Icon::name(match self.current().map(|p| p.status) {
            Some(Playback::Playing) => "media-playback-playing",
            Some(Playback::Paused) => "media-playback-paused",
            _ => "media-playback-stopped",
        })
    }

    fn category(&self) -> Category {
        Category::SystemServices
    }

    /// In the panel while something plays or is paused, as Plasma's.
    fn status(&self) -> Status {
        match self.current().map(|p| p.status) {
            Some(Playback::Playing | Playback::Paused) => Status::Active,
            _ => Status::Passive,
        }
    }

    fn tooltip(&self) -> Option<Tooltip> {
        let Some(p) = self.current() else {
            return Some(Tooltip {
                title: "No media playing".into(),
                text: String::new(),
            });
        };
        let name = p.meta.name();
        let title = if name.is_empty() { p.label() } else { name };
        let mut text = p.meta.artists.join(", ");
        if !p.meta.album.is_empty() {
            if !text.is_empty() {
                text.push_str(" — ");
            }
            text.push_str(&p.meta.album);
        }
        if text.is_empty() {
            text = p.label();
        }
        Some(Tooltip { title, text })
    }

    fn init(&mut self, cx: &mut ItemCx) {
        if self.task.is_none() {
            let proxy = cx.proxy();
            self.task = Some(mpris::watch(move |ev| proxy.send(MediaMsg::Bus(ev))));
        }
    }

    fn update(&mut self, msg: &(dyn Any + Send + Sync), cx: &mut ItemCx) {
        let Some(msg) = msg.downcast_ref::<MediaMsg>() else {
            return;
        };
        match msg {
            MediaMsg::Bus(ev) => self.on_bus(ev, cx),
            MediaMsg::Position { owner, epoch, us } => {
                let now = Instant::now();
                if let Some(us) = us {
                    for p in self
                        .players
                        .iter_mut()
                        .filter(|p| &p.owner == owner && p.epoch == *epoch)
                    {
                        p.set_position(*us, now);
                    }
                }
            }
            MediaMsg::Art { url, img } => self.art = Some((url.clone(), img.clone())),
            MediaMsg::Tick => {
                self.tick_armed = false;
                self.arm_tick(cx);
            }
            MediaMsg::Choose(name) => {
                self.chosen = Some(name.clone());
                self.refresh_open(cx);
                self.arm_tick(cx);
            }
            MediaMsg::Control(m) => {
                self.control(m);
            }
            MediaMsg::Raise => {
                if let Some(p) = self.current().filter(|p| p.can_raise) {
                    mpris::raise(&p.owner);
                    cx.close_popup();
                }
            }
            MediaMsg::SeekTo(s) => self.seek_to((*s as f64 * 1e6) as i64, cx),
            MediaMsg::SeekDone => {
                if let Some(us) = self.seek.done()
                    && let Some(p) = self.current()
                {
                    let proxy = cx.proxy();
                    let from = p.position(Instant::now());
                    mpris::set_position(&p.owner, &p.meta.track, us, from, move || {
                        proxy.send(MediaMsg::SeekDone)
                    });
                }
            }
        }
    }

    fn action(&mut self, action: &Action, _cx: &mut ItemCx) -> bool {
        match action {
            Action::MediaPlayPause => self.control("PlayPause"),
            Action::MediaPause => self.control("Pause"),
            Action::MediaStop => self.control("Stop"),
            Action::MediaNext => self.control("Next"),
            Action::MediaPrevious => self.control("Previous"),
            Action::MediaSeek { seconds } => match self.current() {
                Some(p) if p.can_seek => {
                    mpris::seek(&p.owner, i64::from(*seconds) * 1_000_000);
                    true
                }
                Some(_) => true,
                None => false,
            },
            _ => false,
        }
    }

    fn activate(&mut self, cx: &mut ItemCx) {
        if !self.open {
            self.open = true;
            self.refresh_open(cx);
            self.arm_tick(cx);
        }
        cx.toggle_popup();
    }

    fn secondary_activate(&mut self, _cx: &mut ItemCx) {
        self.control("PlayPause");
    }

    fn scroll(&mut self, steps: f32, horizontal: bool, _cx: &mut ItemCx) {
        if horizontal {
            return;
        }
        if let Some(p) = self.current_mut()
            && p.can_control
            && let Some(v) = p.volume
        {
            let v = (v + f64::from(steps) * VOLUME_STEP).clamp(0.0, 1.0);
            p.volume = Some(v);
            mpris::set_volume(&p.owner, v);
        }
    }

    fn popup(&self, v: &ItemView) -> Option<Element<Msg>> {
        Some(view(self, v, Instant::now()))
    }

    fn popup_size(&self) -> Option<(f32, f32)> {
        Some((400.0, 260.0))
    }

    fn popup_closed(&mut self) {
        self.open = false;
    }
}

/// `m:ss`, or `h:mm:ss` past an hour.
pub fn clock(us: i64) -> String {
    let s = us.max(0) / 1_000_000;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

fn view(m: &Media, v: &ItemView, now: Instant) -> Element<Msg> {
    let e = Emit::of(v);
    let dim = crate::theme::color(v.palette.text_inactive);
    let fg = crate::theme::color(v.palette.text);
    let Some(p) = m.current() else {
        let empty = container(
            col![
                text("No media playing").bold(),
                text("Players that support MPRIS appear here.").color(dim)
            ]
            .gap(6.0),
        )
        .center();
        return Element::new(empty).fill();
    };
    let mut body = column(Vec::new()).gap(10.0);

    if m.players.len() > 1 {
        let mut tabs = row(Vec::new()).gap(4.0).wrap();
        for q in &m.players {
            let b = button(text(q.label()).size(12.0)).padding((8.0, 3.0));
            tabs = tabs.push(if q.name == p.name {
                b.secondary()
            } else {
                b.ghost().on_press(e.msg(MediaMsg::Choose(q.name.clone())))
            });
        }
        body = body.push(tabs);
    }

    let art: Element<Msg> = match m.art.as_ref() {
        Some((url, Some(img))) if *url == p.meta.art => image(img).radius(6.0).into(),
        _ => {
            // The player's desktop entry icon (or the theme's icon named
            // like it), else a tile with its initial.
            let id = if p.desktop.is_empty() {
                p.label()
            } else {
                p.desktop.clone()
            };
            let icon = crate::glyphs::app_icon(&id, 64.0, crate::theme::color(v.palette.accent));
            container(icon).center().into()
        }
    };
    let art = art.size_px(96.0, 96.0);
    let name = p.meta.name();
    let mut info = column(Vec::new()).gap(4.0).push(
        text(if name.is_empty() { p.label() } else { name })
            .size(15.0)
            .bold(),
    );
    if !p.meta.artists.is_empty() {
        info = info.push(text(p.meta.artists.join(", ")).color(dim));
    }
    if !p.meta.album.is_empty() {
        info = info.push(text(p.meta.album.clone()).size(12.0).color(dim));
    }
    let who = button(text(p.label()).size(11.0).color(dim))
        .ghost()
        .padding((0.0, 2.0));
    info = info.push(if p.can_raise {
        who.on_press(e.msg(MediaMsg::Raise))
    } else {
        who
    });
    body = body.push(row![art, Element::new(info).fill_width()].gap(12.0));

    let length = p.meta.length_us;
    if length > 0 {
        let pos = p.position(now);
        let s = slider::<Msg>(0.0, (length / 1_000_000) as f32, (pos / 1_000_000) as f32).step(1.0);
        let s = if p.can_seek && p.can_control {
            s.on_change(move |sec| e.msg(MediaMsg::SeekTo(sec)))
        } else {
            s
        };
        body = body.push(
            row![
                Element::new(text(clock(pos)).size(12.0)).width(52.0),
                Element::new(s).fill_width(),
                Element::new(text(format!("-{}", clock(length - pos))).size(12.0)).width(52.0)
            ]
            .gap(6.0),
        );
    }

    let ctl = |name: &'static str, method: &'static str, on: bool, size: f32| {
        let b = button(crate::glyphs::icon(name, size, if on { fg } else { dim }))
            .ghost()
            .padding(6.0);
        if on && p.can_control {
            b.on_press(e.msg(MediaMsg::Control(method)))
        } else {
            b
        }
    };
    let playing = p.status == Playback::Playing;
    let (toggle, method, on) = if playing {
        ("media-playback-pause", "Pause", p.can_pause)
    } else {
        ("media-playback-start", "Play", p.can_play)
    };
    let controls = container(
        row![
            ctl("media-skip-backward", "Previous", p.can_prev, 20.0),
            ctl(toggle, method, on, 28.0),
            ctl("media-skip-forward", "Next", p.can_next, 20.0)
        ]
        .gap(16.0),
    )
    .center();
    body = body.push(Element::new(controls).fill_width());
    body.fill()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(name: &str, owner: &str, status: Playback) -> Ev {
        Ev::Found(Box::new(Found {
            name: format!("{}{name}", mpris::PREFIX),
            owner: owner.into(),
            identity: name.into(),
            props: Props {
                status: Some(status),
                meta: Some(Meta {
                    track: format!("/t/{name}"),
                    title: format!("{name} song"),
                    length_us: 200_000_000,
                    ..Meta::default()
                }),
                rate: Some(1.0),
                can_control: Some(true),
                can_seek: Some(true),
                ..Props::default()
            },
            ..Found::default()
        }))
    }

    #[test]
    fn the_multiplexer_follows_the_latest_player_to_start() {
        let mut m = Media::default();
        let mut seq = 0;
        let now = Instant::now();
        for ev in [
            found("a", ":1.1", Playback::Playing),
            found("b", ":1.2", Playback::Paused),
        ] {
            let Ev::Found(f) = ev else { unreachable!() };
            m.players.push(Player::from_found(&f, now, &mut seq));
        }
        m.seq = seq;
        assert_eq!(m.current().unwrap().identity, "a");
        let start_b = Props {
            status: Some(Playback::Playing),
            ..Props::default()
        };
        m.players[1].apply(&start_b, now, &mut m.seq);
        assert_eq!(m.current().unwrap().identity, "b", "b started last");
        let pause_b = Props {
            status: Some(Playback::Paused),
            ..Props::default()
        };
        m.players[1].apply(&pause_b, now, &mut m.seq);
        assert_eq!(m.current().unwrap().identity, "a", "a still plays");
        let stop_a = Props {
            status: Some(Playback::Stopped),
            ..Props::default()
        };
        m.players[0].apply(&stop_a, now, &mut m.seq);
        assert_eq!(m.current().unwrap().identity, "b", "b played last");
        m.chosen = Some(m.players[0].name.clone());
        assert_eq!(m.current().unwrap().identity, "a", "a picked in the popup");
    }

    #[test]
    fn position_extrapolates_and_freezes() {
        let t0 = Instant::now();
        let mut seq = 0;
        let Ev::Found(f) = found("a", ":1.1", Playback::Playing) else {
            unreachable!()
        };
        let mut p = Player::from_found(&f, t0, &mut seq);
        p.set_position(10_000_000, t0);
        let t1 = t0 + std::time::Duration::from_millis(2500);
        assert_eq!(p.position(t1), 12_500_000);
        let pause = Props {
            status: Some(Playback::Paused),
            ..Props::default()
        };
        p.apply(&pause, t1, &mut seq);
        assert_eq!(
            p.position(t1 + std::time::Duration::from_secs(9)),
            12_500_000
        );
        let fast = Props {
            status: Some(Playback::Playing),
            rate: Some(2.0),
            ..Props::default()
        };
        p.apply(&fast, t1, &mut seq);
        assert_eq!(
            p.position(t1 + std::time::Duration::from_secs(1)),
            14_500_000
        );
        assert_eq!(
            p.position(t1 + std::time::Duration::from_secs(1000)),
            200_000_000,
            "clamped to the track"
        );
        assert_eq!(clock(3_725_000_000), "1:02:05");
        assert_eq!(clock(65_000_000), "1:05");
    }

    /// A fake player on the test bus.
    mod fake {
        use std::collections::HashMap;
        use std::sync::{Arc, Mutex};
        use zbus::object_server::SignalEmitter;
        use zbus::zvariant::{ObjectPath, OwnedValue, Value};

        pub struct Root;

        #[zbus::interface(name = "org.mpris.MediaPlayer2")]
        impl Root {
            #[zbus(property)]
            fn identity(&self) -> String {
                "Caelum Test Player".into()
            }
            #[zbus(property)]
            fn desktop_entry(&self) -> String {
                "caelum-test".into()
            }
            #[zbus(property)]
            fn can_raise(&self) -> bool {
                true
            }
            fn raise(&self) {}
        }

        pub struct Player {
            pub status: String,
            pub calls: Arc<Mutex<Vec<String>>>,
        }

        #[zbus::interface(name = "org.mpris.MediaPlayer2.Player")]
        impl Player {
            fn play_pause(&self) {
                self.calls.lock().unwrap().push("PlayPause".into());
            }
            fn next(&self) {
                self.calls.lock().unwrap().push("Next".into());
            }
            fn set_position(&self, track: ObjectPath<'_>, position: i64) {
                self.calls
                    .lock()
                    .unwrap()
                    .push(format!("SetPosition {track} {position}"));
            }
            #[zbus(property)]
            fn playback_status(&self) -> String {
                self.status.clone()
            }
            #[zbus(property)]
            fn metadata(&self) -> HashMap<String, OwnedValue> {
                let v = |v: Value| OwnedValue::try_from(v).unwrap();
                HashMap::from([
                    (
                        "mpris:trackid".to_owned(),
                        v(Value::from(
                            ObjectPath::try_from("/org/caelum/Track/1").unwrap(),
                        )),
                    ),
                    ("mpris:length".to_owned(), v(Value::I64(185_000_000))),
                    ("xesam:title".to_owned(), v(Value::from("Night Drive"))),
                    (
                        "xesam:artist".to_owned(),
                        v(Value::from(vec!["Caelum Ensemble"])),
                    ),
                    ("xesam:album".to_owned(), v(Value::from("Test Signals"))),
                ])
            }
            #[zbus(property)]
            fn rate(&self) -> f64 {
                1.0
            }
            #[zbus(property)]
            fn position(&self) -> i64 {
                61_000_000
            }
            #[zbus(property)]
            fn can_control(&self) -> bool {
                true
            }
            #[zbus(property)]
            fn can_go_next(&self) -> bool {
                true
            }
            #[zbus(property)]
            fn can_go_previous(&self) -> bool {
                false
            }
            #[zbus(property)]
            fn can_play(&self) -> bool {
                true
            }
            #[zbus(property)]
            fn can_pause(&self) -> bool {
                true
            }
            #[zbus(property)]
            fn can_seek(&self) -> bool {
                true
            }
            #[zbus(signal)]
            pub async fn seeked(emitter: &SignalEmitter<'_>, position: i64) -> zbus::Result<()>;
        }
    }

    #[test]
    fn follows_a_player_on_a_private_bus() {
        use super::super::volume::services::host::{Host, act, shot};
        use super::super::volume::services::private_bus::{connect, wait_for};
        use std::sync::{Arc, Mutex};

        let calls = Arc::new(Mutex::new(Vec::new()));
        let conn = connect();
        let name = "org.mpris.MediaPlayer2.caelumtest";
        crate::test_support::bounded(async {
            let s = conn.object_server();
            s.at(mpris::PATH, fake::Root).await.unwrap();
            s.at(
                mpris::PATH,
                fake::Player {
                    status: "Playing".into(),
                    calls: calls.clone(),
                },
            )
            .await
            .unwrap();
        });
        let (mut h, w) = Host::new(Media::default()).headless();
        act(&mut h, |i, cx| i.init(cx));
        // The player appears after the item started: NameOwnerChanged.
        crate::test_support::bounded(conn.request_name(name)).unwrap();
        wait_for(&mut h, |a| {
            a.item
                .current()
                .is_some_and(|p| p.status == Playback::Playing && p.meta.title == "Night Drive")
        });
        let p = h.app().item.current().unwrap().clone();
        assert_eq!(p.identity, "Caelum Test Player");
        assert_eq!(p.meta.artists, ["Caelum Ensemble"]);
        assert!(p.can_next && !p.can_prev && p.can_seek);
        assert_eq!(h.app().item.status(), Status::Active);

        // A media key calls the player.
        act(&mut h, |i, cx| {
            assert!(i.action(&Action::MediaPlayPause, cx));
        });
        let end = Instant::now() + std::time::Duration::from_secs(5);
        while !calls.lock().unwrap().contains(&"PlayPause".to_owned()) {
            assert!(Instant::now() < end, "PlayPause never arrived");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        // Opening the popup reads the position once; Seeked moves it.
        let epoch = h.app().item.current().unwrap().epoch;
        act(&mut h, |i, cx| i.activate(cx));
        wait_for(&mut h, |a| {
            a.item
                .current()
                .is_some_and(|p| p.epoch > epoch && p.position_us >= 61_000_000)
        });
        crate::test_support::bounded(async {
            let iface = conn
                .object_server()
                .interface::<_, fake::Player>(mpris::PATH)
                .await
                .unwrap();
            fake::Player::seeked(iface.signal_emitter(), 120_000_000)
                .await
                .unwrap();
            iface.get_mut().await.status = "Paused".into();
            iface
                .get()
                .await
                .playback_status_changed(iface.signal_emitter())
                .await
                .unwrap();
        });
        wait_for(&mut h, |a| {
            a.item.current().is_some_and(|p| {
                p.status == Playback::Paused && (120_000_000..121_000_000).contains(&p.position_us)
            })
        });
        shot(&mut h, w, "media-popup.png");

        // The slider seeks through SetPosition with the track id.
        act(&mut h, |i, cx| i.update(&MediaMsg::SeekTo(30.0), cx));
        let end = Instant::now() + std::time::Duration::from_secs(5);
        while !calls
            .lock()
            .unwrap()
            .contains(&"SetPosition /org/caelum/Track/1 30000000".to_owned())
        {
            assert!(Instant::now() < end, "SetPosition never arrived");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        // The player goes away.
        crate::test_support::bounded(conn.release_name(name)).unwrap();
        wait_for(&mut h, |a| a.item.current().is_none());
        assert_eq!(h.app().item.status(), Status::Passive);
    }

    #[test]
    fn the_seek_mailbox_keeps_one_call_in_flight() {
        let mut b = Mailbox::default();
        assert_eq!(b.offer(1), Some(1));
        assert_eq!(b.offer(2), None);
        assert_eq!(b.offer(3), None);
        assert_eq!(b.done(), Some(3), "the latest value, once");
        assert_eq!(b.done(), None);
        assert_eq!(b.offer(4), Some(4));
    }
}
