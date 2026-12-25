# Karte Programming Language

Karte is a statically-typed functional and systems programming language implemented in Rust, featuring a complete compiler pipeline from lexer to native JIT, strict W^X ELF64 AOT executables, and a zero-LLVM GPU kernel compiler targeting NVIDIA PTX and SPIR-V.

## Platform & Target Support

- **Native JIT**: AArch64 (macOS Apple Silicon & ARM64 Linux) and x86_64
- **Native AOT**: Standalone strict W^X ELF64 binaries (no `PF_W | PF_X` segments) for x86_64, AArch64, and RISC-V
- **GPU Compute**: Zero-LLVM direct compilation from Karte `kernel fn` -> MIR -> GIR -> **NVIDIA PTX** (`sm_80`, `sm_90`, `sm_120`, ...) and **SPIR-V**
- **Native Engine Embedding**: Pure Rust + C99 ABI headers (`karte-gpu-runtime/include/karte_gpu.h`, `karte-gpu/include/karte_gpu_compiler.h`) for Rust/C/C++ + CUDA engine integration with **zero Python dependency**

## Key Language Features

- **One-Shot Algebraic Effects**: `effect` / `perform` / `handle` / `with` with effect rows (`with Ask, Fail`), row polymorphism (`with e`), tail-resumptive fast path, 0-shot aborting handlers, `return(v)` completion clauses, and a Fiber-backed runtime (statically enforced one-shot `resume` and pure `<>` GPU kernels).
- **Real IEEE-754 Floating-Point**: First-class `f32` and `f64` (plus `f16` / `bf16` for GPU kernels) with hardware FP codegen (ARMv8-A FP & x86_64 SSE2) and explicit `as` casts.
- **Explicit Generics & Monomorphization**: Hindley-Milner let-polymorphism with explicit type parameters (`fn id<T>(x: T) -> T`, `struct Pair<T, U>`) specialized via MIR monomorphization.
- **Algebraic Data Types & Pattern Matching**: `struct` / `enum`, exhaustive `match` with guards, 1-arm `if let`, `let (a, b)` tuple destructuring, `let mut`, and closures.
- **Memory Management**: Escape analysis combined with an Immix mark-sweep GC (`karte-gc`).
- **Multi-File Projects & Tooling**: `karte.mod.toml` module graph, checksummed binary `CompilationCache`, standard library (`std/`), and multi-file Language Server (`karte-lsp`).

> See the 1-page canonical syntax reference in [`docs/KARTE_AI_SYNTAX_GUIDE.md`](docs/KARTE_AI_SYNTAX_GUIDE.md).

## Quick Start

### Build & Test

```bash
# Build the workspace
cargo build --workspace

# Run the full test suite
cargo test --workspace
```

### Run Karte Programs (JIT)

```bash
# Run an inline expression
cargo run -p karte-cli -- run "let x = 5; x + 10"

# Run the showcase examples
cargo run -p karte-cli -- run examples/effects_demo.karte
cargo run -p karte-cli -- run examples/floats_and_generics.karte

# Run a multi-file project (uses karte.mod.toml + std.prelude)
cargo run -p karte-cli -- run --mode project test_std/src/main.karte
```

### Compile GPU Kernels (`kernel fn` -> PTX / SPIR-V)

```bash
# Emit NVIDIA PTX (sm_80) to stdout
cargo run -p karte-cli -- gpu-compile --backend ptx --target sm_80 examples/gpu_kernel_demo.karte

# Emit SPIR-V binary to a file
cargo run -p karte-cli -- gpu-compile --backend spirv -o /tmp/gpu_kernel_demo.spv examples/gpu_kernel_demo.karte
```

### Ahead-of-Time (AOT) Compilation

```bash
# Compile to a standalone ELF64 executable (x86_64 / aarch64 / riscv64)
cargo run -p karte-cli -- aot --target x86_64 -o /tmp/demo examples/effects_demo.karte
```

## Showcase Examples

- [`examples/effects_demo.karte`](examples/effects_demo.karte) — One-shot algebraic effects (`Ask`, `Fail`), cross-function `perform`/`resume`, 0-shot abort, `return(v)`, and nested handler forwarding.
- [`examples/floats_and_generics.karte`](examples/floats_and_generics.karte) — Hardware IEEE-754 `f64`/`f32` math and casts, polymorphic `fn id<T>`, `struct Pair<T, U>`, `let mut`, and tuple destructuring.
- [`examples/gpu_kernel_demo.karte`](examples/gpu_kernel_demo.karte) — Pure `kernel fn` GPU compute kernels (`vec_add`, `scale_bias`) compiling directly to PTX and SPIR-V.
- [`karte-gpu-runtime/examples/c_engine_demo.c`](karte-gpu-runtime/examples/c_engine_demo.c) — Standalone C99 demo linking the pure-Rust GPU compiler and runtime C-ABIs.

## Workspace Architecture

| Crate / Path | Role |
|---|---|
| `karte-lexer` / `karte-parser` | Tokenization and recursive-descent parsing (depth-guarded) |
| `karte-hir` | AST, HM type inference, one-shot effect & purity checking |
| `karte-mir` | Mid-level IR, effect lowering, generic monomorphization, MIR verifier |
| `karte-lir` | Low-level IR, optimization passes, register allocation |
| `karte-codegen` | AArch64 & x86_64 native JIT compiler and execution engine |
| `karte-aot` | Strict W^X ELF64 AOT codegen and linker (x86_64 / AArch64 / RISC-V) |
| `karte-gc` / `karte-rt` | Immix GC, Fiber runtime for one-shot effects, and runtime FFI |
| `karte-gir` / `karte-gpu` | Direct `MIR -> GIR` lowering and PTX / SPIR-V backends + C99 compiler ABI |
| `karte-gpu-runtime` | Zero-Python C99/Rust GPU driver runtime (external-stream launch) |
| `karte-module-system` | Multi-file `karte.mod.toml` graph and binary incremental cache |
| `karte-lsp` | Multi-file Language Server (diagnostics, hover, goto-def, effects, generics) |
| `karte-cli` | CLI driver (`run`, `build`, `aot`, `gpu-compile`, `repl`) |
| `std/` | Karte standard library (`core`, `math`, `string`, `array`, `hashmap`, `io`, `result`, `list`, `char`, `prelude`) |

## Documentation & Development

- Canonical syntax guide: [`docs/KARTE_AI_SYNTAX_GUIDE.md`](docs/KARTE_AI_SYNTAX_GUIDE.md)
- GPU C99 headers: [`karte-gpu/include/karte_gpu_compiler.h`](karte-gpu/include/karte_gpu_compiler.h), [`karte-gpu-runtime/include/karte_gpu.h`](karte-gpu-runtime/include/karte_gpu.h)
- Internal engineering notes: [`CLAUDE.md`](CLAUDE.md)

## License

MIT License
