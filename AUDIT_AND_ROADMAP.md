# Wooly Paint — Codebase Audit & Roadmap

Audit baseline: commit `82b6d46` (pre-`v1.3.0`), conducted 2026-12-20.

This document tracks confirmed bugs, edge cases, performance/memory issues, polish glitches, and prioritized missing features discovered during a full codebase audit. Check off items as they are resolved.

---

## 1. High-Severity Bugs (Data Loss, Corruption, Crashes, Leaks)

### Data Loss & Save Integrity

- [x] **1. Uncommitted floating selections are silently lost on Save, tab close, and window close** — [src/app.rs:5029-5075](src/app.rs#L5029-L5075), [src/app.rs:5662-5672](src/app.rs#L5662-L5672), [src/app.rs:455-546](src/app.rs#L455-L546), [src/app.rs:7934-7994](src/app.rs#L7934-L7994)
  - `paste_clipboard_center` and `paste_image_data` create `st.floating` without setting `st.modified = true`. Closing a clean tab/window with a pasted image skips the save prompt and discards the paste.
  - `save_tab_to_path_async` clones `st.tab_doc(tab_id)` without committing `floating` (active or parked). Saving (or clicking **"Save and close"** / **"Save and quit"**) after lifting or pasting omits the floating artwork (saving a blank hole for lifted selections), then marks the tab clean and closes it.

- [ ] **2. Async save race silently drops completed brush strokes** — [src/app.rs:3966-3967](src/app.rs#L3966-L3967), [src/app.rs:5671-5688](src/app.rs#L5671-L5688)
  - On the normal incremental-cache path (`cache_synced == true`), `finish_brush_stroke` calls `commit_stroke_undo_with_revision(false)`, which skips `bump_document_revision()`. If you complete a Brush/Eraser/Pixel stroke while an async save is in flight, `tab_visual_revision == start_rev` is still `true` when the save finishes, clearing `modified = false` and letting the window close without warning.

- [ ] **3. Non-atomic & unsynchronized file saves can corrupt existing files** — [src/document/mod.rs:72-167](src/document/mod.rs#L72-L167), [src/app.rs:5653-5708](src/app.rs#L5653-L5708)
  - `save_ora` (`File::create(path)`) and `save_raster_image` (`buf.save(path)`) truncate the destination in place rather than writing to a sibling temp file and renaming. A mid-save error (disk full, permission failure, process exit) destroys the previous file.
  - `save_tab_to_path_async` has no per-tab/per-path in-flight guard: pressing `Ctrl+S` twice rapidly (or `Ctrl+S` followed by `"Save and quit"`) spawns concurrent writers to the same file.

- [ ] **4. Self-updater silently discards unsaved work, breaks Linux restart, and has Windows `.bat` injection/env bugs** — [src/updater.rs:215-271](src/updater.rs#L215-L271), [src/app.rs:8171-8184](src/app.rs#L8171-L8184)
  - Clicking **"Download and install"** spawns `download_and_apply` on a background thread, which calls `std::process::exit(0)` directly—bypassing `connect_close_request` (losing all unsaved tabs), `app.connect_shutdown` (dropping settings), and any in-flight save threads.
  - **Linux**: `Command::new(&current).spawn()` runs *before* `exit(0)` while the dying process still owns the `dev.woolymelon.WoolyPaint` D-Bus name, so the new instance forwards `activate` to the exiting process and immediately exits, leaving no window open.
  - **Windows**: `new_s`/`cur_s` are interpolated raw into a `.bat` script (paths with `%`, `&`, `!`, or `"` break or inject commands); `ping -n 3` is a blind 2-second wait; and `start "" "{cur_s}"` launches `wooly-paint.exe` directly instead of `run-wooly-paint.cmd`, dropping the portable bundle's `XDG_DATA_DIRS`/`GTK_DATA_PREFIX`/`GDK_PIXBUF_MODULEDIR` environment variables ([scripts/package-windows-release.sh:58-71](scripts/package-windows-release.sh#L58-L71)).

### Canvas, Tool & Undo Corruption

- [ ] **5. Switching tools mid-drag corrupts stroke state, drops undo, teleports pan, and permanently breaks Save-and-Close** — [src/app.rs:4483-4605](src/app.rs#L4483-L4605), [src/app.rs:7132-7187](src/app.rs#L7132-L7187), [src/app.rs:5684-5685](src/app.rs#L5684-L5685)
  - `drag_update` and `drag_end` dispatch on the *current* `st.tool`, and changing tools via keyboard shortcut does not cancel/finish the active drag.
  - Switching from `Brush` to `Hand`/`Move`/`Fill` while holding LMB skips `finish_brush_stroke`, abandoning `undo_snapshot` and leaving `st.brush_stroke_in_progress = true` forever—which forces `still_snapshot = false` in `save_tab_to_path_async` so saving never clears `modified` and **"Save and close"** / **"Save and quit"** always fails. Switching `Brush` → `Hand` also feeds brush widget coordinates into `st.pan_x = px0 + ox`, teleporting the canvas.

- [ ] **6. Stale `below_cache_buf` paints permanent ghost pixels from outdated lower layers** — [src/app.rs:3270-3298](src/app.rs#L3270-L3298), [src/app.rs:6933](src/app.rs#L6933), [src/state.rs:302-307](src/state.rs#L302-L307), [src/state.rs:470-486](src/state.rs#L470-L486)
  - `commit_stroke_undo()` only bumps `document_visual_revision` (not `layers_stack_revision`), and switching active layers does not bump `layers_stack_revision`.
  - Repro: paint on Layer 1 (caches Layer 0 in `below_cache_buf`) → switch to Layer 0 and `Fill` (or draw a `Line`/`Rect`/`Ellipse`) → switch back to Layer 1 and paint. `ensure_stroke_composite_below` sees a cache hit and stamps old Layer 0 pixels over the updated Layer 0.

- [ ] **7. Undo/Redo defects with floating selections and focused text inputs** — [src/app.rs:7667-7715](src/app.rs#L7667-L7715), [src/app.rs:8581-8600](src/app.rs#L8581-L8600)
  - `Ctrl+Shift+Z` / `Ctrl+Y` with an active floating selection calls `commit_floating` (which pushes undo and clears redo), then `st.redo()` returns `false`, skipping both `sync_window_title` and `queue_canvas` so the floating marquee stays frozen on screen.
  - `win.undo` / `win.redo` actions call `st.undo()` / `st.redo()` directly without handling `st.floating` (duplicating lifted selections or undoing underneath a pasted float).
  - `Ctrl+Z`, `Ctrl+Shift+Z`, and `Ctrl+Y` omit `!editing_text`, so pressing Undo in `hex_entry` or a `SpinButton` with an empty text-undo stack silently undoes the canvas.

- [ ] **8. High-zoom floating handles inflate to 96×96 screen px and Rotate swallows corners/edges/body; >8192 px transforms silently revert** — [src/app.rs:724-787](src/app.rs#L724-L787), [src/app.rs:922](src/app.rs#L922), [src/app.rs:979-1002](src/app.rs#L979-L1002), [src/app.rs:3684-3695](src/app.rs#L3684-L3695)
  - `floating_handle_radius_doc` has `.max(1.0)` and `draw_floating_handles` has `hs = (...).max(1.5)` while `offset_doc` has no floor. At `32×` zoom, handles draw as 96×96 screen px squares and Rotate's hit radius (`1.45` doc px) exceeds its stem length (`0.6875` doc px), swallowing the top edge, top corners, and body of small sprites.
  - Scaling a floating selection past `8192` px (resize allows up to `100×`) causes `rasterize_floating_to_premul` to return `None`, and `commit_floating` / `cut_selection` / `copy_selection` silently fall back to stamping the **untransformed** bitmap.

### Layers, Tabs, Modals & Platform Breakage

- [ ] **9. Layer list is visually upside-down relative to Z-order, async Delete lacks `owner_tab_id`, and opacity debounce races with Save/tab switch** — [src/app.rs:2823-2895](src/app.rs#L2823-L2895), [src/app.rs:2946-2973](src/app.rs#L2946-L2973), [src/app.rs:3038-3098](src/app.rs#L3038-L3098), [src/document/composite.rs:25](src/document/composite.rs#L25)
  - `layers[0]` (`Background`, bottom of compositing stack) renders at the **top** of the list and new layers appear **below** it. Consequently, **"Merge down"** merges visually *upward* into `Background`, and **"Move layer up in list"** moves a layer *behind* `Background`.
  - The async **"Delete layer"** dialog (and other layer row callbacks) captures only layer index `i` with no `owner_tab_id`; if a file open switches the active tab while the dialog is open, clicking Delete deletes layer `i` of the wrong tab.
  - The 16 ms opacity debounce sets `l.opacity` and `modified = true` immediately but defers `bump_stack_revision()` and `sync_window_title()`. Pressing `Ctrl+S` within 16 ms leaves the tab stuck dirty after saving (the timer bumps `document_visual_revision` past `start_rev`); switching tabs within 16 ms drops the timer and parks the old tab with stale revision/title.

- [ ] **10. Modal `AdwAlertDialog`s do not block window-level keyboard shortcuts** — [src/app.rs:7617-7904](src/app.rs#L7617-L7904), [src/app.rs:7987](src/app.rs#L7987)
  - `tab_nav_key` (Capture) and `key` (Bubble) are attached to `window` without checking `window.visible_dialog().is_some()`. Because `AdwAlertDialog` renders inside `window`'s dialog host, pressing `Ctrl+Tab`, `Ctrl+W`, `Ctrl+Z`, `Delete`, etc. while an unsaved-changes prompt is open mutates/closes tabs behind the dialog and invalidates `dirty_ids`.

- [ ] **11. Crash/OOM hazards on malformed `.ora` files and extreme Cairo surface sizes** — [src/document/mod.rs:181-225](src/document/mod.rs#L181-L225), [src/document/layer.rs:64](src/document/layer.rs#L64), [src/app.rs:3260-3310](src/app.rs#L3260-L3310), [src/app.rs:3371-3541](src/app.rs#L3371-L3541), [src/app.rs:5154-5156](src/app.rs#L5154-L5156)
  - `load_ora` does not validate `width == 0 || height == 0` or any max dimension cap, and `Layer::new` computes `(width * height * 4) as usize` in `u32` (overflowing at `w * h >= 2^30`).
  - `draw_canvas` and `flush_pending_stroke_composite` call `.expect(...)` on `ImageSurface::create` and `surf.data()`—panicking on 0-dim documents, surfaces exceeding Cairo's 32,767 px limit (reachable via uncapped **"Expand canvas"** paste or opening huge images), or `BorrowError::NonExclusive` when a render node still references the surface.

- [ ] **12. Settings persistence is broken on Windows** — [src/settings.rs:39-51](src/settings.rs#L39-L51), [src/settings.rs:205](src/settings.rs#L205)
  - `config_path()` only checks `XDG_CONFIG_HOME` and `HOME` (ignoring `APPDATA`/`USERPROFILE`), falling back to `./.config/wooly-paint/settings.json` relative to CWD (which varies or is read-only when launched via shortcuts/file associations). `persist()` also writes non-atomically and silently ignores I/O errors.

- [ ] **13. Uppercase image extensions cannot be opened on Linux** — [src/app.rs:5576-5604](src/app.rs#L5576-L5604)
  - `open_file` uses `FileFilter::add_pattern("*.jpg")` (case-sensitive on Linux, unlike `add_suffix`) and provides no `*` ("All files") filter, hiding camera/phone files like `DSC00123.JPG` or `IMG_01.PNG`.

- [ ] **14. Closing `Settings → Keybinds…` silently resets the active tool to Brush** — [src/app.rs:1380-1390](src/app.rs#L1380-L1390), [src/app.rs:6289](src/app.rs#L6289)
  - `refresh_tool_labels` calls `sl.splice(0, sl.n_items(), &strs)` without preserving `tool_dd.selected()`, resetting the dropdown to index `0` (`Brush`) even on **"Don't save"** and committing any active floating selection.

- [ ] **15. `close_tabs_sequentially` can strand stale callbacks that later close unrelated tabs** — [src/app.rs:478-480](src/app.rs#L478-L480), [src/app.rs:577-621](src/app.rs#L577-L621)
  - Inserting into `close_page_completions` before calling `close_page` (or hitting `pending_close_tabs` in `request_close_tab_page`, which drops `on_done`) can leave an unconsumed closure in `close_page_completions`; closing that tab manually later invokes the old batch queue and closes other tabs.

- [ ] **16. GObject / `Rc` reference-cycle memory leaks** — [src/app.rs:2316-2407](src/app.rs#L2316-L2407), [src/app.rs:5347-5369](src/app.rs#L5347-L5369), [src/app.rs:6102-6151](src/app.rs#L6102-L6151), [src/app.rs:7592-7600](src/app.rs#L7592-L7600)
  - `manage_palettes_dialog` (`refresh_colors_slot` self-cycle never cleared on close), `keybinds_dialog` (`buttons` Vec captured inside each button's own `connect_clicked`), `wire_popover_for_menubar_icons` (popovers captured strongly in their own `connect_map`/`connect_visible_submenu_notify`, leaking on every theme switch), and `StyleManager::default().connect_dark_notify` (global singleton holding strong `menubar`/`state` forever).

- [ ] **17. Palette dialogs: alerts open behind modal window, and `*.pal` import silently corrupts JASC-PAL files** — [src/app.rs:2148](src/app.rs#L2148), [src/app.rs:2261-2512](src/app.rs#L2261-L2512), [src/palette.rs:385-425](src/palette.rs#L385-L425)
  - `manage_palettes_dialog` passes the main `window` instead of modal dialog `d` to `show_simple_alert`, presenting errors obscured/unclickable behind `d`.
  - `import_palette_file` lists `*.pal` under the hex parser, which misparses JASC-PAL's version `0100` as `#00110000` and decimal channels like `255`/`128` as 3-digit hex `#225555`/`#112288`.

---

## 2. Medium-Severity Bugs & Edge Cases

### Drawing, Tools & Viewport

- [ ] **Premultiplied tolerance breaks `Fill` & `MagicSelect` on semi-transparent areas; `Fill` overwrites instead of blending** — [src/tools/mod.rs:878-884](src/tools/mod.rs#L878-L884), [src/tools/mod.rs:1076-1100](src/tools/mod.rs#L1076-L1100). Low-alpha pixels have tiny premultiplied R/G/B regardless of hue, so at default `tolerance = 32` red `[255,0,0,20]` and blue `[0,0,255,20]` match each other. `flood_fill` also overwrites pixels directly (`copy_from_slice`) instead of alpha-blending semi-transparent fills.
- [ ] **Filled Rect/Ellipse feather outward by `brush_size / 2` with rounded corners & mismatched drag previews** — [src/tools/mod.rs:1251-1260](src/tools/mod.rs#L1251-L1260), [src/tools/mod.rs:1330-1391](src/tools/mod.rs#L1330-L1391), [src/app.rs:3129-3203](src/app.rs#L3129-L3203), [src/app.rs:3637-3655](src/app.rs#L3637-L3655). Filled shapes expand outside the dragged box by `r` (rounding rectangle corners); `draw_ellipse` returns `None` if `rx < 0.5 || ry < 0.5` (while preview uses `0.25`) and its SDF pinches at high eccentricity; shape drag previews are unclipped to canvas/selection and double-blend semi-transparent fill+stroke.
- [ ] **Pixel & Brush stroke precision issues** — [src/tools/mod.rs:821-859](src/tools/mod.rs#L821-L859), [src/app.rs:3786-3793](src/app.rs#L3786-L3793), [src/app.rs:4578-4589](src/app.rs#L4578-L4589):
  - Semi-transparent `Pixel` strokes with `size > 1` double-blend overlapping square stamps along Bresenham steps.
  - The `< 0.25` doc-distance filter in `paint_brush_drag_sample` drops `Pixel` drags crossing cell boundaries at high zoom (`16×–32×`).
  - `drag_end` ignores the final `(ox, oy)` coordinates for Brush/Eraser/Pixel strokes, clipping the tail of fast strokes.
- [ ] **Floating transform precision & preview mismatches** — [src/app.rs:1023](src/app.rs#L1023), [src/app.rs:3554-3575](src/app.rs#L3554-L3575), [src/app.rs:3670-3678](src/app.rs#L3670-L3678):
  - `angle_deg.rem_euclid(90.0).abs() < 1e-4` (and `rem_euclid(360.0) < 1e-6`) fails for tiny negative drift (`-1e-6` → `89.999999`), disabling `Nearest`/`trivial` paths.
  - Floating selections always render above all layers at 100% Normal opacity even if `active_layer` is hidden, semi-transparent, Multiply/Add, or below upper layers, and snap from fractional `(f.x, f.y)` to rounded integers on trivial commit.
- [ ] **Scroll zoom, MMB pan, and mid-drag zoom bugs** — [src/app.rs:4496-4518](src/app.rs#L4496-L4518), [src/app.rs:4751-4815](src/app.rs#L4751-L4815):
  - `scroll.connect_scroll` uses `if dy > 0.0 { 1.0 / 1.1 } else { 1.1 }`, zooming *in* on `dy == 0.0` and rocketing straight to min/max zoom on high-resolution smooth touchpads.
  - Middle-mouse pan lacks button-release and `connect_leave` handlers, leaving the `grabbing` cursor stuck after release and teleporting the canvas when re-entering with MMB held.
  - Zooming/panning mid-drag corrupts Line/Rect/Ellipse/SelectRect endpoints and fights `Hand` panning.
- [ ] **Structural canvas & layer operations wipe entire undo history** — [src/app.rs:3024](src/app.rs#L3024), [src/app.rs:3087](src/app.rs#L3087), [src/app.rs:5157](src/app.rs#L5157), [src/app.rs:5981](src/app.rs#L5981), [src/app.rs:6966](src/app.rs#L6966). Adding/deleting/merging a layer, resizing/flipping/rotating the canvas, or paste-expanding irreversibly calls `history.clear()` (and `finalize_canvas_geometry_change` doesn't cancel active strokes).

### Tabs, Sidebar & UI Behavior

- [ ] **Toggling the Layers panel unconditionally resets manual zoom & pan** — [src/app.rs:7399-7416](src/app.rs#L7399-L7416) calls `zoom_to_fit` on every reveal/hide transition.
- [ ] **Pasting while `Pixel` tool is active corrupts `saved_brush_size` / `saved_pixel_size`** — [src/app.rs:5042-5074](src/app.rs#L5042-L5074), [src/app.rs:7134-7163](src/app.rs#L7134-L7163) (`st.tool = ToolKind::Move` is assigned before `dd.set_selected(10)`, hiding the `Pixel → Move` transition from the notify handler).
- [ ] **Palette sidebar wiring bugs** — [src/app.rs:2008-2014](src/app.rs#L2008-L2014), [src/app.rs:7283-7288](src/app.rs#L7283-L7288), [src/app.rs:7324-7347](src/app.rs#L7324-L7347):
  - `palette_flow.connect_notify(Some("width"), ...)` connects to a non-existent GTK4 property, so palette columns never reflow on resize.
  - `sync_palette_dropdown_model` runs `strings.splice(...)` with no suppression guard, firing `palette_dd.connect_selected_notify` synchronously and triggering up to 3× redundant `settings.json` writes and swatch rebuilds.
- [ ] **Tab bar `+` overlay & close edge cases** — [src/app.rs:108-178](src/app.rs#L108-L178), [src/app.rs:368-386](src/app.rs#L368-L386), [src/app.rs:1094-1112](src/app.rs#L1094-L1112), [src/app.rs:7924-8020](src/app.rs#L7924-L8020):
  - `wrap_tab_bar_with_new_tab_button` assumes LTR layout and a hardcoded `40px` end margin (breaks in RTL locales, overlaps on larger themes, flashes at `x=3` before first allocation, and follows dragged tabs during reorder).
  - `finalize_close_tab` checks `tab_count() <= 1` before checking that `tab_id` still exists.
  - `window.connect_close_request` ignores `pending_close_tabs` (allowing stacked close dialogs) and does not wait for in-flight saves before quitting; single-instance `connect_open` switches active tabs underneath open modal dialogs.
- [ ] **Menu & dialog issues** — [src/app.rs:2261-2268](src/app.rs#L2261-L2268), [src/app.rs:2847-2852](src/app.rs#L2847-L2852), [src/app.rs:3048-3081](src/app.rs#L3048-L3081), [src/app.rs:5426-5439](src/app.rs#L5426-L5439), [src/app.rs:6183-6291](src/app.rs#L6183-L6291), [src/app.rs:8217-8355](src/app.rs#L8217-L8355):
  - `refresh_recent_files_menu` does not escape `_` as `__`, so GTK mnemonics strip underscores in recent filenames (`hero_walk_01.png` → `herowalk01.png`).
  - `win.undo`, `win.redo`, `win.cut`, `win.copy`, `win.paste`, `win.zoom_in`, `win.zoom_out`, `win.zoom_fit` are registered but absent from `build_menu_model`; `Pixel grid` is stateless with no checked indicator.
  - Long layer names lack `ellipsize` and widen the Layers sidebar.
  - `manage_palettes_dialog` and **Delete layer** use bare `AdwWindow` with no `HeaderBar`/close button/Escape; `manage_palettes_dialog` also never updates `del_btn` sensitivity after creation and jumps back to `book.active` on Rename.
  - `keybinds_dialog` uses Bubble-phase capture (focus moves on Tab/arrows while capturing `"…"`), lets `[` / `]` shadow brush-size shortcuts, and mutates live `state.tool_keybinds` before Save.
  - Bubble-phase `Return` ([src/app.rs:7845](src/app.rs#L7845)) triggers focused sidebar/header buttons instead of committing a floating selection; `Ctrl+Shift+A` triggers Select All and `Ctrl+Shift+T` opens a new tab due to missing `!shift`/`!alt`/`!super` modifier checks.

### Color Picker & Palettes

- [ ] **Deleted built-in palettes resurrect on every launch** — [src/palette.rs:186-201](src/palette.rs#L186-L201), [src/palette.rs:262-273](src/palette.rs#L262-L273), [src/settings.rs:150](src/settings.rs#L150) (`merge_missing_builtin_presets()` unconditionally re-adds deleted built-in presets).
- [ ] **Hex palette parser converts English hex-letter words and `#` comments into colors** — [src/palette.rs:385-425](src/palette.rs#L385-L425) (tokens like `add`, `bad`, `fade`, `cafe`, `beef`, `dead` in text/headers are silently parsed as RGB/RGBA colors; `#` comments aren't skipped).
- [ ] **Color picker UX & math defects** — [src/app.rs:1439-1470](src/app.rs#L1439-L1470), [src/app.rs:1548-1713](src/app.rs#L1548-L1713), [src/app.rs:2588-2692](src/app.rs#L2588-L2692), [src/app.rs:6841-6877](src/app.rs#L6841-L6877):
  - `spin_h`/`spin_s` get stuck on dark/low-saturation colors due to 8-bit RGB round-trip quantization; dragging `H` to `360°` snaps back to `0°`; picker spinbuttons don't return focus to the canvas on Enter.
  - On black (`V == 0`), `make_picker_track` ignores `sat_adj`, drawing gray `V`/black `S` gradients that disagree with the actual color produced when raising `V`.
  - `sv_on_hue_plane_for_rgb` clamps negative non-orthogonal barycentric weights independently rather than re-projecting onto the boundary ray.
  - `hex_entry` counts hex digits across the whole input string instead of the parsed token (`#ff0000aa extra` drops alpha; `#ff0000 ab` clobbers alpha), never commits/reverts on focus-out, and resets `picker_hue` on grayscale.
  - `make_fg_bg_selector` clips the bottom 2 px of the primary square (`18 + 26 = 44 > 42`), omits transparency checkerboard (as do palette swatches), resets `picker_hue` on right-clicking grays, and drops rapid double-clicks; palette swatches also don't support keyboard activation (`Enter`/`Space`).
- [ ] **Palette file import/export** — [src/app.rs:2151-2252](src/app.rs#L2151-L2252): `import_palette_file` reads unbounded files synchronously on the UI thread and only `eprintln!`s read errors; `export_palette_file` appends `.hex` after the dialog closes, bypassing overwrite confirmation.

### Files, ORA, Updater & Packaging

- [ ] **`Save As` ignores selected filter and bypasses overwrite confirmation** — [src/app.rs:5738-5790](src/app.rs#L5738-L5790). Leaving off an extension always appends `.png` even when `OpenRaster (*.ora)` or `JPEG (*.jpg)` is selected, silently overwriting any existing `<name>.png` without confirmation. Multi-layer docs saved as PNG/JPEG flatten silently and overwrite `doc.path`; WebP/BMP/GIF can be opened (animated GIFs silently drop frames > 0) but have no Save As filters.
- [ ] **OpenRaster (`.ora`) limitations** — [src/document/mod.rs:169-237](src/document/mod.rs#L169-L237), [src/document/mod.rs:452-491](src/document/mod.rs#L452-L491): `load_ora` always activates bottom layer `0`, ignores nested `<stack>` layer groups/offsets/visibility from Krita/GIMP/MyPaint, does not clamp `opacity` to `0.0..=1.0`, and `xml[start..].find('>')` breaks on unescaped `>` in attributes.
- [ ] **Updater hardening & UI bugs** — [src/updater.rs:101-192](src/updater.rs#L101-L192), [src/app.rs:8053-8198](src/app.rs#L8053-L8198):
  - No HTTP timeout, no download size limit, no SHA-256/signature verification, loose `ends_with("wooly-paint.exe")` archive match, and updates only swap the main binary (ignoring updated runtime DLLs/schemas/scripts).
  - `run_manual_update_check` reports `"You are already running the latest release."` even when a newer version exists without a matching platform asset (`Ok(None)`), prints lowercase `"you are on the latest update (v{version})"` using `remote_ver` instead of `packaged_version()`, lacks any concurrency guard or download progress indicator, and `"View release…"` still closes the `AdwAlertDialog`.
- [ ] **Startup & desktop launchers** — [src/app.rs:1069-1182](src/app.rs#L1069-L1182), [packaging/install-portable-menu.sh:32](packaging/install-portable-menu.sh#L32), [scripts/install-desktop-user.sh:51](scripts/install-desktop-user.sh#L51):
  - `libadwaita::init()` and `install_app_css()` run before `app.run()`, slowing secondary single-instance launches and panicking on `--help` or headless runs; `win_cell` isn't cleared on window destroy.
  - Both `.desktop` install scripts write unquoted `Exec=$BIN %F`, which breaks if the install directory contains spaces.
- [ ] **`canvas_resize_dialog` silently crops images wider/taller than 8192 px** — [src/app.rs:6006-6065](src/app.rs#L6006-L6065) clamps spinbuttons to `8192.0` on open; also omits `sync_window_title` when dimensions are unchanged after committing a floating selection.
- [ ] **No-op undo entries & spurious dirty flags** — [src/app.rs:3896](src/app.rs#L3896), [src/app.rs:4137-4183](src/app.rs#L4137-L4183), [src/app.rs:4383-4422](src/app.rs#L4383-L4422), [src/app.rs:4838-4946](src/app.rs#L4838-L4946) mark `modified = true` (and sometimes push no-op undo entries) on out-of-canvas clicks, empty-region cuts/erases/lifts, or deleting an uncommitted pasted float on a clean doc.

---

## 3. Performance & Memory Issues

- [ ] **Synchronous PNG encode + decode round-trip on the UI thread when pasting** — [src/app.rs:5196-5201](src/app.rs#L5196-L5201): `texture.save_to_png_bytes()` → `image::load_from_memory(...)` freezes the UI on large clipboards and adds lossy premul→straight→premul rounding (use `gdk::TextureDownloader` directly).
- [ ] **Full `FloatingSelection` pixel buffer cloned on every Move click** — [src/app.rs:4321](src/app.rs#L4321) (`st.floating.clone()` clones up to tens/hundreds of MB just to inspect geometry fields).
- [ ] **Full-layer undo clones in `commit_floating` and `Fill`** — [src/app.rs:3669](src/app.rs#L3669), [src/app.rs:4200-4212](src/app.rs#L4200-L4212) (`Fill` clones the entire layer even before validating bounds/clip/same-color and discards the tight `DirtyRect` returned by `flood_fill`).
- [ ] **Off-canvas floating rasterization** — [src/app.rs:979-1042](src/app.rs#L979-L1042) does not intersect with document bounds, allocating up to ~512 MB peak RAM for an 8000×8000 partially off-canvas transform.
- [ ] **Unculled `Selection::Region` outline redraw & main-thread `MagicSelect`** — [src/app.rs:3622-3631](src/app.rs#L3622-L3631), [src/app.rs:4296-4306](src/app.rs#L4296-L4306); also per-segment dash resets render 1 px diagonal magic-select edges solid white at `zoom < 6.0`.
- [ ] **Synchronous `settings.json` write per opened file & `Eyedropper` pre-bounds composite** — [src/app.rs:5526](src/app.rs#L5526) calls `record_recent_open` inside the multi-file open loop; `Eyedropper` ([src/app.rs:4257-4266](src/app.rs#L4257-L4266)) composites the full canvas before checking bounds.

---

## 4. Low-Severity & Polish Glitches

- [ ] **Transparency checker scales in document space** ([src/app.rs:3463-3473](src/app.rs#L3463-L3473)) — moiré at low zoom and huge 256 px squares at `32×`.
- [ ] **Two-step undo for Move** ([src/app.rs:4383](src/app.rs#L4383), [src/app.rs:3697](src/app.rs#L3697)) — undoing a moved selection takes two `Ctrl+Z`s, leaving an intermediate hole.
- [ ] **No guard/warning when painting on a hidden or 0%-opacity layer** ([src/app.rs:4086-4220](src/app.rs#L4086-L4220)).
- [ ] **Layers `Revealer` uses `SlideRight` on a right-docked sidebar** and `toggle_layers` is a plain `Button` instead of `ToggleButton` ([src/app.rs:7386-7391](src/app.rs#L7386-L7391)).
- [ ] **Keyboard tab switches don't blur editable focus** ([src/app.rs:246-285](src/app.rs#L246-L285) vs [src/app.rs:7530-7534](src/app.rs#L7530-L7534)); `new_document_dialog` doesn't reuse a pristine initial `Untitled` tab ([src/app.rs:5954](src/app.rs#L5954)).
- [ ] **Dialogs (`New`, `Resize`, `Paste oversize`, `Keybinds`)** lack Escape-to-cancel / Enter-to-confirm and don't call `spin.update()` before reading spinbutton values ([src/app.rs:5906-6065](src/app.rs#L5906-L6065)).
- [ ] **Shortcuts match `keyval` instead of physical keycode** ([src/app.rs:7666-7901](src/app.rs#L7666-L7901)) — single-key tool shortcuts break on non-Latin keyboard layouts.
- [ ] **`zoom_step` doesn't clear `active_tab_needs_fit`** ([src/app.rs:2769-2784](src/app.rs#L2769-L2784)).
- [ ] **`tool_cursors.rs` panics if cursor theme lacks `"default"`** ([src/tool_cursors.rs:71](src/tool_cursors.rs#L71)).
- [ ] **Asymmetric `[` / `]` brush-size steps at `10` and `32`** ([src/app.rs:7883-7897](src/app.rs#L7883-L7897)).
- [ ] **`DropTarget` only covers `drawing_area`** ([src/app.rs:7418](src/app.rs#L7418)).
- [ ] **`file_dialog_initial_folder` doesn't verify directory existence** ([src/app.rs:2092-2121](src/app.rs#L2092-L2121)).
- [ ] **Hardcoded `dd.set_selected(10)` instead of `ToolKind::Move.dropdown_index()`** ([src/app.rs:5045](src/app.rs#L5045), [src/app.rs:5073](src/app.rs#L5073)).
- [ ] **`premul_rgba_to_cairo_argb32` assumes little-endian BGRA** ([src/document/composite.rs:411-448](src/document/composite.rs#L411-L448)).

---

## 5. Potential Missing Features (Prioritized)

### Tier 1 — High-Impact Core Painting Essentials

- [ ] **Undoable layer & canvas geometry operations**: Record layer add/delete/merge/reorder/opacity/blend/visibility and canvas resize/flip/rotate in `History` instead of wiping the undo stack.
- [ ] **Live brush size cursor ring on canvas**: Draw a thin screen-space circle/square preview matching `brush_size * zoom` under the pointer for Brush, Pixel, and Eraser.
- [ ] **Constraint modifiers (`Shift` / `Alt` / `Space`)**:
  - `Space` hold for temporary Hand panning without switching tools.
  - `Shift`-click straight brush/pixel/eraser lines from the last point.
  - `Shift` constraint for 1:1 squares/circles (`Rect`/`Ellipse`/`SelectRect`), 15°/45° snapping (`Line` & floating Rotate), and aspect-ratio-locked corner scaling (`Move`).
- [ ] **Status bar / HUD**: Show live zoom percentage (plus a `100%` / `Ctrl+1` actual-size button), cursor document `(x, y)` coordinates, active selection/shape `W×H` dimensions, and pixel-grid state.
- [ ] **Wire up `Edit` & `View` menus with accelerator hints**: Expose the already-registered `win.undo`/`redo`/`cut`/`copy`/`paste`/`zoom_*` actions (plus Select All, Deselect, Delete, Crop to Selection, Zoom 100%, Toggle Layers) and register GTK accelerators so shortcuts are discoverable.

### Tier 2 — Layers, Selection & Transform Workflow

- [ ] **Layer management essentials**: Layer **rename**, **duplicate**, **flatten / merge visible**, **layer thumbnails**, **drag-and-drop reordering**, **alpha lock / layer lock**, and standard blend modes beyond Normal/Multiply/Add (`Screen`, `Overlay`, `Darken`, `Lighten`, `Soft Light`, `Difference`).
- [ ] **Richer selection tools**: **Lasso / Freehand** and **Elliptical** selection, **Add (`Shift`) / Subtract (`Alt`)** selection modifiers, **Invert selection (`Ctrl+Shift+I`)**, **Crop to selection**, and **Copy Merged (`Ctrl+Shift+C`)** / **Paste as New Layer**.
- [ ] **Image Scale (Resample) & improved Canvas Resize**: Separate **Image Scale** (nearest-neighbor for pixel art + Lanczos/bilinear + aspect-ratio lock) from **Canvas Resize**, and add a **3×3 anchor grid** + background fill choice (transparent / white / BG color) to Canvas Resize and New Document.
- [ ] **Additional tools**: **Text tool**, **Gradient tool**, live click-and-drag **Eyedropper** (with active-layer vs merged-canvas toggle), and **Canvas Rotate 90° CCW / 180°**.

### Tier 3 — File I/O, Palettes & Ergonomics

- [ ] **Export & format polish**: Export filters for **WebP / BMP / GIF**, **JPEG/WebP quality slider**, multi-layer flatten warning when saving to non-ORA formats, recording `Save As` files in `Recent Files` (plus **"Clear Recent Files"**), and crash auto-recovery / optional session restore.
- [ ] **Color & Palette QoL**: Real **`.pal` (JASC-PAL)** and **`.gpl` (GIMP)** / **`.ase`** palette import/export, direct swatch delete/reorder in the sidebar, swap FG/BG (`X`) & reset Black/White (`D`) shortcuts, and per-slot preserved hue/saturation.
- [ ] **Tablet & multi-tab QoL**: Stylus pressure sensitivity (`gdk::DeviceTool` / `AxisUse::Pressure`) for brush size/opacity, **Duplicate Tab** / **Close Tabs to the Right** / **Reopen Closed Tab (`Ctrl+Shift+T`)**, `Ctrl+Q` quit, and a Settings toggle for launch update checks.
