//! GIR 指令集与数据结构定义

use std::fmt;
use karte_hir::FloatKind;

/// GIR 操作数 — GPU 感知的值表示
#[derive(Debug, Clone, PartialEq)]
pub enum GirOperand {
    /// 虚拟寄存器
    Reg(usize),
    /// 立即数（存储为 i64，浮点数存储为 bit pattern）
    Imm(i64),
    /// 标签引用
    Label(usize),
    /// 参数引用（kernel 参数索引）
    Param(usize),
}

/// 数据类型 — 决定 GPU 指令的类型后缀
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GirDType {
    I32,
    I64,
    F16,
    BF16,
    F32,
    F64,
}

impl GirDType {
    /// 字节大小
    pub fn size_in_bytes(&self) -> usize {
        match self {
            GirDType::I32 => 4,
            GirDType::I64 | GirDType::F64 => 8,
            GirDType::F16 | GirDType::BF16 => 2,
            GirDType::F32 => 4,
        }
    }

    /// PTX 类型后缀 — NVIDIA 后端使用
    pub fn ptx_suffix(&self) -> &'static str {
        match self {
            GirDType::I32 => "s32",
            GirDType::I64 => "s64",
            GirDType::F16 => "f16",
            GirDType::BF16 => "bf16",
            GirDType::F32 => "f32",
            GirDType::F64 => "f64",
        }
    }

    /// SPIR-V 类型名称 — AMD/Intel/OpenCL 后端使用
    pub fn spirv_suffix(&self) -> &'static str {
        match self {
            GirDType::I32 => "i32",
            GirDType::I64 => "i64",
            GirDType::F16 => "f16",
            GirDType::BF16 => "bf16",
            GirDType::F32 => "f32",
            GirDType::F64 => "f64",
        }
    }

    /// 是否为浮点类型
    pub fn is_float(&self) -> bool {
        matches!(self, GirDType::F16 | GirDType::BF16 | GirDType::F32 | GirDType::F64)
    }

    /// 是否为 64 位类型
    pub fn is_64bit(&self) -> bool {
        matches!(self, GirDType::I64 | GirDType::F64)
    }
}

/// 后端类型映射 trait — 每个后端实现自己的类型命名
pub trait TypeMapper {
    fn map(&self, dtype: GirDType) -> &'static str;
}

/// PTX 后端类型映射器
pub struct PtxTypeMapper;
impl TypeMapper for PtxTypeMapper {
    fn map(&self, dtype: GirDType) -> &'static str {
        dtype.ptx_suffix()
    }
}

/// SPIR-V 后端类型映射器
pub struct SpirvTypeMapper;
impl TypeMapper for SpirvTypeMapper {
    fn map(&self, dtype: GirDType) -> &'static str {
        dtype.spirv_suffix()
    }
}

impl fmt::Display for GirDType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.ptx_suffix())
    }
}

/// 线程维度
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThreadDim {
    X,
    Y,
    Z,
}

/// 比较操作符
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CmpOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

/// Shuffle 操作类型
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShuffleOp {
    /// 从指定 lane 获取值
    Idx,
    /// 蝶形交换
    Bfly,
    /// 向上聚类
    Up,
    /// 向下聚类
    Down,
    /// 异或
    Xor,
}

/// Warp 级归约操作类型
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReduceOp {
    Sum,
    Max,
    Min,
}

/// GIR 指令 — GPU 感知的中间表示
#[derive(Debug, Clone, PartialEq)]
pub enum GirInstruction {
    // —— 标量算术指令（每个线程执行）——
    Move { dst: usize, src: GirOperand },
    Add { dst: usize, src1: GirOperand, src2: GirOperand, dtype: GirDType },
    Sub { dst: usize, src1: GirOperand, src2: GirOperand, dtype: GirDType },
    Mul { dst: usize, src1: GirOperand, src2: GirOperand, dtype: GirDType },
    Div { dst: usize, src1: GirOperand, src2: GirOperand, dtype: GirDType },
    /// 取余: dst = src1 % src2
    Mod { dst: usize, src1: GirOperand, src2: GirOperand, dtype: GirDType },
    /// 融合乘加: dst = src1 * src2 + src3
    Fma { dst: usize, src1: GirOperand, src2: GirOperand, src3: GirOperand, dtype: GirDType },
    /// 近似指数函数: dst ≈ exp(src)
    /// PtxCompiler 展开为: mul.f32 (×log2(e)) + ex2.approx.f32
    Exp { dst: usize, src: GirOperand, dtype: GirDType },
    /// 倒数: dst = 1.0 / src（PTX: recip.approx）
    Recip { dst: usize, src: GirOperand, dtype: GirDType },

    // —— 比较与分支 ——
    Cmp { dst: usize, op: CmpOp, src1: GirOperand, src2: GirOperand, dtype: GirDType },
    /// 条件为真跳转
    BranchIf { cond: GirOperand, then_label: usize, else_label: usize },
    /// 无条件跳转
    Jump { target: usize },

    // —— GPU 内存层次 ——
    /// 从全局内存标量加载
    GlobalLoad { dst: usize, addr: GirOperand, dtype: GirDType },
    /// 存储到全局内存（标量）
    GlobalStore { addr: GirOperand, src: GirOperand, dtype: GirDType },
    /// 向量化加载 — 一次加载 4 个连续 f32（128-bit），结果放入 dst..dst+3 寄存器
    /// addr 必须是 16 字节对齐的
    GlobalLoadV4 { dst_base: usize, addr: GirOperand, dtype: GirDType },
    /// 向量化存储 — 将 src_base..src_base+3 的 4 个 f32 一次写入
    GlobalStoreV4 { addr: GirOperand, src_base: usize, dtype: GirDType },
    /// 向量化加载 2 个 f32（64-bit）
    GlobalLoadV2 { dst_base: usize, addr: GirOperand, dtype: GirDType },
    /// 向量化存储 2 个 f32
    GlobalStoreV2 { addr: GirOperand, src_base: usize, dtype: GirDType },
    /// 从共享内存加载
    SharedLoad { dst: usize, addr: GirOperand, dtype: GirDType },
    /// 存储到共享内存
    SharedStore { addr: GirOperand, src: GirOperand, dtype: GirDType },

    // —— GPU 同步与通信 ——
    /// 线程块屏障同步
    Barrier,
    /// Warp shuffle
    WarpShuffle { dst: usize, src: GirOperand, src_lane: GirOperand, op: ShuffleOp, dtype: GirDType },

    // —— Tensor Core ——
    /// 矩阵乘加: dst = a × b + dst
    Mma {
        dst: usize, a: GirOperand, b: GirOperand,
        m: usize, k: usize, n: usize,
        dtype_a: GirDType, dtype_b: GirDType, dtype_c: GirDType,
    },

    // —— 高级 Tile 操作（在 tile_expansion pass 中展开为线程级指令）——
    /// 声明共享内存
    SharedAlloc { dst: usize, size: usize, dtype: GirDType },
    /// 从全局内存加载 tile 到共享内存/寄存器
    /// base=张量基地址, row/col=起始坐标, tile_rows/tile_cols=tile大小, stride=行步幅
    TileLoad {
        dst: usize, base: GirOperand, row: GirOperand, col: GirOperand,
        tile_rows: usize, tile_cols: usize, stride: GirOperand, dtype: GirDType,
    },
    /// 将 tile 从寄存器/共享内存写回全局内存
    TileStore {
        base: GirOperand, row: GirOperand, col: GirOperand,
        src: usize, tile_rows: usize, tile_cols: usize, stride: GirOperand, dtype: GirDType,
    },
    /// 零初始化 tile（累加器）
    TileZeros { dst: usize, tile_rows: usize, tile_cols: usize, dtype: GirDType },
    /// Tile 矩阵乘法: dst += a × b
    TileMatmul {
        dst: usize, a: usize, b: usize,
        m: usize, k: usize, n: usize,
        dtype_a: GirDType, dtype_b: GirDType, dtype_c: GirDType,
    },

    // —— 线程索引 ——
    /// 获取线程索引: dst = threadIdx.{dim}
    ThreadId { dst: usize, dim: ThreadDim },
    /// 获取块索引: dst = blockIdx.{dim}
    BlockId { dst: usize, dim: ThreadDim },
    /// 获取块维度: dst = blockDim.{dim}
    BlockDim { dst: usize, dim: ThreadDim },
    /// 获取网格维度: dst = gridDim.{dim}
    GridDim { dst: usize, dim: ThreadDim },

    // —— 高级数学与条件操作 ——
    /// 带掩码的全局内存加载: if mask != 0 { dst = [addr] } else { dst = default_val }
    MaskedGlobalLoad { dst: usize, addr: GirOperand, mask: GirOperand, default_val: GirOperand, dtype: GirDType },
    /// 带掩码的全局内存存储
    MaskedGlobalStore { addr: GirOperand, src: GirOperand, mask: GirOperand, dtype: GirDType },
    /// Warp 级归约: dst = reduce(src) across warp lanes
    Reduce { dst: usize, src: GirOperand, op: ReduceOp, dtype: GirDType },
    /// 条件选择: dst = cond != 0 ? then_val : else_val
    Where { dst: usize, cond: GirOperand, then_val: GirOperand, else_val: GirOperand, dtype: GirDType },
    /// 平方根: dst = sqrt(src)
    Sqrt { dst: usize, src: GirOperand, dtype: GirDType },
    /// 自然对数: dst = ln(src)
    Log { dst: usize, src: GirOperand, dtype: GirDType },
    /// 倒数平方根: dst = 1/sqrt(src)
    Rsqrt { dst: usize, src: GirOperand, dtype: GirDType },
    /// 绝对值: dst = |src|
    Abs { dst: usize, src: GirOperand, dtype: GirDType },
    /// 最大值: dst = max(src1, src2)
    Max { dst: usize, src1: GirOperand, src2: GirOperand, dtype: GirDType },
    /// 最小值: dst = min(src1, src2)
    Min { dst: usize, src1: GirOperand, src2: GirOperand, dtype: GirDType },
    /// tanh: dst = tanh(src)
    Tanh { dst: usize, src: GirOperand, dtype: GirDType },
    /// cos: dst = cos(src)
    Cos { dst: usize, src: GirOperand, dtype: GirDType },
    /// sin: dst = sin(src)
    Sin { dst: usize, src: GirOperand, dtype: GirDType },
    /// clamp: dst = min(max(src, lo), hi)
    Clamp { dst: usize, src: GirOperand, lo: GirOperand, hi: GirOperand, dtype: GirDType },
    /// lerp: dst = a + t * (b - a)
    Lerp { dst: usize, a: GirOperand, b: GirOperand, t: GirOperand, dtype: GirDType },
    /// ceil: dst = ceil(src)
    Ceil { dst: usize, src: GirOperand, dtype: GirDType },
    /// floor: dst = floor(src)
    Floor { dst: usize, src: GirOperand, dtype: GirDType },
    /// pow: dst = base^exp (近似实现, pow = 2^(exp * log2(base)))
    Pow { dst: usize, base: GirOperand, exp: GirOperand, dtype: GirDType },

    // —— 标签与控制流 ——
    Label { id: usize },
    Return,
}

/// GIR kernel 参数
#[derive(Debug, Clone)]
pub struct GirParam {
    pub name: String,
    pub dtype: GirDType,
    /// 是否为指针（Tensor 参数）
    pub is_ptr: bool,
}

/// GIR 函数 = 一个 GPU kernel
#[derive(Debug, Clone)]
pub struct GirFunction {
    pub name: String,
    pub instructions: Vec<GirInstruction>,
    pub params: Vec<GirParam>,
    /// 声明的共享内存总量（字节）
    pub shared_mem_size: usize,
    /// 下一个虚拟寄存器 ID
    pub next_reg: usize,
    /// 下一个标签 ID
    pub next_label: usize,
    /// 建议 grid 配置
    pub grid_dim: (usize, usize, usize),
    /// 建议 block 配置
    pub block_dim: (usize, usize, usize),
}

impl GirFunction {
    pub fn new(name: String) -> Self {
        Self {
            name,
            instructions: Vec::new(),
            params: Vec::new(),
            shared_mem_size: 0,
            next_reg: 0,
            next_label: 0,
            grid_dim: (1, 1, 1),
            block_dim: (256, 1, 1),
        }
    }

    /// 分配新寄存器
    pub fn alloc_reg(&mut self) -> usize {
        let id = self.next_reg;
        self.next_reg += 1;
        id
    }

    /// 分配 N 个连续寄存器，返回起始 ID
    /// 用于向量化操作（如 GlobalLoadV4 需要 4 个连续寄存器）
    pub fn alloc_regs(&mut self, n: usize) -> usize {
        let id = self.next_reg;
        self.next_reg += n;
        id
    }

    /// 分配新标签
    pub fn alloc_label(&mut self) -> usize {
        let id = self.next_label;
        self.next_label += 1;
        id
    }

    /// 添加指令
    pub fn emit(&mut self, instr: GirInstruction) {
        self.instructions.push(instr);
    }
}

/// GIR 程序 = 一组 GPU kernel
#[derive(Debug, Clone, Default)]
pub struct GirProgram {
    pub kernels: Vec<GirFunction>,
}

impl GirProgram {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_kernel(&mut self, kernel: GirFunction) {
        self.kernels.push(kernel);
    }
}

/// 将 FloatKind 转换为 GirDType
impl From<FloatKind> for GirDType {
    fn from(fk: FloatKind) -> Self {
        match fk {
            FloatKind::F16 => GirDType::F16,
            FloatKind::BF16 => GirDType::BF16,
            FloatKind::F32 => GirDType::F32,
            FloatKind::F64 => GirDType::F64,
        }
    }
}

impl GirInstruction {
    /// 返回指令定义（写入）的所有寄存器 ID
    pub fn defined_regs(&self) -> Vec<usize> {
        match self {
            GirInstruction::Move { dst, .. }
            | GirInstruction::Add { dst, .. }
            | GirInstruction::Sub { dst, .. }
            | GirInstruction::Mul { dst, .. }
            | GirInstruction::Div { dst, .. }
            | GirInstruction::Mod { dst, .. }
            | GirInstruction::Fma { dst, .. }
            | GirInstruction::Exp { dst, .. }
            | GirInstruction::Recip { dst, .. }
            | GirInstruction::Cmp { dst, .. }
            | GirInstruction::GlobalLoad { dst, .. }
            | GirInstruction::SharedLoad { dst, .. }
            | GirInstruction::WarpShuffle { dst, .. }
            | GirInstruction::SharedAlloc { dst, .. }
            | GirInstruction::TileLoad { dst, .. }
            | GirInstruction::TileZeros { dst, .. }
            | GirInstruction::TileMatmul { dst, .. }
            | GirInstruction::ThreadId { dst, .. }
            | GirInstruction::BlockId { dst, .. }
            | GirInstruction::BlockDim { dst, .. }
            | GirInstruction::GridDim { dst, .. }
            | GirInstruction::MaskedGlobalLoad { dst, .. }
            | GirInstruction::Reduce { dst, .. }
            | GirInstruction::Where { dst, .. }
            | GirInstruction::Sqrt { dst, .. }
            | GirInstruction::Log { dst, .. }
            | GirInstruction::Rsqrt { dst, .. }
            | GirInstruction::Abs { dst, .. }
            | GirInstruction::Max { dst, .. }
            | GirInstruction::Min { dst, .. }
            | GirInstruction::Tanh { dst, .. }
            | GirInstruction::Cos { dst, .. }
            | GirInstruction::Sin { dst, .. }
            | GirInstruction::Clamp { dst, .. }
            | GirInstruction::Lerp { dst, .. }
            | GirInstruction::Ceil { dst, .. }
            | GirInstruction::Floor { dst, .. }
            | GirInstruction::Pow { dst, .. } => vec![*dst],
            GirInstruction::GlobalLoadV4 { dst_base, .. } => {
                vec![*dst_base, *dst_base + 1, *dst_base + 2, *dst_base + 3]
            }
            GirInstruction::GlobalLoadV2 { dst_base, .. } => {
                vec![*dst_base, *dst_base + 1]
            }
            GirInstruction::Mma { dst, .. } => {
                vec![*dst, *dst + 1, *dst + 2, *dst + 3]
            }
            GirInstruction::BranchIf { .. }
            | GirInstruction::Jump { .. }
            | GirInstruction::GlobalStore { .. }
            | GirInstruction::GlobalStoreV4 { .. }
            | GirInstruction::GlobalStoreV2 { .. }
            | GirInstruction::SharedStore { .. }
            | GirInstruction::Barrier
            | GirInstruction::TileStore { .. }
            | GirInstruction::MaskedGlobalStore { .. }
            | GirInstruction::Label { .. }
            | GirInstruction::Return => vec![],
        }
    }

    /// 返回指令读取（使用）的所有寄存器 ID
    pub fn used_regs(&self) -> Vec<usize> {
        let mut regs = Vec::new();
        self.visit_operands(|op| {
            if let GirOperand::Reg(r) = op {
                regs.push(*r);
            }
        });
        match self {
            GirInstruction::GlobalStoreV4 { src_base, .. } => {
                regs.push(*src_base);
                regs.push(*src_base + 1);
                regs.push(*src_base + 2);
                regs.push(*src_base + 3);
            }
            GirInstruction::GlobalStoreV2 { src_base, .. } => {
                regs.push(*src_base);
                regs.push(*src_base + 1);
            }
            GirInstruction::Mma { dst, .. } => {
                regs.push(*dst);
            }
            GirInstruction::TileStore { src, .. } => {
                regs.push(*src);
            }
            GirInstruction::TileMatmul { dst, a, b, .. } => {
                regs.push(*dst);
                regs.push(*a);
                regs.push(*b);
            }
            _ => {}
        }
        regs
    }

    /// 遍历指令中的所有 GirOperand（只读）
    pub fn visit_operands<F: FnMut(&GirOperand)>(&self, mut f: F) {
        match self {
            GirInstruction::Move { src, .. }
            | GirInstruction::Exp { src, .. }
            | GirInstruction::Recip { src, .. }
            | GirInstruction::Reduce { src, .. }
            | GirInstruction::Sqrt { src, .. }
            | GirInstruction::Log { src, .. }
            | GirInstruction::Rsqrt { src, .. }
            | GirInstruction::Abs { src, .. }
            | GirInstruction::Tanh { src, .. }
            | GirInstruction::Cos { src, .. }
            | GirInstruction::Sin { src, .. }
            | GirInstruction::Ceil { src, .. }
            | GirInstruction::Floor { src, .. } => f(src),

            GirInstruction::Add { src1, src2, .. }
            | GirInstruction::Sub { src1, src2, .. }
            | GirInstruction::Mul { src1, src2, .. }
            | GirInstruction::Div { src1, src2, .. }
            | GirInstruction::Mod { src1, src2, .. }
            | GirInstruction::Cmp { src1, src2, .. }
            | GirInstruction::Max { src1, src2, .. }
            | GirInstruction::Min { src1, src2, .. } => {
                f(src1);
                f(src2);
            }

            GirInstruction::Fma { src1, src2, src3, .. } => {
                f(src1);
                f(src2);
                f(src3);
            }
            GirInstruction::BranchIf { cond, .. } => f(cond),
            GirInstruction::GlobalLoad { addr, .. }
            | GirInstruction::GlobalLoadV4 { addr, .. }
            | GirInstruction::GlobalLoadV2 { addr, .. }
            | GirInstruction::GlobalStoreV4 { addr, .. }
            | GirInstruction::GlobalStoreV2 { addr, .. }
            | GirInstruction::SharedLoad { addr, .. } => f(addr),

            GirInstruction::GlobalStore { addr, src, .. }
            | GirInstruction::SharedStore { addr, src, .. } => {
                f(addr);
                f(src);
            }
            GirInstruction::WarpShuffle { src, src_lane, .. } => {
                f(src);
                f(src_lane);
            }
            GirInstruction::Mma { a, b, .. } => {
                f(a);
                f(b);
            }
            GirInstruction::TileLoad { base, row, col, stride, .. }
            | GirInstruction::TileStore { base, row, col, stride, .. } => {
                f(base);
                f(row);
                f(col);
                f(stride);
            }
            GirInstruction::MaskedGlobalLoad { addr, mask, default_val, .. } => {
                f(addr);
                f(mask);
                f(default_val);
            }
            GirInstruction::MaskedGlobalStore { addr, src, mask, .. } => {
                f(addr);
                f(src);
                f(mask);
            }
            GirInstruction::Where { cond, then_val, else_val, .. } => {
                f(cond);
                f(then_val);
                f(else_val);
            }
            GirInstruction::Clamp { src, lo, hi, .. } => {
                f(src);
                f(lo);
                f(hi);
            }
            GirInstruction::Lerp { a, b, t, .. } => {
                f(a);
                f(b);
                f(t);
            }
            GirInstruction::Pow { base, exp, .. } => {
                f(base);
                f(exp);
            }
            GirInstruction::Jump { .. }
            | GirInstruction::Barrier
            | GirInstruction::SharedAlloc { .. }
            | GirInstruction::TileZeros { .. }
            | GirInstruction::TileMatmul { .. }
            | GirInstruction::ThreadId { .. }
            | GirInstruction::BlockId { .. }
            | GirInstruction::BlockDim { .. }
            | GirInstruction::GridDim { .. }
            | GirInstruction::Label { .. }
            | GirInstruction::Return => {}
        }
    }

    /// 遍历并可变修改指令中的所有 GirOperand
    pub fn visit_operands_mut<F: FnMut(&mut GirOperand)>(&mut self, mut f: F) {
        match self {
            GirInstruction::Move { src, .. }
            | GirInstruction::Exp { src, .. }
            | GirInstruction::Recip { src, .. }
            | GirInstruction::Reduce { src, .. }
            | GirInstruction::Sqrt { src, .. }
            | GirInstruction::Log { src, .. }
            | GirInstruction::Rsqrt { src, .. }
            | GirInstruction::Abs { src, .. }
            | GirInstruction::Tanh { src, .. }
            | GirInstruction::Cos { src, .. }
            | GirInstruction::Sin { src, .. }
            | GirInstruction::Ceil { src, .. }
            | GirInstruction::Floor { src, .. } => f(src),

            GirInstruction::Add { src1, src2, .. }
            | GirInstruction::Sub { src1, src2, .. }
            | GirInstruction::Mul { src1, src2, .. }
            | GirInstruction::Div { src1, src2, .. }
            | GirInstruction::Mod { src1, src2, .. }
            | GirInstruction::Cmp { src1, src2, .. }
            | GirInstruction::Max { src1, src2, .. }
            | GirInstruction::Min { src1, src2, .. } => {
                f(src1);
                f(src2);
            }

            GirInstruction::Fma { src1, src2, src3, .. } => {
                f(src1);
                f(src2);
                f(src3);
            }
            GirInstruction::BranchIf { cond, .. } => f(cond),
            GirInstruction::GlobalLoad { addr, .. }
            | GirInstruction::GlobalLoadV4 { addr, .. }
            | GirInstruction::GlobalLoadV2 { addr, .. }
            | GirInstruction::GlobalStoreV4 { addr, .. }
            | GirInstruction::GlobalStoreV2 { addr, .. }
            | GirInstruction::SharedLoad { addr, .. } => f(addr),

            GirInstruction::GlobalStore { addr, src, .. }
            | GirInstruction::SharedStore { addr, src, .. } => {
                f(addr);
                f(src);
            }
            GirInstruction::WarpShuffle { src, src_lane, .. } => {
                f(src);
                f(src_lane);
            }
            GirInstruction::Mma { a, b, .. } => {
                f(a);
                f(b);
            }
            GirInstruction::TileLoad { base, row, col, stride, .. }
            | GirInstruction::TileStore { base, row, col, stride, .. } => {
                f(base);
                f(row);
                f(col);
                f(stride);
            }
            GirInstruction::MaskedGlobalLoad { addr, mask, default_val, .. } => {
                f(addr);
                f(mask);
                f(default_val);
            }
            GirInstruction::MaskedGlobalStore { addr, src, mask, .. } => {
                f(addr);
                f(src);
                f(mask);
            }
            GirInstruction::Where { cond, then_val, else_val, .. } => {
                f(cond);
                f(then_val);
                f(else_val);
            }
            GirInstruction::Clamp { src, lo, hi, .. } => {
                f(src);
                f(lo);
                f(hi);
            }
            GirInstruction::Lerp { a, b, t, .. } => {
                f(a);
                f(b);
                f(t);
            }
            GirInstruction::Pow { base, exp, .. } => {
                f(base);
                f(exp);
            }
            GirInstruction::Jump { .. }
            | GirInstruction::Barrier
            | GirInstruction::SharedAlloc { .. }
            | GirInstruction::TileZeros { .. }
            | GirInstruction::TileMatmul { .. }
            | GirInstruction::ThreadId { .. }
            | GirInstruction::BlockId { .. }
            | GirInstruction::BlockDim { .. }
            | GirInstruction::GridDim { .. }
            | GirInstruction::Label { .. }
            | GirInstruction::Return => {}
        }
    }

    /// 重映射所有寄存器（包括 dst 和所有源寄存器）
    pub fn remap_regs_with<F: Fn(usize) -> usize>(&mut self, f: F) {
        self.visit_operands_mut(|op| {
            if let GirOperand::Reg(r) = op {
                *r = f(*r);
            }
        });
        match self {
            GirInstruction::Move { dst, .. }
            | GirInstruction::Add { dst, .. }
            | GirInstruction::Sub { dst, .. }
            | GirInstruction::Mul { dst, .. }
            | GirInstruction::Div { dst, .. }
            | GirInstruction::Mod { dst, .. }
            | GirInstruction::Fma { dst, .. }
            | GirInstruction::Exp { dst, .. }
            | GirInstruction::Recip { dst, .. }
            | GirInstruction::Cmp { dst, .. }
            | GirInstruction::GlobalLoad { dst, .. }
            | GirInstruction::SharedLoad { dst, .. }
            | GirInstruction::WarpShuffle { dst, .. }
            | GirInstruction::Mma { dst, .. }
            | GirInstruction::SharedAlloc { dst, .. }
            | GirInstruction::TileLoad { dst, .. }
            | GirInstruction::TileZeros { dst, .. }
            | GirInstruction::ThreadId { dst, .. }
            | GirInstruction::BlockId { dst, .. }
            | GirInstruction::BlockDim { dst, .. }
            | GirInstruction::GridDim { dst, .. }
            | GirInstruction::MaskedGlobalLoad { dst, .. }
            | GirInstruction::Reduce { dst, .. }
            | GirInstruction::Where { dst, .. }
            | GirInstruction::Sqrt { dst, .. }
            | GirInstruction::Log { dst, .. }
            | GirInstruction::Rsqrt { dst, .. }
            | GirInstruction::Abs { dst, .. }
            | GirInstruction::Max { dst, .. }
            | GirInstruction::Min { dst, .. }
            | GirInstruction::Tanh { dst, .. }
            | GirInstruction::Cos { dst, .. }
            | GirInstruction::Sin { dst, .. }
            | GirInstruction::Clamp { dst, .. }
            | GirInstruction::Lerp { dst, .. }
            | GirInstruction::Ceil { dst, .. }
            | GirInstruction::Floor { dst, .. }
            | GirInstruction::Pow { dst, .. } => {
                *dst = f(*dst);
            }
            GirInstruction::GlobalLoadV4 { dst_base, .. }
            | GirInstruction::GlobalLoadV2 { dst_base, .. } => {
                *dst_base = f(*dst_base);
            }
            GirInstruction::GlobalStoreV4 { src_base, .. }
            | GirInstruction::GlobalStoreV2 { src_base, .. } => {
                *src_base = f(*src_base);
            }
            GirInstruction::TileStore { src, .. } => {
                *src = f(*src);
            }
            GirInstruction::TileMatmul { dst, a, b, .. } => {
                *dst = f(*dst);
                *a = f(*a);
                *b = f(*b);
            }
            GirInstruction::BranchIf { .. }
            | GirInstruction::Jump { .. }
            | GirInstruction::GlobalStore { .. }
            | GirInstruction::SharedStore { .. }
            | GirInstruction::Barrier
            | GirInstruction::MaskedGlobalStore { .. }
            | GirInstruction::Label { .. }
            | GirInstruction::Return => {}
        }
    }

    /// 仅重映射源寄存器（不改变目的寄存器 dst）
    pub fn remap_src_regs_with<F: Fn(usize) -> usize>(&mut self, f: F) {
        self.visit_operands_mut(|op| {
            if let GirOperand::Reg(r) = op {
                *r = f(*r);
            }
        });
        match self {
            GirInstruction::GlobalStoreV4 { src_base, .. }
            | GirInstruction::GlobalStoreV2 { src_base, .. } => {
                *src_base = f(*src_base);
            }
            GirInstruction::TileStore { src, .. } => {
                *src = f(*src);
            }
            GirInstruction::TileMatmul { a, b, .. } => {
                *a = f(*a);
                *b = f(*b);
            }
            _ => {}
        }
    }

    /// 重映射指令中的所有标签（包括 Label 定义、BranchIf、Jump 和 Operand::Label）
    pub fn remap_labels_with<F: Fn(usize) -> usize>(&mut self, f: F) {
        self.visit_operands_mut(|op| {
            if let GirOperand::Label(id) = op {
                *id = f(*id);
            }
        });
        match self {
            GirInstruction::Label { id } => *id = f(*id),
            GirInstruction::Jump { target } => *target = f(*target),
            GirInstruction::BranchIf { then_label, else_label, .. } => {
                *then_label = f(*then_label);
                *else_label = f(*else_label);
            }
            _ => {}
        }
    }

    /// 重映射指令中的所有 Param(idx)
    pub fn remap_params_with<F: Fn(usize) -> usize>(&mut self, f: F) {
        self.visit_operands_mut(|op| {
            if let GirOperand::Param(idx) = op {
                *idx = f(*idx);
            }
        });
    }

    /// 获取指令中涉及的最大寄存器 ID（如有）
    pub fn max_reg_id(&self) -> Option<usize> {
        self.defined_regs()
            .into_iter()
            .chain(self.used_regs())
            .max()
    }

    /// 获取指令中涉及的最大标签 ID（如有）
    pub fn max_label_id(&self) -> Option<usize> {
        let mut max_id = None;
        let mut bump = |id: usize| {
            max_id = Some(max_id.map_or(id, |cur: usize| cur.max(id)));
        };
        self.visit_operands(|op| {
            if let GirOperand::Label(id) = op {
                bump(*id);
            }
        });
        match self {
            GirInstruction::Label { id } => bump(*id),
            GirInstruction::Jump { target } => bump(*target),
            GirInstruction::BranchIf { then_label, else_label, .. } => {
                bump(*then_label);
                bump(*else_label);
            }
            _ => {}
        }
        max_id
    }
}

impl GirFunction {
    /// 确保 next_reg 和 next_label 严格大于当前所有指令中已使用的 ID
    pub fn sync_alloc_counters(&mut self) {
        for instr in &self.instructions {
            if let Some(r) = instr.max_reg_id() {
                self.next_reg = self.next_reg.max(r + 1);
            }
            if let Some(l) = instr.max_label_id() {
                self.next_label = self.next_label.max(l + 1);
            }
        }
    }
}
