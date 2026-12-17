//! GLSL shaders shared between OpenGL 3.3 Core (`#version 330 core`) and
//! OpenGL ES 3.0 (`#version 300 es`).

use crate::gl::platform::GlFlavor;

pub fn header(flavor: GlFlavor) -> &'static str {
    match flavor {
        GlFlavor::Desktop33 => "#version 330 core\n",
        GlFlavor::Es30 => "#version 300 es\nprecision highp float;\nprecision highp int;\n",
    }
}

/// Shared spatial matrix lookup from a `4 × N` `RGBA32F` texture (`u_spatials`).
pub const VS_COMMON: &str = r#"
uniform mat4 u_proj;
uniform sampler2D u_spatials;

mat4 load_spatial(int id) {
    return mat4(
        texelFetch(u_spatials, ivec2(0, id), 0),
        texelFetch(u_spatials, ivec2(1, id), 0),
        texelFetch(u_spatials, ivec2(2, id), 0),
        texelFetch(u_spatials, ivec2(3, id), 0)
    );
}

bool is_non_axis_spatial(mat4 m) {
    return abs(m[0][1]) > 1e-4 || abs(m[1][0]) > 1e-4
        || abs(m[0][3]) > 1e-5 || abs(m[1][3]) > 1e-5;
}

vec2 spatial_aa_pad(mat4 m) {
    float sx = max(length(m[0].xy), 0.125);
    float sy = max(length(m[1].xy), 0.125);
    return vec2(1.25 / sx, 1.25 / sy);
}
"#;

/// Shared SDF rounded-rectangle and clip functions (screen-space Y down).
pub const FS_COMMON: &str = r#"
uniform vec2 u_viewport;

vec4 fit_radii(vec2 sz, vec4 r) {
    vec4 rr = max(r, vec4(0.0));
    float k = 1.0;
    float top = rr.x + rr.y;
    float bot = rr.w + rr.z;
    float left = rr.x + rr.w;
    float right = rr.y + rr.z;
    if (top > sz.x && top > 0.0) k = min(k, sz.x / top);
    if (bot > sz.x && bot > 0.0) k = min(k, sz.x / bot);
    if (left > sz.y && left > 0.0) k = min(k, sz.y / left);
    if (right > sz.y && right > 0.0) k = min(k, sz.y / right);
    return rr * k;
}

// Signed distance to a rounded rectangle centred at origin with half-size `b`
// and corner radii `r = (tl, tr, br, bl)` (screen-space Y down).
float sd_round_rect(vec2 p, vec2 b, vec4 r) {
    float rad = (p.x > 0.0) ? ((p.y < 0.0) ? r.y : r.z)
                            : ((p.y < 0.0) ? r.x : r.w);
    vec2 q = abs(p) - b + vec2(rad);
    return min(max(q.x, q.y), 0.0) + length(max(q, 0.0)) - rad;
}

float clip_coverage(vec4 clip_rect, vec4 clip_radii) {
    vec2 frag = vec2(gl_FragCoord.x, u_viewport.y - gl_FragCoord.y);
    vec2 half_sz = clip_rect.zw * 0.5;
    vec2 p = frag - (clip_rect.xy + half_sz);
    if (clip_radii.x < 0.0) {
        // Exact ellipse inscribed in clip_rect (`clip-path: ellipse()`).
        vec2 r = max(half_sz, vec2(1e-4));
        vec2 q = p / r;
        float k0 = length(q);
        float k1 = length(q / r);
        float d = (k1 > 1e-6) ? (k0 * (k0 - 1.0) / k1) : -min(r.x, r.y);
        return clamp(0.5 - d, 0.0, 1.0);
    }
    if (all(lessThanEqual(clip_radii, vec4(0.0)))) {
        vec2 d = abs(p) - half_sz;
        return clamp(0.5 - max(d.x, d.y), 0.0, 1.0);
    }
    vec4 rr = fit_radii(clip_rect.zw, clip_radii);
    return clamp(0.5 - sd_round_rect(p, half_sz, rr), 0.0, 1.0);
}
"#;

// ============================================================================
// 1. Rect / RoundRect (analytical SDF)
// ============================================================================

pub const RECT_VS: &str = r#"
layout(location = 0) in vec2 a_corner;
layout(location = 1) in vec4 a_rect;
layout(location = 2) in vec4 a_radii;
layout(location = 3) in vec4 a_color;
layout(location = 4) in vec4 a_clip_rect;
layout(location = 5) in vec4 a_clip_radii;
layout(location = 6) in float a_spatial;

out vec2 v_local;
out vec2 v_size;
out vec4 v_radii;
out vec4 v_color;
out vec4 v_clip_rect;
out vec4 v_clip_radii;
out float v_xform;

void main() {
    mat4 m = load_spatial(int(a_spatial + 0.5));
    bool is_xform = is_non_axis_spatial(m);
    vec2 pad = is_xform ? spatial_aa_pad(m)
             : (any(greaterThan(a_radii, vec4(0.0))) ? vec2(1.0) : vec2(0.0));
    vec2 size = a_rect.zw;
    vec2 local = mix(-pad, size + pad, a_corner);
    vec2 pos = a_rect.xy + local;
    gl_Position = u_proj * (m * vec4(pos, 0.0, 1.0));
    v_local = local;
    v_size = size;
    v_radii = a_radii;
    v_color = a_color;
    v_clip_rect = a_clip_rect;
    v_clip_radii = a_clip_radii;
    v_xform = is_xform ? 1.0 : 0.0;
}
"#;

pub const RECT_FS: &str = r#"
in vec2 v_local;
in vec2 v_size;
in vec4 v_radii;
in vec4 v_color;
in vec4 v_clip_rect;
in vec4 v_clip_radii;
in float v_xform;

out vec4 o_color;

void main() {
    float cov = 1.0;
    if (v_xform > 0.5 || any(greaterThan(v_radii, vec4(0.0)))) {
        vec2 half_sz = v_size * 0.5;
        vec4 rr = fit_radii(v_size, v_radii);
        float d = sd_round_rect(v_local - half_sz, half_sz, rr);
        float aa = (v_xform > 0.5) ? max(length(vec2(dFdx(d), dFdy(d))), 1e-4) : 1.0;
        cov = clamp(0.5 - d / aa, 0.0, 1.0);
    }
    cov *= clip_coverage(v_clip_rect, v_clip_radii);
    if (cov <= 0.0) discard;
    o_color = v_color * cov;
}
"#;

// ============================================================================
// 2. Border (rounded rings + per-side mitered colours / CSS triangles)
// ============================================================================

pub const BORDER_VS: &str = r#"
layout(location = 0) in vec2 a_corner;
layout(location = 1) in vec4 a_rect;
layout(location = 2) in vec4 a_radii;
layout(location = 3) in vec4 a_widths;
layout(location = 4) in vec4 a_c0;
layout(location = 5) in vec4 a_c1;
layout(location = 6) in vec4 a_c2;
layout(location = 7) in vec4 a_c3;
layout(location = 8) in vec4 a_clip_rect;
layout(location = 9) in vec4 a_clip_radii;
layout(location = 10) in float a_spatial;

out vec2 v_local;
out vec2 v_size;
out vec4 v_radii;
out vec4 v_widths;
out vec4 v_c0;
out vec4 v_c1;
out vec4 v_c2;
out vec4 v_c3;
out vec4 v_clip_rect;
out vec4 v_clip_radii;

void main() {
    vec2 size = a_rect.zw;
    vec2 local = mix(vec2(-1.0), size + vec2(1.0), a_corner);
    vec2 pos = a_rect.xy + local;
    mat4 m = load_spatial(int(a_spatial + 0.5));
    gl_Position = u_proj * (m * vec4(pos, 0.0, 1.0));
    v_local = local;
    v_size = size;
    v_radii = a_radii;
    v_widths = a_widths;
    v_c0 = a_c0;
    v_c1 = a_c1;
    v_c2 = a_c2;
    v_c3 = a_c3;
    v_clip_rect = a_clip_rect;
    v_clip_radii = a_clip_radii;
}
"#;

pub const BORDER_FS: &str = r#"
in vec2 v_local;
in vec2 v_size;
in vec4 v_radii;
in vec4 v_widths;
in vec4 v_c0;
in vec4 v_c1;
in vec4 v_c2;
in vec4 v_c3;
in vec4 v_clip_rect;
in vec4 v_clip_radii;

out vec4 o_color;

void main() {
    float wt = v_widths.x;
    float wr = v_widths.y;
    float wb = v_widths.z;
    float wl = v_widths.w;

    vec2 half_sz = v_size * 0.5;
    vec4 outer_r = fit_radii(v_size, v_radii);
    float d_outer = sd_round_rect(v_local - half_sz, half_sz, outer_r);
    float outer_cov = clamp(0.5 - d_outer, 0.0, 1.0);
    if (outer_cov <= 0.0) discard;

    vec2 inner_pos = vec2(wl, wt);
    vec2 inner_sz = max(v_size - vec2(wl + wr, wt + wb), vec2(0.0));
    float inner_cov = 0.0;
    if (inner_sz.x > 0.0 && inner_sz.y > 0.0) {
        vec4 inner_r = max(vec4(
            outer_r.x - max(wt, wl),
            outer_r.y - max(wt, wr),
            outer_r.z - max(wb, wr),
            outer_r.w - max(wb, wl)
        ), vec4(0.0));
        vec2 ih = inner_sz * 0.5;
        float d_inner = sd_round_rect(v_local - (inner_pos + ih), ih, fit_radii(inner_sz, inner_r));
        inner_cov = clamp(0.5 - d_inner, 0.0, 1.0);
    }

    float ring_cov = max(outer_cov - inner_cov, 0.0) * clip_coverage(v_clip_rect, v_clip_radii);
    if (ring_cov <= 0.0) discard;

    // Pick side colour via normalised distance to each outer edge (exact
    // trapezoidal miter diagonals, supporting CSS triangles).
    float dt = (wt > 0.0) ? (v_local.y / wt) : 1e9;
    float dr = (wr > 0.0) ? ((v_size.x - v_local.x) / wr) : 1e9;
    float db = (wb > 0.0) ? ((v_size.y - v_local.y) / wb) : 1e9;
    float dl = (wl > 0.0) ? (v_local.x / wl) : 1e9;

    vec4 col = v_c0;
    float best = dt;
    if (dr < best) { best = dr; col = v_c1; }
    if (db < best) { best = db; col = v_c2; }
    if (dl < best) { col = v_c3; }

    o_color = col * ring_cov;
}
"#;

// ============================================================================
// 3. Analytical Gaussian Box Shadow (Evan Wallace erf approximation)
// ============================================================================

pub const SHADOW_VS: &str = r#"
layout(location = 0) in vec2 a_corner;
layout(location = 1) in vec4 a_box_rect;
layout(location = 2) in vec4 a_radii;
layout(location = 3) in vec4 a_params; // dx, dy, sigma, spread
layout(location = 4) in vec4 a_color;
layout(location = 5) in vec4 a_clip_rect;
layout(location = 6) in vec4 a_clip_radii;
layout(location = 7) in float a_spatial;

out vec2 v_pos;
out vec4 v_box_rect;
out vec4 v_radii;
out vec4 v_params;
out vec4 v_color;
out vec4 v_clip_rect;
out vec4 v_clip_radii;

void main() {
    vec2 offset = a_params.xy;
    float sigma = max(a_params.z, 0.0);
    float spread = a_params.w;
    float margin = ceil(sigma * 3.0) + 2.0;

    vec2 s0 = a_box_rect.xy + offset - vec2(spread + margin);
    vec2 s1 = a_box_rect.xy + a_box_rect.zw + offset + vec2(spread + margin);
    vec2 pos = mix(s0, s1, a_corner);
    mat4 m = load_spatial(int(a_spatial + 0.5));
    gl_Position = u_proj * (m * vec4(pos, 0.0, 1.0));
    v_pos = pos;
    v_box_rect = a_box_rect;
    v_radii = a_radii;
    v_params = a_params;
    v_color = a_color;
    v_clip_rect = a_clip_rect;
    v_clip_radii = a_clip_radii;
}
"#;

pub const SHADOW_FS: &str = r#"
in vec2 v_pos;
in vec4 v_box_rect;
in vec4 v_radii;
in vec4 v_params;
in vec4 v_color;
in vec4 v_clip_rect;
in vec4 v_clip_radii;

out vec4 o_color;

// Standard Gaussian error function approximation (max error < 1.5e-4).
vec2 erf_vec2(vec2 x) {
    vec2 s = sign(x);
    vec2 a = abs(x);
    vec2 t = 1.0 + (0.278393 + (0.230389 + 0.078108 * (a * a)) * a) * a;
    t *= t;
    return s - s / (t * t);
}

// Analytical 1D Gaussian blur of a rounded box slice at signed vertical offset.
float blur_rounded_box(vec2 p, vec2 half_sz, float corner, float sigma) {
    if (sigma < 0.35) {
        vec2 q = abs(p) - half_sz + vec2(corner);
        float d = min(max(q.x, q.y), 0.0) + length(max(q, 0.0)) - corner;
        return clamp(0.5 - d, 0.0, 1.0);
    }
    // 4-step numerical integration along Y using exact analytical erf along X
    // (Evan Wallace / WebRender method).
    float low = p.y - half_sz.y;
    float high = p.y + half_sz.y;
    float start = clamp(-3.0 * sigma, low, high);
    float end = clamp(3.0 * sigma, low, high);
    float step = (end - start) / 4.0;
    if (step <= 1e-4) return 0.0;

    float y = start + step * 0.5;
    float value = 0.0;
    float inv_sqrt2_sigma = 1.0 / (1.41421356 * sigma);
    for (int i = 0; i < 4; i++) {
        // Half-width of the rounded box at vertical coordinate `p.y - y`.
        float dy = abs(p.y - y) - (half_sz.y - corner);
        float inset = (dy > 0.0) ? (corner - sqrt(max(corner * corner - dy * dy, 0.0))) : 0.0;
        float w = max(half_sz.x - inset, 0.0);
        vec2 erf_arg = vec2(p.x - w, p.x + w) * inv_sqrt2_sigma;
        vec2 e = erf_vec2(erf_arg);
        float x_int = 0.5 * (e.y - e.x);
        float g = exp(-(y * y) / (2.0 * sigma * sigma)) / (2.50662827 * sigma);
        value += x_int * g * step;
        y += step;
    }
    return clamp(value, 0.0, 1.0);
}

void main() {
    // Mask out the interior of the casting box (outer shadow only).
    vec2 box_half = v_box_rect.zw * 0.5;
    vec4 box_r = fit_radii(v_box_rect.zw, v_radii);
    float d_box = sd_round_rect(v_pos - (v_box_rect.xy + box_half), box_half, box_r);
    float outside = clamp(d_box + 0.5, 0.0, 1.0);
    if (outside <= 0.0) discard;

    vec2 offset = v_params.xy;
    float sigma = max(v_params.z, 0.0);
    float spread = v_params.w;

    vec2 sh_sz = max(v_box_rect.zw + vec2(spread * 2.0), vec2(0.0));
    if (sh_sz.x <= 0.0 || sh_sz.y <= 0.0) discard;
    vec2 sh_center = v_box_rect.xy + box_half + offset;
    vec2 p = v_pos - sh_center;

    // Select nearest corner radius grown by spread per CSS Backgrounds 3 §7.1.1.
    float base_r = (p.x > 0.0) ? ((p.y < 0.0) ? box_r.y : box_r.z)
                               : ((p.y < 0.0) ? box_r.x : box_r.w);
    float sh_r = 0.0;
    if (base_r > 0.0) {
        if (spread > 0.0) {
            float cov_r = min(2.0 * base_r / max(v_box_rect.z, 1.0), 2.0 * base_r / max(v_box_rect.w, 1.0));
            if (base_r > spread || cov_r > 1.0) {
                sh_r = base_r + spread;
            } else {
                float a = 1.0 - base_r / spread;
                float b = 1.0 - cov_r;
                sh_r = base_r + spread * (1.0 - (a * a * a) * (b * b * b));
            }
        } else {
            sh_r = max(base_r + spread, 0.0);
        }
    }
    sh_r = min(sh_r, min(sh_sz.x, sh_sz.y) * 0.5);

    float cov = blur_rounded_box(p, sh_sz * 0.5, sh_r, sigma) * outside * clip_coverage(v_clip_rect, v_clip_radii);
    if (cov <= 0.001) discard;
    o_color = v_color * cov;
}
"#;

// ============================================================================
// 4. Gradient (linear + radial, exact stop lookup from RGBA32F texture)
// ============================================================================

pub const GRADIENT_VS: &str = r#"
layout(location = 0) in vec2 a_corner;
layout(location = 1) in vec4 a_rect;
layout(location = 2) in vec4 a_radii;
layout(location = 3) in vec4 a_geom;
layout(location = 4) in vec4 a_meta;
layout(location = 5) in vec4 a_clip_rect;
layout(location = 6) in vec4 a_clip_radii;
layout(location = 7) in vec3 a_extra; // alpha, kind, spatial_id

out vec2 v_local;
out vec2 v_size;
out vec4 v_radii;
out vec4 v_geom;
out vec4 v_meta;
out vec4 v_clip_rect;
out vec4 v_clip_radii;
out float v_alpha;
out float v_kind;
out float v_xform;

void main() {
    mat4 m = load_spatial(int(a_extra.z + 0.5));
    bool is_xform = is_non_axis_spatial(m);
    vec2 pad = is_xform ? spatial_aa_pad(m) : vec2(0.0);
    vec2 size = a_rect.zw;
    vec2 local = mix(-pad, size + pad, a_corner);
    vec2 pos = a_rect.xy + local;
    gl_Position = u_proj * (m * vec4(pos, 0.0, 1.0));
    v_local = local;
    v_size = size;
    v_radii = a_radii;
    v_geom = a_geom;
    v_meta = a_meta;
    v_clip_rect = a_clip_rect;
    v_clip_radii = a_clip_radii;
    v_alpha = a_extra.x;
    v_kind = a_extra.y;
    v_xform = is_xform ? 1.0 : 0.0;
}
"#;

pub const GRADIENT_FS: &str = r#"
uniform sampler2D u_stops;

in vec2 v_local;
in vec2 v_size;
in vec4 v_radii;
in vec4 v_geom;
in vec4 v_meta;
in vec4 v_clip_rect;
in vec4 v_clip_radii;
in float v_alpha;
in float v_kind;
in float v_xform;

out vec4 o_color;

void main() {
    float line_len = v_meta.x;
    float repeating = v_meta.y;
    int start = int(v_meta.z + 0.5);
    int count = int(v_meta.w + 0.5);
    if (count <= 0) discard;

    float t;
    if (v_kind < 0.5) {
        // Linear: geom = (cx, cy, dx, dy)
        vec2 d = v_local - v_geom.xy;
        t = dot(d, v_geom.zw) + line_len * 0.5;
    } else if (v_kind < 1.5) {
        // Radial: geom = (cx, cy, rx, ry)
        vec2 d = (v_local - v_geom.xy) / max(v_geom.zw, vec2(0.01));
        t = length(d) * v_geom.z;
    } else {
        // Conic: geom = (cx, cy, from_angle_rad, 0.0), line_len = 2*PI (or 1.0)
        vec2 d = v_local - v_geom.xy;
        float ang = atan(d.x, -d.y) - v_geom.z;
        float turn = mod(ang, 6.28318530718) / 6.28318530718;
        t = turn * line_len;
    }

    float first = texelFetch(u_stops, ivec2(0, start), 0).x;
    float last = texelFetch(u_stops, ivec2(0, start + count - 1), 0).x;
    if (repeating > 0.5 && (last - first) > 0.01) {
        t = first + mod(t - first, last - first);
    }

    vec4 col;
    if (t <= first || count == 1) {
        col = texelFetch(u_stops, ivec2(1, start), 0);
    } else if (t >= last) {
        col = texelFetch(u_stops, ivec2(1, start + count - 1), 0);
    } else {
        col = texelFetch(u_stops, ivec2(1, start + count - 1), 0);
        for (int i = 0; i < 64; i++) {
            if (i + 1 >= count) break;
            float p0 = texelFetch(u_stops, ivec2(0, start + i), 0).x;
            float p1 = texelFetch(u_stops, ivec2(0, start + i + 1), 0).x;
            if (t >= p0 && t <= p1) {
                vec4 c0 = texelFetch(u_stops, ivec2(1, start + i), 0);
                vec4 c1 = texelFetch(u_stops, ivec2(1, start + i + 1), 0);
                float f = (p1 - p0 > 1e-6) ? ((t - p0) / (p1 - p0)) : 1.0;
                col = mix(c0, c1, f);
                break;
            }
        }
    }

    float cov = v_alpha * clip_coverage(v_clip_rect, v_clip_radii);
    if (v_xform > 0.5 || any(greaterThan(v_radii, vec4(0.0)))) {
        vec2 half_sz = v_size * 0.5;
        vec4 rr = fit_radii(v_size, v_radii);
        float d = sd_round_rect(v_local - half_sz, half_sz, rr);
        float aa = (v_xform > 0.5) ? max(length(vec2(dFdx(d), dFdy(d))), 1e-4) : 1.0;
        cov *= clamp(0.5 - d / aa, 0.0, 1.0);
    }
    if (cov <= 0.0) discard;
    o_color = col * cov;
}
"#;

// ============================================================================
// 5. Glyph Atlas (R8 mask + RGBA8 colour emoji)
// ============================================================================

pub const GLYPH_VS: &str = r#"
layout(location = 0) in vec2 a_corner;
layout(location = 1) in vec4 a_rect;
layout(location = 2) in vec4 a_uv;
layout(location = 3) in vec4 a_color;
layout(location = 4) in vec4 a_clip_rect;
layout(location = 5) in vec4 a_clip_radii;
layout(location = 6) in vec2 a_extra; // spatial_id, is_color

out vec2 v_uv;
out vec4 v_color;
out vec4 v_clip_rect;
out vec4 v_clip_radii;
out float v_is_color;

void main() {
    vec2 pos = a_rect.xy + a_corner * a_rect.zw;
    mat4 m = load_spatial(int(a_extra.x + 0.5));
    gl_Position = u_proj * (m * vec4(pos, 0.0, 1.0));
    v_uv = mix(a_uv.xy, a_uv.zw, a_corner);
    v_color = a_color;
    v_clip_rect = a_clip_rect;
    v_clip_radii = a_clip_radii;
    v_is_color = a_extra.y;
}
"#;

pub const GLYPH_FS: &str = r#"
uniform sampler2D u_atlas;

in vec2 v_uv;
in vec4 v_color;
in vec4 v_clip_rect;
in vec4 v_clip_radii;
in float v_is_color;

out vec4 o_color;

void main() {
    float clip = clip_coverage(v_clip_rect, v_clip_radii);
    if (clip <= 0.0) discard;
    if (v_is_color > 0.5) {
        vec4 tex = texture(u_atlas, v_uv);
        o_color = tex * (v_color.a * clip);
    } else {
        float cov = texture(u_atlas, v_uv).r * clip;
        if (cov <= 0.0) discard;
        o_color = v_color * cov;
    }
}
"#;

// ============================================================================
// 6. Image (premultiplied RGBA, rounded corners, optional mask-image & tint)
// ============================================================================

pub const IMAGE_VS: &str = r#"
layout(location = 0) in vec2 a_corner;
layout(location = 1) in vec4 a_rect;
layout(location = 2) in vec4 a_uv;
layout(location = 3) in vec4 a_radii;
layout(location = 4) in vec4 a_clip_rect;
layout(location = 5) in vec4 a_clip_radii;
layout(location = 6) in vec4 a_tint;
layout(location = 7) in vec3 a_extra; // alpha, spatial_id, tint_mode

out vec2 v_local;
out vec2 v_size;
out vec2 v_uv;
out vec2 v_pos;
out vec4 v_radii;
out vec4 v_clip_rect;
out vec4 v_clip_radii;
out vec4 v_tint;
out float v_alpha;
out float v_tint_mode;
out vec4 v_uv_bounds;
out float v_xform;

void main() {
    mat4 m = load_spatial(int(a_extra.y + 0.5));
    bool is_xform = is_non_axis_spatial(m);
    vec2 pad = is_xform ? spatial_aa_pad(m) : vec2(0.0);
    vec2 size = a_rect.zw;
    vec2 local = mix(-pad, size + pad, a_corner);
    vec2 pos = a_rect.xy + local;
    gl_Position = u_proj * (m * vec4(pos, 0.0, 1.0));
    vec2 t = is_xform ? (local / max(size, vec2(1e-4))) : a_corner;
    v_local = local;
    v_size = size;
    v_uv = mix(a_uv.xy, a_uv.zw, t);
    v_pos = pos;
    v_radii = a_radii;
    v_clip_rect = a_clip_rect;
    v_clip_radii = a_clip_radii;
    v_tint = a_tint;
    v_alpha = a_extra.x;
    v_tint_mode = a_extra.z;
    v_uv_bounds = vec4(min(a_uv.xy, a_uv.zw), max(a_uv.xy, a_uv.zw));
    v_xform = is_xform ? 1.0 : 0.0;
}
"#;

pub const IMAGE_FS: &str = r#"
uniform sampler2D u_tex;
uniform sampler2D u_mask;
uniform int u_has_mask;
uniform vec4 u_mask_rect; // x, y, w, h in spatial-local device pixels

in vec2 v_local;
in vec2 v_size;
in vec2 v_uv;
in vec2 v_pos;
in vec4 v_radii;
in vec4 v_clip_rect;
in vec4 v_clip_radii;
in vec4 v_tint;
in float v_alpha;
in float v_tint_mode;
in vec4 v_uv_bounds;
in float v_xform;

out vec4 o_color;

void main() {
    vec2 uv = (v_xform > 0.5) ? clamp(v_uv, v_uv_bounds.xy, v_uv_bounds.zw) : v_uv;
    vec4 tex = texture(u_tex, uv);
    vec4 col = (v_tint_mode > 0.5) ? (v_tint * tex.a) : (tex * v_alpha);
    float cov = clip_coverage(v_clip_rect, v_clip_radii);
    if (v_xform > 0.5 || any(greaterThan(v_radii, vec4(0.0)))) {
        vec2 half_sz = v_size * 0.5;
        vec4 rr = fit_radii(v_size, v_radii);
        float d = sd_round_rect(v_local - half_sz, half_sz, rr);
        float aa = (v_xform > 0.5) ? max(length(vec2(dFdx(d), dFdy(d))), 1e-4) : 1.0;
        cov *= clamp(0.5 - d / aa, 0.0, 1.0);
    }
    if (u_has_mask != 0) {
        vec2 muv = (v_pos - u_mask_rect.xy) / max(u_mask_rect.zw, vec2(1.0));
        if (muv.x < 0.0 || muv.y < 0.0 || muv.x > 1.0 || muv.y > 1.0) discard;
        cov *= texture(u_mask, muv).a;
    }
    if (cov <= 0.0) discard;
    o_color = col * cov;
}
"#;

// ============================================================================
// 7. 3-plane YUV 4:2:0 Video (direct GPU colour conversion & scaling)
// ============================================================================

pub const YUV_VS: &str = r#"
layout(location = 0) in vec2 a_corner;
layout(location = 1) in vec4 a_rect;
layout(location = 2) in vec4 a_uv;
layout(location = 3) in vec4 a_radii;
layout(location = 4) in vec4 a_clip_rect;
layout(location = 5) in vec4 a_clip_radii;
layout(location = 6) in vec3 a_extra; // alpha, spatial_id, color_space

out vec2 v_local;
out vec2 v_size;
out vec2 v_uv;
out vec4 v_radii;
out vec4 v_clip_rect;
out vec4 v_clip_radii;
out float v_alpha;
out float v_cs;

void main() {
    vec2 size = a_rect.zw;
    vec2 local = a_corner * size;
    vec2 pos = a_rect.xy + local;
    mat4 m = load_spatial(int(a_extra.y + 0.5));
    gl_Position = u_proj * (m * vec4(pos, 0.0, 1.0));
    v_local = local;
    v_size = size;
    v_uv = mix(a_uv.xy, a_uv.zw, a_corner);
    v_radii = a_radii;
    v_clip_rect = a_clip_rect;
    v_clip_radii = a_clip_radii;
    v_alpha = a_extra.x;
    v_cs = a_extra.z;
}
"#;

pub const YUV_FS: &str = r#"
uniform sampler2D u_y;
uniform sampler2D u_u;
uniform sampler2D u_v;
uniform int u_is_nv12;

in vec2 v_local;
in vec2 v_size;
in vec2 v_uv;
in vec4 v_radii;
in vec4 v_clip_rect;
in vec4 v_clip_radii;
in float v_alpha;
in float v_cs;

out vec4 o_color;

void main() {
    float y = (texture(u_y, v_uv).r * 255.0 - 16.0) * (298.0 / 256.0);
    float u;
    float v;
    if (u_is_nv12 != 0) {
        vec2 uv = texture(u_u, v_uv).rg * 255.0 - 128.0;
        u = uv.x;
        v = uv.y;
    } else {
        u = texture(u_u, v_uv).r * 255.0 - 128.0;
        v = texture(u_v, v_uv).r * 255.0 - 128.0;
    }
    vec3 rgb;
    if (v_cs < 0.5) {
        // BT.601 limited range (matches media::yuv420_to_image).
        rgb = vec3(
            y + (409.0 / 256.0) * v,
            y - (100.0 / 256.0) * u - (208.0 / 256.0) * v,
            y + (516.0 / 256.0) * u
        ) / 255.0;
    } else {
        // BT.709 limited range.
        rgb = vec3(
            y + 1.7927 * v,
            y - 0.2132 * u - 0.5329 * v,
            y + 2.1124 * u
        ) / 255.0;
    }
    rgb = clamp(rgb, 0.0, 1.0);
    float cov = v_alpha * clip_coverage(v_clip_rect, v_clip_radii);
    if (any(greaterThan(v_radii, vec4(0.0)))) {
        vec2 half_sz = v_size * 0.5;
        vec4 rr = fit_radii(v_size, v_radii);
        cov *= clamp(0.5 - sd_round_rect(v_local - half_sz, half_sz, rr), 0.0, 1.0);
    }
    if (cov <= 0.0) discard;
    o_color = vec4(rgb * cov, cov);
}
"#;

// ============================================================================
// 8. Separable 9-tap Gaussian Blur (for backdrop-filter, filter: blur, shadow)
// ============================================================================

pub const BLUR_VS: &str = r#"
layout(location = 0) in vec2 a_corner;

out vec2 v_uv;

void main() {
    gl_Position = vec4(a_corner * 2.0 - 1.0, 0.0, 1.0);
    v_uv = a_corner;
}
"#;

pub const BLUR_FS: &str = r#"
uniform sampler2D u_tex;
uniform vec2 u_dir;    // (step_x / w, 0) or (0, step_y / h)
uniform float u_sigma;

in vec2 v_uv;
out vec4 o_color;

void main() {
    if (u_sigma < 0.25) {
        o_color = texture(u_tex, v_uv);
        return;
    }
    int radius = int(clamp(ceil(u_sigma * 2.5), 1.0, 24.0));
    float inv_2s2 = 1.0 / (2.0 * u_sigma * u_sigma);
    vec4 sum = texture(u_tex, v_uv);
    float wsum = 1.0;
    for (int i = 1; i <= 24; i++) {
        if (i > radius) break;
        float fi = float(i);
        float w = exp(-(fi * fi) * inv_2s2);
        vec2 off = u_dir * fi;
        sum += (texture(u_tex, clamp(v_uv + off, vec2(0.0), vec2(1.0)))
              + texture(u_tex, clamp(v_uv - off, vec2(0.0), vec2(1.0)))) * w;
        wsum += 2.0 * w;
    }
    o_color = sum / wsum;
}
"#;

// ============================================================================
// 9. Offscreen Layer Composite (transform + colour matrix + opacity + drop-shadow)
// ============================================================================

pub const COMPOSITE_VS: &str = r#"
layout(location = 0) in vec2 a_corner;

uniform mat4 u_proj;
uniform mat4 u_transform;
uniform vec4 u_rect; // source_origin.xy, source_size.xy

out vec2 v_uv;

void main() {
    vec2 pos = u_rect.xy + a_corner * u_rect.zw;
    gl_Position = u_proj * (u_transform * vec4(pos, 0.0, 1.0));
    // Offscreen FBO textures have Y=0 at bottom in OpenGL; flip V so top-left
    // (a_corner.y == 0) samples v = 1.0.
    v_uv = vec2(a_corner.x, 1.0 - a_corner.y);
}
"#;

pub const COMPOSITE_FS: &str = r#"
uniform sampler2D u_tex;
uniform sampler2D u_dst;
uniform sampler2D u_mask;
uniform int u_has_mask;
uniform int u_blend_mode;
uniform vec4 u_dst_rect; // x, y, w, h in top-left device pixels
uniform int u_has_matrix;
uniform vec4 u_mat_r;
uniform vec4 u_mat_g;
uniform vec4 u_mat_b;
uniform float u_opacity;
uniform int u_shadow_mode;
uniform vec4 u_shadow_color;
uniform vec4 u_clip_rect;
uniform vec4 u_clip_radii;

in vec2 v_uv;
out vec4 o_color;

float blend_channel(int mode, float cb, float cs) {
    if (mode == 1) return cb * cs; // multiply
    if (mode == 2) return cb + cs - cb * cs; // screen
    if (mode == 3) return (cb <= 0.5) ? (2.0 * cb * cs) : (1.0 - 2.0 * (1.0 - cb) * (1.0 - cs)); // overlay
    if (mode == 4) return min(cb, cs); // darken
    if (mode == 5) return max(cb, cs); // lighten
    if (mode == 6) return abs(cb - cs); // difference
    if (mode == 7) return cb + cs - 2.0 * cb * cs; // exclusion
    if (mode == 8) return (cs <= 0.5) ? (2.0 * cb * cs) : (1.0 - 2.0 * (1.0 - cb) * (1.0 - cs)); // hard-light
    if (mode == 9) { // color-dodge
        if (cb <= 0.0) return 0.0;
        if (cs >= 1.0) return 1.0;
        return min(1.0, cb / max(1.0 - cs, 1e-6));
    }
    if (mode == 10) { // color-burn
        if (cb >= 1.0) return 1.0;
        if (cs <= 0.0) return 0.0;
        return 1.0 - min(1.0, (1.0 - cb) / max(cs, 1e-6));
    }
    if (mode == 11) { // soft-light (W3C §10.11)
        if (cs <= 0.5) {
            return cb - (1.0 - 2.0 * cs) * cb * (1.0 - cb);
        }
        float d = (cb <= 0.25) ? (((16.0 * cb - 12.0) * cb + 4.0) * cb) : sqrt(max(cb, 0.0));
        return cb + (2.0 * cs - 1.0) * (d - cb);
    }
    return cs;
}

void main() {
    float clip = clip_coverage(u_clip_rect, u_clip_radii);
    if (u_has_mask != 0) {
        // Offscreen target FBO is bottom-up (`v_uv.y` flipped), while R8 polygon
        // masks are uploaded top-down.
        clip *= texture(u_mask, vec2(v_uv.x, 1.0 - v_uv.y)).r;
    }
    if (clip <= 0.0) discard;
    vec4 tex = texture(u_tex, v_uv);
    if (u_shadow_mode != 0) {
        float a = tex.a * clip;
        if (a <= 0.001) discard;
        o_color = u_shadow_color * a;
        return;
    }
    if (tex.a <= 0.001) discard;
    vec4 src;
    if (u_has_matrix != 0) {
        vec3 un = tex.rgb / tex.a;
        vec3 mapped = clamp(vec3(
            dot(u_mat_r.rgb, un) + u_mat_r.a,
            dot(u_mat_g.rgb, un) + u_mat_g.a,
            dot(u_mat_b.rgb, un) + u_mat_b.a
        ), 0.0, 1.0);
        float a = clamp(tex.a * u_opacity, 0.0, 1.0) * clip;
        src = vec4(mapped * a, a);
    } else {
        src = tex * (u_opacity * clip);
    }
    if (u_blend_mode == 0) {
        o_color = src;
        return;
    }
    // W3C Compositing & Blending Level 1 §9.1 premultiplied source-over with B(Cb, Cs).
    vec2 frag = vec2(gl_FragCoord.x, u_viewport.y - gl_FragCoord.y);
    vec2 duv = (frag - u_dst_rect.xy) / max(u_dst_rect.zw, vec2(1.0));
    vec4 dst = texture(u_dst, clamp(vec2(duv.x, 1.0 - duv.y), vec2(0.0), vec2(1.0)));
    float sa = clamp(src.a, 0.0, 1.0);
    float da = clamp(dst.a, 0.0, 1.0);
    vec3 cs = (sa > 1e-4) ? clamp(src.rgb / sa, 0.0, 1.0) : vec3(0.0);
    vec3 cb = (da > 1e-4) ? clamp(dst.rgb / da, 0.0, 1.0) : vec3(0.0);
    vec3 b = vec3(
        blend_channel(u_blend_mode, cb.r, cs.r),
        blend_channel(u_blend_mode, cb.g, cs.g),
        blend_channel(u_blend_mode, cb.b, cs.b)
    );
    float oa = sa + da * (1.0 - sa);
    vec3 rgb_premul = (1.0 - da) * src.rgb + (1.0 - sa) * dst.rgb + (sa * da) * b;
    o_color = vec4(clamp(rgb_premul, 0.0, 1.0), clamp(oa, 0.0, 1.0));
}
"#;
