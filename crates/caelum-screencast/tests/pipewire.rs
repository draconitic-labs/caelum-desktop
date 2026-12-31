//! Casts against a private PipeWire daemon, with a consumer in this process.
//!
//! The daemon runs from a minimal config in a scratch directory: its own
//! socket, no D-Bus, no session manager, no devices. The consumer is an
//! input stream on another thread, linked to the cast by hand through the
//! link factory (as a session manager would). Nothing touches the session's
//! PipeWire.

use caelum_screencast::format::{MOD_LINEAR, XRGB8888};
use caelum_screencast::{
    Allocator, CastEvent, Casts, Dmabuf, Format, NoDmabuf, Plane, Rect, StreamSpec, Target,
};
use pipewire as pw;
use pw::spa::pod::{ChoiceValue, Object, Property, PropertyFlags, Value};
use pw::spa::sys as s;
use pw::spa::utils::{Choice, ChoiceEnum, ChoiceFlags, Fraction, Id, Rectangle};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

const W: u32 = 64;
const H: u32 = 48;

struct Daemon {
    child: Child,
    dir: PathBuf,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        // The directory is this test's own (named by its pid).
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn start_daemon(dir: &PathBuf) -> Daemon {
    std::fs::create_dir_all(dir).unwrap();
    let conf = dir.join("pipewire.conf");
    std::fs::write(
        &conf,
        r#"context.properties = {
    core.daemon = true
    core.name = caelum-test-pw
    support.dbus = false
    mem.allow-mlock = false
    link.max-buffers = 16
}
context.spa-libs = {
    support.* = support/libspa-support
}
context.modules = [
    { name = libpipewire-module-protocol-native }
    { name = libpipewire-module-access }
    { name = libpipewire-module-metadata }
    { name = libpipewire-module-client-node }
    { name = libpipewire-module-adapter }
    { name = libpipewire-module-link-factory }
]
"#,
    )
    .unwrap();
    let child = Command::new("pipewire")
        .arg("-c")
        .arg(&conf)
        .env_clear()
        .env("HOME", std::env::var("HOME").unwrap())
        .env("PATH", "/usr/bin:/bin")
        .env("XDG_RUNTIME_DIR", dir)
        .env("PIPEWIRE_RUNTIME_DIR", dir)
        .env("XDG_CONFIG_HOME", dir.join("config"))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("pipewire");
    let sock = dir.join("caelum-test-pw");
    let deadline = Instant::now() + Duration::from_secs(5);
    while !sock.exists() {
        assert!(
            Instant::now() < deadline,
            "the private daemon did not start"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    Daemon { child, dir: dir.clone() }
}

/// What the consumer saw of one frame.
#[derive(Debug, Clone)]
struct Seen {
    data_type: u32,
    seq: u64,
    damage: Vec<Rect>,
    /// The first byte (blue) of pixels (0,0) and (40,30).
    samples: [u8; 2],
    corrupted: bool,
}

enum ToConsumer {
    Link(u32),
    Quit,
}

fn prop(key: u32, value: Value) -> Property {
    Property {
        key,
        flags: PropertyFlags::empty(),
        value,
    }
}

fn pod(obj: Object) -> Vec<u8> {
    caelum_screencast::format::to_bytes(obj)
}

/// The consumer's offer: BGRx at any size, as DMA-BUF (linear) and as shared memory.
fn consumer_formats(dmabuf: bool) -> Vec<Vec<u8>> {
    let base = |with_mod: bool| {
        let mut props = vec![
            prop(
                s::SPA_FORMAT_mediaType,
                Value::Id(Id(s::SPA_MEDIA_TYPE_video)),
            ),
            prop(
                s::SPA_FORMAT_mediaSubtype,
                Value::Id(Id(s::SPA_MEDIA_SUBTYPE_raw)),
            ),
            prop(
                s::SPA_FORMAT_VIDEO_format,
                Value::Id(Id(s::SPA_VIDEO_FORMAT_BGRx)),
            ),
        ];
        if with_mod {
            props.push(Property {
                key: s::SPA_FORMAT_VIDEO_modifier,
                flags: PropertyFlags::MANDATORY | PropertyFlags::DONT_FIXATE,
                value: Value::Choice(ChoiceValue::Long(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Enum {
                        default: MOD_LINEAR as i64,
                        alternatives: vec![MOD_LINEAR as i64],
                    },
                ))),
            });
        }
        props.push(prop(
            s::SPA_FORMAT_VIDEO_size,
            Value::Choice(ChoiceValue::Rectangle(Choice(
                ChoiceFlags::empty(),
                ChoiceEnum::Range {
                    default: Rectangle {
                        width: 320,
                        height: 240,
                    },
                    min: Rectangle {
                        width: 1,
                        height: 1,
                    },
                    max: Rectangle {
                        width: 8192,
                        height: 8192,
                    },
                },
            ))),
        ));
        props.push(prop(
            s::SPA_FORMAT_VIDEO_framerate,
            Value::Choice(ChoiceValue::Fraction(Choice(
                ChoiceFlags::empty(),
                ChoiceEnum::Range {
                    default: Fraction { num: 0, denom: 1 },
                    min: Fraction { num: 0, denom: 1 },
                    max: Fraction {
                        num: 1000,
                        denom: 1,
                    },
                },
            ))),
        ));
        pod(Object {
            type_: s::SPA_TYPE_OBJECT_Format,
            id: s::SPA_PARAM_EnumFormat,
            properties: props,
        })
    };
    if dmabuf {
        vec![base(true), base(false)]
    } else {
        vec![base(false)]
    }
}

fn consumer_buffer_params() -> Vec<Vec<u8>> {
    let mask = (1 << s::SPA_DATA_MemFd) | (1 << s::SPA_DATA_DmaBuf);
    let flags = Value::Choice(ChoiceValue::Int(Choice(
        ChoiceFlags::empty(),
        ChoiceEnum::Flags {
            default: mask,
            flags: Vec::new(),
        },
    )));
    let meta = |t: u32, size: i32| {
        pod(Object {
            type_: s::SPA_TYPE_OBJECT_ParamMeta,
            id: s::SPA_PARAM_Meta,
            properties: vec![
                prop(s::SPA_PARAM_META_type, Value::Id(Id(t))),
                prop(s::SPA_PARAM_META_size, Value::Int(size)),
            ],
        })
    };
    vec![
        pod(Object {
            type_: s::SPA_TYPE_OBJECT_ParamBuffers,
            id: s::SPA_PARAM_Buffers,
            properties: vec![prop(s::SPA_PARAM_BUFFERS_dataType, flags)],
        }),
        meta(
            s::SPA_META_Header,
            std::mem::size_of::<s::spa_meta_header>() as i32,
        ),
        meta(
            s::SPA_META_VideoDamage,
            16 * std::mem::size_of::<s::spa_meta_region>() as i32,
        ),
    ]
}

/// Reads one received buffer.
///
/// # Safety
/// `buf` is a buffer just dequeued from the consumer stream.
unsafe fn inspect(buf: *mut pw::sys::pw_buffer) -> Seen {
    // SAFETY: per the caller.
    unsafe {
        let sb = &*(*buf).buffer;
        let d = &*sb.datas;
        let chunk = &*d.chunk;
        let stride = chunk.stride as usize;
        let len = (d.maxsize as usize).max(stride * H as usize);
        let map = libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ,
            libc::MAP_SHARED,
            d.fd as i32,
            d.mapoffset as i64,
        );
        assert_ne!(map, libc::MAP_FAILED);
        let bytes = std::slice::from_raw_parts(
            map.cast::<u8>().add(chunk.offset as usize),
            stride * H as usize,
        );
        let samples = [bytes[0], bytes[30 * stride + 40 * 4]];
        libc::munmap(map, len);
        let metas = std::slice::from_raw_parts(sb.metas, sb.n_metas as usize);
        let mut seq = 0;
        let mut corrupted = false;
        let mut damage = Vec::new();
        for m in metas {
            if m.type_ == s::SPA_META_Header {
                let h = m.data.cast::<s::spa_meta_header>().read_unaligned();
                seq = h.seq;
                corrupted = h.flags & s::SPA_META_HEADER_FLAG_CORRUPTED != 0;
            }
            if m.type_ == s::SPA_META_VideoDamage {
                let n = m.size as usize / std::mem::size_of::<s::spa_meta_region>();
                for i in 0..n {
                    let r = m
                        .data
                        .cast::<s::spa_meta_region>()
                        .add(i)
                        .read_unaligned()
                        .region;
                    if r.size.width == 0 || r.size.height == 0 {
                        break;
                    }
                    damage.push(Rect::new(
                        r.position.x,
                        r.position.y,
                        r.size.width as i32,
                        r.size.height as i32,
                    ));
                }
            }
        }
        Seen {
            data_type: d.type_,
            seq,
            damage,
            samples,
            corrupted,
        }
    }
}

fn consumer(dmabuf: bool, rx: Receiver<ToConsumer>, tx: Sender<Seen>) {
    pw::init();
    let ml = pw::main_loop::MainLoopRc::new(None).unwrap();
    let ctx = pw::context::ContextRc::new(&ml, None).unwrap();
    let core = ctx.connect_rc(None).unwrap();
    let stream = pw::stream::StreamRc::new(
        core.clone(),
        "caelum-test-consumer",
        pw::properties::properties! { "media.type" => "Video", "media.category" => "Capture", "media.role" => "Screen" },
    )
    .unwrap();
    let _listener = stream
        .add_local_listener_with_user_data(())
        .param_changed(|stream, _, id, p| {
            if id == s::SPA_PARAM_Format && p.is_some() {
                let params = consumer_buffer_params();
                let mut pods: Vec<&pw::spa::pod::Pod> = params
                    .iter()
                    .map(|b| caelum_screencast::format::as_pod(b))
                    .collect();
                stream.update_params(&mut pods).unwrap();
            }
        })
        .process(move |stream, _| {
            // SAFETY: dequeue and give back the buffer within the callback.
            unsafe {
                let buf = stream.dequeue_raw_buffer();
                if !buf.is_null() {
                    let seen = inspect(buf);
                    if std::env::var_os("CAELUM_TEST_TRACE").is_some() {
                        eprintln!("consumer got {seen:?}");
                    }
                    let _ = tx.send(seen);
                    stream.queue_raw_buffer(buf);
                }
            }
        })
        .register()
        .unwrap();
    let params = consumer_formats(dmabuf);
    let mut pods: Vec<&pw::spa::pod::Pod> = params
        .iter()
        .map(|b| caelum_screencast::format::as_pod(b))
        .collect();
    stream
        .connect(
            pw::spa::utils::Direction::Input,
            None,
            pw::stream::StreamFlags::empty(),
            &mut pods,
        )
        .unwrap();
    let mut link: Option<pw::link::Link> = None;
    let mut want: Option<u32> = None;
    loop {
        ml.loop_()
            .iterate(pw::loop_::Timeout::Finite(Duration::from_millis(5)));
        match rx.try_recv() {
            Ok(ToConsumer::Link(node)) => want = Some(node),
            Ok(ToConsumer::Quit) => break,
            Err(_) => {}
        }
        if let Some(node) = want
            && link.is_none()
            && stream.node_id() != pw::constants::ID_ANY
            && matches!(stream.state(), pw::stream::StreamState::Paused)
        {
            let props = pw::properties::properties! {
                "link.output.node" => node.to_string(),
                "link.input.node" => stream.node_id().to_string(),
                "object.linger" => "false",
            };
            link = Some(
                core.create_object::<pw::link::Link>("link-factory", &props)
                    .unwrap(),
            );
        }
    }
    drop(link);
    let _ = stream.disconnect();
}

/// A stand-in GPU allocator: "DMA-BUFs" made of memfds, linear only. Enough
/// for PipeWire, which passes the fds through without looking at them.
struct FakeGbm {
    allocations: usize,
}

impl Allocator for FakeGbm {
    type Buffer = OwnedFd;
    fn allocate(
        &mut self,
        width: u32,
        height: u32,
        fourcc: u32,
        modifiers: &[u64],
    ) -> Option<Dmabuf<OwnedFd>> {
        assert_eq!(fourcc, XRGB8888);
        if !modifiers.contains(&MOD_LINEAR) {
            return None;
        }
        self.allocations += 1;
        let stride = width * 4;
        // SAFETY: plain syscalls; the descriptor is owned right away.
        let fd = unsafe {
            let raw = libc::memfd_create(c"fake-dmabuf".as_ptr(), libc::MFD_CLOEXEC);
            assert!(raw >= 0);
            assert_eq!(libc::ftruncate(raw, (stride * height) as i64), 0);
            OwnedFd::from_raw_fd(raw)
        };
        let dup = fd.try_clone().unwrap();
        Some(Dmabuf {
            buffer: dup,
            modifier: MOD_LINEAR,
            planes: vec![Plane {
                fd,
                offset: 0,
                stride,
            }],
        })
    }
}

fn spec(formats: Vec<Format>) -> StreamSpec {
    StreamSpec {
        name: "caelum-test-cast".into(),
        width: W,
        height: H,
        max_fps: 1000,
        formats,
        cursor_metadata: false,
    }
}

/// The composed frame, as one blue value per pixel.
struct Screen(Vec<u8>);

impl Screen {
    fn at(&self, x: i32, y: i32) -> u8 {
        self.0[y as usize * W as usize + x as usize]
    }
    fn paint(&mut self, r: Rect, v: u8) {
        for y in r.y..r.y + r.h {
            for x in r.x..r.x + r.w {
                self.0[y as usize * W as usize + x as usize] = v;
            }
        }
    }
    /// Copies `rects` of the screen into a BGRx buffer: the compositor's blit.
    fn copy(&self, bytes: &mut [u8], stride: usize, rects: &[Rect]) {
        for r in rects {
            for y in r.y..r.y + r.h {
                for x in r.x..r.x + r.w {
                    let i = y as usize * stride + x as usize * 4;
                    bytes[i..i + 4].copy_from_slice(&[self.at(x, y), 0, 0, 0xff]);
                }
            }
        }
    }
}

const FRAMES: usize = 9;

/// The change made after frame `k` (1-based): alternating corners.
fn change(k: usize) -> (Rect, u8) {
    let r = if k % 2 == 1 {
        Rect::new(40, 30, 8, 8)
    } else {
        Rect::new(0, 0, 4, 4)
    };
    (r, 10 + k as u8)
}

/// Runs a cast with a consumer: the screen changes between frames, each
/// frame copies only its buffer's repair region, and the consumer must see
/// the true screen every time. Returns what the consumer saw with what it
/// should have seen.
fn run<A: Allocator<Buffer = B> + 'static, B>(
    casts: &mut Casts<A>,
    formats: Vec<Format>,
    dmabuf_consumer: bool,
    write: impl Fn(&Target<B>, &[Rect], &Screen),
) -> Vec<(Seen, [u8; 2], Vec<Rect>)> {
    let (to_c, c_rx) = channel();
    let (seen_tx, seen) = channel();
    let consumer = std::thread::spawn(move || consumer(dmabuf_consumer, c_rx, seen_tx));
    let id = casts.start(spec(formats)).unwrap();
    let mut screen = Screen(vec![1; (W * H) as usize]);
    let whole = vec![Rect::new(0, 0, W as i32, H as i32)];
    // Indexed by header sequence number - 1.
    let mut expected: Vec<([u8; 2], Vec<Rect>)> = Vec::new();
    let mut frames: Vec<Seen> = Vec::new();
    let mut repaired = 0usize;
    let deadline = Instant::now() + Duration::from_secs(10);
    while frames.last().is_none_or(|f| f.seq < FRAMES as u64) {
        assert!(
            Instant::now() < deadline,
            "the consumer saw only {frames:?}"
        );
        let mut pfd = libc::pollfd {
            fd: casts.fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd.
        unsafe { libc::poll(&mut pfd, 1, 5) };
        casts.dispatch();
        for e in casts.events() {
            match e {
                CastEvent::Ready { node_id, .. } => to_c.send(ToConsumer::Link(node_id)).unwrap(),
                CastEvent::Closed { error, .. } => panic!("cast closed: {error}"),
                _ => {}
            }
        }
        while let Ok(s) = seen.try_recv() {
            if !s.corrupted {
                frames.push(s);
            }
        }
        let now = Instant::now();
        let k = expected.len() + 1;
        // One frame in flight once past the two whole frames at the start
        // (the first of which PipeWire may swallow).
        let last_seen = frames.last().map_or(0, |f| f.seq as usize);
        if k <= FRAMES
            && (k <= 2 || last_seen + 1 >= k)
            && casts.due(id, now)
            && let Some(f) = casts.dequeue(id, now)
        {
            if f.repair.iter().map(Rect::area).sum::<i64>() < i64::from(W * H) {
                repaired += 1;
            }
            write(&f.target, &f.repair, &screen);
            let damage = if k <= 2 {
                whole.clone()
            } else {
                vec![change(k - 1).0]
            };
            expected.push(([screen.at(0, 0), screen.at(40, 30)], damage));
            casts.queue(f, None);
            let (r, v) = change(k);
            screen.paint(r, v);
            casts.damage(id, &[r]);
        }
    }
    to_c.send(ToConsumer::Quit).unwrap();
    consumer.join().unwrap();
    casts.stop(id);
    assert!(repaired > 0, "some buffer was reused and only repaired");
    assert!(
        frames.len() >= FRAMES - 1,
        "at most the first frame is lost: {frames:?}"
    );
    frames
        .into_iter()
        .map(|f| {
            let (s, d) = expected[f.seq as usize - 1].clone();
            (f, s, d)
        })
        .collect()
}

#[test]
fn casts_over_a_private_daemon() {
    // A short directory: PipeWire's socket paths (`<dir>/caelum-test-pw-manager`)
    // must fit in 108 bytes, which a deep target directory does not.
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join(format!("caelum-sc-test-{}", std::process::id()));
    let _daemon = start_daemon(&dir);
    // SAFETY: the only test in this binary; set before any PipeWire thread starts.
    unsafe {
        std::env::set_var("PIPEWIRE_RUNTIME_DIR", &dir);
        std::env::set_var("PIPEWIRE_REMOTE", "caelum-test-pw");
    }

    // Shared memory.
    let mut casts = Casts::new(NoDmabuf).unwrap();
    let frames = run(
        &mut casts,
        vec![Format {
            fourcc: XRGB8888,
            modifiers: vec![],
        }],
        false,
        |t, repair, screen| match t {
            Target::Shm { memory, stride } => {
                screen.copy(memory.borrow_mut().bytes(), *stride as usize, repair)
            }
            Target::Dmabuf(_) => unreachable!(),
        },
    );
    check(&frames, s::SPA_DATA_MemFd);
    drop(casts);

    // DMA-BUF, with modifier fixation through the allocator.
    let mut casts = Casts::new(FakeGbm { allocations: 0 }).unwrap();
    let frames = run(
        &mut casts,
        vec![Format {
            fourcc: XRGB8888,
            modifiers: vec![MOD_LINEAR],
        }],
        true,
        |t, repair, screen| match t {
            Target::Dmabuf(fd) => {
                let len = (W * 4 * H) as usize;
                // SAFETY: mapping the whole fake buffer to write it.
                unsafe {
                    let p = libc::mmap(
                        std::ptr::null_mut(),
                        len,
                        libc::PROT_READ | libc::PROT_WRITE,
                        libc::MAP_SHARED,
                        fd.as_raw_fd(),
                        0,
                    );
                    assert_ne!(p, libc::MAP_FAILED);
                    screen.copy(
                        std::slice::from_raw_parts_mut(p.cast(), len),
                        (W * 4) as usize,
                        repair,
                    );
                    libc::munmap(p, len);
                }
            }
            Target::Shm { .. } => panic!("the consumer offered DMA-BUF"),
        },
    );
    check(&frames, s::SPA_DATA_DmaBuf);
}

fn check(frames: &[(Seen, [u8; 2], Vec<Rect>)], data_type: u32) {
    for (i, (seen, samples, damage)) in frames.iter().enumerate() {
        assert_eq!(seen.data_type, data_type, "frame {i}");
        assert_eq!(
            &seen.samples, samples,
            "frame {i} shows the screen as it was: {frames:?}"
        );
        assert_eq!(&seen.damage, damage, "frame {i} reports what changed");
    }
    assert!(frames.windows(2).all(|w| w[1].0.seq > w[0].0.seq));
}
