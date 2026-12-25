//! Phase 0–3 端到端加固回归测试套件
//!
//! 锁定全栈核心成果：
//! 1. 真实 IEEE-754 浮点（f64/f32 算术、除法、比较、取反、`number <-> f64/f32` 转换）
//! 2. 泛型单态化（多态 `fn id<T>(x: T) -> T` 在 `number`/`bool`/`string` 实例化 + `Pair<Point, number>`）
//! 3. 类型健全性负向测试（拒绝不合法泛型赋值、参数类型错、返回类型错、循环外 `break`、字符串加结构体）
//! 4. AI 友好语法端到端执行（无分号块语句、`let (a, b)`、`let mut`、无 `else` 的 `if let`、链式调用、`-abs(x)`、`(s.cb)(42)`）
//! 5. 标准库 P0 回归（真实 `std/hashmap.karte`、`std/array.karte`、`std/string.karte` 在 JIT 中执行）

#[cfg(test)]
mod tests {
    use karte_codegen::vm::professional_executor::ProfessionalExecutor;
    use karte_diagnostics::DiagnosticBag;
    use karte_hir::TypeChecker;
    use karte_lexer::tokenize;
    use karte_lir::lower::lower_mir_to_lir;
    use karte_lir::{OptimizationLevel, OptimizationPipeline};
    use karte_mir::{
        lower_expr_to_mir_with_rich_options, verify_mir_program, MirProgram, RichLoweringOptions,
    };
    use karte_parser::parse;
    use std::path::PathBuf;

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
            .unwrap_or_else(|errs| panic!("MIR 验证失败: {:?}\n源码:\n{}", errs, source));
        mir
    }

    fn run_verified_jit(source: &str) -> i64 {
        let mir = compile_to_verified_mir(source);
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

    fn check_source_diagnostics(source: &str) -> DiagnosticBag {
        let (tokens, mut diags) = tokenize(source);
        if diags.has_errors() {
            return diags;
        }
        let (expr_opt, parse_diags) = parse(&tokens);
        diags.extend(parse_diags);
        if diags.has_errors() {
            return diags;
        }
        if let Some(expr) = expr_opt {
            let mut checker = TypeChecker::new();
            let _ = checker.check_program(&expr);
            diags.extend(checker.diagnostics().clone());
        }
        diags
    }

    fn run_with_std_file(std_file: &str, main_code: &str) -> i64 {
        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let std_path = manifest_dir.join("..").join("std").join(std_file);
        let raw_std = std::fs::read_to_string(&std_path)
            .unwrap_or_else(|e| panic!("读取 {:?} 失败: {}", std_path, e));
        // 去掉首行 `module std.xxx` 以便与内联 `main` 在单编译单元中执行真实标准库代码
        let stripped: String = raw_std
            .lines()
            .filter(|line| !line.trim_start().starts_with("module "))
            .collect::<Vec<_>>()
            .join("\n");
        let combined = format!("{}\n\n{}", stripped, main_code);
        run_verified_jit(&combined)
    }

    // ========================================================================
    // 1. 真实 IEEE-754 浮点端到端回归
    // ========================================================================

    #[test]
    fn test_e2e_float_f64_f32_arith_div_neg_cmp_casts() {
        let src = r#"
fn weighted_avg(a: f64, b: f64) -> f64 {
    (a * 0.25) + (b * 0.75)
}

fn main() -> number {
    let sum: f64 = 1.5 + 2.5;
    let diff: f64 = 5.5 - 1.25;
    let prod: f64 = 2.5 * 4.0;
    let quot: f64 = 3.0 / 2.0;
    let neg: f64 = -quot;
    let avg: f64 = weighted_avg(10.0, 20.0);

    let from_int: f64 = (7 as f64) / (2 as f64);
    let trunc_pos: number = 3.9 as number;
    let trunc_neg: number = (-3.7) as number;
    let f32_v: f32 = 2.25 as f32;
    let f64_v: f64 = f32_v as f64;

    let mut score = 0;
    if sum == 4.0 { score = score + 1; }
    if diff == 4.25 { score = score + 1; }
    if prod == 10.0 { score = score + 1; }
    if quot == 1.5 { score = score + 1; }
    if neg == -1.5 { score = score + 1; }
    if avg == 17.5 { score = score + 1; }
    if from_int == 3.5 { score = score + 1; }
    if trunc_pos == 3 { score = score + 1; }
    if trunc_neg == -3 { score = score + 1; }
    if f64_v == 2.25 { score = score + 1; }
    if 1.5 < 2.0 && 2.0 <= 2.0 && 3.5 > 1.2 && 3.5 >= 3.5 && 1.5 != 2.5 {
        score = score + 1;
    }
    score
}
"#;
        assert_eq!(run_verified_jit(src), 11);
    }

    // ========================================================================
    // 2. 泛型单态化端到端回归
    // ========================================================================

    #[test]
    fn test_e2e_generic_id_number_bool_string() {
        let src = r#"
fn id<T>(x: T) -> T {
    x
}

fn main() -> number {
    let n = id(42);
    let b = id(true);
    let s = id("hello");
    let bonus = if b { 1 } else { 0 };
    let str_ok = if s == "hello" { 5 } else { 0 };
    n + bonus + str_ok
}
"#;
        let mir = compile_to_verified_mir(src);
        assert!(mir.functions.contains_key("id__number"));
        assert!(mir.functions.contains_key("id__bool"));
        assert_eq!(run_verified_jit(src), 48);
    }

    #[test]
    fn test_e2e_generic_struct_pair_point_number() {
        let src = r#"
struct Point {
    x: number,
    y: number,
}

struct Pair<T, U> {
    first: T,
    second: U,
}

fn main() -> number {
    let p = Pair {
        first: Point { x: 10, y: 20 },
        second: 30,
    };
    p.first.x + p.first.y + p.second
}
"#;
        let mir = compile_to_verified_mir(src);
        assert!(mir.struct_types.contains_key("Pair__Point__number"));
        assert_eq!(run_verified_jit(src), 60);
    }

    // ========================================================================
    // 3. 类型健全性负向测试
    // ========================================================================

    #[test]
    fn test_negative_soundness_rejections() {
        let cases = [
            (
                "generic instantiation assigned to wrong type",
                r#"
fn id<T>(x: T) -> T { x }
fn main() -> number {
    let s: string = id(1);
    len(s)
}
"#,
            ),
            (
                "wrong function argument type",
                r#"
fn add1(x: number) -> number { x + 1 }
fn main() -> number { add1("oops") }
"#,
            ),
            (
                "wrong return type",
                r#"
fn bad_ret() -> number { true }
fn main() -> number { bad_ret() }
"#,
            ),
            (
                "break outside loop",
                r#"
fn main() -> number {
    break;
    0
}
"#,
            ),
            (
                "string plus struct rejected",
                r#"
struct Point { x: number, y: number }
fn main() -> number {
    let p = Point { x: 1, y: 2 };
    let s = "hi" + p;
    len(s)
}
"#,
            ),
        ];

        for (label, src) in cases {
            let diags = check_source_diagnostics(src);
            assert!(
                diags.has_errors(),
                "健全性负向用例 `{}` 必须产生编译错误，实际无错误！\n源码:\n{}",
                label,
                src
            );
        }
    }

    // ========================================================================
    // 4. AI 友好语法端到端回归
    // ========================================================================

    #[test]
    fn test_e2e_ai_friendly_syntax_suite() {
        // 先验证内建方法后缀链 `trim(s).len()` 与多重一元运算符通过前端解析与类型检查
        let frontend_src = r#"
fn main() -> number {
    let s = "  karte  ";
    let a: number = trim(s).len();
    let b: number = -abs(-7);
    let c: number = --5;
    let d: bool = !!true;
    if d { a + b + c } else { 0 }
}
"#;
        let front_diags = check_source_diagnostics(frontend_src);
        assert!(
            !front_diags.has_errors(),
            "trim(s).len() 与多重一元运算符应通过前端检查: {:?}",
            front_diags
        );

        let src = r#"
effect Ask {
    fn bias() -> number
}

struct Holder {
    cb: fn(number) -> number,
}

fn str_len(s: string) -> number {
    len(s)
}

fn main() -> number {
    let (a, b) = (10, 20);
    let mut acc = 0;

    if a < b {
        acc = acc + a + b
    }

    let opt = Some(7);
    if let Some(v) = opt {
        acc = acc + v
    }

    match a {
        10 => { acc = acc + 3 },
        _ => { acc = acc + 0 },
    }

    handle (perform Ask.bias()) {
        Ask.bias() => resume(5)
    }

    let trimmed_len = trim("  karte  ").str_len();
    let neg_abs = -abs(-7);
    let f = |x: number| x + 1;
    let h = Holder { cb: f };
    let cb_res = (h.cb)(42);

    // acc = 30 + 7 + 3 = 40; trimmed_len = 5; neg_abs = -7; cb_res = 43
    // total = 40 + 5 - 7 + 43 = 81
    acc + trimmed_len + neg_abs + cb_res
}
"#;
        assert_eq!(run_verified_jit(src), 81);
    }

    // ========================================================================
    // 5. 标准库 P0 回归（直接执行真实 std/*.karte）
    // ========================================================================

    #[test]
    fn test_e2e_std_hashmap_slot0_tombstone_delete_reinsert() {
        let main_code = r#"
fn main() -> number {
    let m = hm_new(4);
    hm_insert(m, "a", "va");
    hm_insert(m, "b", "vb");
    hm_insert(m, "c", "vc");
    hm_insert(m, "d", "vd");

    let mut ok = 0;
    // cap=4 满表必然占据 slot 0，验证所有 4 个槽位（含 slot 0）查找正确
    if hm_len(m) == 4 { ok = ok + 1; }
    if hm_contains(m, "a") == 1 && hm_get(m, "a") == "va" { ok = ok + 1; }
    if hm_contains(m, "b") == 1 && hm_get(m, "b") == "vb" { ok = ok + 1; }
    if hm_contains(m, "d") == 1 && hm_get(m, "d") == "vd" { ok = ok + 1; }

    // 删除后检查 tombstone 不截断后续探测链（含跨 slot 0 回绕）
    hm_remove(m, "b");
    if hm_contains(m, "b") == 0 && hm_len(m) == 3 {
        ok = ok + 1;
    }
    if hm_contains(m, "a") == 1 && hm_contains(m, "c") == 1 && hm_contains(m, "d") == 1 {
        ok = ok + 1;
    }

    // 复用 tombstone 重新插入并覆盖更新
    hm_insert(m, "b", "vb2");
    hm_insert(m, "a", "va2");
    if hm_len(m) == 4 && hm_get(m, "b") == "vb2" && hm_get(m, "a") == "va2" {
        ok = ok + 1;
    }
    ok
}
"#;
        assert_eq!(run_with_std_file("hashmap.karte", main_code), 7);
    }

    #[test]
    fn test_e2e_std_array_insert_at_grow_join_to_string() {
        let main_code = r#"
fn main() -> number {
    let mut arr = array_new(2);
    arr = array_push(arr, 10);
    arr = array_push(arr, 30);
    // 触发容量满时的扩容与右移插入（array_insert_at 扩容后返回新数组指针）
    arr = array_insert_at(arr, 1, 20);
    arr = array_insert_at(arr, 0, 5);
    arr = array_insert_at(arr, 4, 40);

    let mut ok = 0;
    if array_len(arr) == 5 { ok = ok + 1; }
    if array_get(arr, 0) == 5 && array_get(arr, 1) == 10 && array_get(arr, 2) == 20 && array_get(arr, 3) == 30 && array_get(arr, 4) == 40 {
        ok = ok + 1;
    }
    if array_join(arr, ",") == "5,10,20,30,40" { ok = ok + 1; }
    if array_to_string(arr) == "[5, 10, 20, 30, 40]" { ok = ok + 1; }
    ok
}
"#;
        assert_eq!(run_with_std_file("array.karte", main_code), 4);
    }

    #[test]
    fn test_e2e_std_string_trim_and_slice_range() {
        let main_code = r#"
fn main() -> number {
    let mut ok = 0;
    if trim("  hello  ") == "hello" { ok = ok + 1; }
    if trim("   ") == "" { ok = ok + 1; }
    if trim("") == "" { ok = ok + 1; }
    if trim_start("  abc ") == "abc " { ok = ok + 1; }
    if trim_end(" abc  ") == " abc" { ok = ok + 1; }
    if slice_range("abcdef", 1, 4) == "bcd" { ok = ok + 1; }
    if slice_range("abcdef", 4, 2) == "" { ok = ok + 1; }
    if slice_range("abc", -5, 10) == "abc" { ok = ok + 1; }
    ok
}
"#;
        assert_eq!(run_with_std_file("string.karte", main_code), 8);
    }
}
