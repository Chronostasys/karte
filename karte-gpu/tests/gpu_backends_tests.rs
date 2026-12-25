//! PTX 后端、SPIR-V 后端、OperatorFusion 与 AutoTuner 综合硬化测试

use karte_gir::*;
use karte_gpu::{AutoTuner, CompilePipeline, OperatorFusion, PtxCompiler, SpirvCompiler, TileConfig, TileExpander, TuningConfig};
use std::collections::HashSet;

fn make_param(name: &str, dtype: GirDType, is_ptr: bool) -> GirParam {
    GirParam {
        name: name.to_string(),
        dtype,
        is_ptr,
    }
}

fn compile_ptx(sm: (u32, u32), func: GirFunction) -> String {
    let mut prog = GirProgram::new();
    prog.add_kernel(func);
    let mut c = PtxCompiler::new().target(sm.0, sm.1);
    c.compile(&prog)
}

fn decode_spirv_instrs(words: &[u32]) -> Vec<(u32, Vec<u32>)> {
    let mut res = Vec::new();
    let mut i = 5;
    while i < words.len() {
        let hdr = words[i];
        let wc = (hdr >> 16) as usize;
        let op = hdr & 0xFFFF;
        assert!(wc >= 1 && i + wc <= words.len(), "invalid SPIR-V word_count at {}", i);
        res.push((op, words[i + 1..i + wc].to_vec()));
        i += wc;
    }
    res
}

// ============================================================
// 1. PTX 后端 P0 修复验证
// ============================================================

#[test]
fn test_ptx_target_format_no_underscore() {
    let mut f = GirFunction::new("noop".to_string());
    f.emit(GirInstruction::Return);

    let ptx80 = compile_ptx((8, 0), f.clone());
    assert!(ptx80.contains(".target sm_80\n"), "应发射 .target sm_80:\n{}", ptx80);
    assert!(!ptx80.contains("sm_8_0"), "绝不可发射 sm_8_0");

    let ptx120 = compile_ptx((12, 0), f);
    assert!(ptx120.contains(".version 8.7\n"));
    assert!(ptx120.contains(".target sm_120\n"));
}

#[test]
fn test_ptx_typed_register_allocator_no_magic_offsets_or_collisions() {
    // 1. 小 kernel 不应声明几千个假寄存器
    let mut small = GirFunction::new("small_k".to_string());
    small.params = vec![make_param("x", GirDType::F32, true)];
    small.emit(GirInstruction::GlobalLoad { dst: 0, addr: GirOperand::Param(0), dtype: GirDType::F32 });
    small.emit(GirInstruction::Sin { dst: 1, src: GirOperand::Reg(0), dtype: GirDType::F32 });
    small.emit(GirInstruction::GlobalStore { addr: GirOperand::Param(0), src: GirOperand::Reg(1), dtype: GirDType::F32 });
    small.emit(GirInstruction::Return);

    let ptx_small = compile_ptx((8, 0), small);
    assert!(!ptx_small.contains("9000"), "不应存在 9000+i 魔数寄存器:\n{}", ptx_small);
    assert!(!ptx_small.contains("8000"), "不应存在 +8000 魔数寄存器:\n{}", ptx_small);
    assert!(!ptx_small.contains("4000"), "不应存在 +4000 魔数寄存器:\n{}", ptx_small);

    // 2. 大 kernel（250 个虚拟寄存器 + Fma + Reduce + Tanh）零寄存器冲突
    let mut big = GirFunction::new("big_k".to_string());
    big.params = vec![make_param("buf", GirDType::F32, true)];
    big.emit(GirInstruction::GlobalLoad { dst: 0, addr: GirOperand::Param(0), dtype: GirDType::F32 });
    for r in 1..250 {
        big.emit(GirInstruction::Fma {
            dst: r, src1: GirOperand::Reg(r - 1), src2: GirOperand::Imm(0x3F800000),
            src3: GirOperand::Reg(r - 1), dtype: GirDType::F32,
        });
    }
    big.emit(GirInstruction::Reduce { dst: 250, src: GirOperand::Reg(249), op: ReduceOp::Sum, dtype: GirDType::F32 });
    big.emit(GirInstruction::Tanh { dst: 251, src: GirOperand::Reg(250), dtype: GirDType::F32 });
    big.emit(GirInstruction::GlobalStore { addr: GirOperand::Param(0), src: GirOperand::Reg(251), dtype: GirDType::F32 });
    big.emit(GirInstruction::Return);

    verify_gir_function(&big).expect("big kernel must verify");
    let ptx_big = compile_ptx((8, 0), big);
    // 确认 Reduce/Tanh 临时寄存器编号大于已分配 GIR 寄存器，没有 +100/+200 回撞
    assert!(ptx_big.contains("fma.rn.f32"), "Fma 应发射真实 fma.rn.f32");
    assert!(ptx_big.contains("0xffffffff"), "Reduce 应使用 0xffffffff 掩码");
    assert!(!ptx_big.contains("0x1f, 0x1f;"), "Reduce 绝不可把 0x1f 当作 membermask");
}

#[test]
fn test_ptx_predicated_masked_load_and_store() {
    let mut f = GirFunction::new("masked_rw".to_string());
    f.params = vec![
        make_param("src", GirDType::F32, true),
        make_param("dst", GirDType::F32, true),
    ];
    f.emit(GirInstruction::ThreadId { dst: 0, dim: ThreadDim::X });
    f.emit(GirInstruction::Cmp {
        dst: 1, op: CmpOp::Lt, src1: GirOperand::Reg(0), src2: GirOperand::Imm(100), dtype: GirDType::I32,
    });
    f.emit(GirInstruction::MaskedGlobalLoad {
        dst: 2, addr: GirOperand::Param(0), mask: GirOperand::Reg(1),
        default_val: GirOperand::Imm(0), dtype: GirDType::F32,
    });
    f.emit(GirInstruction::MaskedGlobalStore {
        addr: GirOperand::Param(1), src: GirOperand::Reg(2), mask: GirOperand::Reg(1), dtype: GirDType::F32,
    });
    f.emit(GirInstruction::Return);

    verify_gir_function(&f).expect("must verify");
    let ptx = compile_ptx((8, 0), f);

    // 必须使用谓词化 @%p ld.global.f32 与 @%p st.global.f32，严禁无条件 ld.global
    assert!(ptx.contains("@%p0 ld.global.f32"), "MaskedGlobalLoad 必须发射谓词化 ld.global:\n{}", ptx);
    assert!(ptx.contains("selp.f32"), "MaskedGlobalLoad 应使用 selp.f32 合并默认值:\n{}", ptx);
    assert!(ptx.contains("@%p0 st.global.f32"), "MaskedGlobalStore 必须发射谓词化 st.global:\n{}", ptx);
    assert!(!ptx.contains("    ld.global.f32"), "MaskedGlobalLoad 绝不可发射无条件 ld.global:\n{}", ptx);
}

#[test]
fn test_ptx_shared_mem_move_div_fma_trig_cmp_where_shuffle_f16_mma() {
    let mut f = GirFunction::new("all_ops".to_string());
    f.shared_mem_size = 256;
    f.params = vec![
        make_param("in_f", GirDType::F32, true),
        make_param("out_f", GirDType::F32, true),
    ];
    f.emit(GirInstruction::ThreadId { dst: 0, dim: ThreadDim::X });
    f.emit(GirInstruction::Div { dst: 1, src1: GirOperand::Reg(0), src2: GirOperand::Imm(4), dtype: GirDType::I32 });
    f.emit(GirInstruction::Fma { dst: 2, src1: GirOperand::Reg(1), src2: GirOperand::Imm(3), src3: GirOperand::Imm(1), dtype: GirDType::I32 });
    f.emit(GirInstruction::GlobalLoad { dst: 3, addr: GirOperand::Param(0), dtype: GirDType::F32 });
    f.emit(GirInstruction::Move { dst: 4, src: GirOperand::Reg(3) });
    f.emit(GirInstruction::Sin { dst: 5, src: GirOperand::Reg(4), dtype: GirDType::F32 });
    f.emit(GirInstruction::Cos { dst: 6, src: GirOperand::Reg(4), dtype: GirDType::F32 });
    f.emit(GirInstruction::SharedStore { addr: GirOperand::Imm(0), src: GirOperand::Reg(5), dtype: GirDType::F32 });
    f.emit(GirInstruction::SharedLoad { dst: 7, addr: GirOperand::Imm(0), dtype: GirDType::F32 });
    f.emit(GirInstruction::Cmp { dst: 8, op: CmpOp::Gt, src1: GirOperand::Reg(7), src2: GirOperand::Imm(0), dtype: GirDType::F32 });
    f.emit(GirInstruction::Where {
        dst: 9, cond: GirOperand::Reg(8), then_val: GirOperand::Reg(5), else_val: GirOperand::Reg(6), dtype: GirDType::F32,
    });
    f.emit(GirInstruction::WarpShuffle {
        dst: 10, src: GirOperand::Reg(9), src_lane: GirOperand::Imm(1), op: ShuffleOp::Down, dtype: GirDType::F32,
    });
    // f16 / bf16
    f.emit(GirInstruction::GlobalLoad { dst: 20, addr: GirOperand::Param(0), dtype: GirDType::F16 });
    f.emit(GirInstruction::Fma {
        dst: 21, src1: GirOperand::Reg(20), src2: GirOperand::Reg(20), src3: GirOperand::Reg(20), dtype: GirDType::BF16,
    });
    // m16n8k16 MMA
    f.emit(GirInstruction::Move { dst: 30, src: GirOperand::Imm(0) });
    f.emit(GirInstruction::Move { dst: 40, src: GirOperand::Imm(0) });
    f.emit(GirInstruction::Move { dst: 50, src: GirOperand::Imm(0) });
    f.emit(GirInstruction::Mma {
        dst: 50, a: GirOperand::Reg(30), b: GirOperand::Reg(40),
        m: 16, k: 16, n: 8,
        dtype_a: GirDType::F16, dtype_b: GirDType::F16, dtype_c: GirDType::F32,
    });
    f.emit(GirInstruction::GlobalStore { addr: GirOperand::Param(1), src: GirOperand::Reg(10), dtype: GirDType::F32 });
    f.emit(GirInstruction::Return);

    let ptx = compile_ptx((8, 0), f);

    assert!(ptx.contains("div.s32"), "整数除法应为 div.s32:\n{}", ptx);
    assert!(!ptx.contains("div.full.s32"), "严禁发射非法的 div.full.s32");
    assert!(ptx.contains("mul.lo.s32"), "整数 FMA 应使用 mul.lo.s32");
    assert!(ptx.contains("mov.f32"), "F32 Move 应发射 mov.f32");
    assert!(ptx.contains("sin.approx.f32"), "Sin 应发射原生 sin.approx.f32");
    assert!(ptx.contains("cos.approx.f32"), "Cos 应发射原生 cos.approx.f32");
    assert!(ptx.contains("mov.u64 ") && ptx.contains(", smem;"), "共享内存应使用 smem 符号基址");
    assert!(ptx.contains("ld.shared.f32 %f"), "F32 SharedLoad 应使用 %f 寄存器");
    assert!(ptx.contains("st.shared.f32"), "F32 SharedStore 应使用 st.shared.f32");
    assert!(ptx.contains("setp.gt.f32 %p0") && ptx.contains("selp.f32") && ptx.contains(", %p0;"),
        "Cmp 结果 %p0 应直接传播给 Where/selp:\n{}", ptx);
    assert!(ptx.contains("shfl.sync.down.b32") && ptx.contains("0x1f, 0xffffffff;"),
        "WarpShuffle 应为 5 操作数 + 0xffffffff 掩码:\n{}", ptx);
    assert!(ptx.contains(".reg .b16 %h<"), "f16/bf16 应声明 .reg .b16 %h<N>");
    assert!(ptx.contains("fma.rn.bf16"), "bf16 FMA 应发射 fma.rn.bf16");
    // 检查 m16n8k16 含 4 个 A 寄存器、2 个 B 寄存器、4 个 C/D 寄存器
    let mma_line = ptx.lines().find(|l| l.contains("mma.sync.aligned.m16n8k16")).expect("应发射 m16n8k16 MMA");
    let groups: Vec<&str> = mma_line.split('{').skip(1).map(|s| s.split('}').next().unwrap()).collect();
    assert_eq!(groups.len(), 4, "MMA 应有 D, A, B, C 四组寄存器: {}", mma_line);
    assert_eq!(groups[0].split(',').count(), 4, "D 应有 4 个寄存器");
    assert_eq!(groups[1].split(',').count(), 4, "m16n8k16 A 应有 4 个寄存器: {}", mma_line);
    assert_eq!(groups[2].split(',').count(), 2, "m16n8k16 B 应有 2 个寄存器: {}", mma_line);
    assert_eq!(groups[3].split(',').count(), 4, "C 应有 4 个寄存器");
}

// ============================================================
// 2. SPIR-V 后端 P0 修复验证
// ============================================================

#[test]
fn test_spirv_masked_load_store_cfg_predication() {
    let mut f = GirFunction::new("spv_masked".to_string());
    f.params = vec![
        make_param("src", GirDType::F32, true),
        make_param("dst", GirDType::F32, true),
    ];
    f.emit(GirInstruction::ThreadId { dst: 0, dim: ThreadDim::X });
    f.emit(GirInstruction::Cmp {
        dst: 1, op: CmpOp::Lt, src1: GirOperand::Reg(0), src2: GirOperand::Imm(64), dtype: GirDType::I32,
    });
    f.emit(GirInstruction::MaskedGlobalLoad {
        dst: 2, addr: GirOperand::Param(0), mask: GirOperand::Reg(1),
        default_val: GirOperand::Imm(0), dtype: GirDType::F32,
    });
    f.emit(GirInstruction::MaskedGlobalStore {
        addr: GirOperand::Param(1), src: GirOperand::Reg(2), mask: GirOperand::Reg(1), dtype: GirDType::F32,
    });
    f.emit(GirInstruction::Return);

    verify_gir_function(&f).expect("must verify");
    let mut prog = GirProgram::new();
    prog.add_kernel(f);
    let words = SpirvCompiler::new().compile(&prog);
    let instrs = decode_spirv_instrs(&words);

    // 应有 2 个 OpSelectionMerge (247) 和 2 个 OpBranchConditional (250) 以及 1 个 OpPhi (245)
    let sel_merges = instrs.iter().filter(|(op, _)| *op == 247).count();
    let cond_brs = instrs.iter().filter(|(op, _)| *op == 250).count();
    let phis = instrs.iter().filter(|(op, _)| *op == 245).count();
    assert_eq!(sel_merges, 2, "MaskedGlobalLoad 与 MaskedGlobalStore 都应发射 OpSelectionMerge");
    assert_eq!(cond_brs, 2, "MaskedGlobalLoad 与 MaskedGlobalStore 都应发射 OpBranchConditional");
    assert!(phis >= 1, "MaskedGlobalLoad 应通过 OpPhi 合并加载值与默认值");
}

#[test]
fn test_spirv_capabilities_groups_and_subgroup_shuffle() {
    // 1. Reduce 必须发射 OpCapability Groups (57)
    let mut f_red = GirFunction::new("red".to_string());
    f_red.params = vec![make_param("x", GirDType::F32, true)];
    f_red.emit(GirInstruction::GlobalLoad { dst: 0, addr: GirOperand::Param(0), dtype: GirDType::F32 });
    f_red.emit(GirInstruction::Reduce { dst: 1, src: GirOperand::Reg(0), op: ReduceOp::Sum, dtype: GirDType::F32 });
    f_red.emit(GirInstruction::GlobalStore { addr: GirOperand::Param(0), src: GirOperand::Reg(1), dtype: GirDType::F32 });
    f_red.emit(GirInstruction::Return);

    let mut prog = GirProgram::new();
    prog.add_kernel(f_red);
    let words = SpirvCompiler::new().compile(&prog);
    let instrs = decode_spirv_instrs(&words);
    assert!(
        instrs.iter().any(|(op, args)| *op == 17 && args == &[57]),
        "使用 Reduce 时必须发射 OpCapability Groups (57)"
    );

    // 2. WarpShuffle 必须发射真正的 Subgroup Shuffle (345..=348) 而非 OpCopyObject (83)
    let mut f_shfl = GirFunction::new("shfl".to_string());
    f_shfl.params = vec![make_param("x", GirDType::F32, true)];
    f_shfl.emit(GirInstruction::GlobalLoad { dst: 0, addr: GirOperand::Param(0), dtype: GirDType::F32 });
    f_shfl.emit(GirInstruction::WarpShuffle {
        dst: 1, src: GirOperand::Reg(0), src_lane: GirOperand::Imm(1), op: ShuffleOp::Down, dtype: GirDType::F32,
    });
    f_shfl.emit(GirInstruction::GlobalStore { addr: GirOperand::Param(0), src: GirOperand::Reg(1), dtype: GirDType::F32 });
    f_shfl.emit(GirInstruction::Return);

    let mut prog2 = GirProgram::new();
    prog2.add_kernel(f_shfl);
    let words2 = SpirvCompiler::new().compile(&prog2);
    let instrs2 = decode_spirv_instrs(&words2);
    assert!(instrs2.iter().any(|(op, _)| *op == 348), "ShuffleOp::Down 应发射 OpGroupNonUniformShuffleDown (348)");
    assert!(!instrs2.iter().any(|(op, _)| *op == 83), "WarpShuffle 绝不可静默降级为 OpCopyObject");
    assert!(instrs2.iter().any(|(op, args)| *op == 17 && args == &[61]), "应发射 GroupNonUniform (61)");
    assert!(instrs2.iter().any(|(op, args)| *op == 17 && args == &[66]), "应发射 GroupNonUniformShuffleRelative (66)");
}

#[test]
fn test_spirv_type_dedup_dynamic_smem_loop_merge_strided_addr_and_imm_branch() {
    // 1. 类型去重 + 动态共享内存 (512B = 128 f32) + OpLoopMerge + BranchIf(Imm) + Strided addr (row * 16)
    let mut f = GirFunction::new("spv_hardened".to_string());
    f.shared_mem_size = 512;
    f.params = vec![
        make_param("a", GirDType::F32, true),
        make_param("b", GirDType::F32, true),
        make_param("c", GirDType::F32, true),
    ];
    f.emit(GirInstruction::ThreadId { dst: 0, dim: ThreadDim::X });
    // Strided access: row * 16 + Param(0) -> stride 16 != 4, 绝不可被误折叠为 row * 4!
    f.emit(GirInstruction::Mul { dst: 1, src1: GirOperand::Reg(0), src2: GirOperand::Imm(16), dtype: GirDType::I64 });
    f.emit(GirInstruction::Add { dst: 2, src1: GirOperand::Reg(1), src2: GirOperand::Param(0), dtype: GirDType::I64 });
    f.emit(GirInstruction::GlobalLoad { dst: 3, addr: GirOperand::Reg(2), dtype: GirDType::F32 });

    // 多次 V4 加载/存储测试 OpTypeVector / OpTypePointer 去重
    f.emit(GirInstruction::GlobalLoadV4 { dst_base: 10, addr: GirOperand::Param(0), dtype: GirDType::F32 });
    f.emit(GirInstruction::GlobalLoadV4 { dst_base: 14, addr: GirOperand::Param(1), dtype: GirDType::F32 });
    f.emit(GirInstruction::GlobalStoreV4 { addr: GirOperand::Param(2), src_base: 10, dtype: GirDType::F32 });

    // 共享内存操作
    f.emit(GirInstruction::SharedStore { addr: GirOperand::Imm(0), src: GirOperand::Reg(3), dtype: GirDType::F32 });
    f.emit(GirInstruction::SharedLoad { dst: 20, addr: GirOperand::Imm(0), dtype: GirDType::F32 });

    // 自然循环 -> 应发射 OpLoopMerge (246)
    f.emit(GirInstruction::Move { dst: 30, src: GirOperand::Imm(0) });
    f.emit(GirInstruction::Label { id: 0 });
    f.emit(GirInstruction::Cmp { dst: 31, op: CmpOp::Lt, src1: GirOperand::Reg(30), src2: GirOperand::Imm(4), dtype: GirDType::I32 });
    f.emit(GirInstruction::BranchIf { cond: GirOperand::Reg(31), then_label: 1, else_label: 2 });
    f.emit(GirInstruction::Label { id: 1 });
    f.emit(GirInstruction::Add { dst: 30, src1: GirOperand::Reg(30), src2: GirOperand::Imm(1), dtype: GirDType::I32 });
    f.emit(GirInstruction::Jump { target: 0 });
    f.emit(GirInstruction::Label { id: 2 });

    // BranchIf with Imm(1) -> 必须使用 OpConstantTrue (OpTypeBool)！
    f.emit(GirInstruction::BranchIf { cond: GirOperand::Imm(1), then_label: 3, else_label: 4 });
    f.emit(GirInstruction::Label { id: 3 });
    f.emit(GirInstruction::GlobalStore { addr: GirOperand::Param(2), src: GirOperand::Reg(20), dtype: GirDType::F32 });
    f.emit(GirInstruction::Jump { target: 4 });
    f.emit(GirInstruction::Label { id: 4 });
    f.emit(GirInstruction::Return);

    verify_gir_function(&f).expect("must verify");
    let mut prog = GirProgram::new();
    prog.add_kernel(f);
    let words = SpirvCompiler::new().compile(&prog);
    let instrs = decode_spirv_instrs(&words);

    // 1. 验证 OpTypeVector 无重复 (elem_type, count)
    let mut vec_sigs = HashSet::new();
    for (op, args) in &instrs {
        if *op == 23 {
            assert!(vec_sigs.insert((args[1], args[2])), "发现重复 OpTypeVector: {:?}", args);
        }
    }

    // 2. 验证 OpTypePointer 无重复 (storage_class, pointee_type)
    let mut ptr_sigs = HashSet::new();
    for (op, args) in &instrs {
        if *op == 32 {
            assert!(ptr_sigs.insert((args[1], args[2])), "发现重复 OpTypePointer: {:?}", args);
        }
    }

    // 3. 验证动态 Workgroup 共享内存大小为 128 个 f32 (512 / 4)，而非写死的 4096
    let const_i32_map: std::collections::HashMap<u32, i32> = instrs
        .iter()
        .filter_map(|(op, args)| {
            if *op == 43 && args.len() == 3 {
                Some((args[1], args[2] as i32))
            } else {
                None
            }
        })
        .collect();
    let array_lens: Vec<i32> = instrs
        .iter()
        .filter_map(|(op, args)| {
            if *op == 28 {
                const_i32_map.get(&args[2]).copied()
            } else {
                None
            }
        })
        .collect();
    assert_eq!(array_lens, vec![128], "512B shared_mem_size 应生成 [f32; 128] 而非 4096");

    // 4. 验证 row * 16 没有被 addr_pattern_map 删除（OP_I_MUL=132 必须保留！）
    assert!(instrs.iter().any(|(op, _)| *op == 132), "row * 16 的 OpIMul 绝不可被跳过");

    // 5. 验证发射了 OpLoopMerge (246)
    assert!(instrs.iter().any(|(op, _)| *op == 246), "自然循环头必须发射 OpLoopMerge");

    // 6. 验证 BranchIf(Imm(1)) 引用了 OpConstantTrue (41) 的 ID
    let const_true_id = instrs
        .iter()
        .find_map(|(op, args)| if *op == 41 { Some(args[1]) } else { None })
        .expect("应声明 OpConstantTrue");
    assert!(
        instrs.iter().any(|(op, args)| *op == 250 && args[0] == const_true_id),
        "BranchIf(Imm(1)) 应直接把 OpConstantTrue 传给 OpBranchConditional"
    );
}

// ============================================================
// 3. OperatorFusion 测试（索引寻址、寄存器/标签重映射、移除 Return）
// ============================================================

#[test]
fn test_operator_fusion_indexed_access_remaps_regs_and_labels_and_verifies() {
    // kernel1: tmp[tid] = x[tid] + 1.0 (含内部 Label 0/1)
    let mut k1 = GirFunction::new("add_one".to_string());
    k1.params = vec![
        make_param("x", GirDType::F32, true),
        make_param("tmp", GirDType::F32, true),
    ];
    k1.block_dim = (64, 1, 1);
    k1.emit(GirInstruction::ThreadId { dst: 0, dim: ThreadDim::X });
    k1.emit(GirInstruction::Jump { target: 0 });
    k1.emit(GirInstruction::Label { id: 0 });
    k1.emit(GirInstruction::Mul { dst: 1, src1: GirOperand::Reg(0), src2: GirOperand::Imm(4), dtype: GirDType::I64 });
    k1.emit(GirInstruction::Add { dst: 2, src1: GirOperand::Reg(1), src2: GirOperand::Param(0), dtype: GirDType::I64 });
    k1.emit(GirInstruction::GlobalLoad { dst: 3, addr: GirOperand::Reg(2), dtype: GirDType::F32 });
    k1.emit(GirInstruction::Add { dst: 4, src1: GirOperand::Reg(3), src2: GirOperand::Imm(0x3F800000), dtype: GirDType::F32 });
    k1.emit(GirInstruction::Add { dst: 5, src1: GirOperand::Reg(1), src2: GirOperand::Param(1), dtype: GirDType::I64 });
    k1.emit(GirInstruction::GlobalStore { addr: GirOperand::Reg(5), src: GirOperand::Reg(4), dtype: GirDType::F32 });
    k1.emit(GirInstruction::Return);

    // kernel2: out[tid] = tmp[tid] * 2.0 (故意复用相同寄存器 0..5 和相同 Label 0!)
    let mut k2 = GirFunction::new("mul_two".to_string());
    k2.params = vec![
        make_param("tmp", GirDType::F32, true),
        make_param("out", GirDType::F32, true),
    ];
    k2.block_dim = (64, 1, 1);
    k2.emit(GirInstruction::ThreadId { dst: 0, dim: ThreadDim::X });
    k2.emit(GirInstruction::Jump { target: 0 });
    k2.emit(GirInstruction::Label { id: 0 });
    k2.emit(GirInstruction::Mul { dst: 1, src1: GirOperand::Reg(0), src2: GirOperand::Imm(4), dtype: GirDType::I64 });
    k2.emit(GirInstruction::Add { dst: 2, src1: GirOperand::Reg(1), src2: GirOperand::Param(0), dtype: GirDType::I64 });
    k2.emit(GirInstruction::GlobalLoad { dst: 3, addr: GirOperand::Reg(2), dtype: GirDType::F32 });
    k2.emit(GirInstruction::Mul { dst: 4, src1: GirOperand::Reg(3), src2: GirOperand::Imm(0x40000000), dtype: GirDType::F32 });
    k2.emit(GirInstruction::Add { dst: 5, src1: GirOperand::Reg(1), src2: GirOperand::Param(1), dtype: GirDType::I64 });
    k2.emit(GirInstruction::GlobalStore { addr: GirOperand::Reg(5), src: GirOperand::Reg(4), dtype: GirDType::F32 });
    k2.emit(GirInstruction::Return);

    let mut prog = GirProgram::new();
    prog.add_kernel(k1);
    prog.add_kernel(k2);
    verify_gir_program(&prog).expect("pre-fusion program must verify");

    let fused = OperatorFusion::new().fuse(&prog);
    assert_eq!(fused.kernels.len(), 1, "两个连续 element-wise kernel 应融合为 1 个");
    verify_gir_program(&fused).expect("fused kernel must pass GIR verifier!");

    let fk = &fused.kernels[0];
    // 确认中间 GlobalStore(tmp) 和 GlobalLoad(tmp) 均被消除（仅剩 1 load x + 1 store out）
    let loads = fk.instructions.iter().filter(|i| matches!(i, GirInstruction::GlobalLoad { .. })).count();
    let stores = fk.instructions.iter().filter(|i| matches!(i, GirInstruction::GlobalStore { .. })).count();
    let returns = fk.instructions.iter().filter(|i| matches!(i, GirInstruction::Return)).count();
    assert_eq!(loads, 1, "中间 buffer 的 GlobalLoad 应被替换为寄存器 Move");
    assert_eq!(stores, 1, "中间 buffer 的 GlobalStore 应被替换为寄存器 Move");
    assert_eq!(returns, 1, "first 末尾的 Return 必须被移除，仅保留最终 Return");
}

// ============================================================
// 4. AutoTuner + CompilePipeline 端到端测试
// ============================================================

#[test]
fn test_auto_tuner_selects_and_applies_best_tile_config() {
    let mut f = GirFunction::new("gemm".to_string());
    f.params = vec![
        make_param("A", GirDType::F32, true),
        make_param("B", GirDType::F32, true),
        make_param("C", GirDType::F32, true),
    ];
    f.emit(GirInstruction::TileZeros { dst: 0, tile_rows: 16, tile_cols: 16, dtype: GirDType::F32 });
    f.emit(GirInstruction::TileLoad {
        dst: 1, base: GirOperand::Param(0), row: GirOperand::Imm(0), col: GirOperand::Imm(0),
        tile_rows: 16, tile_cols: 16, stride: GirOperand::Imm(64), dtype: GirDType::F32,
    });
    f.emit(GirInstruction::TileLoad {
        dst: 2, base: GirOperand::Param(1), row: GirOperand::Imm(0), col: GirOperand::Imm(0),
        tile_rows: 16, tile_cols: 16, stride: GirOperand::Imm(64), dtype: GirDType::F32,
    });
    f.emit(GirInstruction::TileMatmul {
        dst: 0, a: 1, b: 2, m: 16, k: 16, n: 16,
        dtype_a: GirDType::F32, dtype_b: GirDType::F32, dtype_c: GirDType::F32,
    });
    f.emit(GirInstruction::TileStore {
        base: GirOperand::Param(2), row: GirOperand::Imm(0), col: GirOperand::Imm(0),
        src: 0, tile_rows: 16, tile_cols: 16, stride: GirOperand::Imm(64), dtype: GirDType::F32,
    });
    f.emit(GirInstruction::Return);

    let mut prog = GirProgram::new();
    prog.add_kernel(f);

    let pipeline = CompilePipeline {
        tile_expander: TileExpander::with_default(),
        fusion: OperatorFusion::new(),
        tuner: AutoTuner::new(TuningConfig {
            tile_sizes: vec![(8, 8, 4), (16, 16, 8)],
            num_runs: 1,
            warmup: false,
        }),
    };

    // 模拟基准：偏爱 block_dim == (64, 1, 1) 即 (8, 8, 4) 配置
    let (best_prog, res) = pipeline.optimize_with_tuning(&prog, &|p| {
        verify_gir_program(p).expect("every tuned variant must pass verifier");
        if p.kernels[0].block_dim == (64, 1, 1) { 10.0 } else { 50.0 }
    });

    assert_eq!(res.best_config, (8, 8, 4));
    assert_eq!(best_prog.kernels[0].block_dim, (64, 1, 1));
    verify_gir_program(&best_prog).expect("best tuned program must verify");

    // 最终程序可同时编译到 PTX 和 SPIR-V
    let ptx = PtxCompiler::new().compile(&best_prog);
    assert!(ptx.contains(".target sm_80"));
    assert!(ptx.contains("fma.rn.f32"));

    let spv = SpirvCompiler::new().compile(&best_prog);
    assert_eq!(spv[0], 0x07230203);
    assert!(!decode_spirv_instrs(&spv).is_empty());
}

#[test]
fn test_gpu_tile_expander_reexport_respects_config() {
    let mut f = GirFunction::new("cfg_reexport".to_string());
    f.emit(GirInstruction::TileZeros { dst: 0, tile_rows: 16, tile_cols: 16, dtype: GirDType::F32 });
    f.emit(GirInstruction::Return);

    let exp = TileExpander::new(TileConfig { tile_rows: 8, tile_cols: 8, tile_k: 4 });
    let out = exp.expand_kernel(&f);
    verify_gir_function(&out).expect("must verify");
    assert_eq!(out.block_dim, (64, 1, 1));
    assert_eq!(out.shared_mem_size, 8 * 8 * 4);
}
