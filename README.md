<div align="center">

# PengVIn-RDNA1

### PengVIn 0.3.0 for AMD RDNA 1 GPUs on Linux (Vulkan / Patched RADV)

[![Architecture](https://img.shields.io/badge/Arch-RDNA%201%20%28gfx1010%20%7C%20gfx1011%20%7C%20gfx1012%29-ED1C24?style=for-the-badge&logo=amd&logoColor=white)](#hardware-compatibility)
[![OS](https://img.shields.io/badge/OS-Linux-E95420?style=for-the-badge&logo=linux&logoColor=white)](#system-requirements)
[![Graphics](https://img.shields.io/badge/Stack-Vulkan%20%7C%20Patched%20RADV-AC162C?style=for-the-badge&logo=vulkan&logoColor=white)](#quick-start)
[![License](https://img.shields.io/badge/License-GPL--3.0--or--later-0A66C2?style=for-the-badge)](#credits--license)

**PengVIn for supported AMD RDNA 1 cards on Linux (see [Hardware Compatibility](#hardware-compatibility)) — with `mesh_stream`, `pager_vram` VRAM placement, and upstream RDNA 2–4 support kept intact.**

[Benchmarks](#benchmarks) · [Supported GPUs](#hardware-compatibility) · [What Changed](#what-changed) · [Quick Start](#quick-start) · [Community Benchmarks](#community-benchmarks)

</div>

---

## Benchmarks

Measured on an **AMD Radeon Pro V540** *(single Navi 12 die — identical silicon to V520 / BC-160)* on Linux (`performance` CPU governor, **1280×720 → 1920×1080 Quality 67%**, `mesh_stream` and `pager_vram` card placement enabled; 5/5 spin captures and 7/7 full-tour runs):

| Profile | Settings | Performance | Stability |
| :--- | :--- | :---: | :---: |
| **Navi 12 — Stock (`1700 MHz`)** | 1080p Quality (67%), Native (FG Off) | **32.4 FPS** | Zero GPU faults / resets |
| **Navi 12 — Tuned (`1900 MHz`)** | 1080p Quality (67%), Native (FG Off) | **34.3 FPS** *(30.4 FPS full tour)* | Zero GPU faults / resets |
| **Navi 12 — Tuned (`1900 MHz`)** | 1080p FSR 3.1.6 Quality + 2× FG | **61.7 FPS** *(55.7 FPS full tour; ~31 FPS base)* | Zero faults *(8 GB VRAM required)* |

*Tested on Ubuntu 24.04.4 LTS, Linux `7.0.0`, Mesa `26.3.1` + `patches/mesa.patch` (patched RADV), with `mclk 1200`. Native footprint: ~9.3 GiB system RAM (~2.3 GiB process + ~7.0 GiB GTT) and ~6.9 GiB VRAM (~7.8 GiB peak VRAM with 2× FG).*

**Built-in 150 s benchmark — v0.3.0-rdna1.3 (`dbfeb980` / `37247c3f`), Built-in TAAU (`display.upscaler=title`), Frame Generation off, die58 locked (`1900 MHz / 1125 mV`, `mclk 1200`, `130 W`):**

| Resolution / quality | Internal → output | Mean FPS | 1% low | p95 / p99 | GPU busy | Peak VRAM |
| :--- | :--- | :---: | :---: | :---: | :---: | :---: |
| **1080p Quality 67%** *(default)* | 1280×720 → 1920×1080 | **24.60** | 17.76 | 50.35 / 54.55 ms | 38.31 ms | 6,293 MiB |
| **1440p Performance 50%** | 1280×720 → 2560×1440 | **24.64** *(+0.18%, noise)* | 17.52 | 50.28 / 54.92 ms | 38.14 ms | 5,973 MiB |
| **1440p Quality 67%** | 1706×960 → 2560×1440 | **19.13** *(−22.22%)* | 14.36 | 63.21 / 66.84 ms | 49.67 ms | 6,304 MiB |

*Same-session comparison; a separate locked 1080p baseline run measured 24.79 FPS mean (24.7975/24.7886, 1% low 17.82, peak 6,312 MiB). All runs: 0 faults, 0 errors, 0 lost frames, 0 frames >100 ms, junction ≤65 °C. 1440p Performance 50% reuses the same 1280×720 render at 1440p output, so its +0.18% is noise. 1440p Quality 67% renders 1706×960 (1.78× pixels) and costs 22.2% FPS; its measured run was clean, but its benchmark warm-up needed 11 attempts near ~19 FPS. Keep 1080p Quality as default; 1440p Performance 50% is the safe optional 1440p mode; 1440p Quality 67% is heavy/optional.*


**Latest stable revision — v0.3.0-rdna1.5, official warm 150 s Rush Hour (1080p FSR4 Lite Quality, FG off, Navi 12 at 1900/1200 MHz, 156 W, 8c/16t CPU affinity):**

| Pacing | Mean FPS | 1% low | p99 | Frames >100 ms |
| :--- | ---: | ---: | ---: | ---: |
| Anti-Lag | **25.27** | 16.89 | 55.85 ms | 0 |
| GPU-Timed (completed retry) | **25.58** | 17.41 | 54.05 ms | 0 |

*Initial GPU-Timed attempt ended early; completed earlier comparison was 25.98 FPS, so this release does not demonstrate an FPS gain. Earlier CPU3 paired results were mixed. These figures are a different workload/configuration from the historical spin, tour and TAAU measurements above.*

---

## Hardware Compatibility

| GPU | Codename | ISA | VRAM / Bus | Status |
| :--- | :--- | :---: | :--- | :--- |
| **AMD Radeon Pro V540** *(single die)* | Navi 12 | `gfx1011` | 8 GB HBM2 (2048-bit) | ✅ **Supported (Verified)** |
| **AMD Radeon Pro V520** | Navi 12 | `gfx1011` | 8 GB HBM2 (2048-bit) | ✅ **Supported (Verified)** |
| **AMD BC-160** | Navi 12 | `gfx1011` | 8 GB HBM2 (2048-bit) | ✅ **Supported (Verified)** |
| **RX 5700 / RX 5700 XT** | Navi 10 | `gfx1010` | 8 GB GDDR6 (256-bit) | ✅ **Supported** |
| **RX 5600 XT** | Navi 10 | `gfx1010` | 6 GB GDDR6 (192-bit) | ✅ **Supported (community-confirmed)** *(6 GB VRAM; FG off)* |
| **RX 5500 XT** *(8 GB)* | Navi 14 | `gfx1012` | 8 GB GDDR6 (128-bit, PCIe x8) | ✅ **Supported** *(no canonical card-specific benchmark yet)* |
| **RX 5500 / RX 5500 XT** *(4 GB)* | Navi 14 | `gfx1012` | 4 GB GDDR6 (128-bit, PCIe x8) | ❌ **Unsupported** *(4 GB VRAM)* |
| **RDNA 2 / 3 / 4** *(RX 6000 / 7000 / 9000)* | Navi 2x–4x | `gfx103x`–`gfx12xx` | 8–24 GB | ✅ **Upstream Parity** |

> **Navi 12 Note:** The V520, BC-160, and each die of the dual-die V540 use identical 36-CU / 8 GB HBM2 Navi 12 silicon (PCI IDs `1002:7360` and `1002:7362`). Multi-die scaling on the V540 is not supported.

---

## What Changed

Upstream **PengVIn 0.3.0** targets RDNA 2–4 GPUs, though the codebase already includes `Gfx10_1` shader/compute-mesh paths and patched RADV (`VK_PENGVIN`) support. Running stock `0.3.0` on Navi 12 hit a deterministic `[gfxhub]` GPU page fault and reset in `pager_vram`.

This fork fixes the fault without disabling `mesh_stream` or local VRAM placement, and packages a straightforward GitHub setup:

* **`pager_vram` `HostOnly` placement fix:** `HostOnly` ray-tracing chunks intentionally skip VRAM uploads, but could still land inside VRAM-bound Window B blocks and cause shaders to read stale/zeroed VRAM. Touched blocks now restore their RAM twin at Window B until emptied (`apps/pengvin/src/stream_pager/{ledger,startup,backing,held}.rs`), eliminating the GPU faults while keeping VRAM residency active everywhere else.
* **Upstream `0.3.0` fast paths & RDNA 2–4 parity intact:** Keeps upstream's `Gfx10_1` shader translator and `mesh_via_compute` paths untouched. RDNA 2, 3, and 4 cards run their standard upstream paths and inherit the `pager_vram` fix.
* **RDNA 1 RADV provoking-vertex fixes:** `patches/mesa.patch` includes three functional gates (`radv_nir_lower_abi.c`, `radv_shader.c`, `radv_shader_info.c`) that restrict `LOAD_PROVOKING_VTX` handling to `gfx_level >= GFX10_3`, so `pengvin setup mesa` builds the matching RDNA 1 RADV driver out of the box.
* **Direct GitHub installer:** Replaced the Radicle/Distrobox installer with a standard GitHub `install.sh` (`install`, `--check`, `--update`).
* **GitHub updater fixes (v0.3.0-rdna1.2):** `install.sh --check` now performs a bounded, read-only lookup against the canonical `bit-twins/PengVIn-for-RDNA1` repository and prints only the 40-character commit SHA; updates fetch that canonical repository directly, and retired unstable/restore/clean-build options are disabled gracefully for legacy saved preferences.
* **Opt-in custom FSR 4 DLL (`paths.custom_fsr4_dll`):** Optional third-party FidelityFX Vulkan upscalers can be selected without replacing the pinned files in `deps/fsr4`; see [Optional: Third-Party Vulkan Upscalers](#optional-third-party-vulkan-upscalers).

---

## System Requirements

* **OS:** Linux *(tested on Ubuntu 24.04.4 LTS)*
* **GPU:** AMD RDNA 1 GPU (`gfx1010` / `gfx1011` / `gfx1012`, 8 GB VRAM recommended) with `amdgpu` + patched RADV
* **BIOS / PCIe:** **Above 4G Decoding** and **Resizable BAR (ReBAR / SAM)** strongly recommended
* **CPU & RAM:** x86_64 CPU with AVX2; Ryzen 1000/2000-series and older AVX2 Xeons may have CPU-limited frame pacing, so no fixed frame-rate guarantee applies. **16 GB RAM minimum** *(close heavy background apps; see GTT note below)*, **32 GB recommended**
* **Storage:** NVMe SSD
* **Build Toolchain:** Rust `1.100.1` (pinned via `rust-toolchain.toml`), plus standard Mesa build tools (`git`, `python3`, `python3-venv`, `gcc`/`g++`, `pkg-config`, `ninja`, `glslangValidator`, `make`, `flex`, `bison`, and XCB/Wayland dev headers)

---

## Quick Start

### Option A: Automated Installer

```bash
git clone https://github.com/bit-twins/PengVIn-for-RDNA1.git
cd PengVIn-for-RDNA1
./install.sh
```

### Option B: Manual Build & Run

```bash
# 1. Clone the repo
git clone https://github.com/bit-twins/PengVIn-for-RDNA1.git
cd PengVIn-for-RDNA1

# 2. Build PengVIn-RDNA1
rustup toolchain install 1.100.1
cargo build --release -p pengvin

# 3. Build patched Mesa / RADV (Mesa 26.3.1 + patches/mesa.patch)
./target/release/pengvin setup mesa

# 4. Run with the patched RADV ICD
./target/release/pengvin run --game /path/to/game
```

* `pengvin setup mesa --dry-run` previews the Mesa build; the patched ICD installs to `~/.local/share/PengVIn/deps/mesa-inst/share/vulkan/icd.d/radeon_icd.x86_64.json` by default.
* To force a specific ICD explicitly, export `VK_DRIVER_FILES=/path/to/radeon_icd.x86_64.json` or set `driver.vulkan` in config.
* The verified Navi 12 baseline used the `performance` CPU governor, `display.upscaler=title` (Quality 67%), Frame Generation off, `mesh_via_compute=true`, pager card placement on, and all eight `run.rdna1_*` flags set to `false`.
* **2× Frame Generation (8 GB GPUs):** Launch with `--set display.upscaler=fsr3 --set display.frame_generation=fsr` (or `fsr4`, which falls back to FSR 3.1.6 Quality on RDNA 1). Note that `display.upscaler=title` does not activate Frame Generation, and 2× FG uses ~7.8 GiB peak VRAM (keep FG off on 6 GB cards).

### Updating from v0.3.0-rdna1.1 or earlier

Launchers built before v0.3.0-rdna1.2 (`78d3af0` / `2236850`) embed the old updater call and can fail with exit 12. Update once from a terminal with the new installer:

```bash
git clone https://github.com/bit-twins/PengVIn-for-RDNA1.git /tmp/pengvin-rdna1.2 && /tmp/pengvin-rdna1.2/install.sh --update
```

After that one-time update, future **Check** and **Update** actions in the launcher work normally. Build tools are required for the one-time update, the same as a fresh install.

---

## Optional: Third-Party Vulkan Upscalers

PengVIn can serve a user-supplied FidelityFX Vulkan upscaler DLL instead of the pinned stock AMD upscaler. Nothing third-party is bundled or downloaded by PengVIn, and the stock frame generation DLL and license in `deps/fsr4` remain pinned and verified.

1. Put the DLL somewhere you control, for example `~/.local/share/PengVIn/custom/amd_fidelityfx_upscaler_vk.dll`.
2. Point `config.toml` at it:

   ```toml
   [paths]
   custom_fsr4_dll = "/home/you/.local/share/PengVIn/custom/amd_fidelityfx_upscaler_vk.dll"
   ```

   You can also pass `--set paths.custom_fsr4_dll=/path/to/amd_fidelityfx_upscaler_vk.dll` for one launch. Select `display.upscaler = "fsr4"`. If the configured file is missing or unreadable, PengVIn stops with a clear configuration error before launch. Remove the key to return to the pinned stock upscaler.

Canonical Navi 12 result with a user-supplied HelixSR `HLX FSR 4` 3.4.1 DLL (`1900 MHz`, 1280×720 → 1920×1080 Quality 67%, frame generation off): **32.4 FPS native**, with provider `HLX FSR 4 (4.1.2)` tier 3. With 2× FG, the same configuration measured **61.1 FPS presented** in spins and **45.3 FPS presented** in the paced built-in benchmark. On the tested 8 GB card this configuration left roughly **320–400 MiB free VRAM** at worst. Third-party DLLs are user-supplied and not supported by PengVIn's authors; check their source and license yourself.

---

## Community Benchmarks

Community-submitted reports for other RDNA 1 systems are kept in [docs/community-benchmarks.md](docs/community-benchmarks.md). They are unverified and configuration-dependent; see the verified [benchmarks](#benchmarks) above for the canonical results. To contribute, open an [FPS & Hardware Report](../../issues/new?template=fps-report.md).

---

## Troubleshooting

### RDNA 1: Ray tracing Off is not the same as unloading ray tracing

On the EXP3-bromhobit branch, ray-tracing controls distinguish the existing
minimal fallback from a completely unloaded session. A report of dark interiors
and glaring metallic reflections on RX 5700 with RT unloaded is tracked in
[issue #22](https://github.com/bit-twins/PengVIn-for-RDNA1/issues/22).

- Loaded and Off: the minimal fallback retains geometry for lighting/reflection
  rays while disabling ray-traced shadows; title global illumination remains off.
  A separate reporter found this relieved the lighting issue; it is an optional
  workaround, not a confirmed fix for every scene.
- Unloaded: saves memory and disables all RT parts on the lowered RDNA 1 path;
  interior lighting and reflections can look different from earlier builds.

If desired and the card has memory headroom, try the optional existing setting
in a separate profile, with a restart and unchanged graphics/upscaler settings:

```toml
[display]
load_ray_tracing = true
ray_tracing = "off"
```

This can use more memory than unloading RT; do not change the setting automatically,
especially on 6 GB cards. Keep the previous profile for rollback. The original
visual-parity defect remains open until comparable scenes are qualified.

<details>
<summary><strong>Common Setup & Runtime Notes</strong></summary>

* **16 GB RAM systems (Linux GTT cap):** On 8 GB GPUs, PengVIn uses ~7 GiB of GTT (~9.3 GiB total system RAM). Linux caps `amdgpu` GTT at ~50% of system RAM (~8 GiB on a 16 GB host) by default—close browsers before launching and keep swap/zram enabled. If longer sessions hit allocation pressure, raise `ttm.pages_limit` (e.g., to 10–12 GiB via `amd-ttm` or kernel parameters).
* **Patched RADV required:** Stock system Mesa lacks `VK_PENGVIN`. Run `pengvin setup mesa` or verify your active ICD with `pengvin run --dry-run`.
* **Check ReBAR:** Check whether ReBAR / Above 4G Decoding is enabled in BIOS if you experience severe stutter or low FPS; these settings are not a diagnosis or a guaranteed fix (`dmesg | grep -i bar` / `lspci -vv`).
* **Shader cache:** Delete `paths.cache` to rebuild cleanly, or run `pengvin shaders compile` ahead of time.
* **Controllers:** Run `pengvin input` to verify `/dev/input/event*` and `/dev/uinput` permissions.
* **CPU governor:** Switch to the `performance` governor (`sudo cpupower frequency-set -g performance`) if frame times stutter or GPU usage sits below ~95% — `powersave` can significantly bottleneck CPU submission and frame pacing.
* **6 GB GPUs / pool-2 allocation crashes:** If a 6 GB card hits a pool-2 out-of-memory abort around vehicle transitions while rendering at 1280×720 with the Series S profile, raise pool 2 by launching with `--set title.console=series-x` (2,199 MiB instead of 1,277 MiB) or lower the render scale. Frame Generation remains unsupported on 6 GB cards (8 GB VRAM minimum).

</details>

---

## Contributing & Maintenance

RDNA 1 maintenance follows a sustainable cadence: major upstream PengVIn rebases plus focused, tested RDNA 1 fixes. Contributions are welcome from Linux, Rust, and RADV developers, especially RX 5700 / RX 5700 XT owners for testing and triage. See [CONTRIBUTING.md](CONTRIBUTING.md) for hard rules and minimum PR checks.

## Support

`PengVIn-for-RDNA1` is free and open-source. If you'd like to help cover dev/API token costs and test-rig power, voluntary tips are welcome on [Ko-fi](https://ko-fi.com/bobcatchris) or [Buy Me a Coffee](https://buymeacoffee.com/bobcatchris).

Tips are optional and do not paywall builds, prioritize fixes, or create any support or SLA promise.

---

## Credits & License

* Built on upstream **PengVIn** (hosted on Radicle). All credit for the core runtime, shader translator, and RADV patches goes to the upstream PengVIn developers.
* Licensed under the **GNU General Public License v3.0 or later** (`GPL-3.0-or-later`) — see [LICENSE](LICENSE) for details.
