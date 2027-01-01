// A subtitle overlay laid over the picture: one triangle that covers the viewport (set to the overlay's box), each
// pixel read 1:1 from the overlay texture (premultiplied BGRA) and blended with ONE, INV_SRC_ALPHA.

Texture2D<float4> ink : register(t0);

// place.xy: the overlay's top-left corner in render target pixels
cbuffer Place : register(b0) {
    float4 place;
};

float4 vs_main(uint id : SV_VertexID) : SV_Position {
    float2 uv = float2((id << 1) & 2, id & 2);
    return float4(uv * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
}

float4 ps_main(float4 pos : SV_Position) : SV_Target {
    return ink.Load(int3(int2(pos.xy - place.xy), 0));
}
