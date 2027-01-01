// HDR video to what an ordinary screen shows (put in front of nv12.hlsl and compose.hlsl by build.rs; light.rs does the
// same on the processor). `light` says how the numbers stand for light: 0 as ordinary video, 1 PQ (SMPTE ST 2084),
// 2 HLG (ITU-R BT.2100).

static const float WHITE = 203.0;  // candelas a square metre of the paper white of HDR (ITU-R BT.2408): the screen's white
static const float PEAK = 1000.0;  // the brightest the film is taken to be

float pq(float nits) {
    float p = pow(saturate(nits / 10000.0), 0.1593017578125);
    return pow((0.8359375 + 18.8515625 * p) / (1.0 + 18.6875 * p), 78.84375);
}

float3 pq_light(float3 v) {
    float3 p = pow(saturate(v), 1.0 / 78.84375);
    return 10000.0 * pow(max(p - 0.8359375, 0.0) / (18.8515625 - 18.6875 * p), 1.0 / 0.1593017578125);
}

float3 hlg_light(float3 v) {
    v = saturate(v);
    float3 low = v * v / 3.0, high = (exp((v - 0.55991073) / 0.17883277) + 0.28466892) / 12.0;
    float3 scene = float3(v.x <= 0.5 ? low.x : high.x, v.y <= 0.5 ? low.y : high.y, v.z <= 0.5 ? low.z : high.z);
    return PEAK * pow(max(dot(scene, float3(0.2627, 0.6780, 0.0593)), 1e-6), 0.2) * scene;
}

// How bright `nits` is shown: as it is up to a knee, then bent so that PEAK becomes WHITE (ITU-R BT.2390, 5.4.1)
float bent(float nits) {
    float top = pq(PEAK), most = pq(WHITE) / top, knee = 1.5 * most - 0.5;
    float e = min(pq(nits) / top, 1.0);
    if (e <= knee) return nits;
    float t = (e - knee) / (1.0 - knee), t2 = t * t, t3 = t2 * t;
    e = (2.0 * t3 - 3.0 * t2 + 1.0) * knee + (t3 - 2.0 * t2 + t) * (1.0 - knee) + (3.0 * t2 - 2.0 * t3) * most;
    return pq_light((e * top).xxx).x;
}

float3 shown(float3 v, float light) {
    if (light < 0.5) return saturate(v);
    float3 c = light < 1.5 ? pq_light(v) : hlg_light(v);
    float most = max(c.x, max(c.y, c.z));
    c *= bent(most) / max(most, 1e-4) / WHITE;
    // BT.2020's primaries to BT.709's (ITU-R BT.2087); what those can't show is drawn towards grey of the same brightness
    c = float3(dot(c, float3(1.660491, -0.587641, -0.072850)), dot(c, float3(-0.124550, 1.132900, -0.008349)),
               dot(c, float3(-0.018151, -0.100579, 1.118730)));
    float y = saturate(dot(c, float3(0.2126, 0.7152, 0.0722)));
    float low = min(c.x, min(c.y, c.z)), high = max(c.x, max(c.y, c.z)), keep = 1.0;
    if (low < 0.0) keep = y / max(y - low, 1e-6);
    if (high > 1.0) keep = min(keep, (1.0 - y) / max(high - y, 1e-6));
    return pow(saturate(y + (c - y) * keep), 1.0 / 2.4);
}

// ---- the other way, for an HDR picture: its numbers are HLG's, in BT.2020's colours

static const float3x3 TO_2020 = {0.627404, 0.329283, 0.043313, 0.069097, 0.919540, 0.011362, 0.016391, 0.088013, 0.895595};
static const float3x3 TO_709 = {1.660491, -0.587641, -0.072850, -0.124550, 1.132900, -0.008349, -0.018151, -0.100579, 1.118730};

// HLG's numbers for light in nits of BT.2020's colours; what is brighter than PEAK becomes PEAK in the same colour
float3 hlg(float3 c) {
    c = max(c, 0.0) / PEAK;
    c /= max(1.0, max(c.x, max(c.y, c.z)));
    float3 e = c * pow(max(dot(c, float3(0.2627, 0.6780, 0.0593)), 1e-7), -1.0 / 6.0);
    float3 high = 0.17883277 * log(max(12.0 * e - 0.28466892, 1e-6)) + 0.55991073;
    return saturate(float3(e.x <= 1.0 / 12.0 ? sqrt(3.0 * e.x) : high.x, e.y <= 1.0 / 12.0 ? sqrt(3.0 * e.y) : high.y,
                           e.z <= 1.0 / 12.0 ? sqrt(3.0 * e.z) : high.z));
}

// An ordinary picture's colours in HDR: its white is the paper white
float3 raised(float3 v) { return hlg(mul(TO_2020, WHITE * pow(saturate(v), 2.4))); }

// A video's numbers (see `shown`) as an HDR picture's
float3 kept(float3 v, float light) {
    if (light < 0.5) return raised(v);
    return light < 1.5 ? hlg(pq_light(v)) : saturate(v);
}

// HDR's numbers changed as a grade changes what an ordinary screen shows: by how much more or less light that is
float3 regraded(float3 v, float3 was, float3 now) {
    float3 by = (pow(saturate(now), 2.4) + 1e-4) / (pow(saturate(was), 2.4) + 1e-4);
    return hlg(mul(TO_2020, mul(TO_709, hlg_light(v)) * by));
}
