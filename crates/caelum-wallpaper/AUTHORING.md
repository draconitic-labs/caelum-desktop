# Writing Caelum wallpapers

This is the whole guide. It assumes nothing beyond knowing GLSL. A Caelum
wallpaper is a small directory of GPU shaders that the engine,
`caelum-wallpaper`, draws behind the desktop's windows. You write it, check
it and look at it with commands that need no display, then select it.

If you know Shadertoy: a pass is a Shadertoy tab (`mainImage`, `iTime`,
`iResolution`, `iChannel0`…), buffers are extra passes, the Common tab is
`common`, and a few Caelum inputs (sun, weather, pointer, desktop) come on
top. Most Shadertoy code runs after the changes in
[Porting from Shadertoy](#porting-from-shadertoy).

## The loop

```sh
caelum-wallpaper new mysky           # a package that renders, in ~/.local/share/caelum/wallpapers
$EDITOR ~/.local/share/caelum/wallpapers/mysky/image.frag
caelum-wallpaper check mysky         # errors as FILE:LINE, GPU ms
caelum-wallpaper render mysky --out /tmp/mysky --time 0,2,10
#   then look at /tmp/mysky/frame-*.png
caelum-wallpaper bench mysky         # GPU time per pass, p95
caelum-wallpaper select mysky        # onto the desktop
```

Once it is selected, saving any file of the package reloads it on the desktop
within a fraction of a second. A reload that fails to compile or hangs is
refused, the old frame stays, and the error is shown on the desktop and
printed by `caelum-wallpaper status`.

Everything except `select`, `status`, `reload`, `param` and `capture` runs
with no display, compositor or login session: on a headless machine, over
SSH, in a sandbox. Those five talk to the running desktop.

## A package

```
mysky/
  wallpaper.toml     the manifest
  image.frag         a fragment shader per pass
  common.glsl        optional: code shared by every shader
  *.vert             optional: vertex shaders of geometry passes
  textures/…         optional: PNG or JPEG images
```

Packages live in `~/.local/share/caelum/wallpapers/<name>/` (then
`$XDG_DATA_DIRS/caelum/wallpapers/`), and every command also takes a path.
The smallest package:

```toml
# wallpaper.toml
name = "Drift"

[[pass]]
name = "image"
shader = "image.frag"
```

```glsl
// image.frag
void mainImage(out vec4 fragColor, in vec2 fragCoord) {
    vec2 uv = fragCoord / iResolution.xy;
    fragColor = vec4(0.5 + 0.5 * cos(iTime * 0.2 + uv.xyx * 3.0 + vec3(0, 2, 4)), 1.0);
}
```

## The manifest, `wallpaper.toml`

Unknown keys are errors (a typo never passes silently).

| key | default | meaning |
|---|---|---|
| `name` | required | shown in `list` and `status` |
| `description`, `author` | `""` | for people |
| `fps` | `30` | the most frames a second it plays at, 0–240. The engine rounds it to a whole number of display refreshes, so frames are evenly spaced: 60 on a 239.76 Hz panel is every 4th refresh (59.94 fps); 30 on 60 Hz every 2nd. |
| `scale` | `1.0` | render size relative to the output's pixels, (0, 2]. The compositor scales the frame to the screen for free. `0.5` costs a quarter as much and is invisible for soft pictures (skies, fog, glows); keep `1.0` for sharp lines and small text-like detail. |
| `period` | `0` | seconds after which your animation repeats exactly, or 0. See [Time](#time). |
| `budget_ms` | none | GPU time a frame at 1920×1080 you want to stay under; `check` says when it is over. Nothing is refused for what it costs. |
| `dither` | `true` | adds ±1/255 triangular noise to the shown frame, which removes banding in dark gradients (the screen has 8 bits per channel). |
| `common` | none | a file whose code is pasted before every shader of the package |
| `[[pass]]` | ≥ 1 | the passes, run in order each frame; **the last one is the picture** |
| `[assets.NAME]` | none | images, sampled as `NAME` |
| `[params.NAME]` | none | values the user may change, uniforms named `NAME` |

### `[[pass]]`

| key | default | meaning |
|---|---|---|
| `name` | required | a GLSL identifier; other passes sample this pass under this name |
| `shader` | required | its fragment shader (defines `mainImage`) |
| `channels` | `[]` | what it samples as `iChannel0`, `iChannel1`…, up to 8: pass names, asset names, `"noise"` or `"audio"` |
| `scale` | `1.0` | its size relative to the render size (not for the last pass) |
| `size` | none | a fixed `[w, h]` in pixels instead (simulation grids; not for the last pass) |
| `format` | `"rgba8"` | `"rgba8"`, `"rgba16f"` or `"rgba32f"`. Use a float format for state that must keep values outside 0..1 or more precision than 8 bits (simulations, accumulated light). |
| `filter` | `"linear"` | how others sample it: `"linear"` or `"nearest"` |
| `wrap` | `"clamp"` | `"clamp"`, `"repeat"` or `"mirror"` |
| `blend` | `"none"` | `"none"`, `"add"`, `"alpha"` or `"premultiplied"` |
| `clear` | see below | `[r, g, b, a]`: start each frame from this colour; `"keep"`: start from this pass's previous frame (accumulate). Without `clear`, a full-screen pass starts from nothing and must write every pixel (it does, by construction); a geometry or blending pass starts from transparent black. The last pass cannot `keep`. |
| `draw` | none | makes it a [geometry pass](#geometry-passes): `{ vertex = "dots.vert", primitive = "points", vertices = 2000, instances = 1 }` |
| `depth` | `false` | a 24-bit depth buffer, cleared each frame: nearer surfaces hide farther ones, in any drawing order (not for the last pass) |
| `samples` | none | 2, 4 or 8 samples per pixel, resolved before others read the pass: smooth edges on geometry (not for the last pass, and not with `clear = "keep"`) |

**Order and feedback.** A channel naming an *earlier* pass reads what that
pass drew this frame. A channel naming the pass itself or a *later* pass
reads that pass's **previous frame** (black on the first). That is all a
simulation needs: a pass that lists itself in `channels` is a state that
evolves frame to frame. Passes read through a previous frame are
double-buffered automatically. A pass cannot read the last (shown) pass;
put a pass before it and read that.

### `[assets.NAME]`

```toml
[assets.rock]
path = "textures/rock.jpg"
filter = "mipmap"   # "linear", "nearest" or "mipmap" (default)
wrap = "repeat"     # "clamp" (default), "repeat", "mirror"
flip = true         # rows bottom-up like Shadertoy (default), so texture(rock, uv) is upright
```

PNG or JPEG. Sample with `texture(rock, uv)`; list `"rock"` in a pass's
`channels` and it is also that pass's `iChannelN`.

### `[params.NAME]`

```toml
[params]
speed = { default = 0.5, min = 0.0, max = 2.0, description = "how fast the clouds move" }
count = { default = 12 }                 # int
glow  = { default = true }               # bool
tint  = { default = "#ff8040" }          # colour, a vec3 in 0..1
wind  = { default = [1.0, 0.2] }         # vec2 (2–4 numbers: vec2..vec4)
```

Each parameter is a uniform of its name and type (`float speed;`,
`int count;`, `bool glow;`, `vec3 tint;`, `vec2 wind;`), declared for you.
The type comes from the default, or `type = "float" | "int" | "bool" |
"vec2" | "vec3" | "vec4" | "color"`. Values are clamped to `min`/`max`. The
user overrides them in `caelum.toml`, and `caelum-wallpaper param speed=1.2`
changes one on the running desktop without a reload.

## Shaders

Each pass's fragment shader defines

```glsl
void mainImage(out vec4 fragColor, in vec2 fragCoord)
```

and nothing named `main`. The engine compiles, in this order: `#version 300
es` with `highp` precision for floats, ints and samplers; the uniforms
below; your parameters; one `uniform sampler2D` per channel, named after
its source, with `#define iChannelK <name>`; `common`; your file; its own
`main`, which calls `mainImage`. So:

* Write GLSL ES 3.00 (OpenGL ES 3.0): `texture`, not `texture2D`; `in`/`out`,
  not `varying`. Do not write `#version`, `precision`, `gl_FragColor` or
  uniforms the prelude declares; `check` tells you if you do.
* `fragCoord` is in pixels of this pass, origin at the **bottom left**, pixel
  centres at `.5`. `uv = fragCoord / iResolution.xy` runs 0..1 with y up.
* Colours are what the screen shows, 0..1 (sRGB-encoded values, no
  conversion). The last pass's alpha is ignored. Values outside 0..1 are
  clamped in an `rgba8` pass and kept in a float one.
* Names: a pass, asset or parameter must not be called like a uniform
  below, `mainImage`, `main`, `noise`, `audio`, or a GLSL keyword. Sampler
  names are global, so a local variable named like a pass hides that pass's
  sampler from that point on.

### Inputs

| uniform | type | meaning |
|---|---|---|
| `iResolution` | vec3 | this pass's size in pixels, z = 1 |
| `iTime` | float | seconds; wraps, see [Time](#time) |
| `iTimeDelta` | float | seconds since the previous frame (0 on the first) |
| `iFrame` | int | frames since this package started on this output (resets on reload and resize) |
| `iFrameRate` | float | frames a second |
| `iMouse` | vec4 | Shadertoy's: xy the position while pressed, zw the press position (z < 0 after release, w > 0 only on the press frame), in this pass's pixels |
| `iDate` | vec4 | year, month 0–11, day 1–31, seconds since local midnight |
| `iChannelResolution[8]` | vec3 | each channel's size in pixels |
| `cOutput` | vec4 | the output: width and height in device pixels, HiDPI scale (1, 2…), the package `scale` |
| `cPointer` | vec4 | the pointer: x, y in 0..1 of the output, **y up**; z = 1 while it is over the desktop (not over a window); w = 1 while a button is held |
| `cDesktop` | vec4 | virtual desktops: x the current one's index (eased smoothly over 0.35 s after a switch, so `x` slides from 0 to 1), y the count, z = 1 while the desktop has the focus (no active window), w seconds since the last switch |
| `cSun` | vec4 | x the sun's elevation in radians (negative at night), y its azimuth in radians from north, clockwise; z daylight 0..1 (0 below −6°, 1 above +6°, smooth in between); w the moon's lit fraction 0..1. From the weather location; without one, an equinox sun at the equator on the local clock. Updated each minute. |
| `cWeather` | vec4 | x the WMO weather code (−1 unknown; 0 clear, 1–3 cloudy, 45/48 fog, 51–67 rain, 71–77 snow, 80–86 showers, 95–99 storm), y temperature °C, z cloud cover 0..1 implied by the code, w precipitation mm/h |
| `cWind` | vec4 | x the direction the wind blows from, radians clockwise from north; y speed km/h; z relative humidity %; w visibility km |
| `cAudio` | vec4 | reserved for the audio spectrum (zero for now); the `audio` channel is a 512×2 texture, zero for now |

The `noise` channel is a 256×256 RGBA texture of independent uniform random
bytes, linear filtering, repeat wrap: a fast source of value noise,

```glsl
float vnoise(vec2 p) {                  // smooth noise, one fetch
    vec2 i = floor(p), f = fract(p);
    f = f * f * (3.0 - 2.0 * f);
    return texture(noise, (i + f + 0.5) / 256.0).x;
}
```

**What a package reads decides when it is drawn.** The engine looks at
which of these uniforms the compiled shaders actually use. A package that
uses none of `iTime`, `iTimeDelta`, `iFrame`, `iDate` and has no feedback
is *static*: it is drawn once, then again only when something it reads
changes (the sun each minute, the weather, the pointer, a desktop switch),
at most `fps` times a second. Between changes it costs nothing at all. Use
that: a picture that only follows the sun should not read `iTime`.

### Time

`iTime` is a 32-bit float. Its resolution gets coarser as it grows (0.24 ms
at an hour, a whole frame after 36 hours), so the engine wraps it: `iTime`
runs from 0 to *W* and starts over, where *W* is the largest multiple of
`period` not above 4096 s (4096 s, about 68 minutes, when `period = 0`).
The wrap is invisible exactly when your picture at `iTime = W` equals the
picture at 0. So:

* **Best:** make every motion periodic in *W*. With `period = 4096`, give
  every oscillation a whole number of cycles per 4096 s and drift along
  circles instead of lines:

  ```glsl
  const float TAU = 6.2831853, LOOP = 4096.0;
  float wave(float t, float hz, float phase) {      // ≈ hz, whole cycles per LOOP
      float k = floor(hz * LOOP + 0.5);
      return sin(TAU * fract(k * (t / LOOP)) + phase);
  }
  vec2 drift(float t, float speed, float phase) {   // `speed` units/s along a circle
      float a = TAU * fract(t / LOOP) + phase;
      return (speed * LOOP / TAU) * vec2(cos(a), sin(a));
  }
  ```

  Then `vnoise(p + drift(iTime, 0.05, 0.0))` scrolls noise seamlessly
  forever.
* **Loops:** an animation that repeats every 20 s sets `period = 20`;
  *W* is then 4080 s, a whole number of loops.
* **State** (feedback passes) carries over the wrap untouched; only what
  you compute from `iTime` jumps.
* Multiplying `iTime` by a parameter (`iTime * speed`) breaks periodicity
  unless the result is fed through functions periodic in it; prefer scaling
  the `hz` and `speed` you pass to helpers like the ones above.

`render` and `check` start at `iTime = 0`; a package with feedback is
simulated from frame 0 at its `fps` up to each requested time, so a frame
at `--time 60` costs 1800 frames of simulation at 30 fps; `--fps 30` gives
that for a package that plays faster.

### Geometry passes

A pass with `draw` runs your vertex shader `vertices × instances` times and
rasterizes `primitive`s (`"points"`, `"lines"` or `"triangles"`) instead of
one full-screen triangle. Its vertex shader is a complete GLSL ES 3.00
vertex shader body without `#version`: it sees the same prelude (uniforms,
parameters, samplers, `common`), defines `void main()`, writes
`gl_Position` (clip space, −1..1) and, for points, `gl_PointSize` in this
pass's pixels. It gets `gl_VertexID` and `gl_InstanceID`; there are no
vertex buffers, so positions come from hashing the ID (see
`wallpapers/embers`). Pass values to the fragment shader with `out`/`in`
variables of the same name. The fragment shader still defines
`mainImage`; for points, `gl_PointCoord` runs 0..1 across the point.

Geometry passes usually set `blend = "add"` and draw into a float `format`
that a later full-screen pass composes (they start from transparent black
each frame, or from their previous frame with `clear = "keep"`).

**Solid things.** `depth = true` gives the pass a depth buffer, so
triangles hide each other by `gl_Position.z / gl_Position.w` (smaller is
nearer) and need no sorting; leave `blend` at `"none"`. `samples = 4`
smooths their edges: the fragment shader still runs once per triangle and
pixel, so it costs memory (four colours and depths a pixel) more than time.
Large grids need no buffers either: find a vertex's cell and corner from
`gl_VertexID`, and read heights or positions that an earlier pass wrote
with `texelFetch`. A pass from a light's point of view with a fixed `size`
and `depth = true` makes a shadow map: write the depth into a float
`format` and read it as a channel. See-through things have to be drawn
from back to front, with `blend = "premultiplied"` and without `depth`.

## Costs

The engine runs on the same GPU as the compositor that draws every window,
so a wallpaper's GPU time is taken from everything else on screen. The
numbers that matter:

* GPU time per frame at 1920×1080 comes from `check` (the median of 25
  timed frames) and `bench` (mean and p95 per pass). There is no limit. At
  240 Hz the compositor has 4.2 ms for each screen refresh, so a frame that
  takes longer than that can delay windows that move at the same moment.
* GPU time a second is `gpu_ms × fps`: 1 ms at 30 fps is 3 % of the GPU.
  Halving `fps` halves it; the examples run at 30.
* Cost grows with pixels: `scale = 0.5` is a quarter of the cost, and a
  pass at `scale = 0.25` a sixteenth. Do soft things (glows, fog, clouds,
  blurred light) at low scale and compose them in a full-scale last pass.
* Loops are the usual cost: `aurora`'s 28 layers × 4 noise fetches at
  960×540 take 0.21 ms on an RTX 5060 Ti; at 1920×1080 they would take
  about four times that.
* Nothing is drawn while the desktop is covered (windows, fullscreen, the
  lock screen): the compositor tells the engine, and an animated package
  stops completely until part of the desktop shows again. Nothing is drawn
  for a static package between input changes.
* `bench` the package, then lower scales and loop counts until the
  picture starts to change, and stop one step before.

### Safety

A frame that does not finish within 2 s on the desktop (5 s in the CLI) is
a shader that does not end, or that crashed the GPU context. The engine
gives up on it at once: its picture disappears and the still image under it
shows (the `fallback` in `caelum.toml`, else a plain colour). The exact
version of the package that did it is recorded under
`~/.local/state/caelum/wallpaper/faults/` and does not start by itself
again, at the next login for example. Choosing it again, or editing any
file of it, gives it another try. A reload is tried in
a separate process first, so a hanging edit never takes the running
wallpaper with it. Loops with a bound known at compile time (`for (int i =
0; i < 64; i++)` with an early `break`) are the safe way to write variable
loops.

## Commands

All commands accept `--help`. Packages are names or paths.

| command | what it does |
|---|---|
| `info [--device D] [--json]` | the GPUs, the one used, its GL version and features |
| `check PKG [--size WxH] [--strict] [--json] [--param k=v]` | lints the manifest and sources, compiles every pass, renders a frame at `--size`, times 25 frames at 1920×1080. `--strict` also compiles on every other GPU in the machine (Mesa's compiler is stricter than NVIDIA's). Exit 0 ok, 1 errors, 3 the GPU hung. |
| `render PKG --out DIR [--time 0,1.5,10] [--size WxH] [--native] [--fps F] [--param k=v] [--pointer X,Y[,down]] [--desktop I,N] [--location LAT,LON] [--unix SECONDS] [--weather JSON]` | PNG frames `DIR/frame-TTTT.TTT.png` at those times, with per-pass GPU ms. Frames are at `--size` (default 1920×1080), upscaled from the render size like the compositor does; `--native` saves the render size instead. The input flags set what the shell would: pointer position (0..1, y down as on screen), desktop index and count, the observer's location, the clock (sun and date), the weather, e.g. `--weather '{"code":61,"temperature":8,"precip_mm":1.2,"wind_kmh":25,"wind_dir":270}'`. |
| `bench PKG [--size WxH] [--frames N] [--compare-readback] [--json]` | GPU time per pass and in total (mean, p50, p95, max) over N frames (240), GPU time a second at `fps`. `--compare-readback` also measures what copying each frame through the CPU would cost (the way most wallpaper engines hand frames over), which this engine never does. |
| `new NAME [--template basic\|feedback\|particles] [--dir DIR]` | a package that renders, to start from |
| `list [--json]` | installed packages |
| `select PKG [--force] [--fps F] [--scale S] [--fallback IMAGE] [--param k=v] [--config PATH]` | writes `[desktop.wallpaper] kind = "shader"` to `caelum.toml` (keeping comments; an image wallpaper you had becomes the fallback) and tells the desktop. Runs `check` first and refuses a failing package unless `--force`. |
| `status [--json]` | the running engine: package, outputs, sizes, frames, GPU ms per frame, visibility, the inputs it is receiving now (`cDesktop`, `cPointer`, `cSun`, `cWeather`, `cWind`, location), the last error |
| `reload` | reload now (it also reloads on save) |
| `param NAME=VALUE` | change a parameter live, e.g. `param tint="#80c0ff"` |
| `capture FILE.png` | the frame on the desktop now |

The config `select` writes, which you may also write by hand:

```toml
[desktop.wallpaper]
kind = "shader"
package = "aurora"              # a name or a path
fallback = "~/Pictures/sky.jpg" # shown under it and whenever it is not running
fill = "cover"                  # how the fallback fills the screen
fps = 24                        # optional: override the package's
scale = 0.75                    # optional: override the package's
[desktop.wallpaper.params]
intensity = 1.4
```

## Examples

`crates/caelum-wallpaper/wallpapers/` (installed to
`~/.local/share/caelum/wallpapers/`, beside this guide) holds four
packages, each a pattern to copy. GPU time is `check`'s median at 1080p;
CPU is the whole engine process on the desktop at 30 fps (debug build).

| package | shows | passes | GPU ms a frame (RTX 5060 Ti) | engine CPU |
|---|---|---|---|---|
| `aurora` | a single soft pass at half scale: aurora ribbons marched through 28 layers with a running average, rays, stars, moon phase, lake reflection; follows the sun and weather | 1 | 0.21 | 9 ms/s |
| `currents` | a simulation: a half-scale float state that reads its own previous frame (advection along a curl-noise current, pointer stirring), lit by a full-scale pass | 2 | 0.06 | 9.5 ms/s |
| `embers` | geometry: 4000 embers drawn twice, as quarter-scale glow points (the nearest as out-of-focus discs) and as full-scale motion-blur streaks (`lines`), composed over smoke lit by a fire below; parallax on desktop switches | 3 | 0.08 | 10.5 ms/s |
| `horizon` | a static picture: reads only `cSun` and `cWeather`, so it is drawn once a minute and costs nothing in between | 1 | 0.19 per drawn frame | ~0 (1 frame a minute) |

## Porting from Shadertoy

* Keep `mainImage`. Remove `#version`, `precision` and any `uniform` lines
  for Shadertoy's inputs.
* Buffer A/B/C/D become passes before the image pass; the image pass is
  last. Shadertoy's `iChannel` bindings become each pass's `channels`. A
  buffer that reads itself lists its own name.
* The Common tab becomes `common = "common.glsl"`.
* Textures become `[assets]`; Shadertoy's RGBA noise textures can be
  replaced by the `noise` channel (white noise, 256×256).
* Not available: cube maps, 3D textures, keyboard, video, sound output,
  `iChannelTime`, `iSampleRate`. `iMouse` works with the pointer over the
  desktop.
* `iTime` wraps (see [Time](#time)); Shadertoy's does not.
* Many Shadertoy pieces take 5–20 ms a frame at 1080p. `scale`, loop
  counts and octaves bring that down.
