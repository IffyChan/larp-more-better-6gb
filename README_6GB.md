# larp-more-better-6gb

Personal fork of [larp-more-better](https://github.com/larp-more-better/larp-more-better) based on `v0.8.1` (`82a3657`). It collects patches aimed at keeping 6 GB cards under the DXGI memory budget and cutting frame-time drops without invalidating existing shader caches.

No files under `crates/larp-shader/`, `shaders/`, or `crates/larp-gpu/src/shader_cache.rs` are changed (`Cache: NONE`), so the compiled `bin/larp.exe` works with existing `v0.8.0` and `v0.8.1` shader caches.

The repository keeps `main` as an untouched mirror of upstream `larp-more-better/main`. Work happens on `rtx2060-6gb-v081`, which is the default branch. Licensing stays GPL-3.0-or-later, matching upstream.

## Patches (`82a3657..HEAD`)

| Commit | Source | Change |
|---|---|---|
| `45f768d` | `LMB #350`, `LMB #343`, `vodka 6c9ab45`, `vodka#4834` | Sampler `Arc` UB fix, allocator thread-end log, XeSS FG status clear, tight-card shadow copy cap (768 MiB) |
| `f20f936` | `vodka be442fa` (`#4088`) | Atomic descriptor filter in `texevents.rs` (skip registry lock on untracked teardowns) |
| `bf25366` | `vodka#4269`, `vodka#3819`, `vodka 3377e4e`, `vodka c21b51c` | `LARP_BUDGET_FIT`, 6 GB `WddmSpillGuard` (5 GiB floor), `LARP_TEXTURE_DETAIL`, `cpu_mip0`, shared pager slot resting |
| `79a88d2` | fork | Sync `TextureDetail` 7-choice contract across F10 overlay and in-game UI |
| `5ead10c` | `LMB #497` | Skip VRAM trim tick while `cardmem` `LOOK` mutex is held instead of resetting tier to `calm` |
| `80c70f7` | `LMB #498` | Forget older half of `trimmed_recent` at cap instead of clearing the entire map |
| `a1020e9` | `LMB #519` | Lower background helper thread priorities (`LARP_BG_HELPER_BELOW_NORMAL`, default on) and expose `LARP_GPU_UNTILE_MIN_KB` |
| `2a9e2f9` | `vodka 2d2073b` | Drop `directslab` `over_budget` refusal to prevent 64 KiB-aligned owned-slab VRAM fallback bloat |
| `2d4353f` | `vodka 8f6d27d` (`#5061`) | Reject null queue handle in `XTaskQueueGetPort` before dereferencing `queue(handle)` |
| `5f7b1bc` | `vodka 3c50204` (adapted) | Expose `LARP_KEPT_HOLES_CREDIT=0|1` override for `texheap` hole credit (default `0` on cards under 15 GiB) |
| `f86a6a4` | `vodka 3f8b7d7` (`#4407`), `vodka 3bfdc0f` | Sync `ModAtmosphere` and `ModPrecipitation` intensity in Rain Fix and keep rainy skies on partial preset restore |
| `3ec7063`, `7a6e1be`, `3e10253` | `vodka 6c92d6c`, `vodka f68af5a` (`#5377`) | Poll SDL every 16 ms when no pad is open; recheck upload arena space after failed allocation |
| `778e38e`, `ac4632a` | `LMB #623`, `LMB #751` | Keep DirectStorage archive reads and waiting streaming workers at normal priority |
| `6a35021` | `LMB #740` | Reserve offered local VRAM floor (`LARP_CARD_RESERVE`) on 3–12 GB cards |
| `d3ae281` | `Mothercore 9b385c7c` | Release card copy refs in `HostList::clear()` |
| `b8eae88` | `Darner #1180` | Preserve Windows `HIGH + size` residency on RT/DS/UAV resources and rank heaps in 10 MB steps |
| `00dee0a`, `82a902d` | `Darner RRB` (adapted) | Opt-in Reverse ReBAR (`LARP_RRB=1`): spill non-RT/DS/UAV textures, copies, and geometry to L0 RAM past `budget - margin` (`LARP_RRB_MARGIN_MB=0` triggers at 100% DXGI budget) |
| `59a13bf`, `e56fd17` | `LMB #823` (adapted) | Fix long-session `HostHeap::kept` / `STALE_STRUCTURE_SLOTS` / upload-pool / Bink staging / `HostList` leaks; throttle per-slot descriptor sweep to `<= 4 Hz`, zero-alloc requeue, keep LIFO allocators (`256/48`) |
| `61595ca` | fork | Unconditionally protect `placedrt` heaps (`HIGH+size`), set `HIGH` on D3D12MA RT/DS `pools[1]` and `LOW` on `rrb_pool` / `copyslab` L0 heaps, enable `Mode::Auto` residency on `<10 GiB` cards |
| `0b95599` | `LMB #877`, `#871`, `#891`, `#884` | Set `TOUCH_FRAMES = 3` for steady-use descriptor views; direct guarded read of linear Bink video planes; post-warmup DXIL shedding (64 MiB / 60 s, `THREAD_PRIORITY_LOWEST`); save-buffer pager loan past lowered budget |

## RTX 2060 6 GB Log Comparison

Test machine: RTX 2060 (5945 MiB VRAM, ~5.1 GiB DXGI budget, no ReBAR), 6c/12t CPU (`x86-64-v3`), 48 GB DDR4-3200, NVMe. Settings: `1664x936`, 30 FPS cap, XeSS FG 2x, DLSS `perf` (preset K), CAS `0.4`, `stream_budget = 4000`, `texture_detail = "max 1024 px"`.

Values below come from gameplay intervals (`>= 1000 draws/frame`) parsed out of `logs/play.log.err`: a 54.2 min run on the previous custom build (650 intervals) and a 69.7 min run on the current build (836 intervals, 125.1 min total session).

| Metric | Previous custom build (54.2 min) | Current build (69.7 min) |
|---|---|---|
| Base FPS (avg / med) | `24.05` / `25.2` | `27.67` / `28.2` (~56 with XeSS FG) |
| 5% low (p05) / 10% low (p10) | `10.7` / `14.9` | `23.9` / `24.6` |
| Intervals `<25 FPS` / `<20 FPS` | `48.9%` / `17.5%` | `13.0%` / `0.6%` |
| GPU wait (avg / p95) | `9.62 ms` / `46.90 ms` | `3.41 ms` / `8.10 ms` |
| DXGI VRAM avg / max | `101.1%` / `114%` | `97.4%` / `109%` |
| Errors | `0` | `0` |

### Reverse ReBAR Cutscene Spill Check (`82a902d`)

On 6 GB cards without Resizable BAR, cutscene spikes past `~105%` DXGI budget hit a sharp WDDM paging drop (`6–10 FPS`). Setting `LARP_RRB = "1"` with `LARP_RRB_MARGIN_MB = "0"` keeps normal gameplay (`<100%`) in local VRAM and spills overflow past `100%` into L0 RAM (11.9 min gameplay + cutscenes, 143 XeSS FG 5 s windows):

| Metric | `line = target` (`00dee0a`, ~94%) | `line = budget` (`82a902d`, 100%) |
|---|---|---|
| Base FPS (avg / med) | `24.69` / `24.30` | `25.95` / `25.80` (`51.74` shown 2x) |
| Min FPS | `21.9` (`43.7` shown) | `20.9` (`41.8` shown) |
| Windows `>=28 FPS` / `>=25 FPS` | `5.6%` / `22.2%` | `25.2%` / `63.6%` |
| Windows `<20 FPS` / `<10 FPS` | `0.0%` / `0.0%` | `0.0%` / `0.0%` |
| Max frame gap | `194.4 ms` | `142.8 ms` |
| Peak DXGI VRAM / `>=105%` samples | `96.0%` / `0` | `102.9%` / `0 of 215` |
| Errors | `0` | `0` |

### Long-Session Leak Fix Check (`e56fd17`)

24.9 min active gameplay (`31 min` session, 299 windows, `LARP_RRB = "1"`, `LARP_RRB_MARGIN_MB = "0"`):

| Metric | `v0.8.1-6gb.2` (40.3 min) | `e56fd17` (24.9 min) |
|---|---|---|
| Base FPS (avg / med) | `27.41` / `27.90` | `27.78` / `28.10` (`55.56` shown 2x) |
| 5% low (p05) / frame `p95` | `—` / `45.30 ms` | `23.50` / `42.50 ms` |
| Hitches `>50 ms` / `>100 ms` (per min) | — | `3.9` / `0.0` (worst `77.0 ms`) |
| Peak DXGI VRAM / `>=100%` samples | `100.6–102.9%` / `>0` | `98.6%` / `0 of 1108` |
| `LARP_RRB` spill to L0 RAM | `~1.25 GiB` (`16384` objects) | `16 MiB` (`256` objects) |
| Shared RAM (`nonloc`) growth | `1214 → 1643 MiB` (`+429 MiB`) | `1245.3 → 1245.2 MiB` (flat min 15→31) |
| `128M` heap churn | `119.1 / min` | `81.8 / min` (`-31%`) |
| Errors | `0` | `0` |

### WDDM Residency Prevention Check (`61595ca`)

3h 53m session (`146.2 min` active gameplay, `1755` windows, `LARP_RESIDENCY_PRIORITY = "1"`, `LARP_RRB = "1"`, `LARP_RRB_MARGIN_MB = "64"`):

| Metric | `e56fd17` (`RESIDENCY=0`, 37.5 min) | `61595ca` (`RESIDENCY=1`, 146.2 min) |
|---|---|---|
| Sticky `60 ms` / `8 FPS` stalls | Yes (`64.4 ms GPU`, `7.8 FPS`) | **`0` in 4 hours** |
| Base FPS (avg / med) | `26.10` / `27.15` | `26.64` / `27.50` |
| 5% low (p05) / frame `p95` | `18.30` / `54.60 ms` | `20.80` / `48.00 ms` |
| Hitches `>100 ms` (per min) | `10.9 / min` | `0.4 / min` (`-27×`) |
| Peak DXGI VRAM / `>=105%` samples | `103.2%` / `0` (stalled at `100.4%`) | `109.4%` / `265` (no sticky stall) |
| Errors | `0` | `0` |

### `v0.8.1-6gb.4` 6-Hour Soak Check (`#877`, `#871`, `#891`, `#884`)

5h 55m session (`167.2 min` active gameplay, `181.8 min` menu/AFK, `2006` gameplay windows, `overlay = off` in VISE, `LARP_RESIDENCY_PRIORITY = "1"`, `LARP_RRB = "1"`, `LARP_RRB_MARGIN_MB = "64"`):

| Metric (active gameplay) | `v0.8.1-6gb.3` (56.2 min) | `v0.8.1-6gb.4` (167.2 min) |
|---|---|---|
| Avg draws/frame | `4062` | `4039` (peak `10813`) |
| Base FPS (avg / med) | `24.86` / `24.30` | `26.17` / `26.40` (`~53` shown 2x) |
| 5% low (p05) / `<20 FPS` / `<15 FPS` | `19.60` / `6.5%` / — | `20.40` / `2.9%` / `0.0%` |
| Windows `>=28 FPS` | `25.0%` | `35.4%` |
| Frame `p95` / `p99` | `46.3` / `50.1 ms` | `42.6` / `46.5 ms` |
| Hitches `>100 ms` (per min) | `0.40 / min` (4h run) | `0.18 / min` (`30` total) |
| CPU `preparing` (`#877`) | `6.95 ms` (`1.71 / 1k draws`) | `5.78 ms` (`1.43 / 1k draws`, `-16.4%`) |
| Bink upload (`#871`) | `292.4 µs/call` | `231.9 µs/call` (`-20.7%`, `1.81M` calls) |
| Post-warmup DXIL shed (`#891`) | `1` event | `2` events (`360.8 + 228.4 MB`, `0` reload failures) |
| Sticky `60 ms` stalls / Errors | `0` / `0` | `0` / `0` (across `137` spikes into `105–108.1%`) |

### `[raw_block]` Tweaks Verification (104.8 min + 51.2 min)

Tested on `v0.8.1-6gb.4` (`0b95599`) with the settings in [`lmb.6gb.example.toml`](lmb.6gb.example.toml) (flight, city combat, and 6-star chaos):

| Metric (active gameplay) | Baseline (`167.2 min`, pre-`raw_block`) | Run 1 (`104.8 min`) | Run 2 (`51.2 min`) |
|---|---|---|---|
| Avg draws/frame (peak) | `4039` (`10813`) | `4265` (`12728`) | `5186` (`10635`) |
| Base FPS (avg / med) | `26.17` / `26.40` | `26.84` / `27.60` (`~55` 2x) | `25.01` / `25.30` (`~51` 2x) |
| Windows `>=28 FPS` | `35.4%` | `45.6%` | `16.9%` (heavier scene) |
| Frame `p95` / `p99` | `42.6` / `46.5 ms` | `41.0` / `43.9 ms` | `45.3` / `49.0 ms` |
| GPU wait (avg) | `0.94 ms` | `1.20 ms` | `0.15 ms` |
| DXGI VRAM avg / peak / `>=105%` | `99.9%` / `108.1%` / `137` | `95.5%` / `101.0%` / `0` | `97.0%` / `105.2%` / `1` |
| Sticky `60 ms` stalls / desc overflows | `0` / — | `0` / `0` | `0` / `0` |

## Example Config & `lmb.toml` Overrides

See [`lmb.6gb.example.toml`](lmb.6gb.example.toml) for the full sanitized preset used in the benchmarks (`console = "series-s"`, `1664x936`, `stream_budget = 4000`, `texture_detail = "max 1024 px"`, DLSS `perf` preset K, XeSS FG `2x`, 22 `[raw_block]` keys including `tree_quality = "medium"` / `imposter_quality = "medium"` / `directional_screen_space_shadow_quality = "0"` / `vrs_enabled = true`, and the `[overrides]` below). Copy only the relevant sections into your own `lmb.toml` so your `game_dir`, `shader_hash`, `[controls]`, and `[addons]` stay intact.

```toml
[launcher]
allow_custom_binary = true

[overrides]
LARP_BUDGET_FIT = "0"
LARP_CPU_VARIANT = "x86-64-v3"
LARP_KEPT_HOLES_CREDIT = "0"
LARP_RESIDENCY_PRIORITY = "1"
LARP_RRB = "1"
LARP_RRB_MARGIN_MB = "64"
LARP_TEXTURE_DETAIL = "1024"
```

## Build (`x86-64-v3`)

From a Developer Command Prompt for VS (`-arch=x64`):

```cmd
set "RUSTFLAGS=-C target-cpu=x86-64-v3"
cargo build --locked --release -p larp
```

Back up your existing `bin\larp.exe` before copying `target\release\larp.exe` into place.

## Rebasing on Upstream

```bash
git fetch origin
git checkout main && git merge --ff-only origin/main
git checkout rtx2060-6gb-v081 && git rebase main
```

Commits that upstream has already merged drop out during rebase.
