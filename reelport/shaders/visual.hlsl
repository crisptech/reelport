// The visualizer: one triangle over the window; every pixel works out what it shows from the constant buffer
// (the card, then the bars of a spectrum or the meters of the channels), with edges smoothed by distance.

cbuffer Visual : register(b0) {
    float4 size;      // width, height (pixels), style (1 bars, 2 levels), count (bars or channels)
    float4 card;      // the card: left, top, right, bottom (pixels)
    float4 inner;     // where the bars or meters go: left, top, right, bottom
    float4 misc;      // card radius, scale (DPI / 96), gap (share of a bar's pitch), hot (level a meter turns hot at)
    float4 c_bg;
    float4 c_surface;
    float4 c_border;
    float4 c_bar;
    float4 c_low;
    float4 c_peak;
    float4 c_hot;
    float4 values[64]; // x: the level 0..1, y: the peak 0..1
};

float4 vs_main(uint id : SV_VertexID) : SV_Position {
    float2 uv = float2((id << 1) & 2, id & 2);
    return float4(uv * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
}

// signed distance from p to a box from lo to hi with corners of radius r (negative inside)
float box(float2 p, float2 lo, float2 hi, float r) {
    float2 c = (lo + hi) * 0.5;
    float2 h = max((hi - lo) * 0.5 - r, 0.0);
    float2 q = abs(p - c) - h;
    return length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - r;
}

// how much of the pixel a shape covers, from the distance to its edge
float cover(float d) {
    return saturate(0.5 - d);
}

float3 bars(float2 p, float3 col, float s) {
    int n = (int)size.w;
    float w = inner.z - inner.x;
    float h = inner.w - inner.y;
    float pitch = w / n;
    int i = clamp((int)floor((p.x - inner.x) / pitch), 0, n - 1);
    float half_gap = pitch * misc.z * 0.5;
    float x0 = inner.x + i * pitch + half_gap;
    float x1 = inner.x + (i + 1) * pitch - half_gap;
    float r = min(2.0 * s, (x1 - x0) * 0.5);
    float level = values[i].x;
    float peak = values[i].y;
    // the bar: from the floor up, at least a sliver so a quiet band still shows where it is
    float top = inner.w - max(level * h, 2.0 * s);
    float t = saturate((inner.w - p.y) / h);
    float3 fill = lerp(c_low.rgb, c_bar.rgb, 0.45 + 0.55 * t);
    col = lerp(col, fill, cover(box(p, float2(x0, top), float2(x1, inner.w + r), r)));
    // the peak: a cap that stays a moment above the bar, then falls
    if (peak > level + 0.004) {
        float py = inner.w - peak * h;
        col = lerp(col, c_peak.rgb, 0.85 * cover(box(p, float2(x0, py - 2.0 * s), float2(x1, py), s)));
    }
    return col;
}

float3 levels(float2 p, float3 col, float s) {
    int n = (int)size.w;
    float w = inner.z - inner.x;
    float h = inner.w - inner.y;
    float gap = 10.0 * s;
    float row = min((h - gap * (n - 1)) / n, 26.0 * s);
    float stack = row * n + gap * (n - 1);
    float y0 = inner.y + (h - stack) * 0.5;
    int i = clamp((int)floor((p.y - y0) / (row + gap)), 0, n - 1);
    float top = y0 + i * (row + gap);
    float2 lo = float2(inner.x, top);
    float2 hi = float2(inner.z, top + row);
    float r = min(4.0 * s, row * 0.5);
    float track = box(p, lo, hi, r);
    col = lerp(col, c_low.rgb, cover(track));
    float level = values[i].x;
    float peak = values[i].y;
    float x_level = inner.x + level * w;
    // the fill, in segments of 3 dB (20 across the 60 dB scale); hot past `misc.w`
    float seg = w / 20.0;
    float in_seg = (p.x - inner.x) - floor((p.x - inner.x) / seg) * seg;
    float gap_cover = (p.x - inner.x) > seg * 0.5 ? saturate(1.5 * s + 0.5 - in_seg) : 0.0;
    float fill = cover(max(track, p.x - x_level)) * (1.0 - gap_cover);
    float3 ink = (p.x - inner.x) >= misc.w * w ? c_hot.rgb : c_bar.rgb;
    col = lerp(col, ink, fill);
    // the peak held: a mark across the meter
    if (peak > 0.002) {
        float xp = inner.x + peak * w;
        col = lerp(col, c_peak.rgb, 0.9 * cover(box(p, float2(xp - 2.0 * s, top - 2.0 * s), float2(xp, top + row + 2.0 * s), 0.5 * s)));
    }
    return col;
}

float4 ps_main(float4 pos : SV_Position) : SV_Target {
    float2 p = pos.xy;
    float s = misc.y;
    float3 col = c_bg.rgb;
    float d = box(p, card.xy, card.zw, misc.x);
    col = lerp(col, c_border.rgb, cover(d));
    col = lerp(col, c_surface.rgb, cover(d + s));
    if (size.w >= 1.0 && p.x >= inner.x - 4.0 * s && p.x <= inner.z + 4.0 * s && p.y >= inner.y - 4.0 * s && p.y <= inner.w + 4.0 * s) {
        col = size.z < 1.5 ? bars(p, col, s) : levels(p, col, s);
    }
    return float4(col, 1.0);
}
