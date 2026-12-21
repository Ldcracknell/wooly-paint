# wooly-paint

a small paint program. rewritten in egui for 2.0 (it was gtk4 before).

made almost entirely with ai (cursor composer 2, opus, gpt 5.5, gemini neon, [local-swarm](https://github.com/Ldcracknell/local-swarm)). i have not read a single line of the code. mostly tested on arch, barely on windows.

![wooly-paint](./src/assets/gui-example.png)

## features

- tabs
- tools: brush, pixel, eraser, eyedropper, fill, gradient, line, curve, rectangle, ellipse, polygon, text, crop, move, hand
- selections: rectangle, ellipse, lasso, magic select. move / scale / rotate them, drawing stays inside them
- layers with opacity, blend modes, locks, merge, reorder
- colour picker (hsv / rgb / hex), two colours on left and right click
- palettes, with import / export of hex files
- open png, jpg, webp, gif, bmp, ora. save as png or ora (ora keeps layers)
- custom keybinds, pixel grid, rotate / flip canvas
- checks github for updates

## install

grab the linux `.tar.gz` or windows `.zip` from [releases](https://github.com/Ldcracknell/wooly-paint/releases).

## build

```bash
cargo build --release
./target/release/wooly-paint
```

on linux you need vulkan, wayland/x11 and libxkbcommon dev libs. `./scripts/install-desktop-user.sh` adds a menu entry.

## credits

tool cursors are from [lucide](https://lucide.dev/) (isc license).
