// Shared by every pass (the manifest's `common`): one ember's state.
const float TAU = 6.2831853;
const float LOOP = 4096.0;

// sin at about `hz` cycles a second, a whole number of cycles per LOOP
// (iTime wraps at LOOP; this keeps the wrap seamless).
float wave(float t, float hz, float phase) {
    float k = floor(hz * LOOP + 0.5);
    return sin(TAU * fract(k * (t / LOOP)) + phase);
}

vec4 hash41(uint n) {
    n = (n << 13u) ^ n;
    n = n * (n * n * 15731u + 789221u) + 1376312589u;
    uvec4 v = uvec4(n, n * 16807u, n * 48271u, n * 69621u);
    return vec4(v >> 8u) / 16777216.0;
}

struct Ember {
    vec2 pos;     // clip space
    float heat;   // 0..1
    float depth;  // 0 far .. 1 near
};

// Ember `id` at time `t` (seconds, already scaled by `speed`).
Ember ember(int id, float t) {
    vec4 h = hash41(uint(id) * 2u + 1u);
    vec4 g = hash41(uint(id) * 2u + 2u);
    Ember e;
    e.depth = h.z * h.z;
    // A whole number of lives per LOOP: 4 to 9 s to rise.
    float lives = floor(mix(455.0, 1024.0, g.x));
    float life = fract(lives * (t / LOOP) + h.x);
    // Faster near (parallax), slowing as it cools.
    float rise = mix(1.6, 3.0, e.depth);
    float y = -1.1 + rise * (1.0 - (1.0 - life) * (1.0 - life) * 0.35) * life;
    float x = (h.y * 2.0 - 1.0) * 1.35;
    // Sway and flutter, larger when near; the plume leans with age.
    x += (0.10 * wave(t, 0.06 + 0.05 * g.y, g.z * TAU) + 0.025 * wave(t, 0.5 + 0.4 * g.w, h.w * TAU)) * (0.4 + e.depth);
    x += 0.25 * life * life * (g.y - 0.35);
    // Parallax with the virtual desktop (eased by the engine).
    x -= cDesktop.x * mix(0.08, 0.5, e.depth);
    x = mod(x + 1.4, 2.8) - 1.4;
    float flick = 0.7 + 0.3 * wave(t, 3.0 + 4.0 * g.w, h.y * TAU);
    e.pos = vec2(x, y);
    e.heat = pow(1.0 - life, 1.4) * flick * smoothstep(0.0, 0.04, life);
    return e;
}

// Ember light: white-yellow when hot, deep red when cooling (HDR).
vec3 glowColor(float h) {
    return vec3(1.0, 0.16 + 0.6 * h * h, 0.02 + 0.45 * h * h * h) * (0.3 + 2.8 * h * h);
}
