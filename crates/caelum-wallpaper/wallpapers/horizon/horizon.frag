// A view south over hills; the sun crosses it at midday.

float vnoise(vec2 p) {
    vec2 i = floor(p);
    vec2 f = fract(p);
    f = f * f * (3.0 - 2.0 * f);
    return texture(noise, (i + f + 0.5) / 256.0).x;
}

float fbm(vec2 p) {
    float s = 0.0, a = 0.5;
    for (int i = 0; i < 5; i++) {
        s += a * vnoise(p);
        p = mat2(0.8, -0.6, 0.6, 0.8) * p * 2.03 + 7.0;
        a *= 0.5;
    }
    return s;
}

// The sun in view space (x west-to-right, y up, z south-ahead).
vec3 sunDir() {
    float el = cSun.x, az = cSun.y;
    return normalize(vec3(-sin(az) * cos(el), sin(el), -cos(az) * cos(el)));
}

vec3 skyColor(vec3 rd, vec3 sd) {
    float day = cSun.z;
    float h = max(rd.y, 0.0);
    float mu = dot(rd, sd);
    float low = exp(-max(sd.y, 0.0) * 8.0);           // sun near the horizon
    vec3 zenith = mix(vec3(0.004, 0.007, 0.02), vec3(0.12, 0.3, 0.68), day);
    vec3 horizon = mix(vec3(0.02, 0.03, 0.06), mix(vec3(0.62, 0.72, 0.85), vec3(0.95, 0.55, 0.3), low), day);
    vec3 col = mix(horizon, zenith, pow(h, 0.45));
    // Mie glow around the sun, warmer and wider when it is low.
    col += vec3(1.0, 0.7, 0.4) * pow(max(mu, 0.0), 8.0 - 5.0 * low) * (0.25 + 0.6 * low) * smoothstep(-0.12, 0.05, sd.y);
    // Twilight band.
    col += vec3(0.8, 0.35, 0.25) * exp(-h * 10.0) * exp(-sd.y * sd.y * 80.0) * 0.5;
    // The disc.
    col += vec3(1.0, 0.92, 0.8) * smoothstep(0.9993, 0.9997, mu) * 6.0 * smoothstep(-0.02, 0.01, sd.y);
    return col;
}

float hills(float x, float layer) {
    return 0.02 + 0.1 * (1.0 - layer * 0.18) * fbm(vec2(x * (1.2 + layer * 0.9) + layer * 13.0, layer * 3.7));
}

void mainImage(out vec4 fragColor, in vec2 fragCoord) {
    vec2 q = (fragCoord - 0.5 * iResolution.xy) / iResolution.y;
    vec3 rd = normalize(vec3(q.x, q.y + 0.12, 1.0));
    vec3 sd = sunDir();
    vec3 sky = skyColor(rd, sd);
    // Clouds from the weather: a stratus deck whose cover is cWeather.z.
    float cover = cWeather.z;
    vec2 cp = rd.xz / max(rd.y, 0.03);
    float cl = fbm(cp * vec2(0.6, 1.4) + 3.0);
    float clouds = smoothstep(1.0 - cover - 0.1, 1.0 - cover + 0.4, cl) * cover * smoothstep(0.0, 0.1, rd.y);
    vec3 lit = mix(vec3(0.03, 0.035, 0.05), mix(vec3(0.9, 0.9, 0.92), vec3(1.0, 0.6, 0.4), exp(-max(sd.y, 0.0) * 8.0)), cSun.z);
    sky = mix(sky, lit * (0.55 + 0.45 * cl), clouds * 0.9);
    vec3 col = sky;
    // Hills, far to near: each fades toward the horizon colour.
    vec3 airCol = skyColor(normalize(vec3(rd.x, 0.02, rd.z)), sd);
    for (int i = 4; i >= 0; i--) {
        float layer = float(i);
        float top = hills(q.x, layer) - 0.06 * (4.0 - layer) * 0.25;
        if (rd.y < top) {
            float air = exp(-(4.0 - layer) * 0.55 / max(haze, 0.01));
            vec3 ground = mix(vec3(0.004, 0.006, 0.008), vec3(0.06, 0.08, 0.05), cSun.z) * (0.6 + 0.4 * (top - rd.y) * 4.0);
            col = mix(airCol * 0.9, ground, 1.0 - air * 0.9);
        }
    }
    col = 1.0 - exp(-col * 1.6);
    fragColor = vec4(col, 1.0);
}
