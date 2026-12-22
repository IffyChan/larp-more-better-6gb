# larp-more-better-6gb

Stability- and 6 GB VRAM-focused fork of [larp-more-better](https://github.com/larp-more-better/larp-more-better) based on **`v0.8.1`** (`82a3657`).

- **Shader cache compatibility:** **`Cache: NONE`** — zero changes under `crates/larp-shader/`, `shaders/`, or `crates/larp-gpu/src/shader_cache.rs`. Drop-in replacement for `bin/larp.exe` on existing `v0.8.0`/`v0.8.1` shader caches.
- **License:** GPL-3.0-or-later (inherits upstream licensing and credits).
- **Branch strategy:** `main` stays a clean mirror of upstream `larp-more-better/main` for conflict-free syncing; this branch (`rtx2060-6gb-v081`) is the default branch.

## Patch Stack (`82a3657..HEAD`)

| Commit | Source / Attribution | Summary |
|---|---|---|
| `45f768d` | `LMB #350`, `LMB #343`, `vodka 6c9ab45`, `vodka#4834` | Sampler `Arc` UB fix, allocator thread-end log, XeSS FG status clear, tight-card shadow copy cap (`768 MiB`) |
| `f20f936` | `vodka be442fa` (`#4088`) | Atomic descriptor filter in `texevents.rs` (skip registry lock on untracked teardowns) |
| `bf25366` | `vodka#4269`, `vodka#3819`, `vodka 3377e4e`, `vodka c21b51c` | `LARP_BUDGET_FIT`, 6 GB `WddmSpillGuard` (`5 GiB` floor), `LARP_TEXTURE_DETAIL`, `cpu_mip0`, shared pager slot resting |
| `79a88d2` | fork | Sync `TextureDetail` 7-choice contract across F10 overlay and in-game UI |
| `5ead10c` | `LMB #497` | Skip VRAM trim tick while `cardmem` `LOOK` mutex is held instead of resetting tier to `calm` |
| `80c70f7` | `LMB #498` | Forget older half of `trimmed_recent` at cap instead of clearing the entire map |
| `a1020e9` | `LMB #519` | Lower background helper thread priorities (`LARP_BG_HELPER_BELOW_NORMAL`, default on) and expose `LARP_GPU_UNTILE_MIN_KB` |
| `2a9e2f9` | `vodka 2d2073b` | Drop `directslab` `over_budget` refusal to prevent 64 KiB-aligned owned-slab VRAM fallback bloat |
| `2d4353f` | `vodka 8f6d27d` (`#5061`) | Reject null queue handle in `XTaskQueueGetPort` before dereferencing `queue(handle)` |
| `5f7b1bc` | `vodka 3c50204` (adapted) | Expose `LARP_KEPT_HOLES_CREDIT=0|1` override for `texheap` hole credit (default: `0` on `< 15 GiB` cards) |

## Verified Results (RTX 2060 6 GB)

Test system: RTX 2060 (`5945 MiB` VRAM, ~`5.1 GiB` DXGI budget, no ReBAR), 6c/12t CPU (`x86-64-v3`), 48 GB DDR4-3200, NVMe. Settings: `1664x936`, `30 FPS` cap, XeSS FG `2x`, DLSS `perf` (preset K), CAS `0.4`, `stream_budget = 4000`, `texture_detail = "max 1024 px"`.

Gameplay intervals (`>= 1000 draws/frame`) extracted from `logs/play.log.err`:

| Metric | Previous custom build (`54.2 min`) | Current build (`10.3 min`) |
|---|---|---|
| Base FPS (`avg` / `med`) | `24.05` / `25.2` | **`28.71` / `29.3`** (~`58` w/ XeSS FG) |
| 5% low (`p05`) / `min` | `10.7` / `8.1` | **`25.0` / `20.9`** |
| Drops `<25 FPS` / `<20 FPS` | `48.9%` / `17.5%` | **`4.0%` / `0.0%`** |
| GPU wait (`avg` / `p95`) | `9.62 ms` / `46.90 ms` | **`1.98 ms` / `8.10 ms`** |
| DXGI VRAM `avg` / `over-budget` | `101.1%` / `82.3%` (`275/334`) | **`93.7%` / `16.7%` (`18/108`)** |
| Errors | `0` | **`0`** |

## Recommended `lmb.toml` Overrides

```toml
[launcher]
allow_custom_binary = true

[overrides]
LARP_BUDGET_FIT = "0"
LARP_CPU_VARIANT = "x86-64-v3"
LARP_RESIDENCY_PRIORITY = "1"
LARP_TEXTURE_DETAIL = "1024"
# Optional A/B test (Vodka v0.9.0 default): credit free holes in partly-used texheap blocks.
# LARP_KEPT_HOLES_CREDIT = "1"
```

## Building (`x86-64-v3`)

From a Developer Command Prompt for VS (`-arch=x64`):

```cmd
set "RUSTFLAGS=-C target-cpu=x86-64-v3"
cargo build --locked --release -p larp
```

Output: `target\release\larp.exe` (back up your original `bin\larp.exe` before replacing).

## Updating from Upstream

```bash
git fetch origin
git checkout main && git merge --ff-only origin/main
git checkout rtx2060-6gb-v081 && git rebase main
```

Commits that upstream has already merged drop out cleanly during rebase.
