//! The copy engine as a Smithay renderer.
//!
//! A secondary card's `DrmCompositor` repaints its swapchain buffers with
//! a renderer. For the copy paths that renderer is [`VkCopy`]: its one
//! element, [`FrameElement`], is the frame the primary GPU already
//! rendered into an offscreen buffer, and "drawing" it is a Vulkan
//! transfer of the damaged rectangles (MG1) on a GPU's copy engine:
//!
//! - [`Mode::Push`]: the primary GPU (NVIDIA) copies its tiled offscreen
//!   image into the secondary's LINEAR scanout buffer
//!   (`vkCmdCopyImageToBuffer`); NVIDIA imports the secondary's buffer.
//! - [`Mode::Pull`]: the secondary GPU (NVIDIA) copies the primary's LINEAR
//!   offscreen buffer into its own scanout image
//!   (`vkCmdCopyBufferToImage`); NVIDIA imports the primary's buffer.
//!
//! Either way no buffer an NVIDIA device allocated is imported elsewhere
//! (MG3). The primary's render fence (a sync_file) is the copy's wait
//! semaphore, and the copy's semaphore, exported as a sync_file, is the
//! frame's [`SyncPoint`]: the secondary plane's IN_FENCE_FD.
//!
//! The copy engine's writes into an i915 buffer do not snoop the CPU
//! caches: a dirty CPU line over a copy target is
//! written back on top of the copy when i915 flushes the buffer (at a map,
//! or the display pin). A new buffer has such lines from the kernel's page
//! clear, so [`VkCopy::cached_targets`] flushes each target once before its
//! first copy; nothing maps the targets through the CPU cache after that.

use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, IntoRawFd, OwnedFd};

use smithay::backend::allocator::dmabuf::{Dmabuf, WeakDmabuf};
use smithay::backend::allocator::format::FormatSet;
use smithay::backend::allocator::{Buffer, Format, Fourcc, Modifier};
use smithay::backend::drm::{DrmNode, NodeType};
use smithay::backend::renderer::element::{Element, Id, RenderElement};
use smithay::backend::renderer::sync::{Fence, Interrupted, SyncPoint};
use smithay::backend::renderer::utils::{CommitCounter, DamageSet, OpaqueRegions};
use smithay::backend::renderer::{
    Bind, Color32F, ContextId, DebugFlags, Frame, Renderer, RendererSuper, Texture, TextureFilter,
};
use smithay::backend::vulkan::{Instance, PhysicalDevice, version::Version};
use smithay::reexports::ash::{self, vk};
use smithay::utils::{Buffer as BufferCoords, Physical, Rectangle, Scale, Size, Transform};

use super::multigpu::DamageRing;

/// Which GPU copies (see the module docs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Push,
    Pull,
}

/// Formats the copy handles: 4 bytes per pixel, copied verbatim.
const FORMATS: [Fourcc; 8] = [
    Fourcc::Argb8888,
    Fourcc::Xrgb8888,
    Fourcc::Abgr8888,
    Fourcc::Xbgr8888,
    Fourcc::Argb2101010,
    Fourcc::Xrgb2101010,
    Fourcc::Abgr2101010,
    Fourcc::Xbgr2101010,
];

fn vk_format(code: Fourcc) -> Option<vk::Format> {
    Some(match code {
        Fourcc::Argb8888 | Fourcc::Xrgb8888 => vk::Format::B8G8R8A8_UNORM,
        Fourcc::Abgr8888 | Fourcc::Xbgr8888 => vk::Format::R8G8B8A8_UNORM,
        Fourcc::Argb2101010 | Fourcc::Xrgb2101010 => vk::Format::A2R10G10B10_UNORM_PACK32,
        Fourcc::Abgr2101010 | Fourcc::Xbgr2101010 => vk::Format::A2B10G10R10_UNORM_PACK32,
        _ => return None,
    })
}

/// `color` as one pixel of `code`, as the 32-bit word a fill writes.
pub fn pack(code: Fourcc, color: Color32F) -> u32 {
    let [r, g, b, a] = color.components();
    let q = |v: f32, bits: u32| ((v.clamp(0.0, 1.0) * ((1u32 << bits) - 1) as f32).round()) as u32;
    match code {
        Fourcc::Abgr8888 | Fourcc::Xbgr8888 => {
            q(a, 8) << 24 | q(b, 8) << 16 | q(g, 8) << 8 | q(r, 8)
        }
        Fourcc::Argb2101010 | Fourcc::Xrgb2101010 => {
            q(a, 2) << 30 | q(r, 10) << 20 | q(g, 10) << 10 | q(b, 10)
        }
        Fourcc::Abgr2101010 | Fourcc::Xbgr2101010 => {
            q(a, 2) << 30 | q(b, 10) << 20 | q(g, 10) << 10 | q(r, 10)
        }
        _ => q(a, 8) << 24 | q(r, 8) << 16 | q(g, 8) << 8 | q(b, 8),
    }
}

#[derive(Debug)]
pub struct VkError(String);

impl std::fmt::Display for VkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for VkError {}

fn err(what: &str, e: impl std::fmt::Display) -> VkError {
    VkError(format!("{what}: {e}"))
}

/// The longest the compositor's thread waits for a copy or its fence. A
/// copy takes well under a millisecond (a whole 4K frame about 2 ms); one
/// that is not done this long after the primary's render it waits for
/// means a hung device, and a hung secondary must not freeze the primary.
/// The primary's render is not counted: a long one (a GPU job beside the
/// desktop) only makes the copy engine busy ([`VkCopy::is_busy`]).
const WAIT_LIMIT_MS: i32 = 1000;

/// A sync_file: signalled when readable.
#[derive(Debug)]
pub struct SyncFile(pub OwnedFd);

impl SyncFile {
    fn poll(&self, timeout: i32) -> bool {
        let mut fds = [libc::pollfd {
            fd: self.0.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        }];
        // SAFETY: one valid pollfd for the duration of the call.
        unsafe { libc::poll(fds.as_mut_ptr(), 1, timeout) > 0 }
    }
}

impl Fence for SyncFile {
    fn is_signaled(&self) -> bool {
        self.poll(0)
    }

    fn wait(&self) -> Result<(), Interrupted> {
        if self.poll(WAIT_LIMIT_MS) {
            Ok(())
        } else {
            Err(Interrupted)
        }
    }

    fn is_exportable(&self) -> bool {
        true
    }

    fn export(&self) -> Option<OwnedFd> {
        self.0.try_clone().ok()
    }
}

enum Object {
    Buffer(vk::Buffer),
    Image(vk::Image),
}

/// A dma-buf imported into the copying device.
struct Imported {
    id: u64,
    dmabuf: WeakDmabuf,
    memory: vk::DeviceMemory,
    object: Object,
    size: Size<i32, BufferCoords>,
    offset: u32,
    stride: u32,
    code: Fourcc,
}

/// The textures of [`VkCopy`]: it has none.
#[derive(Debug, Clone)]
pub enum VkTexture {}

impl Texture for VkTexture {
    fn width(&self) -> u32 {
        match *self {}
    }
    fn height(&self) -> u32 {
        match *self {}
    }
    fn format(&self) -> Option<Fourcc> {
        match *self {}
    }
}

/// A bound destination buffer.
#[derive(Debug)]
pub struct VkTarget<'a> {
    id: u64,
    size: Size<i32, BufferCoords>,
    code: Fourcc,
    _buffer: std::marker::PhantomData<&'a mut Dmabuf>,
}

impl Texture for VkTarget<'_> {
    fn width(&self) -> u32 {
        self.size.w as u32
    }
    fn height(&self) -> u32 {
        self.size.h as u32
    }
    fn format(&self) -> Option<Fourcc> {
        Some(self.code)
    }
}

/// One frame's work, in buffer pixels.
enum Op {
    Copy(Rectangle<i32, BufferCoords>),
    Fill(Rectangle<i32, BufferCoords>, u32),
}

/// What the last frame moved (tests and logs).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Stats {
    pub copied_pixels: u64,
    pub filled_pixels: u64,
}

pub struct VkCopy {
    mode: Mode,
    // Field order is drop order: the device goes before the instance.
    device: ash::Device,
    mem_fd: ash::khr::external_memory_fd::Device,
    sem_fd: ash::khr::external_semaphore_fd::Device,
    memory_props: vk::PhysicalDeviceMemoryProperties,
    queue: vk::Queue,
    family: u32,
    pool: vk::CommandPool,
    cmd: vk::CommandBuffer,
    fence: vk::Fence,
    /// `fence` was submitted and not yet waited for.
    pending: bool,
    /// Takes the render's sync_file before a copy.
    acquire: vk::Semaphore,
    /// Exported after a copy as its sync_file.
    done: vk::Semaphore,
    /// Destinations seen (the swapchains' buffers).
    targets: Vec<Imported>,
    /// Sources seen (each output's offscreen buffer): a frame names its
    /// own ([`FrameElement`]), so two outputs never read each other's.
    sources: Vec<Imported>,
    /// Pull fills: one row per colour, copied into the image.
    staging: Option<(vk::Buffer, vk::DeviceMemory, u64)>,
    last_copy: SyncPoint,
    stats: Stats,
    next_id: u64,
    formats: FormatSet,
    source_modifiers: Vec<Format>,
    context: ContextId<VkTexture>,
    debug: DebugFlags,
    name: String,
    /// Targets live in CPU-cached system memory: flush them once.
    cached_targets: bool,
    /// The device hung or was lost: nothing more is submitted or waited
    /// for, and its objects are leaked rather than destroyed while in use.
    lost: bool,
    /// The primary's render the last submission waits for (a copy of the
    /// fence it imported), told apart from the copy's own time.
    render: Option<SyncFile>,
    /// The last submission still waits for the primary's render.
    busy: bool,
    /// Destroyed after the device, or never when the device is leaked:
    /// Vulkan destroys children before their parent.
    instance: std::mem::ManuallyDrop<Instance>,
}

impl std::fmt::Debug for VkCopy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VkCopy")
            .field("mode", &self.mode)
            .field("device", &self.name)
            .finish_non_exhaustive()
    }
}

const DEVICE_EXTENSIONS: [&std::ffi::CStr; 5] = [
    ash::khr::external_memory_fd::NAME,
    ash::ext::external_memory_dma_buf::NAME,
    ash::ext::image_drm_format_modifier::NAME,
    ash::ext::queue_family_foreign::NAME,
    ash::khr::external_semaphore_fd::NAME,
];

/// The Vulkan device of the GPU at `node` (any of its nodes), if it has
/// what the copy needs.
fn physical_device(instance: &Instance, node: DrmNode) -> Option<PhysicalDevice> {
    let render = node.node_with_type(NodeType::Render).and_then(Result::ok);
    let primary = node.node_with_type(NodeType::Primary).and_then(Result::ok);
    PhysicalDevice::enumerate(instance).ok()?.find(|d| {
        let r = d.render_node().ok().flatten();
        let p = d.primary_node().ok().flatten();
        ((r.is_some() && r == render) || (p.is_some() && p == primary))
            && DEVICE_EXTENSIONS.iter().all(|e| d.has_device_extension(e))
    })
}

/// Whether the GPU at `node` has a Vulkan copy engine (the path rule's
/// `vulkan`).
pub fn available(node: DrmNode) -> bool {
    instance()
        .ok()
        .is_some_and(|i| physical_device(&i, node).is_some())
}

/// A Vulkan instance: Caelum's one door into the Vulkan loader. The loader
/// must not be entered from two threads at once ([`vulkan_test_lock`]); in
/// the compositor every instance is made and dropped on the event-loop
/// thread (startup, card events, the retry timers and session activation
/// all reach here through `&mut State`). Tests count the calls made on
/// their thread ([`instances_made`]).
fn instance() -> Result<Instance, smithay::backend::vulkan::InstanceError> {
    #[cfg(test)]
    {
        assert!(
            LOCKED.with(std::cell::Cell::get),
            "a test reached the Vulkan loader without vkcopy::vulkan_test_lock()"
        );
        INSTANCES.with(|n| n.set(n.get() + 1));
    }
    Instance::new(Version::VERSION_1_2, None)
}

#[cfg(test)]
thread_local! {
    static INSTANCES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static LOCKED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Held for the whole body of every test that makes a real Vulkan
/// instance. The Khronos loader (vulkan-loader 1.4.341 here) is not safe
/// to enter from several test threads at once: with seven threads in
/// instance creation, one thread's ICD scan (`loader_icd_scan`) called an
/// ICD's `vk_icdNegotiateLoaderICDInterfaceVersion` and jumped to address
/// 0, a SIGSEGV in about 1 run in 10 of the vkcopy tests beside the udev
/// startup test.
#[cfg(test)]
pub fn vulkan_test_lock() -> VulkanTestLock {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    // A test that failed while holding it poisons it; the loader is fine.
    let guard = LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    LOCKED.with(|l| l.set(true));
    VulkanTestLock { _guard: guard }
}

/// [`vulkan_test_lock`]'s guard: declare it first, so the test's copy
/// engines drop while it is still held.
#[cfg(test)]
pub struct VulkanTestLock {
    _guard: std::sync::MutexGuard<'static, ()>,
}

#[cfg(test)]
impl Drop for VulkanTestLock {
    fn drop(&mut self) {
        LOCKED.with(|l| l.set(false));
    }
}

/// How many Vulkan instances this thread asked for: per thread, so tests
/// running at the same time do not count each other's.
#[cfg(test)]
pub fn instances_made() -> usize {
    INSTANCES.with(std::cell::Cell::get)
}

impl VkCopy {
    /// The copy engine of the GPU at `node`, copying in `mode`.
    pub fn new(node: DrmNode, mode: Mode) -> Result<VkCopy, String> {
        let instance = instance().map_err(|e| format!("Vulkan: {e}"))?;
        let phd = physical_device(&instance, node)
            .ok_or_else(|| format!("no Vulkan device with dma-buf copies for {node}"))?;
        let vi = instance.handle();
        // SAFETY: valid physical device of this instance.
        let families = unsafe { vi.get_physical_device_queue_family_properties(phd.handle()) };
        let copies = |f: &vk::QueueFamilyProperties| {
            f.queue_flags.intersects(
                vk::QueueFlags::TRANSFER | vk::QueueFlags::GRAPHICS | vk::QueueFlags::COMPUTE,
            )
        };
        // The copy engine: a transfer-only family, else any that copies.
        let family = families
            .iter()
            .position(|f| {
                f.queue_flags.contains(vk::QueueFlags::TRANSFER)
                    && !f
                        .queue_flags
                        .intersects(vk::QueueFlags::GRAPHICS | vk::QueueFlags::COMPUTE)
            })
            .or_else(|| families.iter().position(copies))
            .ok_or("no queue family copies")? as u32;
        let priorities = [1.0f32];
        let queues = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(family)
            .queue_priorities(&priorities)];
        let extensions: Vec<*const std::ffi::c_char> =
            DEVICE_EXTENSIONS.iter().map(|e| e.as_ptr()).collect();
        let info = vk::DeviceCreateInfo::default()
            .queue_create_infos(&queues)
            .enabled_extension_names(&extensions);
        // SAFETY: the extensions are supported (checked above), the family exists.
        let device = unsafe { vi.create_device(phd.handle(), &info, None) }
            .map_err(|e| format!("vkCreateDevice: {e}"))?;
        let mem_fd = ash::khr::external_memory_fd::Device::new(vi, &device);
        let sem_fd = ash::khr::external_semaphore_fd::Device::new(vi, &device);
        // SAFETY: a valid device with that queue family.
        let made = unsafe { objects(&device, family) };
        let (queue, pool, cmd, fence, acquire, done) = match made {
            Ok(m) => m,
            Err(e) => {
                // SAFETY: nothing else uses the device yet.
                unsafe { device.destroy_device(None) };
                return Err(format!("Vulkan objects: {e}"));
            }
        };
        // SAFETY: valid physical device.
        let memory_props = unsafe { vi.get_physical_device_memory_properties(phd.handle()) };
        let modifiers = |usage: vk::FormatFeatureFlags| -> Vec<Format> {
            FORMATS
                .iter()
                .filter_map(|&code| Some((code, vk_format(code)?)))
                .flat_map(|(code, f)| {
                    phd.get_format_modifier_properties(f)
                        .unwrap_or_default()
                        .into_iter()
                        .filter(move |m| {
                            m.drm_format_modifier_plane_count == 1
                                && m.drm_format_modifier_tiling_features.contains(usage)
                        })
                        .map(move |m| Format {
                            code,
                            modifier: Modifier::from(m.drm_format_modifier),
                        })
                })
                .collect()
        };
        let linear = || -> Vec<Format> {
            FORMATS
                .iter()
                .map(|&code| Format {
                    code,
                    modifier: Modifier::Linear,
                })
                .collect()
        };
        // Push writes a VkBuffer (LINEAR), reads an image; pull the reverse.
        let (formats, source_modifiers) = match mode {
            Mode::Push => (linear(), modifiers(vk::FormatFeatureFlags::TRANSFER_SRC)),
            Mode::Pull => (modifiers(vk::FormatFeatureFlags::TRANSFER_DST), linear()),
        };
        tracing::info!(
            device = phd.name(),
            ?mode,
            family,
            transfer_only = !families[family as usize]
                .queue_flags
                .intersects(vk::QueueFlags::GRAPHICS | vk::QueueFlags::COMPUTE),
            "multi-GPU: Vulkan copy engine"
        );
        Ok(VkCopy {
            mode,
            name: phd.name().to_owned(),
            device,
            mem_fd,
            sem_fd,
            memory_props,
            queue,
            family,
            pool,
            cmd,
            fence,
            pending: false,
            acquire,
            done,
            targets: Vec::new(),
            sources: Vec::new(),
            staging: None,
            last_copy: SyncPoint::signaled(),
            stats: Stats::default(),
            next_id: 0,
            formats: formats.into_iter().collect(),
            source_modifiers,
            context: ContextId::new(),
            debug: DebugFlags::empty(),
            cached_targets: false,
            lost: false,
            render: None,
            busy: false,
            instance: std::mem::ManuallyDrop::new(instance),
        })
    }

    /// Modifiers in `code` for the primary's offscreen buffer: ones the
    /// primary renders (`render`) and this device reads.
    pub fn source_modifiers(&self, code: Fourcc, render: &FormatSet) -> Vec<Modifier> {
        self.source_modifiers
            .iter()
            .filter(|f| f.code == code && render.iter().any(|r| r == *f))
            .map(|f| f.modifier)
            .collect()
    }

    /// The fence of the last copy: rendering into the offscreen buffer
    /// again must wait for it.
    pub fn last_copy(&self) -> SyncPoint {
        self.last_copy.clone()
    }

    pub fn stats(&self) -> Stats {
        self.stats
    }

    /// The copy engine hung or its device was lost; its outputs cannot be
    /// repainted.
    pub fn is_lost(&self) -> bool {
        self.lost
    }

    /// The last copy still waits for the primary's render of its source:
    /// try the frame again later.
    pub fn is_busy(&self) -> bool {
        self.busy
    }

    /// The import of the offscreen buffer `dmabuf`, made on first use.
    fn source(&mut self, dmabuf: &Dmabuf) -> Result<u64, VkError> {
        if self.lost {
            return Err(VkError("the copy engine is lost".into()));
        }
        self.prune()?;
        if let Some(s) = self
            .sources
            .iter()
            .find(|s| s.dmabuf.upgrade().as_ref() == Some(dmabuf))
        {
            return Ok(s.id);
        }
        let usage = match self.mode {
            Mode::Push => Usage::ImageSrc,
            Mode::Pull => Usage::BufferSrc,
        };
        let imported = self.import(dmabuf, usage)?;
        let id = imported.id;
        self.sources.push(imported);
        Ok(id)
    }

    /// Releases the imports of buffers that are gone (an old swapchain, an
    /// output unplugged or resized).
    fn prune(&mut self) -> Result<(), VkError> {
        let gone = |i: &Imported| i.dmabuf.is_gone();
        if !self.targets.iter().any(gone) && !self.sources.iter().any(gone) {
            return Ok(());
        }
        self.idle()?;
        for list in [&mut self.targets, &mut self.sources] {
            let (dead, kept): (Vec<_>, Vec<_>) = std::mem::take(list).into_iter().partition(gone);
            *list = kept;
            for i in dead {
                // SAFETY: idle above; the objects are this device's.
                unsafe { release(&self.device, i) };
            }
        }
        Ok(())
    }

    /// Waits for the last submission, so its objects may change, without
    /// waiting for the primary's render it depends on: that only makes the
    /// copy engine busy.
    fn idle(&mut self) -> Result<(), VkError> {
        self.idle_within(0)
    }

    /// Waits up to `render_ms` for the primary's render the last submission
    /// depends on (else busy, an error that is not a loss), then up to
    /// [`WAIT_LIMIT_MS`] for the copy itself. A copy not done by then, or a
    /// lost device, marks the copy engine lost.
    fn idle_within(&mut self, render_ms: i32) -> Result<(), VkError> {
        if self.lost {
            return Err(VkError("the copy engine is lost".into()));
        }
        if self.pending {
            if let Some(render) = &self.render
                && !render.poll(render_ms)
            {
                self.busy = true;
                return Err(VkError(
                    "the primary is still rendering the copy's source".into(),
                ));
            }
            self.busy = false;
            self.render = None;
            let limit = WAIT_LIMIT_MS as u64 * 1_000_000;
            // SAFETY: the fence belongs to this device.
            if let Err(e) = unsafe { self.device.wait_for_fences(&[self.fence], true, limit) } {
                self.lost = true;
                return Err(err("vkWaitForFences", e));
            }
            // SAFETY: the fence is signalled and belongs to this device.
            unsafe { self.device.reset_fences(&[self.fence]) }
                .map_err(|e| err("vkResetFences", e))?;
            self.pending = false;
        }
        Ok(())
    }

    /// Copy targets live in CPU-cached system memory (an Intel secondary's
    /// buffers): write back and drop the CPU's lines over each new target
    /// before the first copy, or the kernel's page clear lands on the copy.
    pub fn cached_targets(mut self, on: bool) -> Self {
        self.cached_targets = on;
        self
    }

    fn import(&mut self, dmabuf: &Dmabuf, usage: Usage) -> Result<Imported, VkError> {
        if dmabuf.num_planes() != 1 {
            return Err(VkError("multi-plane buffers are not copied".into()));
        }
        let code = dmabuf.format().code;
        let format = vk_format(code).ok_or_else(|| VkError(format!("{code:?} is not copied")))?;
        let fd = dmabuf
            .handles()
            .next()
            .ok_or_else(|| VkError("no plane".into()))?;
        let offset = dmabuf.offsets().next().unwrap_or(0);
        let stride = dmabuf.strides().next().unwrap_or(0);
        let size = dmabuf.size();
        let mut external = vk::ExternalMemoryBufferCreateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let object = match usage {
            Usage::BufferSrc | Usage::BufferDst => {
                let bytes =
                    dma_buf_size(fd).unwrap_or(offset as u64 + stride as u64 * size.h as u64);
                if usage == Usage::BufferDst && self.cached_targets {
                    flush_cpu_cache(fd, bytes as usize).map_err(VkError)?;
                }
                let info = vk::BufferCreateInfo::default()
                    .size(bytes)
                    .usage(if usage == Usage::BufferSrc {
                        vk::BufferUsageFlags::TRANSFER_SRC
                    } else {
                        vk::BufferUsageFlags::TRANSFER_DST
                    })
                    .sharing_mode(vk::SharingMode::EXCLUSIVE)
                    .push_next(&mut external);
                // SAFETY: valid create info.
                Object::Buffer(
                    unsafe { self.device.create_buffer(&info, None) }
                        .map_err(|e| err("vkCreateBuffer", e))?,
                )
            }
            Usage::ImageSrc | Usage::ImageDst => {
                let layouts = [vk::SubresourceLayout {
                    offset: offset as u64,
                    size: 0,
                    row_pitch: stride as u64,
                    array_pitch: 0,
                    depth_pitch: 0,
                }];
                let mut explicit = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default()
                    .drm_format_modifier(u64::from(dmabuf.format().modifier))
                    .plane_layouts(&layouts);
                let mut external = vk::ExternalMemoryImageCreateInfo::default()
                    .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
                let info = vk::ImageCreateInfo::default()
                    .image_type(vk::ImageType::TYPE_2D)
                    .format(format)
                    .extent(vk::Extent3D {
                        width: size.w as u32,
                        height: size.h as u32,
                        depth: 1,
                    })
                    .mip_levels(1)
                    .array_layers(1)
                    .samples(vk::SampleCountFlags::TYPE_1)
                    .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
                    .usage(if usage == Usage::ImageSrc {
                        vk::ImageUsageFlags::TRANSFER_SRC
                    } else {
                        vk::ImageUsageFlags::TRANSFER_DST
                    })
                    .sharing_mode(vk::SharingMode::EXCLUSIVE)
                    .initial_layout(vk::ImageLayout::UNDEFINED)
                    .push_next(&mut external)
                    .push_next(&mut explicit);
                // SAFETY: valid create info.
                Object::Image(
                    unsafe { self.device.create_image(&info, None) }
                        .map_err(|e| err("vkCreateImage", e))?,
                )
            }
        };
        match self.import_memory(fd, &object) {
            Ok(memory) => {
                self.next_id += 1;
                Ok(Imported {
                    id: self.next_id,
                    dmabuf: dmabuf.weak(),
                    memory,
                    object,
                    size,
                    offset,
                    stride,
                    code,
                })
            }
            Err(e) => {
                // SAFETY: just created, never used.
                unsafe {
                    match object {
                        Object::Buffer(b) => self.device.destroy_buffer(b, None),
                        Object::Image(i) => self.device.destroy_image(i, None),
                    }
                }
                Err(e)
            }
        }
    }

    fn import_memory(
        &self,
        fd: BorrowedFd<'_>,
        object: &Object,
    ) -> Result<vk::DeviceMemory, VkError> {
        // SAFETY: valid handles; on success the driver owns the duplicated fd.
        unsafe {
            let mut props = vk::MemoryFdPropertiesKHR::default();
            self.mem_fd
                .get_memory_fd_properties(
                    vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT,
                    fd.as_raw_fd(),
                    &mut props,
                )
                .map_err(|e| err("vkGetMemoryFdPropertiesKHR", e))?;
            let req = match object {
                Object::Buffer(b) => self.device.get_buffer_memory_requirements(*b),
                Object::Image(i) => self.device.get_image_memory_requirements(*i),
            };
            let bits = req.memory_type_bits & props.memory_type_bits;
            if bits == 0 {
                return Err(VkError("no memory type imports this dma-buf".into()));
            }
            let owned = fd.try_clone_to_owned().map_err(|e| err("dup", e))?;
            let raw = owned.into_raw_fd();
            let mut import = vk::ImportMemoryFdInfoKHR::default()
                .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
                .fd(raw);
            let mut dedicated = match object {
                Object::Buffer(b) => vk::MemoryDedicatedAllocateInfo::default().buffer(*b),
                Object::Image(i) => vk::MemoryDedicatedAllocateInfo::default().image(*i),
            };
            let info = vk::MemoryAllocateInfo::default()
                .allocation_size(req.size)
                .memory_type_index(bits.trailing_zeros())
                .push_next(&mut import)
                .push_next(&mut dedicated);
            let memory = match self.device.allocate_memory(&info, None) {
                Ok(m) => m,
                Err(e) => {
                    drop(OwnedFd::from_raw_fd(raw));
                    return Err(err("importing a dma-buf", e));
                }
            };
            let bound = match object {
                Object::Buffer(b) => self.device.bind_buffer_memory(*b, memory, 0),
                Object::Image(i) => self.device.bind_image_memory(*i, memory, 0),
            };
            if let Err(e) = bound {
                self.device.free_memory(memory, None);
                return Err(err("binding imported memory", e));
            }
            Ok(memory)
        }
    }

    /// A host-visible buffer of at least `bytes`, for pull fills.
    fn staging(&mut self, bytes: u64) -> Result<(vk::Buffer, vk::DeviceMemory), VkError> {
        if let Some((b, m, size)) = self.staging
            && size >= bytes
        {
            return Ok((b, m));
        }
        if let Some((b, m, _)) = self.staging.take() {
            // SAFETY: idle (frames wait before recording).
            unsafe {
                self.device.destroy_buffer(b, None);
                self.device.free_memory(m, None);
            }
        }
        // SAFETY: valid create infos; the objects are kept in `staging`.
        unsafe {
            let buffer = self
                .device
                .create_buffer(
                    &vk::BufferCreateInfo::default()
                        .size(bytes)
                        .usage(vk::BufferUsageFlags::TRANSFER_SRC)
                        .sharing_mode(vk::SharingMode::EXCLUSIVE),
                    None,
                )
                .map_err(|e| err("vkCreateBuffer", e))?;
            let req = self.device.get_buffer_memory_requirements(buffer);
            let want =
                vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
            let index = (0..self.memory_props.memory_type_count).find(|&i| {
                req.memory_type_bits & (1 << i) != 0
                    && self.memory_props.memory_types[i as usize]
                        .property_flags
                        .contains(want)
            });
            let Some(index) = index else {
                self.device.destroy_buffer(buffer, None);
                return Err(VkError("no host-visible memory".into()));
            };
            let memory = match self.device.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(req.size)
                    .memory_type_index(index),
                None,
            ) {
                Ok(m) => m,
                Err(e) => {
                    self.device.destroy_buffer(buffer, None);
                    return Err(err("vkAllocateMemory", e));
                }
            };
            if let Err(e) = self.device.bind_buffer_memory(buffer, memory, 0) {
                self.device.destroy_buffer(buffer, None);
                self.device.free_memory(memory, None);
                return Err(err("vkBindBufferMemory", e));
            }
            self.staging = Some((buffer, memory, bytes));
            Ok((buffer, memory))
        }
    }

    /// Records and submits a frame's copies (from `source`, once the render
    /// behind `wait` is done) and fills into `target`.
    fn submit(
        &mut self,
        target: u64,
        ops: &[Op],
        source: Option<u64>,
        wait: Option<OwnedFd>,
    ) -> Result<SyncPoint, VkError> {
        self.stats = Stats::default();
        if ops.is_empty() {
            return Ok(SyncPoint::signaled());
        }
        self.idle()?;
        let ti = self
            .targets
            .iter()
            .position(|t| t.id == target)
            .ok_or_else(|| VkError("the target buffer is gone".into()))?;
        let copies = ops.iter().any(|o| matches!(o, Op::Copy(_)));
        let si = source.and_then(|id| self.sources.iter().position(|s| s.id == id));
        if copies && si.is_none() {
            return Err(VkError("no source frame".into()));
        }
        // Pull fills copy rows of a colour from a staging buffer.
        let mut colors: Vec<u32> = Vec::new();
        let mut widest = 0;
        for op in ops {
            if let Op::Fill(r, c) = op {
                if !colors.contains(c) {
                    colors.push(*c);
                }
                widest = widest.max(r.size.w);
            }
        }
        let mut staging = None;
        if self.mode == Mode::Pull && !colors.is_empty() {
            let row = widest as u64 * 4;
            let (buffer, memory) = self.staging(row * colors.len() as u64)?;
            // SAFETY: host-visible coherent memory of at least that size, not in use (idle).
            unsafe {
                let ptr = self
                    .device
                    .map_memory(
                        memory,
                        0,
                        row * colors.len() as u64,
                        vk::MemoryMapFlags::empty(),
                    )
                    .map_err(|e| err("vkMapMemory", e))? as *mut u32;
                for (i, c) in colors.iter().enumerate() {
                    std::slice::from_raw_parts_mut(ptr.add(i * widest as usize), widest as usize)
                        .fill(*c);
                }
                self.device.unmap_memory(memory);
            }
            staging = Some((buffer, row));
        }

        let dev = &self.device;
        let target = &self.targets[ti];
        let source = si.map(|i| &self.sources[i]);
        let foreign = vk::QUEUE_FAMILY_FOREIGN_EXT;
        let range = vk::ImageSubresourceRange {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            base_mip_level: 0,
            level_count: 1,
            base_array_layer: 0,
            layer_count: 1,
        };
        let layers = vk::ImageSubresourceLayers {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            mip_level: 0,
            base_array_layer: 0,
            layer_count: 1,
        };
        let mut acquire_images = Vec::new();
        let mut acquire_buffers = Vec::new();
        let mut release_images = Vec::new();
        let mut release_buffers = Vec::new();
        let mut barrier_for = |object: &Object, write: bool| {
            let access = if write {
                vk::AccessFlags::TRANSFER_WRITE
            } else {
                vk::AccessFlags::TRANSFER_READ
            };
            match object {
                Object::Image(image) => {
                    let layout = if write {
                        vk::ImageLayout::TRANSFER_DST_OPTIMAL
                    } else {
                        vk::ImageLayout::TRANSFER_SRC_OPTIMAL
                    };
                    acquire_images.push(
                        vk::ImageMemoryBarrier::default()
                            .dst_access_mask(access)
                            .old_layout(vk::ImageLayout::GENERAL)
                            .new_layout(layout)
                            .src_queue_family_index(foreign)
                            .dst_queue_family_index(self.family)
                            .image(*image)
                            .subresource_range(range),
                    );
                    release_images.push(
                        vk::ImageMemoryBarrier::default()
                            .src_access_mask(access)
                            .old_layout(layout)
                            .new_layout(vk::ImageLayout::GENERAL)
                            .src_queue_family_index(self.family)
                            .dst_queue_family_index(foreign)
                            .image(*image)
                            .subresource_range(range),
                    );
                }
                Object::Buffer(buffer) => {
                    acquire_buffers.push(
                        vk::BufferMemoryBarrier::default()
                            .dst_access_mask(access)
                            .src_queue_family_index(foreign)
                            .dst_queue_family_index(self.family)
                            .buffer(*buffer)
                            .size(vk::WHOLE_SIZE),
                    );
                    release_buffers.push(
                        vk::BufferMemoryBarrier::default()
                            .src_access_mask(access)
                            .src_queue_family_index(self.family)
                            .dst_queue_family_index(foreign)
                            .buffer(*buffer)
                            .size(vk::WHOLE_SIZE),
                    );
                }
            }
        };
        barrier_for(&target.object, true);
        if copies && let Some(s) = source {
            barrier_for(&s.object, false);
        }

        let w = target.size.w.min(source.map_or(i32::MAX, |s| s.size.w));
        let h = target.size.h.min(source.map_or(i32::MAX, |s| s.size.h));
        let bounds = Rectangle::<i32, BufferCoords>::from_size((w, h).into());
        let mut stats = Stats::default();
        // SAFETY: every handle is this device's; the command buffer is idle.
        unsafe {
            dev.begin_command_buffer(
                self.cmd,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )
            .map_err(|e| err("vkBeginCommandBuffer", e))?;
            dev.cmd_pipeline_barrier(
                self.cmd,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &[],
                &acquire_buffers,
                &acquire_images,
            );
            let mut regions = Vec::new();
            let mut fill_regions = Vec::new();
            for op in ops {
                match op {
                    Op::Copy(r) => {
                        let Some(r) = r.intersection(bounds) else {
                            continue;
                        };
                        stats.copied_pixels += (r.size.w * r.size.h) as u64;
                        // The LINEAR side is the buffer: the target (push)
                        // or the source (pull).
                        let linear = if self.mode == Mode::Push {
                            target
                        } else {
                            source.expect("checked above")
                        };
                        regions.push(
                            vk::BufferImageCopy::default()
                                .buffer_offset(
                                    linear.offset as u64
                                        + r.loc.y as u64 * linear.stride as u64
                                        + r.loc.x as u64 * 4,
                                )
                                .buffer_row_length(linear.stride / 4)
                                .buffer_image_height(0)
                                .image_subresource(layers)
                                .image_offset(vk::Offset3D {
                                    x: r.loc.x,
                                    y: r.loc.y,
                                    z: 0,
                                })
                                .image_extent(vk::Extent3D {
                                    width: r.size.w as u32,
                                    height: r.size.h as u32,
                                    depth: 1,
                                }),
                        );
                    }
                    Op::Fill(r, color) => {
                        let Some(r) = r.intersection(Rectangle::from_size(target.size)) else {
                            continue;
                        };
                        stats.filled_pixels += (r.size.w * r.size.h) as u64;
                        match (&target.object, staging) {
                            (Object::Buffer(b), _) => {
                                for y in r.loc.y..r.loc.y + r.size.h {
                                    dev.cmd_fill_buffer(
                                        self.cmd,
                                        *b,
                                        target.offset as u64
                                            + y as u64 * target.stride as u64
                                            + r.loc.x as u64 * 4,
                                        r.size.w as u64 * 4,
                                        *color,
                                    );
                                }
                            }
                            (Object::Image(_), Some((_, row))) => {
                                let i = colors.iter().position(|c| c == color).unwrap_or(0) as u64;
                                for y in r.loc.y..r.loc.y + r.size.h {
                                    fill_regions.push(
                                        vk::BufferImageCopy::default()
                                            .buffer_offset(i * row)
                                            .image_subresource(layers)
                                            .image_offset(vk::Offset3D {
                                                x: r.loc.x,
                                                y,
                                                z: 0,
                                            })
                                            .image_extent(vk::Extent3D {
                                                width: r.size.w as u32,
                                                height: 1,
                                                depth: 1,
                                            }),
                                    );
                                }
                            }
                            (Object::Image(_), None) => {}
                        }
                    }
                }
            }
            // Fills first (the damage tracker clears before it draws).
            if let (Object::Image(image), Some((buffer, _))) = (&target.object, staging)
                && !fill_regions.is_empty()
            {
                dev.cmd_copy_buffer_to_image(
                    self.cmd,
                    buffer,
                    *image,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    &fill_regions,
                );
            }
            if !regions.is_empty() {
                let s = source.expect("checked above");
                match (&s.object, &target.object) {
                    (Object::Image(image), Object::Buffer(buffer)) => dev.cmd_copy_image_to_buffer(
                        self.cmd,
                        *image,
                        vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                        *buffer,
                        &regions,
                    ),
                    (Object::Buffer(buffer), Object::Image(image)) => dev.cmd_copy_buffer_to_image(
                        self.cmd,
                        *buffer,
                        *image,
                        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                        &regions,
                    ),
                    _ => return Err(VkError("source and target of the same kind".into())),
                }
            }
            dev.cmd_pipeline_barrier(
                self.cmd,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                vk::DependencyFlags::empty(),
                &[],
                &release_buffers,
                &release_images,
            );
            dev.end_command_buffer(self.cmd)
                .map_err(|e| err("vkEndCommandBuffer", e))?;

            let mut waits = Vec::new();
            let mut render = None;
            if copies && let Some(fd) = wait {
                render = fd.try_clone().ok().map(SyncFile);
                let raw = fd.into_raw_fd();
                let import = vk::ImportSemaphoreFdInfoKHR::default()
                    .semaphore(self.acquire)
                    .flags(vk::SemaphoreImportFlags::TEMPORARY)
                    .handle_type(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD)
                    .fd(raw);
                match self.sem_fd.import_semaphore_fd(&import) {
                    Ok(()) => waits.push(self.acquire),
                    Err(e) => {
                        // Not imported: the fd is still ours; wait on the CPU.
                        let file = SyncFile(OwnedFd::from_raw_fd(raw));
                        tracing::debug!("multi-GPU: render fence import: {e}; waiting");
                        let _ = file.wait();
                    }
                }
            }
            let stages = [vk::PipelineStageFlags::TRANSFER];
            let cmds = [self.cmd];
            let signal = [self.done];
            let submit = vk::SubmitInfo::default()
                .wait_semaphores(&waits)
                .wait_dst_stage_mask(&stages[..waits.len()])
                .command_buffers(&cmds)
                .signal_semaphores(&signal);
            if let Err(e) = dev.queue_submit(self.queue, &[submit], self.fence) {
                self.lost = e == vk::Result::ERROR_DEVICE_LOST;
                return Err(err("vkQueueSubmit", e));
            }
            self.pending = true;
            self.render = render;
            self.stats = stats;
            let fd = self
                .sem_fd
                .get_semaphore_fd(
                    &vk::SemaphoreGetFdInfoKHR::default()
                        .semaphore(self.done)
                        .handle_type(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD),
                )
                .map_err(|e| err("vkGetSemaphoreFdKHR", e))?;
            let sync = if fd < 0 {
                // -1: already signalled.
                SyncPoint::signaled()
            } else {
                SyncPoint::from(SyncFile(OwnedFd::from_raw_fd(fd)))
            };
            self.last_copy = sync.clone();
            Ok(sync)
        }
    }
}

type Objects = (
    vk::Queue,
    vk::CommandPool,
    vk::CommandBuffer,
    vk::Fence,
    vk::Semaphore,
    vk::Semaphore,
);

/// The queue, command buffer, fence and semaphores of a copy engine.
///
/// # Safety
/// `family` is a queue family `device` was created with.
unsafe fn objects(device: &ash::Device, family: u32) -> Result<Objects, vk::Result> {
    // SAFETY: the caller's guarantee; on error the objects made so far are
    // destroyed (the pool frees its command buffer).
    unsafe {
        let queue = device.get_device_queue(family, 0);
        let pool = device.create_command_pool(
            &vk::CommandPoolCreateInfo::default()
                .queue_family_index(family)
                .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
            None,
        )?;
        let rest = || -> Result<_, vk::Result> {
            let cmd = device.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(pool)
                    .level(vk::CommandBufferLevel::PRIMARY)
                    .command_buffer_count(1),
            )?[0];
            let fence = device.create_fence(&vk::FenceCreateInfo::default(), None)?;
            let semaphores = || -> Result<_, vk::Result> {
                let acquire = device.create_semaphore(&vk::SemaphoreCreateInfo::default(), None)?;
                let mut export = vk::ExportSemaphoreCreateInfo::default()
                    .handle_types(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD);
                let done = device
                    .create_semaphore(
                        &vk::SemaphoreCreateInfo::default().push_next(&mut export),
                        None,
                    )
                    .inspect_err(|_| device.destroy_semaphore(acquire, None))?;
                Ok((acquire, done))
            };
            let (acquire, done) =
                semaphores().inspect_err(|_| device.destroy_fence(fence, None))?;
            Ok((cmd, fence, acquire, done))
        };
        let (cmd, fence, acquire, done) =
            rest().inspect_err(|_| device.destroy_command_pool(pool, None))?;
        Ok((queue, pool, cmd, fence, acquire, done))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Usage {
    ImageSrc,
    ImageDst,
    BufferSrc,
    BufferDst,
}

/// Destroys an import.
///
/// # Safety
/// `imported` is `device`'s, and no submission still uses it.
unsafe fn release(device: &ash::Device, imported: Imported) {
    // SAFETY: the caller's guarantee.
    unsafe {
        match imported.object {
            Object::Buffer(b) => device.destroy_buffer(b, None),
            Object::Image(i) => device.destroy_image(i, None),
        }
        device.free_memory(imported.memory, None);
    }
}

fn dma_buf_size(fd: BorrowedFd<'_>) -> Option<u64> {
    // SAFETY: lseek on a valid fd; the offset of a dma-buf is not used.
    unsafe {
        let end = libc::lseek(fd.as_raw_fd(), 0, libc::SEEK_END);
        libc::lseek(fd.as_raw_fd(), 0, libc::SEEK_SET);
        (end > 0).then_some(end as u64)
    }
}

/// Writes back and drops every CPU cache line over the first `len` bytes
/// of the dma-buf `fd` (§3: 0 of 40 fresh i915 targets wrong after it,
/// 40 of 40 without; clflushopt takes 0.4-3 ms for 1080p, 1.5-2.7 ms for 4K).
#[cfg(target_arch = "x86_64")]
fn flush_cpu_cache(fd: BorrowedFd<'_>, len: usize) -> Result<(), String> {
    use std::arch::x86_64::{__cpuid_count, _mm_clflush, _mm_mfence};
    const LINE: usize = 64;
    // SAFETY: a new read-only shared mapping, unmapped below.
    let map = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ,
            libc::MAP_SHARED,
            fd.as_raw_fd(),
            0,
        )
    };
    if map == libc::MAP_FAILED {
        return Err(format!(
            "mapping a copy target: {}",
            std::io::Error::last_os_error()
        ));
    }
    let base = map.cast::<u8>();
    let opt = __cpuid_count(7, 0).ebx & (1 << 23) != 0;
    for off in (0..len).step_by(LINE) {
        // SAFETY: `off < len`, inside the mapping; flushing has no other effect.
        unsafe {
            let p = base.add(off);
            if opt {
                std::arch::asm!("clflushopt [{0}]", in(reg) p, options(nostack, preserves_flags));
            } else {
                _mm_clflush(p);
            }
        }
    }
    // SAFETY: orders the flushes before the copy is submitted; `map` is
    // the mapping made above.
    unsafe {
        _mm_mfence();
        libc::munmap(map, len);
    }
    Ok(())
}

#[cfg(not(target_arch = "x86_64"))]
fn flush_cpu_cache(_: BorrowedFd<'_>, _: usize) -> Result<(), String> {
    Ok(())
}

impl Drop for VkCopy {
    fn drop(&mut self) {
        // Within limits: waiting for a hung device or a render that never
        // ends would block the compositor for good.
        if self.idle_within(WAIT_LIMIT_MS).is_err() {
            // Destroying objects the device may still use is undefined, and
            // so is destroying the instance before its device: leak both.
            tracing::warn!(
                device = self.name,
                "multi-GPU: leaking a lost or hung copy engine"
            );
            return;
        }
        // SAFETY: the last submission (on the one queue) is done, so
        // nothing uses these objects; the instance goes after its device.
        unsafe {
            for i in std::mem::take(&mut self.targets)
                .into_iter()
                .chain(std::mem::take(&mut self.sources))
            {
                release(&self.device, i);
            }
            if let Some((b, m, _)) = self.staging.take() {
                self.device.destroy_buffer(b, None);
                self.device.free_memory(m, None);
            }
            self.device.destroy_semaphore(self.acquire, None);
            self.device.destroy_semaphore(self.done, None);
            self.device.destroy_fence(self.fence, None);
            self.device.destroy_command_pool(self.pool, None);
            self.device.destroy_device(None);
            std::mem::ManuallyDrop::drop(&mut self.instance);
        }
    }
}

impl RendererSuper for VkCopy {
    type Error = VkError;
    type TextureId = VkTexture;
    type Framebuffer<'buffer> = VkTarget<'buffer>;
    type Frame<'frame, 'buffer>
        = VkFrame<'frame>
    where
        'buffer: 'frame,
        Self: 'frame;
}

impl Renderer for VkCopy {
    fn context_id(&self) -> ContextId<VkTexture> {
        self.context.clone()
    }

    fn downscale_filter(&mut self, _: TextureFilter) -> Result<(), VkError> {
        Ok(())
    }

    fn upscale_filter(&mut self, _: TextureFilter) -> Result<(), VkError> {
        Ok(())
    }

    fn set_debug_flags(&mut self, flags: DebugFlags) {
        self.debug = flags;
    }

    fn debug_flags(&self) -> DebugFlags {
        self.debug
    }

    fn render<'frame, 'buffer>(
        &'frame mut self,
        framebuffer: &'frame mut VkTarget<'buffer>,
        output_size: Size<i32, Physical>,
        dst_transform: Transform,
    ) -> Result<VkFrame<'frame>, VkError>
    where
        'buffer: 'frame,
    {
        Ok(VkFrame {
            target: framebuffer.id,
            code: framebuffer.code,
            transform: dst_transform,
            output_size,
            size: dst_transform.transform_size(output_size),
            ops: Vec::new(),
            source: None,
            wait: None,
            renderer: self,
        })
    }

    fn wait(&mut self, sync: &SyncPoint) -> Result<(), VkError> {
        sync.wait().map_err(|_| VkError("interrupted".into()))
    }
}

impl Bind<Dmabuf> for VkCopy {
    fn bind<'a>(&mut self, target: &'a mut Dmabuf) -> Result<VkTarget<'a>, VkError> {
        let found = self
            .targets
            .iter()
            .find(|t| t.dmabuf.upgrade().as_ref() == Some(&*target))
            .map(|t| (t.id, t.size, t.code));
        let (id, size, code) = match found {
            Some(f) => f,
            None => {
                // Buffers of an old swapchain go first.
                self.prune()?;
                let usage = match self.mode {
                    Mode::Push => Usage::BufferDst,
                    Mode::Pull => Usage::ImageDst,
                };
                let imported = self.import(target, usage)?;
                let f = (imported.id, imported.size, imported.code);
                self.targets.push(imported);
                f
            }
        };
        Ok(VkTarget {
            id,
            size,
            code,
            _buffer: std::marker::PhantomData,
        })
    }

    fn supported_formats(&self) -> Option<FormatSet> {
        Some(self.formats.clone())
    }
}

/// One frame into a bound target.
pub struct VkFrame<'frame> {
    renderer: &'frame mut VkCopy,
    target: u64,
    code: Fourcc,
    transform: Transform,
    output_size: Size<i32, Physical>,
    /// The output in element space (`output_size` transformed).
    size: Size<i32, Physical>,
    ops: Vec<Op>,
    /// The offscreen buffer the copies read (its import).
    source: Option<u64>,
    /// The render that filled it, when not done yet.
    wait: Option<OwnedFd>,
}

impl std::fmt::Debug for VkFrame<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VkFrame")
            .field("ops", &self.ops.len())
            .finish_non_exhaustive()
    }
}

impl VkFrame<'_> {
    /// Element-space rectangle → buffer pixels (as Pixman's frame does).
    fn to_buffer(&self, r: Rectangle<i32, Physical>) -> Rectangle<i32, BufferCoords> {
        let r = self.transform.transform_rect_in(r, &self.size);
        Rectangle::new((r.loc.x, r.loc.y).into(), (r.size.w, r.size.h).into())
    }

    /// Copies `damage` (relative to `dst`) of `source`, once the render
    /// behind `rendered` is done, into the target at the same place. One
    /// frame reads one source.
    pub fn copy(
        &mut self,
        source: &Dmabuf,
        rendered: &SyncPoint,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
    ) -> Result<(), VkError> {
        let id = self.renderer.source(source)?;
        match self.source {
            Some(s) if s != id => return Err(VkError("one source per frame".into())),
            Some(_) => {}
            None => {
                self.source = Some(id);
                if !rendered.is_reached() {
                    match rendered.export() {
                        Some(fd) => self.wait = Some(fd),
                        None => rendered
                            .wait()
                            .map_err(|_| VkError("waiting for the render".into()))?,
                    }
                }
            }
        }
        let bounds = Rectangle::<i32, BufferCoords>::from_size(
            (self.output_size.w, self.output_size.h).into(),
        );
        for d in damage {
            let mut r = *d;
            r.loc += dst.loc;
            if let Some(b) = self.to_buffer(r).intersection(bounds) {
                self.ops.push(Op::Copy(b));
            }
        }
        Ok(())
    }

    fn fill(
        &mut self,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        color: Color32F,
    ) {
        let word = pack(self.code, color);
        for d in damage {
            let mut r = *d;
            r.loc += dst.loc;
            let b = self.to_buffer(r);
            self.ops.push(Op::Fill(b, word));
        }
    }
}

impl Frame for VkFrame<'_> {
    type Error = VkError;
    type TextureId = VkTexture;

    fn context_id(&self) -> ContextId<VkTexture> {
        self.renderer.context.clone()
    }

    fn clear(&mut self, color: Color32F, at: &[Rectangle<i32, Physical>]) -> Result<(), VkError> {
        self.fill(Rectangle::from_size(self.size), at, color);
        Ok(())
    }

    /// Opaque only: the copy engine does not blend.
    fn draw_solid(
        &mut self,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        color: Color32F,
    ) -> Result<(), VkError> {
        self.fill(dst, damage, color);
        Ok(())
    }

    fn render_texture_from_to(
        &mut self,
        _: &VkTexture,
        _: Rectangle<f64, BufferCoords>,
        _: Rectangle<i32, Physical>,
        _: &[Rectangle<i32, Physical>],
        _: &[Rectangle<i32, Physical>],
        _: Transform,
        _: f32,
    ) -> Result<(), VkError> {
        Err(VkError(
            "the copy engine draws only the primary's frame".into(),
        ))
    }

    fn transformation(&self) -> Transform {
        self.transform
    }

    fn wait(&mut self, sync: &SyncPoint) -> Result<(), VkError> {
        sync.wait().map_err(|_| VkError("interrupted".into()))
    }

    fn finish(self) -> Result<SyncPoint, VkError> {
        let VkFrame {
            renderer,
            target,
            ops,
            source,
            wait,
            ..
        } = self;
        renderer.submit(target, &ops, source, wait)
    }
}

/// The primary's rendered frame as the one element of a secondary output:
/// its offscreen buffer `source`, the fence of the render that filled it,
/// and the damage history.
pub struct FrameElement<'a> {
    id: &'a Id,
    ring: &'a DamageRing,
    source: &'a Dmabuf,
    rendered: &'a SyncPoint,
}

impl<'a> FrameElement<'a> {
    pub fn new(
        id: &'a Id,
        ring: &'a DamageRing,
        source: &'a Dmabuf,
        rendered: &'a SyncPoint,
    ) -> Self {
        FrameElement {
            id,
            ring,
            source,
            rendered,
        }
    }
}

impl Element for FrameElement<'_> {
    fn id(&self) -> &Id {
        self.id
    }

    fn current_commit(&self) -> CommitCounter {
        self.ring.commit()
    }

    fn src(&self) -> Rectangle<f64, BufferCoords> {
        let s = self.ring.size();
        Rectangle::from_size((f64::from(s.w), f64::from(s.h)).into())
    }

    fn geometry(&self, _: Scale<f64>) -> Rectangle<i32, Physical> {
        Rectangle::from_size(self.ring.size())
    }

    fn damage_since(
        &self,
        _: Scale<f64>,
        commit: Option<CommitCounter>,
    ) -> DamageSet<i32, Physical> {
        match self.ring.since(commit) {
            Some(d) => DamageSet::from_slice(&d),
            None => DamageSet::from_slice(&[Rectangle::from_size(self.ring.size())]),
        }
    }

    fn opaque_regions(&self, _: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        OpaqueRegions::from_slice(&[Rectangle::from_size(self.ring.size())])
    }
}

impl RenderElement<VkCopy> for FrameElement<'_> {
    fn draw(
        &self,
        frame: &mut VkFrame<'_>,
        _: Rectangle<f64, BufferCoords>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        _: &[Rectangle<i32, Physical>],
    ) -> Result<(), VkError> {
        frame.copy(self.source, self.rendered, dst, damage)
    }
}

#[cfg(test)]
mod tests {
    //! The copy paths between real GPUs, on render nodes only: no card
    //! node is opened and no DRM master is taken. Each test skips when
    //! this machine lacks one of its GPUs.

    use std::os::fd::OwnedFd;
    use std::path::{Path, PathBuf};

    use smithay::backend::allocator::Allocator as _;
    use smithay::backend::allocator::dmabuf::AsDmabuf;
    use smithay::backend::allocator::gbm::{GbmAllocator, GbmBuffer, GbmBufferFlags, GbmDevice};
    use smithay::backend::egl::{EGLContext, EGLDisplay};
    use smithay::backend::renderer::ExportMem;
    use smithay::backend::renderer::damage::OutputDamageTracker;
    use smithay::backend::renderer::element::Kind;
    use smithay::backend::renderer::element::solid::SolidColorRenderElement;
    use smithay::backend::renderer::gles::GlesRenderer;
    use smithay::utils::DeviceFd;

    use super::*;

    const W: i32 = 256;
    const H: i32 = 64;
    const RED: u32 = 0xff0000;
    const GREEN: u32 = 0x00ff00;
    /// Frames per run: ten trips of the square across, each buffer of the
    /// 3-buffer swapchain repainted at age 3.
    const FRAMES: usize = 30;

    /// The square's place in frame `n`: it moves right, wrapping.
    fn xpos(n: usize) -> i32 {
        8 + (n as i32 * 40) % 200
    }

    /// A driver that aborts (Mesa does on a failed import) leaves no core
    /// dump behind.
    fn no_core_dumps() {
        // SAFETY: plain prctl on this process.
        unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) };
    }

    /// The render node bound to kernel driver `driver`.
    fn render_node(driver: &str) -> Option<PathBuf> {
        std::fs::read_dir("/sys/class/drm")
            .ok()?
            .flatten()
            .find_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                let link = std::fs::read_link(e.path().join("device/driver")).ok()?;
                (name.starts_with("renderD") && link.file_name()? == driver)
                    .then(|| Path::new("/dev/dri").join(name))
            })
    }

    struct Gpu {
        gbm: GbmDevice<DeviceFd>,
        node: DrmNode,
    }

    fn open(path: &Path) -> Gpu {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .expect("render node");
        Gpu {
            gbm: GbmDevice::new(DeviceFd::from(OwnedFd::from(file))).expect("GBM"),
            node: DrmNode::from_path(path).expect("DRM node"),
        }
    }

    fn gles(gpu: &Gpu) -> GlesRenderer {
        // SAFETY: the GBM device outlives the display (both live to the test's end).
        let display = unsafe { EGLDisplay::new(gpu.gbm.clone()) }.expect("EGL display");
        let context = EGLContext::new(&display).expect("EGL context");
        // SAFETY: a fresh context, used on this thread only.
        unsafe { GlesRenderer::new(context) }.expect("GLES")
    }

    fn square(x: i32) -> Rectangle<i32, Physical> {
        Rectangle::new((x, 8).into(), (16, 16).into())
    }

    fn expect_frame(pixels: &[u32], n: usize, what: &str) {
        expect_square(pixels, xpos(n), GREEN, &format!("{what}: frame {n}"));
    }

    /// Red with a `color` square at `x`.
    fn expect_square(pixels: &[u32], x0: i32, color: u32, what: &str) {
        for y in 0..H {
            for x in 0..W {
                let want = if square(x0).contains((x, y)) {
                    color
                } else {
                    RED
                };
                let got = pixels[(y * W + x) as usize];
                assert_eq!(got, want, "{what}, pixel ({x}, {y}): {got:06x}");
            }
        }
    }

    /// The pixels of a LINEAR Xrgb8888 buffer, through its driver's map.
    ///
    /// Not through the dma-buf's write-back mmap, and not through the
    /// secondary's GL: the copy engine's writes do not snoop CPU caches
    /// (measured, §7), so a cached read can return lines from before the
    /// copy. Mesa maps scanout buffers write-combined, which reads memory
    /// as the display engine does.
    fn read_mapped(bo: &GbmBuffer) -> Vec<u32> {
        bo.map(0, 0, W as u32, H as u32, |m| {
            let stride = m.stride() as usize;
            let bytes = m.buffer();
            let mut out = Vec::with_capacity((W * H) as usize);
            for y in 0..H as usize {
                for x in 0..W as usize {
                    let i = y * stride + x * 4;
                    let px = u32::from_le_bytes(bytes[i..i + 4].try_into().expect("4 bytes"));
                    out.push(px & 0xffffff);
                }
            }
            out
        })
        .expect("gbm map")
    }

    /// The pixels of any buffer `renderer` binds, read back through GL
    /// (top row first, as the screenshot code writes them).
    fn read_gl(renderer: &mut GlesRenderer, buffer: &mut Dmabuf) -> Vec<u32> {
        let fb = renderer.bind(buffer).expect("bind for readback");
        let mapping = renderer
            .copy_framebuffer(&fb, Rectangle::from_size((W, H).into()), Fourcc::Abgr8888)
            .expect("read back");
        drop(fb);
        let bytes = renderer.map_texture(&mapping).expect("map").to_vec();
        let mut out = Vec::with_capacity((W * H) as usize);
        for y in 0..H as usize {
            for x in 0..W as usize {
                let i = (y * W as usize + x) * 4;
                // Abgr8888 is R, G, B, A in memory.
                out.push(
                    u32::from(bytes[i]) << 16
                        | u32::from(bytes[i + 1]) << 8
                        | u32::from(bytes[i + 2]),
                );
            }
        }
        out
    }

    /// One output on a copy path, driven as `udev.rs` drives it: the
    /// primary renders the scene (a square over red) into the output's
    /// offscreen buffer at age 1, the damage goes into its ring, and the
    /// copy engine repaints the next buffer of a 3-buffer swapchain at its
    /// age from that offscreen buffer.
    struct Pipe {
        source: Dmabuf,
        chain: Vec<Dmabuf>,
        color: Color32F,
        src_tracker: OutputDamageTracker,
        dst_tracker: OutputDamageTracker,
        ring: DamageRing,
        frame_id: Id,
        square_id: Id,
        commit: CommitCounter,
        x: Option<i32>,
        rendered: SyncPoint,
        last_used: Vec<Option<usize>>,
        frames: usize,
    }

    impl Pipe {
        fn new(source: Dmabuf, chain: Vec<Dmabuf>, color: Color32F) -> Pipe {
            Pipe {
                source,
                last_used: vec![None; chain.len()],
                chain,
                color,
                src_tracker: OutputDamageTracker::new((W, H), 1.0, Transform::Normal),
                dst_tracker: OutputDamageTracker::new((W, H), 1.0, Transform::Normal),
                ring: DamageRing::new((W, H).into()),
                frame_id: Id::new(),
                square_id: Id::new(),
                commit: CommitCounter::default(),
                x: None,
                rendered: SyncPoint::signaled(),
                frames: 0,
            }
        }

        /// A frame with the square at `x` (the scene is unchanged when `x`
        /// is): returns the swapchain slot repainted, its age and the
        /// pixels copied.
        fn step(
            &mut self,
            primary: &mut GlesRenderer,
            copy: &mut VkCopy,
            x: i32,
        ) -> (usize, usize, u64) {
            let n = self.frames;
            self.frames += 1;
            if self.x != Some(x) {
                self.commit.increment();
                self.x = Some(x);
            }
            let element = SolidColorRenderElement::new(
                self.square_id.clone(),
                square(x),
                self.commit,
                self.color,
                Kind::Unspecified,
            );
            primary
                .wait(&copy.last_copy())
                .expect("wait for the last copy");
            let (damage, rendered) = {
                let mut fb = primary
                    .bind(&mut self.source)
                    .expect("bind the offscreen buffer");
                let res = self
                    .src_tracker
                    .render_output(
                        primary,
                        &mut fb,
                        usize::from(n > 0),
                        &[element],
                        Color32F::new(1.0, 0.0, 0.0, 1.0),
                    )
                    .expect("primary render");
                (res.damage.cloned(), res.sync)
            };
            if let Some(d) = damage.filter(|d| !d.is_empty()) {
                self.ring.push(d);
                self.rendered = rendered;
            }
            let slot = n % self.chain.len();
            let age = self.last_used[slot].map_or(0, |u| n - u);
            self.last_used[slot] = Some(n);
            let elements = [FrameElement::new(
                &self.frame_id,
                &self.ring,
                &self.source,
                &self.rendered,
            )];
            let done = {
                let mut fb = copy
                    .bind(&mut self.chain[slot])
                    .expect("bind the swapchain buffer");
                self.dst_tracker
                    .render_output(copy, &mut fb, age, &elements, Color32F::BLACK)
                    .expect("copy")
                    .sync
            };
            done.wait().expect("copy fence");
            (slot, age, copy.stats().copied_pixels)
        }
    }

    /// Runs [`FRAMES`] frames of the moving green square through one
    /// [`Pipe`]; `check` reads a swapchain buffer back. Returns the age
    /// and pixels copied per frame.
    fn run_frames(
        primary: &mut GlesRenderer,
        copy: &mut VkCopy,
        source: Dmabuf,
        chain: Vec<Dmabuf>,
        mut check: impl FnMut(usize, &mut Dmabuf, usize),
    ) -> Vec<(usize, u64)> {
        let mut pipe = Pipe::new(source, chain, Color32F::new(0.0, 1.0, 0.0, 1.0));
        let mut copied = Vec::new();
        for n in 0..FRAMES {
            let (slot, age, pixels) = pipe.step(primary, copy, xpos(n));
            copied.push((age, pixels));
            check(slot, &mut pipe.chain[slot], n);
        }
        copied
    }

    /// Ages 0 copy the frame; at age 3 only the last three frames' damage
    /// moves (MG1), and the result is still exact.
    fn assert_damage_proportional(copied: &[(usize, u64)]) {
        let full = (W * H) as u64;
        for &(age, pixels) in copied {
            if age == 0 {
                assert_eq!(pixels, full, "a new buffer gets the whole frame");
            } else {
                assert!(
                    pixels < full / 4,
                    "age {age} copied {pixels} of {full} pixels"
                );
            }
        }
        assert!(copied.iter().any(|&(age, _)| age == 3));
    }

    /// NVIDIA renders; its copy engine writes the secondary's LINEAR
    /// scanout buffers, which the CPU reads back here.
    fn push_to(driver: &str) {
        let _vulkan = vulkan_test_lock();
        no_core_dumps();
        let (Some(nv), Some(other)) = (render_node("nvidia"), render_node(driver)) else {
            eprintln!("skipped: needs NVIDIA and {driver} render nodes");
            return;
        };
        let primary = open(&nv);
        let secondary = open(&other);
        let mut renderer = gles(&primary);
        let mut copy = VkCopy::new(primary.node, Mode::Push)
            .expect("NVIDIA copy engine")
            .cached_targets(crate::backend::multigpu::cpu_cached(driver));
        let code = Fourcc::Xrgb8888;
        let modifiers = copy.source_modifiers(code, renderer.egl_context().dmabuf_render_formats());
        assert!(
            !modifiers.is_empty(),
            "NVIDIA renders no modifier its copy engine reads"
        );
        let source = GbmAllocator::new(primary.gbm.clone(), GbmBufferFlags::RENDERING)
            .create_buffer(W as u32, H as u32, code, &modifiers)
            .expect("offscreen buffer")
            .export()
            .expect("export");
        let linear = Format {
            code,
            modifier: Modifier::Linear,
        };
        assert!(
            copy.supported_formats()
                .is_some_and(|f| f.contains(&linear))
        );
        let mut alloc = GbmAllocator::new(secondary.gbm.clone(), GbmBufferFlags::SCANOUT);
        let bos: Vec<GbmBuffer> = (0..3)
            .map(|_| {
                alloc
                    .create_buffer(W as u32, H as u32, code, &[Modifier::Linear])
                    .expect("secondary scanout buffer")
            })
            .collect();
        let chain: Vec<Dmabuf> = bos.iter().map(|b| b.export().expect("export")).collect();
        let copied = run_frames(&mut renderer, &mut copy, source, chain, |slot, _, n| {
            expect_frame(&read_mapped(&bos[slot]), n, driver)
        });
        assert_damage_proportional(&copied);
    }

    #[test]
    fn push_nvidia_to_intel() {
        push_to("i915");
    }

    #[test]
    fn push_nvidia_to_amd() {
        push_to("amdgpu");
    }

    /// Intel renders LINEAR; NVIDIA's copy engine reads it into
    /// NVIDIA-allocated scanout buffers, read back by NVIDIA's GL.
    #[test]
    fn pull_intel_to_nvidia() {
        let _vulkan = vulkan_test_lock();
        no_core_dumps();
        let (Some(intel), Some(nv)) = (render_node("i915"), render_node("nvidia")) else {
            eprintln!("skipped: needs Intel and NVIDIA render nodes");
            return;
        };
        let primary = open(&intel);
        let secondary = open(&nv);
        let mut renderer = gles(&primary);
        let mut reader = gles(&secondary);
        let mut copy = VkCopy::new(secondary.node, Mode::Pull).expect("NVIDIA copy engine");
        let code = Fourcc::Xrgb8888;
        let modifiers = copy.source_modifiers(code, renderer.egl_context().dmabuf_render_formats());
        assert_eq!(modifiers, [Modifier::Linear]);
        let source = GbmAllocator::new(primary.gbm.clone(), GbmBufferFlags::RENDERING)
            .create_buffer(W as u32, H as u32, code, &modifiers)
            .expect("offscreen buffer")
            .export()
            .expect("export");
        let targets: Vec<Modifier> = copy
            .supported_formats()
            .unwrap_or_default()
            .iter()
            .filter(|f| f.code == code)
            .map(|f| f.modifier)
            .collect();
        let mut alloc = GbmAllocator::new(secondary.gbm.clone(), GbmBufferFlags::SCANOUT);
        let chain: Vec<Dmabuf> = (0..3)
            .map(|_| {
                alloc
                    .create_buffer(W as u32, H as u32, code, &targets)
                    .expect("NVIDIA scanout buffer")
                    .export()
                    .expect("export")
            })
            .collect();
        let copied = run_frames(&mut renderer, &mut copy, source, chain, |_, b, n| {
            expect_frame(&read_gl(&mut reader, b), n, "nvidia GL")
        });
        assert_damage_proportional(&copied);
    }

    /// Two monitors on one copy-path card: each swapchain gets its own
    /// output's frame, also when its new buffers are painted in frames
    /// where only the other output changed (one shared source would paint
    /// output A into B). When B goes, the next frame releases its imports.
    #[test]
    fn two_outputs_share_a_copy_engine() {
        let _vulkan = vulkan_test_lock();
        no_core_dumps();
        let driver = if render_node("i915").is_some() {
            "i915"
        } else {
            "amdgpu"
        };
        let (Some(nv), Some(other)) = (render_node("nvidia"), render_node(driver)) else {
            eprintln!("skipped: needs NVIDIA and {driver} render nodes");
            return;
        };
        const BLUE: u32 = 0x0000ff;
        const B_X: i32 = 120;
        let primary = open(&nv);
        let secondary = open(&other);
        let mut renderer = gles(&primary);
        let mut copy = VkCopy::new(primary.node, Mode::Push)
            .expect("NVIDIA copy engine")
            .cached_targets(crate::backend::multigpu::cpu_cached(driver));
        let code = Fourcc::Xrgb8888;
        let modifiers = copy.source_modifiers(code, renderer.egl_context().dmabuf_render_formats());
        let offscreen = || {
            GbmAllocator::new(primary.gbm.clone(), GbmBufferFlags::RENDERING)
                .create_buffer(W as u32, H as u32, code, &modifiers)
                .expect("offscreen buffer")
                .export()
                .expect("export")
        };
        let mut alloc = GbmAllocator::new(secondary.gbm.clone(), GbmBufferFlags::SCANOUT);
        let mut swapchain = || {
            let bos: Vec<GbmBuffer> = (0..3)
                .map(|_| {
                    alloc
                        .create_buffer(W as u32, H as u32, code, &[Modifier::Linear])
                        .expect("secondary scanout buffer")
                })
                .collect();
            let chain: Vec<Dmabuf> = bos.iter().map(|b| b.export().expect("export")).collect();
            (bos, chain)
        };
        let (bos_a, chain_a) = swapchain();
        let (bos_b, chain_b) = swapchain();
        let mut a = Pipe::new(offscreen(), chain_a, Color32F::new(0.0, 1.0, 0.0, 1.0));
        let mut b = Pipe::new(offscreen(), chain_b, Color32F::new(0.0, 0.0, 1.0, 1.0));
        for n in 0..FRAMES {
            let (slot, _, _) = a.step(&mut renderer, &mut copy, xpos(n));
            expect_frame(&read_mapped(&bos_a[slot]), n, "output A");
            // B's scene never changes after its first frame.
            let (slot, _, _) = b.step(&mut renderer, &mut copy, B_X);
            let what = format!("output B: frame {n}");
            expect_square(&read_mapped(&bos_b[slot]), B_X, BLUE, &what);
        }
        assert_eq!((copy.sources.len(), copy.targets.len()), (2, 6));
        drop(b);
        let (slot, _, _) = a.step(&mut renderer, &mut copy, xpos(FRAMES));
        expect_frame(&read_mapped(&bos_a[slot]), FRAMES, "output A after B went");
        assert_eq!((copy.sources.len(), copy.targets.len()), (1, 3));
    }

    /// A fence that never signals stops the wait after the limit, so a
    /// hung secondary cannot freeze the compositor's thread.
    #[test]
    fn fence_waits_are_bounded() {
        let mut fds = [0; 2];
        // SAFETY: two ints for the pipe's ends.
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        // SAFETY: fresh fds from pipe2, each owned once.
        let (read, write) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        let pending = SyncFile(read);
        let started = std::time::Instant::now();
        assert!(!pending.is_signaled());
        assert!(pending.wait().is_err());
        let took = started.elapsed();
        assert!(
            took >= std::time::Duration::from_millis(WAIT_LIMIT_MS as u64 - 50),
            "{took:?}"
        );
        assert!(
            took < std::time::Duration::from_millis(WAIT_LIMIT_MS as u64 + 500),
            "{took:?}"
        );
        // SAFETY: one byte from a valid buffer to the pipe's write end.
        assert_eq!(
            unsafe { libc::write(write.as_raw_fd(), [1u8].as_ptr().cast(), 1) },
            1
        );
        assert!(pending.is_signaled());
        assert!(pending.wait().is_ok());
    }

    /// A pipe's two ends: the read end is a fence that signals when a byte
    /// is written.
    fn pipe() -> (OwnedFd, OwnedFd) {
        let mut fds = [0; 2];
        // SAFETY: two ints for the pipe's ends.
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        // SAFETY: fresh fds from pipe2, each owned once.
        unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) }
    }

    fn signal(write: &OwnedFd) {
        // SAFETY: one byte from a valid buffer to the pipe's write end.
        assert_eq!(
            unsafe { libc::write(write.as_raw_fd(), [1u8].as_ptr().cast(), 1) },
            1
        );
    }

    /// A submission whose source the primary is still rendering (a GPU
    /// job beside the desktop) makes the copy engine busy, not lost, and
    /// the frame path does not wait for it; once the render is done the
    /// copy is.
    #[test]
    fn a_slow_primary_render_is_not_a_lost_copy_engine() {
        let _vulkan = vulkan_test_lock();
        no_core_dumps();
        let Some(nv) = render_node("nvidia") else {
            eprintln!("skipped: needs an NVIDIA render node");
            return;
        };
        let mut copy = VkCopy::new(open(&nv).node, Mode::Push).expect("NVIDIA copy engine");
        // The copy itself done at once: an empty submission signals the fence.
        // SAFETY: the queue and the unsignalled fence belong to this device.
        unsafe { copy.device.queue_submit(copy.queue, &[], copy.fence) }.expect("empty submit");
        let (read, write) = pipe();
        copy.pending = true;
        copy.render = Some(SyncFile(read));
        let started = std::time::Instant::now();
        assert!(copy.idle().is_err());
        assert!(started.elapsed() < std::time::Duration::from_millis(100));
        assert!(copy.is_busy() && !copy.is_lost());
        signal(&write);
        copy.idle().expect("the copy, once the render is done");
        assert!(!copy.is_busy() && !copy.is_lost() && !copy.pending);
    }

    /// Dropping a copy engine whose last copy never finishes, or whose
    /// source render never does, returns within the limits and leaks the
    /// device (and its instance) instead of blocking the compositor.
    #[test]
    fn dropping_a_hung_copy_engine_is_bounded() {
        let _vulkan = vulkan_test_lock();
        no_core_dumps();
        let Some(nv) = render_node("nvidia") else {
            eprintln!("skipped: needs an NVIDIA render node");
            return;
        };
        let node = open(&nv).node;
        let limit = std::time::Duration::from_millis(WAIT_LIMIT_MS as u64 + 500);
        // The copy never finishes: its fence is never submitted.
        let mut hung = VkCopy::new(node, Mode::Push).expect("NVIDIA copy engine");
        hung.pending = true;
        let started = std::time::Instant::now();
        drop(hung);
        assert!(started.elapsed() < limit, "{:?}", started.elapsed());
        // The render it waits for never ends.
        let mut waiting = VkCopy::new(node, Mode::Push).expect("NVIDIA copy engine");
        let (read, _write) = pipe();
        waiting.pending = true;
        waiting.render = Some(SyncFile(read));
        let started = std::time::Instant::now();
        drop(waiting);
        assert!(started.elapsed() < limit, "{:?}", started.elapsed());
    }

    #[test]
    fn pack_matches_the_formats() {
        let c = Color32F::new(1.0, 0.0, 0.0, 1.0);
        assert_eq!(pack(Fourcc::Xrgb8888, c), 0xffff0000);
        assert_eq!(pack(Fourcc::Abgr8888, c), 0xff0000ff);
        assert_eq!(pack(Fourcc::Argb2101010, c), 0xfff00000);
        assert_eq!(pack(Fourcc::Abgr2101010, c), 0xc00003ff);
    }
}
