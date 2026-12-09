cbuffer CursorParams : register(b0) {
    float2 screen_size;
    float2 cursor_pos;
    float2 cursor_size;
    float2 patch_origin;
    float2 patch_size;
    uint   mode;
    uint   _pad;
};

Texture2D<float4> cursor_tex : register(t0);
Texture2D<float4> bg_tex     : register(t1);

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
    int2 max_cur = max(int2(cursor_size) - int2(1, 1), int2(0, 0));
    int2 ccoord = clamp(int2(inp.uv * cursor_size), int2(0, 0), max_cur);
    int2 max_bg = max(int2(patch_size) - int2(1, 1), int2(0, 0));
    int2 bg_coord = clamp(int2(inp.pos.xy) - int2(patch_origin), int2(0, 0), max_bg);
    float4 cur = cursor_tex.Load(int3(ccoord, 0));
    float4 bg  = bg_tex.Load(int3(bg_coord, 0));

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
