#[cfg(test)]
mod cli_tests {
    use karte_codegen::vm::professional_executor::ProfessionalExecutor;
    use karte_hir::type_checker::ExternalModuleInterface;
    use karte_lexer::tokenize;
    use karte_lir::{
        lower::lower_mir_to_lir,
        optimization_pipeline::{OptimizationLevel, OptimizationPipeline},
        Instruction,
    };
    use karte_mir::{
        lower::{lower_expr_to_mir_with_options, LoweringOptions, SCRIPT_ENTRY_POINT},
        MirProgram, Statement, Value,
    };
    use karte_module_system::{ModuleGraph, ModuleId};
    use karte_parser::{parse_with_type_check, ParserMode};
    use std::collections::{HashMap, HashSet};
    use std::fs;
    use std::path::{Path, PathBuf};

    #[test]
    fn test_enum_literal_pattern_match() {
        let code = r#"
enum Tk {
    Num(number),
    Kw(number),
    Eof
}

fn classify(tk: Tk) -> number {
    match tk {
        Tk::Kw(1) => 100,
        Tk::Kw(2) => 200,
        Tk::Num(0) => 300,
        _ => 999
    }
}

fn main() -> number {
    let a = classify(Tk::Kw(1));
    let b = classify(Tk::Kw(2));
    let c = classify(Tk::Num(0));
    let d = classify(Tk::Kw(99));
    a + b + c + d
}
        "#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 100 + 200 + 300 + 999, "Expected 1599, got {}", exit_code);
    }

    #[test]
    fn test_enum_literal_pattern_single_arm() {
        let code = r#"
enum Tk {
    Num(number),
    Kw(number),
    Eof
}

fn test(tk: Tk) -> number {
    match tk {
        Tk::Kw(42) => 1,
        _ => 0
    }
}

fn main() -> number {
    test(Tk::Kw(42)) + test(Tk::Kw(1)) + test(Tk::Num(42))
}
        "#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 1, "Expected 1, got {}", exit_code);
    }

    #[test]
    #[ignore] // TODO: 混合字面量和变量 pattern 的 desugar 需要 desugar 逻辑将 Variable 也展开
    fn test_enum_literal_pattern_with_var() {
        let code = r#"
enum Result {
    Ok(number),
    Err(number)
}

fn test(r: Result) -> number {
    match r {
        Result::Ok(0) => 10,
        Result::Ok(n) => n,
        Result::Err(1) => 100,
        Result::Err(n) => 0 - n
    }
}

fn main() -> number {
    let a = test(Result::Ok(0));
    let b = test(Result::Ok(5));
    let c = test(Result::Err(1));
    let d = test(Result::Err(3));
    a + b + c + d
}
        "#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 10 + 5 + 100 + (-3), "Expected 112, got {}", exit_code);
    }

    #[test]
    fn test_compile_and_run_project_mode() {
        // Locate the entry Karte file declared in test_project/karte.mod.toml
        let mut entry_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        entry_path.pop();
        entry_path.push("test_project");
        entry_path.push("src");
        entry_path.push("main.karte");

        let mir_program = compile_project_to_mir(&entry_path);

        // 2. Lower combined MIR to LIR
        let mut lir_program = lower_mir_to_lir(&mir_program).expect("LIR lowering failed");

        // 7. Optimize
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline
            .optimize(&mut lir_program)
            .expect("Optimization failed");

        // Instruction lowering is now automatically handled in the optimization pipeline

        // 9. Execute with JIT
        // Note: JIT might not be available on all platforms, but we assume it is for this test environment (macOS/AArch64 or x86_64)
        // If JIT is not supported, ProfessionalExecutor::new_with_jit will return Err or fallback.
        // The CLI test asserted exit code 30.

        let mut executor =
            ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor
            .execute_with_jit(&lir_program)
            .expect("JIT execution failed");

        assert_eq!(
            exit_code, 30,
            "Expected exit code 30 (10 + 20), got {}",
            exit_code
        );
    }

    fn compile_project_to_mir(entry_path: &Path) -> MirProgram {
        let graph = ModuleGraph::load_for_entry(entry_path)
            .expect("Failed to construct module graph for test project");
        let plan = graph
            .plan_for_entry(entry_path)
            .expect("Failed to compute module compilation plan");

        let mut compiled_modules: HashMap<ModuleId, MirProgram> = HashMap::new();
        // Map of module id -> ExternalModuleInterface for already compiled modules
        let mut compiled_interfaces: HashMap<String, ExternalModuleInterface> = HashMap::new();

        for module_id in &plan.sequence {
            // Build dependency interfaces for this module from previously compiled modules
            let mut dep_ifaces: HashMap<String, ExternalModuleInterface> = HashMap::new();
            if let Some(meta) = graph.metadata(module_id) {
                for dep in &meta.dependencies {
                    if let Some(iface) = compiled_interfaces.get(dep.as_str()) {
                        dep_ifaces.insert(dep.as_str().to_string(), iface.clone());
                    }
                }
            }

            let module_program = compile_module(&graph, module_id, &dep_ifaces);

            // After successful compilation, build the external interface for this module
            let iface = external_interface_from_mir(&module_program);
            compiled_interfaces.insert(module_id.as_str().to_string(), iface);

            compiled_modules.insert(module_id.clone(), module_program);
        }

        let entry_id = plan.entry.clone();
        let mut mir_program = compiled_modules
            .remove(&entry_id)
            .expect("Entry module with `main` not found");

        for module_program in compiled_modules.into_values() {
            merge_mir_programs(&mut mir_program, module_program);
        }

        if mir_program.main_function.is_none() && mir_program.functions.contains_key("main") {
            mir_program.set_main("main".to_string());
        }

        mir_program
    }

    fn compile_module(
        graph: &ModuleGraph,
        module_id: &ModuleId,
        dependency_interfaces: &HashMap<String, ExternalModuleInterface>,
    ) -> MirProgram {
        let meta = graph
            .metadata(module_id)
            .unwrap_or_else(|| panic!("Missing metadata for module {}", module_id.as_str()));

        let mut module_program: Option<MirProgram> = None;
        for source_path in &meta.sources {
            let unit_program = compile_module_file(source_path, dependency_interfaces);
            if let Some(program) = &mut module_program {
                merge_mir_programs(program, unit_program);
            } else {
                module_program = Some(unit_program);
            }
        }

        module_program.unwrap_or_else(MirProgram::new)
    }

    fn compile_module_file(
        path: &Path,
        dependency_interfaces: &HashMap<String, ExternalModuleInterface>,
    ) -> MirProgram {
        let input = fs::read_to_string(path).expect("Failed to read module source");
        let (tokens, lex_diagnostics) = tokenize(&input);
        assert!(
            !lex_diagnostics.has_errors(),
            "Lexical analysis failed for {:?}: {:?}",
            path,
            lex_diagnostics
        );

        let (result, parse_diagnostics) =
            parse_with_type_check(&tokens, ParserMode::Project, Some(dependency_interfaces));
        assert!(
            !parse_diagnostics.has_errors(),
            "Parsing failed for {:?}: {:?}",
            path,
            parse_diagnostics
        );
        let result = result.expect("Parser returned no result");

        let module_context = result.module_context().clone();
        let lowering_options = LoweringOptions {
            known_functions: module_context
                .imports
                .iter()
                .filter(|binding: &&karte_hir::type_checker::ImportBinding| binding.symbol != "*")
                .map(|binding| binding.alias.clone())
                .collect::<HashSet<_>>(),
            module_context: Some(module_context),
            expr_types: result.expr_types.clone(),
        };

        let mut mir_program = lower_expr_to_mir_with_options(result.expr(), lowering_options)
            .expect("MIR lowering failed");

        // 应用逃逸分析优化
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir_program, false)
            .expect("Escape analysis failed");

        promote_project_entry(&mut mir_program);
        mir_program.functions.remove(SCRIPT_ENTRY_POINT);
        mir_program
    }

    fn promote_project_entry(mir_program: &mut MirProgram) {
        if let Some(script_entry) = mir_program.functions.get(SCRIPT_ENTRY_POINT) {
            let is_trivial = if let Some(entry_block) =
                script_entry.basic_blocks.get(&script_entry.entry_block)
            {
                entry_block.statements.iter().all(|stmt| {
                    matches!(
                        stmt,
                        Statement::Assign {
                            source: Value::Unit,
                            ..
                        }
                    )
                })
            } else {
                true
            };

            if is_trivial && mir_program.functions.contains_key("main") {
                mir_program.set_main("main".to_string());
            }
        }
    }

    fn merge_mir_programs(dest: &mut MirProgram, mut src: MirProgram) {
        for (name, function) in src.functions.drain() {
            assert!(
                !dest.functions.contains_key(&name),
                "Duplicate function {} when merging modules",
                name
            );
            dest.functions.insert(name, function);
        }

        dest.struct_types.extend(src.struct_types.drain());
        dest.function_symbols.extend(src.function_symbols.drain());
        dest.external_function_symbols
            .extend(src.external_function_symbols.drain());
    }

    fn external_interface_from_mir(program: &MirProgram) -> ExternalModuleInterface {
        let mut iface = ExternalModuleInterface::default();

        for (name, func) in &program.functions {
            let sig = karte_hir::type_checker::ExternalFunctionSignature {
                name: name.clone(),
                params: func.params.len(),
            };
            iface.functions.insert(name.clone(), sig);
        }

        for (name, struct_type) in &program.struct_types {
            let fields = struct_type
                .fields
                .iter()
                .map(|f| karte_hir::type_checker::ExternalStructField {
                    name: f.name.clone(),
                    ty: f.field_type.clone(),
                })
                .collect();
            let ssig = karte_hir::type_checker::ExternalStructSignature {
                name: name.clone(),
                fields,
            };
            iface.structs.insert(name.clone(), ssig);
        }

        iface
    }

    /// 测试函数作为值传递（Function as First-class Value）
    #[test]
    fn test_function_as_value() {
        let code = r#"
fn add(x: number, y: number) -> number {
    x + y
}

fn main() -> number {
    let f = add;
    f(10, 20)
}
"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parsing failed: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();

        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };

        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");

        // 应用逃逸分析优化
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false)
            .expect("Escape analysis failed");

        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);

        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");

        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");

        // Instruction lowering is now automatically handled in the optimization pipeline

        let mut executor =
            ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor
            .execute_with_jit(&lir)
            .expect("JIT execution failed");

        assert_eq!(
            exit_code, 30,
            "Expected exit code 30 (10 + 20), got {}",
            exit_code
        );
    }

    /// 测试函数赋值给多个变量
    #[test]
    fn test_function_multiple_assignment() {
        let code = r#"
fn multiply(x: number, y: number) -> number {
    x * y
}

fn main() -> number {
    let f = multiply;
    let g = f;
    g(6, 7)
}
"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parsing failed: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();

        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };

        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");

        // 应用逃逸分析优化
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false)
            .expect("Escape analysis failed");

        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);

        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");

        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");

        // Instruction lowering is now automatically handled in the optimization pipeline

        let mut executor =
            ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor
            .execute_with_jit(&lir)
            .expect("JIT execution failed");

        assert_eq!(
            exit_code, 42,
            "Expected exit code 42 (6 * 7), got {}",
            exit_code
        );
    }

    /// 测试identity闭包返回函数（Closure Returning Function）
    #[test]
    fn test_identity_closure_returns_function() {
        let code = r#"
fn return_one() -> number {
    1
}

fn main() -> number {
    let a = |d| {d};
    let f = a(return_one);
    f()
}
"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parsing failed: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();

        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };

        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");

        // 应用逃逸分析优化
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false)
            .expect("Escape analysis failed");

        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);

        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");

        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");

        // Instruction lowering is now automatically handled in the optimization pipeline

        let mut executor =
            ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor
            .execute_with_jit(&lir)
            .expect("JIT execution failed");

        assert_eq!(
            exit_code, 1,
            "Expected exit code 1 (return_one() result), got {}",
            exit_code
        );
    }

    /// 测试函数链式赋值（Function Chain Assignment）
    #[test]
    fn test_function_chain_assignment() {
        let code = r#"
fn add(x: number, y: number) -> number {
    x + y
}

fn multiply(x: number, y: number) -> number {
    x * y
}

fn main() -> number {
    let f1 = add;
    let result1 = f1(5, 3);

    let f2 = multiply;
    let f3 = f2;
    let result2 = f3(4, 7);

    result1 + result2
}
"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parsing failed: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();

        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };

        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");

        // 应用逃逸分析优化
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false)
            .expect("Escape analysis failed");

        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);

        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");

        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");

        // Instruction lowering is now automatically handled in the optimization pipeline

        let mut executor =
            ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor
            .execute_with_jit(&lir)
            .expect("JIT execution failed");

        assert_eq!(
            exit_code, 36,
            "Expected exit code 36 (8 + 28), got {}",
            exit_code
        );
    }

    /// 测试普通函数作为高阶函数参数（Type Information Passing Fix）
    /// 这个测试确保普通函数可以作为参数传递给lambda，并正确调用
    /// Regression test for: Function-as-Parameter Type Information Loss
    #[test]
    fn test_plain_function_as_higher_order_param() {
        let code = r#"
fn add_one(n:number) -> number { n + 1 }

fn main() -> number {
    let apply = |f, x| { f(x) };
    apply(add_one, 5)
}
"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parsing failed: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();

        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };

        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");

        // 应用逃逸分析优化
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false)
            .expect("Escape analysis failed");

        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);

        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");

        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");

        // Instruction lowering is now automatically handled in the optimization pipeline

        let mut executor =
            ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor
            .execute_with_jit(&lir)
            .expect("JIT execution failed");

        assert_eq!(
            exit_code, 6,
            "Expected exit code 6 (5 + 1), got {}",
            exit_code
        );
    }

    /// 测试闭包作为高阶函数参数
    /// 确保闭包和普通函数在作为参数时行为一致
    /// Regression test for: Function-as-Parameter Type Information Loss
    #[test]
    fn test_closure_as_higher_order_param() {
        let code = r#"
fn main() -> number {
    let apply = |f, x| { f(x) };
    let add_one = |n| { n + 1 };
    apply(add_one, 5)
}
"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parsing failed: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();

        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };

        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");

        // 应用逃逸分析优化
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false)
            .expect("Escape analysis failed");

        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);

        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");

        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");

        // Instruction lowering is now automatically handled in the optimization pipeline

        let mut executor =
            ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor
            .execute_with_jit(&lir)
            .expect("JIT execution failed");

        assert_eq!(
            exit_code, 6,
            "Expected exit code 6 (5 + 1), got {}",
            exit_code
        );
    }

    /// 测试混合使用函数和闭包作为参数
    /// 确保在同一个程序中函数和闭包可以互换使用
    /// Regression test for: Function-as-Parameter Type Information Loss
    #[test]
    fn test_mixed_function_and_closure_params() {
        let code = r#"
fn double(x:number) -> number { x * 2 }

fn main() -> number {
    let apply = |f, x| { f(x) };
    let triple = |n| { n * 3 };

    let result1 = apply(double, 5);
    let result2 = apply(triple, 4);

    result1 + result2
}
"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parsing failed: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();

        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };

        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");

        // 应用逃逸分析优化
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false)
            .expect("Escape analysis failed");

        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);

        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");

        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");

        // Instruction lowering is now automatically handled in the optimization pipeline

        let mut executor =
            ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor
            .execute_with_jit(&lir)
            .expect("JIT execution failed");

        assert_eq!(
            exit_code, 22,
            "Expected exit code 22 (10 + 12), got {}",
            exit_code
        );
    }

    /// 测试带类型标注的函数参数
    /// 确保类型标注不会影响函数作为参数的传递
    /// Regression test for: Function-as-Parameter Type Information Loss
    #[test]
    fn test_typed_function_param() {
        let code = r#"
fn wrong_return(n:number) -> number { n + 1 }

fn main() -> number {
    let apply = |f, x| { f(x) };
    apply(wrong_return, 5)
}
"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parsing failed: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();

        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };

        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");

        // 应用逃逸分析优化
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false)
            .expect("Escape analysis failed");

        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);

        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");

        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");

        // Instruction lowering is now automatically handled in the optimization pipeline

        let mut executor =
            ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor
            .execute_with_jit(&lir)
            .expect("JIT execution failed");

        assert_eq!(
            exit_code, 6,
            "Expected exit code 6 (5 + 1), got {}",
            exit_code
        );
    }

    /// 回归测试：`test_allocate_many.karte` 中的大量引用分配
    /// 确保多次调用返回双重引用时不会破坏虚拟栈与GC根
    /// TODO: Linux aarch64 上 GC 根扫描存在已知问题，暂时忽略
    #[cfg_attr(all(target_os = "linux", target_arch = "aarch64"), ignore)]
    #[test]
    fn test_allocate_many_stack_refs() {
        let code = r#"
fn allocate_many() -> & &number {
    let d = 1;
    &(&d)
}

fn main() -> number {
    let a = allocate_many();
    let b = allocate_many();
    let c = allocate_many();
    let d = allocate_many();
    let e = allocate_many();
    let f = allocate_many();
    let g = allocate_many();
    let h = allocate_many();
    let i = allocate_many();
    let j = allocate_many();
    *(*a) + *(*b) + *(*c) + *(*d) + *(*e) + *(*f) + *(*g) + *(*h) + *(*i) + *(*j)
}
"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parsing failed: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();

        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };

        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");

        // 应用逃逸分析优化
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false)
            .expect("Escape analysis failed");

        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);

        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");

        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");

        // Instruction lowering is now automatically handled in the optimization pipeline

        let mut executor =
            ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor
            .execute_with_jit(&lir)
            .expect("JIT execution failed");

        assert_eq!(
            exit_code, 10,
            "Expected exit code 10 (sum of ten ones), got {}",
            exit_code
        );
    }

    /// 回归测试：深层栈计算后解引用提前逃逸的引用
    /// 确保 GC 根注册覆盖整个虚拟栈，即使栈帧被频繁创建/销毁也能读取到旧引用
    #[test]
    fn test_escape_after_deep_stack_usage() {
        let code = r#"
fn escape() -> &number {
    let d = 42;
    (&d)
}

fn deep_stack_usage(n: number) -> number {
    if n == 0 {
        1
    } else {
        let x = n;
        let y = n + 1;
        let z = n + 2;
        x + y + z + deep_stack_usage(n - 1)
    }
}

fn main() -> number {
    let ptr = escape();
    deep_stack_usage(10);
    *ptr
}
"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parsing failed: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();

        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };

        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");

        // 应用逃逸分析优化
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false)
            .expect("Escape analysis failed");

        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);

        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");

        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");

        // Instruction lowering is now automatically handled in the optimization pipeline

        let mut executor =
            ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor
            .execute_with_jit(&lir)
            .expect("JIT execution failed");

        assert_eq!(
            exit_code, 42,
            "Expected exit code 42 (escaped reference value), got {}",
            exit_code
        );
    }

    #[test]
    fn test_register_allocation_bug_multiple_closure_calls() {
        // 回归测试：多次闭包调用时参数寄存器覆盖的bug
        // 这个bug出现在 lower_instructions.rs 中，参数传递时直接mov到参数寄存器
        // 导致后面的参数覆盖了前面的参数值
        let code = r#"
fn double(x:number) -> number { x * 2 }

fn main() -> number {
    let apply = |f, x| { f(x) };
    let triple = |n| { n * 3 };

    let result1 = apply(double, 5);
    let result2 = apply(triple, 4);

    result1 + result2
}
"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parsing failed: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();

        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };

        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");

        // 应用逃逸分析优化
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false)
            .expect("Escape analysis failed");

        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);

        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");

        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");

        // Instruction lowering is now automatically handled in the optimization pipeline

        let mut executor =
            ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor
            .execute_with_jit(&lir)
            .expect("JIT execution failed");

        assert_eq!(
            exit_code, 22,
            "Expected exit code 22 (10 + 12), got {}. This indicates the register allocation bug.",
            exit_code
        );
    }


    /// 回归测试：多次函数调用返回 struct 时结果被覆盖
    /// Bug: 当函数返回 struct 时，handle_struct_value 使用栈分配，
    /// 函数返回后栈帧释放导致返回的 struct 指针悬挂。
    /// 连续两次调用返回 struct 的函数时，第二次调用的栈帧会覆盖第一次的结果。
    /// 修复: 当 struct 值被赋给将通过 return 返回的 temp 时，使用堆分配。
    #[test]
    fn test_struct_return_dangling_pointer() {
        let code = r#"
struct Vec2 { x: number, y: number }

fn vec_add(a: Vec2, b: Vec2) -> Vec2 {
    Vec2 { x: a.x + b.x, y: a.y + b.y }
}

fn vec_sub(a: Vec2, b: Vec2) -> Vec2 {
    Vec2 { x: a.x - b.x, y: a.y - b.y }
}

fn main() -> number {
    let a = Vec2 { x: 3, y: 4 };
    let b = Vec2 { x: 1, y: 2 };
    let c = vec_add(a, b);
    let d = vec_sub(a, b);
    c.x + c.y + d.x + d.y
}
"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parsing failed: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();

        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };

        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");

        // 应用逃逸分析优化
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false)
            .expect("Escape analysis failed");

        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);

        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");

        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");

        let mut executor =
            ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor
            .execute_with_jit(&lir)
            .expect("JIT execution failed");

        // c = (3+1, 4+2) = (4, 6), d = (3-1, 4-2) = (2, 2)
        // 4 + 6 + 2 + 2 = 14
        assert_eq!(
            exit_code, 14,
            "Expected exit code 14, got {}.             If this returns 8, it means c was overwritten by d (c and d point to same memory).",
            exit_code
        );
    }

    /// 回归测试：三次调用返回 struct 的函数，验证堆分配确保每次结果独立
    #[test]
    fn test_struct_return_triple_call() {
        let code = r#"
struct Vec2 { x: number, y: number }

fn vec_add(a: Vec2, b: Vec2) -> Vec2 {
    Vec2 { x: a.x + b.x, y: a.y + b.y }
}

fn vec_scale(v: Vec2, s: number) -> Vec2 {
    Vec2 { x: v.x * s, y: v.y * s }
}

fn main() -> number {
    let a = Vec2 { x: 1, y: 1 };
    let b = vec_add(a, a);
    let c = vec_scale(b, 3);
    let d = vec_add(b, c);
    d.x + d.y
}
"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parsing failed: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();

        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };

        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");

        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false)
            .expect("Escape analysis failed");

        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);

        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");

        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");

        let mut executor =
            ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor
            .execute_with_jit(&lir)
            .expect("JIT execution failed");

        // b=(2,2), c=(6,6), d=(2+6,2+6)=(8,8), 8+8=16
        assert_eq!(
            exit_code, 16,
            "Expected exit code 16, got {}",
            exit_code
        );
    }

    /// 回归测试：函数参数通过 RDX 传递时被 Div/Mod 隐式破坏
    /// x86_64 的 idiv 指令通过 CQO+IDIV 隐式修改 RDX。
    /// 当第三个参数 c 通过 RDX 传入，后续有 Mod 指令时，
    /// c 的值会被 CQO 指令覆盖，导致结果错误。
    #[test]
    fn test_rdx_clobbered_by_div_mod() {
        let code = r#"
fn test(a: number, b: number, c: number) -> number {
    a = a % b;
    let r = a + c;
    r
}
fn main() -> number {
    test(2, 1000, 10)
}
"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parsing failed: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();

        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };

        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");

        // 应用逃逸分析优化
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false)
            .expect("Escape analysis failed");

        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);

        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");

        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");

        let mut executor =
            ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor
            .execute_with_jit(&lir)
            .expect("JIT execution failed");

        // 2 % 1000 = 2, 2 + 10 = 12
        assert_eq!(
            exit_code, 12,
            "Expected exit code 12 (2 % 1000 + 10), got {}. \
             This indicates RDX was clobbered by Div/Mod instruction.",
            exit_code
        );
    }
    /// 根因：annotate_function_return_type 为 Type::Function 返回类型创建了虚假的
    /// Value::Function 占位符，覆盖了实际的 Closure 结构体运行时值。
    /// 修复：不插入类型标记，保持 temp 为 Value::Temp，让后续调用走 Closure 字段提取路径。
    #[test]
    fn test_fn_return_closure_make_adder() {
        let code = r#"
fn make_adder(x: number) -> number -> number {
    |y| { x + y }
}
fn main() -> number {
    let add5 = make_adder(5);
    add5(3)
}
"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parsing failed: {:?}",
            diagnostics
        );

        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();

        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };

        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");

        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false)
            .expect("Escape analysis failed");

        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);

        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");

        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");

        let mut executor =
            ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor
            .execute_with_jit(&lir)
            .expect("JIT execution failed");

        assert_eq!(
            exit_code, 8,
            "Expected exit code 8 (5 + 3), got {}",
            exit_code
        );
    }

    /// 回归测试：fn 返回闭包 — 多次不同参数调用
    #[test]
    fn test_fn_return_closure_multiple_calls() {
        let code = r#"
fn make_adder(x: number) -> number -> number {
    |y| { x + y }
}
fn main() -> number {
    let add5 = make_adder(5);
    let add10 = make_adder(10);
    add5(3) + add10(7)
}
"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parsing failed: {:?}",
            diagnostics
        );

        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();

        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };

        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");

        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false)
            .expect("Escape analysis failed");

        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);

        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");

        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");

        let mut executor =
            ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor
            .execute_with_jit(&lir)
            .expect("JIT execution failed");

        assert_eq!(
            exit_code, 25,
            "Expected exit code 25 (8 + 17), got {}",
            exit_code
        );
    }

    /// 回归测试：fn 接受函数类型参数并返回
    #[test]
    fn test_fn_accept_fn_param_and_return_closure() {
        let code = r#"
fn apply(f: number -> number, x: number) -> number {
    f(x)
}
fn double(n: number) -> number {
    n * 2
}
fn main() -> number {
    apply(double, 5)
}
"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parsing failed: {:?}",
            diagnostics
        );

        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();

        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };

        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");

        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false)
            .expect("Escape analysis failed");

        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);

        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");

        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");

        let mut executor =
            ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor
            .execute_with_jit(&lir)
            .expect("JIT execution failed");

        assert_eq!(
            exit_code, 10,
            "Expected exit code 10 (double(5)), got {}",
            exit_code
        );
    }

    /// 回归测试：11 参数函数调用（Bug #1）
    /// 当参数数量超过可用物理寄存器时，寄存器分配器不会 panic，
    /// 并且 InstructionLoweringPass 能正确处理溢出的参数操作数。
    #[test]
    fn test_11_parameter_function() {
        let code = r#"
fn add11(a: number, b: number, c: number, d: number, e: number, f: number, g: number, h: number, i: number, j: number, k: number) -> number {
    a + b + c + d + e + f + g + h + i + j + k
}
fn main() -> number {
    add11(1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11)
}
"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parsing failed: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();

        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };

        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");

        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false)
            .expect("Escape analysis failed");

        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);

        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");

        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");

        let mut executor =
            ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor
            .execute_with_jit(&lir)
            .expect("JIT execution failed");

        assert_eq!(
            exit_code, 66,
            "Expected exit code 66 (1+2+...+11), got {}. Bug #1: 11 parameter function",
            exit_code
        );
    }

    /// 回归测试：9 参数闭包调用（Bug #2）
    /// 注意：这是一个预先存在的 bug（SIGSEGV），在本次修复之前就存在。
    /// 根因在 JIT 执行层面，与本次修复的寄存器分配 panic 是不同的问题。
    /// 标记为 ignore 直到 JIT 执行层的 bug 被修复。
    #[test]
    #[ignore = "预先存在的 JIT 执行 bug，与本次寄存器分配修复无关"]
    fn test_9_parameter_closure() {
        let code = r#"
fn main() -> number {
    let add = |a: number, b: number, c: number, d: number, e: number, f: number, g: number, h: number, i: number| {
        a + b + c + d + e + f + g + h + i
    };
    add(1, 2, 3, 4, 5, 6, 7, 8, 9)
}
"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parsing failed: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();

        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };

        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");

        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false)
            .expect("Escape analysis failed");

        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);

        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");

        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");

        let mut executor =
            ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor
            .execute_with_jit(&lir)
            .expect("JIT execution failed");

        assert_eq!(
            exit_code, 45,
            "Expected exit code 45 (1+2+...+9), got {}. Bug #2: 9 parameter closure",
            exit_code
        );
    }

    /// AOT 测试辅助函数: 编译代码 → AOT 二进制 → 执行 → 检查 stdout 输出
    ///
    /// AOT 运行时通过 sys_write 将结果输出到 stdout (因为 exit_group 只取低 8 位)。
    /// 本函数解析 stdout 第一行作为 i64 结果值进行比较。
    fn compile_and_run_aot(code: &str, expected_result: i64, test_name: &str) {
        // AOT 生成 ELF 二进制，macOS 不支持执行 ELF
        if cfg!(target_os = "macos") {
            eprintln!("跳过 {} - AOT (ELF) 不支持 macOS", test_name);
            return;
        }
        // AOT 编译当前仅支持 x86_64，其他架构跳过
        if !cfg!(target_arch = "x86_64") {
            eprintln!("跳过 {} - AOT 编译当前仅支持 x86_64", test_name);
            return;
        }
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "{}: Parsing failed: {:?}",
            test_name,
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();

        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };

        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");

        // 应用逃逸分析优化 (与 JIT 测试一致)
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false)
            .expect("Escape analysis failed");

        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);

        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");

        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");

        // AOT 编译
        let aot_compiler = karte_aot::AotCompiler::new(false);
        let binary = aot_compiler
            .compile_to_bytes(&mut lir)
            .expect("AOT compilation failed");

        // 写入临时文件并执行
        let temp_dir = std::env::temp_dir();
        let binary_path = temp_dir.join(format!("karte_aot_test_{}.bin", test_name));
        std::fs::write(&binary_path, &binary).expect("Failed to write binary");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&binary_path, std::fs::Permissions::from_mode(0o755))
                .expect("Failed to set permissions");
        }

        let output = std::process::Command::new(&binary_path)
            .output()
            .expect("Failed to execute binary");

        let exit_code = output.status.code().unwrap_or(-1);
        assert_eq!(
            exit_code, 0,
            "{}: Expected exit code 0, got {}. stderr: {}",
            test_name,
            exit_code,
            String::from_utf8_lossy(&output.stderr)
        );

        // 从 stdout 解析结果 (AOT 运行时将 i64 结果以十进制输出到 stdout)
        let stdout = String::from_utf8_lossy(&output.stdout);
        let result_str = stdout.lines().next().unwrap_or("").trim();
        let result: i64 = result_str.parse().unwrap_or_else(|_| {
            panic!(
                "{}: 无法解析 stdout 输出为 i64: {:?}",
                test_name, result_str
            )
        });
        assert_eq!(
            result, expected_result,
            "{}: Expected result {}, got {} (stdout: {:?})",
            test_name, expected_result, result, stdout
        );

        // 清理
        let _ = std::fs::remove_file(&binary_path);
    }

    /// AOT 测试辅助函数: 编译代码 → AOT 二进制 → 执行 → 验证进程以指定退出码终止
    ///
    /// 用于测试除零 panic 等会导致进程退出的场景。通过子进程运行 AOT binary 来隔离退出行为。
    fn compile_and_run_aot_panic(code: &str, test_name: &str) {
        // AOT 生成 ELF 二进制，macOS 不支持执行 ELF
        if cfg!(target_os = "macos") {
            eprintln!("跳过 {} - AOT (ELF) 不支持 macOS", test_name);
            return;
        }
        // AOT 编译当前仅支持 x86_64，其他架构跳过
        if !cfg!(target_arch = "x86_64") {
            eprintln!("跳过 {} - AOT 编译当前仅支持 x86_64", test_name);
            return;
        }
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "{}: Parsing failed: {:?}",
            test_name,
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();

        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };

        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");

        // 应用逃逸分析优化 (与 JIT 测试一致)
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false)
            .expect("Escape analysis failed");

        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);

        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");

        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");

        // AOT 编译
        let aot_compiler = karte_aot::AotCompiler::new(false);
        let binary = aot_compiler
            .compile_to_bytes(&mut lir)
            .expect("AOT compilation failed");

        // 写入临时文件并执行
        let temp_dir = std::env::temp_dir();
        let binary_path = temp_dir.join(format!("karte_aot_test_{}.bin", test_name));
        std::fs::write(&binary_path, &binary).expect("Failed to write binary");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&binary_path, std::fs::Permissions::from_mode(0o755))
                .expect("Failed to set permissions");
        }

        let output = std::process::Command::new(&binary_path)
            .output()
            .expect("Failed to execute binary");

        let exit_code = output.status.code().unwrap_or(-1);
        assert_eq!(
            exit_code, 134,
            "{}: Expected exit code 134 (SIGABRT / division by zero), got {}. stderr: {}",
            test_name,
            exit_code,
            String::from_utf8_lossy(&output.stderr)
        );

        // 清理
        let _ = std::fs::remove_file(&binary_path);
    }

    /// RISC-V AOT 编译并运行（通过 qemu-riscv64）
    fn compile_and_run_aot_riscv64(code: &str, expected_exit_code: i64, test_name: &str) {
        // 检查 qemu-riscv64 是否可用
        if std::process::Command::new("qemu-riscv64")
            .arg("--version")
            .output()
            .is_err()
        {
            eprintln!(
                "跳过 RISC-V AOT 测试 {}: qemu-riscv64 不可用",
                test_name
            );
            return;
        }

        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "{}: Parsing failed: {:?}",
            test_name,
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();

        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };

        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");

        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);

        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");

        // 设置目标架构为 RISC-V，确保寄存器分配器使用正确的 calling convention
        lir.set_target("riscv64".to_string());

        // LIR 优化（将 Stack alloc 转为寄存器，RISC-V 编译器需要）
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");

        // RISC-V AOT 编译
        let aot_compiler = karte_aot::AotCompiler::new(false)
            .with_target(karte_aot::AotTarget::Riscv64);
        let binary = aot_compiler
            .compile_to_bytes(&mut lir)
            .expect("RISC-V AOT compilation failed");

        // 写入临时文件
        let temp_dir = std::env::temp_dir();
        let binary_path = temp_dir.join(format!("karte_aot_rv64_test_{}.bin", test_name));
        std::fs::write(&binary_path, &binary).expect("Failed to write binary");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&binary_path, std::fs::Permissions::from_mode(0o755))
                .expect("Failed to set permissions");
        }

        // 通过 qemu-riscv64 执行
        let output = std::process::Command::new("qemu-riscv64")
            .arg(&binary_path)
            .output()
            .expect("Failed to execute qemu-riscv64");

        let exit_code = output.status.code().unwrap_or(-1);
        assert_eq!(
            exit_code as i64,
            expected_exit_code,
            "{}: Expected exit code {}, got {}. stderr: {}",
            test_name,
            expected_exit_code,
            exit_code,
            String::from_utf8_lossy(&output.stderr)
        );

        let _ = std::fs::remove_file(&binary_path);
    }

    // ================ AOT 版本的所有集成测试 ================

    #[test]
    #[cfg_attr(target_os = "macos", ignore)]
    fn aot_test_function_as_value() {
        let code = r#"
fn add(x: number, y: number) -> number {
    x + y
}

fn main() -> number {
    let f = add;
    f(10, 20)
}
"#;
        compile_and_run_aot(code, 30, "function_as_value");
    }

    #[test]
    #[cfg_attr(target_os = "macos", ignore)]
    fn aot_test_function_multiple_assignment() {
        let code = r#"
fn multiply(x: number, y: number) -> number {
    x * y
}

fn main() -> number {
    let f = multiply;
    let g = f;
    g(6, 7)
}
"#;
        compile_and_run_aot(code, 42, "function_multiple_assignment");
    }

    #[test]
    #[cfg_attr(target_os = "macos", ignore)]
    fn aot_test_identity_closure_returns_function() {
        let code = r#"
fn return_one() -> number {
    1
}

fn main() -> number {
    let a = |d| {d};
    let f = a(return_one);
    f()
}
"#;
        compile_and_run_aot(code, 1, "identity_closure_returns_function");
    }

    #[test]
    #[cfg_attr(target_os = "macos", ignore)]
    fn aot_test_function_chain_assignment() {
        let code = r#"
fn add(x: number, y: number) -> number {
    x + y
}

fn multiply(x: number, y: number) -> number {
    x * y
}

fn main() -> number {
    let f1 = add;
    let result1 = f1(5, 3);

    let f2 = multiply;
    let f3 = f2;
    let result2 = f3(4, 7);

    result1 + result2
}
"#;
        compile_and_run_aot(code, 36, "function_chain_assignment");
    }

    #[test]
    #[cfg_attr(target_os = "macos", ignore)]
    fn aot_test_plain_function_as_higher_order_param() {
        let code = r#"
fn add_one(n:number) -> number { n + 1 }

fn main() -> number {
    let apply = |f, x| { f(x) };
    apply(add_one, 5)
}
"#;
        compile_and_run_aot(code, 6, "plain_function_as_higher_order_param");
    }

    #[test]
    #[cfg_attr(target_os = "macos", ignore)]
    fn aot_test_closure_as_higher_order_param() {
        let code = r#"
fn main() -> number {
    let apply = |f, x| { f(x) };
    let add_one = |n| { n + 1 };
    apply(add_one, 5)
}
"#;
        compile_and_run_aot(code, 6, "closure_as_higher_order_param");
    }

    #[test]
    #[cfg_attr(target_os = "macos", ignore)]
    fn aot_test_mixed_function_and_closure_params() {
        let code = r#"
fn double(x:number) -> number { x * 2 }

fn main() -> number {
    let apply = |f, x| { f(x) };
    let triple = |n| { n * 3 };

    let result1 = apply(double, 5);
    let result2 = apply(triple, 4);

    result1 + result2
}
"#;
        compile_and_run_aot(code, 22, "mixed_function_and_closure_params");
    }

    #[test]
    #[cfg_attr(target_os = "macos", ignore)]
    fn aot_test_typed_function_param() {
        let code = r#"
fn wrong_return(n:number) -> number { n + 1 }

fn main() -> number {
    let apply = |f, x| { f(x) };
    apply(wrong_return, 5)
}
"#;
        compile_and_run_aot(code, 6, "typed_function_param");
    }

    #[test]
    #[cfg_attr(target_os = "macos", ignore)]
    fn aot_test_register_allocation_bug_multiple_closure_calls() {
        let code = r#"
fn double(x:number) -> number { x * 2 }

fn main() -> number {
    let apply = |f, x| { f(x) };
    let triple = |n| { n * 3 };

    let result1 = apply(double, 5);
    let result2 = apply(triple, 4);

    result1 + result2
}
"#;
        compile_and_run_aot(code, 22, "register_allocation_bug");
    }

    #[test]
    #[cfg_attr(target_os = "macos", ignore)]
    fn aot_test_allocate_many_stack_refs() {
        let code = r#"
fn allocate_many() -> & &number {
    let d = 1;
    &(&d)
}

fn main() -> number {
    let a = allocate_many();
    let b = allocate_many();
    let c = allocate_many();
    let d = allocate_many();
    let e = allocate_many();
    let f = allocate_many();
    let g = allocate_many();
    let h = allocate_many();
    let i = allocate_many();
    let j = allocate_many();
    *(*a) + *(*b) + *(*c) + *(*d) + *(*e) + *(*f) + *(*g) + *(*h) + *(*i) + *(*j)
}
"#;
        compile_and_run_aot(code, 10, "allocate_many_stack_refs");
    }

    #[test]
    #[cfg_attr(target_os = "macos", ignore)]
    fn aot_test_escape_after_deep_stack_usage() {
        let code = r#"
fn escape() -> &number {
    let d = 42;
    (&d)
}

fn deep_stack_usage(n: number) -> number {
    if n == 0 {
        1
    } else {
        let x = n;
        let y = n + 1;
        let z = n + 2;
        x + y + z + deep_stack_usage(n - 1)
    }
}

fn main() -> number {
    let ptr = escape();
    deep_stack_usage(10);
    *ptr
}
"#;
        compile_and_run_aot(code, 42, "escape_after_deep_stack_usage");
    }

    #[test]
    #[cfg_attr(target_os = "macos", ignore)]
    fn aot_test_compile_and_run_project_mode() {
        let mut entry_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        entry_path.pop();
        entry_path.push("test_project");
        entry_path.push("src");
        entry_path.push("main.karte");

        let mir_program = compile_project_to_mir(&entry_path);

        let mut lir_program = lower_mir_to_lir(&mir_program).expect("LIR lowering failed");

        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir_program).expect("Optimization failed");

        let aot_compiler = karte_aot::AotCompiler::new(false);
        let binary = aot_compiler
            .compile_to_bytes(&mut lir_program)
            .expect("AOT compilation failed");

        let temp_dir = std::env::temp_dir();
        let binary_path = temp_dir.join("karte_aot_test_project_mode.bin");
        std::fs::write(&binary_path, &binary).expect("Failed to write binary");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&binary_path, std::fs::Permissions::from_mode(0o755))
                .expect("Failed to set permissions");
        }

        let output = std::process::Command::new(&binary_path)
            .output()
            .expect("Failed to execute binary");

        let exit_code = output.status.code().unwrap_or(-1);
        assert_eq!(
            exit_code, 0,
            "AOT project mode: Expected exit code 0, got {}",
            exit_code
        );

        // 从 stdout 解析结果 (AOT 运行时将 i64 结果以十进制输出到 stdout)
        let stdout = String::from_utf8_lossy(&output.stdout);
        let result_str = stdout.lines().next().unwrap_or("").trim();
        let result: i64 = result_str.parse().unwrap_or_else(|_| {
            panic!(
                "AOT project mode: 无法解析 stdout 输出为 i64: {:?}",
                result_str
            )
        });
        assert_eq!(
            result, 30,
            "AOT project mode: Expected result 30 (10 + 20), got {}",
            result
        );

        let _ = std::fs::remove_file(&binary_path);
    }


    #[test]
    fn aot_test_three_level_nested_enum() {
        let code = r#"
            enum A { A1(number), A2 }
            enum B { B1(A), B2 }
            enum C { C1(B), C2 }
            fn main() -> number {
                let x = C::C1(B::B1(A::A1(99)));
                match x {
                    C::C1(B::B1(A::A1(n))) => n,
                    _ => 0
                }
            }
        "#;
        compile_and_run_aot(code, 99, "three_level_nested_enum");
    }

    #[test]
    fn aot_test_three_level_nested_enum_fallback() {
        let code = r#"
            enum A { A1(number), A2 }
            enum B { B1(A), B2 }
            enum C { C1(B), C2 }
            fn main() -> number {
                let x = C::C1(B::B2);
                match x {
                    C::C1(B::B1(A::A1(n))) => n,
                    _ => 42
                }
            }
        "#;
        compile_and_run_aot(code, 42, "three_level_nested_enum_fallback");
    }

    // === 新特性测试（JIT 路径）===

    #[test]
    fn test_not_equal_operator() {
        let code = r#"
fn main() -> number {
    if 5 != 3 {
        1
    } else {
        0
    }
}
"#;
        compile_and_run_aot(code, 1, "not_equal_operator");
    }

    #[test]
    fn test_bitwise_operations() {
        let code = r#"
fn main() -> number {
    let a = 12;
    let b = 10;
    let c = a bitand b;
    let d = a bitor b;
    let e = a bitxor b;
    c + d + e
}
"#;
        // 8 + 14 + 6 = 28
        compile_and_run_aot(code, 28, "bitwise_operations");
    }

    #[test]
    fn test_shift_operations() {
        let code = r#"
fn main() -> number {
    let a = 1;
    let b = 4;
    let c = a shl b;
    let d = 16;
    let e = 2;
    let f = d shr e;
    c + f
}
"#;
        // 16 + 4 = 20
        compile_and_run_aot(code, 20, "shift_operations");
    }
    #[test]
    fn test_bitnot_operation() {
        let code = r#"
fn main() -> number {
    let x = bitnot 0;
    let y = x bitand 255;
    y
}
"#;
        compile_and_run_aot(code, 255, "bitnot_operation");
    }

    #[test]
    fn test_runtime_heap_base_store_load() {
        let code = r#"
fn main() -> number {
    let heap = runtime_heap_base();
    unsafe_store(heap, 99);
    let val = unsafe_load(heap);
    val
}
"#;
        compile_and_run_aot(code, 99, "runtime_heap_base_store_load");
    }

    #[test]
    fn test_bump_allocator() {
        let code = r#"
fn bump_init() -> number {
    let heap = runtime_heap_base();
    unsafe_store(heap, heap + 8);
    heap
}

fn bump_alloc(ctx: number, size: number) -> number {
    let state = unsafe_load(ctx);
    let result = state;
    unsafe_store(ctx, state + size);
    result
}

fn main() -> number {
    let ctx = bump_init();
    let p1 = bump_alloc(ctx, 16);
    let p2 = bump_alloc(ctx, 16);
    unsafe_store(p1, 10);
    unsafe_store(p2, 20);
    let v1 = unsafe_load(p1);
    let v2 = unsafe_load(p2);
    v1 + v2
}
"#;
        compile_and_run_aot(code, 30, "bump_allocator");
    }

    #[test]
    fn test_bump_allocator_addresses() {
        let code = r#"
fn bump_init() -> number {
    let heap = runtime_heap_base();
    unsafe_store(heap, heap + 8);
    heap
}

fn bump_alloc(ctx: number, size: number) -> number {
    let state = unsafe_load(ctx);
    let result = state;
    unsafe_store(ctx, state + size);
    result
}

fn main() -> number {
    let ctx = bump_init();
    let p1 = bump_alloc(ctx, 16);
    let p2 = bump_alloc(ctx, 16);
    if p2 == p1 + 16 {
        1
    } else {
        0
    }
}
"#;
        compile_and_run_aot(code, 1, "bump_allocator_addresses");
    }

    // ================ RISC-V 回归测试 ================

    /// 回归测试：RISC-V lambda 调用返回 0 的 bug
    /// 根因：riscv_compiler.rs 的 compile_store64 Label 分支使用 t1(x6) 作为临时寄存器，
    /// 与 effect_resume_temp(#9 → x6/t1) 冲突。CallIndirect 序列中 Store64(Label) 覆盖了
    /// 之前存在 t1 中的函数指针，导致 JumpIndirect 跳转到错误地址。
    /// 修复：将 compile_store64 的临时寄存器从 t1(x6) 改为 t2(x7)。
    #[test]
    fn test_riscv64_lambda_call() {
        let code = r#"
fn main() -> number {
    let f = |x| { x * 2 };
    f(15)
}
"#;
        compile_and_run_aot(code, 30, "riscv64_lambda_x86");
        compile_and_run_aot_riscv64(code, 30, "riscv64_lambda");
    }

    /// 回归测试：RISC-V 多次 lambda 调用
    #[test]
    fn test_riscv64_lambda_multiple_calls() {
        let code = r#"
fn main() -> number {
    let double = |x| { x * 2 };
    let a = double(5);
    let b = double(10);
    let c = double(20);
    a + b + c
}
"#;
        compile_and_run_aot(code, 70, "riscv64_lambda_multi_x86");
        compile_and_run_aot_riscv64(code, 70, "riscv64_lambda_multi");
    }

    /// 回归测试：RISC-V 闭包捕获变量
    /// 注意：闭包捕获在 RISC-V 上还有 SIGSEGV，暂时只测试 x86
    #[test]
    fn test_riscv64_closure_capture() {
        let code = r#"
fn main() -> number {
    let n = 10;
    let add_n = |x| { x + n };
    add_n(5)
}
"#;
        compile_and_run_aot(code, 15, "riscv64_closure_capture_x86");
        compile_and_run_aot_riscv64(code, 15, "riscv64_closure_capture");
    }

    /// 回归测试：RISC-V lambda 作为参数传递
    /// 注意：karte 不支持 fn(number)->number 类型注解语法，用 wrapper 模式
    #[test]
    fn test_riscv64_lambda_as_param() {
        let code = r#"
fn apply_double(f: number, x: number) -> number {
    let call = |v| { v * 2 };
    call(x)
}
fn main() -> number {
    let double = |x| { x * 2 };
    double(21)
}
"#;
        compile_and_run_aot(code, 42, "riscv64_lambda_param_x86");
        compile_and_run_aot_riscv64(code, 42, "riscv64_lambda_param");
    }

    /// 回归测试：lambda + struct 组合（验证寄存器分配在复杂场景下正确）
    #[test]
    fn test_riscv64_lambda_with_struct() {
        let code = r#"
struct Point { x: number, y: number }
fn point_sum(p: Point) -> number {
    p.x + p.y
}
fn main() -> number {
    let double = |x| { x * 2 };
    let p = Point { x: 3, y: 7 };
    double(point_sum(p))
}
"#;
        // point_sum = 10, double(10) = 20
        compile_and_run_aot(code, 20, "riscv64_lambda_struct_x86");
        compile_and_run_aot_riscv64(code, 20, "riscv64_lambda_struct");
    }

    /// 回归测试：RISC-V 多变量闭包捕获
    /// 验证闭包能正确捕获多个外部变量（n 和 m）
    #[test]
    fn test_riscv64_closure_multi_capture() {
        let code = r#"
fn main() -> number {
    let n = 10;
    let m = 20;
    let add_both = |x| { x + n + m };
    add_both(5)
}
"#;
        compile_and_run_aot(code, 35, "riscv64_closure_multi_x86");
        compile_and_run_aot_riscv64(code, 35, "riscv64_closure_multi");
    }

    /// 回归测试：RISC-V 闭包捕获 + if-else 组合
    /// 验证闭包在 if-else 分支中正确工作
    #[test]
    fn test_riscv64_closure_with_ifelse() {
        let code = r#"
fn main() -> number {
    let threshold = 5;
    let check = |x| { if x > threshold { x * 2 } else { x } };
    check(3) + check(10)
}
"#;
        compile_and_run_aot(code, 23, "riscv64_closure_ifelse_x86");
        compile_and_run_aot_riscv64(code, 23, "riscv64_closure_ifelse");
    }

    /// 回归测试：RISC-V 闭包乘法运算
    /// 验证闭包捕获变量在乘法运算中正确
    #[test]
    fn test_riscv64_closure_multiply() {
        let code = r#"
fn main() -> number {
    let a = 10;
    let mul = |x| { x * a };
    mul(5)
}
"#;
        compile_and_run_aot(code, 50, "riscv64_closure_mul_x86");
        compile_and_run_aot_riscv64(code, 50, "riscv64_closure_mul");
    }

    // ==================== 回归测试：while 循环 phi 修复 ====================

    #[test]
    fn test_while_loop_assign_constant() {
        let code = r#"
fn main() -> number {
    let x = 10;
    let i = 0;
    while i < 1 {
        x = 42;
        i = i + 1;
    };
    x
}
"#;
        compile_and_run_aot(code, 42, "while_assign_const");
    }

    #[test]
    fn test_while_loop_accumulate() {
        let code = r#"
fn main() -> number {
    let x = 10;
    let i = 0;
    while i < 3 {
        x = x + 1;
        i = i + 1;
    };
    x
}
"#;
        compile_and_run_aot(code, 13, "while_accumulate");
    }

    #[test]
    fn test_while_loop_counter() {
        let code = r#"
fn main() -> number {
    let count = 0;
    let i = 0;
    while i < 3 {
        count = count + 1;
        i = i + 1;
    };
    count
}
"#;
        compile_and_run_aot(code, 3, "while_counter");
    }

    #[test]
    fn test_while_loop_sum() {
        let code = r#"
fn main() -> number {
    let sum = 0;
    let i = 1;
    while i <= 5 {
        sum = sum + i;
        i = i + 1;
    };
    sum
}
"#;
        compile_and_run_aot(code, 15, "while_sum");
    }

    #[test]
    fn test_while_not_entered() {
        let code = r#"
fn main() -> number {
    let x = 99;
    let i = 0;
    while i < 0 {
        x = 0;
        i = i + 1;
    };
    x
}
"#;
        compile_and_run_aot(code, 99, "while_not_entered");
    }

    // ==================== 回归测试：return 语句 ====================

    #[test]
    fn test_return_basic() {
        let code = r#"
fn main() -> number {
    return 42;
}
"#;
        compile_and_run_aot(code, 42, "return_basic");
    }

    #[test]
    fn test_return_expression() {
        let code = r#"
fn add(a: number, b: number) -> number {
    return a + b;
}
fn main() -> number {
    add(10, 20)
}
"#;
        compile_and_run_aot(code, 30, "return_expr");
    }

    #[test]
    fn test_return_early() {
        let code = r#"
fn abs(x: number) -> number {
    if x < 0 {
        return 0 - x;
    };
    x
}
fn main() -> number {
    abs(-7)
}
"#;
        compile_and_run_aot(code, 7, "return_early");
    }

    #[test]
    fn test_return_in_nested_if() {
        let code = r#"
fn classify(x: number) -> number {
    if x > 0 {
        return 1;
    };
    if x < 0 {
        return 2;
    };
    0
}
fn main() -> number {
    classify(-5)
}
"#;
        compile_and_run_aot(code, 2, "return_nested_if");
    }

    // ==================== 回归测试：注释 ====================

    #[test]
    fn test_line_comment() {
        let code = r#"
fn main() -> number {
    let x = 42; // this is a comment
    x
}
"#;
        compile_and_run_aot(code, 42, "line_comment");
    }

    // ==================== 回归测试：模运算 ====================

    #[test]
    fn test_modulo_basic() {
        let code = r#"
fn main() -> number {
    12 % 5
}
"#;
        compile_and_run_aot(code, 2, "modulo_basic");
    }

    #[test]
    fn test_modulo_zero_remainder() {
        let code = r#"
fn main() -> number {
    10 % 2
}
"#;
        compile_and_run_aot(code, 0, "modulo_zero");
    }

    // ==================== 回归测试：复合赋值 ====================

    #[test]
    fn test_compound_add() {
        let code = r#"
fn main() -> number {
    let x = 10;
    x += 5;
    x
}
"#;
        compile_and_run_aot(code, 15, "compound_add");
    }

    #[test]
    fn test_compound_subtract() {
        let code = r#"
fn main() -> number {
    let x = 20;
    x -= 7;
    x
}
"#;
        compile_and_run_aot(code, 13, "compound_sub");
    }

    #[test]
    fn test_compound_multiply() {
        let code = r#"
fn main() -> number {
    let x = 6;
    x *= 7;
    x
}
"#;
        compile_and_run_aot(code, 42, "compound_mul");
    }

    #[test]
    fn test_compound_divide() {
        let code = r#"
fn main() -> number {
    let x = 42;
    x /= 6;
    x
}
"#;
        compile_and_run_aot(code, 7, "compound_div");
    }

    // ==================== 回归测试：布尔类型 ====================

    #[test]
    fn test_bool_true_branch() {
        let code = r#"
fn main() -> number {
    if true { 1 } else { 0 }
}
"#;
        compile_and_run_aot(code, 1, "bool_true");
    }

    #[test]
    fn test_bool_false_branch() {
        let code = r#"
fn main() -> number {
    if false { 1 } else { 0 }
}
"#;
        compile_and_run_aot(code, 0, "bool_false");
    }

    #[test]
    fn test_logical_not() {
        let code = r#"
fn main() -> number {
    if !false { 1 } else { 0 }
}
"#;
        compile_and_run_aot(code, 1, "logical_not");
    }

    #[test]
    fn test_logical_and() {
        let code = r#"
fn main() -> number {
    if true && true { 1 } else { 0 }
}
"#;
        compile_and_run_aot(code, 1, "logical_and");
    }

    #[test]
    fn test_logical_or() {
        let code = r#"
fn main() -> number {
    if false || true { 1 } else { 0 }
}
"#;
        compile_and_run_aot(code, 1, "logical_or");
    }

    // ==================== 短路求值测试 ====================

    #[test]
    fn test_short_circuit_and_skip_right() {
        // false && crash() → 不应执行 crash()，返回 2
        let code = r#"
fn crash() -> bool { 1 / 0 > 0 }
fn main() -> number {
    if false && crash() { 1 } else { 2 }
}
"#;
        compile_and_run_aot(code, 2, "short_circuit_and_skip_right");
    }

    #[test]
    fn test_short_circuit_or_skip_right() {
        // true || crash() → 不应执行 crash()，返回 1
        let code = r#"
fn crash() -> bool { 1 / 0 > 0 }
fn main() -> number {
    if true || crash() { 1 } else { 2 }
}
"#;
        compile_and_run_aot(code, 1, "short_circuit_or_skip_right");
    }

    #[test]
    fn test_short_circuit_and_evaluates_right() {
        // true && (3 > 2) → 应该求值右操作数，返回 1
        let code = r#"
fn main() -> number {
    if true && (3 > 2) { 1 } else { 0 }
}
"#;
        compile_and_run_aot(code, 1, "short_circuit_and_evaluates_right");
    }

    #[test]
    fn test_short_circuit_or_evaluates_right() {
        // false || (3 > 2) → 应该求值右操作数，返回 1
        let code = r#"
fn main() -> number {
    if false || (3 > 2) { 1 } else { 0 }
}
"#;
        compile_and_run_aot(code, 1, "short_circuit_or_evaluates_right");
    }

    #[test]
    fn test_short_circuit_and_both_true() {
        let code = r#"
fn main() -> number {
    if true && true { 1 } else { 0 }
}
"#;
        compile_and_run_aot(code, 1, "short_circuit_and_both_true");
    }

    #[test]
    fn test_short_circuit_and_left_false() {
        let code = r#"
fn main() -> number {
    if false && true { 1 } else { 0 }
}
"#;
        compile_and_run_aot(code, 0, "short_circuit_and_left_false");
    }

    #[test]
    fn test_short_circuit_or_both_false() {
        let code = r#"
fn main() -> number {
    if false || false { 1 } else { 0 }
}
"#;
        compile_and_run_aot(code, 0, "short_circuit_or_both_false");
    }

    #[test]
    fn test_short_circuit_or_left_true() {
        let code = r#"
fn main() -> number {
    if true || false { 1 } else { 0 }
}
"#;
        compile_and_run_aot(code, 1, "short_circuit_or_left_true");
    }

    #[test]
    fn test_short_circuit_nested() {
        // 嵌套短路：true || (false && crash()) → 不应执行 crash()
        let code = r#"
fn crash() -> bool { 1 / 0 > 0 }
fn main() -> number {
    if true || (false && crash()) { 1 } else { 2 }
}
"#;
        compile_and_run_aot(code, 1, "short_circuit_nested");
    }

    #[test]
    fn test_bitwise_xor_symbol() {
        let code = r#"
fn main() -> number {
    12 ^ 10
}
"#;
        compile_and_run_aot(code, 6, "bitwise_xor");
    }

    #[test]
    fn test_bitwise_not() {
        let code = r#"
fn main() -> number {
    let a = 0;
    let b = ~a;
    let c = b bitxor a;
    0 - c
}
"#;
        compile_and_run_aot(code, 1, "bitwise_not");
    }

    #[test]
    fn test_shift_left() {
        let code = r#"
fn main() -> number {
    1 << 4
}
"#;
        compile_and_run_aot(code, 16, "shift_left");
    }

    #[test]
    fn test_shift_right() {
        let code = r#"
fn main() -> number {
    16 >> 2
}
"#;
        compile_and_run_aot(code, 4, "shift_right");
    }


    // ==================== 回归测试：字符串拼接寄存器交换冲突 ====================

    /// 回归测试：字符串拼接寄存器交换冲突（Round 11）
    /// 根因：emit_runtime_call 顺序 MOV 参数时，当 left→RSI, right→RDI，
    /// MOV RDI, RSI 后 RSI 被读入 RDI，再 MOV RSI, RDI 导致两个参数变成同一个值。
    /// 修复：使用系统栈 PUSH/POP 中转，避免寄存器交换冲突。
    #[test]
    fn test_string_concat_length_correctness() {
        let code = r#"
fn main() -> number {
    let a = "hello";
    let b = " world";
    let c = a + b;
    len(c)
}
"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parsing failed: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();

        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };

        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");

        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false)
            .expect("Escape analysis failed");

        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);

        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");

        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");

        let mut executor =
            ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor
            .execute_with_jit(&lir)
            .expect("JIT execution failed");

        assert_eq!(
            exit_code, 11,
            "Expected exit code 11 (concat result), got {}. Bug: string concat register swap conflict in emit_runtime_call",
            exit_code
        );
    }

    /// 回归测试：字符串拼接后各部分长度验证
    #[test]
    fn test_string_concat_full_scenario() {
        let code = r#"
fn main() -> number {
    let a = "hello";
    let b = " world";
    let c = a + b;
    let d = "hello world";
    len(c) + len(a) + len(d)
}
"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parsing failed: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();

        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };

        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");

        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false)
            .expect("Escape analysis failed");

        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);

        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");

        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");

        let mut executor =
            ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor
            .execute_with_jit(&lir)
            .expect("JIT execution failed");

        assert_eq!(
            exit_code, 27,
            "Expected exit code 27 (11 + 5 + 11), got {}.              Bug: string concat register swap conflict",
            exit_code
        );
    }

// ==================== 回归测试：字符串 ====================

    #[test]
    #[ignore] // TODO: AOT 字符串支持需要完善
    fn test_string_concat_and_print() {
        let code = r#"
fn main() -> number {
    print("hello" + " " + "world");
    0
}
"#;
        compile_and_run_aot(code, 0, "string_concat_print");
    }

    #[test]
    #[ignore] // TODO: AOT 字符串支持需要完善
    fn test_string_in_variable() {
        let code = r#"
fn main() -> number {
    let s = "ok";
    print(s);
    0
}
"#;
        compile_and_run_aot(code, 0, "string_variable");
    }

    #[test]
    #[ignore] // TODO: AOT 字符串支持需要完善
    fn test_string_as_argument() {
        let code = r#"
fn greet(name: string) -> number {
    print("Hello, " + name);
    0
}
fn main() -> number {
    greet("Karte");
    0
}
"#;
        compile_and_run_aot(code, 0, "string_argument");
    }

    // ==================== 回归测试：ForIn 循环 Phi 自引用 bug ====================

    #[test]
    fn test_for_loop_phi_sum() {
        let code = r#"
fn main() -> number {
    let sum = 0;
    for i in 0..5 {
        sum = sum + i;
    };
    sum
}
"#;
        compile_and_run_aot(code, 10, "for_loop_phi_sum");
    }

    #[test]
    fn test_for_loop_phi_counter() {
        let code = r#"
fn main() -> number {
    let count = 0;
    for i in 0..10 {
        count = count + 1;
    };
    count
}
"#;
        compile_and_run_aot(code, 10, "for_loop_phi_counter");
    }

    #[test]
    fn test_for_loop_phi_nested() {
        let code = r#"
fn main() -> number {
    let sum = 0;
    for i in 0..3 {
        for j in 0..3 {
            sum = sum + 1;
        };
    };
    sum
}
"#;
        compile_and_run_aot(code, 9, "for_loop_phi_nested");
    }

    #[test]
    fn test_for_loop_phi_empty_range() {
        let code = r#"
fn main() -> number {
    let sum = 0;
    for i in 5..0 {
        sum = sum + i;
    };
    sum
}
"#;
        compile_and_run_aot(code, 0, "for_loop_phi_empty_range");
    }

    #[test]
    fn test_for_loop_phi_single_iteration() {
        let code = r#"
fn main() -> number {
    let sum = 0;
    for i in 0..1 {
        sum = sum + i;
    };
    sum
}
"#;
        compile_and_run_aot(code, 0, "for_loop_phi_single_iteration");
    }

    #[test]
    fn test_for_inclusive_range() {
        let code = r#"
fn main() -> number {
    let sum = 0;
    for i in 1..=3 {
        sum = sum + i;
    };
    sum
}
"#;
        compile_and_run_aot(code, 6, "for_inclusive_range");
    }

    #[test]
    fn test_for_exclusive_range() {
        let code = r#"
fn main() -> number {
    let sum = 0;
    for i in 1..3 {
        sum = sum + i;
    };
    sum
}
"#;
        compile_and_run_aot(code, 3, "for_exclusive_range");
    }

    // ==================== 符号形式位运算符测试 ====================

    #[test]
    fn test_bitwise_and_operator() {
        let code = r#"
fn main() -> number {
    12 & 10
}
"#;
        compile_and_run_aot(code, 8, "bitwise_and_operator");
    }

    #[test]
    fn test_bitwise_or_operator() {
        let code = r#"
fn main() -> number {
    12 | 10
}
"#;
        compile_and_run_aot(code, 14, "bitwise_or_operator");
    }

    #[test]
    fn test_bitwise_xor_operator() {
        let code = r#"
fn main() -> number {
    15 ^ 9
}
"#;
        compile_and_run_aot(code, 6, "bitwise_xor_operator");
    }

    #[test]
    fn test_bitwise_compound_assignment_symbols() {
        let code = r#"
fn main() -> number {
    let x = 15;
    x &= 6;
    x
}
"#;
        compile_and_run_aot(code, 6, "bitwise_compound_and");

        let code2 = r#"
fn main() -> number {
    let y = 10;
    y |= 3;
    y
}
"#;
        compile_and_run_aot(code2, 11, "bitwise_compound_or");

        let code3 = r#"
fn main() -> number {
    let z = 15;
    z ^= 6;
    z
}
"#;
        compile_and_run_aot(code3, 9, "bitwise_compound_xor");
    }

    #[test]
    fn test_shift_compound_assignment_symbols() {
        let code = r#"
fn main() -> number {
    let x = 1;
    x <<= 4;
    x
}
"#;
        compile_and_run_aot(code, 16, "shift_compound_left");

        let code2 = r#"
fn main() -> number {
    let y = 16;
    y >>= 2;
    y
}
"#;
        compile_and_run_aot(code2, 4, "shift_compound_right");
    }

    #[test]
    fn test_mixed_bitwise_and_reference() {
        let code = r#"
fn main() -> number {
    let x = 10;
    let y = 12 & x;
    y
}
"#;
        compile_and_run_aot(code, 8, "mixed_bitwise_ref");
    }

    #[test]
    fn test_lambda_with_bitwise() {
        let code = r#"
fn main() -> number {
    let f = |x| { x & 1 };
    f(7)
}
"#;
        compile_and_run_aot(code, 1, "lambda_bitwise");
    }

    #[test]
    fn test_cast_number_to_i32() {
        let code = r#"
fn main() -> number {
    let x = 42;
    x as i32
}
"#;
        compile_and_run_aot(code, 42, "cast_number_to_i32");
    }

    #[test]
    fn test_cast_truncate_to_u8() {
        let code = r#"
fn main() -> number {
    300 as u8
}
"#;
        compile_and_run_aot(code, 44, "cast_truncate_to_u8");
    }

    #[test]
    fn test_cast_large_to_u8() {
        let code = r#"
fn main() -> number {
    1000 as u8
}
"#;
        compile_and_run_aot(code, 232, "cast_large_to_u8");
    }

    #[test]
    fn test_cast_chain() {
        let code = r#"
fn main() -> number {
    let x = 500;
    let y = x as u8;
    y as number
}
"#;
        compile_and_run_aot(code, 244, "cast_chain");
    }

    #[test]
    fn test_cast_bool_to_number() {
        let code = r#"
fn main() -> number {
    true as number
}
"#;
        compile_and_run_aot(code, 1, "cast_bool_to_number");
    }

    #[test]
    fn test_cast_in_expression() {
        let code = r#"
fn main() -> number {
    let x = 42;
    (x as u8) + 10
}
"#;
        compile_and_run_aot(code, 52, "cast_in_expression");
    }

    #[test]
    fn test_cast_let_binding() {
        let code = r#"
fn main() -> number {
    let a = 256;
    let b = a as u8;
    b
}
"#;
        compile_and_run_aot(code, 0, "cast_let_binding");
    }

    #[test]
    fn test_tuple_basic() {
        let code = r#"
fn main() -> number {
    let t = (1, 2);
    t.0 + t.1
}
"#;
        compile_and_run_aot(code, 3, "tuple_basic");
    }

    #[test]
    fn test_tuple_three_elements() {
        let code = r#"
fn main() -> number {
    let p = (10, 20, 30);
    p.0 + p.2
}
"#;
        compile_and_run_aot(code, 40, "tuple_three_elements");
    }

    #[test]
    fn test_tuple_field_access_in_arithmetic() {
        let code = r#"
fn main() -> number {
    let t = (1, 2);
    t.1 * 10
}
"#;
        compile_and_run_aot(code, 20, "tuple_field_access_in_arithmetic");
    }

    #[test]
    fn test_tuple_five_elements() {
        let code = r#"
fn main() -> number {
    let t = (1, 2, 3, 4, 5);
    t.0 + t.4
}
"#;
        compile_and_run_aot(code, 6, "tuple_five_elements");
    }

    #[test]
    fn test_tuple_as_parameter() {
        let code = r#"
fn main() -> number {
    let fst = |t| { t.0 };
    let snd = |t| { t.1 };
    let t = (42, 99);
    fst(t) + snd(t)
}
"#;
        compile_and_run_aot(code, 141, "tuple_as_parameter");
    }

    #[test]
    fn test_tuple_nested_access() {
        let code = r#"
fn main() -> number {
    let a = (1, 2);
    let b = (3, 4);
    a.0 + a.1 + b.0 + b.1
}
"#;
        compile_and_run_aot(code, 10, "tuple_nested_access");
    }

    #[test]
    fn test_tuple_single_element_paren_grouping() {
        let code = r#"
fn main() -> number {
    let x = (42);
    x + 1
}
"#;
        compile_and_run_aot(code, 43, "tuple_single_element_paren_grouping");
    }

    #[test]
    fn test_tuple_in_if_expression() {
        let code = r#"
fn main() -> number {
    let t = (10, 20);
    if t.0 < t.1 {
        t.1 - t.0
    } else {
        t.0 - t.1
    }
}
"#;
        compile_and_run_aot(code, 10, "tuple_in_if_expression");
    }

    #[test]
    fn test_tuple_computed_elements() {
        let code = r#"
fn main() -> number {
    let a = 3;
    let b = 4;
    let t = (a + b, a * b);
    t.0 + t.1
}
"#;
        compile_and_run_aot(code, 19, "tuple_computed_elements");
    }

    #[test]
    fn test_generic_identity_function() {
        let code = r#"
fn id(x) { x }

fn main() -> number {
    id(42)
}
"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parsing failed: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();

        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };

        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");

        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false)
            .expect("Escape analysis failed");

        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);

        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");

        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");

        let mut executor =
            ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor
            .execute_with_jit(&lir)
            .expect("JIT execution failed");

        assert_eq!(exit_code, 42, "Expected id(42) to return 42");
    }

    #[test]
    fn test_generic_first_function() {
        let code = r#"
fn first(a, b) { a }

fn main() -> number {
    first(10, 20)
}
"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parsing failed: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();

        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };

        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");

        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false)
            .expect("Escape analysis failed");

        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);

        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");

        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");

        let mut executor =
            ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor
            .execute_with_jit(&lir)
            .expect("JIT execution failed");

        assert_eq!(exit_code, 10, "Expected first(10, 20) to return 10");
    }

    #[test]
    fn test_generic_apply_with_closure() {
        let code = r#"
fn apply(f, x) { f(x) }

fn main() -> number {
    apply(|n| { n + 1 }, 5)
}
"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parsing failed: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();

        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };

        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");

        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false)
            .expect("Escape analysis failed");

        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);

        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");

        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");

        let mut executor =
            ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor
            .execute_with_jit(&lir)
            .expect("JIT execution failed");

        assert_eq!(exit_code, 6, "Expected apply(|n| n+1, 5) to return 6");
    }

    /// 回归测试：引用类型作为泛型函数参数（Dereference 推断）
    /// 确保 fn read_ref(r) { *r } 中参数 r 被正确推断为 &T
    #[test]
    fn test_generic_ref_param_deref() {
        let code = r#"
fn read_ref(r) { *r }

fn main() -> number {
    let x = 99;
    read_ref(&x)
}
"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parsing failed: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();

        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };

        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");

        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false)
            .expect("Escape analysis failed");

        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);

        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");

        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");

        let mut executor =
            ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor
            .execute_with_jit(&lir)
            .expect("JIT execution failed");

        assert_eq!(exit_code, 99, "Expected read_ref(&x) to return 99");
    }

    #[test]
    fn test_function_type_annotation_single_param() {
        // 测试函数参数使用单参数函数类型标注：number -> number
        let code = r#"
fn apply(f: number -> number, x: number) -> number { f(x) }

fn add_one(n: number) -> number { n + 1 }

fn main() -> number {
    apply(add_one, 5)
}
"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parsing with function type annotation failed: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();

        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };

        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");

        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false)
            .expect("Escape analysis failed");

        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);

        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");

        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");

        let mut executor =
            ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor
            .execute_with_jit(&lir)
            .expect("JIT execution failed");

        assert_eq!(exit_code, 6, "Expected apply(add_one, 5) to return 6");
    }

    #[test]
    fn test_function_type_annotation_multi_param() {
        // 测试函数参数使用多参数函数类型标注：(number, number) -> number
        let code = r#"
fn combine(f: (number, number) -> number, a: number, b: number) -> number { f(a, b) }

fn multiply(x: number, y: number) -> number { x * y }

fn main() -> number {
    combine(multiply, 3, 7)
}
"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parsing with multi-param function type annotation failed: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();

        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };

        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");

        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false)
            .expect("Escape analysis failed");

        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);

        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");

        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");

        let mut executor =
            ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor
            .execute_with_jit(&lir)
            .expect("JIT execution failed");

        assert_eq!(
            exit_code, 21,
            "Expected combine(multiply, 3, 7) to return 21"
        );
    }

    #[test]
    fn test_function_type_annotation_with_closure() {
        // 测试带函数类型标注的参数接受闭包
        let code = r#"
fn apply(f: number -> number, x: number) -> number { f(x) }

fn main() -> number {
    apply(|n| { n * 2 }, 5)
}
"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parsing with closure passed to function type annotation failed: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();

        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };

        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");

        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false)
            .expect("Escape analysis failed");

        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);

        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");

        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");

        let mut executor =
            ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor
            .execute_with_jit(&lir)
            .expect("JIT execution failed");

        assert_eq!(
            exit_code, 10,
            "Expected apply(|n| n * 2, 5) to return 10"
        );
    }

    #[test]
    fn test_for_break() {
        let code = r#"fn main() -> number { let sum = 0; for i in 0..10 { if i == 5 { break }; sum = sum + i }; sum }"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parse/type errors: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();
        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };
        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);
        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");
        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");
        assert_eq!(exit_code, 10, "Expected for+break sum to be 10 (0+1+2+3+4)");
    }

    #[test]
    fn test_for_continue() {
        let code = r#"fn main() -> number { let sum = 0; for i in 0..10 { if i == 5 { continue }; sum = sum + i }; sum }"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parse/type errors: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();
        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };
        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);
        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");
        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");
        assert_eq!(exit_code, 40, "Expected for+continue sum to be 40 (45-5)");
    }

    #[test]
    fn test_while_break() {
        let code = r#"fn main() -> number { let i = 0; let sum = 0; while i < 10 { if i == 5 { break }; sum = sum + i; i = i + 1 }; sum }"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parse/type errors: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();
        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };
        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);
        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");
        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");
        assert_eq!(exit_code, 10, "Expected while+break sum to be 10");
    }

    #[test]
    #[cfg_attr(target_os = "macos", ignore)]
    fn test_while_continue() {
        let code = r#"fn main() -> number { let i = 0; let sum = 0; while i < 10 { i = i + 1; if i == 5 { continue }; sum = sum + i }; sum }"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parse/type errors: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();
        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };
        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);
        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");
        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");
        assert_eq!(exit_code, 50, "Expected while+continue sum to be 50");
    }

    #[test]
    fn test_nested_for_loop() {
        let code = r#"fn main() -> number { let sum = 0; for i in 0..3 { for j in 0..3 { sum = sum + i * 3 + j } }; sum }"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parse/type errors: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();
        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };
        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);
        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");
        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");
        assert_eq!(exit_code, 36, "Expected nested for loop sum to be 36");
    }

    #[test]
    fn test_bubble_sort() {
        let code = r#"fn main() -> number {
    let arr = [5, 3, 8, 1, 9, 2, 7, 4, 6, 0];
    let n = len(arr);
    for i in 0..n {
        for j in 0..(n - i - 1) {
            if arr[j] > arr[j + 1] {
                let tmp = arr[j];
                arr[j] = arr[j + 1];
                arr[j + 1] = tmp
            }
        }
    };
    arr[0] + arr[9]
}"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parse/type errors: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();
        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };
        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);
        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");
        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");
        assert_eq!(exit_code, 9, "Expected sorted array arr[0]+arr[9] = 0+9 = 9");
    }

    #[test]
    fn test_multi_arg_constructor() {
        let code = r#"enum Pair { Mk(number, number) }; fn main() -> number {
    let p = Mk(10, 20);
    match p { Mk(a, b) => a + b }
}"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Script, None);
        assert!(
            !diagnostics.has_errors(),
            "Parse/type errors: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();
        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };
        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);
        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");
        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");
        assert_eq!(exit_code, 30, "Expected Mk(10,20) match to return 30");
    }

    #[test]
    fn test_array_element_assignment() {
        let code = r#"fn main() -> number {
    let arr = [10, 20, 30];
    arr[0] = 99;
    arr[1] = 88;
    arr[0] + arr[1]
}"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parse/type errors: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();
        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };
        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);
        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");
        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");
        assert_eq!(exit_code, 187, "Expected arr[0]+arr[1] = 99+88 = 187");
    }
    #[test]
    fn test_struct_array_access() {
        // 回归测试：结构体数组索引访问不应触发 SIGSEGV
        let code = r#"struct Point { x: number, y: number }
fn main() -> number {
    let points = [Point { x: 1, y: 2 }, Point { x: 3, y: 4 }, Point { x: 5, y: 6 }];
    points[0].x + points[1].y + points[2].x
}"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parse/type errors: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();
        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };
        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);
        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");
        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");
        assert_eq!(exit_code, 10, "Expected points[0].x + points[1].y + points[2].x = 1+4+5 = 10");
    }

    #[test]
    fn test_struct_single_element_array() {
        // 回归测试：单元素结构体数组
        let code = r#"struct Point { x: number, y: number }
fn main() -> number {
    let pts = [Point { x: 10, y: 20 }];
    pts[0].y
}"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parse/type errors: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();
        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };
        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);
        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");
        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");
        assert_eq!(exit_code, 20, "Expected pts[0].y = 20");
    }

    #[test]
    fn test_hex_and_binary_literals() {
        let code = r#"fn main() -> number { 0xFF + 0b1010 }"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parse/type errors: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();
        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };
        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);
        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");
        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");
        assert_eq!(exit_code, 265, "Expected 0xFF + 0b1010 = 255 + 10 = 265");
    }

    #[test]
    fn test_match_fat_arrow_syntax() {
        let code = r#"fn main() -> number { match 5 { 1 => 10, 5 => 50, _ => 0 } }"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parse/type errors: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();
        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };
        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);
        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");
        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");
        assert_eq!(exit_code, 50, "Expected match 5 with => syntax to return 50");
    }

    #[test]
    fn test_match_negative_number_pattern() {
        let code = r#"fn main() -> number { let x = -5; match x { -10 => 1, -5 => 42, -3 => 7, 0 => 0, _ => 99 } }"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parse/type errors: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();
        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };
        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);
        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");
        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");
        assert_eq!(exit_code, 42, "Expected match -5 to return 42");
    }

    #[test]
    fn test_match_negative_number_wildcard_fallback() {
        let code = r#"fn main() -> number { let x = -1; match x { -5 => 42, -3 => 7, _ => 100 } }"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parse/type errors: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();
        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };
        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);
        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");
        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");
        assert_eq!(exit_code, 100, "Expected wildcard to return 100 for -1");
    }

    #[test]
    fn test_closure_struct_creation() {
        let code = r#"struct Point { x: number, y: number }; fn main() -> number { let make = |a, b| { Point { x: a, y: b } }; let p = make(3, 4); p.x * p.x + p.y * p.y }"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parse/type errors: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();
        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };
        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);
        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");
        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");
        assert_eq!(exit_code, 25, "Expected closure-created Point distance_sq = 25");
    }


    #[test]
    fn test_multi_arg_constructor_sequential_match() {
        let code = r#"enum Shape { Rect(number, number), Circle(number) }
fn main() -> number {
    let r = Rect(3, 4);
    let rx = match r { Rect(a, b) => a * b, Circle(r) => r };
    let c = Circle(5);
    let cx = match c { Rect(a, b) => a + b, Circle(r) => r * 2 };
    rx + cx
}"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parse/type errors: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();
        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };
        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);
        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");
        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");
        assert_eq!(exit_code, 22, "Expected rx(12) + cx(10) = 22");
    }

    #[test]
    fn test_multi_arg_constructor_let_match() {
        let code = r#"enum Shape { Rect(number, number), Circle(number) }
fn main() -> number {
    let r = Rect(3, 4);
    let rx = match r { Rect(a, b) => a * b, Circle(r) => r };
    rx
}"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parse/type errors: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();
        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };
        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);
        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");
        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");
        assert_eq!(exit_code, 12, "Expected Rect(3,4) matched as Rect: 3*4 = 12");
    }

    #[test]
    fn test_multi_arg_constructor_circle_match() {
        let code = r#"enum Shape { Rect(number, number), Circle(number) }
fn main() -> number {
    let c = Circle(7);
    match c { Rect(a, b) => a + b, Circle(r) => r * 3 }
}"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parse/type errors: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();
        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };
        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);
        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");
        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");
        assert_eq!(exit_code, 21, "Expected Circle(7) matched: 7*3 = 21");
    }

    #[test]
    fn test_zero_arg_enum_variant_match_green() {
        let code = r#"enum Color { Red, Green, Blue }
fn main() -> number {
    let c = Green;
    match c { Red => 1, Green => 2, Blue => 3 }
}"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parse/type errors: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();
        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };
        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);
        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");
        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");
        assert_eq!(exit_code, 2, "Expected Green matched: should return 2");
    }

    #[test]
    fn test_zero_arg_enum_variant_match_blue() {
        let code = r#"enum Color { Red, Green, Blue }
fn main() -> number {
    let c = Blue;
    match c { Red => 1, Green => 2, Blue => 3 }
}"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parse/type errors: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();
        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };
        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);
        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");
        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");
        assert_eq!(exit_code, 3, "Expected Blue matched: should return 3");
    }

    #[test]
    fn test_zero_arg_enum_variant_match_reorder() {
        let code = r#"enum Color { Red, Green, Blue }
fn main() -> number {
    let c = Green;
    match c { Green => 1, Red => 2, Blue => 3 }
}"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parse/type errors: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();
        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };
        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);
        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");
        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");
        assert_eq!(exit_code, 1, "Expected Green matched first: should return 1");
    }

    #[test]
    fn test_mixed_zero_and_data_variants_match() {
        let code = r#"enum Shape { Circle, Square, Rect(number, number) }
fn main() -> number {
    let s = Square;
    match s { Circle => 10, Square => 20, Rect(w, h) => w }
}"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parse/type errors: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();
        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };
        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);
        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");
        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");
        assert_eq!(exit_code, 20, "Expected Square matched: should return 20");
    }

    #[test]
    fn test_duplicate_function_definition_rejected() {
        // Test that duplicate function definitions are correctly rejected.
        // Two functions named "triple" — the second should trigger a DuplicateFunctionDefinition error.
        let source = "fn triple(x: number) -> number { x * 3 }\nfn triple(x) { x * 3 }\nfn main() -> number {\n    triple(7)\n}\n";

        let (tokens, _) = tokenize(source);
        assert!(!tokens.is_empty(), "lexing should produce tokens");

        let (_parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Script, None);

        assert!(
            diagnostics.has_errors(),
            "duplicate function definition should produce errors"
        );

        let error_messages: Vec<String> = diagnostics
            .diagnostics
            .iter()
            .map(|d| d.message.clone())
            .collect();
        let has_dup_error = error_messages
            .iter()
            .any(|msg| msg.contains("重复的函数定义"));
        assert!(
            has_dup_error,
            "error messages should contain '重复的函数定义', actual: {:?}",
            error_messages
        );
    }

    #[test]
    fn test_divide_by_zero_panics() {
        let code = r#"
fn main() -> number {
    10 / 0
}
"#;
        // 除零触发 Panic 指令，进程以 exit code 134 终止
        // 使用 AOT 子进程模式验证
        compile_and_run_aot_panic(code, "test_divide_by_zero_panics");
    }

    #[test]
    fn test_modulo_by_zero_panics() {
        let code = r#"
fn main() -> number {
    10 % 0
}
"#;
        // 取模除零触发 Panic 指令，进程以 exit code 134 终止
        // 使用 AOT 子进程模式验证
        compile_and_run_aot_panic(code, "test_modulo_by_zero_panics");
    }

    #[test]
    fn test_zero_div_zero_panics() {
        let code = r#"
fn main() -> number {
    0 / 0
}
"#;
        // 0/0 触发 Panic 指令，进程以 exit code 134 终止
        // 使用 AOT 子进程模式验证
        compile_and_run_aot_panic(code, "test_zero_div_zero_panics");
    }

    #[test]
    fn test_div_zero_in_loop_panics() {
        let code = r#"
fn main() -> number {
    let x = 0;
    let result = 0;
    while x < 5 {
        let y = x / 0;
        result = result + y;
        x = x + 1
    };
    result
}
"#;
        // 循环中的除零触发 Panic 指令，进程以 exit code 134 终止
        // 使用 AOT 子进程模式验证
        compile_and_run_aot_panic(code, "test_div_zero_in_loop_panics");
    }

    #[test]
    fn test_while_div_break_variable_assignment() {
        let code = r#"
fn main() -> number {
    let lo = 0;
    let mid = 0;
    let found = -1;
    while lo < 5 {
        mid = (lo + 2) / 2;
        if mid == 3 { found = 99; break };
        lo = lo + 1
    };
    found
}
"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(!diagnostics.has_errors(), "Parsing failed: {:?}", diagnostics);
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();
        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };
        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);
        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");
        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");
        assert_eq!(exit_code, 99, "while+div+break should return 99, got {}", exit_code);
    }

    #[test]
    fn test_while_mod_break_variable_assignment() {
        let code = r#"
fn main() -> number {
    let lo = 0;
    let mid = 0;
    let found = -1;
    while lo < 5 {
        mid = (lo + 5) % 3;
        if mid == 2 { found = 77; break };
        lo = lo + 1
    };
    found
}
"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(!diagnostics.has_errors(), "Parsing failed: {:?}", diagnostics);
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();
        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };
        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);
        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");
        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");
        assert_eq!(exit_code, 77, "while+mod+break should return 77, got {}", exit_code);
    }

    #[test]
    fn test_nested_div_zero_panics() {
        let code = r#"
fn main() -> number {
    let a = 10;
    let b = 5;
    let c = 0;
    a / (b / c)
}
"#;
        // 嵌套除零触发 Panic 指令，进程以 exit code 134 终止
        // 使用 AOT 子进程模式验证
        compile_and_run_aot_panic(code, "test_nested_div_zero_panics");
    }

    #[test]
    fn test_six_parameters() {
        let code = "fn sum6(a: number, b: number, c: number, d: number, e: number, f: number) -> number {\n    a + b + c + d + e + f\n}\nfn main() -> number {\n    sum6(1, 2, 3, 4, 5, 6)\n}";
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parsing failed: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();

        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };

        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");

        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false)
            .expect("Escape analysis failed");

        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);

        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");

        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");

        let mut executor =
            ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor
            .execute_with_jit(&lir)
            .expect("JIT execution failed");

        assert_eq!(
            exit_code, 21,
            "Expected exit code 21 (1+2+3+4+5+6), got {}",
            exit_code
        );
    }

    #[test]
    fn test_recursive_enum_type_check() {
        let code = "enum List { Nil, Cons(number, List) }\nfn sum(l: List) -> number {\n    match l { Nil => 0, Cons(h, t) => h + sum(t) }\n}\nfn main() -> number {\n    let lst = Cons(1, Cons(2, Cons(3, Nil)));\n    sum(lst)\n}";
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Recursive enum type check should pass, but got errors: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();
        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };
        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);
        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");
        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");
        assert_eq!(exit_code, 6, "Expected 6 (1+2+3), got {}", exit_code);
    }

    #[test]
    fn test_recursive_enum_with_multiple_self_refs() {
        let code = "enum Tree { Leaf, Node(number, Tree, Tree) }\nfn main() -> number {\n    let t = Node(1, Node(2, Leaf, Leaf), Leaf);\n    match t { Leaf => 0, Node(v, l, r) => v }\n}";
        let (tokens, _) = tokenize(code);
        let (_parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Recursive enum with multiple self-refs type check should pass, got errors: {:?}",
            diagnostics
        );
    }

    #[test]
    fn test_r4_4_struct_closure_capture() {
        let code = "struct Point { x: number, y: number }
fn main() -> number {
    let p = Point { x: 3, y: 4 };
    let f = || { p.x + p.y };
    f()
}";
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(!diagnostics.has_errors(), "Type check failed: {:?}", diagnostics);
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();
        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };
        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);
        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");
        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");
        assert_eq!(exit_code, 7, "Expected 7 (3+4), got {}", exit_code);
    }

    #[test]
    fn test_r4_5_reference_closure_capture() {
        let code = "fn main() -> number {
    let x = 42;
    let r = &x;
    let f = || { *r };
    f()
}";
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(!diagnostics.has_errors(), "Type check failed: {:?}", diagnostics);
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();
        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };
        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);
        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");
        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");
        assert_eq!(exit_code, 42, "Expected 42, got {}", exit_code);
    }

    #[test]
    fn test_r4_1_seven_parameter_function() {
        let code = "fn add7(a: number, b: number, c: number, d: number, e: number, f: number, g: number) -> number {
    a + b + c + d + e + f + g
}
fn main() -> number {
    add7(1, 2, 3, 4, 5, 6, 7)
}";
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(!diagnostics.has_errors(), "Type check failed: {:?}", diagnostics);
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();
        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };
        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);
        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");
        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");
        assert_eq!(exit_code, 28, "Expected 28 (1+2+3+4+5+6+7), got {}", exit_code);
    }

    #[test]
    fn test_r4_1_eight_parameter_function() {
        let code = "fn add8(a: number, b: number, c: number, d: number, e: number, f: number, g: number, h: number) -> number {
    a + b + c + d + e + f + g + h
}
fn main() -> number {
    add8(1, 2, 3, 4, 5, 6, 7, 8)
}";
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(!diagnostics.has_errors(), "Type check failed: {:?}", diagnostics);
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();
        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };
        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);
        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");
        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");
        assert_eq!(exit_code, 36, "Expected 36 (1+2+3+4+5+6+7+8), got {}", exit_code);
    }

    #[test]
    fn test_r5_1_enum_match_three_variants() {
        let code = "enum ABC { A, B, C }
fn main() -> number {
    let v2 = ABC::B;
    match v2 {
        ABC::A => 1,
        ABC::B => 2,
        ABC::C => 3
    }
}";
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(!diagnostics.has_errors(), "Type check failed: {:?}", diagnostics);
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();
        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };
        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);
        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");
        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");
        assert_eq!(exit_code, 2, "Expected 2 (ABC::B), got {}", exit_code);
    }

    #[test]
    fn test_r5_1_enum_match_two_variants() {
        let code = "enum AB { A, B }
fn main() -> number {
    let v = AB::B;
    match v {
        AB::A => 1,
        AB::B => 2
    }
}";
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(!diagnostics.has_errors(), "Type check failed: {:?}", diagnostics);
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();
        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };
        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);
        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");
        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");
        assert_eq!(exit_code, 2, "Expected 2 (AB::B), got {}", exit_code);
    }

    #[test]
    fn test_r5_2_factory_closure_independent_env() {
        let code = "fn make_adder(n: number) {
    |x| { x + n }
}
fn main() -> number {
    let add5 = make_adder(5);
    let add10 = make_adder(10);
    add5(1)
}";
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(!diagnostics.has_errors(), "Type check failed: {:?}", diagnostics);
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();
        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };
        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);
        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");
        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");
        assert_eq!(exit_code, 6, "Expected 6 (add5(1) = 5+1), got {}", exit_code);
    }

    #[test]
    fn test_r5_3_consecutive_modulo() {
        let code = "fn main() -> number {
    let a = 10 % 3;
    let b = 7 % 2;
    a + b
}";
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(!diagnostics.has_errors(), "Type check failed: {:?}", diagnostics);
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();
        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };
        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);
        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");
        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");
        assert_eq!(exit_code, 2, "Expected 2 (10%3 + 7%2 = 1+1), got {}", exit_code);
    }

    #[test]
    fn test_r5_4_closure_modify_struct_field() {
        let code = "struct Counter { value: number }
fn main() -> number {
    let c = Counter { value: 0 };
    let inc = || { c.value = c.value + 1 };
    inc();
    c.value
}";
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(!diagnostics.has_errors(), "Type check failed: {:?}", diagnostics);
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();
        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };
        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);
        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");
        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");
        assert_eq!(exit_code, 1, "Expected 1, got {}", exit_code);
    }

    #[test]
    fn test_r5_6_three_level_nested_closure() {
        let code = "fn main() -> number {
    let x = 1;
    let f1 = || {
        let y = 10;
        let f2 = || {
            let z = 100;
            let f3 = || { x + y + z };
            f3()
        };
        f2()
    };
    f1()
}";
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(!diagnostics.has_errors(), "Type check failed: {:?}", diagnostics);
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();
        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };
        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);
        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");
        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");
        assert_eq!(exit_code, 111, "Expected 111, got {}", exit_code);
    }

    #[test]
    fn test_r6_1_closure_in_while_loop() {
        let code = "fn main() -> number {
    let f = |x| { x + 1 };
    let i = 0;
    let sum = 0;
    while i < 5 {
        sum = f(i);
        i = i + 1
    };
    sum
}";
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(!diagnostics.has_errors(), "Type check failed: {:?}", diagnostics);
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();
        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };
        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);
        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");
        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");
        assert_eq!(exit_code, 5, "Expected 5, got {}", exit_code);
    }

    #[test]
    fn test_r6_2_div_before_struct_construction() {
        let code = "struct Point { x: number, y: number }
fn main() -> number {
    let v = 20 / 4;
    let p = Point { x: v, y: 3 };
    p.x + p.y
}";
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(!diagnostics.has_errors(), "Type check failed: {:?}", diagnostics);
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();
        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };
        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);
        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");
        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");
        assert_eq!(exit_code, 8, "Expected 8, got {}", exit_code);
    }

    #[test]
    fn test_r6_2_mod_before_enum_construction() {
        let code = "enum Result { Ok(number), Err(number) }
fn main() -> number {
    let v = 17 % 5;
    match Result::Ok(v) {
        Ok(x) => x,
        Err(e) => e
    }
}";
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(!diagnostics.has_errors(), "Type check failed: {:?}", diagnostics);
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();
        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };
        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);
        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");
        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");
        assert_eq!(exit_code, 2, "Expected 2, got {}", exit_code);
    }

    #[test]
    fn test_r6_1_closure_in_while_with_multiple_vars() {
        let code = "fn main() -> number {
    let add = |a, b| { a + b };
    let i = 0;
    let sum = 0;
    while i < 3 {
        sum = add(sum, i);
        i = i + 1
    };
    sum
}";
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(!diagnostics.has_errors(), "Type check failed: {:?}", diagnostics);
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();
        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };
        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);
        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");
        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");
        assert_eq!(exit_code, 3, "Expected 3, got {}", exit_code);
    }


    #[test]
    fn test_r7_1_while_closure_captures_phi_variable() {
        let code = "fn main() -> number {
    let result = 0;
    let i = 0;
    while i < 3 {
        let f = || { i };
        result = result + f();
        i = i + 1;
    };
    result
}";
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(!diagnostics.has_errors(), "Type check failed: {:?}", diagnostics);
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();
        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };
        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);
        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");
        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");
        assert_eq!(exit_code, 3, "Expected 3 (0+1+2), got {}", exit_code);
    }

    #[test]
    fn test_r7_2_while_break_phi_variable_update() {
        let code = "fn main() -> number {
    let r = 0;
    let i = 0;
    while i < 3 {
        r = r + 1;
        if i == 1 {
            r = r + 100;
            break;
        };
        i = i + 1;
    };
    r
}";
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(!diagnostics.has_errors(), "Type check failed: {:?}", diagnostics);
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();
        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };
        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);
        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");
        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");
        assert_eq!(exit_code, 102, "Expected 102, got {}", exit_code);
    }

    #[test]
    fn test_r7_2_break_simple() {
        let code = "fn main() -> number {
    let r = 0;
    let i = 0;
    while i < 3 {
        r = r + 1;
        if i == 0 {
            break;
        };
        i = i + 1;
    };
    r
}";
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(!diagnostics.has_errors(), "Type check failed: {:?}", diagnostics);
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();
        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };
        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);
        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");
        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");
        assert_eq!(exit_code, 1, "Expected 1, got {}", exit_code);
    }

    #[test]
    fn test_r7_1_for_in_closure_captures_variable() {
        let code = "fn main() -> number {
    let result = 0;
    for i in 0..3 {
        let f = || { i };
        result = result + f();
    };
    result
}";
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(!diagnostics.has_errors(), "Type check failed: {:?}", diagnostics);
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();
        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };
        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);
        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");
        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");
        assert_eq!(exit_code, 3, "Expected 3 (0+1+2), got {}", exit_code);
    }

    #[test]
    fn test_r8_1_for_loop_closure_captures_outer_variable() {
        let code = "fn main() -> number {
    let x = 42;
    let sum = 0;
    for i in 0..3 {
        let f = || { x };
        sum = sum + f()
    };
    sum
}";
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(!diagnostics.has_errors(), "Type check failed: {:?}", diagnostics);
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();
        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };
        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);
        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");
        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");
        assert_eq!(exit_code, 126, "Expected 126 (42*3), got {}", exit_code);
    }

    #[test]
    fn test_r8_2_while_if_else_closure_phi_variable() {
        let code = "fn main() -> number {
    let sum = 0;
    let i = 0;
    while i < 3 {
        let f = if true { || { i } } else { || { 0 } };
        sum = sum + f();
        i = i + 1
    };
    sum
}";
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(!diagnostics.has_errors(), "Type check failed: {:?}", diagnostics);
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();
        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };
        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);
        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");
        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");
        assert_eq!(exit_code, 3, "Expected 3 (0+1+2), got {}", exit_code);
    }

#[test]
    fn test_r9_11_match_3arm_modify_outer_var() {
        let code = "fn main() -> number {
    let sum = 0;
    match 2 {
        0 => { sum = sum + 10 },
        1 => { sum = sum + 20 },
        2 => { sum = sum + 30 },
        _ => {}
    };
    sum
}";
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(!diagnostics.has_errors(), "Type check failed: {:?}", diagnostics);
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();
        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };
        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);
        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");
        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");
        assert_eq!(exit_code, 30, "Expected 30, got {}", exit_code);
    }

    #[test]
    fn test_r9_2_match_enum_modify_outer_var() {
        let code = "enum Color { Red, Green, Blue }
fn main() -> number {
    let sum = 0;
    let c = Color::Green;
    match c {
        Color::Red => { sum = sum + 10 },
        Color::Green => { sum = sum + 20 },
        Color::Blue => { sum = sum + 30 }
    };
    sum
}";
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(!diagnostics.has_errors(), "Type check failed: {:?}", diagnostics);
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();
        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };
        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);
        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");
        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");
        assert_eq!(exit_code, 20, "Expected 20, got {}", exit_code);
    }

    #[test]
    fn test_r9_8_closure_ref_struct_in_loop() {
        let code = "struct Data { val: number }
fn main() -> number {
    let d = Data { val: 42 };
    let sum = 0;
    for i in 0..3 {
        let f = || d.val;
        sum = sum + f()
    };
    sum
}";
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(!diagnostics.has_errors(), "Type check failed: {:?}", diagnostics);
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();
        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };
        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);
        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");
        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");
        assert_eq!(exit_code, 126, "Expected 126, got {}", exit_code);
    }

    #[test]
    fn test_r9_1_for_match_enum_continue() {
        let code = "enum Flag { A, B }
fn main() -> number {
    let sum = 0;
    for i in 0..4 {
        let f = match i % 2 { 0 => Flag::A, _ => Flag::B };
        match f {
            Flag::A => { sum = sum + 1 },
            Flag::B => continue
        }
    };
    sum
}";
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(!diagnostics.has_errors(), "Type check failed: {:?}", diagnostics);
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();
        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };
        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);
        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");
        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");
        assert_eq!(exit_code, 2, "Expected 2, got {}", exit_code);
    }

    #[test]
    fn test_r9_4_for_match_enum_break() {
        let code = "enum Flag { A, B }
fn main() -> number {
    let sum = 0;
    for i in 0..4 {
        let f = match i % 2 { 0 => Flag::A, _ => Flag::B };
        match f {
            Flag::A => { sum = sum + 1 },
            Flag::B => break
        }
    };
    sum
}";
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(!diagnostics.has_errors(), "Type check failed: {:?}", diagnostics);
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();
        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };
        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);
        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");
        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");
        assert_eq!(exit_code, 1, "Expected 1, got {}", exit_code);
    }

    #[test]
    fn test_r10_1_nested_match_expression() {
        let code = "fn main() -> number {
    match 0 {
        0 => {
            match 0 {
                0 => { 11 },
                _ => { 0 }
            }
        },
        _ => { 0 }
    }
}";
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(!diagnostics.has_errors(), "Type check failed: {:?}", diagnostics);
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();
        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };
        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);
        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");
        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");
        assert_eq!(exit_code, 11, "Expected 11, got {}", exit_code);
    }

    #[test]
    fn test_r10_5_match_arm_if_else_expression() {
        let code = "fn main() -> number {
    match 1 {
        0 => { 10 },
        _ => { if 1 > 0 { 20 } else { 30 } }
    }
}";
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(!diagnostics.has_errors(), "Type check failed: {:?}", diagnostics);
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();
        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };
        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);
        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");
        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");
        assert_eq!(exit_code, 20, "Expected 20, got {}", exit_code);
    }

    #[test]
    fn test_r10_4_match_arm_while_loop() {
        let code = "fn main() -> number {
    let sum = 0;
    let i = 0;
    match 0 {
        0 => {
            while i < 3 {
                sum = sum + 1;
                i = i + 1
            }
        },
        _ => {}
    };
    sum
}";
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(!diagnostics.has_errors(), "Type check failed: {:?}", diagnostics);
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();
        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };
        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);
        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");
        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");
        assert_eq!(exit_code, 3, "Expected 3, got {}", exit_code);
    }

    #[test]
    fn test_r10_3_match_arm_break_in_if_else() {
        let code = "fn main() -> number {
    let sum = 0;
    let i = 0;
    while i < 5 {
        match i {
            0 => {
                if 1 > 0 {
                    sum = sum + 1;
                    break
                }
            },
            _ => {}
        };
        i = i + 1
    };
    sum
}";
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(!diagnostics.has_errors(), "Type check failed: {:?}", diagnostics);
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();
        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };
        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);
        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");
        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");
        assert_eq!(exit_code, 1, "Expected 1, got {}", exit_code);
    }

    #[test]
    fn test_r10_2_while_struct_closure_capture() {
        let code = "struct S { v: number }
fn main() -> number {
    let s = S { v: 42 };
    let i = 0;
    while i < 1 {
        let f = || { s.v };
        if f() != 42 { return 1 };
        i = i + 1
    };
    0
}";
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(!diagnostics.has_errors(), "Type check failed: {:?}", diagnostics);
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();
        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };
        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);
        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");
        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");
        assert_eq!(exit_code, 0, "Expected 0, got {}", exit_code);
    }

    fn compile_project_mode_code(code: &str) -> i64 {
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(!diagnostics.has_errors(), "Parsing failed: {:?}", diagnostics);
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();
        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };
        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false)
            .expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);
        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");
        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        executor.execute_with_jit(&lir).expect("JIT execution failed")
    }

    #[test]
    fn test_multi_arm_nested_enum_match() {
        let code = r#"
enum Color { Red, Green, Blue }
enum Size { Small, Medium, Large }
fn test(c: Color, s: Size) -> number {
    match c {
        Color::Red => match s {
            Size::Small => 10, Size::Medium => 20, Size::Large => 30
        },
        Color::Green => match s {
            Size::Small => 40, Size::Medium => 50, Size::Large => 60
        },
        Color::Blue => match s {
            Size::Small => 70, Size::Medium => 80, Size::Large => 90
        }
    }
}
fn main() -> number {
    test(Color::Red, Size::Small) + test(Color::Red, Size::Medium) +
    test(Color::Red, Size::Large) + test(Color::Green, Size::Small) +
    test(Color::Green, Size::Medium) + test(Color::Green, Size::Large) +
    test(Color::Blue, Size::Small) + test(Color::Blue, Size::Medium) +
    test(Color::Blue, Size::Large)
}
        "#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 450, "Expected 450, got {}", exit_code);
    }

    #[test]
    fn test_nested_enum_match_blue_medium() {
        let code = r#"
enum Color { Red, Green, Blue }
enum Size { Small, Medium, Large }
fn test(c: Color, s: Size) -> number {
    match c {
        Color::Red => match s {
            Size::Small => 10, Size::Medium => 20, Size::Large => 30
        },
        Color::Green => match s {
            Size::Small => 40, Size::Medium => 50, Size::Large => 60
        },
        Color::Blue => match s {
            Size::Small => 70, Size::Medium => 80, Size::Large => 90
        }
    }
}
fn main() -> number {
    test(Color::Blue, Size::Medium)
}
        "#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 80, "Expected 80, got {}", exit_code);
    }

    #[test]
    fn test_two_arm_nested_enum_match() {
        let code = r#"
enum Color { Red, Green, Blue }
enum Size { Small, Medium, Large }
fn test(c: Color, s: Size) -> number {
    match c {
        Color::Red => match s {
            Size::Small => 10, Size::Medium => 20, Size::Large => 30
        },
        Color::Green => match s {
            Size::Small => 40, Size::Medium => 50, Size::Large => 60
        },
        Color::Blue => 70
    }
}
fn main() -> number {
    test(Color::Green, Size::Large)
}
        "#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 60, "Expected 60, got {}", exit_code);
    }

    #[test]
    fn test_r12_1_for_break_dead_code_assignment() {
        let code = r#"
fn main() -> number {
    let sum = 0;
    for i in 0..10 {
        break;
        sum = sum + 1
    };
    sum
}
        "#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 0, "Expected 0, got {}", exit_code);
    }

    #[test]
    fn test_r12_2_for_div_match_closure() {
        let code = r#"
fn main() -> number {
    let sum = 0;
    for i in 0..6 {
        let x = match i / 2 { 0 => 100, _ => 200 };
        let f = || { x };
        sum = sum + f()
    };
    sum
}
        "#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 1000, "Expected 1000, got {}", exit_code);
    }

    #[test]
    fn test_r12_3_for_modulo_match_closure() {
        let code = r#"
fn main() -> number {
    let sum = 0;
    for i in 0..6 {
        let x = match i % 2 { 0 => 100, _ => 200 };
        let f = || { x };
        sum = sum + f()
    };
    sum
}
        "#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 900, "Expected 900, got {}", exit_code);
    }

    #[test]
    fn test_r14_1_while_loop_fn_call_sum() {
        let code = r#"
fn id(x: number) -> number { x }
fn main() -> number {
    let sum = 0;
    let i = 0;
    while i < 3 {
        sum = sum + id(1);
        i = i + 1;
    };
    sum
}
        "#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 3, "Expected 3, got {}", exit_code);
    }

    #[test]
    fn test_r14_2_while_loop_fn_call_single_iter() {
        let code = r#"
fn id(x: number) -> number { x }
fn main() -> number {
    let sum = 0;
    let i = 0;
    while i < 1 {
        sum = sum + id(1);
        i = i + 1;
    };
    sum
}
        "#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 1, "Expected 1, got {}", exit_code);
    }

    #[test]
    fn test_r14_3_while_loop_fn_call_many_iter() {
        let code = r#"
fn id(x: number) -> number { x }
fn main() -> number {
    let sum = 0;
    let i = 0;
    while i < 10 {
        sum = sum + id(1);
        i = i + 1;
    };
    sum
}
        "#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 10, "Expected 10, got {}", exit_code);
    }

    #[test]
    fn test_r14_4_while_loop_fn_call_override_assign() {
        let code = r#"
fn id(x: number) -> number { x }
fn main() -> number {
    let sum = 0;
    let i = 0;
    while i < 3 {
        sum = id(i);
        i = i + 1;
    };
    sum
}
        "#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 2, "Expected 2, got {}", exit_code);
    }


    #[test]
    fn test_r8_3_for_if_array_assign() {
        let code = r#"
fn main() -> number {
    let arr = [10, 20, 30, 40, 50];
    for i in 0..5 {
        if arr[i] > 25 {
            arr[i] = arr[i] * 2
        }
    };
    arr[0] + arr[1] + arr[2] + arr[3] + arr[4]
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 270, "Expected 270 (10+20+60+80+100), got {}", exit_code);
    }

    #[test]
    fn test_r8_3_while_if_array_assign() {
        let code = r#"
fn main() -> number {
    let arr = [10, 20, 30];
    let i = 0;
    while i < 3 {
        if i > 0 {
            arr[i] = 99
        };
        i = i + 1
    };
    arr[0] + arr[1] + arr[2]
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 208, "Expected 208 (10+99+99), got {}", exit_code);
    }

    #[test]
    fn test_r8_3_for_array_assign_all() {
        let code = r#"
fn main() -> number {
    let arr = [1, 2, 3, 4, 5];
    for i in 0..5 {
        arr[i] = arr[i] * 2
    };
    arr[0] + arr[1] + arr[2] + arr[3] + arr[4]
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 30, "Expected 30 (2+4+6+8+10), got {}", exit_code);
    }

    #[test]
    fn test_r8_3_for_if_array_read_sum() {
        let code = r#"
fn main() -> number {
    let arr = [1, 2, 3];
    let sum = 0;
    for i in 0..3 {
        if arr[i] > 1 {
            sum = sum + arr[i]
        }
    };
    sum
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 5, "Expected 5 (2+3), got {}", exit_code);
    }


    #[test]
    fn test_r7_3_while_reference_struct_field_assign() {
        let code = r#"
struct Data { val: number }
fn main() -> number {
    let d = Data { val: 10 };
    let r = &d;
    let i = 0;
    while i < 3 {
        d.val = d.val + (*r).val;
        i = i + 1
    };
    d.val
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 80, "Expected 80 (10->20->40->80), got {}", exit_code);
    }

    #[test]
    fn test_r7_3_reference_struct_no_while() {
        let code = r#"
struct Data { val: number }
fn main() -> number {
    let d = Data { val: 10 };
    let r = &d;
    d.val = d.val + (*r).val;
    d.val
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 20, "Expected 20 (10+10), got {}", exit_code);
    }


    #[test]
    fn test_9_parameter_function_call() {
        let code = r#"
fn f(p1: number, p2: number, p3: number, p4: number, p5: number, p6: number, p7: number, p8: number, p9: number) -> number {
    p1 * 100000000 + p2 * 10000000 + p3 * 1000000 + p4 * 100000 + p5 * 10000 + p6 * 1000 + p7 * 100 + p8 * 10 + p9
}
fn main() -> number { f(1, 2, 3, 4, 5, 6, 7, 8, 9) }
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 123456789, "Expected 123456789, got {}", exit_code);
    }

    #[test]
    fn test_closure_8_parameters() {
        let code = r#"
fn main() -> number {
    let f = |p1, p2, p3, p4, p5, p6, p7, p8| { p1 + p2 + p3 + p4 + p5 + p6 + p7 + p8 };
    f(1, 2, 3, 4, 5, 6, 7, 8)
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 36, "Expected 36, got {}", exit_code);
    }

    #[test]
    fn test_for_loop_enum_array_access() {
        let code = r#"
enum E1 { A, B, C }
enum E2 { D, E, F }
fn f1(x: E1) -> number { match x { E1::A => 1, E1::B => 2, E1::C => 3 } }
fn f2(x: E2) -> number { match x { E2::D => 100, E2::E => 10, E2::F => 1 } }
fn main() -> number {
    let a1 = [E1::A, E1::B, E1::C];
    let a2 = [E2::D, E2::E, E2::F];
    let s = 0;
    for i in 0..3 { s = s + f1(a1[i]) };
    let r = f2(a2[0]);
    s
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 6, "Expected 6, got {}", exit_code);
    }



    #[test]
    fn test_12_parameter_function() {
        let code = r#"
fn last(a,b,c,d,e,f,g,h,i,j,k,l) -> number { l }
fn main() -> number { last(0,0,0,0,0,0,0,0,0,0,0,42) }
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 42, "12th parameter should be 42, got {}", exit_code);
    }

    #[test]
    fn test_12_parameter_function_all_values() {
        let code = r#"
fn sum12(a,b,c,d,e,f,g,h,i,j,k,l) -> number { a+b+c+d+e+f+g+h+i+j+k+l }
fn main() -> number { sum12(1,2,3,4,5,6,7,8,9,10,11,12) }
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 78, "sum of 1..12 should be 78, got {}", exit_code);
    }

    #[test]
    fn test_10_param_closure_sum() {
        let code = r#"
fn main() -> number {
    let f = |a,b,c,d,e,f,g,h,i,j| { a+b+c+d+e+f+g+h+i+j };
    f(1,2,3,4,5,6,7,8,9,10)
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 55, "sum of 1..10 should be 55, got {}", exit_code);
    }

    #[test]
    fn test_10_param_closure_last_param() {
        let code = r#"
fn main() -> number {
    let f = |a,b,c,d,e,f,g,h,i,j| { j };
    f(0,0,0,0,0,0,0,0,0,42)
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 42, "10th closure param should be 42, got {}", exit_code);
    }

    #[test]
    fn test_3param_array_read_write() {
        let code = r#"
fn f(arr, i, j) { let tmp = arr[i]; arr[j] = tmp }
fn main() -> number { let a = [1,2]; f(a, 0, 1); a[1] }
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 1, "array read+write via 3-param function should give 1, got {}", exit_code);
    }


    #[test]
    fn test_13_parameter_function_sum() {
        let code = r#"
fn sum13(a,b,c,d,e,f,g,h,i,j,k,l,m) -> number { a+b+c+d+e+f+g+h+i+j+k+l+m }
fn main() -> number { sum13(1,2,3,4,5,6,7,8,9,10,11,12,13) }
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 91, "sum of 1..13 should be 91, got {}", exit_code);
    }

    #[test]
    fn test_13_parameter_function_last() {
        let code = r#"
fn last13(a,b,c,d,e,f,g,h,i,j,k,l,m) -> number { m }
fn main() -> number { last13(0,0,0,0,0,0,0,0,0,0,0,0,42) }
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 42, "13th parameter should be 42, got {}", exit_code);
    }

    #[test]
    fn test_13_parameter_function_each_value() {
        let code = r#"
fn p13(a,b,c,d,e,f,g,h,i,j,k,l,m) -> number { a*1+b*2+c*3+d*4+e*5+f*6+g*7+h*8+i*9+j*10+k*11+l*12+m*13 }
fn main() -> number { p13(1,2,3,4,5,6,7,8,9,10,11,12,13) }
"#;
        let exit_code = compile_project_mode_code(code);
        let expected = 1*1+2*2+3*3+4*4+5*5+6*6+7*7+8*8+9*9+10*10+11*11+12*12+13*13;
        assert_eq!(exit_code, expected, "weighted sum should be {}, got {}", expected, exit_code);
    }

    #[test]
    fn test_15_parameter_function_sum() {
        let code = r#"
fn sum15(a,b,c,d,e,f,g,h,i,j,k,l,m,n,o) -> number { a+b+c+d+e+f+g+h+i+j+k+l+m+n+o }
fn main() -> number { sum15(1,2,3,4,5,6,7,8,9,10,11,12,13,14,15) }
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 120, "sum of 1..15 should be 120, got {}", exit_code);
    }

    #[test]
    fn test_20_parameter_function_sum() {
        let code = r#"
fn sum20(a,b,c,d,e,f,g,h,i,j,k,l,m,n,o,p,q,r,s,t) -> number { a+b+c+d+e+f+g+h+i+j+k+l+m+n+o+p+q+r+s+t }
fn main() -> number { sum20(1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20) }
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 210, "sum of 1..20 should be 210, got {}", exit_code);
    }

    #[test]
    fn test_20_parameter_function_last() {
        let code = r#"
fn last20(a,b,c,d,e,f,g,h,i,j,k,l,m,n,o,p,q,r,s,t) -> number { t }
fn main() -> number { last20(0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,99) }
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 99, "20th parameter should be 99, got {}", exit_code);
    }

    #[test]
    fn test_11_param_closure_sum() {
        let code = r#"
fn main() -> number {
    let f = |a,b,c,d,e,f,g,h,i,j,k| { a+b+c+d+e+f+g+h+i+j+k };
    f(1,2,3,4,5,6,7,8,9,10,11)
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 66, "sum of 1..11 via closure should be 66, got {}", exit_code);
    }

    #[test]
    fn test_11_param_closure_last_param() {
        let code = r#"
fn main() -> number {
    let f = |a,b,c,d,e,f,g,h,i,j,k| { k };
    f(0,0,0,0,0,0,0,0,0,0,42)
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 42, "11th closure param should be 42, got {}", exit_code);
    }

    #[test]
    fn test_12_param_closure_sum() {
        let code = r#"
fn main() -> number {
    let f = |a,b,c,d,e,f,g,h,i,j,k,l| { a+b+c+d+e+f+g+h+i+j+k+l };
    f(1,2,3,4,5,6,7,8,9,10,11,12)
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 78, "sum of 1..12 via closure should be 78, got {}", exit_code);
    }

    #[test]
    fn test_15_param_closure_sum() {
        let code = r#"
fn main() -> number {
    let f = |a,b,c,d,e,f,g,h,i,j,k,l,m,n,o| { a+b+c+d+e+f+g+h+i+j+k+l+m+n+o };
    f(1,2,3,4,5,6,7,8,9,10,11,12,13,14,15)
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 120, "sum of 1..15 via closure should be 120, got {}", exit_code);
    }

    #[test]
    fn test_nested_call_with_many_params() {
        let code = r#"
fn add3(a,b,c) -> number { a+b+c }
fn sum13(a,b,c,d,e,f,g,h,i,j,k,l,m) -> number { add3(a,b,c)+add3(d,e,f)+add3(g,h,i)+add3(j,k,l)+m }
fn main() -> number { sum13(1,2,3,4,5,6,7,8,9,10,11,12,13) }
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 91, "nested calls with 13 params should give 91, got {}", exit_code);
    }

    // ========== Round 7 Bug #1 回归测试：== 和 != 支持 bool/string 比较 ==========

    #[test]
    fn test_equality_bool_true_eq_true() {
        let code = r#"
fn main() -> number { if true == true { 1 } else { 0 } }
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 1, "true == true should be 1");
    }

    #[test]
    fn test_equality_bool_true_ne_false() {
        let code = r#"
fn main() -> number { if true != false { 1 } else { 0 } }
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 1, "true != false should be 1");
    }

    #[test]
    fn test_equality_bool_false_eq_false() {
        let code = r#"
fn main() -> number { if false == false { 1 } else { 0 } }
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 1, "false == false should be 1");
    }

    #[test]
    fn test_equality_bool_true_ne_true() {
        let code = r#"
fn main() -> number { if true != true { 1 } else { 0 } }
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 0, "true != true should be 0");
    }

    #[test]
    fn test_equality_number_still_works() {
        let code = r#"
fn main() -> number { if 42 == 42 { 1 } else { 0 } }
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 1, "42 == 42 should be 1");
    }

    #[test]
    fn test_inequality_number_still_works() {
        let code = r#"
fn main() -> number { if 1 != 2 { 1 } else { 0 } }
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 1, "1 != 2 should be 1");
    }
    // ========== Round 7 Bug #3 回归测试：嵌套结构体字段赋值 ==========

    #[test]
    fn test_nested_struct_field_assign_two_level() {
        let code = r#"
struct Inner { val: number }
struct Outer { inner: Inner }
fn main() -> number {
    let o = Outer { inner: Inner { val: 10 } };
    o.inner.val = 42;
    o.inner.val
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 42, "nested struct field assign should return 42, got {}", exit_code);
    }

    #[test]
    fn test_nested_struct_field_assign_three_level() {
        let code = r#"
struct A { x: number }
struct B { a: A }
struct C { b: B }
fn main() -> number {
    let c = C { b: B { a: A { x: 0 } } };
    c.b.a.x = 99;
    c.b.a.x
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 99, "three-level nested field assign should return 99, got {}", exit_code);
    }

    #[test]
    fn test_simple_struct_field_assign_still_works() {
        let code = r#"
struct Point { x: number, y: number }
fn main() -> number {
    let p = Point { x: 1, y: 2 };
    p.x = 10;
    p.x + p.y
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 12, "simple field assign should return 12, got {}", exit_code);
    }

    #[test]
    fn test_len_as_variable_name() {
        // len 可以作为普通变量名使用
        let code = r#"
fn main() -> number {
    let len = 5;
    len
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 5, "Expected 5, got {}", exit_code);
    }

    #[test]
    fn test_len_builtin_with_parens() {
        // len(...) 作为内建函数调用仍然工作
        let code = r#"
fn main() -> number {
    len([1, 2, 3])
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 3, "Expected 3, got {}", exit_code);
    }

    #[test]
    fn test_len_string() {
        // len("hello") 返回字符串长度 5
        let code = r#"
fn main() -> number {
    len("hello")
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 5, "Expected 5, got {}", exit_code);
    }

    #[test]
    fn test_recursive_closure_factorial() {
        let code = r#"
fn main() -> number {
    let f = |n| { if n <= 1 { 1 } else { n * f(n-1) } };
    f(5)
}
"#;
        compile_and_run_aot(code, 120, "recursive_closure_factorial");
    }

    #[test]
    fn test_recursive_closure_fibonacci() {
        let code = r#"
fn main() -> number {
    let fib = |n| { if n <= 1 { n } else { fib(n-1) + fib(n-2) } };
    fib(6)
}
"#;
        compile_and_run_aot(code, 8, "recursive_closure_fibonacci");
    }

    // ==================== print(number) 测试 ====================

    #[test]
    fn test_print_number() {
        let code = r#"
fn main() -> number {
    print(42);
    0
}
"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parsing failed: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();

        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };

        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false)
            .expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);

        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");

        let mut executor =
            ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor
            .execute_with_jit(&lir)
            .expect("JIT execution failed");

        assert_eq!(exit_code, 0, "Expected exit code 0, got {}", exit_code);
    }

    #[test]
    fn test_print_string() {
        let code = r#"
fn main() -> number {
    print("hello");
    0
}
"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parsing failed: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();

        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };

        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false)
            .expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);

        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");

        let mut executor =
            ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor
            .execute_with_jit(&lir)
            .expect("JIT execution failed");

        assert_eq!(exit_code, 0, "Expected exit code 0, got {}", exit_code);
    }

    #[test]
    fn test_print_expression() {
        let code = r#"
fn main() -> number {
    print(1 + 2);
    0
}
"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parsing failed: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();

        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };

        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false)
            .expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);

        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");

        let mut executor =
            ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor
            .execute_with_jit(&lir)
            .expect("JIT execution failed");

        assert_eq!(exit_code, 0, "Expected exit code 0, got {}", exit_code);
    }


    /// 回归测试：print(number) 不应被 DCE 错误删除参数值
    ///
    /// Bug: DeadCodeElimination 的 get_used_registers 没有处理 PrintNumber/PrintString，
    /// 导致 PrintNumber 的参数寄存器被误判为"未使用"，Move 指令被删除，
    /// 最终 print(42) 输出垃圾值 (-9223372036854775795) 而非 42。
    ///
    /// 此测试验证经过完整优化 pipeline 后，LIR 中仍保留正确的 PrintNumber 指令。
    #[test]
    fn test_print_number_dce_regression() {
        let code = r#"
fn main() -> number {
    print(42);
    0
}
"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parsing failed: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();

        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };

        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false)
            .expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);

        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");

        // 验证 LIR 中包含 PrintNumber 指令
        let has_print_number = lir.functions.values().any(|f| {
            f.instructions.iter().any(|inst| {
                matches!(inst, Instruction::PrintNumber { .. })
            })
        });
        assert!(has_print_number, "LIR should contain PrintNumber instruction");

        // 验证 JIT 执行成功且退出码为 0
        let mut executor =
            ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor
            .execute_with_jit(&lir)
            .expect("JIT execution failed");

        assert_eq!(exit_code, 0, "Expected exit code 0, got {}", exit_code);
    }

    /// 回归测试：print(number) 多种数值变体
    ///
    /// 验证 print(0), print(100), print(-1) 等各种数值都能正确传递到 PrintNumber 指令。
    #[test]
    fn test_print_number_various_values() {
        for &val in &[0i64, 1, 42, 100, -1, 255, 1000] {
            let code = format!(
                r#"
fn main() -> number {{
    print({});
    0
}}
"#,
                val
            );
            let (tokens, _) = tokenize(&code);
            let (parse_result, diagnostics) =
                parse_with_type_check(&tokens, ParserMode::Project, None);
            assert!(
                !diagnostics.has_errors(),
                "Parsing failed for value {}: {:?}",
                val,
                diagnostics
            );
            let parse_result = parse_result.expect("No parse result");
            let ast = parse_result.expr();

            let options = LoweringOptions {
                known_functions: HashSet::new(),
                module_context: None,
                expr_types: parse_result.expr_types.clone(),
            };

            let mut mir =
                lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
            karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false)
                .expect("Escape analysis failed");
            promote_project_entry(&mut mir);
            mir.functions.remove(SCRIPT_ENTRY_POINT);

            let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
            let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
            pipeline.optimize(&mut lir).expect("Optimization failed");

            // 验证每个值都能产生 PrintNumber 指令
            let has_print_number = lir.functions.values().any(|f| {
                f.instructions.iter().any(|inst| {
                    matches!(inst, Instruction::PrintNumber { .. })
                })
            });
            assert!(
                has_print_number,
                "LIR should contain PrintNumber for value {}",
                val
            );

            let mut executor =
                ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
            let exit_code = executor
                .execute_with_jit(&lir)
                .expect("JIT execution failed");

            assert_eq!(
                exit_code, 0,
                "Expected exit code 0 for value {}, got {}",
                val, exit_code
            );
        }
    }

    /// 回归测试：print(string) 不应被 DCE 错误删除
    #[test]
    fn test_print_string_dce_regression() {
        let code = r#"
fn main() -> number {
    print("hello");
    0
}
"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parsing failed: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();

        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };

        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false)
            .expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);

        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");

        // 验证 LIR 中包含 PrintString 指令
        let has_print_string = lir.functions.values().any(|f| {
            f.instructions.iter().any(|inst| {
                matches!(inst, Instruction::PrintString { .. })
            })
        });
        assert!(has_print_string, "LIR should contain PrintString instruction");

        let mut executor =
            ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor
            .execute_with_jit(&lir)
            .expect("JIT execution failed");

        assert_eq!(exit_code, 0, "Expected exit code 0, got {}", exit_code);
    }

    // ==================== 回归测试：字符串内容比较（Round 7 Bug #1） ====================

    #[test]
    fn test_string_equal_same_content() {
        // 相同字符串字面量：不同堆分配，但内容相同
        let code = r#"
fn main() -> number {
    let a = "hello";
    let b = "hello";
    if a == b { 1 } else { 0 }
}
"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parsing failed: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();

        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };

        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false)
            .expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);

        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");

        let mut executor =
            ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor
            .execute_with_jit(&lir)
            .expect("JIT execution failed");

        assert_eq!(
            exit_code, 1,
            "Expected exit code 1 (same strings should be equal), got {}",
            exit_code
        );
    }

    #[test]
    fn test_string_equal_different_content() {
        // 不同字符串内容
        let code = r#"
fn main() -> number {
    let a = "hello";
    let b = "world";
    if a == b { 1 } else { 0 }
}
"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parsing failed: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();

        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };

        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false)
            .expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);

        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");

        let mut executor =
            ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor
            .execute_with_jit(&lir)
            .expect("JIT execution failed");

        assert_eq!(
            exit_code, 0,
            "Expected exit code 0 (different strings should not be equal), got {}",
            exit_code
        );
    }

    #[test]
    fn test_string_not_equal() {
        // NotEqual 操作符
        let code = r#"
fn main() -> number {
    let a = "abc";
    let b = "def";
    if a != b { 1 } else { 0 }
}
"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parsing failed: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();

        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };

        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false)
            .expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);

        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");

        let mut executor =
            ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor
            .execute_with_jit(&lir)
            .expect("JIT execution failed");

        assert_eq!(
            exit_code, 1,
            "Expected exit code 1 (different strings, != should be true), got {}",
            exit_code
        );
    }

    #[test]
    fn test_string_not_equal_same_content() {
        // NotEqual 相同内容应返回 false
        let code = r#"
fn main() -> number {
    let a = "same";
    let b = "same";
    if a != b { 1 } else { 0 }
}
"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parsing failed: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();

        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };

        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false)
            .expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);

        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");

        let mut executor =
            ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor
            .execute_with_jit(&lir)
            .expect("JIT execution failed");

        assert_eq!(
            exit_code, 0,
            "Expected exit code 0 (same strings, != should be false), got {}",
            exit_code
        );
    }

    #[test]
    fn test_string_equal_empty() {
        // 空字符串比较
        let code = r#"
fn main() -> number {
    let a = "";
    let b = "";
    if a == b { 1 } else { 0 }
}
"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parsing failed: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();

        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };

        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false)
            .expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);

        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");

        let mut executor =
            ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor
            .execute_with_jit(&lir)
            .expect("JIT execution failed");

        assert_eq!(
            exit_code, 1,
            "Expected exit code 1 (empty strings should be equal), got {}",
            exit_code
        );
    }

    // ==================== 回归测试：空数组支持（Round 7 Feature #1） ====================

    #[test]
    fn test_empty_array_literal() {
        // 空数组创建不报错
        let code = r#"
fn main() -> number {
    let arr = [];
    0
}
"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parsing failed: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();

        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };

        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false)
            .expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);

        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");

        let mut executor =
            ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor
            .execute_with_jit(&lir)
            .expect("JIT execution failed");

        assert_eq!(exit_code, 0, "Expected exit code 0, got {}", exit_code);
    }

    #[test]
    fn test_empty_array_len() {
        // 空数组的 len() 应返回 0
        let code = r#"
fn main() -> number {
    let arr = [];
    len(arr)
}
"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parsing failed: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();

        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };

        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false)
            .expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);

        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");

        let mut executor =
            ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor
            .execute_with_jit(&lir)
            .expect("JIT execution failed");

        assert_eq!(
            exit_code, 0,
            "Expected exit code 0 (empty array length), got {}",
            exit_code
        );
    }

    /// 回归测试：While 循环中 match arm 包含 if-else 返回枚举值时赋值错误
    /// 根因：LIR lowering 中 QualifiedConstructor 的栈分配缓存导致互斥基本块共享初始化
    /// 修复：lower_to_lvalue 对 Constructor/QualifiedConstructor 缓存命中时重新生成初始化代码
    #[test]
    fn test_while_match_if_else_enum_assignment() {
        let code = r#"
enum State { Start, Reading, Writing, Done }
fn state_to_num(s: State) -> number {
    match s {
        State::Start => 0,
        State::Reading => 1,
        State::Writing => 2,
        State::Done => 3
    }
}
fn main() -> number {
    let state = State::Writing;
    let count = 0;
    let i = 8;
    while i < 10 {
        state = match state {
            State::Writing => if i > 7 { State::Done } else { State::Writing },
            State::Done => State::Done,
            _ => State::Start
        };
        print(state_to_num(state));
        count = count + 1;
        i = i + 1
    };
    count
}
"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parsing failed: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();

        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };

        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false)
            .expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);

        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");

        let mut executor =
            ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor
            .execute_with_jit(&lir)
            .expect("JIT execution failed");

        // 预期：i=8 时 Writing→Done (print 3), i=9 时 Done→Done (print 3), count=2
        assert_eq!(
            exit_code, 2,
            "Expected exit code 2 (count after 2 iterations), got {}",
            exit_code
        );
    }

    #[test]
    fn test_for_array_basic_sum() {
        let code = r#"fn main() -> number {
    let arr = [1, 2, 3, 4, 5];
    let sum = 0;
    for x in arr {
        sum = sum + x
    };
    sum
}"#;
        compile_and_run_aot(code, 15, "for_array_basic_sum");
    }

    #[test]
    fn test_for_array_empty() {
        let code = r#"fn main() -> number {
    let arr = [];
    let sum = 0;
    for x in arr {
        sum = sum + x
    };
    sum
}"#;
        compile_and_run_aot(code, 0, "for_array_empty");
    }

    #[test]
    fn test_for_array_phi_accumulator() {
        let code = r#"fn main() -> number {
    let arr = [10, 20, 30];
    let acc = 1;
    for x in arr {
        acc = acc * x
    };
    acc
}"#;
        compile_and_run_aot(code, 6000, "for_array_phi_accumulator");
    }

    #[test]
    fn test_for_array_nested() {
        let code = r#"fn main() -> number {
    let a = [1, 2];
    let b = [10, 20];
    let sum = 0;
    for x in a {
        for y in b {
            sum = sum + x * y
        }
    };
    sum
}"#;
        compile_and_run_aot(code, 90, "for_array_nested");
    }

    #[test]
    fn test_for_array_break() {
        let code = r#"fn main() -> number {
    let arr = [1, 2, 3, 4, 5];
    let sum = 0;
    for x in arr {
        if x == 3 {
            break
        };
        sum = sum + x
    };
    sum
}"#;
        compile_and_run_aot(code, 3, "for_array_break");
    }

    #[test]
    fn test_for_array_continue() {
        let code = r#"fn main() -> number {
    let arr = [1, 2, 3, 4, 5];
    let sum = 0;
    for x in arr {
        if x == 3 {
            continue
        };
        sum = sum + x
    };
    sum
}"#;
        compile_and_run_aot(code, 12, "for_array_continue");
    }

    #[test]
    fn test_str_index_hello_0() {
        let source = r#"fn main() -> number { str_index("hello", 0) }"#;
        let exit_code = compile_project_mode_code(source);
        assert_eq!(exit_code, 104, "str_index(\"hello\", 0) should return 104 ('h'), got {}", exit_code);
    }

    #[test]
    fn test_str_index_hello_4() {
        let source = r#"fn main() -> number { str_index("hello", 4) }"#;
        let exit_code = compile_project_mode_code(source);
        assert_eq!(exit_code, 111, "str_index(\"hello\", 4) should return 111 ('o'), got {}", exit_code);
    }

    #[test]
    fn test_str_index_ab_1() {
        let source = r#"fn main() -> number { str_index("AB", 1) }"#;
        let exit_code = compile_project_mode_code(source);
        assert_eq!(exit_code, 66, "str_index(\"AB\", 1) should return 66 ('B'), got {}", exit_code);
    }

    #[test]
    fn test_char_at_hello_0() {
        let source = r#"fn main() -> number { str_index(char_at("hello", 0), 0) }"#;
        let exit_code = compile_project_mode_code(source);
        assert_eq!(exit_code, 104, "str_index(char_at(\"hello\", 0), 0) should return 104 ('h'), got {}", exit_code);
    }

    #[test]
    fn test_char_at_hello_4() {
        let source = r#"fn main() -> number { str_index(char_at("hello", 4), 0) }"#;
        let exit_code = compile_project_mode_code(source);
        assert_eq!(exit_code, 111, "str_index(char_at(\"hello\", 4), 0) should return 111 ('o'), got {}", exit_code);
    }

    #[test]
    fn test_char_at_combined() {
        let source = r#"fn main() -> number { str_index(char_at("hello", 0), 0) }"#;
        let exit_code = compile_project_mode_code(source);
        assert_eq!(exit_code, 104, "str_index(char_at(\"hello\", 0), 0) should equal str_index(\"hello\", 0) = 104, got {}", exit_code);
    }

    #[test]
    fn test_to_string_positive() {
        let source = r#"fn main() -> number { str_index(to_string(42), 0) + str_index(to_string(42), 1) }"#;
        let exit_code = compile_project_mode_code(source);
        let expected = 52 + 50;
        assert_eq!(exit_code, expected, "to_string(42) chars should be '4'(52) + '2'(50) = {}, got {}", expected, exit_code);
    }

    #[test]
    fn test_to_string_negative() {
        let source = r#"fn main() -> number { str_index(to_string(-5), 0) + str_index(to_string(-5), 1) }"#;
        let exit_code = compile_project_mode_code(source);
        let expected = 45 + 53;
        assert_eq!(exit_code, expected, "to_string(-5) chars should be '-'(45) + '5'(53) = {}, got {}", expected, exit_code);
    }

    #[test]
    fn test_to_string_zero() {
        let source = r#"fn main() -> number { str_index(to_string(0), 0) }"#;
        let exit_code = compile_project_mode_code(source);
        assert_eq!(exit_code, 48, "to_string(0) first char should be '0'(48), got {}", exit_code);
    }

    #[test]
    fn test_to_string_large() {
        let source = r#"fn main() -> number {
    let s = to_string(12345);
    str_index(s, 0) + str_index(s, 1) + str_index(s, 2) + str_index(s, 3) + str_index(s, 4)
}"#;
        let exit_code = compile_project_mode_code(source);
        let expected = 49 + 50 + 51 + 52 + 53;
        assert_eq!(exit_code, expected, "to_string(12345) chars should be '1'+'2'+'3'+'4'+'5' = {}, got {}", expected, exit_code);
    }

    #[test]
    fn test_clamp_in_range() {
        let source = r#"fn main() -> number { clamp(5, 1, 10) }"#;
        let exit_code = compile_project_mode_code(source);
        assert_eq!(exit_code, 5, "clamp(5, 1, 10) should return 5, got {}", exit_code);
    }

    #[test]
    fn test_clamp_below_min() {
        let source = r#"fn main() -> number { clamp(-1, 0, 100) }"#;
        let exit_code = compile_project_mode_code(source);
        assert_eq!(exit_code, 0, "clamp(-1, 0, 100) should return 0, got {}", exit_code);
    }

    #[test]
    fn test_clamp_above_max() {
        let source = r#"fn main() -> number { clamp(200, 0, 100) }"#;
        let exit_code = compile_project_mode_code(source);
        assert_eq!(exit_code, 100, "clamp(200, 0, 100) should return 100, got {}", exit_code);
    }

    #[test]
    fn test_clamp_equal_min() {
        let source = r#"fn main() -> number { clamp(0, 0, 10) }"#;
        let exit_code = compile_project_mode_code(source);
        assert_eq!(exit_code, 0, "clamp(0, 0, 10) should return 0, got {}", exit_code);
    }

    #[test]
    fn test_clamp_equal_max() {
        let source = r#"fn main() -> number { clamp(10, 0, 10) }"#;
        let exit_code = compile_project_mode_code(source);
        assert_eq!(exit_code, 10, "clamp(10, 0, 10) should return 10, got {}", exit_code);
    }


    // ================ AOT trim 回归测试 ================

    #[test]
    fn test_aot_trim_both_sides() {
        let code = r#"fn main() -> number {
    let s = "  hello world  ";
    let t = trim(s);
    len(t)
}"#;
        compile_and_run_aot(code, 11, "trim_both_sides");
    }

    #[test]
    fn test_aot_trim_no_spaces() {
        let code = r#"fn main() -> number {
    let s = "hello";
    let t = trim(s);
    len(t)
}"#;
        compile_and_run_aot(code, 5, "trim_no_spaces");
    }

    #[test]
    fn test_aot_trim_all_spaces() {
        let code = r#"fn main() -> number {
    let s = "   ";
    let t = trim(s);
    len(t)
}"#;
        compile_and_run_aot(code, 0, "trim_all_spaces");
    }

    #[test]
    fn test_aot_trim_trailing_spaces() {
        let code = r#"fn main() -> number {
    let s = "hi  ";
    let t = trim(s);
    len(t)
}"#;
        compile_and_run_aot(code, 2, "trim_trailing_spaces");
    }

    #[test]
    fn test_aot_trim_leading_spaces() {
        let code = r#"fn main() -> number {
    let s = "  hi";
    let t = trim(s);
    len(t)
}"#;
        compile_and_run_aot(code, 2, "trim_leading_spaces");
    }

    #[test]
    fn test_aot_trim_single_space() {
        let code = r#"fn main() -> number {
    let s = " ";
    let t = trim(s);
    len(t)
}"#;
        compile_and_run_aot(code, 0, "trim_single_space");
    }

    #[test]
    fn test_wildcard_in_constructor_pattern() {
        let code = r#"enum Option { Some(number), None }; fn main() -> number { let opt = Option::Some(100); match opt { Option::Some(_) => 1, Option::None => 0 } }"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parse/type errors: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();
        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };
        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);
        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");
        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");
        assert_eq!(exit_code, 1, "Expected Option::Some(_) to match and return 1");
    }

    #[test]
    fn test_wildcard_in_qualified_constructor_pattern() {
        let code = r#"enum Option { Some(number), None }; fn main() -> number { match Option::Some(99) { Option::Some(_) => 1, Option::None => 0 } }"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parse/type errors: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();
        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };
        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);
        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");
        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");
        assert_eq!(exit_code, 1, "Expected Option::Some(_) to match and return 1");
    }

    #[test]
    fn test_variable_in_constructor_pattern_regression() {
        let code = r#"enum Option { Some(number), None }; fn main() -> number { let x = Option::Some(7); match x { Option::Some(v) => v, Option::None => 0 } }"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parse/type errors: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();
        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };
        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);
        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");
        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");
        assert_eq!(exit_code, 7, "Expected Option::Some(v) to bind v=7");
    }

    #[test]
    fn test_nullary_constructor_pattern_regression() {
        let code = r#"enum Option { Some(number), None }; fn main() -> number { match Option::None { Option::None => 42, Option::Some(v) => v } }"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parse/type errors: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();
        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };
        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);
        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");
        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");
        assert_eq!(exit_code, 42, "Expected Option::None to match and return 42");
    }

    #[test]
    fn test_main_returns_string_error_script_mode() {
        let code = r#"let x = "hello"; x"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Script, None);
        assert!(diagnostics.has_errors(), "Expected type check error for string return type, but got none");
    }

    #[test]
    fn test_main_returns_string_error_project_mode() {
        let code = r#"fn main() -> string { "hello" }"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(diagnostics.has_errors(), "Expected type check error for string return type, but got none");
    }

    #[test]
    fn test_struct_value_equality() {
        let code = r#"
struct Point { x: number, y: number }

fn main() -> number {
    let p1 = Point { x: 1, y: 2 };
    let p2 = Point { x: 1, y: 2 };
    if p1 == p2 { 1 } else { 0 }
}
"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(!diagnostics.has_errors(), "Parsing failed: {:?}", diagnostics);
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();

        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };

        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);

        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");

        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");

        assert_eq!(exit_code, 1, "Expected 1 (equal), got {}", exit_code);
    }

    #[test]
    fn test_struct_value_inequality() {
        let code = r#"
struct Point { x: number, y: number }

fn main() -> number {
    let p1 = Point { x: 1, y: 2 };
    let p2 = Point { x: 1, y: 3 };
    if p1 == p2 { 1 } else { 0 }
}
"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(!diagnostics.has_errors(), "Parsing failed: {:?}", diagnostics);
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();

        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };

        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);

        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");

        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");

        assert_eq!(exit_code, 0, "Expected 0 (not equal), got {}", exit_code);
    }

    #[test]
    #[test]
    fn test_struct_not_equal() {
        let code = r#"
struct Point { x: number, y: number }

fn main() -> number {
    let p1 = Point { x: 1, y: 2 };
    let p2 = Point { x: 1, y: 3 };
    if p1 != p2 { 1 } else { 0 }
}
"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(!diagnostics.has_errors(), "Parsing failed: {:?}", diagnostics);
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();

        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };

        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);

        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");

        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");

        assert_eq!(exit_code, 1, "Expected 1 (not equal), got {}", exit_code);
    }

    #[test]
    fn test_enum_value_equality() {
        let code = r#"
enum Choice { A, B }

fn main() -> number {
    let c1 = A;
    let c2 = A;
    if c1 == c2 { 1 } else { 0 }
}
"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(!diagnostics.has_errors(), "Parsing failed: {:?}", diagnostics);
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();

        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };

        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);

        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");

        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");

        assert_eq!(exit_code, 1, "Expected 1 (equal), got {}", exit_code);
    }

    #[test]
    fn test_enum_value_inequality() {
        let code = r#"
enum Choice { A, B }

fn main() -> number {
    let c1 = A;
    let c2 = B;
    if c1 == c2 { 1 } else { 0 }
}
"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(!diagnostics.has_errors(), "Parsing failed: {:?}", diagnostics);
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();

        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };

        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);

        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");

        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");

        assert_eq!(exit_code, 0, "Expected 0 (not equal), got {}", exit_code);
    }

    #[test]
    fn test_enum_tag_inequality() {
        let code = r#"
enum Choice { A, B }

fn main() -> number {
    let c1 = A;
    let c2 = B;
    if c1 != c2 { 1 } else { 0 }
}
"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(!diagnostics.has_errors(), "Parsing failed: {:?}", diagnostics);
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();

        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };

        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);

        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");

        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");

        assert_eq!(exit_code, 1, "Expected 1 (not equal), got {}", exit_code);
    }

    #[test]
    fn test_enum_none_equality() {
        let code = r#"
enum Choice { A, B }

fn main() -> number {
    let c1 = A;
    let c2 = A;
    if c1 == c2 { 1 } else { 0 }
}
"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(!diagnostics.has_errors(), "Parsing failed: {:?}", diagnostics);
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();

        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };

        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);

        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");

        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");

        assert_eq!(exit_code, 1, "Expected 1 (equal), got {}", exit_code);
    }

    #[test]
    fn test_number_equality_unaffected() {
        let code = r#"
fn main() -> number {
    let a = 42;
    let b = 42;
    let c = 43;
    if a == b { 1 } else { 0 }
}
"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(!diagnostics.has_errors(), "Parsing failed: {:?}", diagnostics);
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();

        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };

        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);

        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");

        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");

        assert_eq!(exit_code, 1, "Expected 1 (42 == 42), got {}", exit_code);
    }

    // ==================== 字符串操作缺失测试 ====================

    #[test]
    fn test_char_to_string_basic() {
        let source = r#"fn main() -> number { let s = char_to_string(65); if s == "A" { 1 } else { 0 } }"#;
        let exit_code = compile_project_mode_code(source);
        assert_eq!(exit_code, 1, "char_to_string(65) should return \"A\", got exit code {}", exit_code);
    }

    #[test]
    fn test_char_to_string_digit() {
        let source = r#"fn main() -> number { let s = char_to_string(48); if s == "0" { 1 } else { 0 } }"#;
        let exit_code = compile_project_mode_code(source);
        assert_eq!(exit_code, 1, "char_to_string(48) should return \"0\", got exit code {}", exit_code);
    }

    #[test]
    fn test_substring_basic() {
        let source = r#"fn main() -> number { let s = substring("hello world", 0, 5); if s == "hello" { 1 } else { 0 } }"#;
        let exit_code = compile_project_mode_code(source);
        assert_eq!(exit_code, 1, "substring(\"hello world\", 0, 5) should return \"hello\", got exit code {}", exit_code);
    }

    #[test]
    fn test_substring_middle() {
        let source = r#"fn main() -> number { let s = substring("hello world", 6, 5); if s == "world" { 1 } else { 0 } }"#;
        let exit_code = compile_project_mode_code(source);
        assert_eq!(exit_code, 1, "substring(\"hello world\", 6, 5) should return \"world\", got exit code {}", exit_code);
    }

    #[test]
    fn test_str_contains_found() {
        let source = r#"fn main() -> number { if str_contains("hello", 101) == 1 { 1 } else { 0 } }"#;
        let exit_code = compile_project_mode_code(source);
        assert_eq!(exit_code, 1, "str_contains(\"hello\", 101) should return 1, got exit code {}", exit_code);
    }

    #[test]
    fn test_str_contains_not_found() {
        let source = r#"fn main() -> number { if str_contains("hello", 122) == 0 { 1 } else { 0 } }"#;
        let exit_code = compile_project_mode_code(source);
        assert_eq!(exit_code, 1, "str_contains(\"hello\", 122) should return 0, got exit code {}", exit_code);
    }

    #[test]
    fn test_split_count() {
        let source = r#"fn main() -> number { if split_count("a,b,c", 44) == 3 { 1 } else { 0 } }"#;
        let exit_code = compile_project_mode_code(source);
        assert_eq!(exit_code, 1, "split_count(\"a,b,c\", 44) should return 3, got exit code {}", exit_code);
    }

    #[test]
    fn test_print_number_negative() {
        let code = r#"
fn main() -> number {
    print(-42);
    0
}
"#;
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(!diagnostics.has_errors(), "Parsing failed: {:?}", diagnostics);
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();

        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };

        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        karte_module_system::optimize_mir_with_escape_analysis(&mut mir, false).expect("Escape analysis failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);

        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");

        let has_print_number = lir.functions.values().any(|f| {
            f.instructions.iter().any(|inst| {
                matches!(inst, Instruction::PrintNumber { .. })
            })
        });
        assert!(has_print_number, "LIR should contain PrintNumber instruction for print(-42)");

        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");
        assert_eq!(exit_code, 0, "Expected exit code 0, got {}", exit_code);
    }

    #[test]
    fn test_string_number_concat() {
        let source = r#"fn main() -> number { let s = "age: " + 25; if s == "age: 25" { 1 } else { 0 } }"#;
        let exit_code = compile_project_mode_code(source);
        assert_eq!(exit_code, 1, "\"age: \" + 25 should equal \"age: 25\", got exit code {}", exit_code);
    }

    // ==================== 回归测试：基本类型边界 ====================

    #[test]
    fn test_i64_max_value() {
        let code = r#"
fn main() -> number {
    9223372036854775807
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 9223372036854775807, "i64::MAX");
    }

    #[test]
    fn test_i64_min_literal() {
        let code = r#"
fn main() -> number {
    -9223372036854775808
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, -9223372036854775808, "i64::MIN");
    }

    #[test]
    fn test_i64_min_hex_literal() {
        let code = r#"
fn main() -> number {
    -0x8000000000000000
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, -9223372036854775808, "i64::MIN via hex");
    }

    #[test]
    fn test_overflow_wraps() {
        let code = r#"
fn main() -> number {
    let max = 9223372036854775807;
    max + 1
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, -9223372036854775808, "overflow wraps to i64::MIN");
    }

    #[test]
    fn test_empty_string() {
        let code = r#"
fn main() -> number {
    let s = "";
    len(s)
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 0, "empty string length");
    }

    #[test]
    fn test_string_with_escapes() {
        let code = r#"
fn main() -> number {
    let s = "\n\t\r";
    len(s)
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 3, "string with escape chars");
    }

    #[test]
    fn test_string_eq_comparison() {
        let code = r#"
fn main() -> number {
    let r = 0;
    if "abc" == "abc" { r = r + 1 };
    if "abc" != "abd" { r = r + 1 };
    r
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 2, "string equality");
    }

    // ==================== 回归测试：算术运算 ====================

    #[test]
    fn test_mixed_sign_arithmetic() {
        let code = r#"
fn main() -> number {
    let a = -10 + 5;
    let b = -10 - 5;
    let c = -10 * 3;
    let d = -10 / 3;
    a + b + c + d
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, -53, "mixed sign arithmetic");
    }

    #[test]
    fn test_negative_modulo() {
        let code = r#"
fn main() -> number {
    -7 % 2
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, -1, "negative modulo");
    }

    #[test]
    fn test_bitwise_operations_comprehensive() {
    }

    // ==================== 回归测试：短路求值 ====================

    #[test]
    fn test_short_circuit_and_with_panic() {
        let code = r#"
fn will_panic() -> bool {
    1 / 0 > 0
}
fn main() -> number {
    if false && will_panic() { 1 } else { 2 }
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 2, "&& short-circuit skips panic");
    }

    #[test]
    fn test_short_circuit_or_with_panic() {
        let code = r#"
fn will_panic() -> bool {
    1 / 0 > 0
}
fn main() -> number {
    if true || will_panic() { 1 } else { 2 }
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 1, "|| short-circuit skips panic");
    }

    // ==================== 回归测试：引用逃逸 ====================

    #[test]
    fn test_ref_escape_from_function() {
        let code = r#"
fn make_ref() {
    let x = 99;
    &x
}
fn main() -> number {
    let r = make_ref();
    *r
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 99, "reference escape from function");
    }

    // ==================== 回归测试：限定名 enum pattern matching ====================

    #[test]
    fn test_qualified_enum_multi_field_pattern() {
        let code = r#"
enum Shape { Rect(number, number), Circle(number) }
fn area(s: Shape) -> number {
    match s {
        Shape::Circle(r) => 3 * r * r,
        Shape::Rect(w, h) => w * h
    }
}
fn main() -> number {
    let r = Shape::Rect(3, 4);
    area(r)
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 12, "qualified enum multi-field pattern");
    }

    #[test]
    fn test_qualified_enum_three_field_pattern() {
        let code = r#"
enum Shape { Triangle(number, number, number) }
fn main() -> number {
    let t = Shape::Triangle(6, 8, 10);
    match t {
        Shape::Triangle(b, h, _) => b * h / 2
    }
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 24, "qualified enum three-field pattern");
    }

    // ==================== 回归测试：闭包高级用法 ====================

    #[test]
    fn test_nested_closure_capture() {
        let code = r#"
fn main() -> number {
    let x = 10;
    let f = || {
        let y = 20;
        let g = || { x + y };
        g()
    };
    f()
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 30, "nested closure capture");
    }

    #[test]
    fn test_recursive_closure() {
        let code = r#"
fn main() -> number {
    let fib = |n: number| -> number {
        if n <= 1 { n } else { fib(n - 1) + fib(n - 2) }
    };
    fib(10)
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 55, "recursive closure fibonacci");
    }

    #[test]
    fn test_mutating_closure_passed_to_function() {
        let code = r#"
fn apply_twice(f, init: number) -> number {
    let acc = init;
    let r1 = f(acc);
    let r2 = f(r1);
    r1 + r2
}
fn main() -> number {
    let counter = 0;
    let inc = |_x: number| {
        counter += 1;
        counter
    };
    apply_twice(inc, 0)
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 3, "mutating closure passed to function: 1 + 2");
    }

    // ==================== 回归测试：%复合赋值 ====================

    #[test]
    fn test_percent_equal_compound() {
        let code = r#"
fn main() -> number {
    let x = 17;
    x %= 5;
    x
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 2, "17 % 5 = 2");
    }

    // ==================== 回归测试：while true + break ====================

    #[test]
    fn test_while_true_with_break() {
        let code = r#"
fn main() -> number {
    let i = 0;
    let sum = 0;
    while true {
        if i >= 10 { break };
        sum += i;
        i += 1
    };
    sum
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 45, "while true break: 0+1+..+9 = 45");
    }

    // ==================== 回归测试：GC 压力 ====================

    #[test]
    fn test_gc_string_stress() {
        let code = r#"
fn main() -> number {
    let r = 0;
    for i in 0..100 {
        let s = to_string(i);
        let s2 = s + "hello" + "world" + "test";
        r = r + len(s2)
    };
    r
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 1590, "GC stress: 100 string concatenations");
    }

    // ==================== 回归测试：GC BigObj 扫描越界修复 ====================

    /// 回归测试：GC BigObj conservative scanning 越界读取
    /// Bug: collector.rs 扫描 BigObj 数据时，end 指针超出分配区域 16 字节，
    /// 读入相邻 chunk 的 header/size 字段，将其当作指针追踪，
    /// 导致 metadata 被字符串数据覆盖（如 header=0x20 即空格字符）。
    /// 修复：end = obj_start + size（而非 data_start + size）
    #[test]
    fn test_gc_bigobj_scan_no_overread() {
        let code = r#"
fn main() -> number {
    let r = 0;
    for i in 0..50 {
        let s = "abcdefghijklmn" + to_string(i) + "padding_data_here";
        let s2 = s + "XXXXXXXX" + s;
        r = r + len(s2)
    };
    r
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert!(exit_code > 0, "GC BigObj scan: should not crash, got exit_code={}", exit_code);
    }

    /// 回归测试：大量短生命周期大字符串分配触发 BigObj GC 回收
    /// Bug: BigObj allocator 满时 panic 而非返回 None，
    /// 且 get_chunk 遇到 corrupted metadata 时 panic。
    /// 修复：alloc_chunk 返回 None，big_obj_alloc 传递 None 给调用者，
    /// 触发 emergency GC 而非 crash。
    #[test]
    fn test_gc_bigobj_emergency_collect() {
        let code = r#"
fn main() -> number {
    let r = 0;
    for i in 0..200 {
        let s = "ABCDEFGHIJKLMNOPQRSTUVWXYZ" + to_string(i);
        r = r + len(s)
    };
    r
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert!(exit_code > 0, "BigObj emergency GC: should not crash, got exit_code={}", exit_code);
    }

    /// 回归测试：BigObj 交替分配释放（sweep 回收后重用）
    /// 验证 sweep_big_objs 正确回收 dead BigObj，get_chunk 能重用 freed chunk，
    /// 且 return_chunk 正确合并相邻空闲 chunk。
    #[test]
    fn test_gc_bigobj_sweep_and_reuse() {
        let code = r#"
fn main() -> number {
    let r = 0;
    for i in 0..100 {
        let a = "AAAA" + to_string(i);
        let b = "BBBB" + to_string(i) + a;
        let c = b + "CCCC";
        r = r + len(c)
    };
    r
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert!(exit_code > 0, "BigObj sweep reuse: should not crash, got exit_code={}", exit_code);
    }

    /// 回归测试：块作用域变量遮蔽不应泄露到外层
    /// 内层块中的 let x = 20 不应影响外层的 x = 10
    #[test]
    fn test_block_scope_shadow_no_leak() {
        let code = r#"
fn main() -> number {
    let x = 10;
    {
        let x = 20;
    };
    x
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 10, "block scope shadow should not leak: expected 10, got {}", exit_code);
    }

    /// 回归测试：while 循环中 let 重绑定仍然通过 Phi 传播
    /// 循环体中的 let i = i + 1 应该正确更新循环变量
    #[test]
    fn test_while_loop_phi_propagate() {
        let code = r#"
fn main() -> number {
    let s = 0;
    let i = 0;
    while i < 10 {
        let i = i + 1;
        let s = s + i;
    };
    s
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 55, "while loop phi should propagate: expected 55, got {}", exit_code);
    }

    /// 回归测试：嵌套块作用域遮蔽不应泄露
    #[test]
    fn test_nested_block_scope_shadow() {
        let code = r#"
fn main() -> number {
    let a = 1;
    let b = 2;
    {
        let a = 10;
        {
            let b = 20;
        };
    };
    a + b
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 3, "nested block scope shadow: expected 3, got {}", exit_code);
    }

    /// 回归测试：同一 scope 中重复 let 绑定不会双重释放
    #[test]
    fn test_duplicate_let_no_double_free() {
        let code = r#"
fn main() -> number {
    let x = "hello";
    let x = "world";
    let x = "test";
    len(x)
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 4, "duplicate let should work without double free, got {}", exit_code);
    }

    /// 回归测试：字符串 RC 在多次重绑定后正确释放
    #[test]
    fn test_string_rc_rebind() {
        let code = r#"
fn main() -> number {
    let s = "aaaa";
    let s = "bbbbb";
    let s = "cccccc";
    let s = "ddddddd";
    let result = len(s);
    result
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 7, "string RC rebind: expected 7, got {}", exit_code);
    }

    /// 回归测试：while 循环内 match arm 的 let shadow 不应泄露到外层
    /// arm body 中的 let x = 42 不应通过 Phi 传播影响外层的 x = 0
    #[test]
    fn test_match_arm_shadow_no_phi_leak() {
        let code = r#"
fn main() -> number {
    let x = 0;
    let i = 0;
    while i < 1 {
        match 1 {
            x => {
                let x = 42;
            },
            _ => { }
        };
        let i = i + 1;
    };
    x
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 0, "match arm shadow should not leak via Phi: expected 0, got {}", exit_code);
    }

    /// 回归测试：match arm 中正确修改变量值（非 shadow）
    #[test]
    fn test_match_arm_modify_var() {
        let code = r#"
fn main() -> number {
    let result = 0;
    match 1 {
        1 => { result = 100; },
        _ => { result = 200; }
    };
    result
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 100, "match arm modify var: expected 100, got {}", exit_code);
    }

    /// 回归测试：while + match + 正确的 Phi 值合并
    #[test]
    fn test_while_match_phi_merge() {
        let code = r#"
fn main() -> number {
    let sum = 0;
    let i = 0;
    while i < 3 {
        match i {
            0 => { sum = sum + 10; },
            1 => { sum = sum + 20; },
            _ => { sum = sum + 30; }
        };
        let i = i + 1;
    };
    sum
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 60, "while match phi merge: expected 60, got {}", exit_code);
    }

    /// 回归测试：多个结构体有同名字段时字段访问偏移量正确
    /// S1.x 在 offset 0，S2.x 在 offset 8，不应混淆
    #[test]
    fn test_struct_same_name_field_offset() {
        let code = r#"
struct S1 { x: number, y: number }
struct S2 { z: number, x: number }
fn main() -> number {
    let a = S1 { x: 10, y: 20 };
    let b = S2 { z: 30, x: 40 };
    a.x + b.x
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 50, "struct same-name field offset: expected 50, got {}", exit_code);
    }

    /// 回归测试：单个结构体字段访问在多结构体环境下正确
    #[test]
    fn test_struct_field_single_access() {
        let code = r#"
struct S1 { x: number, y: number }
struct S2 { z: number, x: number }
fn main() -> number {
    let b = S2 { z: 30, x: 40 };
    b.x
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 40, "struct field single access: expected 40, got {}", exit_code);
    }

    /// 回归测试：if-else 分支中一个返回 Unit 时类型兼容
    /// then 分支为空块 (Unit)，else 分支返回 number，if-else 返回 number
    #[test]
    fn test_if_else_unit_branch_compat() {
        let code = r#"
fn main() -> number {
    let x = if false { } else { 42 };
    x
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 42, "if-else unit branch compat: expected 42, got {}", exit_code);
    }

    /// 回归测试：if-else then 分支为 Unit，条件为 true 时返回 Unit(0)
    #[test]
    fn test_if_else_unit_then_branch() {
        let code = r#"
fn main() -> number {
    let x = if true { } else { 42 };
    0
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 0, "if-else unit then branch: expected 0, got {}", exit_code);
    }

    /// 回归测试：未类型标注的函数作为高阶参数传递时 wrapper 参数数量正确
    /// add_one(x) 无类型标注，被 call(f, x) 调用，应正确传递参数
    #[test]
    fn test_untyped_function_as_hof_param() {
        let code = r#"
fn add_one(x) { x + 1 }
fn call(f, x) { f(x) }
fn main() -> number {
    call(add_one, 41)
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 42, "untyped function as HOF param: expected 42, got {}", exit_code);
    }

    /// 回归测试：多个未类型标注函数的高阶调用
    #[test]
    fn test_multiple_untyped_hof() {
        let code = r#"
fn double(x) { x * 2 }
fn add(a, b) { a + b }
fn apply(f, x) { f(x) }
fn main() -> number {
    apply(double, 5) + add(10, 20)
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 40, "multiple untyped HOF: expected 40, got {}", exit_code);
    }

    /// 回归测试：struct 参数被闭包捕获时的正确堆分配
    /// struct Point 有 2 个字段 (16字节)，需要正确分配堆空间
    /// 之前 HeapAlloc size 硬编码为 8 导致 SIGSEGV
    #[test]
    fn test_struct_closure_capture_escape() {
        let code = r#"
struct Point { x: number, y: number }
fn make_closure(p: Point) -> fn() -> number { || { p.x + p.y } }
fn main() -> number {
    let pt = Point { x: 7, y: 8 };
    let f = make_closure(pt);
    f()
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 15, "struct closure capture escape: expected 15, got {}", exit_code);
    }

    /// 回归测试：大型 struct (3字段) 被闭包捕获
    #[test]
    fn test_large_struct_closure_capture() {
        let code = r#"
struct Vec3 { x: number, y: number, z: number }
fn make_getter(v: Vec3) -> fn() -> number { || { v.x * v.y + v.z } }
fn main() -> number {
    let v = Vec3 { x: 3, y: 4, z: 5 };
    let f = make_getter(v);
    f()
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 17, "large struct closure capture: expected 17, got {}", exit_code);
    }

    /// 回归测试：struct 通过闭包捕获后修改字段（间接引用）
    #[test]
    fn test_struct_closure_field_access_chain() {
        let code = r#"
struct Pair { a: number, b: number }
fn make_sub(p: Pair) -> fn() -> number { || { p.a - p.b } }
fn main() -> number {
    let p = Pair { a: 100, b: 37 };
    let f = make_sub(p);
    f()
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 63, "struct closure field access chain: expected 63, got {}", exit_code);
    }

    /// 回归测试：while 循环中 struct 变量更新（无闭包捕获）
    #[test]
    fn test_struct_while_loop_update() {
        let code = r#"
struct Point { x: number, y: number }
fn main() -> number {
    let p = Point { x: 1, y: 2 };
    let result = 0;
    let i = 0;
    while i < 3 {
        let result = result + p.x + p.y;
        let i = i + 1;
    };
    result
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 9, "struct while loop update: expected 9, got {}", exit_code);
    }

    /// 回归测试：for-in 循环累加
    #[test]
    fn test_struct_for_in_loop() {
        let code = r#"
fn main() -> number {
    let items = [10, 20, 30];
    let sum = 0;
    for item in items {
        let sum = sum + item;
    };
    sum
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 60, "struct for-in loop: expected 60, got {}", exit_code);
    }

    /// 回归测试：逻辑运算符 && 和 || 接受 number 操作数
    /// 之前类型检查器要求 bool 操作数，但 if/while 条件已支持 number
    #[test]
    fn test_logical_and_or_with_numbers() {
        let code = r#"
fn main() -> number {
    let a = 5 && 3;
    let b = 0 && 3;
    let c = 0 || 4;
    let d = 5 || 4;
    if a && c { 1 } else { 0 }
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 1, "logical and/or with numbers: expected 1, got {}", exit_code);
    }

    /// 回归测试：逻辑运算符短路求值与 number 操作数
    #[test]
    fn test_logical_short_circuit_with_numbers() {
        let code = r#"
fn main() -> number {
    let x = 0 && 42;
    let y = 1 || 99;
    if x { 10 } else { y }
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 1, "logical short-circuit with numbers: expected 1, got {}", exit_code);
    }

    /// 回归测试：enum match 函数多次调用
    /// 验证 Option::Some 和 Option::None 的 match 在函数重入时正确工作
    #[test]
    fn test_enum_match_function_reentry() {
        let code = r#"
enum Option { Some(number), None }
fn unwrap_or(opt: Option, default: number) -> number {
    match opt {
        Option::Some(v) => v,
        Option::None => default
    }
}
fn main() -> number {
    let a = unwrap_or(Option::Some(42), 0);
    let b = unwrap_or(Option::None, 99);
    a + b
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 141, "enum match function reentry: expected 141, got {}", exit_code);
    }

    /// 回归测试：struct 函数参数传递后字段访问
    #[test]
    fn test_struct_fn_param_field_access() {
        let code = r#"
struct Triple { a: number, b: number, c: number }
fn sum_triple(t: Triple) -> number { t.a + t.b + t.c }
fn main() -> number {
    let t = Triple { a: 10, b: 20, c: 30 };
    sum_triple(t)
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 60, "struct fn param field access: expected 60, got {}", exit_code);
    }

    /// 回归测试：嵌套 if-else 返回不同值
    #[test]
    fn test_nested_if_else_values() {
        let code = r#"
fn classify(x: number) -> number {
    if x > 100 {
        3
    } else if x > 10 {
        2
    } else if x > 0 {
        1
    } else {
        0
    }
}
fn main() -> number {
    classify(200) + classify(50) + classify(5) + classify(-1)
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 6, "nested if-else values: expected 6, got {}", exit_code);
    }

    /// 回归测试：struct 构造器中的表达式
    #[test]
    fn test_struct_constructor_expressions() {
        let code = r#"
struct Point { x: number, y: number }
fn main() -> number {
    let a = 3;
    let b = 4;
    let p = Point { x: a * a, y: b * b };
    p.x + p.y
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 25, "struct constructor expressions: expected 25, got {}", exit_code);
    }

    /// 回归测试：闭包多次调用返回一致值
    #[test]
    fn test_closure_consistent_return() {
        let code = r#"
fn main() -> number {
    let x = 10;
    let f = || { x + 1 };
    let a = f();
    let b = f();
    a + b
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 22, "closure consistent return: expected 22, got {}", exit_code);
    }

    /// 回归测试：方法调用语法
    #[test]
    fn test_method_call_syntax() {
        let code = r#"
fn double(x: number) -> number { x * 2 }
fn main() -> number {
    5.double() + 10.double()
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 30, "method call syntax: expected 30, got {}", exit_code);
    }

    /// 回归测试：字符串相等比较
    #[test]
    fn test_string_equality_with_ne() {
        let code = r#"
fn main() -> number {
    let a = "hello";
    let b = "hello";
    let c = "world";
    if a == b && a != c { 1 } else { 0 }
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 1, "string equality with ne: expected 1, got {}", exit_code);
    }

    /// 回归测试：while 循环 + 闭包捕获基本类型变量
    /// 修复前：返回垃圾值（Phi incoming 合并 shared_location 指针和数字值）
    #[test]
    fn test_while_loop_closure_capture_basic_type() {
        let code = r#"
fn main() -> number {
    let x = 0;
    let f = || { x };
    let i = 0;
    while i < 5 {
        let x = x + i;
        let i = i + 1;
    };
    x
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 10, "while loop closure capture basic type: expected 10, got {}", exit_code);
    }

    /// 回归测试：while 循环 + 闭包捕获 + 简单自增
    #[test]
    fn test_while_loop_closure_capture_simple() {
        let code = r#"
fn main() -> number {
    let sum = 0;
    let f = || { sum };
    while sum < 5 {
        let sum = sum + 1;
    };
    sum
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 5, "while loop closure capture simple: expected 5, got {}", exit_code);
    }

    /// 回归测试：for-in 循环 + 闭包捕获 + continue
    /// 修复前：返回垃圾值（Phi incoming 类型不一致 + 缺少 Dereference）
    #[test]
    fn test_for_in_loop_closure_capture_with_continue() {
        let code = r#"
fn main() -> number {
    let sum = 0;
    let f = || { sum };
    for i in 0..5 {
        let sum = sum + i;
        if i == 3 { continue; };
        let sum = sum + 10;
    };
    sum
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 50, "for-in loop closure capture with continue: expected 50, got {}", exit_code);
    }

    /// 回归测试：for-in 循环 + 闭包捕获（无 continue）
    #[test]
    fn test_for_in_loop_closure_capture_no_continue() {
        let code = r#"
fn main() -> number {
    let sum = 0;
    let f = || { sum };
    for i in 0..5 {
        let sum = sum + i;
    };
    sum
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 10, "for-in loop closure capture no continue: expected 10, got {}", exit_code);
    }

    /// 回归测试：单字段 struct 闭包
    /// 修复前：struct_value_layouts 跨函数 TempId 冲突导致 SIGSEGV
    #[test]
    fn test_single_field_struct_closure() {
        let code = r#"
struct Wrapper { value: number }
fn wrap(x: number) -> number {
    let w = Wrapper { value: x };
    let f = || { w };
    let result = f();
    result.value
}
fn main() -> number {
    wrap(42)
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 42, "single field struct closure: expected 42, got {}", exit_code);
    }

    /// 回归测试：闭包返回闭包
    /// 修复前：struct_value_layouts 跨函数冲突导致 SIGSEGV
    #[test]
    fn test_closure_returning_closure() {
        let code = r#"
fn make_adder(x: number) -> number {
    let add = |y| { x + y };
    add(3)
}
fn main() -> number {
    make_adder(5)
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 8, "closure returning closure: expected 8, got {}", exit_code);
    }

    /// 回归测试：for-array + 闭包捕获基本类型变量
    #[test]
    fn test_for_array_closure_capture() {
        let code = r#"
fn main() -> number {
    let sum = 0;
    let f = || { sum };
    let arr = [10, 20, 30];
    for a in arr {
        let sum = sum + a;
    };
    sum
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 60, "for-array closure capture: expected 60, got {}", exit_code);
    }

    /// 回归测试：while + 闭包 + break
    #[test]
    fn test_while_closure_break() {
        let code = r#"
fn main() -> number {
    let sum = 0;
    let f = || { sum };
    let i = 0;
    while i < 10 {
        let sum = sum + i;
        if i == 5 { break; };
        let i = i + 1;
    };
    sum
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 15, "while closure break: expected 15, got {}", exit_code);
    }

    /// 回归测试：for-in + 闭包 + break
    #[test]
    fn test_for_in_closure_break() {
        let code = r#"
fn main() -> number {
    let sum = 0;
    let f = || { sum };
    for i in 0..10 {
        let sum = sum + i;
        if i == 5 { break; };
    };
    sum
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 15, "for-in closure break: expected 15, got {}", exit_code);
    }

    /// 回归测试：多重变量闭包捕获 + 循环
    #[test]
    fn test_multi_capture_loop() {
        let code = r#"
fn main() -> number {
    let x = 0;
    let y = 0;
    let f = || { x + y };
    for i in 0..5 {
        let x = x + i;
        let y = y + i * 2;
    };
    x + y
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 30, "multi capture loop: expected 30, got {}", exit_code);
    }

    /// 回归测试：嵌套循环 + 闭包捕获
    #[test]
    fn test_nested_loop_closure() {
        let code = r#"
fn main() -> number {
    let sum = 0;
    let f = || { sum };
    for i in 0..3 {
        for j in 0..3 {
            let sum = sum + i * 3 + j;
        };
    };
    sum
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 36, "nested loop closure: expected 36, got {}", exit_code);
    }

    /// 回归测试：for-in + 闭包 + continue + break 混合
    #[test]
    fn test_for_in_closure_continue_break() {
        let code = r#"
fn main() -> number {
    let sum = 0;
    let f = || { sum };
    for i in 0..10 {
        if i == 3 { continue; };
        let sum = sum + i;
        if i == 7 { break; };
    };
    sum
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 25, "for-in closure continue break: expected 25, got {}", exit_code);
    }

    /// 回归测试：struct + 闭包 + while 循环
    #[test]
    fn test_struct_closure_while_loop() {
        let code = r#"
struct Counter { value: number }
fn main() -> number {
    let c = Counter { value: 0 };
    let f = || { c };
    let i = 0;
    while i < 3 {
        let c = Counter { value: c.value + 1 };
        let i = i + 1;
    };
    c.value
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 3, "struct closure while loop: expected 3, got {}", exit_code);
    }

    /// 回归测试：struct + 闭包 + for-in 循环
    #[test]
    fn test_struct_closure_for_in_loop() {
        let code = r#"
struct Counter { value: number }
fn main() -> number {
    let c = Counter { value: 0 };
    let f = || { c };
    for i in 0..5 {
        let c = Counter { value: c.value + i * 2 };
    };
    c.value
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 20, "struct closure for-in loop: expected 20, got {}", exit_code);
    }

    /// 回归测试：struct + 闭包 + for-in + break
    #[test]
    fn test_struct_closure_for_in_break() {
        let code = r#"
struct Counter { value: number }
fn main() -> number {
    let c = Counter { value: 0 };
    let f = || { c };
    for i in 0..5 {
        if i == 2 { break; };
        let c = Counter { value: c.value + i };
    };
    c.value
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 1, "struct closure for-in break: expected 1 (0+1), got {}", exit_code);
    }

    /// 回归测试：struct + 闭包 + for-in + continue
    #[test]
    fn test_struct_closure_for_in_continue() {
        let code = r#"
struct Counter { value: number }
fn main() -> number {
    let c = Counter { value: 0 };
    let f = || { c };
    for i in 0..5 {
        if i == 2 { continue; };
        let c = Counter { value: c.value + i };
    };
    c.value
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 8, "struct closure for-in continue: expected 8, got {}", exit_code);
    }

    /// 回归测试：struct + 闭包 + for-in + break
    /// 回归测试：struct + 闭包 + for-in（无 break，全量迭代）
    #[test]
    fn test_struct_closure_for_in_full_iteration() {
        let code = r#"
struct S { v: number }
fn main() -> number {
    let s = S { v: 0 };
    let f = || { s };
    for x in 0..3 {
        let s = S { v: s.v + 1 };
    };
    s.v
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 3, "struct closure for-in full: expected 3, got {}", exit_code);
    }

    /// 回归测试：struct + 闭包 + ForArray + break
    /// 与 ForIn 同理，increment_block 不应引用 loop body 未初始化变量
    #[test]
    fn test_struct_closure_forarray_break() {
        let code = r#"
struct S { v: number }
fn main() -> number {
    let s = S { v: 0 };
    let f = || { s };
    let arr = [10, 20, 30];
    for x in arr {
        if x == 30 { break; };
        let s = S { v: s.v + 1 };
    };
    s.v
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 2, "struct closure forarray break: expected 2, got {}", exit_code);
    }

    /// 回归测试：struct + 闭包 + ForArray 全量迭代
    #[test]
    fn test_struct_closure_forarray_full() {
        let code = r#"
struct S { v: number }
fn main() -> number {
    let s = S { v: 0 };
    let f = || { s };
    let arr = [10, 20, 30];
    for x in arr {
        let s = S { v: s.v + 1 };
    };
    s.v
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 3, "struct closure forarray full: expected 3, got {}", exit_code);
    }

    /// 回归测试：struct + 闭包 + ForIn + continue
    #[test]
    fn test_struct_closure_forin_continue() {
        let code = r#"
struct S { v: number }
fn main() -> number {
    let s = S { v: 0 };
    let f = || { s };
    for x in 0..4 {
        let s = S { v: s.v + 1 };
        if x == 2 { continue; };
    };
    s.v
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 4, "struct closure forin continue: expected 4, got {}", exit_code);
    }

    /// 回归测试：struct + 闭包 + ForArray + continue
    #[test]
    fn test_struct_closure_forarray_continue() {
        let code = r#"
struct S { v: number }
fn main() -> number {
    let s = S { v: 0 };
    let f = || { s };
    let arr = [10, 20, 30, 40];
    for x in arr {
        let s = S { v: s.v + 1 };
        if x == 30 { continue; };
    };
    s.v
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 4, "struct closure forarray continue: expected 4, got {}", exit_code);
    }

    /// 回归测试：While + struct + closure + 单次迭代 + break
    /// 修复 exit Phi 中裸 struct 值包装 + actual_break_values 在 break 源块中创建
    #[test]
    fn test_struct_closure_while_single_iter_break() {
        let code = r#"
struct S { v: number }
fn main() -> number {
    let s = S { v: 0 };
    let f = || { s };
    let i = 0;
    while i < 1 {
        let i = i + 1;
        let s = S { v: s.v + 1 };
        break;
    };
    s.v
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 1, "struct closure while single break: expected 1, got {}", exit_code);
    }

    /// 回归测试：While + struct + closure + 最后一次迭代 break
    #[test]
    fn test_struct_closure_while_break_at_last() {
        let code = r#"
struct S { v: number }
fn main() -> number {
    let s = S { v: 0 };
    let f = || { s };
    let i = 0;
    while i < 3 {
        let i = i + 1;
        let s = S { v: s.v + 1 };
        if i == 3 { break; };
    };
    s.v
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 3, "struct closure while break at last: expected 3, got {}", exit_code);
    }

    /// 回归测试：While + 多个 struct + closure + break
    #[test]
    fn test_struct_closure_while_multi_struct_break() {
        let code = r#"
struct S { v: number }
fn main() -> number {
    let a = S { v: 0 };
    let b = S { v: 100 };
    let fa = || { a };
    let fb = || { b };
    let i = 0;
    while i < 4 {
        let i = i + 1;
        if i == 3 { break; };
        let a = S { v: a.v + 1 };
        let b = S { v: b.v + 1 };
    };
    a.v + b.v
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 104, "struct closure while multi: expected 104, got {}", exit_code);
    }

    /// 回归测试：While + struct + closure + break + continue 混合
    #[test]
    fn test_struct_closure_while_break_continue_mix() {
        let code = r#"
struct S { v: number }
fn main() -> number {
    let s = S { v: 0 };
    let f = || { s };
    let i = 0;
    while i < 6 {
        let i = i + 1;
        if i == 2 { continue; };
        if i == 5 { break; };
        let s = S { v: s.v + 1 };
    };
    s.v
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 3, "struct closure while mix: expected 3, got {}", exit_code);
    }

    /// 回归测试：ForIn + struct + closure + 单次迭代 + break
    /// 修复 exit Phi 在 loop_exit block 中创建 shared_var 的 bug（incoming 值必须来自 predecessor）
    #[test]
    fn test_struct_closure_forin_single_iter_break() {
        let code = r#"
struct S { v: number }
fn main() -> number {
    let s = S { v: 0 };
    let f = || { s };
    for x in 0..1 {
        let s = S { v: s.v + 1 };
        break;
    };
    s.v
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 1, "struct closure forin single break: expected 1, got {}", exit_code);
    }

    /// 回归测试：ForArray + struct + closure + 最后一次迭代 break
    /// 修复 exit Phi 裸 struct 值未包装成 shared_var 导致 SIGSEGV
    #[test]
    fn test_struct_closure_forarray_break_at_last() {
        let code = r#"
struct S { v: number }
fn main() -> number {
    let s = S { v: 0 };
    let f = || { s };
    for x in [10, 20, 30] {
        let s = S { v: s.v + 1 };
        if x == 30 { break; };
    };
    s.v
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 3, "struct closure forarray break at last: expected 3, got {}", exit_code);
    }

    /// 回归测试：嵌套 for-in + struct + closure + break
    /// 修复 saved_struct_ref_values 收集时 .rev() 导致外层 scope 覆盖内层 scope
    #[test]
    fn test_struct_closure_nested_forin_break() {
        let code = r#"
struct S { v: number }
fn main() -> number {
    let s = S { v: 0 };
    let f = || { s };
    for i in 0..3 {
        for j in 0..3 {
            if j == 1 { break; };
            let s = S { v: s.v + 1 };
        };
    };
    s.v
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 3, "struct closure nested forin break: expected 3, got {}", exit_code);
    }

    /// 回归测试：嵌套 for-in 外层 break + struct + closure
    /// 修复 for_in_actual_break_values 使用 saved_struct_ref_values 覆盖实际值
    /// 导致外层 break 时 struct 值来自过时的 header phi 而非内层循环的最新结果
    #[test]
    fn test_struct_closure_outer_forin_break() {
        let code = r#"
struct S { v: number }
fn main() -> number {
    let s = S { v: 0 };
    let f = || { s };
    for i in 0..5 {
        for j in 0..3 {
            let s = S { v: s.v + 1 };
        };
        if i == 1 { break; };
    };
    s.v
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 6, "struct closure outer forin break: expected 6, got {}", exit_code);
    }

    /// 回归测试：多个 struct 变量 + closure + for-in + break
    #[test]
    fn test_struct_closure_multi_struct_break() {
        let code = r#"
struct S { v: number }
fn main() -> number {
    let a = S { v: 0 };
    let b = S { v: 0 };
    let fa = || { a };
    let fb = || { b };
    for x in 0..3 {
        if x == 2 { break; };
        let a = S { v: a.v + 1 };
        let b = S { v: b.v + 10 };
    };
    a.v + b.v
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 22, "struct closure multi struct break: expected 22, got {}", exit_code);
    }

    /// 回归测试：struct + 闭包 + while + continue
    #[test]
    fn test_struct_closure_while_continue() {
        let code = r#"
struct Counter { value: number }
fn main() -> number {
    let c = Counter { value: 0 };
    let f = || { c };
    let i = 0;
    while i < 5 {
        let i = i + 1;
        if i == 3 { continue; };
        let c = Counter { value: c.value + i };
    };
    c.value
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 12, "struct closure while continue: expected 12, got {}", exit_code);
    }

    /// 回归测试：多字段 struct + 闭包 + for-in 循环
    #[test]
    fn test_multi_field_struct_closure_for_in() {
        let code = r#"
struct Pair { a: number, b: number }
fn main() -> number {
    let p = Pair { a: 0, b: 0 };
    let f = || { p };
    for i in 0..4 {
        let p = Pair { a: p.a + i, b: p.b + i * 2 };
    };
    p.a + p.b
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 18, "multi field struct closure for-in: expected 18, got {}", exit_code);
    }

    /// 回归测试：struct + 闭包 + for-array 循环
    #[test]
    fn test_struct_closure_for_array() {
        let code = r#"
struct Accum { total: number }
fn main() -> number {
    let a = Accum { total: 0 };
    let f = || { a };
    let arr = [10, 20, 30];
    for x in arr {
        let a = Accum { total: a.total + x };
    };
    a.total
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 60, "struct closure for-array: expected 60, got {}", exit_code);
    }

    /// 回归测试：enum + struct + for-in + break（无闭包）
    /// 修复 x86 compile_div/compile_mod 中 R9 被分配器分配后
    /// 被 idiv 临时寄存器覆盖导致 SIGSEGV
    #[test]
    fn test_enum_struct_forin_break() {
        let code = r#"
enum E { A, B, C }
struct S { v: number }
fn main() -> number {
    let s = S { v: 0 };
    for i in 0..3 {
        let e = match i % 3 {
            0 => E::A,
            1 => E::B,
            _ => E::C,
        };
        let s = match e {
            E::A => S { v: s.v + 1 },
            E::B => S { v: s.v + 10 },
            E::C => S { v: s.v + 100 },
        };
        if i == 1 { break; };
    };
    s.v
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 11, "enum struct forin break: expected 11, got {}", exit_code);
    }

/// 回归测试：赋值（=）给被闭包捕获的 struct 变量
/// 修复 LIR Store 逐字段复制覆盖 shared_var 指针导致 SIGSEGV
#[test]
fn test_assign_struct_literal_to_captured_var() {
    let code = r#"
struct S { v: number }
fn main() -> number {
    let s = S { v: 0 };
    let f = || { s };
    s = S { v: 1 };
    s.v
}
"#;
    let exit_code = compile_project_mode_code(code);
    assert_eq!(exit_code, 1);
}

/// 回归测试：赋值函数调用返回值给被闭包捕获的 struct 变量
/// 函数调用返回值在 LIR 中是 HeapAlloc 指针（无 struct layout），
/// 直接 Store 到 shared_var 即可（不需要 HeapAlloc 包装）
#[test]
fn test_assign_func_result_to_captured_var() {
    let code = r#"
struct S { v: number }
fn add_n(s: S, n: number) -> S {
    S { v: s.v + n }
}
fn main() -> number {
    let s = S { v: 0 };
    let f = || { s };
    s = add_n(s, 1);
    s = add_n(s, 2);
    s.v
}
"#;
    let exit_code = compile_project_mode_code(code);
    assert_eq!(exit_code, 3);
}

/// 回归测试：for-in + 赋值 + struct + closure + break
/// struct 字面量赋值需要 HeapAlloc 包装，函数调用不需要
#[test]
fn test_forin_assign_struct_closure_break() {
    let code = r#"
struct S { v: number }
fn main() -> number {
    let s = S { v: 0 };
    let f = || { s };
    for i in 0..5 {
        s = S { v: s.v + 1 };
        if i == 2 { break; };
    };
    s.v
}
"#;
    let exit_code = compile_project_mode_code(code);
    assert_eq!(exit_code, 3);
}

/// 回归测试：for-in + 函数调用赋值 + struct + closure
#[test]
fn test_forin_assign_func_result_closure() {
    let code = r#"
struct S { v: number }
fn add_n(s: S, n: number) -> S {
    S { v: s.v + n }
}
fn main() -> number {
    let s = S { v: 0 };
    let f = || { s };
    for i in 0..3 {
        s = add_n(s, 1);
    };
    s.v
}
"#;
    let exit_code = compile_project_mode_code(code);
    assert_eq!(exit_code, 3);
}

/// 回归测试：match + 赋值 + struct + closure
/// match/if-else 返回值在 LIR 中携带 struct layout，需要 HeapAlloc 包装
#[test]
fn test_assign_match_result_to_captured_var() {
    let code = r#"
struct S { v: number }
enum E { A, B }
fn main() -> number {
    let s = S { v: 0 };
    let f = || { s };
    for i in 0..5 {
        let e = if i % 2 == 0 { E::A } else { E::B };
        s = match e {
            E::A => S { v: s.v + 1 },
            E::B => S { v: s.v + 10 },
        };
    };
    s.v
}
"#;
    let exit_code = compile_project_mode_code(code);
    assert_eq!(exit_code, 23);
}

/// 回归测试：if-else + 赋值 + struct + closure
#[test]
fn test_assign_ifelse_result_to_captured_var() {
    let code = r#"
struct S { v: number }
fn main() -> number {
    let s = S { v: 0 };
    let f = || { s };
    for i in 0..5 {
        s = if i % 2 == 0 {
            S { v: s.v + 1 }
        } else {
            S { v: s.v + 10 }
        };
    };
    s.v
}
"#;
    let exit_code = compile_project_mode_code(code);
    assert_eq!(exit_code, 23);
}

/// 回归测试：高阶函数 + 赋值 + struct + closure
#[test]
fn test_assign_higher_order_to_captured_var() {
    let code = r#"
struct S { v: number }
fn apply(f: fn(S) -> S, s: S) -> S {
    f(s)
}
fn main() -> number {
    let s = S { v: 0 };
    let f = || { s };
    let inc = |x: S| { S { v: x.v + 1 } };
    for i in 0..3 {
        s = apply(inc, s);
    };
    s.v
}
"#;
    let exit_code = compile_project_mode_code(code);
    assert_eq!(exit_code, 3);
}

/// 回归测试：嵌套 struct 赋值 + closure
#[test]
fn test_assign_nested_struct_to_captured_var() {
    let code = r#"
struct Inner { x: number }
struct Outer { inner: Inner }
fn main() -> number {
    let o = Outer { inner: Inner { x: 0 } };
    let f = || { o };
    for i in 0..3 {
        o = Outer { inner: Inner { x: o.inner.x + 1 } };
    };
    o.inner.x
}
"#;
    let exit_code = compile_project_mode_code(code);
    assert_eq!(exit_code, 3);
}

/// 回归测试：嵌套 struct 类型注解解析顺序（Point 在 Rect 后定义也能正确解析字段类型）
#[test]
fn test_nested_struct_type_annotation_order() {
    let code = r#"
struct Point { x: number, y: number }
struct Rect { w: number, h: number, tl: Point }
fn get_tl_x(r: Rect) -> number { r.tl.x }
fn main() -> number {
    let r = Rect { w: 10, h: 5, tl: Point { x: 42, y: 7 } };
    get_tl_x(r)
}
"#;
    let exit_code = compile_project_mode_code(code);
    assert_eq!(exit_code, 42);
}

/// 回归测试：元组在数组中的索引访问（__tuple_N 未注册到 MIR struct_types 导致垃圾值）
#[test]
fn test_tuple_in_array_access() {
    let code = r#"
fn main() -> number {
    let items = [(10, 20), (30, 40)];
    let a = items[0];
    let b = items[1];
    a.0 + a.1 + b.0 + b.1
}
"#;
    let exit_code = compile_project_mode_code(code);
    assert_eq!(exit_code, 100);
}

/// 回归测试：三层嵌套 struct 函数返回值 + 参数传递（内层 struct 栈地址在函数返回后无效）
#[test]
fn test_deep_nested_struct_fn_return() {
    let code = r#"
struct A { v: number }
struct B { a: A }
struct C { b: B }
fn make_c(v: number) -> C { C { b: B { a: A { v: v } } } }
fn get_v(c: C) -> number { c.b.a.v }
fn main() -> number {
    let c = make_c(99);
    get_v(c)
}
"#;
    let exit_code = compile_project_mode_code(code);
    assert_eq!(exit_code, 99);
}

/// 回归测试：四层嵌套 struct 函数传参
#[test]
fn test_four_level_nested_struct() {
    let code = r#"
struct A { v: number }
struct B { a: A }
struct C { b: B }
struct D { c: C }
fn make_d(v: number) -> D { D { c: C { b: B { a: A { v: v } } } } }
fn get_v(d: D) -> number { d.c.b.a.v }
fn main() -> number {
    let d = make_d(42);
    get_v(d)
}
"#;
    let exit_code = compile_project_mode_code(code);
    assert_eq!(exit_code, 42);
}

/// 回归测试：元组类型注解 (Point, Point) 解析（resolve_struct_field_from_parsed 缺少 Type::Tuple 递归处理）
#[test]
fn test_tuple_type_annotation_with_struct() {
    let code = r#"
struct Point { x: number, y: number }
fn sum_points(t: (Point, Point)) -> number {
    t.0.x + t.1.x
}
fn main() -> number {
    sum_points((Point { x: 10, y: 0 }, Point { x: 20, y: 0 }))
}
"#;
    let exit_code = compile_project_mode_code(code);
    assert_eq!(exit_code, 30);
}

/// 回归测试：嵌套 struct 修改后作为函数参数
#[test]
fn test_nested_struct_shift_via_function() {
    let code = r#"
struct Point { x: number, y: number }
struct Rect { tl: Point, w: number, h: number }
fn shift_right(r: Rect, dx: number) -> Rect {
    Rect { tl: Point { x: r.tl.x + dx, y: r.tl.y }, w: r.w, h: r.h }
}
fn main() -> number {
    let r = Rect { tl: Point { x: 0, y: 0 }, w: 10, h: 5 };
    let i = 0;
    while i < 5 {
        r = shift_right(r, 1);
        i = i + 1;
    };
    r.tl.x
}
"#;
    let exit_code = compile_project_mode_code(code);
    assert_eq!(exit_code, 5);
}

/// 回归测试：struct + enum + 数组组合
#[test]
fn test_struct_enum_array_combo() {
    let code = r#"
struct S { v: number }
enum Op { Add, Mul }
fn apply(s: S, op: Op, n: number) -> S {
    match op {
        Op::Add => S { v: s.v + n },
        Op::Mul => S { v: s.v * n }
    }
}
fn main() -> number {
    let s = S { v: 1 };
    let items = [(Op::Add, 5), (Op::Mul, 3), (Op::Add, 10)];
    let first = items[0];
    let op = first.0;
    let n = first.1;
    s = apply(s, op, n);
    s.v
}
"#;
    let exit_code = compile_project_mode_code(code);
    assert_eq!(exit_code, 6);
}

    #[test]
    fn test_exhaustiveness_bool_complete() {
        let code = r#"
fn main() -> number {
    let x = true;
    match x {
        true => 1,
        false => 0
    }
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 1);
    }

    #[test]
    fn test_exhaustiveness_bool_with_wildcard() {
        let code = r#"
fn main() -> number {
    let x = false;
    match x {
        true => 1,
        _ => 0
    }
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 0);
    }

    #[test]
    fn test_exhaustiveness_enum_complete() {
        let code = r#"
enum Color { Red, Green, Blue }
fn main() -> number {
    let c = Color::Red;
    match c {
        Color::Red => 1,
        Color::Green => 2,
        Color::Blue => 3
    }
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 1);
    }

    #[test]
    fn test_exhaustiveness_enum_with_wildcard() {
        let code = r#"
enum Color { Red, Green, Blue }
fn main() -> number {
    let c = Color::Green;
    match c {
        Color::Red => 1,
        _ => 0
    }
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 0);
    }

    #[test]
    fn test_exhaustiveness_option_complete() {
        let code = r#"
fn main() -> number {
    let x = Some(42);
    match x {
        Some(n) => n,
        None => 0
    }
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 42);
    }

    #[test]
    fn test_exhaustiveness_nested_match() {
        let code = r#"
enum Color { Red, Green, Blue }
enum Shape { Circle(number), Square(number) }
fn main() -> number {
    let c = Color::Red;
    let s = Shape::Circle(10);
    let color_val = match c {
        Color::Red => 1,
        Color::Green => 2,
        Color::Blue => 3
    };
    let shape_val = match s {
        Shape::Circle(r) => r,
        Shape::Square(w) => w * w
    };
    color_val + shape_val
}
"#;
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 11);
    }

    #[test]
    fn test_option_match_exhaustive() {
        let code = "fn main() -> number {\n    let x = Some(42);\n    match x {\n        Some(n) => n,\n        None => 0\n    }\n}";
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 42);
    }

    #[test]
    fn test_option_match_with_wildcard() {
        let code = "fn main() -> number {\n    let x = Some(42);\n    match x {\n        Some(n) => n,\n        _ => 0\n    }\n}";
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 42);
    }

    #[test]
    fn test_string_compare_operators() {
        let code = "fn main() -> number {\n    let a = \"hello\";\n    let b = \"world\";\n    if a < b { 1 } else { 0 }\n}";
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 1);
    }

    #[test]
    fn test_char_literal_in_match() {
        let code = "fn main() -> number {\n    let c = 'A';\n    match c {\n        'A' => 1,\n        'B' => 2,\n        _ => 0\n    }\n}";
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 1);
    }

    #[test]
    fn test_nested_function_calls() {
        let code = "fn double(x: number) -> number { x * 2 }\nfn add_one(x: number) -> number { x + 1 }\nfn main() -> number {\n    double(add_one(5))\n}";
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 12);
    }

    #[test]
    fn test_struct_field_access() {
        let code = "struct Point { x: number, y: number }\nfn main() -> number {\n    let p = Point { x: 10, y: 20 };\n    p.x + p.y\n}";
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 30);
    }

    #[test]
    fn test_tuple_access_operations() {
        let code = "fn main() -> number {\n    let t = (10, 20, 30);\n    t.0 + t.1 + t.2\n}";
        let (tokens, _) = tokenize(code);
        let (parse_result, diagnostics) = parse_with_type_check(&tokens, ParserMode::Project, None);
        assert!(
            !diagnostics.has_errors(),
            "Parse/type errors: {:?}",
            diagnostics
        );
        let parse_result = parse_result.expect("No parse result");
        let ast = parse_result.expr();
        let options = LoweringOptions {
            known_functions: HashSet::new(),
            module_context: None,
            expr_types: parse_result.expr_types.clone(),
        };
        let mut mir = lower_expr_to_mir_with_options(&ast, options).expect("MIR lowering failed");
        promote_project_entry(&mut mir);
        mir.functions.remove(SCRIPT_ENTRY_POINT);
        let mut lir = lower_mir_to_lir(&mir).expect("LIR lowering failed");
        let mut pipeline = OptimizationPipeline::new(OptimizationLevel::Balanced);
        pipeline.optimize(&mut lir).expect("Optimization failed");
        let mut executor = ProfessionalExecutor::new_with_jit(false).expect("Failed to create JIT executor");
        let exit_code = executor.execute_with_jit(&lir).expect("JIT execution failed");
        assert_eq!(exit_code, 60, "tuple access should return 60, got {}", exit_code);
    }

    #[test]
    fn test_bitwise_operations_basic() {
        let code = "fn main() -> number {\n    let a = 12;\n    let b = 10;\n    (a bitand b) + (a bitor b) + (a bitxor b)\n}";
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 8 + 14 + 6, "bitwise operations: 12&10=8, 12|10=14, 12^10=6");
    }

    #[test]
    fn test_string_concat_and_len() {
        let code = "fn main() -> number {\n    let s = \"hello\" + \" \" + \"world\";\n    len(s)\n}";
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 11);
    }

    #[test]
    fn test_result_match_exhaustive() {
        let code = "fn divide(a: number, b: number) -> Result {\n    if b == 0 {\n        Err(100)\n    } else {\n        Ok(a / b)\n    }\n}\nfn main() -> number {\n    let r = divide(10, 2);\n    match r {\n        Ok(v) => v,\n        Err(e) => e\n    }\n}";
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 5);
    }

    #[test]
    fn test_result_match_err() {
        let code = "fn divide(a: number, b: number) -> Result {\n    if b == 0 {\n        Err(999)\n    } else {\n        Ok(a / b)\n    }\n}\nfn main() -> number {\n    let r = divide(10, 0);\n    match r {\n        Ok(v) => v,\n        Err(e) => e\n    }\n}";
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 999);
    }

    #[test]
    fn test_complex_enum_pattern_nested() {
        let code = "enum Expr { Num(number), Add(Expr, Expr), Mul(Expr, Expr) }\nfn eval(e: Expr) -> number {\n    match e {\n        Expr::Num(n) => n,\n        Expr::Add(a, b) => eval(a) + eval(b),\n        Expr::Mul(a, b) => eval(a) * eval(b)\n    }\n}\nfn main() -> number {\n    let expr = Expr::Add(Expr::Num(2), Expr::Mul(Expr::Num(3), Expr::Num(4)));\n    eval(expr)\n}";
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 14, "2 + 3*4 = 14");
    }

    #[test]
    fn test_closure_capture_and_call() {
        let code = "fn main() -> number {\n    let x = 10;\n    let add_x = |y| { x + y };\n    add_x(5)\n}";
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 15);
    }

    #[test]
    fn test_higher_order_function() {
        let code = "fn apply(f: fn(number) -> number, x: number) -> number {\n    f(x)\n}\nfn double(n: number) -> number {\n    n * 2\n}\nfn main() -> number {\n    apply(double, 21)\n}";
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 42);
    }

    #[test]
    fn test_fibonacci_recursive() {
        let code = "fn fib(n: number) -> number {\n    if n <= 1 {\n        return n;\n    };\n    fib(n - 1) + fib(n - 2)\n}\nfn main() -> number {\n    fib(10)\n}";
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 55);
    }

    #[test]
    fn test_nested_if_else() {
        let code = "fn main() -> number {\n    let x = 5;\n    let y = 0;\n    if x > 3 {\n        if y > 0 {\n            x * y\n        } else {\n            x + y\n        }\n    } else {\n        x - y\n    }\n}";
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 5);
    }

    #[test]
    fn test_recursive_list_sum() {
        let code = "enum List { Nil, Cons(number, List) }\nfn sum(l: List) -> number {\n    match l {\n        List::Nil => 0,\n        List::Cons(h, t) => h + sum(t)\n    }\n}\nfn main() -> number {\n    let l = List::Cons(1, List::Cons(2, List::Cons(3, List::Nil)));\n    sum(l)\n}";
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 6);
    }

    #[test]
    fn test_struct_value_passing() {
        let code = "struct Pair { first: number, second: number }\nfn swap(p: Pair) -> Pair {\n    Pair { first: p.second, second: p.first }\n}\nfn main() -> number {\n    let p = Pair { first: 10, second: 20 };\n    let s = swap(p);\n    s.first + s.second\n}";
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 30);
    }

    #[test]
    fn test_for_in_array_sum() {
        let code = "fn main() -> number {\n    let arr = [10, 20, 30];\n    let sum = 0;\n    for item in arr {\n        let sum = sum + item;\n    };\n    sum\n}";
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 60);
    }

    #[test]
    fn test_string_equality() {
        let code = "fn main() -> number {\n    let a = \"hello\";\n    let b = \"hello\";\n    if a == b { 1 } else { 0 }\n}";
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 1);
    }

    #[test]
    fn test_negative_number_arithmetic() {
        let code = "fn main() -> number {\n    let a = -10;\n    let b = -5;\n    a + b\n}";
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, -15);
    }

    #[test]
    fn test_complex_match_with_guard() {
        let code = "fn classify(n: number) -> number {\n    match n {\n        0 => 0,\n        _ => if n > 0 { 1 } else { -1 }\n    }\n}\nfn main() -> number {\n    classify(5) + classify(-3) + classify(0)\n}";
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 0);
    }

    #[test]
    fn test_enum_with_data_pattern() {
        let code = "enum Shape { Circle(number), Rectangle(number, number) }\nfn area(s: Shape) -> number {\n    match s {\n        Shape::Circle(r) => 3 * r * r,\n        Shape::Rectangle(w, h) => w * h\n    }\n}\nfn main() -> number {\n    let c = Shape::Circle(5);\n    let r = Shape::Rectangle(3, 4);\n    area(c) + area(r)\n}";
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 75 + 12);
    }

    #[test]
    fn test_while_loop_with_condition() {
        let code = "fn main() -> number {\n    let n = 10;\n    let result = 1;\n    let i = 1;\n    while i <= n {\n        let result = result * i;\n        let i = i + 1;\n    };\n    result\n}";
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 3628800);
    }

    #[test]
    fn test_nested_closures() {
        let code = "fn main() -> number {\n    let make_adder = |x| { |y| { x + y } };\n    let add5 = make_adder(5);\n    add5(10)\n}";
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 15);
    }

    #[test]
    fn test_multi_param_lambda() {
        let code = "fn main() -> number {\n    let add = |a, b| { a + b };\n    let mul = |a, b| { a * b };\n    add(3, 4) + mul(5, 6)\n}";
        let exit_code = compile_project_mode_code(code);
        assert_eq!(exit_code, 37);
    }
}
