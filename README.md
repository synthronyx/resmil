<div align="center">

<img src="https://raw.githubusercontent.com/synthronyx/resmil/main/public/resmil.png" alt="Resmil" width="280" />

# Resmil

**High-performance SVG SMIL & CSS animation rendering in Rust for server-side SVG-to-video conversion.**

*No headless browser. Direct Skia rendering to MP4 or PNG.*

[![Crates.io](https://img.shields.io/crates/v/resmil.svg?style=flat-square&color=orange)](https://crates.io/crates/resmil)
[![License: AGPL-3.0-only](https://img.shields.io/badge/license-AGPL--3.0--only-orange.svg?style=flat-square)](https://github.com/synthronyx/resmil/blob/main/LICENSE)
[![Rust](https://img.shields.io/badge/rust-1.91%2B-lightgrey.svg?style=flat-square&logo=rust)](https://www.rust-lang.org)
[![CI](https://img.shields.io/github/actions/workflow/status/synthronyx/resmil/ci.yml?branch=main&style=flat-square&label=CI)](https://github.com/synthronyx/resmil/actions)
[![Frame SVG Cloud](https://img.shields.io/badge/hosted%20API-framesvg.dev-ea580c.svg?style=flat-square)](https://framesvg.dev)

<br />

<img src="https://raw.githubusercontent.com/synthronyx/resmil/main/public/showcase.gif" alt="examples/E04.svg rendered by Resmil (CPU)" width="720" />

<sub><code>examples/E04.svg</code> (17 CSS <code>@keyframes</code> + 2 SVG filters) — rendered to MP4 by <code>resmil</code> on CPU in <b>3.45s</b> (97 frames, 960×540 @ 24 FPS)</sub>

</div>

---

## Why Resmil? (The Speed & Simplicity Wedge)

Most SVG-to-video pipelines break down in one of two ways:

- **FFmpeg alone** treats an animated SVG as a single static frame and ignores SMIL/CSS timelines.
- **Headless Chrome / Puppeteer** pays for a full browser runtime on every job — heavy startup, high RAM, JavaScript/layout overhead, and screenshot-loop IPC just to rasterize vector shapes.

**Resmil** removes the browser entirely. Written in **Rust**, it pairs a **Chromium Blink-aligned SMIL/CSS timeline evaluator** with **multi-threaded Skia CPU rendering** and pipes raw frame buffers straight to `ffmpeg` — giving you browser-grade animation fidelity at native systems speed.

| | Headless Chrome / Puppeteer | FFmpeg Alone | **Resmil (Rust + Skia)** |
| --- | --- | --- | --- |
| **Runtime overhead** | Full browser + IPC + screenshot loop | Minimal | **Native Rust binary, zero browser** |
| **SMIL & CSS animations** | Yes | No (static frame) | **Yes (Blink-aligned)** |
| **Frame pacing under load** | Can drop frames | N/A | **Deterministic, timestamp-exact** |
| **Parallelism** | Heavy multi-process RAM | N/A | **Multi-threaded frame pool (Rayon)** |
| **Ops footprint** | Chromium, Xvfb, sandbox flags | `ffmpeg` | **Single binary + `ffmpeg`** |

```text
┌──────────────┐     ┌─────────────────────────┐     ┌──────────────────────────┐     ┌───────────┐
│ Animated SVG │ ──▶ │  resmil-core (Blink     │ ──▶ │  Skia CPU Renderer       │ ──▶ │ MP4 / PNG │
│ (SMIL + CSS) │     │  SMIL/CSS Timeline)     │     │  (Parallel, Retained)    │     │ 1–240 FPS │
└──────────────┘     └─────────────────────────┘     └──────────────────────────┘     └───────────┘
```

> **Want this as a hosted API or MCP server?**
> **[Frame SVG Cloud](https://framesvg.dev)** runs a managed pipeline with multi-scene stitching, audio muxing, up to 4K / 240 FPS, async jobs, 12-hour output hosting, and an MCP server for AI agents — from **`$0.03/min`**, with a free playground (no signup).

---

## Speed Benchmark: Resmil (CPU) vs. Headless Chrome

Measured **5.26× faster overall** across all 14 example SVGs in [`examples/`](https://github.com/synthronyx/resmil/tree/main/examples) (**420 frames total**).

- **Hardware:** `AMD Ryzen 5 5600H with Radeon Graphics` (**12 threads**), Linux
- **Settings:** `1280×720`, **30 frames per SVG** (`1.0s @ 30 FPS`, identical timestamps, PNG output)
- **Baseline:** Headless Google Chrome (CDP `Page.captureScreenshot` with `pauseAnimations()` / `setCurrentTime()`, warmed up before timing) vs. `resmil --release` (CPU, parallel Rayon pool)

| Example SVG | `resmil` (CPU) | Headless Chrome | Speedup |
| --- | ---: | ---: | ---: |
| `E03.svg` | 596 ms | 5,776 ms | **9.69×** |
| `C07.svg` | 654 ms | 6,031 ms | **9.22×** |
| `E19.svg` | 721 ms | 5,592 ms | **7.76×** |
| `E06.svg` | 764 ms | 5,337 ms | **6.99×** |
| `E10.svg` | 745 ms | 4,104 ms | **5.51×** |
| `bar-chart.svg` | 282 ms | 1,543 ms | **5.47×** |
| `logo-reveal.svg` | 282 ms | 1,518 ms | **5.39×** |
| `C03.svg` | 452 ms | 2,343 ms | **5.18×** |
| `E11.svg` | 804 ms | 4,035 ms | **5.02×** |
| `E02.svg` | 861 ms | 3,905 ms | **4.53×** |
| `E08.svg` | 1,358 ms | 6,004 ms | **4.42×** |
| `E04.svg` *(showcase above)* | 2,704 ms | 10,751 ms | **3.98×** |
| `E05.svg` | 853 ms | 3,148 ms | **3.69×** |
| `C02.svg` | 934 ms | 3,045 ms | **3.26×** |
| **Total (14 SVGs, 420 frames)** | **12.01 s** | **63.13 s** | **5.26× faster** |

---

## Measured Parity vs. Chrome 159

Measured against **Chrome 159** on matched **Skia m159** (`skia-safe 0.159`) across an **81-SVG regression corpus** (6 timestamps per fixture = **486 frames**, worst-frame blurred-luma RMSE):

| Worst-frame RMSE threshold | Passing fixtures (CPU) |
| --- | :---: |
| `= 0` *(pixel-exact)* | **6 / 81** |
| `≤ 1` | **32 / 81** |
| `≤ 2` | **63 / 81** |
| `≤ 4` | **78 / 81** |
| `≤ 8` | **81 / 81** |

- **Mean-of-mean RMSE:** `1.322` · **Median case mean:** `1.516`
- **No fixture exceeds RMSE 8.** Remaining deltas above `2` are primarily sub-pixel glyph edge antialiasing differences (outlined text vs. Chrome device text) and filter/composite edge AA.

---

## Features

- **Blink-Aligned SMIL Timing** — accurate `begin` / `dur` / `end` intervals, fractional `repeatCount`, `keyTimes`, `keySplines`, `syncbase`, `restart` modes, and `calcMode="spline|discrete|paced|linear"`.
- **Sandwich Layering & Additive Mode** — document-order priority composition with `additive="sum"` and `accumulate="sum"`.
- **Retained Tree Walker** — evaluates animations via state overlays on a parsed `usvg` tree, avoiding per-frame XML string mutation and re-parsing where eligible.
- **Full SVG Filter & Style Support** — `feGaussianBlur`, `feColorMatrix`, `feComponentTransfer`, `feComposite`, `feBlend`, `feConvolveMatrix`, `feDisplacementMap`, `feDiffuseLighting`, `feSpecularLighting`, `feDropShadow`, `feFlood`, `feImage`, `feMerge`, `feMorphology`, `feOffset`, `feTile`, `feTurbulence`.
- **CSS `@keyframes` & Embedded Fonts** — supports CSS `animation` shorthand/longhands, generic `<animate>` attributes (`stroke-width`, `stop-color`, filter params), path morphing (`d`), `<animateTransform>`, `<animateMotion>`, masks, clips, patterns, and embedded `@font-face` fonts.
- **Direct FFmpeg Streaming** — pools frame buffers and pipes raw frames directly to `ffmpeg` for fast MP4 export without writing thousands of intermediate PNGs.
- **WASM-Safe Core** — `resmil-core` has no filesystem, renderer, or clock dependency, and powers `resmil-wasm` for live browser previews.
- **Zero Watermarks** — clean, deterministic output on every run.

---

## Prerequisites

- **Rust** (`1.91+`, see `rust-toolchain.toml`)
- **FFmpeg** on your `PATH` (for MP4 output)

---

## Quick Start

### Install from crates.io

```bash
cargo install resmil
```

### Install from source

The `examples/` used below live in the repository; clone it to follow along.

```bash
git clone https://github.com/synthronyx/resmil.git
cd resmil
cargo install --path crates/resmil-cli
```

### Render an example to 60 FPS MP4

```bash
resmil examples/bar-chart.svg bar-chart.mp4 -W 1280 -H 720 -f 60
```

### Common workflows

```bash
# Override duration to 5 seconds
resmil examples/logo-reveal.svg logo.mp4 -W 1920 -H 1080 -f 60 -d 5.0

# Export transparent PNG frame sequence
resmil examples/logo-reveal.svg ./frames -t png --transparent -W 1280 -H 720 -f 30

# Render specific keyframe timestamps (milliseconds)
resmil examples/bar-chart.svg ./keyframes -t png --timestamps-ms 0,500,1000,2500

# Strict mode: exit non-zero on unsupported SVG features instead of warning
resmil input.svg output.mp4 --strict
```

---

## CLI Reference

```text
resmil [OPTIONS] <INPUT> <OUTPUT>
```

| Flag | Long Option | Description | Default |
| --- | --- | --- | --- |
| `-W` | `--width <N>` | Output width in pixels (inferred from SVG `viewBox` if omitted) | *Auto* |
| `-H` | `--height <N>` | Output height in pixels (inferred from SVG `viewBox` if omitted) | *Auto* |
| `-f` | `--fps <FPS>` | Target frame rate | `60` |
| `-d` | `--duration <SEC>` | Override animation duration in seconds | *Auto* |
| `-t` | `--format <FMT>` | Output format: `mp4` or `png` | `mp4` |
| | `--timestamps-ms <LIST>` | Comma-separated milliseconds to render (PNG mode) | *All* |
| | `--strict` | Exit non-zero on unsupported features instead of warning | *off* |
| | `--transparent` | Transparent background instead of opaque white (PNG mode) | *off* |
| | `--ffmpeg-preset <PRESET>` | x264 preset for MP4 encoding | `ultrafast` |
| | `--ffmpeg-threads <N>` | FFmpeg encoder threads | `4` |

---

## `resmil` (Open Source) vs. [Frame SVG Cloud](https://framesvg.dev)

| Capability | `resmil` CLI | Frame SVG Cloud |
| --- | :---: | :---: |
| Single SVG → MP4 / PNG | Yes | Yes |
| SMIL + CSS animations | Yes | Yes |
| Watermark | None | None |
| Multi-scene stitching | — | Yes |
| Audio muxing & sync (voiceover / BGM) | — | Yes |
| Async job queue + 12h output hosting | — | Yes |
| Hosted MCP server for AI agents | — | Yes |
| Managed fonts, billing & scaling (up to 4K / 240 FPS) | DIY | Managed |

---

## Workspace Structure

```text
crates/
├── resmil-core/   # WASM-safe SMIL/CSS timeline evaluator (no fs, no clock, no renderer)
├── resmil-cli/    # Multi-threaded Skia CPU renderer + CLI (`resmil`, `resmil-inspect`)
└── resmil-wasm/   # wasm-bindgen bindings for live SVG preview in browsers
usvg-fork/         # Vendored patched usvg (MPL-2.0)
examples/          # Starter animated SVGs
```

---

## Contributing

Found an SVG that renders differently than in Chrome?
Open an issue with the **smallest reproducing SVG** and expected output — minimized repros directly improve animation parity for everyone. See [CONTRIBUTING.md](https://github.com/synthronyx/resmil/blob/main/CONTRIBUTING.md).

---

## License

`resmil` is licensed under the **[GNU Affero General Public License v3.0 (`AGPL-3.0-only`)](https://github.com/synthronyx/resmil/blob/main/LICENSE)**.

- Free to read, modify, run, and self-host for open-source and internal use.
- If you modify and offer it as a networked service, you must release your source under AGPL-3.0.
- Need to embed `resmil` in closed-source software or a commercial hosted product? Commercial licensing is available via **[framesvg.dev/support](https://framesvg.dev/support)**.

Third-party components retain their own licenses (`usvg-fork/` is MPL-2.0, Skia is BSD-3-Clause, `skia-safe` is MIT, and MP4 output uses your installed `ffmpeg` binary) — see [THIRD-PARTY-NOTICES.md](https://github.com/synthronyx/resmil/blob/main/THIRD-PARTY-NOTICES.md).
