//! 端到端 `.karte` GPU `kernel fn` 编译测试
//!
//! 完整链路：
//! Karte 源码 -> Lexer -> Parser + TypeChecker (含 `kernel fn` `<>` 纯度检查)
//! -> MIR -> 直接强类型 `MIR -> GIR` (`lower_mir_to_gir`)
//! -> `verify_gir_program` -> 优化管线 (`TileExpander` + `OperatorFusion` + GIR passes)
//! -> `verify_gir_program` -> 合法 PTX (`.target sm_80`) + 合法 SPIR-V (`0x07230203`)

use karte_gir::{verify_gir_program, GirDType, GirProgram};
use karte_gpu::{
    compile_gir_json_to_ptx, compile_gir_json_to_spirv, compile_gir_to_ptx, compile_gir_to_spirv,
    compile_mir_kernels, optimize_and_verify_gir, GpuCompileOptions, GpuCompiledOutput, GpuTarget,
};
use karte_hir::{Expr, Statement as HirStmt, Type as HirType};
use karte_lexer::tokenize;
use karte_mir::lower::{lower_expr_to_mir_with_options, LoweringOptions};
use karte_parser::{parse_with_type_check, ParserMode};
use std::collections::HashMap;

const SPIRV_MAGIC: u32 = 0x07230203;

fn collect_hir_param_types(expr: &Expr, out: &mut HashMap<String, Vec<Option<HirType>>>) {
    if let Expr::Block {
        statements,
        final_expr,
        ..
    } = expr
    {
        for stmt in statements {
            if let HirStmt::FunctionDef {
                name, params, body, ..
            } = stmt
            {
                out.insert(
                    name.clone(),
                    params.iter().map(|p| p.type_annotation.clone()).collect(),
                );
                collect_hir_param_types(body, out);
            }
        }
        if let Some(fe) = final_expr {
            collect_hir_param_types(fe, out);
        }
    }
}

fn compile_karte_kernel_e2e(
    source: &str,
    target: GpuTarget,
) -> Result<(GirProgram, GpuCompiledOutput), String> {
    let (tokens, lex_diag) = tokenize(source);
    if lex_diag.has_errors() {
        return Err(format!("lex errors: {:?}", lex_diag.diagnostics));
    }

    let (parse_opt, parse_diag) = parse_with_type_check(&tokens, ParserMode::Script, None);
    if parse_diag.has_errors() {
        return Err(format!("parse/type errors: {:?}", parse_diag.diagnostics));
    }
    let parse_res = parse_opt.ok_or_else(|| "parse returned None".to_string())?;
    assert!(
        !parse_res.kernel_functions.is_empty(),
        "expected at least one kernel fn"
    );

    let mut hir_params = HashMap::new();
    collect_hir_param_types(parse_res.expr(), &mut hir_params);

    let mir = lower_expr_to_mir_with_options(
        parse_res.expr(),
        LoweringOptions {
            known_functions: karte_gir::gpu_builtin_function_names(),
            module_context: Some(parse_res.module_context.clone()),
            expr_types: parse_res.expr_types.clone(),
        },
    )
    .map_err(|errs| format!("MIR lowering failed: {:?}", errs))?;

    let opts = GpuCompileOptions::default();
    compile_mir_kernels(&mir, &parse_res.kernel_functions, &hir_params, target, &opts)
}

fn decode_spirv(words: &[u32]) -> Vec<(u32, Vec<u32>)> {
    assert!(words.len() >= 5, "SPIR-V too short");
    assert_eq!(words[0], SPIRV_MAGIC, "SPIR-V magic mismatch");
    assert!(words[3] > 0, "SPIR-V bound must be > 0");
    let mut out = Vec::new();
    let mut i = 5;
    while i < words.len() {
        let hdr = words[i];
        let wc = (hdr >> 16) as usize;
        let op = hdr & 0xFFFF;
        assert!(wc >= 1 && i + wc <= words.len(), "bad SPIR-V word count at {}", i);
        out.push((op, words[i + 1..i + wc].to_vec()));
        i += wc;
    }
    out
}

#[test]
fn test_e2e_karte_vec_add_with_bounds_check_ptx_and_spirv() {
    let src = r#"
kernel fn vec_add(a: [f32], b: [f32], out: [f32], n: number) -> () {
    let idx = thread_global_id();
    if idx < n {
        out[idx] = a[idx] + b[idx];
    } else {
        ()
    }
}
0
"#;

    let (gir, ptx_out) = compile_karte_kernel_e2e(
        src,
        GpuTarget::Ptx {
            sm_major: 8,
            sm_minor: 0,
        },
    )
    .expect("vec_add should compile to PTX");

    verify_gir_program(&gir).expect("GIR must verify");
    assert_eq!(gir.kernels.len(), 1);
    let k = &gir.kernels[0];
    // 检查真实参数类型：a/b/out 是 F32 指针，n 是 I64 标量（不再硬编码全为 I64 指针！）
    assert_eq!(k.params.len(), 4);
    assert!(k.params[0].is_ptr && k.params[0].dtype == GirDType::F32);
    assert!(k.params[1].is_ptr && k.params[1].dtype == GirDType::F32);
    assert!(k.params[2].is_ptr && k.params[2].dtype == GirDType::F32);
    assert!(!k.params[3].is_ptr && k.params[3].dtype == GirDType::I64);

    let ptx = ptx_out.as_ptx().unwrap();
    assert!(ptx.contains(".target sm_80\n"), "PTX target must be sm_80:\n{}", ptx);
    assert!(ptx.contains(".entry vec_add("), "PTX must define vec_add:\n{}", ptx);
    assert!(ptx.contains(".param .s64 %param_3"), "scalar param n must be .s64:\n{}", ptx);
    assert!(ptx.contains("add.f32"), "vector add must emit float add.f32:\n{}", ptx);
    assert!(ptx.contains("ld.global.f32"), "must emit f32 global loads:\n{}", ptx);
    assert!(ptx.contains("st.global.f32"), "must emit f32 global store:\n{}", ptx);
    assert!(!ptx.contains("9000"), "must not use legacy magic reg offsets");

    let (_, spv_out) =
        compile_karte_kernel_e2e(src, GpuTarget::Spirv).expect("vec_add should compile to SPIR-V");
    let words = spv_out.as_spirv().unwrap();
    let instrs = decode_spirv(words);
    assert!(instrs.iter().any(|(op, _)| *op == 129), "SPIR-V must contain OpFAdd (129)");
    assert!(instrs.iter().any(|(op, _)| *op == 61), "SPIR-V must contain OpLoad (61)");
    assert!(instrs.iter().any(|(op, _)| *op == 62), "SPIR-V must contain OpStore (62)");
}

#[test]
fn test_e2e_karte_elementwise_float_scale_bias() {
    let src = r#"
kernel fn scale_bias(x: [f32], out: [f32], alpha: f32, beta: f32, n: number) -> () {
    let i = thread_global_id();
    if i < n {
        let v = x[i];
        out[i] = v * alpha + beta;
    } else {
        ()
    }
}
0
"#;

    let (gir, ptx_out) = compile_karte_kernel_e2e(
        src,
        GpuTarget::Ptx {
            sm_major: 9,
            sm_minor: 0,
        },
    )
    .expect("scale_bias should compile to PTX");

    verify_gir_program(&gir).expect("GIR must verify");
    let k = &gir.kernels[0];
    assert_eq!(k.params.len(), 5);
    assert!(!k.params[2].is_ptr && k.params[2].dtype == GirDType::F32);
    assert!(!k.params[3].is_ptr && k.params[3].dtype == GirDType::F32);

    let ptx = ptx_out.as_ptx().unwrap();
    assert!(ptx.contains(".target sm_90\n"));
    assert!(ptx.contains(".param .f32 %param_2"));
    assert!(ptx.contains(".param .f32 %param_3"));
    assert!(ptx.contains("mul.f32"), "must emit float mul.f32:\n{}", ptx);
    assert!(ptx.contains("add.f32"), "must emit float add.f32:\n{}", ptx);

    let (_, spv_out) = compile_karte_kernel_e2e(src, GpuTarget::Spirv)
        .expect("scale_bias should compile to SPIR-V");
    let instrs = decode_spirv(spv_out.as_spirv().unwrap());
    assert!(instrs.iter().any(|(op, _)| *op == 133), "SPIR-V must contain OpFMul (133)");
    assert!(instrs.iter().any(|(op, _)| *op == 129), "SPIR-V must contain OpFAdd (129)");
}

#[test]
fn test_e2e_karte_conditional_if_else_relu() {
    let src = r#"
kernel fn relu_kernel(x: [f32], out: [f32], thresh: f32, n: number) -> () {
    let i = thread_global_id();
    if i < n {
        let v = x[i];
        if v > thresh {
            out[i] = v;
        } else {
            out[i] = thresh;
        }
    } else {
        ()
    }
}
0
"#;

    let (gir, ptx_out) = compile_karte_kernel_e2e(
        src,
        GpuTarget::Ptx {
            sm_major: 8,
            sm_minor: 0,
        },
    )
    .expect("relu_kernel should compile to PTX");

    verify_gir_program(&gir).expect("GIR must verify");
    let ptx = ptx_out.as_ptx().unwrap();
    assert!(ptx.contains("setp.gt.f32"), "float comparison must emit setp.gt.f32:\n{}", ptx);
    assert!(ptx.contains("@%p"), "conditional branch must emit predicated branch:\n{}", ptx);

    let (_, spv_out) = compile_karte_kernel_e2e(src, GpuTarget::Spirv)
        .expect("relu_kernel should compile to SPIR-V");
    let instrs = decode_spirv(spv_out.as_spirv().unwrap());
    assert!(instrs.iter().any(|(op, _)| *op == 186), "SPIR-V must contain OpFOrdGreaterThan (186)");
    assert!(instrs.iter().any(|(op, _)| *op == 250), "SPIR-V must contain OpBranchConditional (250)");
}

#[test]
fn test_e2e_karte_warp_reduction_and_sync() {
    let src = r#"
kernel fn warp_sum(x: [f32], out: [f32]) -> () {
    let tid = thread_local_id();
    let v = x[tid];
    let s = warp_reduce(v);
    sync_threads();
    if tid == 0 {
        out[0] = s as f32;
    } else {
        ()
    }
}
0
"#;

    let (gir, ptx_out) = compile_karte_kernel_e2e(
        src,
        GpuTarget::Ptx {
            sm_major: 8,
            sm_minor: 0,
        },
    )
    .expect("warp_sum should compile to PTX");

    verify_gir_program(&gir).expect("GIR must verify");
    let ptx = ptx_out.as_ptx().unwrap();
    assert!(ptx.contains("shfl.sync.down.b32") && ptx.contains("0xffffffff"), "must emit warp shfl with 0xffffffff:\n{}", ptx);
    assert!(ptx.contains("bar.sync 0;"), "must emit bar.sync 0:\n{}", ptx);

    let (_, spv_out) =
        compile_karte_kernel_e2e(src, GpuTarget::Spirv).expect("warp_sum should compile to SPIR-V");
    let instrs = decode_spirv(spv_out.as_spirv().unwrap());
    assert!(instrs.iter().any(|(op, args)| *op == 17 && args == &[57]), "SPIR-V must emit OpCapability Groups (57)");
    assert!(instrs.iter().any(|(op, _)| *op == 265), "SPIR-V must emit OpGroupFAdd (265)");
    assert!(instrs.iter().any(|(op, _)| *op == 224), "SPIR-V must emit OpControlBarrier (224)");
}

#[test]
fn test_e2e_karte_tiled_gemm_kernel() {
    let src = r#"
kernel fn tiled_gemm(a: [f32], b: [f32], c: [f32]) -> () {
    let acc = tile_zeros(8, 8);
    let ta = tile_load(a, 0, 0, 8, 8, 8);
    let tb = tile_load(b, 0, 0, 8, 8, 8);
    let acc2 = tile_matmul(acc, ta, tb, 8, 8, 8);
    tile_store(c, 0, 0, acc2, 8, 8, 8);
    ()
}
0
"#;

    let (gir, ptx_out) = compile_karte_kernel_e2e(
        src,
        GpuTarget::Ptx {
            sm_major: 8,
            sm_minor: 0,
        },
    )
    .expect("tiled_gemm should compile to PTX");

    verify_gir_program(&gir).expect("expanded tiled_gemm GIR must verify");
    let ptx = ptx_out.as_ptx().unwrap();
    assert!(ptx.contains(".shared .align 16 .b8 smem["), "must allocate shared memory:\n{}", ptx);
    assert!(ptx.contains("fma.rn.f32"), "must emit hardware fma.rn.f32:\n{}", ptx);
    assert!(ptx.contains("bar.sync 0;"), "must emit barrier:\n{}", ptx);

    let (_, spv_out) = compile_karte_kernel_e2e(src, GpuTarget::Spirv)
        .expect("tiled_gemm should compile to SPIR-V");
    let instrs = decode_spirv(spv_out.as_spirv().unwrap());
    assert!(instrs.iter().any(|(op, _)| *op == 224), "SPIR-V must emit OpControlBarrier");
    assert!(instrs.iter().any(|(op, _)| *op == 246), "SPIR-V must emit OpLoopMerge for tile loops");
}

#[test]
fn test_e2e_karte_impure_kernel_rejected_by_type_checker() {
    let src = r#"
effect Ask {
    fn get() -> number
}
kernel fn bad_kernel(x: number) -> number {
    perform Ask.get()
}
0
"#;

    let err = compile_karte_kernel_e2e(
        src,
        GpuTarget::Ptx {
            sm_major: 8,
            sm_minor: 0,
        },
    )
    .expect_err("impure kernel performing effect must be rejected");
    assert!(
        err.contains("parse/type errors"),
        "expected type check purity failure, got: {}",
        err
    );
}

#[test]
fn test_pure_rust_compile_api_json_and_verification() {
    let mut prog = GirProgram::new();
    let mut f = karte_gir::GirFunction::new("add_scalar".to_string());
    f.params = vec![
        karte_gir::GirParam { name: "x".to_string(), dtype: GirDType::F32, is_ptr: true },
        karte_gir::GirParam { name: "y".to_string(), dtype: GirDType::F32, is_ptr: true },
    ];
    f.emit(karte_gir::GirInstruction::GlobalLoad {
        dst: 0,
        addr: karte_gir::GirOperand::Param(0),
        dtype: GirDType::F32,
    });
    f.emit(karte_gir::GirInstruction::Add {
        dst: 1,
        src1: karte_gir::GirOperand::Reg(0),
        src2: karte_gir::GirOperand::Imm(0x3F800000),
        dtype: GirDType::F32,
    });
    f.emit(karte_gir::GirInstruction::GlobalStore {
        addr: karte_gir::GirOperand::Param(1),
        src: karte_gir::GirOperand::Reg(1),
        dtype: GirDType::F32,
    });
    f.emit(karte_gir::GirInstruction::Return);
    prog.add_kernel(f);

    let opts = GpuCompileOptions::default();
    let ptx = compile_gir_to_ptx(&prog, (8, 0), &opts).expect("PTX compile");
    assert!(ptx.contains(".target sm_80"));

    let spv = compile_gir_to_spirv(&prog, &opts).expect("SPIR-V compile");
    decode_spirv(&spv);

    let json = karte_gir::json::serialize_program(&prog);
    let ptx_j = compile_gir_json_to_ptx(&json, (8, 0), &opts).expect("JSON->PTX");
    assert!(ptx_j.contains(".target sm_80"));
    let spv_j = compile_gir_json_to_spirv(&json, &opts).expect("JSON->SPIR-V");
    decode_spirv(&spv_j);

    // 验证畸形 GIR 在 verify=true 时被拒绝
    let mut bad = GirProgram::new();
    let mut bf = karte_gir::GirFunction::new("bad".to_string());
    bf.emit(karte_gir::GirInstruction::Jump { target: 999 });
    bad.add_kernel(bf);
    assert!(optimize_and_verify_gir(&bad, &opts).is_err());
}
