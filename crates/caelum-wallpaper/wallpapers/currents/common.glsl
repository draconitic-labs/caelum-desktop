// Shared by both passes (the manifest's `common`).
const float TAU = 6.2831853;
const float LOOP = 4096.0;

// A drift of `speed` units a second along a circle: periodic in LOOP, so
// iTime's wrap is seamless.
vec2 drift(float t, float speed, float phase) {
    float a = TAU * fract(t / LOOP) + phase;
    return (speed * LOOP / TAU) * vec2(cos(a), sin(a));
}

// sin at about `hz` cycles a second, a whole number of cycles per LOOP.
float wave(float t, float hz, float phase) {
    float k = floor(hz * LOOP + 0.5);
    return sin(TAU * fract(k * (t / LOOP)) + phase);
}
