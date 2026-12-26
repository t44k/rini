//! GLSL programs, compiled once per GL context.

use std::rc::Rc;

use smithay::backend::renderer::gles::{
    GlesError, GlesPixelProgram, GlesRenderer, GlesTexProgram, UniformName, UniformType,
};

/// A part of a tilted plane seen in perspective. The plane is rotated about its horizontal axis;
/// each fragment is inverse-projected onto it, which is exact per pixel. `sub` picks the
/// rounded rectangle being drawn (a window inside a set preview, or the whole plane), filled with
/// the texture on unit 1 (`mode` 0) or a flat colour (`mode` 1, with a "+" for `mode` 2), with
/// an optional border. `view` maps the element's quad onto the plane's bounding box.
const THUMBNAIL: &str = r#"
precision highp float;
varying vec2 v_coords;
uniform float alpha;
uniform sampler2D thumb_tex;
uniform float tilt_sin;
uniform float tilt_cos;
uniform float focal;
uniform float sx_max;
uniform float sy_min;
uniform float sy_range;
uniform vec2 plane_size;
uniform vec4 view;
uniform vec4 sub;
uniform float radius;
uniform float border_width;
uniform vec4 border_color;
uniform vec4 fill_color;
uniform float mode;
uniform float flip_y;

float rounded_alpha(vec2 p, vec2 size, float r) {
    vec2 q = abs(p - size * 0.5) - (size * 0.5 - vec2(r));
    float d = length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - r;
    return clamp(0.5 - d, 0.0, 1.0);
}

void main() {
    vec2 n = view.xy + v_coords * view.zw;
    float sy = sy_min + n.y * sy_range;
    float yl = sy / (tilt_cos + sy * tilt_sin / focal);
    float d = 1.0 - yl * tilt_sin / focal;
    if (d <= 0.0) {
        discard;
    }
    vec2 uv = vec2((n.x - 0.5) * 2.0 * sx_max * d + 0.5, yl + 0.5);

    vec2 rect_loc = sub.xy * plane_size;
    vec2 rect_size = max(sub.zw * plane_size, vec2(1.0));
    vec2 p = uv * plane_size - rect_loc;
    float r = min(radius, min(rect_size.x, rect_size.y) * 0.5);
    float a = rounded_alpha(p, rect_size, r);
    if (a <= 0.0) {
        discard;
    }
    vec4 color;
    if (mode < 0.5) {
        vec2 t = p / rect_size;
        vec2 tc = vec2(t.x, mix(t.y, 1.0 - t.y, flip_y));
        color = texture2D(thumb_tex, clamp(tc, 0.0, 1.0));
    } else {
        color = fill_color;
        if (mode > 1.5) {
            vec2 c = abs(p - rect_size * 0.5);
            // A thin bar (the squeezed empty board) gets a bigger plus for its height.
            float shortest = min(rect_size.x, rect_size.y);
            float aspect = max(rect_size.x, rect_size.y) / max(shortest, 1.0);
            float len = shortest * mix(0.12, 0.3, clamp((aspect - 2.0) / 2.0, 0.0, 1.0));
            float th = max(len * 0.11, 1.0);
            float plus = max(
                clamp(th - c.x + 0.5, 0.0, 1.0) * clamp(len - c.y + 0.5, 0.0, 1.0),
                clamp(th - c.y + 0.5, 0.0, 1.0) * clamp(len - c.x + 0.5, 0.0, 1.0)
            );
            color = mix(color, border_color, plus);
        }
    }
    if (border_width > 0.0) {
        float inner = rounded_alpha(
            p - vec2(border_width),
            rect_size - vec2(2.0 * border_width),
            max(r - border_width, 0.0)
        );
        color = mix(border_color, color, inner);
    }
    gl_FragColor = color * (a * alpha);
}
"#;

/// A rounded-rectangle ring (window borders), anti-aliased in physical pixels.
const BORDER: &str = r#"
precision highp float;
varying vec2 v_coords;
uniform vec2 size;
uniform float alpha;
uniform vec4 color;
uniform float radius;
uniform float thickness;
uniform float scale;

float sdf(vec2 p, vec2 half_size, float r) {
    vec2 q = abs(p) - half_size + vec2(r);
    return length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - r;
}

void main() {
    vec2 p = v_coords * size - size * 0.5;
    float outer = sdf(p, size * 0.5, radius) * scale;
    float inner = sdf(p, size * 0.5 - vec2(thickness), max(radius - thickness, 0.0)) * scale;
    float a = clamp(0.5 - outer, 0.0, 1.0) * clamp(0.5 + inner, 0.0, 1.0);
    if (a <= 0.0) {
        discard;
    }
    gl_FragColor = color * (a * alpha);
}
"#;


/// Colour management in the surface shaders: a surface's colours (premultiplied) from what they
/// mean into the monitor's scene, as `color::to_scene` does. `cm_tf` 0 leaves them as they are.
const COLOR_MANAGEMENT: &str = r#"
uniform float cm_tf;
uniform float cm_power;
uniform float cm_scale;
uniform float cm_hlg_gamma;
uniform mat3 cm_to_target;
uniform float cm_content_headroom;
uniform float cm_target_headroom;
uniform float cm_floor;

vec3 cm_signed_pow(vec3 v, float e) {
    return sign(v) * pow(max(abs(v), vec3(1e-20)), vec3(e));
}

// Its numbers as light in its own primaries, 1.0 being its white.
vec3 cm_decode(vec3 c) {
    if (cm_tf < 1.5)
        return cm_signed_pow(c, cm_power) * cm_scale;
    if (cm_tf < 2.5) {
        vec3 a = abs(c);
        vec3 curve = pow((a + 0.055) / 1.055, vec3(2.4));
        return sign(c) * mix(a / 12.92, curve, step(0.04045, a)) * cm_scale;
    }
    if (cm_tf < 3.5) {
        vec3 e = pow(clamp(c, 0.0, 1.0), vec3(1.0 / 78.84375));
        vec3 l = pow(max(e - 0.8359375, 0.0) / (18.8515625 - 18.6875 * e), vec3(1.0 / 0.1593017578125));
        return l * cm_scale;
    }
    if (cm_tf < 4.5) {
        vec3 v = clamp(c, 0.0, 1.0);
        vec3 high = (exp((v - 0.55991073) / 0.17883277) + 0.28466892) / 12.0;
        vec3 scene = mix(v * v / 3.0, high, step(0.5, v));
        float y = dot(scene, vec3(0.2627, 0.6780, 0.0593));
        return scene * pow(max(y, 1e-6), cm_hlg_gamma - 1.0) * cm_scale;
    }
    return c * cm_scale;
}

// Highlights squeezed into what the target shows (`color::roll_off`).
float cm_roll_off(float v, float content, float target) {
    float knee = 0.85 * target;
    if (content <= target || v <= knee)
        return min(v, target);
    float room = target - knee;
    float range = (content - knee) / room;
    float t = (v - knee) / room;
    return min(knee + room * t * (1.0 + t / (range * range)) / (1.0 + t), target);
}

vec4 cm_convert(vec4 color) {
    if (cm_tf < 0.5)
        return color;
    vec3 c = color.a > 0.0 ? color.rgb / color.a : vec3(0.0);
    vec3 light = cm_to_target * cm_decode(c);
    float top = max(max(light.r, light.g), light.b);
    if (top > 0.0)
        light *= cm_roll_off(top, cm_content_headroom, cm_target_headroom) / top;
    light = mix(light, max(light, 0.0), cm_floor);
    return vec4(cm_signed_pow(light, 1.0 / 2.2) * color.a, color.a);
}
"#;

/// Window surfaces clipped to rounded corners (each with its own radius). `input_to_geo` maps
/// texture coordinates to the window geometry, `geo_size` is in logical pixels. `invert` 1:
/// drawn inverted, for an inverted monitor (sunlight mode) to turn back. Colours are converted
/// first (`COLOR_MANAGEMENT`, put in where `//_COLOR_MANAGEMENT_` is).
const CLIPPED_SURFACE: &str = r#"
#version 100

//_DEFINES_

#if defined(EXTERNAL)
#extension GL_OES_EGL_image_external : require
#endif

precision highp float;
#if defined(EXTERNAL)
uniform samplerExternalOES tex;
#else
uniform sampler2D tex;
#endif

uniform float alpha;
varying vec2 v_coords;

#if defined(DEBUG_FLAGS)
uniform float tint;
#endif

uniform mat3 input_to_geo;
uniform vec2 geo_size;
// Top-left, top-right, bottom-right, bottom-left.
uniform vec4 radii;
uniform float scale;
uniform float invert;

//_COLOR_MANAGEMENT_

void main() {
    vec3 coords_geo = input_to_geo * vec3(v_coords, 1.0);
    vec2 c = coords_geo.xy * geo_size - geo_size * 0.5;
    float radius = c.x < 0.0 ? (c.y < 0.0 ? radii.x : radii.w) : (c.y < 0.0 ? radii.y : radii.z);
    vec2 q = abs(c) - (geo_size * 0.5 - vec2(radius));
    float d = (length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - radius) * scale;
    float clip = clamp(0.5 - d, 0.0, 1.0);

    vec4 color = texture2D(tex, v_coords);
#if defined(NO_ALPHA)
    color = vec4(color.rgb, 1.0);
#endif
    color = cm_convert(color);
    // Premultiplied: the inverse of a colour at this alpha.
    color.rgb = mix(color.rgb, color.a - color.rgb, invert);
    color = color * alpha * clip;

#if defined(DEBUG_FLAGS)
    if (tint == 1.0)
        color = vec4(0.0, 0.2, 0.0, 0.2) + color * 0.8;
#endif
    gl_FragColor = color;
}
"#;

/// A surface drawn other than as it is (`render::recolored`): its colours converted
/// (`COLOR_MANAGEMENT`), then inverted (`invert` 1, premultiplied) for an inverted monitor
/// (sunlight mode) to turn back, so a video keeps its colours.
const RECOLORED_SURFACE: &str = r#"
#version 100

//_DEFINES_

#if defined(EXTERNAL)
#extension GL_OES_EGL_image_external : require
#endif

precision highp float;
#if defined(EXTERNAL)
uniform samplerExternalOES tex;
#else
uniform sampler2D tex;
#endif

uniform float alpha;
varying vec2 v_coords;

#if defined(DEBUG_FLAGS)
uniform float tint;
#endif

uniform float invert;

//_COLOR_MANAGEMENT_

void main() {
    vec4 color = texture2D(tex, v_coords);
#if defined(NO_ALPHA)
    color = vec4(color.rgb, 1.0);
#endif
    color = cm_convert(color);
    color.rgb = mix(color.rgb, color.a - color.rgb, invert);
    color = color * alpha;

#if defined(DEBUG_FLAGS)
    if (tint == 1.0)
        color = vec4(0.0, 0.2, 0.0, 0.2) + color * 0.8;
#endif
    gl_FragColor = color;
}
"#;

/// The blurred texture on unit 1, stretched over the element.
const BLUR_SHOW: &str = r#"
precision highp float;
varying vec2 v_coords;
uniform float alpha;
uniform sampler2D src_tex;

void main() {
    gl_FragColor = texture2D(src_tex, v_coords) * alpha;
}
"#;

/// A surface's blurred backdrop (unit 1), through `blur_map` (element to copy coordinates),
/// cut to rounded corners: `radii` in pixels of what's drawn, top-left, top-right, bottom-right,
/// bottom-left. With a `notch` (x: -1 the screen's left edge, 1 its right, 0 none; y: the curve's
/// radius in pixels) it's an island growing out of that edge: the rounded body between `notch.y`
/// from the top and the bottom, and above and below it the concave curves where it meets the edge.
const BLUR_BEHIND: &str = r#"
precision highp float;
varying vec2 v_coords;
uniform vec2 size;
uniform float alpha;
uniform sampler2D src_tex;
uniform mat3 blur_map;
uniform vec4 radii;
uniform vec2 notch;

float rounded(vec2 p, vec2 box) {
    vec2 c = p - box * 0.5;
    float r = c.x < 0.0 ? (c.y < 0.0 ? radii.x : radii.w) : (c.y < 0.0 ? radii.y : radii.z);
    vec2 q = abs(c) - (box * 0.5 - vec2(r));
    float d = length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - r;
    return clamp(0.5 - d, 0.0, 1.0);
}

void main() {
    vec2 p = v_coords * size;
    float f = notch.y;
    float clip;
    if (notch.x == 0.0 || f <= 0.0) {
        clip = rounded(p, size);
    } else {
        // How far from the screen's edge, and how far above or below the body.
        float ex = notch.x < 0.0 ? p.x : size.x - p.x;
        float beyond = max(f - p.y, p.y - (size.y - f));
        if (beyond > 0.0) {
            float d = length(vec2(ex - f, beyond - f));
            clip = ex < f ? clamp(d - f + 0.5, 0.0, 1.0) : 0.0;
        } else {
            clip = rounded(p - vec2(0.0, f), vec2(size.x, size.y - 2.0 * f));
        }
    }
    vec2 tc = (blur_map * vec3(v_coords, 1.0)).xy;
    gl_FragColor = texture2D(src_tex, tc) * (alpha * clip);
}
"#;

/// The scene of an output in HDR (its own primaries, gamma 2.2, 1.0 for SDR white) turned into
/// what goes to the monitor: PQ in BT.2020. `white` and `peak` are parts of PQ's 10 000 cd/m².
/// `ramp` is the gamma table the CRTC would have had, `ramp_entries` long (0: none); above white
/// it goes on by what it does to white (`ramp_top`). `color::OutputColor::encode` is the same sum.
const HDR_OUTPUT: &str = r#"
#version 100

//_DEFINES_

#if defined(EXTERNAL)
#extension GL_OES_EGL_image_external : require
#endif

precision highp float;
#if defined(EXTERNAL)
uniform samplerExternalOES tex;
#else
uniform sampler2D tex;
#endif

uniform float alpha;
varying vec2 v_coords;

#if defined(DEBUG_FLAGS)
uniform float tint;
#endif

uniform mat3 to_bt2020;
uniform float white;
uniform float peak;
uniform sampler2D ramp;
uniform float ramp_entries;
uniform vec3 ramp_top;

vec3 pq(vec3 light) {
    vec3 y = pow(light, vec3(0.1593017578125));
    return pow((0.8359375 + 18.8515625 * y) / (1.0 + 18.6875 * y), vec3(78.84375));
}

void main() {
    vec3 c = texture2D(tex, v_coords).rgb;
    if (ramp_entries > 0.0) {
        vec3 at = (clamp(c, 0.0, 1.0) * (ramp_entries - 1.0) + 0.5) / ramp_entries;
        vec3 inside = vec3(
            texture2D(ramp, vec2(at.r, 0.5)).r,
            texture2D(ramp, vec2(at.g, 0.5)).g,
            texture2D(ramp, vec2(at.b, 0.5)).b
        );
        vec3 outside = c * ramp_top;
        vec3 is_outside = max(step(1.0, c), vec3(1.0) - step(0.0, c));
        c = mix(inside, outside, is_outside);
    }
    vec3 light = sign(c) * pow(abs(c), vec3(2.2));
    light = clamp(to_bt2020 * light * white, 0.0, peak);
    gl_FragColor = vec4(pq(light), 1.0) * alpha;
#if defined(DEBUG_FLAGS)
    if (tint == 1.0)
        gl_FragColor = vec4(0.0, 0.2, 0.0, 0.2) + gl_FragColor * 0.8;
#endif
}
"#;

pub struct Shaders {
    pub thumbnail: GlesPixelProgram,
    pub border: GlesPixelProgram,
    pub clipped_surface: GlesTexProgram,
    pub recolored_surface: GlesTexProgram,
    pub blur_show: GlesPixelProgram,
    pub blur_behind: GlesPixelProgram,
    pub hdr_output: GlesTexProgram,
}

impl Shaders {
    fn compile(renderer: &mut GlesRenderer) -> Result<Shaders, GlesError> {
        let f = |name| UniformName::new(name, UniformType::_1f);
        let thumbnail = renderer.compile_custom_pixel_shader(
            THUMBNAIL,
            &[
                UniformName::new("thumb_tex", UniformType::_1i),
                f("tilt_sin"),
                f("tilt_cos"),
                f("focal"),
                f("sx_max"),
                f("sy_min"),
                f("sy_range"),
                UniformName::new("plane_size", UniformType::_2f),
                UniformName::new("view", UniformType::_4f),
                UniformName::new("sub", UniformType::_4f),
                f("radius"),
                f("border_width"),
                UniformName::new("border_color", UniformType::_4f),
                UniformName::new("fill_color", UniformType::_4f),
                f("mode"),
                f("flip_y"),
            ],
        )?;
        let border = renderer.compile_custom_pixel_shader(
            BORDER,
            &[UniformName::new("color", UniformType::_4f), f("radius"), f("thickness"), f("scale")],
        )?;
        let color_management = [
            f("invert"),
            f("cm_tf"),
            f("cm_power"),
            f("cm_scale"),
            f("cm_hlg_gamma"),
            UniformName::new("cm_to_target", UniformType::Matrix3x3),
            f("cm_content_headroom"),
            f("cm_target_headroom"),
            f("cm_floor"),
        ];
        let with_cm = |src: &str| src.replace("//_COLOR_MANAGEMENT_", COLOR_MANAGEMENT);
        let clipped_uniforms: Vec<UniformName<'_>> = [
            UniformName::new("input_to_geo", UniformType::Matrix3x3),
            UniformName::new("geo_size", UniformType::_2f),
            UniformName::new("radii", UniformType::_4f),
            f("scale"),
        ]
        .into_iter()
        .chain(color_management.iter().cloned())
        .collect();
        let clipped_surface = renderer.compile_custom_texture_shader(with_cm(CLIPPED_SURFACE), &clipped_uniforms)?;
        let recolored_surface = renderer.compile_custom_texture_shader(with_cm(RECOLORED_SURFACE), &color_management)?;
        let blur_show = renderer.compile_custom_pixel_shader(BLUR_SHOW, &[UniformName::new("src_tex", UniformType::_1i)])?;
        let blur_behind = renderer.compile_custom_pixel_shader(
            BLUR_BEHIND,
            &[
                UniformName::new("src_tex", UniformType::_1i),
                UniformName::new("blur_map", UniformType::Matrix3x3),
                UniformName::new("radii", UniformType::_4f),
                UniformName::new("notch", UniformType::_2f),
            ],
        )?;
        let hdr_output = renderer.compile_custom_texture_shader(
            HDR_OUTPUT,
            &[
                UniformName::new("to_bt2020", UniformType::Matrix3x3),
                f("white"),
                f("peak"),
                UniformName::new("ramp", UniformType::_1i),
                f("ramp_entries"),
                UniformName::new("ramp_top", UniformType::_3f),
            ],
        )?;
        Ok(Shaders { thumbnail, border, clipped_surface, recolored_surface, blur_show, blur_behind, hdr_output })
    }

    /// The programs for this renderer's GL context, compiled on first use.
    pub fn get(renderer: &mut GlesRenderer) -> Option<Rc<Shaders>> {
        if let Some(shaders) = renderer.egl_context().user_data().get::<Rc<Shaders>>() {
            return Some(shaders.clone());
        }
        match Shaders::compile(renderer) {
            Ok(shaders) => {
                let shaders = Rc::new(shaders);
                let stored = shaders.clone();
                renderer.egl_context().user_data().insert_if_missing(move || stored);
                Some(shaders)
            }
            Err(err) => {
                tracing::error!("failed to compile shaders: {err:?}");
                None
            }
        }
    }
}
