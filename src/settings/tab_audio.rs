//! Tab 1 (Audio): system loopback, microphone input, volume, noise gate, 80 Hz high-pass filter,
//! Auto-Ducking (`cfg.mic_auto_ducking`), separate audio tracks, and the 20 Hz real-time VU meter.

use std::ffi::c_void;
use std::sync::atomic::Ordering;

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, EndPaint, InvalidateRect, PAINTSTRUCT, RDW_ERASE, RDW_INVALIDATE, RedrawWindow,
};
use windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, GWLP_USERDATA, GetClientRect, GetDlgItem, GetParent,
    GetWindowLongPtrW, HMENU, WINDOW_EX_STYLE, WM_ERASEBKGND, WM_PAINT, WS_CHILD, WS_VISIBLE,
};
use windows::core::PCWSTR;

use crate::config::{Config, LanguagePref};
use crate::settings::i18n::is_fr;
use crate::settings::layout::{
    COMBO_DROP_H, CONTENT_W, CTRL_W, CTRL_X, IDC_LBL_MIC_DEVICE, IDC_LBL_MIC_GATE, IDC_LBL_MIC_VOL,
    IDC_LBL_SYS_DEVICE, IDC_LBL_VU_METER, IDC_MIC_AUDIO, IDC_MIC_AUTO_DUCKING, IDC_MIC_DEVICE,
    IDC_MIC_GATE, IDC_MIC_HIGHPASS, IDC_MIC_MUTED, IDC_MIC_VOL, IDC_SEPARATE_TRACKS, IDC_SYS_AUDIO,
    IDC_SYS_DEVICE, IDC_VU_HINT, IDC_VU_METER, LABEL_W, LayoutBuilder, PAD_X,
};
use crate::settings::theme::{
    self, combo_add, combo_get_sel, combo_set_sel_id, get_check, rebuild_combo, set_check_id,
    set_text_id,
};
use crate::settings::{SettingsState, VU_METER_CLASS};

pub(crate) unsafe fn build_controls(b: &mut LayoutBuilder<'_>) {
    let mut ay = 96;

    unsafe {
        b.checkbox("", PAD_X, ay, CONTENT_W, 22, IDC_SYS_AUDIO, true);
        ay += 26;

        b.static_lbl("", PAD_X, ay + 3, LABEL_W, 20, IDC_LBL_SYS_DEVICE, false);
        b.combo(CTRL_X, ay, CTRL_W, COMBO_DROP_H, IDC_SYS_DEVICE);
        ay += 32;

        b.checkbox("", PAD_X, ay, CONTENT_W, 22, IDC_MIC_AUDIO, true);
        ay += 26;

        b.static_lbl("", PAD_X, ay + 3, LABEL_W, 20, IDC_LBL_MIC_DEVICE, false);
        b.combo(CTRL_X, ay, CTRL_W, COMBO_DROP_H, IDC_MIC_DEVICE);
        ay += 28;

        b.static_lbl("", PAD_X, ay + 3, LABEL_W, 20, IDC_LBL_MIC_VOL, false);
        b.combo(CTRL_X, ay, CTRL_W, COMBO_DROP_H, IDC_MIC_VOL);
        ay += 28;

        b.static_lbl("", PAD_X, ay + 3, LABEL_W, 20, IDC_LBL_MIC_GATE, false);
        b.combo(CTRL_X, ay, CTRL_W, COMBO_DROP_H, IDC_MIC_GATE);
        ay += 28;

        b.checkbox("", PAD_X, ay, CONTENT_W, 22, IDC_MIC_HIGHPASS, false);
        ay += 24;

        b.checkbox("", PAD_X, ay, CONTENT_W, 22, IDC_MIC_AUTO_DUCKING, false);
        ay += 24;

        b.checkbox("", PAD_X, ay, CONTENT_W, 22, IDC_MIC_MUTED, false);
        ay += 24;

        b.checkbox("", PAD_X, ay, CONTENT_W, 22, IDC_SEPARATE_TRACKS, false);
        ay += 34;

        b.static_lbl("", PAD_X, ay, CONTENT_W, 20, IDC_LBL_VU_METER, true);
        ay += 24;

        b.record_rect(IDC_VU_METER, PAD_X, ay, CONTENT_W, 24);
        let _ = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            VU_METER_CLASS,
            PCWSTR::null(),
            WS_CHILD | WS_VISIBLE,
            b.scale(PAD_X),
            b.scale(ay),
            b.scale(CONTENT_W),
            b.scale(24),
            Some(b.hwnd),
            Some(HMENU(IDC_VU_METER as isize as *mut c_void)),
            Some(b.hinst),
            None,
        );
        ay += 30;

        b.static_lbl("", PAD_X, ay, CONTENT_W, 48, IDC_VU_HINT, false);
    }
}

pub(crate) unsafe fn localize(
    hwnd: HWND,
    st: &SettingsState,
    lang: LanguagePref,
    preserve_sel: bool,
) {
    let fr = is_fr(lang);
    unsafe {
        set_text_id(
            hwnd,
            IDC_SYS_AUDIO,
            if fr {
                "Enregistrer l'audio système"
            } else {
                "Record system audio"
            },
        );
        set_text_id(
            hwnd,
            IDC_LBL_SYS_DEVICE,
            if fr {
                "Périphérique de sortie"
            } else {
                "Output device"
            },
        );
        set_text_id(
            hwnd,
            IDC_MIC_AUDIO,
            if fr {
                "Enregistrer le microphone"
            } else {
                "Record microphone"
            },
        );
        set_text_id(
            hwnd,
            IDC_LBL_MIC_DEVICE,
            if fr {
                "Périphérique d'entrée"
            } else {
                "Input device"
            },
        );
        set_text_id(
            hwnd,
            IDC_LBL_MIC_VOL,
            if fr { "Volume micro" } else { "Mic volume" },
        );
        set_text_id(hwnd, IDC_LBL_MIC_GATE, "Noise Gate");
        set_text_id(
            hwnd,
            IDC_MIC_HIGHPASS,
            if fr {
                "Filtre passe-haut 80 Hz (coupe grondements)"
            } else {
                "80 Hz high-pass filter (cuts desk/fan rumble)"
            },
        );
        set_text_id(
            hwnd,
            IDC_MIC_AUTO_DUCKING,
            if fr {
                "Atténuer le son système quand je parle (Auto-Ducking)"
            } else {
                "Duck system audio when speaking (Auto-Ducking)"
            },
        );
        set_text_id(
            hwnd,
            IDC_MIC_MUTED,
            if fr {
                "Mute micro dans les clips"
            } else {
                "Mute mic in clips"
            },
        );
        set_text_id(
            hwnd,
            IDC_SEPARATE_TRACKS,
            if fr {
                "Pistes audio séparées (Mix / Système / Micro)"
            } else {
                "Separate audio tracks (Mix / System / Mic)"
            },
        );
        set_text_id(
            hwnd,
            IDC_LBL_VU_METER,
            if fr {
                "Vumètre micro en temps réel"
            } else {
                "Live microphone level"
            },
        );
        set_text_id(
            hwnd,
            IDC_VU_HINT,
            if fr {
                "Affiche le niveau micro capturé en direct (ligne verticale = seuil du Noise Gate)."
            } else {
                "Shows live captured microphone level (vertical marker = Noise Gate threshold)."
            },
        );

        rebuild_combo(hwnd, IDC_SYS_DEVICE, preserve_sel, |cb| {
            combo_add(cb, if fr { "Par défaut" } else { "Default" });
            for dev in &st.output_devices {
                combo_add(cb, &dev.name);
            }
        });

        rebuild_combo(hwnd, IDC_MIC_DEVICE, preserve_sel, |cb| {
            combo_add(cb, if fr { "Par défaut" } else { "Default" });
            for dev in &st.input_devices {
                combo_add(cb, &dev.name);
            }
        });

        rebuild_combo(hwnd, IDC_MIC_VOL, preserve_sel, |cb| {
            for &v in &st.mic_vol_values {
                combo_add(cb, &format!("{v}%"));
            }
        });

        rebuild_combo(hwnd, IDC_MIC_GATE, preserve_sel, |cb| {
            for &db in &st.mic_gate_values {
                let label = if db <= -60 {
                    if fr {
                        "Désactivé".to_string()
                    } else {
                        "Off".to_string()
                    }
                } else {
                    format!("{db} dB")
                };
                combo_add(cb, &label);
            }
        });
    }
}

pub(crate) unsafe fn apply_config(hwnd: HWND, st: &mut SettingsState, cfg: &Config) {
    unsafe {
        set_check_id(hwnd, IDC_SYS_AUDIO, cfg.record_system_audio);
        let sys_sel = if cfg.system_audio_device.is_empty() {
            0
        } else {
            st.output_devices
                .iter()
                .position(|d| d.id == cfg.system_audio_device)
                .map(|i| i + 1)
                .unwrap_or(0)
        };
        combo_set_sel_id(hwnd, IDC_SYS_DEVICE, sys_sel);

        set_check_id(hwnd, IDC_MIC_AUDIO, cfg.record_mic);
        let mic_sel = if cfg.mic_device.is_empty() {
            0
        } else {
            st.input_devices
                .iter()
                .position(|d| d.id == cfg.mic_device)
                .map(|i| i + 1)
                .unwrap_or(0)
        };
        combo_set_sel_id(hwnd, IDC_MIC_DEVICE, mic_sel);

        let vol_sel = st
            .mic_vol_values
            .iter()
            .position(|&v| v == cfg.mic_volume)
            .unwrap_or(0);
        combo_set_sel_id(hwnd, IDC_MIC_VOL, vol_sel);

        let clamped_gate = cfg.mic_noise_gate_db.clamp(-60, -20);
        let gate_sel = st
            .mic_gate_values
            .iter()
            .position(|&v| v == clamped_gate)
            .unwrap_or(0);
        combo_set_sel_id(hwnd, IDC_MIC_GATE, gate_sel);
        st.selected_gate_db = st.mic_gate_values.get(gate_sel).copied().unwrap_or(-60);

        set_check_id(hwnd, IDC_MIC_HIGHPASS, cfg.mic_highpass);
        set_check_id(hwnd, IDC_MIC_AUTO_DUCKING, cfg.mic_auto_ducking);
        set_check_id(hwnd, IDC_MIC_MUTED, cfg.mic_muted);
        set_check_id(hwnd, IDC_SEPARATE_TRACKS, cfg.separate_audio_tracks);
    }
}

pub(crate) unsafe fn collect_config(hwnd: HWND, st: &SettingsState, cfg: &mut Config) {
    unsafe {
        cfg.record_system_audio = get_check(hwnd, IDC_SYS_AUDIO);
        let sys_sel = combo_get_sel(hwnd, IDC_SYS_DEVICE);
        cfg.system_audio_device = if sys_sel == 0 {
            String::new()
        } else {
            st.output_devices
                .get(sys_sel - 1)
                .map(|d| d.id.clone())
                .unwrap_or_default()
        };

        cfg.record_mic = get_check(hwnd, IDC_MIC_AUDIO);
        let mic_sel = combo_get_sel(hwnd, IDC_MIC_DEVICE);
        cfg.mic_device = if mic_sel == 0 {
            String::new()
        } else {
            st.input_devices
                .get(mic_sel - 1)
                .map(|d| d.id.clone())
                .unwrap_or_default()
        };

        if let Some(&vol) = st.mic_vol_values.get(combo_get_sel(hwnd, IDC_MIC_VOL)) {
            cfg.mic_volume = vol;
        }
        if let Some(&gate_db) = st.mic_gate_values.get(combo_get_sel(hwnd, IDC_MIC_GATE)) {
            cfg.mic_noise_gate_db = gate_db;
        }
        cfg.mic_highpass = get_check(hwnd, IDC_MIC_HIGHPASS);
        cfg.mic_auto_ducking = get_check(hwnd, IDC_MIC_AUTO_DUCKING);
        cfg.mic_muted = get_check(hwnd, IDC_MIC_MUTED);
        cfg.separate_audio_tracks = get_check(hwnd, IDC_SEPARATE_TRACKS);
    }
}

/// Enable/disable dependent Audio controls and immediately repaint their labels/checkboxes so
/// `WM_CTLCOLORSTATIC` dims disabled labels cleanly in both Dark and Light mode.
pub(crate) unsafe fn sync_audio_enabled(hwnd: HWND) {
    unsafe {
        let sys_on = get_check(hwnd, IDC_SYS_AUDIO);
        let mic_on = get_check(hwnd, IDC_MIC_AUDIO);

        if let Ok(h) = GetDlgItem(Some(hwnd), IDC_SYS_DEVICE) {
            let _ = EnableWindow(h, sys_on);
        }
        if let Ok(h) = GetDlgItem(Some(hwnd), IDC_MIC_DEVICE) {
            let _ = EnableWindow(h, mic_on);
        }
        if let Ok(h) = GetDlgItem(Some(hwnd), IDC_MIC_VOL) {
            let _ = EnableWindow(h, mic_on);
        }
        if let Ok(h) = GetDlgItem(Some(hwnd), IDC_MIC_GATE) {
            let _ = EnableWindow(h, mic_on);
        }
        if let Ok(h) = GetDlgItem(Some(hwnd), IDC_MIC_HIGHPASS) {
            let _ = EnableWindow(h, mic_on);
        }
        if let Ok(h) = GetDlgItem(Some(hwnd), IDC_MIC_AUTO_DUCKING) {
            let _ = EnableWindow(h, sys_on && mic_on);
        }
        if let Ok(h) = GetDlgItem(Some(hwnd), IDC_MIC_MUTED) {
            let _ = EnableWindow(h, mic_on);
        }
        if let Ok(h) = GetDlgItem(Some(hwnd), IDC_SEPARATE_TRACKS) {
            let _ = EnableWindow(h, sys_on || mic_on);
        }

        for id in [
            IDC_LBL_SYS_DEVICE,
            IDC_LBL_MIC_DEVICE,
            IDC_LBL_MIC_VOL,
            IDC_LBL_MIC_GATE,
            IDC_MIC_HIGHPASS,
            IDC_MIC_AUTO_DUCKING,
            IDC_MIC_MUTED,
            IDC_SEPARATE_TRACKS,
        ] {
            if let Ok(ctrl) = GetDlgItem(Some(hwnd), id) {
                let _ = RedrawWindow(Some(ctrl), None, None, RDW_INVALIDATE | RDW_ERASE);
            }
        }
        if let Ok(vu) = GetDlgItem(Some(hwnd), IDC_VU_METER) {
            let _ = InvalidateRect(Some(vu), None, false);
        }
    }
}

/// Update real-time VU meter ballistics (called at 20 Hz while Tab 1 is active).
pub(crate) unsafe fn tick_vu_meter(hwnd: HWND, st: &mut SettingsState) {
    unsafe {
        let mic_enabled = get_check(hwnd, IDC_MIC_AUDIO) && !get_check(hwnd, IDC_MIC_MUTED);
        let raw = if mic_enabled {
            f32::from_bits(st.mic_level.load(Ordering::Relaxed)).clamp(0.0, 1.0)
        } else {
            0.0
        };
        // Fast attack, smooth decay for pleasant real-time VU ballistics.
        st.vu_smoothed = if raw >= st.vu_smoothed {
            st.vu_smoothed * 0.35 + raw * 0.65
        } else {
            st.vu_smoothed * 0.78 + raw * 0.22
        };
        if st.vu_smoothed < 0.002 {
            st.vu_smoothed = 0.0;
        }
        if let Ok(vu) = GetDlgItem(Some(hwnd), IDC_VU_METER) {
            let _ = InvalidateRect(Some(vu), None, false);
        }
    }
}

/// Custom-painted real-time microphone VU meter child window (`altf10.VuMeter`).
pub(crate) unsafe extern "system" fn vu_meter_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        match msg {
            WM_ERASEBKGND => return LRESULT(1),
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let hdc = BeginPaint(hwnd, &mut ps);
                let mut rc = RECT::default();
                let _ = GetClientRect(hwnd, &mut rc);

                if let Ok(parent) = GetParent(hwnd) {
                    let ptr = GetWindowLongPtrW(parent, GWLP_USERDATA) as *const SettingsState;
                    if let Some(st) = ptr.as_ref() {
                        theme::draw_vu_meter(
                            hdc,
                            &rc,
                            &st.theme,
                            st.vu_smoothed,
                            st.selected_gate_db,
                        );
                    }
                }

                let _ = EndPaint(hwnd, &ps);
                return LRESULT(0);
            }
            _ => {}
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }
}
