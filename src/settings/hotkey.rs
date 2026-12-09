//! Multi-slot interactive hotkey capture, key validation, collision detection, and subclassed
//! Win32 button procedure (`WM_KEYDOWN`/`WM_SYSKEYDOWN`/`WM_KEYUP`/`WM_SYSCHAR`/`WM_CHAR`).

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::{InvalidateRect, RDW_ERASE, RDW_INVALIDATE, RedrawWindow};
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, SetFocus, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent, VK_APPS, VK_BACK,
    VK_CONTROL, VK_DELETE, VK_ESCAPE, VK_F4, VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_MENU,
    VK_RCONTROL, VK_RETURN, VK_RMENU, VK_RSHIFT, VK_RWIN, VK_SHIFT, VK_SLEEP, VK_SNAPSHOT,
    VK_SPACE, VK_TAB,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallWindowProcW, DLGC_WANTALLKEYS, DefWindowProcW, GWLP_USERDATA, GetDlgCtrlID, GetDlgItem,
    GetParent, GetWindowLongPtrW, WM_CHAR, WM_GETDLGCODE, WM_KEYDOWN, WM_KEYUP, WM_KILLFOCUS,
    WM_LBUTTONDOWN, WM_MOUSEMOVE, WM_SYSCHAR, WM_SYSKEYDOWN, WM_SYSKEYUP, WNDPROC,
};

use crate::config::{Config, LanguagePref, MOD_ALT, MOD_CONTROL, MOD_SHIFT, MOD_WIN, VK_F10};
use crate::settings::SettingsState;
use crate::settings::i18n::{
    HotkeyRejectReason, format_hotkey_collision, format_hotkey_reject, hotkey_capture_prompt,
    hotkey_disabled_label,
};
use crate::settings::layout::{
    IDC_HOTKEY_BTN, IDC_HOTKEY_CONFLICT, IDC_HOTKEY_MIC_MUTE_BTN, IDC_HOTKEY_PAUSE_BTN,
    IDC_HOTKEY_SHORT_CLIP_BTN,
};
use crate::settings::theme::set_text_id;
use crate::util;

/// All four configurable global hotkey slots in Settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HotkeySlot {
    Save = 0,
    MicMute = 1,
    Pause = 2,
    ShortClip = 3,
}

impl HotkeySlot {
    pub(crate) const ALL: [HotkeySlot; 4] = [
        Self::Save,
        Self::MicMute,
        Self::Pause,
        Self::ShortClip,
    ];

    #[inline]
    pub(crate) fn index(self) -> usize {
        self as usize
    }

    #[inline]
    pub(crate) fn control_id(self) -> i32 {
        match self {
            Self::Save => IDC_HOTKEY_BTN,
            Self::MicMute => IDC_HOTKEY_MIC_MUTE_BTN,
            Self::Pause => IDC_HOTKEY_PAUSE_BTN,
            Self::ShortClip => IDC_HOTKEY_SHORT_CLIP_BTN,
        }
    }

    pub(crate) fn from_control_id(id: i32) -> Option<Self> {
        match id {
            IDC_HOTKEY_BTN => Some(Self::Save),
            IDC_HOTKEY_MIC_MUTE_BTN => Some(Self::MicMute),
            IDC_HOTKEY_PAUSE_BTN => Some(Self::Pause),
            IDC_HOTKEY_SHORT_CLIP_BTN => Some(Self::ShortClip),
            _ => None,
        }
    }

    /// Primary Save hotkey cannot be disabled (Backspace/Delete resets it to `Alt+F10`);
    /// secondary hotkeys can be cleared to disabled (`vk = 0`).
    #[inline]
    pub(crate) fn is_optional(self) -> bool {
        self != Self::Save
    }
}

/// Stored `(mods, vk)` pair for one hotkey slot (`vk == 0` means disabled).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct HotkeyBinding {
    pub mods: u32,
    pub vk: u32,
}

impl HotkeyBinding {
    #[inline]
    pub(crate) fn is_disabled(self) -> bool {
        self.vk == 0
    }

    pub(crate) fn format_label(self, lang: LanguagePref) -> String {
        if self.is_disabled() {
            hotkey_disabled_label(lang).to_string()
        } else {
            util::format_hotkey(self.mods, self.vk)
        }
    }
}

/// Aggregated hotkey capture state stored inside `SettingsState`.
pub(crate) struct HotkeyState {
    pub bindings: [HotkeyBinding; 4],
    pub capturing: Option<HotkeySlot>,
    pub hovered: Option<HotkeySlot>,
    pub last_reject: Option<HotkeyRejectReason>,
    pub swallow_trailing_char: bool,
    pub swallow_trailing_syskeyup: bool,
    pub orig_proc: WNDPROC,
}

impl HotkeyState {
    pub(crate) fn from_config(cfg: &Config) -> Self {
        Self {
            bindings: [
                HotkeyBinding {
                    mods: cfg.hotkey_mods,
                    vk: cfg.hotkey_vk,
                },
                HotkeyBinding {
                    mods: cfg.hotkey_mic_mute_mods,
                    vk: cfg.hotkey_mic_mute_vk,
                },
                HotkeyBinding {
                    mods: cfg.hotkey_pause_mods,
                    vk: cfg.hotkey_pause_vk,
                },
                HotkeyBinding {
                    mods: cfg.hotkey_short_clip_mods,
                    vk: cfg.hotkey_short_clip_vk,
                },
            ],
            capturing: None,
            hovered: None,
            last_reject: None,
            swallow_trailing_char: false,
            swallow_trailing_syskeyup: false,
            orig_proc: None,
        }
    }

    pub(crate) fn load_from_config(&mut self, cfg: &Config) {
        self.bindings = [
            HotkeyBinding {
                mods: cfg.hotkey_mods,
                vk: cfg.hotkey_vk,
            },
            HotkeyBinding {
                mods: cfg.hotkey_mic_mute_mods,
                vk: cfg.hotkey_mic_mute_vk,
            },
            HotkeyBinding {
                mods: cfg.hotkey_pause_mods,
                vk: cfg.hotkey_pause_vk,
            },
            HotkeyBinding {
                mods: cfg.hotkey_short_clip_mods,
                vk: cfg.hotkey_short_clip_vk,
            },
        ];
        self.capturing = None;
        self.last_reject = None;
        self.swallow_trailing_char = false;
        self.swallow_trailing_syskeyup = false;
    }

    pub(crate) fn write_to_config(&self, cfg: &mut Config) {
        cfg.hotkey_mods = self.bindings[HotkeySlot::Save.index()].mods;
        cfg.hotkey_vk = self.bindings[HotkeySlot::Save.index()].vk;
        cfg.hotkey_mic_mute_mods = self.bindings[HotkeySlot::MicMute.index()].mods;
        cfg.hotkey_mic_mute_vk = self.bindings[HotkeySlot::MicMute.index()].vk;
        cfg.hotkey_pause_mods = self.bindings[HotkeySlot::Pause.index()].mods;
        cfg.hotkey_pause_vk = self.bindings[HotkeySlot::Pause.index()].vk;
        cfg.hotkey_short_clip_mods = self.bindings[HotkeySlot::ShortClip.index()].mods;
        cfg.hotkey_short_clip_vk = self.bindings[HotkeySlot::ShortClip.index()].vk;
    }

    #[inline]
    pub(crate) fn is_capturing(&self) -> bool {
        self.capturing.is_some()
    }

    #[inline]
    pub(crate) fn binding(&self, slot: HotkeySlot) -> HotkeyBinding {
        self.bindings[slot.index()]
    }

    pub(crate) fn is_slot_colliding(&self, slot: HotkeySlot) -> bool {
        is_slot_colliding(&self.bindings, slot)
    }

    pub(crate) fn first_collision(&self) -> Option<(HotkeySlot, HotkeySlot)> {
        find_first_collision(&self.bindings)
    }
}

/// Decision for a keystroke received while capturing a hotkey.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CaptureAction {
    Cancel,
    ResetOrClear,
    IgnoreModifierOnly,
    Reject(HotkeyRejectReason),
    Accept { mods: u32, vk: u32 },
}

/// Function keys (`F1..=F24`) and `PrintScreen` (`VK_SNAPSHOT`) are allowed bare or modified.
#[inline]
pub(crate) fn is_bare_allowed_vk(vk: u32) -> bool {
    (0x70..=0x87).contains(&vk) || vk == VK_SNAPSHOT.0 as u32
}

pub(crate) fn is_modifier_vk(vk: u32) -> bool {
    const MOD_VKS: [u32; 11] = [
        VK_SHIFT.0 as u32,
        VK_LSHIFT.0 as u32,
        VK_RSHIFT.0 as u32,
        VK_CONTROL.0 as u32,
        VK_LCONTROL.0 as u32,
        VK_RCONTROL.0 as u32,
        VK_MENU.0 as u32,
        VK_LMENU.0 as u32,
        VK_RMENU.0 as u32,
        VK_LWIN.0 as u32,
        VK_RWIN.0 as u32,
    ];
    MOD_VKS.contains(&vk)
}

/// Pure keystroke classifier for interactive hotkey capture.
pub(crate) fn classify_capture_key(_slot: HotkeySlot, mods: u32, vk: u32) -> CaptureAction {
    if is_modifier_vk(vk) {
        return CaptureAction::IgnoreModifierOnly;
    }

    // Bare Escape cancels capture cleanly; modified Escape (Ctrl+Esc / Alt+Esc) is a reserved OS shortcut.
    if vk == VK_ESCAPE.0 as u32 {
        return if mods == 0 {
            CaptureAction::Cancel
        } else {
            CaptureAction::Reject(HotkeyRejectReason::ReservedSystemKey)
        };
    }

    // Bare Backspace or Delete clears optional hotkeys to disabled (`vk = 0`) and resets Save to `Alt+F10`.
    if mods == 0 && (vk == VK_BACK.0 as u32 || vk == VK_DELETE.0 as u32) {
        return CaptureAction::ResetOrClear;
    }

    // Block system and dialog-navigation keys (`Tab`, `Enter`, `Space`, `Alt+Tab`, `Alt+F4`,
    // `Ctrl+Alt+Del`, context menu, sleep).
    if vk == VK_TAB.0 as u32
        || vk == VK_RETURN.0 as u32
        || vk == VK_SPACE.0 as u32
        || vk == VK_APPS.0 as u32
        || vk == VK_SLEEP.0 as u32
        || (vk == VK_F4.0 as u32 && (mods & MOD_ALT) != 0)
        || (vk == VK_DELETE.0 as u32
            && (mods & (MOD_CONTROL | MOD_ALT)) == (MOD_CONTROL | MOD_ALT))
    {
        return CaptureAction::Reject(HotkeyRejectReason::ReservedSystemKey);
    }

    // Require at least one modifier for non-function keys (`F1..=F24` and `PrintScreen` allowed bare).
    if mods == 0 && !is_bare_allowed_vk(vk) {
        return CaptureAction::Reject(HotkeyRejectReason::ModifierRequired);
    }

    CaptureAction::Accept { mods, vk }
}

/// Return the first pair of active (non-disabled) hotkey slots sharing the same `(mods, vk)`.
pub(crate) fn find_first_collision(
    bindings: &[HotkeyBinding; 4],
) -> Option<(HotkeySlot, HotkeySlot)> {
    for (i, &a) in bindings.iter().enumerate() {
        if a.is_disabled() {
            continue;
        }
        for (j, &b) in bindings.iter().enumerate().skip(i + 1) {
            if !b.is_disabled() && a == b {
                return Some((HotkeySlot::ALL[i], HotkeySlot::ALL[j]));
            }
        }
    }
    None
}

/// Return `true` when `slot` is active and collides with at least one other active hotkey slot.
pub(crate) fn is_slot_colliding(bindings: &[HotkeyBinding; 4], slot: HotkeySlot) -> bool {
    let target = bindings[slot.index()];
    if target.is_disabled() {
        return false;
    }
    HotkeySlot::ALL
        .iter()
        .any(|&other| other != slot && bindings[other.index()] == target)
}

unsafe fn current_modifiers() -> u32 {
    let mut mods = 0u32;
    unsafe {
        if (GetKeyState(VK_CONTROL.0 as i32) as u16 & 0x8000) != 0 {
            mods |= MOD_CONTROL;
        }
        if (GetKeyState(VK_MENU.0 as i32) as u16 & 0x8000) != 0 {
            mods |= MOD_ALT;
        }
        if (GetKeyState(VK_SHIFT.0 as i32) as u16 & 0x8000) != 0 {
            mods |= MOD_SHIFT;
        }
        if (GetKeyState(VK_LWIN.0 as i32) as u16 & 0x8000) != 0
            || (GetKeyState(VK_RWIN.0 as i32) as u16 & 0x8000) != 0
        {
            mods |= MOD_WIN;
        }
    }
    mods
}

/// Toggle capture mode for `slot` when its button is clicked.
pub(crate) unsafe fn toggle_capture(parent: HWND, st: &mut SettingsState, slot: HotkeySlot) {
    let entering = st.hotkeys.capturing != Some(slot);
    st.hotkeys.capturing = if entering { Some(slot) } else { None };
    st.hotkeys.last_reject = None;
    st.hotkeys.swallow_trailing_char = false;
    st.hotkeys.swallow_trailing_syskeyup = false;

    unsafe {
        refresh_hotkey_ui(parent, st);
        if entering && let Ok(btn) = GetDlgItem(Some(parent), slot.control_id()) {
            let _ = SetFocus(Some(btn));
        }
    }
}

/// Cancel any active capture (for example when switching away from the Clips tab).
pub(crate) unsafe fn cancel_capture(parent: HWND, st: &mut SettingsState) {
    if st.hotkeys.capturing.is_some() || st.hotkeys.last_reject.is_some() {
        st.hotkeys.capturing = None;
        st.hotkeys.last_reject = None;
        st.hotkeys.swallow_trailing_char = false;
        st.hotkeys.swallow_trailing_syskeyup = false;
        unsafe {
            refresh_hotkey_ui(parent, st);
        }
    }
}

/// Synchronize all 4 hotkey button texts, repaint their owner-drawn borders, and update the
/// inline warning static (`IDC_HOTKEY_CONFLICT`) for collisions or capture rejections.
pub(crate) unsafe fn refresh_hotkey_ui(parent: HWND, st: &SettingsState) {
    let lang = st.lang;
    unsafe {
        for slot in HotkeySlot::ALL {
            let text = if st.hotkeys.capturing == Some(slot) {
                hotkey_capture_prompt(slot, lang).to_string()
            } else {
                st.hotkeys.binding(slot).format_label(lang)
            };
            set_text_id(parent, slot.control_id(), &text);
            if let Ok(btn) = GetDlgItem(Some(parent), slot.control_id()) {
                let _ = InvalidateRect(Some(btn), None, false);
            }
        }

        let notice = if let Some(reason) = st.hotkeys.last_reject {
            format_hotkey_reject(reason, lang).to_string()
        } else if let Some((a, b)) = st.hotkeys.first_collision() {
            let lbl = st.hotkeys.binding(a).format_label(lang);
            format_hotkey_collision(a, b, &lbl, lang)
        } else {
            String::new()
        };
        set_text_id(parent, IDC_HOTKEY_CONFLICT, &notice);
        if let Ok(lbl) = GetDlgItem(Some(parent), IDC_HOTKEY_CONFLICT) {
            let _ = RedrawWindow(Some(lbl), None, None, RDW_INVALIDATE | RDW_ERASE);
        }
    }
}

unsafe fn apply_capture_key(
    parent: HWND,
    st: &mut SettingsState,
    slot: HotkeySlot,
    mods: u32,
    vk: u32,
    is_syskey: bool,
) {
    match classify_capture_key(slot, mods, vk) {
        CaptureAction::IgnoreModifierOnly => {}
        CaptureAction::Cancel => {
            st.hotkeys.capturing = None;
            st.hotkeys.last_reject = None;
            st.hotkeys.swallow_trailing_char = true;
            st.hotkeys.swallow_trailing_syskeyup = is_syskey;
            unsafe {
                refresh_hotkey_ui(parent, st);
            }
        }
        CaptureAction::ResetOrClear => {
            st.hotkeys.bindings[slot.index()] = if slot.is_optional() {
                HotkeyBinding { mods: 0, vk: 0 }
            } else {
                HotkeyBinding {
                    mods: MOD_ALT,
                    vk: VK_F10,
                }
            };
            st.hotkeys.capturing = None;
            st.hotkeys.last_reject = None;
            st.hotkeys.swallow_trailing_char = true;
            st.hotkeys.swallow_trailing_syskeyup = is_syskey;
            unsafe {
                refresh_hotkey_ui(parent, st);
            }
        }
        CaptureAction::Reject(reason) => {
            st.hotkeys.last_reject = Some(reason);
            unsafe {
                refresh_hotkey_ui(parent, st);
            }
        }
        CaptureAction::Accept { mods, vk } => {
            st.hotkeys.bindings[slot.index()] = HotkeyBinding { mods, vk };
            st.hotkeys.capturing = None;
            st.hotkeys.last_reject = None;
            st.hotkeys.swallow_trailing_char = true;
            st.hotkeys.swallow_trailing_syskeyup = is_syskey;
            unsafe {
                refresh_hotkey_ui(parent, st);
            }
        }
    }
}

/// Subclassed window proc shared by all four owner-drawn hotkey capture buttons.
pub(crate) unsafe extern "system" fn hotkey_btn_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        let Ok(parent) = GetParent(hwnd) else {
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        };
        let ptr = GetWindowLongPtrW(parent, GWLP_USERDATA) as *mut SettingsState;
        let Some(st) = ptr.as_mut() else {
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        };
        let orig = st.hotkeys.orig_proc;
        let slot = HotkeySlot::from_control_id(GetDlgCtrlID(hwnd));

        // Hover tracking for crisp visual feedback on the owner-drawn hotkey buttons.
        if msg == WM_MOUSEMOVE {
            if let Some(s) = slot
                && st.hotkeys.hovered != Some(s)
            {
                st.hotkeys.hovered = Some(s);
                let mut tme = TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                let _ = TrackMouseEvent(&mut tme);
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
        } else if msg == WM_MOUSELEAVE
            && let Some(s) = slot
            && st.hotkeys.hovered == Some(s)
        {
            st.hotkeys.hovered = None;
            let _ = InvalidateRect(Some(hwnd), None, false);
        }

        if let Some(active_slot) = st.hotkeys.capturing
            && Some(active_slot) == slot
        {
            match msg {
                WM_GETDLGCODE => return LRESULT(DLGC_WANTALLKEYS as isize),
                // Swallow WM_CHAR / WM_SYSCHAR during capture so Alt+<key> never triggers the
                // Windows menu beep.
                WM_CHAR | WM_SYSCHAR => return LRESULT(0),
                WM_KEYDOWN | WM_SYSKEYDOWN => {
                    let vk = wparam.0 as u32;
                    let mods = current_modifiers();
                    apply_capture_key(parent, st, active_slot, mods, vk, msg == WM_SYSKEYDOWN);
                    return LRESULT(0);
                }
                WM_KEYUP | WM_SYSKEYUP => {
                    let vk = wparam.0 as u32;
                    // Windows frequently delivers PrintScreen (`VK_SNAPSHOT`) only on key-up.
                    if vk == VK_SNAPSHOT.0 as u32 {
                        let mods = current_modifiers();
                        apply_capture_key(parent, st, active_slot, mods, vk, msg == WM_SYSKEYUP);
                    }
                    return LRESULT(0);
                }
                WM_KILLFOCUS => {
                    st.hotkeys.capturing = None;
                    st.hotkeys.last_reject = None;
                    st.hotkeys.swallow_trailing_char = false;
                    st.hotkeys.swallow_trailing_syskeyup = false;
                    refresh_hotkey_ui(parent, st);
                }
                _ => {}
            }
        } else {
            // Swallow the trailing WM_CHAR / WM_SYSCHAR / WM_SYSKEYUP queued by TranslateMessage
            // for the keystroke that just completed capture so Alt+<key> never beeps or opens
            // the window system menu.
            match msg {
                WM_CHAR | WM_SYSCHAR if st.hotkeys.swallow_trailing_char => {
                    st.hotkeys.swallow_trailing_char = false;
                    return LRESULT(0);
                }
                WM_SYSKEYUP if st.hotkeys.swallow_trailing_syskeyup => {
                    st.hotkeys.swallow_trailing_syskeyup = false;
                    return LRESULT(0);
                }
                WM_KEYDOWN | WM_SYSKEYDOWN | WM_LBUTTONDOWN | WM_KILLFOCUS => {
                    st.hotkeys.swallow_trailing_char = false;
                    st.hotkeys.swallow_trailing_syskeyup = false;
                }
                _ => {}
            }
        }

        CallWindowProcW(orig, hwnd, msg, wparam, lparam)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_blocks_system_keys_and_bare_non_function_keys() {
        assert_eq!(
            classify_capture_key(HotkeySlot::Save, 0, VK_ESCAPE.0 as u32),
            CaptureAction::Cancel
        );
        assert_eq!(
            classify_capture_key(HotkeySlot::Save, MOD_CONTROL, VK_ESCAPE.0 as u32),
            CaptureAction::Reject(HotkeyRejectReason::ReservedSystemKey)
        );
        assert_eq!(
            classify_capture_key(HotkeySlot::MicMute, 0, VK_BACK.0 as u32),
            CaptureAction::ResetOrClear
        );
        assert_eq!(
            classify_capture_key(HotkeySlot::Pause, 0, VK_DELETE.0 as u32),
            CaptureAction::ResetOrClear
        );
        assert_eq!(
            classify_capture_key(HotkeySlot::Save, 0, VK_TAB.0 as u32),
            CaptureAction::Reject(HotkeyRejectReason::ReservedSystemKey)
        );
        assert_eq!(
            classify_capture_key(HotkeySlot::Save, MOD_ALT, VK_TAB.0 as u32),
            CaptureAction::Reject(HotkeyRejectReason::ReservedSystemKey)
        );
        assert_eq!(
            classify_capture_key(HotkeySlot::Save, MOD_ALT, VK_F4.0 as u32),
            CaptureAction::Reject(HotkeyRejectReason::ReservedSystemKey)
        );
        assert_eq!(
            classify_capture_key(HotkeySlot::Save, 0, VK_RETURN.0 as u32),
            CaptureAction::Reject(HotkeyRejectReason::ReservedSystemKey)
        );
        assert_eq!(
            classify_capture_key(HotkeySlot::Save, 0, VK_SPACE.0 as u32),
            CaptureAction::Reject(HotkeyRejectReason::ReservedSystemKey)
        );
        // Bare 'A' requires a modifier; Ctrl+A is accepted.
        assert_eq!(
            classify_capture_key(HotkeySlot::Save, 0, 0x41),
            CaptureAction::Reject(HotkeyRejectReason::ModifierRequired)
        );
        assert_eq!(
            classify_capture_key(HotkeySlot::Save, MOD_CONTROL, 0x41),
            CaptureAction::Accept {
                mods: MOD_CONTROL,
                vk: 0x41
            }
        );
        // Bare F10 and PrintScreen are allowed.
        assert_eq!(
            classify_capture_key(HotkeySlot::Save, 0, VK_F10),
            CaptureAction::Accept { mods: 0, vk: VK_F10 }
        );
        assert_eq!(
            classify_capture_key(HotkeySlot::ShortClip, 0, VK_SNAPSHOT.0 as u32),
            CaptureAction::Accept {
                mods: 0,
                vk: VK_SNAPSHOT.0 as u32
            }
        );
    }

    #[test]
    fn collision_detection_ignores_disabled_slots() {
        let bindings = [
            HotkeyBinding {
                mods: MOD_ALT,
                vk: VK_F10,
            },
            HotkeyBinding { mods: 0, vk: 0 },
            HotkeyBinding { mods: 0, vk: 0 },
            HotkeyBinding {
                mods: MOD_ALT,
                vk: VK_F10,
            },
        ];
        assert_eq!(
            find_first_collision(&bindings),
            Some((HotkeySlot::Save, HotkeySlot::ShortClip))
        );
        assert!(is_slot_colliding(&bindings, HotkeySlot::Save));
        assert!(is_slot_colliding(&bindings, HotkeySlot::ShortClip));
        assert!(!is_slot_colliding(&bindings, HotkeySlot::MicMute));
        assert!(!is_slot_colliding(&bindings, HotkeySlot::Pause));
    }
}
