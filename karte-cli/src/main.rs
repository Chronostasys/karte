use clap::{Parser, Subcommand, ValueEnum};
// runtime/execution and progress utilities moved to `runner` module
use karte_ir_codec::IrParse;
use karte_lir::optimization_pipeline::OptimizationLevel;
#[cfg(test)]
use karte_lir::LirFunction;
use karte_lir::LirProgram;
use karte_mir::MirProgram;
use karte_module_system::lower_mir_to_unoptimized_lir;
use karte_parser::ParserMode;
use log::error;
use std::fs;
use std::path::Path;

#[derive(Parser)]
#[command(name = "karte")]
#[command(about = "Karte 编程语言编译器")]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,

    /// 优化级别
    #[arg(short, long, value_enum, default_value_t = OptimizationArg::Balanced)]
    optimization: OptimizationArg,

    /// 显示详细的编译过程 (-v 基本信息/-vv 详细/-vvv 全部)
    #[arg(short, long, action = clap::ArgAction::Count)]
    verbose: u8,

    /// 解析模式 (script/project)
    #[arg(long, value_enum)]
    mode: Option<ModeArg>,

    /// 只输出LIR代码，不执行
    #[arg(long)]
    emit_lir: bool,

    /// 输出LIR到指定文件
    #[arg(long)]
    output: Option<String>,

    /// 在执行后输出 heap/RC 统计信息
    #[arg(long)]
    heap_stats: bool,

    /// 输出 JIT 生成的机器码反汇编
    #[arg(long)]
    emit_asm: bool,

    /// 输入文件或表达式
    input: Option<String>,
}

#[derive(Subcommand)]
enum Commands {
    /// 编译并运行Karte代码
    Run {
        /// 输入文件或表达式
        input: Option<String>,

        /// 解析模式 (script/project)
        #[arg(long, value_enum)]
        mode: Option<ModeArg>,

        /// 只输出LIR代码，不执行
        #[arg(long)]
        emit_lir: bool,

        /// 输出LIR到指定文件
        #[arg(long)]
        output: Option<String>,

        /// 在执行后输出 heap/RC 统计信息
        #[arg(long)]
        heap_stats: bool,

        /// 输出 JIT 生成的机器码反汇编
        #[arg(long)]
        emit_asm: bool,
    },

    /// 运行LIR文件
    Execute {
        /// LIR文件路径
        input: String,
        /// IR阶段 (默认 LIR)
        #[arg(long, value_enum, default_value_t = IrStage::Lir)]
        stage: IrStage,
    },

    /// 交互式模式
    Repl,

    /// 构建项目（支持增量编译与并发调度）
    Build {
        /// 入口文件
        input: String,

        /// 输出目录
        #[arg(short, long, default_value = "target")]
        output_dir: String,

        /// 并发编译任务数 (默认: CPU核心数)
        #[arg(short = 'j', long)]
        jobs: Option<usize>,
        /// 输出中间 MIR 文件到 output_dir/mir
        #[arg(long)]
        emit_mir: bool,
        /// 安静模式，不显示进度条
        #[arg(long)]
        quiet: bool,
    },

    /// 列出所有可用的优化 Pass
    ListPasses,

    /// 使用自定义 Pass 管线优化代码
    Optimize {
        /// 输入文件
        input: String,

        /// Pass 管线 (逗号分隔)，例如: "cfg,def-use,dce,print-ir"
        #[arg(short, long)]
        pipeline: String,

        /// 输出文件
        #[arg(short, long)]
        output: Option<String>,

        /// 启用调试模式（打印管线信息）
        #[arg(long)]
        debug: bool,
    },

    /// AOT 编译：生成独立可执行文件（不依赖 glibc）
    Aot {
        /// 输入文件
        input: String,

        /// 输出文件名
        #[arg(short, long)]
        output: Option<String>,

        /// 解析模式 (script/project)
        #[arg(long, value_enum)]
        mode: Option<ModeArg>,

        /// 目标架构 (x86_64/riscv64)
        #[arg(long, default_value = "x86_64")]
        target: String,

        /// GC 模式 (runtime=使用内置bump allocator, karte=使用karte实现的GC)
        #[arg(long, default_value = "runtime")]
        gc: String,
    },

    /// GPU 编译：将 kernel fn 编译为 PTX 或 SPIR-V
    GpuCompile {
        /// 输入文件
        input: String,

        /// 输出文件名（不指定则打印到 stdout）
        #[arg(short, long)]
        output: Option<String>,

        /// 解析模式 (script/project)
        #[arg(long, value_enum)]
        mode: Option<ModeArg>,

        /// 目标后端: ptx / nvidia / cuda 或 spirv / opencl / amd
        #[arg(long, default_value = "ptx")]
        backend: String,

        /// 目标 SM 版本 (如 sm_80, sm_90; 仅 PTX 后端生效)
        #[arg(long, default_value = "sm_80")]
        target: String,
    },

    /// GPU JIT: 从 stdin 读取 GIR JSON，输出目标代码到 stdout
    GpuJit {
        /// GPU 后端: nvidia (PTX) / opencl (OpenCL C) / auto (自动检测)
        #[arg(long, default_value = "auto")]
        backend: String,

        /// 目标 (NVIDIA: sm_80, sm_90, sm_120; AMD: gfx906, gfx1030, gfx1100; auto: 自动检测)
        #[arg(long)]
        target: Option<String>,

        /// 输出格式: text (PTX/OpenCL C 源码文本)
        #[arg(long, default_value = "text")]
        output_format: String,

        /// block size (用于 autotuning 时的覆盖)
        #[arg(long)]
        block_size: Option<usize>,

        /// 是否禁用优化 pass
        #[arg(long)]
        no_optimize: bool,
    },
}

#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, ValueEnum, Debug)]
enum ModeArg {
    Script,
    Project,
}

impl From<ModeArg> for ParserMode {
    fn from(arg: ModeArg) -> Self {
        match arg {
            ModeArg::Script => ParserMode::Script,
            ModeArg::Project => ParserMode::Project,
        }
    }
}

/// 解析 SM 版本字符串 (如 "sm_80" → (8, 0), "sm_120" → (12, 0))
fn parse_sm_version(s: &str) -> (u32, u32) {
    if let Some(num) = s.strip_prefix("sm_") {
        if num.len() >= 2 {
            // 最后一位是 minor，其余是 major
            // "80" → major=8, minor=0; "120" → major=12, minor=0; "89" → major=8, minor=9
            let split = num.len() - 1;
            let major = num[..split].parse::<u32>().unwrap_or(8);
            let minor = num[split..].parse::<u32>().unwrap_or(0);
            return (major, minor);
        }
    }
    (8, 0) // 默认 SM 8.0 (A100)
}

#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, ValueEnum)]
enum OptimizationArg {
    Debug,
    Fast,
    Balanced,
    Performance,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
enum IrStage {
    Mir,
    Lir,
}

impl IrStage {
    fn label(self) -> &'static str {
        match self {
            IrStage::Mir => "MIR",
            IrStage::Lir => "LIR",
        }
    }

    fn default_extension(self) -> &'static str {
        match self {
            IrStage::Mir => "mir",
            IrStage::Lir => "lir",
        }
    }
}

impl From<OptimizationArg> for OptimizationLevel {
    fn from(opt: OptimizationArg) -> Self {
        match opt {
            OptimizationArg::Debug => OptimizationLevel::Debug,
            OptimizationArg::Fast => OptimizationLevel::Fast,
            OptimizationArg::Balanced => OptimizationLevel::Balanced,
            OptimizationArg::Performance => OptimizationLevel::Performance,
        }
    }
}

fn parse_ir_content<T: IrParse>(
    content: &str,
    stage_label: &str,
) -> Result<T, Box<dyn std::error::Error>> {
    T::parse_ir(content).map_err(|err| format!("解析{} IR失败: {}", stage_label, err).into())
}

fn load_ir_for_execution(
    filename: &str,
    stage: IrStage,
    optimization_level: OptimizationLevel,
    verbose: u8,
) -> Result<LirProgram, Box<dyn std::error::Error>> {
    if verbose > 0 {
        println!("Loading {} from: {}", stage.label(), filename);
    }

    let content = fs::read_to_string(filename)?;

    let mut lir_program = match stage {
        IrStage::Lir => {
            if verbose > 0 {
                println!("解析 LIR...");
            }
            parse_ir_content::<LirProgram>(&content, "LIR")?
        }
        IrStage::Mir => {
            if verbose > 0 {
                println!("解析 MIR...");
            }
            let mir_program = parse_ir_content::<MirProgram>(&content, "MIR")?;
            if verbose > 0 {
                println!("MIR 解析完成，降级到未优化LIR");
            }
            lower_mir_to_unoptimized_lir(&mir_program, verbose > 0)?
        }
    };

    // 智能优化：检测是否需要优化
    if lir_program.contains_virtual_registers() {
        if verbose > 0 {
            println!("检测到虚拟寄存器，应用优化管道...");
        }
        let mut pipeline = karte_lir::OptimizationPipeline::new(optimization_level);
        pipeline
            .optimize(&mut lir_program)
            .map_err(|errors| -> Box<dyn std::error::Error> {
                format!("LIR优化失败: {}", errors.join(", ")).into()
            })?;
        if verbose > 0 {
            println!("优化完成");
        }
    } else {
        if verbose > 0 {
            println!("LIR已优化（仅包含物理寄存器），直接执行");
        }
    }

    Ok(lir_program)
}

fn load_and_execute_ir(
    filename: &str,
    stage: IrStage,
    optimization_level: OptimizationLevel,
    verbose: u8,
) -> Result<i64, Box<dyn std::error::Error>> {
    let lir_program = load_ir_for_execution(filename, stage, optimization_level, verbose)?;
    runner::execute_lir(&lir_program, verbose, false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use karte_module_system::{compile_entry_file, merge_lir_program};
    use std::path::PathBuf;

    #[test]
    fn compile_entry_merges_dependency_functions() {
        let mut entry_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        entry_path.pop();
        entry_path.push("test_project");
        entry_path.push("src");
        entry_path.push("main.karte");

        let artifacts = compile_entry_file(
            entry_path
                .to_str()
                .expect("non-UTF8 path to test project entry"),
            OptimizationLevel::Balanced,
            false,
            ParserMode::Project,
        )
        .expect("project compilation should succeed");

        assert!(
            artifacts
                .mir_program
                .function_symbols
                .values()
                .any(|symbol| symbol == "utils::add"),
            "merged MIR should record canonical dependency functions"
        );
        assert!(
            artifacts.lir_program.functions.contains_key("utils::add"),
            "merged LIR should contain dependency functions"
        );
        assert_eq!(
            artifacts.lir_program.main_function.as_deref(),
            Some("main::main"),
            "entry LIR should retain canonical main function"
        );
    }

    #[test]
    fn merge_lir_program_preserves_main_function() {
        let mut target = LirProgram::new();
        let mut source = LirProgram::new();
        let main_name = "foo.bar::main".to_string();
        let mut function = LirFunction::new(main_name.clone());
        function.parameter_count = 0;
        source.add_function(function);
        source.set_main(main_name.clone());

        merge_lir_program(&mut target, &source);

        assert_eq!(target.main_function.as_deref(), Some(main_name.as_str()));
    }

    #[test]
    fn cli_build_jobs_flag_parses_and_runs_without_global_pool_panic() {
        // 先确保全局 rayon 线程池已被初始化（复现此前 real_main() 先初始化导致 -j panic 的场景）
        rayon::ThreadPoolBuilder::new()
            .stack_size(16 * 1024 * 1024)
            .build_global()
            .ok();

        let cli = Cli::try_parse_from(["karte", "build", "src/main.karte", "-j", "2"])
            .expect("CLI should parse `karte build -j 2`");
        let jobs = match cli.command {
            Some(Commands::Build { jobs, .. }) => jobs,
            _ => panic!("expected Commands::Build"),
        };
        assert_eq!(jobs, Some(2));

        let threads_2 = run_with_rayon_jobs(jobs, || rayon::current_num_threads())
            .expect("run_with_rayon_jobs(Some(2)) should not panic");
        assert_eq!(threads_2, 2);

        let threads_1 = run_with_rayon_jobs(Some(1), || rayon::current_num_threads())
            .expect("run_with_rayon_jobs(Some(1)) should not panic");
        assert_eq!(threads_1, 1);

        let threads_default = run_with_rayon_jobs(None, || rayon::current_num_threads())
            .expect("run_with_rayon_jobs(None) should succeed");
        assert!(threads_default >= 1);
    }
}

/// 🔧 新增：获取环境变量中的JIT设置
// The runner module holds the non-CLI runtime/processing logic.
mod runner;

fn main() {
    // 🔧 修复栈溢出：编译器处理大型源文件时递归深度可能很大（如类型检查、IR 遍历），
    // 默认 8MB 栈不够。使用 16MB 栈大小的线程来运行实际编译逻辑。
    let builder = std::thread::Builder::new()
        .name("karte-compiler".to_string())
        .stack_size(16 * 1024 * 1024); // 16MB

    let handler = builder.spawn(|| -> i32 {
        real_main()
    }).expect("Failed to spawn compiler thread");

    let exit_code = handler.join().expect("Compiler thread panicked");
    if exit_code != 0 {
        std::process::exit(exit_code);
    }
}

/// 在指定的并发线程数下运行任务。
///
/// 若 `jobs` 为 `Some(n)`，则构建一个独立的局部 rayon `ThreadPool`（保留 16MB 线程栈大小），
/// 避免重复调用 `ThreadPoolBuilder::build_global()` 引发 panic。
fn run_with_rayon_jobs<F, R>(jobs: Option<usize>, f: F) -> Result<R, String>
where
    F: FnOnce() -> R + Send,
    R: Send,
{
    match jobs {
        Some(j) => {
            let pool = rayon::ThreadPoolBuilder::new()
                .stack_size(16 * 1024 * 1024)
                .num_threads(j)
                .build()
                .map_err(|e| format!("Failed to create rayon thread pool with {} threads: {}", j, e))?;
            Ok(pool.install(f))
        }
        None => Ok(f()),
    }
}

fn real_main() -> i32 {
    env_logger::init();
    let cli = Cli::parse();

    // 🔧 修复栈溢出：rayon 线程池用于并行编译模块，默认栈太小（8MB）。
    // 设置为 16MB 以支持编译器处理大型递归 AST/IR 数据结构。
    // 若用户通过 `karte build -j <N>` 指定了线程数，则一并配置（并仍在 Build 中用局部线程池隔离）。
    let mut global_pool = rayon::ThreadPoolBuilder::new().stack_size(16 * 1024 * 1024);
    if let Some(Commands::Build { jobs: Some(j), .. }) = &cli.command {
        global_pool = global_pool.num_threads(*j);
    }
    global_pool.build_global().ok(); // 如果已初始化则忽略错误

    let optimization_level = cli.optimization.into();

    let default_mode = cli.mode.map(|m| m.into()).unwrap_or(ParserMode::Script);
    let default_mode_is_explicit = cli.mode.is_some();

    match cli.command {
        Some(Commands::Run {
            input,
            emit_lir,
            output,
            heap_stats,
            mode,
            emit_asm,
        }) => match input {
            Some(ref input_str) => {
                let (mode, mode_is_explicit) = if let Some(m) = mode {
                    (m.into(), true)
                } else if default_mode_is_explicit {
                    (default_mode, true)
                } else {
                    (default_mode, false)
                };
                if Path::new(input_str).exists() {
                    match runner::process_file(
                        input_str,
                        optimization_level,
                        cli.verbose,
                        emit_lir,
                        output.as_deref(),
                        heap_stats,
                        mode,
                        mode_is_explicit,
                        emit_asm,
                    ) {
                        Ok(exit_code) => {
                            std::process::exit(exit_code as i32);
                        }
                        Err(err) => {
                            error!("Error: {}", err);
                            std::process::exit(1);
                        }
                    }
                } else {
                    match runner::process_expression(
                        input_str,
                        optimization_level,
                        cli.verbose,
                        emit_lir,
                        output.as_deref(),
                        heap_stats,
                        mode,
                        emit_asm,
                    ) {
                        Ok(exit_code) => {
                            std::process::exit(exit_code as i32);
                        }
                        Err(err) => {
                            error!("Error: {}", err);
                            std::process::exit(1);
                        }
                    }
                }
            }
            None => {
                runner::run_repl(optimization_level, cli.verbose);
            }
        },
        Some(Commands::Execute { input, stage }) => {
            match load_and_execute_ir(&input, stage, optimization_level, cli.verbose) {
                Ok(exit_code) => {
                    std::process::exit(exit_code as i32);
                }
                Err(err) => {
                    error!("Error: {}", err);
                    std::process::exit(1);
                }
            }
        }
        Some(Commands::Repl) => {
            runner::run_repl(optimization_level, cli.verbose);
        }
        Some(Commands::Build {
            input,
            output_dir,
            jobs,
            emit_mir,
            quiet,
        }) => {
            // Use a local rayon ThreadPool when `-j <N>` is specified so we never panic
            // on re-initializing the global thread pool.
            let build_result = run_with_rayon_jobs(jobs, || {
                runner::build_project(
                    &input,
                    &output_dir,
                    optimization_level,
                    cli.verbose,
                    emit_mir,
                    !quiet,
                )
            })
            .and_then(|res| res);

            if let Err(e) = build_result {
                error!("Build failed: {}", e);
                std::process::exit(1);
            }
        }
        Some(Commands::ListPasses) => {
            use karte_lir::OptimizationPipeline;
            OptimizationPipeline::list_available_passes();
        }
        Some(Commands::Optimize {
            input,
            pipeline,
            output,
            debug,
        }) => {
            if let Err(e) = runner::optimize_with_pipeline(
                &input,
                &pipeline,
                output.as_deref(),
                debug,
                cli.verbose,
            ) {
                error!("Optimization failed: {}", e);
                std::process::exit(1);
            }
        }
        Some(Commands::Aot { input, output, mode, target, gc }) => {
            let aot_mode_is_explicit = mode.is_some();
            let mode = mode.map(|m| m.into()).unwrap_or_else(|| {
                if default_mode_is_explicit { default_mode } else { ParserMode::Script }
            });
            let output_path = output.unwrap_or_else(|| "a.out".to_string());
            let aot_target = match target.as_str() {
                "x86_64" | "x86" => karte_aot::AotTarget::X86_64,
                "riscv64" | "rv64" => karte_aot::AotTarget::Riscv64,
                "aarch64" | "arm64" => karte_aot::AotTarget::AArch64,
                _ => {
                    error!("不支持的目标架构: {} (支持: x86_64, riscv64, aarch64)", target);
                    std::process::exit(1);
                }
            };
            if let Err(e) = runner::aot_compile(&input, &output_path, optimization_level, mode, aot_mode_is_explicit, cli.verbose, aot_target, gc.as_str()) {
                error!("AOT 编译失败: {}", e);
                std::process::exit(1);
            }
        }
        Some(Commands::GpuCompile { input, output, mode, backend, target }) => {
            let mode = mode.map(|m| m.into()).unwrap_or_else(|| {
                if default_mode_is_explicit { default_mode } else { ParserMode::Script }
            });
            let gpu_target = match backend.as_str() {
                "ptx" | "nvidia" | "cuda" => {
                    let (major, minor) = parse_sm_version(&target);
                    karte_gpu::GpuTarget::Ptx { sm_major: major, sm_minor: minor }
                }
                "spirv" | "opencl" | "amd" => karte_gpu::GpuTarget::Spirv,
                other => {
                    error!("未知 GPU 后端: {} (支持: ptx/nvidia/cuda, spirv/opencl/amd)", other);
                    std::process::exit(1);
                }
            };
            match runner::gpu_compile_target(&input, output.as_deref(), optimization_level, mode, cli.verbose, gpu_target) {
                Ok(()) => {}
                Err(e) => {
                    error!("GPU 编译失败: {}", e);
                    std::process::exit(1);
                }
            }
        }
        Some(Commands::GpuJit { backend, target, output_format, block_size, no_optimize }) => {
            use std::io::Read;

            // 从 stdin 读取 GIR JSON
            let mut json_input = String::new();
            if let Err(e) = std::io::stdin().read_to_string(&mut json_input) {
                error!("读取 stdin 失败: {}", e);
                std::process::exit(1);
            }

            // 反序列化 GIR
            let mut gir_program = match karte_gir::json::deserialize_program(&json_input) {
                Ok(p) => p,
                Err(e) => {
                    error!("GIR JSON 反序列化失败: {}", e);
                    std::process::exit(1);
                }
            };

            // 应用优化 pass（除非禁用）
            if !no_optimize {
                // Tile 展开 pass: 将 TileLoad/TileMatmul/TileStore/TileZeros
                // 展开为 SharedLoad/SharedStore + Barrier + FMA 循环
                let tile_expander = karte_gpu::TileExpander::with_default();
                for kernel in &mut gir_program.kernels {
                    let expanded = tile_expander.expand_kernel(kernel);
                    *kernel = expanded;
                }

                // 算子融合 pass: 合并连续 element-wise kernel
                let fusion = karte_gpu::OperatorFusion::new();
                gir_program = fusion.fuse(&gir_program);

                for kernel in &mut gir_program.kernels {
                    karte_gir::VectorizePass::new().optimize(kernel);
                    karte_gir::LoopUnroller::new(4).unroll(kernel);
                    karte_gir::SoftwarePipelinePass::new().optimize(kernel);
                    karte_gir::CsePass::new().optimize(kernel);
                    karte_gir::DcePass::new().optimize(kernel);
                }
            }

            // 覆盖 block_size
            if let Some(bs) = block_size {
                for kernel in &mut gir_program.kernels {
                    kernel.block_dim = (bs, 1, 1);
                }
            }

            // 后端选择
            let resolved_backend = if backend == "auto" {
                // 自动检测可用后端
                match karte_gpu_runtime::auto_select_backend() {
                    Some(b) => b.to_string(),
                    None => {
                        // 无可用 GPU — 默认输出 PTX (兼容旧行为)
                        "nvidia".to_string()
                    }
                }
            } else {
                backend.clone()
            };

            match resolved_backend.as_str() {
                "nvidia" | "cuda" | "ptx" => {
                    // NVIDIA PTX 后端
                    let target_str = target.as_deref().unwrap_or("sm_80");
                    let sm_version = parse_sm_version(target_str);

                    let mut ptx_compiler = karte_gpu::PtxCompiler::new().target(sm_version.0, sm_version.1);
                    let ptx_text = ptx_compiler.compile(&gir_program);
                    print!("{}", ptx_text);
                }
                "amd" | "opencl" | "spirv" => {
                    // SPIR-V 二进制后端 (AMD / Intel / NVIDIA 跨厂商)
                    let mut spirv_compiler = karte_gpu::SpirvCompiler::new();
                    let spirv_words = spirv_compiler.compile(&gir_program);
                    // 输出 SPIR-V 二进制到 stdout
                    let bytes: Vec<u8> = spirv_words.iter()
                        .flat_map(|w| w.to_le_bytes())
                        .collect();
                    let _ = std::io::Write::write_all(&mut std::io::stdout(), &bytes);
                }
                _ => {
                    error!("未知后端: {} (支持: nvidia, amd/opencl/spirv, auto)", backend);
                    std::process::exit(1);
                }
            }

            let _ = output_format; // text 是当前唯一格式
        }
        None => {
            if let Some(ref input) = cli.input {
                if Path::new(input).exists() {
                    match runner::process_file(
                        input,
                        optimization_level,
                        cli.verbose,
                        cli.emit_lir,
                        cli.output.as_deref(),
                        cli.heap_stats,
                        default_mode,
                        default_mode_is_explicit,
                        cli.emit_asm,
                    ) {
                        Ok(exit_code) => {
                            std::process::exit(exit_code as i32);
                        }
                        Err(err) => {
                            error!("Error: {}", err);
                            std::process::exit(1);
                        }
                    }
                } else {
                    match runner::process_expression(
                        input,
                        optimization_level,
                        cli.verbose,
                        cli.emit_lir,
                        cli.output.as_deref(),
                        cli.heap_stats,
                        default_mode,
                        cli.emit_asm,
                    ) {
                        Ok(exit_code) => {
                            std::process::exit(exit_code as i32);
                        }
                        Err(err) => {
                            error!("Error: {}", err);
                            std::process::exit(1);
                        }
                    }
                }
            } else {
                runner::run_repl(optimization_level, cli.verbose);
            }
        }
    }
    0
}
