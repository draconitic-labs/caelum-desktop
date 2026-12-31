float vnoise(vec2 p) {
    vec2 i = floor(p);
    vec2 f = fract(p);
    f = f * f * (3.0 - 2.0 * f);
    return texture(noise, (i + f + 0.5) / 256.0).x;
}

float smoke(vec2 p, float t) {
    float s = 0.0, a = 0.5;
    for (int i = 0; i < 4; i++) {
        float fi = float(i);
        // Rising, periodic in LOOP: a circle in noise space per octave.
        float ang = TAU * fract(t / LOOP) + fi;
        vec2 rise = vec2(cos(ang), sin(ang)) * (LOOP / TAU) * 0.05 * (1.0 + fi * 0.4);
        s += a * vnoise(p + rise);
        p = mat2(0.8, -0.6, 0.6, 0.8) * p * 2.02;
        a *= 0.5;
    }
    return s;
}

void mainImage(out vec4 fragColor, in vec2 fragCoord) {
    vec2 uv = fragCoord / iResolution.xy;
    float aspect = iResolution.x / iResolution.y;
    float t = iTime * speed;
    // The fire's light from below the screen, flickering.
    float flick = 0.85 + 0.1 * wave(t, 1.3, 0.0) + 0.05 * wave(t, 3.7, 1.0);
    float fireLight = exp(-uv.y * 2.6) * flick;
    // Smoke drifting up, lit from below.
    vec2 sp = vec2(uv.x * aspect - cDesktop.x * 0.06, uv.y - t * 0.02) * 2.2;
    float s = smoke(sp, t);
    vec3 col = vec3(0.010, 0.006, 0.008);
    col += vec3(0.55, 0.13, 0.03) * fireLight * (0.35 + 0.65 * smoothstep(0.3, 0.85, s)) * 0.55 * heat;
    // The fire bed just below the frame.
    float bed = exp(-uv.y * 14.0) * (0.6 + 0.4 * vnoise(vec2(uv.x * aspect * 6.0, t * 1.5)));
    col += vec3(1.0, 0.35, 0.06) * bed * 0.5 * heat;
    col += texture(glow, uv).rgb;
    col += texture(streaks, uv).rgb;
    // A filmic shoulder that lets hot sparks go white.
    col = 1.0 - exp(-col * 1.4);
    col *= 0.72 + 0.28 * pow(16.0 * uv.x * uv.y * (1.0 - uv.x) * (1.0 - uv.y), 0.25);
    fragColor = vec4(col, 1.0);
}
