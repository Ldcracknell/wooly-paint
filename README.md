# wooly-paint
this was made mainly with cursor's composer 2 \
(and a bit of 4.6 at the start before i ran out of usage) \
(also now some 5.5, starting release 1.2.1) \
(and gemini 4 neon, starting release 1.2.2) \
added tabs and did tests and stuff with neon + [local-swarm](https://github.com/Ldcracknell/local-swarm) \
(i have not read a single line of code) \
this is also barely tested on anything but arch. i tried it for like 2 minutes total on windows ig

![wooly-paint GUI image](./src/assets/gui-example.png)
icon made in its own app lmao

here is the real feature list, rest of the readme is ai:

canvas (obviously)
tools: brush, pixel, fill (setting for fill tolerance), rectangle and eclipse (setting for fill/outline), select rectangle, magic select (selects all connecting pixels of same colour), move selection, hand to move the canvas, eraser
selections can be transformed by pulling the corners etc, rotating
delete key deletes a selection
when a selection is selected, drawing with brush etc cannot draw outside the selected area
brush hardness, size

icons for all tools
white underlay so you can see when over black area of an image

zoom in/out/fit to screen

colour select 
hsv/rgb + a sliders
rectangle to preview colour and also move around (idk how to describe look bottom left)
input for hex value

colour palette
some defaults
create own palette and add colours
import and export hex files for colour palettes

can use 2 colours at once, one on left and right click
can left/right click in the colour palette or sliders to change their respective

files
open, save, save as, open 5 most recent accessed
save to a format which preserves layers

layers
add, delete, merge layers
later opacities
move layers up and down 

custom keybinds for tools
dark/ light mode
save settings between sessions

pixel grid overlay
rotate/flip canvas x and y

# _
everything below here is ai generated, trust it as much as you like
# _

A small raster paint program for the desktop, built with [egui](https://github.com/emilk/egui) and [eframe](https://github.com/emilk/egui/tree/master/crates/eframe) (GPU rendering via [wgpu](https://wgpu.rs/)). It supports layered documents, common drawing tools, and light/dark UI themes.

## Features

- **Layers** with per-layer **opacity**, **visibility**, **blend modes** (Normal, Multiply, Add), compositing, and undo history
- **Tools**: brush, pixel, eraser, eyedropper, flood fill, line, rectangle, ellipse, rectangular select, magic select (same-color regions), **move** (transform floating selections and similar), and hand (pan)
- **Files**: **Open** PNG, JPEG, WebP, GIF, BMP, or [OpenRaster](https://www.openraster.org/) (`.ora`). Raster formats load as a single flattened layer; `.ora` keeps layers. **Save** as PNG (composite) or `.ora` for multi-layer round-trip
- **Palettes**: sidebar with named palettes; import and export hex palette text from the Palette menu
- **Settings**: custom keyboard shortcuts for tools (Keybinds)
- **Updates**: official **Linux x86_64** and **Windows x86_64** release bundles can check GitHub Releases from **Settings → Check for Updates…** (including optional self-update where supported)

## Rendering and memory

Use **Menu → Settings → GPU Compositing** to switch without restarting. The setting is saved across sessions and defaults to off. `WOOLY_PAINT_GPU=1` or `WOOLY_PAINT_GPU=0` overrides it at launch until you change it in the menu.

The default compositor uses the CPU, with automatic AVX2 acceleration for Normal blending on supported x86 processors. GPU compositing is separate from wgpu window rendering. It keeps a copy of the active layer stack in GPU memory and is limited to Normal-blend documents with 2–256 layers, a 512 MiB texture budget and the adapter's size limits. Other documents use the CPU. Saving always uses the CPU document.

Layers use shared 64×64 tiles. Undo stores reversible, compressed pixel changes, with a 64-step and 256 MiB per-tab history budget. A 512 MiB combined history budget trims background tabs first. A single oversized newest edit remains undoable. These limits apply to history, not total RAM.

## Prebuilt binaries

GitHub Actions builds installable bundles on every run of the **Release build** workflow:

1. Open the **Actions** tab in this repository and select **Release build**.
2. Open the latest run and download the **artifacts** at the bottom (Linux `.tar.gz`, Windows `.zip`).

**Linux (Arch-first):** The tarball is built in an [Arch Linux](https://archlinux.org/) container so the `wooly-paint` binary matches Arch’s glibc. Extract it, install Vulkan/Mesa and Wayland/X11 client libraries if needed (see `README.txt` in the archive), then run `./wooly-paint`. If pinning to the taskbar shows a blank icon when the app is closed, run `./install-portable-menu.sh` once if the archive includes it; otherwise use the manual commands in `README.txt`. Older release tarballs may not ship the script yet.

**Windows:** Unzip and run `wooly-paint.exe`. The release is a single MSVC binary (DirectX 12 / Vulkan via wgpu); no MSYS2 or GTK runtime is required.

**Tagged releases:** Pushing a git tag matching `v*` (for example `v1.0.0`) attaches the same files to a [GitHub Release](https://docs.github.com/en/repositories/releasing-projects-on-github/about-releases) automatically. Those builds are what in-app update checks use.

**Package locally** (after `cargo build --release`):

```bash
./scripts/package-linux-release.sh    # Linux tarball under dist/
```

On Windows, after a release build (Git Bash or WSL):

```bash
bash scripts/package-windows-release.sh
```

## Requirements

- **Rust** toolchain (2021 edition), e.g. via [rustup](https://rustup.rs/)
- **Linux (build):** `pkg-config`, `libxkbcommon`, Wayland and X11 client libs (`libx11`, `libxcursor`, `libxi`), and Vulkan loader headers (`vulkan-icd-loader` on Arch). GPU drivers (Mesa/Vulkan) at runtime.
- **Windows (build):** MSVC toolchain from rustup; recent Windows with DXGI/D3D12 or Vulkan drivers.

Linux file dialogs use **rfd**’s Wayland backend (no GTK). Clipboard uses **arboard** (X11 or Wayland).

## Build and run

```bash
cargo build --release
./target/release/wooly-paint
```

## Optional: user menu entry (Linux)

After building, you can install a Freedesktop application entry and icon under `~/.local/share`:

```bash
./scripts/install-desktop-user.sh
```

Pass a path to the binary if it is not under `target/release/` or `target/debug/`.

## Windows

Release builds embed `src/assets/icon.ico` via the `winres` build dependency when built on Windows.

## Credits

**Tool cursors** use icons from [Lucide](https://lucide.dev/) (via the `lucide-static` package), licensed under the [ISC License](https://lucide.dev/license). SVG sources live in `assets/cursors/svg/` and are rasterized at build time; see `assets/cursors/THIRD_PARTY_NOTICES.txt` for details.
