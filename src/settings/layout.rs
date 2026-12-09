//! Settings window 96-DPI geometry constants, Win32 control IDs, tab visibility groups,
//! and the `LayoutBuilder` helper that records exact 96-DPI base rects for drift-free DPI scaling.

use windows::Win32::Foundation::{HINSTANCE, HWND};
use windows::Win32::Graphics::Gdi::HFONT;

use crate::settings::theme::{
    CtrlRect96, create_button, create_checkbox, create_combo, create_edit, create_ownerdraw_tab,
    create_static, create_static_styled, scale_px,
};

// Window & layout dimensions in logical 96-DPI pixels.
pub(crate) const CLIENT_W: i32 = 582;
pub(crate) const CLIENT_H: i32 = 568;
pub(crate) const PAD_X: i32 = 18;
pub(crate) const CONTENT_W: i32 = CLIENT_W - PAD_X * 2; // 546 px
pub(crate) const LABEL_W: i32 = 182;
pub(crate) const CTRL_X: i32 = PAD_X + LABEL_W; // 200 px
pub(crate) const CTRL_W: i32 = CONTENT_W - LABEL_W; // 364 px
pub(crate) const ROW_H: i32 = 26;
pub(crate) const CTRL_H: i32 = 23;
pub(crate) const COMBO_DROP_H: i32 = 220;

pub(crate) const BANNER_TOP: i32 = 10;
pub(crate) const BANNER_BOTTOM: i32 = 40;
pub(crate) const TAB_Y: i32 = 48;
pub(crate) const TAB_H: i32 = 30;
pub(crate) const TAB_GAP: i32 = 6;
pub(crate) const TAB_DIV_Y: i32 = 82;
pub(crate) const BOT_DIV_Y: i32 = 516;
pub(crate) const BAR_Y: i32 = 526;

// --- Always-visible controls ---
pub(crate) const IDC_STATUS_BANNER: i32 = 1000;
pub(crate) const IDC_TAB_VIDEO: i32 = 1010;
pub(crate) const IDC_TAB_AUDIO: i32 = 1011;
pub(crate) const IDC_TAB_CLIPS: i32 = 1012;
pub(crate) const IDC_TAB_SYSTEM: i32 = 1013;

pub(crate) const IDC_RESET_DEFAULTS: i32 = 1404;
pub(crate) const IDC_CANCEL: i32 = 1402;
pub(crate) const IDC_SAVE: i32 = 1401;

// --- Tab 0: Video ---
pub(crate) const IDC_LBL_MONITOR: i32 = 1150;
pub(crate) const IDC_MONITOR: i32 = 1103;
pub(crate) const IDC_LBL_RESOLUTION: i32 = 1151;
pub(crate) const IDC_RESOLUTION: i32 = 1104;
pub(crate) const IDC_LBL_FPS: i32 = 1152;
pub(crate) const IDC_FPS: i32 = 1105;
pub(crate) const IDC_LBL_CODEC: i32 = 1153;
pub(crate) const IDC_CODEC: i32 = 1106;
pub(crate) const IDC_LBL_RATE_CONTROL: i32 = 1154;
pub(crate) const IDC_RATE_CONTROL: i32 = 1107;
pub(crate) const IDC_LBL_BITRATE: i32 = 1155;
pub(crate) const IDC_BITRATE: i32 = 1108;
pub(crate) const IDC_LBL_QUALITY_LEVEL: i32 = 1156;
pub(crate) const IDC_QUALITY_LEVEL: i32 = 1113;
pub(crate) const IDC_LBL_QUALITY_PRESET: i32 = 1157;
pub(crate) const IDC_QUALITY_PRESET: i32 = 1109;
pub(crate) const IDC_LBL_GOP: i32 = 1158;
pub(crate) const IDC_GOP: i32 = 1114;
pub(crate) const IDC_LBL_BACKEND: i32 = 1159;
pub(crate) const IDC_BACKEND: i32 = 1110;
pub(crate) const IDC_TEN_BIT: i32 = 1115;
pub(crate) const IDC_KEEP_STRETCHED: i32 = 1116;
pub(crate) const IDC_CURSOR: i32 = 1111;
pub(crate) const IDC_IDLE_SKIP: i32 = 1112;
pub(crate) const IDC_RAM_EST: i32 = 1160;

// --- Tab 1: Audio ---
pub(crate) const IDC_SYS_AUDIO: i32 = 1201;
pub(crate) const IDC_LBL_SYS_DEVICE: i32 = 1250;
pub(crate) const IDC_SYS_DEVICE: i32 = 1202;
pub(crate) const IDC_MIC_AUDIO: i32 = 1203;
pub(crate) const IDC_LBL_MIC_DEVICE: i32 = 1251;
pub(crate) const IDC_MIC_DEVICE: i32 = 1204;
pub(crate) const IDC_LBL_MIC_VOL: i32 = 1252;
pub(crate) const IDC_MIC_VOL: i32 = 1205;
pub(crate) const IDC_LBL_MIC_GATE: i32 = 1255;
pub(crate) const IDC_MIC_GATE: i32 = 1209;
pub(crate) const IDC_MIC_HIGHPASS: i32 = 1210;
pub(crate) const IDC_MIC_AUTO_DUCKING: i32 = 1211;
pub(crate) const IDC_MIC_MUTED: i32 = 1207;
pub(crate) const IDC_SEPARATE_TRACKS: i32 = 1206;
pub(crate) const IDC_LBL_VU_METER: i32 = 1253;
pub(crate) const IDC_VU_METER: i32 = 1208;
pub(crate) const IDC_VU_HINT: i32 = 1254;

// --- Tab 2: Clips & Hotkeys ---
pub(crate) const IDC_LBL_HOTKEY: i32 = 1350;
pub(crate) const IDC_HOTKEY_BTN: i32 = 1300;
pub(crate) const IDC_LBL_HOTKEY_MIC_MUTE: i32 = 1354;
pub(crate) const IDC_HOTKEY_MIC_MUTE_BTN: i32 = 1311;
pub(crate) const IDC_LBL_HOTKEY_PAUSE: i32 = 1355;
pub(crate) const IDC_HOTKEY_PAUSE_BTN: i32 = 1312;
pub(crate) const IDC_LBL_HOTKEY_SHORT_CLIP: i32 = 1356;
pub(crate) const IDC_HOTKEY_SHORT_CLIP_BTN: i32 = 1313;
pub(crate) const IDC_LBL_SHORT_CLIP_LEN: i32 = 1357;
pub(crate) const IDC_SHORT_CLIP_LEN: i32 = 1314;
pub(crate) const IDC_HINT_HOTKEY: i32 = 1351;
pub(crate) const IDC_HOTKEY_CONFLICT: i32 = 1358;
pub(crate) const IDC_LBL_REPLAY_LEN: i32 = 1352;
pub(crate) const IDC_REPLAY_LEN: i32 = 1310;
pub(crate) const IDC_LBL_OUTPUT_DIR: i32 = 1353;
pub(crate) const IDC_OUTPUT_DIR: i32 = 1301;
pub(crate) const IDC_BROWSE: i32 = 1302;
pub(crate) const IDC_OPEN_OUTPUT_DIR: i32 = 1315;
pub(crate) const IDC_SORT_GAME_FOLDERS: i32 = 1307;
pub(crate) const IDC_COPY_CLIPBOARD: i32 = 1308;
pub(crate) const IDC_PLAY_SOUND: i32 = 1303;
pub(crate) const IDC_SHOW_NOTIF: i32 = 1304;

// --- Tab 3: System ---
pub(crate) const IDC_GAMES_ONLY: i32 = 1320;
pub(crate) const IDC_GAMES_ONLY_HINT: i32 = 1360;
pub(crate) const IDC_LBL_THEME: i32 = 1361;
pub(crate) const IDC_THEME: i32 = 1305;
pub(crate) const IDC_LBL_LANGUAGE: i32 = 1362;
pub(crate) const IDC_LANGUAGE: i32 = 1321;
pub(crate) const IDC_AUTOSTART: i32 = 1306;
pub(crate) const IDC_HDR_UPDATES: i32 = 1363;
pub(crate) const IDC_VERSION_LBL: i32 = 1364;
pub(crate) const IDC_CHECK_UPDATES: i32 = 1322;
pub(crate) const IDC_INSTALL_UPDATE: i32 = 1323;
pub(crate) const IDC_OPEN_LOG: i32 = 1403;
pub(crate) const IDC_UPDATE_STATUS: i32 = 1365;

pub(crate) const TAB_BUTTON_IDS: [i32; 4] = [
    IDC_TAB_VIDEO,
    IDC_TAB_AUDIO,
    IDC_TAB_CLIPS,
    IDC_TAB_SYSTEM,
];

pub(crate) const HOTKEY_BTN_IDS: [i32; 4] = [
    IDC_HOTKEY_BTN,
    IDC_HOTKEY_MIC_MUTE_BTN,
    IDC_HOTKEY_PAUSE_BTN,
    IDC_HOTKEY_SHORT_CLIP_BTN,
];

pub(crate) const TAB_VIDEO_IDS: &[i32] = &[
    IDC_LBL_MONITOR,
    IDC_MONITOR,
    IDC_LBL_RESOLUTION,
    IDC_RESOLUTION,
    IDC_LBL_FPS,
    IDC_FPS,
    IDC_LBL_CODEC,
    IDC_CODEC,
    IDC_LBL_RATE_CONTROL,
    IDC_RATE_CONTROL,
    IDC_LBL_BITRATE,
    IDC_BITRATE,
    IDC_LBL_QUALITY_LEVEL,
    IDC_QUALITY_LEVEL,
    IDC_LBL_QUALITY_PRESET,
    IDC_QUALITY_PRESET,
    IDC_LBL_GOP,
    IDC_GOP,
    IDC_LBL_BACKEND,
    IDC_BACKEND,
    IDC_TEN_BIT,
    IDC_KEEP_STRETCHED,
    IDC_CURSOR,
    IDC_IDLE_SKIP,
    IDC_RAM_EST,
];

pub(crate) const TAB_AUDIO_IDS: &[i32] = &[
    IDC_SYS_AUDIO,
    IDC_LBL_SYS_DEVICE,
    IDC_SYS_DEVICE,
    IDC_MIC_AUDIO,
    IDC_LBL_MIC_DEVICE,
    IDC_MIC_DEVICE,
    IDC_LBL_MIC_VOL,
    IDC_MIC_VOL,
    IDC_LBL_MIC_GATE,
    IDC_MIC_GATE,
    IDC_MIC_HIGHPASS,
    IDC_MIC_AUTO_DUCKING,
    IDC_MIC_MUTED,
    IDC_SEPARATE_TRACKS,
    IDC_LBL_VU_METER,
    IDC_VU_METER,
    IDC_VU_HINT,
];

pub(crate) const TAB_CLIPS_IDS: &[i32] = &[
    IDC_LBL_HOTKEY,
    IDC_HOTKEY_BTN,
    IDC_LBL_HOTKEY_MIC_MUTE,
    IDC_HOTKEY_MIC_MUTE_BTN,
    IDC_LBL_HOTKEY_PAUSE,
    IDC_HOTKEY_PAUSE_BTN,
    IDC_LBL_HOTKEY_SHORT_CLIP,
    IDC_HOTKEY_SHORT_CLIP_BTN,
    IDC_LBL_SHORT_CLIP_LEN,
    IDC_SHORT_CLIP_LEN,
    IDC_HINT_HOTKEY,
    IDC_HOTKEY_CONFLICT,
    IDC_LBL_REPLAY_LEN,
    IDC_REPLAY_LEN,
    IDC_LBL_OUTPUT_DIR,
    IDC_OUTPUT_DIR,
    IDC_BROWSE,
    IDC_OPEN_OUTPUT_DIR,
    IDC_SORT_GAME_FOLDERS,
    IDC_COPY_CLIPBOARD,
    IDC_PLAY_SOUND,
    IDC_SHOW_NOTIF,
];

pub(crate) const TAB_SYSTEM_IDS: &[i32] = &[
    IDC_GAMES_ONLY,
    IDC_GAMES_ONLY_HINT,
    IDC_LBL_THEME,
    IDC_THEME,
    IDC_LBL_LANGUAGE,
    IDC_LANGUAGE,
    IDC_AUTOSTART,
    IDC_HDR_UPDATES,
    IDC_VERSION_LBL,
    IDC_CHECK_UPDATES,
    IDC_INSTALL_UPDATE,
    IDC_OPEN_LOG,
    IDC_UPDATE_STATUS,
];

/// All ComboBox control IDs (styled with `DarkMode_CFD` in dark mode).
pub(crate) const COMBO_IDS: &[i32] = &[
    IDC_MONITOR,
    IDC_RESOLUTION,
    IDC_FPS,
    IDC_CODEC,
    IDC_RATE_CONTROL,
    IDC_BITRATE,
    IDC_QUALITY_LEVEL,
    IDC_QUALITY_PRESET,
    IDC_GOP,
    IDC_BACKEND,
    IDC_SYS_DEVICE,
    IDC_MIC_DEVICE,
    IDC_MIC_VOL,
    IDC_MIC_GATE,
    IDC_SHORT_CLIP_LEN,
    IDC_REPLAY_LEN,
    IDC_THEME,
    IDC_LANGUAGE,
];

/// All standard Button / Checkbox / Edit control IDs (styled with `DarkMode_Explorer` in dark mode).
pub(crate) const EXPLORER_IDS: &[i32] = &[
    IDC_TEN_BIT,
    IDC_KEEP_STRETCHED,
    IDC_CURSOR,
    IDC_IDLE_SKIP,
    IDC_SYS_AUDIO,
    IDC_MIC_AUDIO,
    IDC_MIC_HIGHPASS,
    IDC_MIC_AUTO_DUCKING,
    IDC_MIC_MUTED,
    IDC_SEPARATE_TRACKS,
    IDC_OUTPUT_DIR,
    IDC_BROWSE,
    IDC_OPEN_OUTPUT_DIR,
    IDC_SORT_GAME_FOLDERS,
    IDC_COPY_CLIPBOARD,
    IDC_PLAY_SOUND,
    IDC_SHOW_NOTIF,
    IDC_GAMES_ONLY,
    IDC_AUTOSTART,
    IDC_CHECK_UPDATES,
    IDC_INSTALL_UPDATE,
    IDC_OPEN_LOG,
    IDC_RESET_DEFAULTS,
    IDC_CANCEL,
    IDC_SAVE,
];

/// Control IDs that use `font_bold` (used when recreating fonts on `WM_DPICHANGED`).
pub(crate) const BOLD_CTRL_IDS: &[i32] = &[
    IDC_STATUS_BANNER,
    IDC_TAB_VIDEO,
    IDC_TAB_AUDIO,
    IDC_TAB_CLIPS,
    IDC_TAB_SYSTEM,
    IDC_RAM_EST,
    IDC_SYS_AUDIO,
    IDC_MIC_AUDIO,
    IDC_LBL_VU_METER,
    IDC_HOTKEY_CONFLICT,
    IDC_GAMES_ONLY,
    IDC_HDR_UPDATES,
    IDC_INSTALL_UPDATE,
    IDC_SAVE,
];

/// Creates child controls at the initial monitor DPI while recording every control's exact 96-DPI
/// `CtrlRect96` so `WM_DPICHANGED` rescales cleanly without cumulative rounding drift.
pub(crate) struct LayoutBuilder<'a> {
    pub hwnd: HWND,
    pub hinst: HINSTANCE,
    pub dpi: i32,
    pub font_ui: HFONT,
    pub font_bold: HFONT,
    base_rects: &'a mut Vec<CtrlRect96>,
}

impl<'a> LayoutBuilder<'a> {
    pub(crate) fn new(
        hwnd: HWND,
        hinst: HINSTANCE,
        dpi: i32,
        font_ui: HFONT,
        font_bold: HFONT,
        base_rects: &'a mut Vec<CtrlRect96>,
    ) -> Self {
        Self {
            hwnd,
            hinst,
            dpi,
            font_ui,
            font_bold,
            base_rects,
        }
    }

    #[inline]
    pub(crate) fn scale(&self, px: i32) -> i32 {
        scale_px(px, self.dpi)
    }

    pub(crate) fn record_rect(&mut self, id: i32, x: i32, y: i32, w: i32, h: i32) {
        self.base_rects.push(CtrlRect96 { id, x, y, w, h });
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) unsafe fn static_lbl(
        &mut self,
        text: &str,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        id: i32,
        bold: bool,
    ) -> HWND {
        self.record_rect(id, x, y, w, h);
        let dpi = self.dpi;
        let font = if bold { self.font_bold } else { self.font_ui };
        unsafe {
            create_static(self.hwnd, self.hinst, text, x, y, w, h, id, font, |px| {
                scale_px(px, dpi)
            })
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) unsafe fn static_styled(
        &mut self,
        text: &str,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        id: i32,
        extra_style: u32,
        bold: bool,
    ) -> HWND {
        self.record_rect(id, x, y, w, h);
        let dpi = self.dpi;
        let font = if bold { self.font_bold } else { self.font_ui };
        unsafe {
            create_static_styled(
                self.hwnd,
                self.hinst,
                text,
                x,
                y,
                w,
                h,
                id,
                extra_style,
                font,
                |px| scale_px(px, dpi),
            )
        }
    }

    pub(crate) unsafe fn combo(&mut self, x: i32, y: i32, w: i32, h: i32, id: i32) -> HWND {
        self.record_rect(id, x, y, w, h);
        let dpi = self.dpi;
        unsafe {
            create_combo(self.hwnd, self.hinst, x, y, w, h, id, self.font_ui, |px| {
                scale_px(px, dpi)
            })
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) unsafe fn checkbox(
        &mut self,
        text: &str,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        id: i32,
        bold: bool,
    ) -> HWND {
        self.record_rect(id, x, y, w, h);
        let dpi = self.dpi;
        let font = if bold { self.font_bold } else { self.font_ui };
        unsafe {
            create_checkbox(self.hwnd, self.hinst, text, x, y, w, h, id, font, |px| {
                scale_px(px, dpi)
            })
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) unsafe fn button(
        &mut self,
        text: &str,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        id: i32,
        btn_style: i32,
        bold: bool,
    ) -> HWND {
        self.record_rect(id, x, y, w, h);
        let dpi = self.dpi;
        let font = if bold { self.font_bold } else { self.font_ui };
        unsafe {
            create_button(
                self.hwnd,
                self.hinst,
                text,
                x,
                y,
                w,
                h,
                id,
                btn_style,
                font,
                |px| scale_px(px, dpi),
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) unsafe fn ownerdraw_button(
        &mut self,
        text: &str,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        id: i32,
        bold: bool,
    ) -> HWND {
        self.record_rect(id, x, y, w, h);
        let dpi = self.dpi;
        let font = if bold { self.font_bold } else { self.font_ui };
        unsafe {
            create_ownerdraw_tab(self.hwnd, self.hinst, text, x, y, w, h, id, font, |px| {
                scale_px(px, dpi)
            })
        }
    }

    pub(crate) unsafe fn edit(
        &mut self,
        text: &str,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        id: i32,
    ) -> HWND {
        self.record_rect(id, x, y, w, h);
        let dpi = self.dpi;
        unsafe {
            create_edit(
                self.hwnd,
                self.hinst,
                text,
                x,
                y,
                w,
                h,
                id,
                self.font_ui,
                |px| scale_px(px, dpi),
            )
        }
    }
}
