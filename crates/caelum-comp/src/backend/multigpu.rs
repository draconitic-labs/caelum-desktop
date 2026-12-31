//! Outputs on cards other than the renderer's.
//!
//! The primary GPU renders every output. How a frame reaches a secondary
//! card's scanout buffer is the card's [`Path`]; the copy paths repaint a
//! secondary swapchain buffer with the damage the primary recorded since
//! that buffer's age ([`DamageRing`], MG1/MG2).

use std::collections::VecDeque;

use smithay::backend::renderer::utils::CommitCounter;
use smithay::utils::{Physical, Rectangle, Size};

/// How frames reach a card's outputs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Path {
    /// The card is the primary: its outputs render straight into their
    /// swapchains.
    Native,
    /// The primary renders into LINEAR buffers the card allocates (Mesa to
    /// Mesa).
    Direct,
    /// The primary's copy engine writes the card's LINEAR buffers (an
    /// NVIDIA primary, this machine's Intel and AMD cards).
    Push,
    /// The card's copy engine reads the primary's LINEAR buffer (a Mesa
    /// primary, an NVIDIA card).
    Pull,
    /// No safe path; the connectors stay dark and the reason is logged.
    Dark(&'static str),
}

/// What the path rule needs to know of a GPU.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Gpu {
    pub nvidia: bool,
    /// Vulkan with dma-buf import, DRM format modifiers and a queue that
    /// copies.
    pub vulkan: bool,
}

/// The path for a card next to the primary (Lean `choose`): never import a
/// buffer an NVIDIA device allocated into another device (MG3, KWin's
/// open-gpu-kernel-modules#1037); only NVIDIA next to NVIDIA stays dark
/// when Vulkan is there (MG4).
pub fn path_for(primary: Gpu, card: Gpu, same_device: bool) -> Path {
    if same_device {
        return Path::Native;
    }
    match (primary.nvidia, card.nvidia) {
        (false, false) => Path::Direct,
        (true, false) if primary.vulkan => Path::Push,
        (true, false) => Path::Dark("the NVIDIA primary has no Vulkan copy engine"),
        (false, true) if card.vulkan => Path::Pull,
        (false, true) => Path::Dark("the NVIDIA card has no Vulkan copy engine"),
        (true, true) => Path::Dark("NVIDIA buffers cannot be shared with another NVIDIA card"),
    }
}

/// Whether a card's buffers live in CPU-cached system memory that another
/// GPU's copy engine writes without snooping: Intel's
/// integrated GPUs share the CPU's last-level cache. A push into such a
/// card flushes each new target first ([`super::vkcopy::VkCopy::cached_targets`]).
pub fn cpu_cached(driver: &str) -> bool {
    matches!(driver, "i915" | "xe")
}

/// Frames of history kept: more than any swapchain's age.
const DEPTH: usize = 8;

/// The primary's damage of the last frames of one output, in the output's
/// physical coordinates, so a secondary swapchain buffer of any age can be
/// repainted with just what changed since (MG1). Past the history the
/// answer is the whole output (MG2).
#[derive(Debug)]
pub struct DamageRing {
    commit: CommitCounter,
    history: VecDeque<Vec<Rectangle<i32, Physical>>>,
    size: Size<i32, Physical>,
}

impl DamageRing {
    pub fn new(size: Size<i32, Physical>) -> DamageRing {
        DamageRing {
            commit: CommitCounter::default(),
            history: VecDeque::new(),
            size,
        }
    }

    pub fn commit(&self) -> CommitCounter {
        self.commit
    }

    pub fn size(&self) -> Size<i32, Physical> {
        self.size
    }

    /// Records a frame's damage (empty when nothing changed).
    pub fn push(&mut self, damage: Vec<Rectangle<i32, Physical>>) {
        self.commit.increment();
        self.history.push_back(damage);
        while self.history.len() > DEPTH {
            self.history.pop_front();
        }
    }

    /// Everything changed (a new size, a new source buffer): older buffers
    /// get the whole output.
    pub fn reset(&mut self, size: Size<i32, Physical>) {
        self.size = size;
        self.history.clear();
        self.push(vec![Rectangle::from_size(size)]);
    }

    /// The damage since `commit`: `None` when the history does not reach
    /// it (repaint everything).
    pub fn since(&self, commit: Option<CommitCounter>) -> Option<Vec<Rectangle<i32, Physical>>> {
        let n = self.commit.distance(commit)?;
        if n > self.history.len() {
            return None;
        }
        let mut out: Vec<Rectangle<i32, Physical>> = Vec::new();
        for frame in self.history.iter().skip(self.history.len() - n) {
            out.extend(frame.iter().copied());
        }
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NV: Gpu = Gpu {
        nvidia: true,
        vulkan: true,
    };
    const MESA: Gpu = Gpu {
        nvidia: false,
        vulkan: true,
    };

    /// Intel's shared-cache GPUs need the flush; VRAM cards do not.
    #[test]
    fn intel_targets_are_cpu_cached() {
        assert!(cpu_cached("i915"));
        assert!(cpu_cached("xe"));
        assert!(!cpu_cached("amdgpu"));
        assert!(!cpu_cached("nvidia"));
    }

    /// MG3/MG4 on this machine's cards and the swapped case.
    #[test]
    fn paths_never_import_nvidia_buffers() {
        assert_eq!(path_for(NV, NV, true), Path::Native);
        // NVIDIA renders, Intel and AMD show: push.
        assert_eq!(path_for(NV, MESA, false), Path::Push);
        // The monitor moved to Intel (Intel renders), NVIDIA shows: pull.
        assert_eq!(path_for(MESA, NV, false), Path::Pull);
        assert_eq!(path_for(MESA, MESA, false), Path::Direct);
        assert!(matches!(path_for(NV, NV, false), Path::Dark(_)));
        let novk = Gpu {
            nvidia: true,
            vulkan: false,
        };
        assert!(matches!(path_for(novk, MESA, false), Path::Dark(_)));
        assert!(matches!(path_for(MESA, novk, false), Path::Dark(_)));
        // Without Vulkan the Mesa pair still renders directly.
        let mesa_novk = Gpu {
            nvidia: false,
            vulkan: false,
        };
        assert_eq!(path_for(mesa_novk, mesa_novk, false), Path::Direct);
    }

    fn r(x: i32, y: i32) -> Rectangle<i32, Physical> {
        Rectangle::new((x, y).into(), (10, 10).into())
    }

    /// MG1: a buffer `n` frames old gets the union of the last `n` damages;
    /// MG2: past the history, or for a buffer never painted, everything.
    #[test]
    fn damage_since_a_buffer_age() {
        let mut ring = DamageRing::new((100, 50).into());
        assert_eq!(ring.since(None), None);
        let c0 = ring.commit();
        assert_eq!(ring.since(Some(c0)), Some(vec![]));
        ring.push(vec![r(0, 0)]);
        let c1 = ring.commit();
        ring.push(vec![]);
        ring.push(vec![r(20, 0), r(40, 0)]);
        assert_eq!(ring.since(Some(ring.commit())), Some(vec![]));
        assert_eq!(ring.since(Some(c1)), Some(vec![r(20, 0), r(40, 0)]));
        assert_eq!(
            ring.since(Some(c0)),
            Some(vec![r(0, 0), r(20, 0), r(40, 0)])
        );
        for _ in 0..DEPTH {
            ring.push(vec![]);
        }
        // `c1` is now DEPTH + 1 frames back: older than the history.
        assert_eq!(ring.since(Some(c1)), None);
        let c = ring.commit();
        ring.reset((200, 100).into());
        assert_eq!(
            ring.since(Some(c)),
            Some(vec![Rectangle::from_size((200, 100).into())])
        );
        assert_eq!(ring.size(), (200, 100).into());
    }
}
