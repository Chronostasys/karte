use karte_common::calling_convention::CallingConvention;
use karte_diagnostics::Span;
use karte_lir::pass::analysis::ControlFlowAnalysis;
use karte_lir::pass::copy_propagation::{CopyPropagation, StoreLoadForwarding};
use karte_lir::pass::memory_optimization::MemoryOptimizationPass;
use karte_lir::pass::phi_elimination::PhiEliminationPass;
use karte_lir::pass::register_allocation::{
    LinearScanAllocator, LinearScanOptions, LinearScanRegisterAllocation, RegisterLifetime,
    RegisterType,
};
use karte_lir::pass::stack_frame_layout::StackFrameLayoutPass;
use karte_lir::pass::{
    AnalysisManager, AnalysisPass, ConstantFolding, DeadCodeElimination, FunctionPass,
    PassRegistry, PeepholeOptimizer, SsaDeadCodeElimination,
};
use karte_lir::{
    verify_lir_function, verify_lir_program, AllocationType, Instruction, LabelId, LirFunction,
    LirProgram, LirVerifyError, Operand, OptimizationLevel, OptimizationPipeline, Register,
    StackSlotKind, VerifyStage,
};
use std::collections::{HashMap, HashSet};
use std::time::Instant;

fn make_sample_program() -> LirProgram {
    // 构造一个包含分支、循环、死代码、安全除法及跨函数调用的多函数 LIR 程序
    let mut prog = LirProgram::new();

    // helper(x): return x + 1
    let mut helper = LirFunction::new_with_params("helper".to_string(), 1);
    let helper_entry = LabelId(100);
    let p0 = helper.parameter_registers[0];
    let r_res = helper.new_register();
    let r_dead = helper.new_register();
    helper.instructions = vec![
        Instruction::Label {
            id: helper_entry,
            span: Span::dummy(),
        },
        // 死纯算术：应在 SSA DCE 中消除
        Instruction::Add {
            dst: r_dead,
            src1: Operand::Register { id: p0 },
            src2: Operand::Immediate { value: 999 },
            span: Span::dummy(),
        },
        Instruction::Add {
            dst: r_res,
            src1: Operand::Register { id: p0 },
            src2: Operand::Immediate { value: 1 },
            span: Span::dummy(),
        },
        Instruction::Return {
            value: Some(r_res),
            span: Span::dummy(),
        },
    ];

    // main(): 循环累加 + 分支 + 调用 helper
    let mut main_fn = LirFunction::new("main".to_string());
    let l_entry = LabelId(200);
    let l_loop = LabelId(201);
    let l_exit = LabelId(202);
    let r_i = main_fn.new_register();
    let r_sum = main_fn.new_register();
    let r_call = main_fn.new_register();
    main_fn.instructions = vec![
        Instruction::Label {
            id: l_entry,
            span: Span::dummy(),
        },
        Instruction::Move {
            dst: r_i,
            src: Operand::Immediate { value: 0 },
            span: Span::dummy(),
        },
        Instruction::Move {
            dst: r_sum,
            src: Operand::Immediate { value: 0 },
            span: Span::dummy(),
        },
        Instruction::Jump {
            target: l_loop,
            span: Span::dummy(),
        },
        Instruction::Label {
            id: l_loop,
            span: Span::dummy(),
        },
        Instruction::Compare {
            src1: Operand::Register { id: r_i },
            src2: Operand::Immediate { value: 5 },
            span: Span::dummy(),
        },
        Instruction::JumpGreaterEqual {
            target: l_exit,
            span: Span::dummy(),
        },
        Instruction::Add {
            dst: r_sum,
            src1: Operand::Register { id: r_sum },
            src2: Operand::Register { id: r_i },
            span: Span::dummy(),
        },
        Instruction::Add {
            dst: r_i,
            src1: Operand::Register { id: r_i },
            src2: Operand::Immediate { value: 1 },
            span: Span::dummy(),
        },
        Instruction::Jump {
            target: l_loop,
            span: Span::dummy(),
        },
        Instruction::Label {
            id: l_exit,
            span: Span::dummy(),
        },
        Instruction::Call {
            target: helper_entry,
            args: vec![],
            arg_operands: vec![Operand::Register { id: r_sum }],
            result: Some(r_call),
            span: Span::dummy(),
        },
        Instruction::Return {
            value: Some(r_call),
            span: Span::dummy(),
        },
    ];

    prog.add_function(helper);
    prog.add_function(main_fn);
    prog.set_main("main".to_string());
    prog
}

// ============================================================================
// 1. LirVerifier Tests
// ============================================================================

#[test]
fn test_verifier_catches_undefined_jump_target() {
    let mut f = LirFunction::new("bad_jump".to_string());
    f.instructions = vec![
        Instruction::Label {
            id: LabelId(1),
            span: Span::dummy(),
        },
        Instruction::Jump {
            target: LabelId(999),
            span: Span::dummy(),
        },
        Instruction::JumpEqual {
            target: LabelId(888),
            span: Span::dummy(),
        },
    ];

    let errs = verify_lir_function(&f, VerifyStage::PreSsa).unwrap_err();
    assert_eq!(errs.len(), 2);
    assert!(matches!(
        errs[0],
        LirVerifyError::UndefinedJumpTarget {
            target: LabelId(999),
            instruction_index: 1,
            ..
        }
    ));
    assert!(matches!(
        errs[1],
        LirVerifyError::UndefinedJumpTarget {
            target: LabelId(888),
            instruction_index: 2,
            ..
        }
    ));
}

#[test]
fn test_verifier_catches_duplicate_label() {
    let mut f = LirFunction::new("dup_label".to_string());
    f.instructions = vec![
        Instruction::Label {
            id: LabelId(7),
            span: Span::dummy(),
        },
        Instruction::Nop {
            span: Span::dummy(),
        },
        Instruction::Label {
            id: LabelId(7),
            span: Span::dummy(),
        },
    ];

    let errs = verify_lir_function(&f, VerifyStage::PreSsa).unwrap_err();
    assert_eq!(errs.len(), 1);
    assert!(matches!(
        errs[0],
        LirVerifyError::DuplicateLabel {
            label: LabelId(7),
            first_index: 0,
            duplicate_index: 2,
            ..
        }
    ));
}

#[test]
fn test_verifier_phi_checks_across_stages() {
    // 1. 合法的 SSA Phi 应该通过 VerifyStage::Ssa，但在 PostPhiElimination 失败
    let mut valid_ssa = LirFunction::new("valid_ssa".to_string());
    valid_ssa.instructions = vec![
        Instruction::Label {
            id: LabelId(1),
            span: Span::dummy(),
        },
        Instruction::Jump {
            target: LabelId(2),
            span: Span::dummy(),
        },
        Instruction::Label {
            id: LabelId(2),
            span: Span::dummy(),
        },
        Instruction::Phi {
            dst: Register::Virtual(10),
            incoming: vec![(LabelId(1), Operand::Immediate { value: 42 })],
            span: Span::dummy(),
        },
        Instruction::Return {
            value: Some(Register::Virtual(10)),
            span: Span::dummy(),
        },
    ];
    assert!(verify_lir_function(&valid_ssa, VerifyStage::Ssa).is_ok());

    let post_phi_errs =
        verify_lir_function(&valid_ssa, VerifyStage::PostPhiElimination).unwrap_err();
    assert!(post_phi_errs
        .iter()
        .any(|e| matches!(e, LirVerifyError::StrayPhiInstruction { .. })));

    // 2. 非法 Phi：不在块头部 + 未定义前驱 + 重复前驱 + 空 incoming
    let mut invalid_ssa = LirFunction::new("invalid_ssa".to_string());
    invalid_ssa.instructions = vec![
        Instruction::Label {
            id: LabelId(1),
            span: Span::dummy(),
        },
        Instruction::Move {
            dst: Register::Virtual(1),
            src: Operand::Immediate { value: 1 },
            span: Span::dummy(),
        },
        Instruction::Phi {
            dst: Register::Virtual(2),
            incoming: vec![
                (LabelId(1), Operand::Immediate { value: 1 }),
                (LabelId(1), Operand::Immediate { value: 2 }),
                (LabelId(404), Operand::Immediate { value: 3 }),
            ],
            span: Span::dummy(),
        },
        Instruction::Phi {
            dst: Register::Virtual(3),
            incoming: vec![],
            span: Span::dummy(),
        },
    ];

    let errs = verify_lir_function(&invalid_ssa, VerifyStage::Ssa).unwrap_err();
    assert!(errs
        .iter()
        .any(|e| matches!(e, LirVerifyError::InvalidPhiPlacement { .. })));
    assert!(errs.iter().any(|e| matches!(
        e,
        LirVerifyError::DuplicatePhiPredecessorLabel {
            label: LabelId(1),
            ..
        }
    )));
    assert!(errs.iter().any(|e| matches!(
        e,
        LirVerifyError::UndefinedPhiPredecessorLabel {
            label: LabelId(404),
            ..
        }
    )));
    assert!(errs
        .iter()
        .any(|e| matches!(e, LirVerifyError::EmptyPhiIncoming { .. })));
}

#[test]
fn test_verifier_catches_stray_virtual_register_post_ra() {
    let mut f = LirFunction::new("stray_vreg".to_string());
    f.instructions = vec![
        Instruction::Label {
            id: LabelId(1),
            span: Span::dummy(),
        },
        Instruction::Add {
            dst: Register::Physical(0),
            src1: Operand::Register {
                id: Register::Virtual(42),
            },
            src2: Operand::Immediate { value: 1 },
            span: Span::dummy(),
        },
        Instruction::Return {
            value: Some(Register::Physical(0)),
            span: Span::dummy(),
        },
    ];

    let errs = verify_lir_function(&f, VerifyStage::PostRegisterAllocation).unwrap_err();
    assert_eq!(errs.len(), 1);
    assert!(matches!(
        errs[0],
        LirVerifyError::StrayVirtualRegister {
            register: Register::Virtual(42),
            instruction_index: 1,
            ..
        }
    ));
}

#[test]
fn test_verifier_passes_across_all_optimization_levels() {
    for level in [
        OptimizationLevel::Debug,
        OptimizationLevel::Fast,
        OptimizationLevel::Balanced,
        OptimizationLevel::Performance,
    ] {
        let mut prog = make_sample_program();
        let mut pipeline = OptimizationPipeline::new(level);
        pipeline
            .optimize(&mut prog)
            .unwrap_or_else(|e| panic!("Pipeline {:?} failed: {:?}", level, e));

        if let Err(errs) = verify_lir_program(&prog) {
            panic!(
                "LirVerifier failed after {:?} pipeline:\n{:#?}",
                level, errs
            );
        }
    }
}

// ============================================================================
// 2. DCE & SSA-Stage DCE Tests
// ============================================================================

#[test]
fn test_dce_never_eliminates_div_or_mod() {
    let build_fn = || {
        let mut f = LirFunction::new("div_mod_trap".to_string());
        f.instructions = vec![
            Instruction::Label {
                id: LabelId(1),
                span: Span::dummy(),
            },
            Instruction::Move {
                dst: Register::Virtual(1),
                src: Operand::Immediate { value: 10 },
                span: Span::dummy(),
            },
            Instruction::Move {
                dst: Register::Virtual(2),
                src: Operand::Immediate { value: 0 },
                span: Span::dummy(),
            },
            // 结果未使用，但 Div/Mod 可能触发除零陷阱，绝不能被消除
            Instruction::Div {
                dst: Register::Virtual(3),
                src1: Operand::Register {
                    id: Register::Virtual(1),
                },
                src2: Operand::Register {
                    id: Register::Virtual(2),
                },
                span: Span::dummy(),
            },
            Instruction::Mod {
                dst: Register::Virtual(4),
                src1: Operand::Register {
                    id: Register::Virtual(1),
                },
                src2: Operand::Register {
                    id: Register::Virtual(2),
                },
                span: Span::dummy(),
            },
            // 纯死代码应该被消除
            Instruction::Add {
                dst: Register::Virtual(5),
                src1: Operand::Immediate { value: 1 },
                src2: Operand::Immediate { value: 2 },
                span: Span::dummy(),
            },
            Instruction::Return {
                value: Some(Register::Virtual(1)),
                span: Span::dummy(),
            },
        ];
        f
    };

    // 验证 post-RA DeadCodeElimination
    let mut f1 = build_fn();
    let mut am1 = AnalysisManager::new();
    let mut dce = DeadCodeElimination::new();
    let _ = dce.run_on_function(&mut f1, &mut am1);
    assert!(f1
        .instructions
        .iter()
        .any(|i| matches!(i, Instruction::Div { .. })));
    assert!(f1
        .instructions
        .iter()
        .any(|i| matches!(i, Instruction::Mod { .. })));
    assert!(!f1
        .instructions
        .iter()
        .any(|i| matches!(i, Instruction::Add { .. })));

    // 验证 SSA-stage SsaDeadCodeElimination
    let mut f2 = build_fn();
    let mut am2 = AnalysisManager::new();
    let mut ssa_dce = SsaDeadCodeElimination::new();
    let _ = ssa_dce.run_on_function(&mut f2, &mut am2);
    assert!(f2
        .instructions
        .iter()
        .any(|i| matches!(i, Instruction::Div { .. })));
    assert!(f2
        .instructions
        .iter()
        .any(|i| matches!(i, Instruction::Mod { .. })));
    assert!(!f2
        .instructions
        .iter()
        .any(|i| matches!(i, Instruction::Add { .. })));
}

#[test]
fn test_ssa_dce_removes_dead_arithmetic_and_dead_phi_but_keeps_loop_carried_live() {
    let mut f = LirFunction::new("ssa_dce_loop".to_string());
    let l_entry = LabelId(1);
    let l_loop = LabelId(2);
    let l_exit = LabelId(3);

    f.instructions = vec![
        Instruction::Label {
            id: l_entry,
            span: Span::dummy(),
        },
        Instruction::Move {
            dst: Register::Virtual(1),
            src: Operand::Immediate { value: 0 },
            span: Span::dummy(),
        },
        // 死算术链 v10 -> v11
        Instruction::Add {
            dst: Register::Virtual(10),
            src1: Operand::Immediate { value: 2 },
            src2: Operand::Immediate { value: 3 },
            span: Span::dummy(),
        },
        Instruction::Mul {
            dst: Register::Virtual(11),
            src1: Operand::Register {
                id: Register::Virtual(10),
            },
            src2: Operand::Immediate { value: 4 },
            span: Span::dummy(),
        },
        Instruction::Jump {
            target: l_loop,
            span: Span::dummy(),
        },
        Instruction::Label {
            id: l_loop,
            span: Span::dummy(),
        },
        // 活跃循环 Phi：v2 被返回和回边更新使用
        Instruction::Phi {
            dst: Register::Virtual(2),
            incoming: vec![
                (
                    l_entry,
                    Operand::Register {
                        id: Register::Virtual(1),
                    },
                ),
                (
                    l_loop,
                    Operand::Register {
                        id: Register::Virtual(3),
                    },
                ),
            ],
            span: Span::dummy(),
        },
        // 死循环 Phi：v20 仅在死自增链中使用
        Instruction::Phi {
            dst: Register::Virtual(20),
            incoming: vec![
                (l_entry, Operand::Immediate { value: 0 }),
                (
                    l_loop,
                    Operand::Register {
                        id: Register::Virtual(21),
                    },
                ),
            ],
            span: Span::dummy(),
        },
        Instruction::Add {
            dst: Register::Virtual(21),
            src1: Operand::Register {
                id: Register::Virtual(20),
            },
            src2: Operand::Immediate { value: 1 },
            span: Span::dummy(),
        },
        Instruction::Compare {
            src1: Operand::Register {
                id: Register::Virtual(2),
            },
            src2: Operand::Immediate { value: 10 },
            span: Span::dummy(),
        },
        Instruction::JumpGreaterEqual {
            target: l_exit,
            span: Span::dummy(),
        },
        // 循环回边活跃更新：v3 必须保留！
        Instruction::Add {
            dst: Register::Virtual(3),
            src1: Operand::Register {
                id: Register::Virtual(2),
            },
            src2: Operand::Immediate { value: 1 },
            span: Span::dummy(),
        },
        Instruction::Jump {
            target: l_loop,
            span: Span::dummy(),
        },
        Instruction::Label {
            id: l_exit,
            span: Span::dummy(),
        },
        Instruction::Return {
            value: Some(Register::Virtual(2)),
            span: Span::dummy(),
        },
    ];

    let mut am = AnalysisManager::new();
    let mut pass = SsaDeadCodeElimination::new();
    let _ = pass.run_on_function(&mut f, &mut am);

    // 死链 v10, v11 以及死循环变量 v20, v21 均应被移除
    for dead_id in [10, 11, 20, 21] {
        assert!(
            !f.instructions
                .iter()
                .any(|i| i.get_def_register() == Some(Register::Virtual(dead_id))),
            "Expected dead v{} to be eliminated",
            dead_id
        );
    }

    // 活跃的 v1, v2(Phi), v3(循环回边更新) 必须全部保留
    for live_id in [1, 2, 3] {
        assert!(
            f.instructions
                .iter()
                .any(|i| i.get_def_register() == Some(Register::Virtual(live_id))),
            "Expected live v{} to be preserved",
            live_id
        );
    }

    assert!(verify_lir_function(&f, VerifyStage::Ssa).is_ok());
}

#[test]
fn test_dce_preserves_load_pair_when_only_dst2_is_used() {
    let mut f = LirFunction::new("load_pair_dst2".to_string());
    f.instructions = vec![
        Instruction::Label {
            id: LabelId(1),
            span: Span::dummy(),
        },
        Instruction::LoadPair {
            dst1: Register::Virtual(1),
            dst2: Register::Virtual(2),
            addr: Register::Physical(29),
            offset: 0,
            span: Span::dummy(),
        },
        Instruction::Return {
            value: Some(Register::Virtual(2)),
            span: Span::dummy(),
        },
    ];

    let mut am = AnalysisManager::new();
    let mut dce = DeadCodeElimination::new();
    let _ = dce.run_on_function(&mut f, &mut am);
    assert!(f
        .instructions
        .iter()
        .any(|i| matches!(i, Instruction::LoadPair { .. })));
}

// ============================================================================
// 3. Linear Scan Longest-End Spill Heuristic Tests
// ============================================================================

fn make_data_lifetime(id: usize, start: usize, end: usize) -> RegisterLifetime {
    RegisterLifetime {
        register: Register::Virtual(id),
        start,
        end,
        uses: vec![end],
        is_function_parameter: false,
        parameter_index: None,
        register_type: RegisterType::Data,
        live_ranges: vec![(start, end)],
    }
}

#[test]
fn test_linear_scan_spills_longest_remaining_end_interval() {
    let cc = CallingConvention::standard();
    let num_allocatable = cc.get_allocatable_registers().len();
    assert!(
        num_allocatable >= 3,
        "Need at least 3 allocatable registers for spill test"
    );

    // 填满全部可分配寄存器：
    // - 第 0 个区间（最早活跃）：[0, 10]（较短，旧代码 `.find()` 会错误地溢出它！）
    // - 中间某个区间：[1, 200]（最长，Poletto-Sarkar 应该溢出它！）
    // - 其余活跃区间：[2, 30]
    let mut lifetimes = Vec::new();
    let mut reg_types = HashMap::new();

    let first_reg = Register::Virtual(100);
    lifetimes.push(make_data_lifetime(100, 0, 10));
    reg_types.insert(first_reg, RegisterType::Data);

    let longest_reg = Register::Virtual(101);
    lifetimes.push(make_data_lifetime(101, 1, 200));
    reg_types.insert(longest_reg, RegisterType::Data);

    for i in 2..num_allocatable {
        let id = 100 + i;
        lifetimes.push(make_data_lifetime(id, 2, 30));
        reg_types.insert(Register::Virtual(id), RegisterType::Data);
    }

    // 新到达的短区间：[3, 8] -> 触发溢出，应驱逐 longest_reg (end=200)，保留 first_reg (end=10)
    let incoming_short = Register::Virtual(500);
    lifetimes.push(make_data_lifetime(500, 3, 8));
    reg_types.insert(incoming_short, RegisterType::Data);

    let mut allocator = LinearScanAllocator::new(cc);
    let result = allocator.allocate(lifetimes, reg_types);

    assert!(
        result.spilled_registers.contains_key(&longest_reg),
        "Expected longest-end interval {:?} (end=200) to be spilled, got spilled={:?}",
        longest_reg,
        result.spilled_registers
    );
    assert!(
        result.register_mapping.contains_key(&first_reg),
        "Short active interval {:?} (end=10) must stay in register",
        first_reg
    );
    assert!(
        result.register_mapping.contains_key(&incoming_short),
        "Incoming short interval {:?} (end=8) should take the freed register",
        incoming_short
    );
}

#[test]
fn test_linear_scan_spills_incoming_when_incoming_has_longest_end() {
    let cc = CallingConvention::standard();
    let num_allocatable = cc.get_allocatable_registers().len();

    let mut lifetimes = Vec::new();
    let mut reg_types = HashMap::new();

    for i in 0..num_allocatable {
        let id = 200 + i;
        lifetimes.push(make_data_lifetime(id, 0, 20 + i));
        reg_types.insert(Register::Virtual(id), RegisterType::Data);
    }

    // 新到达的区间 end=500 比所有活跃区间都长 -> 应直接溢出新区间，保留全部活跃短区间
    let incoming_longest = Register::Virtual(900);
    lifetimes.push(make_data_lifetime(900, 1, 500));
    reg_types.insert(incoming_longest, RegisterType::Data);

    let mut allocator = LinearScanAllocator::new(cc);
    let result = allocator.allocate(lifetimes, reg_types);

    assert!(
        result.spilled_registers.contains_key(&incoming_longest),
        "Expected incoming longest interval {:?} (end=500) to be spilled directly",
        incoming_longest
    );
    for i in 0..num_allocatable {
        let reg = Register::Virtual(200 + i);
        assert!(
            result.register_mapping.contains_key(&reg),
            "Active shorter interval {:?} should remain allocated",
            reg
        );
    }
}

#[test]
fn test_linear_scan_respects_target_reserved_registers_without_arch_hack() {
    for target in ["x86_64", "aarch64", "riscv64"] {
        let cc = CallingConvention::for_target(target);
        let allocatable = cc.get_allocatable_registers();
        let mut lifetimes = Vec::new();
        let mut reg_types = HashMap::new();
        for i in 0..allocatable.len() {
            let id = 300 + i;
            lifetimes.push(make_data_lifetime(id, 0, 10));
            reg_types.insert(Register::Virtual(id), RegisterType::Data);
        }

        let mut allocator = LinearScanAllocator::new(cc.clone());
        let result = allocator.allocate(lifetimes, reg_types);
        for (&vreg, &phys) in &result.register_mapping {
            assert!(
                allocatable.contains(&phys),
                "Target {}: {:?} allocated to non-allocatable physical reg {}",
                target,
                vreg,
                phys
            );
        }
    }
}

// ============================================================================
// 4. CopyPropagation & StoreLoadForwarding Soundness Tests
// ============================================================================

#[test]
fn test_copy_propagation_does_not_corrupt_phi_and_clears_at_label() {
    let mut f = LirFunction::new("copy_prop_soundness".to_string());
    let l1 = LabelId(1);
    let l2 = LabelId(2);
    f.instructions = vec![
        Instruction::Label {
            id: l1,
            span: Span::dummy(),
        },
        Instruction::Move {
            dst: Register::Virtual(1),
            src: Operand::Immediate { value: 7 },
            span: Span::dummy(),
        },
        Instruction::Move {
            dst: Register::Virtual(2),
            src: Operand::Register {
                id: Register::Virtual(1),
            },
            span: Span::dummy(),
        },
        Instruction::Add {
            dst: Register::Virtual(3),
            src1: Operand::Register {
                id: Register::Virtual(2),
            },
            src2: Operand::Immediate { value: 1 },
            span: Span::dummy(),
        },
        Instruction::Jump {
            target: l2,
            span: Span::dummy(),
        },
        Instruction::Label {
            id: l2,
            span: Span::dummy(),
        },
        // Phi 的 incoming 不应被前一块的 copy_map 改写
        Instruction::Phi {
            dst: Register::Virtual(4),
            incoming: vec![(
                l1,
                Operand::Register {
                    id: Register::Virtual(2),
                },
            )],
            span: Span::dummy(),
        },
        Instruction::Return {
            value: Some(Register::Virtual(4)),
            span: Span::dummy(),
        },
    ];

    let mut am = AnalysisManager::new();
    let mut pass = CopyPropagation::new();
    let _ = pass.run_on_function(&mut f, &mut am);

    // 块内 Add 应将虚拟寄存器副本 v2 传播为 v1（不传播立即数以保持 64 位与 Compare 安全）
    assert_eq!(
        f.instructions[3],
        Instruction::Add {
            dst: Register::Virtual(3),
            src1: Operand::Register {
                id: Register::Virtual(1),
            },
            src2: Operand::Immediate { value: 1 },
            span: Span::dummy(),
        }
    );
    // 跨 Label 的 Phi incoming 必须保持原样
    assert_eq!(
        f.instructions[6],
        Instruction::Phi {
            dst: Register::Virtual(4),
            incoming: vec![(
                l1,
                Operand::Register {
                    id: Register::Virtual(2),
                },
            )],
            span: Span::dummy(),
        }
    );
}

#[test]
fn test_store_load_forwarding_is_alias_safe() {
    let mut f = LirFunction::new("slf_alias".to_string());
    f.instructions = vec![
        Instruction::Label {
            id: LabelId(1),
            span: Span::dummy(),
        },
        Instruction::Store64 {
            addr: Register::Virtual(1),
            offset: 0,
            src: Operand::Immediate { value: 11 },
            span: Span::dummy(),
        },
        // 向不同基址寄存器 v2 写入，可能与 v1 别名，必须使 v1 的缓存失效
        Instruction::Store64 {
            addr: Register::Virtual(2),
            offset: 0,
            src: Operand::Immediate { value: 22 },
            span: Span::dummy(),
        },
        Instruction::Load64 {
            dst: Register::Virtual(3),
            addr: Register::Virtual(1),
            offset: 0,
            span: Span::dummy(),
        },
        Instruction::Return {
            value: Some(Register::Virtual(3)),
            span: Span::dummy(),
        },
    ];

    let mut am = AnalysisManager::new();
    let mut pass = StoreLoadForwarding::new();
    let _ = pass.run_on_function(&mut f, &mut am);

    // Load64 [v1+0] 绝不能错误转发为 Move v3, #11
    assert!(matches!(
        f.instructions[3],
        Instruction::Load64 {
            dst: Register::Virtual(3),
            addr: Register::Virtual(1),
            offset: 0,
            ..
        }
    ));
}

#[test]
fn test_registry_exposes_new_passes() {
    let registry = PassRegistry::with_standard_passes();
    assert!(registry.create_function_pass("ssa-dce").is_some());
    assert!(registry.create_function_pass("copy_propagation").is_some());
    assert!(registry
        .create_function_pass("store_load_forwarding")
        .is_some());
}

// ============================================================================
// 5. Wave 6 Regression Tests: ConstantFolding, MemoryOptimization,
//    PhiElimination (Parallel Copy + Critical Edge Splitting), Peephole,
//    StackFrameLayout, LinearScanRegisterAllocation, and Performance Stress
// ============================================================================

#[test]
fn test_constant_folding_clears_across_labels_invalidates_dst_and_never_panics_on_overflow() {
    let mut f = LirFunction::new("const_fold_safety".to_string());
    let l1 = LabelId(1);
    let l2 = LabelId(2);
    f.instructions = vec![
        Instruction::Label {
            id: l1,
            span: Span::dummy(),
        },
        Instruction::Move {
            dst: Register::Virtual(1),
            src: Operand::Immediate { value: i64::MAX },
            span: Span::dummy(),
        },
        Instruction::Move {
            dst: Register::Virtual(2),
            src: Operand::Immediate { value: i64::MIN },
            span: Span::dummy(),
        },
        // 溢出/边界算术：绝不能 panic，且保持原指令交由运行时处理
        Instruction::Add {
            dst: Register::Virtual(3),
            src1: Operand::Register {
                id: Register::Virtual(1),
            },
            src2: Operand::Immediate { value: 1 },
            span: Span::dummy(),
        },
        Instruction::Sub {
            dst: Register::Virtual(4),
            src1: Operand::Register {
                id: Register::Virtual(2),
            },
            src2: Operand::Immediate { value: 1 },
            span: Span::dummy(),
        },
        Instruction::Mul {
            dst: Register::Virtual(5),
            src1: Operand::Register {
                id: Register::Virtual(1),
            },
            src2: Operand::Immediate { value: 2 },
            span: Span::dummy(),
        },
        Instruction::Div {
            dst: Register::Virtual(6),
            src1: Operand::Register {
                id: Register::Virtual(2),
            },
            src2: Operand::Immediate { value: -1 },
            span: Span::dummy(),
        },
        Instruction::Mod {
            dst: Register::Virtual(7),
            src1: Operand::Register {
                id: Register::Virtual(2),
            },
            src2: Operand::Immediate { value: -1 },
            span: Span::dummy(),
        },
        // 重定义 v1 为非常量结果，必须失效旧常量值（i64::MAX）
        Instruction::Add {
            dst: Register::Virtual(1),
            src1: Operand::Register {
                id: Register::Virtual(3),
            },
            src2: Operand::Immediate { value: 10 },
            span: Span::dummy(),
        },
        // 此处 v1 已非常量，绝不可错误折叠
        Instruction::Add {
            dst: Register::Virtual(8),
            src1: Operand::Register {
                id: Register::Virtual(1),
            },
            src2: Operand::Immediate { value: 0 },
            span: Span::dummy(),
        },
        // 正常块内常量应该折叠：10 + 32 = 42
        Instruction::Move {
            dst: Register::Virtual(9),
            src: Operand::Immediate { value: 10 },
            span: Span::dummy(),
        },
        Instruction::Add {
            dst: Register::Virtual(10),
            src1: Operand::Register {
                id: Register::Virtual(9),
            },
            src2: Operand::Immediate { value: 32 },
            span: Span::dummy(),
        },
        Instruction::Jump {
            target: l2,
            span: Span::dummy(),
        },
        Instruction::Label {
            id: l2,
            span: Span::dummy(),
        },
        // 跨 Label 后 v9 必须已失效，不可折叠
        Instruction::Add {
            dst: Register::Virtual(11),
            src1: Operand::Register {
                id: Register::Virtual(9),
            },
            src2: Operand::Immediate { value: 1 },
            span: Span::dummy(),
        },
        Instruction::Return {
            value: Some(Register::Virtual(11)),
            span: Span::dummy(),
        },
    ];

    let mut am = AnalysisManager::new();
    let mut pass = ConstantFolding::new();
    let _ = pass.run_on_function(&mut f, &mut am);

    // 溢出算术保持原样，不 panic
    assert!(matches!(f.instructions[3], Instruction::Add { .. }));
    assert!(matches!(f.instructions[4], Instruction::Sub { .. }));
    assert!(matches!(f.instructions[5], Instruction::Mul { .. }));
    assert!(matches!(f.instructions[6], Instruction::Div { .. }));
    assert!(matches!(f.instructions[7], Instruction::Mod { .. }));
    // 重定义失效：v8 仍是 Add
    assert!(matches!(f.instructions[9], Instruction::Add { .. }));
    // 同块安全常量成功折叠为 Move v10, #42
    assert_eq!(
        f.instructions[11],
        Instruction::Move {
            dst: Register::Virtual(10),
            src: Operand::Immediate { value: 42 },
            span: Span::dummy(),
        }
    );
    // 跨 Label 失效：v11 仍是 Add
    assert!(matches!(f.instructions[14], Instruction::Add { .. }));
}

#[test]
fn test_memory_optimization_is_block_local_alias_safe_and_preserves_load_pair_dst2() {
    let mut f = LirFunction::new("mem_opt_soundness".to_string());
    let l1 = LabelId(1);
    let l2 = LabelId(2);
    f.instructions = vec![
        Instruction::Label {
            id: l1,
            span: Span::dummy(),
        },
        // Store64 [v1+0] = 10 -> 另一基址 Store64 [v2+0] = 20 -> Load64 v3, [v1+0]（不可转发为 10！）
        Instruction::Store64 {
            addr: Register::Virtual(1),
            offset: 0,
            src: Operand::Immediate { value: 10 },
            span: Span::dummy(),
        },
        Instruction::Store64 {
            addr: Register::Virtual(2),
            offset: 0,
            src: Operand::Immediate { value: 20 },
            span: Span::dummy(),
        },
        Instruction::Load64 {
            dst: Register::Virtual(3),
            addr: Register::Virtual(1),
            offset: 0,
            span: Span::dummy(),
        },
        // LoadPair 绝不可降级为丢失 dst2 的单目标 Move
        Instruction::Store64 {
            addr: Register::Virtual(4),
            offset: 0,
            src: Operand::Immediate { value: 77 },
            span: Span::dummy(),
        },
        Instruction::LoadPair {
            dst1: Register::Virtual(5),
            dst2: Register::Virtual(6),
            addr: Register::Virtual(4),
            offset: 0,
            span: Span::dummy(),
        },
        // 块内建立 value_map: v7 = v5，然后跨越 Label 到达 l2
        Instruction::Move {
            dst: Register::Virtual(7),
            src: Operand::Register {
                id: Register::Virtual(5),
            },
            span: Span::dummy(),
        },
        Instruction::Jump {
            target: l2,
            span: Span::dummy(),
        },
        Instruction::Label {
            id: l2,
            span: Span::dummy(),
        },
        // 跨 Label 后 v7 的 value_map 必须清空，Move v8, v7 不可被替换为 Move v8, v5
        Instruction::Move {
            dst: Register::Virtual(8),
            src: Operand::Register {
                id: Register::Virtual(7),
            },
            span: Span::dummy(),
        },
        Instruction::Return {
            value: Some(Register::Virtual(8)),
            span: Span::dummy(),
        },
    ];

    let mut am = AnalysisManager::new();
    let mut pass = MemoryOptimizationPass::new();
    let _ = pass.run_on_function(&mut f, &mut am);

    // 1. 跨基址 Load64 [v1+0] 不得被错误转发
    assert!(f.instructions.iter().any(|i| matches!(
        i,
        Instruction::Load64 {
            dst: Register::Virtual(3),
            addr: Register::Virtual(1),
            ..
        }
    )));
    // 2. LoadPair 完整保留（保护 dst2）
    assert!(f.instructions.iter().any(|i| matches!(
        i,
        Instruction::LoadPair {
            dst1: Register::Virtual(5),
            dst2: Register::Virtual(6),
            ..
        }
    )));
    // 3. 跨 Label 后 Move v8, v7 不被跨块 value_map 改写
    assert!(f.instructions.iter().any(|i| matches!(
        i,
        Instruction::Move {
            dst: Register::Virtual(8),
            src: Operand::Register {
                id: Register::Virtual(7)
            },
            ..
        }
    )));
}

#[test]
fn test_phi_elimination_parallel_copy_swap_and_critical_edge_splitting() {
    // 构造一个包含条件分支关键边 + Phi 置换环 (a, b) = (b, a) 的函数：
    //   L1: compare cond, 0; je L3 (taken = critical edge!) -> fallthrough L2
    //   L2: ...; jump L3
    //   L3:
    //     a = Phi[(L1, b), (L2, 100)]
    //     b = Phi[(L1, a), (L2, 200)]
    //     return a
    let mut f = LirFunction::new("phi_swap_critical".to_string());
    let l1 = LabelId(1);
    let l2 = LabelId(2);
    let l3 = LabelId(3);
    let r_cond = f.new_register();
    let r_a = f.new_register();
    let r_b = f.new_register();

    f.instructions = vec![
        Instruction::Label {
            id: l1,
            span: Span::dummy(),
        },
        Instruction::Move {
            dst: r_a,
            src: Operand::Immediate { value: 11 },
            span: Span::dummy(),
        },
        Instruction::Move {
            dst: r_b,
            src: Operand::Immediate { value: 22 },
            span: Span::dummy(),
        },
        Instruction::Move {
            dst: r_cond,
            src: Operand::Immediate { value: 0 },
            span: Span::dummy(),
        },
        Instruction::Compare {
            src1: Operand::Register { id: r_cond },
            src2: Operand::Immediate { value: 0 },
            span: Span::dummy(),
        },
        // 关键边：L1 有两个后继 (L3 taken, L2 fallthrough)，L3 有两个前驱 (L1, L2)
        Instruction::JumpEqual {
            target: l3,
            span: Span::dummy(),
        },
        Instruction::Label {
            id: l2,
            span: Span::dummy(),
        },
        Instruction::Jump {
            target: l3,
            span: Span::dummy(),
        },
        Instruction::Label {
            id: l3,
            span: Span::dummy(),
        },
        Instruction::Phi {
            dst: r_a,
            incoming: vec![
                (l1, Operand::Register { id: r_b }),
                (l2, Operand::Immediate { value: 100 }),
            ],
            span: Span::dummy(),
        },
        Instruction::Phi {
            dst: r_b,
            incoming: vec![
                (l1, Operand::Register { id: r_a }),
                (l2, Operand::Immediate { value: 200 }),
            ],
            span: Span::dummy(),
        },
        Instruction::Return {
            value: Some(r_a),
            span: Span::dummy(),
        },
    ];

    let mut am = AnalysisManager::new();
    let cfg = ControlFlowAnalysis::new()
        .analyze_function(&f, &am)
        .expect("CFG analysis failed");
    am.store_result("cfg".to_string(), cfg);

    let mut pass = PhiEliminationPass::new();
    let _ = pass.run_on_function(&mut f, &mut am);

    // 1. 通过 PostPhiElimination 验证（无残留 Phi、所有跳转标签合法）
    verify_lir_function(&f, VerifyStage::PostPhiElimination)
        .expect("PostPhiElimination verifier failed");

    // 2. 关键边已被拆分：L1 中的 JumpEqual 应指向新建 trampoline 标签，而非直接指向 L3
    let je_target = f
        .instructions
        .iter()
        .find_map(|i| match i {
            Instruction::JumpEqual { target, .. } => Some(*target),
            _ => None,
        })
        .expect("Expected JumpEqual to remain");
    assert_ne!(
        je_target, l3,
        "Critical taken edge must be split to a fresh trampoline label"
    );

    // 3. 在 trampoline 块内符号执行所有 Move，验证 (a, b) 精确交换为 (22, 11) 且 L1 fallthrough 未被污染
    let split_start = f
        .instructions
        .iter()
        .position(|i| matches!(i, Instruction::Label { id, .. } if *id == je_target))
        .expect("Trampoline label missing");
    let mut env: HashMap<Register, i64> = HashMap::new();
    env.insert(r_a, 11);
    env.insert(r_b, 22);
    let mut saw_jump_to_l3 = false;
    for instr in &f.instructions[split_start + 1..] {
        match instr {
            Instruction::Move { dst, src, .. } => {
                let val = match src {
                    Operand::Register { id } => *env.get(id).expect("Uninitialized temp/src"),
                    Operand::Immediate { value } => *value,
                    _ => panic!("Unexpected operand"),
                };
                env.insert(*dst, val);
            }
            Instruction::Jump { target, .. } => {
                assert_eq!(*target, l3);
                saw_jump_to_l3 = true;
                break;
            }
            other => panic!("Unexpected instruction in trampoline: {:?}", other),
        }
    }
    assert!(saw_jump_to_l3, "Trampoline must end with Jump(L3)");
    assert_eq!(env[&r_a], 22, "Parallel copy swap failed for a");
    assert_eq!(env[&r_b], 11, "Parallel copy swap failed for b");
}

#[test]
fn test_peephole_does_not_corrupt_pointer_chasing_load_and_respects_target_sp() {
    let mut f = LirFunction::new("peephole_pointer_chase".to_string());
    // 使用自定义栈指针 r28 验证 PeepholeOptimizer 使用目标 CC 而非默认 CC
    let mut custom_cc = CallingConvention::standard();
    custom_cc.stack_pointer = 28;
    let sp = Register::Physical(28);

    f.instructions = vec![
        Instruction::Label {
            id: LabelId(1),
            span: Span::dummy(),
        },
        // 指针追踪：第一条 load 覆写了基址寄存器 r1，第二条 load 读取的是 *(*r1)！绝不可改为 mov r2, r1
        Instruction::Load64 {
            dst: Register::Physical(1),
            addr: Register::Physical(1),
            offset: 0,
            span: Span::dummy(),
        },
        Instruction::Load64 {
            dst: Register::Physical(2),
            addr: Register::Physical(1),
            offset: 0,
            span: Span::dummy(),
        },
        // 自定义 SP 上的 push/pop 模式应当被折叠为 mov r3, r2
        Instruction::Sub {
            dst: sp,
            src1: Operand::Register { id: sp },
            src2: Operand::Immediate { value: 8 },
            span: Span::dummy(),
        },
        Instruction::Store64 {
            addr: sp,
            offset: 0,
            src: Operand::Register {
                id: Register::Physical(2),
            },
            span: Span::dummy(),
        },
        Instruction::Load64 {
            dst: Register::Physical(3),
            addr: sp,
            offset: 0,
            span: Span::dummy(),
        },
        Instruction::Add {
            dst: sp,
            src1: Operand::Register { id: sp },
            src2: Operand::Immediate { value: 8 },
            span: Span::dummy(),
        },
        Instruction::Return {
            value: Some(Register::Physical(3)),
            span: Span::dummy(),
        },
    ];

    let mut am = AnalysisManager::new();
    am.store_calling_convention(custom_cc);
    let mut pass = PeepholeOptimizer::new();
    let _ = pass.run_on_function(&mut f, &mut am);

    // 两条指针追踪 Load64 必须全部保留
    let load_count = f
        .instructions
        .iter()
        .filter(|i| matches!(i, Instruction::Load64 { .. }))
        .count();
    assert_eq!(
        load_count, 2,
        "Pointer chasing Load64 r1,[r1]; Load64 r2,[r1] must not be folded"
    );
    // push/pop on custom sp=28 应折叠为 Move r3, r2
    assert!(f.instructions.iter().any(|i| matches!(
        i,
        Instruction::Move {
            dst: Register::Physical(3),
            src: Operand::Register {
                id: Register::Physical(2)
            },
            ..
        }
    )));
}

#[test]
fn test_stack_frame_layout_fixes_stale_alloc_index_all_widths_target_fp_and_slot_table() {
    let mut f = LirFunction::new("stack_layout_all_widths".to_string());
    let r_dead = f.new_register();
    let r_live_local = f.new_register();
    let r_spill = f.new_register();
    f.stack_slots
        .register(r_spill, StackSlotKind::Spill(7), 8, 8);

    // 自定义 FP=29 测试交叉编译目标 CallingConvention
    let mut cc = CallingConvention::for_target("x86_64");
    cc.frame_pointer = 29;

    f.instructions = vec![
        Instruction::Label {
            id: LabelId(1),
            span: Span::dummy(),
        },
        // 位于 live Alloc 之前的死 Alloc（旧代码删掉它后会导致 live Alloc 的 alloc_index 偏移错位！）
        Instruction::Alloc {
            dst: r_dead,
            size: 8,
            alignment: 8,
            allocation_type: AllocationType::Stack,
            span: Span::dummy(),
        },
        Instruction::Alloc {
            dst: r_live_local,
            size: 16,
            alignment: 8,
            allocation_type: AllocationType::Stack,
            span: Span::dummy(),
        },
        // Spill 槽（即使在指令流中无显式使用，也必须保留并同步到 spill_slot_offsets）
        Instruction::Alloc {
            dst: r_spill,
            size: 8,
            alignment: 8,
            allocation_type: AllocationType::Stack,
            span: Span::dummy(),
        },
        Instruction::Store32 {
            addr: r_live_local,
            offset: 0,
            src: Operand::Immediate { value: 123 },
            span: Span::dummy(),
        },
        Instruction::Store8 {
            addr: r_live_local,
            offset: 4,
            src: Operand::Immediate { value: 7 },
            span: Span::dummy(),
        },
        Instruction::Load32 {
            dst: Register::Physical(1),
            addr: r_live_local,
            offset: 0,
            span: Span::dummy(),
        },
        Instruction::Load8 {
            dst: Register::Physical(2),
            addr: r_live_local,
            offset: 4,
            span: Span::dummy(),
        },
        Instruction::StorePair {
            addr: r_live_local,
            offset: 0,
            src1: Register::Physical(1),
            src2: Register::Physical(2),
            span: Span::dummy(),
        },
        Instruction::LoadPair {
            dst1: Register::Physical(3),
            dst2: Register::Physical(4),
            addr: r_live_local,
            offset: 0,
            span: Span::dummy(),
        },
        Instruction::Return {
            value: Some(Register::Physical(3)),
            span: Span::dummy(),
        },
    ];

    let mut am = AnalysisManager::new();
    am.store_calling_convention(cc);
    let mut pass = StackFrameLayoutPass::new();
    let _ = pass.run_on_function(&mut f, &mut am);

    // 1. 所有 Alloc 都应被消除，无残留虚拟寄存器
    assert!(!f
        .instructions
        .iter()
        .any(|i| matches!(i, Instruction::Alloc { .. })));
    verify_lir_function(&f, VerifyStage::PostRegisterAllocation)
        .expect("StackFrameLayout must lower all 8 load/store forms cleanly");

    // 2. 所有 Load32/Load8/Store32/Store8/LoadPair/StorePair 均使用目标 FP (Physical(29)) 和负偏移
    for instr in &f.instructions {
        match instr {
            Instruction::Load32 { addr, offset, .. }
            | Instruction::Load8 { addr, offset, .. }
            | Instruction::Store32 { addr, offset, .. }
            | Instruction::Store8 { addr, offset, .. }
            | Instruction::LoadPair { addr, offset, .. }
            | Instruction::StorePair { addr, offset, .. } => {
                assert_eq!(*addr, Register::Physical(29));
                assert!(*offset < 0, "Expected negative FP offset, got {}", offset);
            }
            _ => {}
        }
    }

    // 3. StackSlotTable 正确同步 Spill(7) 到 function.spill_slot_offsets
    assert!(
        f.spill_slot_offsets.contains_key(&7),
        "Spill slot 7 must be synced into spill_slot_offsets"
    );
    assert_eq!(
        f.stack_slots.spill_offset(7),
        f.spill_slot_offsets.get(&7).copied()
    );
    assert!(f.stack_frame_size >= 24 && f.stack_frame_size % 16 == 0);
}

#[test]
fn test_linear_scan_ra_never_spills_stack_address_and_handles_spilled_syscall6() {
    for target in ["x86_64", "aarch64"] {
        let cc = CallingConvention::for_target(target);
        let mut f = LirFunction::new(format!("heavy_syscall6_{}", target));
        let mut instrs = vec![Instruction::Label {
            id: LabelId(1),
            span: Span::dummy(),
        }];

        // 创建 1 个带非地址用途（逃逸）的 StackAddress 寄存器 + 24 个同时活跃的数据寄存器
        let r_addr = f.new_register();
        instrs.push(Instruction::Alloc {
            dst: r_addr,
            size: 16,
            alignment: 8,
            allocation_type: AllocationType::Stack,
            span: Span::dummy(),
        });

        let mut data_regs = Vec::new();
        for k in 0..24 {
            let r = f.new_register();
            instrs.push(Instruction::Move {
                dst: r,
                src: Operand::Immediate { value: k as i64 + 1 },
                span: Span::dummy(),
            });
            data_regs.push(r);
        }

        // 让 r_addr 逃逸作为普通值参与 Add，并同时用 7 个高压力数据寄存器做 Syscall6
        let r_escaped = f.new_register();
        instrs.push(Instruction::Add {
            dst: r_escaped,
            src1: Operand::Register { id: r_addr },
            src2: Operand::Immediate { value: 0 },
            span: Span::dummy(),
        });

        let r_sys_out = f.new_register();
        instrs.push(Instruction::Syscall6 {
            dst: r_sys_out,
            sysno: data_regs[16],
            a1: data_regs[17],
            a2: data_regs[18],
            a3: data_regs[19],
            a4: data_regs[20],
            a5: data_regs[21],
            a6: data_regs[22],
            span: Span::dummy(),
        });

        // 在末尾消费所有 24 个数据寄存器 + r_escaped + r_sys_out，强制全部同时活跃并触发大量溢出
        let mut acc = r_sys_out;
        for &r in &data_regs {
            let next = f.new_register();
            instrs.push(Instruction::Add {
                dst: next,
                src1: Operand::Register { id: acc },
                src2: Operand::Register { id: r },
                span: Span::dummy(),
            });
            acc = next;
        }
        let final_r = f.new_register();
        instrs.push(Instruction::Add {
            dst: final_r,
            src1: Operand::Register { id: acc },
            src2: Operand::Register { id: r_escaped },
            span: Span::dummy(),
        });
        instrs.push(Instruction::Return {
            value: Some(final_r),
            span: Span::dummy(),
        });
        f.instructions = instrs;

        let mut am = AnalysisManager::new();
        am.store_calling_convention(cc);

        let mut ra = LinearScanRegisterAllocation::new();
        let _ = ra.run_on_function(&mut f, &mut am);

        // 1. StackAddress 绝不可溢出
        let ra_res = am
            .get_result::<karte_lir::pass::register_allocation::RegisterAllocationResult>(
                "register-allocation",
            )
            .expect("Missing register-allocation result");
        assert!(
            !ra_res.spilled_registers.contains_key(&r_addr),
            "Target {}: StackAddress {:?} must NEVER be spilled",
            target,
            r_addr
        );
        assert!(
            ra_res.stats.spilled_registers > 0,
            "Target {}: 24 simultaneously live regs should trigger spilling",
            target
        );

        // 2. StackSlotTable 不再使用 1_000_000 / 2_000_000 魔数 ID
        for (slot_reg, _) in f.stack_slots.iter() {
            assert!(
                slot_reg.id() < 1_000_000,
                "Target {}: Spill/Scratch slot should use function.new_register(), got {:?}",
                target,
                slot_reg
            );
        }

        // 3. Syscall6 的 7 个输入物理寄存器必须两两互异（无静默覆盖输入）
        let syscall = f
            .instructions
            .iter()
            .find(|i| matches!(i, Instruction::Syscall6 { .. }))
            .expect("Syscall6 missing");
        if let Instruction::Syscall6 {
            sysno,
            a1,
            a2,
            a3,
            a4,
            a5,
            a6,
            ..
        } = syscall
        {
            let inputs = [*sysno, *a1, *a2, *a3, *a4, *a5, *a6];
            let unique: HashSet<Register> = inputs.into_iter().collect();
            assert_eq!(
                unique.len(),
                7,
                "Target {}: Syscall6 inputs must occupy 7 distinct physical registers, got {:?}",
                target,
                inputs
            );
        }

        // 4. 运行 StackFrameLayout 后必须零虚拟寄存器并通过严格 Verifier
        let mut layout = StackFrameLayoutPass::new();
        let _ = layout.run_on_function(&mut f, &mut am);
        verify_lir_function(&f, VerifyStage::PostRegisterAllocation)
            .unwrap_or_else(|e| panic!("Target {} failed PostRA verification: {:?}", target, e));
    }
}

#[test]
fn test_div_mod_rdx_constraint_is_x86_64_only() {
    // 构造一个 3 参数函数（x86_64 下第 3 个参数 param[2] 恰好在 RDX=2；AArch64 下为 X3，X2 是 param[1]）
    let build_fn = || {
        let mut f = LirFunction::new_with_params("div_rdx_test".to_string(), 3);
        let p0 = f.parameter_registers[0];
        let p1 = f.parameter_registers[1];
        let p2 = f.parameter_registers[2];
        let r_q = f.new_register();
        let r_sum = f.new_register();
        f.instructions = vec![
            Instruction::Label {
                id: LabelId(1),
                span: Span::dummy(),
            },
            Instruction::Div {
                dst: r_q,
                src1: Operand::Register { id: p0 },
                src2: Operand::Register { id: p1 },
                span: Span::dummy(),
            },
            Instruction::Add {
                dst: r_sum,
                src1: Operand::Register { id: r_q },
                src2: Operand::Register { id: p2 },
                span: Span::dummy(),
            },
            Instruction::Return {
                value: Some(r_sum),
                span: Span::dummy(),
            },
        ];
        (f, p2)
    };

    // x86_64: param[2] (RDX=2) 必须在入口被移出，且不分配回 r2
    let (mut f_x86, p2_x86) = build_fn();
    let mut am_x86 = AnalysisManager::new();
    am_x86.store_calling_convention(CallingConvention::for_target("x86_64"));
    let mut ra_x86 = LinearScanRegisterAllocation::new();
    let _ = ra_x86.run_on_function(&mut f_x86, &mut am_x86);
    let res_x86 = am_x86
        .get_result::<karte_lir::pass::register_allocation::RegisterAllocationResult>(
            "register-allocation",
        )
        .unwrap();
    assert_ne!(
        res_x86.register_mapping.get(&p2_x86),
        Some(&2u8),
        "x86_64: param[2] crossing Div must not remain on RDX(2)"
    );
    assert!(
        f_x86.instructions.iter().any(|i| matches!(
            i,
            Instruction::Move {
                src: Operand::Register {
                    id: Register::Physical(2)
                },
                ..
            }
        )),
        "x86_64: expected entry Move from RDX(2)"
    );

    // AArch64: 绝不插入从 r2 移出的 x86 RDX Move
    let (mut f_arm, _) = build_fn();
    let mut am_arm = AnalysisManager::new();
    am_arm.store_calling_convention(CallingConvention::for_target("aarch64"));
    let mut ra_arm = LinearScanRegisterAllocation::new();
    let _ = ra_arm.run_on_function(&mut f_arm, &mut am_arm);
    assert!(
        !f_arm.instructions.iter().any(|i| matches!(
            i,
            Instruction::Move {
                src: Operand::Register {
                    id: Register::Physical(2)
                },
                ..
            }
        )),
        "AArch64: must NOT insert x86 RDX workaround move"
    );
}

#[test]
fn test_linear_scan_loop_depth_spill_cost_and_move_coalescing() {
    let cc = CallingConvention::for_target("x86_64");
    let num_alloc = cc.get_allocatable_registers().len();

    // 1. 循环深度权重测试：填满寄存器，热寄存器 weight=1000.0，冷寄存器 weight=1.0
    let mut lifetimes = Vec::new();
    let mut reg_types = HashMap::new();
    let mut options = LinearScanOptions::default();

    let hot_reg = Register::Virtual(10);
    let cold_reg = Register::Virtual(11);
    lifetimes.push(make_data_lifetime(10, 0, 100));
    lifetimes.push(make_data_lifetime(11, 0, 100));
    reg_types.insert(hot_reg, RegisterType::Data);
    reg_types.insert(cold_reg, RegisterType::Data);
    options.spill_weights.insert(hot_reg, 1000.0);
    options.spill_weights.insert(cold_reg, 1.0);

    for i in 2..num_alloc {
        let r = Register::Virtual(20 + i);
        lifetimes.push(make_data_lifetime(20 + i, 0, 100));
        reg_types.insert(r, RegisterType::Data);
        options.spill_weights.insert(r, 500.0);
    }

    let incoming_hot = Register::Virtual(99);
    lifetimes.push(make_data_lifetime(99, 1, 90));
    reg_types.insert(incoming_hot, RegisterType::Data);
    options.spill_weights.insert(incoming_hot, 800.0);

    let mut allocator = LinearScanAllocator::new(cc.clone());
    let res = allocator.allocate_with_options(lifetimes, reg_types, options);
    assert!(
        res.spilled_registers.contains_key(&cold_reg),
        "Cold outer register (weight=1.0) should be spilled before hot loop registers, spilled={:?}",
        res.spilled_registers
    );
    assert!(
        res.register_mapping.contains_key(&hot_reg),
        "Hot inner-loop register (weight=1000.0) must remain in a physical register"
    );

    // 2. 复制合并测试：两个不重叠但存在 Move 提示的虚拟寄存器应共享同一物理寄存器
    let mut coal_opts = LinearScanOptions::default();
    let r_a = Register::Virtual(1);
    let r_b = Register::Virtual(2);
    coal_opts.move_hints.insert(r_a, vec![r_b]);
    coal_opts.move_hints.insert(r_b, vec![r_a]);
    let mut coal_types = HashMap::new();
    coal_types.insert(r_a, RegisterType::Data);
    coal_types.insert(r_b, RegisterType::Data);
    let mut coal_alloc = LinearScanAllocator::new(cc);
    let coal_res = coal_alloc.allocate_with_options(
        vec![make_data_lifetime(1, 0, 4), make_data_lifetime(2, 5, 10)],
        coal_types,
        coal_opts,
    );
    assert_eq!(
        coal_res.register_mapping.get(&r_a),
        coal_res.register_mapping.get(&r_b),
        "Non-overlapping Move-hinted registers should coalesce to the same physical register"
    );
}

#[test]
fn test_performance_stress_2400_instructions_250_vregs_full_performance_pipeline() {
    // 构建大型合成函数：2,400+ 指令、250+ 虚拟寄存器、包含循环、条件分支、栈槽与高寄存器压力溢出
    let mut prog = LirProgram::new();
    let mut f = LirFunction::new("stress_large_fn".to_string());

    let l_entry = f.new_label();
    let l_loop = f.new_label();
    let l_branch_a = f.new_label();
    let l_branch_b = f.new_label();
    let l_merge = f.new_label();
    let l_exit = f.new_label();

    let mut instrs = Vec::with_capacity(2600);
    instrs.push(Instruction::Label {
        id: l_entry,
        span: Span::dummy(),
    });

    // 20 个栈槽（用于验证 StackFrameLayout O(S log S) 复用）
    let mut stack_slots = Vec::new();
    for _ in 0..20 {
        let s = f.new_register();
        instrs.push(Instruction::Alloc {
            dst: s,
            size: 8,
            alignment: 8,
            allocation_type: AllocationType::Stack,
            span: Span::dummy(),
        });
        stack_slots.push(s);
    }

    // 32 个长生命周期虚拟寄存器跨越整个函数，持续施加寄存器溢出压力
    let mut long_live = Vec::new();
    for k in 0..32 {
        let r = f.new_register();
        instrs.push(Instruction::Move {
            dst: r,
            src: Operand::Immediate { value: k as i64 + 1 },
            span: Span::dummy(),
        });
        long_live.push(r);
    }

    let r_counter = f.new_register();
    let r_acc = f.new_register();
    instrs.push(Instruction::Move {
        dst: r_counter,
        src: Operand::Immediate { value: 0 },
        span: Span::dummy(),
    });
    instrs.push(Instruction::Move {
        dst: r_acc,
        src: Operand::Immediate { value: 0 },
        span: Span::dummy(),
    });
    instrs.push(Instruction::Jump {
        target: l_loop,
        span: Span::dummy(),
    });

    // 循环体：展开生成 ~2,300 条算术/内存指令与 240+ 虚拟寄存器
    instrs.push(Instruction::Label {
        id: l_loop,
        span: Span::dummy(),
    });
    instrs.push(Instruction::Compare {
        src1: Operand::Register { id: r_counter },
        src2: Operand::Immediate { value: 100 },
        span: Span::dummy(),
    });
    instrs.push(Instruction::JumpGreaterEqual {
        target: l_exit,
        span: Span::dummy(),
    });

    instrs.push(Instruction::Compare {
        src1: Operand::Register { id: r_counter },
        src2: Operand::Immediate { value: 50 },
        span: Span::dummy(),
    });
    instrs.push(Instruction::JumpLess {
        target: l_branch_a,
        span: Span::dummy(),
    });
    instrs.push(Instruction::Jump {
        target: l_branch_b,
        span: Span::dummy(),
    });

    // 分支 A：1,150+ 条指令，120+ 虚拟寄存器
    instrs.push(Instruction::Label {
        id: l_branch_a,
        span: Span::dummy(),
    });
    let mut cur_a = r_acc;
    for step in 0..230 {
        let v = f.new_register();
        let slot = stack_slots[step % stack_slots.len()];
        let ll = long_live[step % long_live.len()];
        instrs.push(Instruction::Add {
            dst: v,
            src1: Operand::Register { id: cur_a },
            src2: Operand::Register { id: ll },
            span: Span::dummy(),
        });
        instrs.push(Instruction::Store64 {
            addr: slot,
            offset: 0,
            src: Operand::Register { id: v },
            span: Span::dummy(),
        });
        let loaded = f.new_register();
        instrs.push(Instruction::Load64 {
            dst: loaded,
            addr: slot,
            offset: 0,
            span: Span::dummy(),
        });
        let combined = f.new_register();
        instrs.push(Instruction::BitXor {
            dst: combined,
            src1: Operand::Register { id: loaded },
            src2: Operand::Immediate { value: step as i64 },
            span: Span::dummy(),
        });
        instrs.push(Instruction::Move {
            dst: cur_a,
            src: Operand::Register { id: combined },
            span: Span::dummy(),
        });
        cur_a = v;
    }
    instrs.push(Instruction::Jump {
        target: l_merge,
        span: Span::dummy(),
    });

    // 分支 B：1,150+ 条指令，120+ 虚拟寄存器
    instrs.push(Instruction::Label {
        id: l_branch_b,
        span: Span::dummy(),
    });
    let mut cur_b = r_acc;
    for step in 0..230 {
        let v = f.new_register();
        let ll = long_live[(step + 7) % long_live.len()];
        instrs.push(Instruction::Sub {
            dst: v,
            src1: Operand::Register { id: cur_b },
            src2: Operand::Register { id: ll },
            span: Span::dummy(),
        });
        let v2 = f.new_register();
        instrs.push(Instruction::BitXor {
            dst: v2,
            src1: Operand::Register { id: v },
            src2: Operand::Immediate { value: step as i64 },
            span: Span::dummy(),
        });
        let v3 = f.new_register();
        instrs.push(Instruction::Add {
            dst: v3,
            src1: Operand::Register { id: v2 },
            src2: Operand::Immediate { value: 3 },
            span: Span::dummy(),
        });
        let v4 = f.new_register();
        instrs.push(Instruction::Mul {
            dst: v4,
            src1: Operand::Register { id: v3 },
            src2: Operand::Immediate { value: 1 },
            span: Span::dummy(),
        });
        instrs.push(Instruction::Move {
            dst: r_acc,
            src: Operand::Register { id: v4 },
            span: Span::dummy(),
        });
        cur_b = v4;
    }
    instrs.push(Instruction::Jump {
        target: l_merge,
        span: Span::dummy(),
    });

    instrs.push(Instruction::Label {
        id: l_merge,
        span: Span::dummy(),
    });
    instrs.push(Instruction::Add {
        dst: r_counter,
        src1: Operand::Register { id: r_counter },
        src2: Operand::Immediate { value: 1 },
        span: Span::dummy(),
    });
    instrs.push(Instruction::Jump {
        target: l_loop,
        span: Span::dummy(),
    });

    instrs.push(Instruction::Label {
        id: l_exit,
        span: Span::dummy(),
    });
    // 消费所有 long_live 确保其存活至退出
    let mut final_acc = r_acc;
    for &ll in &long_live {
        let t = f.new_register();
        instrs.push(Instruction::Add {
            dst: t,
            src1: Operand::Register { id: final_acc },
            src2: Operand::Register { id: ll },
            span: Span::dummy(),
        });
        final_acc = t;
    }
    instrs.push(Instruction::Return {
        value: Some(final_acc),
        span: Span::dummy(),
    });

    let initial_instr_count = instrs.len();
    assert!(
        initial_instr_count >= 2400,
        "Stress function should have >= 2400 instructions, got {}",
        initial_instr_count
    );
    f.instructions = instrs;
    prog.add_function(f);
    prog.set_main("stress_large_fn".to_string());

    let start = Instant::now();
    let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Performance);
    pipeline
        .optimize(&mut prog)
        .expect("Performance pipeline failed on stress function");
    let elapsed = start.elapsed();

    verify_lir_program(&prog).expect("LirVerifier failed on 2400-instruction stress function");
    assert!(
        elapsed.as_millis() < 100,
        "Performance pipeline on {} instructions took {:?} (expected < 100ms, no quadratic stall)",
        initial_instr_count,
        elapsed
    );
}

// ============================================================================
// 6. Wave 10 Compiler Performance Optimization Tests
// ============================================================================

#[test]
fn test_float_sqrt_instruction_metadata_and_mir_lowering() {
    use karte_hir::types::{FloatKind, Type};
    use karte_lir::lower::lower_mir_to_lir;
    use karte_lir::pass::instruction_info;
    use karte_mir::{
        MirFunction, MirProgram, MirStructField, MirStructType, Statement, TempId, Terminator,
        Value,
    };

    // 1. 验证 instruction_info 穷尽元数据
    let fsqrt_instr = Instruction::FloatSqrt {
        dst: Register::Virtual(2),
        src: Operand::Register {
            id: Register::Virtual(1),
        },
        is_f32: false,
        span: Span::dummy(),
    };
    assert_eq!(
        instruction_info::defined_registers(&fsqrt_instr),
        vec![Register::Virtual(2)]
    );
    assert_eq!(
        instruction_info::used_registers(&fsqrt_instr),
        vec![Register::Virtual(1)]
    );
    assert!(!instruction_info::has_side_effects(&fsqrt_instr));
    assert!(!instruction_info::reads_memory(&fsqrt_instr));
    assert!(!instruction_info::writes_memory(&fsqrt_instr));

    // 2. 验证 MIR `sqrt` (f64) 与 `__builtin_sqrt` (f32) 降级为 Instruction::FloatSqrt
    let mut mir = MirProgram::new();
    let mut mf = MirFunction::new("sqrt_demo".to_string(), vec!["x".to_string()]);
    mf.param_types = vec![Type::Float(FloatKind::F64)];
    mf.return_type = Some(Type::Float(FloatKind::F64));
    let bb0 = mf.entry_block;
    let t_f64 = Value::Temp {
        id: TempId(0),
        ty: Some(Type::Float(FloatKind::F64)),
    };
    let t_f32 = Value::Temp {
        id: TempId(1),
        ty: Some(Type::Float(FloatKind::F32)),
    };
    {
        let block = mf.get_block_mut(bb0).unwrap();
        block.add_statement(Statement::Call {
            target: Some(t_f64.clone()),
            function: Value::Function {
                name: "sqrt".to_string(),
                ty: None,
            },
            args: vec![Value::Variable {
                name: "x".to_string(),
                ty: Some(Type::Float(FloatKind::F64)),
            }],
            span: Span::dummy(),
        });
        block.add_statement(Statement::Call {
            target: Some(t_f32.clone()),
            function: Value::Function {
                name: "__builtin_sqrt".to_string(),
                ty: None,
            },
            args: vec![Value::Temp {
                id: TempId(2),
                ty: Some(Type::Float(FloatKind::F32)),
            }],
            span: Span::dummy(),
        });
        block.set_terminator(Terminator::Return {
            value: Some(t_f64),
            span: Span::dummy(),
        });
    }
    mir.add_function(mf);
    mir.set_main("sqrt_demo".to_string());

    let lir = lower_mir_to_lir(&mir).expect("MIR->LIR lowering failed");
    let func = &lir.functions["sqrt_demo"];
    assert!(
        func.instructions
            .iter()
            .any(|i| matches!(i, Instruction::FloatSqrt { is_f32: false, .. })),
        "Expected FloatSqrt(is_f32=false) for f64 sqrt"
    );
    assert!(
        func.instructions
            .iter()
            .any(|i| matches!(i, Instruction::FloatSqrt { is_f32: true, .. })),
        "Expected FloatSqrt(is_f32=true) for f32 __builtin_sqrt"
    );
}

#[test]
fn test_liveness_guided_caller_save_and_direct_register_args() {
    use karte_lir::pass::instruction_lowering_pass::InstructionLoweringPass;

    // 使用 AArch64 调用约定（argument_registers = [1..=7], return_register = 0, caller_saved = 0..=9, 12..=15）
    let cc = CallingConvention::for_target("aarch64");
    let mut f = LirFunction::new("caller_save_opt".to_string());
    let l_entry = LabelId(1);
    let l_callee = LabelId(200);

    // 仅 Physical(4) 跨越 Call 存活，Physical(3) 作为 Call 的 result 在调用后被使用但不应被保存！
    // 同时参数传递存在交叉置换：arg0 = Physical(2), arg1 = Physical(1)（对应目标 Physical(1), Physical(2)）
    f.instructions = vec![
        Instruction::Label {
            id: l_entry,
            span: Span::dummy(),
        },
        Instruction::Move {
            dst: Register::Physical(4),
            src: Operand::Immediate { value: 99 },
            span: Span::dummy(),
        },
        Instruction::Move {
            dst: Register::Physical(1),
            src: Operand::Immediate { value: 10 },
            span: Span::dummy(),
        },
        Instruction::Move {
            dst: Register::Physical(2),
            src: Operand::Immediate { value: 20 },
            span: Span::dummy(),
        },
        Instruction::Call {
            target: l_callee,
            args: vec![],
            arg_operands: vec![
                Operand::Register {
                    id: Register::Physical(2),
                },
                Operand::Register {
                    id: Register::Physical(1),
                },
            ],
            result: Some(Register::Physical(3)),
            span: Span::dummy(),
        },
        Instruction::Add {
            dst: Register::Physical(0),
            src1: Operand::Register {
                id: Register::Physical(3),
            },
            src2: Operand::Register {
                id: Register::Physical(4),
            },
            span: Span::dummy(),
        },
        Instruction::Return {
            value: Some(Register::Physical(0)),
            span: Span::dummy(),
        },
    ];

    let mut am = AnalysisManager::new();
    am.store_calling_convention(cc.clone());
    let mut pass = InstructionLoweringPass::new();
    let _ = pass.run_on_function(&mut f, &mut am);

    // 1. 不应再盲目保存 14 个寄存器（0 个 StorePair/LoadPair，仅保存 1 个活跃寄存器 p4）
    let pair_ops = f
        .instructions
        .iter()
        .filter(|i| matches!(i, Instruction::StorePair { .. } | Instruction::LoadPair { .. }))
        .count();
    assert_eq!(
        pair_ops, 0,
        "Only 1 live caller-saved register (p4) should be saved, no StorePair/LoadPair needed"
    );

    let sp = Register::Physical(cc.stack_pointer);
    let saved_p4 = f.instructions.iter().any(|i| {
        matches!(
            i,
            Instruction::Store64 {
                addr,
                src: Operand::Register {
                    id: Register::Physical(4)
                },
                ..
            } if *addr == sp
        )
    });
    assert!(saved_p4, "Live caller-saved register p4 must be saved");

    // result 寄存器 p3 绝不应被保存
    let saved_p3 = f.instructions.iter().any(|i| {
        matches!(
            i,
            Instruction::Store64 {
                addr,
                src: Operand::Register {
                    id: Register::Physical(3)
                },
                ..
            } if *addr == sp
        )
    });
    assert!(!saved_p3, "Call result register p3 must NOT be saved across call");

    // 2. 返回值直接 Move p3, p0（不走 [vm_sp - 8] 暂存）
    assert!(
        f.instructions.iter().any(|i| matches!(
            i,
            Instruction::Move {
                dst: Register::Physical(3),
                src: Operand::Register {
                    id: Register::Physical(0)
                },
                ..
            }
        )),
        "Expected direct Move p3, p0 without [vm_sp - 8] roundtrip"
    );

    // 3. 并行复制交换 (p1, p2) <- (p2, p1) 应使用 p0 破环且无栈 push/pop 参数往返
    let jump_idx = f
        .instructions
        .iter()
        .position(|i| matches!(i, Instruction::Jump { target, .. } if *target == l_callee))
        .expect("Call jump missing");
    // 在调用前模拟执行所有 Move，验证 (p1, p2) 被正确交换为 (20, 10)
    let mut regs: HashMap<u8, i64> = HashMap::new();
    for instr in &f.instructions[..jump_idx] {
        if let Instruction::Move {
            dst: Register::Physical(d),
            src,
            ..
        } = instr
        {
            if *d != cc.frame_pointer && *d != cc.stack_pointer {
                let val = match src {
                    Operand::Immediate { value } => *value,
                    Operand::Register {
                        id: Register::Physical(s),
                    } => *regs.get(s).unwrap_or(&0),
                    _ => 0,
                };
                regs.insert(*d, val);
            }
        }
    }
    assert_eq!(regs.get(&1), Some(&20), "Arg 0 (p1) should receive old p2=20");
    assert_eq!(regs.get(&2), Some(&10), "Arg 1 (p2) should receive old p1=10");
}

#[test]
fn test_readonly_struct_param_skips_entry_deep_copy_while_mutated_or_returned_copies() {
    use karte_hir::types::Type;
    use karte_lir::lower::lower_mir_to_lir;
    use karte_mir::{
        MirFunction, MirProgram, MirStructField, MirStructType, Statement, TempId, Terminator,
        Value,
    };

    let vec2_ty = Type::Struct {
        name: "Vec2".to_string(),
        fields: vec![
            karte_hir::types::StructField {
                name: "x".to_string(),
                field_type: Type::Number,
            },
            karte_hir::types::StructField {
                name: "y".to_string(),
                field_type: Type::Number,
            },
        ],
    };

    let mut mir = MirProgram::new();
    mir.struct_types.insert(
        "Vec2".to_string(),
        MirStructType {
            name: "Vec2".to_string(),
            fields: vec![
                MirStructField {
                    name: "x".to_string(),
                    field_type: "number".to_string(),
                },
                MirStructField {
                    name: "y".to_string(),
                    field_type: "number".to_string(),
                },
            ],
        },
    );

    // 1. 只读函数 read_x(v: Vec2) -> number：绝不生成入口深拷贝 Alloc
    let mut ro_fn = MirFunction::new("read_x".to_string(), vec!["v".to_string()]);
    ro_fn.param_types = vec![vec2_ty.clone()];
    ro_fn.return_type = Some(Type::Number);
    {
        let bb = ro_fn.get_block_mut(ro_fn.entry_block).unwrap();
        let t0 = Value::Temp {
            id: TempId(0),
            ty: Some(Type::Number),
        };
        bb.add_statement(Statement::FieldAccess {
            target: t0.clone(),
            object: Value::Variable {
                name: "v".to_string(),
                ty: Some(vec2_ty.clone()),
            },
            field: "x".to_string(),
            span: Span::dummy(),
        });
        bb.set_terminator(Terminator::Return {
            value: Some(t0),
            span: Span::dummy(),
        });
    }
    mir.add_function(ro_fn);

    // 2. 逃逸/修改函数 mutate_x(v: Vec2) -> number：必须生成入口深拷贝 Alloc
    let mut mut_fn = MirFunction::new("mutate_x".to_string(), vec!["v".to_string()]);
    mut_fn.param_types = vec![vec2_ty.clone()];
    mut_fn.return_type = Some(Type::Number);
    {
        let bb = mut_fn.get_block_mut(mut_fn.entry_block).unwrap();
        bb.add_statement(Statement::FieldAssign {
            object: Value::Variable {
                name: "v".to_string(),
                ty: Some(vec2_ty.clone()),
            },
            field: "x".to_string(),
            value: Value::Number {
                value: 42,
                ty: Some(Type::Number),
            },
            span: Span::dummy(),
        });
        bb.set_terminator(Terminator::Return {
            value: Some(Value::Number {
                value: 1,
                ty: Some(Type::Number),
            }),
            span: Span::dummy(),
        });
    }
    mir.add_function(mut_fn);

    let lir = lower_mir_to_lir(&mir).expect("MIR->LIR lowering failed");

    // read_x 不应分配 16 字节 Vec2 深拷贝槽
    let ro_vec2_allocs = lir.functions["read_x"]
        .instructions
        .iter()
        .filter(|i| matches!(i, Instruction::Alloc { size: 16, .. }))
        .count();
    assert_eq!(
        ro_vec2_allocs, 0,
        "Read-only Vec2 param must NOT trigger 16B entry deep-copy Alloc"
    );

    // mutate_x 必须分配 16 字节 Vec2 深拷贝槽以保护调用方的值语义
    let mut_vec2_allocs = lir.functions["mutate_x"]
        .instructions
        .iter()
        .filter(|i| matches!(i, Instruction::Alloc { size: 16, .. }))
        .count();
    assert_eq!(
        mut_vec2_allocs, 1,
        "Mutated Vec2 param MUST still deep-copy on entry to preserve value semantics"
    );
}

#[test]
fn test_zero_arg_constructor_emits_immortal_singleton_load_global() {
    use karte_hir::types::Type;
    use karte_lir::lower::lower_mir_to_lir;
    use karte_mir::{
        MirFunction, MirProgram, MirStructField, MirStructType, Statement, TempId, Terminator,
        Value,
    };

    let mut mir = MirProgram::new();
    let mut mf = MirFunction::new("make_none_and_some".to_string(), vec![]);
    let bb0 = mf.entry_block;
    let t_none = Value::Temp {
        id: TempId(0),
        ty: None,
    };
    let t_some = Value::Temp {
        id: TempId(1),
        ty: None,
    };
    {
        let block = mf.get_block_mut(bb0).unwrap();
        block.add_statement(Statement::Assign {
            target: t_none.clone(),
            source: Value::Constructor {
                name: "None".to_string(),
                args: vec![],
                ty: None,
            },
            span: Span::dummy(),
        });
        block.add_statement(Statement::Assign {
            target: t_some.clone(),
            source: Value::Constructor {
                name: "Some".to_string(),
                args: vec![Value::Number {
                    value: 42,
                    ty: Some(Type::Number),
                }],
                ty: None,
            },
            span: Span::dummy(),
        });
        block.set_terminator(Terminator::Return {
            value: Some(t_none),
            span: Span::dummy(),
        });
    }
    mir.add_function(mf);

    let lir = lower_mir_to_lir(&mir).expect("MIR->LIR lowering failed");
    let func = &lir.functions["make_none_and_some"];

    // 0-arg None 应发射 LoadGlobal("enum_singleton_<tag>")，零 HeapAtomic Alloc
    assert!(
        func.instructions.iter().any(|i| matches!(
            i,
            Instruction::LoadGlobal { name, .. } if name.starts_with("enum_singleton_")
        )),
        "0-arg None constructor should emit LoadGlobal(enum_singleton_<tag>)"
    );
    assert!(
        !func.instructions.iter().any(|i| matches!(
            i,
            Instruction::Alloc {
                allocation_type: AllocationType::HeapAtomic,
                ..
            }
        )),
        "0-arg None must NOT emit HeapAtomic Alloc"
    );
    // 1-arg Some(42) 仍需堆分配
    assert!(
        func.instructions.iter().any(|i| matches!(
            i,
            Instruction::Alloc {
                allocation_type: AllocationType::Heap,
                ..
            }
        )),
        "1-arg Some(42) must still emit Heap Alloc"
    );
}

#[test]
fn test_peephole_address_offset_folding_and_dead_fp_slot_store_elimination() {
    let cc = CallingConvention::for_target("aarch64");
    let fp = Register::Physical(cc.frame_pointer);
    let mut f = LirFunction::new("peephole_offset_and_dead_fp".to_string());
    f.stack_frame_size = 48;
    f.stack_slots
        .set_fp_offset(Register::Virtual(10), -16, 8, 8);
    f.stack_slots
        .set_fp_offset(Register::Virtual(11), -32, 8, 8);

    f.instructions = vec![
        Instruction::Label {
            id: LabelId(1),
            span: Span::dummy(),
        },
        // 死栈槽写入 [FP - 32]（从未被任何 Load 读取且未逃逸）-> 应被消除！
        Instruction::Store64 {
            addr: fp,
            offset: -32,
            src: Operand::Immediate { value: 999 },
            span: Span::dummy(),
        },
        // 活栈槽写入 [FP - 16]（后续会被 Load 读取）-> 必须保留！
        Instruction::Store64 {
            addr: fp,
            offset: -16,
            src: Operand::Immediate { value: 123 },
            span: Span::dummy(),
        },
        // Add + Load64（tmp=p6 随后死亡）-> 折叠为 Load64 p5, [p1 + 16]
        Instruction::Add {
            dst: Register::Physical(6),
            src1: Operand::Register {
                id: Register::Physical(1),
            },
            src2: Operand::Immediate { value: 16 },
            span: Span::dummy(),
        },
        Instruction::Load64 {
            dst: Register::Physical(5),
            addr: Register::Physical(6),
            offset: 0,
            span: Span::dummy(),
        },
        // Add + Load64（tmp=p7 后续仍活跃）-> 绝不可删除 Add
        Instruction::Add {
            dst: Register::Physical(7),
            src1: Operand::Register {
                id: Register::Physical(1),
            },
            src2: Operand::Immediate { value: 8 },
            span: Span::dummy(),
        },
        Instruction::Load64 {
            dst: Register::Physical(8),
            addr: Register::Physical(7),
            offset: 0,
            span: Span::dummy(),
        },
        Instruction::Load64 {
            dst: Register::Physical(9),
            addr: fp,
            offset: -16,
            span: Span::dummy(),
        },
        Instruction::Add {
            dst: Register::Physical(0),
            src1: Operand::Register {
                id: Register::Physical(5),
            },
            src2: Operand::Register {
                id: Register::Physical(7),
            },
            span: Span::dummy(),
        },
        Instruction::Add {
            dst: Register::Physical(0),
            src1: Operand::Register {
                id: Register::Physical(0),
            },
            src2: Operand::Register {
                id: Register::Physical(8),
            },
            span: Span::dummy(),
        },
        Instruction::Add {
            dst: Register::Physical(0),
            src1: Operand::Register {
                id: Register::Physical(0),
            },
            src2: Operand::Register {
                id: Register::Physical(9),
            },
            span: Span::dummy(),
        },
        Instruction::Return {
            value: Some(Register::Physical(0)),
            span: Span::dummy(),
        },
    ];

    let mut am = AnalysisManager::new();
    am.store_calling_convention(cc);
    let mut pass = PeepholeOptimizer::new();
    let _ = pass.run_on_function(&mut f, &mut am);

    // 1. 死 [FP - 32] Store64 已消除，活 [FP - 16] Store64 保留
    assert!(!f
        .instructions
        .iter()
        .any(|i| matches!(i, Instruction::Store64 { addr, offset: -32, .. } if *addr == fp)));
    assert!(f
        .instructions
        .iter()
        .any(|i| matches!(i, Instruction::Store64 { addr, offset: -16, .. } if *addr == fp)));

    // 2. dead tmp p6 折叠为 Load64 p5, [p1 + 16]
    assert!(f.instructions.iter().any(|i| matches!(
        i,
        Instruction::Load64 {
            dst: Register::Physical(5),
            addr: Register::Physical(1),
            offset: 16,
            ..
        }
    )));
    // 3. live tmp p7 的 Add 必须保留
    assert!(f.instructions.iter().any(|i| matches!(
        i,
        Instruction::Add {
            dst: Register::Physical(7),
            ..
        }
    )));
}

#[test]
fn test_escape_promotion_promotes_local_and_loop_local_heap_allocs_only() {
    use karte_lir::pass::escape_promotion::EscapePromotionPass;

    let mut f = LirFunction::new("escape_promo_test".to_string());
    let l_entry = LabelId(1);
    let l_loop = LabelId(2);
    let l_exit = LabelId(3);

    let r_local = f.new_register(); // 非逃逸（经过局部 Stack 临时槽中转）-> 应提升为 Stack
    let r_temp_slot = f.new_register(); // 局部 Stack 临时槽
    let r_reloaded = f.new_register();
    let r_field = f.new_register();
    let r_returned = f.new_register(); // 通过 Return 逃逸 -> 必须保持 HeapAtomic
    let r_loop_local = f.new_register(); // 循环内非逃逸 -> 应提升为 Stack
    let r_loop_val = f.new_register();
    let r_i = f.new_register();

    f.instructions = vec![
        Instruction::Label {
            id: l_entry,
            span: Span::dummy(),
        },
        Instruction::Alloc {
            dst: r_temp_slot,
            size: 8,
            alignment: 8,
            allocation_type: AllocationType::Stack,
            span: Span::dummy(),
        },
        Instruction::Alloc {
            dst: r_local,
            size: 24,
            alignment: 8,
            allocation_type: AllocationType::HeapAtomic,
            span: Span::dummy(),
        },
        Instruction::Store64 {
            addr: r_local,
            offset: 0,
            src: Operand::Immediate { value: 7 },
            span: Span::dummy(),
        },
        // 存入纯局部栈临时槽再读出
        Instruction::Store64 {
            addr: r_temp_slot,
            offset: 0,
            src: Operand::Register { id: r_local },
            span: Span::dummy(),
        },
        Instruction::Load64 {
            dst: r_reloaded,
            addr: r_temp_slot,
            offset: 0,
            span: Span::dummy(),
        },
        Instruction::Load64 {
            dst: r_field,
            addr: r_reloaded,
            offset: 0,
            span: Span::dummy(),
        },
        Instruction::Alloc {
            dst: r_returned,
            size: 24,
            alignment: 8,
            allocation_type: AllocationType::HeapAtomic,
            span: Span::dummy(),
        },
        Instruction::Store64 {
            addr: r_returned,
            offset: 0,
            src: Operand::Register { id: r_field },
            span: Span::dummy(),
        },
        Instruction::Move {
            dst: r_i,
            src: Operand::Immediate { value: 0 },
            span: Span::dummy(),
        },
        Instruction::Jump {
            target: l_loop,
            span: Span::dummy(),
        },
        Instruction::Label {
            id: l_loop,
            span: Span::dummy(),
        },
        Instruction::Compare {
            src1: Operand::Register { id: r_i },
            src2: Operand::Immediate { value: 5 },
            span: Span::dummy(),
        },
        Instruction::JumpGreaterEqual {
            target: l_exit,
            span: Span::dummy(),
        },
        // 循环内局部临时结构体：每次迭代内创建、消费并死亡 -> 安全提升为 Stack
        Instruction::Alloc {
            dst: r_loop_local,
            size: 24,
            alignment: 8,
            allocation_type: AllocationType::HeapAtomic,
            span: Span::dummy(),
        },
        Instruction::Store64 {
            addr: r_loop_local,
            offset: 0,
            src: Operand::Register { id: r_i },
            span: Span::dummy(),
        },
        Instruction::Load64 {
            dst: r_loop_val,
            addr: r_loop_local,
            offset: 0,
            span: Span::dummy(),
        },
        Instruction::Add {
            dst: r_i,
            src1: Operand::Register { id: r_loop_val },
            src2: Operand::Immediate { value: 1 },
            span: Span::dummy(),
        },
        Instruction::Jump {
            target: l_loop,
            span: Span::dummy(),
        },
        Instruction::Label {
            id: l_exit,
            span: Span::dummy(),
        },
        Instruction::Return {
            value: Some(r_returned),
            span: Span::dummy(),
        },
    ];

    let mut am = AnalysisManager::new();
    let mut pass = EscapePromotionPass::new();
    let _ = pass.run_on_function(&mut f, &mut am);

    let alloc_kind = |reg: Register| -> AllocationType {
        f.instructions
            .iter()
            .find_map(|i| match i {
                Instruction::Alloc {
                    dst,
                    allocation_type,
                    ..
                } if *dst == reg => Some(allocation_type.clone()),
                _ => None,
            })
            .expect("Alloc missing")
    };

    assert_eq!(
        alloc_kind(r_local),
        AllocationType::Stack,
        "Non-escaping local HeapAtomic (via temp stack slot) should promote to Stack"
    );
    assert_eq!(
        alloc_kind(r_loop_local),
        AllocationType::Stack,
        "Loop-local non-escaping HeapAtomic should promote to Stack"
    );
    assert_eq!(
        alloc_kind(r_returned),
        AllocationType::HeapAtomic,
        "Returned HeapAtomic must remain on HeapAtomic"
    );
}


// ============================================================================
// Wave 11 性能与正确性回归测试：FloatBranch 融合、溢出实参直接传参、
// Struct SROA、Memory2Reg 循环变量提升、SSA LICM、跨调用寄存器分配
// ============================================================================

#[test]
fn test_float_branch_and_int_compare_branch_fusion_in_peephole() {
    use karte_lir::pass::instruction_info;
    use karte_lir::ComparisonCondition;

    let cc = CallingConvention::for_target("aarch64");
    let r1 = Register::Physical(1);
    let r2 = Register::Physical(2);
    let r_b1 = Register::Physical(9);
    let r_b2 = Register::Physical(10);
    let r_live = Register::Physical(3);
    let r_ib = Register::Physical(11);
    let l_entry = LabelId(1);
    let l_t1 = LabelId(2);
    let l_t2 = LabelId(3);
    let l_t3 = LabelId(4);
    let l_t4 = LabelId(5);

    // 1. 验证 FloatBranch 指令元数据
    let fb_sample = Instruction::FloatBranch {
        condition: ComparisonCondition::LessThan,
        negate: true,
        src1: Operand::Register { id: r1 },
        src2: Operand::Register { id: r2 },
        target: l_t1,
        is_f32: false,
        span: Span::dummy(),
    };
    assert!(instruction_info::is_terminator(&fb_sample));
    assert!(instruction_info::is_conditional_jump(&fb_sample));
    assert_eq!(instruction_info::jump_target(&fb_sample), Some(l_t1));
    assert!(instruction_info::defined_registers(&fb_sample).is_empty());
    assert_eq!(instruction_info::used_registers(&fb_sample), vec![r1, r2]);

    // 2. 测试 PeepholeOptimizer 规则 10a/10b
    let mut f = LirFunction::new("fuse_cmp_branch".to_string());
    f.instructions = vec![
        Instruction::Label {
            id: l_entry,
            span: Span::dummy(),
        },
        // 10a (negate = true): fcmpset lt + cmp 0 + je -> fbranch(LessThan, negate=true)
        Instruction::FloatCompareSet {
            dst: r_b1,
            condition: ComparisonCondition::LessThan,
            src1: Operand::Register { id: r1 },
            src2: Operand::Register { id: r2 },
            is_f32: false,
            span: Span::dummy(),
        },
        Instruction::Compare {
            src1: Operand::Register { id: r_b1 },
            src2: Operand::Immediate { value: 0 },
            span: Span::dummy(),
        },
        Instruction::JumpEqual {
            target: l_t1,
            span: Span::dummy(),
        },
        // 10a (negate = false, f32): fcmpset ge + cmp 0 + jne -> fbranch(GreaterEqual, negate=false, is_f32=true)
        Instruction::FloatCompareSet {
            dst: r_b2,
            condition: ComparisonCondition::GreaterEqual,
            src1: Operand::Register { id: r1 },
            src2: Operand::Register { id: r2 },
            is_f32: true,
            span: Span::dummy(),
        },
        Instruction::Compare {
            src1: Operand::Immediate { value: 0 },
            src2: Operand::Register { id: r_b2 },
            span: Span::dummy(),
        },
        Instruction::JumpNotEqual {
            target: l_t2,
            span: Span::dummy(),
        },
        // 10b (LHS 立即数翻转 + JumpEqual 取反): cmpset lt, #10, r2 (即 10 < r2 <=> r2 > 10) + cmp 0 + je -> cmp r2, #10 + jle
        Instruction::CompareSet {
            dst: r_ib,
            condition: ComparisonCondition::LessThan,
            src1: Operand::Immediate { value: 10 },
            src2: Operand::Register { id: r2 },
            span: Span::dummy(),
        },
        Instruction::Compare {
            src1: Operand::Register { id: r_ib },
            src2: Operand::Immediate { value: 0 },
            span: Span::dummy(),
        },
        Instruction::JumpEqual {
            target: l_t3,
            span: Span::dummy(),
        },
        // 保护测试：r_live 在分支后仍被 Return 读取，绝不能融合删除 FloatCompareSet
        Instruction::FloatCompareSet {
            dst: r_live,
            condition: ComparisonCondition::Equal,
            src1: Operand::Register { id: r1 },
            src2: Operand::Register { id: r2 },
            is_f32: false,
            span: Span::dummy(),
        },
        Instruction::Compare {
            src1: Operand::Register { id: r_live },
            src2: Operand::Immediate { value: 0 },
            span: Span::dummy(),
        },
        Instruction::JumpNotEqual {
            target: l_t4,
            span: Span::dummy(),
        },
        Instruction::Label {
            id: l_t1,
            span: Span::dummy(),
        },
        Instruction::Label {
            id: l_t2,
            span: Span::dummy(),
        },
        Instruction::Label {
            id: l_t3,
            span: Span::dummy(),
        },
        Instruction::Label {
            id: l_t4,
            span: Span::dummy(),
        },
        Instruction::Return {
            value: Some(r_live),
            span: Span::dummy(),
        },
    ];

    let mut am = AnalysisManager::new();
    am.store_calling_convention(cc);
    let mut pass = PeepholeOptimizer::new();
    let _ = pass.run_on_function(&mut f, &mut am);

    // 应生成 2 条 FloatBranch：一条 (LessThan, negate=true, is_f32=false)，一条 (GreaterEqual, negate=false, is_f32=true)
    assert!(f.instructions.iter().any(|i| matches!(
        i,
        Instruction::FloatBranch {
            condition: ComparisonCondition::LessThan,
            negate: true,
            target,
            is_f32: false,
            ..
        } if *target == l_t1
    )));
    assert!(f.instructions.iter().any(|i| matches!(
        i,
        Instruction::FloatBranch {
            condition: ComparisonCondition::GreaterEqual,
            negate: false,
            target,
            is_f32: true,
            ..
        } if *target == l_t2
    )));
    // 整数融合：应消除 CompareSet 并生成 Compare(r2, #10) + JumpLessEqual(l_t3)
    assert!(!f
        .instructions
        .iter()
        .any(|i| matches!(i, Instruction::CompareSet { .. })));
    assert!(f.instructions.iter().any(|i| matches!(
        i,
        Instruction::Compare {
            src1: Operand::Register { id },
            src2: Operand::Immediate { value: 10 },
            ..
        } if *id == r2
    )));
    assert!(f.instructions.iter().any(|i| matches!(
        i,
        Instruction::JumpLessEqual { target, .. } if *target == l_t3
    )));
    // 活跃结果保护：r_live 的 FloatCompareSet 必须保留
    assert!(f.instructions.iter().any(|i| matches!(
        i,
        Instruction::FloatCompareSet { dst, .. } if *dst == r_live
    )));
}

#[test]
fn test_direct_register_args_handles_spilled_fp_slots_and_return_reg() {
    use karte_lir::pass::instruction_lowering_pass::InstructionLoweringPass;
    use karte_lir::pass::register_allocation::{
        AllocationStats, AllocationTargetInfo, RegisterAllocationResult, SpillSlot,
    };

    let cc = CallingConvention::for_target("aarch64");
    let sp = Register::Physical(cc.stack_pointer);
    let fp = Register::Physical(cc.frame_pointer);
    let r0 = Register::Physical(cc.return_register);
    let a0 = Register::Physical(cc.argument_registers[0]);
    let a1 = Register::Physical(cc.argument_registers[1]);
    let a2 = Register::Physical(cc.argument_registers[2]);
    let a3 = Register::Physical(cc.argument_registers[3]);

    let mut f = LirFunction::new("caller_with_spill_arg".to_string());
    let v_spilled = f.new_register();
    f.spill_slot_offsets.insert(1, -24);
    f.stack_frame_size = 32;

    f.instructions = vec![
        Instruction::Label {
            id: LabelId(1),
            span: Span::dummy(),
        },
        // 4 个寄存器参数：
        // arg0 = r0 (return_register), arg1 = a2, arg2 = a1 (置换环 a1<->a2), arg3 = v_spilled ([fp-24])
        Instruction::Call {
            target: LabelId(200),
            args: vec![],
            arg_operands: vec![
                Operand::Register { id: r0 },
                Operand::Register { id: a2 },
                Operand::Register { id: a1 },
                Operand::Register { id: v_spilled },
            ],
            result: Some(r0),
            span: Span::dummy(),
        },
        Instruction::Return {
            value: Some(r0),
            span: Span::dummy(),
        },
    ];

    let mut alloc_map = HashMap::new();
    alloc_map.insert(v_spilled, AllocationTargetInfo::Spill(1));
    let mut spilled = HashMap::new();
    spilled.insert(v_spilled, SpillSlot { slot_id: 1 });
    let ra_res = RegisterAllocationResult {
        register_mapping: HashMap::new(),
        spilled_registers: spilled,
        register_types: HashMap::new(),
        stats: AllocationStats {
            total_virtual_registers: 1,
            allocated_physical_registers: 0,
            spilled_registers: 1,
            register_pressure: 1,
        },
        allocation_map: alloc_map,
    };

    let mut am = AnalysisManager::new();
    am.store_calling_convention(cc);
    am.store_result("register-allocation".to_string(), Box::new(ra_res));

    let mut lower = InstructionLoweringPass::new();
    let _ = lower.run_on_function(&mut f, &mut am);

    // 1. 绝不回退至虚拟栈参数压栈：对 sp 减 16 的次数应仅为 1（压入返回地址）
    let sp_push_count = f
        .instructions
        .iter()
        .filter(|i| {
            matches!(
                i,
                Instruction::Sub {
                    dst,
                    src1: Operand::Register { id },
                    src2: Operand::Immediate { value: 16 },
                    ..
                } if *dst == sp && *id == sp
            )
        })
        .count();
    assert_eq!(
        sp_push_count, 1,
        "Direct register arg lowering must handle spilled & r0 args without stack push/pop fallback"
    );

    // 2. 必须存在直接从 [fp - 24] 载入到第 4 个参数寄存器 a3 的 Load64，且位于 a0 <- r0 之后
    let load_spill_pos = f
        .instructions
        .iter()
        .position(|i| {
            matches!(
                i,
                Instruction::Load64 {
                    dst,
                    addr,
                    offset: -24,
                    ..
                } if *dst == a3 && *addr == fp
            )
        })
        .expect("Expected direct Load64 a3, [fp - 24] for spilled arg");
    let move_r0_pos = f
        .instructions
        .iter()
        .position(|i| {
            matches!(
                i,
                Instruction::Move {
                    dst,
                    src: Operand::Register { id },
                    ..
                } if *dst == a0 && *id == r0
            )
        })
        .expect("Expected direct Move a0, r0");
    assert!(
        move_r0_pos < load_spill_pos,
        "Register moves (including r0) must run before spilled [fp-off] loads"
    );
}

#[test]
fn test_sroa_decomposes_vec3_struct_and_mem2reg_promotes_to_registers() {
    use karte_lir::pass::sroa::SroaPass;
    use karte_lir::pass::{Memory2RegPass, SsaConstructionPass};

    let mut f = LirFunction::new("sroa_vec3_test".to_string());
    let l_entry = LabelId(1);
    let r_vec = f.new_register();
    let r_ptr_slot = f.new_register();
    let r_ptr_reload = f.new_register();
    let r_addr_y = f.new_register();
    let r_lx = f.new_register();
    let r_ly = f.new_register();
    let r_lz = f.new_register();
    let r_sum1 = f.new_register();
    let r_sum2 = f.new_register();
    // 另一个逃逸结构体（传入 Call），SROA 必须保持原样
    let r_escaped = f.new_register();
    let r_call_res = f.new_register();
    let r_final = f.new_register();

    f.instructions = vec![
        Instruction::Label {
            id: l_entry,
            span: Span::dummy(),
        },
        Instruction::Alloc {
            dst: r_vec,
            size: 24,
            alignment: 8,
            allocation_type: AllocationType::Stack,
            span: Span::dummy(),
        },
        Instruction::Alloc {
            dst: r_ptr_slot,
            size: 8,
            alignment: 8,
            allocation_type: AllocationType::Stack,
            span: Span::dummy(),
        },
        // 存入纯局部指针暂存槽（Stack-First 典型模式）
        Instruction::Store64 {
            addr: r_ptr_slot,
            offset: 0,
            src: Operand::Register { id: r_vec },
            span: Span::dummy(),
        },
        // 字段 0 直接写
        Instruction::Store64 {
            addr: r_vec,
            offset: 0,
            src: Operand::Immediate { value: 10 },
            span: Span::dummy(),
        },
        // 字段 8 通过 Add(ptr, #8) 写读
        Instruction::Add {
            dst: r_addr_y,
            src1: Operand::Register { id: r_vec },
            src2: Operand::Immediate { value: 8 },
            span: Span::dummy(),
        },
        Instruction::Store64 {
            addr: r_addr_y,
            offset: 0,
            src: Operand::Immediate { value: 20 },
            span: Span::dummy(),
        },
        // 字段 16 通过暂存槽重载指针写读
        Instruction::Load64 {
            dst: r_ptr_reload,
            addr: r_ptr_slot,
            offset: 0,
            span: Span::dummy(),
        },
        Instruction::Store64 {
            addr: r_ptr_reload,
            offset: 16,
            src: Operand::Immediate { value: 30 },
            span: Span::dummy(),
        },
        Instruction::Load64 {
            dst: r_lx,
            addr: r_vec,
            offset: 0,
            span: Span::dummy(),
        },
        Instruction::Load64 {
            dst: r_ly,
            addr: r_addr_y,
            offset: 0,
            span: Span::dummy(),
        },
        Instruction::Load64 {
            dst: r_lz,
            addr: r_ptr_reload,
            offset: 16,
            span: Span::dummy(),
        },
        Instruction::Add {
            dst: r_sum1,
            src1: Operand::Register { id: r_lx },
            src2: Operand::Register { id: r_ly },
            span: Span::dummy(),
        },
        Instruction::Add {
            dst: r_sum2,
            src1: Operand::Register { id: r_sum1 },
            src2: Operand::Register { id: r_lz },
            span: Span::dummy(),
        },
        // 逃逸结构体：传给 Call，绝不能被 SROA 拆解
        Instruction::Alloc {
            dst: r_escaped,
            size: 24,
            alignment: 8,
            allocation_type: AllocationType::Stack,
            span: Span::dummy(),
        },
        Instruction::Store64 {
            addr: r_escaped,
            offset: 0,
            src: Operand::Immediate { value: 99 },
            span: Span::dummy(),
        },
        Instruction::Call {
            target: LabelId(99),
            args: vec![],
            arg_operands: vec![Operand::Register { id: r_escaped }],
            result: Some(r_call_res),
            span: Span::dummy(),
        },
        Instruction::Add {
            dst: r_final,
            src1: Operand::Register { id: r_sum2 },
            src2: Operand::Register { id: r_call_res },
            span: Span::dummy(),
        },
        Instruction::Return {
            value: Some(r_final),
            span: Span::dummy(),
        },
    ];

    let mut am = AnalysisManager::new();
    let mut sroa = SroaPass::new();
    assert!(matches!(
        sroa.run_on_function(&mut f, &mut am),
        karte_lir::pass::PassResult::Changed
    ));

    // 原 r_vec (24B) 与 r_ptr_slot (8B) 应被移除，仅剩 r_escaped (24B) 与 3 个新的 8B 标量字段槽
    assert!(!f
        .instructions
        .iter()
        .any(|i| matches!(i, Instruction::Alloc { dst, .. } if *dst == r_vec || *dst == r_ptr_slot)));
    assert!(f
        .instructions
        .iter()
        .any(|i| matches!(i, Instruction::Alloc { dst, size: 24, .. } if *dst == r_escaped)));

    // 紧接着跑 CFG + SSA + Memory2Reg：所有 3 个标量字段槽应 100% 提升至寄存器（仅剩 r_escaped 的 1 个 Alloc）
    let cfg = ControlFlowAnalysis::new()
        .analyze_function(&f, &am)
        .unwrap();
    am.store_result("cfg".to_string(), cfg);
    let mut ssa = SsaConstructionPass::new();
    let _ = ssa.run_on_function(&mut f, &mut am);
    let cfg2 = ControlFlowAnalysis::new()
        .analyze_function(&f, &am)
        .unwrap();
    am.store_result("cfg".to_string(), cfg2);
    let mut m2r = Memory2RegPass::new();
    let _ = m2r.run_on_function(&mut f, &mut am);

    let remaining_allocs: Vec<Register> = f
        .instructions
        .iter()
        .filter_map(|i| match i {
            Instruction::Alloc { dst, .. } => Some(*dst),
            _ => None,
        })
        .collect();
    assert_eq!(
        remaining_allocs,
        vec![r_escaped],
        "All 3 SROA scalar fields of r_vec must be promoted by Memory2Reg, leaving only r_escaped"
    );
}

#[test]
fn test_mem2reg_promotes_loop_carried_vars_mutated_inside_nested_if_and_loaded_from_struct() {
    use karte_lir::pass::pipeline_invariants::PipelineVerifyPass;
    use karte_lir::pass::{Memory2RegPass, SsaConstructionPass};

    // 模拟 hit_world：
    //   let mut i = 0; let mut closest = 1000; let mut hit = 0;
    //   while i < 24 {
    //       if i == 5 { let t = rec.t; closest = t; hit = 1; }
    //       i = i + 1;
    //   }
    //   return closest + hit;
    let mut f = LirFunction::new("hit_world_mem2reg".to_string());
    let l_entry = LabelId(1);
    let l_hdr = LabelId(2);
    let l_body = LabelId(3);
    let l_then = LabelId(4);
    let l_latch = LabelId(5);
    let l_exit = LabelId(6);

    let s_i = f.new_register();
    let s_closest = f.new_register();
    let s_hit = f.new_register();
    let s_rec = f.new_register(); // 不可提升的结构体栈槽（传递给 Call）
    let r_i1 = f.new_register();
    let r_i2 = f.new_register();
    let r_rec_t = f.new_register();
    let r_i3 = f.new_register();
    let r_i_next = f.new_register();
    let r_c_out = f.new_register();
    let r_h_out = f.new_register();
    let r_ret = f.new_register();

    f.instructions = vec![
        Instruction::Label {
            id: l_entry,
            span: Span::dummy(),
        },
        Instruction::Alloc {
            dst: s_i,
            size: 8,
            alignment: 8,
            allocation_type: AllocationType::Stack,
            span: Span::dummy(),
        },
        Instruction::Alloc {
            dst: s_closest,
            size: 8,
            alignment: 8,
            allocation_type: AllocationType::Stack,
            span: Span::dummy(),
        },
        Instruction::Alloc {
            dst: s_hit,
            size: 8,
            alignment: 8,
            allocation_type: AllocationType::Stack,
            span: Span::dummy(),
        },
        Instruction::Alloc {
            dst: s_rec,
            size: 24,
            alignment: 8,
            allocation_type: AllocationType::Stack,
            span: Span::dummy(),
        },
        Instruction::Store64 {
            addr: s_i,
            offset: 0,
            src: Operand::Immediate { value: 0 },
            span: Span::dummy(),
        },
        Instruction::Store64 {
            addr: s_closest,
            offset: 0,
            src: Operand::Immediate { value: 1000 },
            span: Span::dummy(),
        },
        Instruction::Store64 {
            addr: s_hit,
            offset: 0,
            src: Operand::Immediate { value: 0 },
            span: Span::dummy(),
        },
        Instruction::Store64 {
            addr: s_rec,
            offset: 0,
            src: Operand::Immediate { value: 42 },
            span: Span::dummy(),
        },
        Instruction::Jump {
            target: l_hdr,
            span: Span::dummy(),
        },
        // Loop header
        Instruction::Label {
            id: l_hdr,
            span: Span::dummy(),
        },
        Instruction::Load64 {
            dst: r_i1,
            addr: s_i,
            offset: 0,
            span: Span::dummy(),
        },
        Instruction::Compare {
            src1: Operand::Register { id: r_i1 },
            src2: Operand::Immediate { value: 24 },
            span: Span::dummy(),
        },
        Instruction::JumpGreaterEqual {
            target: l_exit,
            span: Span::dummy(),
        },
        Instruction::Jump {
            target: l_body,
            span: Span::dummy(),
        },
        // Loop body
        Instruction::Label {
            id: l_body,
            span: Span::dummy(),
        },
        Instruction::Call {
            target: LabelId(88),
            args: vec![],
            arg_operands: vec![Operand::Register { id: s_rec }],
            result: None,
            span: Span::dummy(),
        },
        Instruction::Load64 {
            dst: r_i2,
            addr: s_i,
            offset: 0,
            span: Span::dummy(),
        },
        Instruction::Compare {
            src1: Operand::Register { id: r_i2 },
            src2: Operand::Immediate { value: 5 },
            span: Span::dummy(),
        },
        Instruction::JumpNotEqual {
            target: l_latch,
            span: Span::dummy(),
        },
        Instruction::Jump {
            target: l_then,
            span: Span::dummy(),
        },
        // Nested if-then inside loop: reads rec.t from non-promotable s_rec and stores into s_closest
        Instruction::Label {
            id: l_then,
            span: Span::dummy(),
        },
        Instruction::Load64 {
            dst: r_rec_t,
            addr: s_rec,
            offset: 0,
            span: Span::dummy(),
        },
        Instruction::Store64 {
            addr: s_closest,
            offset: 0,
            src: Operand::Register { id: r_rec_t },
            span: Span::dummy(),
        },
        Instruction::Store64 {
            addr: s_hit,
            offset: 0,
            src: Operand::Immediate { value: 1 },
            span: Span::dummy(),
        },
        Instruction::Jump {
            target: l_latch,
            span: Span::dummy(),
        },
        // Loop latch
        Instruction::Label {
            id: l_latch,
            span: Span::dummy(),
        },
        Instruction::Load64 {
            dst: r_i3,
            addr: s_i,
            offset: 0,
            span: Span::dummy(),
        },
        Instruction::Add {
            dst: r_i_next,
            src1: Operand::Register { id: r_i3 },
            src2: Operand::Immediate { value: 1 },
            span: Span::dummy(),
        },
        Instruction::Store64 {
            addr: s_i,
            offset: 0,
            src: Operand::Register { id: r_i_next },
            span: Span::dummy(),
        },
        Instruction::Jump {
            target: l_hdr,
            span: Span::dummy(),
        },
        // Exit
        Instruction::Label {
            id: l_exit,
            span: Span::dummy(),
        },
        Instruction::Load64 {
            dst: r_c_out,
            addr: s_closest,
            offset: 0,
            span: Span::dummy(),
        },
        Instruction::Load64 {
            dst: r_h_out,
            addr: s_hit,
            offset: 0,
            span: Span::dummy(),
        },
        Instruction::Add {
            dst: r_ret,
            src1: Operand::Register { id: r_c_out },
            src2: Operand::Register { id: r_h_out },
            span: Span::dummy(),
        },
        Instruction::Return {
            value: Some(r_ret),
            span: Span::dummy(),
        },
    ];

    let mut am = AnalysisManager::new();
    let cfg = ControlFlowAnalysis::new()
        .analyze_function(&f, &am)
        .unwrap();
    am.store_result("cfg".to_string(), cfg);
    let mut ssa = SsaConstructionPass::new();
    let _ = ssa.run_on_function(&mut f, &mut am);
    let cfg2 = ControlFlowAnalysis::new()
        .analyze_function(&f, &am)
        .unwrap();
    am.store_result("cfg".to_string(), cfg2);
    let mut m2r = Memory2RegPass::new();
    let _ = m2r.run_on_function(&mut f, &mut am);

    // 必须通过严格的 AfterMemory2Reg invariant check 与 PostSsa Verifier
    let mut pv = PipelineVerifyPass::after_memory2reg();
    assert!(!matches!(
        pv.run_on_function(&mut f, &mut am),
        karte_lir::pass::PassResult::Failed(_)
    ));
    verify_lir_function(&f, VerifyStage::Ssa)
        .expect("Promoted loop variables must satisfy strict PostSsa verification");

    // s_i, s_closest, s_hit 全部提升为 SSA Phi；仅逃逸的 s_rec 保留 Alloc
    let remaining_allocs: Vec<Register> = f
        .instructions
        .iter()
        .filter_map(|i| match i {
            Instruction::Alloc { dst, .. } => Some(*dst),
            _ => None,
        })
        .collect();
    assert_eq!(
        remaining_allocs,
        vec![s_rec],
        "All three loop variables (i, closest, hit) must be promoted to SSA registers"
    );

    let phi_count = f
        .instructions
        .iter()
        .filter(|i| matches!(i, Instruction::Phi { .. }))
        .count();
    assert!(
        phi_count >= 5,
        "Expected Phis at loop header (i, closest, hit) and latch (closest, hit), got {}",
        phi_count
    );
}

#[test]
fn test_licm_hoists_pure_invariants_and_readonly_loads_but_respects_div_and_mem_writes() {
    use karte_lir::pass::licm::LicmPass;

    // 场景 A：只读循环（preheader 先解引用 p_ray，header 读 [p_spheres + 8]，body 读 [p_ray + 16] + 链式不变算术 + 陷阱 Div）
    let mut f_ro = LirFunction::new_with_params("licm_readonly_loop".to_string(), 4);
    let p_spheres = f_ro.parameter_registers[0];
    let p_ray = f_ro.parameter_registers[1];
    let p_a = f_ro.parameter_registers[2];
    let p_b = f_ro.parameter_registers[3];
    let l_pre = LabelId(1);
    let l_hdr = LabelId(2);
    let l_body = LabelId(3);
    let l_exit = LabelId(4);

    let r_ray_dir = f_ro.new_register();
    let r_i = f_ro.new_register();
    let r_acc = f_ro.new_register();
    let r_len = f_ro.new_register();
    let r_ray_x = f_ro.new_register();
    let r_inv1 = f_ro.new_register();
    let r_inv2 = f_ro.new_register();
    let r_div_trap = f_ro.new_register();
    let r_sum1 = f_ro.new_register();
    let r_sum2 = f_ro.new_register();
    let r_acc_next = f_ro.new_register();
    let r_i_next = f_ro.new_register();

    f_ro.instructions = vec![
        Instruction::Label {
            id: l_pre,
            span: Span::dummy(),
        },
        Instruction::Load64 {
            dst: r_ray_dir,
            addr: p_ray,
            offset: 0,
            span: Span::dummy(),
        },
        Instruction::Jump {
            target: l_hdr,
            span: Span::dummy(),
        },
        Instruction::Label {
            id: l_hdr,
            span: Span::dummy(),
        },
        Instruction::Phi {
            dst: r_i,
            incoming: vec![
                (l_pre, Operand::Immediate { value: 0 }),
                (l_body, Operand::Register { id: r_i_next }),
            ],
            span: Span::dummy(),
        },
        Instruction::Phi {
            dst: r_acc,
            incoming: vec![
                (l_pre, Operand::Register { id: r_ray_dir }),
                (l_body, Operand::Register { id: r_acc_next }),
            ],
            span: Span::dummy(),
        },
        // 循环头不变加载 -> 必须外提
        Instruction::Load64 {
            dst: r_len,
            addr: p_spheres,
            offset: 8,
            span: Span::dummy(),
        },
        Instruction::Compare {
            src1: Operand::Register { id: r_i },
            src2: Operand::Register { id: r_len },
            span: Span::dummy(),
        },
        Instruction::JumpGreaterEqual {
            target: l_exit,
            span: Span::dummy(),
        },
        Instruction::Jump {
            target: l_body,
            span: Span::dummy(),
        },
        Instruction::Label {
            id: l_body,
            span: Span::dummy(),
        },
        // 循环体只读加载（p_ray 已在 preheader 解引用）-> 必须外提
        Instruction::Load64 {
            dst: r_ray_x,
            addr: p_ray,
            offset: 16,
            span: Span::dummy(),
        },
        // 链式纯不变计算 -> 必须外提
        Instruction::Add {
            dst: r_inv1,
            src1: Operand::Register { id: p_a },
            src2: Operand::Register { id: p_b },
            span: Span::dummy(),
        },
        Instruction::Mul {
            dst: r_inv2,
            src1: Operand::Register { id: r_inv1 },
            src2: Operand::Register { id: r_ray_x },
            span: Span::dummy(),
        },
        // 整数除法可能除零陷阱 -> 绝不可外提
        Instruction::Div {
            dst: r_div_trap,
            src1: Operand::Register { id: p_a },
            src2: Operand::Register { id: p_b },
            span: Span::dummy(),
        },
        Instruction::Add {
            dst: r_sum1,
            src1: Operand::Register { id: r_acc },
            src2: Operand::Register { id: r_inv2 },
            span: Span::dummy(),
        },
        Instruction::Add {
            dst: r_sum2,
            src1: Operand::Register { id: r_sum1 },
            src2: Operand::Register { id: r_div_trap },
            span: Span::dummy(),
        },
        Instruction::Move {
            dst: r_acc_next,
            src: Operand::Register { id: r_sum2 },
            span: Span::dummy(),
        },
        Instruction::Add {
            dst: r_i_next,
            src1: Operand::Register { id: r_i },
            src2: Operand::Immediate { value: 1 },
            span: Span::dummy(),
        },
        Instruction::Jump {
            target: l_hdr,
            span: Span::dummy(),
        },
        Instruction::Label {
            id: l_exit,
            span: Span::dummy(),
        },
        Instruction::Return {
            value: Some(r_acc),
            span: Span::dummy(),
        },
    ];

    let mut am = AnalysisManager::new();
    let cfg = ControlFlowAnalysis::new()
        .analyze_function(&f_ro, &am)
        .unwrap();
    am.store_result("cfg".to_string(), cfg);
    let mut licm = LicmPass::new();
    assert!(matches!(
        licm.run_on_function(&mut f_ro, &mut am),
        karte_lir::pass::PassResult::Changed
    ));

    let hdr_pos = f_ro
        .instructions
        .iter()
        .position(|i| matches!(i, Instruction::Label { id, .. } if *id == l_hdr))
        .unwrap();
    let def_pos = |reg: Register| -> usize {
        f_ro.instructions
            .iter()
            .position(|i| karte_lir::pass::instruction_info::defined_registers(i).contains(&reg))
            .expect("def missing")
    };

    assert!(def_pos(r_len) < hdr_pos, "r_len load must be hoisted before loop header");
    assert!(def_pos(r_ray_x) < hdr_pos, "r_ray_x load must be hoisted before loop header");
    assert!(def_pos(r_inv1) < hdr_pos, "r_inv1 add must be hoisted before loop header");
    assert!(def_pos(r_inv2) < hdr_pos, "r_inv2 mul must be hoisted before loop header");
    assert!(def_pos(r_inv1) < def_pos(r_inv2), "Hoisted chain must preserve topological order");
    assert!(def_pos(r_div_trap) > hdr_pos, "Trapping integer Div must NOT be hoisted out of loop");

    // 场景 B：循环体含 Store64 写入内存 -> Load64 绝不能外提，纯 Add 仍可外提
    let mut f_rw = LirFunction::new_with_params("licm_memwrite_loop".to_string(), 3);
    let pw = f_rw.parameter_registers[0];
    let pa = f_rw.parameter_registers[1];
    let pb = f_rw.parameter_registers[2];
    let ri = f_rw.new_register();
    let ri_next = f_rw.new_register();
    let r_ld = f_rw.new_register();
    let r_pure = f_rw.new_register();
    let r_v = f_rw.new_register();
    f_rw.instructions = vec![
        Instruction::Label {
            id: LabelId(10),
            span: Span::dummy(),
        },
        Instruction::Jump {
            target: LabelId(11),
            span: Span::dummy(),
        },
        Instruction::Label {
            id: LabelId(11),
            span: Span::dummy(),
        },
        Instruction::Phi {
            dst: ri,
            incoming: vec![
                (LabelId(10), Operand::Immediate { value: 0 }),
                (LabelId(11), Operand::Register { id: ri_next }),
            ],
            span: Span::dummy(),
        },
        Instruction::Load64 {
            dst: r_ld,
            addr: pw,
            offset: 0,
            span: Span::dummy(),
        },
        Instruction::Add {
            dst: r_pure,
            src1: Operand::Register { id: pa },
            src2: Operand::Register { id: pb },
            span: Span::dummy(),
        },
        Instruction::Add {
            dst: r_v,
            src1: Operand::Register { id: r_ld },
            src2: Operand::Register { id: r_pure },
            span: Span::dummy(),
        },
        Instruction::Store64 {
            addr: pw,
            offset: 0,
            src: Operand::Register { id: r_v },
            span: Span::dummy(),
        },
        Instruction::Add {
            dst: ri_next,
            src1: Operand::Register { id: ri },
            src2: Operand::Immediate { value: 1 },
            span: Span::dummy(),
        },
        Instruction::Compare {
            src1: Operand::Register { id: ri_next },
            src2: Operand::Immediate { value: 10 },
            span: Span::dummy(),
        },
        Instruction::JumpLess {
            target: LabelId(11),
            span: Span::dummy(),
        },
        Instruction::Return {
            value: Some(r_v),
            span: Span::dummy(),
        },
    ];

    let mut am2 = AnalysisManager::new();
    let cfg_rw = ControlFlowAnalysis::new()
        .analyze_function(&f_rw, &am2)
        .unwrap();
    am2.store_result("cfg".to_string(), cfg_rw);
    let mut licm2 = LicmPass::new();
    let _ = licm2.run_on_function(&mut f_rw, &mut am2);

    let hdr2 = f_rw
        .instructions
        .iter()
        .position(|i| matches!(i, Instruction::Label { id: LabelId(11), .. }))
        .unwrap();
    let ld_pos = f_rw
        .instructions
        .iter()
        .position(|i| matches!(i, Instruction::Load64 { dst, .. } if *dst == r_ld))
        .unwrap();
    let pure_pos = f_rw
        .instructions
        .iter()
        .position(|i| matches!(i, Instruction::Add { dst, .. } if *dst == r_pure))
        .unwrap();
    assert!(pure_pos < hdr2, "Pure Add must be hoisted even when loop writes memory");
    assert!(ld_pos > hdr2, "Load64 must NOT be hoisted when loop writes memory");

    // 场景 C：内联 MemLoad64 / MemStore64 不再破坏 caller-saved 寄存器，且 MemLoad64 不破坏内存
    use karte_lir::pass::instruction_info;
    let ml = Instruction::MemLoad64 {
        dst: Register::Virtual(1),
        addr: Register::Virtual(2),
        span: Span::dummy(),
    };
    let ms = Instruction::MemStore64 {
        addr: Register::Virtual(2),
        value: Register::Virtual(1),
        span: Span::dummy(),
    };
    assert!(!instruction_info::clobbers_caller_saved_registers(&ml));
    assert!(!instruction_info::clobbers_caller_saved_registers(&ms));
    assert!(!instruction_info::clobbers_memory(&ml));
    assert!(instruction_info::writes_memory(&ms));
}

#[test]
fn test_linear_scan_prefers_callee_saved_across_calls_and_reuses_dead_call_args() {
    let cc = CallingConvention::for_target("aarch64");
    let mut f = LirFunction::new("call_reg_reuse_and_callee_pref".to_string());
    let l_entry = LabelId(1);
    let r_long = f.new_register();
    let mut instrs = vec![
        Instruction::Label {
            id: l_entry,
            span: Span::dummy(),
        },
        // r_long 跨越全部 8 次 Call -> 应优先分配 callee-saved 寄存器
        Instruction::Move {
            dst: r_long,
            src: Operand::Immediate { value: 100 },
            span: Span::dummy(),
        },
    ];

    // 连续 8 次 4 参数 Call（32 个独立的实参虚拟寄存器），每次调用后实参即死亡：
    // 无 legacy `protected_no_reuse` 锁死，全部应零溢出复用物理寄存器！
    let mut acc = r_long;
    for k in 0..8 {
        let a0 = f.new_register();
        let a1 = f.new_register();
        let a2 = f.new_register();
        let a3 = f.new_register();
        let res = f.new_register();
        let next_acc = f.new_register();
        instrs.push(Instruction::Move {
            dst: a0,
            src: Operand::Immediate { value: k * 4 + 1 },
            span: Span::dummy(),
        });
        instrs.push(Instruction::Move {
            dst: a1,
            src: Operand::Immediate { value: k * 4 + 2 },
            span: Span::dummy(),
        });
        instrs.push(Instruction::Move {
            dst: a2,
            src: Operand::Immediate { value: k * 4 + 3 },
            span: Span::dummy(),
        });
        instrs.push(Instruction::Move {
            dst: a3,
            src: Operand::Immediate { value: k * 4 + 4 },
            span: Span::dummy(),
        });
        instrs.push(Instruction::Call {
            target: LabelId(500),
            args: vec![],
            arg_operands: vec![
                Operand::Register { id: a0 },
                Operand::Register { id: a1 },
                Operand::Register { id: a2 },
                Operand::Register { id: a3 },
            ],
            result: Some(res),
            span: Span::dummy(),
        });
        instrs.push(Instruction::Add {
            dst: next_acc,
            src1: Operand::Register { id: acc },
            src2: Operand::Register { id: res },
            span: Span::dummy(),
        });
        acc = next_acc;
    }

    let r_final = f.new_register();
    instrs.push(Instruction::Add {
        dst: r_final,
        src1: Operand::Register { id: acc },
        src2: Operand::Register { id: r_long },
        span: Span::dummy(),
    });
    instrs.push(Instruction::Return {
        value: Some(r_final),
        span: Span::dummy(),
    });
    f.instructions = instrs;

    let mut am = AnalysisManager::new();
    am.store_calling_convention(cc.clone());
    let mut ra = LinearScanRegisterAllocation::new();
    let _ = ra.run_on_function(&mut f, &mut am);

    let ra_res = am
        .get_result::<karte_lir::pass::register_allocation::RegisterAllocationResult>(
            "register-allocation",
        )
        .expect("Missing register-allocation result");

    assert_eq!(
        ra_res.stats.spilled_registers, 0,
        "Sequential dead Call args must reuse physical registers with zero spills"
    );
    let long_phys = ra_res
        .register_mapping
        .get(&r_long)
        .copied()
        .expect("r_long should be in a physical register");
    assert!(
        cc.callee_saved.contains(&long_phys),
        "Register live across Calls should prefer a callee-saved register, got r{}",
        long_phys
    );
}


// ============================================================================
// Wave 12 性能与正确性回归测试：常量单例跳转穿透、MIR-Phi 栈槽提升、
// 跨新鲜 Alloc 的只读参数 LICM、非破坏内联 Alloc/evidence_lookup + FP 0.0 化简
// ============================================================================

#[test]
fn test_jump_threading_threads_enum_singleton_bypassing_tag_dispatch() {
    use karte_lir::pass::jump_threading::JumpThreadingPass;

    let mut f = LirFunction::new_with_params("singleton_thread_test".to_string(), 1);
    let p_cond = f.parameter_registers[0];
    let l_entry = LabelId(1);
    let l_miss = LabelId(2);
    let l_hit = LabelId(3);
    let l_disp = LabelId(4);
    let l_check4 = LabelId(5);
    let l_some = LabelId(6);
    let l_none = LabelId(7);

    let r_none = f.new_register();
    let r_some = f.new_register();
    let r_opt = f.new_register();
    let r_t1 = f.new_register();
    let r_t2 = f.new_register();
    let r_payload = f.new_register();
    let r_zero = f.new_register();

    f.instructions = vec![
        Instruction::Label {
            id: l_entry,
            span: Span::dummy(),
        },
        Instruction::Compare {
            src1: Operand::Register { id: p_cond },
            src2: Operand::Immediate { value: 0 },
            span: Span::dummy(),
        },
        Instruction::JumpEqual {
            target: l_miss,
            span: Span::dummy(),
        },
        Instruction::Jump {
            target: l_hit,
            span: Span::dummy(),
        },
        // Miss 路径：加载不可变单例 enum_singleton_4 并跳至分派块
        Instruction::Label {
            id: l_miss,
            span: Span::dummy(),
        },
        Instruction::LoadGlobal {
            dst: r_none,
            name: "enum_singleton_4".to_string(),
            span: Span::dummy(),
        },
        Instruction::Jump {
            target: l_disp,
            span: Span::dummy(),
        },
        // Hit 路径：分配 Some(42) (tag=3) 并跳至分派块
        Instruction::Label {
            id: l_hit,
            span: Span::dummy(),
        },
        Instruction::Alloc {
            dst: r_some,
            size: 16,
            alignment: 8,
            allocation_type: AllocationType::Heap,
            span: Span::dummy(),
        },
        Instruction::Store64 {
            addr: r_some,
            offset: 0,
            src: Operand::Immediate { value: 3 },
            span: Span::dummy(),
        },
        Instruction::Store64 {
            addr: r_some,
            offset: 8,
            src: Operand::Immediate { value: 42 },
            span: Span::dummy(),
        },
        Instruction::Jump {
            target: l_disp,
            span: Span::dummy(),
        },
        // 标签分派块：读取 [r_opt + 0] 依次比对 3 (Some) 与 4 (None)
        Instruction::Label {
            id: l_disp,
            span: Span::dummy(),
        },
        Instruction::Phi {
            dst: r_opt,
            incoming: vec![
                (l_miss, Operand::Register { id: r_none }),
                (l_hit, Operand::Register { id: r_some }),
            ],
            span: Span::dummy(),
        },
        Instruction::Load64 {
            dst: r_t1,
            addr: r_opt,
            offset: 0,
            span: Span::dummy(),
        },
        Instruction::Compare {
            src1: Operand::Register { id: r_t1 },
            src2: Operand::Immediate { value: 3 },
            span: Span::dummy(),
        },
        Instruction::JumpEqual {
            target: l_some,
            span: Span::dummy(),
        },
        Instruction::Label {
            id: l_check4,
            span: Span::dummy(),
        },
        Instruction::Load64 {
            dst: r_t2,
            addr: r_opt,
            offset: 0,
            span: Span::dummy(),
        },
        Instruction::Compare {
            src1: Operand::Register { id: r_t2 },
            src2: Operand::Immediate { value: 4 },
            span: Span::dummy(),
        },
        Instruction::JumpEqual {
            target: l_none,
            span: Span::dummy(),
        },
        Instruction::Label {
            id: l_some,
            span: Span::dummy(),
        },
        Instruction::Load64 {
            dst: r_payload,
            addr: r_opt,
            offset: 8,
            span: Span::dummy(),
        },
        Instruction::Return {
            value: Some(r_payload),
            span: Span::dummy(),
        },
        Instruction::Label {
            id: l_none,
            span: Span::dummy(),
        },
        Instruction::Move {
            dst: r_zero,
            src: Operand::Immediate { value: 0 },
            span: Span::dummy(),
        },
        Instruction::Return {
            value: Some(r_zero),
            span: Span::dummy(),
        },
    ];

    let mut am = AnalysisManager::new();
    let cfg = ControlFlowAnalysis::new()
        .analyze_function(&f, &am)
        .unwrap();
    am.store_result("cfg".to_string(), cfg);

    let mut pass = JumpThreadingPass::new();
    assert!(matches!(
        pass.run_on_function(&mut f, &mut am),
        karte_lir::pass::PassResult::Changed
    ));

    // 1. 死 LoadGlobal("enum_singleton_4") 应被彻底消除
    assert!(
        !f.instructions
            .iter()
            .any(|i| matches!(i, Instruction::LoadGlobal { name, .. } if name == "enum_singleton_4")),
        "Dead enum_singleton_4 load must be removed after threading"
    );
    // 2. Entry 条件分支或 l_miss 应穿透直达 l_none（绕过 l_disp 标签检查）
    assert!(
        f.instructions.iter().any(|i| matches!(
            i,
            Instruction::JumpEqual { target, .. } | Instruction::Jump { target, .. }
                if *target == l_none
        )),
        "Miss path must be threaded directly to l_none"
    );
    // 3. l_disp 中仅剩单一输入 l_hit 的 Phi 应化简为 Move r_opt, r_some
    assert!(
        !f.instructions
            .iter()
            .any(|i| matches!(i, Instruction::Phi { dst, .. } if *dst == r_opt)),
        "Single-entry Phi after threading must simplify to Move"
    );
    verify_lir_function(&f, VerifyStage::Ssa)
        .expect("JumpThreading output must satisfy strict Ssa verification");
}

#[test]
fn test_mem2reg_promotes_mir_phi_span_max_loop_vars() {
    use karte_lir::pass::{Memory2RegPass, SsaConstructionPass};

    let phi_span = Span {
        start: usize::MAX,
        end: usize::MAX,
    };
    let mut f = LirFunction::new("mir_phi_span_max_loop".to_string());
    let l_entry = LabelId(1);
    let l_hdr = LabelId(2);
    let l_body = LabelId(3);
    let l_exit = LabelId(4);

    let s_i = f.new_register();
    let r_i1 = f.new_register();
    let r_i2 = f.new_register();
    let r_next = f.new_register();
    let r_out = f.new_register();

    f.instructions = vec![
        Instruction::Label {
            id: l_entry,
            span: Span::dummy(),
        },
        Instruction::Alloc {
            dst: s_i,
            size: 8,
            alignment: 8,
            allocation_type: AllocationType::Stack,
            span: Span::dummy(),
        },
        Instruction::Store64 {
            addr: s_i,
            offset: 0,
            src: Operand::Immediate { value: 0 },
            span: phi_span,
        },
        Instruction::Jump {
            target: l_hdr,
            span: Span::dummy(),
        },
        Instruction::Label {
            id: l_hdr,
            span: Span::dummy(),
        },
        Instruction::Load64 {
            dst: r_i1,
            addr: s_i,
            offset: 0,
            span: Span::dummy(),
        },
        Instruction::Compare {
            src1: Operand::Register { id: r_i1 },
            src2: Operand::Immediate { value: 10 },
            span: Span::dummy(),
        },
        Instruction::JumpGreaterEqual {
            target: l_exit,
            span: Span::dummy(),
        },
        Instruction::Jump {
            target: l_body,
            span: Span::dummy(),
        },
        Instruction::Label {
            id: l_body,
            span: Span::dummy(),
        },
        Instruction::Load64 {
            dst: r_i2,
            addr: s_i,
            offset: 0,
            span: Span::dummy(),
        },
        Instruction::Add {
            dst: r_next,
            src1: Operand::Register { id: r_i2 },
            src2: Operand::Immediate { value: 1 },
            span: Span::dummy(),
        },
        Instruction::Store64 {
            addr: s_i,
            offset: 0,
            src: Operand::Register { id: r_next },
            span: phi_span,
        },
        Instruction::Jump {
            target: l_hdr,
            span: Span::dummy(),
        },
        Instruction::Label {
            id: l_exit,
            span: Span::dummy(),
        },
        Instruction::Load64 {
            dst: r_out,
            addr: s_i,
            offset: 0,
            span: Span::dummy(),
        },
        Instruction::Return {
            value: Some(r_out),
            span: Span::dummy(),
        },
    ];

    let mut am = AnalysisManager::new();
    let cfg = ControlFlowAnalysis::new()
        .analyze_function(&f, &am)
        .unwrap();
    am.store_result("cfg".to_string(), cfg);
    let mut ssa = SsaConstructionPass::new();
    let _ = ssa.run_on_function(&mut f, &mut am);
    let cfg2 = ControlFlowAnalysis::new()
        .analyze_function(&f, &am)
        .unwrap();
    am.store_result("cfg".to_string(), cfg2);
    let mut m2r = Memory2RegPass::new();
    let _ = m2r.run_on_function(&mut f, &mut am);

    assert!(
        !f.instructions
            .iter()
            .any(|i| matches!(i, Instruction::Alloc { .. } | Instruction::Load64 { .. } | Instruction::Store64 { .. })),
        "MIR-Phi loop variable with Span::MAX must be 100% promoted to SSA Phi registers"
    );
    assert!(f
        .instructions
        .iter()
        .any(|i| matches!(i, Instruction::Phi { .. })));
    verify_lir_function(&f, VerifyStage::Ssa)
        .expect("Promoted MIR-Phi loop variable must satisfy Ssa verification");
}

#[test]
fn test_licm_hoists_readonly_param_and_nested_struct_loads_across_fresh_loop_alloc() {
    use karte_lir::pass::licm::LicmPass;

    // 模拟 hit_world：preheader 从参数 p_ray 加载嵌套指针 r_orig = [p_ray + 0]；
    // 循环体内部存在新鲜 Alloc(40, Heap) 并写入 [fresh + 0/8]，同时通过 add(r_orig, #8) 读取 r_orig.y。
    let mut f = LirFunction::new_with_params("licm_fresh_alloc_loop".to_string(), 2);
    let p_ray = f.parameter_registers[0];
    let p_n = f.parameter_registers[1];
    let l_pre = LabelId(1);
    let l_hdr = LabelId(2);
    let l_body = LabelId(3);
    let l_exit = LabelId(4);

    let r_orig = f.new_register();
    let r_i = f.new_register();
    let r_last = f.new_register();
    let r_addr_y = f.new_register();
    let r_orig_y = f.new_register();
    let r_fresh = f.new_register();
    let r_fresh_off = f.new_register();
    let r_i_next = f.new_register();

    f.instructions = vec![
        Instruction::Label {
            id: l_pre,
            span: Span::dummy(),
        },
        Instruction::Load64 {
            dst: r_orig,
            addr: p_ray,
            offset: 0,
            span: Span::dummy(),
        },
        Instruction::Jump {
            target: l_hdr,
            span: Span::dummy(),
        },
        Instruction::Label {
            id: l_hdr,
            span: Span::dummy(),
        },
        Instruction::Phi {
            dst: r_i,
            incoming: vec![
                (l_pre, Operand::Immediate { value: 0 }),
                (l_body, Operand::Register { id: r_i_next }),
            ],
            span: Span::dummy(),
        },
        Instruction::Phi {
            dst: r_last,
            incoming: vec![
                (l_pre, Operand::Immediate { value: 0 }),
                (l_body, Operand::Register { id: r_fresh }),
            ],
            span: Span::dummy(),
        },
        Instruction::Compare {
            src1: Operand::Register { id: r_i },
            src2: Operand::Register { id: p_n },
            span: Span::dummy(),
        },
        Instruction::JumpGreaterEqual {
            target: l_exit,
            span: Span::dummy(),
        },
        Instruction::Jump {
            target: l_body,
            span: Span::dummy(),
        },
        Instruction::Label {
            id: l_body,
            span: Span::dummy(),
        },
        // 读取嵌套结构体字段 ray.orig.y（经由 Add + Load64）-> 必须跨新鲜 Alloc 外提至 preheader！
        Instruction::Add {
            dst: r_addr_y,
            src1: Operand::Register { id: r_orig },
            src2: Operand::Immediate { value: 8 },
            span: Span::dummy(),
        },
        Instruction::Load64 {
            dst: r_orig_y,
            addr: r_addr_y,
            offset: 0,
            span: Span::dummy(),
        },
        // 循环内新鲜 Alloc + 仅写入该新鲜 Alloc（绝不与 p_ray / r_orig 别名冲突）
        Instruction::Alloc {
            dst: r_fresh,
            size: 40,
            alignment: 8,
            allocation_type: AllocationType::Heap,
            span: Span::dummy(),
        },
        Instruction::Store64 {
            addr: r_fresh,
            offset: 0,
            src: Operand::Register { id: r_orig_y },
            span: Span::dummy(),
        },
        Instruction::Add {
            dst: r_fresh_off,
            src1: Operand::Register { id: r_fresh },
            src2: Operand::Immediate { value: 8 },
            span: Span::dummy(),
        },
        Instruction::Store64 {
            addr: r_fresh_off,
            offset: 0,
            src: Operand::Register { id: r_i },
            span: Span::dummy(),
        },
        Instruction::Add {
            dst: r_i_next,
            src1: Operand::Register { id: r_i },
            src2: Operand::Immediate { value: 1 },
            span: Span::dummy(),
        },
        Instruction::Jump {
            target: l_hdr,
            span: Span::dummy(),
        },
        Instruction::Label {
            id: l_exit,
            span: Span::dummy(),
        },
        Instruction::Return {
            value: Some(r_last),
            span: Span::dummy(),
        },
    ];

    let mut am = AnalysisManager::new();
    let cfg = ControlFlowAnalysis::new()
        .analyze_function(&f, &am)
        .unwrap();
    am.store_result("cfg".to_string(), cfg);

    let mut licm = LicmPass::new();
    assert!(matches!(
        licm.run_on_function(&mut f, &mut am),
        karte_lir::pass::PassResult::Changed
    ));

    let hdr_pos = f
        .instructions
        .iter()
        .position(|i| matches!(i, Instruction::Label { id, .. } if *id == l_hdr))
        .unwrap();
    let orig_y_pos = f
        .instructions
        .iter()
        .position(|i| matches!(i, Instruction::Load64 { dst, .. } if *dst == r_orig_y))
        .unwrap();
    let alloc_pos = f
        .instructions
        .iter()
        .position(|i| matches!(i, Instruction::Alloc { dst, .. } if *dst == r_fresh))
        .unwrap();

    assert!(
        orig_y_pos < hdr_pos,
        "Read-only nested struct load ray.orig.y must be hoisted out of loop with only fresh Alloc writes"
    );
    assert!(
        alloc_pos > hdr_pos,
        "Fresh Alloc must remain inside the loop body"
    );
}

#[test]
fn test_non_clobbering_inline_alloc_and_evidence_lookup_plus_fp_zero_peephole() {
    use karte_lir::pass::callsite_live_register_pass::CallsiteLiveRegisterPass;
    use karte_lir::pass::instruction_info;
    use karte_lir::pass::lifetime_analysis_pass::LifetimeAnalysisPass;

    // 1. 验证 clobbers_caller_saved_registers 精确语义
    let small_heap_alloc = Instruction::Alloc {
        dst: Register::Physical(1),
        size: 40,
        alignment: 8,
        allocation_type: AllocationType::Heap,
        span: Span::dummy(),
    };
    let large_heap_alloc = Instruction::Alloc {
        dst: Register::Physical(1),
        size: 256,
        alignment: 8,
        allocation_type: AllocationType::Heap,
        span: Span::dummy(),
    };
    let ev_lookup = Instruction::ExternCall {
        name: "karte_rt_evidence_lookup".to_string(),
        args: vec![Register::Physical(2)],
        result: Some(Register::Physical(3)),
        span: Span::dummy(),
    };
    let other_extern = Instruction::ExternCall {
        name: "karte_rt_some_other_fn".to_string(),
        args: vec![],
        result: Some(Register::Physical(3)),
        span: Span::dummy(),
    };

    assert!(!instruction_info::clobbers_caller_saved_registers(
        &small_heap_alloc
    ));
    assert!(instruction_info::clobbers_caller_saved_registers(
        &large_heap_alloc
    ));
    assert!(!instruction_info::clobbers_caller_saved_registers(
        &ev_lookup
    ));
    assert!(!instruction_info::writes_memory(&ev_lookup));
    assert!(!instruction_info::clobbers_memory(&ev_lookup));
    assert!(instruction_info::clobbers_caller_saved_registers(
        &other_extern
    ));

    // 2. 验证 CallsiteLiveRegisterPass 依然无条件为内联 Alloc 与 evidence_lookup 标注 live_register_info
    let cc = CallingConvention::for_target("aarch64");
    let mut f_meta = LirFunction::new("meta_check".to_string());
    f_meta.instructions = vec![
        Instruction::Label {
            id: LabelId(1),
            span: Span::dummy(),
        },
        Instruction::Move {
            dst: Register::Physical(2),
            src: Operand::Immediate { value: 7 },
            span: Span::dummy(),
        },
        small_heap_alloc.clone(),
        ev_lookup.clone(),
        Instruction::Add {
            dst: Register::Physical(0),
            src1: Operand::Register {
                id: Register::Physical(1),
            },
            src2: Operand::Register {
                id: Register::Physical(3),
            },
            span: Span::dummy(),
        },
        Instruction::Return {
            value: Some(Register::Physical(0)),
            span: Span::dummy(),
        },
    ];
    use karte_lir::pass::analysis::{DefUseAnalysis, LivenessAnalysisPass};
    let mut am_meta = AnalysisManager::new();
    am_meta.store_calling_convention(cc.clone());
    let cfg_m = ControlFlowAnalysis::new()
        .analyze_function(&f_meta, &am_meta)
        .unwrap();
    let du_m = DefUseAnalysis::new()
        .analyze_function(&f_meta, &am_meta)
        .unwrap();
    am_meta.store_result("cfg".to_string(), cfg_m);
    am_meta.store_result("def-use".to_string(), du_m);
    let live_m = LivenessAnalysisPass::new()
        .analyze_function(&f_meta, &am_meta)
        .unwrap();
    am_meta.store_result("liveness".to_string(), live_m);
    let lt_res = LifetimeAnalysisPass::new()
        .analyze_function(&f_meta, &am_meta)
        .unwrap();
    am_meta.store_result("lifetime-analysis".to_string(), lt_res);
    let mut cs_pass = CallsiteLiveRegisterPass::new();
    let _ = cs_pass.run_on_function(&mut f_meta, &mut am_meta);
    assert!(
        f_meta
            .instruction_metadata
            .get(&2)
            .and_then(|m| m.live_register_info.as_ref())
            .is_some(),
        "CallsiteLiveRegisterPass must still annotate Alloc(<=120B) for slow-path GC caller-save"
    );
    assert!(
        f_meta
            .instruction_metadata
            .get(&3)
            .and_then(|m| m.live_register_info.as_ref())
            .is_some(),
        "CallsiteLiveRegisterPass must still annotate ExternCall(karte_rt_evidence_lookup) for slow-path save"
    );

    // 3. 验证 PeepholeOptimizer 规则 11：浮点 0.0 加减折叠（0.0 + x -> mov / nop，0.0 - x -> fneg）
    let mut f_fp = LirFunction::new("fp_zero_fold".to_string());
    let r1 = Register::Physical(1);
    let r2 = Register::Physical(2);
    let r9 = Register::Physical(9);
    let r10 = Register::Physical(10);
    f_fp.instructions = vec![
        Instruction::Label {
            id: LabelId(1),
            span: Span::dummy(),
        },
        // 0.0 + r1 -> r1（整对消除）
        Instruction::Move {
            dst: r9,
            src: Operand::Immediate { value: 0 },
            span: Span::dummy(),
        },
        Instruction::FloatAdd {
            dst: r1,
            src1: Operand::Register { id: r9 },
            src2: Operand::Register { id: r1 },
            is_f32: false,
            span: Span::dummy(),
        },
        // 0.0 - r1 -> FloatNeg r2, r1
        Instruction::Move {
            dst: r10,
            src: Operand::Immediate { value: 0 },
            span: Span::dummy(),
        },
        Instruction::FloatSub {
            dst: r2,
            src1: Operand::Register { id: r10 },
            src2: Operand::Register { id: r1 },
            is_f32: false,
            span: Span::dummy(),
        },
        Instruction::Return {
            value: Some(r2),
            span: Span::dummy(),
        },
    ];
    let mut am_fp = AnalysisManager::new();
    am_fp.store_calling_convention(cc);
    let mut peep = PeepholeOptimizer::new();
    let _ = peep.run_on_function(&mut f_fp, &mut am_fp);

    assert!(
        !f_fp
            .instructions
            .iter()
            .any(|i| matches!(i, Instruction::FloatAdd { .. } | Instruction::FloatSub { .. })),
        "Both 0.0 + x and 0.0 - x must be folded away by PeepholeOptimizer"
    );
    assert!(
        f_fp.instructions.iter().any(|i| matches!(
            i,
            Instruction::FloatNeg {
                dst,
                src: Operand::Register { id },
                is_f32: false,
                ..
            } if *dst == r2 && *id == r1
        )),
        "0.0 - r1 must fold to FloatNeg r2, r1"
    );
}
