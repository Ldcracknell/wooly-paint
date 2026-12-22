# wooly-paint

paint program. written in egui for 2.0 (was gtk4 before).

made entirely with ai. old wooly paint was a mix of cursor composer 2, opus, gpt 5.5, gemini neon and [local-swarm](https://github.com/Ldcracknell/local-swarm) subagents. 

the rewrite was neon orchestrating grok 4.7, luna 6, and [local-swarm](https://github.com/Ldcracknell/local-swarm) agents. lots of optimisation with astra 6.3 which used all my usage up. im getting so agentic with it.
i have not read a single line of the code. mostly tested on arch, barely on windows.

![wooly-paint](./src/assets/gui-example.png)

## features

- tabs
- tools: brush, pixel, eraser, eyedropper, fill, gradient, line, curve, rectangle, ellipse, polygon, text, crop, move, hand
- selections: rectangle, ellipse, lasso, magic select. move / scale / rotate them, drawing stays inside them
- layers with opacity, blend modes, locks, merge, reorder
- colour picker (hsv / rgb / hex), two colours on left and right click
- palettes, with import / export of hex, gpl, ase and pal files
- open png, jpg, webp, gif, bmp, ora. save as png, jpg, webp, bmp, gif or ora (ora keeps layers)
- custom keybinds, pixel grid, rotate / flip canvas
- GPU compositing option
- checks github for updates

## install

get the linux `.tar.gz` or windows `.zip` from [releases](https://github.com/Ldcracknell/wooly-paint/releases).

## build

```bash
cargo build --release --locked
./target/release/wooly-paint
```

on linux you need rust 1.96+, a c compiler (gcc) and vulkan drivers (`mesa-vulkan-drivers` on debian/ubuntu); wayland/x11 and libxkbcommon are loaded at runtime. `./scripts/install-desktop-user.sh` adds a menu entry.

## credits

tool cursors are from [lucide](https://lucide.dev/) (isc license).
