#[cfg(test)]
mod effect_source_pipeline_tests {
    use crate::execute_from_string;

    #[test]
    fn test_effect_pipeline_from_source() {
        // 匹配处理器：handle 1(x) { resume(x + 1) } in perform 1(10) => 11
        let src = "handle 1(x) { resume(x + 1) } in perform 1(10)";
        let result = execute_from_string(src).expect("pipeline execute failed");
        assert_eq!(result, 11);
    }

    #[test]
    fn test_effect_upward_propagation_from_source1() {
        let src = r#"
            handle 2(x) {resume(x*2)} in
            {
                handle 1(x) { resume(x + 1) } in
                    perform 2(10)
            }
        "#;
        let result = execute_from_string(src).expect("upward propagation execute failed");
        assert_eq!(result, 20);
    }

    #[test]
    fn test_effect_upward_propagation_from_source_cross_function1() {
        let src = r#"
            let f = |x| perform 2(x);
            handle 2(x) {resume(x*2)} in
            {
                f(10)
            }
        "#;
        let result = execute_from_string(src).expect("upward propagation execute failed");
        assert_eq!(result, 20);
    }
}

#[cfg(test)]
mod one_shot_effect_e2e_tests {
    use karte_codegen::vm::professional_executor::ProfessionalExecutor;
    use karte_hir::TypeChecker;
    use karte_lexer::tokenize;
    use karte_lir::lower::lower_mir_to_lir;
    use karte_lir::{OptimizationLevel, OptimizationPipeline};
    use karte_mir::{
        lower_expr_to_mir_with_rich_options, verify_mir_program, RichLoweringOptions,
    };
    use karte_parser::parse;

    fn run_one_shot_jit(source: &str) -> i64 {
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
            .unwrap_or_else(|errs| panic!("MIR 降低失败: {:?}", errs));
        if mir.functions.contains_key("main") {
            mir.set_main("main".to_string());
        }
        verify_mir_program(&mir).unwrap_or_else(|errs| panic!("MIR 验证失败: {:?}", errs));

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
            .unwrap_or_else(|err| panic!("JIT 执行失败: {}", err))
    }

    fn type_check_diagnostics(source: &str) -> karte_diagnostics::DiagnosticBag {
        let (tokens, lex_diags) = tokenize(source);
        assert!(!lex_diags.has_errors(), "词法错误: {:?}", lex_diags);
        let (expr_opt, parse_diags) = parse(&tokens);
        assert!(!parse_diags.has_errors(), "语法错误: {:?}", parse_diags);
        let expr = expr_opt.expect("解析应返回 AST");
        let mut checker = TypeChecker::new();
        let _ = checker.check_program(&expr);
        checker.diagnostics().clone()
    }

    #[test]
    fn test_one_shot_cross_function_perform_resume_reads_outer_locals() {
        let src = r#"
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
        // inner(5)=12+120=132, mid(5)=10+132=142, outer()=142+100-20=222
        assert_eq!(run_one_shot_jit(src), 222);
    }

    #[test]
    fn test_one_shot_zero_shot_abort_repeated_no_fiber_leak() {
        let src = r#"
effect Fail {
    fn raise(code: number) -> never
}

fn safe_div(a: number, b: number) -> number with Fail {
    if b == 0 {
        perform Fail.raise(a + 7)
    } else {
        a / b
    }
}

fn main() -> number {
    let mut total = 0;
    let mut i = 1;
    while i <= 10 {
        let v = handle safe_div(i, 0) {
            Fail.raise(code) => code * 2,
            return(x) => x + 9999
        };
        total = total + v;
        i = i + 1;
    }
    total
}
"#;
        // sum_{i=1..10} (i + 7) * 2 = 2 * (55 + 70) = 250
        let before = karte_gc::active_fiber_stack_count();
        assert_eq!(run_one_shot_jit(src), 250);
        let after = karte_gc::active_fiber_stack_count();
        assert!(
            after <= before,
            "重复 0-shot abort 不应泄漏活跃 Fiber 栈 (before={}, after={})",
            before,
            after
        );
    }

    #[test]
    fn test_one_shot_return_clause_and_nested_handlers() {
        let src = r#"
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
    let ok_path = handle (
        handle compute(2) {
            Fail.raise(c) => c + 1000,
            return(v) => v * 2
        }
    ) {
        Ask.get() => resume(outer_val)
    };
    let abort_path = handle (
        handle compute(0) {
            Fail.raise(c) => c + 100,
            return(v) => v * 999
        }
    ) {
        Ask.get() => resume(outer_val)
    };
    ok_path + abort_path
}
"#;
        // ok_path = (40 + 2) * 2 = 84
        // abort_path = (40 + 1) + 100 = 141
        assert_eq!(run_one_shot_jit(src), 225);
    }

    #[test]
    fn test_one_shot_multi_arg_perform_and_loop_generator() {
        let src = r#"
effect Math {
    fn combine(a: number, b: number) -> number
}

fn emit_step(i: number) -> number with Math {
    perform Math.combine(i, i * 10)
}

fn run_gen(n: number) -> number with Math {
    let mut sum = 0;
    let mut i = 1;
    while i <= n {
        let v = emit_step(i);
        sum = sum + v;
        i = i + 1;
    }
    sum
}

fn main() -> number {
    let weight = 2;
    handle run_gen(5) {
        Math.combine(a, b) => resume(a * weight + b)
    }
}
"#;
        // sum_{i=1..5} (i*2 + i*10) = 12 * 15 = 180
        assert_eq!(run_one_shot_jit(src), 180);
    }

    #[test]
    fn test_negative_multi_shot_resume_rejected() {
        let src = r#"
effect Choice {
    fn flip() -> bool
}

fn main() -> number {
    handle (if perform Choice.flip() { 1 } else { 2 }) {
        Choice.flip() => {
            let a = resume(true);
            let b = resume(false);
            a + b
        }
    }
}
"#;
        let diags = type_check_diagnostics(src);
        assert!(
            diags.has_errors(),
            "multi-shot resume 必须在编译期被拒绝，实际诊断: {:?}",
            diags
        );
    }

    #[test]
    fn test_negative_resume_captured_in_closure_rejected() {
        let src = r#"
effect Ask {
    fn get() -> number
}

fn main() -> number {
    handle (perform Ask.get()) {
        Ask.get() => {
            let k = |x: number| resume(x);
            k(42)
        }
    }
}
"#;
        let diags = type_check_diagnostics(src);
        assert!(
            diags.has_errors(),
            "闭包捕获 resume 必须在编译期被拒绝，实际诊断: {:?}",
            diags
        );
    }

    #[test]
    fn test_negative_unhandled_effect_on_main_rejected() {
        let src = r#"
effect Ask {
    fn get() -> number
}

fn main() -> number {
    perform Ask.get()
}
"#;
        let diags = type_check_diagnostics(src);
        assert!(
            diags.has_errors(),
            "main 中未处理的自定义效应必须在编译期被拒绝，实际诊断: {:?}",
            diags
        );
    }

    #[test]
    fn test_negative_effect_inside_kernel_fn_rejected() {
        let src = r#"
effect Ask {
    fn get() -> number
}

kernel fn bad_kernel(out: [f32]) {
    let _x = perform Ask.get();
}

fn main() -> number {
    0
}
"#;
        let diags = type_check_diagnostics(src);
        assert!(
            diags.has_errors(),
            "kernel fn 内部执行效应必须在编译期被拒绝，实际诊断: {:?}",
            diags
        );
    }
}
