use indicatif::{ProgressBar, ProgressDrawTarget, ProgressStyle};
use karte_codegen::vm::professional_executor::ProfessionalExecutor;
use karte_ir_codec::IrDisplay;
use karte_lir::optimization_pipeline::OptimizationLevel;
use karte_lir::LirProgram;
use karte_mir::{MirProgram, Statement, Terminator, Value};
use karte_module_system::{
    compile_entry_file, compile_project_with_context, compile_to_lir, merge_module_artifacts,
    CompilationArtifacts, ProjectBuildContext, ProjectCompilationOutput,
};
use karte_parser::ParserMode;
use karte_rt::{ffi, HeapStats};
use log::{error, warn};
use std::collections::HashMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

fn get_terminal_width() -> usize {
    // Prefer explicit COLUMNS env (common in CI/containers). Fallback to 80.
    if let Ok(cols_str) = std::env::var("COLUMNS") {
        if let Ok(cols) = cols_str.parse::<usize>() {
            if cols > 0 {
                return cols;
            }
        }
    }

    // Fallback: try to read from tty via `stty size` as a best-effort without
    // introducing an extra crate. If that fails, return 80.
    if let Ok(output) = std::process::Command::new("sh")
        .arg("-c")
        .arg("stty size 2>/dev/null || true")
        .output()
    {
        if output.status.success() {
            if let Ok(s) = String::from_utf8(output.stdout) {
                let parts: Vec<&str> = s.split_whitespace().collect();
                if parts.len() >= 2 {
                    if let Ok(cols) = parts[1].parse::<usize>() {
                        if cols > 0 {
                            return cols;
                        }
                    }
                }
            }
        }
    }

    80
}

enum BuildInput {
    AutoDetect,
    Project(ProjectBuildContext),
    Script,
}

enum BuildProduct {
    Project(ProjectCompilationOutput),
    Script(CompilationArtifacts),
}

struct BuildOutputPaths {
    lir_path: PathBuf,
    mir_path: Option<PathBuf>,
}

/// 针对单个模块编译单元进行符号规范化（避免跨模块合并时同名函数/闭包互相覆盖）
fn canonicalize_unit_mir(
    program: &MirProgram,
    module_prefix: Option<&str>,
) -> MirProgram {
    let mut canonical = program.clone();
    let mut symbol_map = program.function_symbols.clone();
    symbol_map.extend(program.external_function_symbols.clone());

    if let Some(prefix) = module_prefix {
        for name in program.functions.keys() {
            if !symbol_map.contains_key(name)
                && program.main_function.as_deref() != Some(name.as_str())
                && name != "main"
            {
                symbol_map.insert(name.clone(), format!("{}::{}", prefix, name));
            }
        }
    }

    if program.functions.is_empty() {
        canonical.function_symbols.clear();
        canonical.external_function_symbols.clear();
        return canonical;
    }

    let mut renamed = HashMap::with_capacity(program.functions.len());
    for (alias, function) in &program.functions {
        let canonical_name = symbol_map
            .get(alias)
            .cloned()
            .unwrap_or_else(|| alias.clone());
        let mut function = function.clone();
        function.name = canonical_name.clone();
        canonicalize_function_values(&mut function, &symbol_map);
        renamed.insert(canonical_name, function);
    }
    canonical.functions = renamed;

    if let Some(main) = &program.main_function {
        let canonical_main = symbol_map
            .get(main)
            .cloned()
            .unwrap_or_else(|| main.clone());
        canonical.main_function = Some(canonical_main);
    }

    canonical.function_symbols.clear();
    canonical.external_function_symbols.clear();
    canonical
}

fn canonical_mir_program(program: &MirProgram) -> MirProgram {
    canonicalize_unit_mir(program, None)
}

/// 逐模块规范化后再合并整个项目的 MIR，保留所有 struct 类型、函数与入口点，避免同名碰撞
fn merge_canonical_project_mir(project: &ProjectCompilationOutput) -> MirProgram {
    let mut merged = MirProgram::new();
    for module_id in &project.plan.sequence {
        if let Some(units) = project.compiled_artifacts_by_module.get(module_id) {
            for (unit_idx, unit) in units.iter().enumerate() {
                let prefix = format!("{}__u{}", module_id, unit_idx);
                let canon = canonicalize_unit_mir(&unit.mir_program, Some(&prefix));
                for (name, func) in canon.functions {
                    merged.functions.insert(name, func);
                }
                for (name, st) in canon.struct_types {
                    merged.struct_types.insert(name, st);
                }
                for g in canon.generic_functions {
                    merged.generic_functions.insert(g);
                }
                if module_id == &project.plan.entry && canon.main_function.is_some() {
                    merged.main_function = canon.main_function;
                }
            }
        }
    }
    if merged.main_function.is_none() {
        if let Some(entry_artifacts) = &project.entry_artifacts {
            let canon_entry = canonical_mir_program(&entry_artifacts.mir_program);
            merged.main_function = canon_entry.main_function;
        }
    }
    merged
}

fn canonicalize_function_values(
    function: &mut karte_mir::MirFunction,
    symbols: &HashMap<String, String>,
) {
    for block in function.basic_blocks.values_mut() {
        for statement in &mut block.statements {
            canonicalize_statement(statement, symbols);
        }
        if let Some(terminator) = &mut block.terminator {
            canonicalize_terminator(terminator, symbols);
        }
    }
}

fn canonicalize_statement(statement: &mut Statement, symbols: &HashMap<String, String>) {
    match statement {
        Statement::Assign { target, source, .. } => {
            canonicalize_value(target, symbols);
            canonicalize_value(source, symbols);
        }
        Statement::BinaryOp {
            target,
            left,
            right,
            ..
        } => {
            canonicalize_value(target, symbols);
            canonicalize_value(left, symbols);
            canonicalize_value(right, symbols);
        }
        Statement::UnaryOp {
            target, operand, ..
        } => {
            canonicalize_value(target, symbols);
            canonicalize_value(operand, symbols);
        }
        Statement::TypeCast {
            target, source, ..
        } => {
            canonicalize_value(target, symbols);
            canonicalize_value(source, symbols);
        }
        Statement::Call {
            target,
            function,
            args,
            ..
        } => {
            if let Some(target) = target {
                canonicalize_value(target, symbols);
            }
            canonicalize_value(function, symbols);
            for arg in args {
                canonicalize_value(arg, symbols);
            }
        }
        Statement::Store { target, value, .. } => {
            canonicalize_value(target, symbols);
            canonicalize_value(value, symbols);
        }
        Statement::FieldAccess { target, object, .. } => {
            canonicalize_value(target, symbols);
            canonicalize_value(object, symbols);
        }
        Statement::Dereference {
            target, reference, ..
        } => {
            canonicalize_value(target, symbols);
            canonicalize_value(reference, symbols);
        }
        Statement::ConstructorArgExtract {
            target,
            constructor,
            ..
        } => {
            canonicalize_value(target, symbols);
            canonicalize_value(constructor, symbols);
        }
        Statement::FieldAssign { object, value, .. } => {
            canonicalize_value(object, symbols);
            canonicalize_value(value, symbols);
        }
        Statement::Allocate { target, .. } => {
            canonicalize_value(target, symbols);
        }
        Statement::Deallocate { pointer, .. } => {
            canonicalize_value(pointer, symbols);
        }
        Statement::Retain { value, .. } | Statement::Release { value, .. } => {
            canonicalize_value(value, symbols);
        }
        Statement::MarkGcRoot { value, .. } => {
            canonicalize_value(value, symbols);
        }
        Statement::WriteBarrier { object, value, .. } => {
            canonicalize_value(object, symbols);
            canonicalize_value(value, symbols);
        }
        Statement::ReadBarrier { target, object, .. } => {
            canonicalize_value(target, symbols);
            canonicalize_value(object, symbols);
        }
        Statement::HeapAlloc { target, .. } => {
            canonicalize_value(target, symbols);
        }
        Statement::Phi {
            target, incoming, ..
        } => {
            canonicalize_value(target, symbols);
            for (_, value) in incoming {
                canonicalize_value(value, symbols);
            }
        }
        Statement::EffectPerform {
            tag,
            payload,
            target,
            ..
        } => {
            canonicalize_value(tag, symbols);
            canonicalize_value(payload, symbols);
            if let Some(target) = target {
                canonicalize_value(target, symbols);
            }
        }
        Statement::EffectResume { value, .. } => {
            canonicalize_value(value, symbols);
        }
        Statement::EffectHandlerPush { tag, .. } => {
            canonicalize_value(tag, symbols);
        }
        Statement::EffectHandlerPop { .. } => {}
        Statement::StackAllocate { target, .. } => {
            canonicalize_value(target, symbols);
        }
        Statement::UnsafeLoad { target, addr, .. } => {
            canonicalize_value(target, symbols);
            canonicalize_value(addr, symbols);
        }
        Statement::UnsafeStore { addr, value, .. } => {
            canonicalize_value(addr, symbols);
            canonicalize_value(value, symbols);
        }
        Statement::RuntimeGlobal { .. } => {
            // 无需 canonicalize
        }
        Statement::GcRegOp { .. } => {
            // 无需 canonicalize
        }
    }
}

fn canonicalize_terminator(terminator: &mut Terminator, symbols: &HashMap<String, String>) {
    match terminator {
        Terminator::Goto { .. } => {}
        Terminator::Branch { condition, .. } => {
            canonicalize_value(condition, symbols);
        }
        Terminator::Return { value, .. } => {
            if let Some(value) = value {
                canonicalize_value(value, symbols);
            }
        }
        Terminator::Match { value, .. } => {
            canonicalize_value(value, symbols);
        }
    }
}

fn canonicalize_value(value: &mut Value, symbols: &HashMap<String, String>) {
    match value {
        Value::Function { name, .. } => {
            if let Some(canonical) = symbols.get(name) {
                *name = canonical.clone();
            }
        }
        Value::Closure {
            function_name,
            captured_values,
            ..
        } => {
            if let Some(canonical) = symbols.get(function_name) {
                *function_name = canonical.clone();
            }
            for captured in captured_values {
                canonicalize_value(captured, symbols);
            }
        }
        Value::Constructor { args, .. } | Value::QualifiedConstructor { args, .. } => {
            for arg in args {
                canonicalize_value(arg, symbols);
            }
        }
        Value::Struct { fields, .. } => {
            for field_value in fields.values_mut() {
                canonicalize_value(field_value, symbols);
            }
        }
        Value::Reference { value, .. } => {
            canonicalize_value(value, symbols);
        }
        Value::Variable { .. }
        | Value::Number { .. }
        | Value::Boolean { .. }
        | Value::Unit
        | Value::Temp { .. }
        | Value::StringLiteral { .. } => {}
    }
}

impl BuildProduct {
    fn lir_program(&self) -> &LirProgram {
        match self {
            BuildProduct::Project(p) => &p.final_program,
            BuildProduct::Script(a) => &a.lir_program,
        }
    }

    fn into_lir_program_with_inlining(
        self,
        optimization_level: OptimizationLevel,
    ) -> Result<LirProgram, String> {
        let should_inline = matches!(
            optimization_level,
            OptimizationLevel::Balanced | OptimizationLevel::Performance
        );
        if !should_inline {
            return Ok(self.into_lir_program());
        }
        match self {
            BuildProduct::Project(project) => {
                if !project.compiled_artifacts_by_module.is_empty() {
                    let mut merged_mir = merge_canonical_project_mir(&project);
                    karte_mir::inline_mir_program(&mut merged_mir);
                    karte_lir::lower::lower_mir_to_lir(&merged_mir)
                        .map_err(|errs| format!("内联后 LIR 降级失败: {}", errs.join(", ")))
                } else {
                    Ok(project.final_program)
                }
            }
            BuildProduct::Script(mut artifacts) => {
                karte_mir::inline_mir_program(&mut artifacts.mir_program);
                karte_lir::lower::lower_mir_to_lir(&artifacts.mir_program)
                    .map_err(|errs| format!("内联后 LIR 降级失败: {}", errs.join(", ")))
            }
        }
    }

    fn into_lir_program(self) -> LirProgram {
        match self {
            BuildProduct::Project(p) => p.final_program,
            BuildProduct::Script(a) => a.lir_program,
        }
    }

    fn write_outputs(
        &mut self,
        output_dir: &Path,
        emit_mir: bool,
    ) -> Result<BuildOutputPaths, String> {
        fs::create_dir_all(output_dir).map_err(|e| {
            format!(
                "Failed to create output dir {}: {}",
                output_dir.display(),
                e
            )
        })?;

        let lir_path = output_dir.join("main.lir");
        fs::write(&lir_path, self.lir_program().to_ir_string())
            .map_err(|e| format!("Failed to write output {}: {}", lir_path.display(), e))?;

        let mir_path = if emit_mir {
            let mir_dir = output_dir.join("mir");
            if let Err(e) = fs::create_dir_all(&mir_dir) {
                warn!(
                    "Failed to create mir output dir {}: {}",
                    mir_dir.display(),
                    e
                );
                None
            } else {
                let out = mir_dir.join("main.mir");
                match self {
                    BuildProduct::Project(project) => {
                        let entry_artifacts = project
                            .entry_artifacts
                            .as_mut()
                            .ok_or_else(|| "入口模块未被编译，无法生成合并的 MIR".to_string())?;
                        merge_module_artifacts(
                            &project.plan,
                            &project.compiled_artifacts_by_module,
                            entry_artifacts,
                        );
                        let canonical_mir = canonical_mir_program(&entry_artifacts.mir_program);
                        if let Err(e) = fs::write(&out, canonical_mir.to_ir_string()) {
                            warn!("Failed to write merged MIR file {}: {}", out.display(), e);
                            None
                        } else {
                            Some(out)
                        }
                    }
                    BuildProduct::Script(artifacts) => {
                        let canonical_mir = canonical_mir_program(&artifacts.mir_program);
                        if let Err(e) = fs::write(&out, canonical_mir.to_ir_string()) {
                            warn!("Failed to write MIR file {}: {}", out.display(), e);
                            None
                        } else {
                            Some(out)
                        }
                    }
                }
            }
        } else {
            None
        };

        Ok(BuildOutputPaths { lir_path, mir_path })
    }
}

fn create_progress_bar(
    total_modules: usize,
    layer_count: usize,
    progress: bool,
) -> Option<Arc<ProgressBar>> {
    if !progress {
        return None;
    }

    let pb = ProgressBar::new(total_modules as u64);

    // Compute adaptive sections so the template scales with any terminal width.
    let term_width = get_terminal_width();
    let reserved = 48usize;
    let max_bar = 80usize;
    let min_bar = 20usize;
    let avail = term_width.saturating_sub(reserved);
    let bar_len = std::cmp::min(max_bar, std::cmp::max(min_bar, avail));

    // Allow the message line to grow on larger screens but stay bounded.
    let msg_reserved = 12usize;
    let min_msg = 24usize;
    let max_msg = 120usize;
    let msg_avail = term_width.saturating_sub(msg_reserved);
    let msg_width = std::cmp::min(max_msg, std::cmp::max(min_msg, msg_avail));

    let template = format!(
        "{{prefix:.bold.cyan}}\n  {{spinner:.green}} [{{elapsed_precise}}<{{eta_precise}}] \
             {{bar:{bar_len}.bright_cyan/bright_blue}} {{percent:>3}}% \
             ({{human_pos}}/{{human_len}}) {{per_sec:>7}}\n  -> {{msg:<{msg_width}!}}",
        bar_len = bar_len,
        msg_width = msg_width,
    );

    let style = ProgressStyle::with_template(&template)
        .expect("进度条模板格式应该有效")
        .progress_chars("█▓░")
        .tick_strings(&["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"]);

    pb.set_style(style);
    pb.set_draw_target(ProgressDrawTarget::stderr_with_hz(30));
    pb.enable_steady_tick(std::time::Duration::from_millis(120));
    pb.set_prefix(format!("Layer 1/{}", std::cmp::max(1, layer_count)));
    pb.set_message("初始化构建计划");
    Some(Arc::new(pb))
}

fn compile_script_entry(
    entry_path: &Path,
    optimization_level: OptimizationLevel,
    verbose: u8,
) -> Result<CompilationArtifacts, String> {
    let path_str = entry_path
        .to_str()
        .ok_or_else(|| "入口文件路径不是有效的 UTF-8".to_string())?;
    compile_entry_file(path_str, optimization_level, verbose > 0, ParserMode::Script)
        .map_err(|e| e.to_string())
}

fn build_project_product(
    context: ProjectBuildContext,
    optimization_level: OptimizationLevel,
    verbose: u8,
    progress: bool,
    announce: bool,
) -> Result<BuildProduct, String> {
    if announce {
        println!("构建计划: {} 个模块", context.total_modules());
        if verbose > 0 {
            for module in &context.plan.sequence {
                println!("  - {}", module);
            }
        }
        println!("分层调度: {} 层", context.layer_count());
    }

    let progress_bar =
        create_progress_bar(context.total_modules(), context.layer_count(), progress);
    let project =
        compile_project_with_context(&context, optimization_level, verbose > 0, progress_bar)?;

    if announce {
        println!("构建完成！");
    }

    Ok(BuildProduct::Project(project))
}

fn build_script_product(
    entry_path: &Path,
    optimization_level: OptimizationLevel,
    verbose: u8,
    announce: bool,
) -> Result<BuildProduct, String> {
    if announce {
        println!("脚本构建: {}", entry_path.display());
    }
    let artifacts = compile_script_entry(entry_path, optimization_level, verbose)?;
    if announce {
        println!("构建完成！");
    }
    Ok(BuildProduct::Script(artifacts))
}

fn build_product_for_entry(
    entry_path: &Path,
    input: BuildInput,
    optimization_level: OptimizationLevel,
    verbose: u8,
    progress: bool,
    announce: bool,
) -> Result<BuildProduct, String> {
    match input {
        BuildInput::Project(context) => {
            build_project_product(context, optimization_level, verbose, progress, announce)
        }
        BuildInput::Script => {
            build_script_product(entry_path, optimization_level, verbose, announce)
        }
        BuildInput::AutoDetect => {
            if let Some(context) = ProjectBuildContext::try_new(entry_path)? {
                build_project_product(context, optimization_level, verbose, progress, announce)
            } else {
                build_script_product(entry_path, optimization_level, verbose, announce)
            }
        }
    }
}

pub fn execute_lir(
    lir_program: &LirProgram,
    verbose: u8,
    emit_asm: bool,
) -> Result<i64, Box<dyn std::error::Error>> {
    if verbose > 0 {
        println!("\n--- Executing LIR ---");
    }

    // 始终尝试使用 JIT 执行
    if verbose > 0 {
        println!(
            "entry: {}",
            lir_program
                .main_function
                .as_ref()
                .map_or("<none>".to_string(), |f| f.clone())
        );
        println!("尝试使用 JIT 执行...");
    }

    match ProfessionalExecutor::new_with_jit(verbose > 0) {
        Ok(mut executor) => {
            if verbose > 0 {
                println!("使用JIT执行器");
            }
            if emit_asm {
                executor.enable_asm_dump();
            }
            match executor.execute_with_jit(lir_program) {
                Ok(exit_code) => {
                    if emit_asm {
                        executor.dump_asm();
                    }
                    println!("JIT执行完成，退出码: {}", exit_code);
                    Ok(exit_code)
                }
                Err(err) => Err(format!("JIT执行失败: {}", err).into()),
            }
        }
        Err(err) => Err(format!("无法创建JIT执行器: {}", err).into()),
    }
}

pub fn capture_heap_stats() -> HeapStats {
    let mut stats = HeapStats::default();
    ffi::karte_jit_runtime_heap_stats(&mut stats as *mut _);
    stats
}

pub fn print_heap_stats(context: &str, target: &str, before: HeapStats, after: HeapStats) {
    println!("[heap][{}] {}", context, target);
    println!(
        "  active_allocations: {} -> {} (Δ{})",
        before.active_allocations,
        after.active_allocations,
        delta_u64(after.active_allocations, before.active_allocations)
    );
    println!(
        "  rc_tracked_objects: {} -> {} (Δ{})",
        before.rc_tracked_objects,
        after.rc_tracked_objects,
        delta_u64(after.rc_tracked_objects, before.rc_tracked_objects)
    );
    println!(
        "  retain/release ops: +{}/+{} (rc_zero Δ {})",
        delta_u64(after.total_retain_ops, before.total_retain_ops),
        delta_u64(after.total_release_ops, before.total_release_ops),
        delta_u64(after.rc_zero_releases, before.rc_zero_releases)
    );
    println!(
        "  bytes_in_use: {} -> {} (Δ{})",
        before.bytes_in_use,
        after.bytes_in_use,
        delta_usize(after.bytes_in_use, before.bytes_in_use)
    );
}

fn delta_u64(after: u64, before: u64) -> i128 {
    after as i128 - before as i128
}

fn delta_usize(after: usize, before: usize) -> i128 {
    after as i128 - before as i128
}

pub fn write_content_creating_parent<P: AsRef<Path>>(path: P, content: &str) -> io::Result<()> {
    let path_ref = path.as_ref();
    if let Some(parent) = path_ref.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    fs::write(path_ref, content)
}

pub fn process_file(
    filename: &str,
    optimization_level: OptimizationLevel,
    verbose: u8,
    emit_lir: bool,
    output_file: Option<&str>,
    heap_stats: bool,
    mode: ParserMode,
    mode_is_explicit: bool,
    emit_asm: bool,
) -> Result<i64, Box<dyn std::error::Error>> {
    let entry_path = Path::new(filename);
    let project_context = ProjectBuildContext::try_new(entry_path)
        .map_err(|e| io::Error::new(io::ErrorKind::Other, e))?;

    let build_input = if let Some(context) = project_context {
        if mode != ParserMode::Project {
            if mode_is_explicit {
                return Err(format!(
                    "检测到 `{}` 位于 Karte 项目中，但指定了 --mode script；请改用 --mode project",
                    filename
                )
                .into());
            } else {
                println!(
                    "ℹ️  检测到项目结构，自动切换到 project 模式编译 `{}`",
                    filename
                );
            }
        }
        BuildInput::Project(context)
    } else {
        if mode == ParserMode::Project {
            if mode_is_explicit {
                return Err(format!(
                    "`{}` 看起来是独立脚本，无法使用 --mode project；请省略该参数或使用 --mode script",
                    filename
                )
                .into());
            } else {
                println!("ℹ️  `{}` 不在项目中，自动切换到 script 模式", filename);
            }
        }
        BuildInput::Script
    };

    let progress = matches!(build_input, BuildInput::Project(_));
    let build_product = build_product_for_entry(
        entry_path,
        build_input,
        optimization_level,
        verbose,
        progress,
        false,
    )
    .map_err(|e| io::Error::new(io::ErrorKind::Other, e))?;

    let mut lir_program = build_product
        .into_lir_program_with_inlining(optimization_level)
        .map_err(|e| io::Error::new(io::ErrorKind::Other, e))?;
    let before_stats = heap_stats.then_some(capture_heap_stats());

    if let Some(output_path) = output_file {
        let lir_code = lir_program.to_ir_string();
        write_content_creating_parent(output_path, &lir_code)?;
        println!("LIR代码已输出到: {}", output_path);
    }

    // 先运行优化 pipeline，再输出/执行
    let mut pipeline = karte_lir::OptimizationPipeline::new(optimization_level);
    pipeline
        .optimize(&mut lir_program)
        .map_err(|errors| -> Box<dyn std::error::Error> {
            format!("LIR优化失败: {}", errors.join(", ")).into()
        })?;

    let exit_code = if emit_lir {
        // 在 pipeline 之后输出优化过的 LIR
        println!("{}", lir_program.to_ir_string());
        0
    } else {
        execute_lir(&lir_program, verbose, emit_asm)?
    };

    if let Some(before) = before_stats {
        let after = capture_heap_stats();
        print_heap_stats("file", filename, before, after);
    }

    Ok(exit_code)
}

/// 从 karte-stdlib/gc.karte 中提取函数定义（去掉 main），拼接到用户源码前面
fn inject_gc_functions(user_source: &str, gc_mode: &str) -> String {
    // 只有 karte GC 模式才注入
    if gc_mode != "karte" {
        return user_source.to_string();
    }

    // 尝试读取 karte-stdlib/gc.karte
    let gc_path = std::path::Path::new("karte-stdlib/gc.karte");
    if !gc_path.exists() {
        // 尝试相对于可执行文件的路径
        if let Ok(exe_path) = std::env::current_exe() {
            if let Some(parent) = exe_path.parent() {
                let alt_path = parent.join("../../karte-stdlib/gc.karte");
                if !alt_path.exists() {
                    eprintln!("警告: 找不到 karte-stdlib/gc.karte，跳过 GC 注入");
                    return user_source.to_string();
                }
            }
        }
        return user_source.to_string();
    }

    match fs::read_to_string(gc_path) {
        Ok(gc_source) => {
            // 提取 fn main 之前的所有内容（函数定义）
            let gc_fns = if let Some(main_pos) = gc_source.find("fn main()") {
                &gc_source[..main_pos]
            } else {
                &gc_source
            };
            format!("{}\n{}", gc_fns.trim(), user_source)
        }
        Err(e) => {
            eprintln!("警告: 读取 gc.karte 失败: {}，跳过 GC 注入", e);
            user_source.to_string()
        }
    }
}

/// AOT 编译: 将 Karte 源码编译为独立可执行文件
pub fn aot_compile(
    input: &str,
    output_path: &str,
    optimization_level: OptimizationLevel,
    mode: ParserMode,
    mode_is_explicit: bool,
    verbose: u8,
    target: karte_aot::AotTarget,
    gc_mode: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::PermissionsExt;

    let entry_path = Path::new(input);

    // 检测是否为项目文件：如果输入是文件且位于 Karte 项目中，走模块系统编译路径
    let mut lir_program = if entry_path.exists() && entry_path.is_file() {
        let project_context = ProjectBuildContext::try_new(entry_path)
            .map_err(|e| io::Error::new(io::ErrorKind::Other, e))?;

        if let Some(context) = project_context {
            // 项目模式：走模块系统编译（与 process_file 相同路径）
            if mode != ParserMode::Project {
                if mode_is_explicit {
                    return Err(format!(
                        "检测到 `{}` 位于 Karte 项目中，但指定了 --mode script；请改用 --mode project",
                        input
                    ).into());
                } else {
                    println!(
                        "\u{2139}\u{fe0f}  检测到项目结构，自动切换到 project 模式编译 `{}`",
                        input
                    );
                }
            }

            let build_product = build_product_for_entry(
                entry_path,
                BuildInput::Project(context),
                optimization_level,
                verbose,
                false,
                false,
            ).map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;

            build_product
                .into_lir_program_with_inlining(optimization_level)
                .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?
        } else {
            // 非项目文件：走单文件编译路径
            if mode == ParserMode::Project {
                if mode_is_explicit {
                    return Err(format!(
                        "`{}` 看起来是独立脚本，无法使用 --mode project；请省略该参数或使用 --mode script",
                        input
                    ).into());
                } else {
                    println!("\u{2139}\u{fe0f}  `{}` 不在项目中，自动切换到 script 模式", input);
                }
            }

            let source = fs::read_to_string(input)?;
            let source = inject_gc_functions(&source, gc_mode);
            compile_to_lir(&source, "aot", optimization_level, verbose > 0, mode)?
        }
    } else {
        // 内联表达式：走单文件编译路径
        let source = inject_gc_functions(input, gc_mode);
        compile_to_lir(&source, "aot", optimization_level, verbose > 0, mode)?
    };

    // 设置目标架构（让 LIR pipeline 使用正确的调用约定）
    let target_str = match target {
        karte_aot::AotTarget::X86_64 => "x86_64",
        karte_aot::AotTarget::AArch64 => "aarch64",
        karte_aot::AotTarget::Riscv64 => "riscv64",
    };
    lir_program.set_target(target_str.to_string());

    // 优化
    let mut pipeline = karte_lir::OptimizationPipeline::new(optimization_level);
    pipeline.optimize(&mut lir_program).map_err(|errors| -> Box<dyn std::error::Error> {
        format!("LIR优化失败: {}", errors.join(", ")).into()
    })?;

    if verbose > 0 {
        eprintln!("AOT: LIR 优化完成, {} 个函数", lir_program.functions.len());
    }

    // AOT 编译
    let aot_compiler = karte_aot::AotCompiler::new(verbose > 0).with_target(target);
    let binary = aot_compiler.compile_to_bytes(&mut lir_program)
        .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;

    // 写入输出文件
    fs::write(output_path, &binary)?;

    // 设置可执行权限
    let perms = std::fs::Permissions::from_mode(0o755);
    fs::set_permissions(output_path, perms)?;

    println!("AOT: 已生成可执行文件: {} ({} 字节)", output_path, binary.len());

    Ok(())
}

/// 从 HIR AST 中收集所有 `FunctionDef` 的参数类型注解（补充 MIR 中的参数类型信息）
fn collect_hir_fn_param_types(
    expr: &karte_hir::Expr,
    out: &mut HashMap<String, Vec<Option<karte_hir::Type>>>,
) {
    if let karte_hir::Expr::Block {
        statements,
        final_expr,
        ..
    } = expr
    {
        for stmt in statements {
            if let karte_hir::Statement::FunctionDef {
                name,
                params,
                body,
                ..
            } = stmt
            {
                let tys = params.iter().map(|p| p.type_annotation.clone()).collect();
                out.insert(name.clone(), tys);
                collect_hir_fn_param_types(body, out);
            }
        }
        if let Some(fe) = final_expr {
            collect_hir_fn_param_types(fe, out);
        }
    }
}

/// 端到端纯 Rust 编译管线：Karte 源码 -> Lexer -> Parser+TypeChecker -> MIR -> GIR -> verify -> optimize -> PTX / SPIR-V
pub fn compile_karte_source_to_gpu(
    source: &str,
    mode: ParserMode,
    target: karte_gpu::GpuTarget,
    opts: &karte_gpu::GpuCompileOptions,
) -> Result<(karte_gir::GirProgram, karte_gpu::GpuCompiledOutput), Box<dyn std::error::Error>> {
    // 1. 词法分析
    let (tokens, lex_diag) = karte_lexer::tokenize(source);
    if lex_diag.has_errors() {
        return Err(format!("词法错误: {:?}", lex_diag.diagnostics).into());
    }

    // 2. 语法分析 + 严格类型与效应检查（含 kernel fn 必须纯 <> 检查）
    let (parse_opt, parse_diag) = karte_parser::parse_with_type_check(&tokens, mode, None);
    if parse_diag.has_errors() {
        return Err(format!("语法/类型检查错误: {:?}", parse_diag.diagnostics).into());
    }
    let parse_result = parse_opt.ok_or("解析失败：未产生 AST")?;

    if parse_result.kernel_functions.is_empty() {
        return Err("未找到 GPU kernel 函数（使用 'kernel fn' 语法声明）".into());
    }

    // 3. 收集 HIR 函数参数类型注解
    let mut hir_param_types: HashMap<String, Vec<Option<karte_hir::Type>>> = HashMap::new();
    collect_hir_fn_param_types(parse_result.expr(), &mut hir_param_types);

    // 4. HIR -> MIR 直接降级（绕过 CPU LIR！注册 GPU 内建函数名）
    let mir_options = karte_mir::lower::LoweringOptions {
        known_functions: karte_gir::gpu_builtin_function_names(),
        module_context: Some(parse_result.module_context.clone()),
        expr_types: parse_result.expr_types.clone(),
    };
    let mir_program = karte_mir::lower::lower_expr_to_mir_with_options(parse_result.expr(), mir_options)
        .map_err(|errs| format!("MIR 降级失败: {}", errs.join("; ")))?;

    // 5. MIR -> GIR -> verify -> optimize -> PTX / SPIR-V
    let result = karte_gpu::compile_mir_kernels(
        &mir_program,
        &parse_result.kernel_functions,
        &hir_param_types,
        target,
        opts,
    )
    .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;

    Ok(result)
}

/// GPU 编译：将 kernel fn 编译为指定目标（PTX 或 SPIR-V）
pub fn gpu_compile_target(
    input: &str,
    output: Option<&str>,
    optimization_level: OptimizationLevel,
    mode: ParserMode,
    verbose: u8,
    target: karte_gpu::GpuTarget,
) -> Result<(), Box<dyn std::error::Error>> {
    let source = if Path::new(input).exists() {
        fs::read_to_string(input)?
    } else {
        input.to_string()
    };

    let opts = karte_gpu::GpuCompileOptions {
        optimize: optimization_level != OptimizationLevel::Debug,
        verify: true,
        unroll_factor: 4,
        block_size: None,
        tile_config: None,
    };

    let (gir_program, compiled) = compile_karte_source_to_gpu(&source, mode, target, &opts)?;

    if verbose > 0 {
        eprintln!(
            "GPU: 编译完成 {} 个 kernel (MIR -> GIR -> verify -> {:?})",
            gir_program.kernels.len(),
            target
        );
    }

    match (compiled, output) {
        (karte_gpu::GpuCompiledOutput::Ptx(ptx_text), Some(path)) => {
            fs::write(path, &ptx_text)?;
            println!(
                "PTX 已写入 {} ({} 字节, {} kernel)",
                path,
                ptx_text.len(),
                gir_program.kernels.len()
            );
        }
        (karte_gpu::GpuCompiledOutput::Ptx(ptx_text), None) => {
            print!("{}", ptx_text);
        }
        (karte_gpu::GpuCompiledOutput::Spirv(words), Some(path)) => {
            let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
            fs::write(path, &bytes)?;
            println!(
                "SPIR-V 已写入 {} ({} 字节, {} kernel)",
                path,
                bytes.len(),
                gir_program.kernels.len()
            );
        }
        (karte_gpu::GpuCompiledOutput::Spirv(words), None) => {
            let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
            io::stdout().write_all(&bytes)?;
        }
    }

    Ok(())
}

/// GPU 编译（向后兼容入口）：将 kernel fn 编译为 PTX 文本
pub fn gpu_compile(
    input: &str,
    output: Option<&str>,
    optimization_level: OptimizationLevel,
    mode: ParserMode,
    verbose: u8,
    sm_version: (u32, u32),
) -> Result<(), Box<dyn std::error::Error>> {
    gpu_compile_target(
        input,
        output,
        optimization_level,
        mode,
        verbose,
        karte_gpu::GpuTarget::Ptx {
            sm_major: sm_version.0,
            sm_minor: sm_version.1,
        },
    )
}

#[cfg(test)]
mod gpu_cli_tests {
    use super::*;

    #[test]
    fn test_cli_compile_karte_source_to_ptx_and_spirv() {
        let src = r#"
kernel fn saxpy(a: f32, x: [f32], y: [f32], out: [f32], n: number) -> () {
    let i = thread_global_id();
    if i < n {
        out[i] = a * x[i] + y[i];
    } else {
        ()
    }
}
0
"#;
        let opts = karte_gpu::GpuCompileOptions::default();

        let (gir_ptx, out_ptx) = compile_karte_source_to_gpu(
            src,
            ParserMode::Script,
            karte_gpu::GpuTarget::Ptx { sm_major: 8, sm_minor: 0 },
            &opts,
        )
        .expect("CLI PTX compile should succeed");
        assert_eq!(gir_ptx.kernels.len(), 1);
        let ptx = out_ptx.as_ptx().unwrap();
        assert!(ptx.contains(".target sm_80\n"));
        assert!(ptx.contains(".entry saxpy("));
        assert!(ptx.contains(".param .f32 %param_0"));
        assert!(ptx.contains("mul.f32"));
        assert!(ptx.contains("add.f32"));

        let (_, out_spv) = compile_karte_source_to_gpu(
            src,
            ParserMode::Script,
            karte_gpu::GpuTarget::Spirv,
            &opts,
        )
        .expect("CLI SPIR-V compile should succeed");
        let words = out_spv.as_spirv().unwrap();
        assert_eq!(words[0], 0x07230203);
    }
}


pub fn process_expression(
    input: &str,
    optimization_level: OptimizationLevel,
    verbose: u8,
    emit_lir: bool,
    output_file: Option<&str>,
    heap_stats: bool,
    mode: ParserMode,
    emit_asm: bool,
) -> Result<i64, Box<dyn std::error::Error>> {
    let mut lir_program = compile_to_lir(input, "input", optimization_level, verbose > 0, mode)?;
    let before_stats = heap_stats.then_some(capture_heap_stats());

    if let Some(output_path) = output_file {
        let lir_code = lir_program.to_ir_string();
        write_content_creating_parent(output_path, &lir_code)?;
        println!("LIR代码已输出到: {}", output_path);
    }

    // 先运行优化 pipeline，再输出/执行
    let mut pipeline = karte_lir::OptimizationPipeline::new(optimization_level);
    pipeline
        .optimize(&mut lir_program)
        .map_err(|errors| -> Box<dyn std::error::Error> {
            format!("LIR优化失败: {}", errors.join(", ")).into()
        })?;

    let exit_code = if emit_lir {
        // 在 pipeline 之后输出优化过的 LIR
        println!("{}", lir_program.to_ir_string());
        0
    } else {
        execute_lir(&lir_program, verbose, emit_asm)?
    };

    if let Some(before) = before_stats {
        let after = capture_heap_stats();
        print_heap_stats("expression", "input", before, after);
    }

    Ok(exit_code)
}

pub fn run_repl(optimization_level: OptimizationLevel, verbose: u8) {
    println!("Karte REPL (JIT 执行)");
    println!("当前优化级别: {:?}", optimization_level);
    println!();
    println!("支持的功能:");
    println!("  - 基础运算: 1 + 2 * 3");
    println!("  - 变量绑定: let x = 5; x + 10");
    println!("  - 函数定义: let f = |x| x * 2; f(5)");
    println!("  - 布尔类型: true, false");
    println!("  - 条件表达式: if true then 42 else 0");
    println!("  - 循环表达式: while false do 42");
    println!("  - 加法类型: Some(42), None");
    println!("  - 模式匹配: match Some(42) {{ Some(x) -> x, None -> 0 }}");
    println!("  - 结构体: struct Point {{ x: number, y: number }}");
    println!("输入表达式进行计算，输入 'quit' 或 'exit' 退出");
    println!("你也可以传入文件名作为参数来执行文件: karte run filename.karte");
    println!("使用 --help 查看所有选项");
    println!();

    loop {
        print!("> ");
        // 刷新stdout，忽略错误（在REPL中不是致命错误）
        let _ = io::stdout().flush();

        let mut input = String::new();
        match io::stdin().read_line(&mut input) {
            Ok(_) => {
                let input = input.trim();

                if input.is_empty() {
                    continue;
                }

                if input == "quit" || input == "exit" {
                    println!("再见！");
                    break;
                }

                if input.starts_with("load ") {
                    let filename = input.strip_prefix("load ").expect("已检查前缀存在").trim();
                    if let Err(err) = process_file(
                        filename,
                        optimization_level,
                        verbose,
                        false,
                        None,
                        false,
                        ParserMode::Script,
                        true,
                        false,
                    ) {
                        error!("Error reading file '{}': {}", filename, err);
                    }
                    continue;
                }

                if let Err(err) = process_expression(
                    input,
                    optimization_level,
                    verbose,
                    false,
                    None,
                    false,
                    ParserMode::Script,
                    false,
                ) {
                    error!("Error: {}", err);
                }
            }
            Err(error) => {
                error!("Error reading input: {}", error);
                break;
            }
        }
    }
}

pub fn build_project(
    entry_path: &str,
    output_dir: &str,
    optimization_level: OptimizationLevel,
    verbose: u8,
    emit_mir: bool,
    progress: bool,
) -> Result<(), String> {
    let entry_path = Path::new(entry_path);
    let output_dir_path = Path::new(output_dir);
    let mut build_product = build_product_for_entry(
        entry_path,
        BuildInput::AutoDetect,
        optimization_level,
        verbose,
        progress,
        true,
    )?;

    let BuildOutputPaths { lir_path, mir_path } =
        build_product.write_outputs(output_dir_path, emit_mir)?;

    println!("输出文件: {}", lir_path.display());
    if let Some(mir) = mir_path {
        println!("Wrote MIR to {}", mir.display());
    }

    Ok(())
}

/// 使用自定义 Pass 管线优化代码
pub fn optimize_with_pipeline(
    input: &str,
    pipeline: &str,
    output: Option<&str>,
    debug: bool,
    verbose: u8,
) -> Result<(), String> {
    use karte_ir_codec::{IrDisplay, IrParse};
    use karte_lir::{LirProgram, OptimizationPipeline};
    use std::fs;

    // 读取输入文件
    let content = fs::read_to_string(input).map_err(|e| format!("读取文件失败: {}", e))?;

    // 解析LIR
    let mut program =
        LirProgram::parse_ir(&content).map_err(|e| format!("解析LIR失败: {:?}", e))?;

    if verbose > 0 {
        println!("输入文件: {}", input);
        println!("Pass管线: {}", pipeline);
    }

    // 使用自定义管线优化
    let stats = OptimizationPipeline::optimize_with_custom_pipeline(&mut program, pipeline, debug)
        .map_err(|errors| format!("优化失败: {}", errors.join(", ")))?;

    // 打印统计信息
    if verbose > 0 || debug {
        println!("\n=== 优化统计 ===");
        println!("优化前指令数: {}", stats.instructions_before);
        println!("优化后指令数: {}", stats.instructions_after);
        println!(
            "指令减少: {}",
            stats.instructions_before as i64 - stats.instructions_after as i64
        );
        println!("执行的Pass数: {}", stats.passes_executed);
        println!("成功优化Pass数: {}", stats.changed_passes);
        println!("总耗时: {}ms", stats.total_time_ms);
    }

    // 输出结果
    let output_content = program.to_ir_string();

    if let Some(output_path) = output {
        write_content_creating_parent(output_path, &output_content)
            .map_err(|e| format!("写入输出文件失败: {}", e))?;
        println!("\n优化后的LIR已写入: {}", output_path);
    } else {
        println!("\n=== 优化后的LIR ===");
        println!("{}", output_content);
    }

    Ok(())
}
