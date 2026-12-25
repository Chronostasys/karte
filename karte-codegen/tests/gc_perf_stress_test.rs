//! Immix GC 性能基准与 200k+ 对象多轮 GC 压力测试
//!
//! 覆盖：
//! 1. JIT 内联 bump-pointer 快路径分配吞吐基准（与优化前 57,207 ns/alloc 基线对比）
//! 2. 虚拟栈 `vm_sp` 活跃区间扫描与零伪根验证（过滤小整数 8 的倍数 + Immix 堆边界检查）
//! 3. 200,000+ 混合对象（JIT 内联结构体/闭包 + `ObjectType::Atomic` 字符串）多轮 Immix GC 压力测试

use karte_codegen::vm::professional_executor::ProfessionalExecutor;
use karte_hir::TypeChecker;
use karte_lexer::tokenize;
use karte_lir::lower::lower_mir_to_lir;
use karte_lir::{OptimizationLevel, OptimizationPipeline};
use karte_mir::{lower_expr_to_mir_with_rich_options, RichLoweringOptions};
use karte_parser::parse;
use std::time::Instant;

fn compile_to_lir(source: &str) -> karte_lir::LirProgram {
    let (tokens, lex_diags) = tokenize(source);
    assert!(!lex_diags.has_errors(), "lex errors: {:?}", lex_diags);
    let (expr_opt, parse_diags) = parse(&tokens);
    assert!(!parse_diags.has_errors(), "parse errors: {:?}", parse_diags);
    let expr = expr_opt.expect("parsed expr");
    let mut checker = TypeChecker::new();
    let _ = checker.check_program(&expr);
    assert!(
        !checker.diagnostics().has_errors(),
        "type errors: {:?}",
        checker.diagnostics()
    );
    let rich_opts = RichLoweringOptions {
        base: karte_mir::lower::LoweringOptions {
            known_functions: Default::default(),
            module_context: None,
            expr_types: checker.get_lambda_types(),
        },
        expr_types_by_id: checker.get_expr_types_by_id().clone(),
        handler_analyses: checker.get_all_handler_analyses().clone(),
    };
    let mut mir = lower_expr_to_mir_with_rich_options(&expr, rich_opts).expect("mir lower");
    if mir.functions.contains_key("main") {
        mir.set_main("main".to_string());
    }
    let mut lir = lower_mir_to_lir(&mir).expect("lir lower");
    let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
    pipeline.optimize(&mut lir).expect("lir opt");
    lir
}

#[test]
fn test_gc_perf_benchmark_metrics() {
    // 1. 与基线完全同口径的 500 轮（1,500 次堆分配）及大批量 100,000 轮（300,000 次堆分配）吞吐基准
    for n in [500i64, 100_000i64] {
        let src = format!(
            r#"
fn alloc_step(i: number) -> number {{
    let k = i + 1;
    let f = |x: number| x + k;
    f(i)
}}

fn main() -> number {{
    let mut sum = 0;
    let mut i = 0;
    while i < {} {{
        sum = sum + alloc_step(i);
        i = i + 1;
    }}
    sum
}}
"#,
            n
        );

        let lir = compile_to_lir(&src);
        let heap_alloc_sites: usize = lir
            .functions
            .values()
            .map(|f| {
                f.instructions
                    .iter()
                    .filter(|ins| {
                        matches!(
                            ins,
                            karte_lir::Instruction::Alloc {
                                allocation_type: karte_lir::AllocationType::Heap
                                    | karte_lir::AllocationType::HeapAtomic,
                                ..
                            }
                        )
                    })
                    .count()
            })
            .sum();
        assert!(
            heap_alloc_sites > 0,
            "benchmark must exercise real LIR Instruction::Alloc {{ Heap }}"
        );

        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("jit executor");

        let gc_before = karte_gc::gc_cycle_count();
        let t0 = Instant::now();
        let res = executor.execute_with_jit(&lir).expect("jit exec");
        let elapsed = t0.elapsed();
        let gc_after = karte_gc::gc_cycle_count();

        assert_eq!(res, n * n);

        let total_allocs = (n as usize) * heap_alloc_sites;
        let ns_per_op = elapsed.as_nanos() as f64 / total_allocs as f64;
        let ops_per_sec = total_allocs as f64 / elapsed.as_secs_f64();
        eprintln!(
            "[BENCH-HEAP-ALLOC] iters={} alloc_sites={} total_allocs={} total={:.2}ms  ns/alloc={:.1}  allocs/sec={:.0}  gc_cycles={}",
            n,
            heap_alloc_sites,
            total_allocs,
            elapsed.as_secs_f64() * 1000.0,
            ns_per_op,
            ops_per_sec,
            gc_after - gc_before
        );
    }

    // 2. GC 暂停时间基准（512KB 虚拟栈 + 2000 个小整数噪声，实时 vm_sp 仅覆盖活跃 1KB 帧）
    let mut vstack: Vec<u64> = vec![0; 65536];
    for idx in 0..2000 {
        vstack[65535 - idx] = ((idx + 1) * 8) as u64;
    }
    let vstart = vstack.as_ptr() as *const u8;
    let vend = unsafe { vstart.add(vstack.len() * 8) };
    let active_sp = unsafe { vend.sub(1024) };
    let sid = unsafe { karte_gc::register_virtual_stack_range(vstart, vend) };
    unsafe {
        karte_gc::update_virtual_stack_top(active_sp);
    }

    let gc_rounds = 20;
    let tg0 = Instant::now();
    for _ in 0..gc_rounds {
        unsafe {
            karte_gc::gc_trigger_collect();
        }
    }
    let gc_elapsed = tg0.elapsed();
    let (bytes_scanned, roots_found) = karte_gc::last_virtual_stack_scan_stats();
    karte_gc::reset_virtual_stack_top();
    karte_gc::unregister_virtual_stack_range(sid);

    let ms_per_gc = (gc_elapsed.as_secs_f64() * 1000.0) / gc_rounds as f64;
    eprintln!(
        "[BENCH-GC-PAUSE] rounds={} total={:.2}ms  ms/cycle={:.3}  bytes_scanned={}  false_roots={}",
        gc_rounds,
        gc_elapsed.as_secs_f64() * 1000.0,
        ms_per_gc,
        bytes_scanned,
        roots_found
    );
    assert_eq!(bytes_scanned, 1024);
    assert_eq!(roots_found, 0);
}

#[test]
fn test_virtual_stack_active_slice_and_zero_false_roots() {
    unsafe {
        karte_gc::initialize_gc();
    }
    let mut vstack: Vec<u64> = vec![0; 65536];
    // 在整个 512KB 栈中填充 2000 个 8 的倍数小整数（此前全部被误识别为 GC 根）
    for idx in 0..2000 {
        vstack[65535 - idx] = ((idx + 1) * 8) as u64;
    }

    // 分配两个真实 Immix 堆对象并放在活跃帧 [vend - 512, vend) 中
    let obj1 = unsafe { karte_gc::gc_alloc(32, karte_gc::ObjectType::Atomic) };
    let obj2 = unsafe { karte_gc::gc_alloc(48, karte_gc::ObjectType::Conservative) };
    assert!(!obj1.is_null() && !obj2.is_null());
    unsafe {
        *(obj1 as *mut u64) = 0xCAFE_BABE_1111_2222;
        *(obj2 as *mut u64) = 0xDEAD_BEEF_3333_4444;
    }
    vstack[65535 - 4] = obj1 as u64;
    vstack[65535 - 10] = obj2 as u64;

    let vstart = vstack.as_ptr() as *const u8;
    let vend = unsafe { vstart.add(vstack.len() * 8) };
    let active_sp = unsafe { vend.sub(512) };
    let sid = unsafe { karte_gc::register_virtual_stack_range(vstart, vend) };
    unsafe {
        karte_gc::update_virtual_stack_top(active_sp);
        karte_gc::gc_trigger_collect();
    }
    let (bytes_scanned, roots_found) = karte_gc::last_virtual_stack_scan_stats();
    karte_gc::reset_virtual_stack_top();
    karte_gc::unregister_virtual_stack_range(sid);

    assert_eq!(
        bytes_scanned, 512,
        "应仅扫描活跃区间 [vm_sp, stack_end) = 512B，而非 512KB"
    );
    assert_eq!(
        roots_found, 2,
        "2000 个小整数噪声必须被完全过滤，只保留 2 个真实 Immix 堆根"
    );

    // 验证存活对象内容在 GC（含可能的驱逐迁移）后完整无损
    let p1 = vstack[65535 - 4] as *const u64;
    let p2 = vstack[65535 - 10] as *const u64;
    unsafe {
        assert_eq!(*p1, 0xCAFE_BABE_1111_2222);
        assert_eq!(*p2, 0xDEAD_BEEF_3333_4444);
    }
}

#[test]
fn test_immix_200k_mixed_stress_with_multi_gc_cycles() {
    // 分配 210,000+ 个混合对象：
    // - 70,000 次循环 × 3 次内联 JIT 堆分配（Closure / shared_var / Atomic Point）= 210,000 个内联对象
    // - 每 250 次迭代额外分配 Atomic 字符串拼接与保留活跃根，触发多轮完整 Immix GC 回收
    let src = r#"
struct Point {
    x: number,
    y: number,
}

fn make_point(i: number) -> Point {
    Point { x: i, y: i + 1 }
}

fn make_adder(k: number) -> fn(number) -> number {
    |x: number| x + k
}

fn main() -> number {
    let mut keep_pt = make_point(10);
    let mut keep_str = "karte";
    let mut acc = 0;
    let mut i = 0;

    while i < 70000 {
        let pt = make_point(i);
        let add = make_adder(i);
        acc = acc + (add(1) - pt.y);
        if i % 250 == 0 {
            let s = "v" + to_string(i);
            if len(s) > 1 {
                acc = acc + 1;
            }
            keep_pt = make_point(i + 5);
            keep_str = "live_" + to_string(i);
        }
        i = i + 1;
    }

    // 70000/250 = 280 次进入 if，每次 acc += 1（i=0 时 "v0" len=2 > 1）
    // 最后一次更新 keep_pt 在 i=69750: x=69755, y=69756; keep_str = "live_69750" (len=10)
    acc + keep_pt.x + keep_pt.y + len(keep_str)
}
"#;
    let lir = compile_to_lir(src);
    let mut executor = ProfessionalExecutor::new_with_jit(false).expect("jit executor");

    let gc_before = karte_gc::gc_cycle_count();
    let t0 = Instant::now();
    let result = executor.execute_with_jit(&lir).expect("200k stress exec");
    let elapsed = t0.elapsed();
    let gc_after = karte_gc::gc_cycle_count();

    let expected = 280 + 69755 + 69756 + 10;
    assert_eq!(result, expected, "200k+ 对象压力测试结果不匹配（可能发生堆损坏或根丢失）");

    // 验证 210,000+ 对象分配过程中自动触发了多轮完整 Immix GC 回收（绝无内存无限增长）
    let auto_gc_cycles = gc_after - gc_before;
    assert!(
        auto_gc_cycles >= 3,
        "210k+ 对象分配应自动触发至少 3 轮 Immix GC 回收，实际: {}",
        auto_gc_cycles
    );

    // 额外在压力测试后手动触发一轮 GC 验证堆结构（check_block_cursor / sweep）完全健康
    unsafe {
        karte_gc::gc_trigger_collect();
    }
    let gc_final = karte_gc::gc_cycle_count();
    assert!(gc_final > gc_after);

    eprintln!(
        "[STRESS-200K] elapsed={:.2}ms  auto_gc_cycles={}  total_gc_cycles={}  result={}",
        elapsed.as_secs_f64() * 1000.0,
        auto_gc_cycles,
        gc_final - gc_before,
        result
    );
}
