// NV12 to RGB: one triangle that covers the viewport; luma and chroma are sampled from one slice of the
// decoder's NV12 texture array (an R8 and an R8G8 view of that slice) and converted with the stream's colour
// matrix and range, which come in the constant buffer.

Texture2DArray<float> luma : register(t0);
Texture2DArray<float2> chroma : register(t1);
SamplerState linear_clamp : register(s0);

cbuffer Colour : register(b0) {
    float4 row_r;   // R = dot(row_r, (Y, Cb, Cr, 1))
    float4 row_g;
    float4 row_b;
    float4 uv_map;  // texture coordinate = uv * uv_map.xy + uv_map.zw (the visible part of the coded picture)
    float4 lit;     // x: how the numbers stand for light (light.hlsl); y, z: how far aside the colour samples are looked up
};

// The picture's turn for showing (the vertex shader's): picture uv = (dot(turn.xy, uv), dot(turn.zw, uv)) +
// turn_at.xy, where uv is where the pixel is in the turned picture (identity: turn (1, 0, 0, 1), turn_at 0)
cbuffer Turn : register(b1) {
    float4 turn;
    float4 turn_at;
};

struct VsOut {
    float4 pos : SV_Position;
    float2 uv : TEXCOORD0;
};

VsOut vs_main(uint id : SV_VertexID) {
    VsOut o;
    float2 uv = float2((id << 1) & 2, id & 2);
    o.pos = float4(uv * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
    o.uv = float2(dot(turn.xy, uv), dot(turn.zw, uv)) + turn_at.xy;
    return o;
}

float4 ps_main(VsOut i) : SV_Target {
    float3 at = float3(i.uv * uv_map.xy + uv_map.zw, 0.0);
    float4 v = float4(luma.Sample(linear_clamp, at), chroma.Sample(linear_clamp, at + float3(lit.yz, 0.0)), 1.0);
    return float4(shown(float3(dot(row_r, v), dot(row_g, v), dot(row_b, v)), lit.x), 1.0);
}
