// SPDX-License-Identifier: GPL-2.0-only OR MIT
//! G18 (J873, T8152/G18G) DRM render-node adapter.
//!
//! A structural copy of the M5 adapter (`m5_drm.rs`): synchronous
//! submission, one hardware command per submit, out-fences signalled by a
//! publication guard. It differs where G18 differs:
//! - render commands go through `g18_application` to a job sink the G18
//!   runtime implements, not through a captured reference profile;
//! - `map_timestamp_buffer` is implemented (contract K8), so Mesa's G18G
//!   screen exposes timer queries and with them GL 3.3-4.6;
//! - compute is refused unless the adapter is built with `admit_compute`.
//!
//! The adapter holds no firmware state. Everything it needs from the live
//! G18 session goes through [`G18DrmRuntime`].
//!
//! [`asahi_gem_prime_import`] is independent of G18: it is the
//! `drm_driver.gem_prime_import` hook that stops foreign dma-bufs from
//! becoming bare shmem objects which asahi ioctls then misread.

use core::ops::{Deref, Range};
use core::ptr::NonNull;
use core::sync::atomic::{fence, AtomicBool, AtomicI32, Ordering};
use kernel::{bindings, c_str, macros::vtable, new_condvar, new_mutex, new_work, prelude::*, static_lock_class,
    dma_fence::{Fence, FenceContexts, FenceObject, FenceOps, RawDmaFence, UserFence},
    sync::{Arc, CondVar, Mutex}, time::{Delta, Instant, Monotonic}, uapi, workqueue, xarray};
use crate::{alloc, drm_gpu::{DrmGpu, DrmGpuParams}, file, g17_uapi,
    g18_address_map as va,
    g18_application::{self, G18ApplicationRefusal, G18RenderJobSink, G18RenderRetirement},
    gem, gpu, hw, m5_vm, mmu, queue};

const USER_END: u64 = (1 << 42) - 2 * mmu::UAT_PGSZ as u64;
/// `DRM_ASAHI_COMPUTE_USES_TEXTURE_STATE`: the dispatch binds texture or image
/// state, so the command takes the native texture compute mode (d62a,
/// `g18_application_compute_resources.rs`). The only compute flag G18 admits.
/// Spelled as its value, `(1 << 1)` in include/uapi/drm/asahi_drm.h, because
/// the incremental module build reuses pinned bindgen output that predates it.
const G18_COMPUTE_TEXTURE_STATE: u32 = 1 << 1;

// Identity Mesa's G18G bring-up gate accepts (`agx_chip.c:471-477`) and the
// drm-shim `g18g` profile publishes (`asahi_noop.c:129-147`), measured on
// J873: two clusters of six cores (ioreg core_mask_list=(63,63)).
const G18_CHIP_ID: u32 = 0x8152;
const G18_CLUSTERS: u32 = 2;
const G18_CORES_PER_CLUSTER: u32 = 6;
const G18_CORE_MASK: u32 = 0x3f;
const G18_USC_GENERATION: u32 = 3;
/// Revision B1, what the Linux SGX ID probe decodes on J873. Used only when
/// the runtime supplies no observed identity.
const G18_REVISION_B1: u32 = hw::GpuRevision::B1 as u32;
/// `DRM_ASAHI_GPU_HAL_300`: the UAPI has no HAL400 value yet and Mesa's
/// G18G gate requires 300. Apple's kext is PI_400.
const G18_UAPI_HAL_GENERATION: u32 = 300;

/// Kernel-VM window for K8 timestamp buffers. It must stay outside every
/// fixed G18 reservation; the assertion below re-checks that whenever the
/// address map changes.
pub(crate) const G18_TIMESTAMP_KERNEL_RANGE: Range<u64> =
    (va::KERNEL_BASE + 0xc600_0000)..(va::KERNEL_BASE + 0xc700_0000);

const fn timestamp_range_is_free() -> bool {
    let (start, end) = (G18_TIMESTAMP_KERNEL_RANGE.start, G18_TIMESTAMP_KERNEL_RANGE.end);
    let mut i = 0;
    while i < va::REGIONS.len() {
        let region = va::REGIONS[i];
        if start < region.base + region.bytes && region.base < end {
            return false;
        }
        i += 1;
    }
    true
}
const _: () = assert!(timestamp_range_is_free());

static QUEUE_NAME: &CStr = c_str!("g18_queue");
static QUEUE_CLASS_KEY: Pin<&'static kernel::sync::LockClassKey> = static_lock_class!();

/// What the adapter needs from the live G18 session. The conductor
/// implements it over the G18 runtime once firmware and the graphics
/// queues are up (see `hv/G18-DRM-ADAPTER.md`).
pub(crate) trait G18DrmRuntime: G18RenderJobSink {
    /// Any crash, fault or quarantine that ends submission for this boot.
    fn is_crashed(&self) -> bool;
    /// VM_CREATE: a user VM in the session UAT. The adapter has already
    /// checked `kernel_range` against the M5/Mesa compact contract.
    fn new_user_vm(&self, id: u64, kernel_range: Range<u64>) -> Result<mmu::Vm>;
    /// K8: map a timestamp BO range. [`map_timestamp_buffer_in`] is the
    /// intended implementation.
    fn map_timestamp_buffer(&self, bo: gem::ObjectRef, range: Range<usize>)
        -> Result<mmu::KernelMapping>;
    /// Compute (K1). Only called when the adapter admits compute.
    fn submit_compute(&self, _vm: &mmu::Vm, _command: &g17_uapi::TranslatedComputeCommand)
        -> Result<G18RenderRetirement> {
        Err(ENOTSUPP)
    }
}

/// K8 mapping for [`G18DrmRuntime::map_timestamp_buffer`]: the G17P manager
/// body (`g17_manager.rs:3949-3962`) in the G18 kernel VM, inside
/// [`G18_TIMESTAMP_KERNEL_RANGE`]. The adapter writes timestamps through the
/// mapping's CPU view; the firmware-shared GPU view is what the file layer
/// retains and what firmware-written timestamps will use later.
pub(crate) fn map_timestamp_buffer_in(uat: &mmu::Uat, mut bo: gem::ObjectRef,
    range: Range<usize>) -> Result<mmu::KernelMapping> {
    bo.map_range_into_range(uat.kernel_vm(), range, G18_TIMESTAMP_KERNEL_RANGE,
        mmu::UAT_PGSZ as u64, mmu::PROT_FW_SHARED_RW, false)
}

/// Adapter options fixed at registration.
#[derive(Debug, Copy, Clone, Default)]
pub(crate) struct G18DrmConfig {
    /// Admit compute commands (module parameter `g18_admit_compute`, default 1).
    pub(crate) admit_compute: bool,
    /// Largest compute control stream admitted, in bytes (module parameter
    /// `g18_compute_stream_bytes`, default 48). Zero, the `Default` value, means the 48 byte base profile.
    pub(crate) compute_stream_bytes: u64,
    /// Admit exactly the native 4x MSAA render set (module parameter
    /// `g18_admit_msaa4`, default 0; msaa163). Off refuses every
    /// multisampled render as before.
    pub(crate) admit_msaa4: bool,
    /// Admit renders carrying `DRM_ASAHI_RENDER_G18_RESOURCES` (module
    /// parameter `g18_admit_graphics_scratch`, default 0). Off leaves the
    /// feature unadvertised and refuses the flag, so Mesa keeps refusing
    /// draws whose programs need a thread-private frame.
    pub(crate) admit_graphics_scratch: bool,
    /// Default queues to async submit when out_sync_count > 0 (`g18_async_submit`).
    pub(crate) async_submit_default: bool,
}

pub(crate) struct G18DrmGpu {
    runtime: Arc<dyn G18DrmRuntime>,
    /// Serializes job-sink calls across every queue of this device.
    submit_lock: Arc<Mutex<()>>,
    jobs: Arc<JobQueue>,
    config: G18DrmConfig,
    revision: u32,
    ids: gpu::SequenceIDs,
}

impl G18DrmGpu {
    /// `observed` is the SGX identity read after firmware start, if the
    /// runtime has one. It must match the published topology exactly.
    pub(crate) fn new(runtime: Arc<dyn G18DrmRuntime>, observed: Option<&hw::GpuIdConfig>,
        config: G18DrmConfig) -> Result<Self> {
        let revision = match observed {
            Some(id) => {
                if id.gpu_gen != hw::GpuGen::G18 || id.gpu_variant != hw::GpuVariant::G
                    || id.num_dies != 1 || id.num_clusters != G18_CLUSTERS
                    || id.num_cores != G18_CORES_PER_CLUSTER
                    || id.usc_generation != G18_USC_GENERATION
                    || id.core_masks.as_slice() != [G18_CORE_MASK; G18_CLUSTERS as usize] {
                    pr_err!("G18_DRM: observed identity {:?} is not the J873 G18G topology\n", id);
                    return Err(ENODEV);
                }
                id.gpu_rev as u32
            }
            None => G18_REVISION_B1,
        };
        let submit_lock = Arc::pin_init(new_mutex!(()), GFP_KERNEL)?;
        let jobs = JobQueue::new()?;
        Ok(Self { runtime, submit_lock, jobs, config, revision, ids: Default::default() })
    }

    pub(crate) fn jobs_handle(&self) -> Arc<JobQueue> {
        self.jobs.clone()
    }
}

impl Drop for G18DrmGpu {
    fn drop(&mut self) {
        self.jobs.shut_down();
    }
}

/// Ensures the G18 async job worker is drained and destroyed before the
/// firmware session stops during driver unbind / `rmmod asahi`.
pub(crate) struct G18DrmShutdown {
    jobs: Arc<JobQueue>,
    owner: Arc<dyn crate::driver::G18Runtime>,
}

impl G18DrmShutdown {
    pub(crate) fn new(jobs: Arc<JobQueue>, owner: Arc<dyn crate::driver::G18Runtime>) -> Self {
        Self { jobs, owner }
    }
}

impl crate::driver::G18Runtime for G18DrmShutdown {
    fn shutdown(&self) {
        self.jobs.shut_down();
        self.owner.shutdown();
    }
}

impl DrmGpu for G18DrmGpu {
    fn init(&self) -> Result {
        if self.is_crashed() { Err(ENODEV) } else { Ok(()) }
    }
    fn ids(&self) -> &gpu::SequenceIDs { &self.ids }
    fn is_crashed(&self) -> bool { self.runtime.is_crashed() }
    fn supports_vm_status(&self) -> bool { true }
    fn supports_g18_graphics_scratch(&self) -> bool { self.config.admit_graphics_scratch }
    fn supports_g18_native_tile_samples(&self) -> bool { true }
    fn supports_async_submit(&self) -> bool { true }
    fn submission_error(&self) -> i32 { if self.is_crashed() { EIO.to_errno() } else { 0 } }
    fn update_globals(&self) {}
    fn params(&self) -> Result<DrmGpuParams> {
        let mut core_masks = [0; uapi::DRM_ASAHI_MAX_CLUSTERS as usize];
        for mask in core_masks.get_mut(..G18_CLUSTERS as usize).ok_or(EIO)? {
            *mask = G18_CORE_MASK;
        }
        Ok(DrmGpuParams {
            gpu_generation: hw::GpuGen::G18 as u32,
            gpu_variant: hw::GpuVariant::G as u32,
            gpu_revision: self.revision,
            chip_id: G18_CHIP_ID,
            num_dies: 1,
            num_clusters_total: G18_CLUSTERS,
            num_cores_per_cluster: G18_CORES_PER_CLUSTER,
            core_masks,
            // No G18 clock policy is implemented by this adapter.
            max_frequency_khz: 0,
            usc_generation: G18_USC_GENERATION,
            gpu_hal_generation: G18_UAPI_HAL_GENERATION,
            max_commands_per_submission: file::MAX_COMMANDS_PER_SUBMISSION,
        })
    }
    fn user_range(&self) -> Result<Range<u64>> { Ok(mmu::UAT_PGSZ as u64..USER_END) }
    fn unknown_page(&self) -> Result<u64> { Ok(USER_END) }
    /// `DRM_IOCTL_ASAHI_GET_TIME` scales CNTPCT_EL0 by this rate
    /// (`file.rs:1225-1241`); report the counter's own frequency, as G17P
    /// does (`g17_drm.rs:1209-1222`). J873 runs it at 24 MHz.
    fn base_clock_hz(&self) -> u32 { counter_frequency() as u32 }
    fn new_vm(&self, kernel_range: Range<u64>) -> Result<mmu::Vm> {
        if self.is_crashed() { return Err(ENODEV); }
        m5_vm::compact_range(&kernel_range).ok_or(EINVAL)?;
        self.runtime.new_user_vm(self.ids.vm.next(), kernel_range)
    }
    fn new_queue(&self, vm: mmu::Vm,
        _ualloc: Arc<Mutex<alloc::DefaultAllocator>>,
        _ualloc_priv: Arc<Mutex<alloc::DefaultAllocator>>,
        priority: u32, usc_exec_base: u64) -> Result<KBox<dyn queue::Queue>> {
        if priority > 3 { return Err(EINVAL); }
        let window = g17_uapi::QueueUscWindow {
            base: usc_exec_base, user_start: m5_vm::DRIVER_BASE, user_end: USER_END,
        };
        window.validate().map_err(|_| EINVAL)?;
        let queue = G18Queue {
            runtime: self.runtime.clone(), submit_lock: self.submit_lock.clone(),
            config: self.config, vm, window,
            fences: FenceContexts::new(1, QUEUE_NAME, QUEUE_CLASS_KEY)?,
            jobs: self.jobs.clone(),
            failed: Arc::new(AtomicI32::new(0), GFP_KERNEL)?,
            asynchronous: self.config.async_submit_default,
            recent: [0; QUEUE_DEPTH],
            next: 0,
            last: 0,
        };
        Ok(KBox::new(queue, GFP_KERNEL)?)
    }
    /// K8. Mesa binds `128 * sizeof(struct agx_timestamps)` of a WRITEBACK
    /// BO at screen creation and enables timer queries only if this works.
    fn map_timestamp_buffer(&self, bo: gem::ObjectRef, range: Range<usize>)
        -> Result<mmu::KernelMapping> {
        if self.is_crashed() { return Err(ENODEV); }
        if range.is_empty() { return Err(EINVAL); }
        self.runtime.map_timestamp_buffer(bo, range)
    }
}

/// CNTFRQ_EL0, or Apple's 24 MHz if boot firmware left it unprogrammed:
/// GET_TIME divides by this rate (`file.rs:1225-1229`) and must never see 0.
fn counter_frequency() -> u64 {
    let frequency: u64;
    // SAFETY: CNTFRQ_EL0 is a read-only system register.
    unsafe { core::arch::asm!("mrs {x}, CNTFRQ_EL0", x = out(reg) frequency) };
    if frequency == 0 { 24_000_000 } else { frequency }
}

/// The counter `DRM_IOCTL_ASAHI_GET_TIME` reads, ordered after prior code.
fn counter_ticks() -> u64 {
    let ticks: u64;
    // SAFETY: the ISB only orders the read; CNTPCT_EL0 is read-only.
    unsafe { core::arch::asm!("isb", "mrs {x}, CNTPCT_EL0", x = out(reg) ticks) };
    ticks
}

/// GET_TIME's conversion (`file.rs:1225-1241`): floor(ticks * 1e9 / f), the
/// same rational as its gcd-reduced form. Split at whole seconds so no step
/// overflows (the remainder term is below f * 1e9 < 2^64 for any u32 rate)
/// and no 128-bit division (`__udivti3`) reaches the module.
fn ticks_to_ns(ticks: u64, frequency: u64) -> u64 {
    const NSEC_PER_SEC: u64 = 1_000_000_000;
    (ticks / frequency).wrapping_mul(NSEC_PER_SEC)
        .wrapping_add(ticks % frequency * NSEC_PER_SEC / frequency)
}

struct G18SubmissionFence;
#[vtable]
impl FenceOps for G18SubmissionFence {
    fn get_driver_name<'a>(self: &'a FenceObject<Self>) -> &'a CStr { c_str!("asahi") }
    fn get_timeline_name<'a>(self: &'a FenceObject<Self>) -> &'a CStr { c_str!("g18-submit") }
}

/// Keep the original sync vector: creating a second output list would add an
/// allocation failure after userspace has already supplied its wait targets.
/// Dropped unaccepted, it signals the fence with `result` and installs it.
struct OutputPublication {
    fence: Option<UserFence<G18SubmissionFence>>,
    syncs: KVec<file::SyncItem>,
    input_count: usize,
    result: Result,
}

impl OutputPublication {
    fn install(&mut self) {
        let Some(fence) = &self.fence else { return };
        let fence = Fence::from_fence(fence);
        for mut sync in self.syncs.drain(self.input_count..) {
            if let Some(chain) = sync.chain_fence.take() {
                sync.syncobj.add_point(chain, &fence, sync.timeline_value);
            } else { sync.syncobj.replace_fence(Some(&fence)); }
        }
    }

    fn input_fences(&self) -> Result<KVec<Fence>> {
        let mut fences = KVec::new();
        for sync in &self.syncs[..self.input_count] {
            if let Some(fence) = &sync.fence {
                fences.push(Fence::from_fence(fence), GFP_KERNEL)?;
            }
        }
        Ok(fences)
    }

    fn accept(mut self) -> JobFence {
        self.install();
        JobFence { fence: self.fence.take(), result: Err(ECANCELED) }
    }
}

impl Drop for OutputPublication {
    fn drop(&mut self) {
        let Some(fence) = &self.fence else { return };
        if let Err(error) = self.result { fence.set_error(error); }
        fence.signal();
        self.install();
    }
}

/// An accepted job's installed output fence. Signals, with `result`, on drop.
struct JobFence {
    fence: Option<UserFence<G18SubmissionFence>>,
    result: Result,
}

impl Drop for JobFence {
    fn drop(&mut self) {
        let Some(fence) = &self.fence else { return };
        if let Err(error) = self.result { fence.set_error(error); }
        fence.signal();
    }
}

/// Ordered workqueue with WQ_MEM_RECLAIM (required because jobs signal dma_fences
/// that memory reclaim can wait on). Uses exported vmlinux helpers directly so
/// asahi.ko stays drop-in compatible with the running 7.1.12 kernel.
struct ReclaimWorkQueue(NonNull<bindings::workqueue_struct>);

impl ReclaimWorkQueue {
    fn new(name: &CStr) -> Result<Self> {
        // SAFETY: `name` is a valid NUL-terminated string; C copies it.
        let ptr = unsafe {
            bindings::alloc_ordered_workqueue(name.as_char_ptr(), bindings::wq_flags_WQ_MEM_RECLAIM)
        };
        Ok(Self(NonNull::new(ptr).ok_or(ENOMEM)?))
    }
}

impl Deref for ReclaimWorkQueue {
    type Target = workqueue::Queue;
    fn deref(&self) -> &workqueue::Queue {
        // SAFETY: pointer is valid for the lifetime of Self.
        unsafe { workqueue::Queue::from_raw(self.0.as_ptr()) }
    }
}

impl Drop for ReclaimWorkQueue {
    fn drop(&mut self) {
        // SAFETY: pointer is valid by invariant; destroy_workqueue drains first.
        unsafe { bindings::destroy_workqueue(self.0.as_ptr()) };
    }
}

// SAFETY: Linux workqueues are thread-safe.
unsafe impl Send for ReclaimWorkQueue {}
// SAFETY: Linux workqueues are thread-safe.
unsafe impl Sync for ReclaimWorkQueue {}

const QUEUE_DEPTH: usize = 32;
const DEVICE_DEPTH: usize = 256;
const FAILURE_REPORT_INTERVAL: Delta = Delta::from_millis(1000);

struct G18Job {
    runtime: Arc<dyn G18DrmRuntime>,
    submit_lock: Arc<Mutex<()>>,
    vm: mmu::Vm,
    vm_job: Option<mmu::VmJobGuard>,
    commands: KVec<Admitted>,
    result: Option<Arc<AtomicI32>>,
    inputs: KVec<Fence>,
    fence: JobFence,
    queue_failed: Arc<AtomicI32>,
    submission: u64,
    pid: i32,
}

impl G18Job {
    fn run(mut job: KBox<Self>, jobs: &JobQueue) {
        let result = job.execute();
        // Release VM job pins before signalling the output fence.
        job.vm_job = None;
        match (&job.result, result) {
            (Some(slot), result) =>
                slot.store(result.err().map_or(0, |error| error.to_errno()), Ordering::Release),
            (None, Err(error)) => {
                if let Some(unreported) = jobs.failure_report() {
                    if unreported > 0 {
                        pr_warn!("G18: {} more failed jobs not reported\n", unreported);
                    }
                    pr_warn!("G18 job failed: submission {} pid {}: {:?}\n",
                        job.submission, job.pid, error);
                }
                let _ = job.queue_failed.compare_exchange(0, error.to_errno(),
                    Ordering::AcqRel, Ordering::Acquire);
            }
            (None, Ok(())) => {}
        }
        job.fence.result = result;
    }

    fn execute(&mut self) -> Result {
        for fence in &self.inputs {
            // SAFETY: input fence is strongly held for the call.
            let status = unsafe { asahi_g18_fence_error(fence.raw()) };
            if status < 0 { return Err(Error::from_errno(status)); }
        }
        let _serialized = self.submit_lock.lock();
        if self.vm.status().get() != 0 { return Err(EIO); }
        if self.runtime.is_crashed() { return Err(ENODEV); }
        if self.commands.is_empty() {
            pr_debug!("G18_SYNC_ONLY inputs={}\n", self.inputs.len());
            return Ok(());
        }
        for command in self.commands.drain_all() {
            if self.vm.status().get() != 0 { return Err(EIO); }
            if self.runtime.is_crashed() { return Err(ENODEV); }
            let t0 = counter_ticks();
            match command {
                Admitted::Render(render, slots) => {
                    let retired = self.runtime.submit_render(&self.vm, &render)?;
                    let t1 = counter_ticks();
                    publish_timestamps(&slots, &retired.stage_ticks.unwrap_or([t0, t1, t0, t1]))?;
                }
                Admitted::Compute(command, slots) => {
                    let retired = self.runtime.submit_compute(&self.vm, &command)?;
                    let t1 = counter_ticks();
                    let [start, _, _, end] = retired.stage_ticks.unwrap_or([t0, t1, t0, t1]);
                    publish_timestamps(&slots, &[start, end])?;
                }
            }
        }
        Ok(())
    }
}

#[pin_data]
pub(crate) struct JobQueue {
    #[pin]
    state: Mutex<JobQueueState>,
    #[pin]
    retired: CondVar,
    #[pin]
    work: workqueue::Work<JobQueue>,
}

workqueue::impl_has_work! {
    impl HasWork<Self> for JobQueue { self.work }
}

impl workqueue::WorkItem for JobQueue {
    type Pointer = Arc<JobQueue>;

    fn run(this: Arc<JobQueue>) {
        this.drain();
    }
}

struct JobQueueState {
    pending: KVec<KBox<G18Job>>,
    running: bool,
    submitted: u64,
    completed: u64,
    reserved: usize,
    workers: Option<ReclaimWorkQueue>,
    reported: Option<Instant<Monotonic>>,
    unreported: u32,
}

impl JobQueue {
    fn new() -> Result<Arc<Self>> {
        let workers = ReclaimWorkQueue::new(c_str!("aurora_g18_jobs"))?;
        let pending = KVec::with_capacity(DEVICE_DEPTH, GFP_KERNEL)?;
        Arc::pin_init(pin_init!(Self {
            state <- new_mutex!(JobQueueState {
                pending, running: false, submitted: 0, completed: 0,
                reserved: 0, workers: Some(workers), reported: None, unreported: 0,
            }, "G18 jobs"),
            retired <- new_condvar!("G18 job retired"),
            work <- new_work!("G18 job worker"),
        }), GFP_KERNEL)
    }

    fn push(self: &Arc<Self>, room: Room, publication: OutputPublication,
        job: impl FnOnce(JobFence) -> KBox<G18Job>)
        -> core::result::Result<u64, (OutputPublication, Error)> {
        let mut state = self.state.lock();
        let Some(workers) = state.workers.as_ref() else { return Err((publication, ENODEV)) };
        if state.pending.len() >= state.pending.capacity() { return Err((publication, ENOMEM)); }
        if !state.running {
            let _ = workers.enqueue(self.clone());
            state.running = true;
        }
        let job = job(publication.accept());
        let _ = state.pending.push_within_capacity(job);
        room.consume(&mut state);
        state.submitted += 1;
        Ok(state.submitted)
    }

    fn drain(&self) {
        loop {
            let job = {
                let mut state = self.state.lock();
                match state.pending.remove(0) {
                    Ok(job) => job,
                    Err(_) => { state.running = false; return; }
                }
            };
            G18Job::run(job, self);
            self.state.lock().completed += 1;
            self.retired.notify_all();
        }
    }

    fn wait_room(self: &Arc<Self>) -> Result<Room> {
        let mut state = self.state.lock();
        while state.pending.len() + state.reserved >= DEVICE_DEPTH {
            if self.retired.wait_interruptible(&mut state) { return Err(ERESTARTSYS); }
        }
        state.reserved += 1;
        Ok(Room(Some(self.clone())))
    }

    fn failure_report(&self) -> Option<u32> {
        let mut state = self.state.lock();
        let recent = state.reported.as_ref()
            .is_some_and(|last| last.elapsed() < FAILURE_REPORT_INTERVAL);
        if recent {
            state.unreported = state.unreported.saturating_add(1);
            return None;
        }
        state.reported = Some(Instant::now());
        Some(core::mem::take(&mut state.unreported))
    }

    pub(crate) fn shut_down(&self) {
        let workers = self.state.lock().workers.take();
        drop(workers);
    }

    fn wait(&self, seq: u64, interruptible: bool) -> Result {
        let mut state = self.state.lock();
        while state.completed < seq {
            if !interruptible {
                self.retired.wait(&mut state);
            } else if self.retired.wait_interruptible(&mut state) {
                return Err(ERESTARTSYS);
            }
        }
        Ok(())
    }
}

struct Room(Option<Arc<JobQueue>>);

impl Room {
    fn consume(mut self, state: &mut JobQueueState) {
        state.reserved -= 1;
        self.0 = None;
    }
}

impl Drop for Room {
    fn drop(&mut self) {
        if let Some(jobs) = self.0.take() {
            jobs.state.lock().reserved -= 1;
            jobs.retired.notify_all();
        }
    }
}

extern "C" {
    fn asahi_g18_wait_foreign_fences(head: *mut bindings::dma_fence,
        own: *const bindings::dma_fence_ops) -> i32;
    fn asahi_g18_fence_error(head: *mut bindings::dma_fence) -> i32;
}

fn wait_foreign_inputs(ours: &UserFence<G18SubmissionFence>, inputs: &[file::SyncItem])
    -> Result {
    // SAFETY: `ours` is strongly held and not yet signalled; ops pointer is only compared.
    let own = unsafe { (*ours.raw()).ops };
    for sync in inputs {
        let Some(fence) = &sync.fence else { continue };
        // SAFETY: input fence is strongly held for the call.
        let error = unsafe { asahi_g18_wait_foreign_fences(fence.raw(), own) };
        if error != 0 { return Err(Error::from_errno(error)); }
    }
    Ok(())
}

struct UserAddressSpace<'a> { vm: &'a mmu::Vm }
impl g17_uapi::GpuAddressSpace for UserAddressSpace<'_> {
    fn covers(&self, address: u64, size: u64, access: g17_uapi::GpuAccess) -> bool {
        let (read, write) = match access {
            g17_uapi::GpuAccess::Read => (true, false),
            g17_uapi::GpuAccess::Write => (false, true),
            g17_uapi::GpuAccess::ReadWrite => (true, true),
        };
        m5_vm::user_range_contains(&self.vm.kernel_range(), address, size, USER_END)
            && self.vm.covers_range(address, size, read, write)
    }
}

/// One UAPI timestamp destination inside a bound timestamp buffer.
struct TimestampSlot {
    mapping: Arc<mmu::KernelMapping>,
    offset: usize,
}

impl TimestampSlot {
    /// Resolve before any GPU work, so a bad handle fails the submit cleanly.
    fn resolve(objects: Pin<&xarray::XArray<KBox<file::Object>>>,
        timestamp: g17_uapi::UapiTimestamp) -> Result<Option<Self>> {
        if timestamp.handle == 0 {
            return if timestamp.offset == 0 { Ok(None) } else { Err(EINVAL) };
        }
        let guard = objects.lock();
        let object = guard.get(timestamp.handle.try_into()?).ok_or(ENOENT)?.clone();
        core::mem::drop(guard);
        match object {
            file::Object::TimestampBuffer(mapping) => {
                let offset: usize = timestamp.offset.try_into()?;
                if offset.checked_add(8).ok_or(EINVAL)? > mapping.size() {
                    return Err(ERANGE);
                }
                Ok(Some(Self { mapping, offset }))
            }
        }
    }

    /// Publish one timestamp in the UAPI unit, GET_TIME nanoseconds.
    fn write(&self, ticks: u64, frequency: u64) -> Result {
        let value = ticks_to_ns(ticks, frequency);
        self.mapping.with_cpu_bytes(|bytes| {
            let end = self.offset.checked_add(8).ok_or(EINVAL)?;
            bytes.get_mut(self.offset..end).ok_or(EINVAL)?
                .copy_from_slice(&value.to_le_bytes());
            Ok(())
        }).inspect_err(|error| pr_err!(
            "G18 timestamp not published: {:?} offset={:#x} mapping={:#x}\n",
            error, self.offset, self.mapping.size()))?;
        fence(Ordering::Release);
        Ok(())
    }
}

/// Write the requested stage timestamps after retirement. Without job stage
/// ticks, the CPU bracket `[t0, t1]` around the synchronous job bounds every
/// stage: starts get t0, ends get t1.
fn publish_timestamps(slots: &[Option<TimestampSlot>], stage_ticks: &[u64]) -> Result {
    let frequency = counter_frequency();
    for (slot, &ticks) in slots.iter().zip(stage_ticks) {
        if let Some(slot) = slot { slot.write(ticks, frequency)?; }
    }
    Ok(())
}

struct G18Queue {
    runtime: Arc<dyn G18DrmRuntime>,
    submit_lock: Arc<Mutex<()>>,
    config: G18DrmConfig,
    vm: mmu::Vm,
    window: g17_uapi::QueueUscWindow,
    fences: FenceContexts,
    jobs: Arc<JobQueue>,
    failed: Arc<AtomicI32>,
    asynchronous: bool,
    recent: [u64; QUEUE_DEPTH],
    next: usize,
    last: u64,
}

impl queue::Queue for G18Queue {
    fn set_async_submit(&mut self) -> Result {
        self.asynchronous = true;
        Ok(())
    }

    fn submit(&mut self, submission_id: u64, syncs: KVec<file::SyncItem>,
        in_sync_count: usize, cmdbuf_raw: &[u8],
        objects: Pin<&xarray::XArray<KBox<file::Object>>>) -> Result {
        if in_sync_count > syncs.len() { return Err(EINVAL); }
        self.jobs.wait(self.recent[self.next], true)?;
        let fence: UserFence<G18SubmissionFence> =
            self.fences.new_fence(0, G18SubmissionFence)?.into();
        wait_foreign_inputs(&fence, &syncs[..in_sync_count])?;
        let room = self.jobs.wait_room()?;
        let synchronous = !self.asynchronous || syncs.len() == in_sync_count;
        let mut publication = OutputPublication {
            fence: Some(fence), syncs, input_count: in_sync_count, result: Err(ECANCELED),
        };
        let accepted = (|| {
            let slot = KBox::<G18Job>::new_uninit(GFP_KERNEL)?;
            let result = if synchronous {
                Some(Arc::new(AtomicI32::new(0), GFP_KERNEL)?)
            } else {
                None
            };
            let inputs = publication.input_fences()?;
            let (vm_job, commands) = self.prepare(cmdbuf_raw, objects)?;
            Ok((slot, result, inputs, vm_job, commands))
        })();
        let (slot, result, inputs, vm_job, commands) = match accepted {
            Ok(accepted) => accepted,
            Err(error) => {
                drop(room);
                publication.result = Err(error);
                self.jobs.wait(self.last, false)?;
                return Err(error);
            }
        };
        let pid = kernel::current!().pid();
        let job = |fence| slot.write(G18Job {
            runtime: self.runtime.clone(), submit_lock: self.submit_lock.clone(),
            vm: self.vm.clone(), vm_job, commands, result: result.clone(), inputs,
            fence, queue_failed: self.failed.clone(),
            submission: submission_id, pid,
        });
        let seq = match self.jobs.push(room, publication, job) {
            Ok(seq) => seq,
            Err((mut publication, error)) => {
                publication.result = Err(error);
                self.jobs.wait(self.last, false)?;
                return Err(error);
            }
        };
        self.recent[self.next] = seq;
        self.next = (self.next + 1) % QUEUE_DEPTH;
        self.last = seq;
        let Some(result) = result else { return Ok(()) };
        self.jobs.wait(seq, false)?;
        match result.load(Ordering::Acquire) {
            0 => Ok(()),
            errno => Err(Error::from_errno(errno)),
        }
    }

    fn drain(&mut self) {
        let _ = self.jobs.wait(self.last, false);
    }
}

impl G18Queue {
    fn prepare(&self, cmdbuf_raw: &[u8], objects: Pin<&xarray::XArray<KBox<file::Object>>>)
        -> Result<(Option<mmu::VmJobGuard>, KVec<Admitted>)> {
        match self.failed.swap(0, Ordering::AcqRel) {
            0 => {}
            errno => return Err(Error::from_errno(errno)),
        }
        if self.vm.status().get() != 0 { return Err(EIO); }
        if self.runtime.is_crashed() { return Err(ENODEV); }
        if cmdbuf_raw.is_empty() { return Ok((None, KVec::new())); }
        let vm_job = self.vm.retain_t8140_job()?;
        let admitted = self.admit(cmdbuf_raw, objects)?;
        Ok((Some(vm_job), admitted))
    }

    /// Parse every hardware command of a submission, apply the G18 admission
    /// rules and resolve their timestamp destinations, all before any runs:
    /// a submission is admitted whole or not at all. Nothing here touches
    /// the GPU. A compute prepass and the render that consumes it (transform
    /// feedback, geometry and tessellation draws) arrive as one submission.
    #[inline(never)]
    fn admit(&self, cmdbuf_raw: &[u8], objects: Pin<&xarray::XArray<KBox<file::Object>>>)
        -> Result<KVec<Admitted>> {
        let malformed = |error: g17_uapi::UapiTranslateError| {
            pr_err!("G18 submit admission rejected: {:?}\n", error);
            EINVAL
        };
        let mut parser = g17_uapi::UapiCommandParser::new(cmdbuf_raw);
        let mut admitted = KVec::new();
        while let Some(command) = parser.next_hardware().map_err(malformed)? {
            let command = match command {
                g17_uapi::ParsedHardwareCommand::Render {
                    payload, vertex_attachments, fragment_attachments, ..
                } => self.admit_render(&payload, vertex_attachments, fragment_attachments, objects)?,
                g17_uapi::ParsedHardwareCommand::Compute { payload, attachments, .. } =>
                    self.admit_compute(&payload, attachments, objects)?,
            };
            admitted.push(command, GFP_KERNEL)?;
        }
        parser.finish().map_err(malformed)?;
        Ok(admitted)
    }

    #[inline(never)]
    fn admit_render(&self, payload: &g17_uapi::UapiRenderCommand,
        vertex_attachments: g17_uapi::UapiAttachmentList,
        fragment_attachments: g17_uapi::UapiAttachmentList,
        objects: Pin<&xarray::XArray<KBox<file::Object>>>) -> Result<Admitted> {
        let address_space = UserAddressSpace { vm: &self.vm };
        let scratch = if payload.flags & g17_uapi::RENDER_G18_RESOURCES != 0 {
            Some(self.admit_render_scratch(payload)?)
        } else {
            None
        };
        // The shared translator refuses the G18 flag and never sees the
        // suffix. Only this adapter consumes and strips a validated suffix.
        let mut untagged = *payload;
        untagged.flags &= !g17_uapi::RENDER_G18_RESOURCES;
        untagged.g18_resources = [0; 20];
        let mut render = g18_application::translate_g18_render_admitting(&untagged,
            vertex_attachments, fragment_attachments, self.window, &address_space,
            self.config.admit_msaa4)
            .map_err(|refusal| refuse_render(payload, refusal))?;
        render.scratch = scratch;
        let render = KBox::new(render, GFP_KERNEL)?;
        if !g18_application::job_owned_fields_clear(&render.parameters, &render.controls) {
            pr_err!("G18 render admission rejected: job-owned fields set\n");
            return Err(EINVAL);
        }
        let slots = [
            TimestampSlot::resolve(objects, payload.vertex_timestamps.start)?,
            TimestampSlot::resolve(objects, payload.vertex_timestamps.end)?,
            TimestampSlot::resolve(objects, payload.fragment_timestamps.start)?,
            TimestampSlot::resolve(objects, payload.fragment_timestamps.end)?,
        ];
        Ok(Admitted::Render(render, slots))
    }

    /// Derive the TA/3D private-memory selection for a flagged render. Only
    /// single-sample, single-layer renders with one-page tile storage are in
    /// the evidenced envelope (g18_graphics_scratch.rs). The selection never
    /// resizes the owned pool: ideal when both kicks fit it, else the
    /// native minimum result, else ENOSPC. Nothing is published on refusal.
    #[inline(never)]
    fn admit_render_scratch(&self, payload: &g17_uapi::UapiRenderCommand)
        -> Result<crate::g18_graphics_scratch::G18RenderScratchSelection> {
        use crate::{g18_graphics_scratch::G18RenderMetadata, g18_render_policy as policy};
        if !self.config.admit_graphics_scratch {
            pr_err!("G18 render admission rejected: graphics scratch is disabled (g18_admit_graphics_scratch=0)\n");
            return Err(ENOTSUPP);
        }
        if payload.samples != 1 || payload.layers != 1
            || (payload.utile_width, payload.utile_height) != (32, 32) {
            pr_err!("G18 render admission rejected: graphics scratch outside single-sample 32x32 envelope samples={} layers={} utiles={}x{}\n",
                payload.samples, payload.layers, payload.utile_width, payload.utile_height);
            return Err(ENOTSUPP);
        }
        let tile_bytes = 32 * 32 * u32::from(payload.sample_size);
        let metadata = G18RenderMetadata::decode(&payload.g18_resources, tile_bytes)
            .ok_or_else(|| {
                pr_err!("G18 render admission rejected: invalid graphics scratch metadata words={:x?} tile_bytes={}\n",
                    payload.g18_resources, tile_bytes);
                EINVAL
            })?;
        let plan = metadata.plan(policy::RENDER_POOL_BLOCK_BYTES).ok_or_else(|| {
            pr_err!("G18 render admission rejected: graphics scratch exceeds the native pool capacity\n");
            ENOSPC
        })?;
        let (owned_bytes, owned_chunks) = policy::owned_scratch_capacity();
        let selected = plan.select(owned_bytes, owned_chunks).ok_or_else(|| {
            pr_err!("G18 render admission rejected: graphics scratch needs {:?} beyond owned pool {} bytes / {} chunks\n",
                plan.minimum, owned_bytes, owned_chunks);
            ENOSPC
        })?;
        pr_info!("G18_RENDER_SCRATCH vertex={:?} fragment={:?} tiles={:?} tile_bytes={} mode={:?} ta={:?} d3={:?}\n",
            metadata.vertex, metadata.fragment, metadata.tiles, tile_bytes, selected.mode,
            selected.stages[0], selected.stages[1]);
        Ok(selected)
    }

    #[inline(never)]
    fn admit_compute(&self, payload: &g17_uapi::UapiComputeCommand,
        attachments: g17_uapi::UapiAttachmentList,
        objects: Pin<&xarray::XArray<KBox<file::Object>>>) -> Result<Admitted> {
        if !self.config.admit_compute {
            pr_err!("G18 compute admission rejected: compute is disabled (g18_admit_compute=0)\n");
            return Err(ENOTSUPP);
        }
        let stream_bytes = payload.control_stream_end.saturating_sub(payload.control_stream_base);
        let g18_flags = G18_COMPUTE_TEXTURE_STATE | g17_uapi::COMPUTE_G18_RESOURCES;
        let limit = crate::g18_compute_stream::effective_limit(self.config.compute_stream_bytes);
        // ADD3 and every flag outside the G18 contract remain refused.
        if payload.flags & !g18_flags != 0 || payload.sampler_heap != 0
            || payload.sampler_count != 0 || !crate::g18_compute_stream::admits(stream_bytes, limit) {
            // The default keeps the log text of the single-dispatch profile word for word.
            let profile = if limit == crate::g18_compute_stream::BASE_STREAM_BYTES { "one dispatch," } else { "streams up to" };
            pr_err!("G18 compute admission rejected flags={:#x} sampler_heap={:#x} samplers={} stream_bytes={} (profile admits {} {})\n",
                payload.flags, payload.sampler_heap, payload.sampler_count, stream_bytes, profile, limit);
            return Err(ENOTSUPP);
        }
        let resource_descriptor = if payload.flags & g17_uapi::COMPUTE_G18_RESOURCES != 0 {
            let metadata = crate::g18_compute_metadata::G18ComputeMetadata::decode(payload.g18_resources)
                .ok_or_else(|| {
                    pr_err!("G18 compute admission rejected: invalid resource metadata\n");
                    EINVAL
                })?;
            if crate::g18_compute_plan::G18ComputePlan::from_descriptor(&metadata.descriptor).is_none() {
                pr_err!("G18 compute admission rejected: resource plan exceeds supported capacity\n");
                return Err(ENOSPC);
            }
            // Main static TPS uses the metadata-derived owned pool and SMA
            // launch pair. Mesa's G18 compute encoder carries the same aligned
            // frame in both SPECTPR scratch fields. Constant-program scratch
            // and SCS still need their separate launch contract.
            if metadata.demand.constant_scratch_bytes != 0 || payload.scs_layout != 0
            {
                pr_err!("G18 compute admission rejected: constant scratch or SCS integration pending\n");
                return Err(ENOTSUPP);
            }
            crate::g18_kick_pr_info!("G18_COMPUTE_METADATA stream={:#x} registers={} scratch_bytes={} spectpr_bytes={} constant_scratch={} local={:?}\n",
                payload.control_stream_base, payload.g18_resources[2],
                metadata.demand.scratch_bytes, payload.g18_resources[4],
                metadata.demand.constant_scratch_bytes, &payload.g18_resources[12..15]);
            Some(metadata.descriptor)
        } else {
            None
        };
        // The shared G17 translator refuses G18 flags and nonzero resource
        // words. Only this adapter may consume and strip a validated suffix.
        let mut untagged = *payload;
        untagged.flags &= !g18_flags;
        if resource_descriptor.is_some() { untagged.g18_resources = [0; 16]; }
        let address_space = UserAddressSpace { vm: &self.vm };
        let mut translated = g17_uapi::translate_compute_command(untagged, attachments,
            self.window, &address_space).map_err(|error| {
                pr_err!("G18 compute admission rejected {:?}: helper={:#x}/{:#x}/{:#x} flags={:#x}\n",
                    error, payload.helper.binary, payload.helper.config, payload.helper.data, payload.flags);
                EINVAL
            })?;
        translated.g18_texture_state = payload.flags & G18_COMPUTE_TEXTURE_STATE != 0;
        translated.g18_resource_descriptor = resource_descriptor;
        let slots = [
            TimestampSlot::resolve(objects, payload.timestamps.start)?,
            TimestampSlot::resolve(objects, payload.timestamps.end)?,
        ];
        Ok(Admitted::Compute(KBox::new(translated, GFP_KERNEL)?, slots))
    }
}

/// An admitted command, heap-held so the submit frame stays small.
enum Admitted {
    Render(KBox<g18_application::G18ApplicationRender>, [Option<TimestampSlot>; 4]),
    Compute(KBox<g17_uapi::TranslatedComputeCommand>, [Option<TimestampSlot>; 2]),
}

/// Log a render refusal with the fields that decided it and map it to the
/// M5 errno convention: EINVAL for a malformed command, ENOTSUPP otherwise.
fn refuse_render(payload: &g17_uapi::UapiRenderCommand, refusal: G18ApplicationRefusal) -> Error {
    pr_err!("G18 render admission rejected {:?}: size={}x{} layers={} utiles={}x{} samples={} msaa={:#x} flags={:#x} zls={:#x} depth={:#x}/{:#x} stencil={:#x} bgobjvals={:#x} samplers={}\n",
        refusal, payload.width, payload.height, payload.layers, payload.utile_width,
        payload.utile_height, payload.samples, payload.multisample_control, payload.flags,
        payload.zls_control, payload.depth.base, payload.depth.compression_base,
        payload.stencil.base, payload.stencil_clear, payload.sampler_count);
    if refusal.is_invalid() { EINVAL } else { ENOTSUPP }
}

static FOREIGN_IMPORT_REPORTED: AtomicBool = AtomicBool::new(false);

/// `drm_driver.gem_prime_import` for asahi: re-import only dma-bufs that
/// this DRM device exported. Anything else is refused with EINVAL, the DRM
/// core's answer for a driver without import support
/// (`drm_prime.c:987-988`).
///
/// Without this hook the core's default import builds a bare C
/// `drm_gem_shmem_object` (no `gem_create_object`, `shmem.rs:335-339`),
/// and every asahi ioctl that looks a handle up reads it as an
/// `Object<AsahiObject>` (`file.rs:989`, `shmem.rs:320-327`).
///
/// # Safety
///
/// The DRM core calls this with a valid `drm_device` and a dma-buf it holds
/// a reference on, for the duration of the call.
pub(crate) unsafe extern "C" fn asahi_gem_prime_import(
    dev: *mut bindings::drm_device,
    dma_buf: *mut bindings::dma_buf,
) -> *mut bindings::drm_gem_object {
    // SAFETY: both pointers are valid (caller contract). The helper compares
    // `dma_buf->ops` with DRM's own PRIME ops before it reads `priv` as a GEM
    // object (`drm_prime.c:945-951`).
    if unsafe { bindings::drm_gem_is_prime_exported_dma_buf(dev, dma_buf) } {
        // SAFETY: for a dma-buf this device exported, the helper only takes
        // a reference on the existing GEM object (`drm_prime.c:977-983`),
        // which is an `Object<AsahiObject>` created by this driver.
        return unsafe { bindings::drm_gem_prime_import(dev, dma_buf) };
    }
    if !FOREIGN_IMPORT_REPORTED.swap(true, Ordering::Relaxed) {
        pr_warn!("asahi: refusing a dma-buf another driver exported; only asahi's own buffers can be imported\n");
    }
    EINVAL.to_ptr()
}
