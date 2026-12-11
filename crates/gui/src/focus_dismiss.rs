#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DismissAction {
    None,
    CancelTimer,
    ScheduleCheck { seq: u64, delay_ms: u64 },
    HideWindow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToggleAction {
    Hide,
    UnmapAndPresent,
    Present,
}

/// Decides how a shortcut/tray toggle request should transition window state:
/// - Visible & active -> hide popup
/// - Visible & inactive (backgrounded / stranded) -> unmap stale surface and re-present at front
/// - Hidden -> present near cursor
#[cfg_attr(not(test), allow(dead_code))]
pub fn decide_toggle_action(is_visible: bool, is_active: bool) -> ToggleAction {
    match (is_visible, is_active) {
        (true, true) => ToggleAction::Hide,
        (true, false) => ToggleAction::UnmapAndPresent,
        (false, _) => ToggleAction::Present,
    }
}

/// Wayland-safe toggle decision that prevents close/reopen flapping loops:
/// - Hidden -> Present
/// - Visible & active -> Hide
/// - Visible & inactive, never became active since present (e.g., KDE Plasma 6 mapped without activation token) -> Hide
/// - Visible & inactive, deactivated very recently (e.g., clicking tray icon shifted focus <350ms ago) -> Hide
/// - Visible & inactive, genuinely backgrounded behind another window -> UnmapAndPresent
pub fn decide_toggle_action_for_window(
    is_visible: bool,
    is_active: bool,
    has_been_active_since_present: bool,
    recently_deactivated: bool,
) -> ToggleAction {
    match (
        is_visible,
        is_active,
        has_been_active_since_present,
        recently_deactivated,
    ) {
        (false, _, _, _) => ToggleAction::Present,
        (true, true, _, _) => ToggleAction::Hide,
        (true, false, false, _) => ToggleAction::Hide,
        (true, false, true, true) => ToggleAction::Hide,
        (true, false, true, false) => ToggleAction::UnmapAndPresent,
    }
}

/// Returns whether unmodified single-key list shortcuts (`d`, `m`, `p`, `BackSpace`, `Delete`, `1..9`)
/// may trigger. Whenever `SearchEntry` (or its internal `GtkText`) owns focus, typing MUST win.
pub fn should_intercept_unmodified_shortcut(search_has_focus: bool) -> bool {
    !search_has_focus
}

/// Deterministic focus-loss and child-surface coordinator for `ClipboardWindow`.
///
/// Replaces brittle wall-clock lockouts (`1500ms`/`800ms`) and broken `contains_pointer()`
/// checks with explicit state tracking for pointer presses, window dragging, child popovers
/// (context menus, clear-confirm, `SearchEntry` context menu), and transient modal dialogs.
#[derive(Debug, Clone)]
pub struct FocusDismissController {
    visible: bool,
    active: bool,
    has_been_active_since_present: bool,
    last_deactivated_at: Option<std::time::Instant>,
    present_seq: u64,
    pointer_down: bool,
    dragging: bool,
    open_popovers: u32,
    open_modals: u32,
    deactivation_settle_ms: u64,
}

impl Default for FocusDismissController {
    fn default() -> Self {
        Self::new()
    }
}

impl FocusDismissController {
    pub const DEFAULT_SETTLE_DELAY_MS: u64 = 150;

    pub fn new() -> Self {
        Self::with_settle_ms(Self::DEFAULT_SETTLE_DELAY_MS)
    }

    pub fn with_settle_ms(deactivation_settle_ms: u64) -> Self {
        Self {
            visible: false,
            active: false,
            has_been_active_since_present: false,
            last_deactivated_at: None,
            present_seq: 0,
            pointer_down: false,
            dragging: false,
            open_popovers: 0,
            open_modals: 0,
            deactivation_settle_ms,
        }
    }

    pub fn has_been_active_since_present(&self) -> bool {
        self.has_been_active_since_present
    }

    pub fn was_recently_deactivated(&self, window: std::time::Duration) -> bool {
        self.last_deactivated_at
            .is_some_and(|ts| ts.elapsed() <= window)
    }

    pub fn is_suppressed(&self) -> bool {
        self.pointer_down || self.dragging || self.open_popovers > 0 || self.open_modals > 0
    }

    #[cfg(test)]
    pub fn is_visible(&self) -> bool {
        self.visible
    }

    #[cfg(test)]
    pub fn present_seq(&self) -> u64 {
        self.present_seq
    }

    pub fn on_present(&mut self, is_currently_active: bool) -> DismissAction {
        self.present_seq = self.present_seq.wrapping_add(1);
        self.visible = true;
        self.active = is_currently_active;
        self.has_been_active_since_present = is_currently_active;
        self.last_deactivated_at = None;
        self.pointer_down = false;
        self.dragging = false;
        self.open_popovers = 0;
        DismissAction::CancelTimer
    }

    pub fn on_hide(&mut self) -> DismissAction {
        self.present_seq = self.present_seq.wrapping_add(1);
        self.visible = false;
        self.active = false;
        self.has_been_active_since_present = false;
        self.last_deactivated_at = None;
        self.pointer_down = false;
        self.dragging = false;
        self.open_popovers = 0;
        DismissAction::CancelTimer
    }

    pub fn on_active_changed(&mut self, is_active: bool) -> DismissAction {
        self.active = is_active;
        if !self.visible {
            return DismissAction::None;
        }
        if is_active {
            self.has_been_active_since_present = true;
            self.last_deactivated_at = None;
            return DismissAction::CancelTimer;
        }
        self.last_deactivated_at = Some(std::time::Instant::now());
        if !self.has_been_active_since_present || self.is_suppressed() {
            return DismissAction::None;
        }
        DismissAction::ScheduleCheck {
            seq: self.present_seq,
            delay_ms: self.deactivation_settle_ms,
        }
    }

    pub fn on_pointer_button_event(&mut self, is_pressed: bool) -> DismissAction {
        self.pointer_down = is_pressed;
        if is_pressed {
            DismissAction::CancelTimer
        } else {
            self.schedule_if_background_deactivated()
        }
    }

    pub fn on_drag_changed(&mut self, is_dragging: bool) -> DismissAction {
        self.dragging = is_dragging;
        if is_dragging {
            DismissAction::CancelTimer
        } else {
            self.schedule_if_background_deactivated()
        }
    }

    pub fn on_popover_opened(&mut self) -> DismissAction {
        self.open_popovers = self.open_popovers.saturating_add(1);
        DismissAction::CancelTimer
    }

    pub fn on_popover_closed(&mut self) -> DismissAction {
        self.open_popovers = self.open_popovers.saturating_sub(1);
        self.schedule_if_background_deactivated()
    }

    pub fn on_modal_opened(&mut self) -> DismissAction {
        self.open_modals = self.open_modals.saturating_add(1);
        DismissAction::CancelTimer
    }

    pub fn on_modal_closed(&mut self) -> DismissAction {
        self.open_modals = self.open_modals.saturating_sub(1);
        self.schedule_if_background_deactivated()
    }

    fn schedule_if_background_deactivated(&self) -> DismissAction {
        if self.visible
            && !self.active
            && self.has_been_active_since_present
            && !self.is_suppressed()
        {
            DismissAction::ScheduleCheck {
                seq: self.present_seq,
                delay_ms: self.deactivation_settle_ms,
            }
        } else {
            DismissAction::None
        }
    }

    pub fn evaluate_dismiss_timer(
        &mut self,
        seq: u64,
        is_currently_visible: bool,
        is_currently_active: bool,
        has_visible_child_popover: bool,
    ) -> DismissAction {
        if seq != self.present_seq {
            return DismissAction::None;
        }
        self.active = is_currently_active;
        if !is_currently_visible {
            self.visible = false;
            return DismissAction::None;
        }
        if is_currently_active || self.is_suppressed() || has_visible_child_popover {
            return DismissAction::None;
        }
        self.present_seq = self.present_seq.wrapping_add(1);
        self.visible = false;
        self.active = false;
        self.has_been_active_since_present = false;
        self.pointer_down = false;
        self.dragging = false;
        self.open_popovers = 0;
        DismissAction::HideWindow
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_early_focus_loss_dismisses_without_magic_lockout() {
        let mut ctrl = FocusDismissController::new();
        assert_eq!(ctrl.on_present(true), DismissAction::CancelTimer);
        let seq = ctrl.present_seq();

        // Simulate focus lost immediately (no 1500ms or 800ms gate)
        assert_eq!(
            ctrl.on_active_changed(false),
            DismissAction::ScheduleCheck { seq, delay_ms: 150 }
        );
        assert_eq!(
            ctrl.evaluate_dismiss_timer(seq, true, false, false),
            DismissAction::HideWindow
        );
        assert!(!ctrl.is_visible());
    }

    #[test]
    fn test_right_click_popover_blocks_dismiss_until_closed() {
        let mut ctrl = FocusDismissController::new();
        assert_eq!(ctrl.on_present(true), DismissAction::CancelTimer);

        // Right-click opens context popover; parent loses active focus on Wayland
        assert_eq!(
            ctrl.on_pointer_button_event(true),
            DismissAction::CancelTimer
        );
        assert_eq!(ctrl.on_popover_opened(), DismissAction::CancelTimer);
        assert_eq!(ctrl.on_pointer_button_event(false), DismissAction::None);
        assert_eq!(ctrl.on_active_changed(false), DismissAction::None);

        let seq = ctrl.present_seq();
        assert_eq!(
            ctrl.evaluate_dismiss_timer(seq, true, false, false),
            DismissAction::None
        );

        // Case A: User clicked inside main window to close popover -> focus returns
        assert_eq!(
            ctrl.on_popover_closed(),
            DismissAction::ScheduleCheck { seq, delay_ms: 150 }
        );
        assert_eq!(ctrl.on_active_changed(true), DismissAction::CancelTimer);
        assert_eq!(
            ctrl.evaluate_dismiss_timer(seq, true, true, false),
            DismissAction::None
        );
        assert!(ctrl.is_visible());

        // Case B: User clicked another app while popover was open -> stays inactive & dismisses
        assert_eq!(ctrl.on_popover_opened(), DismissAction::CancelTimer);
        assert_eq!(ctrl.on_active_changed(false), DismissAction::None);
        let next_action = ctrl.on_popover_closed();
        assert_eq!(
            next_action,
            DismissAction::ScheduleCheck { seq, delay_ms: 150 }
        );
        assert_eq!(
            ctrl.evaluate_dismiss_timer(seq, true, false, false),
            DismissAction::HideWindow
        );
        assert!(!ctrl.is_visible());
    }

    #[test]
    fn test_child_popover_detected_at_timer_fire_blocks_dismiss() {
        let mut ctrl = FocusDismissController::new();
        ctrl.on_present(true);
        let seq = ctrl.present_seq();
        assert_eq!(
            ctrl.on_active_changed(false),
            DismissAction::ScheduleCheck { seq, delay_ms: 150 }
        );
        // E.g. SearchEntry internal GtkText right-click GtkPopoverMenu is visible
        assert_eq!(
            ctrl.evaluate_dismiss_timer(seq, true, false, true),
            DismissAction::None
        );
        assert!(ctrl.is_visible());
    }

    #[test]
    fn test_modal_suppression_prevents_dismiss() {
        let mut ctrl = FocusDismissController::new();
        ctrl.on_present(true);
        assert_eq!(ctrl.on_modal_opened(), DismissAction::CancelTimer);
        assert_eq!(ctrl.on_active_changed(false), DismissAction::None);
        let seq = ctrl.present_seq();
        assert_eq!(
            ctrl.evaluate_dismiss_timer(seq, true, false, false),
            DismissAction::None
        );
        assert_eq!(
            ctrl.on_modal_closed(),
            DismissAction::ScheduleCheck { seq, delay_ms: 150 }
        );
        assert_eq!(
            ctrl.evaluate_dismiss_timer(seq, true, false, false),
            DismissAction::HideWindow
        );
    }

    #[test]
    fn test_stale_timer_after_hide_and_reopen_is_ignored() {
        let mut ctrl = FocusDismissController::new();
        ctrl.on_present(true);
        let old_seq = ctrl.present_seq();
        assert_eq!(
            ctrl.on_active_changed(false),
            DismissAction::ScheduleCheck {
                seq: old_seq,
                delay_ms: 150
            }
        );

        assert_eq!(ctrl.on_hide(), DismissAction::CancelTimer);
        assert_eq!(ctrl.on_present(false), DismissAction::CancelTimer);
        assert!(ctrl.present_seq() > old_seq);

        // Stale timer callback from first presentation must not close reopened window
        assert_eq!(
            ctrl.evaluate_dismiss_timer(old_seq, true, false, false),
            DismissAction::None
        );
        assert!(ctrl.is_visible());
    }

    #[test]
    fn test_toggle_decision_and_shortcut_gating() {
        assert_eq!(decide_toggle_action(true, true), ToggleAction::Hide);
        assert_eq!(
            decide_toggle_action(true, false),
            ToggleAction::UnmapAndPresent
        );
        assert_eq!(decide_toggle_action(false, true), ToggleAction::Present);
        assert_eq!(decide_toggle_action(false, false), ToggleAction::Present);

        assert!(!should_intercept_unmodified_shortcut(true));
        assert!(should_intercept_unmodified_shortcut(false));
    }

    #[test]
    fn test_wayland_safe_toggle_decision_prevents_flapping() {
        // Hidden -> always Present
        assert_eq!(
            decide_toggle_action_for_window(false, false, false, false),
            ToggleAction::Present
        );
        // Visible & active -> Hide
        assert_eq!(
            decide_toggle_action_for_window(true, true, true, false),
            ToggleAction::Hide
        );
        // Visible & inactive, never became active (e.g. KDE Plasma 6 without activation token) -> Hide
        assert_eq!(
            decide_toggle_action_for_window(true, false, false, false),
            ToggleAction::Hide
        );
        // Visible & inactive, deactivated very recently (e.g. tray icon click) -> Hide
        assert_eq!(
            decide_toggle_action_for_window(true, false, true, true),
            ToggleAction::Hide
        );
        // Visible & inactive, genuinely stranded behind another window -> UnmapAndPresent
        assert_eq!(
            decide_toggle_action_for_window(true, false, true, false),
            ToggleAction::UnmapAndPresent
        );
    }
}
