float vnoise(vec2 p) {
    vec2 i = floor(p);
    vec2 f = fract(p);
    f = f * f * (3.0 - 2.0 * f);
    return texture(noise, (i + f + 0.5) / 256.0).x;
}

// The stream function; its curl is the velocity (no divergence, so ink
// neither piles up nor thins out on its own).
float psi(vec2 p, float t) {
    return vnoise(p * 1.1 + drift(t, 0.035, 0.0))
         + 0.5 * vnoise(p * 2.3 + drift(t, 0.05, 2.1) + 11.0)
         + 0.25 * vnoise(p * 4.7 + drift(t, 0.08, 4.2) + 23.0);
}

vec2 velocity(vec2 p, float t) {
    const float e = 0.02;
    float dx = psi(p + vec2(e, 0.0), t) - psi(p - vec2(e, 0.0), t);
    float dy = psi(p + vec2(0.0, e), t) - psi(p - vec2(0.0, e), t);
    return vec2(dy, -dx) / (2.0 * e);
}

vec3 palette(float k) {
    return 0.5 + 0.5 * cos(TAU * (k + vec3(0.0, 0.33, 0.67)));
}

void mainImage(out vec4 fragColor, in vec2 fragCoord) {
    vec2 uv = fragCoord / iResolution.xy;
    float aspect = iResolution.x / iResolution.y;
    vec2 p = vec2(uv.x * aspect, uv.y) * 2.0;
    float t = iTime * speed;
    float dt = clamp(iTimeDelta, 0.0, 0.1);

    // Velocity in screen-heights per second.
    vec2 v = velocity(p, t) * 0.035 * speed;
    vec2 m = vec2(cPointer.x * aspect, cPointer.y);
    vec2 d = vec2(uv.x * aspect, uv.y) - m;
    float r2 = dot(d, d);
    // The pointer: a vortex where it rests, stronger while pressed.
    v += cPointer.z * stir * vec2(-d.y, d.x) * (0.9 + 2.0 * cPointer.w) * exp(-r2 * 90.0);

    // Semi-Lagrangian advection: take the ink from where it came from.
    vec2 back = uv - v * vec2(1.0 / aspect, 1.0) * dt;
    vec3 dye = texture(ink, back).rgb;

    // The first frame: a field of colour, so there is something at once.
    if (iFrame == 0) {
        float n = vnoise(p * 1.7) * 0.7 + vnoise(p * 4.0) * 0.3;
        dye = palette(n * 1.3 + 0.55) * smoothstep(0.35, 0.75, n) * 1.4;
    }

    // Sources: three slow wanderers dropping colour.
    vec3 add = vec3(0.0);
    for (int i = 0; i < 3; i++) {
        float fi = float(i);
        vec2 c = vec2(0.5 * aspect + 0.38 * aspect * wave(t, 0.011 + 0.004 * fi, fi * 2.0),
                      0.5 + 0.36 * wave(t, 0.017 + 0.003 * fi, fi * 1.3 + 0.7));
        vec2 e = vec2(uv.x * aspect, uv.y) - c;
        float g = exp(-dot(e, e) * 700.0);
        add += palette(fi * 0.33 + 0.08 * wave(t, 0.002, fi)) * g;
    }
    // The pointer, pressed, drops ink too.
    add += cPointer.z * cPointer.w * palette(fract(t * 0.05)) * exp(-r2 * 900.0) * 2.0;

    dye = dye * exp(-fade * dt) + add * dt * 2.2;
    fragColor = vec4(min(dye, vec3(8.0)), 1.0);
}
