in float vHeat;
in float vEnd;

void mainImage(out vec4 fragColor, in vec2 fragCoord) {
    // Bright at the head, fading along the tail.
    float a = mix(1.0, 0.15, vEnd);
    fragColor = vec4(glowColor(vHeat) * vHeat * a * heat * 1.6, 1.0);
}
