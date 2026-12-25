//! Wave 10 性能优化端到端 JIT 测试
//!
//! 覆盖：
//! 1. 硬件浮点开方 `sqrt(x)`（`f64` 与 `f32`，AArch64 `FSQRT` / x86_64 `SQRTSD`/`SQRTSS`）
//! 2. MIR 小函数跨调用链内联（`inline_mir_program` + `verify_mir_program` + struct 向量运算与条件分支）
//! 3. Tail-Resumptive Effect 快速路径（零 Fiber 切换的 TLS Evidence Stack，含闭包捕获可变状态与 `return` 子句）
//! 4. 嵌套 Evidence Stack + Fiber 遮蔽哨兵（`(tag, 0)`）与 0-shot abort 时的 Evidence Stack 深度恢复
//! 5. 零参 Enum 单例表（`zero_arg_singleton_ptr` + 高频构造与模式匹配）

use karte_codegen::vm::professional_executor::ProfessionalExecutor;
use karte_hir::TypeChecker;
use karte_lexer::tokenize;
use karte_lir::lower::lower_mir_to_lir;
use karte_lir::{OptimizationLevel, OptimizationPipeline};
use karte_mir::{
    inline_mir_program, lower_expr_to_mir_with_rich_options, verify_mir_program, MirProgram,
    RichLoweringOptions,
};
use karte_parser::parse;

fn compile_to_mir(source: &str, run_inline: bool) -> (MirProgram, usize) {
    let (tokens, lex_diags) = tokenize(source);
    assert!(
        !lex_diags.has_errors(),
        "词法错误: {:?}\n源码:\n{}",
        lex_diags,
        source
    );
    let (expr_opt, parse_diags) = parse(&tokens);
    assert!(
        !parse_diags.has_errors(),
        "语法错误: {:?}\n源码:\n{}",
        parse_diags,
        source
    );
    let expr = expr_opt.expect("解析应返回 AST");

    let mut checker = TypeChecker::new();
    let _ty = checker.check_program(&expr);
    assert!(
        !checker.diagnostics().has_errors(),
        "类型检查错误: {:?}\n源码:\n{}",
        checker.diagnostics(),
        source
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

    let mut mir = lower_expr_to_mir_with_rich_options(&expr, rich_opts)
        .unwrap_or_else(|errs| panic!("MIR 降低失败: {:?}\n源码:\n{}", errs, source));
    if mir.functions.contains_key("main") {
        mir.set_main("main".to_string());
    }
    verify_mir_program(&mir)
        .unwrap_or_else(|errs| panic!("内联前 MIR 验证失败: {:?}\nMIR:\n{}", errs, mir));

    let inlined = if run_inline {
        let count = inline_mir_program(&mut mir);
        verify_mir_program(&mir)
            .unwrap_or_else(|errs| panic!("内联后 MIR 验证失败: {:?}\nMIR:\n{}", errs, mir));
        count
    } else {
        0
    };

    (mir, inlined)
}

fn run_jit(source: &str, run_inline: bool) -> (i64, MirProgram, usize) {
    let (mir, inlined) = compile_to_mir(source, run_inline);
    let mut lir = lower_mir_to_lir(&mir)
        .unwrap_or_else(|errs| panic!("LIR 降低失败: {:?}", errs));
    let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
    pipeline
        .optimize(&mut lir)
        .unwrap_or_else(|errs| panic!("LIR 优化失败: {:?}", errs));

    let mut executor =
        ProfessionalExecutor::new_with_jit(false).expect("创建 JIT 执行器失败");
    let result = executor
        .execute_with_jit(&lir)
        .unwrap_or_else(|err| panic!("JIT 执行失败: {}\n源码:\n{}", err, source));
    (result, mir, inlined)
}

#[test]
fn test_hardware_sqrt_f64_and_f32() {
    let src = r#"
fn sq32(x: f32) -> f32 {
    sqrt(x)
}

fn main() -> number {
    let a = sqrt(9.0);
    let b = sqrt(2.0);
    let c = sqrt(0.0);
    let d = sqrt(144.0);
    let ok_a = a > 2.999999 && a < 3.000001;
    let ok_b = b > 1.414213 && b < 1.414214;
    let ok_c = c == 0.0;
    let ok_d = d > 11.999999 && d < 12.000001;

    let f32_in: f32 = 25.0 as f32;
    let e = sq32(f32_in) as f64;
    let ok_e = e > 4.9999 && e < 5.0001;

    if ok_a && ok_b && ok_c && ok_d && ok_e {
        42
    } else {
        -1
    }
}
"#;
    let (res, _, _) = run_jit(src, true);
    assert_eq!(res, 42);
}

#[test]
fn test_mir_inlining_struct_math_and_branches() {
    let src = r#"
struct Vec3 {
    x: f64,
    y: f64,
    z: f64,
}

fn vec3(x: f64, y: f64, z: f64) -> Vec3 {
    Vec3 { x: x, y: y, z: z }
}

fn vec_add(a: Vec3, b: Vec3) -> Vec3 {
    Vec3 { x: a.x + b.x, y: a.y + b.y, z: a.z + b.z }
}

fn vec_dot(a: Vec3, b: Vec3) -> f64 {
    a.x * b.x + a.y * b.y + a.z * b.z
}

fn vec_len_sq(v: Vec3) -> f64 {
    vec_dot(v, v)
}

fn clamp_pos(x: f64, hi: f64) -> f64 {
    if x < 0.0 {
        0.0
    } else if x > hi {
        hi
    } else {
        x
    }
}

fn main() -> number {
    let mut acc = 0.0;
    let mut i = 0;
    while i < 100 {
        let v1 = vec3(1.0, 2.0, 3.0);
        let v2 = vec3(2.0, 1.0, 0.0);
        let s = vec_add(v1, v2);
        let lsq = vec_len_sq(s);
        acc = acc + clamp_pos(lsq, 100.0);
        i = i + 1;
    }
    // s = (3, 3, 3) => lsq = 27.0 => 100 * 27 = 2700
    acc as number
}
"#;
    let (res, _, inlined) = run_jit(src, true);
    assert!(
        inlined >= 3,
        "预期至少内联 3 个小向量/分支函数调用点，实际仅内联 {} 处",
        inlined
    );
    assert_eq!(res, 2700);
}

#[test]
fn test_tail_resumptive_effect_fast_path_stateful_rng() {
    let src = r#"
effect Rng {
    fn next(u: number) -> number
}

fn run_draws(n: number) -> number {
    let mut sum = 0;
    let mut i = 0;
    while i < n {
        let r = perform Rng.next(0);
        sum = (sum + r) % 1000000007;
        i = i + 1;
    }
    sum
}

fn main() -> number {
    let mut state = 12345;
    handle {
        run_draws(10000)
    } {
        Rng.next(_) -> {
            state = (state * 1103515245 + 12345) % 2147483647;
            resume(state)
        }
    }
}
"#;
    // 用 Rust 计算期望值
    let mut expected_state: i64 = 12345;
    let mut expected_sum: i64 = 0;
    for _ in 0..10000 {
        expected_state = (expected_state * 1103515245 + 12345) % 2147483647;
        expected_sum = (expected_sum + expected_state) % 1000000007;
    }

    let (res, mir, _) = run_jit(src, true);
    assert_eq!(res, expected_sum);

    // 确认 MIR 走了 Evidence Stack 快速路径（存在 evidence_push 且 main 中无 fiber_create）
    let mir_text = format!("{}", mir);
    assert!(
        mir_text.contains("__extern_karte_rt_evidence_push"),
        "tail-resumptive handler 应走 Evidence Stack 快速路径:\n{}",
        mir_text
    );
    assert!(
        !mir_text.contains("__rt_fiber_create"),
        "纯 tail-resumptive 程序不应创建 Fiber:\n{}",
        mir_text
    );
}

#[test]
fn test_tail_resumptive_effect_with_return_clause() {
    let src = r#"
effect Counter {
    fn inc(delta: number) -> number
}

fn main() -> number {
    let mut total = 0;
    handle {
        let a = perform Counter.inc(5);
        let b = perform Counter.inc(7);
        a + b
    } {
        Counter.inc(d) -> {
            total = total + d;
            resume(total)
        }
        return(v) -> v * 10 + total
    }
}
"#;
    // a = 5, b = 12, body = 17, total = 12 => return = 17 * 10 + 12 = 182
    let (res, _, _) = run_jit(src, true);
    assert_eq!(res, 182);
}

#[test]
fn test_fiber_shadows_outer_tail_resumptive_and_restores_on_abort() {
    let src = r#"
effect Eff {
    fn op(x: number) -> number
}

effect Abort {
    fn bail(code: number) -> number
}

fn main() -> number {
    handle {
        let before = perform Eff.op(1);

        // 内层非 tail-resumptive Fiber handler（含 0-shot 分支）遮蔽同名 Eff.op
        let shadowed = handle {
            let x = perform Eff.op(10);
            x + 1
        } {
            Eff.op(v) -> {
                if v == 0 {
                    999
                } else {
                    resume(v * 3)
                }
            }
        };

        // 内层 0-shot abort Fiber 中嵌套一个 tail-resumptive handler，
        // 中止后 evidence stack 深度必须恢复，不污染外层 Eff.op！
        let aborted = handle {
            handle {
                let _ = perform Eff.op(3);
                perform Abort.bail(77)
            } {
                Eff.op(v) -> resume(v + 999)
            }
        } {
            Abort.bail(code) -> code
        };

        let after = perform Eff.op(2);
        // before = 1 + 10 = 11
        // shadowed = 10 * 3 + 1 = 31 (若未遮蔽走外层则会是 10 + 10 + 1 = 21)
        // aborted = 77
        // after = 2 + 10 = 12 (若未恢复 evidence stack 深度则会是 2 + 999 = 1001)
        // total = 131
        before + shadowed + aborted + after
    } {
        Eff.op(v) -> resume(v + 10)
    }
}
"#;
    let (res, _, _) = run_jit(src, true);
    assert_eq!(res, 131);
}

#[test]
fn test_zero_arg_enum_singleton_round_trip() {
    assert!(karte_rt::zero_arg_singleton_ptr(0).is_some());
    assert!(karte_rt::zero_arg_singleton_ptr(255).is_some());
    assert!(karte_rt::zero_arg_singleton_ptr(256).is_none());

    let src = r#"
enum Maybe {
    Nothing,
    Just(number),
}

fn make_opt(i: number) -> Maybe {
    if i % 2 == 0 {
        Maybe::Nothing
    } else {
        Maybe::Just(i)
    }
}

fn main() -> number {
    let mut acc = 0;
    let mut i = 0;
    while i < 20000 {
        let v = make_opt(i);
        let x = match v {
            Maybe::Nothing -> 1,
            Maybe::Just(n) -> n % 7,
        };
        acc = acc + x;
        i = i + 1;
    }
    acc
}
"#;
    let mut expected = 0i64;
    for i in 0..20000i64 {
        expected += if i % 2 == 0 { 1 } else { i % 7 };
    }
    let (res, _, _) = run_jit(src, true);
    assert_eq!(res, expected);
}

#[test]
fn test_mir_inlining_preserves_heap_struct_escaping_via_mem_store64() {
    let src = r#"
struct Vec3 {
    x: f64,
    y: f64,
    z: f64,
}

struct Sphere {
    center: Vec3,
    radius: f64,
}

fn make_vec(x: f64, y: f64, z: f64) -> Vec3 {
    Vec3 { x: x, y: y, z: z }
}

fn make_sphere(c: Vec3, r: f64) -> Sphere {
    Sphere { center: c, radius: r }
}

fn populate(buf: number) -> () {
    let sp0 = make_sphere(make_vec(1.0, 2.0, 3.0), 4.0);
    let sp1 = make_sphere(make_vec(10.0, 20.0, 30.0), 5.0);
    mem_store64(buf, unsafe_cast(sp0));
    mem_store64(buf + 8, unsafe_cast(sp1));
}

fn clobber_stack(n: number) -> number {
    if n <= 0 {
        0
    } else {
        let a = n * 3 + 1;
        let b = n * 5 + 2;
        let c = n * 7 + 3;
        a + b + c + clobber_stack(n - 1)
    }
}

fn main() -> number {
    let buf = gc_alloc(16);
    populate(buf);
    let _noise = clobber_stack(20);
    let sp0: Sphere = unsafe_cast(mem_load64(buf));
    let sp1: Sphere = unsafe_cast(mem_load64(buf + 8));
    let sum: f64 = (0.0 + sp0.center.x) + (0.0 + sp0.center.y) + (0.0 + sp0.center.z) + (0.0 + sp0.radius)
                 + (0.0 + sp1.center.x) + (0.0 + sp1.center.y) + (0.0 + sp1.center.z) + (0.0 + sp1.radius);
    // (1+2+3+4) + (10+20+30+5) = 10 + 65 = 75
    sum as number
}
"#;
    let (res, _, _) = run_jit(src, true);
    assert_eq!(res, 75);
}

#[test]
fn test_wave11_fp_cache_fma_and_nan_branch_semantics() {
    let src = r#"
fn dot3(ax: f64, ay: f64, az: f64, bx: f64, by: f64, bz: f64) -> f64 {
    ax * bx + ay * by + az * bz
}

fn disc(a: f64, hb: f64, c: f64) -> f64 {
    hb * hb - a * c
}

fn check_nan() -> number {
    let z = 0.0;
    let nan = z / z;
    let mut ok = 1;
    if nan < 1.0 { ok = 0; }
    if nan <= 1.0 { ok = 0; }
    if nan > 1.0 { ok = 0; }
    if nan >= 1.0 { ok = 0; }
    if nan == nan { ok = 0; }
    if nan != nan { ok = ok + 1; } else { ok = 0; }
    // 反向分支测试（if !(nan < 1.0) 必须进入 then）
    if !(nan < 1.0) { ok = ok + 1; } else { ok = 0; }
    if !(nan <= 1.0) { ok = ok + 1; } else { ok = 0; }
    if !(nan > 1.0) { ok = ok + 1; } else { ok = 0; }
    if !(nan >= 1.0) { ok = ok + 1; } else { ok = 0; }
    ok
}

fn main() -> number {
    let mut sum = 0.0;
    let mut i = 1;
    while i <= 50 {
        let fi = i as f64;
        let d = dot3(fi, fi + 1.0, fi + 2.0, 2.0, 3.0, 4.0);
        let q = disc(2.0, fi, 1.5);
        if q >= 0.0 {
            sum = sum + d + sqrt(q);
        } else {
            sum = sum + d;
        }
        i = i + 1;
    }
    let nan_ok = check_nan();
    if nan_ok == 6 && sum > 13000.0 && sum < 14000.0 {
        100 + nan_ok
    } else {
        -1
    }
}
"#;
    let (res, _, _) = run_jit(src, true);
    assert_eq!(res, 106);
}

#[test]
fn test_wave11_paired_stp_ldp_prologue_odd_and_even_callee_saved() {
    let src = r#"
fn deep_live(n: number, a: number, b: number, c: number, d: number, e: number) -> number {
    if n <= 0 {
        a + b * 2 + c * 3 + d * 4 + e * 5
    } else {
        let x1 = a + n;
        let x2 = b + n * 2;
        let x3 = c + n * 3;
        let x4 = d + n * 4;
        let x5 = e + n * 5;
        let sub = deep_live(n - 1, a + 1, b + 1, c + 1, d + 1, e + 1);
        (sub + x1 + x2 + x3 + x4 + x5) % 1000000007
    }
}

fn main() -> number {
    deep_live(12, 1, 2, 3, 4, 5)
}
"#;
    fn rust_deep_live(n: i64, a: i64, b: i64, c: i64, d: i64, e: i64) -> i64 {
        if n <= 0 {
            a + b * 2 + c * 3 + d * 4 + e * 5
        } else {
            let x1 = a + n;
            let x2 = b + n * 2;
            let x3 = c + n * 3;
            let x4 = d + n * 4;
            let x5 = e + n * 5;
            let sub = rust_deep_live(n - 1, a + 1, b + 1, c + 1, d + 1, e + 1);
            (sub + x1 + x2 + x3 + x4 + x5) % 1000000007
        }
    }
    let expected = rust_deep_live(12, 1, 2, 3, 4, 5);
    let (res, _, _) = run_jit(src, false);
    assert_eq!(res, expected);
}

#[test]
fn test_wave12_inline_evidence_lookup_fast_and_nested_slow_path_with_live_fp() {
    let src = r#"
effect Outer {
    fn bias(x: number) -> number
}

effect Inner {
    fn step(x: number) -> number
}

fn work(n: number) -> number {
    let mut acc = 0.0;
    let mut i = 1;
    while i <= n {
        let fi = i as f64;
        // 保持多个活跃浮点值在硬件 FP 缓存中跨越内联 evidence_lookup 快路径与慢路径
        let a = fi * 1.5 + 0.25;
        let b = fi * 0.5 - 0.125;
        // 命中栈顶 6 指令快路径（Inner 在栈顶）
        let s = perform Inner.step(i);
        // 未命中栈顶，触发冷慢路径扫描深层 Outer，同时必须完整保存/恢复活跃 FP 与 GPR
        let o = perform Outer.bias(s);
        if a > b {
            acc = acc + (a - b) + (o as f64);
        } else {
            acc = acc + b;
        }
        i = i + 1;
    }
    acc as number
}

fn main() -> number {
    let mut outer_k = 3;
    let mut inner_k = 1;
    handle {
        handle {
            work(2000)
        } {
            Inner.step(v) -> {
                inner_k = (inner_k + v) % 97;
                resume(inner_k)
            }
        }
    } {
        Outer.bias(v) -> {
            outer_k = (outer_k + v * 2) % 131;
            resume(outer_k)
        }
    }
}
"#;
    let mut expected_acc = 0.0f64;
    let mut outer_k = 3i64;
    let mut inner_k = 1i64;
    for i in 1..=2000i64 {
        let fi = i as f64;
        let a = fi * 1.5 + 0.25;
        let b = fi * 0.5 - 0.125;
        inner_k = (inner_k + i) % 97;
        let s = inner_k;
        outer_k = (outer_k + s * 2) % 131;
        let o = outer_k;
        if a > b {
            expected_acc += (a - b) + (o as f64);
        } else {
            expected_acc += b;
        }
    }
    let (res, _, _) = run_jit(src, true);
    assert_eq!(res, expected_acc as i64);
}

#[test]
fn test_wave12_alloc_slow_path_gc_preserves_live_caller_saved_gprs_and_fp_cache() {
    let src = r#"
struct Vec3 {
    x: f64,
    y: f64,
    z: f64,
}

fn make_vec(x: f64, y: f64, z: f64) -> Vec3 {
    Vec3 { x: x, y: y, z: z }
}

fn stress(n: number) -> number {
    let anchor = make_vec(1.25, 2.5, 3.75);
    let mut total = 0.0;
    let mut i = 0;
    while i < n {
        let fi = (i % 64) as f64;
        // 在连续小对象堆分配（跨多个 128KB Immix block 触发冷慢路径与 GC）两侧保持活跃浮点寄存器与堆指针
        let f1 = fi * 0.5 + anchor.x;
        let f2 = fi * 0.25 + anchor.y;
        let f3 = fi * 0.125 + anchor.z;
        let v1 = make_vec(f1, f2, f3);
        let v2 = make_vec(f1 + 1.0, f2 + 2.0, f3 + 3.0);
        // 条件浮点分支链验证 fallthrough 保留 clean FP 缓存的正确性
        if f1 >= 0.0 {
            if f2 >= 0.0 {
                if f3 >= 0.0 {
                    total = total + (v1.x + v2.y - f1 - f2) + (v2.z - v1.z);
                }
            }
        }
        i = i + 1;
    };
    // 每次迭代: (v1.x - f1) = 0, (v2.y - f2) = 2.0, (v2.z - v1.z) = 3.0 => 每次 +5.0
    let final_sum = total + anchor.x + anchor.y + anchor.z;
    final_sum as number
}

fn main() -> number {
    // 12000 * 2 * 32B = ~768KB 分配，必然跨越多个 128KB Immix block 并多次进入 immix_slow 慢路径
    stress(12000)
}
"#;
    // 12000 * 5.0 + 7.5 = 60007.5 -> 60007
    let (res, _, _) = run_jit(src, true);
    assert_eq!(res, 60007);
}

#[test]
fn test_wave12_gc_preserves_caller_callee_saved_ptr_when_leaf_callee_triggers_gc() {
    // 回归测试：caller 在 callee-saved 寄存器（如 X19）中持有堆对象指针（如 StringBuilder/Box），
    // 并在循环中调用仅使用 caller-saved 寄存器的叶分配函数触发多轮 Immix GC。
    // 叶函数在 GC 慢路径必须保存全部 VM callee-saved 寄存器，否则 caller 持有的对象会被 GC 回收清零！
    let src = r#"
struct BoxVal {
    a: number,
    b: number,
}

struct TmpPair {
    x: f64,
    y: f64,
    z: f64,
}

fn leaf_alloc_only_caller_saved(k: number) -> TmpPair {
    let f = k as f64;
    TmpPair { x: f, y: f + 1.0, z: f + 2.0 }
}

fn main() -> number {
    let holder = BoxVal { a: 123456, b: 654321 };
    let mut sum = 0.0;
    let mut i = 0;
    while i < 40000 {
        let t = leaf_alloc_only_caller_saved(i % 17);
        sum = sum + t.x;
        i = i + 1;
    };
    // holder 必须完整存活过数十轮 GC 周期
    if holder.a == 123456 && holder.b == 654321 {
        holder.a + holder.b + ((sum as number) % 1000)
    } else {
        -1
    }
}
"#;
    let mut expected_sum = 0.0f64;
    for i in 0..40000i64 {
        expected_sum += (i % 17) as f64;
    }
    let expected = 123456 + 654321 + ((expected_sum as i64) % 1000);
    let (res, _, _) = run_jit(src, true);
    assert_eq!(res, expected);
}



