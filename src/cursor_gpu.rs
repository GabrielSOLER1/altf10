//! Zero-CPU-readback 100% GPU D3D11 cursor overlay for DXGI Desktop Duplication.
//!
//! Embeds precompiled DXBC quad shaders built from `src/cursor_shader.hlsl` in `build.rs`
//! (zero runtime `d3dcompiler_47.dll` dependency), uploads cursor pixels ONLY when the cursor
//! shape changes (`PointerShapeBufferSize > 0`), and composites color, masked-color (XOR),
//! and monochrome (AND/XOR) cursors purely on the GPU with zero `Map(READ)` stalls.

use std::ffi::c_void;

use windows::Win32::Foundation::E_FAIL;
use windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_SHADER_RESOURCE, D3D11_BUFFER_DESC, D3D11_CULL_NONE,
    D3D11_FILL_SOLID, D3D11_RASTERIZER_DESC, D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, D3D11_VIEWPORT, ID3D11Buffer, ID3D11Device, ID3D11DeviceContext,
    ID3D11PixelShader, ID3D11RasterizerState, ID3D11RenderTargetView, ID3D11ShaderResourceView,
    ID3D11Texture2D, ID3D11VertexShader,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    DXGI_OUTDUPL_POINTER_SHAPE_INFO, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR,
    DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME,
};
use windows::core::{Error, Result};

use crate::log_info;

const CURSOR_VS_DXBC: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/cursor_vs.dxbc"));
const CURSOR_PS_DXBC: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/cursor_ps.dxbc"));

#[repr(C)]
#[derive(Clone, Copy)]
struct CursorParams {
    screen_size: [f32; 2],
    cursor_pos: [f32; 2],
    cursor_size: [f32; 2],
    patch_origin: [f32; 2],
    patch_size: [f32; 2],
    mode: u32,
    _pad: u32,
}

pub struct GpuCursorOverlay {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    cbuffer: ID3D11Buffer,
    rasterizer: ID3D11RasterizerState,

    cursor_tex: Option<ID3D11Texture2D>,
    cursor_srv: Option<ID3D11ShaderResourceView>,
    cursor_w: u32,
    cursor_h: u32,
    cursor_mode: u32,

    // Cached views for the current background patch and composited canvas textures
    // (recreated only when the underlying texture pointers change).
    cached_bg_ptr: usize,
    bg_srv: Option<ID3D11ShaderResourceView>,
    cached_comp_ptr: usize,
    comp_rtv: Option<ID3D11RenderTargetView>,
}

impl GpuCursorOverlay {
    pub fn new(device: &ID3D11Device, context: &ID3D11DeviceContext) -> Result<Self> {
        if CURSOR_VS_DXBC.is_empty() || CURSOR_PS_DXBC.is_empty() {
            return Err(Error::from_hresult(E_FAIL));
        }

        let mut vs_opt: Option<ID3D11VertexShader> = None;
        unsafe { device.CreateVertexShader(CURSOR_VS_DXBC, None, Some(&mut vs_opt))? };
        let vs = vs_opt.ok_or_else(|| Error::from_hresult(E_FAIL))?;

        let mut ps_opt: Option<ID3D11PixelShader> = None;
        unsafe { device.CreatePixelShader(CURSOR_PS_DXBC, None, Some(&mut ps_opt))? };
        let ps = ps_opt.ok_or_else(|| Error::from_hresult(E_FAIL))?;

        let cb_desc = D3D11_BUFFER_DESC {
            ByteWidth: std::mem::size_of::<CursorParams>() as u32,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
            StructureByteStride: 0,
        };
        let mut cb_opt: Option<ID3D11Buffer> = None;
        unsafe { device.CreateBuffer(&cb_desc, None, Some(&mut cb_opt))? };
        let cbuffer = cb_opt.ok_or_else(|| Error::from_hresult(E_FAIL))?;

        let rs_desc = D3D11_RASTERIZER_DESC {
            FillMode: D3D11_FILL_SOLID,
            CullMode: D3D11_CULL_NONE,
            DepthClipEnable: true.into(),
            ..Default::default()
        };
        let mut rs_opt: Option<ID3D11RasterizerState> = None;
        unsafe { device.CreateRasterizerState(&rs_desc, Some(&mut rs_opt))? };
        let rasterizer = rs_opt.ok_or_else(|| Error::from_hresult(E_FAIL))?;

        log_info!("DXGI GPU cursor shader initialized (precompiled DXBC, zero CPU readback)");

        Ok(Self {
            device: device.clone(),
            context: context.clone(),
            vs,
            ps,
            cbuffer,
            rasterizer,
            cursor_tex: None,
            cursor_srv: None,
            cursor_w: 0,
            cursor_h: 0,
            cursor_mode: 0,
            cached_bg_ptr: 0,
            bg_srv: None,
            cached_comp_ptr: 0,
            comp_rtv: None,
        })
    }

    /// Clear the uploaded GPU cursor shape so no stale cursor remains after a shape error or empty shape.
    pub fn clear_shape(&mut self) {
        self.cursor_tex = None;
        self.cursor_srv = None;
        self.cursor_w = 0;
        self.cursor_h = 0;
        self.cursor_mode = 0;
    }

    /// Upload a new cursor bitmap to the GPU. Called ONLY when the cursor shape changes.
    pub fn upload_shape(&mut self, info: &DXGI_OUTDUPL_POINTER_SHAPE_INFO, raw: &[u8]) -> Result<()> {
        let shape_type = info.Type as i32;
        let w = info.Width;
        let h = if shape_type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 {
            info.Height / 2
        } else {
            info.Height
        };
        if w == 0 || h == 0 {
            self.clear_shape();
            return Ok(());
        }

        let (mode, bgra, pitch) = if shape_type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 {
            let unpacked = unpack_monochrome_cursor(w, h, info.Pitch as usize, raw);
            (2u32, unpacked, w * 4)
        } else if shape_type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 {
            (1u32, normalize_rows(w, h, info.Pitch as usize, raw), w * 4)
        } else if shape_type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0 {
            (0u32, normalize_rows(w, h, info.Pitch as usize, raw), w * 4)
        } else {
            self.clear_shape();
            return Ok(());
        };

        // Clear any prior shape up front so a GPU allocation failure never leaves a stale cursor.
        self.clear_shape();

        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let init = D3D11_SUBRESOURCE_DATA {
            pSysMem: bgra.as_ptr().cast::<c_void>(),
            SysMemPitch: pitch,
            SysMemSlicePitch: 0,
        };

        let mut tex_opt: Option<ID3D11Texture2D> = None;
        unsafe { self.device.CreateTexture2D(&desc, Some(&init), Some(&mut tex_opt))? };
        let tex = tex_opt.ok_or_else(|| Error::from_hresult(E_FAIL))?;

        let mut srv_opt: Option<ID3D11ShaderResourceView> = None;
        unsafe { self.device.CreateShaderResourceView(&tex, None, Some(&mut srv_opt))? };
        let srv = srv_opt.ok_or_else(|| Error::from_hresult(E_FAIL))?;

        self.cursor_tex = Some(tex);
        self.cursor_srv = Some(srv);
        self.cursor_w = w;
        self.cursor_h = h;
        self.cursor_mode = mode;
        Ok(())
    }

    pub fn invalidate_surface_views(&mut self) {
        self.cached_bg_ptr = 0;
        self.bg_srv = None;
        self.cached_comp_ptr = 0;
        self.comp_rtv = None;
    }

    /// Dimensions `(width, height)` in pixels of the currently uploaded GPU cursor shape.
    pub fn cursor_size(&self) -> (u32, u32) {
        (self.cursor_w, self.cursor_h)
    }

    /// Composite the cached GPU cursor texture onto `composited` using `bg_patch` (which holds
    /// the saved clean desktop background covering `[patch_origin .. patch_origin + patch_size)`)
    /// with a single 4-vertex quad draw call. Zero CPU readback and no full-screen desktop copy.
    #[allow(clippy::too_many_arguments)]
    pub fn draw(
        &mut self,
        bg_patch: &ID3D11Texture2D,
        composited: &ID3D11Texture2D,
        screen_w: u32,
        screen_h: u32,
        cursor_x: i32,
        cursor_y: i32,
        patch_origin_x: u32,
        patch_origin_y: u32,
        patch_w: u32,
        patch_h: u32,
    ) -> Result<()> {
        if self.cursor_srv.is_none()
            || self.cursor_w == 0
            || self.cursor_h == 0
            || patch_w == 0
            || patch_h == 0
        {
            return Ok(());
        }

        // Refresh cached SRV / RTV only if the underlying texture pointers changed.
        let bg_ptr = windows::core::Interface::as_raw(bg_patch) as usize;
        if self.bg_srv.is_none() || self.cached_bg_ptr != bg_ptr {
            let mut srv_opt: Option<ID3D11ShaderResourceView> = None;
            unsafe { self.device.CreateShaderResourceView(bg_patch, None, Some(&mut srv_opt))? };
            self.bg_srv = srv_opt;
            self.cached_bg_ptr = bg_ptr;
        }

        let comp_ptr = windows::core::Interface::as_raw(composited) as usize;
        if self.comp_rtv.is_none() || self.cached_comp_ptr != comp_ptr {
            let mut rtv_opt: Option<ID3D11RenderTargetView> = None;
            unsafe { self.device.CreateRenderTargetView(composited, None, Some(&mut rtv_opt))? };
            self.comp_rtv = rtv_opt;
            self.cached_comp_ptr = comp_ptr;
        }

        let params = CursorParams {
            screen_size: [screen_w as f32, screen_h as f32],
            cursor_pos: [cursor_x as f32, cursor_y as f32],
            cursor_size: [self.cursor_w as f32, self.cursor_h as f32],
            patch_origin: [patch_origin_x as f32, patch_origin_y as f32],
            patch_size: [patch_w as f32, patch_h as f32],
            mode: self.cursor_mode,
            _pad: 0,
        };

        let viewport = D3D11_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: screen_w as f32,
            Height: screen_h as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };

        unsafe {
            self.context.UpdateSubresource(
                &self.cbuffer,
                0,
                None,
                (&params as *const CursorParams).cast::<c_void>(),
                0,
                0,
            );

            self.context.IASetInputLayout(None);
            self.context
                .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
            self.context.RSSetState(&self.rasterizer);
            self.context.RSSetViewports(Some(&[viewport]));

            let rtvs = [self.comp_rtv.clone()];
            self.context.OMSetRenderTargets(Some(&rtvs), None);
            self.context.OMSetBlendState(None, None, u32::MAX);

            let cbs = [Some(self.cbuffer.clone())];
            self.context.VSSetShader(&self.vs, None);
            self.context.VSSetConstantBuffers(0, Some(&cbs));
            self.context.PSSetShader(&self.ps, None);
            self.context.PSSetConstantBuffers(0, Some(&cbs));

            let srvs = [self.cursor_srv.clone(), self.bg_srv.clone()];
            self.context.PSSetShaderResources(0, Some(&srvs));

            self.context.Draw(4, 0);

            // Unbind RTV and SRVs immediately so D3D11VideoProcessor can read `composited` cleanly.
            let null_srvs: [Option<ID3D11ShaderResourceView>; 2] = [None, None];
            self.context.PSSetShaderResources(0, Some(&null_srvs));
            let null_rtvs: [Option<ID3D11RenderTargetView>; 1] = [None];
            self.context.OMSetRenderTargets(Some(&null_rtvs), None);
        }

        Ok(())
    }
}

fn normalize_rows(w: u32, h: u32, pitch: usize, raw: &[u8]) -> Vec<u8> {
    let row_bytes = (w as usize) * 4;
    let mut out = vec![0u8; row_bytes * (h as usize)];
    for y in 0..(h as usize) {
        let src_start = y * pitch;
        if src_start >= raw.len() {
            break;
        }
        let copy_len = row_bytes.min(raw.len() - src_start);
        out[y * row_bytes..y * row_bytes + copy_len]
            .copy_from_slice(&raw[src_start..src_start + copy_len]);
    }
    out
}

/// Unpack a 1-bit monochrome AND/XOR cursor bitmap into BGRA8 for the GPU pixel shader:
/// - `A = 0`: opaque replace (`RGB = 0` black or `255` white from XOR bit)
/// - `A = 255`: `RGB = 255` invert background (`AND=1, XOR=1`), `RGB = 0` transparent (`AND=1, XOR=0`)
fn unpack_monochrome_cursor(w: u32, h: u32, pitch: usize, raw: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; (w as usize) * (h as usize) * 4];
    // Initialize every pixel as transparent (`RGB = 0, A = 255` in shader mode 2) so truncated
    // or out-of-bounds cursor rows never render as opaque black (`A = 0`).
    for px in out.as_chunks_mut::<4>().0 {
        px[3] = 255;
    }
    let xor_base = (h as usize) * pitch;
    for y in 0..(h as usize) {
        for x in 0..(w as usize) {
            let byte_idx = y * pitch + (x / 8);
            let bit_mask = 0x80u8 >> (x % 8);
            if xor_base + byte_idx >= raw.len() {
                continue;
            }
            let and_bit = (raw[byte_idx] & bit_mask) != 0;
            let xor_bit = (raw[xor_base + byte_idx] & bit_mask) != 0;
            let dst = (y * (w as usize) + x) * 4;
            let (rgb, a) = match (and_bit, xor_bit) {
                (false, false) => (0u8, 0u8),     // opaque black
                (false, true) => (255u8, 0u8),    // opaque white
                (true, true) => (255u8, 255u8),   // invert desktop pixel
                (true, false) => (0u8, 255u8),    // transparent
            };
            out[dst] = rgb;
            out[dst + 1] = rgb;
            out[dst + 2] = rgb;
            out[dst + 3] = a;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_rows_strips_stride_padding_and_handles_truncated_buffers() {
        // Stride > width * 4 strips row padding bytes accurately.
        let w = 2u32;
        let h = 2u32;
        let pitch = 12usize; // width*4 = 8 bytes + 4 padding bytes per row
        let raw = [
            1, 2, 3, 4, 5, 6, 7, 8, 0xAA, 0xBB, 0xCC, 0xDD, // row 0 + padding
            9, 10, 11, 12, 13, 14, 15, 16, 0xEE, 0xFF, 0x11, 0x22, // row 1 + padding
        ];
        assert_eq!(
            normalize_rows(w, h, pitch, &raw),
            vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]
        );

        // Truncated buffer: partial row 1, missing row 2 -> copies available bytes, zeroes remainder.
        let truncated = [
            10, 20, 30, 40, 50, 60, 70, 80, 0xFF, 0xFF, 0xFF, 0xFF, // full row 0
            90, 91, 92, // partial row 1 (3 bytes)
        ];
        assert_eq!(
            normalize_rows(2, 3, 12, &truncated),
            vec![
                10, 20, 30, 40, 50, 60, 70, 80, // row 0
                90, 91, 92, 0, 0, 0, 0, 0, // partial row 1 zero-padded
                0, 0, 0, 0, 0, 0, 0, 0, // missing row 2 zeroed
            ]
        );

        // Completely empty buffer returns all-zero w*h*4 bytes without panicking.
        assert_eq!(normalize_rows(2, 2, 8, &[]), vec![0u8; 16]);
    }

    #[test]
    fn unpack_monochrome_cursor_all_four_states_and_truncated_transparent_invariant() {
        // 4x2 cursor with pitch = 2 (extra stride padding byte per row).
        // Row 0 covers all 4 AND/XOR states across pixels x=0..4:
        //   x=0: AND=0, XOR=0 -> opaque black [0, 0, 0, 0]
        //   x=1: AND=0, XOR=1 -> opaque white [255, 255, 255, 0]
        //   x=2: AND=1, XOR=1 -> invert [255, 255, 255, 255]
        //   x=3: AND=1, XOR=0 -> transparent [0, 0, 0, 255]
        // AND row 0 = 0b0011_0000 = 0x30, XOR row 0 = 0b0110_0000 = 0x60.
        // Row 1: all transparent (AND=1, XOR=0 -> 0xF0, 0x00).
        let raw = [
            0x30, 0xAA, // AND row 0 + padding byte
            0xF0, 0xBB, // AND row 1 + padding byte
            0x60, 0xCC, // XOR row 0 + padding byte
            0x00, 0xDD, // XOR row 1 + padding byte
        ];
        let unpacked = unpack_monochrome_cursor(4, 2, 2, &raw);
        assert_eq!(
            unpacked,
            vec![
                0, 0, 0, 0, // (0,0) opaque black
                255, 255, 255, 0, // (1,0) opaque white
                255, 255, 255, 255, // (2,0) invert
                0, 0, 0, 255, // (3,0) transparent
                0, 0, 0, 255, // (0,1) transparent
                0, 0, 0, 255, // (1,1) transparent
                0, 0, 0, 255, // (2,1) transparent
                0, 0, 0, 255, // (3,1) transparent
            ]
        );

        // Truncated buffer invariant: every unpopulated pixel MUST remain transparent (RGB=0, A=255),
        // never opaque black (A=0).
        let trunc_empty = unpack_monochrome_cursor(4, 2, 1, &[]);
        assert_eq!(trunc_empty.len(), 4 * 2 * 4);
        for px in trunc_empty.as_chunks::<4>().0 {
            assert_eq!(px, &[0, 0, 0, 255]);
        }

        // Partially truncated XOR plane (only row 0 present, row 1 XOR missing):
        // row 0 unpacks normally, row 1 remains transparent [0, 0, 0, 255].
        let partial_raw = [0x00, 0x00, 0xF0]; // AND(2 rows) + XOR(row 0 = 0xF0 -> opaque white)
        let trunc_partial = unpack_monochrome_cursor(4, 2, 1, &partial_raw);
        for x in 0..4 {
            assert_eq!(&trunc_partial[x * 4..(x + 1) * 4], &[255, 255, 255, 0]);
        }
        for x in 0..4 {
            let off = (4 + x) * 4;
            assert_eq!(&trunc_partial[off..off + 4], &[0, 0, 0, 255]);
        }
    }
}
