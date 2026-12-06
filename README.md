# ReLarpory — AMD RDNA 3 + Hor+ Ultrawide + Low-Overhead CPU/GPU Fork

A high-performance fork of [iceboerg00/larp-amd](https://github.com/iceboerg00/larp-amd) (based on
[gamingwithhomie/larp](https://github.com/gamingwithhomie/larp) and
[Marvisak/VIctory](https://github.com/Marvisak/VIctory)), an Xbox Series compatibility
layer that runs an Xbox Series title natively on Windows from files you supply yourself.

**This repository contains no game files, code, keys, or assets.** You need your own
lawfully obtained copy of the title. It is not affiliated with or endorsed by any console
manufacturer, developer, or publisher.

---

### Highlights & Measured Performance

Measured on **AMD Radeon RX 7900 XT (20 GB) + Ryzen 9 7900X** at **3440×1440 Hor+ Borderless**, **Hardware Ray Tracing ON**, **FSR 4.1.2 Balanced**, zero visual compromises:

| Area | ReLarpory Result |
|---|---|
| **GPU pipeline wait** | **`0.00 ms` median (`0.00 ms` avg across 81 world samples)** via inline graphics uploads, fused `CARD_COMPARE_AND_FETCH`, async 5s sweeps, and targeted RT/`card_before` UAV barriers |
| **Submit-thread CPU (`preparing`)** | **`0.73 ms`/1k draws** at 6k–9k (`5.90–6.00 ms`, down from `6.62 ms`) · **`0.74–0.80 ms`/1k** at `>9k–11k` draws with AVX2 `changed_runs`, lock-free `HostHeap`/`RangeSet`/`List`, and HWRT CPU optimizations |
| **World gameplay framerate & pacing** | **`46.0 FPS` med** (3k–6k draws) · **`37.4–37.9 FPS` med** (6k–9k draws, `dmed 1.40–1.70 ms`) · **`31.5 FPS` med** (`>9k–11k` draws) |
| **Process RAM footprint** | **`9.2–10.5 GB` flat** over 10+ min sessions (`~1,021 MB` host copies, `12` placed textures, `0 MB` snapshots) with placed-view & ownerless-view leak fixes |
| **Warm startup & stability** | **`10.8 s`** to load 89,458 cached PSOs (`0` rebuilt) · **`0` warnings**, **`0` world drops**, **`0` crashes**, **`0` runtime errors**, Pro Audio MMCSS + decoupled XMA/mixer audio |

---

### What this fork adds on top of `larp-amd`
- **Native Hor+ ultrawide outputs** (`2560x1080`, `3440x1440`, `3840x1600`, `5120x1440` via `resolution = ...` in `settings.ini` or `LARP_RESOLUTION=...`): display mode slot 1 patch, true Hor+ aspect ratio preservation, single-plane back-buffer pool check, sub-4K UI-root layout scaling (`2160 / height`), pause-map cursor/reticle alignment (ported from [ReVIctory](https://github.com/ReTerryDavis/ReVIctory), GPL-3.0-or-later), plus the `3440×1440` decal quad projection fix (`e4a9f58e3acfcf7b`, `#271`) eliminating black 8×8 ground tiles.
- **Small-upscale & native upscaler presets** (`upscaler_mode` in `settings.ini` / **F10** menu): adds `native` (`1.0×`), `high quality` (`0.85×`), `ultra quality` (`0.77×`), and `fine quality` (`0.72×`) alongside `quality`, `balanced`, `performance`, and `ultra performance`.
- **RDNA 3 / AMD shader compiler optimizations & accuracy (`larp-shader`)**: RDNA 3 wave32 relaxation (`LARP_WAVE32_RELAX`, default on for RDNA 3+), AMD register-pressure loop reductions (`LARP_LOOP_EXIT` & `LARP_JOIN_EDGES`, `#247`), hardware `Ubfe`/`Ibfe` bitfield extract and `binary.i32` integer `min`/`max`/`med3` intrinsics, uniform `WaveReadLaneFirst` CSE, non-speculative LICM, struct/aligned `rawBufferLoad` coalescing, common host-table read hoisting, `FMad` fusion, exact range/`i64`/bounded integer folds, cross-page 64 KiB load/store resolution (`#320`), exact `d16` integer-view & UNORM/SNORM rounding (`#240`), and RDNA 2 heap-indexing guards (`LARP_HEAP_FIRST_LANE` pixel-only, `LARP_HEAP_NONUNIFORM`).
- **GPU runtime, CPU hot-path, audio & stability improvements (`larp-gpu` / `larp-hle`)**:
  - **Audio, memory & long-session stability**: Windows `"Pro Audio"` MMCSS thread class for XMA decoding (`LARP_AUDIO_MMCSS`, default on), decoupled mixer/XMA locks (`8b333a9`, `009a819`), `LARP_AUDIO_LOCK` APU working-set lock, APU heap overflow guard (`#1127`), dual-CCD symmetric L3-domain pinning (`#1223`), placed-view / `draw::Built` / `PLACED_RAW` / ownerless-view heap leak fixes (`LARP_OWNERLESS_VIEWS`), burst staged-view reaper (`#887`), opt-in kept-mip cap (`LARP_KEPT_MIPS_MB`, `#889`), host-RAM floor guard (`LARP_HOST_RAM_FLOOR_MB`, `#1162`), `<10 GiB` auto stream-budget (`#1122`), async 5-second resource sweeps without GPU pipeline drains, low-4 GiB graphics-heap reservation (`LARP_LOW_WINDOW_MB`, `#385`), high-performance enhanced-barrier adapter selection (`#852`), `LARP_EVEN_PACING=1`, DualSense trigger release on connect/disconnect/exit (`#875`, `#1285`/`#1380`), swap-chain recreation on window destroy (`#1329`), HDR10 + custom-resolution presentation fix (`#1146`), automatic game TAA bypass when FSR/DLSS is active (`LARP_KEEP_GAME_TAA=1` opt-out), instruction-cache flushes for generated thunks, unpadded/truncated pipeline-stream fixes (`#911`), placed-view create fix (`#939`), and null-UAV raw/typed/float-channel matching.
  - **CPU recording, HWRT & submit-thread speedups**: runtime-detected **AVX2 `Shadow::changed_runs`** diffing, lock-free `RangeSet` heap queries, DirectStorage store scratch-buffer reuse, HWRT CPU optimizations (hoisted 3×4 transform loads `#1278`, `RwLock` RT map + cached VAs `#1202`, zero-clone live holds `#768`), `quad_mask` wait-budget skip (`#1277`), repeated identical copy-span last-writer fast path (`#1070`), idle `query::drawn` mutex skip (`#1200`), compact byte-slot/copy indices (`#809`/`#805`), borrowed release ranges & detile mip layouts (`#778`/`#1096`), lock-free `List.state`/`uploads` recording access, 100% lock-free `HostHeap` buffer/changed bitsets + 2nd-level summary bitmap, single-seqlock `State::stand` descriptor reads + `stage_lists` scratch reuse + inline `SmallWords` root constants, precomputed `Pipeline::skipped` & `HostPipeline::group_base`, batched `DRAWN`/`DISPATCHED`/slot counters, reservation-grouped `watch::ask_once` + zero-alloc `watch::with_writes` + sparse `Shadow::copy_stale`, atomic `wide` worker completion + streamlined `Batch::flush`, O(1) `declared_writes`/`card_before` + coalesced `dirty`/`copies` graphics submission, submission-level `object_written` & `Step::GpuWrite` dedup, lock-free `Shadow::has_pending` & `Resource::made`, `RwLock` `VIEWS`, atomic `typed_store`, cached RTV/DSV/texture metadata, direct `ID3D12GraphicsCommandList7` calls, stack-allocated legacy barriers, PSO bind dedup, `#306`, and `#185`.
  - **GPU barrier & pass optimizations**: inline graphics-queue uploads (`LARP_INLINE_COPY_KB`, default `2048` KiB), fused single-pass `CARD_COMPARE_AND_FETCH` with parallel LDS tree reduction, targeted RT and `card_before` UAV barriers, depth-twin `DISCARD` skip + pass-state hoisting, two-stage 3-frame resource retirement & 3-frame texture linger, disjoint GPU readback preservation (`#301`), `Wait32BitValueX` guest mask (`#259`), BC7 dictionary fix, frame-82 audio stall fix, save/storage/suspend safety (`#274`–`#277`), and one-time LUT/decoration pipeline protection (`#335`).
- **Pipeline cache & QoL upgrades**: adapter/driver-scoped Windows PSO blob folders (`#376`), opt-in warmed graphics pipeline residency (`LARP_KEEP_GRAPHICS_PIPELINES=1`, `#915`), memory-capped & compute-first compilation workers (`LARP_PIPELINE_HOLD_PRIORITY`, `LARP_PRELOAD=1` flush), custom cache folder (`LARP_PIPELINE_CACHE_DIR` / `pipeline_cache_dir`, `#512`), shared shader-container catalog storage (`#290`), minute-by-minute memory diagnostics (`LARP_MEMORY_ORPHANS=1`, `#468`), opt-in intro/movie skipping (`LARP_SKIP_INTRO=1`, `LARP_SKIP_BINK=1`, `#309`), and NVIDIA 616.x compiler OOM workaround (`#452`).
- **Stutter-free & Ryzen-friendly launcher templates** (`scripts/package/`): exposes `pipeline_wait_ms` (`LARP_PIPELINE_WAIT_MS`, set to `8` ms in `options.ini` to prevent mid-gameplay compile hitches), `preload_threads` (`LARP_PRELOAD_THREADS`, `max`), and `dstorage_workers` (`LARP_DSTORAGE_WORKERS`) in `options.ini` and `bin/launch.ps1`.

---

## Documentation Hub

| Guide | What It Covers |
|---|---|
| **[Setup, Quick Start & Save Migration](docs/setup-and-quickstart.md)** | Required `Larp\` folder structure, `nv-profile`, VRAM presets (`series-s` vs `series-x`), laptop iGPU fix, save transfers, AmericasLauncher |
| **[Troubleshooting, Exit Codes & Crash Offsets](docs/troubleshooting-and-crashes.md)** | Instant fixes for `-2005270523`, `-1073741819` (AMD), `-1073740791` (`WaterTarget`), `-2147483645` (`+0x3e42541`, `+0x247af2d`, etc.) |
| **[Controls, Mouse & Keyboard, DualSense & Mods](docs/controls-and-input.md)** | Raw Input mouse capture, default PC keyboard bindings, custom [`controls.example.ini`](docs/controls.example.ini), native DualSense USB/BT, `mods\` loader |
| **[Community FAQ (Q&A)](docs/faq.md)** | Why RAM/FPS is better (UMA), Ray Tracing & resolution defaults, 5–10 min 8 GB crash fix, Profile Inspector `victory.exe` mistake, building from source |
| **[CLI & Environment Variables Reference](docs/environment-variables.md)** | Every `larp.exe` command and `LARP_*` environment switch |

---

## Repository, Releases & Prebuilt Binary

| Version | Branch / Downloads | Direct Source ZIP |
|---|---|---|
| **ReLarpory (Recommended)** | [**Releases**](https://github.com/benni2250/ReLarpory/releases) · [`main`](https://github.com/benni2250/ReLarpory/tree/main) · [**Prebuilt `bin/ReLarpory.exe`**](bin/ReLarpory.exe) | [Download Source (.zip)](https://github.com/benni2250/ReLarpory/archive/refs/heads/main.zip) |
| **Upstream `larp-amd`** | [iceboerg00/larp-amd](https://github.com/iceboerg00/larp-amd) | — |
| **Upstream `larp`** | [gamingwithhomie/larp](https://github.com/gamingwithhomie/larp) | — |

---

## Clone & Build Standalone (No Other Larp Package Needed)

ReLarpory can be built and run completely on its own straight from a fresh clone:

```powershell
git clone https://github.com/benni2250/ReLarpory.git
cd ReLarpory
.\build.cmd
```

`build.cmd` ([`scripts/build-standalone.ps1`](scripts/build-standalone.ps1)) automatically:
1. Checks that **Rust (`rustup` / `cargo`)** is installed (prompting to install it from [https://rustup.rs/](https://rustup.rs/) if missing).
2. Locates or downloads Microsoft `dxc.exe` and builds `ReLarpory.exe` + all compiled replacement shaders (`shaders\replace\*.hlsl` → `bin\shader-replace\*.dxil`).
3. Fetches and caches the official public runtime redistributables into `target\runtime-deps\` (**DirectX 12 Agility SDK 1.620.2**, **SDL3 3.4.20**, **AMD FidelityFX SDK / FSR 4.1.2**; pass `-WithDlss` for NVIDIA DLSS, `-Zip` to also create a standalone zip).
4. Outputs a complete, ready-to-run folder in **`..\ReLarpory-Play\`** (next to the cloned repo, outside `.larp-root` so `cache\` and `data\` work immediately).

---

## 5-Step Quick Start

1. **Build standalone** with `.\build.cmd` (produces `..\ReLarpory-Play\`) — or if you already have an existing Larp folder, drop [**`bin/ReLarpory.exe`**](bin/ReLarpory.exe) into its `bin\` folder (replacing `larp.exe` if your existing `launch.ps1` only looks for `larp.exe`; ReLarpory's `launch.ps1` automatically prefers `ReLarpory.exe`).
2. **Run `..\ReLarpory-Play\configure.cmd`** and select your unpacked game folder (containing `game_scarlett_master.exe` and `.rpf` files).
3. **NVIDIA GPUs — Set Shader Heap once** (open **Windows PowerShell as Administrator** and paste one line):
   ```powershell
   & "C:\path\to\ReLarpory-Play\bin\ReLarpory.exe" nv-profile --mb 2048
   ```
   *(Use `--mb 1024` for 8 GB VRAM cards; no NVIDIA Profile Inspector needed!)*
4. **Laptops / CPUs with Integrated Graphics:** Go to **Windows Settings > System > Display > Graphics**, add `ReLarpory-Play\bin\ReLarpory.exe` (or `larp.exe`), and set it to **High Performance** (your dedicated GPU).
5. **Launch via `series-s.cmd`** (recommended for 8–12 GB VRAM) or **`series-x.cmd`** (16 GB+ VRAM). **Wait for the shader compilation counter at the top of the window to reach 100%** — keyboard, mouse, and controller input are intentionally held until compilation finishes!

---

## Fast Self-Diagnosis (Most Common Issues)

*(Full details and register/offset tables in **[docs/troubleshooting-and-crashes.md](docs/troubleshooting-and-crashes.md)**.)*

| Symptom / Error | Cause & Fix |
|---|---|
| **`exit -2005270523`** (`0x887A0005` after loading screen) | **GPU Device Removed.** On NVIDIA, run `& "C:\path\to\ReLarpory-Play\bin\ReLarpory.exe" nv-profile --mb 2048` (or `1024`) from **Admin PowerShell**. On 8–12 GB cards, use `series-s.cmd` and set `stream_budget = 2500` in `options.ini`. |
| **`exit -1073741819`** (`0xC0000005` on **AMD RX 9060 XT / 9070 / 9070 XT**) | **AMD `amdxc64` shader compiler crash.** Update your binary with [**`bin/ReLarpory.exe`**](bin/ReLarpory.exe) AND **delete the entire `cache\` folder** before launching so broken cached DXIL is rebuilt. |
| **`exit -1073740791`** (`WaterTarget: no host copy`) | **Wrong GPU or out of VRAM.** Force `ReLarpory.exe` (or `larp.exe`) to **High Performance** in Windows Graphics Settings (fixes laptops/iGPUs), launch `series-s.cmd`, and set `stream_budget = 2000` in `options.ini`. |
| **`exit -2147483645`** (`+0x3e42541` in `crashes.log` after title screen) | **Missing texture DB file.** Verify `<game_dir>\data\ttdb\graphics\ttdb_graphics.ttpf` (`34,411,776` bytes) exists — some repacks omit the `graphics\` subfolder. |
| **`exit -2147483645`** (`+0x247af2d` at `System Init`, Frame 0) | **Custom output resolution assert.** **Fixed in this build** (`2560x1440`, `1920x1080`, `1664x936`, `1280x720`, plus ultrawide `2560x1080`, `3440x1440`, `3840x1600`, `5120x1440`). On older builds, delete `resolution = ...` from `settings.ini`. |
| **`Error: no replacement shaders: none of these folders exists`** | You ran `ReLarpory.exe` outside a full play folder. Run `.\build.cmd` or place `ReLarpory.exe` inside **`bin\`** next to `shader-replace\`, `dlss\`, and `fsr\`, and launch via `series-s.cmd` / `series-x.cmd`. |
| **Keyboard / Mouse / Controller doesn't respond at startup** | Wait for the pipeline compilation bar at the top of the screen to finish! For DualSense/controllers, also **close Steam and DS4Windows** so they don't hijack the controller. |
| **Where is `controls.ini`? / How to transfer Darner saves?** | `controls.ini` is optional — copy [`docs/controls.example.ini`](docs/controls.example.ini) to `controls.ini` in your play folder to customize keys. For saves, copy **both** `saves\` and `storage\` into `data\7952987A\` ([guide](docs/setup-and-quickstart.md#4-migrating-game-saves-darner--victory--foxhound--larp)). |
| **Missing voice audio on phone calls** | **Fixed in this build** — ported `DECODE_CONVERT_OPUS` + `CONVERT_PCM` sample-rate conversion (`xapu.dll`) and XMA2 overlap carry/resume (`acphal.dll`). Update your binary to [**`bin/ReLarpory.exe`**](bin/ReLarpory.exe). |

---

## Reporting Bugs (`ReLarpory zip-logs`)

If you hit an issue not covered above, generate a sanitized log archive (your **Windows username is automatically stripped**):

```powershell
& "C:\path\to\ReLarpory-Play\bin\ReLarpory.exe" zip-logs
```

Attach the generated `logs\larp-logs-*.zip` along with your GPU, driver version, CPU, RAM, and launcher (`series-s` / `series-x`) in **[GitHub Issues](https://github.com/benni2250/ReLarpory/issues)**.

---

## What's Added in This Fork

Features ported from **Darner** (`GPL-3.0-or-later`) and community patches into `larp.exe`:

- **Phone Call & Voice Audio Fix (`xapu.dll` + `acphal.dll` + XMA2)** — full `DECODE_CONVERT_OPUS` and `CONVERT_PCM` sample-rate/pitch conversion, unaligned output safety, `ApuHeapGetState`, and XMA2 overlap-buffer carry/resume so in-game phone calls play cleanly.
- **Custom Output Resolution Fix (`1440p` / `1080p` / `936p` / `720p`)** — prevents the `System Init` Frame 0 (`+0x247AF2D`) assert when setting custom output resolutions in `settings.ini` or `F10`.

- **7-Language UI Localisation (`--lang` / `LARP_LANGUAGE` / `F10` Language Menu)** — English, Deutsch, Français, Polski, Türkçe, 简体中文, and 繁體中文 with automatic OS language detection and Unicode/CJK overlay rendering (PR #13).
- **Standalone CPU DSP Reverb (`chad.dll`)** — real partitioned frequency-domain FFT convolution for room/tunnel/environment acoustic reverb instead of dry silence (PR #1).
- **Opt-in Stutter-Free Pipeline Wait Budget (`LARP_PIPELINE_WAIT_MS=8`)** — caps per-frame graphics pipeline compilation wait so new shaders while driving don't hitch the render thread (PR #3).
- **Full Mouse & Keyboard Support (`LARP_CONTROLS=auto|mnk|pad`)** — Raw Input (`WM_INPUT`) mouse look, LMB/RMB triggers, MMB/XButton1/XButton2, scroll-wheel cycling, sensitivity/invert options, and custom `controls.ini`.
- **Native DualSense / DualSense Edge / DualShock 4 HID** (USB & Bluetooth) with rumble, lightbar (`LARP_DS_LIGHTBAR=RRGGBB|off`), **adaptive triggers** (`LARP_DS_TRIGGERS=1`), and trigger rumble (`LARP_DS_TRIGGER_RUMBLE=1`).
- **PlayStation & PC Keyboard Button Prompts** (`LARP_PROMPTS=auto|playstation|keys|xbox`).
- **Auto NVIDIA Shader Heap Fix (`larp nv-profile`)** — sets `0x001ABC0F` (`1024` or `2048` MiB) via NVAPI without NVIDIA Profile Inspector.
- **AMD `amdxc64` Crash Fixes** — includes both the DXIL `size_view_handle` non-uniform buffer query fix and automatic skip of `cad3ecfdcdcf2a7d` on AMD GPUs (`LARP_LEAVE_OUT` also supported).
- **MFGUnlocker Support (`LARP_MFG_UNLOCKER=1`)** — unlocks DLSS Frame Gen / Multi-Frame Gen on RTX 30-series GPUs.
- **Built-in `mods\` DLL/ASI Loader + Z-ROX Controller Hold (`LARP_TRAINER=1`)**.
- **Display Mode, Refresh Rate & Dark Title Bar** (`LARP_DISPLAY_MODE=borderless|fullscreen|windowed`, `LARP_DISPLAY_REFRESH=<Hz>`, `LARP_DARK_TITLE=auto|1|0`).
- **Live Exposure / Brightness Slider (`LARP_EXPOSURE` + `F10` Menu)** (`-2.0` to `+2.0` EV live).
- **Native HDR10 Output (`LARP_HDR=1`)** (`DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020`).
- **Startup Hardware & Driver Advisor** + **One-Click Log Packager (`larp zip-logs`)** + **DirectStorage & Preload Thread Tuning** (`LARP_DSTORAGE_WORKERS`, `LARP_DSTORAGE_STAGING_MB`, `LARP_PRELOAD_THREADS`).

---

## Building from Source

Requirements: Windows 10/11 x64, **Rust via `rustup`** ([https://rustup.rs/](https://rustup.rs/), `1.98+` or latest `stable`), Visual Studio 2022 C++ Build Tools, and Windows 10/11 SDK (`dxc.exe`, or auto-fetched by `build.cmd`).

For a complete standalone package (including compiled replacement shaders and runtime DLLs), run `.\build.cmd`. To build only the executable:

```powershell
$env:RUSTUP_TOOLCHAIN = 'stable'
cargo build --release -p larp
# Produces target\release\ReLarpory.exe — copy into your play folder's bin\ directory
# (rename to larp.exe if updating an older launcher package that expects bin\larp.exe).
```

---

## Credits & License

- **[larp-amd](https://github.com/iceboerg00/larp-amd)** and **[larp](https://github.com/gamingwithhomie/larp)** (`GPL-3.0-or-later`).
- **[ReVIctory](https://github.com/ReTerryDavis/ReVIctory)** (`GPL-3.0-or-later`) for Hor+ ultrawide patches and pause-map cursor alignment.
- **[VIctory](https://github.com/Marvisak/VIctory)** by Marvisak and contributors (`GPL-3.0-or-later`).
- **[Darner](https://github.com/tyr0nsur/Darner)** and contributors (`GPL-3.0-or-later`) for DualSense HID, button prompts, `nv-profile`, HDR10, exposure, AMD `amdxc64` fixes, and Z-ROX controller hold.
- **[XCL](https://github.com/ivall/xcl)** by ivall and contributors (`GPL-2.0-only`) as behavioral reference.

Licensed under **GPL-3.0-or-later**. See [LICENSE](LICENSE).
