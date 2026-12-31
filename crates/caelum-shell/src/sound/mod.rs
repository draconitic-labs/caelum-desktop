//! Event sounds: the sounds Plasma plays by default, at the same moments,
//! from the same sound theme:
//!
//! - [`volume_feedback`]: plasma-pa's `audio-volume-change` after a volume
//!   change, role `alert` (Do Not Disturb leaves it on);
//! - [`play_note`]: a notification's `sound-name` / `sound-file` hint when
//!   its popup is added (libnotificationmanager's `playSoundHint`);
//! - [`event`]: a KNotification event's `Sound` when its `notifyrc`
//!   `Action` has `Sound` (polkit's `authenticate`, the device notifier's
//!   `safelyRemovable`);
//! - [`bell`]: KWin's system bell (`kaccessrc [Bell]`);
//! - [`logout`]: ksmserver's logout sound (`exitkde`), which the end of the
//!   session waits for;
//! - [`set_quiet`]: Do Not Disturb mutes the `event` role as Plasma's
//!   notification applet does, through stream-restore.
//!
//! Everything plays over the volume item's PulseAudio connection
//! (`volume/pa.rs`), from the server's sample cache: no thread, no stream
//! while idle, one `PLAY_SAMPLE` per sound once uploaded. All of it runs on
//! the UI thread.

pub mod bus;
pub mod decode;
pub mod kde;
pub mod theme;

use crate::widgets::system_tray::volume::pa::{self, Client, Restore, Sample};
use pulseaudio::protocol::{Prop, Props};
use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::CString;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::time::{Duration, SystemTime};

/// The role of everything but volume feedback (libcanberra's default;
/// pipewire-pulse maps it to `Notification`).
const EVENT: &str = "event";
/// plasma-pa's volume feedback role, which Do Not Disturb doesn't mute.
const ALERT: &str = "alert";
/// The stream-restore entry Plasma mutes for Do Not Disturb.
const EVENT_ROLE_ENTRY: &std::ffi::CStr = c"sink-input-by-media-role:event";

/// What to play: a theme sound, else a file (libcanberra's `event.id` and
/// `media.filename`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct What {
    pub name: Option<String>,
    pub file: Option<PathBuf>,
}

/// A notification's sound, from its hints (`sound-name`, `sound-file`,
/// `suppress-sound`); `what: None` plays nothing. `event` is the
/// KNotification event the popup came from (`x-kde-appname`,
/// `x-kde-eventId`), if any.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NoteSound {
    pub what: Option<What>,
    pub event: Option<(String, String)>,
}

impl NoteSound {
    pub fn from_hints(
        file: Option<String>,
        name: Option<String>,
        suppress: bool,
        app: Option<String>,
        event: Option<String>,
    ) -> NoteSound {
        let name = name.filter(|n| !n.is_empty());
        let file = file.filter(|f| !f.is_empty()).map(PathBuf::from);
        let what = (!suppress && (name.is_some() || file.is_some())).then_some(What { name, file });
        let event = app
            .zip(event)
            .filter(|(a, e)| !a.is_empty() && !e.is_empty());
        NoteSound { what, event }
    }
}

struct Sound {
    /// The volume item's client, or a client of our own when no volume
    /// item exists.
    client: Weak<RefCell<Client>>,
    own: Option<Rc<RefCell<Client>>>,
    places: kde::Places,
    dirs: theme::Dirs,
    /// `kdeglobals [Sounds]`, read again when the file's mtime changes;
    /// the theme lookups are kept until then.
    stamp: Option<Option<SystemTime>>,
    settings: kde::SoundSettings,
    found: HashMap<(String, String), theme::Found>,
    /// Do Not Disturb: wanted (unknown until the notifications say); the
    /// last value acted on; whether the event role's mute is ours (kept in
    /// a file, so a restart in quiet still unmutes later); a request in
    /// flight.
    quiet: Option<bool>,
    applied: Option<bool>,
    ours: bool,
    busy: bool,
    flag: Option<PathBuf>,
}

thread_local! {
    static SOUND: RefCell<Sound> = RefCell::new(Sound::new());
}

impl Sound {
    fn new() -> Sound {
        // Tests never touch the user's state.
        let flag = state_dir()
            .filter(|_| !cfg!(test))
            .map(|d| d.join("caelum/event-sounds-muted"));
        Sound {
            client: Weak::new(),
            own: None,
            places: kde::Places::from_env(),
            dirs: theme::Dirs::from_env(),
            stamp: None,
            settings: kde::SoundSettings {
                theme: "ocean".into(),
                enable: true,
            },
            found: HashMap::new(),
            quiet: None,
            applied: None,
            ours: flag.as_deref().is_some_and(Path::exists),
            busy: false,
            flag,
        }
    }

    fn client(&mut self) -> Option<Rc<RefCell<Client>>> {
        if let Some(c) = self.client.upgrade() {
            return Some(c);
        }
        // Tests never reach the user's sound server.
        if cfg!(test) {
            return None;
        }
        let c = self.own.get_or_insert_with(|| {
            let c = Rc::new(RefCell::new(Client::new(None)));
            c.borrow_mut().on_ready(reconcile);
            wisp::ext::add_loop_source(pa::Source(c.clone()));
            c
        });
        Some(c.clone())
    }

    fn settings(&mut self) -> &kde::SoundSettings {
        let stamp = kde::globals_stamp(&self.places);
        if self.stamp != Some(stamp) {
            self.stamp = Some(stamp);
            self.settings = kde::SoundSettings::read(&self.places.globals());
            self.found.clear();
        }
        &self.settings
    }

    /// The file `w` plays in `theme`, as libcanberra resolves it.
    fn resolve(&mut self, theme: &str, w: &What) -> Option<PathBuf> {
        if let Some(name) = &w.name {
            let key = (theme.to_owned(), name.clone());
            let dirs = &self.dirs;
            let found = self
                .found
                .entry(key)
                .or_insert_with(|| theme::lookup(dirs, theme, name));
            match found {
                theme::Found::File(p) => return Some(p.clone()),
                theme::Found::Disabled => return None,
                theme::Found::NotFound => {}
            }
        }
        w.file.clone().filter(|f| f.is_absolute())
    }
}

fn state_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_STATE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
}

/// The sample key of `path` played with `role`: one sample per (role,
/// file), so a theme change uploads the new file and the old one ages out.
fn key(role: &str, path: &Path) -> Option<CString> {
    CString::new(format!("caelum:{role}:{}", path.display())).ok()
}

/// libcanberra's `media.name`: the event id, else the file.
fn props(role: &str, w: &What, path: &Path) -> Props {
    let mut p = Props::new();
    let media = w.name.clone().unwrap_or_else(|| path.display().to_string());
    if let Ok(r) = CString::new(role) {
        p.set(Prop::MediaRole, r);
    }
    if let Ok(m) = CString::new(media) {
        p.set(Prop::MediaName, m);
    }
    p
}

/// The file `w` plays and the client to play it on.
fn target(w: &What) -> Option<(Rc<RefCell<Client>>, PathBuf)> {
    SOUND.with_borrow_mut(|s| {
        let theme = s.settings().theme.clone();
        let path = s.resolve(&theme, w)?;
        Some((s.client()?, path))
    })
}

/// Plays `path` for `w` with `role` on `sink` (`None`: the default sink);
/// `load` decodes it unless the server has it already.
fn send(
    client: &RefCell<Client>,
    w: &What,
    path: &Path,
    role: &str,
    sink: Option<u32>,
    load: impl FnOnce() -> Option<decode::Pcm>,
) {
    let Some(key) = key(role, path) else { return };
    let props = props(role, w, path);
    let sample = Sample {
        key: &key,
        props: &props,
    };
    client.borrow_mut().play_sample(sample, sink, load);
}

/// Plays `w` with `role` on `sink` (`None`: the default sink).
fn play(w: &What, role: &str, sink: Option<u32>) {
    if let Some((client, path)) = target(w) {
        send(&client, w, &path, role, sink, || decode::load(&path));
    }
}

/// The volume item's client carries the sounds (called from its `init`).
pub fn attach(client: &Rc<RefCell<Client>>) {
    client.borrow_mut().on_ready(reconcile);
    SOUND.with_borrow_mut(|s| {
        if s.client.upgrade().is_none() {
            s.client = Rc::downgrade(client);
        }
    });
}

/// plasma-pa's `VolumeFeedback::play`: the theme's `audio-volume-change`
/// on the sink whose volume changed, role `alert`. The caller checks
/// `plasmaparc`'s `AudioFeedback`; `[Sounds] Enable` doesn't apply.
pub fn volume_feedback(sink: u32) {
    let w = What {
        name: Some("audio-volume-change".into()),
        file: None,
    };
    play(&w, ALERT, Some(sink));
}

/// A notification's sound, when its popup is added
/// (`Notifications::playSoundHint`; `[Sounds] Enable` doesn't apply).
/// One addition to Plasma: a popup from a KNotification event whose
/// `Action` has no `Sound` (the switch the user sees in System Settings,
/// or an empty `Action=` in their `notifyrc`) stays silent, as
/// KNotification keeps that event's own sound silent.
pub fn play_note(n: &NoteSound) {
    let Some(w) = &n.what else {
        return;
    };
    if let Some((app, event)) = &n.event
        && SOUND.with_borrow(|s| kde::event_plays(&s.places, app, event)) == Some(false)
    {
        return;
    }
    play(w, EVENT, None);
}

/// KNotification's `NotifyByAudio` for event `id` of `component`: its
/// `Sound` when `Action` has `Sound` and `kdeglobals [Sounds] Enable`.
pub fn event(component: &str, id: &str) {
    if let Some(w) = event_sound(component, id) {
        play(&w, EVENT, None);
    }
}

/// What [`event`] plays for event `id` of `component`, if anything.
fn event_sound(component: &str, id: &str) -> Option<What> {
    SOUND.with_borrow_mut(|s| {
        if !s.settings().enable {
            return None;
        }
        let sound = kde::event_sound(&s.places, component, id)?;
        let file = kde::sound_file(&s.places, &sound);
        Some(What {
            name: Some(sound),
            file,
        })
    })
}

/// ksmserver's logout sound (plasma-workspace 6.8 `logout.cpp`): the
/// `exitkde` event of `plasma_workspace` as [`event`] plays it, once the
/// apps have gone, for Log Out, Restart and Shut Down alike. Upstream its
/// `Action` is empty; Fedora's profile (`kde-settings`, in
/// `XDG_CONFIG_DIRS`) turns `Sound` on. ksmserver ends the session when
/// the sound has finished or after 5 s; this says how long the sound is
/// (`None`: nothing plays, so nothing to wait for).
pub fn logout() -> Option<Duration> {
    let w = event_sound("plasma_workspace", "exitkde")?;
    let (client, path) = target(&w)?;
    if !client.borrow().connected() {
        return None;
    }
    let pcm = decode::load(&path)?;
    let length = pcm.length();
    send(&client, &w, &path, EVENT, None, move || Some(pcm));
    Some(length)
}

/// KWin's system bell (`systembell` effect): the theme's `bell`, or
/// `kaccessrc`'s own file, or nothing. The compositor throttles it.
pub fn bell() {
    let w = SOUND.with_borrow(|s| match kde::bell(&s.places) {
        kde::Bell::Off => None,
        kde::Bell::Theme => Some(What {
            name: Some("bell".into()),
            file: None,
        }),
        kde::Bell::File(f) => Some(What {
            name: None,
            file: Some(f),
        }),
    });
    if let Some(w) = w {
        play(&w, EVENT, None);
    }
}

/// Do Not Disturb (or an application's inhibition) began or ended. As
/// Plasma's notification applet does, quiet mutes the `event` role's
/// stream-restore entry unless it already is muted, and the end of quiet
/// unmutes it only if quiet muted it.
pub fn set_quiet(quiet: bool) {
    SOUND.with_borrow_mut(|s| s.quiet = Some(quiet));
    reconcile();
}

/// Moves the event role's mute towards what quiet wants: one request at a
/// time, and again after each answer, so a quick on-off ends right.
fn reconcile() {
    let todo = SOUND.with_borrow_mut(|s| {
        let quiet = s.quiet?;
        if s.busy || s.applied == Some(quiet) {
            return None;
        }
        // Quiet and ours: still muted by us (a restart in quiet). Not quiet
        // and not ours: nothing to undo.
        if quiet == s.ours {
            s.applied = Some(quiet);
            return None;
        }
        let client = s.client()?;
        s.busy = true;
        Some((client, quiet))
    });
    let Some((client, mute)) = todo else { return };
    let sent = client
        .borrow_mut()
        .restore_mute(EVENT_ROLE_ENTRY, mute, move |r| answered(mute, r));
    if !sent {
        // Not connected: `on_ready` calls again.
        SOUND.with_borrow_mut(|s| s.busy = false);
    }
}

fn answered(mute: bool, r: Restore) {
    let again = SOUND.with_borrow_mut(|s| {
        s.busy = false;
        match r {
            // Tried again on the next connection or change of quiet.
            Restore::Failed => return false,
            Restore::Changed => s.set_ours(mute),
            // Muting: muted already (by the user), so not ours to undo.
            // Unmuting: done.
            Restore::Already => s.set_ours(false),
        }
        s.applied = Some(mute);
        true
    });
    if again {
        reconcile();
    }
}

impl Sound {
    fn set_ours(&mut self, ours: bool) {
        self.ours = ours;
        let Some(f) = &self.flag else { return };
        crate::files::save(f.clone(), ours.then(Vec::new));
    }
}

/// Tests: the settings and themes to use instead of the user's.
#[cfg(test)]
pub fn use_places(places: kde::Places, dirs: theme::Dirs) {
    SOUND.with_borrow_mut(|s| {
        s.places = places;
        s.dirs = dirs;
        s.stamp = None;
        s.found.clear();
    });
}

#[cfg(test)]
pub(crate) mod testing {
    //! A scratch home with an Ocean theme of tiny WAV files.
    use super::*;

    pub struct Home(pub PathBuf);

    impl Home {
        pub fn new(tag: &str) -> Home {
            let root = PathBuf::from(std::env::var_os("HOME").expect("HOME"))
                .join(".cache/caelum-test")
                .join(format!("sound-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            let h = Home(root);
            h.write(
                "usr/sounds/ocean/index.theme",
                b"[Sound Theme]\nName=Ocean\nDirectories=stereo\n[stereo]\nOutputProfile=stereo\n",
            );
            for name in [
                "audio-volume-change",
                "bell",
                "dialog-warning-auth",
                "dialog-information",
                "message-new-instant",
            ] {
                h.write(
                    &format!("usr/sounds/ocean/stereo/{name}.wav"),
                    &wav(name.len()),
                );
            }
            std::fs::create_dir_all(h.0.join("config")).unwrap();
            use_places(
                kde::Places {
                    config: vec![h.0.join("config")],
                    data: vec![h.0.join("usr")],
                },
                theme::Dirs {
                    data: vec![h.0.join("usr")],
                    locale: "C".into(),
                },
            );
            h
        }

        pub fn write(&self, rel: &str, bytes: &[u8]) -> PathBuf {
            let p = self.0.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, bytes).unwrap();
            p
        }

        pub fn path(&self, rel: &str) -> PathBuf {
            self.0.join(rel)
        }
    }

    /// Sounds play on `client`, whatever attached before (the shell's own
    /// volume item in a headless shell).
    pub fn use_client(client: &Rc<RefCell<Client>>) {
        SOUND.with_borrow_mut(|s| s.client = Rc::downgrade(client));
    }

    impl Drop for Home {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A 16-bit stereo WAV of `frames` frames.
    pub fn wav(frames: usize) -> Vec<u8> {
        let data = frames * 4;
        let mut v = b"RIFF".to_vec();
        v.extend_from_slice(&(36 + data as u32).to_le_bytes());
        v.extend_from_slice(b"WAVEfmt \x10\0\0\0\x01\0\x02\0");
        v.extend_from_slice(&48000u32.to_le_bytes());
        v.extend_from_slice(&(48000u32 * 4).to_le_bytes());
        v.extend_from_slice(b"\x04\0\x10\0data");
        v.extend_from_slice(&(data as u32).to_le_bytes());
        v.extend((0..data).map(|i| i as u8));
        v
    }

    /// The sample key a theme file plays under.
    pub fn key_of(role: &str, path: &Path) -> CString {
        super::key(role, path).unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;
    use crate::widgets::system_tray::volume::pa::RestoreEntry;
    use crate::widgets::system_tray::volume::pa::fake::{Server, pair, pump};
    use pulseaudio::protocol::Command;

    fn attached() -> (Rc<RefCell<Client>>, Server) {
        let (c, s) = pair();
        let c = Rc::new(RefCell::new(c));
        attach(&c);
        (c, s)
    }

    /// Pumps and runs the client's jobs until both are done.
    fn settle(c: &Rc<RefCell<Client>>, s: &mut Server) {
        for _ in 0..16 {
            pump(&mut c.borrow_mut(), s);
            let jobs = c.borrow_mut().take_jobs();
            if jobs.is_empty() {
                return;
            }
            for job in jobs {
                job();
            }
        }
        panic!("no end");
    }

    fn played(s: &Server) -> Vec<(CString, Option<u32>, String)> {
        s.log
            .iter()
            .filter_map(|c| match c {
                Command::PlaySample(p) => {
                    let role = p.props.get(Prop::MediaRole).unwrap_or_default();
                    let role = String::from_utf8_lossy(role)
                        .trim_end_matches('\0')
                        .to_owned();
                    Some((p.name.clone(), p.sink_index, role))
                }
                _ => None,
            })
            .collect()
    }

    const EV: &std::ffi::CStr = EVENT_ROLE_ENTRY;

    fn event_entry(s: &Server) -> Option<bool> {
        s.restore
            .iter()
            .find(|e| e.name.as_c_str() == EV)
            .map(|e| e.mute)
    }

    fn unmuted_entry() -> RestoreEntry {
        RestoreEntry {
            name: EV.to_owned(),
            map: vec![1, 2],
            volumes: vec![pa::NORM, pa::NORM],
            device: None,
            mute: false,
        }
    }

    #[test]
    fn each_sound_plays_its_theme_file_with_its_role() {
        let h = Home::new("roles");
        let (c, mut s) = attached();
        volume_feedback(3);
        bell();
        h.write(
            "usr/knotifications6/polkit-kde-authentication-agent-1.notifyrc",
            b"[Event/authenticate]\nAction=Sound\nSound=dialog-warning-auth\n",
        );
        event("polkit-kde-authentication-agent-1", "authenticate");
        play_note(&NoteSound::from_hints(
            None,
            Some("message-new-instant".into()),
            false,
            None,
            None,
        ));
        settle(&c, &mut s);
        let f = |n: &str| h.path(&format!("usr/sounds/ocean/stereo/{n}.wav"));
        assert_eq!(
            played(&s),
            vec![
                (
                    key_of("alert", &f("audio-volume-change")),
                    Some(3),
                    "alert".into()
                ),
                (key_of("event", &f("bell")), None, "event".into()),
                (
                    key_of("event", &f("dialog-warning-auth")),
                    None,
                    "event".into()
                ),
                (
                    key_of("event", &f("message-new-instant")),
                    None,
                    "event".into()
                ),
            ]
        );
        // The sample's own name is the event id, as libcanberra's.
        let (props, _) = &s.samples[&key_of("alert", &f("audio-volume-change"))];
        assert_eq!(
            props.get(Prop::MediaName),
            Some(&b"audio-volume-change\0"[..])
        );
    }

    #[test]
    fn settings_turn_sounds_off_as_plasma_reads_them() {
        let h = Home::new("settings");
        let (c, mut s) = attached();
        h.write(
            "usr/knotifications6/devicenotifications.notifyrc",
            b"[Event/safelyRemovable]\nAction=Sound\nSound=dialog-information\n",
        );
        // `[Sounds] Enable=false` silences KNotification events only.
        h.write("config/kdeglobals", b"[Sounds]\nEnable=false\n");
        event("devicenotifications", "safelyRemovable");
        volume_feedback(0);
        // `kaccessrc`: no bell.
        h.write("config/kaccessrc", b"[Bell]\nSystemBell=false\n");
        bell();
        // `suppress-sound`, and a name the theme silences.
        play_note(&NoteSound::from_hints(
            None,
            Some("message-new-instant".into()),
            true,
            None,
            None,
        ));
        h.write("usr/sounds/ocean/stereo/dialog-error.disabled", b"");
        let file = h.path("usr/sounds/ocean/stereo/bell.wav");
        play_note(&NoteSound::from_hints(
            Some(file.display().to_string()),
            Some("dialog-error".into()),
            false,
            None,
            None,
        ));
        settle(&c, &mut s);
        assert_eq!(played(&s).len(), 1);
        assert_eq!(played(&s)[0].2, "alert");
        // A name the theme lacks falls back on the file; a relative file
        // plays nothing.
        play_note(&NoteSound::from_hints(
            Some(file.display().to_string()),
            Some("no-such".into()),
            false,
            None,
            None,
        ));
        play_note(&NoteSound::from_hints(
            Some("bell.wav".into()),
            None,
            false,
            None,
            None,
        ));
        settle(&c, &mut s);
        assert_eq!(played(&s).len(), 2);
        assert_eq!(played(&s)[1].0, key_of("event", &file));
    }

    /// The user's own file: `plasma_workspace.notifyrc` with
    /// `[Event/notification]` and an empty `Action=`. That event stays
    /// silent, and so does a sound hint on a popup from it; a hint on any
    /// other popup plays, as Plasma's `playSoundHint`.
    #[test]
    fn an_empty_action_in_the_users_notifyrc_silences_that_event() {
        let h = Home::new("override");
        let (c, mut s) = attached();
        // A default that would sound, to show the override wins.
        h.write(
            "usr/knotifications6/plasma_workspace.notifyrc",
            b"[Event/notification]\nAction=Popup|Sound\nSound=message-new-instant\n\n\
              [Event/warning]\nAction=Popup|Sound\nSound=dialog-information\n",
        );
        h.write(
            "config/plasma_workspace.notifyrc",
            b"[Event/notification]\nAction=\n",
        );
        let hint = |app: Option<&str>, event: Option<&str>| {
            NoteSound::from_hints(
                None,
                Some("message-new-instant".into()),
                false,
                app.map(str::to_owned),
                event.map(str::to_owned),
            )
        };
        event("plasma_workspace", "notification");
        play_note(&hint(Some("plasma_workspace"), Some("notification")));
        settle(&c, &mut s);
        assert_eq!(
            played(&s),
            vec![],
            "the user turned this event's sound off"
        );
        // Another event of the same file, and a popup from no event.
        event("plasma_workspace", "warning");
        play_note(&hint(Some("plasma_workspace"), Some("warning")));
        play_note(&hint(None, None));
        settle(&c, &mut s);
        let f = |n: &str| {
            key_of(
                "event",
                &h.path(&format!("usr/sounds/ocean/stereo/{n}.wav")),
            )
        };
        let keys: Vec<_> = played(&s).into_iter().map(|p| p.0).collect();
        assert_eq!(
            keys,
            vec![
                f("dialog-information"),
                f("message-new-instant"),
                f("message-new-instant")
            ]
        );
    }

    /// `exitkde` as the user's Plasma has it: off upstream, on in Fedora's
    /// profile (a config dir after the user's), and the user's own
    /// `plasma_workspace.notifyrc`, which only turns off `notification`,
    /// leaves it on. It plays with the event role and says how long it
    /// lasts; off, or with `[Sounds] Enable=false`, nothing plays.
    #[test]
    fn the_logout_sound_is_exitkde_and_says_how_long_it_lasts() {
        let h = Home::new("logout");
        let (c, mut s) = attached();
        let profile = h.path("profile");
        use_places(
            kde::Places {
                config: vec![h.path("config"), profile.clone()],
                data: vec![h.path("usr")],
            },
            theme::Dirs {
                data: vec![h.path("usr")],
                locale: "C".into(),
            },
        );
        h.write(
            "usr/knotifications6/plasma_workspace.notifyrc",
            b"[Event/exitkde]\nAction=\nSound=desktop-logout\n",
        );
        let file = h.write("usr/sounds/ocean/stereo/desktop-logout.wav", &wav(12_000));
        assert_eq!(logout(), None, "off upstream");
        h.write(
            "profile/plasma_workspace.notifyrc",
            b"[Event/exitkde]\nAction=Sound\n\n[Event/startkde]\nAction=Sound\n",
        );
        h.write(
            "config/plasma_workspace.notifyrc",
            b"[Event/notification]\nAction=\n",
        );
        assert_eq!(logout(), Some(Duration::from_millis(250)));
        settle(&c, &mut s);
        assert_eq!(
            played(&s),
            vec![(key_of("event", &file), None, "event".into())]
        );
        h.write("config/kdeglobals", b"[Sounds]\nEnable=false\n");
        let t = SystemTime::now() + Duration::from_secs(5);
        std::fs::File::options()
            .write(true)
            .open(h.path("config/kdeglobals"))
            .unwrap()
            .set_modified(t)
            .unwrap();
        assert_eq!(logout(), None, "event sounds off");
        settle(&c, &mut s);
        assert_eq!(played(&s).len(), 1);
    }

    #[test]
    fn the_theme_follows_kdeglobals() {
        let h = Home::new("theme");
        let (c, mut s) = attached();
        h.write(
            "usr/sounds/other/index.theme",
            b"[Sound Theme]\nDirectories=stereo\n[stereo]\nOutputProfile=stereo\n",
        );
        let other = h.write("usr/sounds/other/stereo/bell.wav", &wav(3));
        bell();
        h.write("config/kdeglobals", b"[Sounds]\nTheme=other\n");
        // Make sure the mtime differs on coarse clocks.
        let t = std::time::SystemTime::now() + std::time::Duration::from_secs(5);
        std::fs::File::options()
            .write(true)
            .open(h.path("config/kdeglobals"))
            .unwrap()
            .set_modified(t)
            .unwrap();
        bell();
        settle(&c, &mut s);
        let p = played(&s);
        assert_eq!(p[1].0, key_of("event", &other));
        assert_ne!(p[0].0, p[1].0);
    }

    #[test]
    fn quiet_mutes_the_event_role_and_undoes_only_its_own_mute() {
        let _h = Home::new("quiet");
        let (c, mut s) = attached();
        s.restore = vec![unmuted_entry()];
        set_quiet(true);
        settle(&c, &mut s);
        assert_eq!(event_entry(&s), Some(true));
        assert_eq!(s.restore[0].volumes, vec![pa::NORM, pa::NORM]);
        set_quiet(false);
        settle(&c, &mut s);
        assert_eq!(event_entry(&s), Some(false));
        // The user muted it: quiet leaves it muted afterwards.
        s.restore[0].mute = true;
        set_quiet(true);
        settle(&c, &mut s);
        let writes = s.ext.iter().filter(|&&x| x == 2).count();
        set_quiet(false);
        settle(&c, &mut s);
        assert_eq!(event_entry(&s), Some(true));
        assert_eq!(s.ext.iter().filter(|&&x| x == 2).count(), writes);
    }

    #[test]
    fn a_quick_on_off_ends_unmuted() {
        let _h = Home::new("quick");
        let (c, mut s) = attached();
        s.restore = vec![unmuted_entry()];
        set_quiet(true);
        set_quiet(false);
        settle(&c, &mut s);
        assert_eq!(event_entry(&s), Some(false));
        SOUND.with_borrow(|x| assert!(!x.ours && !x.busy));
    }

    #[test]
    fn a_restart_in_quiet_keeps_and_later_undoes_its_mute() {
        let _h = Home::new("restart");
        let (c, mut s) = attached();
        s.restore = vec![RestoreEntry {
            mute: true,
            ..unmuted_entry()
        }];
        // The flag file said ours; quiet again: nothing to send.
        SOUND.with_borrow_mut(|x| x.ours = true);
        set_quiet(true);
        settle(&c, &mut s);
        assert!(s.ext.is_empty());
        set_quiet(false);
        settle(&c, &mut s);
        assert_eq!(event_entry(&s), Some(false));
    }

    #[test]
    fn quiet_waits_for_the_connection() {
        let _h = Home::new("wait");
        let c = Rc::new(RefCell::new(Client::new(None)));
        attach(&c);
        set_quiet(true);
        SOUND.with_borrow(|x| assert!(!x.busy));
        let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
        c.borrow_mut().attach(a).unwrap();
        let mut s = Server::new(b);
        s.restore = vec![unmuted_entry()];
        settle(&c, &mut s);
        assert_eq!(event_entry(&s), Some(true));
    }
}

#[cfg(test)]
mod live {
    //! Against a private PipeWire (pipewire, wireplumber, pipewire-pulse in
    //! a scratch runtime dir). Never the user's: it refuses a runtime dir under
    //! `/run/user`.
    use super::*;
    use std::time::{Duration, Instant};
    use wisp::ext::{LoopSource, PollFd};

    fn run_for(src: &mut pa::Source, d: Duration) {
        unsafe extern "C" {
            fn poll(fds: *mut PollFd, n: u64, timeout: i32) -> i32;
        }
        let end = Instant::now() + d;
        while Instant::now() < end {
            let mut fds = Vec::new();
            let wait = src.prepare(&mut fds).unwrap_or(Duration::from_millis(20));
            let ms = wait.min(Duration::from_millis(20)).as_millis() as i32;
            // SAFETY: PollFd is wisp's #[repr(C)] struct pollfd; the vector
            // outlives the call.
            unsafe { poll(fds.as_mut_ptr(), fds.len() as u64, ms) };
            src.dispatch(&fds);
        }
    }

    fn tool(run: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("timeout")
            .arg("10")
            .args(args)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("XDG_RUNTIME_DIR", run)
            .env(
                "PULSE_SERVER",
                format!("unix:{}", run.join("pulse/native").display()),
            )
            .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// (media.role, mute) of each playing stream, from `pactl`.
    fn inputs(run: &Path) -> Vec<(String, bool)> {
        let json = tool(run, &["pactl", "--format=json", "list", "sink-inputs"]);
        let v: serde_json::Value = serde_json::from_str(&json).unwrap_or_default();
        v.as_array()
            .into_iter()
            .flatten()
            .map(|i| {
                let role = i["properties"]["media.role"]
                    .as_str()
                    .unwrap_or("")
                    .to_owned();
                (role, i["mute"].as_bool().unwrap_or(false))
            })
            .collect()
    }

    fn restore_key(run: &Path) -> String {
        tool(run, &["pw-metadata", "-n", "route-settings"])
            .lines()
            .filter(|l| l.contains("media.role:Notification"))
            .collect()
    }

    #[test]
    #[ignore]
    fn live_private_pipewire() {
        let run = PathBuf::from(
            std::env::var_os("CAELUM_SOUND_TEST_RUNTIME")
                .expect("a private PipeWire's runtime dir"),
        );
        assert!(!run.starts_with("/run/user"), "never the user's PipeWire");
        let home = testing::Home::new("live");
        use_places(
            kde::Places {
                config: vec![home.path("config")],
                data: vec![PathBuf::from("/usr/share")],
            },
            theme::Dirs {
                data: vec![PathBuf::from("/usr/share")],
                locale: "C".into(),
            },
        );
        let c = Rc::new(RefCell::new(Client::new(Some(run.join("pulse/native")))));
        attach(&c);
        let mut src = pa::Source(c.clone());
        run_for(&mut src, Duration::from_millis(500));
        let sink = c
            .borrow()
            .model
            .default_sink()
            .map(|d| d.index)
            .expect("the test sink");
        volume_feedback(sink);
        bell();
        // The installed default: polkit's `authenticate` plays.
        event("polkit-kde-authentication-agent-1", "authenticate");
        run_for(&mut src, Duration::from_millis(60));
        let playing = inputs(&run);
        println!("playing: {playing:?}");
        assert!(playing.contains(&("alert".into(), false)));
        assert!(playing.contains(&("event".into(), false)));
        let samples = tool(&run, &["pactl", "list", "samples", "short"]);
        println!("{samples}");
        assert_eq!(samples.lines().filter(|l| l.contains("caelum:")).count(), 3);
        let cached = c.borrow().cached_bytes();
        println!("cached {cached} bytes");
        // A second round plays from the cache: nothing new is uploaded.
        run_for(&mut src, Duration::from_millis(400));
        volume_feedback(sink);
        bell();
        run_for(&mut src, Duration::from_millis(60));
        assert_eq!(c.borrow().cached_bytes(), cached);
        let again = tool(&run, &["pactl", "list", "samples", "short"]);
        assert_eq!(again.lines().filter(|l| l.contains("caelum:")).count(), 3);

        // Do Not Disturb mutes the event role, not volume feedback.
        set_quiet(true);
        run_for(&mut src, Duration::from_millis(400));
        let key = restore_key(&run);
        println!("quiet: {key}");
        assert!(
            key.contains("\"mute\":true") || key.contains("\"mute\": true"),
            "{key}"
        );
        volume_feedback(sink);
        bell();
        run_for(&mut src, Duration::from_millis(150));
        let playing = inputs(&run);
        println!("playing in quiet: {playing:?}");
        assert!(playing.contains(&("alert".into(), false)));
        assert!(playing.contains(&("event".into(), true)));
        set_quiet(false);
        run_for(&mut src, Duration::from_millis(400));
        let key = restore_key(&run);
        println!("after: {key}");
        assert!(
            key.contains("\"mute\":false") || key.contains("\"mute\": false"),
            "{key}"
        );
    }

    /// The logout sound as the user's Plasma has it (Fedora's profile in
    /// the config dirs turns `exitkde` on): Ocean's `desktop-logout`, how
    /// long it lasts, and when it has stopped playing, measured from the
    /// call (the session ends `length` after it).
    #[test]
    #[ignore]
    fn live_logout_sound() {
        let run = PathBuf::from(
            std::env::var_os("CAELUM_SOUND_TEST_RUNTIME")
                .expect("a private PipeWire's runtime dir"),
        );
        assert!(!run.starts_with("/run/user"), "never the user's PipeWire");
        let home = testing::Home::new("live-logout");
        use_places(
            kde::Places {
                config: vec![
                    home.path("config"),
                    PathBuf::from("/usr/share/kde-settings/kde-profile/default/xdg"),
                ],
                data: vec![PathBuf::from("/usr/share")],
            },
            theme::Dirs {
                data: vec![PathBuf::from("/usr/share")],
                locale: "C".into(),
            },
        );
        let c = Rc::new(RefCell::new(Client::new(Some(run.join("pulse/native")))));
        attach(&c);
        let mut src = pa::Source(c.clone());
        run_for(&mut src, Duration::from_millis(500));
        let start = Instant::now();
        let length = logout().expect("exitkde is on in Fedora's profile");
        println!("logout sound: {length:?}");
        assert!(length > Duration::from_secs(1) && length < Duration::from_secs(5));
        run_for(&mut src, Duration::from_millis(100));
        assert_eq!(inputs(&run), vec![("event".to_owned(), false)]);
        run_for(&mut src, length - Duration::from_millis(100));
        let mut over = None;
        while start.elapsed() < length + Duration::from_secs(1) {
            if inputs(&run).is_empty() {
                over = Some(start.elapsed());
                break;
            }
            run_for(&mut src, Duration::from_millis(10));
        }
        let over = over.expect("stopped within a second of its length");
        println!(
            "stopped {:?} after the call, {:?} past its length",
            over,
            over.saturating_sub(length)
        );
    }
}
