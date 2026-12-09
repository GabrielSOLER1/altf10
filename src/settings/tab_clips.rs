//! Tab 2 (Clips & Hotkeys): primary and secondary hotkey capture buttons, short-clip duration,
//! replay length, output folder picker/validator/explorer button, and clip post-save options.

use std::ffi::c_void;
use std::path::{Path, PathBuf};

use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree};
use windows::Win32::UI::Shell::{
    FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, FileOpenDialog, IFileOpenDialog, SIGDN_FILESYSPATH,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BS_PUSHBUTTON, GWLP_WNDPROC, MB_ICONWARNING, MB_OK, MessageBoxW, SetWindowLongPtrW, WNDPROC,
};
use windows::core::{PCWSTR, w};

use crate::config::{Config, LanguagePref};
use crate::settings::SettingsState;
use crate::settings::hotkey::{self, HotkeySlot};
use crate::settings::i18n::{
    OutputDirError, format_output_dir_error, is_fr, output_dir_error_title,
};
use crate::settings::layout::{
    COMBO_DROP_H, CONTENT_W, CTRL_H, CTRL_W, CTRL_X, IDC_BROWSE, IDC_COPY_CLIPBOARD,
    IDC_HINT_HOTKEY, IDC_HOTKEY_BTN, IDC_HOTKEY_CONFLICT, IDC_HOTKEY_MIC_MUTE_BTN,
    IDC_HOTKEY_PAUSE_BTN, IDC_HOTKEY_SHORT_CLIP_BTN, IDC_LBL_HOTKEY, IDC_LBL_HOTKEY_MIC_MUTE,
    IDC_LBL_HOTKEY_PAUSE, IDC_LBL_HOTKEY_SHORT_CLIP, IDC_LBL_OUTPUT_DIR, IDC_LBL_REPLAY_LEN,
    IDC_LBL_SHORT_CLIP_LEN, IDC_OPEN_OUTPUT_DIR, IDC_OUTPUT_DIR, IDC_PLAY_SOUND, IDC_REPLAY_LEN,
    IDC_SHORT_CLIP_LEN, IDC_SHOW_NOTIF, IDC_SORT_GAME_FOLDERS, LABEL_W, LayoutBuilder, PAD_X,
};
use crate::settings::theme::{
    combo_add, combo_get_sel, combo_set_sel_id, get_check, get_edit_text, rebuild_combo,
    set_check_id, set_text_id,
};
use crate::util;

pub(crate) unsafe fn build_controls(b: &mut LayoutBuilder<'_>, st: &mut SettingsState) {
    let mut cy = 94;

    unsafe {
        let hotkey_rows = [
            (HotkeySlot::Save, IDC_LBL_HOTKEY, IDC_HOTKEY_BTN),
            (
                HotkeySlot::MicMute,
                IDC_LBL_HOTKEY_MIC_MUTE,
                IDC_HOTKEY_MIC_MUTE_BTN,
            ),
            (
                HotkeySlot::Pause,
                IDC_LBL_HOTKEY_PAUSE,
                IDC_HOTKEY_PAUSE_BTN,
            ),
            (
                HotkeySlot::ShortClip,
                IDC_LBL_HOTKEY_SHORT_CLIP,
                IDC_HOTKEY_SHORT_CLIP_BTN,
            ),
        ];

        for (slot, lbl_id, btn_id) in hotkey_rows {
            b.static_lbl("", PAD_X, cy + 3, LABEL_W, 20, lbl_id, false);
            let label = st.hotkeys.binding(slot).format_label(st.lang);
            let hk_btn = b.ownerdraw_button(&label, CTRL_X, cy, CTRL_W, CTRL_H, btn_id, false);
            let prev = SetWindowLongPtrW(
                hk_btn,
                GWLP_WNDPROC,
                hotkey::hotkey_btn_proc as *const () as usize as isize,
            );
            if st.hotkeys.orig_proc.is_none() {
                st.hotkeys.orig_proc = std::mem::transmute::<isize, WNDPROC>(prev);
            }
            cy += 27;
        }

        b.static_lbl("", PAD_X, cy + 3, LABEL_W, 20, IDC_LBL_SHORT_CLIP_LEN, false);
        b.combo(CTRL_X, cy, CTRL_W, COMBO_DROP_H, IDC_SHORT_CLIP_LEN);
        cy += 28;

        b.static_lbl("", PAD_X, cy, CONTENT_W, 20, IDC_HINT_HOTKEY, false);
        cy += 21;

        // 2-line inline warning area for hotkey collisions or rejected keystrokes.
        b.static_lbl("", PAD_X, cy, CONTENT_W, 34, IDC_HOTKEY_CONFLICT, true);
        cy += 36;

        b.static_lbl("", PAD_X, cy + 3, LABEL_W, 20, IDC_LBL_REPLAY_LEN, false);
        b.combo(CTRL_X, cy, CTRL_W, COMBO_DROP_H, IDC_REPLAY_LEN);
        cy += 30;

        b.static_lbl("", PAD_X, cy + 3, LABEL_W, 20, IDC_LBL_OUTPUT_DIR, false);
        let browse_w = 88;
        let open_w = 64;
        let gap = 5;
        let edit_w = CTRL_W - browse_w - open_w - gap * 2;
        b.edit("", CTRL_X, cy, edit_w, CTRL_H, IDC_OUTPUT_DIR);
        b.button(
            "",
            CTRL_X + edit_w + gap,
            cy,
            browse_w,
            CTRL_H,
            IDC_BROWSE,
            BS_PUSHBUTTON,
            false,
        );
        b.button(
            "",
            CTRL_X + edit_w + gap + browse_w + gap,
            cy,
            open_w,
            CTRL_H,
            IDC_OPEN_OUTPUT_DIR,
            BS_PUSHBUTTON,
            false,
        );
        cy += 34;

        b.checkbox("", PAD_X, cy, CONTENT_W, 22, IDC_SORT_GAME_FOLDERS, false);
        cy += 26;

        b.checkbox("", PAD_X, cy, CONTENT_W, 22, IDC_COPY_CLIPBOARD, false);
        cy += 26;

        b.checkbox("", PAD_X, cy, CONTENT_W, 22, IDC_PLAY_SOUND, false);
        cy += 26;

        b.checkbox("", PAD_X, cy, CONTENT_W, 22, IDC_SHOW_NOTIF, false);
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
            IDC_LBL_HOTKEY,
            if fr {
                "Raccourci sauvegarde"
            } else {
                "Save replay hotkey"
            },
        );
        set_text_id(
            hwnd,
            IDC_LBL_HOTKEY_MIC_MUTE,
            if fr {
                "Raccourci mute micro"
            } else {
                "Toggle mic mute"
            },
        );
        set_text_id(
            hwnd,
            IDC_LBL_HOTKEY_PAUSE,
            if fr {
                "Raccourci pause / reprise"
            } else {
                "Toggle pause / resume"
            },
        );
        set_text_id(
            hwnd,
            IDC_LBL_HOTKEY_SHORT_CLIP,
            if fr {
                "Raccourci clip court"
            } else {
                "Save short clip"
            },
        );
        set_text_id(
            hwnd,
            IDC_LBL_SHORT_CLIP_LEN,
            if fr {
                "Durée du clip court"
            } else {
                "Short clip length"
            },
        );
        set_text_id(
            hwnd,
            IDC_HINT_HOTKEY,
            if fr {
                "Cliquez puis appuyez sur un raccourci (Retour/Suppr : Alt+F10 ou Désactivé)."
            } else {
                "Click then press a shortcut (Backspace/Delete resets Save to Alt+F10 or clears)."
            },
        );
        set_text_id(
            hwnd,
            IDC_LBL_REPLAY_LEN,
            if fr {
                "Durée du replay"
            } else {
                "Replay length"
            },
        );
        set_text_id(
            hwnd,
            IDC_LBL_OUTPUT_DIR,
            if fr {
                "Dossier de sortie"
            } else {
                "Output folder"
            },
        );
        set_text_id(
            hwnd,
            IDC_BROWSE,
            if fr { "Parcourir..." } else { "Browse..." },
        );
        set_text_id(
            hwnd,
            IDC_OPEN_OUTPUT_DIR,
            if fr { "Ouvrir" } else { "Open" },
        );
        set_text_id(
            hwnd,
            IDC_SORT_GAME_FOLDERS,
            if fr {
                "Trier les clips par dossier de jeu (ou Bureau)"
            } else {
                "Sort clips into game folders (or Desktop)"
            },
        );
        set_text_id(
            hwnd,
            IDC_COPY_CLIPBOARD,
            if fr {
                "Copier auto dans le presse-papiers (Ctrl+V)"
            } else {
                "Auto-copy clip to clipboard (Ctrl+V)"
            },
        );
        set_text_id(
            hwnd,
            IDC_PLAY_SOUND,
            if fr {
                "Son à la sauvegarde"
            } else {
                "Play sound on save"
            },
        );
        set_text_id(
            hwnd,
            IDC_SHOW_NOTIF,
            if fr {
                "Notification Windows"
            } else {
                "Windows notification"
            },
        );

        rebuild_combo(hwnd, IDC_SHORT_CLIP_LEN, preserve_sel, |cb| {
            for &secs in &st.short_clip_values {
                let label = match secs {
                    15 => {
                        if fr {
                            "15 secondes".to_string()
                        } else {
                            "15 seconds".to_string()
                        }
                    }
                    30 => {
                        if fr {
                            "30 secondes (Défaut)".to_string()
                        } else {
                            "30 seconds (Default)".to_string()
                        }
                    }
                    45 => {
                        if fr {
                            "45 secondes".to_string()
                        } else {
                            "45 seconds".to_string()
                        }
                    }
                    60 => "1 minute (60s)".to_string(),
                    90 => "1m30 (90s)".to_string(),
                    120 => "2 minutes (120s)".to_string(),
                    other => format!("{} ({other}s)", util::format_duration_short(other)),
                };
                combo_add(cb, &label);
            }
        });

        rebuild_combo(hwnd, IDC_REPLAY_LEN, preserve_sel, |cb| {
            for &secs in &st.replay_values {
                let label = match secs {
                    15 => {
                        if fr {
                            "15 secondes".to_string()
                        } else {
                            "15 seconds".to_string()
                        }
                    }
                    30 => {
                        if fr {
                            "30 secondes".to_string()
                        } else {
                            "30 seconds".to_string()
                        }
                    }
                    60 => "1 minute (60s)".to_string(),
                    150 => {
                        if fr {
                            "2m30 (150s — Défaut)".to_string()
                        } else {
                            "2m30 (150s — Default)".to_string()
                        }
                    }
                    300 => "5 minutes (300s)".to_string(),
                    600 => "10 minutes (600s)".to_string(),
                    1200 => "20 minutes (1200s)".to_string(),
                    other => format!("{} ({other}s)", util::format_duration_short(other)),
                };
                combo_add(cb, &label);
            }
        });
    }
}

pub(crate) unsafe fn apply_config(hwnd: HWND, st: &mut SettingsState, cfg: &Config) {
    unsafe {
        st.hotkeys.load_from_config(cfg);
        hotkey::refresh_hotkey_ui(hwnd, st);

        let short_clamped = cfg.short_clip_seconds.clamp(5, 120);
        let short_sel = st
            .short_clip_values
            .iter()
            .position(|&v| v == short_clamped)
            .unwrap_or(0);
        combo_set_sel_id(hwnd, IDC_SHORT_CLIP_LEN, short_sel);

        let len_sel = st
            .replay_values
            .iter()
            .position(|&v| v == cfg.replay_seconds)
            .unwrap_or(0);
        combo_set_sel_id(hwnd, IDC_REPLAY_LEN, len_sel);

        let dir_display = if cfg.output_dir.trim().is_empty() {
            util::resolve_output_dir("").to_string_lossy().into_owned()
        } else {
            cfg.output_dir.clone()
        };
        set_text_id(hwnd, IDC_OUTPUT_DIR, &dir_display);

        set_check_id(hwnd, IDC_SORT_GAME_FOLDERS, cfg.sort_by_game_folder);
        set_check_id(hwnd, IDC_COPY_CLIPBOARD, cfg.copy_to_clipboard);
        set_check_id(hwnd, IDC_PLAY_SOUND, cfg.play_sound);
        set_check_id(hwnd, IDC_SHOW_NOTIF, cfg.show_notification);
    }
}

pub(crate) unsafe fn collect_config(hwnd: HWND, st: &SettingsState, cfg: &mut Config) {
    unsafe {
        st.hotkeys.write_to_config(cfg);

        if let Some(&secs) = st
            .short_clip_values
            .get(combo_get_sel(hwnd, IDC_SHORT_CLIP_LEN))
        {
            cfg.short_clip_seconds = secs.clamp(5, 120);
        }

        if let Some(&secs) = st.replay_values.get(combo_get_sel(hwnd, IDC_REPLAY_LEN)) {
            cfg.replay_seconds = secs;
        }

        let raw_dir = get_edit_text(hwnd, IDC_OUTPUT_DIR);
        let default_dir = util::default_videos_dir().to_string_lossy().into_owned();
        if raw_dir.trim().is_empty() || raw_dir.trim().eq_ignore_ascii_case(&default_dir) {
            cfg.output_dir = String::new();
        } else {
            cfg.output_dir = raw_dir.trim().to_string();
        }

        cfg.sort_by_game_folder = get_check(hwnd, IDC_SORT_GAME_FOLDERS);
        cfg.copy_to_clipboard = get_check(hwnd, IDC_COPY_CLIPBOARD);
        cfg.play_sound = get_check(hwnd, IDC_PLAY_SOUND);
        cfg.show_notification = get_check(hwnd, IDC_SHOW_NOTIF);
    }
}

/// Validate the output folder text entered in `IDC_OUTPUT_DIR` before saving or opening.
pub(crate) fn validate_output_dir(raw: &str) -> Result<PathBuf, OutputDirError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(OutputDirError::Empty);
    }

    // Check for forbidden Windows path characters and misplaced colons.
    let mut drive_letter: Option<char> = None;

    for (idx, ch) in trimmed.chars().enumerate() {
        if (ch as u32) < 0x20 || matches!(ch, '<' | '>' | '"' | '|' | '?' | '*') {
            return Err(OutputDirError::InvalidCharacters);
        }
        if ch == ':' {
            if idx == 1 {
                let first = trimmed.chars().next().unwrap_or('\0');
                if !first.is_ascii_alphabetic() {
                    return Err(OutputDirError::InvalidCharacters);
                }
                drive_letter = Some(first.to_ascii_uppercase());
            } else {
                return Err(OutputDirError::InvalidCharacters);
            }
        }
    }

    if let Some(drive) = drive_letter {
        let root = format!("{drive}:\\");
        if !Path::new(&root).exists() {
            return Err(OutputDirError::MissingDrive(drive));
        }
    }

    let path = PathBuf::from(trimmed);
    if path.is_file() {
        return Err(OutputDirError::IsExistingFile);
    }

    Ok(path)
}

/// Show a modal validation warning for `IDC_OUTPUT_DIR`.
///
/// # Safety
/// Must NOT be called while holding a live `&mut SettingsState` reference because `MessageBoxW`
/// runs a nested modal message loop.
pub(crate) unsafe fn show_output_dir_error(
    owner: HWND,
    lang: LanguagePref,
    err: &OutputDirError,
) {
    let msg = util::wide(&format_output_dir_error(err, lang));
    let title = util::wide(output_dir_error_title(lang));
    unsafe {
        MessageBoxW(
            Some(owner),
            PCWSTR(msg.as_ptr()),
            PCWSTR(title.as_ptr()),
            MB_OK | MB_ICONWARNING,
        );
    }
}

/// Open the currently configured output folder in Windows File Explorer (or warn if invalid).
///
/// # Safety
/// Must NOT be called while holding a live `&mut SettingsState` reference because an invalid path
/// triggers a modal `MessageBoxW`.
pub(crate) unsafe fn open_output_folder(hwnd: HWND, lang: LanguagePref) {
    let raw = unsafe { get_edit_text(hwnd, IDC_OUTPUT_DIR) };
    match validate_output_dir(&raw) {
        Ok(path) => util::open_folder(&path),
        Err(err) => unsafe {
            show_output_dir_error(hwnd, lang, &err);
        },
    }
}

/// Open the modern Windows folder picker (`IFileOpenDialog` with `FOS_PICKFOLDERS`).
///
/// # Safety
/// Must NOT be called while holding a live `&mut SettingsState` reference because
/// `IFileOpenDialog::Show` runs a nested modal message loop.
pub(crate) unsafe fn browse_folder(owner: HWND, lang: LanguagePref) -> Option<String> {
    unsafe {
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let opts = dialog.GetOptions().ok()?;
        dialog
            .SetOptions(opts | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM)
            .ok()?;
        let title = if is_fr(lang) {
            w!("Choisir le dossier de sortie des clips")
        } else {
            w!("Select Clips Output Folder")
        };
        dialog.SetTitle(title).ok()?;
        dialog.Show(Some(owner)).ok()?;
        let item = dialog.GetResult().ok()?;
        let pwstr = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let path = pwstr.to_string().ok();
        CoTaskMemFree(Some(pwstr.0 as *const c_void));
        path
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_output_dir_rejects_empty_and_invalid_chars() {
        assert_eq!(validate_output_dir(""), Err(OutputDirError::Empty));
        assert_eq!(validate_output_dir("   "), Err(OutputDirError::Empty));
        assert_eq!(
            validate_output_dir("C:\\Clips\\bad*name"),
            Err(OutputDirError::InvalidCharacters)
        );
        assert_eq!(
            validate_output_dir("C:\\Clips\\a:b"),
            Err(OutputDirError::InvalidCharacters)
        );
        assert_eq!(
            validate_output_dir("1:\\Clips"),
            Err(OutputDirError::InvalidCharacters)
        );
    }
}
