//! Wave 3 端到端 JIT 执行测试
//!
//! 覆盖：
//! 1. One-shot 代数效应端到端执行（跨函数 perform/resume、读取外层局部变量、0-shot abort、return(v) 子句、嵌套 handle、多参数 perform）
//! 2. 真实 IEEE-754 浮点（f64/f32 算术、一元负号、比较、number<->f64/f32 转换、浮点函数调用）
//! 3. MIR 泛型单态化（泛型函数 `id<T>` 多类型实例化、泛型结构体 `Pair<Point, number>`）
//! 4. MIR 验证器（所有测试程序均通过 `verify_mir_program`）

use karte_codegen::vm::professional_executor::ProfessionalExecutor;
use karte_hir::TypeChecker;
use karte_lexer::tokenize;
use karte_lir::lower::lower_mir_to_lir;
use karte_lir::{OptimizationLevel, OptimizationPipeline};
use karte_mir::{
    lower_expr_to_mir_with_rich_options, verify_mir_program, MirProgram, RichLoweringOptions,
};
use karte_parser::parse;

/// 编译 Karte 源码到 MIR（启用基于 ExprId 的类型表、HandlerAnalysis 与单态化），并运行 MIR 验证器
fn compile_to_verified_mir(source: &str) -> MirProgram {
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
        .unwrap_or_else(|errs| panic!("MIR 验证失败: {:?}\nMIR:\n{}\n源码:\n{}", errs, mir, source));

    mir
}

/// 端到端编译并在 JIT 中执行 Karte 程序，返回 `main` 的 i64 结果
fn run_jit(source: &str) -> i64 {
    let mir = compile_to_verified_mir(source);
    let mut lir = lower_mir_to_lir(&mir)
        .unwrap_or_else(|errs| panic!("LIR 降低失败: {:?}\nMIR:\n{}", errs, mir));

    let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
    pipeline
        .optimize(&mut lir)
        .unwrap_or_else(|errs| panic!("LIR 优化失败: {:?}\nLIR:\n{}", errs, lir));

    let mut executor =
        ProfessionalExecutor::new_with_jit(false).expect("创建 JIT 执行器失败");
    executor
        .execute_with_jit(&lir)
        .unwrap_or_else(|err| panic!("JIT 执行失败: {}\n源码:\n{}", err, source))
}

// ============================================================================
// 1. One-shot 代数效应端到端 JIT 测试
// ============================================================================

#[test]
fn test_e2e_effect_cross_function_perform_resume_reads_outer_locals() {
    let source = r#"
effect Ask {
    fn get() -> number
}

fn inner(x: number) -> number with Ask {
    let local_i = x + 7;
    let asked = perform Ask.get();
    local_i + asked
}

fn mid(y: number) -> number with Ask {
    let local_m = y * 2;
    let r = inner(y);
    local_m + r
}

fn outer() -> number {
    let a = 100;
    let b = 20;
    let res = handle mid(5) {
        Ask.get() => resume(a + b)
    };
    res + a - b
}

fn main() -> number {
    outer()
}
"#;
    // inner(5): local_i = 12, asked = 120 => 132
    // mid(5): local_m = 10, r = 132 => 142
    // outer(): res = 142, 142 + 100 - 20 = 222
    assert_eq!(run_jit(source), 222);
}

#[test]
fn test_e2e_effect_multiple_sequential_performs_across_functions() {
    let source = r#"
effect Counter {
    fn step(delta: number) -> number
}

fn bump(d: number) -> number with Counter {
    perform Counter.step(d)
}

fn work() -> number with Counter {
    let a = bump(1);
    let b = bump(2);
    let c = bump(3);
    let d = bump(4);
    a + b + c + d
}

fn main() -> number {
    let scale = 10;
    handle work() {
        Counter.step(n) => resume(n * scale)
    }
}
"#;
    // (1 + 2 + 3 + 4) * 10 = 100
    assert_eq!(run_jit(source), 100);
}

#[test]
fn test_e2e_effect_zero_shot_abort_and_no_fiber_leak() {
    let before = karte_gc::active_fiber_stack_count();
    let source = r#"
effect Fail {
    fn raise(code: number) -> never
}

fn safe_div(a: number, b: number) -> number with Fail {
    if b == 0 {
        perform Fail.raise(77)
    } else {
        a / b
    }
}

fn caller(x: number) -> number with Fail {
    let v = safe_div(x, 0);
    v + 999
}

fn main() -> number {
    let bias = 100;
    handle caller(10) {
        Fail.raise(code) => code + bias,
        return(v) => v + 5000
    }
}
"#;
    // 0-shot abort skips `v + 999` AND skips `return(v) => v + 5000`, returns 77 + 100 = 177
    assert_eq!(run_jit(source), 177);
    let after = karte_gc::active_fiber_stack_count();
    assert_eq!(
        after, before,
        "0-shot abort 必须完整销毁 Fiber，不应残留活跃 Fiber 栈"
    );
}

#[test]
fn test_e2e_effect_return_clause_transforms_normal_completion() {
    let source = r#"
effect Fail {
    fn raise(code: number) -> never
}

fn safe_div(a: number, b: number) -> number with Fail {
    if b == 0 {
        perform Fail.raise(1)
    } else {
        a / b
    }
}

fn main() -> number {
    let mult = 10;
    handle safe_div(20, 4) {
        Fail.raise(_code) => -1,
        return(v) => v * mult + 3
    }
}
"#;
    // 20 / 4 = 5 -> return(v) => 5 * 10 + 3 = 53
    assert_eq!(run_jit(source), 53);
}

#[test]
fn test_e2e_effect_nested_handlers_forward_unmatched_effects() {
    let source = r#"
effect Ask {
    fn get() -> number
}

effect Fail {
    fn raise(code: number) -> never
}

fn compute(flag: number) -> number with Ask, Fail {
    let base = perform Ask.get();
    if flag == 0 {
        perform Fail.raise(base + 1)
    } else {
        base + flag
    }
}

fn main() -> number {
    let outer_val = 40;
    handle (
        handle compute(2) {
            Fail.raise(c) => c + 1000
        }
    ) {
        Ask.get() => resume(outer_val)
    }
}
"#;
    // compute(2) performs Ask.get() inside inner Fail handler -> forwarded to outer Ask handler -> resumes 40 -> 40 + 2 = 42
    assert_eq!(run_jit(source), 42);
}

#[test]
fn test_e2e_effect_multi_arg_perform() {
    let source = r#"
effect Math {
    fn combine(a: number, b: number) -> number
}

fn run_math(x: number, y: number) -> number with Math {
    perform Math.combine(x + 1, y + 2)
}

fn main() -> number {
    let k = 3;
    handle run_math(10, 20) {
        Math.combine(a, b) => resume(a * k + b)
    }
}
"#;
    // a = 11, b = 22, 11 * 3 + 22 = 55
    assert_eq!(run_jit(source), 55);
}

// ============================================================================
// 2. 真实 IEEE-754 浮点端到端 JIT 测试
// ============================================================================

#[test]
fn test_e2e_real_float_arithmetic_and_comparisons() {
    let source = r#"
fn main() -> number {
    let a: f64 = 1.5 + 2.5;
    let b: f64 = 3.0 / 2.0;
    let c: f64 = 3.5 - 1.25;
    let d: f64 = 2.5 * 4.0;
    let e: f64 = -2.5 + 5.0;

    let ok1 = if a == 4.0 { 1 } else { 0 };
    let ok2 = if b == 1.5 { 1 } else { 0 };
    let ok3 = if c == 2.25 { 1 } else { 0 };
    let ok4 = if d == 10.0 { 1 } else { 0 };
    let ok5 = if e == 2.5 { 1 } else { 0 };
    let ok6 = if 1.5 < 2.0 { 1 } else { 0 };
    let ok7 = if 2.0 <= 2.0 { 1 } else { 0 };
    let ok8 = if 3.5 > 1.2 { 1 } else { 0 };
    let ok9 = if 3.5 >= 3.5 { 1 } else { 0 };
    let ok10 = if 1.5 != 2.5 { 1 } else { 0 };
    let ok11 = if 2.5 < 1.5 { 0 } else { 1 };

    ok1 + ok2 + ok3 + ok4 + ok5 + ok6 + ok7 + ok8 + ok9 + ok10 + ok11
}
"#;
    assert_eq!(run_jit(source), 11);
}

#[test]
fn test_e2e_real_float_casts_and_function_calls() {
    let source = r#"
fn lerp(a: f64, b: f64, t: f64) -> f64 {
    a + (b - a) * t
}

fn main() -> number {
    let f1: f64 = (7 as f64) / (2 as f64);
    let i1: number = 3.9 as number;
    let i2: number = (-3.7) as number;
    let f32_val: f32 = 1.5 as f32;
    let f64_back: f64 = f32_val as f64;
    let mid: f64 = lerp(10.0, 20.0, 0.25);

    let ok1 = if f1 == 3.5 { 1 } else { 0 };
    let ok2 = if i1 == 3 { 1 } else { 0 };
    let ok3 = if i2 == -3 { 1 } else { 0 };
    let ok4 = if f64_back == 1.5 { 1 } else { 0 };
    let ok5 = if mid == 12.5 { 1 } else { 0 };
    let scaled: number = (mid * 2.0) as number;

    (ok1 + ok2 + ok3 + ok4 + ok5) * 100 + scaled
}
"#;
    // 5 * 100 + 25 = 525
    assert_eq!(run_jit(source), 525);
}

// ============================================================================
// 3. 泛型函数与泛型结构体 MIR 单态化 + JIT 端到端测试
// ============================================================================

#[test]
fn test_e2e_generic_function_monomorphization_number_and_bool() {
    let source = r#"
fn id<T>(x: T) -> T {
    x
}

fn main() -> number {
    let n = id(42);
    let b = id(true);
    if b { n + 1 } else { 0 }
}
"#;
    let mir = compile_to_verified_mir(source);
    assert!(
        mir.functions.contains_key("id__number"),
        "单态化应生成 id__number，实际函数列表: {:?}",
        mir.functions.keys().collect::<Vec<_>>()
    );
    assert!(
        mir.functions.contains_key("id__bool"),
        "单态化应生成 id__bool，实际函数列表: {:?}",
        mir.functions.keys().collect::<Vec<_>>()
    );
    assert_eq!(run_jit(source), 43);
}

#[test]
fn test_e2e_generic_struct_monomorphization_nested_point_pair() {
    let source = r#"
struct Point {
    x: number,
    y: number,
}

struct Pair<T, U> {
    first: T,
    second: U,
}

fn main() -> number {
    let pt = Point { x: 10, y: 20 };
    let p = Pair { first: pt, second: 30 };
    p.first.x + p.first.y + p.second
}
"#;
    let mir = compile_to_verified_mir(source);
    assert!(
        mir.struct_types.contains_key("Pair__Point__number"),
        "单态化应生成 Pair__Point__number，实际结构体列表: {:?}",
        mir.struct_types.keys().collect::<Vec<_>>()
    );
    assert_eq!(run_jit(source), 60);
}
