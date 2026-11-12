// NV12 to RGB: one triangle that covers the viewport, luma and chroma sampled from the two planes of one NV12
// texture, BT.709 limited range (what players assume for HD video without colour tags).

Texture2D<float> luma : register(t0);
Texture2D<float2> chroma : register(t1);
SamplerState linear_clamp : register(s0);

struct VsOut {
    float4 pos : SV_Position;
    float2 uv : TEXCOORD0;
};

VsOut vs_main(uint id : SV_VertexID) {
    VsOut o;
    float2 uv = float2((id << 1) & 2, id & 2);
    o.pos = float4(uv * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
    o.uv = uv;
    return o;
}

float4 ps_main(VsOut i) : SV_Target {
    float y = (luma.Sample(linear_clamp, i.uv) - 16.0 / 255.0) * (255.0 / 219.0);
    float2 c = (chroma.Sample(linear_clamp, i.uv) - 128.0 / 255.0) * (255.0 / 224.0);
    float3 rgb = float3(y + 1.5748 * c.y, y - 0.1873 * c.x - 0.4681 * c.y, y + 1.8556 * c.x);
    return float4(saturate(rgb), 1.0);
}
