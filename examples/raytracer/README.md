# Ray Tracing in One Weekend — Karte Showcase

A complete, multi-module implementation of Peter Shirley's *Ray Tracing in One Weekend* written in pure Karte, showcasing the language's high-level abstractions and native JIT performance.

## Language Features Showcased

- **Multi-Module Project (`karte.mod.toml`)**: Clean separation into `vec3`, `ray`, `effects`, `material`, `hittable`, `camera`, and `main`, depending on `std.io` and `std.string`.
- **One-Shot Algebraic Effects (`src/effects.karte`)**:
  - `effect Rng { fn next_f64() -> f64 }` eliminates `&mut rng` parameter threading across camera sampling, unit-sphere rejection sampling, material scattering, and path tracing.
  - `effect Progress { fn scanline_done(done: number, total: number) -> () }` decouples scanline progress reporting (`eprintln`) from the pure rendering engine.
- **ADTs & Exhaustive Pattern Matching (`src/material.karte`)**: `enum Material` (`Lambertian`, `Metal`, `Dielectric`) dispatched via exhaustive `match` with guards and struct destructuring, returning `Option<ScatterResult>`.
- **Higher-Order Effectful Abstractions (`src/main.karte`)**: `render_frame(width, height, samples, pixel_fn)` accepts an effectful shading closure `fn(number, number) -> Vec3 with Rng`.
- **Hardware IEEE-754 `f64` Math & $O(N)$ I/O**: Hardware `sqrt` (`FSQRT` on AArch64 / `SQRTSD` on x86_64), Taylor `sin`/`cos`/`tan`, Schlick Fresnel glass refraction, gamma-2 encoding via `std.string::StringBuilder`, and cross-platform `std.io::write_file` + `clock_ns`.

## Running

From the repository root:

```bash
karte run --mode project examples/raytracer/src/main.karte
```

This renders a 1024×576 @ 32 spp image to `examples/raytracer/render.ppm` (which can be converted to PNG via `sips -s format png examples/raytracer/render.ppm --out examples/raytracer/render.png`).
