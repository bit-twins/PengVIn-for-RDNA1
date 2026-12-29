# Community Benchmarks

Community-submitted FPS reports from other RDNA 1 systems. These are **not independently verified** and are highly configuration-dependent — CPU governor, output/render resolution, upscaler/frame generation, GPU clocks, ReBAR, and 6 GB VRAM limits can put results well below the verified V540 numbers in the [main README](../README.md#benchmarks). Missing fields are marked `missing`.

| User | GPU / VRAM / Clocks | CPU / RAM | Distro / Kernel / ReBAR | Settings | Avg FPS / 1% Low | Stability / Notes |
| :--- | :--- | :--- | :--- | :--- | :---: | :--- |
| [podval88](https://github.com/podval88) ([#1](https://github.com/bit-twins/PengVIn-for-RDNA1/issues/1)) | RX 5700 / 8 GB / 1700 | Xeon 2667v4 / 32 GB | CachyOS / missing / ReBAR on | 1080p, Quality 67%, 2× FG | 21–30 FPS / missing | Good; FG off: 18 FPS (`title`), 21 FPS (49% scale); FSR 3 50% FG off reported 30–60 FPS |
| [Lu-var](https://github.com/Lu-var) ([#6](https://github.com/bit-twins/PengVIn-for-RDNA1/issues/6)) | MSI RX 5700 Mech GP OC / 8 GB / stock | Ryzen 7 3700X / 24 GB DDR4 3200 | CachyOS / 7.3.8-1-cachyos / enabled | Series S, 2560×1440 output (1280×720 render), FSR 3 Performance, FG off | 25.57 / 17.64 FPS | Built-in benchmark; no issues |
| [jacknico1106-byte](https://github.com/jacknico1106-byte) ([#5](https://github.com/bit-twins/PengVIn-for-RDNA1/issues/5)) | RX 5700 XT / 8 GB / missing | missing | CachyOS / missing / enabled | Series S, FSR 3 Quality, Apex NR 3×; TAAU FG-off trial | 18–20 FPS / missing | Still ~18–20 FPS after baseline trial; playable with occasional stutters |
| [tosomax](https://github.com/tosomax) ([#23](https://github.com/bit-twins/PengVIn-for-RDNA1/issues/23)) | RX 5700 XT / 8 GB / 230 W cap; benchmark clocks missing | Ryzen 5 3600 / 16 GB + 8 GiB zram | Fedora 45 / 7.3.11-300.fc45.x86_64 / ReBAR on | Series S, 1920x1080 output (1280x720 render), custom HelixSR FSR 4 Quality 67%, FG off, fast shaders on | **29.70 / 15.43 FPS** (rdna1.5); **30.62 / 18.73 FPS** (community 0.3.3 rebase) | One 150 s Rush Hour run per build; both completed. P99 50.25 to 47.92 ms; >100 ms frames 3 to 1. Community rebase, not an official release; see comparison caveat below. |

**#23 comparison caveat:** The reporter compared published v0.3.0-rdna1.5 with their own 0.3.3+rdna1.5 rebase (`04178f8`). The rebase has local shader-precompilation compatibility changes and a different bundled Mesa/RADV patch, route hash, RT behavior (unloaded versus Minimal), and settings/memory cap. These are useful community observations, not a controlled same-build comparison or an official 0.3.3 qualification. Reported peak VRAM was 5,861 versus 6,439 MiB and peak process RSS was 1,978 versus 7,129 MiB. See [issue #23](https://github.com/bit-twins/PengVIn-for-RDNA1/issues/23) for methodology.

## Submit a report

Running **PengVIn-RDNA1** on an **RX 5700 / 5700 XT**, **RX 5600 XT**, **RX 5500 XT**, **BC-160**, **V520**, or **V540**? [Share your FPS report](https://github.com/bit-twins/PengVIn-for-RDNA1/issues/new?template=fps-report.md) with:

* **GPU / VRAM / Clocks**
* **CPU / RAM**
* **Distro / Kernel / ReBAR**
* **Preset / Resolution / Upscaler / FG**
* **Avg FPS & 1% Low** *(normal gameplay and/or built-in benchmark)*
* **Stability** *(attach logs only if reporting a crash)*
