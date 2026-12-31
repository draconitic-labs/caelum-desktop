in float vHeat;
in float vBokeh;

void mainImage(out vec4 fragColor, in vec2 fragCoord) {
    vec2 d = (gl_PointCoord - 0.5) * 2.0;
    float r = length(d);
    float glow = exp(-r * r * 5.0) * (1.0 - smoothstep(0.85, 1.0, r));
    // An out-of-focus disc: flat, a brighter rim, soft edge.
    float disc = (smoothstep(1.0, 0.9, r) * (0.55 + 0.45 * smoothstep(0.5, 0.95, r)));
    float shape = mix(glow * 0.5, disc * 0.12, vBokeh);
    // Out-of-focus embers read as a deeper orange.
    vec3 tint = mix(vec3(1.0), vec3(1.0, 0.5, 0.25), vBokeh);
    fragColor = vec4(glowColor(vHeat) * tint * shape * vHeat * heat, 1.0);
}
