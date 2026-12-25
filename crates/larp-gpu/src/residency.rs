//! WDDM video-memory residency priorities (`ID3D12Device1::SetResidencyPriority`).
//!
//! What Windows sets by itself (Microsoft's "Residency" page, "Default
//! priority algorithm"): what is created with the flags of a render target, a
//! depth buffer or unordered access gets `HIGH` plus its size in 10 MB steps;
//! everything else gets `NORMAL`. Under pressure the lower ones leave the card
//! first. So committed targets, depth buffers, their twins, unordered-access
//! textures and unordered-access buffers keep what Windows gives them: a value
//! set here could only put them lower.
//!
//! [`set_resource`] therefore leaves what has one of those flags alone. A heap
//! of buffers says nothing of what is placed in it, so heaps are set here,
//! within D3D12's guaranteed range (`LOW` up to `MAXIMUM`, which is not
//! guaranteed on all systems and not used):
//!
//! - [`Priority::Last`] (`HIGH` plus the most Windows adds for size): the heaps
//!   of small copies of memory the GPU owns (`ownedslab.rs`). They are small
//!   and used by many programs a frame, so they leave the card last.
//! - [`Priority::Critical`] (`HIGH`, `0xA001_0000`, plus a heap's size as
//!   Windows adds it, so that these heaps tie with targets of their size):
//!   card-local buffer heaps (`heaps::Kind::Card`), the copy of the title's
//!   graphics heap ([`TITLE_HEAP_COPY`]), the alias pools' heaps that hold
//!   targets (`poolheap.rs`), and frame generation and sharpening surfaces
//!   without one of the flags.
//! - [`Priority::Elevated`] (`0x9000_0000`, between `NORMAL` and `HIGH`): the
//!   alias pools' other heaps, and other card memory the CPU maps
//!   (`GPU_UPLOAD` / NVAPI CVV).
//! - *(Windows' own `NORMAL`, `0x7800_0000`)*: read-only streamed and sampled
//!   textures, so that they go before the frame's targets.
//! - [`Priority::Low`] (`D3D12_RESIDENCY_PRIORITY_LOW`, `0x5000_0000`):
//!   system-memory upload, read-back, and shared staging heaps/buffers.
//!
//! Note: D3D12 requires `SetResidencyPriority` to be called on committed
//! resources or on the owning `ID3D12Heap` (never on placed resources).

use std::sync::{Mutex, OnceLock};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, E_NOINTERFACE, E_NOTIMPL, ERROR_TIMEOUT, HANDLE, WAIT_FAILED};
use windows::Win32::Graphics::Direct3D12::{
    D3D12_FENCE_FLAG_NONE, D3D12_HEAP_FLAG_CREATE_NOT_RESIDENT, D3D12_HEAP_FLAG_NONE,
    D3D12_HEAP_FLAGS, D3D12_RESIDENCY_FLAG_DENY_OVERBUDGET, D3D12_RESIDENCY_FLAGS, D3D12_RESIDENCY_PRIORITY,
    D3D12_RESIDENCY_PRIORITY_HIGH, D3D12_RESIDENCY_PRIORITY_LOW,
    D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
    D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_FLAGS, ID3D12CommandList,
    ID3D12CommandQueue, ID3D12Device, ID3D12Device1, ID3D12Device3, ID3D12DeviceChild,
    ID3D12Fence, ID3D12Heap, ID3D12Pageable, ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::DXGI_ERROR_DEVICE_REMOVED;
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::Interface;

/// Midpoint between `D3D12_RESIDENCY_PRIORITY_NORMAL` (`0x7800_0000`) and
/// `D3D12_RESIDENCY_PRIORITY_HIGH` (`0xA001_0000`).
const PRIORITY_ELEVATED: D3D12_RESIDENCY_PRIORITY = D3D12_RESIDENCY_PRIORITY(0x9000_0000_u32 as i32);

/// Residency tier for a committed resource or `ID3D12Heap`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Priority {
    /// The heaps of small copies of GPU-owned memory: over every target.
    Last,
    /// Card-local buffer heaps, the copy of the title's graphics heap, the
    /// alias pools' heaps of targets, and frame-gen/sharpening surfaces
    /// (`D3D12_RESIDENCY_PRIORITY_HIGH`).
    Critical,
    /// The alias pools' other heaps and other CPU-visible VRAM buffers
    /// (strictly above WDDM `NORMAL`, below `Critical`).
    Elevated,
    /// System-memory upload, read-back, and shared staging allocations
    /// (`D3D12_RESIDENCY_PRIORITY_LOW`).
    Low,
}

/// The tier of the copy of the title's graphics heap (`Host::uav_buffer_in_heap`,
/// `Host::uav_buffer_in_gpu_upload_heap`).
///
/// `VidMm` counts a value between two of the named classes as the lower one, so
/// `Elevated` is `NORMAL` to it.
pub(crate) const TITLE_HEAP_COPY: Priority = Priority::Critical;

impl Priority {
    #[inline]
    pub(crate) const fn raw(self) -> D3D12_RESIDENCY_PRIORITY {
        match self {
            Self::Last => D3D12_RESIDENCY_PRIORITY(D3D12_RESIDENCY_PRIORITY_HIGH.0 | 0xFFFF),
            Self::Critical => D3D12_RESIDENCY_PRIORITY_HIGH,
            Self::Elevated => PRIORITY_ELEVATED,
            Self::Low => D3D12_RESIDENCY_PRIORITY_LOW,
        }
    }

    /// [`raw`](Self::raw) of a heap of `bytes`: [`Priority::Critical`] with the
    /// size in 10 MB steps in the low 16 bits, as Windows' own default has it.
    const fn raw_of_heap(self, bytes: u64) -> D3D12_RESIDENCY_PRIORITY {
        let raw = self.raw();
        match self {
            Self::Critical => {
                let steps = bytes / 10_000_000;
                D3D12_RESIDENCY_PRIORITY(raw.0 | if steps > 0xFFFF { 0xFFFF } else { steps as i32 })
            }
            _ => raw,
        }
    }

    #[inline]
    const fn bucket(self) -> usize {
        match self {
            Self::Last | Self::Critical => 0,
            Self::Elevated => 1,
            Self::Low => 2,
        }
    }
}

/// Applied residency priority calls by tier (`[Last and Critical, Elevated, Low]`) plus failures.
static COUNTS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// Cleared once if the runtime reports `ID3D12Device1` / `SetResidencyPriority` unsupported.
static SUPPORTED: AtomicBool = AtomicBool::new(true);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Auto,
    On,
    Off,
}

fn mode(value: Option<&std::ffi::OsStr>) -> Mode {
    const WORDS: [&str; 9] = ["auto", "1", "on", "true", "yes", "0", "off", "false", "no"];
    match larp_core::switch::word_in("LARP_RESIDENCY_PRIORITY", value, &WORDS) {
        Some("1" | "on" | "true" | "yes") => Mode::On,
        Some("0" | "off" | "false" | "no") => Mode::Off,
        _ => Mode::Auto,
    }
}

fn decide(mode: Mode, dedicated: u64) -> Option<bool> {
    match mode {
        Mode::On => Some(true),
        Mode::Off => Some(false),
        Mode::Auto if dedicated == 0 => None,
        // Safe on <10 GiB cards after preserving Windows HIGH+size on RT/DS/UAV
        // and ranking heaps in 10 MB steps (Darner #1180).
        Mode::Auto => Some(true),
    }
}

#[inline]
pub(crate) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    static MODE: std::sync::LazyLock<Mode> =
        std::sync::LazyLock::new(|| mode(std::env::var_os("LARP_RESIDENCY_PRIORITY").as_deref()));
    if let Some(&on) = ON.get() {
        return on;
    }
    let dedicated = match *MODE {
        Mode::Auto => crate::host::host_if_initialized().map_or(0, crate::host::Host::adapter_memory),
        Mode::On | Mode::Off => 0,
    };
    let Some(on) = decide(*MODE, dedicated) else {
        return true;
    };
    *ON.get_or_init(|| {
        tracing::info!(
            on,
            mode = ?*MODE,
            dedicated_mb = dedicated >> 20,
            "residency: WDDM tiered residency priorities (LARP_RESIDENCY_PRIORITY=0|1|auto)"
        );
        on
    })
}

/// Whether Windows gives a resource of `flags` its highest default (module
/// comment): made as a render target, a depth buffer or for unordered access.
fn windows_high(flags: D3D12_RESOURCE_FLAGS) -> bool {
    flags.0
        & (D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET
            | D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL
            | D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS)
            .0
        != 0
}

/// Sets the WDDM residency priority of a **committed** `ID3D12Resource`, unless
/// Windows' own is at least as high ([`windows_high`]).
///
/// Must not be called on placed resources (call [`set_heap`] on their owning
/// `ID3D12Heap` instead).
pub(crate) fn set_resource(device: &ID3D12Device, resource: &ID3D12Resource, priority: Priority) {
    if !enabled() || !SUPPORTED.load(Ordering::Relaxed) {
        return;
    }
    // SAFETY: Preconditions: `resource` is a valid, live `ID3D12Resource` COM interface.
    // Invariants: `GetDesc` is a thread-safe, read-only query that does not mutate resource state.
    // Postconditions: returns the resource's immutable `D3D12_RESOURCE_DESC` by value.
    if priority != Priority::Low && windows_high(unsafe { resource.GetDesc() }.Flags) {
        return;
    }
    if let Ok(pageable) = resource.cast::<ID3D12Pageable>() {
        set_pageable(device, &pageable, priority, priority.raw());
    }
}

/// Sets the WDDM residency priority of an `ID3D12Heap` (covering all resources
/// placed inside it).
pub(crate) fn set_heap(device: &ID3D12Device, heap: &ID3D12Heap, priority: Priority) {
    if !enabled() {
        return;
    }
    set_heap_always(device, heap, priority);
}

/// Unconditionally sets the WDDM residency priority of an `ID3D12Heap` (gated
/// only on device `ID3D12Device1` support, ignoring `LARP_RESIDENCY_PRIORITY=0`).
/// Used for `placedrt` heaps so placing an RT in an `ID3D12Heap` never downgrades
/// it below Windows' default `HIGH+size` priority for committed render targets.
pub(crate) fn set_heap_always(device: &ID3D12Device, heap: &ID3D12Heap, priority: Priority) {
    if !SUPPORTED.load(Ordering::Relaxed) {
        return;
    }
    if let Ok(pageable) = heap.cast::<ID3D12Pageable>() {
        // SAFETY: Preconditions: `heap` is a valid, live `ID3D12Heap` COM interface.
        // Invariants: `GetDesc` is a thread-safe, read-only query that does not mutate heap state.
        // Postconditions: returns the heap's immutable `D3D12_HEAP_DESC` by value.
        let bytes = unsafe { heap.GetDesc() }.SizeInBytes;
        set_pageable(device, &pageable, priority, priority.raw_of_heap(bytes));
    }
}

fn set_pageable(device: &ID3D12Device, pageable: &ID3D12Pageable, priority: Priority, raw: D3D12_RESIDENCY_PRIORITY) {
    let Ok(device1) = device.cast::<ID3D12Device1>() else {
        if SUPPORTED.swap(false, Ordering::Relaxed) {
            tracing::info!("residency: ID3D12Device1 unavailable; leaving default residency priorities");
        }
        return;
    };
    let objects = [Some(pageable.clone())];
    let priorities = [raw];
    // SAFETY: `objects` and `priorities` are valid 1-element arrays backed by a live pageable.
    let result = unsafe { device1.SetResidencyPriority(1, objects.as_ptr(), priorities.as_ptr()) };
    match result {
        Ok(()) => {
            COUNTS[priority.bucket()].fetch_add(1, Ordering::Relaxed);
        }
        Err(e) if e.code() == E_NOTIMPL || e.code() == E_NOINTERFACE => {
            if SUPPORTED.swap(false, Ordering::Relaxed) {
                tracing::info!(error = %e, "residency: SetResidencyPriority unsupported; leaving default priorities");
            }
        }
        Err(e) => {
            COUNTS[3].fetch_add(1, Ordering::Relaxed);
            static SAID: AtomicBool = AtomicBool::new(false);
            if !SAID.swap(true, Ordering::Relaxed) {
                tracing::debug!(error = %e, ?priority, "residency: SetResidencyPriority failed (said once)");
            }
        }
    }
}

// Asynchronous paging for committed, read-only textures (`ID3D12Device3::EnqueueMakeResident`,
// fenced residency tracking). Submitted command lists wait on the GPU via
// `queue.Wait`; in-place descriptor writers wait on the CPU via `settle`. Placed resources
// stay under their owning heap's residency policy.

struct PagingFence {
    device: usize,
    fence: ID3D12Fence,
    value: u64,
}

struct Pending {
    device: usize,
    resource: ID3D12Resource,
    fence: ID3D12Fence,
    value: u64,
    waited: Vec<usize>,
}

struct Paging {
    free: Vec<PagingFence>,
    pending: Vec<Pending>,
}

// SAFETY: D3D12 fences and resources are free-threaded.
unsafe impl Send for Paging {}

static ASYNC_SUPPORTED: AtomicBool = AtomicBool::new(true);
static PAGING_BACKOFF: AtomicBool = AtomicBool::new(false);
const SETTLE_WAIT: Duration = Duration::from_millis(50);
const GATE_WAIT: Duration = Duration::from_secs(2);
const PAGING_FALLBACK_POLL: Duration = Duration::from_millis(1);
const MAX_FREE_FENCES: usize = 64;
static PAGING: Mutex<Paging> = Mutex::new(Paging {
    free: Vec::new(),
    pending: Vec::new(),
});

struct PagingEvent(Option<HANDLE>);

impl Drop for PagingEvent {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            // SAFETY: thread-owned event handle; closing it removes our handle
            // table entry while the kernel keeps the KEVENT alive if any fence
            // wait still references it.
            unsafe {
                let _ = CloseHandle(handle);
            }
        }
    }
}

fn push_capped<T>(pool: &mut Vec<T>, item: T, cap: usize) -> Option<T> {
    if pool.len() < cap {
        pool.push(item);
        None
    } else {
        Some(item)
    }
}

thread_local! {
    static PAGING_EVENT: PagingEvent = PagingEvent(
        // SAFETY: unnamed auto-reset event closed on thread exit by `PagingEvent::drop`.
        unsafe { CreateEventW(None, false, false, None) }.ok(),
    );
}

/// Entries in [`Paging::pending`]: 0 lets [`gate`] and [`settle`] skip the lock.
static PENDING: AtomicU64 = AtomicU64::new(0);

/// Textures made resident asynchronously, enqueues refused, CPU waits in
/// [`settle`], queue waits put by [`gate`].
static ASYNC_COUNTS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

fn paging() -> std::sync::MutexGuard<'static, Paging> {
    PAGING.lock().unwrap_or_else(|e| e.into_inner())
}

fn may_page_async(room: Option<u64>, backing_off: bool) -> bool {
    !backing_off && room != Some(0)
}

fn admits_async_paging() -> bool {
    may_page_async(crate::cardmem::room().1, PAGING_BACKOFF.load(Ordering::Acquire))
}

/// A resource created with `CREATE_NOT_RESIDENT` must be enqueued via [`enqueue`]
/// before publication. Older drivers keep the synchronous resident creation path.
pub(crate) fn texture_heap_flag(device: &ID3D12Device) -> D3D12_HEAP_FLAGS {
    if !crate::perf_flags::async_resident() || !ASYNC_SUPPORTED.load(Ordering::Relaxed) || !admits_async_paging() {
        return D3D12_HEAP_FLAG_NONE;
    }
    if device.cast::<ID3D12Device3>().is_ok() {
        D3D12_HEAP_FLAG_CREATE_NOT_RESIDENT
    } else {
        if ASYNC_SUPPORTED.swap(false, Ordering::Relaxed) {
            tracing::info!("residency: ID3D12Device3 unavailable, using synchronous texture residency");
        }
        D3D12_HEAP_FLAG_NONE
    }
}

/// Derives a consistent device identity key from any D3D12 device child
/// (`ID3D12Resource`, `ID3D12CommandQueue`, etc.) via `ID3D12DeviceChild::GetDevice`.
fn device_key_of(child: &ID3D12DeviceChild) -> Option<usize> {
    let mut dev: Option<ID3D12Device> = None;
    // SAFETY: live D3D12 device child; out pointer receives an owning AddRef.
    unsafe { child.GetDevice(&mut dev) }
        .ok()
        .and(dev)
        .map(|d| d.as_raw() as usize)
}

/// Returns `true` only when the queue's owning device key matches the pending
/// residency entry's device key. Mismatch or missing key fails closed to CPU wait
/// so the GPU can never sample a non-resident texture.
#[inline]
fn gate_uses_queue_wait(queue_dev_key: Option<usize>, pending_device: usize) -> bool {
    queue_dev_key == Some(pending_device)
}

/// Enqueues a nonresident texture before the caller publishes it. On refusal
/// the caller drops it and retries normal resident creation.
pub(crate) fn enqueue(device: &ID3D12Device, resource: &ID3D12Resource) -> bool {
    let retries = retries_past_refusal(crate::cardmem::ledger_mode(), crate::cardmem::large_card_now());
    if !admits_async_paging() {
        ASYNC_COUNTS[1].fetch_add(1, Ordering::Relaxed);
        if retries {
            crate::cardmem::relieve();
        }
        return false;
    }
    let Ok(pageable) = resource.cast::<ID3D12Pageable>() else {
        return false;
    };
    let Ok(paging_device) = device.cast::<ID3D12Device3>() else {
        return false;
    };
    let device_key = device_key_of(resource).unwrap_or_else(|| device.as_raw() as usize);
    // Creation and enqueue can enter the driver; keep them outside `PAGING`.
    let free = {
        let mut p = paging();
        p.free
            .iter()
            .rposition(|f| f.device == device_key)
            .map(|i| p.free.swap_remove(i))
    };
    let mut f = match free {
        Some(f) => f,
        // SAFETY: plain fence creation on the live device.
        None => match unsafe { device.CreateFence::<ID3D12Fence>(0, D3D12_FENCE_FLAG_NONE) } {
            Ok(fence) => PagingFence { device: device_key, fence, value: 0 },
            Err(_) => {
                ASYNC_COUNTS[1].fetch_add(1, Ordering::Relaxed);
                return false;
            }
        },
    };
    let value = f.value + 1;
    // SAFETY: a live pageable of `device` and a fence of ours, used by this
    // enqueue alone; the paging queue signals `value` once resident.
    let make_resident = |flags| unsafe {
        paging_device.EnqueueMakeResident(flags, &[Some(pageable.clone())], &f.fence, value)
    };
    let (asked, owed) = resident_or_owed(retries, make_resident, crate::cardmem::relieve);
    if owed {
        owe_residency(device, resource);
    }
    let mut p = paging();
    if let Err(e) = asked {
        let excess = push_capped(&mut p.free, f, MAX_FREE_FENCES);
        drop(p);
        drop(excess);
        ASYNC_COUNTS[1].fetch_add(1, Ordering::Relaxed);
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Ordering::Relaxed) {
            tracing::info!(error = %e, "residency: EnqueueMakeResident refused; creating texture resident instead (said once)");
        }
        return false;
    }
    f.value = value;
    p.pending.push(Pending {
        device: device_key,
        resource: resource.clone(),
        fence: f.fence,
        value,
        waited: Vec::new(),
    });
    PENDING.store(p.pending.len() as u64, Ordering::Release);
    ASYNC_COUNTS[0].fetch_add(1, Ordering::Relaxed);
    true
}

fn retries_past_refusal(mode: crate::cardmem::LedgerMode, large_card: bool) -> bool {
    mode != crate::cardmem::LedgerMode::Off && !large_card
}

fn resident_or_owed<T, E>(
    retries: bool,
    mut make_resident: impl FnMut(D3D12_RESIDENCY_FLAGS) -> Result<T, E>,
    relieve: impl FnOnce(),
) -> (Result<T, E>, bool) {
    let asked = make_resident(D3D12_RESIDENCY_FLAG_DENY_OVERBUDGET);
    if asked.is_ok() || !retries {
        return (asked, false);
    }
    relieve();
    let asked = make_resident(D3D12_RESIDENCY_FLAG_DENY_OVERBUDGET);
    let owed = asked.is_err();
    (asked, owed)
}

fn owe_residency(device: &ID3D12Device, resource: &ID3D12Resource) {
    let bytes = unsafe { device.GetResourceAllocationInfo(0, &[resource.GetDesc()]).SizeInBytes };
    crate::cardmem::add(crate::cardmem::LEDGER_DEBT, 1);
    crate::cardmem::add(crate::cardmem::LEDGER_DEBT_BYTES, bytes);
}

fn prune(p: &mut Paging, retired: &mut Vec<ID3D12Resource>, excess_fences: &mut Vec<PagingFence>) {
    let mut i = 0;
    while i < p.pending.len() {
        // SAFETY: plain fence query (`u64::MAX` once device is removed).
        let completed = unsafe { p.pending[i].fence.GetCompletedValue() };
        if completed >= p.pending[i].value {
            let done = p.pending.swap_remove(i);
            retired.push(done.resource);
            if completed != u64::MAX {
                let pf = PagingFence {
                    device: done.device,
                    fence: done.fence,
                    value: done.value,
                };
                if let Some(excess) = push_capped(&mut p.free, pf, MAX_FREE_FENCES) {
                    excess_fences.push(excess);
                }
            }
        } else {
            i += 1;
        }
    }
    if p.pending.is_empty() {
        PAGING_BACKOFF.store(false, Ordering::Release);
    }
    PENDING.store(p.pending.len() as u64, Ordering::Release);
}

#[cfg(test)]
#[inline(never)]
pub(crate) fn delay_for_test(device: &ID3D12Device, resource: &ID3D12Resource) -> ID3D12Fence {
    let fence = unsafe { device.CreateFence::<ID3D12Fence>(0, D3D12_FENCE_FLAG_NONE) }.unwrap();
    let mut p = paging();
    p.pending.push(Pending {
        device: device_key_of(resource).unwrap(),
        fence: fence.clone(),
        value: 1,
        resource: resource.clone(),
        waited: Vec::new(),
    });
    PENDING.store(p.pending.len() as u64, Ordering::Release);
    PAGING_BACKOFF.store(true, Ordering::Release);
    fence
}

/// Inserts GPU fence waits on `queue` for any pending asynchronous texture
/// residency operations not yet waited on by this queue. If it cannot do
/// that and the bounded CPU fallback fails, the caller must stop submission.
#[inline]
pub(crate) fn gate(queue: &ID3D12CommandQueue) -> windows::core::Result<()> {
    if PENDING.load(Ordering::Acquire) == 0 {
        return Ok(());
    }
    gate_pending(queue)
}

#[inline(never)]
fn gate_pending(queue: &ID3D12CommandQueue) -> windows::core::Result<()> {
    let mut retired = Vec::new();
    let mut excess_fences = Vec::new();
    let key = queue.as_raw() as usize;
    // Derive the queue's owning device key identically via ID3D12DeviceChild::GetDevice.
    let queue_dev_key = device_key_of(queue);
    let mut p = paging();
    prune(&mut p, &mut retired, &mut excess_fences);
    let mut fallback = Vec::new();
    for e in &mut p.pending {
        if e.waited.contains(&key) {
            continue;
        }
        if !gate_uses_queue_wait(queue_dev_key, e.device) {
            // Fail closed on device-key mismatch or GetDevice failure: wait on the CPU
            // so the GPU can never sample a non-resident texture while avoiding a
            // cross-device queue.Wait.
            fallback.push((e.fence.clone(), e.value));
            static SAID: AtomicBool = AtomicBool::new(false);
            if !SAID.swap(true, Ordering::Relaxed) {
                tracing::warn!(
                    queue_device = ?queue_dev_key,
                    pending_device = e.device,
                    "residency: device key mismatch in gate; falling back to CPU wait (said once)"
                );
            }
            continue;
        }
        // SAFETY: live queue and fence.
        match unsafe { queue.Wait(&e.fence, e.value) } {
            Ok(()) => {
                e.waited.push(key);
                ASYNC_COUNTS[3].fetch_add(1, Ordering::Relaxed);
            }
            Err(err) => {
                fallback.push((e.fence.clone(), e.value));
                static SAID: AtomicBool = AtomicBool::new(false);
                if !SAID.swap(true, Ordering::Relaxed) {
                    tracing::warn!(error = %err, "residency: queue.Wait failed for async texture residency (said once)");
                }
            }
        }
    }
    drop(p);
    if !retired.is_empty() {
        crate::host::retire_release(0, retired);
    }
    if !excess_fences.is_empty() {
        crate::host::retire_release(0, excess_fences);
    }
    if !fallback.is_empty() {
        let deadline = Instant::now() + GATE_WAIT;
        for (fence, value) in fallback {
            wait_for(&fence, value, deadline)?;
        }
    }
    Ok(())
}

/// Submits a host command list batch behind any pending texture paging work.
///
/// # Safety
/// The lists must be closed, valid for `queue`, and their resources kept alive
/// until the GPU completes the batch.
pub(crate) unsafe fn execute(
    queue: &ID3D12CommandQueue,
    lists: &[Option<ID3D12CommandList>],
) -> windows::core::Result<()> {
    let _note = crate::stall::doing(crate::stall::Doing::CardSubmit, lists.len() as u64);
    gate(queue)?;
    // SAFETY: caller upholds `ExecuteCommandLists` requirements.
    unsafe { queue.ExecuteCommandLists(lists) };
    Ok(())
}

#[derive(Clone)]
pub(crate) struct PublicationFence {
    fence: ID3D12Fence,
    value: u64,
}

unsafe impl Send for PublicationFence {}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Publication {
    Ready,
    Waiting,
    Lost,
}

impl PublicationFence {
    #[inline(never)]
    pub(crate) fn status(&self) -> Publication {
        match unsafe { self.fence.GetCompletedValue() } {
            u64::MAX => Publication::Lost,
            value if value >= self.value => Publication::Ready,
            _ => Publication::Waiting,
        }
    }
}

#[inline]
pub(crate) fn settle(resource: &ID3D12Resource, nonblocking: bool) -> Result<(), Option<PublicationFence>> {
    if PENDING.load(Ordering::Acquire) == 0 {
        return Ok(());
    }
    settle_pending(resource, nonblocking)
}

#[inline(never)]
fn settle_pending(resource: &ID3D12Resource, nonblocking: bool) -> Result<(), Option<PublicationFence>> {
    let mut retired = Vec::new();
    let mut excess_fences = Vec::new();
    let key = resource.as_raw() as usize;
    let waits: Vec<_> = {
        let mut p = paging();
        let waits = p.pending.iter().filter(|e| e.resource.as_raw() as usize == key).map(|e| {
            PublicationFence { fence: e.fence.clone(), value: e.value }
        }).collect();
        prune(&mut p, &mut retired, &mut excess_fences);
        waits
    };
    if !retired.is_empty() {
        crate::host::retire_release(0, retired);
    }
    if !excess_fences.is_empty() {
        crate::host::retire_release(0, excess_fences);
    }
    let mut deadline = None;
    for wait in waits {
        match wait.status() {
            Publication::Ready => continue,
            Publication::Lost => return Err(None),
            Publication::Waiting => {}
        }
        if !nonblocking && !PAGING_BACKOFF.load(Ordering::Acquire) {
            ASYNC_COUNTS[2].fetch_add(1, Ordering::Relaxed);
            let _zone = larp_tracy::zone!("residency: a view waits for its texture");
            let deadline = *deadline.get_or_insert_with(|| Instant::now() + SETTLE_WAIT);
            if wait_for(&wait.fence, wait.value, deadline).is_ok() {
                continue;
            }
            if wait.status() == Publication::Lost {
                return Err(None);
            }
        }
        return Err(Some(wait));
    }
    Ok(())
}

#[inline(never)]
fn wait_for(fence: &ID3D12Fence, value: u64, deadline: Instant) -> windows::core::Result<()> {
    let _note = crate::stall::doing(crate::stall::Doing::CardWait, value);
    let result = wait_until(
        value,
        deadline,
        // SAFETY: Query a live fence.
        || unsafe { fence.GetCompletedValue() },
        // SAFETY: The fence is live and the event handle stays open after a timeout.
        |event| unsafe { fence.SetEventOnCompletion(value, event) },
    );
    if let Err(error) = &result
        && error.code() == ERROR_TIMEOUT.to_hresult()
    {
        let p = paging();
        let first = !p.pending.is_empty() && !PAGING_BACKOFF.swap(true, Ordering::AcqRel);
        drop(p);
        if first {
            tracing::warn!(value, "residency: paging fence timed out; pausing async paging until the queue drains");
        }
    }
    result
}

#[inline(never)]
fn wait_until(
    value: u64,
    deadline: Instant,
    mut completed: impl FnMut() -> u64,
    register: impl FnOnce(HANDLE) -> windows::core::Result<()>,
) -> windows::core::Result<()> {
    let mut done = completed();
    if done < value && Instant::now() < deadline {
        let mut event = PAGING_EVENT.with(|event| event.0).filter(|&event| register(event).is_ok());
        let mut spins = 32;
        while done < value {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            if let Some(handle) = event {
                let rem_ms = left.as_millis().clamp(1, u128::from(u32::MAX - 1)) as u32;
                // SAFETY: The event handle stays open through this wait.
                if unsafe { WaitForSingleObject(handle, rem_ms) } == WAIT_FAILED {
                    event = None;
                }
            } else if spins > 0 {
                spins -= 1;
                std::hint::spin_loop();
            } else {
                std::thread::sleep(left.min(PAGING_FALLBACK_POLL));
            }
            done = completed();
        }
    }
    if done < value {
        done = completed();
    }
    match done {
        u64::MAX => Err(DXGI_ERROR_DEVICE_REMOVED.into()),
        done if done >= value => Ok(()),
        _ => Err(ERROR_TIMEOUT.to_hresult().into()),
    }
}

/// Telemetry for `crate::made`: `[paged, refused, views_waited, queue_waits]`.
pub(crate) fn async_counts() -> [u64; 4] {
    ASYNC_COUNTS.each_ref().map(|c| c.load(Ordering::Relaxed))
}

#[cfg(test)]
pub(crate) fn counts() -> [u64; 4] {
    [
        COUNTS[0].load(Ordering::Relaxed),
        COUNTS[1].load(Ordering::Relaxed),
        COUNTS[2].load(Ordering::Relaxed),
        COUNTS[3].load(Ordering::Relaxed),
    ]
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    #[test]
    fn free_fence_pool_caps_at_max_and_returns_overflow() {
        let mut pool = Vec::new();
        for i in 0..super::MAX_FREE_FENCES {
            assert_eq!(super::push_capped(&mut pool, i, super::MAX_FREE_FENCES), None);
        }
        assert_eq!(pool.len(), super::MAX_FREE_FENCES);
        assert_eq!(super::push_capped(&mut pool, 999, super::MAX_FREE_FENCES), Some(999));
        assert_eq!(pool.len(), super::MAX_FREE_FENCES);
    }
    use std::ffi::OsStr;
    use std::os::windows::io::{AsRawHandle, BorrowedHandle};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    use windows::Win32::Foundation::{E_NOTIMPL, ERROR_TIMEOUT, HANDLE, WAIT_TIMEOUT};
    use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
    use windows::Win32::Graphics::Direct3D12::{
        D3D12_HEAP_DESC, D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS, D3D12_HEAP_FLAG_NONE, D3D12_HEAP_PROPERTIES,
        D3D12_HEAP_TYPE_DEFAULT, D3D12_HEAP_TYPE_UPLOAD, D3D12_RESIDENCY_PRIORITY_HIGH,
        D3D12_RESIDENCY_PRIORITY_LOW, D3D12_RESIDENCY_PRIORITY_MAXIMUM, D3D12_RESIDENCY_PRIORITY_MINIMUM,
        D3D12_RESIDENCY_PRIORITY_NORMAL, D3D12_RESOURCE_DESC, D3D12_RESOURCE_DIMENSION_BUFFER,
        D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_FLAGS, D3D12_RESOURCE_STATE_COMMON,
        D3D12_RESOURCE_STATE_GENERIC_READ, D3D12_TEXTURE_LAYOUT_ROW_MAJOR, D3D12CreateDevice, ID3D12Device,
        ID3D12Heap, ID3D12Resource,
    };
    use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
    use windows::Win32::Graphics::Dxgi::DXGI_ERROR_DEVICE_REMOVED;
    use windows::Win32::System::Threading::{SetEvent, WaitForSingleObject};

    use super::{
        Mode, Priority, TITLE_HEAP_COPY, counts, decide, gate_uses_queue_wait, may_page_async, mode, set_heap,
        set_resource, wait_until, windows_high,
    };

    #[test]
    fn a_refused_residency_retries_unless_the_ledger_is_off_or_the_card_is_large() {
        use crate::cardmem::LedgerMode;
        assert!(!super::retries_past_refusal(LedgerMode::Off, false));
        assert!(super::retries_past_refusal(LedgerMode::Warn, false));
        assert!(super::retries_past_refusal(LedgerMode::Enforce, false));
        for mode in [LedgerMode::Off, LedgerMode::Warn, LedgerMode::Enforce] {
            assert!(!super::retries_past_refusal(mode, true));
        }
    }

    fn ladder(retries: bool, answers: &[bool]) -> (Vec<&'static str>, bool, bool) {
        use windows::Win32::Graphics::Direct3D12::{D3D12_RESIDENCY_FLAG_DENY_OVERBUDGET, D3D12_RESIDENCY_FLAG_NONE};
        let calls = std::cell::RefCell::new(Vec::new());
        let mut answers = answers.iter().copied();
        let (asked, owed) = super::resident_or_owed(
            retries,
            |flags| {
                calls.borrow_mut().push(match flags {
                    D3D12_RESIDENCY_FLAG_DENY_OVERBUDGET => "deny",
                    D3D12_RESIDENCY_FLAG_NONE => "none",
                    _ => "other",
                });
                if answers.next().expect("an answer per call") { Ok(()) } else { Err(()) }
            },
            || calls.borrow_mut().push("relieve"),
        );
        (calls.into_inner(), asked.is_ok(), owed)
    }

    #[test]
    fn a_residency_refused_after_relief_is_never_paged_past_the_budget_asynchronously() {
        assert_eq!(ladder(true, &[true]), (vec!["deny"], true, false));
        assert_eq!(ladder(true, &[false, true]), (vec!["deny", "relieve", "deny"], true, false));
        assert_eq!(ladder(true, &[false, false]), (vec!["deny", "relieve", "deny"], false, true));
        assert_eq!(ladder(false, &[false]), (vec!["deny"], false, false));
        assert_eq!(ladder(false, &[true]), (vec!["deny"], true, false));
    }

    #[test]
    fn env_mode_defaults_to_auto_and_reads_on_off_words() {
        assert_eq!(mode(None), Mode::Auto);
        assert_eq!(mode(Some(OsStr::new(""))), Mode::Auto);
        assert_eq!(mode(Some(OsStr::new("auto"))), Mode::Auto);
        assert_eq!(mode(Some(OsStr::new(" AUTO "))), Mode::Auto);
        assert_eq!(mode(Some(OsStr::new("maybe"))), Mode::Auto);
        for on in ["1", "on", "ON", "true", "TRUE", "yes", "YES", " 1 ", "on\r\n"] {
            assert_eq!(mode(Some(OsStr::new(on))), Mode::On, "{on:?} should force residency priorities on");
        }
        for off in ["0", "off", "OFF", "false", "FALSE", "no", "NO", " 0 ", "off\r\n", "\tfalse "] {
            assert_eq!(mode(Some(OsStr::new(off))), Mode::Off, "{off:?} should disable residency priorities");
        }
    }

    #[test]
    fn auto_mode_tags_all_cards_and_overrides_win_on_every_card() {
        let gib = |n: u64| n << 30;
        for dedicated in [gib(6), gib(8), gib(10) - 1, gib(10), gib(12), gib(16), gib(32)] {
            assert_eq!(decide(Mode::Auto, dedicated), Some(true), "auto at {dedicated}");
            assert_eq!(decide(Mode::On, dedicated), Some(true), "forced on at {dedicated}");
            assert_eq!(decide(Mode::Off, dedicated), Some(false), "forced off at {dedicated}");
        }
        assert_eq!(decide(Mode::Auto, 0), None);
        assert_eq!(decide(Mode::On, 0), Some(true));
        assert_eq!(decide(Mode::Off, 0), Some(false));
    }

    fn enabled_on_card(name: &str, simulated_mb: &str, asked: Option<&str>, expected: bool) {
        crate::cardmem::isolated_gpu_test_env(name, Some(simulated_mb), &[("LARP_RESIDENCY_PRIORITY", asked)], || {
            let host = crate::host::host().expect("D3D12 host");
            assert_eq!(host.adapter_memory(), simulated_mb.parse::<u64>().unwrap() << 20);
            assert_eq!(super::enabled(), expected);
            assert_eq!(super::enabled(), expected);
        });
    }

    #[test]
    fn auto_tags_a_6_gib_card() {
        enabled_on_card(concat!(module_path!(), "::auto_tags_a_6_gib_card"), "6144", None, true);
    }

    #[test]
    fn auto_tags_a_32_gib_card() {
        enabled_on_card(concat!(module_path!(), "::auto_tags_a_32_gib_card"), "32768", Some("auto"), true);
    }

    #[test]
    fn forced_on_tags_an_8_gib_card() {
        enabled_on_card(concat!(module_path!(), "::forced_on_tags_an_8_gib_card"), "8192", Some("1"), true);
    }

    #[test]
    fn forced_off_leaves_a_12_gib_card_to_wddm() {
        enabled_on_card(concat!(module_path!(), "::forced_off_leaves_a_12_gib_card_to_wddm"), "12288", Some("0"), false);
    }

    #[test]
    fn priority_ordering_stays_within_d3d12_guaranteed_range() {
        let min = D3D12_RESIDENCY_PRIORITY_MINIMUM.0 as u32;
        let low = Priority::Low.raw().0 as u32;
        let normal = D3D12_RESIDENCY_PRIORITY_NORMAL.0 as u32;
        let elevated = Priority::Elevated.raw().0 as u32;
        let critical = Priority::Critical.raw().0 as u32;
        let max = D3D12_RESIDENCY_PRIORITY_MAXIMUM.0 as u32;

        assert_eq!(low, D3D12_RESIDENCY_PRIORITY_LOW.0 as u32);
        assert_eq!(critical, D3D12_RESIDENCY_PRIORITY_HIGH.0 as u32);
        assert!(min < low);
        assert!(low < normal);
        assert!(normal < elevated);
        assert!(elevated < critical);
        assert!(critical < max);
        // A heap's size counts as Windows counts it, and never past the bits it has.
        let heap = |p: Priority, bytes| p.raw_of_heap(bytes).0 as u32;
        assert_eq!(heap(Priority::Critical, 128 << 20), critical + 13);
        assert_eq!(heap(Priority::Critical, u64::MAX), critical + 0xFFFF);
        assert_eq!(heap(Priority::Elevated, 128 << 20), elevated);
        assert_eq!(heap(Priority::Last, 16 << 20), critical + 0xFFFF);
        assert!(heap(Priority::Last, 0) < max);
    }

    #[test]
    fn the_copy_of_the_titles_graphics_heap_is_not_below_high() {
        // Anything under `HIGH` is `NORMAL` to VidMm, and gives way to every new heap at `HIGH`.
        assert!(TITLE_HEAP_COPY.raw().0 as u32 >= D3D12_RESIDENCY_PRIORITY_HIGH.0 as u32);
    }

    #[test]
    fn what_windows_already_puts_highest_is_left_alone() {
        for flags in [1, 2, 4, 5, 6, 0x24] {
            assert!(windows_high(D3D12_RESOURCE_FLAGS(flags)), "{flags:#x}");
        }
        // None; not read by shaders; simultaneous access.
        for flags in [0, 8, 0x20] {
            assert!(!windows_high(D3D12_RESOURCE_FLAGS(flags)), "{flags:#x}");
        }
    }

    #[test]
    fn gate_fails_closed_on_device_key_mismatch_or_missing_device() {
        assert!(gate_uses_queue_wait(Some(0x1000), 0x1000));
        assert!(!gate_uses_queue_wait(Some(0x2000), 0x1000));
        assert!(!gate_uses_queue_wait(None, 0x1000));
    }

    #[test]
    fn paging_admission_preserves_async_when_there_is_room() {
        assert!(may_page_async(Some(256 << 20), false));
        assert!(may_page_async(None, false));
        assert!(!may_page_async(Some(0), false));
        assert!(!may_page_async(Some(256 << 20), true));
        assert!(!may_page_async(None, true));
    }

    #[test]
    fn completed_paging_fence_skips_event_registration() {
        let deadline = Instant::now() + Duration::from_secs(2);
        wait_until(7, deadline, || 7, |_| panic!("completed fence must not register")).unwrap();
    }

    #[test]
    fn cpu_residency_wait_wakes_when_another_thread_signals_completion() {
        let completed = AtomicU64::new(0);
        let mut queries = 0;
        let deadline = Instant::now() + Duration::from_secs(2);
        std::thread::scope(|scope| {
            wait_until(
                7,
                deadline,
                || {
                    queries += 1;
                    completed.load(Ordering::Acquire)
                },
                |event| {
                    // SAFETY: The event handle stays open through the scoped thread.
                    let event = unsafe { BorrowedHandle::borrow_raw(event.0) };
                    let completed = &completed;
                    scope.spawn(move || {
                        std::thread::sleep(Duration::from_millis(10));
                        completed.store(7, Ordering::Release);
                        // SAFETY: The event handle is still open.
                        unsafe { SetEvent(HANDLE(event.as_raw_handle())) }.unwrap();
                    });
                    Ok(())
                },
            )
            .unwrap();
        });
        assert_eq!(queries, 2);
        assert!(Instant::now() < deadline);
    }

    #[test]
    fn cpu_residency_wait_wakes_on_completion_after_a_stale_signal() {
        let event = Cell::new(None::<HANDLE>);
        let mut reports = [0, 0, 7].into_iter();
        let began = Instant::now();
        let deadline = began + Duration::from_secs(2);
        wait_until(
            7,
            deadline,
            || {
                let done = reports.next().unwrap();
                if done == 0 && let Some(handle) = event.get() {
                    // SAFETY: The event handle is still open.
                    unsafe { SetEvent(handle) }.unwrap();
                }
                done
            },
            |handle| {
                event.set(Some(handle));
                // SAFETY: The event handle is still open.
                unsafe { SetEvent(handle) }
            },
        )
        .unwrap();
        assert!(Instant::now() < deadline);
        assert!(reports.next().is_none());
        // SAFETY: The event handle is still open.
        assert_eq!(unsafe { WaitForSingleObject(event.get().unwrap(), 0) }, WAIT_TIMEOUT);
    }

    #[test]
    fn cpu_residency_wait_rejects_device_removal() {
        let deadline = Instant::now() + Duration::from_secs(2);
        let error = wait_until(1, deadline, || u64::MAX, |_| panic!("removed device must not register"))
            .unwrap_err();
        assert_eq!(error.code(), DXGI_ERROR_DEVICE_REMOVED);
    }

    #[test]
    fn cpu_residency_wait_rechecks_completion_at_the_deadline() {
        let mut reports = [0, 1].into_iter();
        wait_until(1, Instant::now(), || reports.next().unwrap(), |_| {
            panic!("expired deadline must not register")
        })
        .unwrap();
        assert!(reports.next().is_none());
    }

    #[test]
    fn stalled_paging_obeys_the_cpu_deadline() {
        for registration in [Ok(()), Err(E_NOTIMPL.into())] {
            let began = Instant::now();
            let limit = Duration::from_millis(5);
            let error = wait_until(1, began + limit, || 0, |_| registration).unwrap_err();
            assert_eq!(error.code(), ERROR_TIMEOUT.to_hresult());
            assert!(began.elapsed() >= limit);
            assert!(began.elapsed() < Duration::from_secs(2));
        }
    }

    #[test]
    #[ignore = "requires a D3D12 device"]
    fn set_residency_priority_succeeds_for_all_tiers_on_hardware() {
        let mut device: Option<ID3D12Device> = None;
        // SAFETY: plain device creation on the default adapter.
        unsafe { D3D12CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut device) }
            .expect("D3D12CreateDevice failed");
        let device = device.expect("D3D12 device missing");

        let before = counts();

        // 1. Committed DEFAULT buffers: one for unordered access is left alone, a plain one -> Elevated.
        let default_heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
        let uav_desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: 65536,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            ..Default::default()
        };
        let mut uav_buf: Option<ID3D12Resource> = None;
        // SAFETY: plain committed buffer creation.
        unsafe {
            device.CreateCommittedResource(
                &default_heap,
                D3D12_HEAP_FLAG_NONE,
                &uav_desc,
                D3D12_RESOURCE_STATE_COMMON,
                None,
                &mut uav_buf,
            )
        }
        .expect("CreateCommittedResource (default) failed");
        set_resource(&device, uav_buf.as_ref().unwrap(), Priority::Elevated);
        let mut plain_buf: Option<ID3D12Resource> = None;
        // SAFETY: Preconditions: `device` is live and `uav_desc` has valid buffer dimensions.
        // Invariants: creates an independent committed buffer with default flags.
        // Postconditions: `plain_buf` receives an owning COM reference on `Ok(())`.
        unsafe {
            device.CreateCommittedResource(
                &default_heap,
                D3D12_HEAP_FLAG_NONE,
                &D3D12_RESOURCE_DESC { Flags: Default::default(), ..uav_desc },
                D3D12_RESOURCE_STATE_COMMON,
                None,
                &mut plain_buf,
            )
        }
        .expect("CreateCommittedResource (plain) failed");
        set_resource(&device, plain_buf.as_ref().unwrap(), Priority::Elevated);

        // 2. Committed UPLOAD buffer -> Low.
        let upload_heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_UPLOAD, ..Default::default() };
        let upload_desc = D3D12_RESOURCE_DESC { Flags: Default::default(), ..uav_desc };
        let mut upload_buf: Option<ID3D12Resource> = None;
        // SAFETY: plain committed upload buffer creation.
        unsafe {
            device.CreateCommittedResource(
                &upload_heap,
                D3D12_HEAP_FLAG_NONE,
                &upload_desc,
                D3D12_RESOURCE_STATE_GENERIC_READ,
                None,
                &mut upload_buf,
            )
        }
        .expect("CreateCommittedResource (upload) failed");
        set_resource(&device, upload_buf.as_ref().unwrap(), Priority::Low);

        // 3. Card ID3D12Heap -> Critical.
        let heap_desc = D3D12_HEAP_DESC {
            SizeInBytes: 65536,
            Properties: default_heap,
            Alignment: 0,
            Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS,
        };
        let mut card_heap: Option<ID3D12Heap> = None;
        // SAFETY: plain heap creation.
        unsafe { device.CreateHeap(&heap_desc, &mut card_heap) }.expect("CreateHeap failed");
        set_heap(&device, card_heap.as_ref().unwrap(), Priority::Critical);

        let after = counts();
        assert_eq!(after[0] - before[0], 1, "Critical heap priority should succeed");
        assert_eq!(after[1] - before[1], 1, "Elevated resource priority should succeed");
        assert_eq!(after[2] - before[2], 1, "Low resource priority should succeed");
        assert_eq!(after[3] - before[3], 0, "no SetResidencyPriority errors expected");
    }
}
