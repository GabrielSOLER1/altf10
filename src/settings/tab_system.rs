//! Tab 3 (System): Games Only mode, theme, language, autostart, and asynchronous GitHub
//! Releases update checker / self-updater guarded by `ACTIVE_SETTINGS_GEN`.

use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::thread;

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    BS_PUSHBUTTON, GetDlgItem, IsWindow, PostMessageW, SW_HIDE, SW_SHOW, ShowWindow,
};

use crate::config::{Config, LanguagePref, ThemePref};
use crate::settings::i18n::{UpdateStatusState, format_update_status, is_fr};
use crate::settings::layout::{
    COMBO_DROP_H, CONTENT_W, CTRL_W, CTRL_X, IDC_AUTOSTART, IDC_CHECK_UPDATES, IDC_GAMES_ONLY,
    IDC_GAMES_ONLY_HINT, IDC_HDR_UPDATES, IDC_INSTALL_UPDATE, IDC_LANGUAGE, IDC_LBL_LANGUAGE,
    IDC_LBL_THEME, IDC_OPEN_LOG, IDC_THEME, IDC_UPDATE_STATUS, IDC_VERSION_LBL, LABEL_W,
    LayoutBuilder, PAD_X,
};
use crate::settings::theme::{
    combo_add, combo_get_sel, combo_set_sel_id, get_check, rebuild_combo, set_check_id, set_text_id,
};
use crate::settings::{
    ACTIVE_SETTINGS_GEN, ACTIVE_SETTINGS_HWND, SettingsState, SettingsUpdateDownloadPayload,
    SettingsUpdateResultPayload, WM_SETTINGS_UPDATE_DOWNLOAD_DONE, WM_SETTINGS_UPDATE_RESULT,
};
use crate::util::{self, BUILD_GIT_SHA, UpdateCheckResult};

pub(crate) unsafe fn build_controls(b: &mut LayoutBuilder<'_>) {
    let mut sy = 96;

    unsafe {
        b.checkbox("", PAD_X, sy, CONTENT_W, 22, IDC_GAMES_ONLY, true);
        sy += 24;

        // Generous 48 px height so 2-3 wrapped lines never clip at any DPI or locale.
        b.static_lbl(
            "",
            PAD_X + 20,
            sy,
            CONTENT_W - 20,
            48,
            IDC_GAMES_ONLY_HINT,
            false,
        );
        sy += 54;

        b.static_lbl("", PAD_X, sy + 3, LABEL_W, 20, IDC_LBL_THEME, false);
        b.combo(CTRL_X, sy, CTRL_W, COMBO_DROP_H, IDC_THEME);
        sy += 32;

        b.static_lbl("", PAD_X, sy + 3, LABEL_W, 20, IDC_LBL_LANGUAGE, false);
        let cb_lang = b.combo(CTRL_X, sy, CTRL_W, COMBO_DROP_H, IDC_LANGUAGE);
        combo_add(cb_lang, "Français");
        combo_add(cb_lang, "English");
        sy += 34;

        b.checkbox("", PAD_X, sy, CONTENT_W, 22, IDC_AUTOSTART, false);
        sy += 40;

        b.static_lbl("", PAD_X, sy, CONTENT_W, 20, IDC_HDR_UPDATES, true);
        sy += 24;

        let ver_text = format!("altf10 v{} • {BUILD_GIT_SHA}", env!("CARGO_PKG_VERSION"));
        b.static_lbl(&ver_text, PAD_X, sy, CONTENT_W, 20, IDC_VERSION_LBL, false);
        sy += 28;

        b.button(
            "",
            PAD_X,
            sy,
            194,
            28,
            IDC_CHECK_UPDATES,
            BS_PUSHBUTTON,
            false,
        );
        b.button(
            "",
            PAD_X + 202,
            sy,
            140,
            28,
            IDC_OPEN_LOG,
            BS_PUSHBUTTON,
            false,
        );
        b.button(
            "",
            PAD_X + 350,
            sy,
            196,
            28,
            IDC_INSTALL_UPDATE,
            BS_PUSHBUTTON,
            true,
        );
        sy += 36;

        // Generous 60 px height so 3-line status/error messages never clip.
        b.static_lbl("", PAD_X, sy, CONTENT_W, 60, IDC_UPDATE_STATUS, false);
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
            IDC_GAMES_ONLY,
            if fr {
                "Mode Jeux uniquement (pause auto après 15s sur le bureau)"
            } else {
                "Games Only mode (auto-pause after 15s on desktop)"
            },
        );
        set_text_id(
            hwnd,
            IDC_GAMES_ONLY_HINT,
            if fr {
                "Libère le GPU (0%) et la RAM (~5 Mo) sur le bureau, puis reprend automatiquement en jeu plein écran."
            } else {
                "Frees GPU (0%) and RAM (~5 MB) on desktop, then resumes automatically in fullscreen games."
            },
        );
        set_text_id(hwnd, IDC_LBL_THEME, if fr { "Thème" } else { "Theme" });
        set_text_id(
            hwnd,
            IDC_LBL_LANGUAGE,
            if fr { "Langue" } else { "Language" },
        );
        set_text_id(
            hwnd,
            IDC_AUTOSTART,
            if fr {
                "Démarrer avec Windows"
            } else {
                "Start with Windows"
            },
        );
        set_text_id(
            hwnd,
            IDC_HDR_UPDATES,
            if fr {
                "MISES À JOUR & DIAGNOSTIC"
            } else {
                "UPDATES & DIAGNOSTICS"
            },
        );
        set_text_id(
            hwnd,
            IDC_CHECK_UPDATES,
            if st.checking_updates {
                if fr { "Vérification..." } else { "Checking..." }
            } else if fr {
                "Vérifier les mises à jour"
            } else {
                "Check for updates"
            },
        );
        set_text_id(
            hwnd,
            IDC_INSTALL_UPDATE,
            if st.installing_update {
                if fr {
                    "Téléchargement..."
                } else {
                    "Downloading..."
                }
            } else if fr {
                "Installer la mise à jour"
            } else {
                "Install update"
            },
        );
        set_text_id(
            hwnd,
            IDC_OPEN_LOG,
            if fr { "Ouvrir les logs" } else { "Open logs" },
        );

        let status_text = format_update_status(&st.update_status, lang);
        set_text_id(hwnd, IDC_UPDATE_STATUS, &status_text);

        rebuild_combo(hwnd, IDC_THEME, preserve_sel, |cb| {
            combo_add(cb, if fr { "Système" } else { "System" });
            combo_add(cb, if fr { "Clair" } else { "Light" });
            combo_add(cb, if fr { "Sombre" } else { "Dark" });
        });
    }
}

pub(crate) unsafe fn apply_config(hwnd: HWND, cfg: &Config) {
    unsafe {
        set_check_id(hwnd, IDC_GAMES_ONLY, cfg.games_only);
        combo_set_sel_id(
            hwnd,
            IDC_THEME,
            match cfg.theme {
                ThemePref::System => 0,
                ThemePref::Light => 1,
                ThemePref::Dark => 2,
            },
        );
        combo_set_sel_id(
            hwnd,
            IDC_LANGUAGE,
            match cfg.language {
                LanguagePref::Fr => 0,
                LanguagePref::En => 1,
            },
        );
        set_check_id(hwnd, IDC_AUTOSTART, cfg.autostart);
    }
}

pub(crate) unsafe fn collect_config(hwnd: HWND, cfg: &mut Config) {
    unsafe {
        cfg.games_only = get_check(hwnd, IDC_GAMES_ONLY);
        cfg.theme = read_theme(hwnd);
        cfg.language = read_language(hwnd);
        cfg.autostart = get_check(hwnd, IDC_AUTOSTART);
    }
}

pub(crate) unsafe fn read_theme(hwnd: HWND) -> ThemePref {
    unsafe {
        match combo_get_sel(hwnd, IDC_THEME) {
            1 => ThemePref::Light,
            2 => ThemePref::Dark,
            _ => ThemePref::System,
        }
    }
}

pub(crate) unsafe fn read_language(hwnd: HWND) -> LanguagePref {
    unsafe {
        match combo_get_sel(hwnd, IDC_LANGUAGE) {
            1 => LanguagePref::En,
            _ => LanguagePref::Fr,
        }
    }
}

pub(crate) unsafe fn start_settings_update_check(hwnd: HWND, st: &mut SettingsState) {
    if st.checking_updates || st.installing_update {
        return;
    }
    st.checking_updates = true;
    st.update_status = UpdateStatusState::Checking;
    let fr = is_fr(st.lang);
    unsafe {
        if let Ok(btn) = GetDlgItem(Some(hwnd), IDC_CHECK_UPDATES) {
            let _ = EnableWindow(btn, false);
        }
        set_text_id(
            hwnd,
            IDC_CHECK_UPDATES,
            if fr { "Vérification..." } else { "Checking..." },
        );
        let status = format_update_status(&st.update_status, st.lang);
        set_text_id(hwnd, IDC_UPDATE_STATUS, &status);
    }

    let hwnd_raw = hwnd.0 as usize;
    let generation = st.generation;
    let res = thread::Builder::new()
        .name("altf10-settings-update".to_string())
        .spawn(move || {
            let outcome = util::check_for_updates();
            let target = HWND(hwnd_raw as *mut c_void);
            unsafe {
                if ACTIVE_SETTINGS_GEN.load(Ordering::Acquire) == generation
                    && ACTIVE_SETTINGS_HWND.load(Ordering::Acquire) == hwnd_raw as isize
                    && IsWindow(Some(target)).as_bool()
                {
                    let raw = Box::into_raw(Box::new(SettingsUpdateResultPayload {
                        generation,
                        outcome,
                    }));
                    if PostMessageW(
                        Some(target),
                        WM_SETTINGS_UPDATE_RESULT,
                        WPARAM(0),
                        LPARAM(raw as isize),
                    )
                    .is_err()
                    {
                        drop(Box::from_raw(raw));
                    }
                }
            }
        });

    if res.is_err() {
        st.checking_updates = false;
        st.update_status = UpdateStatusState::Idle;
        unsafe {
            if let Ok(btn) = GetDlgItem(Some(hwnd), IDC_CHECK_UPDATES) {
                let _ = EnableWindow(btn, true);
            }
            set_text_id(
                hwnd,
                IDC_CHECK_UPDATES,
                if fr {
                    "Vérifier les mises à jour"
                } else {
                    "Check for updates"
                },
            );
            set_text_id(hwnd, IDC_UPDATE_STATUS, "");
        }
    }
}

pub(crate) unsafe fn handle_settings_update_result(
    hwnd: HWND,
    st: &mut SettingsState,
    outcome: UpdateCheckResult,
) {
    st.checking_updates = false;
    if st.installing_update {
        return;
    }
    let fr = is_fr(st.lang);
    unsafe {
        if let Ok(btn) = GetDlgItem(Some(hwnd), IDC_CHECK_UPDATES) {
            let _ = EnableWindow(btn, true);
        }
        set_text_id(
            hwnd,
            IDC_CHECK_UPDATES,
            if fr {
                "Vérifier les mises à jour"
            } else {
                "Check for updates"
            },
        );
        match outcome {
            UpdateCheckResult::UpToDate { current_sha } => {
                st.update_available_sha = None;
                st.update_status = UpdateStatusState::UpToDate(current_sha);
                if let Ok(btn) = GetDlgItem(Some(hwnd), IDC_INSTALL_UPDATE) {
                    let _ = ShowWindow(btn, SW_HIDE);
                }
            }
            UpdateCheckResult::UpdateAvailable { latest_sha, url: _ } => {
                st.update_available_sha = Some(latest_sha.clone());
                st.update_status = UpdateStatusState::UpdateAvailable(latest_sha);
                if st.active_tab == 3
                    && let Ok(btn) = GetDlgItem(Some(hwnd), IDC_INSTALL_UPDATE)
                {
                    let _ = EnableWindow(btn, true);
                    let _ = ShowWindow(btn, SW_SHOW);
                }
                set_text_id(
                    hwnd,
                    IDC_INSTALL_UPDATE,
                    if fr {
                        "Installer la mise à jour"
                    } else {
                        "Install update"
                    },
                );
            }
            UpdateCheckResult::Error(err) => {
                st.update_status = UpdateStatusState::CheckError(err);
            }
        }
        let status = format_update_status(&st.update_status, st.lang);
        set_text_id(hwnd, IDC_UPDATE_STATUS, &status);
    }
}

pub(crate) unsafe fn start_settings_update_download(hwnd: HWND, st: &mut SettingsState) {
    if st.installing_update {
        return;
    }
    st.installing_update = true;
    st.update_status = UpdateStatusState::Downloading;
    let fr = is_fr(st.lang);
    unsafe {
        if let Ok(btn) = GetDlgItem(Some(hwnd), IDC_INSTALL_UPDATE) {
            let _ = EnableWindow(btn, false);
        }
        if let Ok(btn) = GetDlgItem(Some(hwnd), IDC_CHECK_UPDATES) {
            let _ = EnableWindow(btn, false);
        }
        set_text_id(
            hwnd,
            IDC_INSTALL_UPDATE,
            if fr {
                "Téléchargement..."
            } else {
                "Downloading..."
            },
        );
        let status = format_update_status(&st.update_status, st.lang);
        set_text_id(hwnd, IDC_UPDATE_STATUS, &status);
    }

    let hwnd_raw = hwnd.0 as usize;
    let generation = st.generation;
    let res = thread::Builder::new()
        .name("altf10-settings-dl".to_string())
        .spawn(move || {
            let outcome = util::download_update_binary();
            let target = HWND(hwnd_raw as *mut c_void);
            unsafe {
                if ACTIVE_SETTINGS_GEN.load(Ordering::Acquire) == generation
                    && ACTIVE_SETTINGS_HWND.load(Ordering::Acquire) == hwnd_raw as isize
                    && IsWindow(Some(target)).as_bool()
                {
                    let raw = Box::into_raw(Box::new(SettingsUpdateDownloadPayload {
                        generation,
                        outcome,
                    }));
                    if PostMessageW(
                        Some(target),
                        WM_SETTINGS_UPDATE_DOWNLOAD_DONE,
                        WPARAM(0),
                        LPARAM(raw as isize),
                    )
                    .is_err()
                    {
                        drop(Box::from_raw(raw));
                    }
                }
            }
        });

    if res.is_err() {
        st.installing_update = false;
        st.update_status = if let Some(sha) = st.update_available_sha.clone() {
            UpdateStatusState::UpdateAvailable(sha)
        } else {
            UpdateStatusState::Idle
        };
        unsafe {
            if let Ok(btn) = GetDlgItem(Some(hwnd), IDC_INSTALL_UPDATE) {
                let _ = EnableWindow(btn, true);
            }
            if let Ok(btn) = GetDlgItem(Some(hwnd), IDC_CHECK_UPDATES) {
                let _ = EnableWindow(btn, true);
            }
            set_text_id(
                hwnd,
                IDC_INSTALL_UPDATE,
                if fr {
                    "Installer la mise à jour"
                } else {
                    "Install update"
                },
            );
            let status = format_update_status(&st.update_status, st.lang);
            set_text_id(hwnd, IDC_UPDATE_STATUS, &status);
        }
    }
}

/// Returns `true` when the Settings window should be destroyed after releasing the
/// `&mut SettingsState` borrow.
pub(crate) unsafe fn handle_settings_update_download_done(
    hwnd: HWND,
    st: &mut SettingsState,
    outcome: Result<PathBuf, String>,
) -> bool {
    st.installing_update = false;
    let fr = is_fr(st.lang);
    unsafe {
        match outcome {
            Ok(new_exe) => match util::launch_self_update_script(&new_exe) {
                Ok(()) => {
                    crate::log_info!("Self-update ready from Settings; posting clean quit");
                    let owner = st.owner;
                    let _ = PostMessageW(
                        Some(owner),
                        crate::app::WM_SELF_UPDATE_QUIT,
                        WPARAM(0),
                        LPARAM(0),
                    );
                    true
                }
                Err(err) => {
                    if let Ok(btn) = GetDlgItem(Some(hwnd), IDC_INSTALL_UPDATE) {
                        let _ = EnableWindow(btn, true);
                    }
                    if let Ok(btn) = GetDlgItem(Some(hwnd), IDC_CHECK_UPDATES) {
                        let _ = EnableWindow(btn, true);
                    }
                    set_text_id(
                        hwnd,
                        IDC_INSTALL_UPDATE,
                        if fr {
                            "Installer la mise à jour"
                        } else {
                            "Install update"
                        },
                    );
                    st.update_status = UpdateStatusState::InstallError(err);
                    let status = format_update_status(&st.update_status, st.lang);
                    set_text_id(hwnd, IDC_UPDATE_STATUS, &status);
                    false
                }
            },
            Err(err) => {
                if let Ok(btn) = GetDlgItem(Some(hwnd), IDC_INSTALL_UPDATE) {
                    let _ = EnableWindow(btn, true);
                }
                if let Ok(btn) = GetDlgItem(Some(hwnd), IDC_CHECK_UPDATES) {
                    let _ = EnableWindow(btn, true);
                }
                set_text_id(
                    hwnd,
                    IDC_INSTALL_UPDATE,
                    if fr {
                        "Installer la mise à jour"
                    } else {
                        "Install update"
                    },
                );
                st.update_status = UpdateStatusState::DownloadError(err);
                let status = format_update_status(&st.update_status, st.lang);
                set_text_id(hwnd, IDC_UPDATE_STATUS, &status);
                false
            }
        }
    }
}
