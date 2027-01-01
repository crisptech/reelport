// The stage's picture as an encoder takes it (compose.rs, Stage::read_planes): a plane of brightness at full size, then
// one of the two colours at half the width and height, in the narrow range (16 to 235 and 16 to 240 of 255).

Texture2D<float4> stage : register(t2);

cbuffer Planes : register(b0) {
    float4 wide;    // width and height of the stage, the plane (0 brightness, 1 the colours), dither (0 or 1)
    float4 code;    // brightness: zero and range; the colours: their middle and range, in steps of the encoder's numbers
    float4 steps;   // what one such step is in the target (0 to 1), the highest and the lowest step
    float4 row_y;   // brightness and the two colours from red, green and blue
    float4 row_b;
    float4 row_r;
};

float4 ps_main(float4 pos : SV_Position) : SV_Target {
    float shift = wide.w > 0.5 ? frac(52.9829189 * frac(dot(floor(pos.xy), float2(0.06711056, 0.00583715)))) : 0.5;
    float2 v;
    if (wide.z < 0.5) {
        float3 c = saturate(stage.Load(int3(pos.xy, 0)).rgb);
        v = (code.x + code.y * dot(row_y.xyz, c)).xx;
    } else {
        // A colour belongs to the left one of its two pixels and lies between its two rows: -1 0 9 16 9 0 -1 across and
        // -1 9 9 -1 down (cubics). A plain average takes 1.5 dB more from colours that were halved before.
        static const int2 ACROSS[5] = { int2(-3, -1), int2(-1, 9), int2(0, 16), int2(1, 9), int2(3, -1) };
        static const int DOWN[4] = { -1, 9, 9, -1 };
        int2 at = int2(pos.xy) * 2, last = int2(wide.xy) - 1;
        float3 c = 0.0;
        [unroll] for (int j = 0; j < 4; j++) {
            [unroll] for (int i = 0; i < 5; i++) {
                c += (DOWN[j] * ACROSS[i].y) * saturate(stage.Load(int3(clamp(at + int2(ACROSS[i].x, j - 1), 0, last), 0)).rgb);
            }
        }
        v = code.z + code.w / 512.0 * float2(dot(row_b.xyz, c), dot(row_r.xyz, c));
    }
    v = clamp(floor(v + shift), steps.z, steps.y) * steps.x;
    return float4(v, 0.0, 1.0);
}
