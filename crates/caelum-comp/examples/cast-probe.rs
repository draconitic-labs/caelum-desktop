//! `cast-probe`: a PipeWire screen-cast consumer that prints what each
//! buffer carries, the pointer metadata included (no installed tool shows
//! `SPA_META_Cursor`). Not shipped; run it against a private PipeWire
//! (`PIPEWIRE_REMOTE`), never the session's.
//!
//! ```text
//! cast-probe NODE FRAMES OUT_PREFIX
//! ```
//!
//! Links itself to node NODE (there is no session manager on a private
//! daemon), asks for shm BGRx/BGRA with header, damage and cursor metas,
//! and prints per buffer `<ms> seq=S damage=N cursor=ID@X,Y hot=HX,HY
//! bitmap=WxH px=B,G,R` (`px`: the frame's pixel under the pointer). The
//! first and last frames with pixels go to OUT_PREFIX-first.ppm and
//! OUT_PREFIX-last.ppm, each pointer bitmap (over grey) to
//! OUT_PREFIX-cursor-SEQ.ppm. Exits after FRAMES buffers or 15 s.

use std::time::{Duration, Instant};

use pipewire as pw;
use pw::spa::pod::{ChoiceValue, Object, Property, PropertyFlags, Value};
use pw::spa::sys as s;
use pw::spa::utils::{Choice, ChoiceEnum, ChoiceFlags, Fraction, Id, Rectangle};

fn prop(key: u32, value: Value) -> Property {
    Property {
        key,
        flags: PropertyFlags::empty(),
        value,
    }
}

fn pod(o: Object) -> Vec<u8> {
    pw::spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &Value::Object(o),
    )
    .unwrap()
    .0
    .into_inner()
}

fn formats() -> Vec<Vec<u8>> {
    [s::SPA_VIDEO_FORMAT_BGRx, s::SPA_VIDEO_FORMAT_BGRA]
        .iter()
        .map(|&f| {
            pod(Object {
                type_: s::SPA_TYPE_OBJECT_Format,
                id: s::SPA_PARAM_EnumFormat,
                properties: vec![
                    prop(
                        s::SPA_FORMAT_mediaType,
                        Value::Id(Id(s::SPA_MEDIA_TYPE_video)),
                    ),
                    prop(
                        s::SPA_FORMAT_mediaSubtype,
                        Value::Id(Id(s::SPA_MEDIA_SUBTYPE_raw)),
                    ),
                    prop(s::SPA_FORMAT_VIDEO_format, Value::Id(Id(f))),
                    prop(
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
                    ),
                    prop(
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
                    ),
                ],
            })
        })
        .collect()
}

fn buffer_params() -> Vec<Vec<u8>> {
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
    let cursor = (std::mem::size_of::<s::spa_meta_cursor>()
        + std::mem::size_of::<s::spa_meta_bitmap>()
        + 256 * 256 * 4) as i32;
    vec![
        pod(Object {
            type_: s::SPA_TYPE_OBJECT_ParamBuffers,
            id: s::SPA_PARAM_Buffers,
            properties: vec![prop(
                s::SPA_PARAM_BUFFERS_dataType,
                Value::Int(1 << s::SPA_DATA_MemFd),
            )],
        }),
        meta(
            s::SPA_META_Header,
            std::mem::size_of::<s::spa_meta_header>() as i32,
        ),
        meta(
            s::SPA_META_VideoDamage,
            16 * std::mem::size_of::<s::spa_meta_region>() as i32,
        ),
        meta(s::SPA_META_Cursor, cursor),
    ]
}

struct Frame {
    w: u32,
    h: u32,
    stride: usize,
    bytes: Vec<u8>,
}

fn write_ppm(path: &str, f: &Frame) {
    let mut out = format!("P6\n{} {}\n255\n", f.w, f.h).into_bytes();
    for y in 0..f.h as usize {
        for x in 0..f.w as usize {
            let p = y * f.stride + x * 4;
            out.extend_from_slice(&[f.bytes[p + 2], f.bytes[p + 1], f.bytes[p]]);
        }
    }
    std::fs::write(path, out).unwrap();
}

/// Prints one buffer; returns its pixels when it has any.
///
/// # Safety
/// `buf` was just dequeued from the stream.
unsafe fn inspect(
    start: Instant,
    buf: *mut pw::sys::pw_buffer,
    size: (u32, u32),
    prefix: &str,
) -> Option<Frame> {
    // SAFETY: per the caller.
    unsafe {
        let sb = &*(*buf).buffer;
        let metas = std::slice::from_raw_parts(sb.metas, sb.n_metas as usize);
        let mut line = format!("{}", start.elapsed().as_millis());
        let mut pointer = None;
        let mut seq = 0;
        for m in metas {
            if m.type_ == s::SPA_META_Header {
                let h = m.data.cast::<s::spa_meta_header>().read_unaligned();
                seq = h.seq;
                line += &format!(" seq={} flags={:#x}", h.seq, h.flags);
            }
            if m.type_ == s::SPA_META_VideoDamage {
                let n = m.size as usize / std::mem::size_of::<s::spa_meta_region>();
                let count = (0..n)
                    .take_while(|&i| {
                        let r = m.data.cast::<s::spa_meta_region>().add(i).read_unaligned();
                        r.region.size.width != 0 && r.region.size.height != 0
                    })
                    .count();
                line += &format!(" damage={count}");
            }
            if m.type_ == s::SPA_META_Cursor {
                let c = m.data.cast::<s::spa_meta_cursor>().read_unaligned();
                line += &format!(
                    " cursor={}@{},{} hot={},{}",
                    c.id, c.position.x, c.position.y, c.hotspot.x, c.hotspot.y
                );
                if c.id != 0 {
                    pointer = Some((c.position.x, c.position.y));
                }
                if c.bitmap_offset != 0 {
                    let base = m.data.cast::<u8>().add(c.bitmap_offset as usize);
                    let b = base.cast::<s::spa_meta_bitmap>().read_unaligned();
                    line += &format!(
                        " bitmap={}x{} fmt={}",
                        b.size.width, b.size.height, b.format
                    );
                    let (w, h) = (b.size.width as usize, b.size.height as usize);
                    let px = std::slice::from_raw_parts(
                        base.add(b.offset as usize),
                        b.stride as usize * h,
                    );
                    // Premultiplied BGRA over mid grey.
                    let mut out = format!("P6\n{w} {h}\n255\n").into_bytes();
                    for y in 0..h {
                        for x in 0..w {
                            let p = y * b.stride as usize + x * 4;
                            let a = u32::from(px[p + 3]);
                            for c in [2, 1, 0] {
                                let v = u32::from(px[p + c]) + 128 * (255 - a) / 255;
                                out.push(v.min(255) as u8);
                            }
                        }
                    }
                    std::fs::write(format!("{prefix}-cursor-{seq}.ppm"), out).unwrap();
                }
            }
        }
        let d = &*sb.datas;
        let chunk = &*d.chunk;
        let mut frame = None;
        if chunk.size > 0 && d.type_ == s::SPA_DATA_MemFd {
            let stride = chunk.stride as usize;
            let len = d.maxsize as usize;
            let map = libc::mmap(
                std::ptr::null_mut(),
                len + d.mapoffset as usize,
                libc::PROT_READ,
                libc::MAP_SHARED,
                d.fd as i32,
                0,
            );
            if map != libc::MAP_FAILED {
                let base = map
                    .cast::<u8>()
                    .add(d.mapoffset as usize + chunk.offset as usize);
                let n = (stride * size.1 as usize).min(len);
                let bytes = std::slice::from_raw_parts(base, n).to_vec();
                libc::munmap(map, len + d.mapoffset as usize);
                if let Some((x, y)) = pointer
                    && x >= 0
                    && y >= 0
                    && (x as u32) < size.0
                    && (y as u32) < size.1
                {
                    let p = y as usize * stride + x as usize * 4;
                    line += &format!(" px={},{},{}", bytes[p], bytes[p + 1], bytes[p + 2]);
                }
                frame = Some(Frame {
                    w: size.0,
                    h: size.1,
                    stride,
                    bytes,
                });
            }
        } else {
            line += " (no pixels)";
        }
        println!("{line}");
        frame
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() != 3 {
        eprintln!("usage: cast-probe NODE FRAMES OUT_PREFIX");
        std::process::exit(2);
    }
    let node: u32 = args[0].parse().expect("NODE");
    let frames: usize = args[1].parse().expect("FRAMES");
    let prefix = args[2].clone();
    let start = Instant::now();
    pw::init();
    let ml = pw::main_loop::MainLoopRc::new(None).unwrap();
    let ctx = pw::context::ContextRc::new(&ml, None).unwrap();
    let core = ctx
        .connect_rc(None)
        .expect("PipeWire (set PIPEWIRE_REMOTE)");
    let stream = pw::stream::StreamRc::new(
        core.clone(),
        "caelum-cast-probe",
        pw::properties::properties! { "media.type" => "Video", "media.category" => "Capture", "media.role" => "Screen" },
    )
    .unwrap();
    let size = std::rc::Rc::new(std::cell::Cell::new((0u32, 0u32)));
    let got = std::rc::Rc::new(std::cell::RefCell::new((
        0usize,
        None::<Frame>,
        None::<Frame>,
    )));
    let (size2, got2) = (size.clone(), got.clone());
    let prefix2 = prefix.clone();
    let _listener = stream
        .add_local_listener_with_user_data(())
        .param_changed(move |stream, _, id, p| {
            if id != s::SPA_PARAM_Format {
                return;
            }
            let Some(p) = p else { return };
            let mut info = pw::spa::param::video::VideoInfoRaw::new();
            if info.parse(p).is_ok() {
                let sz = info.size();
                size2.set((sz.width, sz.height));
                println!(
                    "{} format {:?} {}x{}",
                    start.elapsed().as_millis(),
                    info.format(),
                    sz.width,
                    sz.height
                );
            }
            let params = buffer_params();
            let mut pods: Vec<&pw::spa::pod::Pod> = params
                .iter()
                .map(|b| pw::spa::pod::Pod::from_bytes(b).unwrap())
                .collect();
            stream.update_params(&mut pods).unwrap();
        })
        .process(move |stream, _| {
            // SAFETY: dequeue and give back the buffer within the callback.
            unsafe {
                let buf = stream.dequeue_raw_buffer();
                if !buf.is_null() {
                    let f = inspect(start, buf, size.get(), &prefix2);
                    stream.queue_raw_buffer(buf);
                    let mut g = got2.borrow_mut();
                    g.0 += 1;
                    if let Some(f) = f {
                        if g.1.is_none() {
                            g.1 = Some(f);
                        } else {
                            g.2 = Some(f);
                        }
                    }
                }
            }
        })
        .register()
        .unwrap();
    let params = formats();
    let mut pods: Vec<&pw::spa::pod::Pod> = params
        .iter()
        .map(|b| pw::spa::pod::Pod::from_bytes(b).unwrap())
        .collect();
    stream
        .connect(
            pw::spa::utils::Direction::Input,
            None,
            pw::stream::StreamFlags::MAP_BUFFERS,
            &mut pods,
        )
        .unwrap();
    let mut link: Option<pw::link::Link> = None;
    let deadline = start + Duration::from_secs(15);
    while Instant::now() < deadline && got.borrow().0 < frames {
        ml.loop_()
            .iterate(pw::loop_::Timeout::Finite(Duration::from_millis(5)));
        if link.is_none()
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
    let g = got.borrow();
    println!("{} buffers {}", start.elapsed().as_millis(), g.0);
    if let Some(f) = &g.1 {
        write_ppm(&format!("{prefix}-first.ppm"), f);
    }
    if let Some(f) = &g.2 {
        write_ppm(&format!("{prefix}-last.ppm"), f);
    }
    drop(link);
    let _ = stream.disconnect();
}
