//! Pure-Rust GPU Compiler Facade API
//!
//! 提供纯 Rust 编译接口（无 Python 依赖），将 `GirProgram`、GIR JSON 或 `MirProgram` 中的
//! `kernel fn` 直接编译为经严格验证的 PTX 文本或 SPIR-V 二进制 (`Vec<u32>`)。

use crate::operator_fusion::OperatorFusion;
use crate::ptx::PtxCompiler;
use crate::spirv::SpirvCompiler;
use crate::tile_expansion::{TileConfig, TileExpander};
use karte_gir::{
    estimate_block_size, kernel_info_from_mir, lower_mir_to_gir, verify_gir_program, CsePass,
    DcePass, GirProgram, LoopUnroller, SoftwarePipelinePass, VectorizePass,
};
use karte_hir::types::Type as HirType;
use karte_mir::MirProgram;
use std::collections::{HashMap, HashSet};

/// GPU 目标后端
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuTarget {
    /// NVIDIA PTX 文本（指定 SM 主次版本号，如 `(8, 0)` -> `sm_80`）
    Ptx { sm_major: u32, sm_minor: u32 },
    /// 跨厂商 SPIR-V 二进制 (`Vec<u32>`)
    Spirv,
}

/// GPU 编译管线选项
#[derive(Debug, Clone)]
pub struct GpuCompileOptions {
    /// 是否运行优化管线（TileExpander + OperatorFusion + Vectorize/Unroll/Pipeline/CSE/DCE）
    pub optimize: bool,
    /// 是否在每个关键阶段运行严格 `verify_gir_program`
    pub verify: bool,
    /// 循环展开因子（<=1 时禁用循环展开）
    pub unroll_factor: usize,
    /// 可选显式覆盖每个 kernel 的 `block_dim = (bs, 1, 1)`
    pub block_size: Option<usize>,
    /// 可选显式 TileConfig（驱动 TileExpander）
    pub tile_config: Option<TileConfig>,
}

impl Default for GpuCompileOptions {
    fn default() -> Self {
        Self {
            optimize: true,
            verify: true,
            unroll_factor: 4,
            block_size: None,
            tile_config: None,
        }
    }
}

/// GPU 编译输出
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GpuCompiledOutput {
    /// NVIDIA PTX 汇编文本
    Ptx(String),
    /// SPIR-V 二进制字流
    Spirv(Vec<u32>),
}

impl GpuCompiledOutput {
    pub fn as_ptx(&self) -> Option<&str> {
        match self {
            GpuCompiledOutput::Ptx(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub fn as_spirv(&self) -> Option<&[u32]> {
        match self {
            GpuCompiledOutput::Spirv(w) => Some(w.as_slice()),
            _ => None,
        }
    }

    /// 导出字节表示（PTX 为 UTF-8 字节，SPIR-V 为小端 u32 字节流）
    pub fn into_bytes(self) -> Vec<u8> {
        match self {
            GpuCompiledOutput::Ptx(s) => s.into_bytes(),
            GpuCompiledOutput::Spirv(words) => {
                words.into_iter().flat_map(|w| w.to_le_bytes()).collect()
            }
        }
    }
}

fn format_verify_errors(stage: &str, errs: &[karte_gir::GirVerifyError]) -> String {
    let joined = errs
        .iter()
        .map(|e| e.to_string())
        .collect::<Vec<_>>()
        .join("; ");
    format!("GIR verification failed ({}): {}", stage, joined)
}

/// 对 `GirProgram` 执行验证与完整优化管线（TileExpander -> OperatorFusion -> GIR passes）
pub fn optimize_and_verify_gir(
    prog: &GirProgram,
    opts: &GpuCompileOptions,
) -> Result<GirProgram, String> {
    if opts.verify {
        verify_gir_program(prog).map_err(|e| format_verify_errors("pre-opt", &e))?;
    }

    let mut cur = prog.clone();

    if opts.optimize {
        // 1. Tile 展开
        let expander = if let Some(cfg) = opts.tile_config {
            TileExpander::new(cfg)
        } else {
            TileExpander::with_default()
        };
        cur = expander.expand_program(&cur);
        if opts.verify {
            verify_gir_program(&cur).map_err(|e| format_verify_errors("post-tile-expand", &e))?;
        }

        // 2. 算子融合
        cur = OperatorFusion::new().fuse(&cur);
        if opts.verify {
            verify_gir_program(&cur).map_err(|e| format_verify_errors("post-fusion", &e))?;
        }

        // 3. 每 kernel 标量/向量/循环/CSE/DCE 优化
        for kernel in &mut cur.kernels {
            VectorizePass::new().optimize(kernel);
            if opts.unroll_factor > 1 {
                LoopUnroller::new(opts.unroll_factor).unroll(kernel);
            }
            SoftwarePipelinePass::new().optimize(kernel);
            CsePass::new().optimize(kernel);
            DcePass::new().optimize(kernel);
        }
        if opts.verify {
            verify_gir_program(&cur).map_err(|e| format_verify_errors("post-opt", &e))?;
        }
    }

    if let Some(bs) = opts.block_size {
        let bs = bs.max(1);
        for kernel in &mut cur.kernels {
            kernel.block_dim = (bs, 1, 1);
        }
    }

    if opts.verify {
        verify_gir_program(&cur).map_err(|e| format_verify_errors("final", &e))?;
    }

    Ok(cur)
}

/// 将 `GirProgram` 编译为指定目标（PTX 或 SPIR-V）
pub fn compile_gir(
    prog: &GirProgram,
    target: GpuTarget,
    opts: &GpuCompileOptions,
) -> Result<GpuCompiledOutput, String> {
    let optimized = optimize_and_verify_gir(prog, opts)?;
    match target {
        GpuTarget::Ptx { sm_major, sm_minor } => {
            let mut compiler = PtxCompiler::new().target(sm_major, sm_minor);
            Ok(GpuCompiledOutput::Ptx(compiler.compile(&optimized)))
        }
        GpuTarget::Spirv => {
            let mut compiler = SpirvCompiler::new();
            Ok(GpuCompiledOutput::Spirv(compiler.compile(&optimized)))
        }
    }
}

/// 将 `GirProgram` 直接编译为 PTX 汇编文本
pub fn compile_gir_to_ptx(
    prog: &GirProgram,
    sm_version: (u32, u32),
    opts: &GpuCompileOptions,
) -> Result<String, String> {
    match compile_gir(
        prog,
        GpuTarget::Ptx {
            sm_major: sm_version.0,
            sm_minor: sm_version.1,
        },
        opts,
    )? {
        GpuCompiledOutput::Ptx(ptx) => Ok(ptx),
        _ => unreachable!(),
    }
}

/// 将 `GirProgram` 直接编译为 SPIR-V 二进制 (`Vec<u32>`)
pub fn compile_gir_to_spirv(
    prog: &GirProgram,
    opts: &GpuCompileOptions,
) -> Result<Vec<u32>, String> {
    match compile_gir(prog, GpuTarget::Spirv, opts)? {
        GpuCompiledOutput::Spirv(words) => Ok(words),
        _ => unreachable!(),
    }
}

/// 将 GIR JSON 直接编译为 PTX 汇编文本
pub fn compile_gir_json_to_ptx(
    json: &str,
    sm_version: (u32, u32),
    opts: &GpuCompileOptions,
) -> Result<String, String> {
    let prog = karte_gir::json::deserialize_program(json)?;
    compile_gir_to_ptx(&prog, sm_version, opts)
}

/// 将 GIR JSON 直接编译为 SPIR-V 二进制 (`Vec<u32>`)
pub fn compile_gir_json_to_spirv(
    json: &str,
    opts: &GpuCompileOptions,
) -> Result<Vec<u32>, String> {
    let prog = karte_gir::json::deserialize_program(json)?;
    compile_gir_to_spirv(&prog, opts)
}

/// 从 `MirProgram` 提取所有 `kernel_names` 匹配的函数，直接执行强类型 `MIR -> GIR -> verify -> optimize -> PTX/SPIR-V`
pub fn compile_mir_kernels(
    mir: &MirProgram,
    kernel_names: &HashSet<String>,
    fallback_param_types: &HashMap<String, Vec<Option<HirType>>>,
    target: GpuTarget,
    opts: &GpuCompileOptions,
) -> Result<(GirProgram, GpuCompiledOutput), String> {
    let mut gir_program = GirProgram::new();

    // 按函数名确定性排序，避免 HashMap 遍历非确定性
    let mut func_names: Vec<&String> = mir.functions.keys().collect();
    func_names.sort();

    for func_name in func_names {
        let is_kernel = kernel_names
            .iter()
            .any(|kn| func_name == kn || func_name.ends_with(&format!("::{}", kn)));
        if !is_kernel {
            continue;
        }
        let mir_func = &mir.functions[func_name];
        let short_name = func_name.rsplit("::").next().unwrap_or(func_name.as_str());
        let fallback = fallback_param_types
            .get(func_name)
            .or_else(|| fallback_param_types.get(short_name))
            .map(|v| v.as_slice());
        let kernel_info = kernel_info_from_mir(mir_func, fallback);

        let mut gir_func = lower_mir_to_gir(mir_func, &kernel_info)?;
        let bs = opts
            .block_size
            .unwrap_or_else(|| estimate_block_size(gir_func.next_reg, gir_func.shared_mem_size));
        gir_func.block_dim = (bs.max(1), 1, 1);
        gir_program.add_kernel(gir_func);
    }

    if gir_program.kernels.is_empty() {
        return Err(format!(
            "no matching kernel functions found in MIR for {:?}",
            kernel_names
        ));
    }

    let optimized = optimize_and_verify_gir(&gir_program, opts)?;
    let output = match target {
        GpuTarget::Ptx { sm_major, sm_minor } => {
            let mut compiler = PtxCompiler::new().target(sm_major, sm_minor);
            GpuCompiledOutput::Ptx(compiler.compile(&optimized))
        }
        GpuTarget::Spirv => {
            let mut compiler = SpirvCompiler::new();
            GpuCompiledOutput::Spirv(compiler.compile(&optimized))
        }
    };

    Ok((optimized, output))
}
