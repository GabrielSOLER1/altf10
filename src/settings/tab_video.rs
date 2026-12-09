//! Tab 0 (Video): monitor, resolution (including 4K / 2160p), FPS, codec, rate control,
//! bitrate / CQP quality level, encoding quality preset, GOP, capture backend, checkboxes,
//! and live peak RAM estimate.

use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Gdi::{RDW_ERASE, RDW_INVALIDATE, RedrawWindow};
use windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
use windows::Win32::UI::WindowsAndMessaging::GetDlgItem;

use crate::config::{
    CaptureBackendPref, Config, LanguagePref, QualityPreset, RateControlMode, VideoCodecPref,
};
use crate::settings::SettingsState;
use crate::settings::i18n::is_fr;
use crate::settings::layout::{
    COMBO_DROP_H, CONTENT_W, CTRL_W, CTRL_X, IDC_BACKEND, IDC_BITRATE, IDC_CODEC, IDC_CURSOR,
    IDC_FPS, IDC_GOP, IDC_IDLE_SKIP, IDC_KEEP_STRETCHED, IDC_LBL_BACKEND, IDC_LBL_BITRATE,
    IDC_LBL_CODEC, IDC_LBL_FPS, IDC_LBL_GOP, IDC_LBL_MONITOR, IDC_LBL_QUALITY_LEVEL,
    IDC_LBL_QUALITY_PRESET, IDC_LBL_RATE_CONTROL, IDC_LBL_RESOLUTION, IDC_MONITOR,
    IDC_QUALITY_LEVEL, IDC_QUALITY_PRESET, IDC_RAM_EST, IDC_RATE_CONTROL, IDC_RESOLUTION,
    IDC_TEN_BIT, LABEL_W, LayoutBuilder, PAD_X, ROW_H,
};
use crate::settings::theme::{
    combo_add, combo_get_sel, combo_set_sel_id, get_check, rebuild_combo, set_check_id, set_text_id,
};

pub(crate) unsafe fn build_controls(b: &mut LayoutBuilder<'_>) {
    let mut y = 94;

    unsafe {
        b.static_lbl("", PAD_X, y + 3, LABEL_W, 20, IDC_LBL_MONITOR, false);
        b.combo(CTRL_X, y, CTRL_W, COMBO_DROP_H, IDC_MONITOR);
        y += ROW_H;

        b.static_lbl("", PAD_X, y + 3, LABEL_W, 20, IDC_LBL_RESOLUTION, false);
        b.combo(CTRL_X, y, CTRL_W, COMBO_DROP_H, IDC_RESOLUTION);
        y += ROW_H;

        b.static_lbl("", PAD_X, y + 3, LABEL_W, 20, IDC_LBL_FPS, false);
        b.combo(CTRL_X, y, CTRL_W, COMBO_DROP_H, IDC_FPS);
        y += ROW_H;

        b.static_lbl("", PAD_X, y + 3, LABEL_W, 20, IDC_LBL_CODEC, false);
        b.combo(CTRL_X, y, CTRL_W, COMBO_DROP_H, IDC_CODEC);
        y += ROW_H;

        b.static_lbl("", PAD_X, y + 3, LABEL_W, 20, IDC_LBL_RATE_CONTROL, false);
        b.combo(CTRL_X, y, CTRL_W, COMBO_DROP_H, IDC_RATE_CONTROL);
        y += ROW_H;

        b.static_lbl("", PAD_X, y + 3, LABEL_W, 20, IDC_LBL_BITRATE, false);
        b.combo(CTRL_X, y, CTRL_W, COMBO_DROP_H, IDC_BITRATE);
        y += ROW_H;

        b.static_lbl("", PAD_X, y + 3, LABEL_W, 20, IDC_LBL_QUALITY_LEVEL, false);
        b.combo(CTRL_X, y, CTRL_W, COMBO_DROP_H, IDC_QUALITY_LEVEL);
        y += ROW_H;

        b.static_lbl("", PAD_X, y + 3, LABEL_W, 20, IDC_LBL_QUALITY_PRESET, false);
        b.combo(CTRL_X, y, CTRL_W, COMBO_DROP_H, IDC_QUALITY_PRESET);
        y += ROW_H;

        b.static_lbl("", PAD_X, y + 3, LABEL_W, 20, IDC_LBL_GOP, false);
        b.combo(CTRL_X, y, CTRL_W, COMBO_DROP_H, IDC_GOP);
        y += ROW_H;

        b.static_lbl("", PAD_X, y + 3, LABEL_W, 20, IDC_LBL_BACKEND, false);
        b.combo(CTRL_X, y, CTRL_W, COMBO_DROP_H, IDC_BACKEND);
        y += ROW_H + 4;

        b.checkbox("", PAD_X, y, CONTENT_W, 20, IDC_TEN_BIT, false);
        y += 22;

        b.checkbox("", PAD_X, y, CONTENT_W, 20, IDC_KEEP_STRETCHED, false);
        y += 22;

        b.checkbox("", PAD_X, y, 234, 20, IDC_CURSOR, false);
        b.checkbox("", PAD_X + 244, y, CONTENT_W - 244, 20, IDC_IDLE_SKIP, false);
        y += 26;

        // Generous 52 px height so 2-3 wrapped lines never clip at any DPI or locale.
        b.static_lbl("", PAD_X, y, CONTENT_W, 52, IDC_RAM_EST, true);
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
        set_text_id(hwnd, IDC_LBL_MONITOR, if fr { "Moniteur" } else { "Monitor" });
        set_text_id(
            hwnd,
            IDC_LBL_RESOLUTION,
            if fr { "Résolution" } else { "Resolution" },
        );
        set_text_id(hwnd, IDC_LBL_FPS, if fr { "FPS max" } else { "Max FPS" });
        set_text_id(
            hwnd,
            IDC_LBL_CODEC,
            if fr { "Codec vidéo" } else { "Video Codec" },
        );
        set_text_id(
            hwnd,
            IDC_LBL_RATE_CONTROL,
            if fr { "Mode de débit" } else { "Rate Control" },
        );
        set_text_id(
            hwnd,
            IDC_LBL_BITRATE,
            if fr { "Débit (Mbps)" } else { "Bitrate (Mbps)" },
        );
        set_text_id(
            hwnd,
            IDC_LBL_QUALITY_LEVEL,
            if fr {
                "Niveau de qualité"
            } else {
                "Quality Level"
            },
        );
        set_text_id(
            hwnd,
            IDC_LBL_QUALITY_PRESET,
            if fr {
                "Qualité d'encodage"
            } else {
                "Encoding Quality"
            },
        );
        set_text_id(
            hwnd,
            IDC_LBL_GOP,
            if fr {
                "Intervalle Keyframe"
            } else {
                "Keyframe Interval"
            },
        );
        set_text_id(
            hwnd,
            IDC_LBL_BACKEND,
            if fr {
                "Backend capture"
            } else {
                "Capture Backend"
            },
        );
        set_text_id(
            hwnd,
            IDC_TEN_BIT,
            if fr {
                "Encodage 10-bit (P010 — anti-banding)"
            } else {
                "10-bit encoding (P010 — anti-banding)"
            },
        );
        set_text_id(
            hwnd,
            IDC_KEEP_STRETCHED,
            if fr {
                "Résolutions étirées (4:3 Stretched)"
            } else {
                "Stretched resolutions (4:3 Stretched)"
            },
        );
        set_text_id(
            hwnd,
            IDC_CURSOR,
            if fr { "Curseur souris" } else { "Mouse cursor" },
        );
        set_text_id(
            hwnd,
            IDC_IDLE_SKIP,
            if fr {
                "Ignorer images fixes (VFR)"
            } else {
                "Idle frame skip (VFR)"
            },
        );

        rebuild_combo(hwnd, IDC_MONITOR, preserve_sel, |cb| {
            combo_add(
                cb,
                if fr {
                    "Moniteur principal (Auto)"
                } else {
                    "Primary monitor (Auto)"
                },
            );
            for m in &st.monitors {
                let tag = if m.primary {
                    if fr { " (Principal)" } else { " (Primary)" }
                } else {
                    ""
                };
                let prefix = if fr { "Moniteur" } else { "Monitor" };
                combo_add(
                    cb,
                    &format!("{prefix} {}: {}x{}{tag}", m.index + 1, m.width, m.height),
                );
            }
        });

        rebuild_combo(hwnd, IDC_RESOLUTION, preserve_sel, |cb| {
            for &h in &st.res_values {
                let label = match h {
                    0 => {
                        if fr {
                            "Native (écran)".to_string()
                        } else {
                            "Native".to_string()
                        }
                    }
                    2160 => "2160p (4K)".to_string(),
                    other => format!("{other}p"),
                };
                combo_add(cb, &label);
            }
        });

        rebuild_combo(hwnd, IDC_FPS, preserve_sel, |cb| {
            for &fps in &st.fps_values {
                combo_add(cb, &format!("{fps} FPS"));
            }
        });

        rebuild_combo(hwnd, IDC_CODEC, preserve_sel, |cb| {
            combo_add(cb, "Auto (HEVC -> H.264)");
            combo_add(
                cb,
                if fr {
                    "AV1 (Matériel — RTX 40/RX 7000/Arc)"
                } else {
                    "AV1 (Hardware — RTX 40/RX 7000/Arc)"
                },
            );
            combo_add(cb, "HEVC (H.265)");
            combo_add(cb, "H.264");
        });

        rebuild_combo(hwnd, IDC_RATE_CONTROL, preserve_sel, |cb| {
            combo_add(
                cb,
                if fr {
                    "VBR (Recommandé)"
                } else {
                    "VBR (Recommended)"
                },
            );
            combo_add(cb, if fr { "Qualité (CQP)" } else { "Quality (CQP)" });
            combo_add(cb, "CBR");
        });

        rebuild_combo(hwnd, IDC_BITRATE, preserve_sel, |cb| {
            for &mbps in &st.bitrate_values {
                combo_add(cb, &format!("{mbps} Mbps"));
            }
        });

        rebuild_combo(hwnd, IDC_QUALITY_LEVEL, preserve_sel, |cb| {
            for &q in &st.quality_values {
                let label = if q == 75 {
                    if fr {
                        "75 (Défaut)".to_string()
                    } else {
                        "75 (Default)".to_string()
                    }
                } else {
                    q.to_string()
                };
                combo_add(cb, &label);
            }
        });

        rebuild_combo(hwnd, IDC_QUALITY_PRESET, preserve_sel, |cb| {
            combo_add(cb, "Performance");
            combo_add(cb, if fr { "Équilibré" } else { "Balanced" });
            combo_add(cb, if fr { "Qualité" } else { "Quality" });
        });

        rebuild_combo(hwnd, IDC_GOP, preserve_sel, |cb| {
            for &g in &st.gop_values {
                let label = if g == 2 {
                    if fr {
                        "2s (Recommandé)".to_string()
                    } else {
                        "2s (Recommended)".to_string()
                    }
                } else {
                    format!("{g}s")
                };
                combo_add(cb, &label);
            }
        });

        rebuild_combo(hwnd, IDC_BACKEND, preserve_sel, |cb| {
            combo_add(cb, "Auto (DXGI -> WGC)");
            combo_add(cb, "DXGI");
            combo_add(cb, "WGC");
        });
    }
}

pub(crate) unsafe fn apply_config(hwnd: HWND, st: &SettingsState, cfg: &Config) {
    unsafe {
        let mon_sel = if cfg.follow_primary {
            0
        } else {
            st.monitors
                .iter()
                .position(|m| m.index as u32 == cfg.monitor)
                .map(|pos| pos + 1)
                .unwrap_or(0)
        };
        combo_set_sel_id(hwnd, IDC_MONITOR, mon_sel);

        let res_sel = st
            .res_values
            .iter()
            .position(|&v| v == cfg.resolution)
            .unwrap_or(0);
        combo_set_sel_id(hwnd, IDC_RESOLUTION, res_sel);

        let fps_sel = st
            .fps_values
            .iter()
            .position(|&v| v == cfg.fps)
            .unwrap_or(0);
        combo_set_sel_id(hwnd, IDC_FPS, fps_sel);

        combo_set_sel_id(
            hwnd,
            IDC_CODEC,
            match cfg.codec {
                VideoCodecPref::Auto => 0,
                VideoCodecPref::Av1 => 1,
                VideoCodecPref::Hevc => 2,
                VideoCodecPref::H264 => 3,
            },
        );

        combo_set_sel_id(
            hwnd,
            IDC_RATE_CONTROL,
            match cfg.rate_control {
                RateControlMode::Vbr => 0,
                RateControlMode::Quality => 1,
                RateControlMode::Cbr => 2,
            },
        );

        let br_sel = st
            .bitrate_values
            .iter()
            .position(|&v| v == cfg.bitrate_mbps)
            .unwrap_or(0);
        combo_set_sel_id(hwnd, IDC_BITRATE, br_sel);

        let ql_sel = st
            .quality_values
            .iter()
            .position(|&v| v == cfg.quality_level)
            .unwrap_or(0);
        combo_set_sel_id(hwnd, IDC_QUALITY_LEVEL, ql_sel);

        combo_set_sel_id(
            hwnd,
            IDC_QUALITY_PRESET,
            match cfg.quality_preset {
                QualityPreset::Performance => 0,
                QualityPreset::Balanced => 1,
                QualityPreset::Quality => 2,
            },
        );

        let gop_sel = st
            .gop_values
            .iter()
            .position(|&v| v == cfg.gop_seconds)
            .unwrap_or(0);
        combo_set_sel_id(hwnd, IDC_GOP, gop_sel);

        combo_set_sel_id(
            hwnd,
            IDC_BACKEND,
            match cfg.capture_backend {
                CaptureBackendPref::Auto => 0,
                CaptureBackendPref::Dxgi => 1,
                CaptureBackendPref::Wgc => 2,
            },
        );

        set_check_id(hwnd, IDC_TEN_BIT, cfg.ten_bit);
        set_check_id(hwnd, IDC_KEEP_STRETCHED, cfg.keep_stretched);
        set_check_id(hwnd, IDC_CURSOR, cfg.capture_cursor);
        set_check_id(hwnd, IDC_IDLE_SKIP, cfg.idle_frame_skip);
    }
}

pub(crate) unsafe fn collect_config(hwnd: HWND, st: &SettingsState, cfg: &mut Config) {
    unsafe {
        let mon_idx = combo_get_sel(hwnd, IDC_MONITOR);
        if mon_idx == 0 {
            cfg.follow_primary = true;
            cfg.monitor = 0;
        } else if let Some(m) = st.monitors.get(mon_idx - 1) {
            cfg.follow_primary = false;
            cfg.monitor = m.index as u32;
        } else {
            cfg.follow_primary = true;
            cfg.monitor = 0;
        }

        if let Some(&res) = st.res_values.get(combo_get_sel(hwnd, IDC_RESOLUTION)) {
            cfg.resolution = res;
        }
        if let Some(&fps) = st.fps_values.get(combo_get_sel(hwnd, IDC_FPS)) {
            cfg.fps = fps;
        }
        cfg.codec = match combo_get_sel(hwnd, IDC_CODEC) {
            1 => VideoCodecPref::Av1,
            2 => VideoCodecPref::Hevc,
            3 => VideoCodecPref::H264,
            _ => VideoCodecPref::Auto,
        };
        cfg.rate_control = match combo_get_sel(hwnd, IDC_RATE_CONTROL) {
            1 => RateControlMode::Quality,
            2 => RateControlMode::Cbr,
            _ => RateControlMode::Vbr,
        };
        if let Some(&br) = st.bitrate_values.get(combo_get_sel(hwnd, IDC_BITRATE)) {
            cfg.bitrate_mbps = br;
        }
        if let Some(&ql) = st
            .quality_values
            .get(combo_get_sel(hwnd, IDC_QUALITY_LEVEL))
        {
            cfg.quality_level = ql;
        }
        cfg.quality_preset = match combo_get_sel(hwnd, IDC_QUALITY_PRESET) {
            0 => QualityPreset::Performance,
            2 => QualityPreset::Quality,
            _ => QualityPreset::Balanced,
        };
        if let Some(&gop) = st.gop_values.get(combo_get_sel(hwnd, IDC_GOP)) {
            cfg.gop_seconds = gop;
        }
        cfg.capture_backend = match combo_get_sel(hwnd, IDC_BACKEND) {
            1 => CaptureBackendPref::Dxgi,
            2 => CaptureBackendPref::Wgc,
            _ => CaptureBackendPref::Auto,
        };

        cfg.ten_bit = get_check(hwnd, IDC_TEN_BIT);
        cfg.keep_stretched = get_check(hwnd, IDC_KEEP_STRETCHED);
        cfg.capture_cursor = get_check(hwnd, IDC_CURSOR);
        cfg.idle_frame_skip = get_check(hwnd, IDC_IDLE_SKIP);
    }
}

pub(crate) unsafe fn sync_rate_control_enabled(hwnd: HWND) {
    unsafe {
        let is_cqp = combo_get_sel(hwnd, IDC_RATE_CONTROL) == 1;
        if let Ok(h) = GetDlgItem(Some(hwnd), IDC_QUALITY_LEVEL) {
            let _ = EnableWindow(h, is_cqp);
        }
        if let Ok(h) = GetDlgItem(Some(hwnd), IDC_BITRATE) {
            let _ = EnableWindow(h, !is_cqp);
        }
        for lbl_id in [IDC_LBL_BITRATE, IDC_LBL_QUALITY_LEVEL] {
            if let Ok(lbl) = GetDlgItem(Some(hwnd), lbl_id) {
                let _ = RedrawWindow(Some(lbl), None, None, RDW_INVALIDATE | RDW_ERASE);
            }
        }
    }
}

pub(crate) unsafe fn update_ram_estimate(hwnd: HWND, st: &SettingsState, cfg: &Config) {
    let est_mb = cfg.estimate_ram_mb();
    let text = if is_fr(st.lang) {
        format!(
            "Estimation RAM max du buffer : ~{est_mb} Mo\n(Plus bas en VBR / bureau grâce au VFR idle skip)"
        )
    } else {
        format!(
            "Estimated peak buffer: ~{est_mb} MB RAM\n(Lower in VBR / idle desktop thanks to VFR skip)"
        )
    };
    unsafe {
        set_text_id(hwnd, IDC_RAM_EST, &text);
    }
}
