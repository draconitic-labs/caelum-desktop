out float vHeat;
out float vBokeh;

void main() {
    Ember e = ember(gl_VertexID, iTime * speed);
    gl_Position = vec4(e.pos, 0.0, 1.0);
    // Sizes in 1080p pixels, scaled to this pass (iResolution is its size).
    float bokeh = smoothstep(0.95, 0.985, e.depth);
    float px = mix(8.0 + 20.0 * e.depth, 90.0 + 90.0 * fract(e.depth * 97.0), bokeh);
    gl_PointSize = max(2.0, px * iResolution.y / 1080.0);
    vHeat = e.heat;
    vBokeh = bokeh;
}
