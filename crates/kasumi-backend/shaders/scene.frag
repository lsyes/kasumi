#version 330 core

in vec2 v_position;
in vec2 v_center;
in vec2 v_half_size;
flat in vec4 v_color;
flat in vec4 v_border_color;
flat in vec4 v_radii;
in vec2 v_uv;
flat in vec4 v_clip;
flat in vec4 v_meta;
flat in vec4 v_shadow_color;

uniform sampler2D u_atlas;

out vec4 out_color;

vec3 srgb_to_linear(vec3 value) {
    return mix(
        value / 12.92,
        pow((value + vec3(0.055)) / 1.055, vec3(2.4)),
        step(vec3(0.04045), value)
    );
}

float sd_rounded_box(vec2 point, vec2 half_size, vec4 radii) {
    float radius = point.x < 0.0
        ? (point.y < 0.0 ? radii.x : radii.w)
        : (point.y < 0.0 ? radii.y : radii.z);
    radius = clamp(radius, 0.0, min(half_size.x, half_size.y));
    vec2 q = abs(point) - half_size + vec2(radius);
    return min(max(q.x, q.y), 0.0) + length(max(q, 0.0)) - radius;
}

void main() {
    if (v_position.x < v_clip.x || v_position.y < v_clip.y ||
        v_position.x >= v_clip.x + v_clip.z ||
        v_position.y >= v_clip.y + v_clip.w) {
        discard;
    }

    int kind = int(v_meta.x + 0.5);

    if (kind == 0) {
        vec2 point = v_position - v_center;
        float distance = sd_rounded_box(point, v_half_size, v_radii);
        float aa = max(fwidth(distance), 0.0001);
        float coverage = clamp(0.5 - distance / aa, 0.0, 1.0);
        float shadow_alpha = 0.0;
        if (v_meta.z > 0.0) {
            vec2 shadow_point = point - vec2(0.0, v_meta.w);
            float shadow_distance = sd_rounded_box(shadow_point, v_half_size, v_radii);
            float sigma = max(v_meta.z * 0.5, 0.5);
            float falloff = exp(
                -max(shadow_distance, 0.0) * max(shadow_distance, 0.0)
                / (2.0 * sigma * sigma)
            );
            shadow_alpha =
                falloff * clamp(0.5 - shadow_distance / aa, 0.0, 1.0) * v_shadow_color.a;
        }

        float border_width = v_meta.y;
        float border_alpha = 0.0;
        vec3 border_rgb = vec3(0.0);

        if (border_width > 0.0 && v_border_color.a > 0.0) {
            vec2 inner_half = max(v_half_size - vec2(border_width), vec2(0.0));
            vec4 inner_radii = max(v_radii - vec4(border_width), vec4(0.0));
            float inner_distance = sd_rounded_box(point, inner_half, inner_radii);
            float inner_coverage = clamp(0.5 - inner_distance / aa, 0.0, 1.0);
            float band = max(coverage - inner_coverage, 0.0);
            border_alpha = band * v_border_color.a;
            border_rgb = v_border_color.rgb * border_alpha;
            coverage = inner_coverage;
        }

        float background_alpha = coverage * v_color.a;
        vec3 background_rgb = v_color.rgb * background_alpha;

        // Composite the border over the fill, in premultiplied space.
        vec3 rgb = border_rgb + background_rgb * (1.0 - border_alpha);
        float alpha = border_alpha + background_alpha * (1.0 - border_alpha);
        vec3 shadow_rgb = v_shadow_color.rgb * shadow_alpha;
        float combined_alpha = alpha + shadow_alpha * (1.0 - alpha);
        out_color = vec4(shadow_rgb + rgb * (1.0 - shadow_alpha), combined_alpha);
    } else if (kind == 1) {
        float mask = texture(u_atlas, v_uv).r;
        float alpha = mask * v_color.a;
        out_color = vec4(v_color.rgb * alpha, alpha);
    } else if (kind == 2) {
        // The atlas stores sRGB texels. Decode before premultiplying so the
        // linear framebuffer and the GL blend equation agree.
        vec4 sprite = texture(u_atlas, v_uv);
        float alpha = sprite.a * v_color.a;
        out_color = vec4(srgb_to_linear(sprite.rgb) * alpha, alpha);
    } else {
        vec4 sprite = texture(u_atlas, v_uv);
        vec2 point = v_position - v_center;
        float distance = sd_rounded_box(point, v_half_size, v_radii);
        float aa = max(fwidth(distance), 0.0001);
        float coverage = clamp(0.5 - distance / aa, 0.0, 1.0);
        float alpha = sprite.a * v_color.a * coverage;
        out_color = vec4(srgb_to_linear(sprite.rgb) * alpha, alpha);
    }
}
