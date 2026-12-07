//! Zero-CPU-readback 100% GPU D3D11 cursor overlay for DXGI Desktop Duplication.
//!
//! Compiles a tiny HLSL quad shader once at startup using the Windows system `d3dcompiler_47.dll`,
//! uploads cursor pixels ONLY when the cursor shape changes (`PointerShapeBufferSize > 0`),
//! and composites color, masked-color (XOR), and monochrome (AND/XOR) cursors purely on the GPU
//! with zero `Map(READ)` stalls.

use std::ffi::c_void;

use windows::Win32::Foundation::E_FAIL;
use windows::Win32::Graphics::Direct3D::{D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP, ID3DBlob};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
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
use windows::core::{Error, PCSTR, Result};

use crate::log_info;

const CURSOR_HLSL: &str = r#"
cbuffer CursorParams : register(b0) {
    float2 screen_size;
    float2 cursor_pos;
    float2 cursor_size;
    uint   mode;
    uint   _pad;
};

Texture2D<float4> cursor_tex  : register(t0);
Texture2D<float4> desktop_tex : register(t1);

struct VsOut {
    float4 pos : SV_Position;
    float2 uv  : TEXCOORD0;
};

VsOut vs_main(uint vid : SV_VertexID) {
    float2 corner = float2((vid & 1u) != 0u ? 1.0 : 0.0, (vid & 2u) != 0u ? 1.0 : 0.0);
    float2 px = cursor_pos + corner * cursor_size;
    float2 ndc = float2(
        (px.x / screen_size.x) * 2.0 - 1.0,
        1.0 - (px.y / screen_size.y) * 2.0
    );
    VsOut o;
    o.pos = float4(ndc, 0.0, 1.0);
    o.uv = corner;
    return o;
}

float4 ps_main(VsOut inp) : SV_Target {
    int2 ccoord = int2(inp.uv * cursor_size);
    int2 scoord = int2(inp.pos.xy);
    float4 cur = cursor_tex.Load(int3(ccoord, 0));
    float4 bg  = desktop_tex.Load(int3(scoord, 0));

    if (mode == 0u) {
        // DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR (straight alpha BGRA)
        if (cur.a <= 0.001) discard;
        return float4(lerp(bg.rgb, cur.rgb, cur.a), 1.0);
    } else if (mode == 1u) {
        // DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR
        if (cur.a < 0.5) {
            return float4(cur.rgb, 1.0);
        } else {
            uint3 b = uint3(round(bg.rgb * 255.0));
            uint3 c = uint3(round(cur.rgb * 255.0));
            return float4(float3(b ^ c) / 255.0, 1.0);
        }
    } else {
        // DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME (unpacked: a<0.5 => opaque, a>=0.5 & r>0.5 => invert)
        if (cur.a < 0.5) {
            return float4(cur.rgb, 1.0);
        } else if (cur.r > 0.5) {
            return float4(1.0 - bg.rgb, 1.0);
        } else {
            discard;
        }
    }
    return float4(bg.rgb, 1.0);
}
"#;

#[repr(C)]
#[derive(Clone, Copy)]
struct CursorParams {
    screen_size: [f32; 2],
    cursor_pos: [f32; 2],
    cursor_size: [f32; 2],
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

    // Cached views for the current desktop/composited textures (recreated on resolution change).
    cached_desktop_ptr: usize,
    desktop_srv: Option<ID3D11ShaderResourceView>,
    cached_comp_ptr: usize,
    comp_rtv: Option<ID3D11RenderTargetView>,
}

impl GpuCursorOverlay {
    pub fn new(device: &ID3D11Device, context: &ID3D11DeviceContext) -> Result<Self> {
        let vs_blob = compile_shader(CURSOR_HLSL, b"vs_main\0", b"vs_4_0\0")?;
        let ps_blob = compile_shader(CURSOR_HLSL, b"ps_main\0", b"ps_4_0\0")?;

        let vs_bytes = unsafe {
            std::slice::from_raw_parts(
                vs_blob.GetBufferPointer() as *const u8,
                vs_blob.GetBufferSize(),
            )
        };
        let ps_bytes = unsafe {
            std::slice::from_raw_parts(
                ps_blob.GetBufferPointer() as *const u8,
                ps_blob.GetBufferSize(),
            )
        };

        let mut vs_opt: Option<ID3D11VertexShader> = None;
        unsafe { device.CreateVertexShader(vs_bytes, None, Some(&mut vs_opt))? };
        let vs = vs_opt.ok_or_else(|| Error::from_hresult(E_FAIL))?;

        let mut ps_opt: Option<ID3D11PixelShader> = None;
        unsafe { device.CreatePixelShader(ps_bytes, None, Some(&mut ps_opt))? };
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

        log_info!("DXGI GPU cursor shader initialized (zero CPU readback)");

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
            cached_desktop_ptr: 0,
            desktop_srv: None,
            cached_comp_ptr: 0,
            comp_rtv: None,
        })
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
            return Ok(());
        };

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
        self.cached_desktop_ptr = 0;
        self.desktop_srv = None;
        self.cached_comp_ptr = 0;
        self.comp_rtv = None;
    }

    /// Dimensions `(width, height)` in pixels of the currently uploaded GPU cursor shape.
    pub fn cursor_size(&self) -> (u32, u32) {
        (self.cursor_w, self.cursor_h)
    }

    /// Composite the cached GPU cursor texture onto `composited` (which already holds a GPU copy
    /// of `desktop`) using a single 4-vertex quad draw call. Zero CPU readback.
    pub fn draw(
        &mut self,
        desktop: &ID3D11Texture2D,
        composited: &ID3D11Texture2D,
        screen_w: u32,
        screen_h: u32,
        cursor_x: i32,
        cursor_y: i32,
    ) -> Result<()> {
        if self.cursor_srv.is_none() || self.cursor_w == 0 || self.cursor_h == 0 {
            return Ok(());
        }

        // Refresh cached SRV / RTV only if the underlying texture pointers changed.
        let desk_ptr = windows::core::Interface::as_raw(desktop) as usize;
        if self.desktop_srv.is_none() || self.cached_desktop_ptr != desk_ptr {
            let mut srv_opt: Option<ID3D11ShaderResourceView> = None;
            unsafe { self.device.CreateShaderResourceView(desktop, None, Some(&mut srv_opt))? };
            self.desktop_srv = srv_opt;
            self.cached_desktop_ptr = desk_ptr;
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

            let srvs = [self.cursor_srv.clone(), self.desktop_srv.clone()];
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

fn compile_shader(src: &str, entry: &[u8], target: &[u8]) -> Result<ID3DBlob> {
    let mut code: Option<ID3DBlob> = None;
    let mut errors: Option<ID3DBlob> = None;
    let res = unsafe {
        D3DCompile(
            src.as_ptr().cast::<c_void>(),
            src.len(),
            PCSTR::null(),
            None,
            None,
            PCSTR(entry.as_ptr()),
            PCSTR(target.as_ptr()),
            0,
            0,
            &mut code,
            Some(&mut errors),
        )
    };
    if let Err(e) = res {
        if let Some(err_blob) = errors {
            let msg = unsafe {
                let slice = std::slice::from_raw_parts(
                    err_blob.GetBufferPointer() as *const u8,
                    err_blob.GetBufferSize(),
                );
                String::from_utf8_lossy(slice).into_owned()
            };
            log_info!("Cursor shader compile error: {msg}");
        }
        return Err(e);
    }
    code.ok_or_else(|| Error::from_hresult(E_FAIL))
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
