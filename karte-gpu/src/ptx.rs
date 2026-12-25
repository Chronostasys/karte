//! PTX 后端 — 将 GIR 编译为 NVIDIA PTX 汇编文本
//!
//! 特性：
//! - 正确的 `.target sm_<major><minor>` 发射（如 `sm_80`、`sm_90`、`sm_120`）
//! - 按寄存器类别（`.pred`, `.b16`, `.b32`, `.b64`, `.f32`, `.f64`）动态分配虚拟寄存器，零魔数偏移碰撞
//! - 真正的 PTX 谓词化访存（`@%p ld.global` + `selp` / `@%p st.global`），杜绝越界地址故障
//! - 规范的 `shfl.sync.*.b32` 5 操作数与全 warp 掩码 `0xffffffff`
//! - 原生硬件 `fma.rn.*`、`sin.approx.f32`、`cos.approx.f32`、无 `.full` 的整数 `div.s32`/`div.s64`
//! - 完整的 `f16`/`bf16` 支持与合规 `mma.sync.aligned.m16n8k16` 操作数格式

use karte_gir::*;
use std::collections::HashMap;

/// PTX 虚拟寄存器类别
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum PtxRegClass {
    Pred, // .pred  %p<N>
    B16,  // .b16   %h<N>   (f16 / bf16)
    B32,  // .b32   %r<N>   (i32 / u32 / b32 / shfl / mma frags)
    B64,  // .b64   %rd<N>  (i64 / u64 / ptrs)
    F32,  // .f32   %f<N>   (f32)
    F64,  // .f64   %fd<N>  (f64)
}

impl PtxRegClass {
    fn from_dtype(dtype: GirDType) -> Self {
        match dtype {
            GirDType::I32 => PtxRegClass::B32,
            GirDType::I64 => PtxRegClass::B64,
            GirDType::F16 | GirDType::BF16 => PtxRegClass::B16,
            GirDType::F32 => PtxRegClass::F32,
            GirDType::F64 => PtxRegClass::F64,
        }
    }

    fn prefix(self) -> &'static str {
        match self {
            PtxRegClass::Pred => "%p",
            PtxRegClass::B16 => "%h",
            PtxRegClass::B32 => "%r",
            PtxRegClass::B64 => "%rd",
            PtxRegClass::F32 => "%f",
            PtxRegClass::F64 => "%fd",
        }
    }

    fn ptx_decl_type(self) -> &'static str {
        match self {
            PtxRegClass::Pred => ".pred",
            PtxRegClass::B16 => ".b16",
            PtxRegClass::B32 => ".b32",
            PtxRegClass::B64 => ".b64",
            PtxRegClass::F32 => ".f32",
            PtxRegClass::F64 => ".f64",
        }
    }

    fn format_reg(self, idx: usize) -> String {
        format!("{}{}", self.prefix(), idx)
    }
}

/// 每个 kernel 独立的 PTX 虚拟寄存器分配器
#[derive(Default)]
struct PtxRegAllocator {
    counts: HashMap<PtxRegClass, usize>,
    /// GIR 虚拟寄存器 -> 按类分配的 PTX 物理编号
    gir_vreg_map: HashMap<(usize, PtxRegClass), usize>,
    /// GIR 比较指令产生的谓词寄存器映射 (gir_reg -> pred_idx)
    pred_regs: HashMap<usize, usize>,
    /// kernel 参数对应的 (PtxRegClass, ptx_reg_idx, is_ptr, GirDType)
    param_regs: Vec<(PtxRegClass, usize, bool, GirDType)>,
}

impl PtxRegAllocator {
    fn new() -> Self {
        Self::default()
    }

    /// 分配一个全新临时虚拟寄存器
    fn alloc_reg(&mut self, cls: PtxRegClass) -> usize {
        let entry = self.counts.entry(cls).or_insert(0);
        let id = *entry;
        *entry += 1;
        id
    }

    /// 获取或为 GIR 寄存器 `gir_id` 分配对应类别的 PTX 寄存器
    fn gir_reg(&mut self, gir_id: usize, cls: PtxRegClass) -> usize {
        if let Some(&existing) = self.gir_vreg_map.get(&(gir_id, cls)) {
            return existing;
        }
        let id = self.alloc_reg(cls);
        self.gir_vreg_map.insert((gir_id, cls), id);
        id
    }

    /// 为 GIR 寄存器 `gir_id` 分配或复用谓词寄存器
    fn gir_pred_reg(&mut self, gir_id: usize) -> usize {
        if let Some(&existing) = self.pred_regs.get(&gir_id) {
            return existing;
        }
        let id = self.alloc_reg(PtxRegClass::Pred);
        self.pred_regs.insert(gir_id, id);
        id
    }

    fn count(&self, cls: PtxRegClass) -> usize {
        self.counts.get(&cls).copied().unwrap_or(0)
    }
}

/// PTX 编译器 — 将 GIR 程序编译为 PTX 文本
pub struct PtxCompiler {
    /// 目标 SM 版本 (如 (8, 0) = sm_80)
    sm_version: (u32, u32),
    /// 输出缓冲
    output: String,
    /// 当前 kernel 指令体缓冲（编译完指令后再在头部插入精确 `.reg` 声明）
    body: String,
    /// 当前 kernel 寄存器分配器
    alloc: PtxRegAllocator,
    /// 运行时追踪的 GIR 寄存器当前数据类型
    reg_types: HashMap<usize, GirDType>,
    /// 预扫描推导的 GIR 寄存器类型（用于 Move + Imm 等无显式 dtype 的指令）
    inferred_types: HashMap<usize, GirDType>,
    /// 当前 kernel 是否使用了共享内存指令
    uses_smem: bool,
}

impl PtxCompiler {
    /// 创建默认编译器（SM 8.0 = sm_80）
    pub fn new() -> Self {
        Self {
            sm_version: (8, 0),
            output: String::new(),
            body: String::new(),
            alloc: PtxRegAllocator::new(),
            reg_types: HashMap::new(),
            inferred_types: HashMap::new(),
            uses_smem: false,
        }
    }

    /// 设置目标 SM 版本
    pub fn target(mut self, major: u32, minor: u32) -> Self {
        self.sm_version = (major, minor);
        self
    }

    /// 编译 GIR 程序为 PTX 文本
    pub fn compile(&mut self, gir: &GirProgram) -> String {
        self.output.clear();
        self.emit_header();
        self.output.push('\n');

        for kernel in &gir.kernels {
            self.compile_kernel(kernel);
            self.output.push('\n');
        }

        self.output.clone()
    }

    /// 输出 PTX 头部
    fn emit_header(&mut self) {
        let (major, minor) = self.sm_version;
        let ptx_version = if major >= 12 {
            (8, 7)
        } else if major >= 9 {
            (8, 5)
        } else {
            (8, 0)
        };
        self.output.push_str(&format!(".version {}.{}\n", ptx_version.0, ptx_version.1));
        // 正确格式: .target sm_80（而非 sm_8_0！）
        self.output.push_str(&format!(".target sm_{}{}\n", major, minor));
        self.output.push_str(".address_size 64\n");
    }

    /// 预扫描函数内每个 GIR 寄存器的预期类型
    fn infer_reg_types(&mut self, func: &GirFunction) {
        self.inferred_types.clear();
        // 第一遍：根据显式 dtype 定义指令收集类型
        for instr in &func.instructions {
            match instr {
                GirInstruction::Add { dst, dtype, .. }
                | GirInstruction::Sub { dst, dtype, .. }
                | GirInstruction::Mul { dst, dtype, .. }
                | GirInstruction::Div { dst, dtype, .. }
                | GirInstruction::Mod { dst, dtype, .. }
                | GirInstruction::Fma { dst, dtype, .. }
                | GirInstruction::Exp { dst, dtype, .. }
                | GirInstruction::Recip { dst, dtype, .. }
                | GirInstruction::GlobalLoad { dst, dtype, .. }
                | GirInstruction::SharedLoad { dst, dtype, .. }
                | GirInstruction::MaskedGlobalLoad { dst, dtype, .. }
                | GirInstruction::WarpShuffle { dst, dtype, .. }
                | GirInstruction::Reduce { dst, dtype, .. }
                | GirInstruction::Where { dst, dtype, .. }
                | GirInstruction::Sqrt { dst, dtype, .. }
                | GirInstruction::Log { dst, dtype, .. }
                | GirInstruction::Rsqrt { dst, dtype, .. }
                | GirInstruction::Abs { dst, dtype, .. }
                | GirInstruction::Max { dst, dtype, .. }
                | GirInstruction::Min { dst, dtype, .. }
                | GirInstruction::Tanh { dst, dtype, .. }
                | GirInstruction::Cos { dst, dtype, .. }
                | GirInstruction::Sin { dst, dtype, .. }
                | GirInstruction::Clamp { dst, dtype, .. }
                | GirInstruction::Lerp { dst, dtype, .. }
                | GirInstruction::Ceil { dst, dtype, .. }
                | GirInstruction::Floor { dst, dtype, .. }
                | GirInstruction::Pow { dst, dtype, .. } => {
                    self.inferred_types.insert(*dst, *dtype);
                }
                GirInstruction::GlobalLoadV4 { dst_base, dtype, .. } => {
                    for k in 0..4 {
                        self.inferred_types.insert(*dst_base + k, *dtype);
                    }
                }
                GirInstruction::GlobalLoadV2 { dst_base, dtype, .. } => {
                    for k in 0..2 {
                        self.inferred_types.insert(*dst_base + k, *dtype);
                    }
                }
                GirInstruction::Mma { dst, dtype_c, .. } => {
                    for k in 0..4 {
                        self.inferred_types.insert(*dst + k, *dtype_c);
                    }
                }
                GirInstruction::ThreadId { dst, .. }
                | GirInstruction::BlockId { dst, .. }
                | GirInstruction::BlockDim { dst, .. }
                | GirInstruction::GridDim { dst, .. } => {
                    self.inferred_types.insert(*dst, GirDType::I32);
                }
                GirInstruction::SharedAlloc { dst, .. }
                | GirInstruction::TileZeros { dst, .. }
                | GirInstruction::TileLoad { dst, .. } => {
                    self.inferred_types.insert(*dst, GirDType::I64);
                }
                _ => {}
            }
        }
        // 第二遍：根据下游使用点反推 Move { dst, src: Imm(_) } 的类型
        for instr in &func.instructions {
            let mut hint = |op: &GirOperand, dt: GirDType| {
                if let GirOperand::Reg(r) = op {
                    self.inferred_types.entry(*r).or_insert(dt);
                }
            };
            match instr {
                GirInstruction::Add { src1, src2, dtype, .. }
                | GirInstruction::Sub { src1, src2, dtype, .. }
                | GirInstruction::Mul { src1, src2, dtype, .. }
                | GirInstruction::Div { src1, src2, dtype, .. }
                | GirInstruction::Mod { src1, src2, dtype, .. }
                | GirInstruction::Cmp { src1, src2, dtype, .. }
                | GirInstruction::Max { src1, src2, dtype, .. }
                | GirInstruction::Min { src1, src2, dtype, .. } => {
                    hint(src1, *dtype);
                    hint(src2, *dtype);
                }
                GirInstruction::Fma { src1, src2, src3, dtype, .. } => {
                    hint(src1, *dtype);
                    hint(src2, *dtype);
                    hint(src3, *dtype);
                }
                GirInstruction::GlobalStore { addr, src, dtype }
                | GirInstruction::SharedStore { addr, src, dtype } => {
                    hint(addr, GirDType::I64);
                    hint(src, *dtype);
                }
                GirInstruction::GlobalLoad { addr, .. }
                | GirInstruction::SharedLoad { addr, .. }
                | GirInstruction::GlobalLoadV4 { addr, .. }
                | GirInstruction::GlobalLoadV2 { addr, .. } => {
                    hint(addr, GirDType::I64);
                }
                GirInstruction::Where { then_val, else_val, dtype, .. } => {
                    hint(then_val, *dtype);
                    hint(else_val, *dtype);
                }
                _ => {}
            }
        }
    }

    /// 编译单个 kernel
    fn compile_kernel(&mut self, func: &GirFunction) {
        self.body.clear();
        self.alloc = PtxRegAllocator::new();
        self.reg_types.clear();
        self.uses_smem = func.shared_mem_size > 0;
        self.infer_reg_types(func);

        // 1. 分配参数寄存器并发射参数加载指令到 body
        for (i, param) in func.params.iter().enumerate() {
            let (cls, ld_ty, track_dt) = if param.is_ptr {
                (PtxRegClass::B64, "u64", GirDType::I64)
            } else {
                match param.dtype {
                    GirDType::I32 => (PtxRegClass::B32, "s32", GirDType::I32),
                    GirDType::I64 => (PtxRegClass::B64, "s64", GirDType::I64),
                    GirDType::F16 => (PtxRegClass::B16, "b16", GirDType::F16),
                    GirDType::BF16 => (PtxRegClass::B16, "b16", GirDType::BF16),
                    GirDType::F32 => (PtxRegClass::F32, "f32", GirDType::F32),
                    GirDType::F64 => (PtxRegClass::F64, "f64", GirDType::F64),
                }
            };
            let reg_idx = self.alloc.alloc_reg(cls);
            self.alloc.param_regs.push((cls, reg_idx, param.is_ptr, track_dt));
            self.emit(&format!(
                "    ld.param.{} {}, [%param_{}];",
                ld_ty,
                cls.format_reg(reg_idx),
                i
            ));
        }

        // 2. 编译指令序列（跳过末尾多余 Return）
        let instrs = &func.instructions;
        let last_is_ret = instrs
            .last()
            .map(|i| matches!(i, GirInstruction::Return))
            .unwrap_or(false);
        let end = if last_is_ret { instrs.len() - 1 } else { instrs.len() };
        for instr in &instrs[..end] {
            self.compile_instruction(instr);
        }
        self.emit("    ret;");

        // 3. 拼装 kernel 头 + 精确 .reg 声明 + .shared 声明 + body
        self.output.push_str(&format!(".visible .entry {}(", func.name));
        for (i, param) in func.params.iter().enumerate() {
            if i > 0 {
                self.output.push_str(", ");
            }
            let ptx_type = if param.is_ptr {
                "u64"
            } else {
                match param.dtype {
                    GirDType::I32 => "s32",
                    GirDType::I64 => "s64",
                    GirDType::F16 | GirDType::BF16 => "b16",
                    GirDType::F32 => "f32",
                    GirDType::F64 => "f64",
                }
            };
            self.output.push_str(&format!(".param .{} %param_{}", ptx_type, i));
        }
        self.output.push_str(") {\n");

        // 仅声明实际分配的寄存器类（精确数量，零浪费）
        for cls in [
            PtxRegClass::Pred,
            PtxRegClass::B16,
            PtxRegClass::B32,
            PtxRegClass::B64,
            PtxRegClass::F32,
            PtxRegClass::F64,
        ] {
            let cnt = self.alloc.count(cls);
            if cnt > 0 {
                self.output.push_str(&format!(
                    "    .reg {} {}<{}>;\n",
                    cls.ptx_decl_type(),
                    cls.prefix(),
                    cnt
                ));
            }
        }

        // 共享内存声明
        if self.uses_smem {
            let smem_bytes = func.shared_mem_size.max(16);
            self.output.push_str(&format!(
                "    .shared .align 16 .b8 smem[{}];\n",
                smem_bytes
            ));
        }

        self.output.push_str(&self.body);
        self.output.push_str("}\n");
    }

    /// 输出一行指令到当前 kernel body
    fn emit(&mut self, line: &str) {
        self.body.push_str(line);
        self.body.push('\n');
    }

    /// 获取目标 GIR 寄存器对应的 PTX 寄存器名并记录类型
    fn dst_reg(&mut self, gir_id: usize, dtype: GirDType) -> String {
        let cls = PtxRegClass::from_dtype(dtype);
        let idx = self.alloc.gir_reg(gir_id, cls);
        self.reg_types.insert(gir_id, dtype);
        // 如果之前作为谓词使用，覆盖为值寄存器后清除旧谓词绑定
        self.alloc.pred_regs.remove(&gir_id);
        cls.format_reg(idx)
    }

    /// 分配一个临时 PTX 寄存器并返回其名称
    fn alloc_tmp(&mut self, cls: PtxRegClass) -> String {
        let idx = self.alloc.alloc_reg(cls);
        cls.format_reg(idx)
    }

    /// 格式化立即数为指定类型的 PTX 字面量
    fn fmt_imm(val: i64, dtype: GirDType) -> String {
        match dtype {
            GirDType::F32 => format!("0f{:08X}", val as u32),
            GirDType::F64 => format!("0d{:016X}", val as u64),
            GirDType::F16 | GirDType::BF16 => format!("0x{:04X}", (val as u16)),
            GirDType::I32 => format!("{}", val as i32),
            GirDType::I64 => format!("{}", val),
        }
    }

    /// 获取以指定 `target_dtype` 表示的操作数字符串（自动插入必要的宽度转换）
    fn operand_as(&mut self, op: &GirOperand, target_dtype: GirDType) -> String {
        match op {
            GirOperand::Imm(v) => Self::fmt_imm(*v, target_dtype),
            GirOperand::Label(id) => format!("LABEL_{}", id),
            GirOperand::Param(pidx) => {
                if let Some(&(cls, ridx, _is_ptr, pdt)) = self.alloc.param_regs.get(*pidx) {
                    let pstr = cls.format_reg(ridx);
                    if pdt == target_dtype || PtxRegClass::from_dtype(target_dtype) == cls {
                        pstr
                    } else if pdt == GirDType::I32 && target_dtype == GirDType::I64 {
                        let tmp = self.alloc_tmp(PtxRegClass::B64);
                        self.emit(&format!("    cvt.s64.s32 {}, {};", tmp, pstr));
                        tmp
                    } else if pdt == GirDType::I64 && target_dtype == GirDType::I32 {
                        let tmp = self.alloc_tmp(PtxRegClass::B32);
                        self.emit(&format!("    cvt.s32.s64 {}, {};", tmp, pstr));
                        tmp
                    } else {
                        pstr
                    }
                } else {
                    Self::fmt_imm(0, target_dtype)
                }
            }
            GirOperand::Reg(id) => {
                // 如果该 GIR 寄存器当前保存的是 Cmp 谓词，按需物化为数值 1 / 0
                if let Some(&pidx) = self.alloc.pred_regs.get(id) {
                    let pstr = PtxRegClass::Pred.format_reg(pidx);
                    let cls = PtxRegClass::from_dtype(target_dtype);
                    let tmp = self.alloc_tmp(cls);
                    let selp_ty = Self::mem_suffix(target_dtype);
                    let one = match target_dtype {
                        GirDType::F32 => "0f3F800000",
                        GirDType::F64 => "0d3FF0000000000000",
                        _ => "1",
                    };
                    let zero = Self::fmt_imm(0, target_dtype);
                    self.emit(&format!(
                        "    selp.{} {}, {}, {}, {};",
                        selp_ty, tmp, one, zero, pstr
                    ));
                    return tmp;
                }
                let target_cls = PtxRegClass::from_dtype(target_dtype);
                let src_dt = self
                    .reg_types
                    .get(id)
                    .copied()
                    .or_else(|| self.inferred_types.get(id).copied());
                match (src_dt, target_dtype) {
                    (Some(GirDType::I32), GirDType::I64) => {
                        let src_idx = self.alloc.gir_reg(*id, PtxRegClass::B32);
                        let tmp = self.alloc_tmp(PtxRegClass::B64);
                        self.emit(&format!(
                            "    cvt.s64.s32 {}, {};",
                            tmp,
                            PtxRegClass::B32.format_reg(src_idx)
                        ));
                        tmp
                    }
                    (Some(GirDType::I64), GirDType::I32) => {
                        let src_idx = self.alloc.gir_reg(*id, PtxRegClass::B64);
                        let tmp = self.alloc_tmp(PtxRegClass::B32);
                        self.emit(&format!(
                            "    cvt.s32.s64 {}, {};",
                            tmp,
                            PtxRegClass::B64.format_reg(src_idx)
                        ));
                        tmp
                    }
                    (Some(GirDType::F32), GirDType::F64) => {
                        let src_idx = self.alloc.gir_reg(*id, PtxRegClass::F32);
                        let tmp = self.alloc_tmp(PtxRegClass::F64);
                        self.emit(&format!(
                            "    cvt.f64.f32 {}, {};",
                            tmp,
                            PtxRegClass::F32.format_reg(src_idx)
                        ));
                        tmp
                    }
                    (Some(GirDType::F64), GirDType::F32) => {
                        let src_idx = self.alloc.gir_reg(*id, PtxRegClass::F64);
                        let tmp = self.alloc_tmp(PtxRegClass::F32);
                        self.emit(&format!(
                            "    cvt.rn.f32.f64 {}, {};",
                            tmp,
                            PtxRegClass::F64.format_reg(src_idx)
                        ));
                        tmp
                    }
                    _ => {
                        let idx = self.alloc.gir_reg(*id, target_cls);
                        target_cls.format_reg(idx)
                    }
                }
            }
        }
    }

    /// 将条件/掩码操作数求值为 PTX 谓词寄存器名（`%p<N>`）
    /// 若操作数已由 `Cmp` 定义为谓词寄存器则直接复用，绝不误当未初始化 `%f` 读取！
    fn eval_to_pred(&mut self, op: &GirOperand) -> String {
        match op {
            GirOperand::Reg(id) => {
                if let Some(&pidx) = self.alloc.pred_regs.get(id) {
                    return PtxRegClass::Pred.format_reg(pidx);
                }
                let dt = self
                    .reg_types
                    .get(id)
                    .copied()
                    .or_else(|| self.inferred_types.get(id).copied())
                    .unwrap_or(GirDType::F32);
                let pred = self.alloc_tmp(PtxRegClass::Pred);
                let src_s = self.operand_as(op, dt);
                match dt {
                    GirDType::F32 => {
                        self.emit(&format!("    setp.ne.f32 {}, {}, 0f00000000;", pred, src_s));
                    }
                    GirDType::F64 => {
                        self.emit(&format!("    setp.ne.f64 {}, {}, 0d0000000000000000;", pred, src_s));
                    }
                    GirDType::I64 => {
                        self.emit(&format!("    setp.ne.s64 {}, {}, 0;", pred, src_s));
                    }
                    GirDType::F16 | GirDType::BF16 => {
                        self.emit(&format!("    setp.ne.b16 {}, {}, 0;", pred, src_s));
                    }
                    GirDType::I32 => {
                        self.emit(&format!("    setp.ne.s32 {}, {}, 0;", pred, src_s));
                    }
                }
                pred
            }
            GirOperand::Imm(v) => {
                let pred = self.alloc_tmp(PtxRegClass::Pred);
                let bit = if *v != 0 { 1 } else { 0 };
                self.emit(&format!("    setp.ne.s32 {}, {}, 0;", pred, bit));
                pred
            }
            GirOperand::Param(pidx) => {
                let dt = self
                    .alloc
                    .param_regs
                    .get(*pidx)
                    .map(|p| p.3)
                    .unwrap_or(GirDType::I32);
                let pred = self.alloc_tmp(PtxRegClass::Pred);
                let src_s = self.operand_as(op, dt);
                match dt {
                    GirDType::F32 => self.emit(&format!("    setp.ne.f32 {}, {}, 0f00000000;", pred, src_s)),
                    GirDType::F64 => self.emit(&format!("    setp.ne.f64 {}, {}, 0d0000000000000000;", pred, src_s)),
                    GirDType::I64 => self.emit(&format!("    setp.ne.s64 {}, {}, 0;", pred, src_s)),
                    GirDType::F16 | GirDType::BF16 => self.emit(&format!("    setp.ne.b16 {}, {}, 0;", pred, src_s)),
                    GirDType::I32 => self.emit(&format!("    setp.ne.s32 {}, {}, 0;", pred, src_s)),
                }
                pred
            }
            GirOperand::Label(_) => {
                let pred = self.alloc_tmp(PtxRegClass::Pred);
                self.emit(&format!("    setp.ne.s32 {}, 0, 0;", pred));
                pred
            }
        }
    }

    /// 内存 load/store/mov 指令的 PTX 类型后缀（16 位浮点使用 `.b16`）
    fn mem_suffix(dtype: GirDType) -> &'static str {
        match dtype {
            GirDType::I32 => "s32",
            GirDType::I64 => "s64",
            GirDType::F16 | GirDType::BF16 => "b16",
            GirDType::F32 => "f32",
            GirDType::F64 => "f64",
        }
    }

    /// 计算 `.shared` 状态空间地址: `smem + offset`
    fn emit_smem_addr(&mut self, offset_op: &GirOperand) -> String {
        self.uses_smem = true;
        let base = self.alloc_tmp(PtxRegClass::B64);
        let off = self.operand_as(offset_op, GirDType::I64);
        let ptr = self.alloc_tmp(PtxRegClass::B64);
        self.emit(&format!("    mov.u64 {}, smem;", base));
        self.emit(&format!("    add.u64 {}, {}, {};", ptr, base, off));
        ptr
    }

    /// 编译单条 GIR 指令为 PTX
    fn compile_instruction(&mut self, instr: &GirInstruction) {
        match instr {
            // —— Move（正确区分 F32 / F64 / F16 / BF16 / I32 / I64 / Pred）——
            GirInstruction::Move { dst, src } => {
                if let GirOperand::Reg(sid) = src {
                    if let Some(&src_pred) = self.alloc.pred_regs.get(sid) {
                        let dst_pred = self.alloc.gir_pred_reg(*dst);
                        self.emit(&format!(
                            "    mov.pred {}, {};",
                            PtxRegClass::Pred.format_reg(dst_pred),
                            PtxRegClass::Pred.format_reg(src_pred)
                        ));
                        return;
                    }
                }
                let dt = match src {
                    GirOperand::Reg(sid) => self
                        .reg_types
                        .get(sid)
                        .copied()
                        .or_else(|| self.inferred_types.get(sid).copied())
                        .or_else(|| self.inferred_types.get(dst).copied())
                        .unwrap_or(GirDType::I64),
                    GirOperand::Param(pidx) => self
                        .alloc
                        .param_regs
                        .get(*pidx)
                        .map(|p| p.3)
                        .unwrap_or(GirDType::I64),
                    GirOperand::Imm(_) => self
                        .reg_types
                        .get(dst)
                        .copied()
                        .or_else(|| self.inferred_types.get(dst).copied())
                        .unwrap_or(GirDType::I64),
                    GirOperand::Label(_) => GirDType::I64,
                };
                let src_s = self.operand_as(src, dt);
                let dst_s = self.dst_reg(*dst, dt);
                let mov_ty = Self::mem_suffix(dt);
                self.emit(&format!("    mov.{} {}, {};", mov_ty, dst_s, src_s));
            }

            // —— 标量算术 ——
            GirInstruction::Add { dst, src1, src2, dtype } => {
                let s1 = self.operand_as(src1, *dtype);
                let s2 = self.operand_as(src2, *dtype);
                let d = self.dst_reg(*dst, *dtype);
                self.emit(&format!("    add.{} {}, {}, {};", dtype.ptx_suffix(), d, s1, s2));
            }
            GirInstruction::Sub { dst, src1, src2, dtype } => {
                let s1 = self.operand_as(src1, *dtype);
                let s2 = self.operand_as(src2, *dtype);
                let d = self.dst_reg(*dst, *dtype);
                self.emit(&format!("    sub.{} {}, {}, {};", dtype.ptx_suffix(), d, s1, s2));
            }
            GirInstruction::Mul { dst, src1, src2, dtype } => {
                let s1 = self.operand_as(src1, *dtype);
                let s2 = self.operand_as(src2, *dtype);
                let d = self.dst_reg(*dst, *dtype);
                let op = if dtype.is_float() {
                    format!("mul.{}", dtype.ptx_suffix())
                } else {
                    format!("mul.lo.{}", dtype.ptx_suffix())
                };
                self.emit(&format!("    {} {}, {}, {};", op, d, s1, s2));
            }
            GirInstruction::Div { dst, src1, src2, dtype } => {
                let s1 = self.operand_as(src1, *dtype);
                let s2 = self.operand_as(src2, *dtype);
                let d = self.dst_reg(*dst, *dtype);
                match dtype {
                    GirDType::F32 => {
                        self.emit(&format!("    div.rn.f32 {}, {}, {};", d, s1, s2));
                    }
                    GirDType::F64 => {
                        self.emit(&format!("    div.rn.f64 {}, {}, {};", d, s1, s2));
                    }
                    GirDType::F16 | GirDType::BF16 => {
                        // f16/bf16 无原生 div 指令：提升到 f32 执行 div.rn.f32 再转回
                        let f1 = self.alloc_tmp(PtxRegClass::F32);
                        let f2 = self.alloc_tmp(PtxRegClass::F32);
                        let fd = self.alloc_tmp(PtxRegClass::F32);
                        let suf = dtype.ptx_suffix();
                        self.emit(&format!("    cvt.f32.{} {}, {};", suf, f1, s1));
                        self.emit(&format!("    cvt.f32.{} {}, {};", suf, f2, s2));
                        self.emit(&format!("    div.rn.f32 {}, {}, {};", fd, f1, f2));
                        self.emit(&format!("    cvt.rn.{}.f32 {}, {};", suf, d, fd));
                    }
                    GirDType::I32 => {
                        // 整数除法：严禁加 `.full`！
                        self.emit(&format!("    div.s32 {}, {}, {};", d, s1, s2));
                    }
                    GirDType::I64 => {
                        self.emit(&format!("    div.s64 {}, {}, {};", d, s1, s2));
                    }
                }
            }
            GirInstruction::Mod { dst, src1, src2, dtype } => {
                let s1 = self.operand_as(src1, *dtype);
                let s2 = self.operand_as(src2, *dtype);
                let d = self.dst_reg(*dst, *dtype);
                match dtype {
                    GirDType::I32 => self.emit(&format!("    rem.s32 {}, {}, {};", d, s1, s2)),
                    GirDType::I64 => self.emit(&format!("    rem.s64 {}, {}, {};", d, s1, s2)),
                    _ => {
                        // 浮点取余: a - floor(a / b) * b
                        let q = self.alloc_tmp(PtxRegClass::F32);
                        let fl = self.alloc_tmp(PtxRegClass::F32);
                        let prod = self.alloc_tmp(PtxRegClass::F32);
                        let s1f = self.operand_as(src1, GirDType::F32);
                        let s2f = self.operand_as(src2, GirDType::F32);
                        let df = self.dst_reg(*dst, GirDType::F32);
                        self.emit(&format!("    div.rn.f32 {}, {}, {};", q, s1f, s2f));
                        self.emit(&format!("    cvt.rmi.f32.f32 {}, {};", fl, q));
                        self.emit(&format!("    mul.f32 {}, {}, {};", prod, fl, s2f));
                        self.emit(&format!("    sub.f32 {}, {}, {};", df, s1f, prod));
                    }
                }
            }
            GirInstruction::Fma { dst, src1, src2, src3, dtype } => {
                let s1 = self.operand_as(src1, *dtype);
                let s2 = self.operand_as(src2, *dtype);
                let s3 = self.operand_as(src3, *dtype);
                let d = self.dst_reg(*dst, *dtype);
                match dtype {
                    GirDType::F32 => {
                        self.emit(&format!("    fma.rn.f32 {}, {}, {}, {};", d, s1, s2, s3));
                    }
                    GirDType::F64 => {
                        self.emit(&format!("    fma.rn.f64 {}, {}, {}, {};", d, s1, s2, s3));
                    }
                    GirDType::F16 => {
                        self.emit(&format!("    fma.rn.f16 {}, {}, {}, {};", d, s1, s2, s3));
                    }
                    GirDType::BF16 => {
                        self.emit(&format!("    fma.rn.bf16 {}, {}, {}, {};", d, s1, s2, s3));
                    }
                    GirDType::I32 => {
                        let tmp = self.alloc_tmp(PtxRegClass::B32);
                        self.emit(&format!("    mul.lo.s32 {}, {}, {};", tmp, s1, s2));
                        self.emit(&format!("    add.s32 {}, {}, {};", d, tmp, s3));
                    }
                    GirDType::I64 => {
                        let tmp = self.alloc_tmp(PtxRegClass::B64);
                        self.emit(&format!("    mul.lo.s64 {}, {}, {};", tmp, s1, s2));
                        self.emit(&format!("    add.s64 {}, {}, {};", d, tmp, s3));
                    }
                }
            }
            GirInstruction::Exp { dst, src, .. } => {
                let s = self.operand_as(src, GirDType::F32);
                let tmp = self.alloc_tmp(PtxRegClass::F32);
                let d = self.dst_reg(*dst, GirDType::F32);
                // log2(e) = 1.442695041 = 0x3FB8AA3B
                self.emit(&format!("    mul.f32 {}, {}, 0f3FB8AA3B;", tmp, s));
                self.emit(&format!("    ex2.approx.f32 {}, {};", d, tmp));
            }
            GirInstruction::Recip { dst, src, .. } => {
                let s = self.operand_as(src, GirDType::F32);
                let d = self.dst_reg(*dst, GirDType::F32);
                self.emit(&format!("    rcp.approx.f32 {}, {};", d, s));
            }

            // —— 比较（分配唯一谓词寄存器，正确传播到 BranchIf / Where / Masked*）——
            GirInstruction::Cmp { dst, op, src1, src2, dtype } => {
                let ptx_op = match op {
                    CmpOp::Eq => "eq",
                    CmpOp::Ne => "ne",
                    CmpOp::Lt => "lt",
                    CmpOp::Le => "le",
                    CmpOp::Gt => "gt",
                    CmpOp::Ge => "ge",
                };
                let s1 = self.operand_as(src1, *dtype);
                let s2 = self.operand_as(src2, *dtype);
                let pidx = self.alloc.gir_pred_reg(*dst);
                let pred = PtxRegClass::Pred.format_reg(pidx);
                self.emit(&format!(
                    "    setp.{}.{} {}, {}, {};",
                    ptx_op,
                    dtype.ptx_suffix(),
                    pred,
                    s1,
                    s2
                ));
            }

            // —— 分支 ——
            GirInstruction::BranchIf { cond, then_label, else_label } => {
                let pred = self.eval_to_pred(cond);
                self.emit(&format!("    @{} bra LABEL_{};", pred, then_label));
                self.emit(&format!("    bra LABEL_{};", else_label));
            }
            GirInstruction::Jump { target } => {
                self.emit(&format!("    bra LABEL_{};", target));
            }

            // —— GPU 全局内存 ——
            GirInstruction::GlobalLoad { dst, addr, dtype } => {
                let addr_s = self.operand_as(addr, GirDType::I64);
                let d = self.dst_reg(*dst, *dtype);
                let mem_ty = Self::mem_suffix(*dtype);
                self.emit(&format!("    ld.global.{} {}, [{}];", mem_ty, d, addr_s));
            }
            GirInstruction::GlobalStore { addr, src, dtype } => {
                let addr_s = self.operand_as(addr, GirDType::I64);
                let src_s = self.operand_as(src, *dtype);
                let mem_ty = Self::mem_suffix(*dtype);
                self.emit(&format!("    st.global.{} [{}], {};", mem_ty, addr_s, src_s));
            }
            GirInstruction::GlobalLoadV4 { dst_base, addr, dtype } => {
                let addr_s = self.operand_as(addr, GirDType::I64);
                let r0 = self.dst_reg(*dst_base, *dtype);
                let r1 = self.dst_reg(*dst_base + 1, *dtype);
                let r2 = self.dst_reg(*dst_base + 2, *dtype);
                let r3 = self.dst_reg(*dst_base + 3, *dtype);
                let mem_ty = Self::mem_suffix(*dtype);
                self.emit(&format!(
                    "    ld.global.v4.{} {{{}, {}, {}, {}}}, [{}];",
                    mem_ty, r0, r1, r2, r3, addr_s
                ));
            }
            GirInstruction::GlobalStoreV4 { addr, src_base, dtype } => {
                let addr_s = self.operand_as(addr, GirDType::I64);
                let s0 = self.operand_as(&GirOperand::Reg(*src_base), *dtype);
                let s1 = self.operand_as(&GirOperand::Reg(*src_base + 1), *dtype);
                let s2 = self.operand_as(&GirOperand::Reg(*src_base + 2), *dtype);
                let s3 = self.operand_as(&GirOperand::Reg(*src_base + 3), *dtype);
                let mem_ty = Self::mem_suffix(*dtype);
                self.emit(&format!(
                    "    st.global.v4.{} [{}], {{{}, {}, {}, {}}};",
                    mem_ty, addr_s, s0, s1, s2, s3
                ));
            }
            GirInstruction::GlobalLoadV2 { dst_base, addr, dtype } => {
                let addr_s = self.operand_as(addr, GirDType::I64);
                let r0 = self.dst_reg(*dst_base, *dtype);
                let r1 = self.dst_reg(*dst_base + 1, *dtype);
                let mem_ty = Self::mem_suffix(*dtype);
                self.emit(&format!(
                    "    ld.global.v2.{} {{{}, {}}}, [{}];",
                    mem_ty, r0, r1, addr_s
                ));
            }
            GirInstruction::GlobalStoreV2 { addr, src_base, dtype } => {
                let addr_s = self.operand_as(addr, GirDType::I64);
                let s0 = self.operand_as(&GirOperand::Reg(*src_base), *dtype);
                let s1 = self.operand_as(&GirOperand::Reg(*src_base + 1), *dtype);
                let mem_ty = Self::mem_suffix(*dtype);
                self.emit(&format!(
                    "    st.global.v2.{} [{}], {{{}, {}}};",
                    mem_ty, addr_s, s0, s1
                ));
            }

            // —— 共享内存（使用 smem 符号基址 + 类型化寄存器）——
            GirInstruction::SharedLoad { dst, addr, dtype } => {
                let smem_ptr = self.emit_smem_addr(addr);
                let d = self.dst_reg(*dst, *dtype);
                let mem_ty = Self::mem_suffix(*dtype);
                self.emit(&format!("    ld.shared.{} {}, [{}];", mem_ty, d, smem_ptr));
            }
            GirInstruction::SharedStore { addr, src, dtype } => {
                let smem_ptr = self.emit_smem_addr(addr);
                let src_s = self.operand_as(src, *dtype);
                let mem_ty = Self::mem_suffix(*dtype);
                self.emit(&format!("    st.shared.{} [{}], {};", mem_ty, smem_ptr, src_s));
            }

            // —— 同步与通信 ——
            GirInstruction::Barrier => {
                self.emit("    bar.sync 0;");
            }
            GirInstruction::WarpShuffle { dst, src, src_lane, op, dtype } => {
                let (ptx_op, clamp) = match op {
                    ShuffleOp::Idx => ("idx", "0x1f"),
                    ShuffleOp::Bfly | ShuffleOp::Xor => ("bfly", "0x1f"),
                    ShuffleOp::Up => ("up", "0x0"),
                    ShuffleOp::Down => ("down", "0x1f"),
                };
                let lane_s = self.operand_as(src_lane, GirDType::I32);
                if *dtype == GirDType::F32 {
                    let src_f = self.operand_as(src, GirDType::F32);
                    let src_b = self.alloc_tmp(PtxRegClass::B32);
                    let res_b = self.alloc_tmp(PtxRegClass::B32);
                    let d = self.dst_reg(*dst, GirDType::F32);
                    self.emit(&format!("    mov.b32 {}, {};", src_b, src_f));
                    self.emit(&format!(
                        "    shfl.sync.{}.b32 {}, {}, {}, {}, 0xffffffff;",
                        ptx_op, res_b, src_b, lane_s, clamp
                    ));
                    self.emit(&format!("    mov.b32 {}, {};", d, res_b));
                } else {
                    let src_b = self.operand_as(src, GirDType::I32);
                    let d = self.dst_reg(*dst, GirDType::I32);
                    self.emit(&format!(
                        "    shfl.sync.{}.b32 {}, {}, {}, {}, 0xffffffff;",
                        ptx_op, d, src_b, lane_s, clamp
                    ));
                }
            }

            // —— Tensor Core MMA（合规 PTX 操作数数量）——
            GirInstruction::Mma {
                dst,
                a,
                b,
                m,
                k,
                n,
                dtype_a,
                dtype_b,
                dtype_c,
            } => {
                let dc = dtype_c.ptx_suffix();
                let da = dtype_a.ptx_suffix();
                let db = dtype_b.ptx_suffix();
                let a_base = match a {
                    GirOperand::Reg(id) => *id,
                    _ => 0,
                };
                let b_base = match b {
                    GirOperand::Reg(id) => *id,
                    _ => 0,
                };

                if *m == 16 && *n == 8 && *k == 16 {
                    // PTX ISA m16n8k16 (f16/bf16 -> f32): 4 A regs (.b32), 2 B regs (.b32), 4 C/D regs (.f32)
                    let a0 = self.operand_as(&GirOperand::Reg(a_base), GirDType::I32);
                    let a1 = self.operand_as(&GirOperand::Reg(a_base + 1), GirDType::I32);
                    let a2 = self.operand_as(&GirOperand::Reg(a_base + 2), GirDType::I32);
                    let a3 = self.operand_as(&GirOperand::Reg(a_base + 3), GirDType::I32);
                    let b0 = self.operand_as(&GirOperand::Reg(b_base), GirDType::I32);
                    let b1 = self.operand_as(&GirOperand::Reg(b_base + 1), GirDType::I32);
                    let d0 = self.dst_reg(*dst, *dtype_c);
                    let d1 = self.dst_reg(*dst + 1, *dtype_c);
                    let d2 = self.dst_reg(*dst + 2, *dtype_c);
                    let d3 = self.dst_reg(*dst + 3, *dtype_c);
                    self.emit(&format!(
                        "    mma.sync.aligned.m16n8k16.row.col.{}.{}.{}.{} {{{}, {}, {}, {}}}, {{{}, {}, {}, {}}}, {{{}, {}}}, {{{}, {}, {}, {}}};",
                        dc, da, db, dc,
                        d0, d1, d2, d3,
                        a0, a1, a2, a3,
                        b0, b1,
                        d0, d1, d2, d3
                    ));
                } else if *m == 16 && *n == 8 && *k == 8 {
                    // PTX ISA m16n8k8 (f16/bf16 -> f32): 2 A regs (.b32), 1 B reg (.b32), 4 C/D regs (.f32)
                    let a0 = self.operand_as(&GirOperand::Reg(a_base), GirDType::I32);
                    let a1 = self.operand_as(&GirOperand::Reg(a_base + 1), GirDType::I32);
                    let b0 = self.operand_as(&GirOperand::Reg(b_base), GirDType::I32);
                    let d0 = self.dst_reg(*dst, *dtype_c);
                    let d1 = self.dst_reg(*dst + 1, *dtype_c);
                    let d2 = self.dst_reg(*dst + 2, *dtype_c);
                    let d3 = self.dst_reg(*dst + 3, *dtype_c);
                    self.emit(&format!(
                        "    mma.sync.aligned.m16n8k8.row.col.{}.{}.{}.{} {{{}, {}, {}, {}}}, {{{}, {}}}, {{{}}}, {{{}, {}, {}, {}}};",
                        dc, da, db, dc,
                        d0, d1, d2, d3,
                        a0, a1,
                        b0,
                        d0, d1, d2, d3
                    ));
                } else if *m == 8 && *n == 8 && *k == 4 && *dtype_c == GirDType::F64 {
                    // PTX ISA m8n8k4 (f64): 1 A reg (.f64), 1 B reg (.f64), 2 C/D regs (.f64)
                    let a0 = self.operand_as(&GirOperand::Reg(a_base), GirDType::F64);
                    let b0 = self.operand_as(&GirOperand::Reg(b_base), GirDType::F64);
                    let d0 = self.dst_reg(*dst, GirDType::F64);
                    let d1 = self.dst_reg(*dst + 1, GirDType::F64);
                    self.emit(&format!(
                        "    mma.sync.aligned.m8n8k4.row.col.f64.f64.f64.f64 {{{}, {}}}, {{{}}}, {{{}}}, {{{}, {}}};",
                        d0, d1, a0, b0, d0, d1
                    ));
                } else {
                    self.emit(&format!(
                        "    // MMA m={} n={} k={} dtype={}/{}->{} (should be expanded by TileExpander)",
                        m, n, k, da, db, dc
                    ));
                }
            }

            // —— 线程索引 ——
            GirInstruction::ThreadId { dst, dim } => {
                let d = match dim {
                    ThreadDim::X => "x",
                    ThreadDim::Y => "y",
                    ThreadDim::Z => "z",
                };
                let dst_s = self.dst_reg(*dst, GirDType::I32);
                self.emit(&format!("    mov.u32 {}, %tid.{};", dst_s, d));
            }
            GirInstruction::BlockId { dst, dim } => {
                let d = match dim {
                    ThreadDim::X => "x",
                    ThreadDim::Y => "y",
                    ThreadDim::Z => "z",
                };
                let dst_s = self.dst_reg(*dst, GirDType::I32);
                self.emit(&format!("    mov.u32 {}, %ctaid.{};", dst_s, d));
            }
            GirInstruction::BlockDim { dst, dim } => {
                let d = match dim {
                    ThreadDim::X => "x",
                    ThreadDim::Y => "y",
                    ThreadDim::Z => "z",
                };
                let dst_s = self.dst_reg(*dst, GirDType::I32);
                self.emit(&format!("    mov.u32 {}, %ntid.{};", dst_s, d));
            }
            GirInstruction::GridDim { dst, dim } => {
                let d = match dim {
                    ThreadDim::X => "x",
                    ThreadDim::Y => "y",
                    ThreadDim::Z => "z",
                };
                let dst_s = self.dst_reg(*dst, GirDType::I32);
                self.emit(&format!("    mov.u32 {}, %nctaid.{};", dst_s, d));
            }

            // —— 标签与返回 ——
            GirInstruction::Label { id } => {
                self.body.push_str(&format!("LABEL_{}:\n", id));
            }
            GirInstruction::Return => {
                self.emit("    ret;");
            }

            // —— 高级 Tile 操作（正常应在 tile_expansion pass 中被展开）——
            GirInstruction::SharedAlloc { dst, size, dtype } => {
                self.uses_smem = true;
                self.emit(&format!("    // SharedAlloc: reg={} size={}B dtype={}", dst, size, dtype));
                let dst_s = self.dst_reg(*dst, GirDType::I64);
                self.emit(&format!("    mov.s64 {}, 0;", dst_s));
            }
            GirInstruction::TileLoad { tile_rows, tile_cols, dtype, .. } => {
                self.emit(&format!("    // TileLoad: {}x{} dtype={} (should be expanded)", tile_rows, tile_cols, dtype));
            }
            GirInstruction::TileStore { tile_rows, tile_cols, dtype, .. } => {
                self.emit(&format!("    // TileStore: {}x{} dtype={} (should be expanded)", tile_rows, tile_cols, dtype));
            }
            GirInstruction::TileZeros { tile_rows, tile_cols, dtype, .. } => {
                self.emit(&format!("    // TileZeros: {}x{} dtype={} (should be expanded)", tile_rows, tile_cols, dtype));
            }
            GirInstruction::TileMatmul { m, k, n, .. } => {
                self.emit(&format!("    // TileMatmul: {}x{}x{} (should be expanded)", m, k, n));
            }

            // —— 谓词化安全全局访存（屏蔽通道绝不触碰内存！）——
            GirInstruction::MaskedGlobalLoad {
                dst,
                addr,
                mask,
                default_val,
                dtype,
            } => {
                let pred = self.eval_to_pred(mask);
                let addr_s = self.operand_as(addr, GirDType::I64);
                let def_s = self.operand_as(default_val, *dtype);
                let cls = PtxRegClass::from_dtype(*dtype);
                let mem_ty = Self::mem_suffix(*dtype);
                let loaded_tmp = self.alloc_tmp(cls);
                let d = self.dst_reg(*dst, *dtype);
                // 先用 default_val 初始化临时寄存器，仅当谓词为真时执行 ld.global，再用 selp 合并
                self.emit(&format!("    mov.{} {}, {};", mem_ty, loaded_tmp, def_s));
                self.emit(&format!(
                    "    @{} ld.global.{} {}, [{}];",
                    pred, mem_ty, loaded_tmp, addr_s
                ));
                self.emit(&format!(
                    "    selp.{} {}, {}, {}, {};",
                    mem_ty, d, loaded_tmp, def_s, pred
                ));
            }
            GirInstruction::MaskedGlobalStore { addr, src, mask, dtype } => {
                let pred = self.eval_to_pred(mask);
                let addr_s = self.operand_as(addr, GirDType::I64);
                let src_s = self.operand_as(src, *dtype);
                let mem_ty = Self::mem_suffix(*dtype);
                self.emit(&format!(
                    "    @{} st.global.{} [{}], {};",
                    pred, mem_ty, addr_s, src_s
                ));
            }

            // —— Warp 归约（使用 0xffffffff 全 warp 掩码与动态分配临时寄存器）——
            GirInstruction::Reduce { dst, src, op, dtype } => {
                if *dtype == GirDType::I32 {
                    let src_s = self.operand_as(src, GirDType::I32);
                    let acc = self.alloc_tmp(PtxRegClass::B32);
                    self.emit(&format!("    mov.s32 {}, {};", acc, src_s));
                    let ptx_op = match op {
                        ReduceOp::Sum => "add.s32",
                        ReduceOp::Max => "max.s32",
                        ReduceOp::Min => "min.s32",
                    };
                    for offset in [16u32, 8, 4, 2, 1] {
                        let shfl = self.alloc_tmp(PtxRegClass::B32);
                        self.emit(&format!(
                            "    shfl.sync.down.b32 {}, {}, {}, 0x1f, 0xffffffff;",
                            shfl, acc, offset
                        ));
                        self.emit(&format!("    {} {}, {}, {};", ptx_op, acc, acc, shfl));
                    }
                    let d = self.dst_reg(*dst, GirDType::I32);
                    self.emit(&format!(
                        "    shfl.sync.idx.b32 {}, {}, 0, 0x1f, 0xffffffff;",
                        d, acc
                    ));
                } else {
                    let src_s = self.operand_as(src, GirDType::F32);
                    let acc = self.alloc_tmp(PtxRegClass::F32);
                    self.emit(&format!("    mov.f32 {}, {};", acc, src_s));
                    let ptx_op = match op {
                        ReduceOp::Sum => "add.f32",
                        ReduceOp::Max => "max.f32",
                        ReduceOp::Min => "min.f32",
                    };
                    for offset in [16u32, 8, 4, 2, 1] {
                        let b_in = self.alloc_tmp(PtxRegClass::B32);
                        let b_out = self.alloc_tmp(PtxRegClass::B32);
                        let f_shfl = self.alloc_tmp(PtxRegClass::F32);
                        self.emit(&format!("    mov.b32 {}, {};", b_in, acc));
                        self.emit(&format!(
                            "    shfl.sync.down.b32 {}, {}, {}, 0x1f, 0xffffffff;",
                            b_out, b_in, offset
                        ));
                        self.emit(&format!("    mov.b32 {}, {};", f_shfl, b_out));
                        self.emit(&format!("    {} {}, {}, {};", ptx_op, acc, acc, f_shfl));
                    }
                    let b_fin_in = self.alloc_tmp(PtxRegClass::B32);
                    let b_fin_out = self.alloc_tmp(PtxRegClass::B32);
                    let d = self.dst_reg(*dst, GirDType::F32);
                    self.emit(&format!("    mov.b32 {}, {};", b_fin_in, acc));
                    self.emit(&format!(
                        "    shfl.sync.idx.b32 {}, {}, 0, 0x1f, 0xffffffff;",
                        b_fin_out, b_fin_in
                    ));
                    self.emit(&format!("    mov.b32 {}, {};", d, b_fin_out));
                }
            }

            // —— Where（与 Cmp 谓词寄存器无缝互通）——
            GirInstruction::Where { dst, cond, then_val, else_val, dtype } => {
                let pred = self.eval_to_pred(cond);
                let then_s = self.operand_as(then_val, *dtype);
                let else_s = self.operand_as(else_val, *dtype);
                let d = self.dst_reg(*dst, *dtype);
                let selp_ty = Self::mem_suffix(*dtype);
                self.emit(&format!(
                    "    selp.{} {}, {}, {}, {};",
                    selp_ty, d, then_s, else_s, pred
                ));
            }

            // —— 数学函数 ——
            GirInstruction::Sqrt { dst, src, .. } => {
                let s = self.operand_as(src, GirDType::F32);
                let d = self.dst_reg(*dst, GirDType::F32);
                self.emit(&format!("    sqrt.approx.f32 {}, {};", d, s));
            }
            GirInstruction::Log { dst, src, .. } => {
                let s = self.operand_as(src, GirDType::F32);
                let tmp = self.alloc_tmp(PtxRegClass::F32);
                let d = self.dst_reg(*dst, GirDType::F32);
                self.emit(&format!("    lg2.approx.f32 {}, {};", tmp, s));
                self.emit(&format!("    mul.f32 {}, {}, 0f3F317218;", d, tmp));
            }
            GirInstruction::Rsqrt { dst, src, .. } => {
                let s = self.operand_as(src, GirDType::F32);
                let d = self.dst_reg(*dst, GirDType::F32);
                self.emit(&format!("    rsqrt.approx.f32 {}, {};", d, s));
            }
            GirInstruction::Abs { dst, src, dtype } => {
                let s = self.operand_as(src, *dtype);
                let d = self.dst_reg(*dst, *dtype);
                self.emit(&format!("    abs.{} {}, {};", dtype.ptx_suffix(), d, s));
            }
            GirInstruction::Max { dst, src1, src2, dtype } => {
                let s1 = self.operand_as(src1, *dtype);
                let s2 = self.operand_as(src2, *dtype);
                let d = self.dst_reg(*dst, *dtype);
                self.emit(&format!("    max.{} {}, {}, {};", dtype.ptx_suffix(), d, s1, s2));
            }
            GirInstruction::Min { dst, src1, src2, dtype } => {
                let s1 = self.operand_as(src1, *dtype);
                let s2 = self.operand_as(src2, *dtype);
                let d = self.dst_reg(*dst, *dtype);
                self.emit(&format!("    min.{} {}, {}, {};", dtype.ptx_suffix(), d, s1, s2));
            }
            GirInstruction::Tanh { dst, src, .. } => {
                let s = self.operand_as(src, GirDType::F32);
                let scaled = self.alloc_tmp(PtxRegClass::F32);
                let exp_v = self.alloc_tmp(PtxRegClass::F32);
                let one_plus = self.alloc_tmp(PtxRegClass::F32);
                let recip = self.alloc_tmp(PtxRegClass::F32);
                let two_sig = self.alloc_tmp(PtxRegClass::F32);
                let d = self.dst_reg(*dst, GirDType::F32);
                self.emit(&format!("    mul.f32 {}, {}, 0fC038AA3B;", scaled, s));
                self.emit(&format!("    ex2.approx.f32 {}, {};", exp_v, scaled));
                self.emit(&format!("    add.f32 {}, {}, 0f3F800000;", one_plus, exp_v));
                self.emit(&format!("    rcp.approx.f32 {}, {};", recip, one_plus));
                self.emit(&format!("    mul.f32 {}, {}, 0f40000000;", two_sig, recip));
                self.emit(&format!("    sub.f32 {}, {}, 0f3F800000;", d, two_sig));
            }
            GirInstruction::Cos { dst, src, .. } => {
                let s = self.operand_as(src, GirDType::F32);
                let d = self.dst_reg(*dst, GirDType::F32);
                self.emit(&format!("    cos.approx.f32 {}, {};", d, s));
            }
            GirInstruction::Sin { dst, src, .. } => {
                let s = self.operand_as(src, GirDType::F32);
                let d = self.dst_reg(*dst, GirDType::F32);
                self.emit(&format!("    sin.approx.f32 {}, {};", d, s));
            }
            GirInstruction::Clamp { dst, src, lo, hi, dtype } => {
                let s = self.operand_as(src, *dtype);
                let l = self.operand_as(lo, *dtype);
                let h = self.operand_as(hi, *dtype);
                let cls = PtxRegClass::from_dtype(*dtype);
                let max_val = self.alloc_tmp(cls);
                let d = self.dst_reg(*dst, *dtype);
                self.emit(&format!("    max.{} {}, {}, {};", dtype.ptx_suffix(), max_val, s, l));
                self.emit(&format!("    min.{} {}, {}, {};", dtype.ptx_suffix(), d, max_val, h));
            }
            GirInstruction::Lerp { dst, a, b, t, .. } => {
                let av = self.operand_as(a, GirDType::F32);
                let bv = self.operand_as(b, GirDType::F32);
                let tv = self.operand_as(t, GirDType::F32);
                let diff = self.alloc_tmp(PtxRegClass::F32);
                let d = self.dst_reg(*dst, GirDType::F32);
                self.emit(&format!("    sub.f32 {}, {}, {};", diff, bv, av));
                self.emit(&format!("    fma.rn.f32 {}, {}, {}, {};", d, diff, tv, av));
            }
            GirInstruction::Ceil { dst, src, .. } => {
                let s = self.operand_as(src, GirDType::F32);
                let d = self.dst_reg(*dst, GirDType::F32);
                self.emit(&format!("    cvt.rpi.f32.f32 {}, {};", d, s));
            }
            GirInstruction::Floor { dst, src, .. } => {
                let s = self.operand_as(src, GirDType::F32);
                let d = self.dst_reg(*dst, GirDType::F32);
                self.emit(&format!("    cvt.rmi.f32.f32 {}, {};", d, s));
            }
            GirInstruction::Pow { dst, base, exp, .. } => {
                let bv = self.operand_as(base, GirDType::F32);
                let ev = self.operand_as(exp, GirDType::F32);
                let log_val = self.alloc_tmp(PtxRegClass::F32);
                let scaled = self.alloc_tmp(PtxRegClass::F32);
                let d = self.dst_reg(*dst, GirDType::F32);
                self.emit(&format!("    lg2.approx.f32 {}, {};", log_val, bv));
                self.emit(&format!("    mul.f32 {}, {}, {};", scaled, log_val, ev));
                self.emit(&format!("    ex2.approx.f32 {}, {};", d, scaled));
            }
        }
    }
}

impl Default for PtxCompiler {
    fn default() -> Self {
        Self::new()
    }
}

/// GpuBackend trait 实现
impl super::GpuBackend for PtxCompiler {
    type Output = String;

    fn compile(&mut self, gir: &GirProgram) -> Self::Output {
        PtxCompiler::compile(self, gir)
    }

    fn target_name(&self) -> &str {
        "ptx"
    }
}
