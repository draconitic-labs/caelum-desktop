//! Deskloop's triple frame mailbox, read in place.
//!
//! The renderer (`~/deskloop-next/src/FrameMailbox.hpp`) writes frames
//! into three slots of a shared file and publishes one at a time. Caelum
//! never reads the pixels: it hands the file to the compositor as a
//! `wl_shm` pool and attaches the published slot. It maps only the header
//! page, for the published index, the frame numbers and the slot mutexes.
//!
//! A slot is *held* (its robust, process-shared mutex locked) from the
//! moment it is attached until the compositor releases its buffer. The
//! renderer only `trylock`s, so it skips a held slot and never blocks;
//! with one slot held it always has another (`one_held_leaves_a_slot`).

use std::fs::File;
use std::io;
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};

/// `'DLP2'`.
pub const MAGIC: u32 = 0x444c_5032;
/// Pixels start one page in.
pub const HEADER: u64 = 4096;
/// The renderer refuses frames larger than this on either side.
const MAX_SIDE: u32 = 8192;
const PUBLISHED: usize = 16;
const SLOTS: usize = 24;
/// `pthread_mutex_t` (40 bytes on x86_64 glibc) then the frame number.
const SLOT_SIZE: usize = 48;
const FRAME: usize = 40;

unsafe extern "C" {
    // In glibc, but not declared by the libc crate for Linux.
    fn pthread_mutex_consistent(m: *mut libc::pthread_mutex_t) -> libc::c_int;
}

/// One open mailbox: its file, the mapped header and the slots Caelum holds.
pub struct Mailbox {
    file: File,
    header: NonNull<u8>,
    pub width: u32,
    pub height: u32,
    /// Bytes per slot (`width * height * 4`).
    pub bytes: u32,
    /// The whole file: the size of the `wl_shm` pool.
    pub len: u64,
    held: [bool; 3],
}

impl Mailbox {
    /// Opens the mailbox at `path` with Deskloop's own checks: a regular
    /// file of this user, a known magic, sane dimensions and exactly the
    /// length three slots need.
    pub fn open(path: &Path) -> io::Result<Mailbox> {
        let bad = |what: &str| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{}: {what}", path.display()),
            )
        };
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
            .open(path)?;
        let meta = file.metadata()?;
        // SAFETY: getuid has no preconditions.
        if !meta.is_file() || meta.uid() != unsafe { libc::getuid() } {
            return Err(bad("not a regular file of this user"));
        }
        let len = meta.len();
        if !(HEADER..=1 << 30).contains(&len) {
            return Err(bad("wrong size"));
        }
        // SAFETY: a fresh shared mapping of the first page of a file we hold
        // open; the result is checked before use.
        let map = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                HEADER as usize,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                std::os::fd::AsRawFd::as_raw_fd(&file),
                0,
            )
        };
        if map == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let header = NonNull::new(map.cast::<u8>()).ok_or_else(|| bad("mapped at null"))?;
        let mut m = Mailbox {
            file,
            header,
            width: 0,
            height: 0,
            bytes: 0,
            len,
            held: [false; 3],
        };
        let word = |off: usize| {
            // SAFETY: `off + 4 <= SLOTS` lies inside the mapped page and is aligned.
            unsafe { m.header.as_ptr().add(off).cast::<u32>().read_volatile() }
        };
        let (magic, width, height, bytes) = (word(0), word(4), word(8), word(12));
        if magic != MAGIC || width == 0 || height == 0 || width > MAX_SIDE || height > MAX_SIDE {
            return Err(bad("not a Deskloop mailbox"));
        }
        if u64::from(bytes) != u64::from(width) * u64::from(height) * 4
            || HEADER + 3 * u64::from(bytes) != len
        {
            return Err(bad("inconsistent header"));
        }
        (m.width, m.height, m.bytes) = (width, height, bytes);
        Ok(m)
    }

    /// The file, for `wl_shm.create_pool`.
    pub fn fd(&self) -> BorrowedFd<'_> {
        self.file.as_fd()
    }

    /// Where slot `i`'s pixels start in the file.
    pub fn offset(&self, i: usize) -> u64 {
        HEADER + i as u64 * u64::from(self.bytes)
    }

    fn mutex(&self, i: usize) -> *mut libc::pthread_mutex_t {
        // SAFETY: slot i < 3 lies inside the mapped page.
        unsafe { self.header.as_ptr().add(SLOTS + SLOT_SIZE * i).cast() }
    }

    fn frame_word(&self, i: usize) -> &AtomicU64 {
        // SAFETY: inside the mapped page, 8-aligned (24 + 48i + 40), and
        // mapped for as long as `self` lives. The renderer writes it under
        // the slot's mutex; an unlocked read is only a hint (see `hold`).
        unsafe {
            AtomicU64::from_ptr(
                self.header
                    .as_ptr()
                    .add(SLOTS + SLOT_SIZE * i + FRAME)
                    .cast(),
            )
        }
    }

    /// The published slot, if any frame has been published.
    pub fn published(&self) -> Option<usize> {
        // SAFETY: inside the mapped page, 4-aligned; the renderer stores it
        // with release order after unlocking the slot it wrote.
        let p = unsafe { AtomicI32::from_ptr(self.header.as_ptr().add(PUBLISHED).cast()) }
            .load(Ordering::Acquire);
        usize::try_from(p).ok().filter(|&p| p < 3)
    }

    /// Slot `i`'s frame number, read without its lock: a hint that saves
    /// locking when nothing is new. Frame numbers start at 1.
    pub fn frame_hint(&self, i: usize) -> u64 {
        self.frame_word(i).load(Ordering::Relaxed)
    }

    /// Locks slot `i` and returns the frame it holds. `None` if the renderer
    /// is writing it now, or if its owner died while writing (the slot is
    /// made consistent and left alone this time, as Deskloop does).
    pub fn hold(&mut self, i: usize) -> Option<u64> {
        if i >= 3 || self.held[i] {
            return None;
        }
        let m = self.mutex(i);
        // SAFETY: `m` points at a process-shared robust mutex initialized by
        // the renderer, inside our live mapping.
        match unsafe { libc::pthread_mutex_trylock(m) } {
            0 => {
                self.held[i] = true;
                Some(self.frame_hint(i))
            }
            libc::EOWNERDEAD => {
                // SAFETY: we own the mutex now (EOWNERDEAD); mark it usable
                // again and give it back.
                unsafe {
                    pthread_mutex_consistent(m);
                    libc::pthread_mutex_unlock(m);
                }
                None
            }
            _ => None,
        }
    }

    /// Unlocks slot `i` if Caelum holds it.
    pub fn release(&mut self, i: usize) {
        if i < 3 && self.held[i] {
            // SAFETY: this thread locked it in `hold`.
            unsafe { libc::pthread_mutex_unlock(self.mutex(i)) };
            self.held[i] = false;
        }
    }

    pub fn is_held(&self, i: usize) -> bool {
        i < 3 && self.held[i]
    }
}

impl Drop for Mailbox {
    fn drop(&mut self) {
        for i in 0..3 {
            self.release(i);
        }
        // SAFETY: the mapping made in `open`, unmapped once.
        unsafe { libc::munmap(self.header.as_ptr().cast(), HEADER as usize) };
    }
}

/// Deskloop's renderer side, as `FrameMailbox::create` and `publish` do
/// it: the producer double for the tests and for `examples/fake_deskloop`.
#[doc(hidden)]
pub mod fake {
    use super::*;
    use std::os::unix::fs::OpenOptionsExt;

    unsafe extern "C" {
        fn pthread_mutexattr_setrobust(
            attr: *mut libc::pthread_mutexattr_t,
            robust: libc::c_int,
        ) -> libc::c_int;
    }

    pub struct Producer {
        map: NonNull<u8>,
        len: usize,
        next: usize,
        frames: u64,
        bytes: usize,
    }

    impl Producer {
        /// Creates the mailbox file (it must not exist) with three robust,
        /// process-shared slot mutexes.
        pub fn create(path: &Path, width: u32, height: u32) -> io::Result<Producer> {
            let bytes = (width * height * 4) as usize;
            let len = HEADER as usize + 3 * bytes;
            let f = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)?;
            f.set_len(len as u64)?;
            // SAFETY: a fresh shared mapping of the whole file, initialized
            // as the C++ producer does before the magic is written.
            unsafe {
                let p = libc::mmap(
                    std::ptr::null_mut(),
                    len,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    std::os::fd::AsRawFd::as_raw_fd(&f),
                    0,
                );
                if p == libc::MAP_FAILED {
                    return Err(io::Error::last_os_error());
                }
                let h = p.cast::<u8>();
                h.add(4).cast::<u32>().write(width);
                h.add(8).cast::<u32>().write(height);
                h.add(12).cast::<u32>().write(bytes as u32);
                h.add(PUBLISHED).cast::<i32>().write(-1);
                let mut attr: libc::pthread_mutexattr_t = std::mem::zeroed();
                libc::pthread_mutexattr_init(&mut attr);
                libc::pthread_mutexattr_setpshared(&mut attr, libc::PTHREAD_PROCESS_SHARED);
                pthread_mutexattr_setrobust(&mut attr, 1);
                for i in 0..3 {
                    libc::pthread_mutex_init(h.add(SLOTS + SLOT_SIZE * i).cast(), &attr);
                }
                libc::pthread_mutexattr_destroy(&mut attr);
                h.cast::<u32>().write(MAGIC);
                Ok(Producer {
                    map: NonNull::new(h).expect("mapped"),
                    len,
                    next: 0,
                    frames: 0,
                    bytes,
                })
            }
        }

        fn lock(&self, i: usize) -> bool {
            // SAFETY: slot i's mutex inside the mapping.
            let m = unsafe {
                self.map
                    .as_ptr()
                    .add(SLOTS + SLOT_SIZE * i)
                    .cast::<libc::pthread_mutex_t>()
            };
            // SAFETY: an initialized process-shared robust mutex.
            match unsafe { libc::pthread_mutex_trylock(m) } {
                0 => true,
                libc::EOWNERDEAD => {
                    // SAFETY: owned after EOWNERDEAD.
                    unsafe {
                        pthread_mutex_consistent(m);
                        libc::pthread_mutex_unlock(m);
                    }
                    false
                }
                _ => false,
            }
        }

        /// Slot `i`'s pixels.
        pub fn slot_pixels(&self, i: usize) -> &[u8] {
            // SAFETY: inside the mapping, which lives as long as `self`.
            unsafe {
                std::slice::from_raw_parts(
                    self.map.as_ptr().add(HEADER as usize + i * self.bytes),
                    self.bytes,
                )
            }
        }

        /// `FrameMailbox::publish` with `draw` writing the frame: returns the
        /// slot written, or `None` when three tries found no free slot (the
        /// frame is dropped).
        pub fn publish_with(&mut self, draw: impl FnOnce(&mut [u8], u64)) -> Option<usize> {
            for _ in 0..3 {
                let i = self.next;
                self.next = (self.next + 1) % 3;
                // SAFETY: the published word inside the mapping.
                let published =
                    unsafe { AtomicI32::from_ptr(self.map.as_ptr().add(PUBLISHED).cast()) };
                if i as i32 == published.load(Ordering::Acquire) || !self.lock(i) {
                    continue;
                }
                self.frames += 1;
                // SAFETY: slot i is locked by us; its pixels and frame word
                // lie inside the mapping.
                unsafe {
                    let px = std::slice::from_raw_parts_mut(
                        self.map.as_ptr().add(HEADER as usize + i * self.bytes),
                        self.bytes,
                    );
                    draw(px, self.frames);
                    self.map
                        .as_ptr()
                        .add(SLOTS + SLOT_SIZE * i + FRAME)
                        .cast::<u64>()
                        .write(self.frames);
                    libc::pthread_mutex_unlock(self.map.as_ptr().add(SLOTS + SLOT_SIZE * i).cast());
                }
                published.store(i as i32, Ordering::Release);
                return Some(i);
            }
            None
        }

        pub fn publish(&mut self, fill: u8) -> Option<usize> {
            self.publish_with(|px, _| px.fill(fill))
        }
    }

    impl Drop for Producer {
        fn drop(&mut self) {
            // SAFETY: the mapping made in `create`.
            unsafe { libc::munmap(self.map.as_ptr().cast(), self.len) };
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::fake::Producer;
    use super::*;
    use std::path::PathBuf;

    /// A scratch directory under `~/.cache` (never /tmp, by the brief).
    pub(crate) fn scratch(name: &str) -> PathBuf {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        let d = home
            .join(".cache/caelum-desktop-tests")
            .join(format!("{}-{name}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn reads_the_header_and_follows_publishing() {
        let d = scratch("mailbox-read");
        let path = d.join("a.rgba");
        let mut p = Producer::create(&path, 4, 2).unwrap();
        let mut m = Mailbox::open(&path).unwrap();
        assert_eq!((m.width, m.height, m.bytes, m.len), (4, 2, 32, 4096 + 96));
        assert_eq!((m.offset(0), m.offset(2)), (4096, 4096 + 64));
        assert_eq!(m.published(), None, "nothing published yet");
        let s = p.publish(7).unwrap();
        assert_eq!(m.published(), Some(s));
        assert_eq!(m.frame_hint(s), 1);
        assert_eq!(m.hold(s), Some(1));
        assert!(m.is_held(s));
        assert_eq!(m.hold(s), None, "already held");
        m.release(s);
        assert!(!m.is_held(s));
        drop(m);
        std::fs::remove_dir_all(d).unwrap();
    }

    /// `one_held_leaves_a_slot` and the no-overwrite guarantee, run: with the
    /// attached slot held, the producer publishes every frame and never
    /// writes the held slot's pixels.
    #[test]
    fn a_held_slot_is_never_overwritten_and_the_producer_never_stalls() {
        let d = scratch("mailbox-hold");
        let path = d.join("b.rgba");
        let mut p = Producer::create(&path, 8, 8).unwrap();
        let mut m = Mailbox::open(&path).unwrap();
        let mut attached = p.publish(1).unwrap();
        assert!(m.hold(attached).is_some());
        for k in 2..200u8 {
            let written = p
                .publish(k)
                .expect("one held slot never stalls the producer");
            assert_ne!(written, attached, "the held slot is skipped");
            assert!(
                p.slot_pixels(attached)
                    .iter()
                    .all(|&b| b == p.slot_pixels(attached)[0])
            );
            // Every third frame the consumer moves to the newest frame and
            // releases the old slot, as on a wl_buffer.release.
            if k % 3 == 0 {
                let newest = m.published().unwrap();
                let before = p.slot_pixels(attached)[0];
                assert!(m.hold(newest).is_some());
                m.release(attached);
                assert_eq!(before, p.slot_pixels(attached)[0]);
                attached = newest;
            }
        }
        drop(m);
        std::fs::remove_dir_all(d).unwrap();
    }

    /// The boundary `two_held_can_block`: two held slots and a third
    /// published leave the producer nothing; it drops the frame and goes on.
    #[test]
    fn two_held_slots_drop_one_frame_without_blocking() {
        let d = scratch("mailbox-two");
        let path = d.join("c.rgba");
        let mut p = Producer::create(&path, 2, 2).unwrap();
        let mut m = Mailbox::open(&path).unwrap();
        let a = p.publish(1).unwrap();
        assert!(m.hold(a).is_some());
        let b = p.publish(2).unwrap();
        assert!(m.hold(b).is_some());
        let c = p.publish(3).unwrap();
        assert!(a != c && b != c);
        assert_eq!(
            p.publish(4),
            None,
            "all three slots unavailable: dropped, not blocked"
        );
        m.release(a);
        assert_eq!(p.publish(5), Some(a), "free again after the release");
        drop(m);
        std::fs::remove_dir_all(d).unwrap();
    }

    /// A thread that dies holding a slot leaves it robustly recoverable.
    #[test]
    fn a_dead_owner_is_recovered() {
        let d = scratch("mailbox-dead");
        let path = d.join("d.rgba");
        let mut p = Producer::create(&path, 2, 2).unwrap();
        let s = p.publish(1).unwrap();
        let path2 = path.clone();
        std::thread::spawn(move || {
            let mut m = Mailbox::open(&path2).unwrap();
            assert!(m.hold(s).is_some());
            // Exit the thread without unlocking.
            std::mem::forget(m);
        })
        .join()
        .unwrap();
        let mut m = Mailbox::open(&path).unwrap();
        assert_eq!(m.hold(s), None, "owner died: made consistent, skipped once");
        assert_eq!(m.hold(s), Some(1), "then usable again");
        drop(m);
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn rejects_files_that_are_not_mailboxes() {
        let d = scratch("mailbox-bad");
        let path = d.join("e.rgba");
        std::fs::write(&path, vec![0u8; 8192]).unwrap();
        assert!(Mailbox::open(&path).is_err());
        std::fs::remove_dir_all(d).unwrap();
    }
}
