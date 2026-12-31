// The ink as wet paint: density is height; light from the upper left.
void mainImage(out vec4 fragColor, in vec2 fragCoord) {
    vec2 uv = fragCoord / iResolution.xy;
    vec2 px = 1.0 / iChannelResolution[0].xy;
    vec3 c = texture(ink, uv).rgb;
    float l = dot(texture(ink, uv - vec2(px.x, 0.0)).rgb, vec3(0.333));
    float r = dot(texture(ink, uv + vec2(px.x, 0.0)).rgb, vec3(0.333));
    float b = dot(texture(ink, uv - vec2(0.0, px.y)).rgb, vec3(0.333));
    float u = dot(texture(ink, uv + vec2(0.0, px.y)).rgb, vec3(0.333));
    vec3 n = normalize(vec3(l - r, b - u, 0.12));
    vec3 ld = normalize(vec3(-0.45, 0.55, 0.7));
    float diff = max(dot(n, ld), 0.0);
    float spec = pow(max(dot(reflect(-ld, n), vec3(0.0, 0.0, 1.0)), 0.0), 48.0);
    float density = dot(c, vec3(0.333));
    vec3 base = c / (1.0 + c);
    vec3 paper = mix(vec3(0.012, 0.016, 0.03), vec3(0.03, 0.035, 0.06), uv.y);
    vec3 col = mix(paper, base * (0.45 + 0.75 * diff), smoothstep(0.0, 0.25, density));
    col += spec * smoothstep(0.02, 0.3, density) * vec3(0.9, 0.92, 1.0) * 0.45;
    fragColor = vec4(pow(col, vec3(0.95)), 1.0);
}
