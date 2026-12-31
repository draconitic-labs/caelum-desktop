// Aurora over a still lake.
//
// The curtains are vertical sheets: the set of points whose ground
// position lies on an iso-line of a slowly moving 2D field, between two
// heights. Marching a view ray through horizontal layers and testing the
// field where the ray crosses each layer renders exactly that volume.

const float TAU = 6.2831853;
const float LOOP = 4096.0;   // = period: motion closes after LOOP seconds

// A drift of `speed` units a second along a circle, periodic in LOOP.
vec2 drift(float t, float speed, float phase) {
    float r = speed * LOOP / TAU;
    float a = TAU * fract(t / LOOP) + phase;
    return r * vec2(cos(a), sin(a));
}

float vnoise(vec2 p) {
    vec2 i = floor(p);
    vec2 f = fract(p);
    f = f * f * (3.0 - 2.0 * f);
    return texture(noise, (i + f + 0.5) / 256.0).x;
}

float fbm3(vec2 p) {
    const mat2 R = mat2(0.8, -0.6, 0.6, 0.8);
    float s = 0.5 * vnoise(p);
    p = R * p * 2.03 + 17.1;
    s += 0.25 * vnoise(p);
    p = R * p * 2.01 + 31.7;
    s += 0.125 * vnoise(p);
    return s / 0.875;
}

uint uhash(uvec2 v) {
    v = v * 1664525u + 1013904223u;
    v.x += v.y * 1664525u;
    v.y += v.x * 1664525u;
    v ^= v >> 16u;
    v.x += v.y * 1664525u;
    v.y += v.x * 1664525u;
    v ^= v >> 16u;
    return v.x ^ v.y;
}

vec4 hash4(vec2 p) {
    uint h = uhash(uvec2(ivec2(p) + 65536));
    return vec4((uvec4(h, h >> 8u, h >> 16u, h >> 24u) & 255u)) / 255.0;
}

vec3 hueTurn(vec3 c, float a) {
    const vec3 k = vec3(0.57735);
    float ca = cos(a);
    return c * ca + cross(k, c) * sin(a) + k * dot(k, c) * (1.0 - ca);
}

// The curtains along ray `rd` (rd.y > 0), with a per-pixel jitter `j`.
//
// The curtains are folded ribbons on the ground (x east, y north): the
// ridges of a warped noise that varies faster northward, so they run
// east-west. Each ribbon glows from a lower edge up to a fading top, so
// the ray is marched through stacked horizontal layers between those
// heights and each layer reads the ribbon pattern where the ray crosses it.
// A running average along the march smooths the discrete layers; streaks
// that vary only along a ribbon become the vertical rays.
vec3 aurora(vec3 rd, float t, float j) {
    int n = int(layers);
    float fn = float(n);
    vec2 flow = drift(t, 0.012, 0.0);
    vec2 slow = drift(t, 0.004, 1.7);
    // Bending the projection keeps the far curtains from piling up at the
    // horizon (where a flat sky would put them infinitely far away).
    float reach = 1.0 / (rd.y * 1.6 + 0.22);
    vec3 acc = vec3(0.0);
    float avg = 0.0;
    for (int i = 0; i < 64; i++) {
        if (i >= n) break;
        float u = (float(i) + j) / fn;          // 0 at the lower edge
        float h = 1.0 + 0.7 * pow(u, 1.3);
        vec2 p = rd.xz * reach * h * 1.4;
        // Folds: a slow domain warp.
        vec2 w = p + flow;
        w += 0.9 * vec2(vnoise(w * 0.45 + slow), vnoise(w * 0.45 + slow + 17.3)) - 0.45;
        float r = 1.0 - abs(2.0 * vnoise(w * vec2(0.55, 1.9)) - 1.0);
        float r2 = r * r;
        float r4 = r2 * r2;
        float ribbon = r4 * r4 * r4;            // sharp: r^12
        // Rays: brightness that varies only along the ribbon.
        float rv = vnoise(vec2(w.x * 26.0, 3.0) + drift(t, 0.05, 0.3));
        float rays = 0.2 + 0.8 * rv * rv + 0.4 * vnoise(vec2(w.x * 5.0, 9.0) + drift(t, 0.02, 1.1));
        avg = mix(avg, ribbon * rays, 0.45);
        vec3 col = mix(vec3(0.15, 1.0, 0.42), vec3(0.55, 0.18, 0.95), smoothstep(0.25, 0.9, u));
        col = mix(col, vec3(1.0, 0.2, 0.35), smoothstep(0.7, 1.0, u) * 0.5);
        acc += col * avg * exp2(-u * 4.5);
    }
    float fade = smoothstep(0.0, 0.1, rd.y);    // thick air near the horizon
    return hueTurn(acc, hue * 3.14159) * (9.0 / fn) * intensity * fade;
}

vec3 stars(vec3 rd, float t) {
    vec2 sp = vec2(atan(rd.x, rd.z), asin(clamp(rd.y, -1.0, 1.0))) * 150.0;
    vec2 c = floor(sp);
    vec2 f = fract(sp) - 0.5;
    vec4 h = hash4(c);
    if (h.x < 0.9) return vec3(0.0);
    float d = length(f - (h.yz - 0.5) * 0.6);
    float tw = 0.65 + 0.35 * sin(TAU * fract(t * (0.25 + h.w) / 1.0 + h.y));
    float b = smoothstep(0.32, 0.0, d) * tw * (0.15 + 1.4 * h.w * h.w);
    return mix(vec3(0.65, 0.78, 1.0), vec3(1.0, 0.86, 0.7), h.z) * b;
}

// Ridge height (in ray-y units) at azimuth `x`: ridged noise, so peaks.
float ridged(float x) {
    float n = vnoise(vec2(x, 3.7));
    return 1.0 - abs(2.0 * n - 1.0);
}

float ridge(float x) {
    float r = 0.55 * ridged(x * 1.3 + 2.0) + 0.3 * ridged(x * 3.1 + 9.0) + 0.15 * ridged(x * 7.9);
    return 0.006 + 0.075 * r * r;
}

vec3 sky(vec3 rd, float t, float j, bool reflected) {
    float day = cSun.z;
    float el = cSun.x;
    float h = max(rd.y, 0.0);
    // Base gradient: night, twilight, day.
    vec3 night = mix(vec3(0.012, 0.02, 0.045), vec3(0.002, 0.004, 0.012), pow(h, 0.5));
    vec3 dayc = mix(vec3(0.55, 0.7, 0.9), vec3(0.18, 0.38, 0.75), pow(h, 0.6));
    float dusk = exp(-el * el * 60.0);          // the sun near the horizon
    vec3 col = mix(night, dayc, day);
    col += dusk * vec3(0.9, 0.38, 0.12) * exp(-h * 9.0) * 0.6;
    // Clouds hide what is above them.
    float cover = cWeather.z;
    vec2 cp = rd.xz / max(rd.y, 0.02) * 1.5 + drift(t, 0.02 + 0.004 * cWind.y, cWind.x);
    float cl = fbm3(cp * 0.6);
    float clouds = smoothstep(1.0 - cover - 0.15, 1.0 - cover + 0.35, cl) * cover * smoothstep(0.0, 0.08, rd.y);
    float clear = 1.0 - clouds;
    float dark = 1.0 - day;
    if (rd.y > 0.0) {
        col += stars(rd, t) * dark * clear * (reflected ? 0.5 : 1.0);
        col += aurora(rd, t, j) * dark * clear;
        // The moon, its phase from cSun.w: a disc on the image plane
        // (rd.xy / rd.z), so it is round on screen and in the reflection.
        vec2 mp = rd.xy / rd.z - vec2(-0.574, 0.433);
        float mdist = length(mp);
        float r = 0.02;
        float disc = smoothstep(r, r * 0.9, mdist);
        float xt = r * (1.0 - 2.0 * cSun.w);    // the terminator
        float lit = smoothstep(xt - 0.15 * r, xt + 0.15 * r, mp.x);
        col += vec3(1.0, 0.96, 0.88) * disc * mix(0.03, 1.0, lit) * dark * clear * 1.4;
        col += vec3(0.45, 0.5, 0.65) * exp(-mdist * 14.0) * 0.06 * cSun.w * dark * clear;
    }
    vec3 cloudCol = mix(vec3(0.02, 0.025, 0.04) + 0.03 * cSun.w, vec3(0.75, 0.77, 0.8), day);
    cloudCol += dusk * vec3(0.5, 0.25, 0.1) * 0.5;
    col = mix(col, cloudCol * (0.7 + 0.3 * cl), clouds);
    return col;
}

void mainImage(out vec4 fragColor, in vec2 fragCoord) {
    vec2 q = (fragCoord - 0.5 * iResolution.xy) / iResolution.y;
    vec3 rd = normalize(vec3(q.x, q.y + 0.22, 1.0));
    float t = iTime;
    float j = fract(52.9829189 * fract(dot(fragCoord, vec2(0.06711056, 0.00583715))));
    float az = atan(rd.x, rd.z);
    float hill = ridge(az);
    // A pixel's height in ray units: edges blend over it (no stairs when
    // the half-resolution frame is scaled up).
    float px = 1.5 / iResolution.y;
    vec3 col;
    if (rd.y > 0.0) {
        // The far ridge, lit faintly by the sky, against the sky.
        float a = smoothstep(-px, px, rd.y - hill);
        float d = clamp(rd.y / hill, 0.0, 1.0);
        vec3 rock = mix(vec3(0.004, 0.006, 0.01), vec3(0.02, 0.03, 0.05), d) * (0.4 + 2.0 * cSun.z);
        rock += vec3(0.01, 0.05, 0.025) * d * d * d * (1.0 - cSun.z) * intensity;
        col = mix(rock, a > 0.0 ? sky(rd, t, j, false) : vec3(0.0), a);
    } else {
        // The lake: the sky mirrored, rippled, darker at the bank.
        float dist = 0.3 / max(-rd.y, 0.003);
        vec2 wp = rd.xz * dist;
        vec2 rip = vec2(vnoise(wp * vec2(1.5, 6.0) + drift(t, 0.08, 0.0)),
                        vnoise(wp * vec2(1.5, 6.0) + 31.0 + drift(t, 0.08, 2.0))) - 0.5;
        vec3 rr = normalize(vec3(rd.x + rip.x * 0.01, -rd.y + rip.y * 0.006, rd.z));
        float a = smoothstep(-px, px, rr.y - ridge(atan(rr.x, rr.z)));
        vec3 refl = mix(vec3(0.003, 0.004, 0.008), a > 0.0 ? sky(rr, t, j, true) : vec3(0.0), a);
        float fres = 0.3 + 0.7 * pow(1.0 - clamp(-rd.y * 3.0, 0.0, 1.0), 4.0);
        col = mix(vec3(0.002, 0.004, 0.008), refl, fres);
    }
    // Exposure, a soft tone curve, a vignette.
    col = 1.0 - exp(-col * 1.8);
    vec2 uv = fragCoord / iResolution.xy;
    col *= 0.75 + 0.25 * pow(16.0 * uv.x * uv.y * (1.0 - uv.x) * (1.0 - uv.y), 0.2);
    fragColor = vec4(pow(col, vec3(1.0 / 1.1)), 1.0);
}
