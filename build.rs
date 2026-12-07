//! Build script for `altf10`:
//! 1. Exports `ALTF10_GIT_SHA` (7-char short commit hash) for GitHub update checks (`F3`).
//! 2. On Windows MSVC, generates a zero-dependency Win32 `.res` resource file containing
//!    a multi-size RGBA application icon (`16`, `32`, `48`, `256` px) and standard
//!    `VS_VERSION_INFO`, passing both `.res` and `altf10.manifest` to `link.exe`.

use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=altf10.manifest");
    println!("cargo:rerun-if-changed=.git/HEAD");
    println!("cargo:rerun-if-changed=.git/refs/heads/main");

    let git_sha = detect_git_sha();
    println!("cargo:rustc-env=ALTF10_GIT_SHA={git_sha}");

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();

    if target_os == "windows" && target_env == "msvc" && cfg!(target_os = "windows") {
        let manifest = std::path::Path::new("altf10.manifest")
            .canonicalize()
            .unwrap_or_else(|_| PathBuf::from("altf10.manifest"));
        println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
        println!(
            "cargo:rustc-link-arg-bins=/MANIFESTINPUT:{}",
            manifest.display()
        );

        if let Ok(out_dir) = std::env::var("OUT_DIR") {
            let res_path = PathBuf::from(out_dir).join("altf10.res");
            let res_bytes = build_win32_res_file();
            if std::fs::write(&res_path, res_bytes).is_ok() {
                println!("cargo:rustc-link-arg-bins={}", res_path.display());
            }
        }
    }
}

fn detect_git_sha() -> String {
    if let Ok(sha) = std::env::var("GITHUB_SHA") {
        let trimmed = sha.trim();
        if trimmed.len() >= 7 {
            return trimmed[..7].to_string();
        }
    }
    if let Ok(output) = Command::new("git")
        .args(["rev-parse", "--short=7", "HEAD"])
        .output()
        && output.status.success()
    {
        let s = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if !s.is_empty() {
            return s;
        }
    }
    "dev".to_string()
}

// ---------------------------------------------------------------------------
// Zero-dependency Win32 `.res` builder (RT_ICON + RT_GROUP_ICON + RT_VERSION)
// ---------------------------------------------------------------------------

fn build_win32_res_file() -> Vec<u8> {
    let mut res = Vec::with_capacity(64 * 1024);

    // 1. Standard 32-byte empty Win32 `.res` sentinel header.
    write_res_record(&mut res, 0, 0, 0, &[]);

    // 2. Render crisp multi-resolution RGBA icons (16, 32, 48, 256 px).
    let sizes: [u32; 4] = [16, 32, 48, 256];
    let mut group_entries = Vec::new();
    for (idx, &sz) in sizes.iter().enumerate() {
        let icon_id = (idx + 1) as u16;
        let dib = render_icon_dib(sz);
        // RT_ICON = 3
        write_res_record(&mut res, 3, icon_id, 0x0409, &dib);
        group_entries.push((sz, dib.len() as u32, icon_id));
    }

    // 3. RT_GROUP_ICON = 14, ID = 1.
    let mut grp = Vec::with_capacity(6 + group_entries.len() * 14);
    grp.extend_from_slice(&0u16.to_le_bytes()); // idReserved
    grp.extend_from_slice(&1u16.to_le_bytes()); // idType = ICO
    grp.extend_from_slice(&(group_entries.len() as u16).to_le_bytes());
    for (sz, bytes_in_res, icon_id) in group_entries {
        let dim = if sz >= 256 { 0u8 } else { sz as u8 };
        grp.push(dim); // bWidth
        grp.push(dim); // bHeight
        grp.push(0); // bColorCount
        grp.push(0); // bReserved
        grp.extend_from_slice(&1u16.to_le_bytes()); // wPlanes
        grp.extend_from_slice(&32u16.to_le_bytes()); // wBitCount
        grp.extend_from_slice(&bytes_in_res.to_le_bytes());
        grp.extend_from_slice(&icon_id.to_le_bytes()); // nId
    }
    write_res_record(&mut res, 14, 1, 0x0409, &grp);

    // 4. RT_VERSION = 16, ID = 1.
    let ver = build_version_info();
    write_res_record(&mut res, 16, 1, 0x0409, &ver);

    res
}

fn write_res_record(out: &mut Vec<u8>, res_type: u16, res_id: u16, lang_id: u16, data: &[u8]) {
    let data_size = data.len() as u32;
    let header_size: u32 = 32; // 8 + 4 (type) + 4 (name) + 16 (fixed trailer)
    out.extend_from_slice(&data_size.to_le_bytes());
    out.extend_from_slice(&header_size.to_le_bytes());
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&res_type.to_le_bytes());
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&res_id.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // DataVersion
    out.extend_from_slice(&0x1030u16.to_le_bytes()); // MemoryFlags (MOVEABLE|PURE|DISCARDABLE)
    out.extend_from_slice(&lang_id.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // Version
    out.extend_from_slice(&0u32.to_le_bytes()); // Characteristics
    out.extend_from_slice(data);
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
}

/// Render the `altf10` indigo rounded badge + replay ring icon as a 32bpp Win32 icon DIB.
fn render_icon_dib(size: u32) -> Vec<u8> {
    let s = size as usize;
    let mask_row_bytes = (s.div_ceil(32)) * 4;
    let xor_bytes = s * s * 4;
    let and_bytes = mask_row_bytes * s;

    let mut out = Vec::with_capacity(40 + xor_bytes + and_bytes);
    // BITMAPINFOHEADER (40 bytes), height = 2 * size (XOR + AND masks)
    out.extend_from_slice(&40u32.to_le_bytes()); // biSize
    out.extend_from_slice(&(size as i32).to_le_bytes()); // biWidth
    out.extend_from_slice(&((size * 2) as i32).to_le_bytes()); // biHeight (bottom-up, 2x)
    out.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
    out.extend_from_slice(&32u16.to_le_bytes()); // biBitCount
    out.extend_from_slice(&0u32.to_le_bytes()); // biCompression = BI_RGB
    out.extend_from_slice(&((xor_bytes + and_bytes) as u32).to_le_bytes());
    out.extend_from_slice(&0i32.to_le_bytes()); // biXPelsPerMeter
    out.extend_from_slice(&0i32.to_le_bytes()); // biYPelsPerMeter
    out.extend_from_slice(&0u32.to_le_bytes()); // biClrUsed
    out.extend_from_slice(&0u32.to_le_bytes()); // biClrImportant

    let half = size as f32 * 0.5;
    let scale = size as f32 / 32.0;

    // Bottom-up BGRA pixels.
    for row_bottom in 0..s {
        let y = (s - 1 - row_bottom) as f32 + 0.5;
        for col in 0..s {
            let x = col as f32 + 0.5;
            let dx = (x - half) / scale;
            let dy = (y - half) / scale;

            // Rounded square badge SDF (half-extent 13.5, corner radius 6.5 in 32x32 space).
            let qx = dx.abs() - 7.0;
            let qy = dy.abs() - 7.0;
            let badge_sdf =
                (qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0)) - 6.5;
            let badge_cov = (0.5 - badge_sdf * scale).clamp(0.0, 1.0);

            if badge_cov <= 0.001 {
                out.extend_from_slice(&[0, 0, 0, 0]);
                continue;
            }

            // Indigo gradient background.
            let t = ((dx + dy + 27.0) / 54.0).clamp(0.0, 1.0);
            let mut r = 109.0 + (79.0 - 109.0) * t;
            let mut g = 91.0 + (70.0 - 91.0) * t;
            let mut b = 250.0 + (229.0 - 250.0) * t;

            // Crisp white replay arc + center dot.
            let dist = dx.hypot(dy);
            let angle = dy.atan2(dx);
            let in_gap = angle > -2.35 && angle < -1.15;
            let ring_cov = if !in_gap {
                let d_ring = (dist - 7.8).abs() - 1.55;
                (0.5 - d_ring * scale).clamp(0.0, 1.0)
            } else {
                0.0
            };

            // Arrowhead at top-left of arc (~-2.35 rad).
            let ax = dx + 5.2;
            let ay = dy + 5.6;
            let arrow_cov = (0.5 - (ax.hypot(ay) - 2.3) * scale).clamp(0.0, 1.0);

            // Center dot.
            let dot_cov = (0.5 - (dist - 2.6) * scale).clamp(0.0, 1.0);

            let fg = ring_cov.max(arrow_cov).max(dot_cov);
            r = r * (1.0 - fg) + 255.0 * fg;
            g = g * (1.0 - fg) + 255.0 * fg;
            b = b * (1.0 - fg) + 255.0 * fg;

            let a = (badge_cov * 255.0).round().clamp(0.0, 255.0) as u8;
            out.push(b.round().clamp(0.0, 255.0) as u8);
            out.push(g.round().clamp(0.0, 255.0) as u8);
            out.push(r.round().clamp(0.0, 255.0) as u8);
            out.push(a);
        }
    }

    // AND mask (all 0s — alpha channel controls transparency for 32bpp icons).
    out.resize(out.len() + and_bytes, 0);
    out
}

fn build_version_info() -> Vec<u8> {
    let ver_str = env!("CARGO_PKG_VERSION");
    let mut parts = ver_str.split('.').filter_map(|p| p.parse::<u16>().ok());
    let maj = parts.next().unwrap_or(0);
    let min = parts.next().unwrap_or(1);
    let pat = parts.next().unwrap_or(0);

    let file_ver_ms = ((maj as u32) << 16) | (min as u32);
    let file_ver_ls = (pat as u32) << 16;

    // VS_FIXEDFILEINFO (52 bytes)
    let mut fixed = Vec::with_capacity(52);
    fixed.extend_from_slice(&0xFEEF04BDu32.to_le_bytes()); // dwSignature
    fixed.extend_from_slice(&0x00010000u32.to_le_bytes()); // dwStrucVersion
    fixed.extend_from_slice(&file_ver_ms.to_le_bytes()); // dwFileVersionMS
    fixed.extend_from_slice(&file_ver_ls.to_le_bytes()); // dwFileVersionLS
    fixed.extend_from_slice(&file_ver_ms.to_le_bytes()); // dwProductVersionMS
    fixed.extend_from_slice(&file_ver_ls.to_le_bytes()); // dwProductVersionLS
    fixed.extend_from_slice(&0x3Fu32.to_le_bytes()); // dwFileFlagsMask
    fixed.extend_from_slice(&0u32.to_le_bytes()); // dwFileFlags
    fixed.extend_from_slice(&0x00040004u32.to_le_bytes()); // VOS_NT_WINDOWS32
    fixed.extend_from_slice(&1u32.to_le_bytes()); // VFT_APP
    fixed.extend_from_slice(&0u32.to_le_bytes()); // dwFileSubtype
    fixed.extend_from_slice(&0u32.to_le_bytes()); // dwFileDateMS
    fixed.extend_from_slice(&0u32.to_le_bytes()); // dwFileDateLS

    // StringTable "040904b0"
    let ver_quad = format!("{maj}.{min}.{pat}.0");
    let strings = [
        ("CompanyName", "altf10"),
        ("FileDescription", "altf10 Lightweight Replay Buffer"),
        ("FileVersion", ver_quad.as_str()),
        ("InternalName", "altf10"),
        ("OriginalFilename", "altf10.exe"),
        ("ProductName", "altf10"),
        ("ProductVersion", ver_quad.as_str()),
    ];
    let mut string_children = Vec::new();
    for (k, v) in strings {
        let mut val_u16 = utf16_nul(v);
        let char_count = val_u16.len() as u16;
        let val_bytes: Vec<u8> = val_u16.drain(..).flat_map(u16::to_le_bytes).collect();
        let block = make_ver_block(k, 1, char_count, &val_bytes, &[]);
        append_aligned4(&mut string_children, &block);
    }
    let st_block = make_ver_block("040904b0", 1, 0, &[], &string_children);
    let sfi_block = make_ver_block("StringFileInfo", 1, 0, &[], &st_block);

    // VarFileInfo -> Translation (US English 0x0409, Unicode 0x04B0)
    let trans_val = [0x09u8, 0x04, 0xB0, 0x04];
    let var_block = make_ver_block("Translation", 0, 4, &trans_val, &[]);
    let vfi_block = make_ver_block("VarFileInfo", 1, 0, &[], &var_block);

    let mut root_children = Vec::new();
    append_aligned4(&mut root_children, &sfi_block);
    append_aligned4(&mut root_children, &vfi_block);

    make_ver_block("VS_VERSION_INFO", 0, fixed.len() as u16, &fixed, &root_children)
}

fn make_ver_block(
    key: &str,
    w_type: u16,
    w_value_len: u16,
    value: &[u8],
    children: &[u8],
) -> Vec<u8> {
    let mut buf = Vec::new();
    buf.extend_from_slice(&0u16.to_le_bytes()); // wLength placeholder
    buf.extend_from_slice(&w_value_len.to_le_bytes());
    buf.extend_from_slice(&w_type.to_le_bytes());
    for unit in utf16_nul(key) {
        buf.extend_from_slice(&unit.to_le_bytes());
    }
    pad4(&mut buf);
    buf.extend_from_slice(value);
    if !children.is_empty() {
        pad4(&mut buf);
        buf.extend_from_slice(children);
    }
    let total = buf.len() as u16;
    buf[0..2].copy_from_slice(&total.to_le_bytes());
    buf
}

fn utf16_nul(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn pad4(buf: &mut Vec<u8>) {
    while !buf.len().is_multiple_of(4) {
        buf.push(0);
    }
}

fn append_aligned4(dst: &mut Vec<u8>, src: &[u8]) {
    pad4(dst);
    dst.extend_from_slice(src);
}
