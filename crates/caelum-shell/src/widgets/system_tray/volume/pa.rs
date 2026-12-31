//! A PulseAudio protocol client (pipewire-pulse's `pulse/native` socket) that
//! runs as a wisp loop source on the UI thread. It uses no thread and no
//! polling: the socket is watched in wisp's own `poll`, change events
//! (`SUBSCRIBE`) arrive only when something changes, and each burst of
//! events ends in one fetch per changed object and one message to the item.
//!
//! The wire format comes from the `pulseaudio` crate's `protocol` module
//! (only its codec is used). This file does the framing, the request
//! bookkeeping and the model. Volume arithmetic follows Plasma and is proved
//! in `proofs/TrayServices.lean` §1–3.
//!
//! The same connection carries the shell's event sounds (`crate::sound`):
//! each sound is uploaded once to the server's sample cache and played with
//! one `PLAY_SAMPLE`, and Do Not
//! Disturb mutes the notification role through `module-stream-restore`.

use crate::sound::decode::Pcm;
use pulseaudio::protocol::{
    self as pa, ChannelMap, ChannelVolume, Command, CommandTag, Prop, Props, SampleFormat,
    SampleSpec, SubscriptionEventFacility as Fac, SubscriptionEventType as Kind, SubscriptionMask,
    Volume,
};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::{CStr, CString};
use std::io::{self, Cursor, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};
use wisp::ext::{LoopSource, PollFd};

const POLLIN: i16 = 0x1;
const POLLOUT: i16 = 0x4;
const POLLERR: i16 = 0x8;
const POLLHUP: i16 = 0x10;

/// 100 % in PulseAudio's volume scale.
pub const NORM: u32 = 0x10000;
/// A frame larger than this is a protocol error (the server's own limit).
const MAX_FRAME: usize = 16 << 20;
const DESCRIPTOR: usize = pa::DESCRIPTOR_SIZE;
const FIRST_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(60);
/// The PCM bytes the shell keeps in the server's sample cache; the least
/// recently played sample leaves first. A sound larger than
/// this alone is uploaded, played and removed at once.
pub const SAMPLE_BUDGET: usize = 2 << 20;
/// Upload data per memblock frame (libpulse's block size).
const MEMBLOCK: usize = 64 << 10;
const STREAM_RESTORE: &CStr = c"module-stream-restore";

/// Whole percent of a raw volume: `round(100·v / 65536)`.
pub fn percent(raw: u32) -> u32 {
    ((u64::from(raw) * 100 + u64::from(NORM / 2)) / u64::from(NORM)) as u32
}

/// The raw volume of a whole percent: `round(65536·p / 100)`. Exact round
/// trip with [`percent`] for every `p` (`percent_toRaw`).
pub fn to_raw(p: u32) -> u32 {
    ((u64::from(p) * u64::from(NORM) + 50) / 100).min(u64::from(u32::MAX / 2)) as u32
}

/// The loudest channel.
pub fn max_channel(v: &[u32]) -> u32 {
    v.iter().copied().max().unwrap_or(0)
}

/// Sets the loudest channel to `target` and scales the others by the same
/// factor, keeping the balance (`scale_max`, `scale_le_target`).
pub fn scale_channels(v: &[u32], target: u32) -> Vec<u32> {
    let m = max_channel(v);
    if m == 0 {
        return vec![target; v.len().max(1)];
    }
    v.iter()
        .map(|&c| (u64::from(c) * u64::from(target) / u64::from(m)) as u32)
        .collect()
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Port {
    pub name: String,
    pub description: String,
    /// False when the jack is known to be unplugged.
    pub available: bool,
}

/// A sink (output) or source (input).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Device {
    pub index: u32,
    pub name: String,
    pub description: String,
    /// Raw volume per channel.
    pub volume: Vec<u32>,
    pub muted: bool,
    pub ports: Vec<Port>,
    pub active_port: Option<usize>,
    /// `device.icon_name`, such as `audio-headphones`.
    pub icon: String,
    /// A source that records a sink's output (hidden, as Plasma does).
    pub monitor: bool,
}

impl Device {
    pub fn percent(&self) -> u32 {
        percent(max_channel(&self.volume))
    }
}

/// An application's playback (sink input) or recording (source output).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Stream {
    pub index: u32,
    /// The sink or source it plays to or records from.
    pub device: u32,
    pub app: String,
    pub title: String,
    pub icon: String,
    pub volume: Vec<u32>,
    pub muted: bool,
    pub corked: bool,
    pub has_volume: bool,
}

impl Stream {
    pub fn percent(&self) -> u32 {
        percent(max_channel(&self.volume))
    }
}

/// What the server has, as far as the item needs it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Model {
    pub connected: bool,
    pub default_sink: String,
    pub default_source: String,
    pub sinks: BTreeMap<u32, Device>,
    pub sources: BTreeMap<u32, Device>,
    /// Only kept while the popup is open (see [`Client::set_streams`]).
    pub sink_inputs: BTreeMap<u32, Stream>,
    pub source_outputs: BTreeMap<u32, Stream>,
}

impl Model {
    pub fn default_sink(&self) -> Option<&Device> {
        self.sinks.values().find(|d| d.name == self.default_sink)
    }

    pub fn default_source(&self) -> Option<&Device> {
        self.sources
            .values()
            .find(|d| d.name == self.default_source)
    }

    /// Applications recording right now (for the microphone indicator).
    pub fn recording(&self) -> impl Iterator<Item = &Stream> {
        self.source_outputs.values().filter(|s| !s.corked)
    }
}

/// Something whose volume or mute can be set.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Target {
    Sink(u32),
    Source(u32),
    SinkInput(u32),
    SourceOutput(u32),
}

/// What a request's reply will be.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Expect {
    Auth,
    ClientName,
    Server,
    Sinks,
    Sources,
    SinkInputs,
    SourceOutputs,
    Sink,
    Source,
    SinkInput,
    SourceOutput,
    /// A command with an empty reply.
    Ack,
    /// A volume command of the mailbox for this target.
    Volume(Target),
    /// `CREATE_UPLOAD_STREAM` of the sample with this key.
    Upload(CString),
    /// `PLAY_SAMPLE` of the sample with this key.
    Played(CString),
    /// stream-restore `READ`, then `WRITE`, of this mute request.
    RestoreRead(u64),
    RestoreWrite(u64),
}

/// A sound for the server's sample cache.
pub struct Sample<'a> {
    /// The cache key; also the sample's `event.id`, which names it.
    pub key: &'a CStr,
    /// Properties of the upload and of every play (`media.role`,
    /// `media.name`, ...). The server merges the sample's own over the
    /// play's (pipewire-pulse) or the play's over the sample's (PulseAudio),
    /// so both carry the same.
    pub props: &'a Props,
}

enum Cached {
    /// Created, waiting for the upload channel; then these plays.
    Loading {
        pcm: Pcm,
        plays: Vec<Option<u32>>,
        props: Props,
    },
    Ready {
        props: Props,
    },
}

struct Entry {
    bytes: usize,
    used: u64,
    state: Cached,
}

/// How a stream-restore mute request ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Restore {
    /// The entry's mute was changed.
    Changed,
    /// It already was so (or, unmuting, there is no entry).
    Already,
    Failed,
}

struct RestoreReq {
    name: CString,
    mute: bool,
    done: Box<dyn FnOnce(Restore)>,
}

/// The latest-value mailbox of one target (`mailbox_correct`): at most one
/// volume command in flight, and only the newest value waiting.
#[derive(Default)]
struct Mail {
    pending: Option<Vec<u32>>,
}

struct Conn {
    stream: UnixStream,
    rbuf: Vec<u8>,
    wbuf: Vec<u8>,
    version: u16,
    seq: u32,
    expect: HashMap<u32, Expect>,
    ready: bool,
}

/// The client. Shared (`Rc<RefCell<..>>`) between the item, which reads the
/// model and issues commands, and the loop source, which moves bytes.
pub struct Client {
    path: Option<PathBuf>,
    conn: Option<Conn>,
    pub model: Model,
    /// Whether the popup wants application streams.
    streams: bool,
    /// Volume commands in flight, by target (present = one in flight).
    mail: HashMap<Target, Mail>,
    dirty: BTreeSet<Target>,
    dirty_server: bool,
    changed: bool,
    retry_at: Instant,
    backoff: Duration,
    on_change: Option<Box<dyn FnMut()>>,
    /// Commands sent, for tests.
    pub sent: u64,
    /// Samples this client put in the server's cache, by key, and their
    /// PCM bytes.
    samples: HashMap<CString, Entry>,
    cached: usize,
    tick: u64,
    restores: HashMap<u64, RestoreReq>,
    restore_ids: u64,
    /// Callbacks that run once the client is no longer borrowed
    /// ([`Client::take_jobs`]).
    jobs: Vec<Box<dyn FnOnce()>>,
    on_ready: Option<Rc<dyn Fn()>>,
}

impl Client {
    /// A client for the server at `path` (normally [`socket_path`]); it
    /// connects on the first [`Client::prepare`].
    pub fn new(path: Option<PathBuf>) -> Client {
        Client {
            path,
            conn: None,
            model: Model::default(),
            streams: false,
            mail: HashMap::new(),
            dirty: BTreeSet::new(),
            dirty_server: false,
            changed: false,
            retry_at: Instant::now(),
            backoff: FIRST_BACKOFF,
            on_change: None,
            sent: 0,
            samples: HashMap::new(),
            cached: 0,
            tick: 0,
            restores: HashMap::new(),
            restore_ids: 0,
            jobs: Vec::new(),
            on_ready: None,
        }
    }

    /// Called (as a job) each time the connection becomes ready.
    pub fn on_ready(&mut self, f: impl Fn() + 'static) {
        self.on_ready = Some(Rc::new(f));
    }

    /// Callbacks due since the last call; the owner of the `RefCell` runs
    /// them after its borrow ends, so they may use the client.
    pub fn take_jobs(&mut self) -> Vec<Box<dyn FnOnce()>> {
        std::mem::take(&mut self.jobs)
    }

    /// Plays sample `s` on sink `sink` (`None`: the default sink). The
    /// first play uploads it from `load()`; later plays are one command.
    /// Nothing happens while disconnected: an event sound is for now.
    pub fn play_sample(
        &mut self,
        s: Sample<'_>,
        sink: Option<u32>,
        load: impl FnOnce() -> Option<Pcm>,
    ) {
        if !self.connected() {
            return;
        }
        self.tick += 1;
        if let Some(e) = self.samples.get_mut(s.key) {
            e.used = self.tick;
            match &mut e.state {
                Cached::Loading { plays, .. } => plays.push(sink),
                Cached::Ready { props } => {
                    let props = props.clone();
                    self.send_play(s.key, props, sink);
                }
            }
            return;
        }
        let Some(pcm) = load() else { return };
        let bytes = pcm.data.len();
        self.evict(bytes);
        let mut props = s.props.clone();
        props.set(Prop::EventId, s.key);
        let cmd = Command::CreateUploadStream(pa::UploadStreamParams {
            media_name: Some(s.key.to_owned()),
            sample_spec: SampleSpec {
                format: SampleFormat::S16Le,
                channels: pcm.channels,
                sample_rate: pcm.rate,
            },
            channel_map: if pcm.channels == 1 {
                ChannelMap::mono()
            } else {
                ChannelMap::stereo()
            },
            length: bytes as u32,
            props: props.clone(),
        });
        self.send(cmd, Expect::Upload(s.key.to_owned()));
        self.cached += bytes;
        self.samples.insert(
            s.key.to_owned(),
            Entry {
                bytes,
                used: self.tick,
                state: Cached::Loading {
                    pcm,
                    plays: vec![sink],
                    props,
                },
            },
        );
    }

    /// The PCM bytes of the samples this client keeps in the server.
    pub fn cached_bytes(&self) -> usize {
        self.cached
    }

    /// Removes the least recently played ready samples until `incoming`
    /// more bytes fit the budget (or nothing ready is left).
    fn evict(&mut self, incoming: usize) {
        while self.cached + incoming > SAMPLE_BUDGET {
            let Some(key) = self
                .samples
                .iter()
                .filter(|(_, e)| matches!(e.state, Cached::Ready { .. }))
                .min_by_key(|(_, e)| e.used)
                .map(|(k, _)| k.clone())
            else {
                return;
            };
            self.forget(&key);
            self.send(Command::RemoveSample(key), Expect::Ack);
        }
    }

    fn forget(&mut self, key: &CStr) {
        if let Some(e) = self.samples.remove(key) {
            self.cached -= e.bytes;
        }
    }

    fn send_play(&mut self, key: &CStr, props: Props, sink: Option<u32>) {
        let cmd = Command::PlaySample(pa::PlaySampleParams {
            sink_index: sink,
            sink_name: None,
            volume: NORM,
            name: key.to_owned(),
            props,
        });
        self.send(cmd, Expect::Played(key.to_owned()));
    }

    /// The upload channel is open: the data, `FINISH_UPLOAD_STREAM` and the
    /// waiting plays go out in one write, which the server reads in order.
    fn upload(&mut self, key: CString, channel: u32) {
        let Some(e) = self.samples.get_mut(&key) else {
            return;
        };
        let Cached::Loading { pcm, plays, props } = std::mem::replace(
            &mut e.state,
            Cached::Ready {
                props: Props::new(),
            },
        ) else {
            return;
        };
        let oversize = e.bytes > SAMPLE_BUDGET;
        e.state = Cached::Ready {
            props: props.clone(),
        };
        let Some(conn) = self.conn.as_mut() else {
            return;
        };
        for chunk in pcm.data.chunks(MEMBLOCK) {
            if let Err(e) = pa::write_memblock(&mut conn.wbuf, channel, chunk, 0) {
                eprintln!("caelum-shell: sound upload: {e}");
            }
        }
        drop(pcm);
        self.send(Command::FinishUploadStream(channel), Expect::Ack);
        for sink in plays {
            self.send_play(&key, props.clone(), sink);
        }
        if oversize {
            self.forget(&key);
            self.send(Command::RemoveSample(key), Expect::Ack);
        }
    }

    /// Sets the mute of stream-restore entry `name` (such as
    /// `sink-input-by-media-role:event`), keeping its volume, and calls
    /// `done` (as a job). Returns false, without calling it, when not
    /// connected.
    pub fn restore_mute(
        &mut self,
        name: &CStr,
        mute: bool,
        done: impl FnOnce(Restore) + 'static,
    ) -> bool {
        if !self.connected() {
            return false;
        }
        self.restore_ids += 1;
        let id = self.restore_ids;
        self.restores.insert(
            id,
            RestoreReq {
                name: name.to_owned(),
                mute,
                done: Box::new(done),
            },
        );
        let Some(conn) = self.conn.as_mut() else {
            return false;
        };
        let body = ext_command(STREAM_RESTORE, EXT_READ);
        queue_raw(conn, &body, Expect::RestoreRead(id), &mut self.sent);
        true
    }

    fn restore_done(&mut self, id: u64, r: Restore) {
        if let Some(req) = self.restores.remove(&id) {
            let done = req.done;
            self.jobs.push(Box::new(move || done(r)));
        }
    }

    /// The `READ` answer: write the entry with the new mute, or finish.
    fn restore_read(&mut self, id: u64, payload: Option<&[u8]>) {
        let Some(entries) = payload.and_then(restore_entries) else {
            self.restore_done(id, Restore::Failed);
            return;
        };
        let Some(req) = self.restores.get(&id) else {
            return;
        };
        let entry = entries.into_iter().find(|e| e.name == req.name);
        if entry.as_ref().map_or(!req.mute, |e| e.mute == req.mute) {
            self.restore_done(id, Restore::Already);
            return;
        }
        let mut e = entry.unwrap_or_else(|| RestoreEntry {
            name: req.name.clone(),
            map: vec![CHANNEL_MONO],
            volumes: vec![NORM],
            device: None,
            mute: false,
        });
        if e.volumes.is_empty() || e.volumes.len() != e.map.len() {
            // pipewire-pulse refuses a cvolume without channels.
            e.map = vec![CHANNEL_MONO];
            e.volumes = vec![NORM];
        }
        e.mute = req.mute;
        let mut body = ext_command(STREAM_RESTORE, EXT_WRITE);
        ts_u32(&mut body, UPDATE_REPLACE);
        ts_bool(&mut body, true);
        e.encode(&mut body);
        if let Some(conn) = self.conn.as_mut() {
            queue_raw(conn, &body, Expect::RestoreWrite(id), &mut self.sent);
        }
    }

    /// Called once after each batch of reads that changed the model.
    pub fn on_change(&mut self, f: impl FnMut() + 'static) {
        self.on_change = Some(Box::new(f));
    }

    /// Starts the protocol on an already connected stream (tests, or a
    /// caller that connected itself).
    pub fn attach(&mut self, stream: UnixStream) -> io::Result<()> {
        stream.set_nonblocking(true)?;
        let mut conn = Conn {
            stream,
            rbuf: Vec::with_capacity(4096),
            wbuf: Vec::with_capacity(512),
            version: pa::MAX_VERSION,
            seq: 0,
            expect: HashMap::new(),
            ready: false,
        };
        let cookie = cookie().unwrap_or_default();
        let auth = pa::AuthParams {
            version: pa::MAX_VERSION,
            supports_shm: false,
            supports_memfd: false,
            cookie,
        };
        queue(&mut conn, Command::Auth(auth), Expect::Auth, &mut self.sent);
        self.conn = Some(conn);
        Ok(())
    }

    pub fn connected(&self) -> bool {
        self.conn.as_ref().is_some_and(|c| c.ready)
    }

    fn mask(&self) -> SubscriptionMask {
        let base = SubscriptionMask::SINK
            | SubscriptionMask::SOURCE
            | SubscriptionMask::SERVER
            | SubscriptionMask::SOURCE_OUTPUT;
        if self.streams {
            base | SubscriptionMask::SINK_INPUT
        } else {
            base
        }
    }

    fn send(&mut self, cmd: Command, expect: Expect) {
        if let Some(conn) = self.conn.as_mut().filter(|c| c.ready) {
            queue(conn, cmd, expect, &mut self.sent);
        }
    }

    /// The popup opened (true) or closed: application playback streams are
    /// subscribed to and kept only while it is open.
    pub fn set_streams(&mut self, on: bool) {
        if self.streams == on {
            return;
        }
        self.streams = on;
        if !self.connected() {
            return;
        }
        self.send(Command::Subscribe(self.mask()), Expect::Ack);
        if on {
            self.send(Command::GetSinkInputInfoList, Expect::SinkInputs);
        } else {
            self.model.sink_inputs.clear();
            self.dirty.retain(|t| !matches!(t, Target::SinkInput(_)));
            self.changed = true;
            self.flush_change();
        }
    }

    /// Sets the volume of `t` (raw, per channel). The model shows the new
    /// value at once; the server gets it through the mailbox.
    pub fn set_volume(&mut self, t: Target, volume: Vec<u32>) {
        if !self.connected() {
            return;
        }
        self.apply_local(t, |v, _| *v = volume.clone());
        match self.mail.get_mut(&t) {
            Some(m) => m.pending = Some(volume),
            None => {
                self.mail.insert(t, Mail::default());
                self.send_volume(t, &volume);
            }
        }
    }

    pub fn set_mute(&mut self, t: Target, mute: bool) {
        if !self.connected() {
            return;
        }
        self.apply_local(t, |_, m| *m = mute);
        let cmd = match t {
            Target::Sink(i) => Command::SetSinkMute(pa::SetDeviceMuteParams {
                device_index: Some(i),
                device_name: None,
                mute,
            }),
            Target::Source(i) => Command::SetSourceMute(pa::SetDeviceMuteParams {
                device_index: Some(i),
                device_name: None,
                mute,
            }),
            Target::SinkInput(index) => {
                Command::SetSinkInputMute(pa::SetStreamMuteParams { index, mute })
            }
            Target::SourceOutput(index) => {
                Command::SetSourceOutputMute(pa::SetStreamMuteParams { index, mute })
            }
        };
        self.send(cmd, Expect::Ack);
    }

    /// Makes `name` the default sink (`sink`) or source.
    pub fn set_default(&mut self, sink: bool, name: &str) {
        let Ok(c) = CString::new(name) else { return };
        if sink {
            self.model.default_sink = name.to_owned();
            self.send(Command::SetDefaultSink(c), Expect::Ack);
        } else {
            self.model.default_source = name.to_owned();
            self.send(Command::SetDefaultSource(c), Expect::Ack);
        }
    }

    pub fn set_port(&mut self, t: Target, port: &str) {
        let Ok(port_name) = CString::new(port) else {
            return;
        };
        let (cmd, dev) = match t {
            Target::Sink(i) => (
                Command::SetSinkPort(pa::SetPortParams {
                    index: Some(i),
                    name: None,
                    port_name,
                }),
                self.model.sinks.get_mut(&i),
            ),
            Target::Source(i) => (
                Command::SetSourcePort(pa::SetPortParams {
                    index: Some(i),
                    name: None,
                    port_name,
                }),
                self.model.sources.get_mut(&i),
            ),
            _ => return,
        };
        if let Some(d) = dev {
            d.active_port = d.ports.iter().position(|p| p.name == port);
        }
        self.send(cmd, Expect::Ack);
    }

    /// Moves an application's playback to another sink.
    pub fn move_sink_input(&mut self, index: u32, sink: u32) {
        if let Some(s) = self.model.sink_inputs.get_mut(&index) {
            s.device = sink;
        }
        self.send(
            Command::MoveSinkInput(pa::MoveStreamParams {
                index: Some(index),
                device_index: Some(sink),
                device_name: None,
            }),
            Expect::Ack,
        );
    }

    fn send_volume(&mut self, t: Target, v: &[u32]) {
        let mut volume = ChannelVolume::empty();
        for &c in v {
            volume.push(Volume::from_u32_clamped(c));
        }
        let cmd = match t {
            Target::Sink(i) => Command::SetSinkVolume(pa::SetDeviceVolumeParams {
                device_index: Some(i),
                device_name: None,
                volume,
            }),
            Target::Source(i) => Command::SetSourceVolume(pa::SetDeviceVolumeParams {
                device_index: Some(i),
                device_name: None,
                volume,
            }),
            Target::SinkInput(index) => {
                Command::SetSinkInputVolume(pa::SetStreamVolumeParams { index, volume })
            }
            Target::SourceOutput(index) => {
                Command::SetSourceOutputVolume(pa::SetStreamVolumeParams { index, volume })
            }
        };
        self.send(cmd, Expect::Volume(t));
    }

    fn apply_local(&mut self, t: Target, f: impl FnOnce(&mut Vec<u32>, &mut bool)) {
        let m = &mut self.model;
        let (v, mu) = match t {
            Target::Sink(i) => match m.sinks.get_mut(&i) {
                Some(d) => (&mut d.volume, &mut d.muted),
                None => return,
            },
            Target::Source(i) => match m.sources.get_mut(&i) {
                Some(d) => (&mut d.volume, &mut d.muted),
                None => return,
            },
            Target::SinkInput(i) => match m.sink_inputs.get_mut(&i) {
                Some(s) => (&mut s.volume, &mut s.muted),
                None => return,
            },
            Target::SourceOutput(i) => match m.source_outputs.get_mut(&i) {
                Some(s) => (&mut s.volume, &mut s.muted),
                None => return,
            },
        };
        f(v, mu);
    }

    fn down(&mut self) {
        self.conn = None;
        self.samples.clear();
        self.cached = 0;
        for id in self.restores.keys().copied().collect::<Vec<_>>() {
            self.restore_done(id, Restore::Failed);
        }
        self.mail.clear();
        self.dirty.clear();
        self.dirty_server = false;
        if self.model != Model::default() {
            self.model = Model::default();
            self.changed = true;
        }
        self.retry_at = Instant::now() + self.backoff;
        self.backoff = (self.backoff * 2).min(MAX_BACKOFF);
    }

    fn try_connect(&mut self) {
        let Some(path) = self.path.clone().or_else(socket_path) else {
            self.down();
            return;
        };
        match UnixStream::connect(&path).and_then(|s| self.attach(s)) {
            Ok(()) => {}
            Err(_) => self.down(),
        }
    }

    /// The loop source's half before the loop sleeps: connect if due,
    /// flush queued commands, and say what to wait for.
    pub fn prepare(&mut self) -> (Option<PollFd>, Option<Duration>) {
        if self.conn.is_none() {
            // pipewire-pulse is socket-activated, so a missing or refused
            // socket is rare; retries back off to one a minute.
            let now = Instant::now();
            if now < self.retry_at {
                return (None, Some(self.retry_at - now));
            }
            self.try_connect();
        }
        let Some(conn) = self.conn.as_mut() else {
            self.flush_change();
            return (
                None,
                Some(self.retry_at - Instant::now().min(self.retry_at)),
            );
        };
        if flush(conn).is_err() {
            self.down();
            self.flush_change();
            return (None, Some(self.backoff));
        }
        let events = POLLIN | if conn.wbuf.is_empty() { 0 } else { POLLOUT };
        let fd = PollFd {
            fd: conn.stream.as_raw_fd(),
            events,
            revents: 0,
        };
        (Some(fd), None)
    }

    /// The loop source's half after the loop wakes.
    pub fn dispatch(&mut self, revents: i16) {
        let Some(conn) = self.conn.as_mut() else {
            return;
        };
        let mut failed = false;
        if revents & POLLOUT != 0 {
            failed |= flush(conn).is_err();
        }
        if revents & (POLLIN | POLLHUP | POLLERR) != 0 {
            failed |= read_all(conn).is_err();
        }
        // Whole frames first, even when the peer has gone.
        if let Err(e) = self.handle_frames() {
            eprintln!("caelum-shell: volume: {e}");
            failed = true;
        }
        if failed {
            self.down();
        } else {
            self.fetch_dirty();
        }
        self.flush_change();
    }

    fn flush_change(&mut self) {
        if std::mem::take(&mut self.changed)
            && let Some(f) = self.on_change.as_mut()
        {
            f();
        }
    }

    fn handle_frames(&mut self) -> Result<(), pa::ProtocolError> {
        let mut at = 0;
        loop {
            let Some(conn) = self.conn.as_mut() else {
                return Ok(());
            };
            let buf = &conn.rbuf[at..];
            if buf.len() < DESCRIPTOR {
                break;
            }
            let len = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
            let channel = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
            if len > MAX_FRAME {
                return Err(pa::ProtocolError::Invalid(format!("frame of {len} bytes")));
            }
            if buf.len() < DESCRIPTOR + len {
                break;
            }
            let frame = buf[..DESCRIPTOR + len].to_vec();
            at += DESCRIPTOR + len;
            if channel == u32::MAX {
                self.handle_frame(&frame)?;
            }
        }
        if let Some(conn) = self.conn.as_mut() {
            conn.rbuf.drain(..at);
        }
        Ok(())
    }

    fn handle_frame(&mut self, frame: &[u8]) -> Result<(), pa::ProtocolError> {
        let p = &frame[DESCRIPTOR..];
        if p.len() < 10 || p[0] != b'L' || p[5] != b'L' {
            return Err(pa::ProtocolError::Invalid(
                "frame without a command tag".into(),
            ));
        }
        let tag = u32::from_be_bytes([p[1], p[2], p[3], p[4]]);
        let seq = u32::from_be_bytes([p[6], p[7], p[8], p[9]]);
        let Some(conn) = self.conn.as_mut() else {
            return Ok(());
        };
        let version = conn.version;
        let is_reply = tag == CommandTag::Reply as u32 || tag == CommandTag::Error as u32;
        if !is_reply {
            if let (_, Command::SubscribeEvent(ev)) =
                pa::read_command_message(&mut Cursor::new(frame), version)?
            {
                self.event(ev.event_facility, ev.event_type, ev.index);
            }
            return Ok(());
        }
        let Some(expect) = conn.expect.remove(&seq) else {
            return Ok(());
        };
        let failed = tag == CommandTag::Error as u32;
        let mut r = Cursor::new(frame);
        macro_rules! reply {
            ($t:ty) => {
                match pa::read_reply_message::<$t>(&mut r, version) {
                    Ok((_, v)) => Some(v),
                    Err(pa::ProtocolError::ServerError(_)) => None,
                    Err(e) => return Err(e),
                }
            };
        }
        match expect {
            Expect::Auth => {
                let (_, reply) = pa::read_reply_message::<pa::AuthReply>(&mut r, pa::MAX_VERSION)?;
                self.authorized(reply.version);
            }
            Expect::ClientName => {
                reply!(pa::SetClientNameReply);
            }
            Expect::Server => {
                if let Some(s) = reply!(pa::ServerInfo) {
                    let sink = s.default_sink_name.as_deref().map(text).unwrap_or_default();
                    let source = s
                        .default_source_name
                        .as_deref()
                        .map(text)
                        .unwrap_or_default();
                    if (sink.as_str(), source.as_str())
                        != (
                            self.model.default_sink.as_str(),
                            self.model.default_source.as_str(),
                        )
                    {
                        self.model.default_sink = sink;
                        self.model.default_source = source;
                        self.changed = true;
                    }
                }
            }
            Expect::Sinks => {
                if let Some(list) = reply!(pa::SinkInfoList) {
                    self.model.sinks = list.iter().map(|s| (s.index, sink(s))).collect();
                    self.changed = true;
                }
            }
            Expect::Sources => {
                if let Some(list) = reply!(pa::SourceInfoList) {
                    self.model.sources = list.iter().map(|s| (s.index, source(s))).collect();
                    self.changed = true;
                }
            }
            Expect::SinkInputs => {
                if let Some(list) = reply!(pa::SinkInputInfoList)
                    && self.streams
                {
                    self.model.sink_inputs =
                        list.iter().map(|s| (s.index, sink_input(s))).collect();
                    self.changed = true;
                }
            }
            Expect::SourceOutputs => {
                if let Some(list) = reply!(pa::SourceOutputInfoList) {
                    self.model.source_outputs =
                        list.iter().map(|s| (s.index, source_output(s))).collect();
                    self.changed = true;
                }
            }
            Expect::Sink => {
                if let Some(s) = reply!(pa::SinkInfo) {
                    let d = sink(&s);
                    self.merge_device(true, d);
                }
            }
            Expect::Source => {
                if let Some(s) = reply!(pa::SourceInfo) {
                    let d = source(&s);
                    self.merge_device(false, d);
                }
            }
            Expect::SinkInput => {
                if let Some(s) = reply!(pa::SinkInputInfo)
                    && self.streams
                {
                    let st = sink_input(&s);
                    self.merge_stream(true, st);
                }
            }
            Expect::SourceOutput => {
                if let Some(s) = reply!(pa::SourceOutputInfo) {
                    let st = source_output(&s);
                    self.merge_stream(false, st);
                }
            }
            Expect::Ack => {}
            Expect::Upload(key) => match reply!(pa::CreateUploadStreamReply) {
                Some(up) => self.upload(key, up.channel),
                None => self.forget(&key),
            },
            Expect::Played(key) => {
                // Gone from the server (removed by someone else, or the
                // server lost it): the next play uploads it again.
                if failed {
                    self.forget(&key);
                }
            }
            Expect::RestoreRead(id) => {
                self.restore_read(id, (!failed).then_some(&p[10..]));
            }
            Expect::RestoreWrite(id) => {
                let r = if failed {
                    Restore::Failed
                } else {
                    Restore::Changed
                };
                self.restore_done(id, r);
            }
            Expect::Volume(t) => {
                // Ack or error alike: the command is no longer in flight.
                let next = self.mail.get_mut(&t).and_then(|m| m.pending.take());
                match next {
                    Some(v) => self.send_volume(t, &v),
                    None => {
                        self.mail.remove(&t);
                    }
                }
            }
        }
        Ok(())
    }

    fn authorized(&mut self, version: u16) {
        let streams = self.streams;
        let mask = self.mask();
        let Some(conn) = self.conn.as_mut() else {
            return;
        };
        conn.version = version.min(pa::MAX_VERSION);
        conn.ready = true;
        self.backoff = FIRST_BACKOFF;
        let mut props = Props::new();
        props.set(Prop::ApplicationName, c"Caelum");
        props.set(Prop::ApplicationId, c"org.caelum.shell");
        props.set(Prop::ApplicationIconName, c"audio-volume-high");
        let sent = &mut self.sent;
        queue(
            conn,
            Command::SetClientName(props),
            Expect::ClientName,
            sent,
        );
        queue(conn, Command::Subscribe(mask), Expect::Ack, sent);
        queue(conn, Command::GetServerInfo, Expect::Server, sent);
        queue(conn, Command::GetSinkInfoList, Expect::Sinks, sent);
        queue(conn, Command::GetSourceInfoList, Expect::Sources, sent);
        queue(
            conn,
            Command::GetSourceOutputInfoList,
            Expect::SourceOutputs,
            sent,
        );
        if streams {
            queue(
                conn,
                Command::GetSinkInputInfoList,
                Expect::SinkInputs,
                sent,
            );
        }
        self.model.connected = true;
        self.changed = true;
        if let Some(h) = self.on_ready.clone() {
            self.jobs.push(Box::new(move || h()));
        }
    }

    fn event(&mut self, fac: Fac, kind: Kind, index: Option<u32>) {
        if fac == Fac::Server {
            self.dirty_server = true;
            return;
        }
        let Some(i) = index else { return };
        let t = match fac {
            Fac::Sink => Target::Sink(i),
            Fac::Source => Target::Source(i),
            Fac::SinkInput if self.streams => Target::SinkInput(i),
            Fac::SourceOutput => Target::SourceOutput(i),
            _ => return,
        };
        if kind == Kind::Removed {
            self.dirty.remove(&t);
            let m = &mut self.model;
            let gone = match t {
                Target::Sink(i) => m.sinks.remove(&i).is_some(),
                Target::Source(i) => m.sources.remove(&i).is_some(),
                Target::SinkInput(i) => m.sink_inputs.remove(&i).is_some(),
                Target::SourceOutput(i) => m.source_outputs.remove(&i).is_some(),
            };
            self.changed |= gone;
        } else {
            self.dirty.insert(t);
        }
    }

    /// One fetch per object touched by the burst just read
    /// (`fetches_le_events`, `dirty_covers`).
    fn fetch_dirty(&mut self) {
        if !self.connected() {
            return;
        }
        if std::mem::take(&mut self.dirty_server) {
            self.send(Command::GetServerInfo, Expect::Server);
        }
        for t in std::mem::take(&mut self.dirty) {
            let (cmd, e) = match t {
                Target::Sink(i) => (
                    Command::GetSinkInfo(pa::GetSinkInfo {
                        index: Some(i),
                        name: None,
                    }),
                    Expect::Sink,
                ),
                Target::Source(i) => (
                    Command::GetSourceInfo(pa::GetSourceInfo {
                        index: Some(i),
                        name: None,
                    }),
                    Expect::Source,
                ),
                Target::SinkInput(i) => (Command::GetSinkInputInfo(i), Expect::SinkInput),
                Target::SourceOutput(i) => (Command::GetSourceOutputInfo(i), Expect::SourceOutput),
            };
            self.send(cmd, e);
        }
    }

    fn merge_device(&mut self, is_sink: bool, mut d: Device) {
        let t = if is_sink {
            Target::Sink(d.index)
        } else {
            Target::Source(d.index)
        };
        let map = if is_sink {
            &mut self.model.sinks
        } else {
            &mut self.model.sources
        };
        if self.mail.contains_key(&t)
            && let Some(old) = map.get(&d.index)
        {
            // A newer value is on its way: keep showing it.
            d.volume = old.volume.clone();
        }
        if map.get(&d.index) != Some(&d) {
            map.insert(d.index, d);
            self.changed = true;
        }
    }

    fn merge_stream(&mut self, playback: bool, mut s: Stream) {
        let t = if playback {
            Target::SinkInput(s.index)
        } else {
            Target::SourceOutput(s.index)
        };
        let map = if playback {
            &mut self.model.sink_inputs
        } else {
            &mut self.model.source_outputs
        };
        if self.mail.contains_key(&t)
            && let Some(old) = map.get(&s.index)
        {
            s.volume = old.volume.clone();
        }
        if map.get(&s.index) != Some(&s) {
            map.insert(s.index, s);
            self.changed = true;
        }
    }
}

fn queue(conn: &mut Conn, cmd: Command, expect: Expect, sent: &mut u64) {
    let seq = conn.seq;
    conn.seq = conn.seq.wrapping_add(1);
    match pa::write_command_message(&mut conn.wbuf, seq, &cmd, conn.version) {
        Ok(()) => {
            conn.expect.insert(seq, expect);
            *sent += 1;
        }
        Err(e) => eprintln!("caelum-shell: volume: encoding {cmd:?}: {e}"),
    }
}

/// Queues a command whose tagstruct (after the tag and sequence number)
/// is `body`: the extension commands, which the codec doesn't encode.
fn queue_raw(conn: &mut Conn, body: &[u8], expect: Expect, sent: &mut u64) {
    let seq = conn.seq;
    conn.seq = conn.seq.wrapping_add(1);
    let head = (body.len() + 10) as u32;
    for word in [head, u32::MAX, 0, 0, 0] {
        conn.wbuf.extend_from_slice(&word.to_be_bytes());
    }
    ts_u32(&mut conn.wbuf, CommandTag::Extension as u32);
    ts_u32(&mut conn.wbuf, seq);
    conn.wbuf.extend_from_slice(body);
    conn.expect.insert(seq, expect);
    *sent += 1;
}

// The few tagstruct values the stream-restore extension needs. The codec
// above refuses a cvolume without channels, which pipewire-pulse sends for
// an entry without volumes, so these are read here.
const EXT_READ: u32 = 1;
const EXT_WRITE: u32 = 2;
const UPDATE_REPLACE: u32 = 2;
const CHANNEL_MONO: u8 = 0;

fn ts_u32(b: &mut Vec<u8>, v: u32) {
    b.push(b'L');
    b.extend_from_slice(&v.to_be_bytes());
}

fn ts_bool(b: &mut Vec<u8>, v: bool) {
    b.push(if v { b'1' } else { b'0' });
}

fn ts_string(b: &mut Vec<u8>, v: Option<&CStr>) {
    match v {
        Some(s) => {
            b.push(b't');
            b.extend_from_slice(s.to_bytes_with_nul());
        }
        None => b.push(b'N'),
    }
}

/// An extension command's body: no module index, the module's name, the
/// subcommand.
fn ext_command(module: &CStr, sub: u32) -> Vec<u8> {
    let mut b = Vec::with_capacity(64);
    ts_u32(&mut b, u32::MAX);
    ts_string(&mut b, Some(module));
    ts_u32(&mut b, sub);
    b
}

/// A stream-restore entry: channel positions, raw volumes per channel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RestoreEntry {
    pub name: CString,
    pub map: Vec<u8>,
    pub volumes: Vec<u32>,
    pub device: Option<CString>,
    pub mute: bool,
}

impl RestoreEntry {
    fn encode(&self, b: &mut Vec<u8>) {
        ts_string(b, Some(&self.name));
        b.push(b'm');
        b.push(self.map.len() as u8);
        b.extend_from_slice(&self.map);
        b.push(b'v');
        b.push(self.volumes.len() as u8);
        for v in &self.volumes {
            b.extend_from_slice(&v.to_be_bytes());
        }
        ts_string(b, self.device.as_deref());
        ts_bool(b, self.mute);
    }
}

/// Reads tagstruct values from a byte slice.
struct Ts<'a>(&'a [u8]);

impl<'a> Ts<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let (a, b) = (self.0.get(..n)?, self.0.get(n..)?);
        self.0 = b;
        Some(a)
    }
    fn tag(&mut self, t: u8) -> Option<()> {
        (self.take(1)?[0] == t).then_some(())
    }
    fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }
    fn u32_raw(&mut self) -> Option<u32> {
        let b = self.take(4)?;
        Some(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }
    #[cfg(test)]
    fn u32(&mut self) -> Option<u32> {
        self.tag(b'L')?;
        self.u32_raw()
    }
    fn string(&mut self) -> Option<Option<CString>> {
        match self.u8()? {
            b'N' => Some(None),
            b't' => {
                let end = self.0.iter().position(|&c| c == 0)?;
                let s = CString::new(self.take(end)?).ok()?;
                self.take(1)?;
                Some(Some(s))
            }
            _ => None,
        }
    }
    fn bool(&mut self) -> Option<bool> {
        match self.u8()? {
            b'1' => Some(true),
            b'0' => Some(false),
            _ => None,
        }
    }
    fn entry(&mut self) -> Option<RestoreEntry> {
        let name = self.string()??;
        self.tag(b'm')?;
        let n = self.u8()? as usize;
        let map = self.take(n)?.to_vec();
        self.tag(b'v')?;
        let n = self.u8()? as usize;
        let volumes = (0..n).map(|_| self.u32_raw()).collect::<Option<Vec<_>>>()?;
        let device = self.string()?;
        let mute = self.bool()?;
        Some(RestoreEntry {
            name,
            map,
            volumes,
            device,
            mute,
        })
    }
}

/// The entries of a stream-restore `READ` reply (the payload after the
/// reply's tag and sequence number).
fn restore_entries(payload: &[u8]) -> Option<Vec<RestoreEntry>> {
    let mut ts = Ts(payload);
    let mut out = Vec::new();
    while !ts.0.is_empty() {
        out.push(ts.entry()?);
    }
    Some(out)
}

fn flush(conn: &mut Conn) -> io::Result<()> {
    while !conn.wbuf.is_empty() {
        match conn.stream.write(&conn.wbuf) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => {
                conn.wbuf.drain(..n);
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn read_all(conn: &mut Conn) -> io::Result<()> {
    let mut tmp = [0u8; 8192];
    loop {
        match conn.stream.read(&mut tmp) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => conn.rbuf.extend_from_slice(&tmp[..n]),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

/// `$PULSE_SERVER` (`unix:` only), else `$XDG_RUNTIME_DIR/pulse/native`,
/// whichever exists first.
pub fn socket_path() -> Option<PathBuf> {
    let server = std::env::var("PULSE_SERVER")
        .ok()
        .and_then(|s| s.strip_prefix("unix:").map(PathBuf::from));
    let runtime =
        std::env::var_os("XDG_RUNTIME_DIR").map(|d| PathBuf::from(d).join("pulse/native"));
    [server, runtime].into_iter().flatten().find(|p| p.exists())
}

/// The authentication cookie, if the server uses one (pipewire-pulse does
/// not check it).
fn cookie() -> Option<Vec<u8>> {
    let explicit = std::env::var_os("PULSE_COOKIE").map(PathBuf::from);
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| home.as_ref().map(|h| h.join(".config")));
    [
        explicit,
        config.map(|c| c.join("pulse/cookie")),
        home.map(|h| h.join(".pulse-cookie")),
    ]
    .into_iter()
    .flatten()
    .find_map(|p| std::fs::read(p).ok())
}

fn text(c: &CStr) -> String {
    c.to_string_lossy().into_owned()
}

fn prop(props: &Props, p: Prop) -> String {
    props
        .get(p)
        .map(|b| {
            let b = b.strip_suffix(&[0]).unwrap_or(b);
            String::from_utf8_lossy(b).into_owned()
        })
        .unwrap_or_default()
}

fn volumes(v: &ChannelVolume) -> Vec<u32> {
    v.channels().iter().map(Volume::as_u32).collect()
}

fn ports(list: &[pa::port_info::PortInfo], active: usize) -> (Vec<Port>, Option<usize>) {
    let ports: Vec<Port> = list
        .iter()
        .map(|p| Port {
            name: text(&p.name),
            description: p.description.as_deref().map(text).unwrap_or_default(),
            available: p.available != pa::port_info::PortAvailable::No,
        })
        .collect();
    let active = (active < ports.len()).then_some(active);
    (ports, active)
}

fn sink(s: &pa::SinkInfo) -> Device {
    let (ports, active_port) = ports(&s.ports, s.active_port);
    Device {
        index: s.index,
        name: text(&s.name),
        description: s.description.as_deref().map(text).unwrap_or_default(),
        volume: volumes(&s.cvolume),
        muted: s.muted,
        ports,
        active_port,
        icon: prop(&s.props, Prop::DeviceIconName),
        monitor: false,
    }
}

fn source(s: &pa::SourceInfo) -> Device {
    let (ports, active_port) = ports(&s.ports, s.active_port);
    Device {
        index: s.index,
        name: text(&s.name),
        description: s.description.as_deref().map(text).unwrap_or_default(),
        volume: volumes(&s.cvolume),
        muted: s.muted,
        ports,
        active_port,
        icon: prop(&s.props, Prop::DeviceIconName),
        monitor: s.monitor_of_sink_index.is_some(),
    }
}

fn stream(index: u32, device: u32, name: &CStr, props: &Props) -> Stream {
    let app = Some(prop(props, Prop::ApplicationName))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| text(name));
    let title = Some(prop(props, Prop::MediaName))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| text(name));
    let icon = Some(prop(props, Prop::ApplicationIconName))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| prop(props, Prop::ApplicationProcessBinary));
    Stream {
        index,
        device,
        app,
        title,
        icon,
        ..Stream::default()
    }
}

fn sink_input(s: &pa::SinkInputInfo) -> Stream {
    Stream {
        volume: volumes(&s.cvolume),
        muted: s.muted,
        corked: s.corked,
        has_volume: s.has_volume && s.volume_writable,
        ..stream(s.index, s.sink_index, &s.name, &s.props)
    }
}

fn source_output(s: &pa::SourceOutputInfo) -> Stream {
    Stream {
        volume: volumes(&s.cvolume),
        muted: s.muted,
        corked: s.corked,
        has_volume: s.has_volume && s.volume_writable,
        ..stream(s.index, s.source_index, &s.name, &s.props)
    }
}

/// The client as a wisp loop source.
pub struct Source(pub Rc<RefCell<Client>>);

impl Source {
    fn run_jobs(&self) {
        let jobs = self.0.borrow_mut().take_jobs();
        for job in jobs {
            job();
        }
    }
}

impl LoopSource for Source {
    fn prepare(&mut self, fds: &mut Vec<PollFd>) -> Option<Duration> {
        // Jobs first: they may queue commands, which this prepare flushes.
        self.run_jobs();
        let (fd, wait) = self.0.borrow_mut().prepare();
        fds.extend(fd);
        let jobs = !self.0.borrow().jobs.is_empty();
        // A job left by a failure in `prepare` runs on the next turn.
        if jobs { Some(Duration::ZERO) } else { wait }
    }

    fn dispatch(&mut self, fds: &[PollFd]) {
        if let Some(fd) = fds.first() {
            self.0.borrow_mut().dispatch(fd.revents);
        }
        self.run_jobs();
    }
}

#[cfg(test)]
pub(crate) mod fake {
    //! A PulseAudio server stand-in on one end of a socket pair, driven step
    //! by step from the test thread (no threads, no timing).
    use super::*;
    use pulseaudio::protocol::{
        SubscriptionEvent, SubscriptionEventFacility, SubscriptionEventType,
    };

    pub struct Server {
        pub stream: UnixStream,
        buf: Vec<u8>,
        /// Every command received, in order.
        pub log: Vec<Command>,
        pub sinks: Vec<pa::SinkInfo>,
        pub sources: Vec<pa::SourceInfo>,
        pub inputs: Vec<pa::SinkInputInfo>,
        pub default_sink: &'static CStr,
        pub default_source: &'static CStr,
        /// Answer volume commands (false holds their acks back).
        pub ack_volumes: bool,
        held: Vec<u32>,
        /// Upload streams by channel, then the sample cache by name.
        uploads: HashMap<u32, (Props, Vec<u8>)>,
        pub samples: BTreeMap<CString, (Props, Vec<u8>)>,
        /// stream-restore's entries, and the subcommands received.
        pub restore: Vec<RestoreEntry>,
        pub ext: Vec<u32>,
    }

    pub fn sink(index: u32, name: &'static CStr, percent: u32, channels: usize) -> pa::SinkInfo {
        let mut cvolume = ChannelVolume::empty();
        for _ in 0..channels {
            cvolume.push(Volume::from_u32_clamped(to_raw(percent)));
        }
        pa::SinkInfo {
            index,
            name: name.into(),
            description: Some(CString::new(format!("Sink {index}")).unwrap()),
            cvolume,
            ..Default::default()
        }
    }

    pub fn source(index: u32, name: &'static CStr, monitor: bool) -> pa::SourceInfo {
        let mut cvolume = ChannelVolume::empty();
        cvolume.push(Volume::from_u32_clamped(to_raw(80)));
        pa::SourceInfo {
            index,
            name: name.into(),
            description: Some(CString::new(format!("Source {index}")).unwrap()),
            cvolume,
            monitor_of_sink_index: monitor.then_some(0),
            ..Default::default()
        }
    }

    impl Server {
        pub fn new(stream: UnixStream) -> Server {
            stream.set_nonblocking(true).unwrap();
            Server {
                stream,
                buf: Vec::new(),
                log: Vec::new(),
                sinks: vec![sink(0, c"speakers", 40, 2)],
                sources: vec![
                    source(1, c"mic", false),
                    source(2, c"speakers.monitor", true),
                ],
                inputs: Vec::new(),
                default_sink: c"speakers",
                default_source: c"mic",
                ack_volumes: true,
                held: Vec::new(),
                uploads: HashMap::new(),
                samples: BTreeMap::new(),
                restore: Vec::new(),
                ext: Vec::new(),
            }
        }

        /// A memblock on an upload channel.
        fn memblock(&mut self, frame: &[u8]) {
            let ch = u32::from_be_bytes(frame[4..8].try_into().unwrap());
            if let Some((_, data)) = self.uploads.get_mut(&ch) {
                data.extend_from_slice(&frame[DESCRIPTOR..]);
            }
        }

        /// stream-restore `READ` and `WRITE`, which the codec can't parse.
        fn extension(&mut self, seq: u32, payload: &[u8]) {
            let mut ts = Ts(payload);
            assert_eq!(ts.u32(), Some(u32::MAX));
            assert_eq!(ts.string(), Some(Some(STREAM_RESTORE.to_owned())));
            let sub = ts.u32().unwrap();
            self.ext.push(sub);
            let mut body = Vec::new();
            ts_u32(&mut body, CommandTag::Reply as u32);
            ts_u32(&mut body, seq);
            match sub {
                EXT_READ => {
                    for e in &self.restore {
                        e.encode(&mut body);
                    }
                }
                EXT_WRITE => {
                    let _mode = ts.u32().unwrap();
                    let _apply = ts.bool().unwrap();
                    while !ts.0.is_empty() {
                        let e = ts.entry().unwrap();
                        assert!(!e.volumes.is_empty(), "pipewire-pulse refuses this");
                        self.restore.retain(|x| x.name != e.name);
                        self.restore.push(e);
                    }
                }
                _ => panic!("subcommand {sub}"),
            }
            let mut out = Vec::new();
            for word in [body.len() as u32, u32::MAX, 0, 0, 0] {
                out.extend_from_slice(&word.to_be_bytes());
            }
            out.extend_from_slice(&body);
            self.stream.write_all(&out).unwrap();
        }

        /// Answers every complete command the client has sent; returns how
        /// many there were.
        pub fn serve(&mut self) -> usize {
            let mut tmp = [0u8; 65536];
            loop {
                match self.stream.read(&mut tmp) {
                    Ok(0) => break,
                    Ok(n) => self.buf.extend_from_slice(&tmp[..n]),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) => panic!("{e}"),
                }
            }
            let mut n = 0;
            while self.buf.len() >= DESCRIPTOR {
                let len = u32::from_be_bytes(self.buf[..4].try_into().unwrap()) as usize;
                if self.buf.len() < DESCRIPTOR + len {
                    break;
                }
                let frame: Vec<u8> = self.buf.drain(..DESCRIPTOR + len).collect();
                if frame[4..8] != [0xff; 4] {
                    self.memblock(&frame);
                    n += 1;
                    continue;
                }
                let p = &frame[DESCRIPTOR..];
                if p[1..5] == (CommandTag::Extension as u32).to_be_bytes() {
                    let seq = u32::from_be_bytes(p[6..10].try_into().unwrap());
                    self.extension(seq, &p[10..]);
                    n += 1;
                    continue;
                }
                let (seq, cmd) =
                    pa::read_command_message(&mut Cursor::new(&frame[..]), pa::MAX_VERSION)
                        .unwrap();
                self.answer(seq, &cmd);
                self.log.push(cmd);
                n += 1;
            }
            n
        }

        fn answer(&mut self, seq: u32, cmd: &Command) {
            let v = pa::MAX_VERSION;
            let w = &mut self.stream;
            match cmd {
                Command::Auth(_) => pa::write_reply_message(
                    w,
                    seq,
                    &pa::AuthReply {
                        version: 35,
                        ..Default::default()
                    },
                    v,
                ),
                Command::SetClientName(_) => {
                    pa::write_reply_message(w, seq, &pa::SetClientNameReply { client_id: 7 }, v)
                }
                Command::GetServerInfo => pa::write_reply_message(
                    w,
                    seq,
                    &pa::ServerInfo {
                        default_sink_name: Some(self.default_sink.into()),
                        default_source_name: Some(self.default_source.into()),
                        ..Default::default()
                    },
                    v,
                ),
                Command::GetSinkInfoList => pa::write_reply_message(w, seq, &self.sinks, v),
                Command::GetSourceInfoList => pa::write_reply_message(w, seq, &self.sources, v),
                Command::GetSinkInputInfoList => pa::write_reply_message(w, seq, &self.inputs, v),
                Command::GetSourceOutputInfoList => {
                    pa::write_reply_message(w, seq, &Vec::<pa::SourceOutputInfo>::new(), v)
                }
                Command::GetSinkInfo(q) => {
                    let s = self
                        .sinks
                        .iter()
                        .find(|s| Some(s.index) == q.index)
                        .unwrap();
                    pa::write_reply_message(w, seq, s, v)
                }
                Command::SetSinkVolume(p) => {
                    if let Some(s) = self
                        .sinks
                        .iter_mut()
                        .find(|s| Some(s.index) == p.device_index)
                    {
                        s.cvolume = p.volume;
                    }
                    if self.ack_volumes {
                        pa::write_ack_message(w, seq)
                    } else {
                        self.held.push(seq);
                        Ok(())
                    }
                }
                Command::SetSinkMute(p) => {
                    if let Some(s) = self
                        .sinks
                        .iter_mut()
                        .find(|s| Some(s.index) == p.device_index)
                    {
                        s.muted = p.mute;
                    }
                    pa::write_ack_message(w, seq)
                }
                Command::CreateUploadStream(p) => {
                    let ch = 100 + self.uploads.len() as u32;
                    self.uploads.insert(ch, (p.props.clone(), Vec::new()));
                    let r = pa::CreateUploadStreamReply {
                        channel: ch,
                        length: p.length,
                    };
                    pa::write_reply_message(w, seq, &r, v)
                }
                Command::FinishUploadStream(ch) => {
                    let (props, data) = self.uploads.remove(ch).unwrap();
                    let raw = props.get(Prop::EventId).unwrap();
                    let name = CStr::from_bytes_until_nul(raw).unwrap().to_owned();
                    self.samples.insert(name, (props, data));
                    pa::write_ack_message(w, seq)
                }
                Command::PlaySample(p) => {
                    if self.samples.contains_key(&p.name) {
                        pa::write_ack_message(w, seq)
                    } else {
                        pa::write_error(w, seq, &pa::PulseError::NoEntity)
                    }
                }
                Command::RemoveSample(name) => {
                    self.samples.remove(name);
                    pa::write_ack_message(w, seq)
                }
                _ => pa::write_ack_message(w, seq),
            }
            .unwrap();
        }

        /// Sends the held volume acks.
        pub fn release(&mut self) {
            for seq in std::mem::take(&mut self.held) {
                pa::write_ack_message(&mut self.stream, seq).unwrap();
            }
        }

        /// Sends change events in one write (one burst).
        pub fn events(&mut self, evs: &[(SubscriptionEventFacility, SubscriptionEventType, u32)]) {
            let mut out = Vec::new();
            for &(f, t, i) in evs {
                let ev = SubscriptionEvent {
                    event_facility: f,
                    event_type: t,
                    index: Some(i),
                };
                pa::write_command_message(&mut out, u32::MAX, &Command::SubscribeEvent(ev), 35)
                    .unwrap();
            }
            self.stream.write_all(&out).unwrap();
        }

        /// Commands received since `from` that match `f`.
        pub fn count(&self, from: usize, f: impl Fn(&Command) -> bool) -> usize {
            self.log[from..].iter().filter(|c| f(c)).count()
        }
    }

    /// Flushes the client, lets the server answer, reads the answers; until
    /// neither side has anything left.
    pub fn pump(c: &mut Client, s: &mut Server) {
        for _ in 0..16 {
            c.prepare();
            let served = s.serve();
            c.dispatch(POLLIN);
            if served == 0 {
                c.prepare();
                if s.serve() == 0 {
                    return;
                }
                c.dispatch(POLLIN);
            }
        }
        panic!("the client and the server kept talking");
    }

    /// A client connected to a fresh fake server, past the handshake.
    pub fn pair() -> (Client, Server) {
        let (a, b) = UnixStream::pair().unwrap();
        let mut c = Client::new(None);
        c.attach(a).unwrap();
        let mut s = Server::new(b);
        pump(&mut c, &mut s);
        (c, s)
    }
}

#[cfg(test)]
mod tests {
    use super::fake::*;
    use super::*;
    use pulseaudio::protocol::{SubscriptionEventFacility as F, SubscriptionEventType as T};
    use std::cell::Cell;

    #[test]
    fn percent_round_trips_for_every_whole_percent() {
        for p in 0..=1000 {
            assert_eq!(percent(to_raw(p)), p);
        }
        assert_eq!(to_raw(100), NORM);
    }

    #[test]
    fn scaling_keeps_the_balance() {
        assert_eq!(
            scale_channels(&[NORM, NORM / 2], NORM / 2),
            vec![NORM / 2, NORM / 4]
        );
        assert_eq!(scale_channels(&[0, 0], 100), vec![100, 100]);
    }

    #[test]
    fn the_handshake_reads_devices_defaults_and_subscribes() {
        let (c, s) = pair();
        assert!(c.connected());
        let m = &c.model;
        assert_eq!(m.default_sink().map(|d| d.percent()), Some(40));
        assert_eq!(m.default_source().map(|d| d.name.as_str()), Some("mic"));
        assert!(m.sources[&2].monitor);
        let mask = s.log.iter().find_map(|c| match c {
            Command::Subscribe(m) => Some(*m),
            _ => None,
        });
        assert_eq!(
            mask,
            Some(
                SubscriptionMask::SINK
                    | SubscriptionMask::SOURCE
                    | SubscriptionMask::SERVER
                    | SubscriptionMask::SOURCE_OUTPUT
            ),
            "no application playback streams while the popup is closed"
        );
        assert_eq!(
            s.count(0, |c| matches!(c, Command::GetSinkInputInfoList)),
            0
        );
    }

    #[test]
    fn a_burst_of_events_costs_one_fetch_per_object_and_one_message() {
        let (mut c, mut s) = pair();
        let calls = Rc::new(Cell::new(0));
        let k = calls.clone();
        c.on_change(move || k.set(k.get() + 1));
        let from = s.log.len();
        s.sinks[0].cvolume = {
            let mut v = ChannelVolume::empty();
            v.push(Volume::from_u32_clamped(to_raw(70)));
            v.push(Volume::from_u32_clamped(to_raw(70)));
            v
        };
        s.events(&[
            (F::Sink, T::Changed, 0),
            (F::Sink, T::Changed, 0),
            (F::Sink, T::Changed, 0),
        ]);
        c.dispatch(POLLIN);
        pump(&mut c, &mut s);
        assert_eq!(s.count(from, |c| matches!(c, Command::GetSinkInfo(_))), 1);
        assert_eq!(c.model.default_sink().unwrap().percent(), 70);
        assert_eq!(calls.get(), 1, "one message to the item for the burst");
    }

    #[test]
    fn a_drag_sends_one_command_per_round_trip_and_ends_on_the_last_value() {
        let (mut c, mut s) = pair();
        s.ack_volumes = false;
        let from = s.log.len();
        for p in 1..=100 {
            c.set_volume(Target::Sink(0), vec![to_raw(p); 2]);
            c.prepare();
            s.serve();
            c.dispatch(POLLIN);
        }
        let sets = |s: &Server| s.count(from, |c| matches!(c, Command::SetSinkVolume(_)));
        assert_eq!(sets(&s), 1, "the rest wait in the mailbox");
        assert_eq!(
            c.model.sinks[&0].percent(),
            100,
            "the popup shows the drag at once"
        );
        s.release();
        c.dispatch(POLLIN);
        pump(&mut c, &mut s);
        s.release();
        c.dispatch(POLLIN);
        pump(&mut c, &mut s);
        assert_eq!(sets(&s), 2, "then only the newest value goes");
        assert_eq!(percent(s.sinks[0].cvolume.channels()[0].as_u32()), 100);
    }

    #[test]
    fn streams_are_followed_only_while_the_popup_is_open() {
        let (mut c, mut s) = pair();
        s.inputs = vec![pa::SinkInputInfo {
            index: 9,
            sink_index: 0,
            name: c"song".into(),
            has_volume: true,
            volume_writable: true,
            ..Default::default()
        }];
        c.set_streams(true);
        pump(&mut c, &mut s);
        assert_eq!(c.model.sink_inputs.len(), 1);
        assert!(
            matches!(s.log.iter().rev().find(|c| matches!(c, Command::Subscribe(_))),
            Some(Command::Subscribe(m)) if m.contains(SubscriptionMask::SINK_INPUT))
        );
        c.set_streams(false);
        pump(&mut c, &mut s);
        assert!(c.model.sink_inputs.is_empty());
        assert!(
            matches!(s.log.iter().rev().find(|c| matches!(c, Command::Subscribe(_))),
            Some(Command::Subscribe(m)) if !m.contains(SubscriptionMask::SINK_INPUT))
        );
    }

    #[test]
    fn a_server_that_goes_away_empties_the_model() {
        let (mut c, s) = pair();
        drop(s);
        c.dispatch(POLLHUP);
        assert!(!c.model.connected);
        assert!(c.model.sinks.is_empty());
    }
}

#[cfg(test)]
mod live {
    use super::*;

    /// Against the real pipewire-pulse, read-only: handshake, lists and the
    /// subscription, then 6 s of listening. Sends no command that changes
    /// anything. `cargo test -p caelum-shell live_read_only -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn live_read_only() {
        let mut c = Client::new(None);
        let path = socket_path().expect("a PulseAudio socket");
        c.attach(UnixStream::connect(path).unwrap()).unwrap();
        let start = Instant::now();
        let mut wakeups = 0;
        let mut settled = None;
        while start.elapsed() < Duration::from_secs(6) {
            if settled.is_none() && start.elapsed() > Duration::from_secs(1) {
                settled = Some((c.sent, wakeups));
            }
            let (fd, _) = c.prepare();
            let mut fds = [fd.unwrap()];
            if wisp_poll(&mut fds, 100) > 0 {
                wakeups += 1;
                c.dispatch(fds[0].revents);
            }
        }
        let (sent1, wake1) = settled.unwrap();
        println!(
            "after the first second, 5 s: {} wakeups, {} fetches",
            wakeups - wake1,
            c.sent - sent1
        );
        let m = &c.model;
        println!(
            "default sink: {:?}",
            m.default_sink()
                .map(|d| (&d.description, d.percent(), d.muted))
        );
        println!(
            "default source: {:?}",
            m.default_source()
                .map(|d| (&d.description, d.percent(), d.muted))
        );
        println!(
            "sinks {} sources {} recording {}",
            m.sinks.len(),
            m.sources.len(),
            m.source_outputs.len()
        );
        println!("commands sent {}, socket wakeups in 6 s: {wakeups}", c.sent);
        assert!(c.connected());
    }

    fn wisp_poll(fds: &mut [PollFd], ms: i32) -> i32 {
        unsafe extern "C" {
            fn poll(fds: *mut PollFd, n: u64, timeout: i32) -> i32;
        }
        // SAFETY: PollFd is wisp's #[repr(C)] mirror of struct pollfd and
        // the slice outlives the call.
        unsafe { poll(fds.as_mut_ptr(), fds.len() as u64, ms) }
    }
}

#[cfg(test)]
mod sample_tests {
    use super::fake::*;
    use super::*;
    use std::cell::Cell;

    fn pcm(bytes: usize) -> Pcm {
        Pcm {
            rate: 48000,
            channels: 2,
            data: (0..bytes).map(|i| i as u8).collect(),
        }
    }

    fn props(role: &CStr) -> Props {
        let mut p = Props::new();
        p.set(Prop::MediaRole, role);
        p.set(Prop::MediaName, c"audio-volume-change");
        p
    }

    /// Like `pump`, for transfers larger than the socket buffer.
    fn drain(c: &mut Client, s: &mut Server) {
        for _ in 0..1000 {
            c.prepare();
            let a = s.serve();
            c.dispatch(POLLIN);
            c.prepare();
            if a + s.serve() == 0 {
                c.dispatch(POLLIN);
                return;
            }
            c.dispatch(POLLIN);
        }
        panic!("no end");
    }

    fn plays(s: &Server, from: usize) -> usize {
        s.count(from, |c| matches!(c, Command::PlaySample(_)))
    }

    fn uploads(s: &Server, from: usize) -> usize {
        s.count(from, |c| matches!(c, Command::CreateUploadStream(_)))
    }

    #[test]
    fn a_sample_is_uploaded_once_and_then_played_by_name() {
        let (mut c, mut s) = pair();
        let from = s.log.len();
        let loads = Cell::new(0);
        let p = props(c"alert");
        let key = c"caelum:alert:/x/audio-volume-change.oga";
        let load = || {
            loads.set(loads.get() + 1);
            Some(pcm(57_744))
        };
        // Two plays before the upload channel is open: both wait for it.
        c.play_sample(Sample { key, props: &p }, Some(0), load);
        c.play_sample(Sample { key, props: &p }, Some(0), || unreachable!());
        drain(&mut c, &mut s);
        assert_eq!(loads.get(), 1);
        assert_eq!((uploads(&s, from), plays(&s, from)), (1, 2));
        let (sp, data) = &s.samples[key];
        assert_eq!(data.len(), 57_744);
        assert_eq!(data[1000], (1000 % 256) as u8);
        assert_eq!(sp.get(Prop::MediaRole), Some(&b"alert\0"[..]));
        assert_eq!(sp.get(Prop::EventId), Some(key.to_bytes_with_nul()));
        // Later plays: one command each, with the same properties.
        let from = s.log.len();
        c.play_sample(Sample { key, props: &p }, None, || unreachable!());
        pump(&mut c, &mut s);
        assert_eq!(s.log.len() - from, 1);
        let Command::PlaySample(play) = &s.log[from] else {
            panic!()
        };
        assert_eq!(
            (play.sink_index, play.volume, play.name.as_c_str()),
            (None, NORM, key)
        );
        assert_eq!(play.props.get(Prop::MediaRole), Some(&b"alert\0"[..]));
        assert_eq!(c.cached_bytes(), 57_744);
    }

    #[test]
    fn the_least_recently_played_sample_leaves_first() {
        let (mut c, mut s) = pair();
        let p = props(c"event");
        let size = 700_000;
        let keys = [c"caelum:event:a", c"caelum:event:b", c"caelum:event:c"];
        c.play_sample(
            Sample {
                key: keys[0],
                props: &p,
            },
            None,
            || Some(pcm(size)),
        );
        drain(&mut c, &mut s);
        c.play_sample(
            Sample {
                key: keys[1],
                props: &p,
            },
            None,
            || Some(pcm(size)),
        );
        drain(&mut c, &mut s);
        // `a` again: now `b` is the oldest.
        c.play_sample(
            Sample {
                key: keys[0],
                props: &p,
            },
            None,
            || unreachable!(),
        );
        c.play_sample(
            Sample {
                key: keys[2],
                props: &p,
            },
            None,
            || Some(pcm(size)),
        );
        drain(&mut c, &mut s);
        let names: Vec<_> = s.samples.keys().map(|k| k.as_c_str()).collect();
        assert_eq!(names, vec![keys[0], keys[2]]);
        assert_eq!(c.cached_bytes(), 2 * size);
        assert!(c.cached_bytes() <= SAMPLE_BUDGET);
        // `b` comes back with a new upload.
        let from = s.log.len();
        c.play_sample(
            Sample {
                key: keys[1],
                props: &p,
            },
            None,
            || Some(pcm(size)),
        );
        drain(&mut c, &mut s);
        assert_eq!(uploads(&s, from), 1);
        assert_eq!(s.samples.len(), 2);
    }

    #[test]
    fn a_sound_over_the_budget_is_played_then_removed() {
        let (mut c, mut s) = pair();
        let p = props(c"event");
        let key = c"caelum:event:/long.oga";
        let from = s.log.len();
        c.play_sample(Sample { key, props: &p }, None, || {
            Some(pcm(SAMPLE_BUDGET + 4))
        });
        drain(&mut c, &mut s);
        let kinds: Vec<_> = s.log[from..]
            .iter()
            .map(|c| match c {
                Command::CreateUploadStream(_) => "create",
                Command::FinishUploadStream(_) => "finish",
                Command::PlaySample(_) => "play",
                Command::RemoveSample(_) => "remove",
                _ => "other",
            })
            .collect();
        assert_eq!(kinds, ["create", "finish", "play", "remove"]);
        assert_eq!((c.cached_bytes(), s.samples.len()), (0, 0));
    }

    #[test]
    fn a_play_the_server_refuses_forgets_the_sample() {
        let (mut c, mut s) = pair();
        let p = props(c"event");
        let key = c"caelum:event:x";
        c.play_sample(Sample { key, props: &p }, None, || Some(pcm(400)));
        drain(&mut c, &mut s);
        // Someone removes it from the server; the next play fails, and the
        // one after uploads it again.
        s.samples.clear();
        c.play_sample(Sample { key, props: &p }, None, || unreachable!());
        pump(&mut c, &mut s);
        assert_eq!(c.cached_bytes(), 0);
        let from = s.log.len();
        c.play_sample(Sample { key, props: &p }, None, || Some(pcm(400)));
        drain(&mut c, &mut s);
        assert_eq!((uploads(&s, from), plays(&s, from)), (1, 1));
    }

    #[test]
    fn nothing_plays_while_disconnected() {
        let mut c = Client::new(Some(PathBuf::from("/nonexistent/pulse/native")));
        let p = props(c"event");
        c.play_sample(
            Sample {
                key: c"k",
                props: &p,
            },
            None,
            || unreachable!(),
        );
        assert_eq!((c.sent, c.cached_bytes()), (0, 0));
    }

    fn entry(name: &CStr, volumes: Vec<u32>, mute: bool) -> RestoreEntry {
        RestoreEntry {
            name: name.to_owned(),
            map: (1..=volumes.len() as u8).collect(),
            volumes,
            device: None,
            mute,
        }
    }

    fn mute(c: &mut Client, s: &mut Server, name: &CStr, on: bool) -> Restore {
        let got = Rc::new(Cell::new(None));
        let g = got.clone();
        assert!(c.restore_mute(name, on, move |r| g.set(Some(r))));
        pump(c, s);
        for job in c.take_jobs() {
            job();
        }
        got.get().unwrap()
    }

    #[test]
    fn stream_restore_mute_keeps_the_volume_and_says_what_it_did() {
        let (mut c, mut s) = pair();
        let ev = c"sink-input-by-media-role:event";
        s.restore = vec![
            entry(c"sink-input-by-media-role:music", vec![NORM], false),
            entry(ev, vec![NORM / 2, NORM / 3], false),
        ];
        assert_eq!(mute(&mut c, &mut s, ev, true), Restore::Changed);
        let e = s.restore.iter().find(|e| e.name.as_c_str() == ev).unwrap();
        assert_eq!(
            (e.mute, e.volumes.clone(), e.map.clone()),
            (true, vec![NORM / 2, NORM / 3], vec![1, 2])
        );
        assert_eq!(mute(&mut c, &mut s, ev, true), Restore::Already);
        assert_eq!(mute(&mut c, &mut s, ev, false), Restore::Changed);
        assert!(
            !s.restore
                .iter()
                .find(|e| e.name.as_c_str() == ev)
                .unwrap()
                .mute
        );
        assert_eq!(s.ext, [EXT_READ, EXT_WRITE, EXT_READ, EXT_READ, EXT_WRITE]);
    }

    #[test]
    fn stream_restore_entries_without_volumes_or_missing() {
        let (mut c, mut s) = pair();
        let ev = c"sink-input-by-media-role:event";
        // Unmuting what isn't there: nothing to do.
        assert_eq!(mute(&mut c, &mut s, ev, false), Restore::Already);
        // Muting creates it at full volume, mono (as plasma-pa does).
        assert_eq!(mute(&mut c, &mut s, ev, true), Restore::Changed);
        assert_eq!(
            s.restore,
            vec![RestoreEntry {
                mute: true,
                map: vec![CHANNEL_MONO],
                ..entry(ev, vec![NORM], true)
            }]
        );
        // pipewire-pulse lists an entry without volumes as a cvolume of no
        // channels, which it then refuses in a WRITE.
        s.restore = vec![RestoreEntry {
            map: vec![],
            ..entry(ev, vec![], false)
        }];
        assert_eq!(mute(&mut c, &mut s, ev, true), Restore::Changed);
        assert_eq!(s.restore[0].volumes, vec![NORM]);
    }

    #[test]
    fn ready_and_failures_arrive_as_jobs() {
        let (a, b) = UnixStream::pair().unwrap();
        let mut c = Client::new(None);
        let ready = Rc::new(Cell::new(0));
        let r = ready.clone();
        c.on_ready(move || r.set(r.get() + 1));
        c.attach(a).unwrap();
        let mut s = Server::new(b);
        pump(&mut c, &mut s);
        assert_eq!(ready.get(), 0, "jobs wait for the owner");
        for job in c.take_jobs() {
            job();
        }
        assert_eq!(ready.get(), 1);
        let got = Rc::new(Cell::new(None));
        let g = got.clone();
        assert!(c.restore_mute(c"x", true, move |r| g.set(Some(r))));
        drop(s);
        c.prepare();
        c.dispatch(POLLIN | POLLHUP);
        for job in c.take_jobs() {
            job();
        }
        assert_eq!(got.get(), Some(Restore::Failed));
        assert!(!c.restore_mute(c"x", true, |_| unreachable!()));
    }
}
