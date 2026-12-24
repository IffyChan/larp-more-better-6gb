//! Reverse ReBAR (`LARP_RRB=1`, off by default): spills eligible GPU resources
//! into host system RAM (`D3D12_MEMORY_POOL_L0`) when local VRAM approaches its
//! budget target, keeping VRAM usage clear of the budget by a configurable margin.
//! With room under the line, allocations remain in local VRAM as usual.
//!
//! **The line** is the card memory budget (`crate::cardmem::Figures::budget`)
//! minus [`margin`]: one tenth of the budget, at least 512 MiB
//! (`LARP_RRB_MARGIN_MB` overrides it; `0` places the line at 100% of the
//! budget). [`crate::cardmem::rrb_room`] tests it.
//!
//! What spills to L0 RAM past the line:
//! - streamed textures (`crate::texheap` RRB pool in `d3d12ma/shim.cpp`),
//!   excluding render targets, depth-stencil textures, and UAV textures;
//! - committed read-only texture objects (`crate::resource::host_texture`,
//!   [`texture_heap`]), excluding RT, DS, and UAV textures;
//! - host copies of title memory (`crate::cardmem::may_place` and
//!   `Host::uav_buffer` for `Pool::Copies`, [`buffer_heap`]);
//! - streamed geometry buffers (`Host::uav_buffer` for `Pool::Geometry`), only
//!   past both the target (`crate::cardmem::may_grow`) and the line
//!   (`crate::cardmem::rrb_room`).
//!
//! What always stays on the card: render targets, depth-stencil buffers and
//! twins, UAV textures written by shaders, ray tracing structures, binding and
//! frame-generation / upscaler surfaces.
//!
//! **Free-RAM guard:** allocations spill to L0 RAM only while host physical RAM
//! and commit room each retain at least [`keep`] MiB free (`LARP_RRB_KEEP_MB`,
//! default 2048).

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, Once, OnceLock};
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D12::{
    D3D12_CPU_PAGE_PROPERTY_NOT_AVAILABLE, D3D12_HEAP_PROPERTIES, D3D12_HEAP_TYPE_CUSTOM, D3D12_MEMORY_POOL_L0,
};
use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

/// Whether Reverse ReBAR is enabled for the run (`LARP_RRB` = `1`, `on`, or
/// `true`, case-insensitive; default off).
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| parse_on(std::env::var("LARP_RRB").ok().as_deref()))
}

fn parse_on(raw: Option<&str>) -> bool {
    raw.is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "on" | "true"))
}

/// Maximum size in MiB of the streamed-texture L0 RAM pool (`LARP_RRB_MB`,
/// `64..=16384`, default `8192`).
pub(crate) fn pool_mb() -> u64 {
    static MB: OnceLock<u64> = OnceLock::new();
    *MB.get_or_init(|| parse_pool_mb(std::env::var("LARP_RRB_MB").ok().as_deref()))
}

fn parse_pool_mb(raw: Option<&str>) -> u64 {
    raw.and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(8192)
        .clamp(64, 16384)
}

/// Minimum free physical RAM and commit room in MiB kept on the host
/// (`LARP_RRB_KEEP_MB`, `512..=65536`, default `2048`).
pub(crate) fn keep() -> u64 {
    static KEEP: OnceLock<u64> = OnceLock::new();
    *KEEP.get_or_init(|| parse_keep_mb(std::env::var("LARP_RRB_KEEP_MB").ok().as_deref()))
}

fn parse_keep_mb(raw: Option<&str>) -> u64 {
    raw.and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(2048)
        .clamp(512, 65536)
}

/// Margin under the card budget held clear when Reverse ReBAR is on, for a
/// budget of `budget` bytes: `LARP_RRB_MARGIN_MB` (`0..=65536` MiB), else
/// `max(budget / 10, 512 MiB)`.
pub(crate) fn margin(budget: u64) -> u64 {
    static ASKED: OnceLock<Option<u64>> = OnceLock::new();
    let asked = *ASKED.get_or_init(|| parse_margin_mb(std::env::var("LARP_RRB_MARGIN_MB").ok().as_deref()));
    margin_with(asked, budget)
}

fn parse_margin_mb(raw: Option<&str>) -> Option<u64> {
    raw.and_then(|v| v.trim().parse::<u64>().ok())
        .map(|mb| mb.min(65536))
}

const fn margin_with(asked_mb: Option<u64>, budget: u64) -> u64 {
    match asked_mb {
        Some(mb) => mb << 20,
        None => {
            let tenth = budget / 10;
            let floor = 512 << 20;
            if tenth > floor { tenth } else { floor }
        }
    }
}

/// Allocation categories tracked by Reverse ReBAR.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// Non-RT/DS/UAV texture objects and streamed textures.
    Texture = 0,
    /// Streamed geometry buffers.
    Geometry = 1,
    /// Host copies of title memory.
    Copies = 2,
}

const KINDS: [&str; 3] = ["texture objects", "geometry buffers", "title memory copies"];

/// By kind: `[count, bytes, ram_guard_refused]`.
static MOVED: [[AtomicU64; 3]; 3] = [const { [const { AtomicU64::new(0) }; 3] }; 3];

/// Custom L0 host-RAM heap properties used by Reverse ReBAR: no CPU access,
/// GPU accesses over PCIe.
pub(crate) fn heap() -> D3D12_HEAP_PROPERTIES {
    D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_CUSTOM,
        CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_NOT_AVAILABLE,
        MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
        ..Default::default()
    }
}

/// Cached `(avail_phys, avail_commit)` from `GlobalMemoryStatusEx` (500 ms TTL).
fn system_ram_free() -> Option<(u64, u64)> {
    static CACHE: Mutex<Option<(Instant, u64, u64)>> = Mutex::new(None);
    const TTL: Duration = Duration::from_millis(500);
    let mut guard = CACHE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some((at, phys, commit)) = *guard
        && at.elapsed() < TTL
    {
        return Some((phys, commit));
    }
    // SAFETY: Preconditions: `MEMORYSTATUSEX` is a plain Win32 POD struct where all-zero bits
    // are valid and `dwLength` is set to `size_of::<MEMORYSTATUSEX>() as u32` before calling
    // `GlobalMemoryStatusEx`.
    // Invariants: `GlobalMemoryStatusEx` writes only to the stack-owned `mem` buffer and holds
    // no pointers after returning.
    // Postconditions: when the return value is non-zero, `ullAvailPhys` and `ullAvailPageFile`
    // contain valid byte counts from the OS.
    let mut mem: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    mem.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
    let ok = unsafe { GlobalMemoryStatusEx(&mut mem) } != 0;
    if !ok {
        return None;
    }
    let pair = (mem.ullAvailPhys, mem.ullAvailPageFile);
    *guard = Some((Instant::now(), pair.0, pair.1));
    Some(pair)
}

/// Whether `bytes` more in host RAM leaves at least [`keep`] MiB of physical
/// RAM and commit room free. Returns `true` if OS memory figures are unavailable.
pub(crate) fn has_ram_room(bytes: u64) -> bool {
    let Some((free_physical, free_commit)) = system_ram_free() else {
        return true;
    };
    let required = bytes.saturating_add(keep() << 20);
    free_physical >= required && free_commit >= required
}

fn heap_for(kind: Kind, bytes: u64) -> Option<D3D12_HEAP_PROPERTIES> {
    if !on() {
        return None;
    }
    let card_room = match kind {
        Kind::Geometry => crate::cardmem::may_grow(bytes) || crate::cardmem::rrb_room(bytes, true),
        Kind::Texture | Kind::Copies => crate::cardmem::rrb_room(bytes, true),
    };
    if card_room {
        return None;
    }
    if has_ram_room(bytes) {
        return Some(heap());
    }
    let refused = MOVED[kind as usize][2].fetch_add(1, Relaxed) + 1;
    if refused.is_power_of_two() {
        tracing::warn!(
            kind = KINDS[kind as usize],
            refused,
            keep_mb = keep(),
            "Reverse ReBAR: host free RAM is at its floor (LARP_RRB_KEEP_MB): made on the card instead"
        );
    }
    None
}

/// Returns `true` if a texture's `D3D12_RESOURCE_FLAGS` bitmask is eligible for
/// Reverse ReBAR spill (neither RT, DS, nor UAV).
#[inline]
const fn texture_flags_eligible(flags: u32) -> bool {
    const TARGET: u32 = 1;
    const DEPTH: u32 = 2;
    const UNORDERED: u32 = 4;
    flags & (TARGET | DEPTH | UNORDERED) == 0
}

/// Heap for a texture object of `flags` (`D3D12_RESOURCE_FLAGS`) and `bytes`:
/// `None` for render targets, depth-stencil textures, and UAV textures.
pub(crate) fn texture_heap(flags: u32, bytes: u64) -> Option<D3D12_HEAP_PROPERTIES> {
    if !texture_flags_eligible(flags) {
        return None;
    }
    heap_for(Kind::Texture, bytes)
}

#[inline]
const fn buffer_pool_kind(pool: crate::hostmem::Pool) -> Option<Kind> {
    match pool {
        crate::hostmem::Pool::Geometry => Some(Kind::Geometry),
        crate::hostmem::Pool::Copies => Some(Kind::Copies),
        _ => None,
    }
}

/// Heap for a buffer in `pool` of `bytes`: geometry (`may_grow`) and host copies
/// (`rrb_room`) spill to L0 RAM; all other pools stay on the card.
pub(crate) fn buffer_heap(pool: crate::hostmem::Pool, bytes: u64) -> Option<(Kind, D3D12_HEAP_PROPERTIES)> {
    let kind = buffer_pool_kind(pool)?;
    heap_for(kind, bytes).map(|h| (kind, h))
}

/// Records an allocation of `kind` and `bytes` placed in host L0 RAM.
pub(crate) fn made(kind: Kind, bytes: u64) {
    let m = &MOVED[kind as usize];
    let n = m[0].fetch_add(1, Relaxed) + 1;
    let total = m[1].fetch_add(bytes, Relaxed) + bytes;
    if n.is_power_of_two() {
        tracing::info!(
            kind = KINDS[kind as usize],
            count = n,
            mb = total >> 20,
            line_mb = crate::cardmem::rrb_line().map_or(0, |l| l >> 20),
            "Reverse ReBAR: made in the PC's memory (the card at its line)"
        );
    }
}

/// Logs once per kind when the D3D12 device refuses an L0 RAM creation and we
/// fall back to local VRAM.
pub(crate) fn refused_by_device(kind: Kind, error: &windows::core::Error) {
    static SAID: [Once; 3] = [const { Once::new() }; 3];
    SAID[kind as usize].call_once(|| {
        tracing::warn!(
            kind = KINDS[kind as usize],
            %error,
            "Reverse ReBAR: the device refused this in the PC's memory: made on the card instead (said once)"
        );
    });
}

/// Logs startup banner once when Reverse ReBAR is enabled.
pub(crate) fn say_on() {
    static SAID: Once = Once::new();
    if on() {
        SAID.call_once(|| {
            tracing::info!(
                keep_mb = keep(),
                pool_mb = pool_mb(),
                line_mb = crate::cardmem::rrb_line().map_or(0, |l| l >> 20),
                "Reverse ReBAR: on: past its line under the card's budget, streamed textures, texture objects that are \
                 no targets or depth and that no shader writes, copies of title memory and then geometry go to the PC's memory while it keeps \
                 this much free; targets, depth, images shaders write and ray tracing stay on the card"
            );
        });
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Kind, buffer_heap, buffer_pool_kind, heap, margin_with, parse_keep_mb, parse_margin_mb, parse_on,
        parse_pool_mb, texture_flags_eligible, texture_heap,
    };
    use crate::hostmem::Pool;
    use windows::Win32::Graphics::Direct3D12::{
        D3D12_CPU_PAGE_PROPERTY_NOT_AVAILABLE, D3D12_HEAP_TYPE_CUSTOM, D3D12_MEMORY_POOL_L0,
    };

    #[test]
    fn env_parsing_defaults_off_and_clamps_limits() {
        assert!(!parse_on(None));
        assert!(!parse_on(Some("")));
        assert!(!parse_on(Some("0")));
        assert!(!parse_on(Some("false")));
        assert!(!parse_on(Some("off")));
        for truthy in ["1", "on", "ON", "true", "TRUE", " 1 ", " True\r\n"] {
            assert!(parse_on(Some(truthy)), "{truthy:?} should enable RRB");
        }

        assert_eq!(parse_pool_mb(None), 8192);
        assert_eq!(parse_pool_mb(Some("bad")), 8192);
        assert_eq!(parse_pool_mb(Some("1")), 64);
        assert_eq!(parse_pool_mb(Some("2048")), 2048);
        assert_eq!(parse_pool_mb(Some("999999")), 16384);

        assert_eq!(parse_keep_mb(None), 2048);
        assert_eq!(parse_keep_mb(Some("bad")), 2048);
        assert_eq!(parse_keep_mb(Some("128")), 512);
        assert_eq!(parse_keep_mb(Some("4096")), 4096);
        assert_eq!(parse_keep_mb(Some("100000")), 65536);

        assert_eq!(parse_margin_mb(None), None);
        assert_eq!(parse_margin_mb(Some("bad")), None);
        assert_eq!(parse_margin_mb(Some("0")), Some(0));
        assert_eq!(parse_margin_mb(Some("768")), Some(768));
        assert_eq!(parse_margin_mb(Some("100000")), Some(65536));
    }

    #[test]
    fn margin_math_uses_floor_tenth_or_override() {
        const MIB: u64 = 1 << 20;
        // Small card (4 GiB): tenth is ~409 MiB < 512 MiB floor -> 512 MiB.
        assert_eq!(margin_with(None, 4096 * MIB), 512 * MIB);
        // 6 GiB card: tenth is ~614.4 MiB > 512 MiB floor.
        assert_eq!(margin_with(None, 6144 * MIB), (6144 * MIB) / 10);
        // Explicit override wins, including 0.
        assert_eq!(margin_with(Some(0), 6144 * MIB), 0);
        assert_eq!(margin_with(Some(1024), 6144 * MIB), 1024 * MIB);
    }

    #[test]
    fn texture_heap_excludes_rt_ds_and_uav_flags() {
        // Render target (1), depth-stencil (2), unordered access (4), and combinations stay on card.
        for flags in [1, 2, 4, 1 | 2, 1 | 4, 2 | 4, 1 | 2 | 4, 0x24] {
            assert!(!texture_flags_eligible(flags), "flags {flags:#x} must be excluded");
            assert_eq!(texture_heap(flags, 4 << 20), None);
        }
        // Plain read-only, deny-shader-resource (8), or simultaneous-access (0x20) are eligible.
        for flags in [0, 8, 0x20] {
            assert!(texture_flags_eligible(flags), "flags {flags:#x} should be eligible");
        }
        let h = heap();
        assert_eq!(h.Type, D3D12_HEAP_TYPE_CUSTOM);
        assert_eq!(h.CPUPageProperty, D3D12_CPU_PAGE_PROPERTY_NOT_AVAILABLE);
        assert_eq!(h.MemoryPoolPreference, D3D12_MEMORY_POOL_L0);
    }

    #[test]
    fn buffer_heap_filters_to_geometry_and_copies_only() {
        assert_eq!(buffer_pool_kind(Pool::Geometry), Some(Kind::Geometry));
        assert_eq!(buffer_pool_kind(Pool::Copies), Some(Kind::Copies));
        for pool in [
            Pool::Streamed,
            Pool::Textures,
            Pool::FedHeap,
            Pool::RayTracing,
            Pool::Bind,
            Pool::FrameGen,
            Pool::Sharpen,
            Pool::Upload,
            Pool::ReadBack,
            Pool::Diagnostics,
            Pool::AliasPool,
        ] {
            assert_eq!(buffer_pool_kind(pool), None);
            assert_eq!(buffer_heap(pool, 4 << 20), None);
        }
    }
}
