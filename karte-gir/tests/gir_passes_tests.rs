//! 综合测试：GIR 验证器、统一 TileExpander、以及全部 5 个 GIR 优化 Pass

use karte_gir::*;

fn make_param(name: &str, dtype: GirDType, is_ptr: bool) -> GirParam {
    GirParam {
        name: name.to_string(),
        dtype,
        is_ptr,
    }
}

// ============================================================
// 1. Strict GIR Verifier 测试
// ============================================================

#[test]
fn test_verifier_accepts_valid_diamond_and_loop() {
    let mut f = GirFunction::new("valid_cfg".to_string());
    f.params = vec![
        make_param("a", GirDType::F32, true),
        make_param("out", GirDType::F32, true),
    ];
    f.block_dim = (128, 1, 1);

    // r0 = tid, r1 = 0 (acc), r2 = 0 (i)
    f.emit(GirInstruction::ThreadId { dst: 0, dim: ThreadDim::X });
    f.emit(GirInstruction::Move { dst: 1, src: GirOperand::Imm(0) });
    f.emit(GirInstruction::Move { dst: 2, src: GirOperand::Imm(0) });

    f.emit(GirInstruction::Label { id: 0 });
    f.emit(GirInstruction::Cmp {
        dst: 3, op: CmpOp::Lt, src1: GirOperand::Reg(2), src2: GirOperand::Imm(8), dtype: GirDType::I32,
    });
    f.emit(GirInstruction::BranchIf { cond: GirOperand::Reg(3), then_label: 1, else_label: 2 });

    f.emit(GirInstruction::Label { id: 1 });
    f.emit(GirInstruction::Mul { dst: 4, src1: GirOperand::Reg(2), src2: GirOperand::Imm(4), dtype: GirDType::I64 });
    f.emit(GirInstruction::Add { dst: 5, src1: GirOperand::Param(0), src2: GirOperand::Reg(4), dtype: GirDType::I64 });
    f.emit(GirInstruction::GlobalLoad { dst: 6, addr: GirOperand::Reg(5), dtype: GirDType::F32 });
    f.emit(GirInstruction::Add { dst: 1, src1: GirOperand::Reg(1), src2: GirOperand::Reg(6), dtype: GirDType::F32 });
    f.emit(GirInstruction::Add { dst: 2, src1: GirOperand::Reg(2), src2: GirOperand::Imm(1), dtype: GirDType::I32 });
    f.emit(GirInstruction::Jump { target: 0 });

    f.emit(GirInstruction::Label { id: 2 });
    f.emit(GirInstruction::GlobalStore { addr: GirOperand::Param(1), src: GirOperand::Reg(1), dtype: GirDType::F32 });
    f.emit(GirInstruction::Return);

    let mut prog = GirProgram::new();
    prog.add_kernel(f);
    assert!(verify_gir_program(&prog).is_ok());
}

#[test]
fn test_verifier_catches_invariants() {
    let mut f = GirFunction::new("bad_inv".to_string());
    f.block_dim = (64, 0, 1); // zero dim!
    f.emit(GirInstruction::Move { dst: 0, src: GirOperand::Imm(0) });
    f.emit(GirInstruction::Exp { dst: 1, src: GirOperand::Reg(0), dtype: GirDType::I32 }); // non-float Exp!
    f.emit(GirInstruction::SharedAlloc { dst: 2, size: 0, dtype: GirDType::F32 }); // zero size!
    f.emit(GirInstruction::TileMatmul {
        dst: 2, a: 0, b: 1, m: 0, k: 4, n: 4,
        dtype_a: GirDType::F32, dtype_b: GirDType::F32, dtype_c: GirDType::F32,
    });
    f.emit(GirInstruction::Return);

    let errs = verify_gir_function(&f).unwrap_err();
    assert!(errs.iter().any(|e| matches!(e, GirVerifyError::InvalidBlockDim { .. })));
    assert!(errs.iter().filter(|e| matches!(e, GirVerifyError::InvalidInvariant { .. })).count() >= 3);
}

// ============================================================
// 2. Unified TileExpander 测试
// ============================================================

#[test]
fn test_tile_expander_fixes_loop_direction_and_elem_size() {
    let mut f = GirFunction::new("tile_zeros_check".to_string());
    f.block_dim = (64, 1, 1);
    f.emit(GirInstruction::TileZeros {
        dst: 0,
        tile_rows: 8,
        tile_cols: 8,
        dtype: GirDType::F32,
    });
    f.emit(GirInstruction::Return);

    TileExpander::new(64).expand(&mut f);
    verify_gir_function(&f).expect("expanded TileZeros must verify");

    // 确认 * elem_size (4) 存在
    assert!(
        f.instructions.iter().any(|i| matches!(
            i,
            GirInstruction::Mul { src2: GirOperand::Imm(4), dtype: GirDType::I64, .. }
        )),
        "TileZeros 必须乘以 elem_size=4 计算字节偏移"
    );

    // 确认 BranchIf 条件方向正确：then_label 紧跟或指向含 SharedStore 的循环体，else_label 指向含 Barrier 的退出块
    let branch = f.instructions.iter().find_map(|i| match i {
        GirInstruction::BranchIf { then_label, else_label, .. } => Some((*then_label, *else_label)),
        _ => None,
    }).expect("应有循环条件 BranchIf");

    let then_pos = f.instructions.iter().position(|i| matches!(i, GirInstruction::Label { id } if *id == branch.0)).unwrap();
    let else_pos = f.instructions.iter().position(|i| matches!(i, GirInstruction::Label { id } if *id == branch.1)).unwrap();
    assert!(then_pos < else_pos, "i < total 时 then_label 应跳入循环体，else_label 跳向退出");
    assert!(
        f.instructions[then_pos..else_pos].iter().any(|i| matches!(i, GirInstruction::SharedStore { .. })),
        "then 分支应执行 SharedStore"
    );
    assert!(
        f.instructions[else_pos..].iter().any(|i| matches!(i, GirInstruction::Barrier)),
        "else 分支应到达退出 Barrier"
    );
}

#[test]
fn test_tile_matmul_accumulates_across_k_loop() {
    let mut f = GirFunction::new("gemm_k_loop".to_string());
    f.params = vec![
        make_param("A", GirDType::F32, true),
        make_param("B", GirDType::F32, true),
        make_param("C", GirDType::F32, true),
    ];
    f.block_dim = (64, 1, 1);

    // C = zeros(8, 8)
    f.emit(GirInstruction::TileZeros { dst: 0, tile_rows: 8, tile_cols: 8, dtype: GirDType::F32 });
    // K loop: k = 0; while k < 16; k += 8
    f.emit(GirInstruction::Move { dst: 10, src: GirOperand::Imm(0) });
    f.emit(GirInstruction::Label { id: 0 });
    f.emit(GirInstruction::Cmp {
        dst: 11, op: CmpOp::Lt, src1: GirOperand::Reg(10), src2: GirOperand::Imm(16), dtype: GirDType::I64,
    });
    f.emit(GirInstruction::BranchIf { cond: GirOperand::Reg(11), then_label: 1, else_label: 2 });
    f.emit(GirInstruction::Label { id: 1 });
    f.emit(GirInstruction::TileLoad {
        dst: 1, base: GirOperand::Param(0), row: GirOperand::Imm(0), col: GirOperand::Reg(10),
        tile_rows: 8, tile_cols: 8, stride: GirOperand::Imm(16), dtype: GirDType::F32,
    });
    f.emit(GirInstruction::TileLoad {
        dst: 2, base: GirOperand::Param(1), row: GirOperand::Reg(10), col: GirOperand::Imm(0),
        tile_rows: 8, tile_cols: 8, stride: GirOperand::Imm(8), dtype: GirDType::F32,
    });
    f.emit(GirInstruction::TileMatmul {
        dst: 0, a: 1, b: 2, m: 8, k: 8, n: 8,
        dtype_a: GirDType::F32, dtype_b: GirDType::F32, dtype_c: GirDType::F32,
    });
    f.emit(GirInstruction::Add {
        dst: 10, src1: GirOperand::Reg(10), src2: GirOperand::Imm(8), dtype: GirDType::I64,
    });
    f.emit(GirInstruction::Jump { target: 0 });
    f.emit(GirInstruction::Label { id: 2 });
    f.emit(GirInstruction::TileStore {
        base: GirOperand::Param(2), row: GirOperand::Imm(0), col: GirOperand::Imm(0),
        src: 0, tile_rows: 8, tile_cols: 8, stride: GirOperand::Imm(8), dtype: GirDType::F32,
    });
    f.emit(GirInstruction::Return);

    verify_gir_function(&f).expect("pre-expansion GEMM must verify");
    TileExpander::new(64).expand(&mut f);
    verify_gir_function(&f).expect("post-expansion GEMM must verify");

    // 确认 TileMatmul 从共享内存加载已有 C 作为 acc（而不是清零 acc）
    let fma_pos = f.instructions.iter().position(|i| matches!(i, GirInstruction::Fma { .. })).unwrap();
    let GirInstruction::Fma { src3: GirOperand::Reg(acc_reg), .. } = f.instructions[fma_pos] else {
        panic!("expected Fma");
    };
    let acc_loaded_from_smem = f.instructions[..fma_pos]
        .iter()
        .any(|i| matches!(i, GirInstruction::SharedLoad { dst, .. } if *dst == acc_reg));
    assert!(acc_loaded_from_smem, "TileMatmul 必须从共享内存加载已有 acc 累加，而非清零");

    let acc_zeroed = f.instructions[..fma_pos]
        .iter()
        .any(|i| matches!(i, GirInstruction::Move { dst, src: GirOperand::Imm(0) } if *dst == acc_reg));
    assert!(!acc_zeroed, "TileMatmul 绝不能将 acc 置零");
}

#[test]
fn test_tile_config_actually_changes_generated_code() {
    let mut base = GirFunction::new("tuned_gemm".to_string());
    base.params = vec![
        make_param("A", GirDType::F32, true),
        make_param("B", GirDType::F32, true),
        make_param("C", GirDType::F32, true),
    ];
    base.emit(GirInstruction::TileZeros { dst: 0, tile_rows: 16, tile_cols: 16, dtype: GirDType::F32 });
    base.emit(GirInstruction::TileLoad {
        dst: 1, base: GirOperand::Param(0), row: GirOperand::Imm(0), col: GirOperand::Imm(0),
        tile_rows: 16, tile_cols: 16, stride: GirOperand::Imm(64), dtype: GirDType::F32,
    });
    base.emit(GirInstruction::TileLoad {
        dst: 2, base: GirOperand::Param(1), row: GirOperand::Imm(0), col: GirOperand::Imm(0),
        tile_rows: 16, tile_cols: 16, stride: GirOperand::Imm(64), dtype: GirDType::F32,
    });
    base.emit(GirInstruction::TileMatmul {
        dst: 0, a: 1, b: 2, m: 16, k: 16, n: 16,
        dtype_a: GirDType::F32, dtype_b: GirDType::F32, dtype_c: GirDType::F32,
    });
    base.emit(GirInstruction::TileStore {
        base: GirOperand::Param(2), row: GirOperand::Imm(0), col: GirOperand::Imm(0),
        src: 0, tile_rows: 16, tile_cols: 16, stride: GirOperand::Imm(64), dtype: GirDType::F32,
    });
    base.emit(GirInstruction::Return);

    let small = TileExpander::with_config(TileConfig { tile_rows: 8, tile_cols: 8, tile_k: 4 }).expand_kernel(&base);
    let large = TileExpander::with_config(TileConfig { tile_rows: 16, tile_cols: 16, tile_k: 8 }).expand_kernel(&base);

    verify_gir_function(&small).expect("small config must verify");
    verify_gir_function(&large).expect("large config must verify");

    assert_eq!(small.block_dim, (64, 1, 1));
    assert_eq!(large.block_dim, (256, 1, 1));
    assert!(small.shared_mem_size < large.shared_mem_size, "TileConfig 必须实际改变共享内存大小");
    assert_ne!(small.instructions, large.instructions, "TileConfig 必须实际改变生成代码");
}

// ============================================================
// 3. VectorizePass 测试（真实仿射地址分析）
// ============================================================

#[test]
fn test_vectorize_pass_affine_load_and_store_v4() {
    let mut f = GirFunction::new("vec4_copy".to_string());
    f.params = vec![
        make_param("src", GirDType::F32, true),
        make_param("dst", GirDType::F32, true),
    ];

    // base_in = Param(0) + tid * 16
    f.emit(GirInstruction::ThreadId { dst: 0, dim: ThreadDim::X });
    f.emit(GirInstruction::Mul { dst: 1, src1: GirOperand::Reg(0), src2: GirOperand::Imm(16), dtype: GirDType::I64 });
    f.emit(GirInstruction::Add { dst: 2, src1: GirOperand::Param(0), src2: GirOperand::Reg(1), dtype: GirDType::I64 });
    // 4 consecutive loads interleaved with address adds
    f.emit(GirInstruction::GlobalLoad { dst: 10, addr: GirOperand::Reg(2), dtype: GirDType::F32 });
    f.emit(GirInstruction::Add { dst: 3, src1: GirOperand::Reg(2), src2: GirOperand::Imm(4), dtype: GirDType::I64 });
    f.emit(GirInstruction::GlobalLoad { dst: 11, addr: GirOperand::Reg(3), dtype: GirDType::F32 });
    f.emit(GirInstruction::Add { dst: 4, src1: GirOperand::Reg(2), src2: GirOperand::Imm(8), dtype: GirDType::I64 });
    f.emit(GirInstruction::GlobalLoad { dst: 12, addr: GirOperand::Reg(4), dtype: GirDType::F32 });
    f.emit(GirInstruction::Add { dst: 5, src1: GirOperand::Reg(2), src2: GirOperand::Imm(12), dtype: GirDType::I64 });
    f.emit(GirInstruction::GlobalLoad { dst: 13, addr: GirOperand::Reg(5), dtype: GirDType::F32 });

    // base_out = Param(1) + tid * 16
    f.emit(GirInstruction::Add { dst: 20, src1: GirOperand::Param(1), src2: GirOperand::Reg(1), dtype: GirDType::I64 });
    f.emit(GirInstruction::Add { dst: 21, src1: GirOperand::Reg(20), src2: GirOperand::Imm(4), dtype: GirDType::I64 });
    f.emit(GirInstruction::Add { dst: 22, src1: GirOperand::Reg(20), src2: GirOperand::Imm(8), dtype: GirDType::I64 });
    f.emit(GirInstruction::Add { dst: 23, src1: GirOperand::Reg(20), src2: GirOperand::Imm(12), dtype: GirDType::I64 });
    f.emit(GirInstruction::GlobalStore { addr: GirOperand::Reg(20), src: GirOperand::Reg(10), dtype: GirDType::F32 });
    f.emit(GirInstruction::GlobalStore { addr: GirOperand::Reg(21), src: GirOperand::Reg(11), dtype: GirDType::F32 });
    f.emit(GirInstruction::GlobalStore { addr: GirOperand::Reg(22), src: GirOperand::Reg(12), dtype: GirDType::F32 });
    f.emit(GirInstruction::GlobalStore { addr: GirOperand::Reg(23), src: GirOperand::Reg(13), dtype: GirDType::F32 });
    f.emit(GirInstruction::Return);

    verify_gir_function(&f).expect("pre-vectorize must verify");
    VectorizePass::new().optimize(&mut f);
    verify_gir_function(&f).expect("post-vectorize must verify");

    assert!(
        f.instructions.iter().any(|i| matches!(i, GirInstruction::GlobalLoadV4 { dst_base: 10, .. })),
        "连续 4 个仿射 GlobalLoad 应合并为 GlobalLoadV4"
    );
    assert!(
        f.instructions.iter().any(|i| matches!(i, GirInstruction::GlobalStoreV4 { src_base: 10, .. })),
        "连续 4 个仿射 GlobalStore 应合并为 GlobalStoreV4"
    );
}

#[test]
fn test_vectorize_pass_does_not_merge_strided_loads() {
    let mut f = GirFunction::new("strided".to_string());
    f.params = vec![make_param("src", GirDType::F32, true)];
    f.emit(GirInstruction::Add { dst: 1, src1: GirOperand::Param(0), src2: GirOperand::Imm(0), dtype: GirDType::I64 });
    f.emit(GirInstruction::Add { dst: 2, src1: GirOperand::Param(0), src2: GirOperand::Imm(8), dtype: GirDType::I64 });
    f.emit(GirInstruction::GlobalLoad { dst: 10, addr: GirOperand::Reg(1), dtype: GirDType::F32 });
    f.emit(GirInstruction::GlobalLoad { dst: 11, addr: GirOperand::Reg(2), dtype: GirDType::F32 });
    f.emit(GirInstruction::Return);

    VectorizePass::new().optimize(&mut f);
    verify_gir_function(&f).expect("must verify");
    assert!(!f.instructions.iter().any(|i| matches!(
        i,
        GirInstruction::GlobalLoadV4 { .. } | GirInstruction::GlobalLoadV2 { .. }
    )));
}

// ============================================================
// 4. LoopUnroller & SoftwarePipelinePass 测试
// ============================================================

fn make_structured_sum_loop() -> GirFunction {
    let mut f = GirFunction::new("sum_loop".to_string());
    f.params = vec![
        make_param("in", GirDType::F32, true),
        make_param("out", GirDType::F32, true),
    ];
    f.emit(GirInstruction::Move { dst: 0, src: GirOperand::Imm(0) }); // i = 0
    f.emit(GirInstruction::Move { dst: 1, src: GirOperand::Imm(0) }); // acc = 0.0
    f.emit(GirInstruction::Label { id: 0 });
    f.emit(GirInstruction::Cmp {
        dst: 2, op: CmpOp::Lt, src1: GirOperand::Reg(0), src2: GirOperand::Imm(32), dtype: GirDType::I32,
    });
    f.emit(GirInstruction::BranchIf { cond: GirOperand::Reg(2), then_label: 1, else_label: 2 });
    f.emit(GirInstruction::Label { id: 1 });
    f.emit(GirInstruction::Mul { dst: 3, src1: GirOperand::Reg(0), src2: GirOperand::Imm(4), dtype: GirDType::I64 });
    f.emit(GirInstruction::Add { dst: 4, src1: GirOperand::Param(0), src2: GirOperand::Reg(3), dtype: GirDType::I64 });
    f.emit(GirInstruction::GlobalLoad { dst: 5, addr: GirOperand::Reg(4), dtype: GirDType::F32 });
    f.emit(GirInstruction::Add { dst: 1, src1: GirOperand::Reg(1), src2: GirOperand::Reg(5), dtype: GirDType::F32 });
    f.emit(GirInstruction::Add { dst: 0, src1: GirOperand::Reg(0), src2: GirOperand::Imm(1), dtype: GirDType::I32 });
    f.emit(GirInstruction::Jump { target: 0 });
    f.emit(GirInstruction::Label { id: 2 });
    f.emit(GirInstruction::GlobalStore { addr: GirOperand::Param(1), src: GirOperand::Reg(1), dtype: GirDType::F32 });
    f.emit(GirInstruction::Return);
    f
}

#[test]
fn test_loop_unroller_unique_labels_and_verified() {
    let mut f = make_structured_sum_loop();
    verify_gir_function(&f).expect("pre-unroll must verify");

    LoopUnroller::new(4).unroll(&mut f);
    verify_gir_function(&f).expect("post-unroll must pass verifier (no duplicate labels!)");

    // 展开 4 次后应包含 4 次 GlobalLoad 和 4 次归纳变量更新
    let load_count = f.instructions.iter().filter(|i| matches!(i, GirInstruction::GlobalLoad { .. })).count();
    assert_eq!(load_count, 4, "LoopUnroller(4) 应产生 4 份循环体");
}

#[test]
fn test_software_pipeline_double_buffered_and_verified() {
    let mut f = make_structured_sum_loop();
    verify_gir_function(&f).expect("pre-pipeline must verify");

    SoftwarePipelinePass::new().optimize(&mut f);
    verify_gir_function(&f).expect("post-pipeline must pass verifier");

    // 流水线化后应有 prologue + steady-state 两次 GlobalLoad（且写入不同双缓冲寄存器！）
    let load_dsts: Vec<usize> = f.instructions.iter().filter_map(|i| match i {
        GirInstruction::GlobalLoad { dst, .. } => Some(*dst),
        _ => None,
    }).collect();
    assert_eq!(load_dsts.len(), 2, "软件流水线应包含 prologue 和 steady-state 预取两次加载");
    assert_ne!(load_dsts[0], load_dsts[1], "双缓冲预取必须写入独立的寄存器");
}

// ============================================================
// 5. CSE Pass 测试（边界清理、内存失效、读依赖失效）
// ============================================================

#[test]
fn test_cse_invalidates_on_src_overwrite_and_stores_and_labels() {
    let mut f = GirFunction::new("cse_soundness".to_string());
    f.params = vec![make_param("buf", GirDType::F32, true)];

    // 1. 读依赖失效: r2 = r0 + 1; r0 = 99; r3 = r0 + 1 (r3 绝不可复用 r2!)
    f.emit(GirInstruction::Move { dst: 0, src: GirOperand::Imm(10) });
    f.emit(GirInstruction::Add { dst: 2, src1: GirOperand::Reg(0), src2: GirOperand::Imm(1), dtype: GirDType::I32 });
    f.emit(GirInstruction::Move { dst: 0, src: GirOperand::Imm(99) });
    f.emit(GirInstruction::Add { dst: 3, src1: GirOperand::Reg(0), src2: GirOperand::Imm(1), dtype: GirDType::I32 });

    // 2. 内存写入失效: r4 = load(Param(0)); store(Param(0), ...); r5 = load(Param(0)) (绝不可复用 r4!)
    f.emit(GirInstruction::GlobalLoad { dst: 4, addr: GirOperand::Param(0), dtype: GirDType::F32 });
    f.emit(GirInstruction::GlobalStore { addr: GirOperand::Param(0), src: GirOperand::Imm(0x3F800000), dtype: GirDType::F32 });
    f.emit(GirInstruction::GlobalLoad { dst: 5, addr: GirOperand::Param(0), dtype: GirDType::F32 });

    // 3. 纯冗余应被消除: r6 = r2 + r3; r7 = r2 + r3 (同块无覆写 -> 消除)
    f.emit(GirInstruction::Add { dst: 6, src1: GirOperand::Reg(2), src2: GirOperand::Reg(3), dtype: GirDType::I32 });
    f.emit(GirInstruction::Add { dst: 7, src1: GirOperand::Reg(2), src2: GirOperand::Reg(3), dtype: GirDType::I32 });
    f.emit(GirInstruction::Add { dst: 8, src1: GirOperand::Reg(6), src2: GirOperand::Reg(7), dtype: GirDType::I32 });

    // 4. Label 边界清空表
    f.emit(GirInstruction::Jump { target: 0 });
    f.emit(GirInstruction::Label { id: 0 });
    f.emit(GirInstruction::Add { dst: 9, src1: GirOperand::Reg(2), src2: GirOperand::Reg(3), dtype: GirDType::I32 });
    f.emit(GirInstruction::Add { dst: 10, src1: GirOperand::Reg(8), src2: GirOperand::Reg(9), dtype: GirDType::I32 });
    f.emit(GirInstruction::GlobalStore { addr: GirOperand::Param(0), src: GirOperand::Reg(5), dtype: GirDType::F32 });
    f.emit(GirInstruction::GlobalStore { addr: GirOperand::Param(0), src: GirOperand::Reg(10), dtype: GirDType::I32 });
    f.emit(GirInstruction::Return);

    verify_gir_function(&f).expect("pre-CSE must verify");
    CsePass::new().optimize(&mut f);
    verify_gir_function(&f).expect("post-CSE must verify");

    // 两次 GlobalLoad 之间有 GlobalStore，必须保留 2 次 GlobalLoad
    let gload_count = f.instructions.iter().filter(|i| matches!(i, GirInstruction::GlobalLoad { .. })).count();
    assert_eq!(gload_count, 2, "GlobalStore 后的 GlobalLoad 绝不可被 CSE 消除");

    // r3 = r0 + 1 必须保留（因为 r0 在 r2 之后被覆写为 99）
    assert!(
        f.instructions.iter().any(|i| matches!(i, GirInstruction::Add { dst: 3, .. })),
        "输入操作数被覆写后，后续相同表达式绝不可被 CSE 错误消除"
    );

    // 同基本块内的重复 r7 = r2 + r3 应被消除
    assert!(
        !f.instructions.iter().any(|i| matches!(i, GirInstruction::Add { dst: 7, .. })),
        "同基本块内无覆写的重复 Add 应被 CSE 消除"
    );

    // Label 0 之后的 r9 = r2 + r3 必须保留（Label 边界清空 CSE 表）
    assert!(
        f.instructions.iter().any(|i| matches!(i, GirInstruction::Add { dst: 9, .. })),
        "跨 Label 边界不可复用旧 CSE 表项"
    );
}

// ============================================================
// 6. DCE Pass 测试（循环回边活跃性 + GlobalStoreV4 四源寄存器）
// ============================================================

#[test]
fn test_dce_preserves_loop_carried_updates_and_store_v4_sources() {
    let mut f = make_structured_sum_loop();
    // 添加一条真正的死计算
    f.instructions.insert(2, GirInstruction::Add {
        dst: 99, src1: GirOperand::Reg(0), src2: GirOperand::Imm(42), dtype: GirDType::I32,
    });

    verify_gir_function(&f).expect("pre-DCE must verify");
    DcePass::new().optimize(&mut f);
    verify_gir_function(&f).expect("post-DCE must verify");

    // 死指令 dst=99 应被消除
    assert!(!f.instructions.iter().any(|i| matches!(i, GirInstruction::Add { dst: 99, .. })));
    // 循环归纳变量更新 dst=0 绝不可被删除！
    assert!(
        f.instructions.iter().any(|i| matches!(i, GirInstruction::Add { dst: 0, src1: GirOperand::Reg(0), .. })),
        "DCE 必须通过 CFG 迭代活跃分析保留循环回边前的归纳变量更新"
    );

    // 验证 GlobalStoreV4 的全部 4 个源寄存器 (10, 11, 12, 13) 都保持活跃
    let mut v4f = GirFunction::new("store_v4_live".to_string());
    v4f.params = vec![make_param("out", GirDType::F32, true)];
    v4f.emit(GirInstruction::Move { dst: 10, src: GirOperand::Imm(1) });
    v4f.emit(GirInstruction::Move { dst: 11, src: GirOperand::Imm(2) });
    v4f.emit(GirInstruction::Move { dst: 12, src: GirOperand::Imm(3) });
    v4f.emit(GirInstruction::Move { dst: 13, src: GirOperand::Imm(4) });
    v4f.emit(GirInstruction::Move { dst: 14, src: GirOperand::Imm(5) }); // dead!
    v4f.emit(GirInstruction::GlobalStoreV4 { addr: GirOperand::Param(0), src_base: 10, dtype: GirDType::F32 });
    v4f.emit(GirInstruction::Return);

    DcePass::new().optimize(&mut v4f);
    verify_gir_function(&v4f).expect("post-DCE V4 must verify");
    for r in 10..=13 {
        assert!(
            v4f.instructions.iter().any(|i| matches!(i, GirInstruction::Move { dst, .. } if *dst == r)),
            "GlobalStoreV4 的源寄存器 {} 必须保持活跃", r
        );
    }
    assert!(!v4f.instructions.iter().any(|i| matches!(i, GirInstruction::Move { dst: 14, .. })));
}

// ============================================================
// 7. 全管线每步验证测试
// ============================================================

#[test]
fn test_full_gir_optimization_pipeline_verifies_every_step() {
    let mut prog = GirProgram::new();
    prog.add_kernel(make_structured_sum_loop());
    verify_gir_program(&prog).expect("initial program must verify");

    for k in &mut prog.kernels {
        TileExpander::new(64).expand(k);
        verify_gir_function(k).expect("after TileExpander");

        VectorizePass::new().optimize(k);
        verify_gir_function(k).expect("after VectorizePass");

        LoopUnroller::new(2).unroll(k);
        verify_gir_function(k).expect("after LoopUnroller");

        SoftwarePipelinePass::new().optimize(k);
        verify_gir_function(k).expect("after SoftwarePipelinePass");

        CsePass::new().optimize(k);
        verify_gir_function(k).expect("after CsePass");

        DcePass::new().optimize(k);
        verify_gir_function(k).expect("after DcePass");
    }
    verify_gir_program(&prog).expect("final program must verify");
}

// ============================================================
// 8. Direct Typed MIR -> GIR Lowering 测试
// ============================================================

#[test]
fn test_direct_mir_to_gir_preserves_types_cfg_and_rejects_effects() {
    use karte_hir::types::{FloatKind, IntKind, Type as HirType};
    use karte_mir::{BasicBlockId, BinaryOperator, MirFunction, Statement as MirStmt, TempId, Terminator, UnaryOperator, Value as MirValue};
    use karte_diagnostics::Span;

    let sp = Span::dummy();
    let mut mf = MirFunction::new("typed_kernel".to_string(), vec!["x".to_string(), "out".to_string(), "scale".to_string(), "n".to_string()]);
    mf.param_types = vec![
        HirType::Tensor { dtype: Box::new(HirType::Float(FloatKind::F32)), ndim: 1 },
        HirType::Tensor { dtype: Box::new(HirType::Float(FloatKind::F32)), ndim: 1 },
        HirType::Float(FloatKind::F32),
        HirType::Int(IntKind::I32),
    ];

    let then_bb = mf.new_block();
    let else_bb = mf.new_block();

    // Entry: tid = thread_global_id(); cond = tid < n; branch(cond, then_bb, else_bb)
    {
        let b0 = mf.get_block_mut(BasicBlockId(0)).unwrap();
        b0.add_statement(MirStmt::Call {
            target: Some(MirValue::Temp { id: TempId(0), ty: Some(HirType::Int(IntKind::I32)) }),
            function: MirValue::Function { name: "thread_global_id".to_string(), ty: None },
            args: vec![],
            span: sp,
        });
        b0.add_statement(MirStmt::BinaryOp {
            target: MirValue::Temp { id: TempId(1), ty: Some(HirType::Bool) },
            left: MirValue::Temp { id: TempId(0), ty: Some(HirType::Int(IntKind::I32)) },
            op: BinaryOperator::LessThan,
            right: MirValue::Variable { name: "n".to_string(), ty: Some(HirType::Int(IntKind::I32)) },
            operand_type: None,
            span: sp,
        });
        b0.set_terminator(Terminator::Branch {
            condition: MirValue::Temp { id: TempId(1), ty: Some(HirType::Bool) },
            then_block: then_bb,
            else_block: else_bb,
            span: sp,
        });
    }

    // Then: v = *x; neg = -v; res = neg * scale; *out = res; ret
    {
        let bt = mf.get_block_mut(then_bb).unwrap();
        bt.add_statement(MirStmt::Dereference {
            target: MirValue::Temp { id: TempId(2), ty: Some(HirType::Float(FloatKind::F32)) },
            reference: MirValue::Variable { name: "x".to_string(), ty: None },
            span: sp,
        });
        bt.add_statement(MirStmt::UnaryOp {
            target: MirValue::Temp { id: TempId(3), ty: Some(HirType::Float(FloatKind::F32)) },
            op: UnaryOperator::Minus,
            operand: MirValue::Temp { id: TempId(2), ty: Some(HirType::Float(FloatKind::F32)) },
            span: sp,
        });
        bt.add_statement(MirStmt::BinaryOp {
            target: MirValue::Temp { id: TempId(4), ty: Some(HirType::Float(FloatKind::F32)) },
            left: MirValue::Temp { id: TempId(3), ty: Some(HirType::Float(FloatKind::F32)) },
            op: BinaryOperator::Multiply,
            right: MirValue::Variable { name: "scale".to_string(), ty: Some(HirType::Float(FloatKind::F32)) },
            operand_type: None,
            span: sp,
        });
        bt.add_statement(MirStmt::Store {
            target: MirValue::Variable { name: "out".to_string(), ty: None },
            value: MirValue::Temp { id: TempId(4), ty: Some(HirType::Float(FloatKind::F32)) },
            span: sp,
        });
        bt.set_terminator(Terminator::Return { value: None, span: sp });
    }

    // Else: ret
    {
        let be = mf.get_block_mut(else_bb).unwrap();
        be.set_terminator(Terminator::Return { value: None, span: sp });
    }

    let info = kernel_info_from_mir(&mf, None);
    assert!(info.params[0].is_ptr && info.params[0].dtype == GirDType::F32);
    assert!(info.params[1].is_ptr && info.params[1].dtype == GirDType::F32);
    assert!(!info.params[2].is_ptr && info.params[2].dtype == GirDType::F32);
    assert!(!info.params[3].is_ptr && info.params[3].dtype == GirDType::I32);

    let gf = lower_mir_to_gir(&mf, &info).expect("MIR->GIR lowering must succeed");
    verify_gir_function(&gf).expect("lowered GIR must pass strict verifier");

    assert!(gf.instructions.iter().any(|i| matches!(i, GirInstruction::BlockId { .. })));
    assert!(gf.instructions.iter().any(|i| matches!(i, GirInstruction::BranchIf { .. })));
    assert!(gf.instructions.iter().any(|i| matches!(i, GirInstruction::GlobalLoad { dtype: GirDType::F32, .. })));
    assert!(gf.instructions.iter().any(|i| matches!(i, GirInstruction::Mul { dtype: GirDType::F32, .. })));
    assert!(gf.instructions.iter().any(|i| matches!(i, GirInstruction::GlobalStore { dtype: GirDType::F32, .. })));

    // 确认 MIR 中含代数效应时被直接拒绝
    let mut eff_fn = MirFunction::new("bad_eff".to_string(), vec![]);
    eff_fn.get_block_mut(BasicBlockId(0)).unwrap().add_statement(MirStmt::EffectPerform {
        tag: MirValue::Number { value: 1, ty: None },
        payload: MirValue::Number { value: 0, ty: None },
        target: None,
        span: sp,
    });
    let eff_info = kernel_info_from_mir(&eff_fn, None);
    assert!(lower_mir_to_gir(&eff_fn, &eff_info).is_err(), "GPU kernel with algebraic effect must fail lowering");
}
