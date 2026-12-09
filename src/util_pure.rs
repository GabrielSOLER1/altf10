//! Cross-platform pure-Rust utility helpers: SHA-256 (FIPS 180-4), RFC 8259 JSON scanning,
//! release checksum/commit extraction, batch path hardening, verbatim prefix stripping,
//! game/application title & folder/slug sanitization, hotkey formatting, and chime WAV synthesis.

use std::path::Path;

use crate::config::{LanguagePref, MOD_ALT, MOD_CONTROL, MOD_SHIFT, MOD_WIN};

/// Format a duration in seconds compactly, e.g. `150 -> "2m30"`, `60 -> "1m"`, `45 -> "45s"`.
pub fn format_duration_short(secs: u32) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs.is_multiple_of(60) {
        format!("{}m", secs / 60)
    } else {
        format!("{}m{:02}", secs / 60, secs % 60)
    }
}

/// Strip Windows extended-length verbatim path prefixes (`\\?\` and `\\?\UNC\`) so shell tools
/// such as `explorer.exe /select,...`, clipboard `CF_HDROP`, and batch scripts accept the path.
pub fn strip_verbatim_prefix(path: &Path) -> String {
    let raw = path.to_string_lossy();
    if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        raw.into_owned()
    }
}

/// Normalize a user-supplied executable entry (path or filename, optional `.exe`) into a
/// lowercase stem for case-insensitive matching against process image stems.
pub fn normalize_exe_stem(entry: &str) -> String {
    let trimmed = entry.trim();
    let base = trimmed.rsplit(['\\', '/']).next().unwrap_or(trimmed).trim();
    let lower = base.to_ascii_lowercase();
    lower.strip_suffix(".exe").unwrap_or(&lower).to_string()
}

pub fn exe_list_matches(list: &[String], lower_stem: &str) -> bool {
    list.iter().any(|entry| {
        let norm = normalize_exe_stem(entry);
        !norm.is_empty() && norm == lower_stem
    })
}

pub fn is_known_non_game_exe(lower_stem: &str) -> bool {
    matches!(
        lower_stem,
        "explorer"
            | "searchhost"
            | "searchapp"
            | "startmenuexperiencehost"
            | "shellexperiencehost"
            | "textinputhost"
            | "applicationframehost"
            | "lockapp"
            | "altf10"
            | "chrome"
            | "msedge"
            | "firefox"
            | "brave"
            | "opera"
            | "vivaldi"
            | "librewolf"
            | "zen"
            | "discord"
            | "discordptb"
            | "discordcanary"
            | "slack"
            | "teams"
            | "ms-teams"
            | "spotify"
            | "code"
            | "devenv"
            | "windowsterminal"
            | "cmd"
            | "powershell"
            | "pwsh"
            | "notepad"
            | "vlc"
            | "mpv"
            | "mpc-hc64"
            | "mpc-hc"
            | "mpc-be64"
            | "mpc-be"
            | "potplayermini64"
            | "potplayermini"
            | "kodi"
            | "obs64"
            | "taskmgr"
    )
}

/// Curated clean display names for popular games whose exe stems or PE metadata are cryptic.
pub fn known_game_name(lower_stem: &str) -> Option<&'static str> {
    let name = match lower_stem {
        "valorant-win64-shipping" | "valorant" => "VALORANT",
        "cs2" => "Counter-Strike 2",
        "league of legends" => "League of Legends",
        "dota2" => "Dota 2",
        "r5apex" | "r5apex_dx12" => "Apex Legends",
        "fortniteclient-win64-shipping" => "Fortnite",
        "overwatch" => "Overwatch 2",
        "rocketleague" => "Rocket League",
        "tslgame" => "PUBG",
        "rainbowsix" | "rainbowsix_dx11" | "rainbowsix_vulkan" => "Rainbow Six Siege",
        "escapefromtarkov" => "Escape from Tarkov",
        "eldenring" => "Elden Ring",
        "cyberpunk2077" => "Cyberpunk 2077",
        "gta5" | "gta5_enhanced" => "GTA V",
        "rustclient" => "Rust",
        "marvel-win64-shipping" => "Marvel Rivals",
        "deadbydaylight-win64-shipping" => "Dead by Daylight",
        "cod" => "Call of Duty",
        "minecraft.windows" => "Minecraft",
        "bg3" | "bg3_dx11" => "Baldur's Gate 3",
        "helldivers2" => "Helldivers 2",
        "palworld-win64-shipping" => "Palworld",
        "destiny2" => "Destiny 2",
        "warframe.x64" => "Warframe",
        "genshinimpact" => "Genshin Impact",
        "starrail" => "Honkai Star Rail",
        "zenlesszonezero" => "Zenless Zone Zero",
        "worldofwarcraft" | "wow" | "wowclassic" => "World of Warcraft",
        "ffxiv_dx11" => "Final Fantasy XIV",
        _ => return None,
    };
    Some(name)
}

pub fn is_generic_runtime(lower_stem: &str) -> bool {
    matches!(
        lower_stem,
        "javaw"
            | "java"
            | "electron"
            | "python"
            | "pythonw"
            | "nw"
            | "retroarch"
            | "dolphin"
            | "ryujinx"
            | "yuzu"
            | "cemu"
            | "pcsx2"
    )
}

pub fn default_desktop_folder(language: LanguagePref) -> (&'static str, &'static str) {
    match language {
        LanguagePref::Fr => ("Bureau", "bureau"),
        LanguagePref::En => ("Desktop", "desktop"),
    }
}

pub fn clean_window_title(raw: &str, fallback_folder: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("minecraft") {
        return Some("Minecraft".to_string());
    }

    // Split on common title separators (`" - "`, `" | "`, `" — "`).
    let mut parts = trimmed
        .split(" - ")
        .flat_map(|p| p.split(" | "))
        .flat_map(|p| p.split(" — "))
        .map(str::trim)
        .filter(|p| !p.is_empty());

    let first = parts.next()?;
    let first_lower = first.to_ascii_lowercase();

    // Emulators typically put their own name first (`"Dolphin 5.0 | Super Smash Bros. Melee"`).
    let chosen = if matches!(
        first_lower.split_whitespace().next().unwrap_or(""),
        "retroarch" | "dolphin" | "ryujinx" | "yuzu" | "cemu" | "pcsx2"
    ) {
        parts.next().unwrap_or(first)
    } else {
        first
    };

    let cleaned = sanitize_folder_name_with_fallback(chosen, fallback_folder);
    if cleaned.eq_ignore_ascii_case(fallback_folder) {
        None
    } else {
        Some(cleaned)
    }
}

pub fn is_generic_pe_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    lower.is_empty()
        || lower.contains("unreal engine")
        || lower.contains("unrealengine")
        || lower.contains("bootstrappackagedgame")
        || lower.contains("openjdk")
        || lower.contains("java(tm)")
        || lower == "unity"
        || lower == "unityplayer"
        || lower == "shipping"
        || lower == "game"
        || lower == "application"
        || lower.contains("windows operating system")
}

pub fn clean_exe_stem(stem: &str) -> String {
    let mut s = stem.trim().to_string();
    for suffix in [
        "-Win64-Shipping",
        "-Win32-Shipping",
        "_Win64_Shipping",
        "-Shipping",
        "_Shipping",
        "_Win64",
        "-Win64",
        "_x64",
        "-x64",
        "_BE",
        "_EAC",
    ] {
        let cut = s.len().saturating_sub(suffix.len());
        if s.len() > suffix.len()
            && s.is_char_boundary(cut)
            && s[cut..].eq_ignore_ascii_case(suffix)
        {
            s.truncate(cut);
        }
    }
    let cleaned = s.trim_matches(|c: char| c == '-' || c == '_' || c.is_whitespace());
    if cleaned.is_empty() {
        stem.trim().to_string()
    } else {
        cleaned.to_string()
    }
}

pub fn sanitize_folder_name_with_fallback(raw: &str, fallback: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(60));
    let mut prev_space = false;
    for ch in raw.chars() {
        if ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') {
            continue;
        }
        if ch.is_whitespace() {
            if !out.is_empty() && !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
        if out.len() >= 60 {
            break;
        }
    }
    let trimmed = out.trim().trim_end_matches('.');
    if trimmed.is_empty()
        || matches!(
            trimmed.to_ascii_uppercase().as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "COM1" | "LPT1"
        )
    {
        fallback.to_string()
    } else {
        trimmed.to_string()
    }
}

pub fn sanitize_folder_name(raw: &str) -> String {
    sanitize_folder_name_with_fallback(raw, "Desktop")
}

pub fn sanitize_slug(raw: &str) -> String {
    let mut slug = String::with_capacity(raw.len().min(40));
    let mut prev_sep = false;
    for ch in raw.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() {
            slug.push(lower);
            prev_sep = false;
        } else if (lower == '-' || lower == '_' || lower == ' ') && !slug.is_empty() && !prev_sep {
            slug.push(if lower == ' ' { '-' } else { lower });
            prev_sep = true;
        }
        if slug.len() >= 40 {
            break;
        }
    }
    let trimmed = slug.trim_matches(|c| c == '-' || c == '_');
    if trimmed.is_empty() {
        "clip".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Parse an `https://host/path` URL into `(host, path_with_leading_slash)`.
pub fn parse_https_url(url: &str) -> Result<(&str, String), String> {
    let without_scheme = url
        .strip_prefix("https://")
        .ok_or_else(|| "Only HTTPS URLs are permitted".to_string())?;
    let (host, rel_path) = match without_scheme.split_once('/') {
        Some((h, p)) => (h, format!("/{p}")),
        None => (without_scheme, "/".to_string()),
    };
    if host.is_empty() || host.contains(['\\', '@', ' ', '\r', '\n']) {
        return Err("Malformed HTTPS host".to_string());
    }
    Ok((host, rel_path))
}

/// Extract the 7-char commit SHA from a GitHub Release JSON payload:
/// prefers ``commit `XXXXXXX` `` inside `"body"`, then falls back to `"target_commitish"`.
pub fn extract_release_commit_sha(json: &str) -> Option<String> {
    if let Some(body) = extract_json_string(json, "body") {
        let lower = body.to_ascii_lowercase();
        if let Some(pos) = lower.find("commit `") {
            let after = &body[pos + "commit `".len()..];
            if let Some(end) = after.find('`') {
                let candidate = after[..end].trim();
                if candidate.len() >= 7
                    && candidate.is_char_boundary(7)
                    && candidate[..7].bytes().all(|b| b.is_ascii_hexdigit())
                {
                    return Some(candidate[..7].to_ascii_lowercase());
                }
            }
        }
    }

    if let Some(target) = extract_json_string(json, "target_commitish") {
        let t = target.trim();
        if t.len() >= 7
            && t.is_char_boundary(7)
            && t[..7].bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Some(t[..7].to_ascii_lowercase());
        }
    }

    None
}

/// Minimal, zero-dependency RFC 8259 JSON scanner for GitHub Release payloads.
struct JsonScanner<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonScanner<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src,
            bytes: src.as_bytes(),
            pos: 0,
        }
    }

    fn skip_ws(&mut self) {
        while let Some(&b) = self.bytes.get(self.pos) {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn parse_hex4(&mut self) -> Option<u16> {
        let slice = self.src.get(self.pos..self.pos + 4)?;
        let val = u16::from_str_radix(slice, 16).ok()?;
        self.pos += 4;
        Some(val)
    }

    /// Parse a JSON string literal starting at the opening `"`.
    /// Properly decodes standard escapes and `\uXXXX` (including UTF-16 surrogate pairs).
    fn parse_string(&mut self) -> Option<String> {
        if self.peek() != Some(b'"') {
            return None;
        }
        self.pos += 1;
        let mut out = String::new();
        let mut chunk_start = self.pos;

        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b'"' => {
                    out.push_str(&self.src[chunk_start..self.pos]);
                    self.pos += 1;
                    return Some(out);
                }
                b'\\' => {
                    out.push_str(&self.src[chunk_start..self.pos]);
                    self.pos += 1;
                    let esc = *self.bytes.get(self.pos)?;
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000C}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let u1 = self.parse_hex4()?;
                            if (0xD800..=0xDBFF).contains(&u1) {
                                // High surrogate: consume paired low surrogate `\uDC00..=\uDFFF` if present.
                                if self.bytes.get(self.pos..self.pos + 2) == Some(b"\\u") {
                                    let saved = self.pos;
                                    self.pos += 2;
                                    if let Some(u2) = self.parse_hex4()
                                        && (0xDC00..=0xDFFF).contains(&u2)
                                    {
                                        let cp = 0x10000
                                            + (((u1 as u32 - 0xD800) << 10)
                                                | (u2 as u32 - 0xDC00));
                                        out.push(char::from_u32(cp).unwrap_or('\u{FFFD}'));
                                    } else {
                                        self.pos = saved;
                                        out.push('\u{FFFD}');
                                    }
                                } else {
                                    out.push('\u{FFFD}');
                                }
                            } else if (0xDC00..=0xDFFF).contains(&u1) {
                                out.push('\u{FFFD}');
                            } else {
                                out.push(char::from_u32(u1 as u32).unwrap_or('\u{FFFD}'));
                            }
                        }
                        _ => return None,
                    }
                    chunk_start = self.pos;
                }
                b if b < 0x20 => return None,
                _ => self.pos += 1,
            }
        }
        None
    }

    fn skip_string(&mut self) -> bool {
        if self.peek() != Some(b'"') {
            return false;
        }
        self.pos += 1;
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b'"' => {
                    self.pos += 1;
                    return true;
                }
                b'\\' => {
                    self.pos += 2;
                }
                _ => self.pos += 1,
            }
        }
        false
    }

    fn skip_value(&mut self, depth: usize) -> bool {
        if depth > 64 {
            return false;
        }
        self.skip_ws();
        match self.peek() {
            Some(b'"') => self.skip_string(),
            Some(b'{') => {
                self.pos += 1;
                self.skip_ws();
                if self.peek() == Some(b'}') {
                    self.pos += 1;
                    return true;
                }
                loop {
                    self.skip_ws();
                    if !self.skip_string() {
                        return false;
                    }
                    self.skip_ws();
                    if self.peek() != Some(b':') {
                        return false;
                    }
                    self.pos += 1;
                    if !self.skip_value(depth + 1) {
                        return false;
                    }
                    self.skip_ws();
                    match self.peek() {
                        Some(b',') => self.pos += 1,
                        Some(b'}') => {
                            self.pos += 1;
                            return true;
                        }
                        _ => return false,
                    }
                }
            }
            Some(b'[') => {
                self.pos += 1;
                self.skip_ws();
                if self.peek() == Some(b']') {
                    self.pos += 1;
                    return true;
                }
                loop {
                    if !self.skip_value(depth + 1) {
                        return false;
                    }
                    self.skip_ws();
                    match self.peek() {
                        Some(b',') => self.pos += 1,
                        Some(b']') => {
                            self.pos += 1;
                            return true;
                        }
                        _ => return false,
                    }
                }
            }
            Some(b't') if self.bytes.get(self.pos..self.pos + 4) == Some(b"true") => {
                self.pos += 4;
                true
            }
            Some(b'f') if self.bytes.get(self.pos..self.pos + 5) == Some(b"false") => {
                self.pos += 5;
                true
            }
            Some(b'n') if self.bytes.get(self.pos..self.pos + 4) == Some(b"null") => {
                self.pos += 4;
                true
            }
            Some(b'-' | b'0'..=b'9') => {
                while let Some(&b) = self.bytes.get(self.pos) {
                    if matches!(b, b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9') {
                        self.pos += 1;
                    } else {
                        break;
                    }
                }
                true
            }
            _ => false,
        }
    }
}

/// Extract a top-level JSON string field by exact object key (never matching substrings inside
/// string values like `"body"` or nested objects like `"author"`).
pub fn extract_json_string(json: &str, key: &str) -> Option<String> {
    let mut sc = JsonScanner::new(json);
    sc.skip_ws();
    if sc.peek() != Some(b'{') {
        return None;
    }
    sc.pos += 1;
    sc.skip_ws();
    if sc.peek() == Some(b'}') {
        return None;
    }
    loop {
        sc.skip_ws();
        let field = sc.parse_string()?;
        sc.skip_ws();
        if sc.peek() != Some(b':') {
            return None;
        }
        sc.pos += 1;
        sc.skip_ws();
        if field == key {
            if sc.peek() == Some(b'"') {
                return sc.parse_string();
            }
            if !sc.skip_value(0) {
                return None;
            }
        } else if !sc.skip_value(0) {
            return None;
        }
        sc.skip_ws();
        match sc.peek() {
            Some(b',') => sc.pos += 1,
            Some(b'}') => return None,
            _ => return None,
        }
    }
}

/// Inspect the top-level `"assets"` array of a GitHub Release JSON payload for an
/// `altf10.exe.sha256` (preferred) or `sha256sums.txt` (fallback) HTTPS download URL.
pub fn extract_release_checksum_asset_url(json: &str) -> Option<(String, String)> {
    let mut sc = JsonScanner::new(json);
    sc.skip_ws();
    if sc.peek() != Some(b'{') {
        return None;
    }
    sc.pos += 1;
    sc.skip_ws();
    if sc.peek() == Some(b'}') {
        return None;
    }
    loop {
        sc.skip_ws();
        let field = sc.parse_string()?;
        sc.skip_ws();
        if sc.peek() != Some(b':') {
            return None;
        }
        sc.pos += 1;
        sc.skip_ws();
        if field == "assets" && sc.peek() == Some(b'[') {
            sc.pos += 1;
            sc.skip_ws();
            if sc.peek() == Some(b']') {
                return None;
            }
            let mut fallback: Option<(String, String)> = None;
            loop {
                sc.skip_ws();
                if sc.peek() == Some(b'{') {
                    let mut name: Option<String> = None;
                    let mut dl_url: Option<String> = None;
                    sc.pos += 1;
                    sc.skip_ws();
                    if sc.peek() != Some(b'}') {
                        loop {
                            sc.skip_ws();
                            let k = sc.parse_string()?;
                            sc.skip_ws();
                            if sc.peek() != Some(b':') {
                                return None;
                            }
                            sc.pos += 1;
                            sc.skip_ws();
                            if k == "name" && sc.peek() == Some(b'"') {
                                name = sc.parse_string();
                            } else if k == "browser_download_url" && sc.peek() == Some(b'"') {
                                dl_url = sc.parse_string();
                            } else if !sc.skip_value(0) {
                                return None;
                            }
                            sc.skip_ws();
                            match sc.peek() {
                                Some(b',') => sc.pos += 1,
                                Some(b'}') => {
                                    sc.pos += 1;
                                    break;
                                }
                                _ => return None,
                            }
                        }
                    } else {
                        sc.pos += 1;
                    }
                    if let (Some(n), Some(u)) = (name, dl_url)
                        && u.starts_with("https://")
                    {
                        if n.eq_ignore_ascii_case("altf10.exe.sha256") {
                            return Some((n, u));
                        }
                        if n.eq_ignore_ascii_case("sha256sums.txt") && fallback.is_none() {
                            fallback = Some((n, u));
                        }
                    }
                } else if !sc.skip_value(0) {
                    return None;
                }
                sc.skip_ws();
                match sc.peek() {
                    Some(b',') => sc.pos += 1,
                    Some(b']') => return fallback,
                    _ => return fallback,
                }
            }
        } else if !sc.skip_value(0) {
            return None;
        }
        sc.skip_ws();
        match sc.peek() {
            Some(b',') => sc.pos += 1,
            Some(b'}') => return None,
            _ => return None,
        }
    }
}

/// Alias for [`extract_release_checksum_asset_url`].
#[inline]
pub fn find_checksum_asset_url(json: &str) -> Option<(String, String)> {
    extract_release_checksum_asset_url(json)
}

pub fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Parse an expected 64-char lowercase SHA-256 hex digest for `altf10.exe` from either a single
/// checksum file (`altf10.exe.sha256`) or a multi-entry `sha256sums.txt` manifest.
pub fn parse_expected_sha256(text: &str, asset_name: &str) -> Option<String> {
    let single_target = asset_name.eq_ignore_ascii_case("altf10.exe.sha256");
    let mut bare_hash: Option<String> = None;

    for raw_line in text.lines() {
        let line = raw_line.trim().trim_start_matches('\u{FEFF}');
        if line.is_empty() || line.starts_with('#') {
            continue;
        }

        // BSD format: `SHA256 (altf10.exe) = <hex>`
        if let Some(rest) = line
            .strip_prefix("SHA256")
            .or_else(|| line.strip_prefix("sha256"))
            && let Some((lhs, rhs)) = rest.split_once('=')
        {
            let hash = rhs.trim();
            let fname = lhs.trim().trim_start_matches('(').trim_end_matches(')').trim();
            let fname = fname.trim_start_matches("./").trim_start_matches(".\\");
            if is_sha256_hex(hash) && fname.eq_ignore_ascii_case("altf10.exe") {
                return Some(hash.to_ascii_lowercase());
            }
            continue;
        }

        // Standard `sha256sum` format: `<hex>  altf10.exe`, `<hex> *altf10.exe`, or bare `<hex>`.
        let mut parts = line.split_whitespace();
        let Some(first) = parts.next() else {
            continue;
        };
        if !is_sha256_hex(first) {
            continue;
        }
        if let Some(file_token) = parts.next() {
            let clean = file_token
                .trim_start_matches('*')
                .trim_start_matches("./")
                .trim_start_matches(".\\");
            let base = clean.rsplit(['/', '\\']).next().unwrap_or(clean);
            if base.eq_ignore_ascii_case("altf10.exe") {
                return Some(first.to_ascii_lowercase());
            }
        } else if single_target && bare_hash.is_none() {
            bare_hash = Some(first.to_ascii_lowercase());
        }
    }

    bare_hash
}

/// Zero-dependency pure-Rust streaming SHA-256 implementation (FIPS 180-4).
pub struct Sha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_bytes: u64,
}

impl Default for Sha256 {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha256 {
    const H0: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];

    const K: [u32; 64] = [
        0x428a_2f98, 0x7137_4491, 0xb5c0_fbcf, 0xe9b5_dba5, 0x3956_c25b, 0x59f1_11f1, 0x923f_82a4,
        0xab1c_5ed5, 0xd807_aa98, 0x1283_5b01, 0x2431_85be, 0x550c_7dc3, 0x72be_5d74, 0x80de_b1fe,
        0x9bdc_06a7, 0xc19b_f174, 0xe49b_69c1, 0xefbe_4786, 0x0fc1_9dc6, 0x240c_a1cc, 0x2de9_2c6f,
        0x4a74_84aa, 0x5cb0_a9dc, 0x76f9_88da, 0x983e_5152, 0xa831_c66d, 0xb003_27c8, 0xbf59_7fc7,
        0xc6e0_0bf3, 0xd5a7_9147, 0x06ca_6351, 0x1429_2967, 0x27b7_0a85, 0x2e1b_2138, 0x4d2c_6dfc,
        0x5338_0d13, 0x650a_7354, 0x766a_0abb, 0x81c2_c92e, 0x9272_2c85, 0xa2bf_e8a1, 0xa81a_664b,
        0xc24b_8b70, 0xc76c_51a3, 0xd192_e819, 0xd699_0624, 0xf40e_3585, 0x106a_a070, 0x19a4_c116,
        0x1e37_6c08, 0x2748_774c, 0x34b0_bcb5, 0x391c_0cb3, 0x4ed8_aa4a, 0x5b9c_ca4f, 0x682e_6ff3,
        0x748f_82ee, 0x78a5_636f, 0x84c8_7814, 0x8cc7_0208, 0x90be_fffa, 0xa450_6ceb, 0xbef9_a3f7,
        0xc671_78f2,
    ];

    pub fn new() -> Self {
        Self {
            state: Self::H0,
            buf: [0u8; 64],
            buf_len: 0,
            total_bytes: 0,
        }
    }

    fn compress(state: &mut [u32; 8], block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
        for (&k_i, &w_i) in Self::K.iter().zip(w.iter()) {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(k_i)
                .wrapping_add(w_i);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
        state[5] = state[5].wrapping_add(f);
        state[6] = state[6].wrapping_add(g);
        state[7] = state[7].wrapping_add(h);
    }

    pub fn update(&mut self, mut data: &[u8]) {
        self.total_bytes = self.total_bytes.saturating_add(data.len() as u64);

        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                Self::compress(&mut self.state, &self.buf);
                self.buf_len = 0;
            }
        }

        while data.len() >= 64 {
            let block: &[u8; 64] = data[..64].try_into().unwrap();
            Self::compress(&mut self.state, block);
            data = &data[64..];
        }

        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    pub fn finalize(mut self) -> [u8; 32] {
        let bit_len = self.total_bytes.wrapping_mul(8);
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;

        if self.buf_len > 56 {
            self.buf[self.buf_len..64].fill(0);
            Self::compress(&mut self.state, &self.buf);
            self.buf_len = 0;
        }
        self.buf[self.buf_len..56].fill(0);
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        Self::compress(&mut self.state, &self.buf);

        let mut out = [0u8; 32];
        for (i, word) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    pub fn finalize_hex(self) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let digest = self.finalize();
        let mut s = String::with_capacity(64);
        for b in digest {
            s.push(HEX[(b >> 4) as usize] as char);
            s.push(HEX[(b & 0x0F) as usize] as char);
        }
        s
    }
}

pub fn clean_batch_path(path: &Path) -> Result<String, String> {
    let stripped = strip_verbatim_prefix(path);
    if stripped.is_empty()
        || stripped.chars().any(|c| {
            c.is_control()
                || matches!(c, '"' | '^' | '!' | '&' | '|' | '<' | '>')
        })
    {
        return Err("Unsupported characters in executable path".to_string());
    }
    // Escape `%` for batch `set "VAR=..."` expansion safety (delayed expansion is disabled).
    Ok(stripped.replace('%', "%%"))
}

/// Synthesize a crisp, gentle 185 ms 16-bit PCM mono 44.1 kHz two-note chime (C6 -> E6).
pub fn build_chime_wav() -> Vec<u8> {
    const SAMPLE_RATE: u32 = 44_100;
    const DURATION_MS: u32 = 185;
    const NUM_SAMPLES: usize = (SAMPLE_RATE * DURATION_MS / 1000) as usize;
    const DATA_BYTES: u32 = (NUM_SAMPLES * 2) as u32;

    let mut wav = Vec::with_capacity(44 + DATA_BYTES as usize);
    // RIFF header
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + DATA_BYTES).to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    // fmt chunk
    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16u32.to_le_bytes()); // PCM chunk size
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM format
    wav.extend_from_slice(&1u16.to_le_bytes()); // mono
    wav.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
    wav.extend_from_slice(&(SAMPLE_RATE * 2).to_le_bytes()); // byte rate
    wav.extend_from_slice(&2u16.to_le_bytes()); // block align
    wav.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    // data chunk
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&DATA_BYTES.to_le_bytes());

    let tau = std::f64::consts::TAU;
    let f1 = 1046.50; // C6
    let f2 = 1318.51; // E6
    let second_start = 0.068; // 68 ms overlap

    for i in 0..NUM_SAMPLES {
        let t = i as f64 / SAMPLE_RATE as f64;
        let mut s = 0.0f64;

        // First note: soft sine + subtle octave shimmer
        if t < 0.135 {
            let env = (1.0 - (-t / 0.006).exp()) * (-t / 0.042).exp();
            s += env * (0.85 * (tau * f1 * t).sin() + 0.15 * (tau * f1 * 2.0 * t).sin());
        }

        // Second note: bright warm resolution
        if t >= second_start {
            let t2 = t - second_start;
            let env2 = (1.0 - (-t2 / 0.006).exp()) * (-t2 / 0.052).exp();
            s += env2 * (0.88 * (tau * f2 * t2).sin() + 0.12 * (tau * f2 * 2.0 * t2).sin());
        }

        // Smooth fade-out on the final 8 ms to guarantee zero pop
        let rem = (NUM_SAMPLES - 1 - i) as f64 / SAMPLE_RATE as f64;
        if rem < 0.008 {
            s *= rem / 0.008;
        }

        let sample = (s * 0.22 * i16::MAX as f64).clamp(i16::MIN as f64, i16::MAX as f64) as i16;
        wav.extend_from_slice(&sample.to_le_bytes());
    }

    wav
}

pub fn vk_to_name_pure(vk: u32) -> Option<String> {
    let s = match vk {
        0x70..=0x87 => format!("F{}", vk - 0x70 + 1),
        0x30..=0x39 => ((vk as u8) as char).to_string(),
        0x41..=0x5A => ((vk as u8) as char).to_string(),
        0x60..=0x69 => format!("Num{}", vk - 0x60),
        0x20 => "Space".to_string(),
        0x21 => "PageUp".to_string(),
        0x22 => "PageDown".to_string(),
        0x23 => "End".to_string(),
        0x24 => "Home".to_string(),
        0x25 => "Left".to_string(),
        0x26 => "Up".to_string(),
        0x27 => "Right".to_string(),
        0x28 => "Down".to_string(),
        0x2C => "PrintScreen".to_string(),
        0x2D => "Insert".to_string(),
        0x2E => "Delete".to_string(),
        0x13 => "Pause".to_string(),
        0x91 => "ScrollLock".to_string(),
        0x6A => "Num*".to_string(),
        0x6B => "Num+".to_string(),
        0x6D => "Num-".to_string(),
        0x6E => "Num.".to_string(),
        0x6F => "Num/".to_string(),
        0xC0 => "`".to_string(),
        0xBD => "-".to_string(),
        0xBB => "=".to_string(),
        0xDB => "[".to_string(),
        0xDD => "]".to_string(),
        0xDC => "\\".to_string(),
        0xBA => ";".to_string(),
        0xDE => "'".to_string(),
        0xBC => ",".to_string(),
        0xBE => ".".to_string(),
        0xBF => "/".to_string(),
        _ => return None,
    };
    Some(s)
}

/// Format a Win32 hotkey `(mods, vk)` using a platform-provided fallback for unknown VKs.
pub fn format_hotkey_with<F>(mods: u32, vk: u32, fallback_vk_name: F) -> String
where
    F: FnOnce(u32) -> String,
{
    let mut parts: Vec<String> = Vec::with_capacity(5);
    if mods & MOD_CONTROL != 0 {
        parts.push("Ctrl".to_string());
    }
    if mods & MOD_ALT != 0 {
        parts.push("Alt".to_string());
    }
    if mods & MOD_SHIFT != 0 {
        parts.push("Shift".to_string());
    }
    if mods & MOD_WIN != 0 {
        parts.push("Win".to_string());
    }
    parts.push(vk_to_name_pure(vk).unwrap_or_else(|| fallback_vk_name(vk)));
    parts.join("+")
}

/// Format a Win32 hotkey `(mods, vk)` into a human-readable label like `"Alt+F10"` or `"Ctrl+Alt+F9"`.
pub fn format_hotkey(mods: u32, vk: u32) -> String {
    format_hotkey_with(mods, vk, |k| format!("0x{k:02X}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sha256_hex(data: &[u8]) -> String {
        let mut h = Sha256::new();
        h.update(data);
        h.finalize_hex()
    }

    #[test]
    fn sha256_matches_fips_180_4_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );

        // 56-byte boundary (padding spills into a second 64-byte compression block).
        assert_eq!(
            sha256_hex(&[b'a'; 56]),
            "b35439a4ac6f0948b6d6f9e3c6af0f5f590ce20f1bde7090ef7970686ec6738a"
        );

        // Multi-chunk streaming check across block boundaries (1000 * 'a' NIST vector).
        let mut h = Sha256::new();
        let payload = vec![b'a'; 1000];
        for chunk in payload.chunks(17) {
            h.update(chunk);
        }
        assert_eq!(
            h.finalize_hex(),
            "41edece42d63e8d9bf515a9ba6932e1c20cbc9f5a5d134645adb5db1b9737ea3"
        );
    }

    #[test]
    fn extract_json_string_ignores_nested_and_body_substrings_and_decodes_unicode() {
        let json = r#"{
            "author": { "html_url": "https://github.com/wrong" },
            "nested_arr": [ { "html_url": "https://github.com/wrong2" } ],
            "num": 42,
            "flag": true,
            "empty": null,
            "body": "Notes: \"html_url\": \"https://evil.example\" and \u00e9 \uD83D\uDE80 \b\f\n\r\t\/\\ commit `1234abc`",
            "html_url": "https://github.com/gabbackx/altf10/releases/tag/latest",
            "target_commitish": "deadbee"
        }"#;

        assert_eq!(
            extract_json_string(json, "html_url").as_deref(),
            Some("https://github.com/gabbackx/altf10/releases/tag/latest")
        );
        // Key boundaries: must not match prefix `"html"` or non-string `"num"`/`"flag"`/`"empty"`.
        assert_eq!(extract_json_string(json, "html"), None);
        assert_eq!(extract_json_string(json, "num"), None);
        assert_eq!(extract_json_string(json, "flag"), None);
        assert_eq!(extract_json_string(json, "empty"), None);

        let body = extract_json_string(json, "body").unwrap();
        assert!(body.contains("é"));
        assert!(body.contains("🚀"));
        assert!(body.contains('\n'));
        assert!(body.contains('\t'));
        assert_eq!(extract_release_commit_sha(json).as_deref(), Some("1234abc"));

        // Lone/unpaired surrogates decode safely to U+FFFD without panicking.
        let lone_surrogate = r#"{"msg": "\uD83Dhello \uDC00"}"#;
        let msg = extract_json_string(lone_surrogate, "msg").unwrap();
        assert_eq!(msg, "\u{FFFD}hello \u{FFFD}");

        // Fallback to `target_commitish` when body lacks `commit \`...\``.
        let fallback_json = r#"{"body": "Release notes", "target_commitish": "ABCDEF12345"}"#;
        assert_eq!(
            extract_release_commit_sha(fallback_json).as_deref(),
            Some("abcdef1")
        );
    }

    #[test]
    fn extract_checksum_asset_and_parse_formats() {
        let json = r#"{
            "assets": [
                { "name": "altf10.exe", "browser_download_url": "https://example.com/altf10.exe" },
                { "name": "sha256sums.txt", "browser_download_url": "https://example.com/sha256sums.txt" },
                { "name": "altf10.exe.sha256", "browser_download_url": "https://example.com/altf10.exe.sha256" }
            ]
        }"#;
        assert_eq!(
            find_checksum_asset_url(json),
            Some((
                "altf10.exe.sha256".to_string(),
                "https://example.com/altf10.exe.sha256".to_string()
            ))
        );

        // Non-HTTPS download URLs must be ignored.
        let http_only = r#"{
            "assets": [
                { "name": "altf10.exe.sha256", "browser_download_url": "http://insecure.example/altf10.exe.sha256" },
                { "name": "sha256sums.txt", "browser_download_url": "https://example.com/sha256sums.txt" }
            ]
        }"#;
        assert_eq!(
            find_checksum_asset_url(http_only),
            Some((
                "sha256sums.txt".to_string(),
                "https://example.com/sha256sums.txt".to_string()
            ))
        );

        let digest = "BA7816BF8F01CFEA414140DE5DAE2223B00361A396177A9CB410FF61F20015AD";
        assert_eq!(
            parse_expected_sha256(digest, "altf10.exe.sha256").as_deref(),
            Some("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
        );
        let sums = format!(
            "# comment\n\
             0000000000000000000000000000000000000000000000000000000000000000  other.exe\n\
             {digest} *./altf10.exe\n"
        );
        assert_eq!(
            parse_expected_sha256(&sums, "sha256sums.txt").as_deref(),
            Some("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
        );

        // BSD checksum format + UTF-8 BOM handling.
        let bsd = format!("\u{FEFF}SHA256 (altf10.exe) = {digest}\n");
        assert_eq!(
            parse_expected_sha256(&bsd, "sha256sums.txt").as_deref(),
            Some("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
        );
    }

    #[test]
    fn clean_batch_path_and_strip_verbatim() {
        assert_eq!(
            strip_verbatim_prefix(Path::new(r"\\?\C:\Clips\clip.mp4")),
            r"C:\Clips\clip.mp4"
        );
        assert_eq!(
            strip_verbatim_prefix(Path::new(r"\\?\UNC\server\share\clip.mp4")),
            r"\\server\share\clip.mp4"
        );
        assert_eq!(
            strip_verbatim_prefix(Path::new(r"C:\Normal\path.exe")),
            r"C:\Normal\path.exe"
        );

        assert_eq!(
            clean_batch_path(Path::new(r"C:\Program Files (x86)\altf10\altf10.exe")).unwrap(),
            r"C:\Program Files (x86)\altf10\altf10.exe"
        );
        // `%` must be doubled for batch safety.
        assert_eq!(
            clean_batch_path(Path::new(r"C:\100%Games\altf10.exe")).unwrap(),
            r"C:\100%%Games\altf10.exe"
        );
        // Metacharacters and control characters must be rejected.
        for bad in [
            r"C:\bad^path\altf10.exe",
            r"C:\bad!path\altf10.exe",
            r"C:\bad&path\altf10.exe",
            r"C:\bad|path\altf10.exe",
            r"C:\bad<path\altf10.exe",
            r"C:\bad>path\altf10.exe",
            "C:\\bad\"path\\altf10.exe",
            "C:\\bad\npath\\altf10.exe",
            "",
        ] {
            assert!(
                clean_batch_path(Path::new(bad)).is_err(),
                "expected rejection for {bad:?}"
            );
        }
    }

    #[test]
    fn games_only_exclusions_and_known_games() {
        for blocked in [
            "mpc-hc64",
            "mpc-hc",
            "mpc-be64",
            "potplayermini64",
            "potplayermini",
            "kodi",
            "librewolf",
            "zen",
            "searchapp",
            "textinputhost",
            "applicationframehost",
            "chrome",
            "discord",
            "obs64",
        ] {
            assert!(
                is_known_non_game_exe(blocked),
                "expected {blocked} to be excluded as non-game"
            );
        }
        assert!(!is_known_non_game_exe("cs2"));
        assert!(!is_known_non_game_exe("eldenring"));

        assert_eq!(known_game_name("valorant-win64-shipping"), Some("VALORANT"));
        assert_eq!(known_game_name("cs2"), Some("Counter-Strike 2"));
        assert_eq!(known_game_name("r5apex_dx12"), Some("Apex Legends"));
        assert_eq!(known_game_name("minecraft.windows"), Some("Minecraft"));
        assert_eq!(known_game_name("unknown_indie"), None);

        let list = vec![
            "MyGame.EXE".to_string(),
            r"C:\Games\CustomApp.exe".to_string(),
            "  spaced  ".to_string(),
        ];
        assert!(exe_list_matches(&list, "mygame"));
        assert!(exe_list_matches(&list, "customapp"));
        assert!(exe_list_matches(&list, "spaced"));
        assert!(!exe_list_matches(&list, "other"));
    }

    #[test]
    fn title_exe_folder_and_slug_sanitization() {
        assert_eq!(
            clean_window_title("Minecraft* 1.21.4 - Singleplayer", "Desktop").as_deref(),
            Some("Minecraft")
        );
        assert_eq!(
            clean_window_title("Dolphin 5.0 | Super Smash Bros. Melee", "Desktop").as_deref(),
            Some("Super Smash Bros. Melee")
        );
        assert_eq!(
            clean_window_title("Hades II — v1.0", "Desktop").as_deref(),
            Some("Hades II")
        );
        assert_eq!(clean_window_title("   ", "Desktop"), None);
        assert_eq!(clean_window_title("Desktop", "Desktop"), None);

        assert_eq!(clean_exe_stem("Hades2-Win64-Shipping"), "Hades2");
        assert_eq!(clean_exe_stem("Game_EAC"), "Game");
        assert_eq!(clean_exe_stem("Game_x64"), "Game");
        assert_eq!(clean_exe_stem("cs2"), "cs2");

        assert_eq!(
            sanitize_folder_name("My: Game/Title? *Test*..."),
            "My GameTitle Test"
        );
        assert_eq!(sanitize_folder_name("CON"), "Desktop");
        assert_eq!(sanitize_folder_name("nul"), "Desktop");
        assert_eq!(sanitize_folder_name("   "), "Desktop");

        assert_eq!(sanitize_slug("Counter-Strike 2!"), "counter-strike-2");
        assert_eq!(sanitize_slug("Baldur's Gate 3"), "baldurs-gate-3");
        assert_eq!(sanitize_slug("!!!"), "clip");
    }

    #[test]
    fn duration_hotkey_and_chime_wav_validity() {
        assert_eq!(format_duration_short(0), "0s");
        assert_eq!(format_duration_short(45), "45s");
        assert_eq!(format_duration_short(60), "1m");
        assert_eq!(format_duration_short(150), "2m30");
        assert_eq!(format_duration_short(125), "2m05");

        assert_eq!(format_hotkey(MOD_ALT, 0x79), "Alt+F10");
        assert_eq!(
            format_hotkey(MOD_CONTROL | MOD_ALT | MOD_SHIFT, 0x41),
            "Ctrl+Alt+Shift+A"
        );
        assert_eq!(format_hotkey(MOD_WIN, 0x20), "Win+Space");
        assert_eq!(format_hotkey(0, 0x6A), "Num*");
        assert_eq!(format_hotkey(MOD_ALT, 0xFE), "Alt+0xFE");

        let wav = build_chime_wav();
        assert!(wav.len() > 44);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(&wav[12..16], b"fmt ");
        let riff_size = u32::from_le_bytes([wav[4], wav[5], wav[6], wav[7]]);
        assert_eq!(riff_size as usize + 8, wav.len());
        let pcm_fmt = u16::from_le_bytes([wav[20], wav[21]]);
        let channels = u16::from_le_bytes([wav[22], wav[23]]);
        let sample_rate = u32::from_le_bytes([wav[24], wav[25], wav[26], wav[27]]);
        let bits = u16::from_le_bytes([wav[34], wav[35]]);
        assert_eq!(pcm_fmt, 1);
        assert_eq!(channels, 1);
        assert_eq!(sample_rate, 44_100);
        assert_eq!(bits, 16);
        assert_eq!(&wav[36..40], b"data");
        let data_bytes = u32::from_le_bytes([wav[40], wav[41], wav[42], wav[43]]);
        assert_eq!(44 + data_bytes as usize, wav.len());
        // Chime must contain non-zero audio and end silently at zero-fade.
        assert!(wav[44..].iter().any(|&b| b != 0));
        let last_sample = i16::from_le_bytes([wav[wav.len() - 2], wav[wav.len() - 1]]);
        assert_eq!(last_sample, 0);
    }

    #[test]
    fn utf8_multibyte_boundaries_never_panic() {
        // Byte index 7 lands inside the 2-byte UTF-8 char 'é' (bytes 6..8).
        let json_body = r#"{"body":"commit `abcdefé123`","target_commitish":"abcdefé123"}"#;
        assert_eq!(extract_release_commit_sha(json_body), None);

        // `s.len() - suffix.len()` lands mid-codepoint for multi-byte UTF-8 game stems.
        let cleaned = clean_exe_stem("aé12345");
        assert_eq!(cleaned, "aé12345");
        let cleaned2 = clean_exe_stem("Café-Win64");
        assert_eq!(cleaned2, "Café");
    }
}
