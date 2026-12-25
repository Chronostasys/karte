//! Wave 7B 决策树模式匹配编译器端到端 JIT 测试
//!
//! 覆盖：
//! 1. Guard 失败后必须重新测试下一个 arm 的模式（修复 P0 跳入错误分支/未初始化结果）
//! 2. 闭包捕获仅出现在 `arm.guard` 中的外层自由变量
//! 3. 任意深度嵌套模式（嵌套构造器、混合字面量与变量多参构造器、嵌套结构体+枚举/字面量字段模式）
//! 4. 所有生成的 MIR 均通过 `verify_mir_program`

use karte_codegen::vm::professional_executor::ProfessionalExecutor;
use karte_hir::TypeChecker;
use karte_lexer::tokenize;
use karte_lir::lower::lower_mir_to_lir;
use karte_lir::{OptimizationLevel, OptimizationPipeline};
use karte_mir::{
    lower_expr_to_mir_with_rich_options, verify_mir_program, RichLoweringOptions,
};
use karte_parser::parse;

fn run_match_jit(source: &str) -> i64 {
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
        .unwrap_or_else(|errs| panic!("MIR 验证失败: {:?}\nMIR:\n{}", errs, mir));

    let mut lir = lower_mir_to_lir(&mir)
        .unwrap_or_else(|errs| panic!("LIR 降低失败: {:?}", errs));
    let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
    pipeline
        .optimize(&mut lir)
        .unwrap_or_else(|errs| panic!("LIR 优化失败: {:?}", errs));

    let mut executor =
        ProfessionalExecutor::new_with_jit(false).expect("创建 JIT 执行器失败");
    executor
        .execute_with_jit(&lir)
        .unwrap_or_else(|err| panic!("JIT 执行失败: {}\n源码:\n{}", err, source))
}

#[test]
fn test_match_guard_failure_retests_next_arm_some_fallback() {
    let src = r#"
fn main() -> number {
    match Some(-5) {
        Some(x) if x > 0 => 1,
        Some(x) => x,
        None => 999,
    }
}
"#;
    assert_eq!(run_match_jit(src), -5);
}

#[test]
fn test_match_guard_failure_does_not_fall_into_none_arm() {
    let src = r#"
fn classify(v: Option<number>) -> number {
    match v {
        Some(x) if x > 0 => 1,
        None => 999,
        _ => 42,
    }
}

fn main() -> number {
    let a = classify(Some(-5));
    let b = classify(Some(10));
    let c = classify(None);
    // a = 42 (NOT 999!), b = 1, c = 999 => 1042
    a + b + c
}
"#;
    assert_eq!(run_match_jit(src), 1042);
}

#[test]
fn test_match_closure_captures_variable_only_in_guard() {
    let src = r#"
fn main() -> number {
    let threshold = 10;
    let check = |opt: Option<number>| -> number {
        match opt {
            Some(x) if x > threshold => x,
            Some(_) => 1,
            None => 0,
        }
    };
    check(Some(15)) + check(Some(5)) + check(None)
}
"#;
    // 15 + 1 + 0 = 16
    assert_eq!(run_match_jit(src), 16);
}

#[test]
fn test_match_nested_constructors_and_mixed_literal_variable_args() {
    let src = r#"
enum Event {
    Pair(number, number),
    Empty,
}

fn eval_result(r: Result<Option<number>, number>) -> number {
    match r {
        Ok(Some(42)) => 1000,
        Ok(Some(x)) => x + 10,
        Ok(None) => 200,
        Err(e) => e + 500,
    }
}

fn eval_event(ev: Event) -> number {
    match ev {
        Event::Pair(0, y) => y + 100,
        Event::Pair(x, 0) => x + 200,
        Event::Pair(x, y) => x * 10 + y,
        Event::Empty => 7,
    }
}

fn main() -> number {
    let r_sum = eval_result(Ok(Some(42)))
        + eval_result(Ok(Some(5)))
        + eval_result(Ok(None))
        + eval_result(Err(3));
    let e_sum = eval_event(Event::Pair(0, 9))
        + eval_event(Event::Pair(8, 0))
        + eval_event(Event::Pair(2, 3))
        + eval_event(Event::Empty);
    // r_sum = 1000 + 15 + 200 + 503 = 1718
    // e_sum = 109 + 208 + 23 + 7 = 347
    r_sum + e_sum
}
"#;
    assert_eq!(run_match_jit(src), 2065);
}

#[test]
fn test_match_nested_struct_with_enum_and_literal_fields() {
    let src = r#"
struct Point {
    x: number,
    y: number,
}

struct OptPair {
    first: Option<number>,
    second: Option<number>,
}

enum Wrap {
    Boxed(Point),
    Empty,
}

fn eval_pair(p: OptPair) -> number {
    match p {
        OptPair { first: Some(1), second: Some(2) } => 100,
        OptPair { first: Some(1), second: Some(y) } => y + 20,
        OptPair { first: Some(x), second: None } => x + 50,
        _ => 1,
    }
}

fn eval_wrap(w: Wrap) -> number {
    match w {
        Wrap::Boxed(Point { x: 0, y }) => y + 10,
        Wrap::Boxed(Point { x, y }) => x * 10 + y,
        Wrap::Empty => 3,
    }
}

fn main() -> number {
    let p1 = eval_pair(OptPair { first: Some(1), second: Some(2) });
    let p2 = eval_pair(OptPair { first: Some(1), second: Some(7) });
    let p3 = eval_pair(OptPair { first: Some(4), second: None });
    let p4 = eval_pair(OptPair { first: None, second: None });
    let w1 = eval_wrap(Wrap::Boxed(Point { x: 0, y: 6 }));
    let w2 = eval_wrap(Wrap::Boxed(Point { x: 3, y: 4 }));
    let w3 = eval_wrap(Wrap::Empty);
    // p = 100 + 27 + 54 + 1 = 182
    // w = 16 + 34 + 3 = 53
    p1 + p2 + p3 + p4 + w1 + w2 + w3
}
"#;
    assert_eq!(run_match_jit(src), 235);
}

#[test]
fn test_match_tuple_range_string_float_binding_and_struct_rest() {
    let src = r#"
struct Point3 {
    x: number,
    y: number,
    z: number,
}

fn eval_tuple(t: (number, Option<number>)) -> number {
    match t {
        (0, Some(v)) => v + 100,
        (a, Some(b)) => a * 10 + b,
        (a, None) => a,
    }
}

fn eval_range(n: number) -> number {
    match n {
        -10..=-1 => 1,
        0 => 2,
        1..=5 => 3,
        6..10 => 4,
        _ => 5,
    }
}

fn eval_str(s: string) -> number {
    match s {
        "alpha" => 10,
        "beta" => 20,
        "" => 30,
        _ => 99,
    }
}

fn eval_float(f: f64) -> number {
    match f {
        0.0 => 1,
        3.5 => 2,
        -2.25 => 3,
        _ => 9,
    }
}

fn eval_binding(opt: Option<number>, n: number, p: Point3) -> number {
    let a = match opt {
        whole @ Some(v) if v > 5 => match whole {
            Some(inner) => inner + v,
            None => 0,
        },
        _ => 1,
    };
    let b = match n {
        k @ 10..=20 => k + 100,
        _ => 0,
    };
    let c = match p {
        Point3 { x: 0, z, .. } => z + 50,
        Point3 { x, .. } => x + 7,
    };
    a + b + c
}

fn main() -> number {
    // tuples: (0, Some(5)) -> 105, (2, Some(3)) -> 23, (4, None) -> 4 => 132
    let t_sum = eval_tuple((0, Some(5))) + eval_tuple((2, Some(3))) + eval_tuple((4, None));
    // ranges: -5 -> 1, 0 -> 2, 1 -> 3, 5 -> 3, 6 -> 4, 9 -> 4, 10 -> 5 => 22
    let r_sum = eval_range(-5) + eval_range(0) + eval_range(1) + eval_range(5)
        + eval_range(6) + eval_range(9) + eval_range(10);
    // strings: 10 + 20 + 30 + 99 => 159
    let s_sum = eval_str("alpha") + eval_str("beta") + eval_str("") + eval_str("gamma");
    // floats: -0.0 == 0.0 -> 1, 3.5 -> 2, -2.25 -> 3, 1.0 -> 9 => 15
    let f_sum = eval_float(-0.0) + eval_float(3.5) + eval_float(-2.25) + eval_float(1.0);
    // bindings & struct rest:
    // a: Some(7) -> 14, b: 15 -> 115, c: Point3{0,99,8} -> 58 => 187
    // second: a: Some(2) -> 1, b: 25 -> 0, c: Point3{3,99,8} -> 10 => 11
    let b_sum = eval_binding(Some(7), 15, Point3 { x: 0, y: 99, z: 8 })
        + eval_binding(Some(2), 25, Point3 { x: 3, y: 99, z: 8 });
    // Total = 132 + 22 + 159 + 15 + 187 + 11 = 526
    t_sum + r_sum + s_sum + f_sum + b_sum
}
"#;
    assert_eq!(run_match_jit(src), 526);
}

#[test]
fn test_sys_file_io_and_string_builder_e2e_jit() {
    let unique_path = format!(
        "/tmp/karte_wave8_jit_e2e_{}.txt",
        std::process::id()
    );
    let _ = std::fs::remove_file(&unique_path);

    let src = format!(
        r#"
fn main() -> number {{
    let t0 = sys_clock_ns();
    let sb = sb_new(16);
    let mut i = 0;
    while i < 200 {{
        sb = sb_push_str(sb, "item-");
        sb = sb_push_int(sb, i);
        sb = sb_push_char(sb, 10);
        i = i + 1;
    }};
    let expected_len = sb_len(sb);
    let content = sb_finish(sb);
    let path = "{path}";
    let wr = sys_write_file(path, content);
    let ex1 = if sys_file_exists(path) {{ 1 }} else {{ 0 }};
    let loaded = sys_read_file(path);
    let eq_ok = if loaded == content {{ 1 }} else {{ 0 }};
    let rm = sys_remove_file(path);
    let ex2 = if sys_file_exists(path) {{ 1 }} else {{ 0 }};
    let missing_env = sys_env_get("KARTE_WAVE8_NONEXISTENT_VAR_9999");
    let env_ok = if unsafe_cast(missing_env) == 0 {{ 1 }} else {{ 0 }};
    let path_env = sys_env_get("PATH");
    let path_ok = if unsafe_cast(path_env) != 0 {{ 1 }} else {{ 0 }};
    let missing_file = sys_read_file(path);
    let missing_ok = if unsafe_cast(missing_file) == 0 {{ 1 }} else {{ 0 }};
    let t1 = sys_clock_ns();
    let clk_ok = if t1 >= t0 {{ 1 }} else {{ 0 }};
    // wr == 0, expected_len > 1500, ex1 == 1, eq_ok == 1, rm == 0, ex2 == 0, env_ok == 1, path_ok == 1, missing_ok == 1, clk_ok == 1
    if wr == 0 && expected_len > 1500 && ex1 == 1 && eq_ok == 1 && rm == 0 && ex2 == 0 && env_ok == 1 && path_ok == 1 && missing_ok == 1 && clk_ok == 1 {{
        42
    }} else {{
        -1
    }}
}}
"#,
        path = unique_path
    );
    assert_eq!(run_match_jit(&src), 42);
    let _ = std::fs::remove_file(&unique_path);
}

#[test]
fn test_returned_enums_and_nested_struct_payloads_survive_stack_clobber() {
    let src = r#"
struct Vec3 {
    x: f64,
    y: f64,
    z: f64,
}

struct Ray {
    orig: Vec3,
    dir: Vec3,
}

struct ScatterResult {
    attenuation: Vec3,
    scattered: Ray,
}

enum Material {
    Lambertian(Vec3),
    Metal(Vec3, f64),
    Dielectric(f64),
}

fn make_opt(v: Vec3) -> Option<Vec3> {
    Some(v)
}

fn make_mat_lambertian(c: Vec3) -> Material {
    Material::Lambertian(c)
}

fn make_mat_metal(c: Vec3, fuzz: f64) -> Material {
    Material::Metal(c, fuzz)
}

fn id_vec(v: Vec3) -> Vec3 {
    v
}

fn make_scatter(att: Vec3, o: Vec3, d: Vec3) -> Option<ScatterResult> {
    let r = Ray { orig: o, dir: d };
    let sr = ScatterResult { attenuation: att, scattered: r };
    Some(sr)
}

fn clobber(a: number, b: number, c: number) -> number {
    let s1 = Vec3 { x: 999.0, y: 888.0, z: 777.0 };
    let s2 = Vec3 { x: 666.0, y: 555.0, z: 444.0 };
    let _ = s1.x + s2.z;
    a + b + c
}

fn main() -> number {
    let o = make_opt(Vec3 { x: 1.5, y: 2.5, z: 3.5 });
    let m1 = make_mat_lambertian(Vec3 { x: 0.5, y: 1.0, z: 1.5 });
    let m2 = make_mat_metal(Vec3 { x: 2.0, y: 3.0, z: 4.0 }, 0.25);
    let sr = make_scatter(
        Vec3 { x: 1.0, y: 2.0, z: 3.0 },
        Vec3 { x: 4.0, y: 5.0, z: 6.0 },
        Vec3 { x: 7.0, y: 8.0, z: 9.0 }
    );
    let iv = id_vec(Vec3 { x: 10.0, y: 20.0, z: 30.0 });

    let _ = clobber(100, 200, 300);
    let _ = clobber(400, 500, 600);

    let r1 = match o {
        Some(v) => ((v.x + v.y + v.z) * 10.0) as number,
        None => -1,
    };
    let r2 = match m1 {
        Material::Lambertian(c) => ((c.x + c.y + c.z) * 10.0) as number,
        Material::Metal(_, _) => -2,
        Material::Dielectric(_) => -3,
    };
    let r3 = match m2 {
        Material::Metal(c, fuzz) => ((c.x + c.y + c.z + fuzz) * 100.0) as number,
        _ => -4,
    };
    let r4 = match sr {
        Some(res) => (res.attenuation.x + res.scattered.orig.y + res.scattered.dir.z) as number,
        None => -5,
    };
    let r5 = (iv.x + iv.y + iv.z) as number;
    if r1 != 75 { return 100000 + r1; };
    if r2 != 30 { return 200000 + r2; };
    if r3 != 925 { return 300000 + r3; };
    if r4 != 15 { return 400000 + r4; };
    if r5 != 60 { return 500000 + r5; };
    // r1 = 75, r2 = 30, r3 = 925, r4 = 1+5+9 = 15, r5 = 60 => total = 1105
    r1 + r2 + r3 + r4 + r5
}
"#;
    assert_eq!(run_match_jit(src), 1105);
}
