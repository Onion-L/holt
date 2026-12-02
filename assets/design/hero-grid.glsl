/** @resolution */
uniform vec2 u_resolution;

/** @label Time */
uniform float u_time;

/**
 * @label Glow Color
 * @color
 * @default #ffffff
 */
uniform vec3 u_glow;

/**
 * @label Base
 * @color
 * @default #000000
 */
uniform vec3 u_base;

/**
 * @label Grid Spacing
 * @default 72.0
 * @range 24.0, 120.0
 */
uniform float u_spacing;

/**
 * @label Intensity
 * @default 0.5
 * @range 0.0, 2.0
 */
uniform float u_intensity;

void main() {
  vec2 p = gl_FragCoord.xy;
  vec2 uv = p / u_resolution;

  // very slow drift of a faint hairline grid
  vec2 drift = vec2(u_time * 2.0, u_time * 1.2);
  vec2 g1 = abs(fract((p + drift) / u_spacing) - 0.5) * u_spacing;
  float d1 = min(g1.x, g1.y);
  float lines = 1.0 - smoothstep(0.0, 1.0, d1);

  // fade grid: visible mid-page, gone at edges
  float fadeY = smoothstep(0.0, 0.4, uv.y) * (1.0 - smoothstep(0.8, 1.0, uv.y));
  float fadeX = smoothstep(0.0, 0.2, uv.x) * (1.0 - smoothstep(0.8, 1.0, uv.x));
  lines *= fadeY * fadeX;

  // single soft glow breathing at top center
  vec2 c1 = vec2(0.5, 0.12 + 0.02 * sin(u_time * 0.4));
  float glow = exp(-9.0 * length((uv - c1) * vec2(1.0, 2.2)));

  vec3 col = u_base;
  col += u_glow * glow * 0.16 * u_intensity;
  col += vec3(0.16, 0.16, 0.18) * lines * 0.5 * u_intensity;
  // grid brightens slightly under the glow
  col += u_glow * lines * glow * 0.25 * u_intensity;

  // vignette
  float vig = smoothstep(1.1, 0.4, length(uv - 0.5));
  col *= mix(0.9, 1.0, vig);

  gl_FragColor = vec4(col, 1.0);
}
