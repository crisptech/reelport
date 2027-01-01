// One layer of the video editor's picture (compose.rs): a triangle over the whole stage; each pixel looks up where it
// lies in the layer's picture, takes the colour there (a decoded video picture, a texture or a plain colour), corrects
// it, and lays it over what is below. Colours are multiplied by their alpha on the stage.

#define NEAR 0.9 // how quickly a place that differs by more than its noise stops counting

Texture2DArray<float> luma : register(t0);
Texture2DArray<float2> chroma : register(t1);
Texture2D<float4> still : register(t2);
Texture3D<float4> table : register(t3);
Texture2D<float4> under : register(t4);
Texture2D<float4> mask : register(t5);
Texture2D<float4> second : register(t6);
SamplerState linear_clamp : register(s0);

cbuffer Layer : register(b0) {
    float4 place[3];      // picture = place * (x, y, 1), divided by its third number; (0, 0) to (1, 1) is the whole picture
    float4 mask_place[3]; // the same for the mask
    float4 crop;          // the part shown: left, top, right, bottom
    float4 colour;        // kind 2: the colour, not multiplied; kind 0: x is how the numbers stand for light (light.hlsl),
                          // y and z how far aside the colour samples are looked up
    float4 row_r;         // kind 0: R = dot(row_r, (Y, Cb, Cr, 1))
    float4 row_g;
    float4 row_b;
    float4 uv_map;        // kind 0: the visible part of the coded picture
    float4 how;           // kind (0 video, 1 texture, 2 colour), blend mode, opacity, entries of the table a side (0: none)
    float4 size;          // the picture's width and height, how far its edges are softened (pixels of the stage), dither
    float4 key;           // what is taken out: Cb, Cr, nearer than this is clear, farther than this stays
    float4 more;          // key on, colour spill taken out (0 to 1), mask (0 none, 1 its alpha, 2 the rest), noise taken out (its spread, 0 to 1)
    float4 change;        // from the picture to a second one: kind (0 none), how far (0 to 1), softness, angle in radians
};

float4 vs_main(uint id : SV_VertexID) : SV_Position {
    float2 uv = float2((id << 1) & 2, id & 2);
    return float4(uv * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
}

// mask_place[0].w: the brightness of the colour taken out (0: what is half clear keeps that colour's share)
// place[0].w: the stage's picture: 0 an ordinary one, 1 HDR (light.hlsl's numbers), 2 HDR laid on an ordinary screen;
// place[1].w: 1 when the texture holds the stage's own kind of picture already
float3 to_rgb(float4 v) {
    float3 c = float3(dot(row_r, v), dot(row_g, v), dot(row_b, v));
    if (place[0].w > 0.5) return kept(c, colour.x);
    return shown(c, colour.x);
}

float4 one(float2 uv) {
    if (how.x < 0.5) {
        float3 at = float3(uv * uv_map.xy + uv_map.zw, 0.0);
        float4 v = float4(luma.SampleLevel(linear_clamp, at, 0), chroma.SampleLevel(linear_clamp, at + float3(colour.yz, 0.0), 0), 1.0);
        return float4(to_rgb(v), 1.0);
    }
    return still.SampleLevel(linear_clamp, uv, 0);
}

// Noise taken out: the mean of the places nearby that look alike (non-local means, Buades et al. 2005). How alike two
// places are is told by the 3 x 3 pixels around them; what noise alone makes them differ is left out of it.
float alike(float far, float noise) { return exp(-max(far - 2.0 * noise * noise, 0.0) / (NEAR * NEAR * noise * noise)); }

float4 cleaned(float2 uv, float noise) {
    int i, j, k;
    if (how.x > 0.5) {
        float2 px = 1.0 / size.xy;
        float4 mine[9], sum = 0.0;
        float whole = 0.0, most = 0.0;
        [unroll] for (k = 0; k < 9; k++) mine[k] = still.SampleLevel(linear_clamp, uv + float2(k % 3 - 1, k / 3 - 1) * px, 0);
        [loop] for (j = -3; j <= 3; j++) {
            [loop] for (i = -3; i <= 3; i++) {
                if (i == 0 && j == 0) continue;
                float far = 0.0;
                [unroll] for (k = 0; k < 9; k++) {
                    float3 d = still.SampleLevel(linear_clamp, uv + (float2(i, j) + float2(k % 3 - 1, k / 3 - 1)) * px, 0).rgb - mine[k].rgb;
                    far += dot(d, d);
                }
                float w = alike(far / 27.0, noise);
                sum += w * still.SampleLevel(linear_clamp, uv + float2(i, j) * px, 0);
                whole += w;
                most = max(most, w);
            }
        }
        most = max(most, 1e-4);
        return (sum + most * mine[4]) / (whole + most);
    }
    float3 at = float3(uv * uv_map.xy + uv_map.zw, 0.0);
    float2 bright, half_size; // the sizes of the coded picture
    float slices;
    luma.GetDimensions(bright.x, bright.y, slices);
    chroma.GetDimensions(half_size.x, half_size.y, slices);
    // the scale from what is stored to what is shown, where the noise was measured
    float spread_y = noise / max(dot(abs(float3(row_r.x, row_g.x, row_b.x)), 1.0 / 3.0), 1e-3);
    float y[9], ysum = 0.0, whole = 0.0, most = 0.0;
    [unroll] for (k = 0; k < 9; k++) y[k] = luma.SampleLevel(linear_clamp, at + float3((float2(k % 3 - 1, k / 3 - 1)) / bright, 0.0), 0);
    [loop] for (j = -3; j <= 3; j++) {
        [loop] for (i = -3; i <= 3; i++) {
            if (i == 0 && j == 0) continue;
            float far = 0.0;
            float middle = 0.0;
            [unroll] for (k = 0; k < 9; k++) {
                float v = luma.SampleLevel(linear_clamp, at + float3((float2(i, j) + float2(k % 3 - 1, k / 3 - 1)) / bright, 0.0), 0);
                if (k == 4) middle = v;
                far += (v - y[k]) * (v - y[k]);
            }
            float w = alike(far / 9.0, spread_y);
            ysum += w * middle;
            whole += w;
            most = max(most, w);
        }
    }
    most = max(most, 1e-4);
    float y2 = (ysum + most * y[4]) / (whole + most);

    // colour is coarser and its noise as well: its own places, told apart by the brightness there too
    float2 c[9], csum = 0.0;
    float spread_c = spread_y * 0.35;
    whole = most = 0.0;
    [unroll] for (k = 0; k < 9; k++) c[k] = chroma.SampleLevel(linear_clamp, at + float3(float2(k % 3 - 1, k / 3 - 1) / half_size + colour.yz, 0.0), 0);
    [loop] for (j = -3; j <= 3; j++) {
        [loop] for (i = -3; i <= 3; i++) {
            if (i == 0 && j == 0) continue;
            float far = 0.0;
            float2 middle = 0.0;
            [unroll] for (k = 0; k < 9; k++) {
                float2 v = chroma.SampleLevel(linear_clamp, at + float3((float2(i, j) + float2(k % 3 - 1, k / 3 - 1)) / half_size + colour.yz, 0.0), 0);
                if (k == 4) middle = v;
                far += dot(v - c[k], v - c[k]);
            }
            float there = luma.SampleLevel(linear_clamp, at + float3(float2(i, j) / half_size, 0.0), 0) - y2;
            float w = alike(far / 18.0, spread_c) * exp(-there * there / (2.25 * spread_y * spread_y));
            csum += w * middle;
            whole += w;
            most = max(most, w);
        }
    }
    most = max(most, 1e-4);
    return float4(to_rgb(float4(y2, (csum + most * c[4]) / (whole + most), 1.0)), 1.0);
}

float4 within(Texture2D<float4> t, float2 uv) {
    return all(uv >= 0.0) && all(uv <= 1.0) ? t.SampleLevel(linear_clamp, uv, 0) : 0.0;
}

// two pictures of one size on their way from the first to the second
float4 changing(float2 uv) {
    int kind = (int)change.x;
    float k = change.y;
    float2 way = float2(cos(change.w), sin(change.w));
    if (kind == 3 || kind == 4) { // push: both move; slide: the second moves over the first
        way /= max(abs(way.x), abs(way.y)); // so far that nothing of it is left at the ends, at any angle
        float4 b = within(second, uv + way * (1.0 - k));
        float4 a = within(still, kind == 3 ? uv - way * k : uv);
        return b + a * (1.0 - b.a);
    }
    float4 a = still.SampleLevel(linear_clamp, uv, 0), b = second.SampleLevel(linear_clamp, uv, 0);
    if (kind == 1) return lerp(a, b, k);
    if (kind == 5 || kind == 6) { // through black, through white
        float4 shade = kind == 5 ? float4(0.0, 0.0, 0.0, 1.0) : float4(1.0, 1.0, 1.0, 1.0);
        return k < 0.5 ? lerp(a, shade * a.a, k * 2.0) : lerp(shade * b.a, b, k * 2.0 - 1.0);
    }
    float2 p = (uv - 0.5) * float2(size.x / size.y, 1.0);
    float half_w = size.x / size.y * 0.5;
    float at; // 0 where the second picture shows first, 1 where it shows last
    if (kind == 2) at = dot(p, way) / (2.0 * (abs(way.x) * half_w + abs(way.y) * 0.5)) + 0.5; // a wipe
    else if (kind == 7) at = length(p) / length(float2(half_w, 0.5));                           // a circle opening
    else if (kind == 8) at = frac((atan2(p.x, -p.y) - change.w) / 6.28318531 + 2.0);             // a clock's hand
    else at = abs(dot(p, way)) / (abs(way.x) * half_w + abs(way.y) * 0.5);                      // doors opening
    float soft = max(change.z, 1e-4);
    return lerp(b, a, smoothstep(0.0, 1.0, (at - k * (1.0 + soft) + soft) / soft));
}

float lum(float3 c) { return dot(c, float3(0.3, 0.59, 0.11)); }
float low(float3 c) { return min(c.r, min(c.g, c.b)); }
float top(float3 c) { return max(c.r, max(c.g, c.b)); }

float3 set_lum(float3 c, float want) {
    c += want - lum(c);
    float l = lum(c), n = low(c), x = top(c);
    if (n < 0.0) c = l + (c - l) * l / (l - n);
    if (x > 1.0) c = l + (c - l) * (1.0 - l) / (x - l);
    return c;
}

float3 set_sat(float3 c, float s) {
    float n = low(c), r = top(c) - n;
    return r > 0.0 ? (c - n) * s / r : float3(0.0, 0.0, 0.0);
}

float dodge(float b, float s) { return b <= 0.0 ? 0.0 : s >= 1.0 ? 1.0 : min(1.0, b / (1.0 - s)); }
float burn(float b, float s) { return b >= 0.999999 ? 1.0 : s <= 0.0 ? 0.0 : 1.0 - min(1.0, (1.0 - b) / s); }
float hard(float b, float s) { return s <= 0.5 ? b * 2.0 * s : b + (2.0 * s - 1.0) - b * (2.0 * s - 1.0); }

float soft(float b, float s) {
    float d = b <= 0.25 ? ((16.0 * b - 12.0) * b + 4.0) * b : sqrt(b);
    return s <= 0.5 ? b - (1.0 - 2.0 * s) * b * (1.0 - b) : b + (2.0 * s - 1.0) * (d - b);
}

float channel(int m, float b, float s) {
    [branch] switch (m) {
    case 2: return min(b, s);
    case 3: return b * s;
    case 4: return burn(b, s);
    case 5: return max(b + s - 1.0, 0.0);
    case 7: return max(b, s);
    case 8: return b + s - b * s;
    case 9: return dodge(b, s);
    case 10: return min(b + s, 1.0);
    case 12: return hard(s, b);
    case 13: return soft(b, s);
    case 14: return hard(b, s);
    case 15: return s <= 0.5 ? burn(b, 2.0 * s) : dodge(b, 2.0 * s - 1.0);
    case 16: return saturate(b + 2.0 * s - 1.0);
    case 17: return s <= 0.5 ? min(b, 2.0 * s) : max(b, 2.0 * s - 1.0);
    case 18: return b + s >= 0.999999 ? 1.0 : 0.0;
    case 19: return abs(b - s);
    case 20: return b + s - 2.0 * b * s;
    case 21: return max(b - s, 0.0);
    case 22: return s <= 0.0 ? (b > 0.0 ? 1.0 : 0.0) : min(b / s, 1.0);
    default: return s;
    }
}

float3 blend(int m, float3 b, float3 s) {
    if (m == 6) return lum(s) < lum(b) ? s : b;
    if (m == 11) return lum(s) > lum(b) ? s : b;
    if (m == 23) return set_lum(set_sat(s, top(b) - low(b)), lum(b));
    if (m == 24) return set_lum(set_sat(b, top(s) - low(s)), lum(b));
    if (m == 25) return set_lum(s, lum(b));
    if (m == 26) return set_lum(b, lum(s));
    return float3(channel(m, b.r, s.r), channel(m, b.g, s.g), channel(m, b.b, s.b));
}

// an even spread of 0 to 1 over the pixels (the share of "dissolve", and a dither)
float spread(float2 p) {
    return frac(52.9829189 * frac(dot(floor(p), float2(0.06711056, 0.00583715))));
}

float4 ps_main(float4 pos : SV_Position) : SV_Target {
    float3 p = float3(pos.xy, 1.0);
    float3 q = float3(dot(place[0].xyz, p), dot(place[1].xyz, p), dot(place[2].xyz, p));
    float2 uv = q.xy / q.z;
    float2 across = ddx(uv), down = ddy(uv);
    if (q.z <= 0.0) discard;

    // how much of the pixel the picture covers, from how far its edges are away in pixels of the stage
    float2 steep = max(sqrt(across * across + down * down), 1e-9);
    float4 far = float4(uv - crop.xy, crop.zw - uv) / float4(steep, steep);
    float4 edge = size.z > 0.0 ? smoothstep(0.0, 1.0, far / max(size.z, 1e-6)) : saturate(far + 0.5);
    float cover = edge.x * edge.y * edge.z * edge.w;
    if (cover <= 0.0) discard;

    float4 c;
    if (how.x > 1.5) {
        c = float4(colour.rgb * colour.a, colour.a);
    } else if (change.x > 0.5) {
        c = changing(uv);
    } else {
        // a picture made smaller: the mean of as many places as it takes to miss none of its pixels
        uv = clamp(uv, crop.xy, crop.zw);
        int n = clamp((int)ceil(length(across * size.xy) * 0.5 - 0.02), 1, 8);
        int m = clamp((int)ceil(length(down * size.xy) * 0.5 - 0.02), 1, 8);
        c = 0.0;
        [loop] for (int j = 0; j < m; j++) {
            [loop] for (int i = 0; i < n; i++) {
                float2 to = uv + across * ((i + 0.5) / n - 0.5) + down * ((j + 0.5) / m - 0.5);
                [branch] if (more.w > 0.0) c += cleaned(to, more.w);
                else c += one(to);
            }
        }
        c /= n * m;
    }
    float3 s = c.a > 0.0 ? c.rgb / max(c.a, 1e-6) : float3(0.0, 0.0, 0.0);

    bool hdr = place[0].w > 0.5 && place[0].w < 1.5;
    if (hdr && how.x > 0.5 && place[1].w < 0.5) s = raised(s);
    float3 full = s, plain = s;
    bool changed = hdr && (more.x > 0.5 || how.w > 1.5);
    if (changed) s = plain = shown(full, 2.0); // a key and a grade are made on what an ordinary screen shows
    if (place[0].w > 1.5) s = shown(s, 2.0);

    if (more.x > 0.5) {
        float y = dot(s, float3(0.2126, 0.7152, 0.0722));
        float2 cbcr = float2((s.b - y) / 1.8556, (s.r - y) / 1.5748);
        float stays = smoothstep(key.z, max(key.w, key.z + 1e-4), distance(cbcr, key.xy));
        c.a *= stays;
        // what is half clear is a mix of the screen and what is in front of it: the screen's share is taken out
        float light = mask_place[0].w;
        if (light > 0.0 && stays < 1.0) {
            float3 lit = light + float3(1.5748 * key.y, -0.18732 * key.x - 0.46812 * key.y, 1.8556 * key.x);
            s = clamp((s - (1.0 - stays) * lit) / max(stays, 1e-3), 0.0, max(s, 1.0));
            y = dot(s, float3(0.2126, 0.7152, 0.0722));
            cbcr = float2((s.b - y) / 1.8556, (s.r - y) / 1.5748);
        }
        // the screen's light on what is in front of it
        float2 way = normalize(key.xy + 1e-9);
        float much = max(dot(cbcr, way), 0.0) * more.y;
        cbcr -= way * much;
        s = y + float3(1.5748 * cbcr.y, -0.18732 * cbcr.x - 0.46812 * cbcr.y, 1.8556 * cbcr.x);
    }
    if (how.w > 1.5) {
        s = table.SampleLevel(linear_clamp, saturate(s) * ((how.w - 1.0) / how.w) + 0.5 / how.w, 0).rgb;
    }

    if (changed) s = regraded(full, plain, s);

    float a = c.a * cover * how.z;
    if (more.z > 0.5) {
        float3 w = float3(dot(mask_place[0].xyz, p), dot(mask_place[1].xyz, p), dot(mask_place[2].xyz, p));
        float2 at = w.xy / w.z;
        float there = w.z > 0.0 && all(at >= 0.0) && all(at <= 1.0) ? mask.SampleLevel(linear_clamp, at, 0).a : 0.0;
        a *= more.z > 1.5 ? 1.0 - there : there;
    }
    int mode = (int)how.y;
    if (mode == 1) a = a > spread(pos.xy) ? 1.0 : 0.0;
    if (mode < 2) return float4(s * a + (size.w > 0.0 ? (spread(pos.xy) - 0.5) * size.w : 0.0), a);

    float4 b = under.Load(int3(int2(pos.xy), 0));
    float3 mixed = blend(mode, b.a > 0.0 ? b.rgb / max(b.a, 1e-6) : float3(0.0, 0.0, 0.0), s);
    return float4(a * (1.0 - b.a) * s + a * b.a * mixed + (1.0 - a) * b.rgb, a + (1.0 - a) * b.a);
}
