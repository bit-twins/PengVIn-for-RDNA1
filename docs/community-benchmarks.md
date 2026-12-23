# Community Benchmarks

Community-submitted FPS reports from other RDNA 1 systems. These are **not independently verified** and are highly configuration-dependent — CPU governor, output/render resolution, upscaler/frame generation, GPU clocks, ReBAR, and 6 GB VRAM limits can put results well below the verified V540 numbers in the [main README](../README.md#benchmarks). Missing fields are marked `missing`.

| User | GPU / VRAM / Clocks | CPU / RAM | Distro / Kernel / ReBAR | Settings | Avg FPS / 1% Low | Stability / Notes |
| :--- | :--- | :--- | :--- | :--- | :---: | :--- |
| [podval88](https://github.com/podval88) ([#1](https://github.com/bit-twins/PengVIn-for-RDNA1/issues/1)) | RX 5700 / 8 GB / 1700 | Xeon 2667v4 / 32 GB | CachyOS / missing / ReBAR on | 1080p, Quality 67%, 2× FG | 21–30 FPS / missing | Good; FG off: 18 FPS (`title`), 21 FPS (49% scale); FSR 3 50% FG off reported 30–60 FPS |
| [Lu-var](https://github.com/Lu-var) ([#6](https://github.com/bit-twins/PengVIn-for-RDNA1/issues/6)) | MSI RX 5700 Mech GP OC / 8 GB / stock | Ryzen 7 3700X / 24 GB DDR4 3200 | CachyOS / 7.3.8-1-cachyos / enabled | Series S, 2560×1440 output (1280×720 render), FSR 3 Performance, FG off | 25.57 / 17.64 FPS | Built-in benchmark; no issues |
| [jacknico1106-byte](https://github.com/jacknico1106-byte) ([#5](https://github.com/bit-twins/PengVIn-for-RDNA1/issues/5)) | RX 5700 XT / 8 GB / missing | missing | CachyOS / missing / enabled | Series S, FSR 3 Quality, Apex NR 3×; TAAU FG-off trial | 18–20 FPS / missing | Still ~18–20 FPS after baseline trial; playable with occasional stutters |

## Submit a report

Running **PengVIn-RDNA1** on an **RX 5700 / 5700 XT**, **RX 5600 XT**, **RX 5500 XT**, **BC-160**, **V520**, or **V540**? [Share your FPS report](https://github.com/bit-twins/PengVIn-for-RDNA1/issues/new?template=fps-report.md) with:

* **GPU / VRAM / Clocks**
* **CPU / RAM**
* **Distro / Kernel / ReBAR**
* **Preset / Resolution / Upscaler / FG**
* **Avg FPS & 1% Low** *(normal gameplay and/or built-in benchmark)*
* **Stability** *(attach logs only if reporting a crash)*
