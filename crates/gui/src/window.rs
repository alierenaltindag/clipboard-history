#![cfg(feature = "gtk")]

use crate::focus_dismiss::{DismissAction, FocusDismissController};
use crate::injector::InjectorCascade;
use crate::list_row::EntryRow;
use crate::search::{CategoryFilter, FuzzySearchEngine};
use crate::transforms_dialog::{
    show_transforms_popover, ActionCallback, EntryCallback, TransformsOptions, VoidCallback,
};
use clipboard_history_core::config::AppConfig;
use clipboard_history_core::domain::{ClipboardEntry, EntryType};
use clipboard_history_core::ipc::{IpcClient, IpcRequest, IpcResponse};
use clipboard_history_core::transforms::TextTransforms;
use gdk4::Key;
use gio::prelude::ActionMapExt;
use gtk4::prelude::*;
use gtk4::{
    Box as GtkBox, Button, CheckButton, EventControllerFocus, EventControllerKey,
    EventControllerMotion, GestureClick, GestureDrag, Label, ListBox, ListBoxRow, Orientation,
    Popover, PropagationPhase, ScrolledWindow, SearchEntry, Window,
};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use tracing::info;

#[derive(Clone, PartialEq, Eq)]
struct RenderedListFingerprint {
    entries: Vec<(String, bool, chrono::DateTime<chrono::Utc>)>,
    pinned_collapsed: bool,
    daemon_connected: bool,
    filter: CategoryFilter,
    query: String,
    diff_marked_id: Option<String>,
}

fn find_visible_popover(root: &impl IsA<gtk4::Widget>) -> Option<Popover> {
    let mut child = root.first_child();
    while let Some(widget) = child {
        if let Ok(pop) = widget.clone().downcast::<Popover>() {
            if pop.is_visible() {
                return Some(pop);
            }
        }
        if let Some(found) = find_visible_popover(&widget) {
            return Some(found);
        }
        child = widget.next_sibling();
    }
    None
}

fn find_actions_button(root: &impl IsA<gtk4::Widget>) -> Option<Button> {
    let mut child = root.first_child();
    while let Some(widget) = child {
        if let Ok(btn) = widget.clone().downcast::<Button>() {
            if btn.has_css_class("card-action-btn") {
                return Some(btn);
            }
        }
        if let Some(found) = find_actions_button(&widget) {
            return Some(found);
        }
        child = widget.next_sibling();
    }
    None
}

fn has_visible_transient_modal(main_win: &Window) -> bool {
    for widget in gtk4::Window::list_toplevels() {
        if let Ok(w) = widget.downcast::<Window>() {
            if &w != main_win && w.is_visible() && w.transient_for().as_ref() == Some(main_win) {
                return true;
            }
        }
    }
    false
}

fn cancel_dismiss_timer(dismiss_timer: &Rc<RefCell<Option<glib::SourceId>>>) {
    if let Some(src) = dismiss_timer.borrow_mut().take() {
        src.remove();
    }
}

fn schedule_dismiss_evaluation(
    window: &Window,
    focus_dismiss: &Rc<RefCell<FocusDismissController>>,
    dismiss_timer: &Rc<RefCell<Option<glib::SourceId>>>,
    seq: u64,
    delay_ms: u64,
) {
    cancel_dismiss_timer(dismiss_timer);
    let win_cb = window.clone();
    let fd_cb = Rc::clone(focus_dismiss);
    let dt_cb = Rc::clone(dismiss_timer);

    let source_id =
        glib::timeout_add_local_once(std::time::Duration::from_millis(delay_ms), move || {
            *dt_cb.borrow_mut() = None;
            let has_child_surface =
                find_visible_popover(&win_cb).is_some() || has_visible_transient_modal(&win_cb);
            let outcome = fd_cb.borrow_mut().evaluate_dismiss_timer(
                seq,
                win_cb.is_visible(),
                win_cb.is_active(),
                has_child_surface,
            );
            match outcome {
                DismissAction::HideWindow => {
                    win_cb.set_visible(false);
                }
                DismissAction::None
                    if has_child_surface && win_cb.is_visible() && !win_cb.is_active() =>
                {
                    // Re-check periodically while an untracked child popover (e.g., SearchEntry GtkPopoverMenu)
                    // or modal child dialog is open and parent window has lost active focus.
                    schedule_dismiss_evaluation(&win_cb, &fd_cb, &dt_cb, seq, 150);
                }
                _ => {}
            }
        });
    *dismiss_timer.borrow_mut() = Some(source_id);
}

fn apply_dismiss_action(
    window: &Window,
    focus_dismiss: &Rc<RefCell<FocusDismissController>>,
    dismiss_timer: &Rc<RefCell<Option<glib::SourceId>>>,
    action: DismissAction,
) {
    match action {
        DismissAction::None => {}
        DismissAction::CancelTimer => cancel_dismiss_timer(dismiss_timer),
        DismissAction::ScheduleCheck { seq, delay_ms } => {
            schedule_dismiss_evaluation(window, focus_dismiss, dismiss_timer, seq, delay_ms);
        }
        DismissAction::HideWindow => {
            cancel_dismiss_timer(dismiss_timer);
            window.set_visible(false);
        }
    }
}

#[cfg(feature = "gtk")]
pub struct ClipboardWindow {
    pub window: Window,
    config: Rc<RefCell<AppConfig>>,
    #[allow(dead_code)]
    list_box: ListBox,
    entries: Rc<RefCell<Vec<ClipboardEntry>>>,
    #[allow(dead_code)]
    filtered_entries: Rc<RefCell<Vec<ClipboardEntry>>>,
    #[allow(dead_code)]
    current_filter: Rc<RefCell<CategoryFilter>>,
    #[allow(dead_code)]
    current_query: Rc<RefCell<String>>,
    #[allow(dead_code)]
    search_seq: Rc<RefCell<u64>>,
    filter_and_render: Rc<dyn Fn()>,
    daemon_connected: Rc<RefCell<bool>>,
    #[allow(dead_code)]
    toast_overlay: libadwaita::ToastOverlay,
    search_entry: SearchEntry,
    focus_dismiss: Rc<RefCell<FocusDismissController>>,
    dismiss_timer: Rc<RefCell<Option<glib::SourceId>>>,
    refresh_in_flight: Rc<Cell<bool>>,
    paused_banner: GtkBox,
}

#[cfg(feature = "gtk")]
impl ClipboardWindow {
    #[allow(clippy::type_complexity)]
    pub fn new(app: &impl IsA<gtk4::Application>, config: AppConfig) -> Self {
        let config = Rc::new(RefCell::new(config));
        let (init_width, init_height, auto_check_updates) = {
            let cfg = config.borrow();
            (
                cfg.ui.window_width as i32,
                cfg.ui.window_height as i32,
                cfg.updates.auto_check,
            )
        };
        let window = Window::builder()
            .application(app)
            .title("Clipboard History")
            .icon_name("clipboard-history")
            .default_width(init_width)
            .default_height(init_height)
            .resizable(false)
            .hide_on_close(true)
            .decorated(false)
            .build();
        window.add_css_class("clipboard-window");
        window.connect_realize(|w| {
            Self::apply_x11_popup_hints(w);
        });
        window.connect_map(|w| {
            Self::apply_x11_popup_hints(w);
        });

        // Apply modern CSS styles
        crate::style::apply_application_styles();

        let focus_dismiss = Rc::new(RefCell::new(FocusDismissController::new()));
        let dismiss_timer: Rc<RefCell<Option<glib::SourceId>>> = Rc::new(RefCell::new(None));
        let refresh_in_flight = Rc::new(Cell::new(false));

        let main_box = GtkBox::new(Orientation::Vertical, 0);
        main_box.add_css_class("main-box");

        // Header container without WindowHandle (avoids compositor right-click titlebar window menus)
        let header_box = GtkBox::new(Orientation::Vertical, 0);

        // 1. Windows 11 Top Category Tabs Bar with Settings Button
        let top_tab_container = GtkBox::new(Orientation::Horizontal, 4);
        top_tab_container.add_css_class("category-tabs-bar");
        top_tab_container.set_valign(gtk4::Align::Center);

        let tab_defs: [(CategoryFilter, &str, &str); 3] = [
            (CategoryFilter::All, "📋", "Clipboard (All)"),
            (CategoryFilter::Images, "🖼️", "Images"),
            (CategoryFilter::Code, "💻", "Code"),
        ];

        let mut tab_buttons: Vec<Button> = Vec::new();
        for (cat, icon, tooltip) in tab_defs.iter() {
            let btn = Button::with_label(icon);
            btn.set_tooltip_text(Some(tooltip));
            btn.add_css_class("category-tab");
            if *cat == CategoryFilter::All {
                btn.add_css_class("tab-active");
            }
            top_tab_container.append(&btn);
            tab_buttons.push(btn);
        }

        let top_spacer = GtkBox::new(Orientation::Horizontal, 0);
        top_spacer.set_hexpand(true);
        top_tab_container.append(&top_spacer);

        let settings_btn = Button::from_icon_name("preferences-system-symbolic");
        settings_btn.add_css_class("header-btn");
        settings_btn.set_tooltip_text(Some("Preferences"));
        top_tab_container.append(&settings_btn);

        header_box.append(&top_tab_container);

        let win_for_settings = window.clone();
        let cfg_for_settings = Rc::clone(&config);
        let fd_for_settings = Rc::clone(&focus_dismiss);
        let dt_for_settings = Rc::clone(&dismiss_timer);
        settings_btn.connect_clicked(move |_| {
            let action = fd_for_settings.borrow_mut().on_hide();
            apply_dismiss_action(
                &win_for_settings,
                &fd_for_settings,
                &dt_for_settings,
                action,
            );
            win_for_settings.set_visible(false);
            let cfg_cell = Rc::clone(&cfg_for_settings);
            glib::MainContext::default().spawn_local(async move {
                let fresh_cfg = Self::fetch_latest_config().await;
                *cfg_cell.borrow_mut() = fresh_cfg.clone();
                crate::settings_dialog::SettingsDialog::show(None, fresh_cfg);
            });
        });

        // 2. Windows 11 Subhead: Left "Clipboard" title, Right "Clear all" button
        let subhead_box = GtkBox::new(Orientation::Horizontal, 6);
        subhead_box.add_css_class("win11-subhead");
        subhead_box.set_valign(gtk4::Align::Center);

        let subhead_title = Label::new(Some("Clipboard"));
        subhead_title.add_css_class("win11-title");
        subhead_box.append(&subhead_title);

        let subhead_spacer = GtkBox::new(Orientation::Horizontal, 0);
        subhead_spacer.set_hexpand(true);
        subhead_box.append(&subhead_spacer);

        let clear_all_btn = Button::with_label("Clear all");
        clear_all_btn.add_css_class("win11-clear-btn");
        clear_all_btn.set_tooltip_text(Some("Clear history (Pinned items are preserved)"));
        subhead_box.append(&clear_all_btn);

        header_box.append(&subhead_box);

        // Claim header secondary/middle clicks in Capture phase so no native compositor menu opens
        let header_rc_guard = GestureClick::new();
        header_rc_guard.set_button(3);
        header_rc_guard.set_propagation_phase(PropagationPhase::Capture);
        header_rc_guard.connect_pressed(|gesture, _, _, _| {
            gesture.set_state(gtk4::EventSequenceState::Claimed);
        });
        header_box.add_controller(header_rc_guard);

        main_box.append(&header_box);

        // 3. Update notification banner (shown when a newer version is available)
        let update_banner = GtkBox::new(Orientation::Horizontal, 8);
        update_banner.add_css_class("update-banner");
        update_banner.set_margin_start(10);
        update_banner.set_margin_end(10);
        update_banner.set_margin_top(4);
        update_banner.set_margin_bottom(4);
        update_banner.set_valign(gtk4::Align::Center);
        update_banner.set_visible(false);

        let update_icon = gtk4::Image::from_icon_name("system-software-update-symbolic");
        update_icon.set_pixel_size(16);
        update_banner.append(&update_icon);

        let update_label = Label::new(Some("A newer version is available!"));
        update_label.set_hexpand(true);
        update_label.set_xalign(0.0);
        update_banner.append(&update_label);

        let update_btn = Button::with_label("Update Now");
        update_btn.add_css_class("suggested-action");
        update_btn.add_css_class("small-button");
        update_banner.append(&update_btn);

        let close_banner_btn = Button::from_icon_name("window-close-symbolic");
        close_banner_btn.add_css_class("flat");
        close_banner_btn.set_tooltip_text(Some("Dismiss"));
        update_banner.append(&close_banner_btn);

        let banner_to_hide = update_banner.clone();
        close_banner_btn.connect_clicked(move |_| {
            banner_to_hide.set_visible(false);
        });

        let u_label = update_label.clone();
        let u_btn = update_btn.clone();
        update_btn.connect_clicked(move |_| {
            if u_btn.label().as_deref() == Some("Restart App") {
                u_btn.set_sensitive(false);
                crate::app::restart_gui_application(false);
                return;
            }

            u_btn.set_sensitive(false);
            u_label.set_text("Updating...");
            let l_ref = u_label.clone();
            let b_ref = u_btn.clone();
            glib::MainContext::default().spawn_local(async move {
                if let Ok(client) = IpcClient::connect().await {
                    match client.send(&IpcRequest::ApplyUpdate).await {
                        Ok(IpcResponse::UpdateApplyResult { success, message }) => {
                            if success {
                                l_ref.set_text("Restarting daemon...");
                                let l_poll = l_ref.clone();
                                let b_poll = b_ref.clone();
                                glib::MainContext::default().spawn_local(async move {
                                    tokio::time::sleep(std::time::Duration::from_millis(1500))
                                        .await;
                                    l_poll.set_text("Update ready! Restart app to finish.");
                                    b_poll.set_label("Restart App");
                                    b_poll.set_sensitive(true);
                                });
                            } else {
                                l_ref.set_text(&format!("Error: {}", message));
                                b_ref.set_sensitive(true);
                            }
                        }
                        _ => {
                            l_ref.set_text("Update failed.");
                            b_ref.set_sensitive(true);
                        }
                    }
                }
            });
        });

        main_box.append(&update_banner);

        // Paused monitoring banner (shown whenever daemon clipboard tracking is paused)
        let paused_banner = GtkBox::new(Orientation::Horizontal, 8);
        paused_banner.add_css_class("update-banner");
        paused_banner.set_margin_start(10);
        paused_banner.set_margin_end(10);
        paused_banner.set_margin_top(4);
        paused_banner.set_margin_bottom(4);
        paused_banner.set_valign(gtk4::Align::Center);
        paused_banner.set_visible(false);

        let paused_icon = gtk4::Image::from_icon_name("media-playback-pause-symbolic");
        paused_icon.set_pixel_size(16);
        paused_banner.append(&paused_icon);

        let paused_label = Label::new(Some("Clipboard tracking is paused"));
        paused_label.set_hexpand(true);
        paused_label.set_xalign(0.0);
        paused_banner.append(&paused_label);

        let resume_btn = Button::with_label("Resume");
        resume_btn.add_css_class("suggested-action");
        resume_btn.add_css_class("small-button");
        paused_banner.append(&resume_btn);

        main_box.append(&paused_banner);

        // Check if an update is available in background when auto-check is enabled
        let banner_show = update_banner.clone();
        let label_show = update_label.clone();
        let btn_show = update_btn.clone();
        if auto_check_updates {
            glib::MainContext::default().spawn_local(async move {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                if let Ok(client) = IpcClient::connect().await {
                    if let Ok(IpcResponse::UpdateCheckResult {
                        update_available,
                        current_version,
                        latest_version,
                        ..
                    }) = client.send(&IpcRequest::CheckForUpdates).await
                    {
                        let gui_ver = env!("CARGO_PKG_VERSION");
                        if update_available {
                            label_show
                                .set_text(&format!("Version v{} is available!", latest_version));
                            btn_show.set_label("Update Now");
                            banner_show.set_visible(true);
                        } else if clipboard_history_core::updater::is_newer_version(
                            gui_ver,
                            &current_version,
                        ) {
                            label_show.set_text(&format!(
                                "v{} ready! Restart required.",
                                current_version
                            ));
                            btn_show.set_label("Restart App");
                            btn_show.set_sensitive(true);
                            banner_show.set_visible(true);
                        }
                    }
                }
            });
        }

        // Track pointer interactions (all mouse buttons) & header drag cleanly via FocusDismissController
        let click_capture = GestureClick::new();
        click_capture.set_button(0);
        click_capture.set_propagation_phase(PropagationPhase::Capture);
        let fd_press = Rc::clone(&focus_dismiss);
        let dt_press = Rc::clone(&dismiss_timer);
        let win_press = window.clone();
        click_capture.connect_pressed(move |_, _, _, _| {
            let action = fd_press.borrow_mut().on_pointer_button_event(true);
            apply_dismiss_action(&win_press, &fd_press, &dt_press, action);
        });
        let fd_rel = Rc::clone(&focus_dismiss);
        let dt_rel = Rc::clone(&dismiss_timer);
        let win_rel = window.clone();
        click_capture.connect_released(move |_, _, _, _| {
            let action = fd_rel.borrow_mut().on_pointer_button_event(false);
            apply_dismiss_action(&win_rel, &fd_rel, &dt_rel, action);
        });
        let fd_stop = Rc::clone(&focus_dismiss);
        let dt_stop = Rc::clone(&dismiss_timer);
        let win_stop = window.clone();
        click_capture.connect_stopped(move |_| {
            let action = fd_stop.borrow_mut().on_pointer_button_event(false);
            apply_dismiss_action(&win_stop, &fd_stop, &dt_stop, action);
        });
        window.add_controller(click_capture);

        let drag_move = GestureDrag::new();
        drag_move.set_button(1);
        drag_move.set_propagation_phase(PropagationPhase::Bubble);
        let native_move_started = Rc::new(RefCell::new(false));
        let fd_drag_start = Rc::clone(&focus_dismiss);
        let dt_drag_start = Rc::clone(&dismiss_timer);
        let win_drag_start = window.clone();
        let nm_start = Rc::clone(&native_move_started);
        drag_move.connect_drag_begin(move |_, _, _| {
            *nm_start.borrow_mut() = false;
            let action = fd_drag_start.borrow_mut().on_drag_changed(true);
            apply_dismiss_action(&win_drag_start, &fd_drag_start, &dt_drag_start, action);
        });
        let win_drag_upd = window.clone();
        let nm_upd = Rc::clone(&native_move_started);
        drag_move.connect_drag_update(move |gesture, ox, oy| {
            if *nm_upd.borrow() || (ox.abs() <= 4.0 && oy.abs() <= 4.0) {
                return;
            }
            if let Some(surface) = win_drag_upd.surface() {
                if let Ok(toplevel) = surface.downcast::<gdk4::Toplevel>() {
                    if let Some(ev) = gesture.last_event(gesture.current_sequence().as_ref()) {
                        if let Some(dev) = ev.device() {
                            let (sx, sy) = ev.position().unwrap_or((0.0, 0.0));
                            toplevel.begin_move(&dev, 1, sx, sy, ev.time());
                            *nm_upd.borrow_mut() = true;
                            gesture.set_state(gtk4::EventSequenceState::Claimed);
                        }
                    }
                }
            }
        });
        let fd_drag_end = Rc::clone(&focus_dismiss);
        let dt_drag_end = Rc::clone(&dismiss_timer);
        let win_drag_end = window.clone();
        let nm_end = Rc::clone(&native_move_started);
        drag_move.connect_drag_end(move |_, _, _| {
            *nm_end.borrow_mut() = false;
            let action = fd_drag_end.borrow_mut().on_drag_changed(false);
            apply_dismiss_action(&win_drag_end, &fd_drag_end, &dt_drag_end, action);
        });
        let fd_drag_cancel = Rc::clone(&focus_dismiss);
        let dt_drag_cancel = Rc::clone(&dismiss_timer);
        let win_drag_cancel = window.clone();
        let nm_cancel = Rc::clone(&native_move_started);
        drag_move.connect_cancel(move |_, _| {
            *nm_cancel.borrow_mut() = false;
            let action = fd_drag_cancel.borrow_mut().on_drag_changed(false);
            apply_dismiss_action(&win_drag_cancel, &fd_drag_cancel, &dt_drag_cancel, action);
        });
        header_box.add_controller(drag_move);

        let fd_active = Rc::clone(&focus_dismiss);
        let dt_active = Rc::clone(&dismiss_timer);
        window.connect_is_active_notify(move |w| {
            let action = fd_active.borrow_mut().on_active_changed(w.is_active());
            apply_dismiss_action(w, &fd_active, &dt_active, action);
        });

        // 3. Compact Search Bar
        let search_entry = SearchEntry::new();
        search_entry.set_search_delay(0);
        search_entry.add_css_class("compact-search-bar");
        search_entry.set_placeholder_text(Some("Search clipboard history..."));
        let search_focus_ctrl = EventControllerFocus::new();
        search_entry.add_controller(search_focus_ctrl.clone());
        main_box.append(&search_entry);

        let fd_hide_notify = Rc::clone(&focus_dismiss);
        let dt_hide_notify = Rc::clone(&dismiss_timer);
        let se_hide_notify = search_entry.clone();
        window.connect_hide(move |w| {
            let action = fd_hide_notify.borrow_mut().on_hide();
            apply_dismiss_action(w, &fd_hide_notify, &dt_hide_notify, action);
            let w_idle = w.clone();
            let se = se_hide_notify.clone();
            glib::idle_add_local_once(move || {
                if !w_idle.is_visible() && !se.text().is_empty() {
                    se.set_text("");
                }
            });
        });

        // View Stack: smooth crossfade between list of items and empty state
        let view_stack = gtk4::Stack::new();
        view_stack.add_css_class("history-stack");
        view_stack.set_transition_type(gtk4::StackTransitionType::Crossfade);
        view_stack.set_transition_duration(180);
        view_stack.set_vexpand(true);
        view_stack.set_hexpand(true);

        // Scrolled List
        let scrolled = ScrolledWindow::new();
        scrolled.add_css_class("history-scrolled");
        scrolled.set_vexpand(true);
        scrolled.set_hexpand(true);
        scrolled.set_hscrollbar_policy(gtk4::PolicyType::Never);

        let list_box = ListBox::new();
        list_box.add_css_class("history-listbox");
        list_box.set_selection_mode(gtk4::SelectionMode::Single);
        scrolled.set_child(Some(&list_box));

        // Empty State StatusPage
        let empty_status = libadwaita::StatusPage::new();
        empty_status.set_icon_name(Some("edit-copy-symbolic"));
        empty_status.set_title("Clipboard History is Empty");
        empty_status.set_description(Some(
            "Items you copy with Ctrl+C will appear here.\nYou can open anytime with Super+C.",
        ));
        empty_status.set_vexpand(true);
        empty_status.set_hexpand(true);

        view_stack.add_named(&scrolled, Some("list"));
        view_stack.add_named(&empty_status, Some("empty"));
        view_stack.set_visible_child_name("empty");

        main_box.append(&view_stack);

        // Wrap content inside ToastOverlay
        let toast_overlay = libadwaita::ToastOverlay::new();
        toast_overlay.set_child(Some(&main_box));
        window.set_child(Some(&toast_overlay));

        let entries: Rc<RefCell<Vec<ClipboardEntry>>> = Rc::new(RefCell::new(Vec::new()));
        let filtered_entries: Rc<RefCell<Vec<ClipboardEntry>>> = Rc::new(RefCell::new(Vec::new()));
        let last_deleted: Rc<RefCell<Option<ClipboardEntry>>> = Rc::new(RefCell::new(None));
        let current_filter = Rc::new(RefCell::new(CategoryFilter::All));
        let current_query = Rc::new(RefCell::new(String::new()));
        let search_seq = Rc::new(RefCell::new(0u64));
        let daemon_connected = Rc::new(RefCell::new(true));

        let toggle_pin_holder: Rc<RefCell<Option<Rc<dyn Fn(&str)>>>> = Rc::new(RefCell::new(None));
        let delete_entry_holder: Rc<RefCell<Option<Rc<dyn Fn(&str)>>>> =
            Rc::new(RefCell::new(None));
        let diff_marked: Rc<RefCell<Option<ClipboardEntry>>> = Rc::new(RefCell::new(None));
        let mark_diff_holder: Rc<RefCell<Option<Rc<dyn Fn(&ClipboardEntry)>>>> =
            Rc::new(RefCell::new(None));
        let pinned_collapsed: Rc<RefCell<bool>> = Rc::new(RefCell::new(false));
        let refresh_holder: Rc<RefCell<Option<Rc<dyn Fn()>>>> = Rc::new(RefCell::new(None));
        let render_holder: Rc<RefCell<Option<Rc<dyn Fn()>>>> = Rc::new(RefCell::new(None));
        let last_rendered_fp: Rc<RefCell<Option<RenderedListFingerprint>>> =
            Rc::new(RefCell::new(None));

        let popover_on_opened: VoidCallback = {
            let win_p = window.clone();
            let fd_p = Rc::clone(&focus_dismiss);
            let dt_p = Rc::clone(&dismiss_timer);
            Rc::new(move || {
                let action = fd_p.borrow_mut().on_popover_opened();
                apply_dismiss_action(&win_p, &fd_p, &dt_p, action);
            })
        };
        let popover_on_closed: VoidCallback = {
            let win_p = window.clone();
            let fd_p = Rc::clone(&focus_dismiss);
            let dt_p = Rc::clone(&dismiss_timer);
            Rc::new(move || {
                let action = fd_p.borrow_mut().on_popover_closed();
                apply_dismiss_action(&win_p, &fd_p, &dt_p, action);
            })
        };

        // Helper to update list rows
        let populate_rows = {
            let list_box_clone = list_box.clone();
            let filtered_clone = Rc::clone(&filtered_entries);
            let win_clone = window.clone();
            let config_clone = Rc::clone(&config);
            let stack_clone = view_stack.clone();
            let empty_clone = empty_status.clone();
            let current_query_clone = Rc::clone(&current_query);
            let current_filter_clone = Rc::clone(&current_filter);
            let daemon_conn_clone = Rc::clone(&daemon_connected);
            let toggle_pin_cell = Rc::clone(&toggle_pin_holder);
            let delete_entry_cell = Rc::clone(&delete_entry_holder);
            let mark_diff_cell = Rc::clone(&mark_diff_holder);
            let diff_marked_cell = Rc::clone(&diff_marked);
            let pinned_collapsed_clone = Rc::clone(&pinned_collapsed);
            let refresh_holder_clone = Rc::clone(&refresh_holder);
            let render_holder_clone = Rc::clone(&render_holder);
            let last_fp_clone = Rc::clone(&last_rendered_fp);
            let fd_diag_cell = Rc::clone(&focus_dismiss);
            let dt_diag_cell = Rc::clone(&dismiss_timer);
            let pop_open_cb = Rc::clone(&popover_on_opened);
            let pop_close_cb = Rc::clone(&popover_on_closed);

            Rc::new(move || {
                let items = filtered_clone.borrow();
                let is_collapsed_now = *pinned_collapsed_clone.borrow();
                let daemon_ok_now = *daemon_conn_clone.borrow();
                let cur_filter_now = *current_filter_clone.borrow();
                let cur_query_now = current_query_clone.borrow().clone();

                let fp = RenderedListFingerprint {
                    entries: items
                        .iter()
                        .map(|e| (e.id.clone(), e.is_pinned, e.last_used_at))
                        .collect(),
                    pinned_collapsed: is_collapsed_now,
                    daemon_connected: daemon_ok_now,
                    filter: cur_filter_now,
                    query: cur_query_now.clone(),
                    diff_marked_id: diff_marked_cell.borrow().as_ref().map(|e| e.id.clone()),
                };
                if last_fp_clone.borrow().as_ref() == Some(&fp) {
                    return;
                }
                *last_fp_clone.borrow_mut() = Some(fp);

                // Clear existing
                while let Some(child) = list_box_clone.first_child() {
                    list_box_clone.remove(&child);
                }

                if items.is_empty() {
                    if !daemon_ok_now {
                        empty_clone.set_icon_name(Some("network-error-symbolic"));
                        empty_clone.set_title("Clipboard Service Offline");
                        empty_clone.set_description(Some(
                            "The background clipboard service is not running.\nClick 'Start Service' to start and enable it automatically.",
                        ));

                        let btn_box = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
                        btn_box.set_halign(gtk4::Align::Center);
                        btn_box.set_margin_top(12);

                        let start_btn = gtk4::Button::with_label("Start Service");
                        start_btn.add_css_class("suggested-action");
                        start_btn.add_css_class("pill");

                        let troubleshoot_btn = gtk4::Button::with_label("Troubleshoot & Logs");
                        troubleshoot_btn.add_css_class("pill");

                        let refresh_cell_btn = Rc::clone(&refresh_holder_clone);
                        let s_btn = start_btn.clone();
                        let empty_status_desc = empty_clone.clone();

                        start_btn.connect_clicked(move |_| {
                            s_btn.set_sensitive(false);
                            s_btn.set_label("Starting...");
                            let rf_opt = refresh_cell_btn.clone();
                            let s_btn_inner = s_btn.clone();
                            let empty_inner = empty_status_desc.clone();

                            glib::MainContext::default().spawn_local(async move {
                                match clipboard_history_core::service::smart_start_daemon().await {
                                    Ok(_) => {
                                        if let Some(ref rf) = *rf_opt.borrow() {
                                            rf();
                                        }
                                    }
                                    Err(e) => {
                                        s_btn_inner.set_sensitive(true);
                                        s_btn_inner.set_label("Retry Start");
                                        let first_line = e.lines().next().unwrap_or("Failed to start daemon");
                                        empty_inner.set_description(Some(&format!(
                                            "{}\nClick 'Troubleshoot & Logs' for details and diagnostics.",
                                            first_line
                                        )));
                                    }
                                }
                            });
                        });

                        let win_ref = win_clone.clone();
                        let fd_diag = Rc::clone(&fd_diag_cell);
                        let dt_diag = Rc::clone(&dt_diag_cell);
                        troubleshoot_btn.connect_clicked(move |_| {
                            let action = fd_diag.borrow_mut().on_modal_opened();
                            apply_dismiss_action(&win_ref, &fd_diag, &dt_diag, action);
                            let dlg =
                                crate::diagnostics_dialog::show_diagnostics_dialog(Some(&win_ref));
                            let w_c = win_ref.clone();
                            let f_c = Rc::clone(&fd_diag);
                            let d_c = Rc::clone(&dt_diag);
                            dlg.connect_hide(move |_| {
                                let act = f_c.borrow_mut().on_modal_closed();
                                apply_dismiss_action(&w_c, &f_c, &d_c, act);
                            });
                        });

                        btn_box.append(&start_btn);
                        btn_box.append(&troubleshoot_btn);
                        empty_clone.set_child(Some(&btn_box));
                    } else {
                        empty_clone.set_child(None::<&gtk4::Widget>);
                        let q = current_query_clone.borrow();
                        let cat = *current_filter_clone.borrow();
                        if !q.trim().is_empty() {
                            empty_clone.set_icon_name(Some("system-search-symbolic"));
                            empty_clone.set_title("No Results Found");
                            empty_clone.set_description(Some(&format!(
                                "No clipboard history found matching \"{}\".",
                                q.trim()
                            )));
                        } else {
                            match cat {
                                CategoryFilter::Pinned => {
                                    empty_clone.set_icon_name(Some("view-pin-symbolic"));
                                    empty_clone.set_title("No Pinned Items");
                                    empty_clone.set_description(Some(
                                        "You can press 'P' or click the pin icon to pin important items.",
                                    ));
                                }
                                CategoryFilter::Images => {
                                    empty_clone.set_icon_name(Some("image-x-generic-symbolic"));
                                    empty_clone.set_title("No Copied Images");
                                    empty_clone.set_description(Some(
                                        "Images or screenshots you copy will be listed here.",
                                    ));
                                }
                                CategoryFilter::Code => {
                                    empty_clone.set_icon_name(Some("text-x-script-symbolic"));
                                    empty_clone.set_title("No Copied Code Snippets");
                                    empty_clone.set_description(Some(
                                        "Detected code snippets will be listed here.",
                                    ));
                                }
                                _ => {
                                    empty_clone.set_icon_name(Some("edit-copy-symbolic"));
                                    empty_clone.set_title("Clipboard History is Empty");
                                    empty_clone.set_description(Some(
                                        "Items you copy with Ctrl+C will appear here.\nYou can open anytime with Super+C.",
                                    ));
                                }
                            }
                        }
                    }
                    stack_clone.set_visible_child_name("empty");
                } else {
                    stack_clone.set_visible_child_name("list");
                    let pin_fn = {
                        let cell = toggle_pin_cell.clone();
                        Rc::new(move |id: &str| {
                            if let Some(f) = cell.borrow().as_ref() {
                                f(id);
                            }
                        })
                    };
                    let del_fn = {
                        let cell = delete_entry_cell.clone();
                        Rc::new(move |id: &str| {
                            if let Some(f) = cell.borrow().as_ref() {
                                f(id);
                            }
                        })
                    };
                    let mark_fn = {
                        let cell = mark_diff_cell.clone();
                        Rc::new(move |e: &ClipboardEntry| {
                            if let Some(f) = cell.borrow().as_ref() {
                                f(e);
                            }
                        })
                    };

                    let get_diff_target =
                        |entry: &ClipboardEntry| -> Option<ClipboardEntry> {
                            if let Some(ref marked) = *diff_marked_cell.borrow() {
                                if marked.id != entry.id && marked.entry_type != EntryType::Image {
                                    return Some(marked.clone());
                                }
                            }
                            let cur_pos = items.iter().position(|e| e.id == entry.id)?;
                            items
                                .iter()
                                .skip(cur_pos + 1)
                                .find(|e| e.entry_type != EntryType::Image && e.id != entry.id)
                                .or_else(|| {
                                    items.iter().take(cur_pos).rev().find(|e| {
                                        e.entry_type != EntryType::Image && e.id != entry.id
                                    })
                                })
                                .cloned()
                        };

                    let (pinned, unpinned): (Vec<&ClipboardEntry>, Vec<&ClipboardEntry>) =
                        items.iter().partition(|e| e.is_pinned);
                    let mut first_selectable_row: Option<ListBoxRow> = None;

                    // 1. Pinned Section with Counter and Collapsible Toggle
                    if !pinned.is_empty() {
                        let is_collapsed = is_collapsed_now;
                        let chevron = if is_collapsed { "▸" } else { "▾" };
                        let pin_title = format!("📌 Pinned ({})  {}", pinned.len(), chevron);

                        let pin_header_btn = Button::with_label(&pin_title);
                        pin_header_btn.add_css_class("section-header-btn");
                        pin_header_btn.set_tooltip_text(Some(if is_collapsed {
                            "Show pinned"
                        } else {
                            "Collapse pinned"
                        }));

                        let collapse_toggle = Rc::clone(&pinned_collapsed_clone);
                        let fn_rerender = Rc::clone(&render_holder_clone);
                        pin_header_btn.connect_clicked(move |_| {
                            let mut c = collapse_toggle.borrow_mut();
                            *c = !*c;
                            drop(c);
                            if let Some(rf) = fn_rerender.borrow().as_ref() {
                                rf();
                            }
                        });

                        let header_row = ListBoxRow::new();
                        header_row.set_selectable(false);
                        header_row.set_activatable(false);
                        header_row.set_child(Some(&pin_header_btn));
                        list_box_clone.append(&header_row);

                        if !is_collapsed {
                            for (idx, entry) in pinned.iter().enumerate() {
                                let diff_target = get_diff_target(entry);
                                let entry_row = create_configured_entry_row(
                                    entry,
                                    idx,
                                    RowConfig {
                                        window: &win_clone,
                                        config: &config_clone,
                                        list_box: &list_box_clone,
                                        on_pin: pin_fn.clone(),
                                        on_del: del_fn.clone(),
                                        diff_target,
                                        on_mark_diff: Some(mark_fn.clone()),
                                        on_popover_opened: Some(Rc::clone(&pop_open_cb)),
                                        on_popover_closed: Some(Rc::clone(&pop_close_cb)),
                                    },
                                );
                                if first_selectable_row.is_none() {
                                    first_selectable_row = Some(entry_row.row.clone());
                                }
                                list_box_clone.append(&entry_row.row);
                            }
                        }
                    }

                    // 2. History (Unpinned) Section with Counter
                    if !unpinned.is_empty() {
                        if !pinned.is_empty() {
                            let history_title = format!("History ({})", unpinned.len());
                            let history_header = Label::new(Some(&history_title));
                            history_header.add_css_class("section-header");
                            history_header.set_xalign(0.0);
                            let header_row = ListBoxRow::new();
                            header_row.set_selectable(false);
                            header_row.set_activatable(false);
                            header_row.set_child(Some(&history_header));
                            list_box_clone.append(&header_row);
                        }

                        for (idx, entry) in unpinned.iter().take(50).enumerate() {
                            let diff_target = get_diff_target(entry);
                            let entry_row = create_configured_entry_row(
                                entry,
                                idx,
                                RowConfig {
                                    window: &win_clone,
                                    config: &config_clone,
                                    list_box: &list_box_clone,
                                    on_pin: pin_fn.clone(),
                                    on_del: del_fn.clone(),
                                    diff_target,
                                    on_mark_diff: Some(mark_fn.clone()),
                                    on_popover_opened: Some(Rc::clone(&pop_open_cb)),
                                    on_popover_closed: Some(Rc::clone(&pop_close_cb)),
                                },
                            );
                            if first_selectable_row.is_none() {
                                first_selectable_row = Some(entry_row.row.clone());
                            }
                            list_box_clone.append(&entry_row.row);
                        }
                    }

                    if let Some(first_row) = first_selectable_row {
                        list_box_clone.select_row(Some(&first_row));
                    }
                }
            })
        };

        // Helper to re-filter and populate
        let filter_and_render: Rc<dyn Fn()> = {
            let entries_clone = Rc::clone(&entries);
            let filtered_clone = Rc::clone(&filtered_entries);
            let current_query_clone = Rc::clone(&current_query);
            let current_filter_clone = Rc::clone(&current_filter);
            let pop_fn = Rc::clone(&populate_rows);

            Rc::new(move || {
                let searcher = FuzzySearchEngine::new();
                let all_items = entries_clone.borrow();
                let q = current_query_clone.borrow();
                let cat = *current_filter_clone.borrow();
                let results = searcher.filter_entries(&all_items, &q, cat);
                *filtered_clone.borrow_mut() = results;
                pop_fn();
            })
        };
        *render_holder.borrow_mut() = Some(Rc::clone(&filter_and_render));
        let fetch_and_refresh: Rc<dyn Fn()> = {
            let entries_c = Rc::clone(&entries);
            let daemon_conn_c = Rc::clone(&daemon_connected);
            let fn_rf = Rc::clone(&filter_and_render);
            let in_flight_c = Rc::clone(&refresh_in_flight);
            Rc::new(move || {
                Self::refresh_entries_internal(
                    Rc::clone(&entries_c),
                    Rc::clone(&daemon_conn_c),
                    Rc::clone(&fn_rf),
                    Rc::clone(&in_flight_c),
                    false,
                );
            })
        };
        *refresh_holder.borrow_mut() = Some(Rc::clone(&fetch_and_refresh));

        // In-memory instant pin toggle
        let toggle_pin: Rc<dyn Fn(&str)> = {
            let entries_clone = Rc::clone(&entries);
            let filtered_clone = Rc::clone(&filtered_entries);
            let fn_refresh = Rc::clone(&filter_and_render);
            Rc::new(move |id: &str| {
                let mut target_is_pinned = None;
                {
                    let mut items = entries_clone.borrow_mut();
                    if let Some(pos) = items.iter().position(|e| e.id == id) {
                        items[pos].is_pinned = !items[pos].is_pinned;
                        target_is_pinned = Some(items[pos].is_pinned);
                        items.sort_by(|a, b| {
                            b.is_pinned
                                .cmp(&a.is_pinned)
                                .then_with(|| b.last_used_at.cmp(&a.last_used_at))
                        });
                    }
                }
                {
                    let mut filt = filtered_clone.borrow_mut();
                    if let Some(pos) = filt.iter().position(|e| e.id == id) {
                        let new_state = target_is_pinned.unwrap_or(!filt[pos].is_pinned);
                        filt[pos].is_pinned = new_state;
                        target_is_pinned = Some(new_state);
                        filt.sort_by(|a, b| {
                            b.is_pinned
                                .cmp(&a.is_pinned)
                                .then_with(|| b.last_used_at.cmp(&a.last_used_at))
                        });
                    }
                }
                fn_refresh();

                if let Some(is_pinned) = target_is_pinned {
                    let id_str = id.to_string();
                    glib::MainContext::default().spawn_local(async move {
                        if let Ok(client) = IpcClient::connect().await {
                            let req = if is_pinned {
                                IpcRequest::PinEntry { id: id_str }
                            } else {
                                IpcRequest::UnpinEntry { id: id_str }
                            };
                            let _ = client.send(&req).await;
                        }
                    });
                }
            })
        };
        *toggle_pin_holder.borrow_mut() = Some(Rc::clone(&toggle_pin));

        // Undo delete logic
        let undo_delete: Rc<dyn Fn()> = {
            let entries_clone = Rc::clone(&entries);
            let last_del = Rc::clone(&last_deleted);
            let toast_ov = toast_overlay.clone();
            let fn_refresh = Rc::clone(&filter_and_render);
            Rc::new(move || {
                if let Some(entry) = last_del.borrow_mut().take() {
                    let mut items = entries_clone.borrow_mut();
                    let id_str = entry.id.clone();
                    let is_pinned = entry.is_pinned;
                    let text_content = entry.text_content.clone();
                    items.push(entry);
                    items.sort_by(|a, b| {
                        b.is_pinned
                            .cmp(&a.is_pinned)
                            .then_with(|| b.last_used_at.cmp(&a.last_used_at))
                    });
                    drop(items);
                    fn_refresh();

                    if let Some(text) = text_content {
                        glib::MainContext::default().spawn_local(async move {
                            let _ = clipboard_history_core::copy_to_system_clipboard(&text).await;
                            if is_pinned {
                                tokio::time::sleep(std::time::Duration::from_millis(150)).await;
                                if let Ok(client) = IpcClient::connect().await {
                                    let _ = client.send(&IpcRequest::PinEntry { id: id_str }).await;
                                }
                            }
                        });
                    }

                    let toast = libadwaita::Toast::new("Item restored");
                    toast_ov.add_toast(toast);
                }
            })
        };

        // In-memory instant delete logic with Toast undo action
        let delete_entry: Rc<dyn Fn(&str)> = {
            let entries_clone = Rc::clone(&entries);
            let filtered_clone = Rc::clone(&filtered_entries);
            let last_del = Rc::clone(&last_deleted);
            let toast_ov = toast_overlay.clone();
            let fn_refresh = Rc::clone(&filter_and_render);
            Rc::new(move |id: &str| {
                let mut removed_entry = None;
                {
                    let mut items = entries_clone.borrow_mut();
                    if let Some(pos) = items.iter().position(|e| e.id == id) {
                        removed_entry = Some(items.remove(pos));
                    }
                }
                {
                    let mut filt = filtered_clone.borrow_mut();
                    if let Some(pos) = filt.iter().position(|e| e.id == id) {
                        if removed_entry.is_none() {
                            removed_entry = Some(filt.remove(pos));
                        } else {
                            filt.remove(pos);
                        }
                    }
                }

                if let Some(removed) = removed_entry {
                    let id_str = id.to_string();
                    let is_snippet = removed.source_app.as_deref() == Some("Snippet");
                    *last_del.borrow_mut() = Some(removed);
                    fn_refresh();

                    let toast = libadwaita::Toast::new("Item deleted");
                    toast.set_button_label(Some("Undo"));
                    toast.set_action_name(Some("win.undo-delete"));
                    toast_ov.add_toast(toast);

                    glib::MainContext::default().spawn_local(async move {
                        if let Ok(client) = IpcClient::connect().await {
                            let req = if is_snippet {
                                IpcRequest::DeleteSnippet { id: id_str }
                            } else {
                                IpcRequest::DeleteEntry { id: id_str }
                            };
                            let _ = client.send(&req).await;
                        }
                    });
                }
            })
        };
        *delete_entry_holder.borrow_mut() = Some(Rc::clone(&delete_entry));

        let mark_for_diff: Rc<dyn Fn(&ClipboardEntry)> = {
            let diff_marked_cell = Rc::clone(&diff_marked);
            let toast_ov = toast_overlay.clone();
            let fn_refresh = Rc::clone(&filter_and_render);
            Rc::new(move |entry: &ClipboardEntry| {
                *diff_marked_cell.borrow_mut() = Some(entry.clone());
                let preview = entry.preview.chars().take(30).collect::<String>();
                toast_ov.add_toast(libadwaita::Toast::new(&format!(
                    "Marked Diff Baseline: \"{}...\"",
                    preview
                )));
                fn_refresh();
            })
        };
        *mark_diff_holder.borrow_mut() = Some(Rc::clone(&mark_for_diff));

        // Connect win.undo-delete action to window via SimpleActionGroup
        let undo_action = gio::SimpleAction::new("undo-delete", None);
        let undo_call = Rc::clone(&undo_delete);
        undo_action.connect_activate(move |_, _| {
            undo_call();
        });
        let action_group = gio::SimpleActionGroup::new();
        action_group.add_action(&undo_action);
        window.insert_action_group("win", Some(&action_group));

        // Category Tab switching logic
        let tab_buttons_rc = Rc::new(RefCell::new(tab_buttons));
        let switch_category: Rc<dyn Fn(CategoryFilter)> = {
            let cur_filter = Rc::clone(&current_filter);
            let fn_refresh = Rc::clone(&filter_and_render);
            let btns = Rc::clone(&tab_buttons_rc);
            Rc::new(move |new_cat: CategoryFilter| {
                *cur_filter.borrow_mut() = new_cat;
                let cats = [
                    CategoryFilter::All,
                    CategoryFilter::Images,
                    CategoryFilter::Code,
                ];
                let buttons = btns.borrow();
                for (i, btn) in buttons.iter().enumerate() {
                    if cats[i] == new_cat {
                        btn.add_css_class("tab-active");
                    } else {
                        btn.remove_css_class("tab-active");
                    }
                }
                fn_refresh();
            })
        };

        for (i, btn) in tab_buttons_rc.borrow().iter().enumerate() {
            let cat = tab_defs[i].0;
            let switch_fn = Rc::clone(&switch_category);
            btn.connect_clicked(move |_| {
                switch_fn(cat);
            });
        }

        // Search entry: zero-latency local filtering + single 60ms debounced full-history IPC search
        let debounce_source: Rc<RefCell<Option<glib::SourceId>>> = Rc::new(RefCell::new(None));

        let apply_local_search: Rc<dyn Fn(&str)> = {
            let entries_clone = Rc::clone(&entries);
            let filtered_clone = Rc::clone(&filtered_entries);
            let current_filter_clone = Rc::clone(&current_filter);
            let current_query_clone = Rc::clone(&current_query);
            let pop_fn = Rc::clone(&populate_rows);
            let seq_clone = Rc::clone(&search_seq);

            Rc::new(move |query_text: &str| {
                let trimmed = query_text.trim().to_string();
                *current_query_clone.borrow_mut() = trimmed.clone();
                let next_seq = seq_clone.borrow().wrapping_add(1);
                *seq_clone.borrow_mut() = next_seq;

                let searcher = FuzzySearchEngine::new();
                let all_items = entries_clone.borrow();
                let cat = *current_filter_clone.borrow();
                *filtered_clone.borrow_mut() = searcher.filter_entries(&all_items, &trimmed, cat);
                pop_fn();
            })
        };

        let trigger_search: Rc<dyn Fn(String)> = {
            let entries_clone = Rc::clone(&entries);
            let filtered_clone = Rc::clone(&filtered_entries);
            let current_filter_clone = Rc::clone(&current_filter);
            let current_query_clone = Rc::clone(&current_query);
            let pop_fn = Rc::clone(&populate_rows);
            let seq_clone = Rc::clone(&search_seq);

            Rc::new(move |query_text: String| {
                let trimmed = query_text.trim().to_string();
                if trimmed.is_empty() {
                    return;
                }

                // Active search: dispatch IPC query
                let my_seq = *seq_clone.borrow();
                let filtered_c = Rc::clone(&filtered_clone);
                let entries_c = Rc::clone(&entries_clone);
                let filter_c = Rc::clone(&current_filter_clone);
                let q_c = Rc::clone(&current_query_clone);
                let pop_c = Rc::clone(&pop_fn);
                let seq_c = Rc::clone(&seq_clone);
                let q_target = trimmed.clone();

                glib::MainContext::default().spawn_local(async move {
                    let search_results = if let Ok(client) = IpcClient::connect().await {
                        let req = IpcRequest::Search {
                            query: q_target.clone(),
                            limit: 100,
                            offset: 0,
                        };
                        match client.send(&req).await {
                            Ok(IpcResponse::Entries(results)) => results,
                            _ => Vec::new(),
                        }
                    } else {
                        Vec::new()
                    };

                    // Verify sequence and current query before updating
                    if *seq_c.borrow() != my_seq || *q_c.borrow() != q_target {
                        return;
                    }

                    if !search_results.is_empty() {
                        let searcher = FuzzySearchEngine::new();
                        let cat = *filter_c.borrow();
                        let final_entries =
                            searcher.filter_entries(&search_results, &q_target, cat);
                        *filtered_c.borrow_mut() = final_entries;
                        pop_c();
                    } else if filtered_c.borrow().is_empty() {
                        let searcher = FuzzySearchEngine::new();
                        let cat = *filter_c.borrow();
                        *filtered_c.borrow_mut() =
                            searcher.filter_entries(&entries_c.borrow(), &q_target, cat);
                        pop_c();
                    }
                });
            })
        };

        let deb_source = Rc::clone(&debounce_source);
        let local_search = Rc::clone(&apply_local_search);
        let trig_search = Rc::clone(&trigger_search);
        search_entry.connect_search_changed(move |entry| {
            let text = entry.text().to_string();
            if let Some(source) = deb_source.borrow_mut().take() {
                source.remove();
            }

            // Instant local match update (<1ms)
            local_search(&text);

            if !text.trim().is_empty() {
                // Single 60ms debounce for full DB IPC lookup beyond local cache
                let deb_ref = Rc::clone(&deb_source);
                let trig = Rc::clone(&trig_search);
                let source_id =
                    glib::timeout_add_local_once(std::time::Duration::from_millis(60), move || {
                        deb_ref.borrow_mut().take();
                        trig(text);
                    });
                *deb_source.borrow_mut() = Some(source_id);
            }
        });

        // Pressing Enter in search bar activates currently selected (or first) row
        let list_for_search_activate = list_box.clone();
        search_entry.connect_activate(move |_| {
            if let Some(row) = list_for_search_activate.selected_row() {
                row.activate();
            } else if let Some(row) = list_for_search_activate.row_at_index(0) {
                row.activate();
            }
        });

        // Clear all button in Windows 11 subhead with confirmation popover
        let fn_for_clear = Rc::clone(&filter_and_render);
        let toast_for_clear = toast_overlay.clone();
        let entries_for_clear = Rc::clone(&entries);

        let clear_popover = Popover::new();
        clear_popover.set_parent(&clear_all_btn);
        clear_popover.set_autohide(true);
        clear_popover.add_css_class("clear-confirm-popover");

        let pop_box = GtkBox::new(Orientation::Vertical, 8);
        pop_box.set_margin_start(14);
        pop_box.set_margin_end(14);
        pop_box.set_margin_top(12);
        pop_box.set_margin_bottom(12);

        let pop_title = Label::new(Some("Clear All History?"));
        pop_title.add_css_class("confirm-title");
        pop_title.set_xalign(0.0);
        pop_box.append(&pop_title);

        let pop_desc = Label::new(Some(
            "Your clipboard history will be cleared.\nPinned items will be preserved.",
        ));
        pop_desc.add_css_class("confirm-desc");
        pop_desc.set_xalign(0.0);
        pop_box.append(&pop_desc);

        // Checkbox: "Also clear pinned items" (unchecked by default)
        let pin_check = CheckButton::with_label("Also clear pinned items");
        pin_check.set_active(false);
        pin_check.add_css_class("confirm-checkbox");
        pop_box.append(&pin_check);

        let btn_row = GtkBox::new(Orientation::Horizontal, 8);
        btn_row.set_margin_top(8);

        let cancel_btn = Button::with_label("Cancel");
        cancel_btn.add_css_class("flat");
        cancel_btn.set_hexpand(true);
        let pop_cancel_clone = clear_popover.clone();
        cancel_btn.connect_clicked(move |_| {
            pop_cancel_clone.popdown();
        });

        let confirm_btn = Button::with_label("Clear");
        confirm_btn.add_css_class("destructive-action");
        confirm_btn.set_hexpand(true);

        let pop_confirm_clone = clear_popover.clone();
        let pin_check_clone = pin_check.clone();
        confirm_btn.connect_clicked(move |_| {
            pop_confirm_clone.popdown();
            let clear_pinned = pin_check_clone.is_active();
            let fn_call = Rc::clone(&fn_for_clear);
            let toast = toast_for_clear.clone();
            let entries_cell = Rc::clone(&entries_for_clear);

            glib::MainContext::default().spawn_local(async move {
                if let Ok(client) = IpcClient::connect().await {
                    let _ = client
                        .send(&IpcRequest::ClearHistory {
                            include_pinned: clear_pinned,
                        })
                        .await;
                    if clear_pinned {
                        entries_cell.borrow_mut().clear();
                        toast.add_toast(libadwaita::Toast::new(
                            "All clipboard history and pinned items cleared",
                        ));
                    } else {
                        entries_cell.borrow_mut().retain(|e| e.is_pinned);
                        toast.add_toast(libadwaita::Toast::new(
                            "Clipboard history cleared (Pinned items preserved)",
                        ));
                    }
                    fn_call();
                }
            });
        });

        btn_row.append(&cancel_btn);
        btn_row.append(&confirm_btn);
        pop_box.append(&btn_row);

        clear_popover.set_child(Some(&pop_box));

        let pop_closed_clear = Rc::clone(&popover_on_closed);
        clear_popover.connect_closed(move |_| {
            pop_closed_clear();
        });

        let clear_popover_show = clear_popover.clone();
        let pop_opened_clear = Rc::clone(&popover_on_opened);
        clear_all_btn.connect_clicked(move |_| {
            pin_check.set_active(false);
            pop_opened_clear();
            clear_popover_show.popup();
        });

        // Row Activated: Direct paste
        let filtered_for_act = Rc::clone(&filtered_entries);
        let entries_for_act = Rc::clone(&entries);
        let fn_refresh_act = Rc::clone(&filter_and_render);
        let win_for_act = window.clone();
        let cfg_for_act = Rc::clone(&config);
        list_box.connect_row_activated(move |_, row| {
            let entry_id = row.widget_name();
            let activated_data = {
                let items = filtered_for_act.borrow();
                items
                    .iter()
                    .find(|e| e.id == entry_id.as_str())
                    .map(|entry| {
                        let current_clip = if entry.source_app.as_deref() == Some("Snippet") {
                            items
                                .iter()
                                .find(|e| e.source_app.as_deref() != Some("Snippet"))
                                .and_then(|e| e.text_content.as_deref().or(Some(&e.preview)))
                                .map(str::to_string)
                        } else {
                            None
                        };
                        (entry.clone(), current_clip)
                    })
            };

            if let Some((entry, current_clip)) = activated_data {
                let entry_type = entry.entry_type;
                let (auto_paste, move_to_top, delay_ms) = {
                    let cfg = cfg_for_act.borrow();
                    (
                        cfg.paste.auto_paste,
                        cfg.paste.move_pasted_to_top,
                        cfg.paste.effective_delay_ms(),
                    )
                };
                let entry_id_str = entry.id.clone();
                let content_hash = entry.content_hash.clone();

                // Immediately hide popup so destination window regains focus
                win_for_act.set_visible(false);

                if entry_type == clipboard_history_core::domain::EntryType::Image {
                    Self::paste_image_entry(&entry, auto_paste, move_to_top, delay_ms);
                } else {
                    let mut text = entry
                        .text_content
                        .clone()
                        .unwrap_or_else(|| entry.preview.clone());
                    if entry.source_app.as_deref() == Some("Snippet") {
                        text = clipboard_history_core::transforms::SnippetExpander::expand(
                            &text,
                            current_clip.as_deref(),
                        );
                    }

                    let text_clone = text.clone();
                    let id_for_touch = entry_id_str.clone();
                    let paste_hash = clipboard_history_core::blob::BlobStore::compute_hash(
                        text_clone.as_bytes(),
                    );
                    glib::MainContext::default().spawn_local(async move {
                        if let Ok(client) = IpcClient::connect().await {
                            let _ = client.prepare_paste(&content_hash).await;
                            if paste_hash != content_hash {
                                let _ = client.prepare_paste(&paste_hash).await;
                            }
                            if move_to_top {
                                let _ = client.touch_entry(&id_for_touch).await;
                            }
                        }
                        if let Some(display) = gdk4::Display::default() {
                            display.clipboard().set_text(&text_clone);
                        }
                        clipboard_history_core::copy_to_system_clipboard(&text_clone).await;
                        if auto_paste {
                            tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                            let cascade = InjectorCascade::new();
                            let (name, success) = cascade.execute_paste().await;
                            info!("Paste executed: injector={}, success={}", name, success);
                        }
                    });
                }

                if move_to_top {
                    let mut all_entries = entries_for_act.borrow_mut();
                    if let Some(pos) = all_entries.iter().position(|e| e.id == entry_id_str) {
                        all_entries[pos].last_used_at = chrono::Utc::now();
                        all_entries.sort_by(|a, b| {
                            b.is_pinned
                                .cmp(&a.is_pinned)
                                .then_with(|| b.last_used_at.cmp(&a.last_used_at))
                        });
                    }
                    drop(all_entries);
                    fn_refresh_act();
                }
            }
        });

        let list_rc_fallback = GestureClick::new();
        list_rc_fallback.set_button(3);
        list_rc_fallback.set_propagation_phase(PropagationPhase::Bubble);
        let lb_rc_fb = list_box.clone();
        let win_rc_fb = window.clone();
        let filtered_rc_fb = Rc::clone(&filtered_entries);
        let diff_rc_fb = Rc::clone(&diff_marked);
        let cfg_rc_fb = Rc::clone(&config);
        let pin_rc_fb = Rc::clone(&toggle_pin);
        let del_rc_fb = Rc::clone(&delete_entry);
        let mark_rc_fb = Rc::clone(&mark_for_diff);
        let pop_open_fb = Rc::clone(&popover_on_opened);
        let pop_close_fb = Rc::clone(&popover_on_closed);
        list_rc_fallback.connect_pressed(move |gesture, _n_press, _x, y| {
            let target_row = lb_rc_fb
                .row_at_y(y as i32)
                .filter(|r| r.is_selectable())
                .or_else(|| lb_rc_fb.selected_row())
                .or_else(|| {
                    let mut idx = 0;
                    while let Some(r) = lb_rc_fb.row_at_index(idx) {
                        if r.is_selectable() {
                            return Some(r);
                        }
                        idx += 1;
                    }
                    None
                });
            let Some(row) = target_row else {
                return;
            };
            lb_rc_fb.select_row(Some(&row));
            let entry_id = row.widget_name();
            let items = filtered_rc_fb.borrow();
            let Some(entry) = items.iter().find(|e| e.id == entry_id.as_str()).cloned() else {
                return;
            };
            let diff_target = if let Some(ref marked) = *diff_rc_fb.borrow() {
                if marked.id != entry.id && marked.entry_type != EntryType::Image {
                    Some(marked.clone())
                } else {
                    None
                }
            } else {
                let cur_pos = items.iter().position(|e| e.id == entry.id);
                cur_pos.and_then(|pos| {
                    items
                        .iter()
                        .skip(pos + 1)
                        .find(|e| e.entry_type != EntryType::Image && e.id != entry.id)
                        .or_else(|| {
                            items
                                .iter()
                                .take(pos)
                                .rev()
                                .find(|e| e.entry_type != EntryType::Image && e.id != entry.id)
                        })
                        .cloned()
                })
            };
            drop(items);
            if let Some(existing_pop) = find_visible_popover(&win_rc_fb) {
                existing_pop.popdown();
            }
            let anchor_btn = find_actions_button(&row);
            let cfg_snap = cfg_rc_fb.borrow().clone();
            let opts = TransformsOptions {
                diff_target,
                on_pin: Some(Rc::clone(&pin_rc_fb)),
                on_del: Some(Rc::clone(&del_rc_fb)),
                on_mark_diff: Some(Rc::clone(&mark_rc_fb)),
                pointing_to: None,
                on_opened: Some(Rc::clone(&pop_open_fb)),
                on_closed: Some(Rc::clone(&pop_close_fb)),
            };
            if let Some(ref btn) = anchor_btn {
                show_transforms_popover(btn, &entry, &win_rc_fb, &cfg_snap, opts);
            } else {
                show_transforms_popover(&row, &entry, &win_rc_fb, &cfg_snap, opts);
            }
            gesture.set_state(gtk4::EventSequenceState::Claimed);
        });
        list_box.add_controller(list_rc_fallback);

        // Keyboard Navigation Controller (Return, Shift+Enter, Up, Down, Escape, Del, P, Q, 1..9, Ctrl+T, Ctrl+Z, Ctrl+C, Tab)
        let key_controller = EventControllerKey::new();
        key_controller.set_propagation_phase(gtk4::PropagationPhase::Capture);
        let win_key = window.clone();
        let list_box_key = list_box.clone();
        let search_entry_key = search_entry.clone();
        let search_focus_key = search_focus_ctrl.clone();
        let filtered_key = Rc::clone(&filtered_entries);
        let entries_key = Rc::clone(&entries);
        let fn_refresh_key = Rc::clone(&filter_and_render);
        let cfg_key = Rc::clone(&config);
        let current_filter_key = Rc::clone(&current_filter);
        let switch_category_key = Rc::clone(&switch_category);
        let toggle_pin_key = Rc::clone(&toggle_pin);
        let delete_entry_key = Rc::clone(&delete_entry);
        let undo_delete_key = Rc::clone(&undo_delete);
        let toast_key = toast_overlay.clone();
        let diff_marked_key = Rc::clone(&diff_marked);
        let mark_for_diff_key = Rc::clone(&mark_for_diff);
        let fd_key = Rc::clone(&focus_dismiss);
        let dt_key = Rc::clone(&dismiss_timer);
        let pop_open_key = Rc::clone(&popover_on_opened);
        let pop_close_key = Rc::clone(&popover_on_closed);

        let is_search_focused = move || -> bool {
            search_focus_key.contains_focus()
                || gtk4::prelude::GtkWindowExt::focus(&win_key)
                    .is_some_and(|fw| fw == search_entry_key || fw.is_ancestor(&search_entry_key))
        };

        let win_key_inner = window.clone();
        let search_entry_key = search_entry.clone();

        key_controller.connect_key_pressed(move |_, key, _, state| {
            // Dismiss active popover first, or hide main popup
            if key == Key::Escape {
                if let Some(pop) = find_visible_popover(&win_key_inner) {
                    pop.popdown();
                } else {
                    let action = fd_key.borrow_mut().on_hide();
                    apply_dismiss_action(&win_key_inner, &fd_key, &dt_key, action);
                    win_key_inner.set_visible(false);
                }
                return glib::Propagation::Stop;
            }

            // Tab / Shift+Tab: cycle category tabs and keep focus in search entry
            if key == Key::Tab || key == Key::ISO_Left_Tab {
                let cats = [
                    CategoryFilter::All,
                    CategoryFilter::Images,
                    CategoryFilter::Code,
                ];
                let cur = *current_filter_key.borrow();
                let cur_idx = cats.iter().position(|&c| c == cur).unwrap_or(0);
                let next_idx =
                    if key == Key::ISO_Left_Tab || state.contains(gdk4::ModifierType::SHIFT_MASK) {
                        (cur_idx + 2) % 3
                    } else {
                        (cur_idx + 1) % 3
                    };
                switch_category_key(cats[next_idx]);
                search_entry_key.grab_focus();
                return glib::Propagation::Stop;
            }

            let search_focused = is_search_focused();

            // Undo Delete (Ctrl+Z) only when not editing non-empty search text
            if (key == Key::z || key == Key::Z)
                && state.contains(gdk4::ModifierType::CONTROL_MASK)
                && (!search_focused || search_entry_key.text().is_empty())
            {
                undo_delete_key();
                return glib::Propagation::Stop;
            }

            // Copy to clipboard without closing (Ctrl+C)
            if (key == Key::c || key == Key::C) && state.contains(gdk4::ModifierType::CONTROL_MASK)
            {
                let mut search_has_selection = false;
                if search_focused {
                    use gtk4::prelude::EditableExt;
                    if let Some((start, end)) = search_entry_key.selection_bounds() {
                        if start != end {
                            search_has_selection = true;
                        }
                    }
                }
                if !search_has_selection {
                    if let Some(selected_row) = list_box_key.selected_row() {
                        let entry_id = selected_row.widget_name();
                        let text_opt = {
                            let items = filtered_key.borrow();
                            items
                                .iter()
                                .find(|e| e.id == entry_id.as_str())
                                .map(|entry| {
                                    entry
                                        .text_content
                                        .clone()
                                        .unwrap_or_else(|| entry.preview.clone())
                                })
                        };
                        if let Some(text) = text_opt {
                            let hash = clipboard_history_core::blob::BlobStore::compute_hash(
                                text.as_bytes(),
                            );
                            glib::MainContext::default().spawn_local(async move {
                                if let Ok(client) = IpcClient::connect().await {
                                    let _ = client.prepare_paste(&hash).await;
                                }
                                if let Some(display) = gdk4::Display::default() {
                                    display.clipboard().set_text(&text);
                                }
                                clipboard_history_core::copy_to_system_clipboard(&text).await;
                            });
                            toast_key.add_toast(libadwaita::Toast::new("Copied to clipboard"));
                            return glib::Propagation::Stop;
                        }
                    }
                }
            }

            // Down arrow: move selection down while preserving SearchEntry focus for uninterrupted typing
            if key == Key::Down {
                let start_idx = list_box_key
                    .selected_row()
                    .map(|r| r.index() + 1)
                    .unwrap_or(0);
                let mut scan_idx = start_idx;
                while let Some(next_row) = list_box_key.row_at_index(scan_idx) {
                    if next_row.is_selectable() {
                        list_box_key.select_row(Some(&next_row));
                        return glib::Propagation::Stop;
                    }
                    scan_idx += 1;
                }
                return glib::Propagation::Stop;
            }

            // Up arrow: move selection up while preserving SearchEntry focus
            if key == Key::Up {
                if let Some(selected_row) = list_box_key.selected_row() {
                    let mut scan_idx = selected_row.index() - 1;
                    while scan_idx >= 0 {
                        if let Some(prev_row) = list_box_key.row_at_index(scan_idx) {
                            if prev_row.is_selectable() {
                                list_box_key.select_row(Some(&prev_row));
                                return glib::Propagation::Stop;
                            }
                        }
                        scan_idx -= 1;
                    }
                }
                search_entry_key.grab_focus();
                return glib::Propagation::Stop;
            }

            // Enter / Return: activate selected row
            if (key == Key::Return || key == Key::KP_Enter)
                && !state.contains(gdk4::ModifierType::SHIFT_MASK)
            {
                if let Some(selected_row) = list_box_key.selected_row() {
                    selected_row.activate();
                    return glib::Propagation::Stop;
                } else if let Some(first_row) = list_box_key.row_at_index(0) {
                    first_row.activate();
                    return glib::Propagation::Stop;
                }
            }

            // Quick Transforms Popover (Ctrl+T)
            if (key == Key::t || key == Key::T) && state.contains(gdk4::ModifierType::CONTROL_MASK)
            {
                if let Some(selected_row) = list_box_key.selected_row() {
                    let entry_id = selected_row.widget_name();
                    let items = filtered_key.borrow();
                    if let Some(entry) = items.iter().find(|e| e.id == entry_id.as_str()) {
                        let diff_target = if let Some(ref marked) = *diff_marked_key.borrow() {
                            if marked.id != entry.id && marked.entry_type != EntryType::Image {
                                Some(marked.clone())
                            } else {
                                None
                            }
                        } else {
                            let cur_pos = items.iter().position(|e| e.id == entry.id);
                            cur_pos.and_then(|pos| {
                                items
                                    .iter()
                                    .skip(pos + 1)
                                    .find(|e| e.entry_type != EntryType::Image && e.id != entry.id)
                                    .or_else(|| {
                                        items.iter().take(pos).rev().find(|e| {
                                            e.entry_type != EntryType::Image && e.id != entry.id
                                        })
                                    })
                                    .cloned()
                            })
                        };
                        let cfg_snap = cfg_key.borrow().clone();
                        show_transforms_popover(
                            &selected_row,
                            entry,
                            &win_key_inner,
                            &cfg_snap,
                            TransformsOptions {
                                diff_target,
                                on_pin: Some(Rc::clone(&toggle_pin_key)),
                                on_del: Some(Rc::clone(&delete_entry_key)),
                                on_mark_diff: Some(Rc::clone(&mark_for_diff_key)),
                                pointing_to: None,
                                on_opened: Some(Rc::clone(&pop_open_key)),
                                on_closed: Some(Rc::clone(&pop_close_key)),
                            },
                        );
                        return glib::Propagation::Stop;
                    }
                }
            }

            // Plain Text paste (Shift + Return / Shift + KP_Enter)
            if (key == Key::Return || key == Key::KP_Enter)
                && state.contains(gdk4::ModifierType::SHIFT_MASK)
            {
                if let Some(selected_row) = list_box_key.selected_row() {
                    let entry_id = selected_row.widget_name();
                    let items = filtered_key.borrow();
                    if let Some(entry) = items.iter().find(|e| e.id == entry_id.as_str()) {
                        let raw_text = entry.text_content.as_deref().unwrap_or(&entry.preview);
                        let plain_text = TextTransforms::strip_formatting(raw_text);
                        let (auto_paste, move_to_top, delay_ms) = {
                            let cfg = cfg_key.borrow();
                            (
                                cfg.paste.auto_paste,
                                cfg.paste.move_pasted_to_top,
                                cfg.paste.effective_delay_ms(),
                            )
                        };
                        let entry_id_str = entry.id.clone();
                        drop(items);
                        let action = fd_key.borrow_mut().on_hide();
                        apply_dismiss_action(&win_key_inner, &fd_key, &dt_key, action);
                        win_key_inner.set_visible(false);
                        let hash = clipboard_history_core::blob::BlobStore::compute_hash(
                            plain_text.as_bytes(),
                        );
                        let id_for_touch = entry_id_str.clone();
                        glib::MainContext::default().spawn_local(async move {
                            if let Ok(client) = IpcClient::connect().await {
                                let _ = client.prepare_paste(&hash).await;
                                if move_to_top {
                                    let _ = client.touch_entry(&id_for_touch).await;
                                }
                            }
                            if let Some(display) = gdk4::Display::default() {
                                display.clipboard().set_text(&plain_text);
                            }
                            clipboard_history_core::copy_to_system_clipboard(&plain_text).await;
                            if auto_paste {
                                tokio::time::sleep(std::time::Duration::from_millis(delay_ms))
                                    .await;
                                let cascade = InjectorCascade::new();
                                let (name, success) = cascade.execute_paste().await;
                                info!(
                                    "Plain text paste executed: injector={}, success={}",
                                    name, success
                                );
                            }
                        });

                        if move_to_top {
                            let mut all_entries = entries_key.borrow_mut();
                            if let Some(pos) = all_entries.iter().position(|e| e.id == entry_id_str)
                            {
                                all_entries[pos].last_used_at = chrono::Utc::now();
                                all_entries.sort_by(|a, b| {
                                    b.is_pinned
                                        .cmp(&a.is_pinned)
                                        .then_with(|| b.last_used_at.cmp(&a.last_used_at))
                                });
                            }
                            drop(all_entries);
                            fn_refresh_key();
                        }

                        return glib::Propagation::Stop;
                    }
                }
            }

            let allow_unmodified =
                crate::focus_dismiss::should_intercept_unmodified_shortcut(search_focused);

            // Delete key: ONLY when SearchEntry is not focused
            if key == Key::Delete && allow_unmodified {
                if let Some(selected_row) = list_box_key.selected_row() {
                    let entry_id = selected_row.widget_name();
                    delete_entry_key(entry_id.as_str());
                    return glib::Propagation::Stop;
                }
            }

            let has_ctrl_or_alt = state.contains(gdk4::ModifierType::CONTROL_MASK)
                || state.contains(gdk4::ModifierType::ALT_MASK);

            // D key: Diff viewer comparing selected row with marked baseline (or adjacent item)
            let is_d = key == Key::d || key == Key::D;
            if is_d && (allow_unmodified || has_ctrl_or_alt) {
                if let Some(selected_row) = list_box_key.selected_row() {
                    let entry_id = selected_row.widget_name();
                    let items = filtered_key.borrow();
                    if let Some(entry) = items.iter().find(|e| e.id == entry_id.as_str()) {
                        if entry.entry_type != EntryType::Image {
                            let diff_target = if let Some(ref marked) = *diff_marked_key.borrow() {
                                if marked.id != entry.id && marked.entry_type != EntryType::Image {
                                    Some(marked.clone())
                                } else {
                                    None
                                }
                            } else {
                                let cur_pos = items.iter().position(|e| e.id == entry.id);
                                cur_pos.and_then(|pos| {
                                    items
                                        .iter()
                                        .skip(pos + 1)
                                        .find(|e| {
                                            e.entry_type != EntryType::Image && e.id != entry.id
                                        })
                                        .or_else(|| {
                                            items.iter().take(pos).rev().find(|e| {
                                                e.entry_type != EntryType::Image && e.id != entry.id
                                            })
                                        })
                                        .cloned()
                                })
                            };

                            if let Some(target) = diff_target {
                                let text_curr = entry
                                    .text_content
                                    .clone()
                                    .unwrap_or_else(|| entry.preview.clone());
                                let text_other = target
                                    .text_content
                                    .clone()
                                    .unwrap_or_else(|| target.preview.clone());
                                let label_curr = format!(
                                    "Selected: {}",
                                    entry.preview.chars().take(28).collect::<String>()
                                );
                                let label_other = format!(
                                    "Baseline: {}",
                                    target.preview.chars().take(28).collect::<String>()
                                );
                                drop(items);

                                let action = fd_key.borrow_mut().on_hide();
                                apply_dismiss_action(&win_key_inner, &fd_key, &dt_key, action);
                                win_key_inner.set_visible(false);
                                crate::diff_dialog::DiffDialog::show(
                                    None,
                                    text_other,
                                    text_curr,
                                    label_other,
                                    label_curr,
                                );
                                return glib::Propagation::Stop;
                            } else {
                                toast_key.add_toast(libadwaita::Toast::new(
                                    "Need at least 2 text clips to compare diff",
                                ));
                                return glib::Propagation::Stop;
                            }
                        }
                    }
                }
            }

            // M key: mark current selected item as diff baseline
            let is_m = key == Key::m || key == Key::M;
            if is_m && (allow_unmodified || has_ctrl_or_alt) {
                if let Some(selected_row) = list_box_key.selected_row() {
                    let entry_id = selected_row.widget_name();
                    let mark_entry = {
                        let items = filtered_key.borrow();
                        items
                            .iter()
                            .find(|e| e.id == entry_id.as_str())
                            .filter(|e| e.entry_type != EntryType::Image)
                            .cloned()
                    };
                    if let Some(entry) = mark_entry {
                        mark_for_diff_key(&entry);
                        return glib::Propagation::Stop;
                    }
                }
            }

            // P key: toggle pin (unfocused or with Ctrl/Alt)
            let is_p = key == Key::p || key == Key::P;
            if is_p && (allow_unmodified || has_ctrl_or_alt) {
                if let Some(selected_row) = list_box_key.selected_row() {
                    let entry_id = selected_row.widget_name();
                    toggle_pin_key(entry_id.as_str());
                    return glib::Propagation::Stop;
                }
            }

            // Non-focused shortcuts
            if allow_unmodified {
                // BackSpace: remove entry
                if key == Key::BackSpace {
                    if let Some(selected_row) = list_box_key.selected_row() {
                        let entry_id = selected_row.widget_name();
                        delete_entry_key(entry_id.as_str());
                        return glib::Propagation::Stop;
                    }
                }

                // Quick 1..9 Pasting
                if !has_ctrl_or_alt {
                    let digit_opt = match key {
                        Key::_1 => Some(0),
                        Key::_2 => Some(1),
                        Key::_3 => Some(2),
                        Key::_4 => Some(3),
                        Key::_5 => Some(4),
                        Key::_6 => Some(5),
                        Key::_7 => Some(6),
                        Key::_8 => Some(7),
                        Key::_9 => Some(8),
                        _ => None,
                    };
                    if let Some(digit) = digit_opt {
                        let items = filtered_key.borrow();
                        if let Some(entry) = items.get(digit).cloned() {
                            drop(items);
                            let action = fd_key.borrow_mut().on_hide();
                            apply_dismiss_action(&win_key_inner, &fd_key, &dt_key, action);
                            win_key_inner.set_visible(false);
                            let (auto_paste, move_to_top, delay_ms) = {
                                let cfg = cfg_key.borrow();
                                (
                                    cfg.paste.auto_paste,
                                    cfg.paste.move_pasted_to_top,
                                    cfg.paste.effective_delay_ms(),
                                )
                            };
                            let entry_id_str = entry.id.clone();
                            let content_hash = entry.content_hash.clone();
                            let id_for_touch = entry_id_str.clone();

                            if entry.entry_type == clipboard_history_core::domain::EntryType::Image
                            {
                                Self::paste_image_entry(&entry, auto_paste, move_to_top, delay_ms);
                            } else {
                                let text = entry
                                    .text_content
                                    .clone()
                                    .unwrap_or_else(|| entry.preview.clone());
                                glib::MainContext::default().spawn_local(async move {
                                    if let Ok(client) = IpcClient::connect().await {
                                        let _ = client.prepare_paste(&content_hash).await;
                                        if move_to_top {
                                            let _ = client.touch_entry(&id_for_touch).await;
                                        }
                                    }
                                    if let Some(display) = gdk4::Display::default() {
                                        display.clipboard().set_text(&text);
                                    }
                                    clipboard_history_core::copy_to_system_clipboard(&text).await;
                                    if auto_paste {
                                        tokio::time::sleep(std::time::Duration::from_millis(
                                            delay_ms,
                                        ))
                                        .await;
                                        let cascade = InjectorCascade::new();
                                        let _ = cascade.execute_paste().await;
                                    }
                                });
                            }

                            if move_to_top {
                                let mut all_entries = entries_key.borrow_mut();
                                if let Some(pos) =
                                    all_entries.iter().position(|e| e.id == entry_id_str)
                                {
                                    all_entries[pos].last_used_at = chrono::Utc::now();
                                    all_entries.sort_by(|a, b| {
                                        b.is_pinned
                                            .cmp(&a.is_pinned)
                                            .then_with(|| b.last_used_at.cmp(&a.last_used_at))
                                    });
                                }
                                drop(all_entries);
                                fn_refresh_key();
                            }

                            return glib::Propagation::Stop;
                        }
                    }
                }
            }

            glib::Propagation::Proceed
        });
        window.add_controller(key_controller);

        // Periodic background poll while window is open so synced peer changes reflect live
        let refresh_holder_periodic = Rc::clone(&refresh_holder);
        let win_weak = window.downgrade();
        let query_check = Rc::clone(&current_query);
        glib::timeout_add_local(std::time::Duration::from_millis(1500), move || {
            if let Some(w) = win_weak.upgrade() {
                if w.is_visible() && query_check.borrow().is_empty() {
                    if let Some(rf) = refresh_holder_periodic.borrow().as_ref() {
                        rf();
                    }
                }
                glib::ControlFlow::Continue
            } else {
                glib::ControlFlow::Break
            }
        });

        let pb_btn = paused_banner.clone();
        let pb_entries = Rc::clone(&entries);
        let pb_conn = Rc::clone(&daemon_connected);
        let pb_render = Rc::clone(&filter_and_render);
        let pb_in_flight = Rc::clone(&refresh_in_flight);
        resume_btn.connect_clicked(move |btn| {
            btn.set_sensitive(false);
            let b_ref = btn.clone();
            let banner_ref = pb_btn.clone();
            let e_ref = Rc::clone(&pb_entries);
            let c_ref = Rc::clone(&pb_conn);
            let r_ref = Rc::clone(&pb_render);
            let fl_ref = Rc::clone(&pb_in_flight);
            glib::MainContext::default().spawn_local(async move {
                if let Ok(client) = IpcClient::connect().await {
                    if let Ok(IpcResponse::Success) =
                        client.send(&IpcRequest::SetPause { paused: false }).await
                    {
                        banner_ref.set_visible(false);
                        Self::refresh_entries_internal(e_ref, c_ref, r_ref, fl_ref, false);
                    }
                }
                b_ref.set_sensitive(true);
            });
        });

        Self {
            window,
            config,
            list_box,
            entries,
            filtered_entries,
            current_filter,
            current_query,
            search_seq,
            filter_and_render,
            daemon_connected,
            toast_overlay,
            search_entry,
            focus_dismiss,
            dismiss_timer,
            refresh_in_flight,
            paused_banner,
        }
    }

    pub fn has_been_active_since_present(&self) -> bool {
        self.focus_dismiss.borrow().has_been_active_since_present()
    }

    pub fn was_recently_deactivated(&self, window: std::time::Duration) -> bool {
        self.focus_dismiss.borrow().was_recently_deactivated(window)
    }

    /// Retrieves X11 Window ID (XID) for the given window surface if on X11
    pub fn get_window_xid(win: &Window) -> Option<u32> {
        let surface = win.surface()?;
        let x11_surf = surface.downcast_ref::<gdk4_x11::X11Surface>()?;
        Some(x11_surf.xid() as u32)
    }

    pub(crate) fn is_wayland_backend(win: Option<&Window>) -> bool {
        if let Some(w) = win {
            if Self::get_window_xid(w).is_some() {
                return false;
            }
        }
        if let Some(display) = gdk4::Display::default() {
            let type_name = display.type_().name();
            if type_name.contains("Wayland") {
                return true;
            }
            if type_name.contains("X11") {
                return false;
            }
        }
        std::env::var("WAYLAND_DISPLAY")
            .ok()
            .is_some_and(|v| !v.trim().is_empty())
            || std::env::var("XDG_SESSION_TYPE")
                .ok()
                .is_some_and(|v| v.trim().eq_ignore_ascii_case("wayland"))
    }

    /// Sets X11 EWMH utility/popup properties (`UTILITY`, `SKIP_TASKBAR`, `SKIP_PAGER`, `ABOVE`).
    /// No-op on Wayland (`X11Surface` absent).
    fn apply_x11_popup_hints(win: &Window) {
        let Some(xid) = Self::get_window_xid(win) else {
            return;
        };

        let Ok((conn, screen_num)) = x11rb::connect(None) else {
            return;
        };
        use x11rb::connection::Connection;
        use x11rb::protocol::xproto::{
            AtomEnum, ClientMessageData, ClientMessageEvent, ConnectionExt, EventMask, PropMode,
            CLIENT_MESSAGE_EVENT,
        };
        use x11rb::wrapper::ConnectionExt as _;

        let Some(screen) = conn.setup().roots.get(screen_num) else {
            return;
        };
        let root = screen.root;

        let atom_id = |name: &[u8]| -> Option<u32> {
            conn.intern_atom(false, name)
                .ok()?
                .reply()
                .ok()
                .map(|r| r.atom)
        };

        let Some(win_type_atom) = atom_id(b"_NET_WM_WINDOW_TYPE") else {
            return;
        };
        let Some(utility_atom) = atom_id(b"_NET_WM_WINDOW_TYPE_UTILITY") else {
            return;
        };
        let Some(wm_state_atom) = atom_id(b"_NET_WM_STATE") else {
            return;
        };
        let Some(skip_taskbar) = atom_id(b"_NET_WM_STATE_SKIP_TASKBAR") else {
            return;
        };
        let Some(skip_pager) = atom_id(b"_NET_WM_STATE_SKIP_PAGER") else {
            return;
        };
        let Some(above_atom) = atom_id(b"_NET_WM_STATE_ABOVE") else {
            return;
        };

        let _ = conn.change_property32(
            PropMode::REPLACE,
            xid,
            win_type_atom,
            AtomEnum::ATOM,
            &[utility_atom],
        );

        let states = [skip_taskbar, skip_pager, above_atom];
        let _ = conn.change_property32(
            PropMode::REPLACE,
            xid,
            wm_state_atom,
            AtomEnum::ATOM,
            &states,
        );

        for pair in [
            [1u32, skip_taskbar, skip_pager, 2, 0],
            [1u32, above_atom, 0, 2, 0],
        ] {
            let msg = ClientMessageEvent {
                response_type: CLIENT_MESSAGE_EVENT,
                format: 32,
                sequence: 0,
                window: xid,
                type_: wm_state_atom,
                data: ClientMessageData::from(pair),
            };
            let _ = conn.send_event(
                false,
                root,
                EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
                msg,
            );
        }

        let _ = conn.flush();
    }

    /// Queries the current mouse cursor location on the root screen
    pub fn get_cursor_position() -> Option<(i32, i32)> {
        let is_gnome = std::env::var("XDG_CURRENT_DESKTOP")
            .unwrap_or_default()
            .to_lowercase()
            .contains("gnome");
        if is_gnome {
            return None;
        }

        // 1. Try hyprctl (Hyprland Wayland) only if running Hyprland (bounded 100ms timeout)
        if std::env::var("HYPRLAND_INSTANCE_SIGNATURE").is_ok() && which::which("hyprctl").is_ok() {
            if let Ok(mut child) = std::process::Command::new("hyprctl")
                .arg("cursorpos")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .spawn()
            {
                let deadline = std::time::Instant::now() + std::time::Duration::from_millis(100);
                let finished = loop {
                    match child.try_wait() {
                        Ok(Some(st)) => break st.success(),
                        Ok(None) => {
                            if std::time::Instant::now() >= deadline {
                                let _ = child.kill();
                                let _ = child.wait();
                                break false;
                            }
                            std::thread::sleep(std::time::Duration::from_millis(5));
                        }
                        Err(_) => break false,
                    }
                };
                if finished {
                    if let Some(mut stdout) = child.stdout.take() {
                        let mut buf = Vec::new();
                        if std::io::Read::read_to_end(&mut stdout, &mut buf).is_ok() {
                            let s = String::from_utf8_lossy(&buf);
                            let parts: Vec<&str> = s.trim().split(',').collect();
                            if parts.len() == 2 {
                                if let (Ok(x), Ok(y)) = (
                                    parts[0].trim().parse::<i32>(),
                                    parts[1].trim().parse::<i32>(),
                                ) {
                                    if x >= 0 && y >= 0 {
                                        return Some((x, y));
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        // Generic Wayland compositors isolate global cursor queries from client windows;
        // never leak XWayland `x11rb` / `xdotool` pointer queries on Wayland.
        if Self::is_wayland_backend(None) {
            return None;
        }

        // 2. Try native X11 query pointer via x11rb
        use x11rb::connection::Connection;
        use x11rb::protocol::xproto::ConnectionExt;
        if let Ok((conn, screen_num)) = x11rb::connect(None) {
            if let Some(screen) = conn.setup().roots.get(screen_num) {
                if let Ok(cookie) = conn.query_pointer(screen.root) {
                    if let Ok(reply) = cookie.reply() {
                        if reply.root_x >= 0 && reply.root_y >= 0 {
                            return Some((reply.root_x as i32, reply.root_y as i32));
                        }
                    }
                }
            }
        }

        // 3. Fallback to xdotool getmouselocation strictly on X11 when DISPLAY and binary exist
        let xdotool_output = if std::env::var("DISPLAY").is_ok() && which::which("xdotool").is_ok()
        {
            std::process::Command::new("xdotool")
                .arg("getmouselocation")
                .output()
                .ok()
        } else {
            None
        };
        if let Some(output) = xdotool_output {
            if output.status.success() {
                let out_str = String::from_utf8_lossy(&output.stdout);
                let mut x_val = None;
                let mut y_val = None;
                for part in out_str.split_whitespace() {
                    if let Some(val) = part.strip_prefix("x:") {
                        x_val = val.parse::<i32>().ok();
                    } else if let Some(val) = part.strip_prefix("y:") {
                        y_val = val.parse::<i32>().ok();
                    }
                }
                if let (Some(x), Some(y)) = (x_val, y_val) {
                    if x >= 0 && y >= 0 {
                        return Some((x, y));
                    }
                }
            }
        }

        None
    }

    pub fn hide_popup(&self) {
        let action = self.focus_dismiss.borrow_mut().on_hide();
        apply_dismiss_action(
            &self.window,
            &self.focus_dismiss,
            &self.dismiss_timer,
            action,
        );
        if self.window.is_visible() {
            self.window.set_visible(false);
        }
        let w_idle = self.window.clone();
        let se = self.search_entry.clone();
        glib::idle_add_local_once(move || {
            if !w_idle.is_visible() && !se.text().is_empty() {
                se.set_text("");
            }
        });
    }

    /// Positions and presents the clipboard window near the mouse or cleanly centered
    pub fn present_near_cursor(&self) {
        self.present_near_cursor_with_token(None);
    }

    /// Positions and presents the clipboard window with an optional Wayland/X11 activation token
    pub fn present_near_cursor_with_token(&self, activation_token: Option<&str>) {
        gtk4::prelude::WidgetExt::realize(&self.window);
        Self::apply_x11_popup_hints(&self.window);

        if let Some(token) = activation_token {
            let trimmed = token.trim();
            if !trimmed.is_empty() {
                self.window.set_startup_id(trimmed);
            }
        }

        // 1. Query mouse cursor position
        let cursor_opt = Self::get_cursor_position();

        // 2. Identify the active monitor
        let mut mon_x = 0;
        let mut mon_y = 0;
        let mut mon_w = 1920;
        let mut mon_h = 1080;

        if let Some(display) = gdk4::Display::default() {
            let monitors = display.monitors();
            if let Some((cx, cy)) = cursor_opt {
                for i in 0..monitors.n_items() {
                    if let Some(mon_obj) = monitors.item(i) {
                        if let Ok(mon) = mon_obj.downcast::<gdk4::Monitor>() {
                            let geom = mon.geometry();
                            if cx >= geom.x()
                                && cx < geom.x() + geom.width()
                                && cy >= geom.y()
                                && cy < geom.y() + geom.height()
                            {
                                mon_x = geom.x();
                                mon_y = geom.y();
                                mon_w = geom.width();
                                mon_h = geom.height();
                                break;
                            }
                        }
                    }
                }
            } else if monitors.n_items() > 0 {
                if let Some(mon_obj) = monitors.item(0) {
                    if let Ok(mon) = mon_obj.downcast::<gdk4::Monitor>() {
                        let geom = mon.geometry();
                        mon_x = geom.x();
                        mon_y = geom.y();
                        mon_w = geom.width();
                        mon_h = geom.height();
                    }
                }
            }
        }

        let max_width = (mon_w - 40).max(300);
        let max_height = (mon_h - 80).max(400);

        let (cfg_width, cfg_height) = {
            let cfg = self.config.borrow();
            (cfg.ui.window_width as i32, cfg.ui.window_height as i32)
        };
        let target_w = cfg_width.clamp(300, max_width);
        let target_h = cfg_height.clamp(400, max_height);
        self.window.set_default_size(target_w, target_h);

        let win_w = self.window.width().max(target_w);
        let win_h = self.window.height().max(target_h);

        // Keep inside monitor margins
        let margin = 12;
        let mon_min_x = mon_x + margin;
        let mon_max_x = mon_x + mon_w - margin;
        let mon_min_y = mon_y + margin;
        let mon_max_y = mon_y + mon_h - margin;

        let is_gnome = std::env::var("XDG_CURRENT_DESKTOP")
            .unwrap_or_default()
            .to_lowercase()
            .contains("gnome");

        let (target_x, target_y) =
            if let (false, Some((cursor_x, cursor_y))) = (is_gnome, cursor_opt) {
                let offset_x = 12;
                let offset_y = 12;

                let mut tx = cursor_x + offset_x;
                if tx + win_w > mon_max_x {
                    tx = cursor_x - win_w - offset_x;
                }
                let tx = tx.clamp(mon_min_x, (mon_max_x - win_w).max(mon_min_x));

                let mut ty = cursor_y + offset_y;
                if ty + win_h > mon_max_y {
                    ty = cursor_y - win_h - offset_y;
                }
                let ty = ty.clamp(mon_min_y, (mon_max_y - win_h).max(mon_min_y));
                (tx, ty)
            } else {
                // GNOME Wayland or cursor unavailable: center cleanly on active monitor
                let tx = mon_x + (mon_w - win_w) / 2;
                let ty = mon_y + (mon_h - win_h) / 2;
                (tx.max(mon_min_x), ty.max(mon_min_y))
            };

        info!(
            "Presenting window: is_gnome={} wayland={} cursor={:?} target=({},{}) monitor=({},{},{}x{})",
            is_gnome,
            Self::is_wayland_backend(Some(&self.window)),
            cursor_opt,
            target_x,
            target_y,
            mon_x,
            mon_y,
            mon_w,
            mon_h
        );

        // Refresh runtime config & pause status from daemon so UI reflects live state
        let cfg_refresh = Rc::clone(&self.config);
        let paused_banner_ref = self.paused_banner.clone();
        glib::MainContext::default().spawn_local(async move {
            if let Ok(client) = IpcClient::connect().await {
                if let Ok(IpcResponse::Config(cfg)) = client.send(&IpcRequest::GetConfig).await {
                    *cfg_refresh.borrow_mut() = *cfg;
                }
                let is_paused = matches!(
                    client.send(&IpcRequest::GetStatus).await,
                    Ok(IpcResponse::Status(status)) if status.is_paused
                );
                paused_banner_ref.set_visible(is_paused);
            } else {
                paused_banner_ref.set_visible(false);
            }
        });

        // Fetch latest entries via IPC (auto-starting daemon if offline)
        Self::refresh_entries_internal(
            Rc::clone(&self.entries),
            Rc::clone(&self.daemon_connected),
            Rc::clone(&self.filter_and_render),
            Rc::clone(&self.refresh_in_flight),
            true,
        );

        // Reset focus/dismiss state cleanly and cancel any leftover dismiss timer
        let action = self
            .focus_dismiss
            .borrow_mut()
            .on_present(self.window.is_active());
        apply_dismiss_action(
            &self.window,
            &self.focus_dismiss,
            &self.dismiss_timer,
            action,
        );

        // Present once (with real X11 server timestamp when available), then apply hints & focus SearchEntry
        let x11_time = Self::get_x11_server_time(&self.window);
        if x11_time > 0 {
            self.window.present_with_time(x11_time);
        } else {
            self.window.present();
        }
        Self::apply_x11_popup_hints(&self.window);
        Self::force_activate_window(&self.window);
        self.search_entry.grab_focus();

        let win_focus = self.window.clone();
        let se_focus = self.search_entry.clone();
        glib::idle_add_local_once(move || {
            if win_focus.is_visible() {
                Self::apply_x11_popup_hints(&win_focus);
                if find_visible_popover(&win_focus).is_none() {
                    se_focus.grab_focus();
                }
            }
        });

        let has_x11 = Self::get_window_xid(&self.window).is_some();
        let is_hyprland =
            std::env::var("HYPRLAND_INSTANCE_SIGNATURE").is_ok() && which::which("hyprctl").is_ok();
        if !is_gnome && (has_x11 || is_hyprland) {
            Self::apply_window_move(&self.window, target_x, target_y);
            let win_c1 = self.window.clone();
            glib::timeout_add_local_once(std::time::Duration::from_millis(40), move || {
                if win_c1.is_visible() {
                    Self::apply_window_move(&win_c1, target_x, target_y);
                }
            });
        }
    }

    fn get_x11_server_time(win: &Window) -> u32 {
        let Some(surface) = win.surface() else {
            return 0;
        };
        let Some(x11_surf) = surface.downcast_ref::<gdk4_x11::X11Surface>() else {
            return 0;
        };
        gdk4_x11::x11_get_server_time(x11_surf)
    }

    /// Raises and activates window cleanly on X11; Wayland activation is handled via `window.present()` + `startup_id`.
    pub fn force_activate_window(win: &Window) {
        let Some(xid) = Self::get_window_xid(win) else {
            return;
        };
        let server_time = Self::get_x11_server_time(win);

        if let Ok((conn, screen_num)) = x11rb::connect(None) {
            use x11rb::connection::Connection;
            use x11rb::protocol::xproto::{
                ClientMessageData, ClientMessageEvent, ConfigureWindowAux, ConnectionExt,
                EventMask, StackMode, CLIENT_MESSAGE_EVENT,
            };

            let Some(screen) = conn.setup().roots.get(screen_num) else {
                return;
            };
            let root = screen.root;

            let _ =
                conn.configure_window(xid, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE));
            let _ = conn.map_window(xid);

            if server_time > 0 {
                if let Ok(net_active_cookie) = conn.intern_atom(false, b"_NET_ACTIVE_WINDOW") {
                    if let Ok(net_active_atom) = net_active_cookie.reply() {
                        let client_msg = ClientMessageEvent {
                            response_type: CLIENT_MESSAGE_EVENT,
                            format: 32,
                            sequence: 0,
                            window: xid,
                            type_: net_active_atom.atom,
                            data: ClientMessageData::from([
                                2u32, // source: pager/user direct
                                server_time,
                                0u32,
                                0u32,
                                0u32,
                            ]),
                        };
                        let _ = conn.send_event(
                            false,
                            root,
                            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
                            client_msg,
                        );
                    }
                }
            }
            let _ = conn.flush();
            return;
        }

        if which::which("xdotool").is_ok() {
            let _ = std::process::Command::new("xdotool")
                .args([
                    "windowactivate",
                    &xid.to_string(),
                    "windowraise",
                    &xid.to_string(),
                ])
                .spawn();
        }
    }

    /// Moves window to target coordinates on Hyprland Wayland or X11 (no-op on generic Wayland)
    fn apply_window_move(win: &Window, target_x: i32, target_y: i32) {
        let is_gnome = std::env::var("XDG_CURRENT_DESKTOP")
            .unwrap_or_default()
            .to_lowercase()
            .contains("gnome");
        if is_gnome {
            return;
        }

        // 1. Hyprland Wayland move and float (only if actually on Hyprland, batched into one IPC call)
        if std::env::var("HYPRLAND_INSTANCE_SIGNATURE").is_ok() && which::which("hyprctl").is_ok() {
            std::thread::spawn(move || {
                let batch = format!(
                    "dispatch setfloating class:com.antigravity.ClipboardHistory ; dispatch movewindowpixel exact {target_x} {target_y},class:com.antigravity.ClipboardHistory ; dispatch setfloating class:clipboard-history-gui ; dispatch movewindowpixel exact {target_x} {target_y},class:clipboard-history-gui"
                );
                let _ = std::process::Command::new("hyprctl")
                    .args(["--batch", &batch])
                    .output();
            });
            return;
        }

        // 2. X11 native window move (only when X11Surface is present)
        if let Some(xid) = Self::get_window_xid(win) {
            if let Ok((conn, _)) = x11rb::connect(None) {
                use x11rb::connection::Connection;
                use x11rb::protocol::xproto::{ConfigureWindowAux, ConnectionExt};
                let aux = ConfigureWindowAux::new().x(target_x).y(target_y);
                let _ = conn.configure_window(xid, &aux);
                let _ = conn.flush();
            } else if which::which("xdotool").is_ok() {
                let _ = std::process::Command::new("xdotool")
                    .args([
                        "windowmove",
                        &xid.to_string(),
                        &target_x.to_string(),
                        &target_y.to_string(),
                    ])
                    .spawn();
            }
        }
    }

    pub async fn fetch_latest_config() -> AppConfig {
        let Ok(client) = IpcClient::connect().await else {
            return AppConfig::load_or_default();
        };
        match client.send(&IpcRequest::GetConfig).await {
            Ok(IpcResponse::Config(cfg)) => *cfg,
            _ => AppConfig::load_or_default(),
        }
    }

    pub fn set_config(&self, cfg: AppConfig) {
        *self.config.borrow_mut() = cfg;
    }

    fn find_blob_path(hash: &str) -> Option<std::path::PathBuf> {
        let blobs_dir = AppConfig::blobs_dir();
        let direct = blobs_dir.join(hash);
        if direct.exists() {
            return Some(direct);
        }
        let with_ext = blobs_dir.join(format!("{}.blob", hash));
        if with_ext.exists() {
            return Some(with_ext);
        }
        None
    }

    fn paste_image_entry(
        entry: &ClipboardEntry,
        auto_paste: bool,
        move_to_top: bool,
        delay_ms: u64,
    ) {
        let Some(blob_hash) = entry.blob_hash.clone() else {
            return;
        };
        let content_hash = entry.content_hash.clone();
        let id_for_touch = entry.id.clone();
        let mime_type = entry
            .mime_types
            .iter()
            .find(|m| m.starts_with("image/"))
            .cloned()
            .unwrap_or_else(|| "image/png".to_string());

        glib::MainContext::default().spawn_local(async move {
            let client_opt = IpcClient::connect().await.ok();
            let ipc_bytes = match client_opt.as_ref() {
                Some(client) => match client
                    .send(&IpcRequest::GetBlob {
                        hash: blob_hash.clone(),
                    })
                    .await
                {
                    Ok(IpcResponse::Blob(bytes)) => Some(bytes),
                    _ => None,
                },
                None => None,
            };
            let bytes_opt = ipc_bytes
                .or_else(|| Self::find_blob_path(&blob_hash).and_then(|p| std::fs::read(&p).ok()));

            let Some(bytes) = bytes_opt else {
                tracing::warn!("Failed to load image blob {} for pasting", blob_hash);
                return;
            };

            if let Some(ref client) = client_opt {
                let _ = client.prepare_paste(&content_hash).await;
                if move_to_top {
                    let _ = client.touch_entry(&id_for_touch).await;
                }
            }

            clipboard_history_core::clipboard::copy_image_to_system_clipboard(
                &bytes,
                Some(mime_type.as_str()),
            )
            .await;

            if auto_paste {
                tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                let cascade = InjectorCascade::new();
                let (name, success) = cascade.execute_paste().await;
                info!("Paste executed: injector={}, success={}", name, success);
            }
        });
    }

    pub async fn ensure_daemon_running() -> Option<IpcClient> {
        match clipboard_history_core::service::smart_start_daemon().await {
            Ok(client) => Some(client),
            Err(e) => {
                tracing::warn!("Auto-start daemon failed: {}", e);
                None
            }
        }
    }

    pub fn refresh_entries_internal(
        entries_cell: Rc<RefCell<Vec<ClipboardEntry>>>,
        daemon_connected_cell: Rc<RefCell<bool>>,
        fn_refresh: Rc<dyn Fn()>,
        in_flight: Rc<Cell<bool>>,
        allow_auto_start: bool,
    ) {
        if in_flight.get() {
            return;
        }
        in_flight.set(true);

        struct InFlightReset(Rc<Cell<bool>>);
        impl Drop for InFlightReset {
            fn drop(&mut self) {
                self.0.set(false);
            }
        }

        glib::MainContext::default().spawn_local(async move {
            let _reset_guard = InFlightReset(in_flight);
            let client_opt = if allow_auto_start {
                Self::ensure_daemon_running().await
            } else {
                IpcClient::connect().await.ok()
            };
            match client_opt {
                Some(client) => {
                    let was_connected = *daemon_connected_cell.borrow();
                    *daemon_connected_cell.borrow_mut() = true;
                    let req = IpcRequest::GetEntries {
                        limit: 100,
                        offset: 0,
                        filter: None,
                        pinned_only: false,
                    };
                    if let Ok(IpcResponse::Entries(mut items)) = client.send(&req).await {
                        if let Ok(IpcResponse::Snippets(snippets)) = client
                            .send(&IpcRequest::ListSnippets { category: None })
                            .await
                        {
                            for s in snippets {
                                items.push(ClipboardEntry {
                                    id: s.id,
                                    content_hash: format!("snippet_{}", s.label),
                                    entry_type: clipboard_history_core::domain::EntryType::Text,
                                    preview: format!("📝 {} — {}", s.label, s.content),
                                    text_content: Some(s.content),
                                    html_content: None,
                                    blob_hash: None,
                                    thumbnail_blob_hash: None,
                                    mime_types: vec!["text/plain".to_string()],
                                    size_bytes: s.label.len(),
                                    created_at: s.created_at,
                                    last_used_at: s.last_used_at,
                                    is_pinned: s.is_pinned,
                                    source_app: Some("Snippet".to_string()),
                                });
                            }
                        }

                        items.sort_by(|a, b| {
                            b.is_pinned
                                .cmp(&a.is_pinned)
                                .then_with(|| b.last_used_at.cmp(&a.last_used_at))
                        });

                        let new_fp: Vec<(String, chrono::DateTime<chrono::Utc>, bool)> = items
                            .iter()
                            .map(|e| (e.id.clone(), e.last_used_at, e.is_pinned))
                            .collect();
                        let cur_fp: Vec<(String, chrono::DateTime<chrono::Utc>, bool)> =
                            entries_cell
                                .borrow()
                                .iter()
                                .map(|e| (e.id.clone(), e.last_used_at, e.is_pinned))
                                .collect();

                        if was_connected && new_fp == cur_fp {
                            return;
                        }

                        *entries_cell.borrow_mut() = items;
                        fn_refresh();
                    }
                }
                None => {
                    let was_connected = *daemon_connected_cell.borrow();
                    let was_empty = entries_cell.borrow().is_empty();
                    *daemon_connected_cell.borrow_mut() = false;
                    if !was_connected && was_empty {
                        return;
                    }
                    *entries_cell.borrow_mut() = Vec::new();
                    fn_refresh();
                }
            }
        });
    }
}

struct RowConfig<'a> {
    window: &'a Window,
    config: &'a Rc<RefCell<AppConfig>>,
    list_box: &'a ListBox,
    on_pin: ActionCallback,
    on_del: ActionCallback,
    diff_target: Option<ClipboardEntry>,
    on_mark_diff: Option<EntryCallback>,
    on_popover_opened: Option<VoidCallback>,
    on_popover_closed: Option<VoidCallback>,
}

/// Helper to construct and configure an EntryRow with full actions, pin, delete, and right-click context menu handlers
fn create_configured_entry_row(
    entry: &ClipboardEntry,
    index: usize,
    cfg: RowConfig<'_>,
) -> EntryRow {
    let entry_row = EntryRow::new(entry, index);
    entry_row.row.set_widget_name(&entry.id);

    // Auto-select row on mouse hover so keyboard shortcuts (Q, P, Del, Enter) target the hovered card
    let motion_controller = EventControllerMotion::new();
    let row_hover = entry_row.row.clone();
    let list_box_hover = cfg.list_box.clone();
    motion_controller.connect_enter(move |_, _x, _y| {
        list_box_hover.select_row(Some(&row_hover));
    });
    entry_row.row.add_controller(motion_controller);

    let make_popover_options = |pointing_to: Option<gdk4::Rectangle>| TransformsOptions {
        diff_target: cfg.diff_target.clone(),
        on_pin: Some(Rc::clone(&cfg.on_pin)),
        on_del: Some(Rc::clone(&cfg.on_del)),
        on_mark_diff: cfg.on_mark_diff.as_ref().map(Rc::clone),
        pointing_to,
        on_opened: cfg.on_popover_opened.as_ref().map(Rc::clone),
        on_closed: cfg.on_popover_closed.as_ref().map(Rc::clone),
    };

    // Actions / Transforms button (···)
    let entry_for_popover = entry.clone();
    let win_for_pop = cfg.window.clone();
    let cfg_for_pop = Rc::clone(cfg.config);
    let opts_btn = make_popover_options(None);
    entry_row.actions_btn.connect_clicked(move |btn| {
        let cfg_snap = cfg_for_pop.borrow().clone();
        show_transforms_popover(
            btn,
            &entry_for_popover,
            &win_for_pop,
            &cfg_snap,
            TransformsOptions {
                diff_target: opts_btn.diff_target.clone(),
                on_pin: opts_btn.on_pin.as_ref().map(Rc::clone),
                on_del: opts_btn.on_del.as_ref().map(Rc::clone),
                on_mark_diff: opts_btn.on_mark_diff.as_ref().map(Rc::clone),
                pointing_to: None,
                on_opened: opts_btn.on_opened.as_ref().map(Rc::clone),
                on_closed: opts_btn.on_closed.as_ref().map(Rc::clone),
            },
        );
    });

    // Right-click (button 3) context menu directly on EntryRow
    let right_click = GestureClick::new();
    right_click.set_button(3);
    right_click.set_propagation_phase(PropagationPhase::Capture);
    let row_rc = entry_row.row.clone();
    let actions_btn_rc = entry_row.actions_btn.clone();
    let list_box_rc = cfg.list_box.clone();
    let entry_rc = entry.clone();
    let win_rc = cfg.window.clone();
    let cfg_rc = Rc::clone(cfg.config);
    let opts_rc = make_popover_options(None);
    right_click.connect_pressed(move |gesture, _n_press, _x, _y| {
        if let Some(existing_pop) = find_visible_popover(&win_rc) {
            existing_pop.popdown();
        }
        list_box_rc.select_row(Some(&row_rc));
        let cfg_snap = cfg_rc.borrow().clone();
        show_transforms_popover(
            &actions_btn_rc,
            &entry_rc,
            &win_rc,
            &cfg_snap,
            TransformsOptions {
                diff_target: opts_rc.diff_target.clone(),
                on_pin: opts_rc.on_pin.as_ref().map(Rc::clone),
                on_del: opts_rc.on_del.as_ref().map(Rc::clone),
                on_mark_diff: opts_rc.on_mark_diff.as_ref().map(Rc::clone),
                pointing_to: None,
                on_opened: opts_rc.on_opened.as_ref().map(Rc::clone),
                on_closed: opts_rc.on_closed.as_ref().map(Rc::clone),
            },
        );
        gesture.set_state(gtk4::EventSequenceState::Claimed);
    });
    entry_row.row.add_controller(right_click);

    entry_row
}
