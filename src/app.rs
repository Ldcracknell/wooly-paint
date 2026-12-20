use crate::document::{
    composite_layers_from_below_into, composite_layers_from_below_region_into,
    composite_layers_into, premul_rgba_to_cairo_argb32, premul_rgba_to_cairo_argb32_region,
    premul_to_straight_rgba, straight_to_premul, BlendMode, Document,
};
use crate::palette::{self, PaletteBook};
use crate::selection::region_mask_outline_segments;
use crate::state::{AppState, ColorSlot, FloatingDrag, FloatingSelection, Selection};
use crate::tool_cursors;
use crate::tools::{
    clear_rect, clear_region_masked_rect, copy_rect, copy_region_masked, draw_ellipse,
    draw_line_capsule, draw_rect_outline, ellipse_outline_segment_count, flood_fill,
    flood_select_mask, paste_rect, region_tight_bbox_or_hint, sample_composite_premul,
    stamp_circle_cached, stamp_square, stroke_line_spaced_cached, stroke_line_square,
    stroke_quadratic_spaced_cached, ToolKind,
};
use gtk::gdk;
use gtk::gdk::prelude::ToplevelExt;
use gtk::gio;
#[allow(deprecated)]
use gtk::gio::prelude::ApplicationExt as GioApplicationExt;
use gtk::glib;
use gtk::glib::prelude::Cast;
use gtk::glib::ControlFlow;
use gtk::prelude::DrawingAreaExtManual;
use gtk::prelude::EditableExt;
use gtk::prelude::EventControllerExt;
use gtk::prelude::GestureDragExt;
use gtk::prelude::GestureSingleExt;
use gtk::prelude::ListItemExt;
use gtk::prelude::MenuModelExt;
use gtk::prelude::PopoverExt;
use gtk::prelude::ToggleButtonExt;
use gtk::prelude::WidgetExt;
use gtk::prelude::WidgetExtManual;
use libadwaita::prelude::*;
use libadwaita::{Application, ColorScheme};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

type SharedState = Rc<RefCell<AppState>>;
type CanvasCell = Rc<RefCell<Option<gtk::DrawingArea>>>;
type LayersCell = Rc<RefCell<Option<gtk::ListBox>>>;
type CloseDoneCallback = Rc<dyn Fn(bool)>;

#[derive(Clone)]
struct TabChrome {
    window_title: libadwaita::WindowTitle,
    tab_view: libadwaita::TabView,
    pages: Rc<RefCell<HashMap<u64, libadwaita::TabPage>>>,
    suppress_select_sync: Rc<Cell<bool>>,
    pending_close_tabs: Rc<RefCell<HashSet<u64>>>,
    close_page_completions: Rc<RefCell<HashMap<u64, CloseDoneCallback>>>,
    context_menu_page: Rc<RefCell<Option<libadwaita::TabPage>>>,
    cancel_canvas_input: Rc<RefCell<Option<Rc<dyn Fn()>>>>,
    layers_refreshing: Rc<Cell<bool>>,
}

type WindowTitleCell = Rc<RefCell<Option<TabChrome>>>;
type PickerUiRefresh = Rc<RefCell<Option<Rc<dyn Fn()>>>>;

fn picker_refresh_call(pr: &PickerUiRefresh) {
    if let Some(f) = pr.borrow().as_ref() {
        f();
    }
}
type ColorPreviewDaCell = Rc<RefCell<Option<gtk::DrawingArea>>>;
type ToolDdCell = Rc<RefCell<Option<gtk::DropDown>>>;

/// Run `work` on a worker thread and invoke `on_done` on the GTK main loop with zero polling/busy-wait.
fn spawn_background_task<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
    on_done: impl FnOnce(T) + 'static,
) {
    static NEXT_TASK_ID: AtomicU64 = AtomicU64::new(1);
    thread_local! {
        static CALLBACKS: RefCell<HashMap<u64, Box<dyn FnOnce(Box<dyn std::any::Any>)>>> =
            RefCell::new(HashMap::new());
    }
    let id = NEXT_TASK_ID.fetch_add(1, Ordering::Relaxed);
    CALLBACKS.with(|map| {
        map.borrow_mut().insert(
            id,
            Box::new(move |val: Box<dyn std::any::Any>| {
                if let Ok(typed) = val.downcast::<T>() {
                    on_done(*typed);
                }
            }),
        );
    });
    std::thread::spawn(move || {
        let result = work();
        glib::MainContext::default().invoke(move || {
            let cb = CALLBACKS.with(|map| map.borrow_mut().remove(&id));
            if let Some(cb) = cb {
                cb(Box::new(result));
            }
        });
    });
}

/// Place `new_tab_btn` inside a `GtkOverlay` over `tab_bar`, positioned directly after the
/// rightmost visible `tabboxchild` on every layout/animation frame. This tracks tab closes
/// smoothly even while `AdwTabBox` keeps `resize-frozen` end-padding until pointer leave.
fn wrap_tab_bar_with_new_tab_button(
    tab_bar: &libadwaita::TabBar,
    new_tab_btn: &gtk::Button,
) -> gtk::Widget {
    fn find_unpinned_tab_strip(widget: &gtk::Widget) -> Option<(gtk::ScrolledWindow, gtk::Widget)> {
        if let Ok(sw) = widget.clone().downcast::<gtk::ScrolledWindow>() {
            if !sw.has_css_class("pinned") {
                let tabbox = sw.child()?;
                return Some((sw, tabbox));
            }
        }
        let mut child = widget.first_child();
        while let Some(c) = child {
            if let Some(found) = find_unpinned_tab_strip(&c) {
                return Some(found);
            }
            child = c.next_sibling();
        }
        None
    }

    let Some((sw, tabbox)) = find_unpinned_tab_strip(tab_bar.upcast_ref()) else {
        tab_bar.set_end_action_widget(Some(new_tab_btn));
        return tab_bar.clone().upcast();
    };

    sw.set_margin_end(40);
    let overlay = gtk::Overlay::new();
    overlay.set_child(Some(tab_bar));
    overlay.add_overlay(new_tab_btn);

    let btn_c = new_tab_btn.clone();
    overlay.connect_get_child_position(move |ov, widget| {
        if widget != btn_c.upcast_ref::<gtk::Widget>() {
            return None;
        }
        let ov_w = ov.width();
        let ov_h = ov.height();
        if ov_w <= 0 || ov_h <= 0 {
            return None;
        }
        let (_, nat_w, _, _) = widget.measure(gtk::Orientation::Horizontal, -1);
        let (_, nat_h, _, _) = widget.measure(gtk::Orientation::Vertical, -1);
        let btn_w = nat_w.max(30).min(ov_w);
        let btn_h = nat_h.max(30).min(ov_h);
        let sw_right = sw
            .compute_bounds(ov)
            .map(|r| r.x() + r.width())
            .unwrap_or((ov_w - btn_w) as f32);

        let mut max_right = 0.0f32;
        let mut child = tabbox.first_child();
        while let Some(c) = child {
            if c.css_name() == "tabboxchild" && c.is_visible() {
                if let Some(r) = c.compute_bounds(ov) {
                    if r.width() > 0.5 {
                        max_right = max_right.max(r.x() + r.width());
                    }
                }
            }
            child = c.next_sibling();
        }

        let max_x = (ov_w - btn_w - 3).max(0);
        let x = (max_right.min(sw_right).round() as i32 + 3).clamp(0, max_x);
        let y = ((ov_h - btn_h) / 2).max(0);
        Some(gdk::Rectangle::new(x, y, btn_w, btn_h))
    });

    overlay.upcast()
}

fn find_tab_id_for_page(
    pages: &HashMap<u64, libadwaita::TabPage>,
    target: &libadwaita::TabPage,
) -> Option<u64> {
    pages
        .iter()
        .find(|(_, page)| *page == target)
        .map(|(&id, _)| id)
}

fn cancel_active_canvas_input(title_cell: &WindowTitleCell) {
    let cb = title_cell
        .borrow()
        .as_ref()
        .and_then(|c| c.cancel_canvas_input.borrow().clone());
    if let Some(f) = cb {
        f();
    }
}

fn sync_window_title(state: &SharedState, title_cell: &WindowTitleCell) {
    let Some(chrome) = title_cell.borrow().clone() else {
        return;
    };
    let (subtitle, active_title, active_tooltip, active_page) = {
        let st = state.borrow();
        let id = st.active_tab_id;
        let name = st.tab_display_base_name(id);
        let dot = if st.modified { " •" } else { "" };
        let subtitle = format!("{name}{dot}  —  {}×{}", st.doc.width, st.doc.height);
        let title = st.tab_title(id);
        let tooltip = st.tab_tooltip(id);
        let page = chrome.pages.borrow().get(&id).cloned();
        (subtitle, title, tooltip, page)
    };
    chrome.window_title.set_subtitle(&subtitle);
    if let Some(page) = active_page {
        page.set_title(&active_title);
        page.set_tooltip(&active_tooltip);
    }
}

fn sync_all_tab_chrome(state: &SharedState, title_cell: &WindowTitleCell) {
    let Some(chrome) = title_cell.borrow().clone() else {
        return;
    };
    let (subtitle, updates) = {
        let st = state.borrow();
        let id = st.active_tab_id;
        let name = st.tab_display_base_name(id);
        let dot = if st.modified { " •" } else { "" };
        let subtitle = format!("{name}{dot}  —  {}×{}", st.doc.width, st.doc.height);
        let pages = chrome.pages.borrow();
        let updates: Vec<(libadwaita::TabPage, String, String)> = pages
            .iter()
            .map(|(&tab_id, page)| (page.clone(), st.tab_title(tab_id), st.tab_tooltip(tab_id)))
            .collect();
        (subtitle, updates)
    };
    chrome.window_title.set_subtitle(&subtitle);
    for (page, title, tooltip) in updates {
        page.set_title(&title);
        page.set_tooltip(&tooltip);
    }
}

fn select_tab_by_id(
    target_id: u64,
    state: &SharedState,
    layers_cell: &LayersCell,
    canvas_cell: &CanvasCell,
    title_cell: &WindowTitleCell,
) {
    let Some(chrome) = title_cell.borrow().clone() else {
        return;
    };
    let (already_active, target_exists, page) = {
        let st = state.borrow();
        let page = chrome.pages.borrow().get(&target_id).cloned();
        (
            st.active_tab_id == target_id,
            st.tab_index(target_id).is_some(),
            page,
        )
    };
    if !target_exists {
        return;
    }
    if !already_active {
        cancel_active_canvas_input(title_cell);
        state.borrow_mut().switch_to_tab(target_id);
    }
    if let Some(page) = page {
        if chrome.tab_view.selected_page().as_ref() != Some(&page) {
            let prev = chrome.suppress_select_sync.replace(true);
            chrome.tab_view.set_selected_page(&page);
            chrome.suppress_select_sync.set(prev);
        }
    }
    if state.borrow().active_tab_needs_fit {
        zoom_to_fit(state, canvas_cell);
    }
    sync_all_tab_chrome(state, title_cell);
    refresh_layers_list(state, layers_cell, canvas_cell, title_cell);
    queue_canvas(canvas_cell);
}

fn select_relative_tab(
    delta: isize,
    state: &SharedState,
    layers_cell: &LayersCell,
    canvas_cell: &CanvasCell,
    title_cell: &WindowTitleCell,
) {
    let target_id = {
        let st = state.borrow();
        let count = st.tab_count();
        if count <= 1 {
            return;
        }
        let cur = st.active_tab_index() as isize;
        let next = (cur + delta).rem_euclid(count as isize) as usize;
        st.tabs[next].id
    };
    select_tab_by_id(target_id, state, layers_cell, canvas_cell, title_cell);
}

fn select_tab_by_index(
    index: usize,
    state: &SharedState,
    layers_cell: &LayersCell,
    canvas_cell: &CanvasCell,
    title_cell: &WindowTitleCell,
) {
    let target_id = state.borrow().tabs.get(index).map(|t| t.id);
    if let Some(id) = target_id {
        select_tab_by_id(id, state, layers_cell, canvas_cell, title_cell);
    }
}

fn create_tab_ui(
    doc: Document,
    modified: bool,
    pristine_initial: bool,
    activate: bool,
    state: &SharedState,
    layers_cell: &LayersCell,
    canvas_cell: &CanvasCell,
    title_cell: &WindowTitleCell,
) -> u64 {
    if activate {
        cancel_active_canvas_input(title_cell);
    }
    let new_id = state
        .borrow_mut()
        .add_tab(doc, modified, pristine_initial, activate);
    if let Some(chrome) = title_cell.borrow().clone() {
        let placeholder = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        placeholder.set_hexpand(false);
        placeholder.set_vexpand(false);
        let prev = chrome.suppress_select_sync.replace(true);
        let page = chrome.tab_view.append(&placeholder);
        chrome.pages.borrow_mut().insert(new_id, page.clone());
        if activate {
            chrome.tab_view.set_selected_page(&page);
        }
        chrome.suppress_select_sync.set(prev);
    }
    if activate {
        zoom_to_fit(state, canvas_cell);
        refresh_layers_list(state, layers_cell, canvas_cell, title_cell);
        queue_canvas(canvas_cell);
    }
    sync_all_tab_chrome(state, title_cell);
    new_id
}

fn finalize_close_tab(
    tab_id: u64,
    page: &libadwaita::TabPage,
    state: &SharedState,
    layers_cell: &LayersCell,
    canvas_cell: &CanvasCell,
    title_cell: &WindowTitleCell,
) {
    let Some(chrome) = title_cell.borrow().clone() else {
        return;
    };
    let is_last = state.borrow().tab_count() <= 1;
    if is_last {
        cancel_active_canvas_input(title_cell);
        state.borrow_mut().reset_active_tab_to_pristine_untitled();
        {
            let mut ctx = chrome.context_menu_page.borrow_mut();
            if ctx.as_ref() == Some(page) {
                *ctx = None;
            }
        }
        let prev = chrome.suppress_select_sync.replace(true);
        chrome.tab_view.close_page_finish(page, false);
        chrome.suppress_select_sync.set(prev);
        zoom_to_fit(state, canvas_cell);
        refresh_layers_list(state, layers_cell, canvas_cell, title_cell);
        sync_all_tab_chrome(state, title_cell);
        queue_canvas(canvas_cell);
        return;
    }

    let was_active = state.borrow().active_tab_id == tab_id;
    if was_active {
        cancel_active_canvas_input(title_cell);
    }
    {
        let mut ctx = chrome.context_menu_page.borrow_mut();
        if ctx.as_ref() == Some(page) {
            *ctx = None;
        }
    }
    let adw_selected_id = {
        let prev = chrome.suppress_select_sync.replace(true);
        chrome.tab_view.close_page_finish(page, true);
        let selected = chrome
            .tab_view
            .selected_page()
            .and_then(|p| find_tab_id_for_page(&chrome.pages.borrow(), &p));
        chrome.suppress_select_sync.set(prev);
        selected
    };
    chrome.pages.borrow_mut().remove(&tab_id);
    let next_id = state.borrow_mut().close_tab(tab_id, adw_selected_id);
    if let Some(next_id) = next_id {
        let next_page = chrome.pages.borrow().get(&next_id).cloned();
        if let Some(next_page) = next_page {
            if chrome.tab_view.selected_page().as_ref() != Some(&next_page) {
                let prev = chrome.suppress_select_sync.replace(true);
                chrome.tab_view.set_selected_page(&next_page);
                chrome.suppress_select_sync.set(prev);
            }
        }
    }
    if was_active {
        if state.borrow().active_tab_needs_fit {
            zoom_to_fit(state, canvas_cell);
        }
        refresh_layers_list(state, layers_cell, canvas_cell, title_cell);
        queue_canvas(canvas_cell);
    }
    sync_all_tab_chrome(state, title_cell);
}

fn request_close_tab_page(
    window: &libadwaita::ApplicationWindow,
    page: &libadwaita::TabPage,
    state: &SharedState,
    layers_cell: &LayersCell,
    canvas_cell: &CanvasCell,
    title_cell: &WindowTitleCell,
    on_done: Option<CloseDoneCallback>,
) {
    let Some(chrome) = title_cell.borrow().clone() else {
        if let Some(cb) = on_done {
            cb(false);
        }
        return;
    };
    let tab_id = find_tab_id_for_page(&chrome.pages.borrow(), page);
    let Some(tab_id) = tab_id else {
        let prev = chrome.suppress_select_sync.replace(true);
        chrome.tab_view.close_page_finish(page, false);
        chrome.suppress_select_sync.set(prev);
        if let Some(cb) = on_done {
            cb(false);
        }
        return;
    };
    let (single_blank, is_modified, display_name) = {
        let st = state.borrow();
        let single_blank = st.tab_count() == 1 && st.is_blank_untitled_tab(tab_id);
        let modified = st.tab_modified(tab_id).unwrap_or(false);
        let name = st.tab_display_base_name(tab_id);
        (single_blank, modified, name)
    };
    if single_blank {
        let prev = chrome.suppress_select_sync.replace(true);
        chrome.tab_view.close_page_finish(page, false);
        chrome.suppress_select_sync.set(prev);
        if let Some(cb) = on_done {
            cb(false);
        }
        return;
    }
    if !is_modified {
        finalize_close_tab(tab_id, page, state, layers_cell, canvas_cell, title_cell);
        if let Some(cb) = on_done {
            cb(true);
        }
        return;
    }
    if !chrome.pending_close_tabs.borrow_mut().insert(tab_id) {
        return;
    }
    select_tab_by_id(tab_id, state, layers_cell, canvas_cell, title_cell);
    let dlg = libadwaita::AlertDialog::new(
        Some(&format!("Save changes to \"{display_name}\" before closing?")),
        Some("If you don't save, your changes will be lost."),
    );
    dlg.add_responses(&[
        ("cancel", "Cancel"),
        ("discard", "Close without saving"),
        ("save", "Save and close"),
    ]);
    dlg.set_close_response("cancel");
    dlg.set_default_response(Some("cancel"));
    dlg.set_response_appearance("discard", libadwaita::ResponseAppearance::Destructive);
    dlg.set_response_appearance("save", libadwaita::ResponseAppearance::Suggested);

    let win_parent = window.clone();
    let win = window.clone();
    let page_c = page.clone();
    let st = state.clone();
    let lc = layers_cell.clone();
    let cv = canvas_cell.clone();
    let tc = title_cell.clone();
    let chrome_c = chrome.clone();
    dlg.choose(
        Some(&win_parent),
        None::<&gio::Cancellable>,
        move |response| match response.as_str() {
            "save" => {
                let st_done = st.clone();
                let lc_done = lc.clone();
                let cv_done = cv.clone();
                let tc_done = tc.clone();
                let page_done = page_c.clone();
                let chrome_done = chrome_c.clone();
                let on_done_c = on_done.clone();
                save_tab(
                    &win,
                    tab_id,
                    &st,
                    &cv,
                    &tc,
                    Some(Rc::new(move |ok| {
                        chrome_done.pending_close_tabs.borrow_mut().remove(&tab_id);
                        if ok {
                            finalize_close_tab(
                                tab_id,
                                &page_done,
                                &st_done,
                                &lc_done,
                                &cv_done,
                                &tc_done,
                            );
                            if let Some(cb) = &on_done_c {
                                cb(true);
                            }
                        } else {
                            let prev = chrome_done.suppress_select_sync.replace(true);
                            chrome_done.tab_view.close_page_finish(&page_done, false);
                            chrome_done.suppress_select_sync.set(prev);
                            if let Some(cb) = &on_done_c {
                                cb(false);
                            }
                        }
                    })),
                );
            }
            "discard" => {
                chrome_c.pending_close_tabs.borrow_mut().remove(&tab_id);
                finalize_close_tab(tab_id, &page_c, &st, &lc, &cv, &tc);
                if let Some(cb) = on_done {
                    cb(true);
                }
            }
            _ => {
                chrome_c.pending_close_tabs.borrow_mut().remove(&tab_id);
                let prev = chrome_c.suppress_select_sync.replace(true);
                chrome_c.tab_view.close_page_finish(&page_c, false);
                chrome_c.suppress_select_sync.set(prev);
                if let Some(cb) = on_done {
                    cb(false);
                }
            }
        },
    );
}

fn close_active_tab(title_cell: &WindowTitleCell) {
    let target = title_cell
        .borrow()
        .as_ref()
        .and_then(|c| c.tab_view.selected_page().map(|p| (c.tab_view.clone(), p)));
    if let Some((tab_view, page)) = target {
        tab_view.close_page(&page);
    }
}

fn close_tabs_sequentially(
    queue: Rc<RefCell<VecDeque<u64>>>,
    window: libadwaita::ApplicationWindow,
    state: SharedState,
    layers_cell: LayersCell,
    canvas_cell: CanvasCell,
    title_cell: WindowTitleCell,
) {
    let Some(next_id) = queue.borrow_mut().pop_front() else {
        return;
    };
    let Some(chrome) = title_cell.borrow().clone() else {
        return;
    };
    if chrome.pending_close_tabs.borrow().contains(&next_id) {
        return;
    }
    let page = chrome.pages.borrow().get(&next_id).cloned();
    let Some(page) = page else {
        close_tabs_sequentially(queue, window, state, layers_cell, canvas_cell, title_cell);
        return;
    };
    let queue_c = queue.clone();
    let win_c = window.clone();
    let st_c = state.clone();
    let lc_c = layers_cell.clone();
    let cv_c = canvas_cell.clone();
    let tc_c = title_cell.clone();
    chrome.close_page_completions.borrow_mut().insert(
        next_id,
        Rc::new(move |closed| {
            if closed {
                close_tabs_sequentially(
                    queue_c.clone(),
                    win_c.clone(),
                    st_c.clone(),
                    lc_c.clone(),
                    cv_c.clone(),
                    tc_c.clone(),
                );
            }
        }),
    );
    chrome.tab_view.close_page(&page);
}

/// Screen-space size for floating handles (corners / edges / rotate knob), in pixels.
const FLOAT_HANDLE_PX: f64 = 7.0;
/// Rotation handle sits this many screen pixels beyond the top edge.
const FLOAT_ROT_OFFSET_PX: f64 = 22.0;

fn floating_image_to_doc_matrix(f: &FloatingSelection) -> gtk::cairo::Matrix {
    let fw = f.w.max(1) as f64;
    let fh = f.h.max(1) as f64;
    let cx = f.x + fw * 0.5;
    let cy = f.y + fh * 0.5;
    let sx = f.scale_x * if f.flip_h { -1.0 } else { 1.0 };
    let sy = f.scale_y * if f.flip_v { -1.0 } else { 1.0 };
    let mut m = gtk::cairo::Matrix::identity();
    m.translate(cx, cy);
    m.rotate(f.angle_deg.to_radians());
    m.scale(sx, sy);
    m.translate(-fw * 0.5, -fh * 0.5);
    m
}

fn floating_quad_doc(f: &FloatingSelection) -> [(f64, f64); 4] {
    let m = floating_image_to_doc_matrix(f);
    let fw = f.w.max(1) as f64;
    let fh = f.h.max(1) as f64;
    [(0.0, 0.0), (fw, 0.0), (fw, fh), (0.0, fh)].map(|(px, py)| m.transform_point(px, py))
}

fn doc_point_in_floating(doc_x: f64, doc_y: f64, f: &FloatingSelection) -> bool {
    if f.scale_x <= 0.0 || f.scale_y <= 0.0 {
        return false;
    }
    let m = floating_image_to_doc_matrix(f);
    let inv = match m.try_invert() {
        Ok(i) => i,
        Err(_) => return false,
    };
    let (lx, ly) = inv.transform_point(doc_x, doc_y);
    lx >= -1e-3 && ly >= -1e-3 && lx <= f.w as f64 + 1e-3 && ly <= f.h as f64 + 1e-3
}

fn floating_transform_center(f: &FloatingSelection) -> (f64, f64) {
    let fw = f.w.max(1) as f64;
    let fh = f.h.max(1) as f64;
    (f.x + fw * 0.5, f.y + fh * 0.5)
}

fn corner_local(i: u8, w: f64, h: f64) -> (f64, f64) {
    match i % 4 {
        0 => (0.0, 0.0),
        1 => (w, 0.0),
        2 => (w, h),
        _ => (0.0, h),
    }
}

/// Opposite edge's midpoint (local) used as fixed anchor when dragging edge `e`.
fn edge_anchor_local_for_resize(edge: u8, fw: f64, fh: f64) -> (f64, f64) {
    match edge % 4 {
        0 => (fw * 0.5, fh),
        1 => (0.0, fh * 0.5),
        2 => (fw * 0.5, 0.0),
        _ => (fw, fh * 0.5),
    }
}

fn rot_dist(angle_deg: f64, vx: f64, vy: f64) -> (f64, f64) {
    let mut mm = gtk::cairo::Matrix::identity();
    mm.rotate(angle_deg.to_radians());
    mm.transform_distance(vx, vy)
}

fn rot_dist_inv(angle_deg: f64, vx: f64, vy: f64) -> (f64, f64) {
    let mut mm = gtk::cairo::Matrix::identity();
    mm.rotate(-angle_deg.to_radians());
    mm.transform_distance(vx, vy)
}

fn dist_point(a: (f64, f64), b: (f64, f64)) -> f64 {
    let dx = a.0 - b.0;
    let dy = a.1 - b.1;
    (dx * dx + dy * dy).sqrt()
}

fn dist_seg(p: (f64, f64), a: (f64, f64), b: (f64, f64)) -> f64 {
    let (px, py) = p;
    let (ax, ay) = a;
    let (bx, by) = b;
    let abx = bx - ax;
    let aby = by - ay;
    let apx = px - ax;
    let apy = py - ay;
    let ab2 = abx * abx + aby * aby;
    if ab2 < 1e-18 {
        return dist_point(p, a);
    }
    let t = ((apx * abx + apy * aby) / ab2).clamp(0.0, 1.0);
    let qx = ax + t * abx;
    let qy = ay + t * aby;
    dist_point(p, (qx, qy))
}

fn floating_handle_radius_doc(zoom: f64) -> f64 {
    (FLOAT_HANDLE_PX / zoom.max(0.001)).max(1.0)
}

fn floating_rotate_handle_doc(f: &FloatingSelection, zoom: f64) -> (f64, f64) {
    let m = floating_image_to_doc_matrix(f);
    let fw = f.w.max(1) as f64;
    let top_mid = m.transform_point(fw * 0.5, 0.0);
    let c = floating_transform_center(f);
    let offset_doc = FLOAT_ROT_OFFSET_PX / zoom.max(0.001);
    let vx = top_mid.0 - c.0;
    let vy = top_mid.1 - c.1;
    let len = (vx * vx + vy * vy).sqrt();
    if len < 1e-6 {
        return (top_mid.0, top_mid.1 - offset_doc);
    }
    let ux = vx / len;
    let uy = vy / len;
    (
        top_mid.0 + ux * offset_doc,
        top_mid.1 + uy * offset_doc,
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FloatPress {
    Outside,
    Rotate,
    Corner(u8),
    Edge(u8),
    Body,
}

fn float_press_at(doc_x: f64, doc_y: f64, zoom: f64, f: &FloatingSelection) -> FloatPress {
    let r = floating_handle_radius_doc(zoom);
    let hr = floating_rotate_handle_doc(f, zoom);
    if dist_point((doc_x, doc_y), hr) <= r * 1.45 {
        return FloatPress::Rotate;
    }
    let fw = f.w.max(1) as f64;
    let fh = f.h.max(1) as f64;
    let m = floating_image_to_doc_matrix(f);
    for i in 0u8..4u8 {
        let (lx, ly) = corner_local(i, fw, fh);
        let p = m.transform_point(lx, ly);
        if dist_point((doc_x, doc_y), p) <= r {
            return FloatPress::Corner(i);
        }
    }
    for e in 0u8..4u8 {
        let (ax, ay) = corner_local(e, fw, fh);
        let (bx, by) = corner_local((e + 1) % 4, fw, fh);
        let pa = m.transform_point(ax, ay);
        let pb = m.transform_point(bx, by);
        if dist_seg((doc_x, doc_y), pa, pb) <= r {
            return FloatPress::Edge(e);
        }
    }
    if doc_point_in_floating(doc_x, doc_y, f) {
        FloatPress::Body
    } else {
        FloatPress::Outside
    }
}

fn apply_floating_resize_corner(
    f: &mut FloatingSelection,
    dragged_corner: u8,
    anchor_doc: (f64, f64),
    p_doc: (f64, f64),
) {
    let fw = f.w.max(1) as f64;
    let fh = f.h.max(1) as f64;
    let opp = (dragged_corner + 2) % 4;
    let (ax, ay) = corner_local(opp, fw, fh);
    let (dx, dy) = corner_local(dragged_corner, fw, fh);
    let ux_a = ax - fw * 0.5;
    let uy_a = ay - fh * 0.5;
    let ux_d = dx - fw * 0.5;
    let uy_d = dy - fh * 0.5;
    let dux = ux_d - ux_a;
    let duy = uy_d - uy_a;
    let mut fh_s = if f.flip_h { -1.0 } else { 1.0 };
    let mut fv_s = if f.flip_v { -1.0 } else { 1.0 };
    let vx = p_doc.0 - anchor_doc.0;
    let vy = p_doc.1 - anchor_doc.1;
    let (wx, wy) = rot_dist_inv(f.angle_deg, vx, vy);
    let eps = 1e-6;
    let mut sx = f.scale_x;
    let mut sy = f.scale_y;
    if dux.abs() > eps {
        let mut raw = wx / (fh_s * dux);
        if raw < 0.0 {
            f.flip_h = !f.flip_h;
            fh_s = -fh_s;
            raw = -raw;
        }
        sx = raw.clamp(0.02, 100.0);
    }
    if duy.abs() > eps {
        let mut raw = wy / (fv_s * duy);
        if raw < 0.0 {
            f.flip_v = !f.flip_v;
            fv_s = -fv_s;
            raw = -raw;
        }
        sy = raw.clamp(0.02, 100.0);
    }
    let sxu_x = sx * fh_s * ux_a;
    let sxu_y = sy * fv_s * uy_a;
    let (rx, ry) = rot_dist(f.angle_deg, sxu_x, sxu_y);
    let cx = anchor_doc.0 - rx;
    let cy = anchor_doc.1 - ry;
    f.x = cx - fw * 0.5;
    f.y = cy - fh * 0.5;
    f.scale_x = sx;
    f.scale_y = sy;
}

fn apply_floating_resize_edge(
    f: &mut FloatingSelection,
    edge: u8,
    anchor_doc: (f64, f64),
    p_doc: (f64, f64),
) {
    let fw = f.w.max(1) as f64;
    let fh = f.h.max(1) as f64;
    let mut fh_s = if f.flip_h { -1.0 } else { 1.0 };
    let mut fv_s = if f.flip_v { -1.0 } else { 1.0 };
    let vx = p_doc.0 - anchor_doc.0;
    let vy = p_doc.1 - anchor_doc.1;
    let (wx, wy) = rot_dist_inv(f.angle_deg, vx, vy);
    let eps = 1e-6;
    let mut sx = f.scale_x;
    let mut sy = f.scale_y;
    let (ux_a, uy_a) = match edge % 4 {
        0 => (0.0, fh * 0.5),
        1 => (-fw * 0.5, 0.0),
        2 => (0.0, -fh * 0.5),
        _ => (fw * 0.5, 0.0),
    };
    match edge % 4 {
        0 => {
            let mut raw = -wy / (fv_s * fh);
            if raw < 0.0 {
                f.flip_v = !f.flip_v;
                fv_s = -fv_s;
                raw = -raw;
            }
            sy = raw.clamp(0.02, 100.0);
        }
        1 => {
            if fw.abs() > eps {
                let mut raw = wx / (fh_s * fw);
                if raw < 0.0 {
                    f.flip_h = !f.flip_h;
                    fh_s = -fh_s;
                    raw = -raw;
                }
                sx = raw.clamp(0.02, 100.0);
            }
        }
        2 => {
            let mut raw = wy / (fv_s * fh);
            if raw < 0.0 {
                f.flip_v = !f.flip_v;
                fv_s = -fv_s;
                raw = -raw;
            }
            sy = raw.clamp(0.02, 100.0);
        }
        _ => {
            if fw.abs() > eps {
                let mut raw = wx / (fh_s * (-fw));
                if raw < 0.0 {
                    f.flip_h = !f.flip_h;
                    fh_s = -fh_s;
                    raw = -raw;
                }
                sx = raw.clamp(0.02, 100.0);
            }
        }
    }
    let sxu_x = sx * fh_s * ux_a;
    let sxu_y = sy * fv_s * uy_a;
    let (rx, ry) = rot_dist(f.angle_deg, sxu_x, sxu_y);
    let cx = anchor_doc.0 - rx;
    let cy = anchor_doc.1 - ry;
    f.x = cx - fw * 0.5;
    f.y = cy - fh * 0.5;
    f.scale_x = sx;
    f.scale_y = sy;
}

fn draw_floating_handles(cr: &gtk::cairo::Context, zoom: f64, f: &FloatingSelection) {
    let fw = f.w.max(1) as f64;
    let fh = f.h.max(1) as f64;
    let m = floating_image_to_doc_matrix(f);
    let hs = (4.5_f64 / zoom.max(0.001)).max(1.5);
    let draw_sq = |cr: &gtk::cairo::Context, cx: f64, cy: f64| {
        cr.rectangle(cx - hs, cy - hs, hs * 2.0, hs * 2.0);
        cr.set_source_rgba(1.0, 1.0, 1.0, 0.95);
        cr.fill_preserve().unwrap();
        cr.set_source_rgba(0.1, 0.1, 0.1, 0.95);
        cr.set_line_width(1.0 / zoom.max(0.001));
        cr.stroke().unwrap();
    };
    for i in 0u8..4u8 {
        let (lx, ly) = corner_local(i, fw, fh);
        let p = m.transform_point(lx, ly);
        draw_sq(cr, p.0, p.1);
    }
    for e in 0u8..4u8 {
        let (ax, ay) = corner_local(e, fw, fh);
        let (bx, by) = corner_local((e + 1) % 4, fw, fh);
        let pa = m.transform_point(ax, ay);
        let pb = m.transform_point(bx, by);
        let mx = (pa.0 + pb.0) * 0.5;
        let my = (pa.1 + pb.1) * 0.5;
        draw_sq(cr, mx, my);
    }
    let top_mid = m.transform_point(fw * 0.5, 0.0);
    let rh = floating_rotate_handle_doc(f, zoom);
    cr.set_dash(&[], 0.0);
    cr.set_line_width(1.0 / zoom.max(0.001));
    cr.set_source_rgba(1.0, 1.0, 1.0, 0.9);
    cr.move_to(top_mid.0, top_mid.1);
    cr.line_to(rh.0, rh.1);
    cr.stroke().unwrap();
    cr.arc(rh.0, rh.1, hs * 1.05, 0.0, std::f64::consts::TAU);
    cr.set_source_rgba(1.0, 1.0, 1.0, 0.95);
    cr.fill_preserve().unwrap();
    cr.set_source_rgba(0.1, 0.1, 0.1, 0.95);
    cr.set_line_width(1.0 / zoom.max(0.001));
    cr.stroke().unwrap();
}

/// Cairo ARgb32 row (BGRA premultiplied) → tight premultiplied RGBA for layers.
fn cairo_stride_to_premul_rgba_tight(src: &[u8], w: usize, h: usize, stride: usize) -> Vec<u8> {
    let mut out = vec![0u8; w * h * 4];
    for row in 0..h {
        let s0 = row * stride;
        let d0 = row * w * 4;
        for col in 0..w {
            let s = s0 + col * 4;
            let d = d0 + col * 4;
            out[d] = src[s + 2];
            out[d + 1] = src[s + 1];
            out[d + 2] = src[s];
            out[d + 3] = src[s + 3];
        }
    }
    out
}

fn rasterize_floating_to_premul(f: &FloatingSelection) -> Option<(i32, i32, i32, i32, Vec<u8>)> {
    if f.scale_x <= 0.0 || f.scale_y <= 0.0 {
        return None;
    }
    let pts = floating_quad_doc(f);
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for (dx, dy) in pts {
        min_x = min_x.min(dx);
        min_y = min_y.min(dy);
        max_x = max_x.max(dx);
        max_y = max_y.max(dy);
    }
    let min_ix = min_x.floor() as i32;
    let min_iy = min_y.floor() as i32;
    let max_ix = max_x.ceil() as i32;
    let max_iy = max_y.ceil() as i32;
    let rw = (max_ix - min_ix).max(1);
    let rh = (max_iy - min_iy).max(1);
    if rw > 8192 || rh > 8192 {
        return None;
    }
    let surf = gtk::cairo::ImageSurface::create(gtk::cairo::Format::ARgb32, rw, rh).ok()?;
    {
        let cr = gtk::cairo::Context::new(&surf).ok()?;
        cr.set_source_rgba(0.0, 0.0, 0.0, 0.0);
        cr.set_operator(gtk::cairo::Operator::Clear);
        cr.paint().ok()?;
        cr.set_operator(gtk::cairo::Operator::Over);
        let fw = f.w.max(1);
        let fh = f.h.max(1);
        let mut src_surf =
            gtk::cairo::ImageSurface::create(gtk::cairo::Format::ARgb32, fw, fh).ok()?;
        {
            let stride = src_surf.stride() as usize;
            let mut data = src_surf.data().ok()?;
            premul_rgba_to_cairo_argb32(&mut data, stride, fw as u32, fh as u32, &f.data);
        }
        let m = floating_image_to_doc_matrix(f);
        cr.translate(-(min_ix as f64), -(min_iy as f64));
        cr.transform(m);
        cr.set_source_surface(&src_surf, 0.0, 0.0).ok()?;
        let is_axis_aligned = f.angle_deg.rem_euclid(90.0).abs() < 1e-4;
        let is_integer_scale = (f.scale_x - f.scale_x.round()).abs() < 1e-4
            && (f.scale_y - f.scale_y.round()).abs() < 1e-4;
        let filt = if is_axis_aligned && is_integer_scale {
            gtk::cairo::Filter::Nearest
        } else {
            gtk::cairo::Filter::Good
        };
        cr.source().set_filter(filt);
        cr.paint().ok()?;
    }
    surf.flush();
    let stride = surf.stride() as usize;
    let w = surf.width() as usize;
    let h = surf.height() as usize;
    let owned = surf.take_data().ok()?;
    let raw: &[u8] = owned.as_ref();
    let premul = cairo_stride_to_premul_rgba_tight(raw, w, h, stride);
    Some((min_ix, min_iy, rw, rh, premul))
}

const APP_APPLICATION_ID: &str = "dev.woolymelon.WoolyPaint";

/// Windows groups the taskbar button and pinned shortcut by AppUserModelID. Without this, the
/// shell often falls back to a generic identity and the pinned icon vanishes when the app exits.
#[cfg(windows)]
fn set_windows_app_user_model_id(app_id: &str) {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "shell32")]
    extern "system" {
        fn SetCurrentProcessExplicitAppUserModelID(appid: *const u16) -> i32;
    }

    let mut wide: Vec<u16> = OsStr::new(app_id).encode_wide().collect();
    wide.push(0);
    unsafe {
        let _ = SetCurrentProcessExplicitAppUserModelID(wide.as_ptr());
    }
}

pub fn run() -> gtk::glib::ExitCode {
    #[cfg(windows)]
    set_windows_app_user_model_id(APP_APPLICATION_ID);

    libadwaita::init().expect("libadwaita init");
    apply_libadwaita_theme_from_disk_early();
    install_app_css();
    let app = Application::builder()
        .application_id(APP_APPLICATION_ID)
        .flags(gio::ApplicationFlags::HANDLES_OPEN)
        .build();

    let win_cell: Rc<RefCell<Option<libadwaita::ApplicationWindow>>> = Rc::new(RefCell::new(None));
    let open_hook: Rc<RefCell<Option<Rc<dyn Fn(Vec<PathBuf>)>>>> = Rc::new(RefCell::new(None));

    let wc_act = win_cell.clone();
    let oh_act = open_hook.clone();
    app.connect_activate(move |app| {
        if let Some(win) = wc_act.borrow().clone() {
            win.present();
            return;
        }
        let (win, opener) = build_ui(app);
        *wc_act.borrow_mut() = Some(win);
        *oh_act.borrow_mut() = Some(opener);
    });

    let wc_open = win_cell.clone();
    let oh_open = open_hook.clone();
    app.connect_open(move |app, files, _hint| {
        let opener = {
            if let Some(win) = wc_open.borrow().clone() {
                win.present();
                oh_open.borrow().clone()
            } else {
                let (win, opener) = build_ui(app);
                *wc_open.borrow_mut() = Some(win);
                *oh_open.borrow_mut() = Some(opener.clone());
                Some(opener)
            }
        };
        let paths: Vec<PathBuf> = files.iter().filter_map(|f| f.path()).collect();
        if !paths.is_empty() {
            if let Some(open_fn) = opener {
                open_fn(paths);
            }
        }
    });

    let wc_down = win_cell.clone();
    let oh_down = open_hook.clone();
    app.connect_shutdown(move |_| {
        *wc_down.borrow_mut() = None;
        *oh_down.borrow_mut() = None;
    });

    app.run()
}

/// Apply saved [`AdwStyleManager`](libadwaita::StyleManager) colors before `GtkApplication` exists,
/// and clear GTK's legacy `gtk-application-prefer-dark-theme` for this process. User `settings.ini`
/// often sets that flag; combining it with libadwaita triggers:
/// "Using GtkSettings:gtk-application-prefer-dark-theme with libadwaita is unsupported".
fn apply_libadwaita_theme_from_disk_early() {
    let menu = crate::settings::saved_color_scheme_menu_value();
    libadwaita::StyleManager::default().set_color_scheme(color_scheme_from_menu_value(menu));
    if gtk::major_version() < 4 || (gtk::major_version() == 4 && gtk::minor_version() < 20) {
        if let Some(display) = gdk::Display::default() {
            gtk::Settings::for_display(&display).set_gtk_application_prefer_dark_theme(false);
        }
    }
}

/// Dark window chrome behind the canvas; same as [`CANVAS_SURROUND_RGB`] (letterbox fill).
const CANVAS_CHROME_HEX: &str = "#222226";
const CANVAS_SURROUND_RGB: (f64, f64, f64) = (
    0x22 as f64 / 255.0,
    0x22 as f64 / 255.0,
    0x26 as f64 / 255.0,
);

fn install_app_css() {
    let provider = gtk::CssProvider::new();
    let css = format!(
        "
        button.palette-swatch {{
          padding: 0;
          min-width: 0;
          min-height: 0;
          border-radius: 0;
        }}
        button.palette-swatch:focus:focus-visible {{
          outline-width: 2px;
          outline-offset: -2px;
        }}
        button.keybind-unassigned {{
          opacity: 0.55;
          font-style: italic;
        }}
        label.wp-readable-dim {{
          opacity: 0.92;
        }}
        drawingarea.canvas-chrome {{
          background-color: {hex};
        }}
        /* Flat GtkPopoverMenu (Canvas) still allocates a StackSidebar column; hide it. */
        popover.wp-menubar-canvas-popover stacksidebar {{
          min-width: 0;
        }}
        spinbutton.picker-compact-spin {{
          min-height: 0;
        }}
        spinbutton.picker-compact-spin > text {{
          min-height: 0;
          padding-top: 0;
          padding-bottom: 0;
        }}
        spinbutton.picker-compact-spin > button {{
          min-height: 0;
          padding-top: 0;
          padding-bottom: 0;
          margin-top: 0;
          margin-bottom: 0;
        }}
        ",
        hex = CANVAS_CHROME_HEX
    );
    provider.load_from_string(&css);
    gtk::style_context_add_provider_for_display(
        &gdk::Display::default().expect("display"),
        &provider,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
}

/// Minimum palette swatch edge (px); column count ≈ `floor(flow_width / this)`.
const PALETTE_CELL_MIN_PX: i32 = 22;

fn sync_palette_flow_columns(flow: &gtk::FlowBox) {
    let w = flow.width();
    if w < PALETTE_CELL_MIN_PX {
        return;
    }
    let n = (w / PALETTE_CELL_MIN_PX).max(1).min(64) as u32;
    flow.set_max_children_per_line(n);
}

fn sync_tool_options_visibility(
    tool: ToolKind,
    sep_after_tool: &gtk::Separator,
    size_lbl: &gtk::Label,
    size_spin: &gtk::SpinButton,
    sep_size_hard: &gtk::Separator,
    hard_lbl: &gtk::Label,
    hard_scale: &gtk::Scale,
    sep_before_tol: &gtk::Separator,
    tol_lbl: &gtk::Label,
    tol_spin: &gtk::SpinButton,
    sep_before_filled: &gtk::Separator,
    fill_check: &gtk::CheckButton,
) {
    let show_size = matches!(
        tool,
        ToolKind::Brush
            | ToolKind::Pixel
            | ToolKind::Eraser
            | ToolKind::Line
            | ToolKind::Rect
            | ToolKind::Ellipse
    );
    let show_hard = matches!(
        tool,
        ToolKind::Brush | ToolKind::Eraser | ToolKind::Line | ToolKind::Rect | ToolKind::Ellipse
    );
    let show_tol = matches!(tool, ToolKind::Fill | ToolKind::MagicSelect);
    let show_filled = matches!(tool, ToolKind::Rect | ToolKind::Ellipse);

    let any_opts = show_size || show_hard || show_tol || show_filled;
    sep_after_tool.set_visible(any_opts);

    size_lbl.set_visible(show_size);
    size_spin.set_visible(show_size);
    sep_size_hard.set_visible(show_size && show_hard);

    hard_lbl.set_visible(show_hard);
    hard_scale.set_visible(show_hard);

    let brush_block = show_size || show_hard;
    sep_before_tol.set_visible(show_tol && brush_block);
    tol_lbl.set_visible(show_tol);
    tol_spin.set_visible(show_tol);
    if show_tol {
        let tol_text = if tool == ToolKind::MagicSelect {
            "Magic tol"
        } else {
            "Fill tol"
        };
        tol_lbl.set_label(tol_text);
    }

    sep_before_filled.set_visible(show_filled && brush_block);
    fill_check.set_visible(show_filled);
}

/// Row model for the tool [`gtk::DropDown`]: `"{display_name}\\t{key}"` (key = one ASCII letter or empty).
fn tool_dropdown_model_string(tool: ToolKind, key: Option<char>) -> String {
    let k = key
        .map(|c| c.to_ascii_uppercase().to_string())
        .unwrap_or_default();
    format!("{}\t{}", tool.display_name(), k)
}

fn tool_for_display_name(name: &str) -> Option<ToolKind> {
    [
        ToolKind::Brush,
        ToolKind::Pixel,
        ToolKind::Eraser,
        ToolKind::Eyedropper,
        ToolKind::Fill,
        ToolKind::Line,
        ToolKind::Rect,
        ToolKind::Ellipse,
        ToolKind::SelectRect,
        ToolKind::MagicSelect,
        ToolKind::Move,
        ToolKind::Hand,
    ]
    .into_iter()
    .find(|t| t.display_name() == name)
}

fn tool_dropdown_row_factory() -> gtk::SignalListItemFactory {
    let f = gtk::SignalListItemFactory::new();
    f.connect_setup(|_, list_item| {
        let Some(li) = list_item.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let bx = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(8)
            .build();
        let img = gtk::Image::builder()
            .pixel_size(18)
            .valign(gtk::Align::Center)
            .build();
        let name_lbl = gtk::Label::builder()
            .xalign(0.0)
            .valign(gtk::Align::Center)
            .hexpand(false)
            .build();
        let spacer = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .hexpand(true)
            .build();
        let short_lbl = gtk::Label::builder()
            .xalign(1.0)
            .valign(gtk::Align::Center)
            .hexpand(false)
            .build();
        short_lbl.add_css_class("dim-label");
        bx.append(&img);
        bx.append(&name_lbl);
        bx.append(&spacer);
        bx.append(&short_lbl);
        li.set_child(Some(&bx));
    });
    f.connect_bind(|_, list_item| {
        let Some(li) = list_item.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let Some(bx) = li.child().and_downcast::<gtk::Box>() else {
            return;
        };
        let img = bx.first_child().and_downcast::<gtk::Image>();
        let name_lbl = img
            .as_ref()
            .and_then(|im| im.next_sibling())
            .and_downcast::<gtk::Label>();
        let short_lbl = name_lbl
            .as_ref()
            .and_then(|l| l.next_sibling())
            .and_then(|w| w.next_sibling())
            .and_downcast::<gtk::Label>();
        let (Some(img), Some(name_lbl), Some(short_lbl)) = (img, name_lbl, short_lbl) else {
            return;
        };
        let Some(obj) = li.item() else {
            return;
        };
        let Some(so) = obj.downcast_ref::<gtk::StringObject>() else {
            return;
        };
        let row = so.string();
        let mut parts = row.as_str().splitn(2, '\t');
        let disp = parts.next().unwrap_or("");
        let key_raw = parts.next().unwrap_or("");
        if let Some(t) = tool_for_display_name(disp) {
            img.set_paintable(Some(&tool_cursors::tool_dropdown_icon_texture(t)));
        }
        name_lbl.set_label(disp);
        if key_raw.is_empty() {
            short_lbl.set_label("");
        } else {
            short_lbl.set_label(&format!("({key_raw})"));
        }
    });
    f
}

/// Minimum width for the tool [`gtk::DropDown`] so every option fits at the widget font without truncation.
fn tool_dropdown_width_request(dropdown: &gtk::DropDown, model_rows: &[String]) -> i32 {
    const ICON_GAP_CHROME_PX: i32 = 18 + 8 + 8 + 8 + 52;
    let mut max_row_px = 0i32;
    for row in model_rows {
        let mut parts = row.splitn(2, '\t');
        let disp = parts.next().unwrap_or("");
        let k = parts.next().unwrap_or("");
        let layout_d = dropdown.create_pango_layout(Some(disp));
        let (wd, _) = layout_d.pixel_size();
        let wk = if k.is_empty() {
            0
        } else {
            let layout_k = dropdown.create_pango_layout(Some(&format!("({k})")));
            layout_k.pixel_size().0
        };
        max_row_px = max_row_px.max(wd + wk);
    }
    max_row_px + ICON_GAP_CHROME_PX
}

fn refresh_tool_labels(state: &SharedState, sl: &gtk::StringList) {
    let labels: Vec<String> = {
        let st = state.borrow();
        st.tool_keybinds
            .iter()
            .map(|(t, k)| tool_dropdown_model_string(*t, *k))
            .collect()
    };
    let strs: Vec<&str> = labels.iter().map(|s| s.as_str()).collect();
    sl.splice(0, sl.n_items(), &strs);
}

fn queue_canvas(canvas: &CanvasCell) {
    if let Some(ref c) = *canvas.borrow() {
        c.queue_draw();
    }
}

/// App icon from `src/assets/icon.png` (embedded at compile time).
fn embedded_app_icon_texture() -> Option<gdk::Texture> {
    static ICON_PNG: &[u8] = include_bytes!("assets/icon.png");
    let bytes = glib::Bytes::from_static(ICON_PNG);
    gdk::Texture::from_bytes(&bytes).ok()
}

fn apply_taskbar_icon(native: &impl gtk::prelude::IsA<gtk::Native>) {
    let Some(texture) = embedded_app_icon_texture() else {
        return;
    };
    let Some(surface) = native.surface() else {
        return;
    };
    let Some(toplevel) = surface.dynamic_cast_ref::<gdk::Toplevel>() else {
        return;
    };
    toplevel.set_icon_list(std::slice::from_ref(&texture));
}

fn rgb_bytes_to_hsv(c: [u8; 4]) -> (f64, f64, f64) {
    let r = c[0] as f64 / 255.0;
    let g = c[1] as f64 / 255.0;
    let b = c[2] as f64 / 255.0;
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let d = max - min;
    let h = if d <= 1e-9 {
        0.0
    } else if (max - r).abs() <= 1e-9 {
        ((g - b) / d + if g < b { 6.0 } else { 0.0 }) / 6.0
    } else if (max - g).abs() <= 1e-9 {
        ((b - r) / d + 2.0) / 6.0
    } else {
        ((r - g) / d + 4.0) / 6.0
    };
    let s = if max <= 1e-9 { 0.0 } else { d / max };
    (h.rem_euclid(1.0), s, max)
}

/// Exact O(1) `(s, v)` on the `hh` hue slice that best matches RGB `c` (for SV square marker position).
fn sv_on_hue_plane_for_rgb(hh: f64, c: [u8; 4]) -> (f64, f64) {
    let (h_rgb, s_rgb, v_rgb) = rgb_bytes_to_hsv(c);
    if v_rgb <= 1e-9 || s_rgb <= 1e-9 {
        return (0.0, v_rgb.clamp(0.0, 1.0));
    }
    let dh = (h_rgb - hh.rem_euclid(1.0)).rem_euclid(1.0);
    if dh < 1e-3 || (1.0 - dh) < 1e-3 {
        return (s_rgb.clamp(0.0, 1.0), v_rgb.clamp(0.0, 1.0));
    }
    // Project C onto span{W=(1,1,1), H=hsv(hh,1,1)} where P = a*W + b*H, v = a+b, s = b/v.
    let (hr, hg, hb) = hsv_to_rgb01(hh, 1.0, 1.0);
    let tr = c[0] as f64 / 255.0;
    let tg = c[1] as f64 / 255.0;
    let tb = c[2] as f64 / 255.0;
    let ww = 3.0;
    let wh = hr + hg + hb;
    let hh_dot = hr * hr + hg * hg + hb * hb;
    let wc = tr + tg + tb;
    let hc = hr * tr + hg * tg + hb * tb;
    let det = ww * hh_dot - wh * wh;
    if det.abs() < 1e-9 {
        return (s_rgb.clamp(0.0, 1.0), v_rgb.clamp(0.0, 1.0));
    }
    let a = ((hh_dot * wc - wh * hc) / det).max(0.0);
    let b = ((ww * hc - wh * wc) / det).max(0.0);
    let v = (a + b).clamp(0.0, 1.0);
    let s = if v > 1e-9 {
        (b / (a + b)).clamp(0.0, 1.0)
    } else {
        0.0
    };
    (s, v)
}

fn hsv_to_rgb01(h: f64, s: f64, v: f64) -> (f64, f64, f64) {
    let h = h.rem_euclid(1.0);
    let s = s.clamp(0.0, 1.0);
    let v = v.clamp(0.0, 1.0);
    let i = (h * 6.0).floor();
    let f = h * 6.0 - i;
    let p = v * (1.0 - s);
    let q = v * (1.0 - f * s);
    let t = v * (1.0 - (1.0 - f) * s);
    match (i as i32).rem_euclid(6) {
        0 => (v, t, p),
        1 => (q, v, p),
        2 => (p, v, t),
        3 => (p, q, v),
        4 => (t, p, v),
        _ => (v, p, q),
    }
}

fn u8_chan(x: f64) -> u8 {
    (x.clamp(0.0, 1.0) * 255.0).round() as u8
}

fn write_slot_rgb_a(st: &mut AppState, slot: ColorSlot, rgb: (f64, f64, f64), a: u8) {
    let (r, g, b) = rgb;
    let c = match slot {
        ColorSlot::Left => &mut st.fg,
        ColorSlot::Right => &mut st.bg,
    };
    *c = [u8_chan(r), u8_chan(g), u8_chan(b), a];
}

fn write_slot_rgb(st: &mut AppState, slot: ColorSlot, rgb: (f64, f64, f64)) {
    let a = match slot {
        ColorSlot::Left => st.fg[3],
        ColorSlot::Right => st.bg[3],
    };
    write_slot_rgb_a(st, slot, rgb, a);
}

/// Picker gestures: left (and other non-right) buttons edit the primary slot; right button edits secondary.
fn picker_target_for_gesture_button(btn: u32) -> ColorSlot {
    if btn == gdk::BUTTON_SECONDARY {
        ColorSlot::Right
    } else {
        ColorSlot::Left
    }
}

fn apply_sv_pick(
    state: &SharedState,
    sv_area: &gtk::DrawingArea,
    fg_bg: &gtk::DrawingArea,
    picker_refresh: &PickerUiRefresh,
    x: f64,
    y: f64,
) {
    let w = sv_area.width() as f64;
    let h = sv_area.height() as f64;
    if w <= 1.0 || h <= 1.0 {
        return;
    }
    let s = (x / w).clamp(0.0, 1.0);
    let v = 1.0 - (y / h).clamp(0.0, 1.0);
    let mut g = state.borrow_mut();
    let hh = g.picker_hue;
    let slot = g.picker_target;
    let rgb = hsv_to_rgb01(hh, s, v);
    write_slot_rgb(&mut g, slot, rgb);
    drop(g);
    picker_refresh_call(picker_refresh);
    sv_area.queue_draw();
    fg_bg.queue_draw();
}

fn sync_picker_from_target_color(
    state: &SharedState,
    hue_sup: &Cell<bool>,
    picker_sup: &Cell<bool>,
    hue_adj: &gtk::Adjustment,
    sat_adj: &gtk::Adjustment,
    val_adj: &gtk::Adjustment,
    r_adj: &gtk::Adjustment,
    g_adj: &gtk::Adjustment,
    b_adj: &gtk::Adjustment,
    a_adj: &gtk::Adjustment,
    sat_disp_adj: &gtk::Adjustment,
    val_disp_adj: &gtk::Adjustment,
    hex_entry: &gtk::Entry,
    picker_tracks: &Rc<RefCell<Vec<gtk::DrawingArea>>>,
    sv_square: &gtk::DrawingArea,
) {
    if picker_sup.get() {
        return;
    }
    picker_sup.set(true);
    let c = {
        let st = state.borrow();
        match st.picker_target {
            ColorSlot::Left => st.fg,
            ColorSlot::Right => st.bg,
        }
    };
    let (h_rgb, s_rgb, v_rgb) = rgb_bytes_to_hsv(c);
    let v_clamped = v_rgb.clamp(0.0, 1.0);
    // Black (V=0) and grayscale (S=0) don't determine H (and black doesn't determine S) in RGB.
    // Keep the slider/model hue and saturation so H/S stay draggable off black and grays stay tinted.
    let h_sync = if v_clamped <= 1e-9 {
        state.borrow().picker_hue.rem_euclid(1.0)
    } else if s_rgb <= 1e-9 {
        state.borrow().picker_hue.rem_euclid(1.0)
    } else {
        h_rgb.rem_euclid(1.0)
    };
    let s_sync = if v_clamped <= 1e-9 {
        sat_adj.value().clamp(0.0, 1.0)
    } else {
        s_rgb.clamp(0.0, 1.0)
    };
    state.borrow_mut().picker_hue = h_sync;
    hue_sup.set(true);
    hue_adj.set_value(h_sync * 360.0);
    hue_sup.set(false);
    sat_adj.set_value(s_sync);
    val_adj.set_value(v_clamped);
    r_adj.set_value(c[0] as f64);
    g_adj.set_value(c[1] as f64);
    b_adj.set_value(c[2] as f64);
    a_adj.set_value(c[3] as f64);
    sat_disp_adj.set_value((s_sync * 100.0).round().clamp(0.0, 100.0));
    val_disp_adj.set_value((v_clamped * 100.0).round().clamp(0.0, 100.0));
    let hex = if c[3] == 255 {
        format!("#{:02x}{:02x}{:02x}", c[0], c[1], c[2])
    } else {
        format!("#{:02x}{:02x}{:02x}{:02x}", c[0], c[1], c[2], c[3])
    };
    hex_entry.set_text(&hex);
    picker_sup.set(false);
    for d in picker_tracks.borrow().iter() {
        d.queue_draw();
    }
    sv_square.queue_draw();
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PickerTrackKind {
    Hue,
    Sat,
    Val,
    Red,
    Green,
    Blue,
    Alpha,
}

thread_local! {
    static PICKER_CHECKER: RefCell<Option<gtk::cairo::SurfacePattern>> = const { RefCell::new(None) };
}

fn draw_checker_bg(cr: &gtk::cairo::Context, width: f64, height: f64) {
    PICKER_CHECKER.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.is_none() {
            let surf =
                gtk::cairo::ImageSurface::create(gtk::cairo::Format::ARgb32, 10, 10).unwrap();
            let crc = gtk::cairo::Context::new(&surf).unwrap();
            crc.set_source_rgb(0.62, 0.62, 0.62);
            crc.paint().unwrap();
            crc.set_source_rgb(0.38, 0.38, 0.38);
            crc.rectangle(5.0, 0.0, 5.0, 5.0);
            crc.rectangle(0.0, 5.0, 5.0, 5.0);
            crc.fill().unwrap();
            let p = gtk::cairo::SurfacePattern::create(surf);
            p.set_extend(gtk::cairo::Extend::Repeat);
            p.set_filter(gtk::cairo::Filter::Nearest);
            *slot = Some(p);
        }
        cr.save().unwrap();
        let _ = cr.set_source(slot.as_ref().unwrap());
        cr.rectangle(0.0, 0.0, width, height);
        let _ = cr.fill();
        cr.restore().unwrap();
    });
}

fn make_picker_track(
    kind: PickerTrackKind,
    state: &SharedState,
    adj: &gtk::Adjustment,
    picker_tracks: &Rc<RefCell<Vec<gtk::DrawingArea>>>,
    picker_refresh: &PickerUiRefresh,
    fg_bg_da: &gtk::DrawingArea,
) -> gtk::DrawingArea {
    let da = gtk::DrawingArea::builder()
        .height_request(17)
        .hexpand(true)
        .valign(gtk::Align::Center)
        .build();
    let st = state.clone();
    let adj_c = adj.clone();
    da.set_draw_func(move |_d, cr, ww, hh| {
        let w = ww as f64;
        let h = hh as f64;
        if w <= 1.0 || h <= 1.0 {
            return;
        }
        let st_b = st.borrow();
        let c = match st_b.picker_target {
            ColorSlot::Left => st_b.fg,
            ColorSlot::Right => st_b.bg,
        };
        let hh_pick = st_b.picker_hue;
        let (_, s0, v0) = rgb_bytes_to_hsv(c);
        let r0 = c[0] as f64 / 255.0;
        let g0 = c[1] as f64 / 255.0;
        let b0 = c[2] as f64 / 255.0;
        drop(st_b);

        if kind == PickerTrackKind::Alpha {
            draw_checker_bg(cr, w, h);
        }
        let lg = gtk::cairo::LinearGradient::new(0.0, 0.0, w, 0.0);
        match kind {
            PickerTrackKind::Hue => {
                lg.add_color_stop_rgb(0.0, 1.0, 0.0, 0.0);
                lg.add_color_stop_rgb(1.0 / 6.0, 1.0, 1.0, 0.0);
                lg.add_color_stop_rgb(2.0 / 6.0, 0.0, 1.0, 0.0);
                lg.add_color_stop_rgb(3.0 / 6.0, 0.0, 1.0, 1.0);
                lg.add_color_stop_rgb(4.0 / 6.0, 0.0, 0.0, 1.0);
                lg.add_color_stop_rgb(5.0 / 6.0, 1.0, 0.0, 1.0);
                lg.add_color_stop_rgb(1.0, 1.0, 0.0, 0.0);
            }
            PickerTrackKind::Sat => {
                let (r1, g1, b1) = hsv_to_rgb01(hh_pick, 1.0, v0);
                lg.add_color_stop_rgb(0.0, v0, v0, v0);
                lg.add_color_stop_rgb(1.0, r1, g1, b1);
            }
            PickerTrackKind::Val => {
                let (r1, g1, b1) = hsv_to_rgb01(hh_pick, s0, 1.0);
                lg.add_color_stop_rgb(0.0, 0.0, 0.0, 0.0);
                lg.add_color_stop_rgb(1.0, r1, g1, b1);
            }
            PickerTrackKind::Red => {
                lg.add_color_stop_rgb(0.0, 0.0, g0, b0);
                lg.add_color_stop_rgb(1.0, 1.0, g0, b0);
            }
            PickerTrackKind::Green => {
                lg.add_color_stop_rgb(0.0, r0, 0.0, b0);
                lg.add_color_stop_rgb(1.0, r0, 1.0, b0);
            }
            PickerTrackKind::Blue => {
                lg.add_color_stop_rgb(0.0, r0, g0, 0.0);
                lg.add_color_stop_rgb(1.0, r0, g0, 1.0);
            }
            PickerTrackKind::Alpha => {
                lg.add_color_stop_rgba(0.0, r0, g0, b0, 0.0);
                lg.add_color_stop_rgba(1.0, r0, g0, b0, 1.0);
            }
        }
        let _ = cr.set_source(&lg);
        cr.rectangle(0.0, 0.0, w, h);
        let _ = cr.fill();

        cr.set_source_rgba(0.0, 0.0, 0.0, 0.4);
        cr.set_line_width(1.0);
        cr.rectangle(0.5, 0.5, w - 1.0, h - 1.0);
        let _ = cr.stroke();
        let lo = adj_c.lower();
        let hi = adj_c.upper();
        let t = if (hi - lo).abs() < 1e-9 {
            0.0
        } else {
            ((adj_c.value() - lo) / (hi - lo)).clamp(0.0, 1.0)
        };
        let x = t * w;
        cr.move_to(x, 1.5);
        cr.line_to(x - 4.5, h - 1.5);
        cr.line_to(x + 4.5, h - 1.5);
        cr.close_path();
        cr.set_source_rgb(0.06, 0.06, 0.06);
        let _ = cr.fill_preserve();
        cr.set_source_rgba(1.0, 1.0, 1.0, 0.9);
        cr.set_line_width(1.0);
        let _ = cr.stroke();
    });
    picker_tracks.borrow_mut().push(da.clone());
    wire_picker_track_drag(&da, adj, state, picker_refresh, fg_bg_da);
    da
}

fn wire_picker_track_drag(
    da: &gtk::DrawingArea,
    adj: &gtk::Adjustment,
    state: &SharedState,
    picker_refresh: &PickerUiRefresh,
    fg_bg_da: &gtk::DrawingArea,
) {
    let apply_x = |da: &gtk::DrawingArea, adj: &gtk::Adjustment, x: f64| {
        let w = da.width() as f64;
        if w > 1.0 {
            let t = (x / w).clamp(0.0, 1.0);
            let lo = adj.lower();
            let hi = adj.upper();
            let mut v = lo + t * (hi - lo);
            if adj.step_increment() >= 1.0 && hi > 1.5 {
                v = v.round();
            }
            adj.set_value(v.clamp(lo, hi));
        }
    };

    let drag_start_x = Rc::new(Cell::new(0.0f64));
    let drag = gtk::GestureDrag::new();
    drag.set_button(0);

    let adj_b = adj.clone();
    let da_b = da.clone();
    let st_b = state.clone();
    let pr_b = picker_refresh.clone();
    let fg_b = fg_bg_da.clone();
    let sx_b = drag_start_x.clone();
    drag.connect_drag_begin(move |gesture, x, _| {
        sx_b.set(x);
        let new_target = picker_target_for_gesture_button(gesture.current_button());
        let switched = {
            let mut g = st_b.borrow_mut();
            let prev = g.picker_target;
            g.picker_target = new_target;
            prev != new_target
        };
        if switched {
            // Sync adjustments to the newly targeted slot before mutating this channel
            // so the other slot's channels aren't overwritten.
            picker_refresh_call(&pr_b);
            fg_b.queue_draw();
        }
        apply_x(&da_b, &adj_b, x);
    });

    let adj_u = adj.clone();
    let da_u = da.clone();
    let sx_u = drag_start_x.clone();
    drag.connect_drag_update(move |_, ox, _| {
        apply_x(&da_u, &adj_u, sx_u.get() + ox);
    });

    da.add_controller(drag);
}

fn picker_gradient_spin_row(
    label: &str,
    track: &gtk::DrawingArea,
    spin: &gtk::SpinButton,
) -> gtk::Box {
    let row = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(6)
        .hexpand(true)
        .build();
    let l = gtk::Label::new(Some(label));
    l.set_width_request(28);
    l.set_xalign(1.0);
    l.set_valign(gtk::Align::Center);
    l.add_css_class("wp-readable-dim");
    spin.set_width_request(72);
    spin.set_digits(0);
    spin.set_valign(gtk::Align::Center);
    spin.add_css_class("picker-compact-spin");
    row.append(&l);
    track.set_hexpand(true);
    row.append(track);
    row.append(spin);
    row
}

fn push_recent_color(st: &mut AppState, fg: [u8; 4]) -> bool {
    if st.recent_colors.first() == Some(&fg) {
        return false;
    }
    st.recent_colors.retain(|c| *c != fg);
    st.recent_colors.insert(0, fg);
    st.recent_colors.truncate(4);
    true
}

/// `fill_cell`: use for palette grids — color fills the whole tile and grows with sidebar width.
fn swatch_button(fg: [u8; 4], fill_cell: bool) -> gtk::Button {
    let da = if fill_cell {
        gtk::DrawingArea::builder()
            .width_request(20)
            .height_request(20)
            .hexpand(true)
            .vexpand(true)
            .halign(gtk::Align::Fill)
            .valign(gtk::Align::Fill)
            .build()
    } else {
        gtk::DrawingArea::builder()
            .width_request(22)
            .height_request(22)
            .hexpand(false)
            .vexpand(false)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .build()
    };
    let r = fg[0] as f64 / 255.0;
    let g = fg[1] as f64 / 255.0;
    let b = fg[2] as f64 / 255.0;
    let a = fg[3] as f64 / 255.0;
    da.set_draw_func(move |_d, cr, w, h| {
        cr.set_source_rgba(r, g, b, a);
        cr.rectangle(0.0, 0.0, w as f64, h as f64);
        let _ = cr.fill();
        let wf = w as f64;
        let hf = h as f64;
        cr.set_source_rgba(0.0, 0.0, 0.0, 0.88);
        cr.set_line_width(1.0);
        cr.move_to(wf - 0.5, 0.0);
        cr.line_to(wf - 0.5, hf);
        cr.move_to(0.0, hf - 0.5);
        cr.line_to(wf, hf - 0.5);
        let _ = cr.stroke();
    });
    let btn = if fill_cell {
        gtk::Button::builder()
            .child(&da)
            .css_classes(["flat", "palette-swatch"])
            .hexpand(true)
            .vexpand(true)
            .halign(gtk::Align::Fill)
            .valign(gtk::Align::Fill)
            .build()
    } else {
        gtk::Button::builder()
            .child(&da)
            .css_classes(["flat"])
            .hexpand(false)
            .vexpand(false)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .build()
    };
    btn.set_tooltip_text(Some(&format!("RGB {}, {}, {}", fg[0], fg[1], fg[2])));
    btn
}

/// Square tile matching palette fill swatches: neutral field, border, centered “+”.
fn palette_add_color_tile_button() -> gtk::Button {
    let da = gtk::DrawingArea::builder()
        .width_request(20)
        .height_request(20)
        .hexpand(true)
        .vexpand(true)
        .halign(gtk::Align::Fill)
        .valign(gtk::Align::Fill)
        .build();
    da.set_draw_func(move |_d, cr, w, h| {
        let w = w as f64;
        let h = h as f64;
        if w < 1.0 || h < 1.0 {
            return;
        }
        cr.set_source_rgba(0.12, 0.12, 0.13, 1.0);
        cr.rectangle(0.0, 0.0, w, h);
        let _ = cr.fill();
        cr.set_source_rgba(0.0, 0.0, 0.0, 0.88);
        cr.set_line_width(1.0);
        cr.move_to(w - 0.5, 0.0);
        cr.line_to(w - 0.5, h);
        cr.move_to(0.0, h - 0.5);
        cr.line_to(w, h - 0.5);
        let _ = cr.stroke();
        let cx = w * 0.5;
        let cy = h * 0.5;
        let hl = (w.min(h) * 0.22).clamp(4.0, 9.0);
        cr.set_source_rgba(0.78, 0.78, 0.82, 0.92);
        cr.set_line_width(1.25);
        cr.move_to(cx - hl, cy);
        cr.line_to(cx + hl, cy);
        cr.move_to(cx, cy - hl);
        cr.line_to(cx, cy + hl);
        let _ = cr.stroke();
    });
    gtk::Button::builder()
        .child(&da)
        .css_classes(["flat", "palette-swatch"])
        .hexpand(true)
        .vexpand(true)
        .halign(gtk::Align::Fill)
        .valign(gtk::Align::Fill)
        .build()
}

#[derive(Clone)]
struct PaletteSidebar {
    flow: gtk::FlowBox,
    dropdown: gtk::DropDown,
    strings: gtk::StringList,
    preview: gtk::DrawingArea,
    recent: gtk::FlowBox,
    sv_area: gtk::DrawingArea,
    picker_refresh: PickerUiRefresh,
}

fn palette_dropdown_row_factory() -> gtk::SignalListItemFactory {
    let f = gtk::SignalListItemFactory::new();
    f.connect_setup(|_, item| {
        let Some(li) = item.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let lbl = gtk::Label::builder().xalign(0.0).build();
        li.set_child(Some(&lbl));
    });
    f.connect_bind(|_, item| {
        let Some(li) = item.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let Some(lbl) = li.child().and_downcast::<gtk::Label>() else {
            return;
        };
        let Some(obj) = li.item() else {
            return;
        };
        let Ok(so) = obj.downcast::<gtk::StringObject>() else {
            return;
        };
        let s = so.string();
        let is_new_row = s.as_str() == crate::palette::NEW_PALETTE_DROPDOWN_LABEL;
        lbl.set_text(&s);
        if is_new_row {
            lbl.add_css_class("dim-label");
        } else {
            lbl.remove_css_class("dim-label");
        }
    });
    f
}

fn sync_palette_dropdown_model(book: &PaletteBook, strings: &gtk::StringList, dd: &gtk::DropDown) {
    let mut labels: Vec<&str> = book.entries.iter().map(|e| e.name.as_str()).collect();
    labels.push(crate::palette::NEW_PALETTE_DROPDOWN_LABEL);
    strings.splice(0, strings.n_items(), &labels);
    let sel = book.active.min(book.entries.len().saturating_sub(1));
    dd.set_selected(sel as u32);
}

fn fill_palette_swatches(ps: &PaletteSidebar, state: &SharedState) {
    let flow = &ps.flow;
    while let Some(c) = flow.first_child() {
        flow.remove(&c);
    }
    let colors: Vec<[u8; 4]> = state.borrow().palette_book.active_colors().to_vec();
    for &col in &colors {
        let btn = swatch_button(col, true);
        let st_pal = state.clone();
        let prev_pal = ps.preview.clone();
        let rf_pal = ps.recent.clone();
        let sv = ps.sv_area.clone();
        let pr = ps.picker_refresh.clone();
        let gc = gtk::GestureClick::new();
        gc.set_button(0);
        gc.connect_pressed(move |gesture, _, _, _| {
            let btn_id = gesture.current_button();
            {
                let mut g = st_pal.borrow_mut();
                if btn_id == gdk::BUTTON_SECONDARY {
                    g.bg = col;
                    g.picker_target = ColorSlot::Right;
                } else {
                    g.fg = col;
                    g.picker_target = ColorSlot::Left;
                    push_recent_color(&mut g, col);
                }
            }
            picker_refresh_call(&pr);
            prev_pal.queue_draw();
            sv.queue_draw();
            refresh_recent_swatch_row(&rf_pal, &st_pal, &prev_pal, &pr);
        });
        btn.add_controller(gc);
        flow.append(&btn);
    }

    let add_btn = palette_add_color_tile_button();
    add_btn.set_tooltip_text(Some(
        "Add the picker’s current colour (highlighted square) to this palette.",
    ));
    let st_add = state.clone();
    let ps_add = ps.clone();
    add_btn.connect_clicked(move |_| {
        let rgba = {
            let g = st_add.borrow();
            match g.picker_target {
                ColorSlot::Left => g.fg,
                ColorSlot::Right => g.bg,
            }
        };
        let added = {
            let mut g = st_add.borrow_mut();
            let ok = g.palette_book.append_color_to_active(rgba);
            if ok {
                crate::settings::persist(&g);
            }
            ok
        };
        if added {
            fill_palette_swatches(&ps_add, &st_add);
        }
    });
    flow.append(&add_btn);
    sync_palette_flow_columns(flow);
}

fn refresh_palette_sidebar_full(ps: &PaletteSidebar, state: &SharedState) {
    let book = state.borrow().palette_book.clone();
    sync_palette_dropdown_model(&book, &ps.strings, &ps.dropdown);
    fill_palette_swatches(ps, state);
}

/// GTK file dialogs default to the process working directory; on Windows that is often
/// `System32` when the app is launched from a shortcut. Prefer the document folder,
/// a recent file's folder, then the standard Documents directory.
fn file_dialog_initial_folder(doc_path: Option<&Path>, recent_files: &[PathBuf]) -> gio::File {
    let try_parent = |p: &Path| -> Option<gio::File> {
        let parent = p.parent()?;
        if parent.as_os_str().is_empty() {
            return None;
        }
        Some(gio::File::for_path(parent))
    };

    if let Some(p) = doc_path {
        if let Some(f) = try_parent(p) {
            return f;
        }
    }
    for recent in recent_files {
        if let Some(f) = try_parent(recent) {
            return f;
        }
    }
    if let Some(d) = glib::user_special_dir(glib::UserDirectory::Documents) {
        return gio::File::for_path(d);
    }
    if let Some(h) = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
    {
        return gio::File::for_path(h);
    }
    gio::File::for_path(".")
}

fn sanitize_palette_filename_base(name: &str) -> String {
    let s: String = name
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if s.is_empty() {
        "palette".to_string()
    } else {
        s
    }
}

fn import_palette_file(
    window: &libadwaita::ApplicationWindow,
    state: &SharedState,
    ps: &PaletteSidebar,
) {
    let text_filter = gtk::FileFilter::new();
    text_filter.set_name(Some("Hex palette"));
    for pat in ["*.hex", "*.txt", "*.pal"] {
        text_filter.add_pattern(pat);
    }
    let all_filter = gtk::FileFilter::new();
    all_filter.set_name(Some("All files"));
    all_filter.add_pattern("*");
    let filters = gio::ListStore::new::<gtk::FileFilter>();
    filters.append(&text_filter);
    filters.append(&all_filter);
    let initial_folder = {
        let g = state.borrow();
        file_dialog_initial_folder(g.doc.path.as_deref(), &g.recent_files)
    };
    let dlg = gtk::FileDialog::builder()
        .title("Import palette")
        .modal(true)
        .filters(&filters)
        .default_filter(&text_filter)
        .initial_folder(&initial_folder)
        .build();
    let st = state.clone();
    let psc = ps.clone();
    let w_err = window.clone();
    dlg.open(Some(window), None::<&gio::Cancellable>, move |res| {
        if let Ok(file) = res {
            let Some(path) = file.path() else {
                return;
            };
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("Imported")
                .to_string();
            let bytes = match std::fs::read(&path) {
                Ok(b) => b,
                Err(e) => {
                    eprintln!("Read failed: {e}");
                    return;
                }
            };
            let text = String::from_utf8_lossy(&bytes);
            let colors = match palette::parse_hex_palette_text(&text) {
                Ok(c) => c,
                Err(msg) => {
                    let w = w_err.clone();
                    glib::idle_add_local_once(move || {
                        show_simple_alert(&w, "Import failed", &msg);
                    });
                    return;
                }
            };
            glib::idle_add_local_once(move || {
                {
                    let mut g = st.borrow_mut();
                    g.palette_book.push_palette(stem, colors);
                }
                crate::settings::persist(&st.borrow());
                refresh_palette_sidebar_full(&psc, &st);
            });
        }
    });
}

fn export_palette_file(window: &libadwaita::ApplicationWindow, state: &SharedState) {
    let (default_name, body) = {
        let g = state.borrow();
        let name = g.palette_book.active_palette().name.clone();
        let body = palette::format_hex_palette(g.palette_book.active_colors());
        (name, body)
    };
    let text_filter = gtk::FileFilter::new();
    text_filter.set_name(Some("Hex text (*.hex)"));
    text_filter.add_pattern("*.hex");
    let filters = gio::ListStore::new::<gtk::FileFilter>();
    filters.append(&text_filter);
    let initial = format!("{}.hex", sanitize_palette_filename_base(&default_name));
    let initial_folder = {
        let g = state.borrow();
        file_dialog_initial_folder(g.doc.path.as_deref(), &g.recent_files)
    };
    let dlg = gtk::FileDialog::builder()
        .title("Export palette")
        .modal(true)
        .filters(&filters)
        .default_filter(&text_filter)
        .initial_folder(&initial_folder)
        .initial_name(&initial)
        .build();
    let w_alert = window.clone();
    dlg.save(Some(window), None::<&gio::Cancellable>, move |res| {
        if let Ok(file) = res {
            let Some(mut path) = file.path() else {
                return;
            };
            if path.extension().is_none() {
                path.set_extension("hex");
            }
            if let Err(e) = std::fs::write(&path, body.as_str()) {
                let w = w_alert.clone();
                let es = e.to_string();
                glib::idle_add_local_once(move || {
                    show_simple_alert(&w, "Export failed", &es);
                });
            }
        }
    });
}

fn manage_palettes_dialog(
    window: &libadwaita::ApplicationWindow,
    state: &SharedState,
    ps: &PaletteSidebar,
) {
    let d = libadwaita::Window::builder()
        .transient_for(window)
        .modal(true)
        .title("Manage palettes")
        .default_width(380)
        .default_height(440)
        .resizable(true)
        .build();

    let strings = gtk::StringList::new(&[]);
    let dd = gtk::DropDown::new(Some(strings.clone()), gtk::Expression::NONE);
    dd.set_hexpand(true);

    let rename_entry = gtk::Entry::builder()
        .placeholder_text("New name")
        .hexpand(true)
        .build();

    let sync_dd = {
        let st = state.clone();
        let strings_c = strings.clone();
        let dd_c = dd.clone();
        Rc::new(move || {
            let book = st.borrow().palette_book.clone();
            let names: Vec<&str> = book.entries.iter().map(|e| e.name.as_str()).collect();
            strings_c.splice(0, strings_c.n_items(), &names);
            let sel = book.active.min(book.entries.len().saturating_sub(1));
            dd_c.set_selected(sel as u32);
        })
    };

    let refresh_main = {
        let st = state.clone();
        let psc = ps.clone();
        Rc::new(move || {
            refresh_palette_sidebar_full(&psc, &st);
        })
    };

    sync_dd();

    let colors_lb = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .show_separators(true)
        .build();
    let colors_scroll = gtk::ScrolledWindow::builder()
        .vexpand(true)
        .hexpand(true)
        .min_content_height(160)
        .max_content_height(280)
        .vscrollbar_policy(gtk::PolicyType::Automatic)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .child(&colors_lb)
        .build();

    let refresh_colors_slot: Rc<RefCell<Option<Rc<dyn Fn()>>>> = Rc::new(RefCell::new(None));
    let refresh_colors: Rc<dyn Fn()> = Rc::new({
        let slot = refresh_colors_slot.clone();
        let colors_lb = colors_lb.clone();
        let st = state.clone();
        let dd = dd.clone();
        let refresh_main = refresh_main.clone();
        let w = window.clone();
        move || {
            let i = dd.selected() as usize;
            while let Some(c) = colors_lb.first_child() {
                colors_lb.remove(&c);
            }
            let colors: Vec<[u8; 4]> = {
                let g = st.borrow();
                g.palette_book
                    .entries
                    .get(i)
                    .map(|e| e.colors.clone())
                    .unwrap_or_default()
            };
            let can_remove = colors.len() > 1;
            for (ci, &col) in colors.iter().enumerate() {
                let row = gtk::Box::builder()
                    .orientation(gtk::Orientation::Horizontal)
                    .spacing(8)
                    .margin_top(6)
                    .margin_bottom(6)
                    .margin_start(4)
                    .margin_end(4)
                    .build();
                let sw = gtk::DrawingArea::builder()
                    .width_request(28)
                    .height_request(22)
                    .build();
                let r = col[0] as f64 / 255.0;
                let gg = col[1] as f64 / 255.0;
                let b = col[2] as f64 / 255.0;
                let aa = col[3] as f64 / 255.0;
                sw.set_draw_func(move |_d, cr, w, h| {
                    cr.set_source_rgba(r, gg, b, aa);
                    cr.rectangle(0.0, 0.0, w as f64, h as f64);
                    let _ = cr.fill();
                    cr.set_source_rgba(0.0, 0.0, 0.0, 0.35);
                    cr.set_line_width(1.0);
                    cr.rectangle(0.5, 0.5, w as f64 - 1.0, h as f64 - 1.0);
                    let _ = cr.stroke();
                });
                let hex_s = if col[3] == 255 {
                    format!("#{:02x}{:02x}{:02x}", col[0], col[1], col[2])
                } else {
                    format!("#{:02x}{:02x}{:02x}{:02x}", col[0], col[1], col[2], col[3])
                };
                let lbl = gtk::Label::new(Some(&hex_s));
                lbl.set_hexpand(true);
                lbl.set_xalign(0.0);
                let rm = gtk::Button::with_label("Remove");
                rm.set_sensitive(can_remove);
                rm.set_tooltip_text(Some("Remove this colour from the palette"));
                let st_rm = st.clone();
                let dd_rm = dd.clone();
                let w_rm = w.clone();
                let refresh_main_rm = refresh_main.clone();
                let slot_rm = slot.clone();
                rm.connect_clicked(move |_| {
                    let pi = dd_rm.selected() as usize;
                    let ok = {
                        let mut g = st_rm.borrow_mut();
                        g.palette_book.remove_color_at(pi, ci)
                    };
                    if !ok {
                        show_simple_alert(
                            &w_rm,
                            "Cannot remove",
                            "Each palette must keep at least one colour.",
                        );
                        return;
                    }
                    crate::settings::persist(&st_rm.borrow());
                    refresh_main_rm();
                    if let Some(r) = slot_rm.borrow().as_ref() {
                        r();
                    }
                });
                row.append(&sw);
                row.append(&lbl);
                row.append(&rm);
                colors_lb.append(&row);
            }
        }
    });
    *refresh_colors_slot.borrow_mut() = Some(refresh_colors.clone());

    let st_sel = state.clone();
    let ren_sel = rename_entry.clone();
    let refresh_colors_sel = refresh_colors.clone();
    dd.connect_selected_notify(move |dropdown| {
        let i = dropdown.selected() as usize;
        let g = st_sel.borrow();
        if let Some(e) = g.palette_book.entries.get(i) {
            ren_sel.set_text(&e.name);
        }
        drop(g);
        refresh_colors_sel();
    });
    let init_name = {
        let g = state.borrow();
        g.palette_book
            .entries
            .get(g.palette_book.active)
            .map(|e| e.name.clone())
    };
    if let Some(name) = init_name {
        rename_entry.set_text(&name);
    }

    let dup_btn = gtk::Button::with_label("Duplicate");
    let new_btn = gtk::Button::with_label("New empty");
    let del_btn = gtk::Button::with_label("Delete");
    let ren_btn = gtk::Button::with_label("Rename");

    let st_d = state.clone();
    let dd_d = dd.clone();
    let sync_d = sync_dd.clone();
    let refresh_d = refresh_main.clone();
    dup_btn.connect_clicked(move |_| {
        let i = dd_d.selected() as usize;
        let ok = {
            let mut g = st_d.borrow_mut();
            g.palette_book.duplicate_entry(i)
        };
        if ok {
            crate::settings::persist(&st_d.borrow());
            sync_d();
            refresh_d();
        }
    });

    let st_n = state.clone();
    let dd_n = dd.clone();
    let strings_n = strings.clone();
    let sync_n = sync_dd.clone();
    let refresh_n = refresh_main.clone();
    new_btn.connect_clicked(move |_| {
        {
            let mut g = st_n.borrow_mut();
            g.palette_book.new_empty_swatch();
        }
        crate::settings::persist(&st_n.borrow());
        sync_n();
        dd_n.set_selected(strings_n.n_items().saturating_sub(1));
        refresh_n();
    });

    let st_r = state.clone();
    let dd_r = dd.clone();
    let sync_r = sync_dd.clone();
    let refresh_r = refresh_main.clone();
    let ren_e = rename_entry.clone();
    let w_ren = window.clone();
    ren_btn.connect_clicked(move |_| {
        let i = dd_r.selected() as usize;
        let new_name = ren_e.text().to_string();
        let ok = {
            let mut g = st_r.borrow_mut();
            g.palette_book.rename(i, &new_name)
        };
        if !ok {
            show_simple_alert(&w_ren, "Rename failed", "Enter a non-empty name.");
            return;
        }
        crate::settings::persist(&st_r.borrow());
        sync_r();
        refresh_r();
    });

    let st_x = state.clone();
    let dd_x = dd.clone();
    let sync_x = sync_dd.clone();
    let refresh_x = refresh_main.clone();
    let w_x = window.clone();
    del_btn.connect_clicked(move |_| {
        let i = dd_x.selected() as usize;
        if i == 0 {
            show_simple_alert(
                &w_x,
                "Cannot delete",
                "The first palette is the built-in default and cannot be removed.",
            );
            return;
        }
        let removed = {
            let mut g = st_x.borrow_mut();
            g.palette_book.remove_at(i)
        };
        if !removed {
            show_simple_alert(&w_x, "Cannot delete", "Keep at least one palette.");
            return;
        }
        crate::settings::persist(&st_x.borrow());
        sync_x();
        refresh_x();
    });

    if state.borrow().palette_book.entries.len() <= 1 {
        del_btn.set_sensitive(false);
    }

    let row1 = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(8)
        .build();
    row1.append(&dup_btn);
    row1.append(&new_btn);
    row1.append(&del_btn);

    let row2 = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(8)
        .hexpand(true)
        .build();
    row2.append(&rename_entry);
    row2.append(&ren_btn);

    let bx = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .margin_top(12)
        .margin_bottom(12)
        .margin_start(12)
        .margin_end(12)
        .spacing(12)
        .build();
    bx.append(&gtk::Label::new(Some("Palette")));
    bx.append(&dd);
    bx.append(&row1);
    let colors_hdr = gtk::Label::new(Some("Colours in palette"));
    colors_hdr.add_css_class("dim-label");
    colors_hdr.set_halign(gtk::Align::Start);
    bx.append(&colors_hdr);
    bx.append(&colors_scroll);
    bx.append(&gtk::Label::new(Some("Rename selected")));
    bx.append(&row2);

    let close = gtk::Button::with_label("Close");
    let d_close = d.clone();
    close.connect_clicked(move |_| d_close.close());

    let btn_row = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(8)
        .halign(gtk::Align::End)
        .build();
    btn_row.append(&close);

    bx.append(&btn_row);
    d.set_content(Some(&bx));
    refresh_colors();

    let st_close = state.clone();
    let psc_close = ps.clone();
    d.connect_close_request(move |_| {
        st_close.borrow_mut().palette_book.clamp_active();
        crate::settings::persist(&st_close.borrow());
        refresh_palette_sidebar_full(&psc_close, &st_close);
        glib::Propagation::Proceed
    });

    d.present();
}

/// Overlapping squares: back square = secondary (right-click paint), front = primary (left-click paint).
/// Left-click anywhere swaps primary and secondary. Right-click a square chooses which slot the hue/SV picker edits.
fn make_fg_bg_selector(
    state: &SharedState,
    sv_da: &gtk::DrawingArea,
    picker_refresh: &PickerUiRefresh,
) -> gtk::DrawingArea {
    const BG_X: f64 = 2.0;
    const BG_Y: f64 = 2.0;
    const SQ: f64 = 26.0;
    const FG_X: f64 = 18.0;
    const FG_Y: f64 = 18.0;

    let da = gtk::DrawingArea::builder()
        .width_request(50)
        .height_request(42)
        .hexpand(false)
        .vexpand(false)
        .tooltip_text(
            "Back = secondary (right-click paint), front = primary (left-click). Left-click: swap colors. Right-click a square: load that slot into the picker. Left-drag sliders or the saturation/value square edits the front color; right-drag edits the back color.",
        )
        .build();
    let st_draw = state.clone();
    da.set_draw_func(move |_d, cr, _w, _h| {
        let st = st_draw.borrow();
        let fg = st.fg;
        let bg = st.bg;
        let pick = st.picker_target;
        let fill = |cr: &gtk::cairo::Context, c: [u8; 4], x: f64, y: f64, highlight: bool| {
            cr.set_source_rgba(
                c[0] as f64 / 255.0,
                c[1] as f64 / 255.0,
                c[2] as f64 / 255.0,
                c[3] as f64 / 255.0,
            );
            cr.rectangle(x, y, SQ, SQ);
            let _ = cr.fill();
            cr.set_source_rgba(0.0, 0.0, 0.0, 0.55);
            cr.set_line_width(1.0);
            cr.rectangle(x + 0.5, y + 0.5, SQ - 1.0, SQ - 1.0);
            let _ = cr.stroke();
            if highlight {
                cr.set_source_rgba(1.0, 1.0, 1.0, 0.85);
                cr.set_line_width(2.0);
                cr.rectangle(x + 2.0, y + 2.0, SQ - 4.0, SQ - 4.0);
                let _ = cr.stroke();
            }
        };
        fill(cr, bg, BG_X, BG_Y, pick == ColorSlot::Right);
        fill(cr, fg, FG_X, FG_Y, pick == ColorSlot::Left);
    });

    let click = gtk::GestureClick::new();
    click.set_button(0);
    let st = state.clone();
    let da_c = da.clone();
    let pr = picker_refresh.clone();
    let sv_c = sv_da.clone();
    click.connect_pressed(move |gesture, n_press, x, y| {
        if n_press != 1 {
            return;
        }
        let btn = gesture.current_button();
        let x = x as f64;
        let y = y as f64;
        let in_left = x >= FG_X && x < FG_X + SQ && y >= FG_Y && y < FG_Y + SQ;
        let in_right = x >= BG_X && x < BG_X + SQ && y >= BG_Y && y < BG_Y + SQ;
        let slot_at = if in_left {
            Some(ColorSlot::Left)
        } else if in_right {
            Some(ColorSlot::Right)
        } else {
            None
        };
        if btn == gdk::BUTTON_PRIMARY {
            let mut g = st.borrow_mut();
            let t = g.fg;
            g.fg = g.bg;
            g.bg = t;
            drop(g);
            picker_refresh_call(&pr);
            da_c.queue_draw();
            sv_c.queue_draw();
            return;
        }
        if btn == gdk::BUTTON_SECONDARY {
            let Some(slot) = slot_at else {
                return;
            };
            {
                let mut g = st.borrow_mut();
                g.picker_target = slot;
                let c = match slot {
                    ColorSlot::Left => g.fg,
                    ColorSlot::Right => g.bg,
                };
                let (h, _, _) = rgb_bytes_to_hsv(c);
                g.picker_hue = h;
            }
            picker_refresh_call(&pr);
            da_c.queue_draw();
            sv_c.queue_draw();
        }
    });
    da.add_controller(click);
    da
}

fn refresh_recent_swatch_row(
    flow: &gtk::FlowBox,
    state: &SharedState,
    preview_da: &gtk::DrawingArea,
    picker_refresh: &PickerUiRefresh,
) {
    while let Some(c) = flow.first_child() {
        flow.remove(&c);
    }
    let recents: Vec<[u8; 4]> = state.borrow().recent_colors.clone();
    if recents.is_empty() {
        // Reserve exact 1-row swatch height so the colour picker starts in its final
        // position and does not shift when the first colour is added to "Last used".
        let spacer = gtk::DrawingArea::builder()
            .width_request(22)
            .height_request(22)
            .hexpand(false)
            .vexpand(false)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .build();
        let placeholder = gtk::Button::builder()
            .child(&spacer)
            .css_classes(["flat"])
            .hexpand(false)
            .vexpand(false)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .sensitive(false)
            .focusable(false)
            .can_target(false)
            .opacity(0.0)
            .build();
        flow.append(&placeholder);
        if let Some(child) = flow.first_child() {
            child.set_focusable(false);
            child.set_can_target(false);
        }
        return;
    }
    for col in recents {
        let btn = swatch_button(col, false);
        let st = state.clone();
        let prev = preview_da.clone();
        let flow2 = flow.clone();
        let pr = picker_refresh.clone();
        let gc = gtk::GestureClick::new();
        gc.set_button(0);
        gc.connect_pressed(move |gesture, _, _, _| {
            let is_secondary = gesture.current_button() == gdk::BUTTON_SECONDARY;
            {
                let mut g = st.borrow_mut();
                if is_secondary {
                    g.bg = col;
                    g.picker_target = ColorSlot::Right;
                } else {
                    g.fg = col;
                    g.picker_target = ColorSlot::Left;
                    push_recent_color(&mut g, col);
                }
            }
            picker_refresh_call(&pr);
            prev.queue_draw();
            if !is_secondary {
                // Defer rebuilding the FlowBox until after this press handler returns so we don't
                // finalize the active button inside its own gesture callback.
                let flow_d = flow2.clone();
                let st_d = st.clone();
                let prev_d = prev.clone();
                let pr_d = pr.clone();
                glib::idle_add_local_once(move || {
                    refresh_recent_swatch_row(&flow_d, &st_d, &prev_d, &pr_d);
                });
            }
        });
        btn.add_controller(gc);
        flow.append(&btn);
    }
}

fn zoom_to_fit(state: &SharedState, canvas_cell: &CanvasCell) {
    let Some(ref da) = *canvas_cell.borrow() else {
        return;
    };
    let vw = da.width() as f64;
    let vh = da.height() as f64;
    if vw <= 0.0 || vh <= 0.0 {
        return;
    }
    let mut st = state.borrow_mut();
    let dw = st.doc.width as f64;
    let dh = st.doc.height as f64;
    if dw <= 0.0 || dh <= 0.0 {
        return;
    }
    let pad = 16.0;
    let z = ((vw - 2.0 * pad) / dw)
        .min((vh - 2.0 * pad) / dh)
        .clamp(0.05, 32.0);
    st.zoom = z;
    st.pan_x = (vw - dw * z) / 2.0;
    st.pan_y = (vh - dh * z) / 2.0;
    st.active_tab_needs_fit = false;
}

fn zoom_step(state: &SharedState, canvas_cell: &CanvasCell, factor: f64) {
    let Some(ref da) = *canvas_cell.borrow() else {
        return;
    };
    let vw = da.width() as f64;
    let vh = da.height() as f64;
    let cx = vw / 2.0;
    let cy = vh / 2.0;
    let mut st = state.borrow_mut();
    let old_z = st.zoom;
    st.zoom = (st.zoom * factor).clamp(0.05, 32.0);
    let doc_x = (cx - st.pan_x) / old_z;
    let doc_y = (cy - st.pan_y) / old_z;
    st.pan_x = cx - doc_x * st.zoom;
    st.pan_y = cy - doc_y * st.zoom;
}

fn listbox_row_index(lb: &gtk::ListBox, target: &gtk::ListBoxRow) -> usize {
    let mut i = 0usize;
    let mut child = lb.first_child();
    while let Some(c) = child {
        if let Some(r) = c.downcast_ref::<gtk::ListBoxRow>() {
            if r == target {
                return i;
            }
            i += 1;
        }
        child = c.next_sibling();
    }
    0
}

fn refresh_layers_list(
    state: &SharedState,
    layers_cell: &LayersCell,
    canvas: &CanvasCell,
    title_cell: &WindowTitleCell,
) {
    let Some(lb) = layers_cell.borrow().clone() else {
        return;
    };
    let refreshing_flag = title_cell
        .borrow()
        .as_ref()
        .map(|c| c.layers_refreshing.clone());
    if let Some(ref flag) = refreshing_flag {
        flag.set(true);
    }
    while let Some(c) = lb.first_child() {
        lb.remove(&c);
    }

    let layers_info: Vec<_> = {
        let doc = state.borrow();
        doc.doc
            .layers
            .iter()
            .enumerate()
            .map(|(i, l)| (i, l.name.clone(), l.visible, l.opacity, l.blend))
            .collect()
    };
    let layer_count = layers_info.len();
    let active_layer = state.borrow().doc.active_layer;

    for (i, name, visible, opacity, blend) in layers_info {
        let outer = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(4)
            .margin_top(4)
            .margin_bottom(4)
            .margin_start(6)
            .margin_end(6)
            .build();

        let top_row = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(6)
            .build();
        let name_label = gtk::Label::builder()
            .label(&name)
            .hexpand(true)
            .xalign(0.0)
            .build();
        name_label.add_css_class("heading");
        let blend_dd = gtk::DropDown::from_strings(&[
            BlendMode::Normal.as_str(),
            BlendMode::Multiply.as_str(),
            BlendMode::Add.as_str(),
        ]);
        blend_dd.set_selected(blend.dropdown_index());
        blend_dd.set_valign(gtk::Align::Center);
        blend_dd.set_tooltip_text(Some("Blend mode"));
        let vis = gtk::Switch::builder()
            .active(visible)
            .valign(gtk::Align::Center)
            .build();
        top_row.append(&name_label);
        top_row.append(&blend_dd);
        top_row.append(&vis);

        let bot_row = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(4)
            .build();
        let op_adj = gtk::Adjustment::new(f64::from(opacity) * 100.0, 0.0, 100.0, 1.0, 5.0, 0.0);
        let op_scale = gtk::Scale::new(gtk::Orientation::Horizontal, Some(&op_adj));
        op_scale.set_draw_value(true);
        op_scale.set_value_pos(gtk::PositionType::Right);
        op_scale.set_digits(0);
        op_scale.set_hexpand(true);
        let up = gtk::Button::from_icon_name("go-up-symbolic");
        up.set_tooltip_text(Some("Move layer up in list"));
        up.set_sensitive(i > 0);
        let down = gtk::Button::from_icon_name("go-down-symbolic");
        down.set_tooltip_text(Some("Move layer down in list"));
        down.set_sensitive(i + 1 < layer_count);
        let merge = gtk::Button::from_icon_name("object-flip-vertical-symbolic");
        merge.set_tooltip_text(Some("Merge down"));
        merge.set_sensitive(i > 0);
        let del = gtk::Button::from_icon_name("edit-delete-symbolic");
        del.set_tooltip_text(Some("Delete layer"));
        del.set_sensitive(layer_count > 1);
        bot_row.append(&op_scale);
        bot_row.append(&up);
        bot_row.append(&down);
        bot_row.append(&merge);
        bot_row.append(&del);

        outer.append(&top_row);
        outer.append(&bot_row);

        let st = state.clone();
        let cv = canvas.clone();
        let tc = title_cell.clone();
        blend_dd.connect_selected_notify(move |dd| {
            let new_blend = BlendMode::from_dropdown_index(dd.selected());
            let changed = {
                let mut g = st.borrow_mut();
                if let Some(l) = g.doc.layers.get_mut(i) {
                    if l.blend != new_blend {
                        l.blend = new_blend;
                        g.modified = true;
                        g.bump_stack_revision();
                        true
                    } else {
                        false
                    }
                } else {
                    false
                }
            };
            if changed {
                sync_window_title(&st, &tc);
                queue_canvas(&cv);
            }
        });

        let st = state.clone();
        let cv = canvas.clone();
        let tc = title_cell.clone();
        vis.connect_state_set(move |_sw, active| {
            {
                let mut g = st.borrow_mut();
                if let Some(l) = g.doc.layers.get_mut(i) {
                    l.visible = active;
                    g.modified = true;
                    g.bump_stack_revision();
                }
            }
            sync_window_title(&st, &tc);
            queue_canvas(&cv);
            glib::Propagation::Proceed
        });

        let st = state.clone();
        let cv = canvas.clone();
        let tc = title_cell.clone();
        let owner_tab_id = state.borrow().active_tab_id;
        let opacity_redraw_pending = Rc::new(Cell::new(false));
        op_adj.connect_value_changed(move |a| {
            {
                let mut g = st.borrow_mut();
                if let Some(l) = g.doc.layers.get_mut(i) {
                    l.opacity = (a.value() / 100.0) as f32;
                    g.modified = true;
                }
            }
            if opacity_redraw_pending.get() {
                return;
            }
            opacity_redraw_pending.set(true);
            let st_tick = st.clone();
            let cv_tick = cv.clone();
            let tc_tick = tc.clone();
            let pending = opacity_redraw_pending.clone();
            glib::timeout_add_local_once(std::time::Duration::from_millis(16), move || {
                pending.set(false);
                if st_tick.borrow().active_tab_id != owner_tab_id {
                    return;
                }
                st_tick.borrow_mut().bump_stack_revision();
                sync_window_title(&st_tick, &tc_tick);
                queue_canvas(&cv_tick);
            });
        });

        let st = state.clone();
        let lc2 = layers_cell.clone();
        let cv2 = canvas.clone();
        let tc2 = title_cell.clone();
        let idx = i;
        up.connect_clicked(move |_| {
            if idx > 0 {
                let mut g = st.borrow_mut();
                commit_floating(&mut g);
                g.doc.move_layer(idx, idx - 1);
                g.history.remap_layer_move(idx, idx - 1);
                g.modified = true;
                g.bump_stack_revision();
                drop(g);
                sync_window_title(&st, &tc2);
                refresh_layers_list(&st, &lc2, &cv2, &tc2);
                queue_canvas(&cv2);
            }
        });

        let st = state.clone();
        let lc3 = layers_cell.clone();
        let cv3 = canvas.clone();
        let tc3 = title_cell.clone();
        let idx_d = i;
        down.connect_clicked(move |_| {
            let mut g = st.borrow_mut();
            if idx_d + 1 < g.doc.layers.len() {
                commit_floating(&mut g);
                g.doc.move_layer(idx_d, idx_d + 1);
                g.history.remap_layer_move(idx_d, idx_d + 1);
                g.modified = true;
                g.bump_stack_revision();
                drop(g);
                sync_window_title(&st, &tc3);
                refresh_layers_list(&st, &lc3, &cv3, &tc3);
                queue_canvas(&cv3);
            }
        });

        let st = state.clone();
        let lc4 = layers_cell.clone();
        let cv4 = canvas.clone();
        let tc4 = title_cell.clone();
        let idx_merge = i;
        merge.connect_clicked(move |_| {
            let mut g = st.borrow_mut();
            commit_floating(&mut g);
            if g.doc.merge_down(idx_merge) {
                g.history.clear();
                g.modified = true;
                g.bump_stack_revision();
                drop(g);
                sync_window_title(&st, &tc4);
                refresh_layers_list(&st, &lc4, &cv4, &tc4);
                queue_canvas(&cv4);
            }
        });

        let st = state.clone();
        let lc5 = layers_cell.clone();
        let cv5 = canvas.clone();
        let tc5 = title_cell.clone();
        let idx_del = i;
        del.connect_clicked(move |btn| {
            if st.borrow().doc.layers.len() <= 1 {
                return;
            }
            let win = btn.root().and_then(|r| r.downcast::<gtk::Window>().ok());
            let st2 = st.clone();
            let lc = lc5.clone();
            let cv = cv5.clone();
            let tc = tc5.clone();
            let d = libadwaita::Window::builder()
                .modal(true)
                .title("Delete layer")
                .default_width(340)
                .default_height(120)
                .build();
            if let Some(ref w) = win {
                d.set_transient_for(Some(w));
            }
            let label = gtk::Label::new(Some("Delete this layer?"));
            label.set_wrap(true);
            let cancel = gtk::Button::with_label("Cancel");
            let confirm = gtk::Button::with_label("Delete");
            confirm.add_css_class("destructive-action");
            let btn_row = gtk::Box::builder()
                .orientation(gtk::Orientation::Horizontal)
                .spacing(8)
                .halign(gtk::Align::End)
                .build();
            btn_row.append(&cancel);
            btn_row.append(&confirm);
            let bx = gtk::Box::builder()
                .orientation(gtk::Orientation::Vertical)
                .margin_top(16)
                .margin_bottom(16)
                .margin_start(16)
                .margin_end(16)
                .spacing(16)
                .build();
            bx.append(&label);
            bx.append(&btn_row);
            d.set_content(Some(&bx));
            let dc = d.clone();
            cancel.connect_clicked(move |_| dc.close());
            let dc2 = d.clone();
            confirm.connect_clicked(move |_| {
                let mut g = st2.borrow_mut();
                commit_floating(&mut g);
                if g.doc.remove_layer(idx_del) {
                    g.history.clear();
                    g.modified = true;
                    g.bump_stack_revision();
                    drop(g);
                    sync_window_title(&st2, &tc);
                    refresh_layers_list(&st2, &lc, &cv, &tc);
                    queue_canvas(&cv);
                }
                dc2.close();
            });
            d.present();
        });

        let list_row = gtk::ListBoxRow::new();
        list_row.set_overflow(gtk::Overflow::Hidden);
        list_row.set_child(Some(&outer));
        lb.append(&list_row);
    }

    if let Some(row) = lb.row_at_index(active_layer as i32) {
        lb.select_row(Some(&row));
    }
    if let Some(ref flag) = refreshing_flag {
        flag.set(false);
    }
}

thread_local! {
    static TRANSPARENCY_CHECKER: RefCell<Option<gtk::cairo::SurfacePattern>> = const { RefCell::new(None) };
}

/// 16×16 tile (8px checker cells), repeated — avoids O((W/8)²) cairo rectangles per frame.
fn straight_fg_to_cairo(fg: [u8; 4]) -> (f64, f64, f64, f64) {
    (
        fg[0] as f64 / 255.0,
        fg[1] as f64 / 255.0,
        fg[2] as f64 / 255.0,
        fg[3] as f64 / 255.0,
    )
}

/// Document-space overlay while dragging line / rect / ellipse (matches final geometry; Cairo stroke width ≈ brush diameter).
fn draw_shape_drag_preview(
    cr: &gtk::cairo::Context,
    tool: ToolKind,
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
    fg: [u8; 4],
    shape_filled: bool,
    brush_size: f64,
    brush_hardness: f64,
    zoom: f64,
) {
    let (r, g, b, a) = straight_fg_to_cairo(fg);
    let lw = brush_size.max(0.5);
    cr.set_line_width(lw);
    cr.set_line_cap(gtk::cairo::LineCap::Round);
    cr.set_line_join(gtk::cairo::LineJoin::Round);
    match tool {
        ToolKind::Line => {
            cr.set_source_rgba(r, g, b, a);
            cr.move_to(x0, y0);
            cr.line_to(x1, y1);
            cr.stroke().unwrap();
        }
        ToolKind::Rect => {
            let min_x = x0.min(x1);
            let max_x = x0.max(x1);
            let min_y = y0.min(y1);
            let max_y = y0.max(y1);
            let rw = max_x - min_x;
            let rh = max_y - min_y;
            cr.rectangle(min_x, min_y, rw, rh);
            if shape_filled && rw > 0.0 && rh > 0.0 {
                cr.set_source_rgba(r, g, b, a);
                cr.fill_preserve().unwrap();
                cr.set_source_rgba(r, g, b, a);
                cr.stroke().unwrap();
            } else {
                cr.set_source_rgba(r, g, b, a);
                cr.stroke().unwrap();
            }
        }
        ToolKind::Ellipse => {
            let cx = (x0 + x1) * 0.5;
            let cy = (y0 + y1) * 0.5;
            let rx = (x1 - x0).abs() * 0.5;
            let ry = (y1 - y0).abs() * 0.5;
            if rx < 0.25 || ry < 0.25 {
                return;
            }
            let final_steps =
                ellipse_outline_segment_count(rx, ry, brush_size * 0.5, brush_hardness);
            let screen_perimeter = ellipse_perimeter_screen_estimate(rx, ry, zoom);
            let preview_steps = (screen_perimeter / 2.0).ceil().clamp(24.0, 720.0) as i32;
            let steps = final_steps.min(preview_steps).max(8);
            cr.move_to(cx + rx, cy);
            for i in 1..=steps {
                let t = std::f64::consts::TAU * i as f64 / steps as f64;
                cr.line_to(cx + rx * t.cos(), cy + ry * t.sin());
            }
            cr.close_path();
            if shape_filled {
                cr.set_source_rgba(r, g, b, a);
                cr.fill_preserve().unwrap();
                cr.set_source_rgba(r, g, b, a);
                cr.stroke().unwrap();
            } else {
                cr.set_source_rgba(r, g, b, a);
                cr.stroke().unwrap();
            }
        }
        _ => {}
    }
}

fn ellipse_perimeter_screen_estimate(rx: f64, ry: f64, zoom: f64) -> f64 {
    let a = (rx * zoom).abs();
    let b = (ry * zoom).abs();
    if a < 1e-6 || b < 1e-6 {
        return 0.0;
    }
    let h = ((a - b) / (a + b)).powi(2);
    std::f64::consts::PI * (a + b) * (1.0 + 3.0 * h / (10.0 + (4.0 - 3.0 * h).sqrt()))
}

fn with_transparency_checker_pattern(f: impl FnOnce(&gtk::cairo::SurfacePattern)) {
    TRANSPARENCY_CHECKER.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.is_none() {
            let surf =
                gtk::cairo::ImageSurface::create(gtk::cairo::Format::ARgb32, 16, 16).unwrap();
            let crc = gtk::cairo::Context::new(&surf).unwrap();
            crc.set_source_rgb(0.93, 0.93, 0.93);
            crc.paint().unwrap();
            crc.set_source_rgb(0.78, 0.78, 0.78);
            for ry in 0..2i32 {
                for rx in 0..2i32 {
                    if (rx + ry) % 2 == 1 {
                        crc.rectangle(rx as f64 * 8.0, ry as f64 * 8.0, 8.0, 8.0);
                    }
                }
            }
            crc.fill().unwrap();
            let p = gtk::cairo::SurfacePattern::create(surf);
            p.set_extend(gtk::cairo::Extend::Repeat);
            p.set_filter(gtk::cairo::Filter::Nearest);
            *slot = Some(p);
        }
        f(slot.as_ref().unwrap());
    });
}

fn region_outline_segments_path(
    cr: &gtk::cairo::Context,
    segments: &[crate::selection::RegionOutlineSegment],
) {
    for &(x0, y0, x1, y1) in segments {
        cr.move_to(x0 as f64, y0 as f64);
        cr.line_to(x1 as f64, y1 as f64);
    }
}

/// Incrementally flush any pending `stroke_dirty_rect` into `composite_cache_premul` and
/// `composite_cache_surface`, keeping the cache synchronized without a full-canvas recomposite.
fn flush_pending_stroke_composite(st: &mut AppState) -> bool {
    let w = st.doc.width;
    let h = st.doc.height;
    let len = (w * h * 4) as usize;
    let w_i = w as i32;
    let h_i = h as i32;
    let cairo_stride = gtk::cairo::Format::ARgb32
        .stride_for_width(w)
        .expect("cairo stride");
    let surface_ready = st
        .composite_cache_surface
        .as_ref()
        .is_some_and(|s| s.width() == w_i && s.height() == h_i && s.stride() == cairo_stride);
    let cache_ready = st.composite_cache_premul.len() == len
        && st.composite_cache_at_revision == st.document_visual_revision
        && surface_ready;
    if !cache_ready || !st.below_cache_valid() {
        return false;
    }
    let Some(dirty) = st.take_stroke_dirty_rect() else {
        return true;
    };
    let active = st.below_cache_active_layer;
    let has_below = st.below_cache_has_content;
    {
        let AppState {
            ref doc,
            ref mut composite_cache_premul,
            ref below_cache_buf,
            ..
        } = *st;
        let below_slice = if has_below {
            Some(below_cache_buf.as_slice())
        } else {
            None
        };
        composite_layers_from_below_region_into(
            composite_cache_premul,
            doc.width,
            doc.height,
            &doc.layers,
            active,
            below_slice,
            dirty,
        );
    }
    {
        let AppState {
            ref composite_cache_premul,
            ref mut composite_cache_surface,
            ref mut composite_cache_at_revision,
            document_visual_revision,
            ..
        } = *st;
        let surf = composite_cache_surface.as_mut().expect("surface");
        {
            let mut data = surf.data().expect("composite surface data");
            premul_rgba_to_cairo_argb32_region(
                &mut data,
                cairo_stride as usize,
                w,
                h,
                composite_cache_premul,
                dirty,
            );
        }
        surf.mark_dirty();
        *composite_cache_at_revision = document_visual_revision;
    }
    true
}

fn draw_canvas(state: &SharedState, cr: &gtk::cairo::Context, widget_w: i32, widget_h: i32) {
    let (sr, sg, sb) = CANVAS_SURROUND_RGB;
    cr.set_source_rgb(sr, sg, sb);
    cr.rectangle(0.0, 0.0, widget_w as f64, widget_h as f64);
    let _ = cr.fill();

    let (
        w,
        h,
        pan_x,
        pan_y,
        zoom,
        show_pixel_grid,
        shape_preview,
        shape_preview_color,
        shape_filled,
        brush_size,
        brush_hardness,
    ) = {
        let st = state.borrow();
        let preview_c = if st.shape_drag_preview.is_some() {
            st.active_paint_color()
        } else {
            st.fg
        };
        (
            st.doc.width,
            st.doc.height,
            st.pan_x,
            st.pan_y,
            st.zoom,
            st.show_pixel_grid,
            st.shape_drag_preview,
            preview_c,
            st.shape_filled,
            st.brush_size,
            st.brush_hardness,
        )
    };
    let len = (w * h * 4) as usize;
    let w_i = w as i32;
    let h_i = h as i32;

    let composite_surface = {
        let mut st = state.borrow_mut();
        let cairo_stride = gtk::cairo::Format::ARgb32
            .stride_for_width(w)
            .expect("cairo stride");
        let surface_ready = st
            .composite_cache_surface
            .as_ref()
            .is_some_and(|s| s.width() == w_i && s.height() == h_i && s.stride() == cairo_stride);
        let cache_ready = st.composite_cache_premul.len() == len
            && st.composite_cache_at_revision == st.document_visual_revision
            && surface_ready;
        let stroke_handled = if st.brush_stroke_in_progress && cache_ready {
            flush_pending_stroke_composite(&mut st)
        } else {
            false
        };
        let use_cache = (!st.brush_stroke_in_progress && cache_ready) || stroke_handled;

        if !use_cache {
            let _ = st.take_stroke_dirty_rect();
            let use_below = st.brush_stroke_in_progress && st.below_cache_valid();
            let active = st.below_cache_active_layer;
            let has_below = st.below_cache_has_content;
            {
                let AppState {
                    ref doc,
                    ref mut composite_cache_premul,
                    ref below_cache_buf,
                    ..
                } = *st;
                composite_cache_premul.resize(len, 0);
                if use_below {
                    let below_slice = if has_below {
                        Some(below_cache_buf.as_slice())
                    } else {
                        None
                    };
                    composite_layers_from_below_into(
                        composite_cache_premul,
                        doc.width,
                        doc.height,
                        &doc.layers,
                        active,
                        below_slice,
                    );
                } else {
                    composite_layers_into(
                        composite_cache_premul,
                        doc.width,
                        doc.height,
                        &doc.layers,
                    );
                }
            }
            {
                let AppState {
                    ref composite_cache_premul,
                    ref mut composite_cache_surface,
                    ref mut composite_cache_at_revision,
                    document_visual_revision,
                    ..
                } = *st;
                let need_new = composite_cache_surface.as_ref().map_or(true, |s| {
                    s.width() != w_i || s.height() != h_i || s.stride() != cairo_stride
                });
                if need_new {
                    *composite_cache_surface = Some(
                        gtk::cairo::ImageSurface::create(gtk::cairo::Format::ARgb32, w_i, h_i)
                            .expect("composite ImageSurface"),
                    );
                }
                let surf = composite_cache_surface.as_mut().expect("surface");
                {
                    let mut data = surf.data().expect("composite surface data");
                    premul_rgba_to_cairo_argb32(
                        &mut data,
                        cairo_stride as usize,
                        w,
                        h,
                        composite_cache_premul,
                    );
                }
                surf.mark_dirty();
                *composite_cache_at_revision = document_visual_revision;
            }
        }
        st.composite_cache_surface
            .as_ref()
            .expect("composite surface after rebuild")
            .clone()
    };

    cr.save().unwrap();
    cr.translate(pan_x, pan_y);
    cr.scale(zoom, zoom);
    cr.rectangle(0.0, 0.0, w as f64, h as f64);
    cr.clip();
    with_transparency_checker_pattern(|pat| {
        cr.save().unwrap();
        cr.set_antialias(gtk::cairo::Antialias::None);
        cr.set_source(pat).unwrap();
        cr.paint().unwrap();
        cr.restore().unwrap();
    });
    cr.set_source_surface(composite_surface.as_ref(), 0.0, 0.0)
        .expect("set_source_surface composite");
    let canvas_filter = if zoom < 1.0 {
        gtk::cairo::Filter::Bilinear
    } else {
        gtk::cairo::Filter::Nearest
    };
    cr.source().set_filter(canvas_filter);
    cr.paint().unwrap();
    cr.restore().unwrap();

    if show_pixel_grid {
        cr.save().unwrap();
        cr.translate(pan_x, pan_y);
        cr.scale(zoom, zoom);
        cr.rectangle(0.0, 0.0, w as f64, h as f64);
        cr.clip();
        if zoom >= 4.0 {
            let doc_x0 = ((0.0 - pan_x) / zoom).floor().max(0.0) as u32;
            let doc_y0 = ((0.0 - pan_y) / zoom).floor().max(0.0) as u32;
            let doc_x1 = ((widget_w as f64 - pan_x) / zoom)
                .ceil()
                .min(w as f64)
                .max(0.0) as u32;
            let doc_y1 = ((widget_h as f64 - pan_y) / zoom)
                .ceil()
                .min(h as f64)
                .max(0.0) as u32;
            let lw = 1.0 / zoom.max(0.001);
            cr.set_line_width(lw);
            cr.set_antialias(gtk::cairo::Antialias::None);
            cr.set_source_rgba(0.0, 0.0, 0.0, 0.28);
            for x in doc_x0..=doc_x1 {
                let xf = x as f64;
                cr.move_to(xf, doc_y0 as f64);
                cr.line_to(xf, doc_y1 as f64);
            }
            for y in doc_y0..=doc_y1 {
                let yf = y as f64;
                cr.move_to(doc_x0 as f64, yf);
                cr.line_to(doc_x1 as f64, yf);
            }
            cr.stroke().unwrap();
        }
        cr.restore().unwrap();
    }

    let floating_surface = {
        let mut st = state.borrow_mut();
        if st.floating.is_none() {
            st.floating_surface_cache = None;
            st.floating_surface_id = None;
            None
        } else {
            let fid = st.floating.as_ref().unwrap().id;
            if st.floating_surface_id == Some(fid) && st.floating_surface_cache.is_some() {
                st.floating_surface_cache.clone()
            } else {
                let f = st.floating.as_ref().unwrap();
                let fw = f.w.max(1);
                let fh = f.h.max(1);
                let mut surf =
                    gtk::cairo::ImageSurface::create(gtk::cairo::Format::ARgb32, fw, fh)
                        .expect("floating ImageSurface");
                let stride = surf.stride() as usize;
                {
                    let mut data = surf.data().expect("floating surface data");
                    premul_rgba_to_cairo_argb32(&mut data, stride, fw as u32, fh as u32, &f.data);
                }
                surf.mark_dirty();
                st.floating_surface_cache = Some(surf.clone());
                st.floating_surface_id = Some(fid);
                Some(surf)
            }
        }
    };

    let dash = 6.0 / zoom.max(0.001);
    let lw = 1.0 / zoom.max(0.001);

    if let Some(surf) = floating_surface {
        let st_fl = state.borrow();
        if let Some(f) = st_fl.floating.as_ref() {
            cr.save().unwrap();
            cr.translate(pan_x, pan_y);
            cr.scale(zoom, zoom);
            let m = floating_image_to_doc_matrix(f);
            cr.transform(m);
            cr.set_source_surface(surf.as_ref(), 0.0, 0.0)
                .expect("set_source_surface floating");
            let is_axis_aligned = f.angle_deg.rem_euclid(90.0).abs() < 1e-4;
            let is_integer_scale = (f.scale_x - f.scale_x.round()).abs() < 1e-4
                && (f.scale_y - f.scale_y.round()).abs() < 1e-4;
            let filt = if st_fl.floating_drag.is_some() || (is_axis_aligned && is_integer_scale) {
                gtk::cairo::Filter::Nearest
            } else {
                gtk::cairo::Filter::Good
            };
            cr.source().set_filter(filt);
            cr.paint().unwrap();
            cr.restore().unwrap();

            let quad = floating_quad_doc(f);
            cr.save().unwrap();
            cr.translate(pan_x, pan_y);
            cr.scale(zoom, zoom);
            cr.set_dash(&[dash, dash], 0.0);
            cr.set_line_width(lw);
            cr.set_source_rgba(1.0, 1.0, 1.0, 0.95);
            cr.move_to(quad[0].0, quad[0].1);
            cr.line_to(quad[1].0, quad[1].1);
            cr.line_to(quad[2].0, quad[2].1);
            cr.line_to(quad[3].0, quad[3].1);
            cr.close_path();
            cr.stroke_preserve().unwrap();
            cr.set_source_rgba(0.0, 0.0, 0.0, 0.95);
            cr.set_dash(&[dash, dash], dash);
            cr.stroke().unwrap();
            draw_floating_handles(cr, zoom, f);
            cr.restore().unwrap();
        }
    }

    let st_draw = state.borrow();
    let selection = st_draw.selection.as_ref();

    if let Some(sel) = selection {
        cr.save().unwrap();
        cr.translate(pan_x, pan_y);
        cr.scale(zoom, zoom);
        cr.set_line_width(lw);
        match sel {
            Selection::Rect(sx, sy, sw, sh) => {
                cr.set_dash(&[dash, dash], 0.0);
                cr.set_source_rgba(1.0, 1.0, 1.0, 0.95);
                cr.rectangle(*sx as f64, *sy as f64, *sw as f64, *sh as f64);
                cr.stroke_preserve().unwrap();
                cr.set_source_rgba(0.0, 0.0, 0.0, 0.95);
                cr.set_dash(&[dash, dash], dash);
                cr.stroke().unwrap();
            }
            Selection::Region {
                width: rw,
                height: rh,
                mask,
                outline_segments,
                ..
            } => {
                if *rw == w && *rh == h && mask.len() == (w * h) as usize {
                    cr.new_path();
                    region_outline_segments_path(cr, outline_segments);
                    cr.set_source_rgba(1.0, 1.0, 1.0, 0.95);
                    cr.set_dash(&[dash, dash], 0.0);
                    cr.stroke_preserve().unwrap();
                    cr.set_source_rgba(0.0, 0.0, 0.0, 0.95);
                    cr.set_dash(&[dash, dash], dash);
                    cr.stroke().unwrap();
                }
            }
        }
        cr.restore().unwrap();
    }

    if let Some((tool, x0, y0, x1, y1)) = shape_preview {
        cr.save().unwrap();
        cr.translate(pan_x, pan_y);
        cr.scale(zoom, zoom);
        draw_shape_drag_preview(
            cr,
            tool,
            x0,
            y0,
            x1,
            y1,
            shape_preview_color,
            shape_filled,
            brush_size,
            brush_hardness,
            zoom,
        );
        cr.restore().unwrap();
    }
}

fn commit_floating(state: &mut AppState) {
    let Some(f) = state.floating.take() else {
        return;
    };
    state.floating_drag = None;
    state.floating_surface_cache = None;
    state.floating_surface_id = None;
    if anchor_floating_into_doc(&mut state.doc, &mut state.history, &f) {
        state.modified = true;
        state.bump_stack_revision();
    }
}

/// Anchor the floating selection of `tab_id` (active or parked) into its document.
/// Returns `true` if the tab had a floating selection.
fn commit_floating_for_tab(state: &mut AppState, tab_id: u64) -> bool {
    if tab_id == state.active_tab_id {
        let had = state.floating.is_some();
        commit_floating(state);
        return had;
    }
    let Some(d) = state
        .tabs
        .iter_mut()
        .find(|t| t.id == tab_id)
        .and_then(|t| t.inactive.as_mut())
    else {
        return false;
    };
    let Some(f) = d.floating.take() else {
        return false;
    };
    if anchor_floating_into_doc(&mut d.doc, &mut d.history, &f) {
        d.modified = true;
        d.document_visual_revision = d.document_visual_revision.wrapping_add(1);
        d.layers_stack_revision = d.layers_stack_revision.wrapping_add(1);
    }
    true
}

/// Rasterize `f` onto `doc`'s active layer, recording an undo entry.
/// Returns `true` if any pixels changed.
fn anchor_floating_into_doc(
    doc: &mut Document,
    history: &mut crate::document::History,
    f: &FloatingSelection,
) -> bool {
    let idx = doc.active_layer;
    let Some(layer) = doc.layers.get_mut(idx) else {
        return false;
    };
    let before = layer.pixels.clone();
    let trivial = f.angle_deg.rem_euclid(360.0).abs() < 1e-6
        && (f.scale_x - 1.0).abs() < 1e-6
        && (f.scale_y - 1.0).abs() < 1e-6
        && !f.flip_h
        && !f.flip_v;
    if trivial {
        paste_rect(
            layer,
            f.x.round() as i32,
            f.y.round() as i32,
            f.w,
            f.h,
            &f.data,
        );
    } else if let Some((px, py, rw, rh, buf)) = rasterize_floating_to_premul(f) {
        paste_rect(layer, px, py, rw, rh, &buf);
    } else {
        paste_rect(
            layer,
            f.x.round() as i32,
            f.y.round() as i32,
            f.w,
            f.h,
            &f.data,
        );
    }
    if layer.pixels != before {
        history.commit_change(idx, before);
        true
    } else {
        false
    }
}

fn selection_rect_clipped(
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
    doc_w: u32,
    doc_h: u32,
) -> Option<Selection> {
    let (rx, ry, rw, rh) = AppState::normalize_rect(x0, y0, x1, y1);
    let cx0 = rx.max(0);
    let cy0 = ry.max(0);
    let cx1 = (rx + rw).min(doc_w as i32);
    let cy1 = (ry + rh).min(doc_h as i32);
    if cx1 <= cx0 || cy1 <= cy0 {
        None
    } else {
        Some(Selection::Rect(cx0, cy0, cx1 - cx0, cy1 - cy0))
    }
}

fn brush_point_rect(x: f64, y: f64, radius: f64) -> (i32, i32, i32, i32) {
    let pad = radius.max(0.5) + 2.0;
    let x0 = (x - pad).floor() as i32;
    let y0 = (y - pad).floor() as i32;
    let x1 = (x + pad).ceil() as i32;
    let y1 = (y + pad).ceil() as i32;
    (x0, y0, (x1 - x0).max(1), (y1 - y0).max(1))
}

fn brush_segment_rect(x0: f64, y0: f64, x1: f64, y1: f64, radius: f64) -> (i32, i32, i32, i32) {
    let pad = radius.max(0.5) + 2.0;
    let rx0 = (x0.min(x1) - pad).floor() as i32;
    let ry0 = (y0.min(y1) - pad).floor() as i32;
    let rx1 = (x0.max(x1) + pad).ceil() as i32;
    let ry1 = (y0.max(y1) + pad).ceil() as i32;
    (rx0, ry0, (rx1 - rx0).max(1), (ry1 - ry0).max(1))
}

fn brush_quadratic_rect(
    x0: f64,
    y0: f64,
    cx: f64,
    cy: f64,
    x1: f64,
    y1: f64,
    radius: f64,
) -> (i32, i32, i32, i32) {
    let pad = radius.max(0.5) + 2.0;
    let rx0 = (x0.min(cx).min(x1) - pad).floor() as i32;
    let ry0 = (y0.min(cy).min(y1) - pad).floor() as i32;
    let rx1 = (x0.max(cx).max(x1) + pad).ceil() as i32;
    let ry1 = (y0.max(cy).max(y1) + pad).ceil() as i32;
    (rx0, ry0, (rx1 - rx0).max(1), (ry1 - ry0).max(1))
}

fn pixel_line_rect(x0: f64, y0: f64, x1: f64, y1: f64, size: f64) -> (i32, i32, i32, i32) {
    let pad = size.max(1.0) * 0.5 + 1.0;
    let rx0 = (x0.min(x1) - pad).floor() as i32;
    let ry0 = (y0.min(y1) - pad).floor() as i32;
    let rx1 = (x0.max(x1) + pad).ceil() as i32;
    let ry1 = (y0.max(y1) + pad).ceil() as i32;
    (rx0, ry0, (rx1 - rx0).max(1), (ry1 - ry0).max(1))
}

fn paint_brush_drag_sample(
    st: &mut AppState,
    wx: f64,
    wy: f64,
    last_sample: &RefCell<Option<(f64, f64)>>,
) -> bool {
    const EPS: f64 = 1e-4;
    if last_sample
        .borrow()
        .is_some_and(|(px, py)| (wx - px).abs() < EPS && (wy - py).abs() < EPS)
    {
        return false;
    }
    let (cx, cy) = st.widget_to_doc(wx, wy);
    let Some((lx, ly)) = st.last_doc_pos else {
        st.last_doc_pos = Some((cx, cy));
        *last_sample.borrow_mut() = Some((wx, wy));
        return false;
    };
    if st.tool == ToolKind::Pixel && cx.floor() == lx.floor() && cy.floor() == ly.floor() {
        *last_sample.borrow_mut() = Some((wx, wy));
        return false;
    }
    if (cx - lx).hypot(cy - ly) < 0.25 {
        *last_sample.borrow_mut() = Some((wx, wy));
        return false;
    }
    let eraser = st.tool == ToolKind::Eraser;
    let paint_color = if eraser {
        [0, 0, 0, 255]
    } else {
        st.active_paint_color()
    };
    let tool = st.tool;
    let radius = st.brush_size * 0.5;
    let hardness = st.brush_hardness;
    let pixel_size = st.brush_size;
    let mut next_dab_distance = st.stroke_next_dab_distance;
    let smooth_prev = st.stroke_smooth_prev_doc;
    let smooth_started = st.stroke_smooth_started;

    let undo_rect = match tool {
        ToolKind::Brush | ToolKind::Eraser => {
            if let Some((px, py)) = smooth_prev {
                let (sx, sy) = if smooth_started {
                    ((px + lx) * 0.5, (py + ly) * 0.5)
                } else {
                    (px, py)
                };
                let (ex, ey) = ((lx + cx) * 0.5, (ly + cy) * 0.5);
                brush_quadratic_rect(sx, sy, lx, ly, ex, ey, radius)
            } else {
                // First drag update: immediately draw P0 -> midpoint(P0, P1) for zero start lag.
                let (mx, my) = ((lx + cx) * 0.5, (ly + cy) * 0.5);
                brush_segment_rect(lx, ly, mx, my, radius)
            }
        }
        ToolKind::Pixel => pixel_line_rect(lx, ly, cx, cy, pixel_size),
        _ => return false,
    };
    st.capture_undo_rect(Some(undo_rect));

    let dirty = {
        let AppState {
            ref mut doc,
            ref stroke_paint_clip,
            ref mut brush_stamp_cache,
            ..
        } = *st;
        let Some(layer) = doc.active_layer_mut() else {
            return false;
        };
        let clip = stroke_paint_clip.as_ref();
        match tool {
            ToolKind::Brush | ToolKind::Eraser => {
                if let Some((px, py)) = smooth_prev {
                    let (sx, sy) = if smooth_started {
                        ((px + lx) * 0.5, (py + ly) * 0.5)
                    } else {
                        (px, py)
                    };
                    let (ex, ey) = ((lx + cx) * 0.5, (ly + cy) * 0.5);
                    stroke_quadratic_spaced_cached(
                        layer,
                        sx,
                        sy,
                        lx,
                        ly,
                        ex,
                        ey,
                        radius,
                        hardness,
                        paint_color,
                        eraser,
                        clip,
                        &mut next_dab_distance,
                        brush_stamp_cache,
                    )
                } else {
                    let (mx, my) = ((lx + cx) * 0.5, (ly + cy) * 0.5);
                    stroke_line_spaced_cached(
                        layer,
                        lx,
                        ly,
                        mx,
                        my,
                        radius,
                        hardness,
                        paint_color,
                        eraser,
                        clip,
                        &mut next_dab_distance,
                        brush_stamp_cache,
                    )
                }
            }
            ToolKind::Pixel => {
                stroke_line_square(layer, lx, ly, cx, cy, pixel_size, paint_color, false, clip)
            }
            _ => return false,
        }
    };
    st.stroke_next_dab_distance = next_dab_distance;
    if matches!(tool, ToolKind::Brush | ToolKind::Eraser) {
        st.stroke_smooth_prev_doc = Some((lx, ly));
        st.stroke_smooth_started = true;
    }
    st.last_doc_pos = Some((cx, cy));
    *last_sample.borrow_mut() = Some((wx, wy));
    st.modified = true;
    st.add_stroke_dirty_rect(dirty);
    true
}

fn flush_brush_smoothing(st: &mut AppState) -> bool {
    if !matches!(st.tool, ToolKind::Brush | ToolKind::Eraser) {
        return false;
    }
    let (Some((px, py)), Some((lx, ly))) = (st.stroke_smooth_prev_doc, st.last_doc_pos) else {
        return false;
    };
    let eraser = st.tool == ToolKind::Eraser;
    let paint_color = if eraser {
        [0, 0, 0, 255]
    } else {
        st.active_paint_color()
    };
    let radius = st.brush_size * 0.5;
    let hardness = st.brush_hardness;
    let (sx, sy) = if st.stroke_smooth_started {
        ((px + lx) * 0.5, (py + ly) * 0.5)
    } else {
        (px, py)
    };
    let mut next_dab_distance = st.stroke_next_dab_distance;
    st.capture_undo_rect(Some(brush_segment_rect(sx, sy, lx, ly, radius)));
    let dirty = {
        let AppState {
            ref mut doc,
            ref stroke_paint_clip,
            ref mut brush_stamp_cache,
            ..
        } = *st;
        let Some(layer) = doc.active_layer_mut() else {
            return false;
        };
        stroke_line_spaced_cached(
            layer,
            sx,
            sy,
            lx,
            ly,
            radius,
            hardness,
            paint_color,
            eraser,
            stroke_paint_clip.as_ref(),
            &mut next_dab_distance,
            brush_stamp_cache,
        )
    };
    st.stroke_next_dab_distance = next_dab_distance;
    st.modified = true;
    st.add_stroke_dirty_rect(dirty);
    true
}

fn finish_brush_stroke(
    st: &mut AppState,
    bpt: &RefCell<Option<gtk::TickCallbackId>>,
    bws: &RefCell<Option<(f64, f64)>>,
    lbs: &RefCell<Option<(f64, f64)>>,
) {
    remove_brush_paint_tick(bpt);
    flush_brush_smoothing(st);
    *bws.borrow_mut() = None;
    *lbs.borrow_mut() = None;
    // Flush the remaining dirty rect into the composite cache BEFORE ending the stroke so
    // mouse-up does NOT force a full-canvas recomposite on the next frame!
    let cache_synced = flush_pending_stroke_composite(st);
    st.commit_stroke_undo_with_revision(!cache_synced);
    st.stroke_dirty_rect = None;
    st.brush_stroke_in_progress = false;
    st.stroke_next_dab_distance = 0.0;
    st.stroke_smooth_prev_doc = None;
    st.stroke_smooth_started = false;
    st.stroke_paint_clip = None;
    st.last_doc_pos = None;
}

fn remove_brush_paint_tick(slot: &RefCell<Option<gtk::TickCallbackId>>) {
    if let Some(id) = slot.borrow_mut().take() {
        id.remove();
    }
}

/// While a brush stroke is active, GTK may deliver very few `GestureDrag::update` events (notably on
/// Wayland). Sampling each frame keeps strokes dense. Coordinates **must** match `drag_update`
/// (`press + offset`); using raw `device_position` + surface math disagrees with widget space and
/// produces broken, “laddered” strokes.
fn install_brush_paint_tick(
    canvas: &gtk::DrawingArea,
    gesture: &gtk::GestureDrag,
    state: &SharedState,
    canvas_cell: &CanvasCell,
    last_brush_widget: &Rc<RefCell<Option<(f64, f64)>>>,
    brush_widget_start: &Rc<RefCell<Option<(f64, f64)>>>,
    tick_slot: &Rc<RefCell<Option<gtk::TickCallbackId>>>,
) {
    remove_brush_paint_tick(tick_slot.as_ref());
    let st_c = state.clone();
    let cv_c = canvas_cell.clone();
    let lbs_c = last_brush_widget.clone();
    let bws_c = brush_widget_start.clone();
    let gesture_c = gesture.clone();
    let slot_c = tick_slot.clone();
    *tick_slot.borrow_mut() = Some(canvas.add_tick_callback(move |_w, _fc| {
        {
            let st = st_c.borrow();
            if !st.brush_stroke_in_progress
                || !matches!(
                    st.tool,
                    ToolKind::Brush | ToolKind::Eraser | ToolKind::Pixel
                )
            {
                *slot_c.borrow_mut() = None;
                return ControlFlow::Break;
            }
        }
        let Some((ox, oy)) = gesture_c.offset() else {
            return ControlFlow::Continue;
        };
        let Some((bx, by)) = *bws_c.borrow() else {
            return ControlFlow::Continue;
        };
        let wx = bx + ox;
        let wy = by + oy;
        let mut st = st_c.borrow_mut();
        let painted = paint_brush_drag_sample(&mut st, wx, wy, &lbs_c);
        drop(st);
        if painted {
            queue_canvas(&cv_c);
        }
        ControlFlow::Continue
    }));
}

fn setup_canvas_input(
    canvas: &gtk::DrawingArea,
    state: &SharedState,
    canvas_cell: &CanvasCell,
    color_preview_da_cell: &ColorPreviewDaCell,
    recent_swatches: &gtk::FlowBox,
    picker_ui_refresh: &PickerUiRefresh,
    title_cell: &WindowTitleCell,
) {
    let brush_widget_start: Rc<RefCell<Option<(f64, f64)>>> = Rc::new(RefCell::new(None));
    let last_brush_widget: Rc<RefCell<Option<(f64, f64)>>> = Rc::new(RefCell::new(None));
    let brush_paint_tick: Rc<RefCell<Option<gtk::TickCallbackId>>> = Rc::new(RefCell::new(None));
    let move_widget_start: Rc<RefCell<Option<(f64, f64)>>> = Rc::new(RefCell::new(None));
    let active_drag_btn: Rc<Cell<u32>> = Rc::new(Cell::new(0));

    let drag = gtk::GestureDrag::new();
    drag.set_button(0);
    let drag_brush_tick = drag.clone();
    let st_drag_begin = state.clone();
    let cv_drag = canvas_cell.clone();
    let cnv = canvas.clone();
    let bpt_begin = brush_paint_tick.clone();
    let bws = brush_widget_start.clone();
    let lbs_begin = last_brush_widget.clone();
    let mws_b = move_widget_start.clone();
    let cb_drag = color_preview_da_cell.clone();
    let recent_drag = recent_swatches.clone();
    let picker_drag = picker_ui_refresh.clone();
    let tc_begin = title_cell.clone();
    let adb_begin = active_drag_btn.clone();
    drag.connect_drag_begin(move |gesture, wx, wy| {
        cnv.grab_focus();
        let btn = gesture.current_button();
        let eff_btn = if btn == 0 { gdk::BUTTON_PRIMARY } else { btn };
        // Ignore middle-mouse (and extra buttons) so middle-click panning never paints or fills.
        if eff_btn != gdk::BUTTON_PRIMARY && eff_btn != gdk::BUTTON_SECONDARY {
            adb_begin.set(0);
            return;
        }
        adb_begin.set(eff_btn);

        let mut st = st_drag_begin.borrow_mut();
        st.pointer_drag_button = eff_btn;
        if st.floating.is_some() && st.tool != ToolKind::Move {
            commit_floating(&mut st);
        }
        let (dx, dy) = st.widget_to_doc(wx, wy);
        let mut eyedrop_updated = false;
        let mut recent_updated = false;
        let mut start_brush_paint_tick = false;
        let mut title_dirty = false;
        match st.tool {
            ToolKind::Brush | ToolKind::Eraser => {
                if st.doc.active_layer_ref().is_none() {
                    return;
                }
                st.stroke_paint_clip = if st.floating.is_none() {
                    st.selection.clone()
                } else {
                    None
                };
                let eraser = st.tool == ToolKind::Eraser;
                let color = if eraser {
                    [0, 0, 0, 255]
                } else {
                    st.active_paint_color()
                };
                if !eraser && push_recent_color(&mut st, color) {
                    recent_updated = true;
                }
                let radius = st.brush_size * 0.5;
                let hardness = st.brush_hardness;
                st.brush_stroke_in_progress = true;
                st.stroke_next_dab_distance = 0.0;
                st.stroke_smooth_prev_doc = None;
                st.stroke_smooth_started = false;
                st.begin_stroke_undo();
                st.capture_undo_rect(Some(brush_point_rect(dx, dy, radius)));
                st.ensure_stroke_composite_below();
                st.last_doc_pos = Some((dx, dy));
                *bws.borrow_mut() = Some((wx, wy));
                let dirty = {
                    let AppState {
                        ref mut doc,
                        ref stroke_paint_clip,
                        ref mut brush_stamp_cache,
                        ..
                    } = *st;
                    let layer = doc.active_layer_mut().expect("checked");
                    stamp_circle_cached(
                        layer,
                        dx,
                        dy,
                        radius,
                        hardness,
                        color,
                        eraser,
                        stroke_paint_clip.as_ref(),
                        brush_stamp_cache,
                    )
                };
                st.add_stroke_dirty_rect(dirty);
                *lbs_begin.borrow_mut() = Some((wx, wy));
                st.modified = true;
                title_dirty = true;
                start_brush_paint_tick = true;
            }
            ToolKind::Pixel => {
                if st.doc.active_layer_ref().is_none() {
                    return;
                }
                st.stroke_paint_clip = if st.floating.is_none() {
                    st.selection.clone()
                } else {
                    None
                };
                let color = st.active_paint_color();
                if push_recent_color(&mut st, color) {
                    recent_updated = true;
                }
                let size = st.brush_size;
                st.brush_stroke_in_progress = true;
                st.stroke_next_dab_distance = 0.0;
                st.stroke_smooth_prev_doc = None;
                st.stroke_smooth_started = false;
                st.begin_stroke_undo();
                st.capture_undo_rect(Some(brush_point_rect(dx, dy, size * 0.5)));
                st.ensure_stroke_composite_below();
                st.last_doc_pos = Some((dx, dy));
                *bws.borrow_mut() = Some((wx, wy));
                let dirty = {
                    let AppState {
                        ref mut doc,
                        ref stroke_paint_clip,
                        ..
                    } = *st;
                    let layer = doc.active_layer_mut().expect("checked");
                    stamp_square(
                        layer,
                        dx,
                        dy,
                        size,
                        color,
                        false,
                        stroke_paint_clip.as_ref(),
                    )
                };
                st.add_stroke_dirty_rect(dirty);
                *lbs_begin.borrow_mut() = Some((wx, wy));
                st.modified = true;
                title_dirty = true;
                start_brush_paint_tick = true;
            }
            ToolKind::Fill => {
                let fg = st.active_paint_color();
                let tol = st.fill_tolerance;
                let dw = st.doc.width;
                let dh = st.doc.height;
                let fill_clip = if st.floating.is_none() {
                    st.selection.clone()
                } else {
                    None
                };
                let xi = dx.floor() as i32;
                let yi = dy.floor() as i32;
                if xi >= 0 && yi >= 0 && xi < dw as i32 && yi < dh as i32 {
                    st.begin_full_undo();
                    if let Some(layer) = st.doc.active_layer_mut() {
                        let pv = straight_to_premul(&[fg[0], fg[1], fg[2], fg[3]]);
                        let fill = [pv[0], pv[1], pv[2], pv[3]];
                        let _ = flood_fill(
                            layer,
                            xi as u32,
                            yi as u32,
                            fill,
                            tol,
                            fill_clip.as_ref(),
                        );
                    }
                    if st.commit_stroke_undo() {
                        title_dirty = true;
                        if push_recent_color(&mut st, fg) {
                            recent_updated = true;
                        }
                    }
                }
            }
            ToolKind::Eyedropper => {
                let cw = st.doc.width;
                let ch = st.doc.height;
                let clen = (cw * ch * 4) as usize;
                let xi = dx.floor() as i32;
                let yi = dy.floor() as i32;
                let sampled = if st.brush_stroke_in_progress && st.below_cache_valid() {
                    let active = st.below_cache_active_layer;
                    let has_below = st.below_cache_has_content;
                    let AppState {
                        ref doc,
                        ref mut composite_cache_premul,
                        ref below_cache_buf,
                        ..
                    } = *st;
                    composite_cache_premul.resize(clen, 0);
                    let below_slice = if has_below {
                        Some(below_cache_buf.as_slice())
                    } else {
                        None
                    };
                    composite_layers_from_below_region_into(
                        composite_cache_premul,
                        cw,
                        ch,
                        &doc.layers,
                        active,
                        below_slice,
                        (xi, yi, 1, 1),
                    );
                    sample_composite_premul(composite_cache_premul, cw, ch, xi, yi)
                } else if !st.brush_stroke_in_progress
                    && st.composite_cache_at_revision == st.document_visual_revision
                    && st.composite_cache_premul.len() == clen
                {
                    sample_composite_premul(st.composite_cache_premul.as_slice(), cw, ch, xi, yi)
                } else {
                    let AppState {
                        ref doc,
                        ref mut composite_cache_premul,
                        ..
                    } = *st;
                    composite_cache_premul.resize(clen, 0);
                    composite_layers_into(composite_cache_premul, cw, ch, &doc.layers);
                    sample_composite_premul(composite_cache_premul.as_slice(), cw, ch, xi, yi)
                };
                if let Some(c) = sampled {
                    if st.pointer_drag_button == gdk::BUTTON_SECONDARY {
                        st.bg = c;
                        st.picker_target = ColorSlot::Right;
                    } else {
                        st.fg = c;
                        st.picker_target = ColorSlot::Left;
                        push_recent_color(&mut st, c);
                    }
                    let (h, _, _) = rgb_bytes_to_hsv(c);
                    st.picker_hue = h.rem_euclid(1.0);
                    eyedrop_updated = true;
                }
            }
            ToolKind::Line | ToolKind::Rect | ToolKind::Ellipse => {
                st.shape_drag_preview = None;
                st.drag_start_doc = Some((dx, dy));
            }
            ToolKind::SelectRect => {
                st.selection = None;
                st.drag_start_doc = Some((dx, dy));
            }
            ToolKind::MagicSelect => {
                let dw = st.doc.width;
                let dh = st.doc.height;
                let xi = dx.floor() as i32;
                let yi = dy.floor() as i32;
                if xi >= 0 && yi >= 0 && xi < dw as i32 && yi < dh as i32 {
                    if let Some(layer) = st.doc.active_layer_ref() {
                        let (mask, wand_bbox) =
                            flood_select_mask(layer, xi as u32, yi as u32, st.fill_tolerance);
                        if wand_bbox.is_some() {
                            let outline_segments = region_mask_outline_segments(&mask, dw, dh);
                            st.selection = Some(Selection::Region {
                                width: dw,
                                height: dh,
                                mask,
                                tight_bbox: wand_bbox,
                                outline_segments,
                            });
                        } else {
                            st.selection = None;
                        }
                    }
                } else {
                    st.selection = None;
                }
            }
            ToolKind::Hand => {
                *bws.borrow_mut() = Some((st.pan_x, st.pan_y));
                tool_cursors::set_canvas_grabbing(&cnv);
            }
            ToolKind::Move => {
                st.floating_drag = None;
                if let Some(f) = st.floating.clone() {
                    match float_press_at(dx, dy, st.zoom, &f) {
                        FloatPress::Outside => {
                            commit_floating(&mut st);
                            title_dirty = true;
                        }
                        FloatPress::Rotate => {
                            let (cx, cy) = floating_transform_center(&f);
                            let start_pointer_rad = (dy - cy).atan2(dx - cx);
                            st.floating_drag = Some(FloatingDrag::Rotate {
                                base_angle_deg: f.angle_deg,
                                start_pointer_rad,
                            });
                            *mws_b.borrow_mut() = Some((wx, wy));
                        }
                        FloatPress::Corner(i) => {
                            let m = floating_image_to_doc_matrix(&f);
                            let fw = f.w.max(1) as f64;
                            let fh = f.h.max(1) as f64;
                            let opp = (i + 2) % 4;
                            let (alx, aly) = corner_local(opp, fw, fh);
                            let anchor_doc = m.transform_point(alx, aly);
                            st.floating_drag = Some(FloatingDrag::ResizeCorner {
                                dragged_corner: i,
                                anchor_doc,
                            });
                            *mws_b.borrow_mut() = Some((wx, wy));
                        }
                        FloatPress::Edge(e) => {
                            let m = floating_image_to_doc_matrix(&f);
                            let fw = f.w.max(1) as f64;
                            let fh = f.h.max(1) as f64;
                            let (ax, ay) = edge_anchor_local_for_resize(e, fw, fh);
                            let anchor_doc = m.transform_point(ax, ay);
                            st.floating_drag = Some(FloatingDrag::ResizeEdge {
                                edge: e,
                                anchor_doc,
                            });
                            *mws_b.borrow_mut() = Some((wx, wy));
                        }
                        FloatPress::Body => {
                            st.floating_drag = Some(FloatingDrag::Move {
                                grab_off_x: dx - f.x,
                                grab_off_y: dy - f.y,
                            });
                            *mws_b.borrow_mut() = Some((wx, wy));
                        }
                    }
                }
                if st.floating.is_none() {
                    if let Some(sel) = st.selection.clone() {
                        if sel.contains_point(dx, dy) {
                            let li = st.doc.active_layer;
                            match sel {
                                Selection::Rect(sx, sy, sw, sh) => {
                                    let layer = match st.doc.active_layer_mut() {
                                        Some(l) => l,
                                        None => return,
                                    };
                                    let data = copy_rect(layer, sx, sy, sw, sh);
                                    let before = data.clone();
                                    clear_rect(layer, sx, sy, sw, sh);
                                    st.history.commit_rect_change(li, sx, sy, sw, sh, before);
                                    st.bump_stack_revision();
                                    st.floating = Some(FloatingSelection::new_lifted(
                                        sw, sh, data, sx as f64, sy as f64,
                                    ));
                                    st.selection = None;
                                    st.modified = true;
                                    title_dirty = true;
                                    st.floating_drag = Some(FloatingDrag::Move {
                                        grab_off_x: dx - sx as f64,
                                        grab_off_y: dy - sy as f64,
                                    });
                                    *mws_b.borrow_mut() = Some((wx, wy));
                                }
                                Selection::Region {
                                    width,
                                    height,
                                    mask,
                                    tight_bbox,
                                    outline_segments: _,
                                } => {
                                    if width != st.doc.width
                                        || height != st.doc.height
                                        || mask.len() != (width * height) as usize
                                    {
                                        return;
                                    }
                                    let Some((bx, by, bw, bh)) =
                                        region_tight_bbox_or_hint(&mask, width, height, tight_bbox)
                                    else {
                                        return;
                                    };
                                    let layer = match st.doc.active_layer_mut() {
                                        Some(l) => l,
                                        None => return,
                                    };
                                    let data = copy_region_masked(layer, &mask, bx, by, bw, bh);
                                    let before = copy_rect(layer, bx, by, bw, bh);
                                    clear_region_masked_rect(layer, &mask, bx, by, bw, bh);
                                    st.history.commit_rect_change(li, bx, by, bw, bh, before);
                                    st.bump_stack_revision();
                                    st.floating = Some(FloatingSelection::new_lifted(
                                        bw, bh, data, bx as f64, by as f64,
                                    ));
                                    st.selection = None;
                                    st.modified = true;
                                    title_dirty = true;
                                    st.floating_drag = Some(FloatingDrag::Move {
                                        grab_off_x: dx - bx as f64,
                                        grab_off_y: dy - by as f64,
                                    });
                                    *mws_b.borrow_mut() = Some((wx, wy));
                                }
                            }
                        }
                    }
                }
            }
        }
        drop(st);
        if title_dirty {
            sync_window_title(&st_drag_begin, &tc_begin);
        }
        if start_brush_paint_tick {
            install_brush_paint_tick(
                &cnv,
                &drag_brush_tick,
                &st_drag_begin,
                &cv_drag,
                &lbs_begin,
                &bws,
                &bpt_begin,
            );
        }
        if eyedrop_updated {
            if let Some(ref da) = *cb_drag.borrow() {
                picker_refresh_call(&picker_drag);
                da.queue_draw();
                refresh_recent_swatch_row(&recent_drag, &st_drag_begin, da, &picker_drag);
            }
        } else if recent_updated {
            if let Some(ref da) = *cb_drag.borrow() {
                refresh_recent_swatch_row(&recent_drag, &st_drag_begin, da, &picker_drag);
            }
        }
        queue_canvas(&cv_drag);
    });

    let st_drag_up = state.clone();
    let cv_up = canvas_cell.clone();
    let bws_up = brush_widget_start.clone();
    let lbs_up = last_brush_widget.clone();
    let mws_u = move_widget_start.clone();
    let adb_up = active_drag_btn.clone();
    drag.connect_drag_update(move |_g, ox, oy| {
        if adb_up.get() == 0 {
            return;
        }
        let mut st = st_drag_up.borrow_mut();
        let mut needs_draw = true;
        match st.tool {
            ToolKind::Brush | ToolKind::Eraser | ToolKind::Pixel => {
                let Some((bx, by)) = *bws_up.borrow() else {
                    return;
                };
                let cur_wx = bx + ox;
                let cur_wy = by + oy;
                needs_draw = paint_brush_drag_sample(&mut st, cur_wx, cur_wy, &lbs_up);
            }
            ToolKind::Line | ToolKind::Rect | ToolKind::Ellipse => {
                let Some((x0, y0)) = st.drag_start_doc else {
                    return;
                };
                let start_wx = x0 * st.zoom + st.pan_x;
                let start_wy = y0 * st.zoom + st.pan_y;
                let (cx, cy) = st.widget_to_doc(start_wx + ox, start_wy + oy);
                st.shape_drag_preview = Some((st.tool, x0, y0, cx, cy));
            }
            ToolKind::SelectRect => {
                let Some((x0, y0)) = st.drag_start_doc else {
                    return;
                };
                if ox.hypot(oy) < 3.0 {
                    st.selection = None;
                } else {
                    let start_wx = x0 * st.zoom + st.pan_x;
                    let start_wy = y0 * st.zoom + st.pan_y;
                    let (cx, cy) = st.widget_to_doc(start_wx + ox, start_wy + oy);
                    st.selection = selection_rect_clipped(x0, y0, cx, cy, st.doc.width, st.doc.height);
                }
            }
            ToolKind::Hand => {
                if let Some((px0, py0)) = *bws_up.borrow() {
                    st.pan_x = px0 + ox;
                    st.pan_y = py0 + oy;
                }
            }
            ToolKind::Move => {
                let Some((wpx, wpy)) = *mws_u.borrow() else {
                    return;
                };
                let (cx, cy) = st.widget_to_doc(wpx + ox, wpy + oy);
                let drag = st.floating_drag;
                if let (Some(ref mut f), Some(d)) = (&mut st.floating, drag) {
                    match d {
                        FloatingDrag::Move {
                            grab_off_x,
                            grab_off_y,
                        } => {
                            f.x = cx - grab_off_x;
                            f.y = cy - grab_off_y;
                        }
                        FloatingDrag::Rotate {
                            base_angle_deg,
                            start_pointer_rad,
                        } => {
                            let (pcx, pcy) = floating_transform_center(f);
                            let ang = (cy - pcy).atan2(cx - pcx);
                            f.angle_deg = base_angle_deg
                                + (ang - start_pointer_rad) * 180.0 / std::f64::consts::PI;
                        }
                        FloatingDrag::ResizeCorner {
                            dragged_corner,
                            anchor_doc,
                        } => {
                            apply_floating_resize_corner(f, dragged_corner, anchor_doc, (cx, cy));
                        }
                        FloatingDrag::ResizeEdge { edge, anchor_doc } => {
                            apply_floating_resize_edge(f, edge, anchor_doc, (cx, cy));
                        }
                    }
                }
            }
            _ => {
                needs_draw = false;
            }
        }
        drop(st);
        if needs_draw {
            queue_canvas(&cv_up);
        }
    });

    let st_drag_end = state.clone();
    let cv_drag_end = canvas_cell.clone();
    let cnv3 = canvas.clone();
    let bws_end = brush_widget_start.clone();
    let lbs_end = last_brush_widget.clone();
    let bpt_end = brush_paint_tick.clone();
    let mws_e = move_widget_start.clone();
    let tc_end = title_cell.clone();
    let adb_end = active_drag_btn.clone();
    let cb_end = color_preview_da_cell.clone();
    let recent_end = recent_swatches.clone();
    let picker_end = picker_ui_refresh.clone();
    drag.connect_drag_end(move |_g, ox, oy| {
        if adb_end.replace(0) == 0 {
            return;
        }
        let mut st = st_drag_end.borrow_mut();
        let mut title_dirty = false;
        let mut recent_updated = false;
        match st.tool {
            ToolKind::Brush | ToolKind::Eraser | ToolKind::Pixel => {
                finish_brush_stroke(&mut st, bpt_end.as_ref(), bws_end.as_ref(), lbs_end.as_ref());
                title_dirty = true;
            }
            ToolKind::Line | ToolKind::Rect | ToolKind::Ellipse => {
                st.shape_drag_preview = None;
                if let Some((sx, sy)) = st.drag_start_doc {
                    let shape_clip = if st.floating.is_none() {
                        st.selection.clone()
                    } else {
                        None
                    };
                    let start_wx = sx * st.zoom + st.pan_x;
                    let start_wy = sy * st.zoom + st.pan_y;
                    let (cx, cy) = st.widget_to_doc(start_wx + ox, start_wy + oy);
                    let tool = st.tool;
                    let color = st.active_paint_color();
                    let filled = st.shape_filled;
                    let r = st.brush_size * 0.5;
                    let h = st.brush_hardness;
                    st.begin_stroke_undo();
                    st.capture_undo_rect(Some(brush_segment_rect(sx, sy, cx, cy, r)));
                    {
                        let AppState {
                            ref mut doc,
                            ref mut brush_stamp_cache,
                            ..
                        } = *st;
                        if let Some(layer) = doc.active_layer_mut() {
                            let clip = shape_clip.as_ref();
                            match tool {
                                ToolKind::Line => {
                                    let _ = draw_line_capsule(
                                        layer,
                                        sx,
                                        sy,
                                        cx,
                                        cy,
                                        r,
                                        h,
                                        color,
                                        false,
                                        clip,
                                        brush_stamp_cache,
                                    );
                                }
                                ToolKind::Rect => {
                                    let _ = draw_rect_outline(
                                        layer,
                                        sx,
                                        sy,
                                        cx,
                                        cy,
                                        r,
                                        h,
                                        color,
                                        filled,
                                        false,
                                        clip,
                                        brush_stamp_cache,
                                    );
                                }
                                ToolKind::Ellipse => {
                                    let _ = draw_ellipse(
                                        layer,
                                        sx,
                                        sy,
                                        cx,
                                        cy,
                                        r,
                                        h,
                                        color,
                                        filled,
                                        false,
                                        clip,
                                        brush_stamp_cache,
                                    );
                                }
                                _ => {}
                            }
                        }
                    }
                    if st.commit_stroke_undo() {
                        title_dirty = true;
                        if push_recent_color(&mut st, color) {
                            recent_updated = true;
                        }
                    }
                }
                st.drag_start_doc = None;
            }
            ToolKind::SelectRect => {
                if let Some((sx, sy)) = st.drag_start_doc {
                    if ox.hypot(oy) < 3.0 {
                        st.selection = None;
                    } else {
                        let start_wx = sx * st.zoom + st.pan_x;
                        let start_wy = sy * st.zoom + st.pan_y;
                        let (cx, cy) = st.widget_to_doc(start_wx + ox, start_wy + oy);
                        st.selection =
                            selection_rect_clipped(sx, sy, cx, cy, st.doc.width, st.doc.height);
                    }
                }
                st.drag_start_doc = None;
            }
            ToolKind::Hand => {
                *bws_end.borrow_mut() = None;
            }
            ToolKind::Move => {
                st.floating_drag = None;
                st.drag_start_doc = None;
                *mws_e.borrow_mut() = None;
            }
            _ => {}
        }
        let tool = st.tool;
        drop(st);
        if title_dirty {
            sync_window_title(&st_drag_end, &tc_end);
        }
        if recent_updated {
            if let Some(ref da) = *cb_end.borrow() {
                refresh_recent_swatch_row(&recent_end, &st_drag_end, da, &picker_end);
            }
        }
        tool_cursors::sync_canvas_tool_cursor(&cnv3, tool);
        queue_canvas(&cv_drag_end);
    });

    // Clean up if GTK cancels the gesture (focus loss, Alt+Tab, popup) so stroke state & tick never leak.
    let st_cancel = state.clone();
    let cv_cancel = canvas_cell.clone();
    let cnv_cancel = canvas.clone();
    let bws_cancel = brush_widget_start.clone();
    let lbs_cancel = last_brush_widget.clone();
    let bpt_cancel = brush_paint_tick.clone();
    let mws_cancel = move_widget_start.clone();
    let adb_cancel = active_drag_btn.clone();
    let tc_cancel = title_cell.clone();
    drag.connect_cancel(move |_, _| {
        if adb_cancel.replace(0) == 0 {
            return;
        }
        let mut st = st_cancel.borrow_mut();
        if st.brush_stroke_in_progress {
            finish_brush_stroke(
                &mut st,
                bpt_cancel.as_ref(),
                bws_cancel.as_ref(),
                lbs_cancel.as_ref(),
            );
        }
        st.shape_drag_preview = None;
        st.drag_start_doc = None;
        st.floating_drag = None;
        *bws_cancel.borrow_mut() = None;
        *lbs_cancel.borrow_mut() = None;
        *mws_cancel.borrow_mut() = None;
        let tool = st.tool;
        drop(st);
        sync_window_title(&st_cancel, &tc_cancel);
        tool_cursors::sync_canvas_tool_cursor(&cnv_cancel, tool);
        queue_canvas(&cv_cancel);
    });

    let motion = gtk::EventControllerMotion::new();
    motion.set_propagation_phase(gtk::PropagationPhase::Capture);
    let st_m = state.clone();
    let cv_m = canvas_cell.clone();
    let cnv_m = canvas.clone();
    let middle_pan = Rc::new(std::cell::Cell::new(false));
    let last = Rc::new(RefCell::new(None::<(f64, f64)>));
    let last_c = last.clone();
    motion.connect_motion(move |ec, x, y| {
        let mask = ec.current_event_state();
        let m2 = mask.contains(gdk::ModifierType::BUTTON2_MASK);
        if middle_pan.get() && !m2 {
            middle_pan.set(false);
            tool_cursors::sync_canvas_tool_cursor(&cnv_m, st_m.borrow().tool);
        }
        if m2 {
            if !middle_pan.get() {
                middle_pan.set(true);
                tool_cursors::set_canvas_grabbing(&cnv_m);
            }
            let Some((lx, ly)) = *last_c.borrow() else {
                *last_c.borrow_mut() = Some((x, y));
                return;
            };
            let mut st = st_m.borrow_mut();
            st.pan_x += x - lx;
            st.pan_y += y - ly;
            *last_c.borrow_mut() = Some((x, y));
            drop(st);
            queue_canvas(&cv_m);
            return;
        }
        *last_c.borrow_mut() = Some((x, y));
    });
    let drag_reset = drag.clone();
    if let Some(ref chrome) = *title_cell.borrow() {
        *chrome.cancel_canvas_input.borrow_mut() = Some(Rc::new(move || {
            drag_reset.reset();
        }));
    }

    canvas.add_controller(motion);
    canvas.add_controller(drag);

    let scroll = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::VERTICAL);
    let st_s = state.clone();
    let cv_s = canvas_cell.clone();
    let last_s = last.clone();
    let cnv_s = canvas.clone();
    scroll.connect_scroll(move |_ec, _dx, dy| {
        let (x, y) = last_s
            .borrow()
            .unwrap_or((cnv_s.width() as f64 / 2.0, cnv_s.height() as f64 / 2.0));
        let mut st = st_s.borrow_mut();
        let factor = if dy > 0.0 { 1.0 / 1.1 } else { 1.1 };
        let old_z = st.zoom;
        st.zoom = (st.zoom * factor).clamp(0.05, 32.0);
        let doc_x = (x - st.pan_x) / old_z;
        let doc_y = (y - st.pan_y) / old_z;
        st.pan_x = x - doc_x * st.zoom;
        st.pan_y = y - doc_y * st.zoom;
        drop(st);
        queue_canvas(&cv_s);
        glib::Propagation::Stop
    });
    canvas.add_controller(scroll);
}

fn cut_selection(state: &SharedState) -> bool {
    let mut st = state.borrow_mut();
    if let Some(f) = st.floating.take() {
        st.floating_drag = None;
        st.floating_surface_cache = None;
        st.floating_surface_id = None;
        let (sw, sh, data) = if f.angle_deg.rem_euclid(360.0).abs() < 1e-6
            && (f.scale_x - 1.0).abs() < 1e-6
            && (f.scale_y - 1.0).abs() < 1e-6
            && !f.flip_h
            && !f.flip_v
        {
            (f.w, f.h, f.data)
        } else if let Some((_, _, rw, rh, buf)) = rasterize_floating_to_premul(&f) {
            (rw, rh, buf)
        } else {
            (f.w, f.h, f.data)
        };
        st.clipboard = Some((sw, sh, data.clone()));
        st.modified = true;
        drop(st);
        write_system_clipboard_premul(sw, sh, &data);
        return true;
    }
    let Some(sel) = st.selection.clone() else {
        return false;
    };
    let idx = st.doc.active_layer;
    let Some(layer) = st.doc.layers.get_mut(idx) else {
        return false;
    };
    let undo_rect;
    let before;
    let clip_tuple;
    match sel {
        Selection::Rect(sx, sy, sw, sh) => {
            let data = copy_rect(layer, sx, sy, sw, sh);
            before = data.clone();
            undo_rect = (sx, sy, sw, sh);
            clear_rect(layer, sx, sy, sw, sh);
            clip_tuple = (sw, sh, data);
        }
        Selection::Region {
            width,
            height,
            mask,
            tight_bbox,
            outline_segments: _,
        } => {
            if width != layer.width
                || height != layer.height
                || mask.len() != (width * height) as usize
            {
                return false;
            }
            let Some((bx, by, bw, bh)) =
                region_tight_bbox_or_hint(&mask, width, height, tight_bbox)
            else {
                return false;
            };
            let data = copy_region_masked(layer, &mask, bx, by, bw, bh);
            before = copy_rect(layer, bx, by, bw, bh);
            undo_rect = (bx, by, bw, bh);
            clear_region_masked_rect(layer, &mask, bx, by, bw, bh);
            clip_tuple = (bw, bh, data);
        }
    }
    let (cw, ch, cdata) = clip_tuple;
    st.clipboard = Some((cw, ch, cdata.clone()));
    let (x, y, w, h) = undo_rect;
    st.history.commit_rect_change(idx, x, y, w, h, before);
    st.selection = None;
    st.modified = true;
    st.bump_stack_revision();
    drop(st);
    write_system_clipboard_premul(cw, ch, &cdata);
    true
}

fn erase_selection(state: &SharedState) -> bool {
    let mut st = state.borrow_mut();
    if st.floating.take().is_some() {
        st.floating_drag = None;
        st.floating_surface_cache = None;
        st.floating_surface_id = None;
        st.modified = true;
        return true;
    }
    let Some(sel) = st.selection.clone() else {
        return false;
    };
    let idx = st.doc.active_layer;
    let Some(layer) = st.doc.layers.get_mut(idx) else {
        return false;
    };
    let undo_rect;
    let before;
    match sel {
        Selection::Rect(sx, sy, sw, sh) => {
            before = copy_rect(layer, sx, sy, sw, sh);
            undo_rect = (sx, sy, sw, sh);
            clear_rect(layer, sx, sy, sw, sh);
        }
        Selection::Region {
            width,
            height,
            mask,
            tight_bbox,
            ..
        } => {
            if width != layer.width
                || height != layer.height
                || mask.len() != (width * height) as usize
            {
                return false;
            }
            let Some((bx, by, bw, bh)) =
                region_tight_bbox_or_hint(&mask, width, height, tight_bbox)
            else {
                return false;
            };
            before = copy_rect(layer, bx, by, bw, bh);
            undo_rect = (bx, by, bw, bh);
            clear_region_masked_rect(layer, &mask, bx, by, bw, bh);
        }
    }
    let (x, y, w, h) = undo_rect;
    st.history.commit_rect_change(idx, x, y, w, h, before);
    st.selection = None;
    st.modified = true;
    st.bump_stack_revision();
    true
}

fn write_system_clipboard_premul(sw: i32, sh: i32, data: &[u8]) {
    if sw <= 0 || sh <= 0 {
        return;
    }
    let straight = premul_to_straight_rgba(data);
    let bytes = glib::Bytes::from_owned(straight);
    let texture = gdk::MemoryTexture::new(
        sw,
        sh,
        gdk::MemoryFormat::R8g8b8a8,
        &bytes,
        (sw * 4) as usize,
    );
    if let Some(display) = gdk::Display::default() {
        display.clipboard().set_texture(&texture);
    }
}

fn copy_selection(state: &SharedState) {
    let mut st = state.borrow_mut();
    if let Some(ref f) = st.floating {
        let (sw, sh, data) = if f.angle_deg.rem_euclid(360.0).abs() < 1e-6
            && (f.scale_x - 1.0).abs() < 1e-6
            && (f.scale_y - 1.0).abs() < 1e-6
            && !f.flip_h
            && !f.flip_v
        {
            (f.w, f.h, f.data.clone())
        } else if let Some((_, _, rw, rh, buf)) = rasterize_floating_to_premul(f) {
            (rw, rh, buf)
        } else {
            (f.w, f.h, f.data.clone())
        };
        st.clipboard = Some((sw, sh, data.clone()));
        drop(st);
        write_system_clipboard_premul(sw, sh, &data);
        return;
    }
    let Some(sel) = st.selection.clone() else {
        return;
    };
    let Some(layer) = st.doc.active_layer_ref() else {
        return;
    };
    let (sw, sh, data) = match sel {
        Selection::Rect(sx, sy, sw, sh) => {
            let data = copy_rect(layer, sx, sy, sw, sh);
            (sw, sh, data)
        }
        Selection::Region {
            width,
            height,
            mask,
            tight_bbox,
            outline_segments: _,
        } => {
            if width != layer.width
                || height != layer.height
                || mask.len() != (width * height) as usize
            {
                return;
            }
            let Some((bx, by, bw, bh)) =
                region_tight_bbox_or_hint(&mask, width, height, tight_bbox)
            else {
                return;
            };
            let data = copy_region_masked(layer, &mask, bx, by, bw, bh);
            (bw, bh, data)
        }
    };
    st.clipboard = Some((sw, sh, data.clone()));
    drop(st);
    write_system_clipboard_premul(sw, sh, &data);
}

fn paste_clipboard_center(
    state: &SharedState,
    tool_dd_cell: &ToolDdCell,
    title_cell: &WindowTitleCell,
) {
    let clip = state.borrow().clipboard.clone();
    let Some((sw, sh, data)) = clip else {
        return;
    };
    let mut st = state.borrow_mut();
    commit_floating(&mut st);
    let w = st.doc.width as i32;
    let h = st.doc.height as i32;
    let x = ((w - sw) / 2) as f64;
    let y = ((h - sh) / 2) as f64;
    st.floating = Some(FloatingSelection::new_pasted(sw, sh, data, x, y));
    st.selection = None;
    st.tool = ToolKind::Move;
    // An uncommitted paste is unsaved work: make close/quit prompt before discarding it.
    st.modified = true;
    drop(st);
    if let Some(ref dd) = *tool_dd_cell.borrow() {
        dd.set_selected(10);
    }
    sync_window_title(state, title_cell);
}

fn paste_image_data(
    state: &SharedState,
    tool_dd_cell: &ToolDdCell,
    title_cell: &WindowTitleCell,
    w: u32,
    h: u32,
    premul_data: Vec<u8>,
) {
    let mut st = state.borrow_mut();
    commit_floating(&mut st);
    let doc_w = st.doc.width as i32;
    let doc_h = st.doc.height as i32;
    let x = ((doc_w - w as i32) / 2).max(0) as f64;
    let y = ((doc_h - h as i32) / 2).max(0) as f64;
    st.floating = Some(FloatingSelection::new_pasted(
        w as i32,
        h as i32,
        premul_data,
        x,
        y,
    ));
    st.selection = None;
    st.tool = ToolKind::Move;
    // An uncommitted paste is unsaved work: make close/quit prompt before discarding it.
    st.modified = true;
    drop(st);
    if let Some(ref dd) = *tool_dd_cell.borrow() {
        dd.set_selected(10);
    }
    sync_window_title(state, title_cell);
}

fn show_paste_oversize_dialog(
    window: &libadwaita::ApplicationWindow,
    state: &SharedState,
    tool_dd_cell: &ToolDdCell,
    canvas_cell: &CanvasCell,
    layers_cell: &LayersCell,
    title_cell: &WindowTitleCell,
    img_w: u32,
    img_h: u32,
    premul_data: Vec<u8>,
) {
    let doc_w = state.borrow().doc.width;
    let doc_h = state.borrow().doc.height;
    let data = Rc::new(premul_data);

    let d = libadwaita::Window::builder()
        .transient_for(window)
        .modal(true)
        .title("Paste image")
        .default_width(400)
        .default_height(160)
        .build();

    let msg = gtk::Label::new(Some(&format!(
        "Image ({img_w}×{img_h}) is larger than the canvas ({doc_w}×{doc_h})."
    )));
    msg.set_wrap(true);

    let cancel = gtk::Button::with_label("Cancel");
    let paste_anyway = gtk::Button::with_label("Paste anyway");
    let expand = gtk::Button::with_label("Expand canvas");
    expand.add_css_class("suggested-action");

    let btn_row = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(8)
        .halign(gtk::Align::End)
        .build();
    btn_row.append(&cancel);
    btn_row.append(&paste_anyway);
    btn_row.append(&expand);

    let bx = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .margin_top(16)
        .margin_bottom(16)
        .margin_start(16)
        .margin_end(16)
        .spacing(16)
        .build();
    bx.append(&msg);
    bx.append(&btn_row);
    d.set_content(Some(&bx));

    let dw = d.clone();
    cancel.connect_clicked(move |_| dw.close());

    let st = state.clone();
    let td = tool_dd_cell.clone();
    let cv = canvas_cell.clone();
    let tc = title_cell.clone();
    let data_c = data.clone();
    let dw = d.clone();
    paste_anyway.connect_clicked(move |_| {
        paste_image_data(&st, &td, &tc, img_w, img_h, (*data_c).clone());
        queue_canvas(&cv);
        dw.close();
    });

    let st = state.clone();
    let td = tool_dd_cell.clone();
    let cv = canvas_cell.clone();
    let lc = layers_cell.clone();
    let tc = title_cell.clone();
    let dw = d.clone();
    expand.connect_clicked(move |_| {
        {
            let mut s = st.borrow_mut();
            let new_w = s.doc.width.max(img_w);
            let new_h = s.doc.height.max(img_h);
            s.doc.resize_canvas(new_w, new_h);
            s.history.clear();
            s.modified = true;
            s.bump_stack_revision();
        }
        paste_image_data(&st, &td, &tc, img_w, img_h, (*data).clone());
        zoom_to_fit(&st, &cv);
        refresh_layers_list(&st, &lc, &cv, &tc);
        queue_canvas(&cv);
        dw.close();
    });

    d.present();
}

fn try_paste_system_clipboard(
    window: &libadwaita::ApplicationWindow,
    state: &SharedState,
    tool_dd_cell: &ToolDdCell,
    canvas_cell: &CanvasCell,
    layers_cell: &LayersCell,
    title_cell: &WindowTitleCell,
) {
    let Some(display) = gdk::Display::default() else {
        paste_clipboard_center(state, tool_dd_cell, title_cell);
        queue_canvas(canvas_cell);
        return;
    };
    let clipboard = display.clipboard();

    let win = window.clone();
    let st = state.clone();
    let td = tool_dd_cell.clone();
    let cv = canvas_cell.clone();
    let lc = layers_cell.clone();
    let tc = title_cell.clone();

    clipboard.read_texture_async(None::<&gio::Cancellable>, move |result| match result {
        Ok(Some(texture)) => {
            let png_bytes = texture.save_to_png_bytes();
            match image::load_from_memory(&png_bytes) {
                Ok(img) => {
                    let rgba = img.to_rgba8();
                    let (iw, ih) = rgba.dimensions();
                    let premul = straight_to_premul(rgba.as_raw());

                    let doc_w = st.borrow().doc.width;
                    let doc_h = st.borrow().doc.height;

                    if iw > doc_w || ih > doc_h {
                        show_paste_oversize_dialog(&win, &st, &td, &cv, &lc, &tc, iw, ih, premul);
                    } else {
                        paste_image_data(&st, &td, &tc, iw, ih, premul);
                        queue_canvas(&cv);
                    }
                }
                Err(_) => {
                    paste_clipboard_center(&st, &td, &tc);
                    queue_canvas(&cv);
                }
            }
        }
        _ => {
            paste_clipboard_center(&st, &td, &tc);
            queue_canvas(&cv);
        }
    });
}

fn menu_ui_dark() -> bool {
    libadwaita::StyleManager::default().is_dark()
}

/// Two leading spaces on header menubar menu labels (extra separation after icons).
fn menu_label_with_leading_spaces(label: &str) -> String {
    format!("  {label}")
}

fn menu_row_with_icon(
    label: &str,
    detailed_action: &str,
    icon_alias: &str,
    ui_dark: bool,
) -> gio::MenuItem {
    let label = menu_label_with_leading_spaces(label);
    let item = gio::MenuItem::new(Some(&label), Some(detailed_action));
    item.set_icon(&crate::menu_icons::menu_bar_icon_texture(
        icon_alias, ui_dark,
    ));
    item
}

/// Top-level `GtkPopoverMenuBar` section (File / Canvas / Settings): no leading spaces.
fn menu_root_submenu_row(
    label: &str,
    submenu: &gio::Menu,
    icon_alias: &str,
    ui_dark: bool,
) -> gio::MenuItem {
    let item = gio::MenuItem::new_submenu(Some(label), submenu);
    item.set_icon(&crate::menu_icons::menu_bar_icon_texture(
        icon_alias, ui_dark,
    ));
    item
}

/// Submenu row inside a popover (Recent Files, theme, palettes, …): leading spaces after icon.
fn menu_submenu_row(
    label: &str,
    submenu: &gio::Menu,
    icon_alias: &str,
    ui_dark: bool,
) -> gio::MenuItem {
    let label = menu_label_with_leading_spaces(label);
    let item = gio::MenuItem::new_submenu(Some(&label), submenu);
    item.set_icon(&crate::menu_icons::menu_bar_icon_texture(
        icon_alias, ui_dark,
    ));
    item
}

/// Horizontal gap between menu icon and label (px).
const MENU_ICON_LABEL_GAP_PX: i32 = 28;

/// GTK 4 keeps menu row icon widgets invisible by default; icons are still attached to the model.
fn reveal_popover_menu_icons(widget: &gtk::Widget) {
    if let Some(img) = widget.downcast_ref::<gtk::Image>() {
        img.set_visible(true);
        if img.paintable().is_some() {
            img.set_pixel_size(32);
            img.set_margin_end(MENU_ICON_LABEL_GAP_PX);
        }
    }
    if let Some(pic) = widget.downcast_ref::<gtk::Picture>() {
        pic.set_visible(true);
        pic.set_margin_end(MENU_ICON_LABEL_GAP_PX);
    }
    let mut c = widget.first_child();
    while let Some(child) = c {
        reveal_popover_menu_icons(&child);
        c = child.next_sibling();
    }
}

/// `GtkPopoverMenuBar` uses private `item` widgets (not `GtkMenuButton`). Find every `GtkPopover*` in the subtree.
fn find_first_popover_in_subtree(w: &gtk::Widget) -> Option<gtk::Popover> {
    if let Some(pm) = w.downcast_ref::<gtk::PopoverMenu>() {
        return Some(pm.clone().upcast());
    }
    if let Some(p) = w.downcast_ref::<gtk::Popover>() {
        return Some(p.clone());
    }
    let mut c = w.first_child();
    while let Some(ch) = c {
        if let Some(found) = find_first_popover_in_subtree(&ch) {
            return Some(found);
        }
        c = ch.next_sibling();
    }
    None
}

/// `GtkPopoverMenu` nested layout always includes a `GtkStackSidebar`; for a flat menu (Canvas)
/// the sidebar is empty but still reserves width. Hide it so rows align with File/Settings.
fn collapse_canvas_popover_empty_sidebar(pop: &gtk::Popover) {
    if !pop.has_css_class("wp-menubar-canvas-popover") {
        return;
    }
    fn walk(w: &gtk::Widget) {
        if let Some(side) = w.downcast_ref::<gtk::StackSidebar>() {
            side.set_visible(false);
        }
        let mut c = w.first_child();
        while let Some(ch) = c {
            walk(&ch);
            c = ch.next_sibling();
        }
    }
    walk(pop.upcast_ref());
    if let Some(ch) = pop.child() {
        walk(&ch);
    }
}

fn wire_popover_for_menubar_icons(pop: &gtk::Popover) {
    if pop.has_css_class("wp-menubar-popover-icons-wired") {
        return;
    }
    pop.add_css_class("wp-menubar-popover-icons-wired");

    let pop_for_map = pop.clone();
    pop.connect_map(move |_| {
        reveal_popover_menu_icons(pop_for_map.upcast_ref());
        collapse_canvas_popover_empty_sidebar(&pop_for_map);
        let p_idle = pop_for_map.clone();
        glib::idle_add_local_once(move || {
            reveal_popover_menu_icons(p_idle.upcast_ref());
            collapse_canvas_popover_empty_sidebar(&p_idle);
        });
    });

    if let Some(pm) = pop.downcast_ref::<gtk::PopoverMenu>() {
        let pm_for_sub = pm.clone();
        pm.connect_visible_submenu_notify(move |_| {
            reveal_popover_menu_icons(pm_for_sub.upcast_ref());
            collapse_canvas_popover_empty_sidebar(pm_for_sub.upcast_ref());
            let p_idle = pm_for_sub.clone();
            glib::idle_add_local_once(move || {
                reveal_popover_menu_icons(p_idle.upcast_ref());
                collapse_canvas_popover_empty_sidebar(p_idle.upcast_ref());
            });
        });
    }
}

fn wire_popovers_in_menubar_subtree(w: &gtk::Widget) {
    if let Some(pm) = w.downcast_ref::<gtk::PopoverMenu>() {
        wire_popover_for_menubar_icons(pm.upcast_ref());
    } else if let Some(pop) = w.downcast_ref::<gtk::Popover>() {
        wire_popover_for_menubar_icons(pop);
    }
    let mut c = w.first_child();
    while let Some(ch) = c {
        wire_popovers_in_menubar_subtree(&ch);
        c = ch.next_sibling();
    }
}

fn wire_popover_menu_bar_row_icons(menubar: &gtk::PopoverMenuBar) {
    wire_popovers_in_menubar_subtree(menubar.upcast_ref());
}

/// Second top-level bar item is Canvas (matches `build_menu_model` order: File, Canvas, Settings).
fn tag_canvas_menubar_popover(menubar: &gtk::PopoverMenuBar) {
    let mut c = menubar.first_child();
    let mut i = 0i32;
    while let Some(item) = c {
        item.remove_css_class("wp-menubar-canvas-item");
        if let Some(pop) = find_first_popover_in_subtree(&item) {
            pop.remove_css_class("wp-menubar-canvas-popover");
        }
        if i == 1 {
            item.add_css_class("wp-menubar-canvas-item");
            if let Some(pop) = find_first_popover_in_subtree(&item) {
                pop.add_css_class("wp-menubar-canvas-popover");
            }
        }
        i += 1;
        c = item.next_sibling();
    }
}

fn setup_header_menubar_popovers(menubar: &gtk::PopoverMenuBar) {
    tag_canvas_menubar_popover(menubar);
    wire_popover_menu_bar_row_icons(menubar);
    let mb = menubar.clone();
    glib::idle_add_local_once(move || {
        tag_canvas_menubar_popover(&mb);
        wire_popover_menu_bar_row_icons(&mb);
    });
}

fn recent_file_menu_label(path: &Path) -> String {
    path.file_name()
        .and_then(|n| n.to_str())
        .map(str::to_owned)
        .unwrap_or_else(|| path.to_string_lossy().into_owned())
}

fn refresh_recent_files_menu(menu: &gio::Menu, state: &AppState, ui_dark: bool) {
    while menu.n_items() > 0 {
        menu.remove(0);
    }
    for path in &state.recent_files {
        let label = menu_label_with_leading_spaces(&recent_file_menu_label(path));
        let item = gio::MenuItem::new(Some(&label), None);
        let ps = path.to_string_lossy();
        let v = ps.as_ref().to_variant();
        item.set_action_and_target_value(Some("win.open_recent"), Some(&v));
        item.set_icon(&crate::menu_icons::menu_bar_icon_texture("image", ui_dark));
        menu.append_item(&item);
    }
}

fn open_documents_from_paths(
    window: &libadwaita::ApplicationWindow,
    paths: Vec<PathBuf>,
    state: &SharedState,
    layers_cell: &LayersCell,
    canvas: &CanvasCell,
    recent_menu: &gio::Menu,
    title_cell: &WindowTitleCell,
) {
    let mut unique_paths: Vec<PathBuf> = Vec::new();
    for p in paths {
        if !unique_paths.iter().any(|existing| existing == &p) {
            unique_paths.push(p);
        }
    }
    if unique_paths.is_empty() {
        return;
    }
    let mut last_existing_id: Option<u64> = None;
    let mut to_load: Vec<PathBuf> = Vec::new();
    {
        let st = state.borrow();
        for p in unique_paths {
            if let Some(existing_id) = st.find_tab_by_path(&p) {
                last_existing_id = Some(existing_id);
            } else {
                to_load.push(p);
            }
        }
    }
    if to_load.is_empty() {
        if let Some(existing_id) = last_existing_id {
            select_tab_by_id(existing_id, state, layers_cell, canvas, title_cell);
        }
        return;
    }

    let st = state.clone();
    let lc = layers_cell.clone();
    let cv = canvas.clone();
    let recent_m = recent_menu.clone();
    let tc = title_cell.clone();
    let win = window.clone();
    spawn_background_task(
        move || {
            to_load
                .into_iter()
                .map(|path_work| {
                    let is_ora = path_work
                        .extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("ora"));
                    let res = if is_ora {
                        Document::load_ora(&path_work)
                    } else {
                        Document::load_raster_image(&path_work)
                    };
                    (path_work, res)
                })
                .collect::<Vec<_>>()
        },
        move |results| {
            let mut last_target_id: Option<u64> = last_existing_id;
            let mut errors: Vec<String> = Vec::new();
            let mut opened_any = false;
            for (path_buf, res) in results {
                match res {
                    Ok(mut doc) => {
                        doc.path = Some(path_buf.clone());
                        let existing_id = st.borrow().find_tab_by_path(&path_buf);
                        if let Some(existing_id) = existing_id {
                            last_target_id = Some(existing_id);
                        } else if st.borrow().can_reuse_active_pristine_tab() {
                            cancel_active_canvas_input(&tc);
                            let active_id = {
                                let mut g = st.borrow_mut();
                                g.replace_active_tab_document(doc, false, false);
                                g.active_tab_id
                            };
                            last_target_id = Some(active_id);
                        } else {
                            let new_id =
                                create_tab_ui(doc, false, false, false, &st, &lc, &cv, &tc);
                            last_target_id = Some(new_id);
                        }
                        crate::settings::record_recent_open(&mut st.borrow_mut(), path_buf);
                        opened_any = true;
                    }
                    Err(e) => {
                        errors.push(format!("{}: {e:#}", path_buf.display()));
                    }
                }
            }
            if opened_any {
                refresh_recent_files_menu(&recent_m, &st.borrow(), menu_ui_dark());
            }
            if let Some(target_id) = last_target_id {
                select_tab_by_id(target_id, &st, &lc, &cv, &tc);
            }
            sync_all_tab_chrome(&st, &tc);
            if !errors.is_empty() {
                show_simple_alert(&win, "Open failed", &errors.join("\n"));
            }
        },
    );
}

fn open_document_from_path(
    window: &libadwaita::ApplicationWindow,
    path: &Path,
    state: &SharedState,
    layers_cell: &LayersCell,
    canvas: &CanvasCell,
    recent_menu: &gio::Menu,
    title_cell: &WindowTitleCell,
) {
    open_documents_from_paths(
        window,
        vec![path.to_path_buf()],
        state,
        layers_cell,
        canvas,
        recent_menu,
        title_cell,
    );
}

fn open_file(
    window: &libadwaita::ApplicationWindow,
    state: &SharedState,
    layers_cell: &LayersCell,
    canvas: &CanvasCell,
    recent_menu: &gio::Menu,
    title_cell: &WindowTitleCell,
) {
    let all_filter = gtk::FileFilter::new();
    all_filter.set_name(Some("All supported images"));
    for pat in [
        "*.ora", "*.png", "*.jpg", "*.jpeg", "*.jpe", "*.webp", "*.gif", "*.bmp",
    ] {
        all_filter.add_pattern(pat);
    }
    let png_filter = gtk::FileFilter::new();
    png_filter.set_name(Some("PNG (*.png)"));
    png_filter.add_pattern("*.png");
    let ora_filter = gtk::FileFilter::new();
    ora_filter.set_name(Some("OpenRaster (*.ora)"));
    ora_filter.add_pattern("*.ora");
    let jpeg_filter = gtk::FileFilter::new();
    jpeg_filter.set_name(Some("JPEG (*.jpg, *.jpeg)"));
    for pat in ["*.jpg", "*.jpeg", "*.jpe"] {
        jpeg_filter.add_pattern(pat);
    }
    let webp_filter = gtk::FileFilter::new();
    webp_filter.set_name(Some("WebP (*.webp)"));
    webp_filter.add_pattern("*.webp");

    let filters = gio::ListStore::new::<gtk::FileFilter>();
    filters.append(&all_filter);
    filters.append(&png_filter);
    filters.append(&jpeg_filter);
    filters.append(&webp_filter);
    filters.append(&ora_filter);

    let initial_folder = {
        let g = state.borrow();
        file_dialog_initial_folder(g.doc.path.as_deref(), &g.recent_files)
    };
    let dlg = gtk::FileDialog::builder()
        .title("Open images")
        .modal(true)
        .filters(&filters)
        .default_filter(&all_filter)
        .initial_folder(&initial_folder)
        .build();
    let st = state.clone();
    let lc = layers_cell.clone();
    let cv = canvas.clone();
    let recent_m = recent_menu.clone();
    let tc = title_cell.clone();
    let win = window.clone();
    dlg.open_multiple(Some(window), None::<&gio::Cancellable>, move |res| {
        if let Ok(files) = res {
            let mut paths = Vec::new();
            for i in 0..files.n_items() {
                if let Some(obj) = files.item(i) {
                    if let Ok(file) = obj.downcast::<gio::File>() {
                        if let Some(path) = file.path() {
                            paths.push(path);
                        }
                    }
                }
            }
            if !paths.is_empty() {
                open_documents_from_paths(&win, paths, &st, &lc, &cv, &recent_m, &tc);
            }
        }
    });
}

fn save_doc_to_path_sync(doc: &Document, path: &Path) -> anyhow::Result<()> {
    let is_ora = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("ora"));
    if is_ora {
        doc.save_ora(path)
    } else {
        doc.save_raster_image(path)
    }
}

fn save_tab_to_path_async(
    window: &libadwaita::ApplicationWindow,
    tab_id: u64,
    path: PathBuf,
    state: &SharedState,
    canvas: &CanvasCell,
    title_cell: &WindowTitleCell,
    on_finish: Option<CloseDoneCallback>,
) {
    // Anchor any floating (pasted / lifted) selection first so the saved file contains it
    // instead of omitting the artwork (or leaving a transparent hole for lifted pixels).
    let anchored = commit_floating_for_tab(&mut state.borrow_mut(), tab_id);
    if anchored {
        sync_all_tab_chrome(state, title_cell);
        queue_canvas(canvas);
    }
    let (doc, start_rev) = {
        let st = state.borrow();
        let Some(doc) = st.tab_doc(tab_id).cloned() else {
            drop(st);
            if let Some(cb) = &on_finish {
                cb(false);
            }
            return;
        };
        (doc, st.tab_visual_revision(tab_id))
    };
    let path_work = path.clone();
    let st = state.clone();
    let cv = canvas.clone();
    let tc = title_cell.clone();
    let win = window.clone();
    spawn_background_task(
        move || save_doc_to_path_sync(&doc, &path_work),
        move |res| match res {
            Ok(()) => {
                let saved_clean = {
                    let mut g = st.borrow_mut();
                    // A floating selection created while the save ran is not in the file.
                    let still_snapshot = g.tab_visual_revision(tab_id) == start_rev
                        && !(g.active_tab_id == tab_id && g.brush_stroke_in_progress)
                        && !g.tab_has_floating(tab_id);
                    if still_snapshot {
                        let _ = g.set_tab_saved(tab_id, Some(path));
                        true
                    } else {
                        let _ = g.set_tab_path_keep_modified(tab_id, path);
                        false
                    }
                };
                sync_all_tab_chrome(&st, &tc);
                queue_canvas(&cv);
                if let Some(cb) = &on_finish {
                    cb(saved_clean);
                }
            }
            Err(e) => {
                show_simple_alert(&win, "Save failed", &format!("{e:#}"));
                if let Some(cb) = &on_finish {
                    cb(false);
                }
            }
        },
    );
}

/// Save `tab_id` to its current path on a worker thread. Returns `false` if the tab has no path.
fn start_save_tab_to_current_path(
    window: &libadwaita::ApplicationWindow,
    tab_id: u64,
    state: &SharedState,
    canvas: &CanvasCell,
    title_cell: &WindowTitleCell,
    on_finish: Option<CloseDoneCallback>,
) -> bool {
    let Some(path) = state
        .borrow()
        .tab_doc(tab_id)
        .and_then(|d| d.path.clone())
    else {
        return false;
    };
    save_tab_to_path_async(window, tab_id, path, state, canvas, title_cell, on_finish);
    true
}

fn save_tab_as(
    window: &libadwaita::ApplicationWindow,
    tab_id: u64,
    state: &SharedState,
    canvas: &CanvasCell,
    title_cell: &WindowTitleCell,
    on_finish: Option<CloseDoneCallback>,
) {
    let png_filter = gtk::FileFilter::new();
    png_filter.set_name(Some("PNG image (*.png)"));
    png_filter.add_pattern("*.png");
    let ora_filter = gtk::FileFilter::new();
    ora_filter.set_name(Some("OpenRaster (*.ora)"));
    ora_filter.add_pattern("*.ora");
    let jpeg_filter = gtk::FileFilter::new();
    jpeg_filter.set_name(Some("JPEG image (*.jpg)"));
    jpeg_filter.add_pattern("*.jpg");
    jpeg_filter.add_pattern("*.jpeg");

    let filters = gio::ListStore::new::<gtk::FileFilter>();
    filters.append(&png_filter);
    filters.append(&ora_filter);
    filters.append(&jpeg_filter);

    let (initial_folder, initial_name) = {
        let g = state.borrow();
        let doc_path = g.tab_doc(tab_id).and_then(|d| d.path.as_deref());
        let folder = file_dialog_initial_folder(doc_path, &g.recent_files);
        let name = doc_path
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .map(str::to_owned)
            .unwrap_or_else(|| "untitled.png".to_string());
        (folder, name)
    };
    let dlg = gtk::FileDialog::builder()
        .title("Save image")
        .modal(true)
        .filters(&filters)
        .default_filter(&png_filter)
        .initial_folder(&initial_folder)
        .initial_name(&initial_name)
        .build();
    let st = state.clone();
    let cv = canvas.clone();
    let tc = title_cell.clone();
    let win = window.clone();
    dlg.save(Some(window), None::<&gio::Cancellable>, move |res| {
        if let Ok(file) = res {
            if let Some(mut path) = file.path() {
                if path.extension().is_none() {
                    path.set_extension("png");
                }
                save_tab_to_path_async(&win, tab_id, path, &st, &cv, &tc, on_finish);
                return;
            }
        }
        if let Some(cb) = &on_finish {
            cb(false);
        }
    });
}

fn save_tab(
    window: &libadwaita::ApplicationWindow,
    tab_id: u64,
    state: &SharedState,
    canvas: &CanvasCell,
    title_cell: &WindowTitleCell,
    on_finish: Option<CloseDoneCallback>,
) {
    if !start_save_tab_to_current_path(window, tab_id, state, canvas, title_cell, on_finish.clone())
    {
        save_tab_as(window, tab_id, state, canvas, title_cell, on_finish);
    }
}

fn save_file_as(
    window: &libadwaita::ApplicationWindow,
    state: &SharedState,
    canvas: &CanvasCell,
    title_cell: &WindowTitleCell,
    on_finish: Option<CloseDoneCallback>,
) {
    let tab_id = state.borrow().active_tab_id;
    save_tab_as(window, tab_id, state, canvas, title_cell, on_finish);
}

fn save_file(
    window: &libadwaita::ApplicationWindow,
    state: &SharedState,
    canvas: &CanvasCell,
    title_cell: &WindowTitleCell,
) {
    let tab_id = state.borrow().active_tab_id;
    save_tab(window, tab_id, state, canvas, title_cell, None);
}

fn save_tabs_sequentially_then(
    remaining: Rc<RefCell<VecDeque<u64>>>,
    window: libadwaita::ApplicationWindow,
    state: SharedState,
    layers_cell: LayersCell,
    canvas_cell: CanvasCell,
    title_cell: WindowTitleCell,
    on_done: CloseDoneCallback,
) {
    loop {
        let Some(tab_id) = remaining.borrow_mut().pop_front() else {
            on_done(true);
            return;
        };
        let (is_modified, has_path) = {
            let st = state.borrow();
            let modified = st.tab_modified(tab_id) == Some(true);
            let has_path = st.tab_doc(tab_id).and_then(|d| d.path.as_ref()).is_some();
            (modified, has_path)
        };
        if !is_modified {
            continue;
        }
        let rem_c = remaining.clone();
        let win_c = window.clone();
        let st_c = state.clone();
        let lc_c = layers_cell.clone();
        let cv_c = canvas_cell.clone();
        let tc_c = title_cell.clone();
        let on_done_c = on_done.clone();
        let step_cb: CloseDoneCallback = Rc::new(move |ok| {
            if ok {
                save_tabs_sequentially_then(
                    rem_c.clone(),
                    win_c.clone(),
                    st_c.clone(),
                    lc_c.clone(),
                    cv_c.clone(),
                    tc_c.clone(),
                    on_done_c.clone(),
                );
            } else {
                on_done_c(false);
            }
        });
        if has_path {
            if !start_save_tab_to_current_path(
                &window,
                tab_id,
                &state,
                &canvas_cell,
                &title_cell,
                Some(step_cb),
            ) {
                on_done(false);
            }
        } else {
            select_tab_by_id(tab_id, &state, &layers_cell, &canvas_cell, &title_cell);
            save_tab_as(
                &window,
                tab_id,
                &state,
                &canvas_cell,
                &title_cell,
                Some(step_cb),
            );
        }
        return;
    }
}

fn new_document_dialog(
    window: &libadwaita::ApplicationWindow,
    state: &SharedState,
    layers_cell: &LayersCell,
    canvas: &CanvasCell,
    title_cell: &WindowTitleCell,
) {
    let d = libadwaita::Window::builder()
        .transient_for(window)
        .modal(true)
        .title("New image")
        .default_width(320)
        .default_height(200)
        .build();

    let w_adj = gtk::Adjustment::new(800.0, 1.0, 8192.0, 1.0, 64.0, 0.0);
    let h_adj = gtk::Adjustment::new(600.0, 1.0, 8192.0, 1.0, 64.0, 0.0);
    let w_spin = gtk::SpinButton::new(Some(&w_adj), 1.0, 0);
    let h_spin = gtk::SpinButton::new(Some(&h_adj), 1.0, 0);

    let bx = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .margin_top(12)
        .margin_bottom(12)
        .margin_start(12)
        .margin_end(12)
        .spacing(12)
        .build();
    bx.append(&gtk::Label::new(Some("Width")));
    bx.append(&w_spin);
    bx.append(&gtk::Label::new(Some("Height")));
    bx.append(&h_spin);

    let ok = gtk::Button::with_label("Create");
    ok.add_css_class("suggested-action");
    let cancel = gtk::Button::with_label("Cancel");
    let btn_row = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(8)
        .halign(gtk::Align::End)
        .build();
    btn_row.append(&cancel);
    btn_row.append(&ok);
    bx.append(&btn_row);

    d.set_content(Some(&bx));

    let st = state.clone();
    let lc = layers_cell.clone();
    let cv = canvas.clone();
    let tc = title_cell.clone();
    let dw = d.clone();
    ok.connect_clicked(move |_| {
        let w = w_adj.value() as u32;
        let h = h_adj.value() as u32;
        create_tab_ui(Document::new(w, h), false, false, true, &st, &lc, &cv, &tc);
        dw.close();
    });
    let dw_cancel = d.clone();
    cancel.connect_clicked(move |_| {
        dw_cancel.close();
    });

    d.present();
}

fn refresh_after_canvas_change(
    state: &SharedState,
    layers_cell: &LayersCell,
    canvas: &CanvasCell,
    title_cell: &WindowTitleCell,
    zoom_fit: bool,
) {
    if zoom_fit {
        zoom_to_fit(state, canvas);
    }
    sync_window_title(state, title_cell);
    refresh_layers_list(state, layers_cell, canvas, title_cell);
    queue_canvas(canvas);
}

fn finalize_canvas_geometry_change(g: &mut AppState) {
    g.history.clear();
    g.selection = None;
    g.shape_drag_preview = None;
    g.drag_start_doc = None;
    g.last_doc_pos = None;
    g.floating_drag = None;
    g.modified = true;
    g.bump_stack_revision();
}

fn canvas_resize_dialog(
    window: &libadwaita::ApplicationWindow,
    state: &SharedState,
    layers_cell: &LayersCell,
    canvas: &CanvasCell,
    title_cell: &WindowTitleCell,
) {
    let d = libadwaita::Window::builder()
        .transient_for(window)
        .modal(true)
        .title("Resize canvas")
        .default_width(320)
        .default_height(200)
        .build();

    let w_adj = gtk::Adjustment::new(800.0, 1.0, 8192.0, 1.0, 64.0, 0.0);
    let h_adj = gtk::Adjustment::new(600.0, 1.0, 8192.0, 1.0, 64.0, 0.0);
    let w_spin = gtk::SpinButton::new(Some(&w_adj), 1.0, 0);
    let h_spin = gtk::SpinButton::new(Some(&h_adj), 1.0, 0);
    {
        let st = state.borrow();
        w_adj.set_value(st.doc.width as f64);
        h_adj.set_value(st.doc.height as f64);
    }

    let bx = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .margin_top(12)
        .margin_bottom(12)
        .margin_start(12)
        .margin_end(12)
        .spacing(12)
        .build();
    bx.append(&gtk::Label::new(Some("Width")));
    bx.append(&w_spin);
    bx.append(&gtk::Label::new(Some("Height")));
    bx.append(&h_spin);

    let ok = gtk::Button::with_label("Resize");
    ok.add_css_class("suggested-action");
    let cancel = gtk::Button::with_label("Cancel");
    let btn_row = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(8)
        .halign(gtk::Align::End)
        .build();
    btn_row.append(&cancel);
    btn_row.append(&ok);
    bx.append(&btn_row);
    d.set_content(Some(&bx));

    let st = state.clone();
    let lc = layers_cell.clone();
    let cv = canvas.clone();
    let tc = title_cell.clone();
    let dw = d.clone();
    ok.connect_clicked(move |_| {
        let nw = w_adj.value() as u32;
        let nh = h_adj.value() as u32;
        let mut g = st.borrow_mut();
        commit_floating(&mut g);
        let resized = nw != g.doc.width || nh != g.doc.height;
        if resized {
            g.doc.resize_canvas(nw, nh);
            finalize_canvas_geometry_change(&mut g);
        }
        drop(g);
        if resized {
            refresh_after_canvas_change(&st, &lc, &cv, &tc, true);
        } else {
            refresh_layers_list(&st, &lc, &cv, &tc);
            queue_canvas(&cv);
        }
        dw.close();
    });
    let dw_cancel = d.clone();
    cancel.connect_clicked(move |_| {
        dw_cancel.close();
    });

    d.present();
}

fn keybind_button_set_key(btn: &gtk::Button, key: Option<char>) {
    let label = key
        .map(|c| c.to_ascii_uppercase().to_string())
        .unwrap_or_else(|| "Unassigned".into());
    btn.set_label(&label);
    if key.is_none() {
        btn.add_css_class("keybind-unassigned");
    } else {
        btn.remove_css_class("keybind-unassigned");
    }
}

fn keybinds_dialog(
    window: &libadwaita::ApplicationWindow,
    state: &SharedState,
    tool_strings: &gtk::StringList,
) {
    let d = libadwaita::Window::builder()
        .transient_for(window)
        .modal(true)
        .title("Keybinds")
        .default_width(340)
        .default_height(500)
        .build();

    let original_binds = state.borrow().tool_keybinds.clone();
    let saved: Rc<RefCell<bool>> = Rc::new(RefCell::new(false));
    let editing_idx: Rc<RefCell<Option<usize>>> = Rc::new(RefCell::new(None));
    let buttons: Rc<RefCell<Vec<gtk::Button>>> = Rc::new(RefCell::new(Vec::new()));

    let list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .build();
    list.add_css_class("boxed-list");

    let binds = state.borrow().tool_keybinds.clone();
    for (i, (tool, key)) in binds.iter().enumerate() {
        let row = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(8)
            .margin_top(4)
            .margin_bottom(4)
            .margin_start(8)
            .margin_end(8)
            .build();
        let label = gtk::Label::builder()
            .label(tool.display_name())
            .xalign(0.0)
            .hexpand(true)
            .build();
        let btn = gtk::Button::new();
        keybind_button_set_key(&btn, *key);
        btn.set_width_request(80);

        let ei = editing_idx.clone();
        let btns = buttons.clone();
        let st_row = state.clone();
        btn.connect_clicked(move |b| {
            if let Some(prev) = *ei.borrow() {
                if prev != i {
                    let bs = btns.borrow();
                    if let Some(pb) = bs.get(prev) {
                        pb.remove_css_class("suggested-action");
                        let k = st_row.borrow().tool_keybinds[prev].1;
                        keybind_button_set_key(pb, k);
                    }
                }
            }
            *ei.borrow_mut() = Some(i);
            b.remove_css_class("keybind-unassigned");
            b.set_label("…");
            b.add_css_class("suggested-action");
        });

        row.append(&label);
        row.append(&btn);
        list.append(&row);
        buttons.borrow_mut().push(btn);
    }

    let scroll = gtk::ScrolledWindow::builder().vexpand(true).build();
    scroll.set_child(Some(&list));

    let reset_btn = gtk::Button::with_label("Reset defaults");
    let discard_btn = gtk::Button::with_label("Don't save");
    let save_btn = gtk::Button::with_label("Save");
    save_btn.add_css_class("suggested-action");
    let btn_row = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(8)
        .halign(gtk::Align::End)
        .margin_top(8)
        .build();
    btn_row.append(&reset_btn);
    btn_row.append(&discard_btn);
    btn_row.append(&save_btn);

    let bx = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .margin_top(12)
        .margin_bottom(12)
        .margin_start(12)
        .margin_end(12)
        .spacing(8)
        .build();
    bx.append(&scroll);
    bx.append(&btn_row);
    d.set_content(Some(&bx));

    let key_ctrl = gtk::EventControllerKey::new();
    let st_key = state.clone();
    let ei_key = editing_idx.clone();
    let btns_key = buttons.clone();
    key_ctrl.connect_key_pressed(move |_, keyval, _, modifier| {
        let Some(idx) = *ei_key.borrow() else {
            return glib::Propagation::Proceed;
        };

        if keyval == gdk::Key::Escape {
            let k = st_key.borrow().tool_keybinds[idx].1;
            let bs = btns_key.borrow();
            if let Some(btn) = bs.get(idx) {
                keybind_button_set_key(btn, k);
                btn.remove_css_class("suggested-action");
            }
            *ei_key.borrow_mut() = None;
            return glib::Propagation::Stop;
        }

        if keyval == gdk::Key::Delete || keyval == gdk::Key::BackSpace {
            st_key.borrow_mut().tool_keybinds[idx].1 = None;
            let bs = btns_key.borrow();
            if let Some(btn) = bs.get(idx) {
                keybind_button_set_key(btn, None);
                btn.remove_css_class("suggested-action");
            }
            *ei_key.borrow_mut() = None;
            return glib::Propagation::Stop;
        }

        if modifier.contains(gdk::ModifierType::CONTROL_MASK)
            || modifier.contains(gdk::ModifierType::ALT_MASK)
        {
            return glib::Propagation::Proceed;
        }

        let Some(ch) = keyval.to_unicode().map(|c| c.to_ascii_lowercase()) else {
            return glib::Propagation::Proceed;
        };
        if ch.is_control() || ch.is_whitespace() {
            return glib::Propagation::Proceed;
        }

        let mut st = st_key.borrow_mut();
        let bs = btns_key.borrow();
        for (j, (_, bind)) in st.tool_keybinds.iter_mut().enumerate() {
            if *bind == Some(ch) {
                *bind = None;
                if let Some(btn) = bs.get(j) {
                    keybind_button_set_key(btn, None);
                }
            }
        }
        st.tool_keybinds[idx].1 = Some(ch);
        if let Some(btn) = bs.get(idx) {
            keybind_button_set_key(btn, Some(ch));
            btn.remove_css_class("suggested-action");
        }
        *ei_key.borrow_mut() = None;
        glib::Propagation::Stop
    });
    d.add_controller(key_ctrl);

    let st_reset = state.clone();
    let btns_reset = buttons.clone();
    let ei_reset = editing_idx.clone();
    reset_btn.connect_clicked(move |_| {
        let defaults = AppState::default_tool_keybinds();
        let mut st = st_reset.borrow_mut();
        st.tool_keybinds = defaults.clone();
        let bs = btns_reset.borrow();
        for (i, (_, k)) in defaults.iter().enumerate() {
            if let Some(btn) = bs.get(i) {
                keybind_button_set_key(btn, *k);
                btn.remove_css_class("suggested-action");
            }
        }
        *ei_reset.borrow_mut() = None;
    });

    let saved_s = saved.clone();
    let dw = d.clone();
    save_btn.connect_clicked(move |_| {
        *saved_s.borrow_mut() = true;
        dw.close();
    });

    let dw = d.clone();
    let st_dis = state.clone();
    let orig_dis = original_binds.clone();
    discard_btn.connect_clicked(move |_| {
        st_dis.borrow_mut().tool_keybinds = orig_dis.clone();
        dw.close();
    });

    let st_close = state.clone();
    let sl_close = tool_strings.clone();
    let orig_close = original_binds.clone();
    let saved_c = saved.clone();
    d.connect_close_request(move |_| {
        if !*saved_c.borrow() {
            st_close.borrow_mut().tool_keybinds = orig_close.clone();
        } else {
            crate::settings::persist(&st_close.borrow());
        }
        refresh_tool_labels(&st_close, &sl_close);
        glib::Propagation::Proceed
    });

    d.present();
}

fn window_focus_is_editable(window: &libadwaita::ApplicationWindow) -> bool {
    let Some(focus) = gtk::prelude::GtkWindowExt::focus(window) else {
        return false;
    };
    focus.is::<gtk::Editable>()
        || focus.is::<gtk::Text>()
        || focus.is::<gtk::Entry>()
        || focus.is::<gtk::SpinButton>()
        || focus.is::<gtk::TextView>()
}

fn build_ui(app: &Application) -> (libadwaita::ApplicationWindow, Rc<dyn Fn(Vec<PathBuf>)>) {
    let window = libadwaita::ApplicationWindow::builder()
        .application(app)
        .title("Wooly Paint")
        .default_width(1100)
        .default_height(750)
        .build();

    let win_for_icon = window.clone();
    window.connect_realize(move |_| apply_taskbar_icon(&win_for_icon));

    let mut initial_state = AppState::new();
    let loaded_theme = crate::settings::load_into(&mut initial_state);
    libadwaita::StyleManager::default()
        .set_color_scheme(color_scheme_from_menu_value(loaded_theme));
    let initial_tab_id = initial_state.active_tab_id;
    let state: SharedState = Rc::new(RefCell::new(initial_state));
    let recent_files_menu = Rc::new(gio::Menu::new());
    refresh_recent_files_menu(&recent_files_menu, &state.borrow(), menu_ui_dark());

    let canvas_cell: CanvasCell = Rc::new(RefCell::new(None));
    let layers_cell: LayersCell = Rc::new(RefCell::new(None));
    let color_preview_da_cell: ColorPreviewDaCell = Rc::new(RefCell::new(None));
    let tool_dd_cell: ToolDdCell = Rc::new(RefCell::new(None));
    let title_cell: WindowTitleCell = Rc::new(RefCell::new(None));

    let window_title = libadwaita::WindowTitle::new("Wooly Paint", "");
    window_title.set_valign(gtk::Align::Center);
    let tab_view = libadwaita::TabView::new();
    tab_view.set_shortcuts(libadwaita::TabViewShortcuts::NONE);
    tab_view.set_hexpand(false);
    tab_view.set_vexpand(false);
    tab_view.set_can_focus(false);
    tab_view.set_can_target(false);
    let initial_placeholder = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    initial_placeholder.set_hexpand(false);
    initial_placeholder.set_vexpand(false);
    let initial_page = tab_view.append(&initial_placeholder);
    tab_view.set_selected_page(&initial_page);
    let initial_pages = Rc::new(RefCell::new(HashMap::new()));
    initial_pages
        .borrow_mut()
        .insert(initial_tab_id, initial_page);
    *title_cell.borrow_mut() = Some(TabChrome {
        window_title: window_title.clone(),
        tab_view: tab_view.clone(),
        pages: initial_pages,
        suppress_select_sync: Rc::new(Cell::new(false)),
        pending_close_tabs: Rc::new(RefCell::new(HashSet::new())),
        close_page_completions: Rc::new(RefCell::new(HashMap::new())),
        context_menu_page: Rc::new(RefCell::new(None)),
        cancel_canvas_input: Rc::new(RefCell::new(None)),
        layers_refreshing: Rc::new(Cell::new(false)),
    });
    sync_all_tab_chrome(&state, &title_cell);

    let drawing_area = gtk::DrawingArea::new();
    drawing_area.add_css_class("canvas-chrome");
    drawing_area.set_hexpand(true);
    drawing_area.set_vexpand(true);
    drawing_area.set_can_focus(true);
    drawing_area.set_focusable(true);
    *canvas_cell.borrow_mut() = Some(drawing_area.clone());

    let st_draw = state.clone();
    drawing_area.set_draw_func(move |_area, cr, w, h| {
        draw_canvas(&st_draw, cr, w, h);
    });

    let recent_colors_flow = gtk::FlowBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .homogeneous(false)
        .max_children_per_line(4)
        .row_spacing(2)
        .column_spacing(2)
        .hexpand(true)
        .halign(gtk::Align::Start)
        .build();

    let picker_ui_refresh: PickerUiRefresh = Rc::new(RefCell::new(None));
    let picker_suppress = Rc::new(Cell::new(false));
    let hue_suppress = Rc::new(Cell::new(false));
    let picker_hue_adj = gtk::Adjustment::new(0.0, 0.0, 360.0, 1.0, 10.0, 0.0);

    let init_slot_color = {
        let st = state.borrow();
        match st.picker_target {
            ColorSlot::Left => st.fg,
            ColorSlot::Right => st.bg,
        }
    };
    let (init_h, init_s, init_v) = rgb_bytes_to_hsv(init_slot_color);
    {
        let mut g = state.borrow_mut();
        g.picker_hue = init_h.rem_euclid(1.0);
    }

    let picker_sat_adj = gtk::Adjustment::new(init_s, 0.0, 1.0, 0.01, 0.05, 0.0);
    let picker_val_adj = gtk::Adjustment::new(init_v, 0.0, 1.0, 0.01, 0.05, 0.0);
    let picker_r_adj = gtk::Adjustment::new(init_slot_color[0] as f64, 0.0, 255.0, 1.0, 16.0, 0.0);
    let picker_g_adj = gtk::Adjustment::new(init_slot_color[1] as f64, 0.0, 255.0, 1.0, 16.0, 0.0);
    let picker_b_adj = gtk::Adjustment::new(init_slot_color[2] as f64, 0.0, 255.0, 1.0, 16.0, 0.0);
    let picker_tracks: Rc<RefCell<Vec<gtk::DrawingArea>>> = Rc::new(RefCell::new(Vec::new()));
    let picker_a_adj = gtk::Adjustment::new(init_slot_color[3] as f64, 0.0, 255.0, 1.0, 16.0, 0.0);
    let picker_s_disp_adj =
        gtk::Adjustment::new((init_s * 100.0).round(), 0.0, 100.0, 1.0, 10.0, 0.0);
    let picker_v_disp_adj =
        gtk::Adjustment::new((init_v * 100.0).round(), 0.0, 100.0, 1.0, 10.0, 0.0);

    hue_suppress.set(true);
    picker_hue_adj.set_value(init_h.rem_euclid(1.0) * 360.0);
    hue_suppress.set(false);

    let hex_entry = gtk::Entry::builder()
        .hexpand(true)
        .placeholder_text("#RRGGBB or RRGGBB")
        .build();

    let sv_da = gtk::DrawingArea::builder()
        .width_request(168)
        .height_request(140)
        .hexpand(true)
        .vexpand(false)
        .build();
    let st_svd = state.clone();
    sv_da.set_draw_func(move |_d, cr, w, h| {
        let (hh, c) = {
            let st = st_svd.borrow();
            let c = match st.picker_target {
                ColorSlot::Left => st.fg,
                ColorSlot::Right => st.bg,
            };
            (st.picker_hue, c)
        };
        let wf = w as f64;
        let hf = h as f64;
        if wf <= 0.0 || hf <= 0.0 {
            return;
        }
        // Exact HSV SV plane in 2 Cairo linear gradients:
        // 1) Horizontal: white (s=0) -> pure hue (s=1)
        // 2) Vertical overlay: transparent black (v=1) -> opaque black (v=0)
        let (hr, hg, hb) = hsv_to_rgb01(hh, 1.0, 1.0);
        let hgrad = gtk::cairo::LinearGradient::new(0.0, 0.0, wf, 0.0);
        hgrad.add_color_stop_rgb(0.0, 1.0, 1.0, 1.0);
        hgrad.add_color_stop_rgb(1.0, hr, hg, hb);
        let _ = cr.set_source(&hgrad);
        cr.rectangle(0.0, 0.0, wf, hf);
        let _ = cr.fill();

        let vgrad = gtk::cairo::LinearGradient::new(0.0, 0.0, 0.0, hf);
        vgrad.add_color_stop_rgba(0.0, 0.0, 0.0, 0.0, 0.0);
        vgrad.add_color_stop_rgba(1.0, 0.0, 0.0, 0.0, 1.0);
        let _ = cr.set_source(&vgrad);
        cr.rectangle(0.0, 0.0, wf, hf);
        let _ = cr.fill();

        let (ms, mv) = sv_on_hue_plane_for_rgb(hh, c);
        let cx = (ms * wf).clamp(0.0, wf);
        let cy = ((1.0 - mv) * hf).clamp(0.0, hf);
        const PI: f64 = std::f64::consts::PI;
        let rad = 3.5;
        cr.set_line_width(1.25);
        cr.set_source_rgba(0.0, 0.0, 0.0, 0.65);
        cr.arc(cx, cy, rad + 0.75, 0.0, 2.0 * PI);
        let _ = cr.stroke();
        cr.set_source_rgba(1.0, 1.0, 1.0, 0.95);
        cr.arc(cx, cy, rad, 0.0, 2.0 * PI);
        let _ = cr.stroke();
    });

    let fg_bg_da = make_fg_bg_selector(&state, &sv_da, &picker_ui_refresh);
    *color_preview_da_cell.borrow_mut() = Some(fg_bg_da.clone());

    let da_h = make_picker_track(
        PickerTrackKind::Hue,
        &state,
        &picker_hue_adj,
        &picker_tracks,
        &picker_ui_refresh,
        &fg_bg_da,
    );
    let da_s = make_picker_track(
        PickerTrackKind::Sat,
        &state,
        &picker_sat_adj,
        &picker_tracks,
        &picker_ui_refresh,
        &fg_bg_da,
    );
    let da_v = make_picker_track(
        PickerTrackKind::Val,
        &state,
        &picker_val_adj,
        &picker_tracks,
        &picker_ui_refresh,
        &fg_bg_da,
    );
    let da_r = make_picker_track(
        PickerTrackKind::Red,
        &state,
        &picker_r_adj,
        &picker_tracks,
        &picker_ui_refresh,
        &fg_bg_da,
    );
    let da_g = make_picker_track(
        PickerTrackKind::Green,
        &state,
        &picker_g_adj,
        &picker_tracks,
        &picker_ui_refresh,
        &fg_bg_da,
    );
    let da_b = make_picker_track(
        PickerTrackKind::Blue,
        &state,
        &picker_b_adj,
        &picker_tracks,
        &picker_ui_refresh,
        &fg_bg_da,
    );
    let da_a = make_picker_track(
        PickerTrackKind::Alpha,
        &state,
        &picker_a_adj,
        &picker_tracks,
        &picker_ui_refresh,
        &fg_bg_da,
    );

    let spin_h = gtk::SpinButton::new(Some(&picker_hue_adj), 1.0, 0);
    spin_h.set_digits(0);
    let spin_s = gtk::SpinButton::new(Some(&picker_s_disp_adj), 1.0, 0);
    let spin_v = gtk::SpinButton::new(Some(&picker_v_disp_adj), 1.0, 0);
    let spin_r = gtk::SpinButton::new(Some(&picker_r_adj), 1.0, 0);
    let spin_g = gtk::SpinButton::new(Some(&picker_g_adj), 1.0, 0);
    let spin_b = gtk::SpinButton::new(Some(&picker_b_adj), 1.0, 0);
    let spin_a = gtk::SpinButton::new(Some(&picker_a_adj), 1.0, 0);

    let hsv_panel = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(4)
        .build();
    hsv_panel.append(&picker_gradient_spin_row("H:", &da_h, &spin_h));
    hsv_panel.append(&picker_gradient_spin_row("S:", &da_s, &spin_s));
    hsv_panel.append(&picker_gradient_spin_row("V:", &da_v, &spin_v));

    let rgb_panel = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(4)
        .build();
    rgb_panel.append(&picker_gradient_spin_row("R:", &da_r, &spin_r));
    rgb_panel.append(&picker_gradient_spin_row("G:", &da_g, &spin_g));
    rgb_panel.append(&picker_gradient_spin_row("B:", &da_b, &spin_b));
    rgb_panel.set_visible(false);

    let alpha_lbl = gtk::Label::new(Some("Alpha"));
    alpha_lbl.add_css_class("wp-readable-dim");
    alpha_lbl.set_halign(gtk::Align::Start);
    let alpha_panel = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(4)
        .build();
    alpha_panel.append(&alpha_lbl);
    alpha_panel.append(&picker_gradient_spin_row("A:", &da_a, &spin_a));

    let hsv_toggle = gtk::ToggleButton::with_label("HSV");
    let rgb_toggle = gtk::ToggleButton::with_label("RGB");
    rgb_toggle.set_group(Some(&hsv_toggle));
    hsv_toggle.set_active(true);
    let mode_row = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(0)
        .hexpand(true)
        .build();
    mode_row.add_css_class("linked");
    mode_row.append(&hsv_toggle);
    mode_row.append(&rgb_toggle);

    let hsv_panel_vis = hsv_panel.clone();
    let rgb_panel_vis = rgb_panel.clone();
    hsv_toggle.connect_toggled(move |t| {
        if t.is_active() {
            hsv_panel_vis.set_visible(true);
            rgb_panel_vis.set_visible(false);
        }
    });
    let hsv_panel_vis2 = hsv_panel.clone();
    let rgb_panel_vis2 = rgb_panel.clone();
    rgb_toggle.connect_toggled(move |t| {
        if t.is_active() {
            hsv_panel_vis2.set_visible(false);
            rgb_panel_vis2.set_visible(true);
        }
    });

    let ps_sd = picker_suppress.clone();
    let sat_core = picker_sat_adj.clone();
    picker_s_disp_adj.connect_value_changed(move |adj| {
        if ps_sd.get() {
            return;
        }
        sat_core.set_value((adj.value() / 100.0).clamp(0.0, 1.0));
    });
    let ps_vd = picker_suppress.clone();
    let val_core = picker_val_adj.clone();
    picker_v_disp_adj.connect_value_changed(move |adj| {
        if ps_vd.get() {
            return;
        }
        val_core.set_value((adj.value() / 100.0).clamp(0.0, 1.0));
    });

    let st_ref = state.clone();
    let sup_ref = hue_suppress.clone();
    let ps_ref = picker_suppress.clone();
    let ha_ref = picker_hue_adj.clone();
    let sa_ref = picker_sat_adj.clone();
    let va_ref = picker_val_adj.clone();
    let ra_ref = picker_r_adj.clone();
    let ga_ref = picker_g_adj.clone();
    let ba_ref = picker_b_adj.clone();
    let aa_ref = picker_a_adj.clone();
    let sd_ref = picker_s_disp_adj.clone();
    let vd_ref = picker_v_disp_adj.clone();
    let tr_ref = picker_tracks.clone();
    let hex_ref = hex_entry.clone();
    let sv_ref = sv_da.clone();
    *picker_ui_refresh.borrow_mut() = Some(Rc::new(move || {
        sync_picker_from_target_color(
            &st_ref,
            sup_ref.as_ref(),
            ps_ref.as_ref(),
            &ha_ref,
            &sa_ref,
            &va_ref,
            &ra_ref,
            &ga_ref,
            &ba_ref,
            &aa_ref,
            &sd_ref,
            &vd_ref,
            &hex_ref,
            &tr_ref,
            &sv_ref,
        );
    }));

    let st_hue = state.clone();
    let fg_hue = fg_bg_da.clone();
    let sup_hue = hue_suppress.clone();
    let sat_h = picker_sat_adj.clone();
    let val_h = picker_val_adj.clone();
    let pr_hue = picker_ui_refresh.clone();
    picker_hue_adj.connect_value_changed(move |adj| {
        if sup_hue.get() {
            return;
        }
        let mut g = st_hue.borrow_mut();
        g.picker_hue = adj.value() / 360.0;
        let slot = g.picker_target;
        let a = match slot {
            ColorSlot::Left => g.fg[3],
            ColorSlot::Right => g.bg[3],
        };
        let s = sat_h.value().clamp(0.0, 1.0);
        let v = val_h.value().clamp(0.0, 1.0);
        let rgb = hsv_to_rgb01(g.picker_hue, s, v);
        write_slot_rgb_a(&mut g, slot, rgb, a);
        drop(g);
        picker_refresh_call(&pr_hue);
        fg_hue.queue_draw();
    });

    let st_s = state.clone();
    let ps_s = picker_suppress.clone();
    let fg_s = fg_bg_da.clone();
    let val_a = picker_val_adj.clone();
    let pr_s = picker_ui_refresh.clone();
    picker_sat_adj.connect_value_changed(move |adj| {
        if ps_s.get() {
            return;
        }
        let mut g = st_s.borrow_mut();
        let h = g.picker_hue;
        let slot = g.picker_target;
        let a = match slot {
            ColorSlot::Left => g.fg[3],
            ColorSlot::Right => g.bg[3],
        };
        let s = adj.value().clamp(0.0, 1.0);
        let v = val_a.value().clamp(0.0, 1.0);
        let rgb = hsv_to_rgb01(h, s, v);
        write_slot_rgb_a(&mut g, slot, rgb, a);
        drop(g);
        picker_refresh_call(&pr_s);
        fg_s.queue_draw();
    });

    let st_v = state.clone();
    let ps_v = picker_suppress.clone();
    let fg_v = fg_bg_da.clone();
    let sat_av = picker_sat_adj.clone();
    let pr_v = picker_ui_refresh.clone();
    picker_val_adj.connect_value_changed(move |adj| {
        if ps_v.get() {
            return;
        }
        let mut g = st_v.borrow_mut();
        let h = g.picker_hue;
        let slot = g.picker_target;
        let a = match slot {
            ColorSlot::Left => g.fg[3],
            ColorSlot::Right => g.bg[3],
        };
        let s = sat_av.value().clamp(0.0, 1.0);
        let v = adj.value().clamp(0.0, 1.0);
        let rgb = hsv_to_rgb01(h, s, v);
        write_slot_rgb_a(&mut g, slot, rgb, a);
        drop(g);
        picker_refresh_call(&pr_v);
        fg_v.queue_draw();
    });

    let st_r = state.clone();
    let ps_r = picker_suppress.clone();
    let fg_r = fg_bg_da.clone();
    let pr_r = picker_ui_refresh.clone();
    picker_r_adj.connect_value_changed(move |adj| {
        if ps_r.get() {
            return;
        }
        let mut g = st_r.borrow_mut();
        let slot = g.picker_target;
        let cur = match slot {
            ColorSlot::Left => g.fg,
            ColorSlot::Right => g.bg,
        };
        let r = adj.value().round().clamp(0.0, 255.0) as u8;
        write_slot_rgb_a(
            &mut g,
            slot,
            (r as f64 / 255.0, cur[1] as f64 / 255.0, cur[2] as f64 / 255.0),
            cur[3],
        );
        drop(g);
        picker_refresh_call(&pr_r);
        fg_r.queue_draw();
    });

    let st_g = state.clone();
    let ps_g = picker_suppress.clone();
    let fg_g = fg_bg_da.clone();
    let pr_g = picker_ui_refresh.clone();
    picker_g_adj.connect_value_changed(move |adj| {
        if ps_g.get() {
            return;
        }
        let mut g = st_g.borrow_mut();
        let slot = g.picker_target;
        let cur = match slot {
            ColorSlot::Left => g.fg,
            ColorSlot::Right => g.bg,
        };
        let gg = adj.value().round().clamp(0.0, 255.0) as u8;
        write_slot_rgb_a(
            &mut g,
            slot,
            (cur[0] as f64 / 255.0, gg as f64 / 255.0, cur[2] as f64 / 255.0),
            cur[3],
        );
        drop(g);
        picker_refresh_call(&pr_g);
        fg_g.queue_draw();
    });

    let st_b = state.clone();
    let ps_b = picker_suppress.clone();
    let fg_b = fg_bg_da.clone();
    let pr_b = picker_ui_refresh.clone();
    picker_b_adj.connect_value_changed(move |adj| {
        if ps_b.get() {
            return;
        }
        let mut g = st_b.borrow_mut();
        let slot = g.picker_target;
        let cur = match slot {
            ColorSlot::Left => g.fg,
            ColorSlot::Right => g.bg,
        };
        let bb = adj.value().round().clamp(0.0, 255.0) as u8;
        write_slot_rgb_a(
            &mut g,
            slot,
            (cur[0] as f64 / 255.0, cur[1] as f64 / 255.0, bb as f64 / 255.0),
            cur[3],
        );
        drop(g);
        picker_refresh_call(&pr_b);
        fg_b.queue_draw();
    });

    let st_alph = state.clone();
    let ps_alph = picker_suppress.clone();
    let fg_alph = fg_bg_da.clone();
    let pr_alph = picker_ui_refresh.clone();
    picker_a_adj.connect_value_changed(move |adj| {
        if ps_alph.get() {
            return;
        }
        let mut g = st_alph.borrow_mut();
        let slot = g.picker_target;
        let cur = match slot {
            ColorSlot::Left => g.fg,
            ColorSlot::Right => g.bg,
        };
        let aa = adj.value().round().clamp(0.0, 255.0) as u8;
        write_slot_rgb_a(
            &mut g,
            slot,
            (cur[0] as f64 / 255.0, cur[1] as f64 / 255.0, cur[2] as f64 / 255.0),
            aa,
        );
        drop(g);
        picker_refresh_call(&pr_alph);
        fg_alph.queue_draw();
    });

    let st_hex = state.clone();
    let fg_hex = fg_bg_da.clone();
    let pr_hex = picker_ui_refresh.clone();
    let rf_hex = recent_colors_flow.clone();
    let cv_hex_focus = canvas_cell.clone();
    hex_entry.connect_activate(move |e| {
        let t = e.text().to_string();
        let trimmed = t.trim();
        let Some(mut rgba) = palette::parse_hex_color_input(trimmed) else {
            return;
        };
        let hex_digits: String = trimmed
            .trim_start_matches('#')
            .chars()
            .filter(|c| c.is_ascii_hexdigit())
            .collect();
        let use_parsed_alpha = hex_digits.len() == 8 || hex_digits.len() == 4;
        let mut g = st_hex.borrow_mut();
        let slot = g.picker_target;
        if !use_parsed_alpha {
            rgba[3] = match slot {
                ColorSlot::Left => g.fg[3],
                ColorSlot::Right => g.bg[3],
            };
        }
        match slot {
            ColorSlot::Left => {
                g.fg = rgba;
                push_recent_color(&mut g, rgba);
            }
            ColorSlot::Right => g.bg = rgba,
        }
        let (h, _, _) = rgb_bytes_to_hsv(rgba);
        g.picker_hue = h.rem_euclid(1.0);
        drop(g);
        picker_refresh_call(&pr_hex);
        fg_hex.queue_draw();
        refresh_recent_swatch_row(&rf_hex, &st_hex, &fg_hex, &pr_hex);
        if let Some(ref da) = *cv_hex_focus.borrow() {
            da.grab_focus();
        }
    });

    picker_refresh_call(&picker_ui_refresh);

    let sv_drag_start = Rc::new(Cell::new((0.0f64, 0.0f64)));
    let sv_drag = gtk::GestureDrag::new();
    sv_drag.set_button(0);
    let st_press = state.clone();
    let sv_press = sv_da.clone();
    let fg_press = fg_bg_da.clone();
    let pr_press = picker_ui_refresh.clone();
    let sds_b = sv_drag_start.clone();
    sv_drag.connect_drag_begin(move |gesture, x, y| {
        sds_b.set((x, y));
        {
            let mut g = st_press.borrow_mut();
            g.picker_target = picker_target_for_gesture_button(gesture.current_button());
        }
        apply_sv_pick(&st_press, &sv_press, &fg_press, &pr_press, x, y);
    });
    let st_m = state.clone();
    let sv_m = sv_da.clone();
    let fg_m = fg_bg_da.clone();
    let pr_m = picker_ui_refresh.clone();
    let sds_u = sv_drag_start.clone();
    sv_drag.connect_drag_update(move |_, ox, oy| {
        let (sx, sy) = sds_u.get();
        apply_sv_pick(&st_m, &sv_m, &fg_m, &pr_m, sx + ox, sy + oy);
    });
    sv_da.add_controller(sv_drag);

    tool_cursors::sync_canvas_tool_cursor(&drawing_area, state.borrow().tool);

    let layers_list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::Browse)
        .vexpand(true)
        .build();
    layers_list.add_css_class("boxed-list");
    *layers_cell.borrow_mut() = Some(layers_list.clone());

    let st_sel = state.clone();
    let cv_sel = canvas_cell.clone();
    let tc_sel = title_cell.clone();
    layers_list.connect_row_selected(move |lb, row| {
        if tc_sel
            .borrow()
            .as_ref()
            .is_some_and(|c| c.layers_refreshing.get())
        {
            return;
        }
        let Some(row) = row else { return };
        let idx = listbox_row_index(lb, row);
        let mut g = st_sel.borrow_mut();
        if g.doc.active_layer != idx {
            commit_floating(&mut g);
            g.doc.active_layer = idx;
            if matches!(g.selection, Some(Selection::Region { .. })) {
                g.selection = None;
            }
            drop(g);
            sync_window_title(&st_sel, &tc_sel);
            queue_canvas(&cv_sel);
        }
    });

    refresh_layers_list(&state, &layers_cell, &canvas_cell, &title_cell);

    let layers_sidebar = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(6)
        .margin_top(6)
        .margin_bottom(6)
        .margin_start(6)
        .margin_end(6)
        .width_request(320)
        .build();
    let layers_title = gtk::Label::new(Some("Layers"));
    layers_title.add_css_class("heading");
    layers_sidebar.append(&layers_title);
    let add_layer_btn = gtk::Button::with_label("Add layer");
    let st_al = state.clone();
    let lc_al = layers_cell.clone();
    let cv_al = canvas_cell.clone();
    let tc_al = title_cell.clone();
    add_layer_btn.connect_clicked(move |_| {
        let mut g = st_al.borrow_mut();
        commit_floating(&mut g);
        g.doc.add_layer();
        g.history.clear();
        g.modified = true;
        g.bump_stack_revision();
        drop(g);
        sync_window_title(&st_al, &tc_al);
        refresh_layers_list(&st_al, &lc_al, &cv_al, &tc_al);
        queue_canvas(&cv_al);
    });
    layers_sidebar.append(&add_layer_btn);
    let layers_scroll = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vscrollbar_policy(gtk::PolicyType::Automatic)
        .vexpand(true)
        .child(&layers_list)
        .build();
    layers_sidebar.append(&layers_scroll);

    let labels: Vec<String> = state
        .borrow()
        .tool_keybinds
        .iter()
        .map(|(t, k)| tool_dropdown_model_string(*t, *k))
        .collect();
    let label_refs: Vec<&str> = labels.iter().map(|s| s.as_str()).collect();
    let tool_strings = gtk::StringList::new(&label_refs);
    let tool_dd = gtk::DropDown::new(Some(tool_strings.clone()), gtk::Expression::NONE);
    let tool_row_factory = tool_dropdown_row_factory();
    tool_dd.set_factory(Some(&tool_row_factory));
    tool_dd.set_list_factory(Some(&tool_row_factory));
    *tool_dd_cell.borrow_mut() = Some(tool_dd.clone());
    tool_dd.set_hexpand(false);

    let size_adj_cell: Rc<RefCell<Option<gtk::Adjustment>>> = Rc::new(RefCell::new(None));

    let size_adj = gtk::Adjustment::new(8.0, 1.0, 256.0, 1.0, 8.0, 0.0);
    size_adj.set_value(state.borrow().brush_size);
    *size_adj_cell.borrow_mut() = Some(size_adj.clone());
    let size_spin = gtk::SpinButton::new(Some(&size_adj), 1.0, 0);
    size_spin.set_width_request(72);
    let st_sz = state.clone();
    size_adj.connect_value_changed(move |a| {
        st_sz.borrow_mut().brush_size = a.value();
    });
    let cv_size = canvas_cell.clone();
    let size_key = gtk::EventControllerKey::new();
    size_key.set_propagation_phase(gtk::PropagationPhase::Capture);
    size_key.connect_key_pressed(move |_, key, _, _| {
        if key == gdk::Key::Return || key == gdk::Key::KP_Enter {
            if let Some(ref da) = *cv_size.borrow() {
                da.grab_focus();
            }
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    size_spin.add_controller(size_key);

    // 0.0 (left) = softest airbrush, 1.0 (right) = crisp hard brush.
    let hard_adj = gtk::Adjustment::new(state.borrow().brush_hardness, 0.0, 1.0, 0.01, 0.1, 0.0);
    let hard_scale = gtk::Scale::new(gtk::Orientation::Horizontal, Some(&hard_adj));
    hard_scale.set_direction(gtk::TextDirection::Ltr);
    hard_scale.set_hexpand(false);
    hard_scale.set_width_request(120);
    hard_scale.set_halign(gtk::Align::Start);
    let st_h = state.clone();
    hard_adj.connect_value_changed(move |a| {
        st_h.borrow_mut().brush_hardness = a.value().clamp(0.0, 1.0);
    });

    let tol_adj = gtk::Adjustment::new(32.0, 0.0, 255.0, 1.0, 16.0, 0.0);
    tol_adj.set_value(state.borrow().fill_tolerance as f64);
    let tol_spin = gtk::SpinButton::new(Some(&tol_adj), 1.0, 0);
    let st_t = state.clone();
    tol_adj.connect_value_changed(move |a| {
        st_t.borrow_mut().fill_tolerance = a.value() as u8;
    });
    let cv_tol = canvas_cell.clone();
    let tol_key = gtk::EventControllerKey::new();
    tol_key.set_propagation_phase(gtk::PropagationPhase::Capture);
    tol_key.connect_key_pressed(move |_, key, _, _| {
        if key == gdk::Key::Return || key == gdk::Key::KP_Enter {
            if let Some(ref da) = *cv_tol.borrow() {
                da.grab_focus();
            }
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    tol_spin.add_controller(tol_key);

    let fill_check = gtk::CheckButton::with_label("Filled shape");
    fill_check.set_active(state.borrow().shape_filled);
    let st_f = state.clone();
    fill_check.connect_toggled(move |c| {
        st_f.borrow_mut().shape_filled = c.is_active();
    });

    tool_dd.set_width_request(tool_dropdown_width_request(&tool_dd, &labels));
    size_spin.set_width_request(64);
    tol_spin.set_width_request(64);

    let opt_lbl = |text: &'static str| -> gtk::Label {
        let l = gtk::Label::new(Some(text));
        l.add_css_class("wp-readable-dim");
        l.set_valign(gtk::Align::Center);
        l
    };
    let vsep = || gtk::Separator::new(gtk::Orientation::Vertical);

    let options_bar = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(8)
        .margin_top(2)
        .margin_bottom(2)
        .margin_start(10)
        .margin_end(10)
        .hexpand(true)
        .valign(gtk::Align::Center)
        .build();

    tool_dd.set_valign(gtk::Align::Center);
    size_spin.set_valign(gtk::Align::Center);
    hard_scale.set_valign(gtk::Align::Center);
    tol_spin.set_valign(gtk::Align::Center);
    fill_check.set_valign(gtk::Align::Center);

    let sep_after_tool = vsep();
    let size_lbl = opt_lbl("Size");
    let sep_size_hard = vsep();
    let hard_lbl = opt_lbl("Hardness");
    let sep_before_tol = vsep();
    let tol_lbl = gtk::Label::new(Some("Fill tol"));
    tol_lbl.add_css_class("wp-readable-dim");
    tol_lbl.set_valign(gtk::Align::Center);
    let sep_before_filled = vsep();

    options_bar.append(&opt_lbl("Tool"));
    options_bar.append(&tool_dd);
    options_bar.append(&sep_after_tool);
    options_bar.append(&size_lbl);
    options_bar.append(&size_spin);
    options_bar.append(&sep_size_hard);
    options_bar.append(&hard_lbl);
    options_bar.append(&hard_scale);
    options_bar.append(&sep_before_tol);
    options_bar.append(&tol_lbl);
    options_bar.append(&tol_spin);
    options_bar.append(&sep_before_filled);
    options_bar.append(&fill_check);

    let st_dd = state.clone();
    let cv_dd = canvas_cell.clone();
    let sa_dd = size_adj_cell.clone();
    let da_dd = drawing_area.clone();
    let tc_dd = title_cell.clone();
    let sep_after_tool_c = sep_after_tool.clone();
    let size_lbl_c = size_lbl.clone();
    let size_spin_c = size_spin.clone();
    let sep_size_hard_c = sep_size_hard.clone();
    let hard_lbl_c = hard_lbl.clone();
    let hard_scale_c = hard_scale.clone();
    let sep_before_tol_c = sep_before_tol.clone();
    let tol_lbl_c = tol_lbl.clone();
    let tol_spin_c = tol_spin.clone();
    let sep_before_filled_c = sep_before_filled.clone();
    let fill_check_c = fill_check.clone();
    tool_dd.connect_selected_item_notify(move |dd| {
        let mut g = st_dd.borrow_mut();
        let prev = g.tool;
        g.tool = match dd.selected() {
            1 => ToolKind::Pixel,
            2 => ToolKind::Eraser,
            3 => ToolKind::Eyedropper,
            4 => ToolKind::Fill,
            5 => ToolKind::Line,
            6 => ToolKind::Rect,
            7 => ToolKind::Ellipse,
            8 => ToolKind::SelectRect,
            9 => ToolKind::MagicSelect,
            10 => ToolKind::Move,
            11 => ToolKind::Hand,
            _ => ToolKind::Brush,
        };
        let cur = g.tool;
        let mut committed = false;
        if g.floating.is_some() && cur != ToolKind::Move {
            commit_floating(&mut g);
            committed = true;
        }
        let target_size = if cur == ToolKind::Pixel && prev != ToolKind::Pixel {
            g.saved_brush_size = g.brush_size;
            Some(g.saved_pixel_size)
        } else if prev == ToolKind::Pixel && cur != ToolKind::Pixel {
            g.saved_pixel_size = g.brush_size;
            Some(g.saved_brush_size)
        } else {
            None
        };
        drop(g);
        if let (Some(sz), Some(ref adj)) = (target_size, sa_dd.borrow().as_ref()) {
            adj.set_value(sz);
        }
        if committed {
            sync_window_title(&st_dd, &tc_dd);
        }
        tool_cursors::sync_canvas_tool_cursor(&da_dd, cur);
        sync_tool_options_visibility(
            cur,
            &sep_after_tool_c,
            &size_lbl_c,
            &size_spin_c,
            &sep_size_hard_c,
            &hard_lbl_c,
            &hard_scale_c,
            &sep_before_tol_c,
            &tol_lbl_c,
            &tol_spin_c,
            &sep_before_filled_c,
            &fill_check_c,
        );
        queue_canvas(&cv_dd);
    });

    sync_tool_options_visibility(
        state.borrow().tool,
        &sep_after_tool,
        &size_lbl,
        &size_spin,
        &sep_size_hard,
        &hard_lbl,
        &hard_scale,
        &sep_before_tol,
        &tol_lbl,
        &tol_spin,
        &sep_before_filled,
        &fill_check,
    );

    let zoom_out_btn = gtk::Button::from_icon_name("zoom-out-symbolic");
    let zoom_fit_btn = gtk::Button::from_icon_name("zoom-fit-best-symbolic");
    let zoom_in_btn = gtk::Button::from_icon_name("zoom-in-symbolic");
    zoom_out_btn.set_tooltip_text(Some("Zoom out (Ctrl+−)"));
    zoom_fit_btn.set_tooltip_text(Some("Zoom to fit (Ctrl+0)"));
    zoom_in_btn.set_tooltip_text(Some("Zoom in (Ctrl++)"));
    zoom_out_btn.set_valign(gtk::Align::Center);
    zoom_fit_btn.set_valign(gtk::Align::Center);
    zoom_in_btn.set_valign(gtk::Align::Center);

    let zoom_bar = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(4)
        .margin_end(6)
        .valign(gtk::Align::Center)
        .build();
    zoom_bar.append(&zoom_out_btn);
    zoom_bar.append(&zoom_fit_btn);
    zoom_bar.append(&zoom_in_btn);

    let st_zo = state.clone();
    let cv_zo = canvas_cell.clone();
    zoom_out_btn.connect_clicked(move |_| {
        zoom_step(&st_zo, &cv_zo, 1.0 / 1.25);
        queue_canvas(&cv_zo);
    });
    let st_zf = state.clone();
    let cv_zf = canvas_cell.clone();
    zoom_fit_btn.connect_clicked(move |_| {
        zoom_to_fit(&st_zf, &cv_zf);
        queue_canvas(&cv_zf);
    });
    let st_zi = state.clone();
    let cv_zi = canvas_cell.clone();
    zoom_in_btn.connect_clicked(move |_| {
        zoom_step(&st_zi, &cv_zi, 1.25);
        queue_canvas(&cv_zi);
    });

    let color_sidebar = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(6)
        .margin_top(4)
        .margin_bottom(8)
        .margin_start(8)
        .margin_end(8)
        .width_request(212)
        .hexpand(false)
        .vexpand(true)
        .build();

    let palette_strings = gtk::StringList::new(&[]);
    let palette_dd = gtk::DropDown::new(Some(palette_strings.clone()), gtk::Expression::NONE);
    let palette_row_factory = palette_dropdown_row_factory();
    palette_dd.set_factory(Some(&palette_row_factory));
    palette_dd.set_list_factory(Some(&palette_row_factory));
    palette_dd.set_hexpand(true);
    palette_dd.set_halign(gtk::Align::Fill);
    palette_dd.set_valign(gtk::Align::Center);

    let palette_top = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(8)
        .hexpand(true)
        .build();
    palette_top.append(&fg_bg_da);
    palette_top.append(&palette_dd);
    color_sidebar.append(&palette_top);

    let palette_flow = gtk::FlowBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .homogeneous(true)
        .max_children_per_line(8)
        .row_spacing(0)
        .column_spacing(0)
        .hexpand(true)
        .halign(gtk::Align::Fill)
        .valign(gtk::Align::Start)
        .build();
    palette_flow.connect_map(|fb| {
        sync_palette_flow_columns(fb);
    });
    palette_flow.connect_notify(Some("width"), |fb, _| {
        sync_palette_flow_columns(fb);
    });
    let palette_scroll = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vscrollbar_policy(gtk::PolicyType::Automatic)
        .vexpand(true)
        .hexpand(true)
        .halign(gtk::Align::Fill)
        .max_content_height(520)
        .child(&palette_flow)
        .build();
    color_sidebar.append(&palette_scroll);

    color_sidebar.append(&mode_row);
    color_sidebar.append(&hsv_panel);
    color_sidebar.append(&rgb_panel);
    color_sidebar.append(&alpha_panel);
    let hex_lbl = gtk::Label::new(Some("Hex"));
    hex_lbl.add_css_class("wp-readable-dim");
    hex_lbl.set_halign(gtk::Align::Start);
    color_sidebar.append(&hex_lbl);
    color_sidebar.append(&hex_entry);
    color_sidebar.append(&sv_da);

    let palette_sidebar = PaletteSidebar {
        flow: palette_flow.clone(),
        dropdown: palette_dd.clone(),
        strings: palette_strings.clone(),
        preview: fg_bg_da.clone(),
        recent: recent_colors_flow.clone(),
        sv_area: sv_da.clone(),
        picker_refresh: picker_ui_refresh.clone(),
    };
    refresh_palette_sidebar_full(&palette_sidebar, &state);

    let st_pdd = state.clone();
    let psc_pal = palette_sidebar.clone();
    palette_dd.connect_selected_notify(move |dd| {
        let i = dd.selected() as usize;
        let n = st_pdd.borrow().palette_book.entries.len();
        if i == n {
            {
                let mut g = st_pdd.borrow_mut();
                g.palette_book.new_empty_swatch();
            }
            crate::settings::persist(&st_pdd.borrow());
            refresh_palette_sidebar_full(&psc_pal, &st_pdd);
            return;
        }
        let mut g = st_pdd.borrow_mut();
        if i >= n {
            return;
        }
        if g.palette_book.active == i {
            return;
        }
        g.palette_book.active = i;
        drop(g);
        crate::settings::persist(&st_pdd.borrow());
        fill_palette_swatches(&psc_pal, &st_pdd);
    });

    let recent_label = gtk::Label::builder()
        .label("Last used")
        .xalign(0.0)
        .margin_top(4)
        .halign(gtk::Align::Start)
        .hexpand(false)
        .build();
    recent_label.add_css_class("wp-readable-dim");
    color_sidebar.append(&recent_label);
    color_sidebar.append(&recent_colors_flow);

    refresh_recent_swatch_row(
        &recent_colors_flow,
        &state,
        &fg_bg_da,
        &picker_ui_refresh,
    );

    setup_canvas_input(
        &drawing_area,
        &state,
        &canvas_cell,
        &color_preview_da_cell,
        &recent_colors_flow,
        &picker_ui_refresh,
        &title_cell,
    );

    let editor = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .vexpand(true)
        .hexpand(true)
        .build();
    editor.append(&color_sidebar);
    editor.append(&drawing_area);

    let revealer = gtk::Revealer::builder()
        .transition_type(gtk::RevealerTransitionType::SlideRight)
        .reveal_child(false)
        .child(&layers_sidebar)
        .build();

    let toggle_layers = gtk::Button::with_label("Layers");
    toggle_layers.set_tooltip_text(Some("Toggle layers panel"));
    toggle_layers.set_valign(gtk::Align::Center);
    let rev_c = revealer.clone();
    toggle_layers.connect_clicked(move |_| {
        rev_c.set_reveal_child(!rev_c.reveals_child());
    });

    let st_tl = state.clone();
    let cv_tl = canvas_cell.clone();
    revealer.connect_child_revealed_notify(move |_| {
        zoom_to_fit(&st_tl, &cv_tl);
        queue_canvas(&cv_tl);
    });

    // Smoothly refit the canvas during the Layers panel slide transition or on first allocation for a new tab.
    let st_rsz = state.clone();
    let cv_rsz = canvas_cell.clone();
    let rev_rsz = revealer.clone();
    drawing_area.connect_resize(move |_, w, h| {
        let needs_fit = w > 0 && h > 0 && st_rsz.borrow().active_tab_needs_fit;
        if needs_fit || rev_rsz.is_child_revealed() != rev_rsz.reveals_child() {
            zoom_to_fit(&st_rsz, &cv_rsz);
            queue_canvas(&cv_rsz);
        }
    });

    let drop_target = gtk::DropTarget::new(gdk::FileList::static_type(), gdk::DragAction::COPY);
    let win_drop = window.clone();
    let st_drop = state.clone();
    let lc_drop = layers_cell.clone();
    let cv_drop = canvas_cell.clone();
    let recent_drop = recent_files_menu.clone();
    let tc_drop = title_cell.clone();
    drop_target.connect_drop(move |_dt, value, _x, _y| {
        let Ok(file_list) = value.get::<gdk::FileList>() else {
            return false;
        };
        let paths: Vec<PathBuf> = file_list
            .files()
            .into_iter()
            .filter_map(|f| f.path())
            .collect();
        if paths.is_empty() {
            return false;
        }
        open_documents_from_paths(
            &win_drop,
            paths,
            &st_drop,
            &lc_drop,
            &cv_drop,
            &recent_drop,
            &tc_drop,
        );
        true
    });
    drawing_area.add_controller(drop_target);

    let split = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .vexpand(true)
        .hexpand(true)
        .build();
    split.append(&editor);
    split.append(&revealer);
    split.append(&tab_view);

    let tab_bar = libadwaita::TabBar::new();
    tab_bar.set_view(Some(&tab_view));
    tab_bar.set_autohide(false);
    tab_bar.set_expand_tabs(false);
    let new_tab_btn = gtk::Button::from_icon_name("list-add-symbolic");
    new_tab_btn.add_css_class("flat");
    new_tab_btn.set_tooltip_text(Some("New tab (Ctrl+T)"));
    new_tab_btn.set_valign(gtk::Align::Center);
    let st_nt = state.clone();
    let lc_nt = layers_cell.clone();
    let cv_nt = canvas_cell.clone();
    let tc_nt = title_cell.clone();
    new_tab_btn.connect_clicked(move |_| {
        create_tab_ui(
            Document::new(800, 600),
            false,
            false,
            true,
            &st_nt,
            &lc_nt,
            &cv_nt,
            &tc_nt,
        );
    });
    let tab_bar_widget = wrap_tab_bar_with_new_tab_button(&tab_bar, &new_tab_btn);

    let tab_menu = gio::Menu::new();
    tab_menu.append(Some("Save"), Some("win.tab_save"));
    tab_menu.append(Some("Close"), Some("win.tab_close_ctx"));
    tab_menu.append(Some("Close Other Tabs"), Some("win.tab_close_others"));
    tab_view.set_menu_model(Some(&tab_menu));

    let tc_setup = title_cell.clone();
    tab_view.connect_setup_menu(move |_tv, page| {
        if let Some(page) = page {
            if let Some(chrome) = tc_setup.borrow().as_ref() {
                *chrome.context_menu_page.borrow_mut() = Some(page.clone());
            }
        }
    });

    let st_sel_tab = state.clone();
    let lc_sel_tab = layers_cell.clone();
    let cv_sel_tab = canvas_cell.clone();
    let tc_sel_tab = title_cell.clone();
    let win_sel_tab = window.clone();
    tab_view.connect_selected_page_notify(move |tv| {
        let Some(chrome) = tc_sel_tab.borrow().clone() else {
            return;
        };
        if chrome.suppress_select_sync.get() {
            return;
        }
        let Some(page) = tv.selected_page() else {
            return;
        };
        let target_id = find_tab_id_for_page(&chrome.pages.borrow(), &page);
        let Some(target_id) = target_id else {
            return;
        };
        if st_sel_tab.borrow().active_tab_id == target_id {
            return;
        }
        cancel_active_canvas_input(&tc_sel_tab);
        st_sel_tab.borrow_mut().switch_to_tab(target_id);
        if st_sel_tab.borrow().active_tab_needs_fit {
            zoom_to_fit(&st_sel_tab, &cv_sel_tab);
        }
        sync_all_tab_chrome(&st_sel_tab, &tc_sel_tab);
        refresh_layers_list(&st_sel_tab, &lc_sel_tab, &cv_sel_tab, &tc_sel_tab);
        queue_canvas(&cv_sel_tab);
        if window_focus_is_editable(&win_sel_tab) {
            if let Some(ref da) = *cv_sel_tab.borrow() {
                da.grab_focus();
            }
        }
    });

    let win_close_tab = window.clone();
    let st_close_tab = state.clone();
    let lc_close_tab = layers_cell.clone();
    let cv_close_tab = canvas_cell.clone();
    let tc_close_tab = title_cell.clone();
    tab_view.connect_close_page(move |_tv, page| {
        let on_done = tc_close_tab.borrow().as_ref().and_then(|chrome| {
            let tab_id = find_tab_id_for_page(&chrome.pages.borrow(), page)?;
            chrome.close_page_completions.borrow_mut().remove(&tab_id)
        });
        request_close_tab_page(
            &win_close_tab,
            page,
            &st_close_tab,
            &lc_close_tab,
            &cv_close_tab,
            &tc_close_tab,
            on_done,
        );
        glib::Propagation::Stop
    });

    let st_reorder = state.clone();
    let tc_reorder = title_cell.clone();
    tab_view.connect_page_reordered(move |_tv, page, position| {
        let tab_id = tc_reorder
            .borrow()
            .as_ref()
            .and_then(|chrome| find_tab_id_for_page(&chrome.pages.borrow(), page));
        if let Some(tab_id) = tab_id {
            st_reorder
                .borrow_mut()
                .reorder_tab(tab_id, position.max(0) as usize);
        }
    });

    register_window_menu_actions(
        &window,
        &state,
        &layers_cell,
        &canvas_cell,
        &tool_dd_cell,
        &tool_strings,
        &title_cell,
        recent_files_menu.clone(),
        palette_sidebar.clone(),
    );
    let menu_model = build_menu_model(menu_ui_dark(), recent_files_menu.as_ref());
    let menubar = gtk::PopoverMenuBar::from_model(Some(&menu_model));
    setup_header_menubar_popovers(&menubar);
    let mb_on_map = menubar.clone();
    menubar.connect_map(move |_| {
        setup_header_menubar_popovers(&mb_on_map);
    });

    let mb_theme = menubar.clone();
    let recent_theme = recent_files_menu.clone();
    let state_theme = state.clone();
    libadwaita::StyleManager::default().connect_dark_notify(move |_| {
        let ui_dark = menu_ui_dark();
        refresh_recent_files_menu(&recent_theme, &state_theme.borrow(), ui_dark);
        mb_theme.set_menu_model(Some(&build_menu_model(ui_dark, recent_theme.as_ref())));
        setup_header_menubar_popovers(&mb_theme);
    });

    let header = libadwaita::HeaderBar::new();
    header.pack_start(&menubar);
    // End box uses append: last packed sits at the outer trailing edge (zoom far right).
    header.pack_end(&toggle_layers);
    header.pack_end(&zoom_bar);
    header.set_title_widget(Some(&window_title));
    sync_all_tab_chrome(&state, &title_cell);

    let toolbar_view = libadwaita::ToolbarView::new();
    toolbar_view.add_top_bar(&header);
    toolbar_view.add_top_bar(&tab_bar_widget);
    toolbar_view.add_top_bar(&options_bar);
    toolbar_view.set_content(Some(&split));
    window.set_content(Some(&toolbar_view));

    let tab_nav_key = gtk::EventControllerKey::new();
    tab_nav_key.set_propagation_phase(gtk::PropagationPhase::Capture);
    let st_tn = state.clone();
    let lc_tn = layers_cell.clone();
    let cv_tn = canvas_cell.clone();
    let tc_tn = title_cell.clone();
    tab_nav_key.connect_key_pressed(move |_c, keyval, _code, state_m| {
        let ctrl = state_m.contains(gdk::ModifierType::CONTROL_MASK);
        let shift = state_m.contains(gdk::ModifierType::SHIFT_MASK);
        match keyval {
            gdk::Key::ISO_Left_Tab if ctrl => {
                select_relative_tab(-1, &st_tn, &lc_tn, &cv_tn, &tc_tn);
                glib::Propagation::Stop
            }
            gdk::Key::Tab if ctrl && shift => {
                select_relative_tab(-1, &st_tn, &lc_tn, &cv_tn, &tc_tn);
                glib::Propagation::Stop
            }
            gdk::Key::Tab if ctrl => {
                select_relative_tab(1, &st_tn, &lc_tn, &cv_tn, &tc_tn);
                glib::Propagation::Stop
            }
            gdk::Key::Page_Up if ctrl => {
                select_relative_tab(-1, &st_tn, &lc_tn, &cv_tn, &tc_tn);
                glib::Propagation::Stop
            }
            gdk::Key::Page_Down if ctrl => {
                select_relative_tab(1, &st_tn, &lc_tn, &cv_tn, &tc_tn);
                glib::Propagation::Stop
            }
            _ => glib::Propagation::Proceed,
        }
    });
    window.add_controller(tab_nav_key);

    let key = gtk::EventControllerKey::new();
    let st_k = state.clone();
    let lc_k = layers_cell.clone();
    let cv_k = canvas_cell.clone();
    let win_k = window.clone();
    let td_k = tool_dd_cell.clone();
    let tc_k = title_cell.clone();
    let sa_k = size_adj_cell.clone();
    let recent_k = recent_files_menu.clone();
    key.connect_key_pressed(move |_c, keyval, _code, state_m| {
        let ctrl = state_m.contains(gdk::ModifierType::CONTROL_MASK);
        let shift = state_m.contains(gdk::ModifierType::SHIFT_MASK);
        let alt = state_m.contains(gdk::ModifierType::ALT_MASK);
        let editing_text = window_focus_is_editable(&win_k);
        match keyval {
            gdk::Key::z | gdk::Key::Z if ctrl && shift => {
                let changed = {
                    let mut st = st_k.borrow_mut();
                    if st.floating.is_some() {
                        commit_floating(&mut st);
                    }
                    st.redo()
                };
                if changed {
                    sync_window_title(&st_k, &tc_k);
                    queue_canvas(&cv_k);
                }
                glib::Propagation::Stop
            }
            gdk::Key::z | gdk::Key::Z if ctrl => {
                let changed = {
                    let mut st = st_k.borrow_mut();
                    if let Some(f) = st.floating.take() {
                        st.floating_drag = None;
                        st.floating_surface_cache = None;
                        st.floating_surface_id = None;
                        if f.lifted_from_layer {
                            st.undo();
                        }
                        true
                    } else {
                        st.undo()
                    }
                };
                if changed {
                    sync_window_title(&st_k, &tc_k);
                    queue_canvas(&cv_k);
                }
                glib::Propagation::Stop
            }
            gdk::Key::y | gdk::Key::Y if ctrl => {
                let changed = {
                    let mut st = st_k.borrow_mut();
                    if st.floating.is_some() {
                        commit_floating(&mut st);
                    }
                    st.redo()
                };
                if changed {
                    sync_window_title(&st_k, &tc_k);
                    queue_canvas(&cv_k);
                }
                glib::Propagation::Stop
            }
            gdk::Key::o | gdk::Key::O if ctrl => {
                open_file(&win_k, &st_k, &lc_k, &cv_k, &recent_k, &tc_k);
                glib::Propagation::Stop
            }
            gdk::Key::s | gdk::Key::S if ctrl && shift => {
                save_file_as(&win_k, &st_k, &cv_k, &tc_k, None);
                glib::Propagation::Stop
            }
            gdk::Key::s | gdk::Key::S if ctrl => {
                save_file(&win_k, &st_k, &cv_k, &tc_k);
                glib::Propagation::Stop
            }
            gdk::Key::n | gdk::Key::N if ctrl => {
                new_document_dialog(&win_k, &st_k, &lc_k, &cv_k, &tc_k);
                glib::Propagation::Stop
            }
            gdk::Key::t | gdk::Key::T if ctrl => {
                create_tab_ui(
                    Document::new(800, 600),
                    false,
                    false,
                    true,
                    &st_k,
                    &lc_k,
                    &cv_k,
                    &tc_k,
                );
                glib::Propagation::Stop
            }
            gdk::Key::w | gdk::Key::W if ctrl => {
                close_active_tab(&tc_k);
                glib::Propagation::Stop
            }
            gdk::Key::_1
            | gdk::Key::_2
            | gdk::Key::_3
            | gdk::Key::_4
            | gdk::Key::_5
            | gdk::Key::_6
            | gdk::Key::_7
            | gdk::Key::_8
            | gdk::Key::_9
                if alt || (ctrl && !editing_text) =>
            {
                let idx = match keyval {
                    gdk::Key::_1 => 0,
                    gdk::Key::_2 => 1,
                    gdk::Key::_3 => 2,
                    gdk::Key::_4 => 3,
                    gdk::Key::_5 => 4,
                    gdk::Key::_6 => 5,
                    gdk::Key::_7 => 6,
                    gdk::Key::_8 => 7,
                    _ => 8,
                };
                select_tab_by_index(idx, &st_k, &lc_k, &cv_k, &tc_k);
                glib::Propagation::Stop
            }
            gdk::Key::a | gdk::Key::A if ctrl && !editing_text => {
                let mut st = st_k.borrow_mut();
                commit_floating(&mut st);
                let w = st.doc.width as i32;
                let h = st.doc.height as i32;
                st.selection = Some(Selection::Rect(0, 0, w, h));
                drop(st);
                sync_window_title(&st_k, &tc_k);
                queue_canvas(&cv_k);
                glib::Propagation::Stop
            }
            gdk::Key::d | gdk::Key::D if ctrl => {
                let mut st = st_k.borrow_mut();
                commit_floating(&mut st);
                st.selection = None;
                drop(st);
                sync_window_title(&st_k, &tc_k);
                queue_canvas(&cv_k);
                glib::Propagation::Stop
            }
            gdk::Key::x | gdk::Key::X if ctrl && !editing_text => {
                if cut_selection(&st_k) {
                    sync_window_title(&st_k, &tc_k);
                    queue_canvas(&cv_k);
                }
                glib::Propagation::Stop
            }
            gdk::Key::c | gdk::Key::C if ctrl && !editing_text => {
                copy_selection(&st_k);
                glib::Propagation::Stop
            }
            gdk::Key::v | gdk::Key::V if ctrl && !editing_text => {
                try_paste_system_clipboard(&win_k, &st_k, &td_k, &cv_k, &lc_k, &tc_k);
                glib::Propagation::Stop
            }
            gdk::Key::plus | gdk::Key::equal | gdk::Key::KP_Add if ctrl => {
                zoom_step(&st_k, &cv_k, 1.25);
                queue_canvas(&cv_k);
                glib::Propagation::Stop
            }
            gdk::Key::minus | gdk::Key::KP_Subtract if ctrl => {
                zoom_step(&st_k, &cv_k, 1.0 / 1.25);
                queue_canvas(&cv_k);
                glib::Propagation::Stop
            }
            gdk::Key::_0 | gdk::Key::KP_0 if ctrl => {
                zoom_to_fit(&st_k, &cv_k);
                queue_canvas(&cv_k);
                glib::Propagation::Stop
            }
            gdk::Key::Escape if !ctrl && !alt && !editing_text => {
                let mut st = st_k.borrow_mut();
                let mut changed = false;
                if st.shape_drag_preview.take().is_some() {
                    st.drag_start_doc = None;
                    changed = true;
                } else if st.floating.is_some() {
                    commit_floating(&mut st);
                    changed = true;
                } else if st.selection.take().is_some() {
                    changed = true;
                }
                drop(st);
                if changed {
                    sync_window_title(&st_k, &tc_k);
                    queue_canvas(&cv_k);
                    glib::Propagation::Stop
                } else {
                    glib::Propagation::Proceed
                }
            }
            gdk::Key::Return | gdk::Key::KP_Enter if !ctrl && !alt && !editing_text => {
                let mut st = st_k.borrow_mut();
                if st.floating.is_some() {
                    commit_floating(&mut st);
                    drop(st);
                    sync_window_title(&st_k, &tc_k);
                    queue_canvas(&cv_k);
                    glib::Propagation::Stop
                } else {
                    glib::Propagation::Proceed
                }
            }
            gdk::Key::Delete | gdk::Key::BackSpace if !ctrl && !editing_text => {
                if erase_selection(&st_k) {
                    sync_window_title(&st_k, &tc_k);
                    queue_canvas(&cv_k);
                    glib::Propagation::Stop
                } else {
                    glib::Propagation::Proceed
                }
            }
            _ => {
                if !ctrl && !alt && !editing_text {
                    if let Some(ch) = keyval.to_unicode().map(|c| c.to_ascii_lowercase()) {
                        let st_ref = st_k.borrow();
                        let tool = st_ref
                            .tool_keybinds
                            .iter()
                            .find(|(_, bind)| *bind == Some(ch))
                            .map(|(t, _)| *t);
                        drop(st_ref);
                        if let Some(tool) = tool {
                            if let Some(ref dd) = *td_k.borrow() {
                                dd.set_selected(tool.dropdown_index());
                            }
                            queue_canvas(&cv_k);
                            return glib::Propagation::Stop;
                        }
                        if ch == '[' || ch == ']' {
                            if let Some(ref adj) = *sa_k.borrow() {
                                let cur = adj.value();
                                let step = if cur >= 32.0 {
                                    4.0
                                } else if cur >= 10.0 {
                                    2.0
                                } else {
                                    1.0
                                };
                                let next = if ch == '[' { cur - step } else { cur + step };
                                adj.set_value(next.clamp(adj.lower(), adj.upper()));
                                return glib::Propagation::Stop;
                            }
                        }
                    }
                }
                glib::Propagation::Proceed
            }
        }
    });
    window.add_controller(key);

    let st_shutdown = state.clone();
    let da_shutdown = drawing_area.clone();
    let preview_shutdown = fg_bg_da.clone();
    let tc_shutdown = title_cell.clone();
    app.connect_shutdown(move |_app| {
        crate::settings::persist(&st_shutdown.borrow());
        da_shutdown.unset_draw_func();
        preview_shutdown.unset_draw_func();
        if let Some(chrome) = tc_shutdown.borrow_mut().take() {
            chrome.pages.borrow_mut().clear();
            chrome.pending_close_tabs.borrow_mut().clear();
            chrome.close_page_completions.borrow_mut().clear();
            *chrome.context_menu_page.borrow_mut() = None;
            *chrome.cancel_canvas_input.borrow_mut() = None;
        }
        st_shutdown.borrow_mut().release_drawing_caches();
    });

    let close_prompt_open = Rc::new(Cell::new(false));
    let st_close = state.clone();
    let lc_close = layers_cell.clone();
    let cv_close = canvas_cell.clone();
    let tc_close = title_cell.clone();
    let cpo_close = close_prompt_open.clone();
    window.connect_close_request(move |win| {
        if cpo_close.get() {
            return glib::Propagation::Stop;
        }
        let dirty_ids = st_close.borrow().modified_tab_ids();
        if dirty_ids.is_empty() {
            return glib::Propagation::Proceed;
        }
        cpo_close.set(true);
        let (heading, body) = {
            let st = st_close.borrow();
            if dirty_ids.len() == 1 {
                let name = st.tab_display_base_name(dirty_ids[0]);
                (
                    format!("Save changes to \"{name}\" before closing?"),
                    "If you don't save, your changes will be lost.".to_string(),
                )
            } else {
                let names: Vec<String> = dirty_ids
                    .iter()
                    .map(|&id| format!("• {}", st.tab_display_base_name(id)))
                    .collect();
                (
                    format!("Save changes to {} unsaved tabs before closing?", dirty_ids.len()),
                    format!(
                        "If you don't save, your changes will be lost:\n{}",
                        names.join("\n")
                    ),
                )
            }
        };
        if dirty_ids.len() == 1 {
            select_tab_by_id(dirty_ids[0], &st_close, &lc_close, &cv_close, &tc_close);
        }
        let dlg = libadwaita::AlertDialog::new(Some(&heading), Some(&body));
        let save_label = if dirty_ids.len() == 1 {
            "Save and quit"
        } else {
            "Save all and quit"
        };
        dlg.add_responses(&[
            ("cancel", "Cancel"),
            ("discard", "Quit without saving"),
            ("save", save_label),
        ]);
        dlg.set_close_response("cancel");
        dlg.set_default_response(Some("cancel"));
        dlg.set_response_appearance("discard", libadwaita::ResponseAppearance::Destructive);
        dlg.set_response_appearance("save", libadwaita::ResponseAppearance::Suggested);

        let win_parent = win.clone();
        let win = win.clone();
        let st = st_close.clone();
        let lc = lc_close.clone();
        let cv = cv_close.clone();
        let tc = tc_close.clone();
        let cpo = cpo_close.clone();
        dlg.choose(
            Some(&win_parent),
            None::<&gio::Cancellable>,
            move |response| match response.as_str() {
                "save" => {
                    let win_done = win.clone();
                    let cpo_done = cpo.clone();
                    save_tabs_sequentially_then(
                        Rc::new(RefCell::new(VecDeque::from(dirty_ids.clone()))),
                        win,
                        st.clone(),
                        lc.clone(),
                        cv.clone(),
                        tc.clone(),
                        Rc::new(move |ok| {
                            cpo_done.set(false);
                            if ok {
                                win_done.close();
                            }
                        }),
                    );
                }
                "discard" => {
                    st.borrow_mut().clear_all_modified();
                    cpo.set(false);
                    win.close();
                }
                _ => {
                    cpo.set(false);
                }
            },
        );
        glib::Propagation::Stop
    });

    window.present();

    schedule_launch_update_check(&window);

    let st_fit = state.clone();
    let cv_fit = canvas_cell.clone();
    glib::idle_add_local_once(move || {
        zoom_to_fit(&st_fit, &cv_fit);
        queue_canvas(&cv_fit);
    });

    let win_open = window.clone();
    let st_open = state.clone();
    let lc_open = layers_cell.clone();
    let cv_open = canvas_cell.clone();
    let recent_open = recent_files_menu.clone();
    let tc_open = title_cell.clone();
    let opener: Rc<dyn Fn(Vec<PathBuf>)> = Rc::new(move |paths| {
        open_documents_from_paths(
            &win_open,
            paths,
            &st_open,
            &lc_open,
            &cv_open,
            &recent_open,
            &tc_open,
        );
    });
    (window, opener)
}

fn schedule_launch_update_check(window: &libadwaita::ApplicationWindow) {
    #[cfg(not(any(
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "windows", target_arch = "x86_64")
    )))]
    {
        let _ = window;
        return;
    }
    if let Ok(s) = std::env::var("WOOLYPAINT_SKIP_UPDATE_CHECK") {
        let t = s.trim();
        if t == "1" || t.eq_ignore_ascii_case("true") || t.eq_ignore_ascii_case("yes") {
            return;
        }
    }
    let w = window.clone();
    glib::timeout_add_seconds_local_once(2, move || {
        let win_send = glib::SendWeakRef::from(w.downgrade());
        std::thread::spawn(move || {
            let result = crate::updater::check_for_update();
            glib::MainContext::default().invoke(move || {
                if let Ok(Some(crate::updater::UpdateCheckResult::UpdateAvailable(info))) = result {
                    if let Some(win) = win_send.upgrade() {
                        present_update_dialog(&win, info);
                    }
                }
            });
        });
    });
}

fn run_manual_update_check(window: &libadwaita::ApplicationWindow) {
    #[cfg(not(any(
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "windows", target_arch = "x86_64")
    )))]
    {
        show_simple_alert(
            window,
            "Updates",
            "Automatic updates are only available for Linux x86_64 and Windows x86_64 release builds.",
        );
        return;
    }
    let win_send = glib::SendWeakRef::from(window.downgrade());
    std::thread::spawn(move || {
        let result = crate::updater::check_for_update();
        glib::MainContext::default().invoke(move || {
            let Some(w) = win_send.upgrade() else {
                return;
            };
            match result {
                Ok(Some(crate::updater::UpdateCheckResult::UpdateAvailable(info))) => {
                    present_update_dialog(&w, info);
                }
                Ok(Some(crate::updater::UpdateCheckResult::UpToDate { version })) => {
                    let body = format!("you are on the latest update (v{version})");
                    let dlg = libadwaita::AlertDialog::new(None, Some(&body));
                    dlg.add_response("ok", "OK");
                    dlg.set_default_response(Some("ok"));
                    dlg.set_close_response("ok");
                    dlg.connect_response(None, |d, _| {
                        d.close();
                    });
                    dlg.present(Some(&w));
                }
                Ok(None) => show_simple_alert(
                    &w,
                    "Up to date",
                    "You are already running the latest release.",
                ),
                Err(e) => show_simple_alert(
                    &w,
                    "Update check failed",
                    &format!("Could not reach GitHub: {e}"),
                ),
            }
        });
    });
}

fn show_simple_alert(parent: &libadwaita::ApplicationWindow, heading: &str, body: &str) {
    let dlg = libadwaita::AlertDialog::new(Some(heading), Some(body));
    dlg.add_response("ok", "OK");
    dlg.set_default_response(Some("ok"));
    dlg.set_close_response("ok");
    dlg.connect_response(None, |d, _| {
        d.close();
    });
    dlg.present(Some(parent));
}

fn show_update_error(parent: &libadwaita::ApplicationWindow, message: &str) {
    show_simple_alert(parent, "Update failed", message);
}

fn present_update_dialog(parent: &libadwaita::ApplicationWindow, info: crate::updater::UpdateInfo) {
    let cur = crate::updater::packaged_version();
    let dlg = libadwaita::AlertDialog::new(
        Some("Update available"),
        Some(&format!(
            "Version {} is available (you are on v{})",
            info.version, cur
        )),
    );
    dlg.add_response("later", "Not now");
    dlg.add_response("release", "View release…");
    dlg.add_response("download", "Download and install");
    dlg.set_close_response("later");
    dlg.set_default_response(Some("download"));
    dlg.set_response_appearance("download", libadwaita::ResponseAppearance::Suggested);

    let parent_for_uri = parent.clone();
    let release_url = info.release_page_url.clone();
    let download_info = info;
    let win_send = glib::SendWeakRef::from(parent.downgrade());

    dlg.connect_response(None, move |d, response| match response {
        "download" => {
            let ii = download_info.clone();
            let ws = win_send.clone();
            std::thread::spawn(move || {
                if let Err(e) = crate::updater::download_and_apply(&ii) {
                    glib::MainContext::default().invoke(move || {
                        if let Some(w) = ws.upgrade() {
                            show_update_error(&w, &e.to_string());
                        }
                    });
                }
            });
            d.close();
        }
        "release" => {
            let launcher = gtk::UriLauncher::new(&release_url);
            launcher.launch(Some(&parent_for_uri), None::<&gio::Cancellable>, |res| {
                if let Err(e) = res {
                    eprintln!("Could not open release page: {e}");
                }
            });
        }
        _ => {
            d.close();
        }
    });
    dlg.present(Some(parent));
}

fn color_scheme_from_menu_value(s: &str) -> ColorScheme {
    match s {
        "light" => ColorScheme::ForceLight,
        "dark" => ColorScheme::ForceDark,
        "default" | _ => ColorScheme::Default,
    }
}

fn menu_value_for_color_scheme(scheme: ColorScheme) -> &'static str {
    match scheme {
        ColorScheme::ForceLight | ColorScheme::PreferLight => "light",
        ColorScheme::ForceDark | ColorScheme::PreferDark => "dark",
        ColorScheme::Default => "default",
        _ => "default",
    }
}

fn build_menu_model(ui_dark: bool, recent_menu: &gio::Menu) -> gio::Menu {
    let menu = gio::Menu::new();

    let file = gio::Menu::new();
    file.append_item(&menu_row_with_icon("New…", "win.new", "new", ui_dark));
    file.append_item(&menu_row_with_icon(
        "New Tab",
        "win.new_tab",
        "new",
        ui_dark,
    ));
    file.append_item(&menu_row_with_icon("Open…", "win.open", "open", ui_dark));
    file.append_item(&menu_submenu_row(
        "Recent Files",
        recent_menu,
        "recent",
        ui_dark,
    ));
    file.append_item(&menu_row_with_icon("Save", "win.save", "save", ui_dark));
    file.append_item(&menu_row_with_icon(
        "Save As…",
        "win.save_as",
        "save_as",
        ui_dark,
    ));
    file.append_item(&menu_row_with_icon(
        "Close Tab",
        "win.close_tab",
        "close",
        ui_dark,
    ));
    menu.append_item(&menu_root_submenu_row("_File", &file, "file", ui_dark));

    let canvas_menu = gio::Menu::new();
    canvas_menu.append_item(&menu_row_with_icon(
        "Resize canvas…",
        "win.canvas_resize",
        "resize",
        ui_dark,
    ));
    canvas_menu.append_item(&menu_row_with_icon(
        "Flip X",
        "win.canvas_flip_x",
        "flip_x",
        ui_dark,
    ));
    canvas_menu.append_item(&menu_row_with_icon(
        "Flip Y",
        "win.canvas_flip_y",
        "flip_y",
        ui_dark,
    ));
    canvas_menu.append_item(&menu_row_with_icon(
        "Rotate",
        "win.canvas_rotate_cw",
        "rotate",
        ui_dark,
    ));
    canvas_menu.append_item(&menu_row_with_icon(
        "Pixel grid",
        "win.show_pixel_grid",
        "grid",
        ui_dark,
    ));
    menu.append_item(&menu_root_submenu_row(
        "_Canvas",
        &canvas_menu,
        "canvas",
        ui_dark,
    ));

    let settings = gio::Menu::new();
    settings.append_item(&menu_row_with_icon(
        "Keybinds…",
        "win.keybinds",
        "keybinds",
        ui_dark,
    ));
    settings.append_item(&menu_row_with_icon(
        "Check for Updates…",
        "win.check_updates",
        "updates",
        ui_dark,
    ));
    let theme = gio::Menu::new();
    theme.append_item(&menu_row_with_icon(
        "_Default",
        "win.color_scheme('default')",
        "theme_default",
        ui_dark,
    ));
    theme.append_item(&menu_row_with_icon(
        "_Light",
        "win.color_scheme('light')",
        "theme_light",
        ui_dark,
    ));
    theme.append_item(&menu_row_with_icon(
        "_Dark",
        "win.color_scheme('dark')",
        "theme_dark",
        ui_dark,
    ));
    settings.append_item(&menu_submenu_row("Color _theme", &theme, "theme", ui_dark));

    let pal_menu = gio::Menu::new();
    pal_menu.append_item(&menu_row_with_icon(
        "Import hex…",
        "win.palette_import",
        "import_hex",
        ui_dark,
    ));
    pal_menu.append_item(&menu_row_with_icon(
        "Export hex…",
        "win.palette_export",
        "export_hex",
        ui_dark,
    ));
    pal_menu.append_item(&menu_row_with_icon(
        "Manage palettes…",
        "win.palette_manage",
        "manage_palettes",
        ui_dark,
    ));
    settings.append_item(&menu_submenu_row(
        "_Palettes",
        &pal_menu,
        "palettes",
        ui_dark,
    ));
    menu.append_item(&menu_root_submenu_row(
        "_Settings",
        &settings,
        "settings",
        ui_dark,
    ));

    menu
}

fn register_window_menu_actions(
    window: &libadwaita::ApplicationWindow,
    state: &SharedState,
    layers_cell: &LayersCell,
    canvas: &CanvasCell,
    tool_dd_cell: &ToolDdCell,
    tool_strings: &gtk::StringList,
    title_cell: &WindowTitleCell,
    recent_menu: Rc<gio::Menu>,
    palette_sidebar: PaletteSidebar,
) {
    let st = state.clone();
    let lc = layers_cell.clone();
    let cv = canvas.clone();
    let tc = title_cell.clone();
    let w = window.clone();

    let new_act = gio::SimpleAction::new("new", None);
    new_act.connect_activate(move |_, _| {
        new_document_dialog(&w, &st, &lc, &cv, &tc);
    });
    app_add_action(window, &new_act);

    let st = state.clone();
    let lc = layers_cell.clone();
    let cv = canvas.clone();
    let tc = title_cell.clone();
    let new_tab_act = gio::SimpleAction::new("new_tab", None);
    new_tab_act.connect_activate(move |_, _| {
        create_tab_ui(Document::new(800, 600), false, false, true, &st, &lc, &cv, &tc);
    });
    app_add_action(window, &new_tab_act);

    let tc = title_cell.clone();
    let close_tab_act = gio::SimpleAction::new("close_tab", None);
    close_tab_act.connect_activate(move |_, _| {
        close_active_tab(&tc);
    });
    app_add_action(window, &close_tab_act);

    let st = state.clone();
    let cv = canvas.clone();
    let tc = title_cell.clone();
    let w = window.clone();
    let tab_save_act = gio::SimpleAction::new("tab_save", None);
    tab_save_act.connect_activate(move |_, _| {
        let tab_id = tc.borrow().as_ref().and_then(|chrome| {
            let page = chrome.context_menu_page.borrow().clone()?;
            find_tab_id_for_page(&chrome.pages.borrow(), &page)
        });
        if let Some(tab_id) = tab_id {
            save_tab(&w, tab_id, &st, &cv, &tc, None);
        }
    });
    app_add_action(window, &tab_save_act);

    let tc = title_cell.clone();
    let tab_close_ctx_act = gio::SimpleAction::new("tab_close_ctx", None);
    tab_close_ctx_act.connect_activate(move |_, _| {
        let target = tc.borrow().as_ref().and_then(|chrome| {
            let page = chrome.context_menu_page.borrow().clone()?;
            Some((chrome.tab_view.clone(), page))
        });
        if let Some((tab_view, page)) = target {
            tab_view.close_page(&page);
        }
    });
    app_add_action(window, &tab_close_ctx_act);

    let st = state.clone();
    let lc = layers_cell.clone();
    let cv = canvas.clone();
    let tc = title_cell.clone();
    let w = window.clone();
    let tab_close_others_act = gio::SimpleAction::new("tab_close_others", None);
    tab_close_others_act.connect_activate(move |_, _| {
        let keep_id = tc.borrow().as_ref().and_then(|chrome| {
            let page = chrome.context_menu_page.borrow().clone()?;
            find_tab_id_for_page(&chrome.pages.borrow(), &page)
        });
        let Some(keep_id) = keep_id else {
            return;
        };
        let others: VecDeque<u64> = st
            .borrow()
            .tab_ids()
            .into_iter()
            .filter(|&id| id != keep_id)
            .collect();
        if !others.is_empty() {
            close_tabs_sequentially(
                Rc::new(RefCell::new(others)),
                w.clone(),
                st.clone(),
                lc.clone(),
                cv.clone(),
                tc.clone(),
            );
        }
    });
    app_add_action(window, &tab_close_others_act);

    let st = state.clone();
    let lc = layers_cell.clone();
    let cv = canvas.clone();
    let tc = title_cell.clone();
    let w = window.clone();
    let recent_open = recent_menu.clone();
    let open_act = gio::SimpleAction::new("open", None);
    open_act.connect_activate(move |_, _| {
        open_file(&w, &st, &lc, &cv, &recent_open, &tc);
    });
    app_add_action(window, &open_act);

    let st = state.clone();
    let lc = layers_cell.clone();
    let cv = canvas.clone();
    let tc = title_cell.clone();
    let w_rec = window.clone();
    let recent_pick = recent_menu.clone();
    let open_recent_act = gio::SimpleAction::new("open_recent", Some(glib::VariantTy::STRING));
    open_recent_act.connect_activate(move |_, param| {
        let Some(p) = param else {
            return;
        };
        let Some(s) = p.get::<String>() else {
            return;
        };
        open_document_from_path(&w_rec, Path::new(&s), &st, &lc, &cv, &recent_pick, &tc);
    });
    app_add_action(window, &open_recent_act);

    let st = state.clone();
    let cv = canvas.clone();
    let tc = title_cell.clone();
    let w = window.clone();
    let save_act = gio::SimpleAction::new("save", None);
    save_act.connect_activate(move |_, _| {
        save_file(&w, &st, &cv, &tc);
    });
    app_add_action(window, &save_act);

    let st = state.clone();
    let cv = canvas.clone();
    let tc = title_cell.clone();
    let w = window.clone();
    let save_as_act = gio::SimpleAction::new("save_as", None);
    save_as_act.connect_activate(move |_, _| {
        save_file_as(&w, &st, &cv, &tc, None);
    });
    app_add_action(window, &save_as_act);

    let st = state.clone();
    let lc = layers_cell.clone();
    let cv = canvas.clone();
    let tc = title_cell.clone();
    let w = window.clone();
    let canvas_resize_act = gio::SimpleAction::new("canvas_resize", None);
    canvas_resize_act.connect_activate(move |_, _| {
        canvas_resize_dialog(&w, &st, &lc, &cv, &tc);
    });
    app_add_action(window, &canvas_resize_act);

    let st = state.clone();
    let lc = layers_cell.clone();
    let cv = canvas.clone();
    let tc = title_cell.clone();
    let canvas_flip_x_act = gio::SimpleAction::new("canvas_flip_x", None);
    canvas_flip_x_act.connect_activate(move |_, _| {
        let mut g = st.borrow_mut();
        commit_floating(&mut g);
        g.doc.flip_x();
        finalize_canvas_geometry_change(&mut g);
        drop(g);
        refresh_after_canvas_change(&st, &lc, &cv, &tc, false);
    });
    app_add_action(window, &canvas_flip_x_act);

    let st = state.clone();
    let lc = layers_cell.clone();
    let cv = canvas.clone();
    let tc = title_cell.clone();
    let canvas_flip_y_act = gio::SimpleAction::new("canvas_flip_y", None);
    canvas_flip_y_act.connect_activate(move |_, _| {
        let mut g = st.borrow_mut();
        commit_floating(&mut g);
        g.doc.flip_y();
        finalize_canvas_geometry_change(&mut g);
        drop(g);
        refresh_after_canvas_change(&st, &lc, &cv, &tc, false);
    });
    app_add_action(window, &canvas_flip_y_act);

    let st = state.clone();
    let lc = layers_cell.clone();
    let cv = canvas.clone();
    let tc = title_cell.clone();
    let canvas_rotate_act = gio::SimpleAction::new("canvas_rotate_cw", None);
    canvas_rotate_act.connect_activate(move |_, _| {
        let mut g = st.borrow_mut();
        commit_floating(&mut g);
        g.doc.rotate_90_cw();
        finalize_canvas_geometry_change(&mut g);
        drop(g);
        refresh_after_canvas_change(&st, &lc, &cv, &tc, true);
    });
    app_add_action(window, &canvas_rotate_act);

    let st_grid = state.clone();
    let cv_grid = canvas.clone();
    // Plain action: stateful toggles reserve a checkmark column for the entire submenu.
    let pixel_grid_act = gio::SimpleAction::new("show_pixel_grid", None);
    pixel_grid_act.connect_activate(move |_, _| {
        let mut st = st_grid.borrow_mut();
        st.show_pixel_grid = !st.show_pixel_grid;
        crate::settings::persist(&st);
        drop(st);
        queue_canvas(&cv_grid);
    });
    app_add_action(window, &pixel_grid_act);

    let st = state.clone();
    let cv = canvas.clone();
    let tc = title_cell.clone();
    let undo_act = gio::SimpleAction::new("undo", None);
    undo_act.connect_activate(move |_, _| {
        if st.borrow_mut().undo() {
            sync_window_title(&st, &tc);
            queue_canvas(&cv);
        }
    });
    app_add_action(window, &undo_act);

    let st = state.clone();
    let cv = canvas.clone();
    let tc = title_cell.clone();
    let redo_act = gio::SimpleAction::new("redo", None);
    redo_act.connect_activate(move |_, _| {
        if st.borrow_mut().redo() {
            sync_window_title(&st, &tc);
            queue_canvas(&cv);
        }
    });
    app_add_action(window, &redo_act);

    let st = state.clone();
    let cv = canvas.clone();
    let tc = title_cell.clone();
    let cut_act = gio::SimpleAction::new("cut", None);
    cut_act.connect_activate(move |_, _| {
        if cut_selection(&st) {
            sync_window_title(&st, &tc);
            queue_canvas(&cv);
        }
    });
    app_add_action(window, &cut_act);

    let st = state.clone();
    let copy_act = gio::SimpleAction::new("copy", None);
    copy_act.connect_activate(move |_, _| {
        copy_selection(&st);
    });
    app_add_action(window, &copy_act);

    let st = state.clone();
    let cv = canvas.clone();
    let td_p = tool_dd_cell.clone();
    let lc_p = layers_cell.clone();
    let tc_p = title_cell.clone();
    let w_p = window.clone();
    let paste_act = gio::SimpleAction::new("paste", None);
    paste_act.connect_activate(move |_, _| {
        try_paste_system_clipboard(&w_p, &st, &td_p, &cv, &lc_p, &tc_p);
    });
    app_add_action(window, &paste_act);

    let st = state.clone();
    let w_kb = window.clone();
    let ts_kb = tool_strings.clone();
    let kb_act = gio::SimpleAction::new("keybinds", None);
    kb_act.connect_activate(move |_, _| {
        keybinds_dialog(&w_kb, &st, &ts_kb);
    });
    app_add_action(window, &kb_act);

    let w_up = window.clone();
    let check_act = gio::SimpleAction::new("check_updates", None);
    check_act.connect_activate(move |_, _| {
        run_manual_update_check(&w_up);
    });
    app_add_action(window, &check_act);

    let initial_theme =
        menu_value_for_color_scheme(libadwaita::StyleManager::default().color_scheme());
    let theme_act = gio::SimpleAction::new_stateful(
        "color_scheme",
        Some(glib::VariantTy::STRING),
        &initial_theme.to_variant(),
    );
    let st_theme = state.clone();
    theme_act.connect_activate(move |act, param| {
        let Some(p) = param else {
            return;
        };
        let Some(s) = p.get::<String>() else {
            return;
        };
        libadwaita::StyleManager::default()
            .set_color_scheme(color_scheme_from_menu_value(s.as_str()));
        act.set_state(p);
        crate::settings::persist(&st_theme.borrow());
    });
    app_add_action(window, &theme_act);

    let st = state.clone();
    let cv = canvas.clone();
    let zi_act = gio::SimpleAction::new("zoom_in", None);
    zi_act.connect_activate(move |_, _| {
        zoom_step(&st, &cv, 1.25);
        queue_canvas(&cv);
    });
    app_add_action(window, &zi_act);

    let st = state.clone();
    let cv = canvas.clone();
    let zo_act = gio::SimpleAction::new("zoom_out", None);
    zo_act.connect_activate(move |_, _| {
        zoom_step(&st, &cv, 1.0 / 1.25);
        queue_canvas(&cv);
    });
    app_add_action(window, &zo_act);

    let st = state.clone();
    let cv = canvas.clone();
    let zf_act = gio::SimpleAction::new("zoom_fit", None);
    zf_act.connect_activate(move |_, _| {
        zoom_to_fit(&st, &cv);
        queue_canvas(&cv);
    });
    app_add_action(window, &zf_act);

    let st = state.clone();
    let w_pi = window.clone();
    let ps_i = palette_sidebar.clone();
    let palette_import_act = gio::SimpleAction::new("palette_import", None);
    palette_import_act.connect_activate(move |_, _| {
        import_palette_file(&w_pi, &st, &ps_i);
    });
    app_add_action(window, &palette_import_act);

    let st = state.clone();
    let w_pe = window.clone();
    let palette_export_act = gio::SimpleAction::new("palette_export", None);
    palette_export_act.connect_activate(move |_, _| {
        export_palette_file(&w_pe, &st);
    });
    app_add_action(window, &palette_export_act);

    let st = state.clone();
    let w_pm = window.clone();
    let ps_m = palette_sidebar.clone();
    let palette_manage_act = gio::SimpleAction::new("palette_manage", None);
    palette_manage_act.connect_activate(move |_, _| {
        manage_palettes_dialog(&w_pm, &st, &ps_m);
    });
    app_add_action(window, &palette_manage_act);
}

fn app_add_action(window: &libadwaita::ApplicationWindow, action: &gio::SimpleAction) {
    window.add_action(action);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn t23_rgb_hsv_roundtrip() {
        let colors = [
            [255u8, 0, 0, 255],
            [0, 255, 0, 255],
            [0, 0, 255, 255],
            [255, 255, 0, 255],
            [0, 255, 255, 255],
            [255, 0, 255, 255],
            [0, 0, 0, 255],
            [255, 255, 255, 255],
            [128, 128, 128, 255],
        ];
        for c in colors {
            let (h, s, v) = rgb_bytes_to_hsv(c);
            let (r, g, b) = hsv_to_rgb01(h, s, v);
            assert!((u8_chan(r) as i32 - c[0] as i32).abs() <= 1);
            assert!((u8_chan(g) as i32 - c[1] as i32).abs() <= 1);
            assert!((u8_chan(b) as i32 - c[2] as i32).abs() <= 1);
        }
    }

    #[test]
    fn t23_sv_on_hue_plane_cases() {
        assert_eq!(sv_on_hue_plane_for_rgb(0.0, [0, 0, 0, 255]), (0.0, 0.0));
        assert_eq!(sv_on_hue_plane_for_rgb(0.5, [0, 0, 0, 255]), (0.0, 0.0));

        let (gs, gv) = sv_on_hue_plane_for_rgb(0.25, [128, 128, 128, 255]);
        assert_eq!(gs, 0.0);
        assert!((gv - 128.0 / 255.0).abs() < 1e-6);

        let (rs, rv) = sv_on_hue_plane_for_rgb(0.0, [255, 0, 0, 255]);
        assert!((rs - 1.0).abs() < 1e-6);
        assert!((rv - 1.0).abs() < 1e-6);

        let (ps, pv) = sv_on_hue_plane_for_rgb(0.33, [255, 100, 50, 255]);
        assert!((0.0..=1.0).contains(&ps));
        assert!((0.0..=1.0).contains(&pv));
    }

    #[test]
    fn t23_u8_chan_clamping() {
        assert_eq!(u8_chan(-1.0), 0);
        assert_eq!(u8_chan(0.0), 0);
        assert_eq!(u8_chan(0.5), 128);
        assert_eq!(u8_chan(1.0), 255);
        assert_eq!(u8_chan(1.5), 255);
    }

    #[test]
    fn t23_tool_dropdown_formatting() {
        let tools = [
            ToolKind::Brush,
            ToolKind::Pixel,
            ToolKind::Eraser,
            ToolKind::Eyedropper,
            ToolKind::Fill,
            ToolKind::Line,
            ToolKind::Rect,
            ToolKind::Ellipse,
            ToolKind::SelectRect,
            ToolKind::MagicSelect,
            ToolKind::Move,
            ToolKind::Hand,
        ];
        for tool in tools {
            assert_eq!(
                tool_dropdown_model_string(tool, None),
                format!("{}\t", tool.display_name())
            );
            assert_eq!(
                tool_dropdown_model_string(tool, Some('x')),
                format!("{}\tX", tool.display_name())
            );
            assert_eq!(tool_for_display_name(tool.display_name()), Some(tool));
        }
        assert_eq!(tool_for_display_name("Unknown"), None);
    }

    #[test]
    fn t23_filename_sanitization_and_recent_label() {
        assert_eq!(sanitize_palette_filename_base("hello world"), "hello_world");
        assert_eq!(sanitize_palette_filename_base("test-file_v1"), "test-file_v1");
        assert_eq!(sanitize_palette_filename_base(""), "palette");
        assert_eq!(sanitize_palette_filename_base("@#$%"), "____");
        assert_eq!(recent_file_menu_label(Path::new("/tmp/test.txt")), "test.txt");
    }

    #[test]
    fn t23_selection_rects_and_color_scheme_roundtrip() {
        assert!(selection_rect_clipped(10.0, 10.0, 50.0, 50.0, 100, 100).is_some());
        assert!(selection_rect_clipped(-20.0, -20.0, -5.0, -5.0, 100, 100).is_none());

        let p = brush_point_rect(50.0, 50.0, 10.0);
        assert_eq!(p, (38, 38, 24, 24));
        let s = brush_segment_rect(0.0, 0.0, 100.0, 100.0, 5.0);
        assert!(s.2 > 100 && s.3 > 100);
        let q = brush_quadratic_rect(0.0, 0.0, 50.0, -10.0, 100.0, 100.0, 5.0);
        assert!(q.1 < -10 && q.2 > 100 && q.3 > 110);
        let l = pixel_line_rect(10.0, 20.0, 30.0, 40.0, 2.0);
        assert!(l.2 > 20 && l.3 > 20);

        assert_eq!(color_scheme_from_menu_value("light"), ColorScheme::ForceLight);
        assert_eq!(menu_value_for_color_scheme(ColorScheme::ForceLight), "light");
        assert_eq!(color_scheme_from_menu_value("dark"), ColorScheme::ForceDark);
        assert_eq!(menu_value_for_color_scheme(ColorScheme::ForceDark), "dark");
        assert_eq!(color_scheme_from_menu_value("default"), ColorScheme::Default);
        assert_eq!(menu_value_for_color_scheme(ColorScheme::Default), "default");
    }

    #[test]
    fn t24_quad_doc_rotated_and_zero_scale() {
        let mut f = FloatingSelection::new_pasted(10, 10, vec![], 0.0, 0.0);
        f.angle_deg = 90.0;
        let pts = floating_quad_doc(&f);
        assert!((pts[0].0 - 10.0).abs() < 1e-6 && (pts[0].1 - 0.0).abs() < 1e-6);
        assert!((pts[1].0 - 10.0).abs() < 1e-6 && (pts[1].1 - 10.0).abs() < 1e-6);
        assert!((pts[2].0 - 0.0).abs() < 1e-6 && (pts[2].1 - 10.0).abs() < 1e-6);
        assert!((pts[3].0 - 0.0).abs() < 1e-6 && (pts[3].1 - 0.0).abs() < 1e-6);
        assert!(doc_point_in_floating(5.0, 5.0, &f));

        let mut f_zero = FloatingSelection::new_pasted(10, 10, vec![], 0.0, 0.0);
        f_zero.scale_x = 0.0;
        assert!(!doc_point_in_floating(5.0, 5.0, &f_zero));

        let mut f_neg = FloatingSelection::new_pasted(10, 10, vec![], 0.0, 0.0);
        f_neg.scale_x = -1.0;
        assert!(!doc_point_in_floating(5.0, 5.0, &f_neg));
    }

    #[test]
    fn t24_dist_point_seg_and_center() {
        let a = (0.0, 0.0);
        let b = (3.0, 4.0);
        assert!((dist_point(a, b) - 5.0).abs() < 1e-6);
        assert!((dist_seg((1.5, 2.0), a, b) - 0.0).abs() < 1e-6);
        assert!((dist_seg((0.0, 5.0), a, a) - 5.0).abs() < 1e-6);
        let f = FloatingSelection::new_pasted(10, 10, vec![], 2.0, 4.0);
        let c = floating_transform_center(&f);
        assert!((c.0 - 7.0).abs() < 1e-6 && (c.1 - 9.0).abs() < 1e-6);
    }

    #[test]
    fn t24_float_press_types() {
        let f = FloatingSelection::new_pasted(100, 100, vec![], 0.0, 0.0);
        assert_eq!(float_press_at(50.0, -22.0, 1.0, &f), FloatPress::Rotate);
        assert_eq!(float_press_at(100.0, 0.0, 1.0, &f), FloatPress::Corner(1));
        assert_eq!(float_press_at(100.0, 50.0, 1.0, &f), FloatPress::Edge(1));
        assert_eq!(float_press_at(50.0, 50.0, 1.0, &f), FloatPress::Body);
        assert_eq!(float_press_at(200.0, 200.0, 1.0, &f), FloatPress::Outside);
    }

    #[test]
    fn t24_resize_corner_and_edge_and_flip() {
        let f = FloatingSelection::new_pasted(100, 100, vec![], 0.0, 0.0);
        let m = floating_image_to_doc_matrix(&f);
        let opp_anchor = m.transform_point(0.0, 100.0); // opposite of corner 1 (100, 0)

        let mut f2 = f.clone();
        apply_floating_resize_corner(&mut f2, 1, opp_anchor, (200.0, 0.0));
        assert!((f2.scale_x - 2.0).abs() < 1e-6);
        assert!((f2.scale_y - 1.0).abs() < 1e-6);
        assert!(!f2.flip_h && !f2.flip_v);
        let new_opp = floating_image_to_doc_matrix(&f2).transform_point(0.0, 100.0);
        assert!((new_opp.0 - opp_anchor.0).abs() < 1e-6 && (new_opp.1 - opp_anchor.1).abs() < 1e-6);

        // Drag corner 1 left past anchor x=0 -> flips horizontally
        let mut f3 = f.clone();
        apply_floating_resize_corner(&mut f3, 1, opp_anchor, (-50.0, 0.0));
        assert!(f3.flip_h);

        // Edge 1 (right edge) anchored at opposite left midpoint
        let (ax, ay) = edge_anchor_local_for_resize(1, 100.0, 100.0);
        let edge_anchor = m.transform_point(ax, ay);
        let mut f4 = f.clone();
        apply_floating_resize_edge(&mut f4, 1, edge_anchor, (150.0, 50.0));
        assert!((f4.scale_x - 1.5).abs() < 1e-6);
        assert!((f4.scale_y - 1.0).abs() < 1e-6);
    }

    #[test]
    fn t24_cairo_stride_tight() {
        // 2x1 BGRA with 12-byte stride (4 bytes padding at end of row)
        let src = vec![
            0x11, 0x22, 0x33, 0xFF, 0x44, 0x55, 0x66, 0xAA, 0xDE, 0xAD, 0xBE, 0xEF,
        ];
        let out = cairo_stride_to_premul_rgba_tight(&src, 2, 1, 12);
        assert_eq!(out, vec![0x33, 0x22, 0x11, 0xFF, 0x66, 0x55, 0x44, 0xAA]);
    }

    #[test]
    fn t24_rasterize_floating_to_premul_cases() {
        let data = [200u8, 100, 50, 255].repeat(4);
        let f = FloatingSelection::new_pasted(2, 2, data.clone(), 5.0, 6.0);
        let (x, y, rw, rh, premul) = rasterize_floating_to_premul(&f).expect("rasterize");
        assert_eq!((x, y, rw, rh), (5, 6, 2, 2));
        assert_eq!(premul, data);

        let mut f_huge = FloatingSelection::new_pasted(10, 10, vec![255u8; 400], 0.0, 0.0);
        f_huge.scale_x = 1000.0;
        assert!(rasterize_floating_to_premul(&f_huge).is_none());

        let mut f_neg = FloatingSelection::new_pasted(10, 10, vec![255u8; 400], 0.0, 0.0);
        f_neg.scale_x = -1.0;
        assert!(rasterize_floating_to_premul(&f_neg).is_none());
    }

    fn red_float() -> FloatingSelection {
        FloatingSelection::new_pasted(2, 2, [255u8, 0, 0, 255].repeat(4), 1.0, 1.0)
    }

    fn px(doc: &Document, x: usize, y: usize) -> [u8; 4] {
        let l = &doc.layers[doc.active_layer];
        let i = (y * doc.width as usize + x) * 4;
        l.pixels[i..i + 4].try_into().unwrap()
    }

    #[test]
    fn t25_commit_floating_for_active_tab_bakes_into_doc() {
        let mut st = AppState::new();
        st.doc = Document::new(4, 4);
        let tab = st.active_tab_id;
        assert!(!commit_floating_for_tab(&mut st, tab));

        st.floating = Some(red_float());
        assert!(st.tab_has_floating(tab));
        let rev = st.tab_visual_revision(tab);
        assert!(commit_floating_for_tab(&mut st, tab));
        assert!(st.floating.is_none());
        assert!(!st.tab_has_floating(tab));
        assert!(st.modified);
        assert_ne!(st.tab_visual_revision(tab), rev);
        assert_eq!(px(&st.doc, 1, 1), [255, 0, 0, 255]);
        assert_eq!(px(&st.doc, 2, 2), [255, 0, 0, 255]);
        assert!(st.history.can_undo());
    }

    #[test]
    fn t25_commit_floating_for_parked_tab_bakes_into_parked_doc() {
        let mut st = AppState::new();
        st.doc = Document::new(4, 4);
        let first = st.active_tab_id;
        st.floating = Some(red_float());
        let second = st.add_tab(Document::new(4, 4), false, false, true);
        assert_eq!(st.active_tab_id, second);
        assert!(st.tab_has_floating(first));
        assert!(!st.tab_has_floating(second));
        assert_eq!(st.tab_modified(first), Some(false));
        let rev = st.tab_visual_revision(first);

        assert!(commit_floating_for_tab(&mut st, first));
        assert!(!st.tab_has_floating(first));
        assert_eq!(st.tab_modified(first), Some(true));
        assert_ne!(st.tab_visual_revision(first), rev);
        let doc = st.tab_doc(first).unwrap();
        assert_eq!(px(doc, 1, 1), [255, 0, 0, 255]);
        // The active tab is untouched.
        assert!(!st.modified);
        assert_ne!(px(&st.doc, 1, 1), [255, 0, 0, 255]);
    }
}
