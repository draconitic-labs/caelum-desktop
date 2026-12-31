out float vHeat;
out float vEnd;

// Two vertices per ember: where it is, and where it was 0.1 s earlier
// (a camera's motion blur).
void main() {
    int id = gl_VertexID / 2;
    int end = gl_VertexID % 2;
    float t = iTime * speed;
    Ember now = ember(id, t);
    Ember then = ember(id, t - 0.1 * speed);
    Ember e = end == 0 ? now : then;
    // Near embers are out of focus: the glow pass draws them as discs.
    float focus = 1.0 - smoothstep(0.95, 0.985, e.depth);
    // An ember that wrapped (sideways, or back to the fire) between the two
    // times would draw a line across the screen: drop it.
    if (distance(now.pos, then.pos) > 0.3) focus = 0.0;
    gl_Position = vec4(e.pos, 0.0, 1.0);
    vHeat = e.heat * focus * mix(0.35, 1.0, e.depth);
    vEnd = float(end);
}
