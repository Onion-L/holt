/** @resolution */
uniform vec2 u_resolution;

/** @label Time */
uniform float u_time;

/**
 * @label Color
 * @color
 * @default #ff6b4a
 */
uniform vec3 u_color;

void main() {
  float on = step(0.55, fract(u_time * 1.1));
  gl_FragColor = vec4(u_color, on);
}
