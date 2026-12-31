//! The GLSL each pass compiles from: the prelude (uniforms, samplers, the
//! parameters), the package's sources under `#line` markers so the
//! driver's messages carry the author's file and line, and the `main`
//! that calls `mainImage`. Also the parsers for the info logs of NVIDIA's
//! and Mesa's compilers.

use crate::pkg::{Diagnostic, Package, Source};

/// Source-string numbers in `#line L N`.
pub const SRC_PRELUDE: u32 = 0;
pub const SRC_COMMON: u32 = 1;
pub const SRC_PASS: u32 = 2;
pub const SRC_MAIN: u32 = 3;

/// The uniforms every pass sees. Names Shadertoy uses mean what they mean
/// there; `c*` are Caelum's (AUTHORING.md lists them).
pub const UNIFORMS: &str = "\
uniform vec3 iResolution;
uniform float iTime;
uniform float iTimeDelta;
uniform int iFrame;
uniform float iFrameRate;
uniform vec4 iMouse;
uniform vec4 iDate;
uniform vec3 iChannelResolution[8];
uniform vec4 cOutput;
uniform vec4 cPointer;
uniform vec4 cDesktop;
uniform vec4 cSun;
uniform vec4 cWeather;
uniform vec4 cWind;
uniform vec4 cAudio;
";

const HEADER: &str =
    "#version 300 es\nprecision highp float;\nprecision highp int;\nprecision highp sampler2D;\n";

/// The name a channel's sampler takes in the shader.
pub fn channel_name(pkg: &Package, s: &Source) -> String {
    match s {
        Source::Pass(i) | Source::Previous(i) => pkg.manifest.pass[*i].name.clone(),
        Source::Asset(a) => a.clone(),
        Source::Noise => "noise".into(),
        Source::Audio => "audio".into(),
    }
}

fn prelude(pkg: &Package, pass: usize) -> String {
    let mut s = String::from(HEADER);
    s.push_str(UNIFORMS);
    for (name, (ty, _)) in &pkg.values {
        s.push_str(&format!("uniform {} {name};\n", ty.glsl()));
    }
    let mut declared: Vec<String> = Vec::new();
    for (k, c) in pkg.channels[pass].iter().enumerate() {
        let n = channel_name(pkg, c);
        if !declared.contains(&n) {
            s.push_str(&format!("uniform sampler2D {n};\n"));
            declared.push(n.clone());
        }
        s.push_str(&format!("#define iChannel{k} {n}\n"));
    }
    s
}

fn sources(pkg: &Package, file: &str, body: &str, line_base: u32) -> String {
    let mut s = String::new();
    if let Some((_, common)) = &pkg.common {
        s.push_str(&format!("#line {line_base} {SRC_COMMON}\n"));
        s.push_str(common);
        if !common.ends_with('\n') {
            s.push('\n');
        }
    }
    let _ = file;
    s.push_str(&format!("#line {line_base} {SRC_PASS}\n"));
    s.push_str(body);
    if !body.ends_with('\n') {
        s.push('\n');
    }
    s
}

/// The fragment shader of pass `pass`. `shown`: the frame on screen
/// (dithered, opaque). `line_base` is what `#line` needs for the next
/// line to count as 1 on this driver (`calibrate`).
pub fn fragment(pkg: &Package, pass: usize, shown: bool, line_base: u32) -> String {
    let (file, body) = &pkg.sources[pass].0;
    let mut s = prelude(pkg, pass);
    s.push_str(&sources(pkg, file, body, line_base));
    s.push_str(&format!(
        "#line {line_base} {SRC_MAIN}\nout vec4 cw_FragColor;\n"
    ));
    if shown && pkg.manifest.dither {
        // Triangular-PDF dither of ±1 LSB from two interleaved-gradient
        // noise samples (Jimenez 2014): no banding, no visible pattern.
        s.push_str(
            "float cw_ign(vec2 p) { return fract(52.9829189 * fract(dot(p, vec2(0.06711056, 0.00583715)))); }\n\
             void main() {\n\
             \x20   vec4 c = vec4(0.0, 0.0, 0.0, 1.0);\n\
             \x20   mainImage(c, gl_FragCoord.xy);\n\
             \x20   float n = cw_ign(gl_FragCoord.xy) + cw_ign(gl_FragCoord.yx + 17.0) - 1.0;\n\
             \x20   cw_FragColor = vec4(c.rgb + n / 255.0, 1.0);\n\
             }\n",
        );
    } else if shown {
        s.push_str(
            "void main() {\n    vec4 c = vec4(0.0, 0.0, 0.0, 1.0);\n    mainImage(c, gl_FragCoord.xy);\n    cw_FragColor = vec4(c.rgb, 1.0);\n}\n",
        );
    } else {
        s.push_str(
            "void main() {\n    vec4 c = vec4(0.0, 0.0, 0.0, 1.0);\n    mainImage(c, gl_FragCoord.xy);\n    cw_FragColor = c;\n}\n",
        );
    }
    s
}

/// The vertex shader of a geometry pass (the author's `main`).
pub fn vertex(pkg: &Package, pass: usize, line_base: u32) -> Option<String> {
    let (file, body) = pkg.sources[pass].1.as_ref()?;
    let mut s = prelude(pkg, pass);
    s.push_str(&sources(pkg, file, body, line_base));
    Some(s)
}

/// The full-screen triangle every fragment pass draws.
pub const FULLSCREEN_VS: &str = "#version 300 es\n\
void main() {\n\
    vec2 p = vec2(float((gl_VertexID & 1) << 2) - 1.0, float((gl_VertexID & 2) << 1) - 1.0);\n\
    gl_Position = vec4(p, 0.0, 1.0);\n\
}\n";

/// One line of a driver's info log.
#[derive(Clone, Debug, PartialEq)]
pub struct LogLine {
    pub source: Option<u32>,
    pub line: Option<u32>,
    pub warning: bool,
    pub message: String,
}

fn num(s: &str) -> Option<u32> {
    s.trim().parse().ok()
}

/// Parses one log line in any of the formats seen here:
/// NVIDIA `0(12) : error C1008: undefined variable "x"`,
/// Mesa `0:12(5): error: 'x' undeclared`,
/// glslang-style `ERROR: 0:12: 'x' : undeclared identifier`.
pub fn parse_log_line(l: &str) -> Option<LogLine> {
    let l = l.trim();
    if l.is_empty() {
        return None;
    }
    // glslang style.
    for (tag, warning) in [("ERROR: ", false), ("WARNING: ", true)] {
        if let Some(rest) = l.strip_prefix(tag) {
            let mut it = rest.splitn(3, ':');
            if let (Some(a), Some(b), Some(msg)) = (it.next(), it.next(), it.next())
                && let (Some(src), Some(line)) = (num(a), num(b))
            {
                return Some(LogLine {
                    source: Some(src),
                    line: Some(line),
                    warning,
                    message: msg.trim().to_owned(),
                });
            }
            return Some(LogLine {
                source: None,
                line: None,
                warning,
                message: rest.trim().to_owned(),
            });
        }
    }
    // NVIDIA: S(L) : error Cxxxx: msg
    if let Some(open) = l.find('(')
        && let Some(close) = l[open..].find(')')
    {
        let src = num(&l[..open]);
        let line = num(&l[open + 1..open + close]);
        let rest = l[open + close + 1..].trim_start();
        if let (Some(src), Some(line), Some(rest)) = (src, line, rest.strip_prefix(':')) {
            let rest = rest.trim_start();
            let warning = rest.starts_with("warning");
            let msg = match rest.find(": ") {
                Some(i) if rest.starts_with("error") || warning => &rest[i + 2..],
                _ => rest,
            };
            return Some(LogLine {
                source: Some(src),
                line: Some(line),
                warning,
                message: msg.trim().to_owned(),
            });
        }
    }
    // Mesa: S:L(C): error: msg
    if let Some(c1) = l.find(':') {
        let src = num(&l[..c1]);
        let rest = &l[c1 + 1..];
        if let (Some(src), Some(open)) = (src, rest.find('(')) {
            let line = num(&rest[..open]);
            if let (Some(line), Some(close)) = (line, rest.find("): ")) {
                let msg = rest[close + 3..].trim();
                let warning = msg.starts_with("warning");
                let msg = msg
                    .strip_prefix("error: ")
                    .or_else(|| msg.strip_prefix("warning: "))
                    .unwrap_or(msg);
                return Some(LogLine {
                    source: Some(src),
                    line: Some(line),
                    warning,
                    message: msg.to_owned(),
                });
            }
        }
    }
    Some(LogLine {
        source: None,
        line: None,
        warning: false,
        message: l.to_owned(),
    })
}

/// A compile log as diagnostics against the package's files: source 1 is
/// `common`, 2 the pass's file, 0 and 3 the engine's own text.
pub fn diagnostics(log: &str, common: Option<&str>, file: &str) -> Vec<Diagnostic> {
    let mut out = Vec::new();
    for l in log.lines() {
        let Some(p) = parse_log_line(l) else { continue };
        let f = match p.source {
            Some(SRC_COMMON) => common.map(str::to_owned),
            Some(SRC_PASS) => Some(file.to_owned()),
            Some(SRC_PRELUDE) => Some("<prelude>".to_owned()),
            Some(SRC_MAIN) => Some("<engine main>".to_owned()),
            _ => Some(file.to_owned()),
        };
        let line = if p.source.is_some() { p.line } else { None };
        out.push(if p.warning {
            Diagnostic::warning(f, line, p.message)
        } else {
            Diagnostic::error(f, line, p.message)
        });
    }
    out
}

/// The calibration shader: an error on the first line after `#line 1 2`.
/// The line the driver reports tells whether `#line L` numbers the next
/// line `L` (GLSL ES 3.00) or `L + 1`.
pub const CALIBRATE: &str =
    "#version 300 es\nprecision highp float;\n#line 1 2\nundeclared_calibration_symbol;\n";

/// `line_base` for `#line` from the calibration log: 1 when the driver
/// reported line 1, 0 when it reported line 2.
pub fn line_base_from(log: &str) -> u32 {
    let reported = log.lines().filter_map(parse_log_line).find_map(|p| p.line);
    match reported {
        Some(2) => 0,
        _ => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nvidia_log() {
        let p = parse_log_line("2(14) : error C1008: undefined variable \"foo\"").unwrap();
        assert_eq!((p.source, p.line, p.warning), (Some(2), Some(14), false));
        assert_eq!(p.message, "undefined variable \"foo\"");
        let w =
            parse_log_line("1(3) : warning C7050: \"x\" might be used before being initialized")
                .unwrap();
        assert!(w.warning && w.line == Some(3));
    }

    #[test]
    fn mesa_log() {
        let p = parse_log_line("2:7(12): error: `foo' undeclared").unwrap();
        assert_eq!((p.source, p.line, p.warning), (Some(2), Some(7), false));
        assert_eq!(p.message, "`foo' undeclared");
    }

    #[test]
    fn glslang_log() {
        let p = parse_log_line("ERROR: 2:5: 'foo' : undeclared identifier").unwrap();
        assert_eq!((p.source, p.line), (Some(2), Some(5)));
    }

    #[test]
    fn diagnostics_map_sources_to_files() {
        let d = diagnostics(
            "1(2) : error C0000: a\n2(9) : error C0000: b\n",
            Some("common.glsl"),
            "image.glsl",
        );
        assert_eq!(d[0].to_string(), "common.glsl:2: error: a");
        assert_eq!(d[1].to_string(), "image.glsl:9: error: b");
    }

    #[test]
    fn calibration_reads_the_reported_line() {
        assert_eq!(line_base_from("2(1) : error C1008: undefined variable"), 1);
        assert_eq!(line_base_from("2:2(1): error: x undeclared"), 0);
    }
}
