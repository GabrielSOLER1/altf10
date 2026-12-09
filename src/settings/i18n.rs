//! Centralized bilingual (FR / EN) strings and live re-localization coordinator for Settings.

use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Gdi::InvalidateRect;
use windows::Win32::UI::WindowsAndMessaging::{GetDlgItem, SetWindowTextW};
use windows::core::{PCWSTR, w};

use crate::config::LanguagePref;
use crate::settings::hotkey::{self, HotkeySlot};
use crate::settings::layout::{
    HOTKEY_BTN_IDS, IDC_CANCEL, IDC_RESET_DEFAULTS, IDC_SAVE, IDC_TAB_AUDIO, IDC_TAB_CLIPS,
    IDC_TAB_SYSTEM, IDC_TAB_VIDEO, TAB_BUTTON_IDS,
};
use crate::settings::theme::set_text_id;
use crate::settings::{SettingsState, tab_audio, tab_clips, tab_system, tab_video};

/// Structured state for `IDC_UPDATE_STATUS` so live `IDC_LANGUAGE` switches re-translate
/// both idle and in-progress/completed updater statuses cleanly.
#[derive(Clone, Debug, Default)]
pub(crate) enum UpdateStatusState {
    #[default]
    Idle,
    Checking,
    UpToDate(String),
    UpdateAvailable(String),
    Downloading,
    CheckError(String),
    DownloadError(String),
    InstallError(String),
}

/// Reasons a keystroke was rejected during interactive hotkey capture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HotkeyRejectReason {
    ReservedSystemKey,
    ModifierRequired,
}

/// Validation errors for the Clips output folder edit box (`IDC_OUTPUT_DIR`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum OutputDirError {
    Empty,
    InvalidCharacters,
    MissingDrive(char),
    IsExistingFile,
}

#[inline]
pub(crate) fn is_fr(lang: LanguagePref) -> bool {
    lang == LanguagePref::Fr
}

pub(crate) fn window_title_w(lang: LanguagePref) -> PCWSTR {
    if is_fr(lang) {
        w!("altf10 — Paramètres")
    } else {
        w!("altf10 — Settings")
    }
}

pub(crate) fn hotkey_disabled_label(lang: LanguagePref) -> &'static str {
    if is_fr(lang) {
        "Désactivé"
    } else {
        "Disabled"
    }
}

pub(crate) fn hotkey_capture_prompt(slot: HotkeySlot, lang: LanguagePref) -> &'static str {
    if slot.is_optional() {
        if is_fr(lang) {
            "Appuyez... (Échap annuler / Retour effacer)"
        } else {
            "Press key... (Esc cancel / Backspace clear)"
        }
    } else if is_fr(lang) {
        "Appuyez sur une touche... (Échap annuler)"
    } else {
        "Press shortcut... (Esc cancel)"
    }
}

pub(crate) fn hotkey_slot_name(slot: HotkeySlot, lang: LanguagePref) -> &'static str {
    match (slot, is_fr(lang)) {
        (HotkeySlot::Save, true) => "Sauvegarde",
        (HotkeySlot::Save, false) => "Save Replay",
        (HotkeySlot::MicMute, true) => "Mute micro",
        (HotkeySlot::MicMute, false) => "Mic Mute",
        (HotkeySlot::Pause, true) => "Pause / Reprendre",
        (HotkeySlot::Pause, false) => "Pause / Resume",
        (HotkeySlot::ShortClip, true) => "Clip court",
        (HotkeySlot::ShortClip, false) => "Short Clip",
    }
}

pub(crate) fn format_hotkey_reject(reason: HotkeyRejectReason, lang: LanguagePref) -> &'static str {
    match (reason, is_fr(lang)) {
        (HotkeyRejectReason::ReservedSystemKey, true) => {
            "⚠ Touche système réservée (Tab, Entrée, Espace, Alt+F4)."
        }
        (HotkeyRejectReason::ReservedSystemKey, false) => {
            "⚠ Reserved system key (Tab, Enter, Space, Alt+F4)."
        }
        (HotkeyRejectReason::ModifierRequired, true) => {
            "⚠ Ajoutez Ctrl, Alt, Shift ou Win (seules F1–F24 et Impr.écran sont autorisées seules)."
        }
        (HotkeyRejectReason::ModifierRequired, false) => {
            "⚠ Add Ctrl, Alt, Shift, or Win (only F1–F24 and PrintScreen work without a modifier)."
        }
    }
}

pub(crate) fn format_hotkey_collision(
    a: HotkeySlot,
    b: HotkeySlot,
    hotkey_label: &str,
    lang: LanguagePref,
) -> String {
    let na = hotkey_slot_name(a, lang);
    let nb = hotkey_slot_name(b, lang);
    if is_fr(lang) {
        format!("⚠ Conflit de raccourcis : {na} et {nb} utilisent tous deux {hotkey_label}.")
    } else {
        format!("⚠ Hotkey conflict: {na} and {nb} both use {hotkey_label}.")
    }
}

pub(crate) fn format_output_dir_error(err: &OutputDirError, lang: LanguagePref) -> String {
    match (err, is_fr(lang)) {
        (OutputDirError::Empty, true) => {
            "Le dossier de sortie ne peut pas être vide.\nChoisissez un dossier valide avant d'enregistrer."
                .to_string()
        }
        (OutputDirError::Empty, false) => {
            "Output folder cannot be empty.\nPlease select a valid folder before saving.".to_string()
        }
        (OutputDirError::InvalidCharacters, true) => {
            "Le chemin du dossier de sortie contient des caractères invalides (< > \" | ? * ou : mal placé)."
                .to_string()
        }
        (OutputDirError::InvalidCharacters, false) => {
            "Output folder path contains invalid characters (< > \" | ? * or misplaced ':')."
                .to_string()
        }
        (OutputDirError::MissingDrive(d), true) => {
            format!("Le lecteur {d}:\\ n'existe pas ou n'est pas accessible.")
        }
        (OutputDirError::MissingDrive(d), false) => {
            format!("Drive {d}:\\ does not exist or is not accessible.")
        }
        (OutputDirError::IsExistingFile, true) => {
            "Le chemin indiqué correspond à un fichier existant, pas à un dossier.".to_string()
        }
        (OutputDirError::IsExistingFile, false) => {
            "The specified path points to an existing file, not a folder.".to_string()
        }
    }
}

pub(crate) fn output_dir_error_title(lang: LanguagePref) -> &'static str {
    if is_fr(lang) {
        "Dossier de sortie invalide"
    } else {
        "Invalid output folder"
    }
}

pub(crate) fn format_update_status(state: &UpdateStatusState, lang: LanguagePref) -> String {
    let fr = is_fr(lang);
    match state {
        UpdateStatusState::Idle => String::new(),
        UpdateStatusState::Checking => {
            if fr {
                "Contact de GitHub Releases...".to_string()
            } else {
                "Contacting GitHub Releases...".to_string()
            }
        }
        UpdateStatusState::UpToDate(sha) => {
            if fr {
                format!("✓ Vous êtes à jour ({sha}).")
            } else {
                format!("✓ You are up to date ({sha}).")
            }
        }
        UpdateStatusState::UpdateAvailable(sha) => {
            if fr {
                format!(
                    "Nouvelle version ({sha}) disponible — cliquez sur « Installer la mise à jour »."
                )
            } else {
                format!(
                    "Update ({sha}) available — click \"Install update\" to install and restart."
                )
            }
        }
        UpdateStatusState::Downloading => {
            if fr {
                "Téléchargement de altf10.exe depuis GitHub Releases...".to_string()
            } else {
                "Downloading altf10.exe from GitHub Releases...".to_string()
            }
        }
        UpdateStatusState::CheckError(err) => {
            if fr {
                format!("Erreur lors de la vérification : {err}")
            } else {
                format!("Update check failed: {err}")
            }
        }
        UpdateStatusState::DownloadError(err) => {
            if fr {
                format!("Échec du téléchargement : {err}")
            } else {
                format!("Download failed: {err}")
            }
        }
        UpdateStatusState::InstallError(err) => {
            if fr {
                format!("Échec de l'installation : {err}")
            } else {
                format!("Install failed: {err}")
            }
        }
    }
}

/// Re-localize the entire Settings window: title, tab buttons, bottom action bar, all 4 tabs
/// (labels, buttons, checkboxes, combo items, hints), hotkey buttons/warnings, and update status.
pub(crate) unsafe fn populate_localized_strings(
    hwnd: HWND,
    st: &mut SettingsState,
    lang: LanguagePref,
    preserve_sel: bool,
) {
    st.lang = lang;
    let fr = is_fr(lang);

    unsafe {
        let _ = SetWindowTextW(hwnd, window_title_w(lang));

        // Tab bar
        set_text_id(hwnd, IDC_TAB_VIDEO, if fr { "Vidéo" } else { "Video" });
        set_text_id(hwnd, IDC_TAB_AUDIO, "Audio");
        set_text_id(hwnd, IDC_TAB_CLIPS, "Clips");
        set_text_id(hwnd, IDC_TAB_SYSTEM, if fr { "Système" } else { "System" });

        // Bottom action bar
        set_text_id(
            hwnd,
            IDC_RESET_DEFAULTS,
            if fr { "Réinitialiser" } else { "Reset Defaults" },
        );
        set_text_id(hwnd, IDC_CANCEL, if fr { "Annuler" } else { "Cancel" });
        set_text_id(hwnd, IDC_SAVE, if fr { "Enregistrer" } else { "Save" });

        // All 4 tabs
        tab_video::localize(hwnd, st, lang, preserve_sel);
        tab_audio::localize(hwnd, st, lang, preserve_sel);
        tab_clips::localize(hwnd, st, lang, preserve_sel);
        tab_system::localize(hwnd, st, lang, preserve_sel);

        // Hotkey button labels + inline collision / rejection warning
        hotkey::refresh_hotkey_ui(hwnd, st);

        // Repaint owner-drawn tabs and hotkey buttons so updated labels render immediately.
        for &id in TAB_BUTTON_IDS.iter().chain(HOTKEY_BTN_IDS.iter()) {
            if let Ok(btn) = GetDlgItem(Some(hwnd), id) {
                let _ = InvalidateRect(Some(btn), None, false);
            }
        }
    }
}
