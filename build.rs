//! Build script for `altf10`:
//! 1. Exports `ALTF10_GIT_SHA` (7-char short commit hash) for GitHub update checks (`F3`).
//! 2. Precompiles `src/cursor_shader.hlsl` into DXBC (`cursor_vs.dxbc` / `cursor_ps.dxbc`) on
//!    Windows hosts via system `d3dcompiler_47.dll` so the runtime binary never loads it.
//! 3. On Windows MSVC, generates a zero-dependency Win32 `.res` resource file containing
//!    a multi-size RGBA application icon (`16`, `32`, `48` px DIB + `256` px PNG) and
//!    standard `VS_VERSION_INFO`, passing both `.res` and `altf10.manifest` to `link.exe`.

use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=altf10.manifest");
    println!("cargo:rerun-if-changed=src/cursor_shader.hlsl");
    emit_git_rerun_hints();

    let git_sha = detect_git_sha();
    println!("cargo:rustc-env=ALTF10_GIT_SHA={git_sha}");

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR not set"));

    build_cursor_shaders(&out_dir, &target_os);

    if target_os == "windows" && target_env == "msvc" && cfg!(target_os = "windows") {
        let manifest = Path::new("altf10.manifest")
            .canonicalize()
            .unwrap_or_else(|_| PathBuf::from("altf10.manifest"));
        println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
        println!(
            "cargo:rustc-link-arg-bins=/MANIFESTINPUT:{}",
            manifest.display()
        );

        let res_path = out_dir.join("altf10.res");
        let res_bytes = build_win32_res_file();
        std::fs::write(&res_path, res_bytes).unwrap_or_else(|err| {
            panic!(
                "failed to write Win32 resource file {}: {err}",
                res_path.display()
            )
        });
        println!("cargo:rustc-link-arg-bins={}", res_path.display());
    }
}

fn emit_git_rerun_hints() {
    // Handle both a standard `.git` directory and a git worktree `.git` file (`gitdir: ...`).
    let dot_git = Path::new(".git");
    let (git_dir, common_dir) = if dot_git.is_dir() {
        (dot_git.to_path_buf(), dot_git.to_path_buf())
    } else if dot_git.is_file() {
        let Ok(contents) = std::fs::read_to_string(dot_git) else {
            return;
        };
        let Some(raw_dir) = contents.trim().strip_prefix("gitdir:") else {
            return;
        };
        let gd = PathBuf::from(raw_dir.trim());
        let cd = std::fs::read_to_string(gd.join("commondir"))
            .ok()
            .map(|s| gd.join(s.trim()))
            .unwrap_or_else(|| gd.clone());
        (gd, cd)
    } else {
        return;
    };

    let head_path = git_dir.join("HEAD");
    if head_path.exists() {
        println!("cargo:rerun-if-changed={}", head_path.display());
        if let Ok(head) = std::fs::read_to_string(&head_path)
            && let Some(sym_ref) = head.trim().strip_prefix("ref: ")
        {
            let sym_ref = sym_ref.trim();
            let direct_ref = git_dir.join(sym_ref);
            if direct_ref.exists() {
                println!("cargo:rerun-if-changed={}", direct_ref.display());
            } else {
                let common_ref = common_dir.join(sym_ref);
                if common_ref.exists() {
                    println!("cargo:rerun-if-changed={}", common_ref.display());
                }
            }
        }
    }

    let packed_refs = common_dir.join("packed-refs");
    if packed_refs.exists() {
        println!("cargo:rerun-if-changed={}", packed_refs.display());
    }
}

fn build_cursor_shaders(out_dir: &Path, target_os: &str) {
    #[cfg(target_os = "windows")]
    if target_os == "windows" {
        d3dcompiler::compile_cursor_shaders(out_dir);
        return;
    }

    let _ = target_os;
    std::fs::write(out_dir.join("cursor_vs.dxbc"), b"")
        .expect("failed to write placeholder cursor_vs.dxbc");
    std::fs::write(out_dir.join("cursor_ps.dxbc"), b"")
        .expect("failed to write placeholder cursor_ps.dxbc");
}

#[cfg(target_os = "windows")]
mod d3dcompiler {
    use std::ffi::{CStr, c_char, c_void};
    use std::path::Path;

    const D3DCOMPILE_OPTIMIZATION_LEVEL3: u32 = 1 << 15;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LoadLibraryA(lp_lib_file_name: *const c_char) -> *mut c_void;
        fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const c_char) -> *const c_void;
        fn FreeLibrary(h_lib_module: *mut c_void) -> i32;
    }

    type D3DCompileFn = unsafe extern "system" fn(
        p_src_data: *const c_void,
        src_data_size: usize,
        p_source_name: *const c_char,
        p_defines: *const c_void,
        p_include: *const c_void,
        p_entrypoint: *const c_char,
        p_target: *const c_char,
        flags1: u32,
        flags2: u32,
        pp_code: *mut *mut c_void,
        pp_error_msgs: *mut *mut c_void,
    ) -> i32;

    #[repr(C)]
    struct ID3DBlobVtbl {
        _query_interface: *const c_void,
        _add_ref: *const c_void,
        release: unsafe extern "system" fn(this: *mut c_void) -> u32,
        get_buffer_pointer: unsafe extern "system" fn(this: *mut c_void) -> *const c_void,
        get_buffer_size: unsafe extern "system" fn(this: *mut c_void) -> usize,
    }

    #[repr(C)]
    struct ID3DBlobRaw {
        vtbl: *const ID3DBlobVtbl,
    }

    struct LoadedDll(*mut c_void);

    impl Drop for LoadedDll {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    FreeLibrary(self.0);
                }
            }
        }
    }

    unsafe fn read_and_release_blob(blob: *mut c_void) -> Vec<u8> {
        if blob.is_null() {
            return Vec::new();
        }
        let raw = blob as *const ID3DBlobRaw;
        let vtbl = unsafe { &*(*raw).vtbl };
        let ptr = unsafe { (vtbl.get_buffer_pointer)(blob) } as *const u8;
        let len = unsafe { (vtbl.get_buffer_size)(blob) };
        let bytes = if ptr.is_null() || len == 0 {
            Vec::new()
        } else {
            unsafe { std::slice::from_raw_parts(ptr, len) }.to_vec()
        };
        unsafe { (vtbl.release)(blob) };
        bytes
    }

    fn compile_one(
        d3d_compile: D3DCompileFn,
        src: &[u8],
        entry: &CStr,
        target: &CStr,
    ) -> Vec<u8> {
        let mut code_blob: *mut c_void = std::ptr::null_mut();
        let mut err_blob: *mut c_void = std::ptr::null_mut();
        let hr = unsafe {
            d3d_compile(
                src.as_ptr().cast::<c_void>(),
                src.len(),
                c"src/cursor_shader.hlsl".as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                entry.as_ptr(),
                target.as_ptr(),
                D3DCOMPILE_OPTIMIZATION_LEVEL3,
                0,
                &mut code_blob,
                &mut err_blob,
            )
        };

        let err_bytes = unsafe { read_and_release_blob(err_blob) };
        if hr < 0 {
            let _ = unsafe { read_and_release_blob(code_blob) };
            let err_msg = String::from_utf8_lossy(&err_bytes);
            panic!(
                "D3DCompile failed for {}/{} (HRESULT={hr:#010x}): {}",
                entry.to_string_lossy(),
                target.to_string_lossy(),
                err_msg.trim()
            );
        }

        let code_bytes = unsafe { read_and_release_blob(code_blob) };
        assert!(
            code_bytes.len() >= 4 && &code_bytes[..4] == b"DXBC",
            "D3DCompile produced invalid DXBC bytecode for {}/{} ({} bytes)",
            entry.to_string_lossy(),
            target.to_string_lossy(),
            code_bytes.len()
        );
        code_bytes
    }

    pub fn compile_cursor_shaders(out_dir: &Path) {
        let src = std::fs::read("src/cursor_shader.hlsl")
            .expect("failed to read src/cursor_shader.hlsl");

        let module = unsafe { LoadLibraryA(c"d3dcompiler_47.dll".as_ptr()) };
        assert!(
            !module.is_null(),
            "LoadLibraryA(\"d3dcompiler_47.dll\") failed; ensure d3dcompiler_47.dll is available"
        );
        let _dll = LoadedDll(module);

        let proc = unsafe { GetProcAddress(module, c"D3DCompile".as_ptr()) };
        assert!(
            !proc.is_null(),
            "GetProcAddress(\"D3DCompile\") failed in d3dcompiler_47.dll"
        );
        let d3d_compile = unsafe { std::mem::transmute::<*const c_void, D3DCompileFn>(proc) };

        let vs_dxbc = compile_one(d3d_compile, &src, c"vs_main", c"vs_4_0");
        let ps_dxbc = compile_one(d3d_compile, &src, c"ps_main", c"ps_4_0");

        std::fs::write(out_dir.join("cursor_vs.dxbc"), &vs_dxbc)
            .expect("failed to write cursor_vs.dxbc");
        std::fs::write(out_dir.join("cursor_ps.dxbc"), &ps_dxbc)
            .expect("failed to write cursor_ps.dxbc");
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

    // 2. Render crisp multi-resolution RGBA icons:
    //    16/32/48 px as 32bpp Win32 DIBs (~15 KB total) and 256 px as compressed PNG (~8 KB
    //    instead of 270 KB uncompressed DIB — natively supported in RT_ICON since Vista/Win10/11).
    let sizes: [u32; 4] = [16, 32, 48, 256];
    let mut group_entries = Vec::new();
    for (idx, &sz) in sizes.iter().enumerate() {
        let icon_id = (idx + 1) as u16;
        let payload = if sz >= 256 {
            render_icon_png(sz)
        } else {
            render_icon_dib(sz)
        };
        // RT_ICON = 3
        write_res_record(&mut res, 3, icon_id, 0x0409, &payload);
        group_entries.push((sz, payload.len() as u32, icon_id));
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

/// Sample the `altf10` indigo rounded badge + replay ring icon at pixel `(col, row)` (top-down)
/// returning `[r, g, b, a]`.
fn sample_icon_rgba(size: u32, col: usize, row_top: usize) -> [u8; 4] {
    let half = size as f32 * 0.5;
    let scale = size as f32 / 32.0;
    let x = col as f32 + 0.5;
    let y = row_top as f32 + 0.5;
    let dx = (x - half) / scale;
    let dy = (y - half) / scale;

    // Rounded square badge SDF (half-extent 13.5, corner radius 6.5 in 32x32 space).
    let qx = dx.abs() - 7.0;
    let qy = dy.abs() - 7.0;
    let badge_sdf = (qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0)) - 6.5;
    let badge_cov = (0.5 - badge_sdf * scale).clamp(0.0, 1.0);

    if badge_cov <= 0.001 {
        return [0, 0, 0, 0];
    }

    // Indigo gradient background.
    let t = ((dx + dy + 27.0) / 54.0).clamp(0.0, 1.0);
    let mut r = 109.0 + (79.0 - 109.0) * t;
    let mut g = 91.0 + (70.0 - 91.0) * t;
    let mut b = 250.0 + (229.0 - 250.0) * t;

    // Crisp white replay arc + triangular arrowhead + center dot (matching `util::create_tray_icon`).
    let dist = dx.hypot(dy);
    let angle = dy.atan2(dx);
    let in_gap = angle > -2.45 && angle < -1.55;
    let ring_cov = if !in_gap {
        let d_ring = (dist - 8.0).abs() - 1.55;
        (0.5 - d_ring * scale).clamp(0.0, 1.0)
    } else {
        0.0
    };

    // Counter-clockwise replay arrowhead matching `util::create_tray_icon`
    // (`(11.5, 8.2), (16.2, 4.6), (16.4, 11.4)` in 32x32 pixel space -> centered `(-4.5, -7.8), (0.2, -11.4), (0.4, -4.6)`).
    let tri_sdf = triangle_sdf((dx, dy), (-4.5, -7.8), (0.2, -11.4), (0.4, -4.6));
    let arrow_cov = (0.5 - tri_sdf * scale).clamp(0.0, 1.0);

    // Center dot.
    let dot_cov = (0.5 - (dist - 2.6) * scale).clamp(0.0, 1.0);

    let fg = ring_cov.max(arrow_cov).max(dot_cov);
    r = r * (1.0 - fg) + 255.0 * fg;
    g = g * (1.0 - fg) + 255.0 * fg;
    b = b * (1.0 - fg) + 255.0 * fg;

    let a = (badge_cov * 255.0).round().clamp(0.0, 255.0) as u8;
    [
        r.round().clamp(0.0, 255.0) as u8,
        g.round().clamp(0.0, 255.0) as u8,
        b.round().clamp(0.0, 255.0) as u8,
        a,
    ]
}

/// Exact 2D signed distance to a triangle (negative inside, positive outside).
fn triangle_sdf(p: (f32, f32), a: (f32, f32), b: (f32, f32), c: (f32, f32)) -> f32 {
    let e0 = (b.0 - a.0, b.1 - a.1);
    let e1 = (c.0 - b.0, c.1 - b.1);
    let e2 = (a.0 - c.0, a.1 - c.1);

    let v0 = (p.0 - a.0, p.1 - a.1);
    let v1 = (p.0 - b.0, p.1 - b.1);
    let v2 = (p.0 - c.0, p.1 - c.1);

    let edge_vec = |v: (f32, f32), e: (f32, f32)| -> (f32, f32) {
        let ee = (e.0 * e.0 + e.1 * e.1).max(1e-12);
        let t = ((v.0 * e.0 + v.1 * e.1) / ee).clamp(0.0, 1.0);
        (v.0 - e.0 * t, v.1 - e.1 * t)
    };
    let pq0 = edge_vec(v0, e0);
    let pq1 = edge_vec(v1, e1);
    let pq2 = edge_vec(v2, e2);

    let s = (e0.0 * e2.1 - e0.1 * e2.0).signum();
    let d0 = (
        pq0.0 * pq0.0 + pq0.1 * pq0.1,
        s * (v0.0 * e0.1 - v0.1 * e0.0),
    );
    let d1 = (
        pq1.0 * pq1.0 + pq1.1 * pq1.1,
        s * (v1.0 * e1.1 - v1.1 * e1.0),
    );
    let d2 = (
        pq2.0 * pq2.0 + pq2.1 * pq2.1,
        s * (v2.0 * e2.1 - v2.1 * e2.0),
    );

    let min_dist_sq = d0.0.min(d1.0).min(d2.0);
    let min_side = d0.1.min(d1.1).min(d2.1);
    if min_side >= 0.0 {
        -min_dist_sq.sqrt()
    } else {
        min_dist_sq.sqrt()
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

    // Bottom-up BGRA pixels.
    for row_bottom in 0..s {
        let row_top = s - 1 - row_bottom;
        for col in 0..s {
            let [r, g, b, a] = sample_icon_rgba(size, col, row_top);
            out.extend_from_slice(&[b, g, r, a]);
        }
    }

    // AND mask (all 0s — alpha channel controls transparency for 32bpp icons).
    out.resize(out.len() + and_bytes, 0);
    out
}

/// Render the `altf10` icon as a compressed 32bpp RGBA PNG (zero external dependencies).
/// Uses Paeth scanline filtering + RFC 1951 fixed-Huffman LZ77 DEFLATE compression.
fn render_icon_png(size: u32) -> Vec<u8> {
    let s = size as usize;
    let row_bytes = s * 4;
    let mut raw_rows = vec![0u8; s * row_bytes];
    for row in 0..s {
        for col in 0..s {
            let rgba = sample_icon_rgba(size, col, row);
            let dst = row * row_bytes + col * 4;
            raw_rows[dst..dst + 4].copy_from_slice(&rgba);
        }
    }

    // Apply PNG filter type 4 (Paeth) to each scanline.
    let mut filtered = Vec::with_capacity(s * (1 + row_bytes));
    for row in 0..s {
        filtered.push(4); // Filter = Paeth
        let cur = &raw_rows[row * row_bytes..(row + 1) * row_bytes];
        let prev = if row > 0 {
            Some(&raw_rows[(row - 1) * row_bytes..row * row_bytes])
        } else {
            None
        };
        for i in 0..row_bytes {
            let a = if i >= 4 { cur[i - 4] } else { 0 };
            let b = prev.map_or(0, |p| p[i]);
            let c = if i >= 4 {
                prev.map_or(0, |p| p[i - 4])
            } else {
                0
            };
            filtered.push(cur[i].wrapping_sub(paeth_predictor(a, b, c)));
        }
    }

    let idat_data = zlib_compress_fixed(&filtered);

    let mut png = Vec::with_capacity(64 + idat_data.len());
    png.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]); // PNG signature

    // IHDR: width, height, bit_depth=8, color_type=6 (RGBA), comp=0, filter=0, interlace=0
    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&size.to_be_bytes());
    ihdr[4..8].copy_from_slice(&size.to_be_bytes());
    ihdr[8] = 8;
    ihdr[9] = 6;
    write_png_chunk(&mut png, *b"IHDR", &ihdr);
    write_png_chunk(&mut png, *b"IDAT", &idat_data);
    write_png_chunk(&mut png, *b"IEND", &[]);
    png
}

fn paeth_predictor(a: u8, b: u8, c: u8) -> u8 {
    let a = a as i32;
    let b = b as i32;
    let c = c as i32;
    let p = a + b - c;
    let pa = (p - a).abs();
    let pb = (p - b).abs();
    let pc = (p - c).abs();
    if pa <= pb && pa <= pc {
        a as u8
    } else if pb <= pc {
        b as u8
    } else {
        c as u8
    }
}

fn write_png_chunk(out: &mut Vec<u8>, kind: [u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(&kind);
    out.extend_from_slice(data);
    let crc = crc32_png(&kind, data);
    out.extend_from_slice(&crc.to_be_bytes());
}

fn crc32_png(kind: &[u8; 4], data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in kind.iter().chain(data.iter()) {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

fn adler32(data: &[u8]) -> u32 {
    const MOD: u32 = 65521;
    let mut s1: u32 = 1;
    let mut s2: u32 = 0;
    for &b in data {
        s1 = (s1 + u32::from(b)) % MOD;
        s2 = (s2 + s1) % MOD;
    }
    (s2 << 16) | s1
}

struct BitWriter {
    out: Vec<u8>,
    bit_buf: u32,
    bit_count: u8,
}

impl BitWriter {
    fn new(cap: usize) -> Self {
        Self {
            out: Vec::with_capacity(cap),
            bit_buf: 0,
            bit_count: 0,
        }
    }

    #[inline]
    fn write_lsb(&mut self, value: u32, bits: u8) {
        self.bit_buf |= value << self.bit_count;
        self.bit_count += bits;
        while self.bit_count >= 8 {
            self.out.push((self.bit_buf & 0xFF) as u8);
            self.bit_buf >>= 8;
            self.bit_count -= 8;
        }
    }

    #[inline]
    fn write_msb(&mut self, value: u32, bits: u8) {
        let mut rev = 0u32;
        for i in 0..bits {
            rev = (rev << 1) | ((value >> i) & 1);
        }
        self.write_lsb(rev, bits);
    }

    fn write_fixed_lit_len(&mut self, sym: u16) {
        match sym {
            0..=143 => self.write_msb(0x30 + u32::from(sym), 8),
            144..=255 => self.write_msb(0x190 + u32::from(sym - 144), 9),
            256..=279 => self.write_msb(u32::from(sym - 256), 7),
            280..=287 => self.write_msb(0xC0 + u32::from(sym - 280), 8),
            _ => unreachable!(),
        }
    }

    fn write_match(&mut self, length: usize, distance: usize) {
        // RFC 1951 length encoding (3..=258).
        const LEN_BASE: [u16; 29] = [
            3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99,
            115, 131, 163, 195, 227, 258,
        ];
        const LEN_EXTRA: [u8; 29] = [
            0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
        ];
        let l = length as u16;
        let mut l_idx = 28usize;
        for i in 0..28 {
            if l < LEN_BASE[i + 1] {
                l_idx = i;
                break;
            }
        }
        self.write_fixed_lit_len(257 + l_idx as u16);
        if LEN_EXTRA[l_idx] > 0 {
            self.write_lsb(u32::from(l - LEN_BASE[l_idx]), LEN_EXTRA[l_idx]);
        }

        // RFC 1951 distance encoding (1..=32768).
        const DIST_BASE: [u16; 30] = [
            1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025,
            1537, 2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
        ];
        const DIST_EXTRA: [u8; 30] = [
            0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12,
            12, 13, 13,
        ];
        let d = distance as u16;
        let mut d_idx = 29usize;
        for i in 0..29 {
            if d < DIST_BASE[i + 1] {
                d_idx = i;
                break;
            }
        }
        self.write_msb(d_idx as u32, 5);
        if DIST_EXTRA[d_idx] > 0 {
            self.write_lsb(u32::from(d - DIST_BASE[d_idx]), DIST_EXTRA[d_idx]);
        }
    }

    fn finish(mut self) -> Vec<u8> {
        if self.bit_count > 0 {
            self.out.push((self.bit_buf & 0xFF) as u8);
        }
        self.out
    }
}

/// Minimal RFC 1950 zlib + RFC 1951 fixed-Huffman LZ77 compressor (zero dependencies).
fn zlib_compress_fixed(data: &[u8]) -> Vec<u8> {
    const HASH_BITS: usize = 15;
    const HASH_SIZE: usize = 1 << HASH_BITS;
    const MAX_DIST: usize = 32_768;
    const MAX_LEN: usize = 258;

    let mut head = vec![u32::MAX; HASH_SIZE];
    let mut prev = vec![u32::MAX; data.len()];

    let hash3 = |pos: usize| -> usize {
        let v = (usize::from(data[pos]) << 10)
            ^ (usize::from(data[pos + 1]) << 5)
            ^ usize::from(data[pos + 2]);
        v & (HASH_SIZE - 1)
    };

    let mut bw = BitWriter::new(data.len() / 4 + 64);
    bw.write_lsb(1, 1); // BFINAL = 1
    bw.write_lsb(1, 2); // BTYPE = 01 (Fixed Huffman)

    let n = data.len();
    let mut pos = 0usize;
    while pos < n {
        let mut best_len = 0usize;
        let mut best_dist = 0usize;

        if pos + 3 <= n {
            let h = hash3(pos);
            let mut cand = head[h];
            prev[pos] = cand;
            head[h] = pos as u32;

            let max_len = MAX_LEN.min(n - pos);
            let mut steps = 0usize;
            while cand != u32::MAX && steps < 32 {
                let c = cand as usize;
                let dist = pos - c;
                if dist > MAX_DIST {
                    break;
                }
                if data[c] == data[pos]
                    && data[c + 1] == data[pos + 1]
                    && data[c + 2] == data[pos + 2]
                {
                    let mut m = 3usize;
                    while m < max_len && data[c + m] == data[pos + m] {
                        m += 1;
                    }
                    if m > best_len {
                        best_len = m;
                        best_dist = dist;
                        if m == max_len {
                            break;
                        }
                    }
                }
                cand = prev[c];
                steps += 1;
            }
        }

        if best_len >= 3 {
            bw.write_match(best_len, best_dist);
            let end = (pos + best_len).min(n);
            for (offset, slot) in prev[(pos + 1)..end].iter_mut().enumerate() {
                let p = pos + 1 + offset;
                if p + 3 <= n {
                    let h = hash3(p);
                    *slot = head[h];
                    head[h] = p as u32;
                }
            }
            pos += best_len;
        } else {
            bw.write_fixed_lit_len(u16::from(data[pos]));
            pos += 1;
        }
    }

    bw.write_fixed_lit_len(256); // End of block
    let deflate = bw.finish();

    let mut out = Vec::with_capacity(2 + deflate.len() + 4);
    out.push(0x78); // CMF: DEFLATE, 32 KiB window
    out.push(0x01); // FLG: no dict, check bits (0x7801 % 31 == 0)
    out.extend_from_slice(&deflate);
    out.extend_from_slice(&adler32(data).to_be_bytes());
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
