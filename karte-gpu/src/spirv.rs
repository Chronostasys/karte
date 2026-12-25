//! SPIR-V 二进制后端 — 将 GIR 编译为 SPIR-V 二进制 (Vec<u32>)
//!
//! 特性：
//! - 真正的 `OpSelectionMerge` + `OpBranchConditional` CFG 保护（`MaskedGlobalLoad` / `MaskedGlobalStore` 绝不越界访存）
//! - 按需发射 `OpCapability Groups`、`OpCapability GroupNonUniformShuffle*`、`OpCapability Float16`
//! - 真正的 SPIR-V Subgroup Shuffle (`OpGroupNonUniformShuffle*`) 替代静默无操作 `OpCopyObject`
//! - `OpTypeVector` / `OpTypePointer` 全局去重缓存
//! - 基于 `func.shared_mem_size` 动态分配 Workgroup 共享内存大小
//! - 安全的 `addr_pattern_map`（严格校验步长等于 `sizeof(dtype)`，绝不破坏 `row * 16` 等跨步寻址）
//! - 循环头发射 `OpLoopMerge` 结构化控制流指令
//! - `BranchIf` 立即数条件正确映射为 `OpConstantTrue`/`OpConstantFalse` (`OpTypeBool`)

use karte_gir::*;
use std::collections::{HashMap, HashSet};

// ============================================================
// SPIR-V 常量 — 来自官方 spirv.core.grammar.json
// ============================================================

const SPIRV_MAGIC: u32 = 0x07230203;
const SPIRV_VERSION_1_0: u32 = 0x00010000;
const SPIRV_VERSION_1_3: u32 = 0x00010300;
const GENERATOR_MAGIC: u32 = 0x4B415254; // "KART"

// Opcodes
const OP_EXT_INST_IMPORT: u32 = 11;
const OP_EXT_INST: u32 = 12;
const OP_MEMORY_MODEL: u32 = 14;
const OP_ENTRY_POINT: u32 = 15;
const OP_CAPABILITY: u32 = 17;

const OP_TYPE_VOID: u32 = 19;
const OP_TYPE_BOOL: u32 = 20;
const OP_TYPE_INT: u32 = 21;
const OP_TYPE_FLOAT: u32 = 22;
const OP_TYPE_VECTOR: u32 = 23;
const OP_TYPE_ARRAY: u32 = 28;
const OP_TYPE_POINTER: u32 = 32;
const OP_TYPE_FUNCTION: u32 = 33;

const OP_CONSTANT_TRUE: u32 = 41;
const OP_CONSTANT_FALSE: u32 = 42;
const OP_CONSTANT: u32 = 43;

const OP_FUNCTION: u32 = 54;
const OP_FUNCTION_PARAMETER: u32 = 55;
const OP_FUNCTION_END: u32 = 56;

const OP_VARIABLE: u32 = 59;
const OP_LOAD: u32 = 61;
const OP_STORE: u32 = 62;
const OP_ACCESS_CHAIN: u32 = 65;
const OP_PTR_ACCESS_CHAIN: u32 = 67;
const OP_DECORATE: u32 = 71;

const OP_COMPOSITE_CONSTRUCT: u32 = 80;
const OP_COMPOSITE_EXTRACT: u32 = 81;
const OP_COPY_OBJECT: u32 = 83;

const OP_S_CONVERT: u32 = 114;
const OP_F_CONVERT: u32 = 115;
const OP_CONVERT_PTR_TO_U: u32 = 117;
const OP_CONVERT_U_TO_PTR: u32 = 120;

const OP_I_ADD: u32 = 128;
const OP_F_ADD: u32 = 129;
const OP_I_SUB: u32 = 130;
const OP_F_SUB: u32 = 131;
const OP_I_MUL: u32 = 132;
const OP_F_MUL: u32 = 133;
const OP_S_DIV: u32 = 135;
const OP_F_DIV: u32 = 136;
const OP_S_REM: u32 = 138;
const OP_F_REM: u32 = 140;

const OP_SELECT: u32 = 169;
const OP_I_EQUAL: u32 = 170;
const OP_I_NOT_EQUAL: u32 = 171;
const OP_S_GREATER_THAN: u32 = 173;
const OP_S_GREATER_THAN_EQUAL: u32 = 175;
const OP_S_LESS_THAN: u32 = 177;
const OP_S_LESS_THAN_EQUAL: u32 = 179;
const OP_F_ORD_EQUAL: u32 = 180;
const OP_F_ORD_NOT_EQUAL: u32 = 182;
const OP_F_ORD_LESS_THAN: u32 = 184;
const OP_F_ORD_GREATER_THAN: u32 = 186;
const OP_F_ORD_LESS_THAN_EQUAL: u32 = 188;
const OP_F_ORD_GREATER_THAN_EQUAL: u32 = 190;

const OP_CONTROL_BARRIER: u32 = 224;

const OP_PHI: u32 = 245;
const OP_LOOP_MERGE: u32 = 246;
const OP_SELECTION_MERGE: u32 = 247;
const OP_LABEL: u32 = 248;
const OP_BRANCH: u32 = 249;
const OP_BRANCH_CONDITIONAL: u32 = 250;
const OP_RETURN: u32 = 253;

// Group operations (require CAP_GROUPS)
const OP_GROUP_F_ADD: u32 = 265;
const OP_GROUP_F_MIN: u32 = 266;
const OP_GROUP_S_MIN: u32 = 268;
const OP_GROUP_F_MAX: u32 = 269;
const OP_GROUP_S_MAX: u32 = 270;
const OP_GROUP_I_ADD: u32 = 264;

// Subgroup non-uniform shuffle operations (SPIR-V 1.3+)
const OP_GROUP_NON_UNIFORM_SHUFFLE: u32 = 345;
const OP_GROUP_NON_UNIFORM_SHUFFLE_XOR: u32 = 346;
const OP_GROUP_NON_UNIFORM_SHUFFLE_UP: u32 = 347;
const OP_GROUP_NON_UNIFORM_SHUFFLE_DOWN: u32 = 348;

// Capabilities
const CAP_ADDRESSES: u32 = 4;
const CAP_KERNEL: u32 = 6;
const CAP_FLOAT16: u32 = 9;
const CAP_FLOAT64: u32 = 10;
const CAP_INT64: u32 = 11;
const CAP_GROUPS: u32 = 57;
const CAP_GROUP_NON_UNIFORM: u32 = 61;
const CAP_GROUP_NON_UNIFORM_SHUFFLE: u32 = 65;
const CAP_GROUP_NON_UNIFORM_SHUFFLE_RELATIVE: u32 = 66;

// Execution Model
const EXEC_KERNEL: u32 = 6;

// Addressing Model
const ADDR_PHYSICAL64: u32 = 2;

// Memory Model
const MEM_OPENCL: u32 = 2;

// Storage Classes
const SC_INPUT: u32 = 1;
const SC_WORKGROUP: u32 = 4;
const SC_CROSS_WORKGROUP: u32 = 5;
const SC_FUNCTION: u32 = 7;

// Decorations
const DEC_BUILT_IN: u32 = 11;

// Built-in IDs
const BUILTIN_NUM_WORKGROUPS: u32 = 24;
const BUILTIN_WORKGROUP_SIZE: u32 = 25;
const BUILTIN_WORKGROUP_ID: u32 = 26;
const BUILTIN_LOCAL_INVOCATION_ID: u32 = 27;
const BUILTIN_GLOBAL_INVOCATION_ID: u32 = 28;

// Scope constants
const SCOPE_WORKGROUP: u32 = 2;
const SCOPE_SUBGROUP: u32 = 3;

// Memory Semantics
const MEM_SEM_ACQUIRE_RELEASE: u32 = 0x8;
const MEM_SEM_WORKGROUP_MEMORY: u32 = 0x20;

// OpenCL.std extended instruction numbers
const OCL_CEIL: u32 = 12;
const OCL_COS: u32 = 14;
const OCL_EXP: u32 = 19;
const OCL_FABS: u32 = 23;
const OCL_FLOOR: u32 = 25;
const OCL_FMA: u32 = 26;
const OCL_FMAX: u32 = 27;
const OCL_FMIN: u32 = 28;
const OCL_LOG: u32 = 37;
const OCL_POW: u32 = 48;
const OCL_RSQRT: u32 = 56;
const OCL_SIN: u32 = 57;
const OCL_SQRT: u32 = 61;
const OCL_TANH: u32 = 63;
const OCL_FCLAMP: u32 = 95;
const OCL_MIX: u32 = 99;
const OCL_SABS: u32 = 141;
const OCL_SCLAMP: u32 = 149;
const OCL_SMAX: u32 = 156;
const OCL_SMIN: u32 = 158;

/// 地址模式分类：严格区分元素索引与字节偏移，避免破坏跨步寻址（如 `row * 16`）
#[derive(Debug, Clone)]
enum AddrOffsetKind {
    /// 已经匹配 `Mul(idx, sizeof(elem))`，直接作为元素索引传给 `OpPtrAccessChain`
    ElementIndex(GirOperand),
    /// 常量字节偏移（`byte_off % elem_bytes == 0`）
    ImmByteOffset(i64),
    /// 运行时字节偏移寄存器（例如 `row * 16`），使用 `OpSDiv(byte_off, elem_bytes)` 转换
    RuntimeByteOffset(GirOperand),
}

#[derive(Debug, Clone)]
struct AddrPattern {
    param_id: u32,
    offset: AddrOffsetKind,
    elem_bytes: i64,
}

// ============================================================
// SpirvCompiler
// ============================================================

/// SPIR-V 二进制编译器 — 将 GIR 程序编译为 SPIR-V word 序列
pub struct SpirvCompiler {
    words: Vec<u32>,
    decl_words: Vec<u32>,
    func_words: Vec<u32>,
    in_function: bool,
    next_id: u32,

    // 基础标量类型 ID
    type_void: u32,
    type_bool: u32,
    type_i32: u32,
    type_i64: u32,
    type_f16: u32,
    type_f32: u32,
    type_f64: u32,
    type_v3_i32: u32,

    // 类型去重缓存
    vec_type_cache: HashMap<(u32, u32), u32>, // (elem_type, count) -> vec_type_id
    ptr_type_cache: HashMap<(u32, u32), u32>, // (storage_class, pointee_type) -> ptr_type_id

    // 常用常量
    const_true: u32,
    const_false: u32,
    const_zero_i32: u32,
    const_zero_i64: u32,
    const_zero_f32: u32,
    const_zero_f64: u32,
    const_one_i32: u32,
    const_scope_workgroup: u32,
    const_scope_subgroup: u32,
    const_mem_sem_release: u32,

    // 动态大小共享内存 (Workgroup) 变量
    shared_mem_var: u32,
    shared_mem_type: u32,
    shared_mem_ptr_type: u32,

    // OpenCL.std 扩展指令集 ID
    ext_inst_set: u32,

    // Built-in 变量 ID 及按需标记
    builtin_local_invocation_id: u32,
    builtin_workgroup_id: u32,
    builtin_workgroup_size: u32,
    builtin_num_workgroups: u32,
    builtin_global_invocation_id: u32,
    need_local_invocation_id: bool,
    need_workgroup_id: bool,
    need_workgroup_size: bool,
    need_num_workgroups: bool,
    need_global_invocation_id: bool,

    // 按需 capability 标志
    need_cap_groups: bool,
    need_cap_shuffle: bool,
    need_cap_shuffle_relative: bool,
    need_cap_float16: bool,

    // 运行时映射（每个 kernel 重置）
    global_tid_remap: HashMap<usize, u32>,
    pending_global_tid_dst: Option<usize>,
    reg_map: HashMap<usize, u32>,
    reg_types: HashMap<usize, GirDType>,
    label_map: HashMap<usize, u32>,
    param_ids: Vec<u32>,
    param_is_ptr: Vec<bool>,
    param_dtypes: Vec<GirDType>,
    branch_merge_map: HashMap<usize, usize>,
    /// 循环头 BranchIf 索引 -> (merge_label_gir, continue_label_gir)
    loop_merge_map: HashMap<usize, (usize, usize)>,
    current_instr_idx: usize,
    branch_then_block: u32,
    branch_else_block: u32,
    at_merge_point: bool,
    merge_var_map: HashMap<usize, u32>,
    jump_store_map: HashMap<usize, Vec<(u32, GirOperand)>>,
    temp_func_vars: Vec<u32>,
    addr_pattern_map: HashMap<usize, AddrPattern>,
    skip_instrs: HashSet<usize>,

    // 常量缓存
    f32_const_cache: HashMap<u32, u32>,
    f64_const_cache: HashMap<u64, u32>,
    i32_const_cache: HashMap<i32, u32>,
    i64_const_cache: HashMap<i64, u32>,
}

impl SpirvCompiler {
    pub fn new() -> Self {
        Self {
            words: Vec::new(),
            decl_words: Vec::new(),
            func_words: Vec::new(),
            in_function: false,
            next_id: 1,
            type_void: 0,
            type_bool: 0,
            type_i32: 0,
            type_i64: 0,
            type_f16: 0,
            type_f32: 0,
            type_f64: 0,
            type_v3_i32: 0,
            vec_type_cache: HashMap::new(),
            ptr_type_cache: HashMap::new(),
            const_true: 0,
            const_false: 0,
            const_zero_i32: 0,
            const_zero_i64: 0,
            const_zero_f32: 0,
            const_zero_f64: 0,
            const_one_i32: 0,
            const_scope_workgroup: 0,
            const_scope_subgroup: 0,
            const_mem_sem_release: 0,
            shared_mem_var: 0,
            shared_mem_type: 0,
            shared_mem_ptr_type: 0,
            ext_inst_set: 0,
            builtin_local_invocation_id: 0,
            builtin_workgroup_id: 0,
            builtin_workgroup_size: 0,
            builtin_num_workgroups: 0,
            builtin_global_invocation_id: 0,
            need_local_invocation_id: false,
            need_workgroup_id: false,
            need_workgroup_size: false,
            need_num_workgroups: false,
            need_global_invocation_id: false,
            need_cap_groups: false,
            need_cap_shuffle: false,
            need_cap_shuffle_relative: false,
            need_cap_float16: false,
            global_tid_remap: HashMap::new(),
            pending_global_tid_dst: None,
            reg_map: HashMap::new(),
            reg_types: HashMap::new(),
            label_map: HashMap::new(),
            param_ids: Vec::new(),
            param_is_ptr: Vec::new(),
            param_dtypes: Vec::new(),
            branch_merge_map: HashMap::new(),
            loop_merge_map: HashMap::new(),
            current_instr_idx: 0,
            branch_then_block: 0,
            branch_else_block: 0,
            at_merge_point: false,
            merge_var_map: HashMap::new(),
            jump_store_map: HashMap::new(),
            temp_func_vars: Vec::new(),
            addr_pattern_map: HashMap::new(),
            skip_instrs: HashSet::new(),
            f32_const_cache: HashMap::new(),
            f64_const_cache: HashMap::new(),
            i32_const_cache: HashMap::new(),
            i64_const_cache: HashMap::new(),
        }
    }

    fn reset_module_state(&mut self) {
        self.words.clear();
        self.decl_words.clear();
        self.func_words.clear();
        self.in_function = false;
        self.next_id = 1;
        self.vec_type_cache.clear();
        self.ptr_type_cache.clear();
        self.f32_const_cache.clear();
        self.f64_const_cache.clear();
        self.i32_const_cache.clear();
        self.i64_const_cache.clear();
        self.need_local_invocation_id = false;
        self.need_workgroup_id = false;
        self.need_workgroup_size = false;
        self.need_num_workgroups = false;
        self.need_global_invocation_id = false;
        self.need_cap_groups = false;
        self.need_cap_shuffle = false;
        self.need_cap_shuffle_relative = false;
        self.need_cap_float16 = false;
        self.shared_mem_var = 0;
        self.shared_mem_type = 0;
        self.shared_mem_ptr_type = 0;
        self.type_f16 = 0;
    }

    fn alloc_id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    /// 编译 GIR 程序为 SPIR-V 二进制
    pub fn compile(&mut self, gir: &GirProgram) -> Vec<u32> {
        self.reset_module_state();

        // 1. 预扫描全程序：capabilities、built-ins、动态共享内存需求
        let required_smem_bytes = self.scan_program_requirements(gir);

        // 2. Header + Capabilities + ExtInstImport + MemoryModel
        let spirv_version = if self.need_cap_shuffle || self.need_cap_shuffle_relative {
            SPIRV_VERSION_1_3
        } else {
            SPIRV_VERSION_1_0
        };
        self.emit_header(spirv_version);
        self.emit_capabilities();
        self.emit_extensions();
        self.emit_memory_model();

        // 3. 预分配 built-in 变量 ID，发射 EntryPoints 和 OpDecorate
        self.builtin_local_invocation_id = self.alloc_id();
        self.builtin_workgroup_id = self.alloc_id();
        self.builtin_workgroup_size = self.alloc_id();
        self.builtin_num_workgroups = self.alloc_id();
        self.builtin_global_invocation_id = self.alloc_id();

        let mut func_ids: Vec<u32> = Vec::with_capacity(gir.kernels.len());
        for kernel in &gir.kernels {
            let fid = self.alloc_id();
            func_ids.push(fid);
            self.emit_entry_point(kernel, fid);
        }
        self.emit_builtin_decorations();

        // 4. 发射基础类型、常量、动态共享内存和 built-in 变量到 decl_words
        self.emit_types_and_constants(required_smem_bytes);
        self.emit_used_builtin_vars();

        // 5. 编译每个 kernel 函数体到 func_words（期间可能向 decl_words 追加去重类型/常量）
        for (i, kernel) in gir.kernels.iter().enumerate() {
            self.compile_kernel_body(kernel, func_ids[i]);
        }

        // 6. 按 SPIR-V 规范顺序拼装：Header/Caps/Ext/MemModel/EntryPoints/Decorations + Decls + Functions
        self.words.extend_from_slice(&self.decl_words);
        self.words.append(&mut self.func_words);

        self.fixup_header_bound();
        self.words.clone()
    }

    // —— 编码辅助 ——

    fn instr(&mut self, opcode: u32, operands: &[u32]) {
        let word_count = 1 + operands.len() as u32;
        let target = if self.in_function {
            &mut self.func_words
        } else {
            &mut self.words
        };
        target.push((word_count << 16) | opcode);
        target.extend_from_slice(operands);
    }

    fn instr_global(&mut self, opcode: u32, operands: &[u32]) {
        let word_count = 1 + operands.len() as u32;
        self.decl_words.push((word_count << 16) | opcode);
        self.decl_words.extend_from_slice(operands);
    }

    fn instr_with_result(&mut self, opcode: u32, result_type: u32, operands: &[u32]) -> u32 {
        let result_id = self.alloc_id();
        let word_count = 1 + 2 + operands.len() as u32;
        let target = if self.in_function {
            &mut self.func_words
        } else {
            &mut self.words
        };
        target.push((word_count << 16) | opcode);
        target.push(result_type);
        target.push(result_id);
        target.extend_from_slice(operands);
        result_id
    }

    // —— 类型去重辅助 ——

    fn get_or_create_vec_type(&mut self, elem_type: u32, count: u32) -> u32 {
        if let Some(&id) = self.vec_type_cache.get(&(elem_type, count)) {
            return id;
        }
        let id = self.alloc_id();
        self.instr_global(OP_TYPE_VECTOR, &[id, elem_type, count]);
        self.vec_type_cache.insert((elem_type, count), id);
        id
    }

    fn get_or_create_ptr_type(&mut self, storage_class: u32, pointee_type: u32) -> u32 {
        if let Some(&id) = self.ptr_type_cache.get(&(storage_class, pointee_type)) {
            return id;
        }
        let id = self.alloc_id();
        self.instr_global(OP_TYPE_POINTER, &[id, storage_class, pointee_type]);
        self.ptr_type_cache.insert((storage_class, pointee_type), id);
        id
    }

    // —— Header / Capabilities / Extensions / MemoryModel ——

    fn emit_header(&mut self, version: u32) {
        self.words.push(SPIRV_MAGIC);
        self.words.push(version);
        self.words.push(GENERATOR_MAGIC);
        self.words.push(0); // Bound — fixup later
        self.words.push(0); // Schema
    }

    fn fixup_header_bound(&mut self) {
        self.words[3] = self.next_id;
    }

    fn emit_capabilities(&mut self) {
        self.instr(OP_CAPABILITY, &[CAP_KERNEL]);
        self.instr(OP_CAPABILITY, &[CAP_ADDRESSES]);
        self.instr(OP_CAPABILITY, &[CAP_INT64]);
        self.instr(OP_CAPABILITY, &[CAP_FLOAT64]);
        if self.need_cap_float16 {
            self.instr(OP_CAPABILITY, &[CAP_FLOAT16]);
        }
        if self.need_cap_groups {
            self.instr(OP_CAPABILITY, &[CAP_GROUPS]);
        }
        if self.need_cap_shuffle || self.need_cap_shuffle_relative {
            self.instr(OP_CAPABILITY, &[CAP_GROUP_NON_UNIFORM]);
        }
        if self.need_cap_shuffle {
            self.instr(OP_CAPABILITY, &[CAP_GROUP_NON_UNIFORM_SHUFFLE]);
        }
        if self.need_cap_shuffle_relative {
            self.instr(OP_CAPABILITY, &[CAP_GROUP_NON_UNIFORM_SHUFFLE_RELATIVE]);
        }
    }

    fn emit_extensions(&mut self) {
        self.ext_inst_set = self.alloc_id();
        let name = "OpenCL.std";
        let str_bytes = name.as_bytes();
        let str_words = (str_bytes.len() + 1 + 3) / 4;
        let total_count = 1 + 1 + str_words as u32;
        self.words.push((total_count << 16) | OP_EXT_INST_IMPORT);
        self.words.push(self.ext_inst_set);
        let mut padded: Vec<u8> = str_bytes.to_vec();
        padded.push(0);
        while padded.len() % 4 != 0 {
            padded.push(0);
        }
        for chunk in padded.chunks_exact(4) {
            self.words
                .push(u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
        }
    }

    fn emit_memory_model(&mut self) {
        self.instr(OP_MEMORY_MODEL, &[ADDR_PHYSICAL64, MEM_OPENCL]);
    }

    // —— 预扫描全程序需求 ——

    fn scan_program_requirements(&mut self, gir: &GirProgram) -> usize {
        let mut max_smem_bytes: usize = 0;

        for kernel in &gir.kernels {
            let mut kernel_smem = kernel.shared_mem_size;
            let mut alloc_sum = 0usize;
            let mut uses_shared_ops = false;

            for p in &kernel.params {
                if p.dtype == GirDType::F16 {
                    self.need_cap_float16 = true;
                }
            }

            for instr in &kernel.instructions {
                match instr {
                    GirInstruction::Reduce { .. } => {
                        self.need_cap_groups = true;
                    }
                    GirInstruction::WarpShuffle { op, .. } => match op {
                        ShuffleOp::Idx | ShuffleOp::Bfly | ShuffleOp::Xor => {
                            self.need_cap_shuffle = true;
                        }
                        ShuffleOp::Up | ShuffleOp::Down => {
                            self.need_cap_shuffle_relative = true;
                        }
                    },
                    GirInstruction::SharedAlloc { size, .. } => {
                        uses_shared_ops = true;
                        alloc_sum += *size;
                    }
                    GirInstruction::SharedLoad { .. } | GirInstruction::SharedStore { .. } => {
                        uses_shared_ops = true;
                    }
                    GirInstruction::Add { dtype, .. }
                    | GirInstruction::Sub { dtype, .. }
                    | GirInstruction::Mul { dtype, .. }
                    | GirInstruction::Div { dtype, .. }
                    | GirInstruction::GlobalLoad { dtype, .. }
                    | GirInstruction::GlobalStore { dtype, .. } => {
                        if *dtype == GirDType::F16 {
                            self.need_cap_float16 = true;
                        }
                    }
                    _ => {}
                }
            }

            kernel_smem = kernel_smem.max(alloc_sum);
            if uses_shared_ops && kernel_smem == 0 {
                kernel_smem = 256; // 最小安全回退（64 × f32）
            }
            max_smem_bytes = max_smem_bytes.max(kernel_smem);
        }

        // 扫描 built-in 使用情况
        self.scan_builtins(gir);

        max_smem_bytes
    }

    // —— 类型与常量声明 ——

    fn emit_types_and_constants(&mut self, required_smem_bytes: usize) {
        self.type_void = self.alloc_id();
        self.instr_global(OP_TYPE_VOID, &[self.type_void]);

        self.type_bool = self.alloc_id();
        self.instr_global(OP_TYPE_BOOL, &[self.type_bool]);

        self.type_i32 = self.alloc_id();
        self.instr_global(OP_TYPE_INT, &[self.type_i32, 32, 0]);

        self.type_i64 = self.alloc_id();
        self.instr_global(OP_TYPE_INT, &[self.type_i64, 64, 0]);

        if self.need_cap_float16 {
            self.type_f16 = self.alloc_id();
            self.instr_global(OP_TYPE_FLOAT, &[self.type_f16, 16]);
        }

        self.type_f32 = self.alloc_id();
        self.instr_global(OP_TYPE_FLOAT, &[self.type_f32, 32]);

        self.type_f64 = self.alloc_id();
        self.instr_global(OP_TYPE_FLOAT, &[self.type_f64, 64]);

        self.type_v3_i32 = self.get_or_create_vec_type(self.type_i32, 3);

        // 预创建常用指针类型（全部走去重缓存）
        let _ = self.get_or_create_ptr_type(SC_CROSS_WORKGROUP, self.type_f32);
        let _ = self.get_or_create_ptr_type(SC_CROSS_WORKGROUP, self.type_i32);
        let _ = self.get_or_create_ptr_type(SC_CROSS_WORKGROUP, self.type_i64);

        // Bool 常量（修复 BranchIf(Imm) 必须传 OpTypeBool 的 bug）
        self.const_true = self.alloc_id();
        self.instr_global(OP_CONSTANT_TRUE, &[self.type_bool, self.const_true]);
        self.const_false = self.alloc_id();
        self.instr_global(OP_CONSTANT_FALSE, &[self.type_bool, self.const_false]);

        // 数值零常量
        self.const_zero_i32 = self.emit_const_i32(0);
        self.const_zero_i64 = self.emit_const_i64(0);
        self.const_zero_f32 = self.emit_const_f32(0.0);
        self.const_zero_f64 = self.emit_const_f64(0.0);
        self.const_one_i32 = self.emit_const_i32(1);

        // Scope / Memory Semantics 常量
        self.const_scope_workgroup = self.emit_const_i32(SCOPE_WORKGROUP as i32);
        self.const_scope_subgroup = self.emit_const_i32(SCOPE_SUBGROUP as i32);
        self.const_mem_sem_release =
            self.emit_const_i32((MEM_SEM_ACQUIRE_RELEASE | MEM_SEM_WORKGROUP_MEMORY) as i32);

        // 动态 Workgroup 共享内存：仅在 kernel 确实需要时按 `shared_mem_size` 精确分配！
        if required_smem_bytes > 0 {
            let num_f32_elems = ((required_smem_bytes + 3) / 4).max(1) as u32;
            let const_size = self.emit_const_i32(num_f32_elems as i32);
            self.shared_mem_type = self.alloc_id();
            self.instr_global(OP_TYPE_ARRAY, &[self.shared_mem_type, self.type_f32, const_size]);
            self.shared_mem_ptr_type =
                self.get_or_create_ptr_type(SC_WORKGROUP, self.shared_mem_type);
            self.shared_mem_var = self.alloc_id();
            self.instr_global(
                OP_VARIABLE,
                &[self.shared_mem_ptr_type, self.shared_mem_var, SC_WORKGROUP],
            );
        }
    }

    fn emit_const_i32(&mut self, val: i32) -> u32 {
        if let Some(&id) = self.i32_const_cache.get(&val) {
            return id;
        }
        let id = self.alloc_id();
        self.instr_global(OP_CONSTANT, &[self.type_i32, id, val as u32]);
        self.i32_const_cache.insert(val, id);
        id
    }

    fn emit_const_i64(&mut self, val: i64) -> u32 {
        if let Some(&id) = self.i64_const_cache.get(&val) {
            return id;
        }
        let id = self.alloc_id();
        let lo = val as u32;
        let hi = (val >> 32) as u32;
        self.instr_global(OP_CONSTANT, &[self.type_i64, id, lo, hi]);
        self.i64_const_cache.insert(val, id);
        id
    }

    fn emit_const_f32(&mut self, val: f32) -> u32 {
        let bits = val.to_bits();
        if let Some(&id) = self.f32_const_cache.get(&bits) {
            return id;
        }
        let id = self.alloc_id();
        self.instr_global(OP_CONSTANT, &[self.type_f32, id, bits]);
        self.f32_const_cache.insert(bits, id);
        id
    }

    fn emit_const_f64(&mut self, val: f64) -> u32 {
        let bits = val.to_bits();
        if let Some(&id) = self.f64_const_cache.get(&bits) {
            return id;
        }
        let id = self.alloc_id();
        let lo = bits as u32;
        let hi = (bits >> 32) as u32;
        self.instr_global(OP_CONSTANT, &[self.type_f64, id, lo, hi]);
        self.f64_const_cache.insert(bits, id);
        id
    }

    // —— Built-in 变量 ——

    fn emit_builtin_decorations(&mut self) {
        if self.need_local_invocation_id {
            self.instr(
                OP_DECORATE,
                &[self.builtin_local_invocation_id, DEC_BUILT_IN, BUILTIN_LOCAL_INVOCATION_ID],
            );
        }
        if self.need_workgroup_id {
            self.instr(
                OP_DECORATE,
                &[self.builtin_workgroup_id, DEC_BUILT_IN, BUILTIN_WORKGROUP_ID],
            );
        }
        if self.need_workgroup_size {
            self.instr(
                OP_DECORATE,
                &[self.builtin_workgroup_size, DEC_BUILT_IN, BUILTIN_WORKGROUP_SIZE],
            );
        }
        if self.need_num_workgroups {
            self.instr(
                OP_DECORATE,
                &[self.builtin_num_workgroups, DEC_BUILT_IN, BUILTIN_NUM_WORKGROUPS],
            );
        }
        if self.need_global_invocation_id {
            self.instr(
                OP_DECORATE,
                &[self.builtin_global_invocation_id, DEC_BUILT_IN, BUILTIN_GLOBAL_INVOCATION_ID],
            );
        }
    }

    fn emit_used_builtin_vars(&mut self) {
        if !(self.need_local_invocation_id
            || self.need_workgroup_id
            || self.need_workgroup_size
            || self.need_num_workgroups
            || self.need_global_invocation_id)
        {
            return;
        }
        let ptr_type = self.get_or_create_ptr_type(SC_INPUT, self.type_v3_i32);

        if self.need_local_invocation_id {
            self.instr_global(OP_VARIABLE, &[ptr_type, self.builtin_local_invocation_id, SC_INPUT]);
        }
        if self.need_workgroup_id {
            self.instr_global(OP_VARIABLE, &[ptr_type, self.builtin_workgroup_id, SC_INPUT]);
        }
        if self.need_workgroup_size {
            self.instr_global(OP_VARIABLE, &[ptr_type, self.builtin_workgroup_size, SC_INPUT]);
        }
        if self.need_num_workgroups {
            self.instr_global(OP_VARIABLE, &[ptr_type, self.builtin_num_workgroups, SC_INPUT]);
        }
        if self.need_global_invocation_id {
            self.instr_global(OP_VARIABLE, &[ptr_type, self.builtin_global_invocation_id, SC_INPUT]);
        }
    }

    fn scan_builtins(&mut self, gir: &GirProgram) {
        for kernel in &gir.kernels {
            let mut blockid_regs: Vec<(usize, usize)> = Vec::new();
            let mut blockdim_regs: Vec<(usize, usize)> = Vec::new();
            let mut threadid_regs: Vec<(usize, usize)> = Vec::new();
            for (i, instr) in kernel.instructions.iter().enumerate() {
                match instr {
                    GirInstruction::BlockId { dst, .. } => blockid_regs.push((i, *dst)),
                    GirInstruction::BlockDim { dst, .. } => blockdim_regs.push((i, *dst)),
                    GirInstruction::ThreadId { dst, .. } => threadid_regs.push((i, *dst)),
                    _ => {}
                }
            }
            let mut found_pattern = false;
            'outer: for &(bi_idx, bi_reg) in &blockid_regs {
                for &(bd_idx, bd_reg) in &blockdim_regs {
                    for &(ti_idx, ti_reg) in &threadid_regs {
                        for (mi, instr) in kernel.instructions.iter().enumerate() {
                            if let GirInstruction::Mul { dst: mul_dst, src1, src2, .. } = instr {
                                let is_match = (matches!(src1, GirOperand::Reg(r) if *r == bi_reg)
                                    && matches!(src2, GirOperand::Reg(r) if *r == bd_reg))
                                    || (matches!(src1, GirOperand::Reg(r) if *r == bd_reg)
                                        && matches!(src2, GirOperand::Reg(r) if *r == bi_reg));
                                if is_match {
                                    for (ai, ainstr) in kernel.instructions.iter().enumerate() {
                                        if let GirInstruction::Add { src1, src2, .. } = ainstr {
                                            let is_add = (matches!(src1, GirOperand::Reg(r) if *r == *mul_dst)
                                                && matches!(src2, GirOperand::Reg(r) if *r == ti_reg))
                                                || (matches!(src1, GirOperand::Reg(r) if *r == ti_reg)
                                                    && matches!(src2, GirOperand::Reg(r) if *r == *mul_dst));
                                            if is_add {
                                                let mut all_only = true;
                                                for (ci, cinstr) in kernel.instructions.iter().enumerate() {
                                                    if ci == bi_idx || ci == bd_idx || ci == ti_idx || ci == mi || ci == ai {
                                                        continue;
                                                    }
                                                    if cinstr.used_regs().iter().any(|&r| {
                                                        r == bi_reg || r == bd_reg || r == ti_reg
                                                    }) {
                                                        all_only = false;
                                                        break;
                                                    }
                                                }
                                                if all_only {
                                                    self.need_global_invocation_id = true;
                                                    found_pattern = true;
                                                    break 'outer;
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if found_pattern {
                continue;
            }
            for instr in &kernel.instructions {
                match instr {
                    GirInstruction::ThreadId { .. } => self.need_local_invocation_id = true,
                    GirInstruction::BlockId { .. } => self.need_workgroup_id = true,
                    GirInstruction::BlockDim { .. } => self.need_workgroup_size = true,
                    GirInstruction::GridDim { .. } => self.need_num_workgroups = true,
                    _ => {}
                }
            }
        }
    }

    // —— 类型辅助 ——

    fn type_id(&self, dtype: GirDType) -> u32 {
        match dtype {
            GirDType::I32 => self.type_i32,
            GirDType::I64 => self.type_i64,
            GirDType::F16 if self.type_f16 != 0 => self.type_f16,
            GirDType::F16 | GirDType::BF16 | GirDType::F32 => self.type_f32,
            GirDType::F64 => self.type_f64,
        }
    }

    fn ptr_type_id(&mut self, dtype: GirDType, storage: u32) -> u32 {
        let elem_ty = self.type_id(dtype);
        self.get_or_create_ptr_type(storage, elem_ty)
    }

    // —— 操作数解析 ——

    fn operand_id(&mut self, op: &GirOperand, dtype: GirDType) -> u32 {
        match op {
            GirOperand::Reg(id) => {
                if let Some(&gid) = self.global_tid_remap.get(id) {
                    if dtype != GirDType::I32 {
                        let target_type = self.type_id(dtype);
                        return self.instr_with_result(OP_S_CONVERT, target_type, &[gid]);
                    }
                    return gid;
                }
                let raw = *self.reg_map.get(id).unwrap_or(&self.const_zero_i32);
                if let Some(&reg_dtype) = self.reg_types.get(id) {
                    if reg_dtype != dtype && reg_dtype.is_float() == dtype.is_float() {
                        let target_type = self.type_id(dtype);
                        let conv_op = if dtype.is_float() {
                            OP_F_CONVERT
                        } else {
                            OP_S_CONVERT
                        };
                        return self.instr_with_result(conv_op, target_type, &[raw]);
                    }
                }
                raw
            }
            GirOperand::Imm(val) => match dtype {
                GirDType::F64 => self.emit_const_f64(f64::from_bits(*val as u64)),
                GirDType::F32 | GirDType::F16 | GirDType::BF16 => {
                    self.emit_const_f32(f32::from_bits(*val as u32))
                }
                GirDType::I64 => self.emit_const_i64(*val),
                GirDType::I32 => self.emit_const_i32(*val as i32),
            },
            GirOperand::Label(id) => *self.label_map.get(id).unwrap_or(&self.const_zero_i32),
            GirOperand::Param(id) => {
                let param_id = self
                    .param_ids
                    .get(*id)
                    .copied()
                    .unwrap_or(self.const_zero_i32);
                if *id < self.param_is_ptr.len() && self.param_is_ptr[*id] && !dtype.is_float() {
                    self.instr_with_result(OP_CONVERT_PTR_TO_U, self.type_i64, &[param_id])
                } else {
                    param_id
                }
            }
        }
    }

    /// 将条件/掩码操作数转换为 `OpTypeBool` SPIR-V ID（支持 Imm / F32 / F64 / I32 / I64）
    fn eval_to_bool(&mut self, op: &GirOperand) -> u32 {
        match op {
            GirOperand::Imm(v) => {
                if *v != 0 {
                    self.const_true
                } else {
                    self.const_false
                }
            }
            GirOperand::Reg(id) => {
                let dt = self.reg_types.get(id).copied().unwrap_or(GirDType::F32);
                let val = self.operand_id(op, dt);
                match dt {
                    GirDType::F64 => {
                        self.instr_with_result(OP_F_ORD_NOT_EQUAL, self.type_bool, &[val, self.const_zero_f64])
                    }
                    GirDType::F32 | GirDType::F16 | GirDType::BF16 => {
                        self.instr_with_result(OP_F_ORD_NOT_EQUAL, self.type_bool, &[val, self.const_zero_f32])
                    }
                    GirDType::I64 => {
                        self.instr_with_result(OP_I_NOT_EQUAL, self.type_bool, &[val, self.const_zero_i64])
                    }
                    GirDType::I32 => {
                        self.instr_with_result(OP_I_NOT_EQUAL, self.type_bool, &[val, self.const_zero_i32])
                    }
                }
            }
            GirOperand::Param(id) => {
                let dt = self.param_dtypes.get(*id).copied().unwrap_or(GirDType::I32);
                let val = self.operand_id(op, dt);
                if dt.is_float() {
                    let z = if dt == GirDType::F64 {
                        self.const_zero_f64
                    } else {
                        self.const_zero_f32
                    };
                    self.instr_with_result(OP_F_ORD_NOT_EQUAL, self.type_bool, &[val, z])
                } else {
                    let z = if dt == GirDType::I64 {
                        self.const_zero_i64
                    } else {
                        self.const_zero_i32
                    };
                    self.instr_with_result(OP_I_NOT_EQUAL, self.type_bool, &[val, z])
                }
            }
            GirOperand::Label(_) => self.const_false,
        }
    }

    /// 解析全局内存指针（支持直接 Param、addr_pattern_map、以及 OpConvertUToPtr）
    fn resolve_global_ptr(&mut self, addr: &GirOperand, dtype: GirDType) -> u32 {
        match addr {
            GirOperand::Param(id)
                if *id < self.param_is_ptr.len()
                    && self.param_is_ptr[*id]
                    && self.param_dtypes[*id] == dtype =>
            {
                self.param_ids[*id]
            }
            GirOperand::Reg(rid) if self.addr_pattern_map.contains_key(rid) => {
                let pat = self.addr_pattern_map[rid].clone();
                let elem_idx_id = match &pat.offset {
                    AddrOffsetKind::ElementIndex(idx_op) => self.operand_id(idx_op, GirDType::I32),
                    AddrOffsetKind::ImmByteOffset(byte_off) => {
                        self.emit_const_i32((*byte_off / pat.elem_bytes) as i32)
                    }
                    AddrOffsetKind::RuntimeByteOffset(byte_op) => {
                        let byte_id = self.operand_id(byte_op, GirDType::I64);
                        let sz_const = self.emit_const_i64(pat.elem_bytes);
                        self.instr_with_result(OP_S_DIV, self.type_i64, &[byte_id, sz_const])
                    }
                };
                let ptr_ty = self.ptr_type_id(dtype, SC_CROSS_WORKGROUP);
                self.instr_with_result(OP_PTR_ACCESS_CHAIN, ptr_ty, &[pat.param_id, elem_idx_id])
            }
            _ => {
                let addr_id = self.operand_id(addr, GirDType::I64);
                let ptr_type = self.ptr_type_id(dtype, SC_CROSS_WORKGROUP);
                self.instr_with_result(OP_CONVERT_U_TO_PTR, ptr_type, &[addr_id])
            }
        }
    }

    // —— EntryPoint ——

    fn emit_entry_point(&mut self, func: &GirFunction, func_id: u32) {
        let mut iface_ids: Vec<u32> = Vec::new();
        if self.need_local_invocation_id {
            iface_ids.push(self.builtin_local_invocation_id);
        }
        if self.need_workgroup_id {
            iface_ids.push(self.builtin_workgroup_id);
        }
        if self.need_workgroup_size {
            iface_ids.push(self.builtin_workgroup_size);
        }
        if self.need_num_workgroups {
            iface_ids.push(self.builtin_num_workgroups);
        }
        if self.need_global_invocation_id {
            iface_ids.push(self.builtin_global_invocation_id);
        }

        let name_bytes = func.name.as_bytes();
        let str_words = (name_bytes.len() + 1 + 3) / 4;
        let total_words = 1 + 2 + str_words + iface_ids.len();
        self.words.push(((total_words as u32) << 16) | OP_ENTRY_POINT);
        self.words.push(EXEC_KERNEL);
        self.words.push(func_id);
        let mut name_padded: Vec<u8> = name_bytes.to_vec();
        name_padded.push(0);
        while name_padded.len() % 4 != 0 {
            name_padded.push(0);
        }
        for chunk in name_padded.chunks_exact(4) {
            self.words
                .push(u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
        }
        for id in &iface_ids {
            self.words.push(*id);
        }
    }

    // —— Kernel 编译 ——

    fn compile_kernel_body(&mut self, func: &GirFunction, func_id: u32) {
        self.reg_map.clear();
        self.reg_types.clear();
        self.label_map.clear();
        self.param_ids.clear();
        self.param_is_ptr.clear();
        self.param_dtypes.clear();
        self.branch_merge_map.clear();
        self.loop_merge_map.clear();
        self.merge_var_map.clear();
        self.jump_store_map.clear();
        self.temp_func_vars.clear();
        self.addr_pattern_map.clear();
        self.skip_instrs.clear();
        self.global_tid_remap.clear();
        self.pending_global_tid_dst = None;

        self.scan_reg_types(func);

        // 预分配所有 label ID
        for instr in &func.instructions {
            if let GirInstruction::Label { id } = instr {
                let lid = self.alloc_id();
                self.label_map.insert(*id, lid);
            }
        }

        // 构建函数参数类型（使用去重的 get_or_create_ptr_type！）
        let mut param_types: Vec<u32> = Vec::with_capacity(func.params.len());
        for param in &func.params {
            self.param_dtypes.push(param.dtype);
            if param.is_ptr {
                let pt = self.ptr_type_id(param.dtype, SC_CROSS_WORKGROUP);
                param_types.push(pt);
                self.param_is_ptr.push(true);
            } else {
                param_types.push(self.type_id(param.dtype));
                self.param_is_ptr.push(false);
            }
        }

        let func_type_id = self.alloc_id();
        let mut func_type_operands = vec![func_type_id, self.type_void];
        func_type_operands.extend(&param_types);
        self.instr_global(OP_TYPE_FUNCTION, &func_type_operands);

        self.in_function = true;

        self.instr(OP_FUNCTION, &[self.type_void, func_id, 0, func_type_id]);

        for (i, &ptype) in param_types.iter().enumerate() {
            let pid = self.instr_with_result(OP_FUNCTION_PARAMETER, ptype, &[]);
            self.param_ids.push(pid);
            self.reg_map.insert(i, pid);
        }

        let entry_label = self.alloc_id();
        self.instr(OP_LABEL, &[entry_label]);

        // 为非参数寄存器预留默认 ID
        let num_params = func.params.len();
        let mut all_regs: std::collections::BTreeSet<usize> = std::collections::BTreeSet::new();
        for instr in &func.instructions {
            for r in instr.defined_regs() {
                all_regs.insert(r);
            }
        }
        for &reg_id in &all_regs {
            if reg_id >= num_params && !self.reg_map.contains_key(&reg_id) {
                let var_id = self.alloc_id();
                self.reg_map.insert(reg_id, var_id);
            }
        }

        let instrs = &func.instructions;
        let last_is_ret = instrs
            .last()
            .map(|i| matches!(i, GirInstruction::Return))
            .unwrap_or(false);
        let end = if last_is_ret { instrs.len() - 1 } else { instrs.len() };

        // 1. 安全的地址模式预扫描（严格校验步长 == sizeof(dtype)，绝不破坏 row * 16！）
        self.prescan_addr_patterns(func, &instrs[..end]);

        // 2. 预扫描自然循环，标记循环头 OpLoopMerge（优先于 OpSelectionMerge）
        self.prescan_loops(&instrs[..end]);

        // 3. 预扫描非循环 BranchIf 的 SelectionMerge + Where 临时变量
        for i in 0..end {
            if matches!(instrs[i], GirInstruction::BranchIf { .. })
                && !self.loop_merge_map.contains_key(&i)
            {
                for j in (i + 1)..end {
                    if let GirInstruction::Jump { target } = &instrs[j] {
                        self.branch_merge_map.insert(i, *target);
                        break;
                    }
                }
            }
        }

        for (bi_idx, &merge_label) in &self.branch_merge_map.clone() {
            if let GirInstruction::BranchIf {
                then_label,
                else_label,
                ..
            } = &instrs[*bi_idx]
            {
                let then_lbl = *then_label;
                let else_lbl = *else_label;

                let mut then_jump_idx: Option<usize> = None;
                let mut else_jump_idx: Option<usize> = None;
                let mut current_block = 0u64;

                for k in (*bi_idx + 1)..end {
                    match &instrs[k] {
                        GirInstruction::Label { id } => {
                            if *id == then_lbl {
                                current_block = 1;
                            } else if *id == else_lbl {
                                current_block = 2;
                            } else if *id == merge_label {
                                current_block = 3;
                            }
                        }
                        GirInstruction::Jump { .. } => {
                            if current_block == 1 {
                                then_jump_idx = Some(k);
                            } else if current_block == 2 {
                                else_jump_idx = Some(k);
                            }
                        }
                        _ => {}
                    }
                }

                let mut current_block = 0u64;
                for k in (*bi_idx + 1)..end {
                    match &instrs[k] {
                        GirInstruction::Label { id } => {
                            if *id == merge_label {
                                current_block = 3;
                            } else if *id == then_lbl {
                                current_block = 1;
                            } else if *id == else_lbl {
                                current_block = 2;
                            }
                        }
                        GirInstruction::Where {
                            then_val, else_val, ..
                        } if current_block == 3 => {
                            let temp_var = self.alloc_id();
                            self.temp_func_vars.push(temp_var);
                            self.merge_var_map.insert(k, temp_var);

                            if let Some(ji) = then_jump_idx {
                                self.jump_store_map
                                    .entry(ji)
                                    .or_default()
                                    .push((temp_var, then_val.clone()));
                            }
                            if let Some(ji) = else_jump_idx {
                                self.jump_store_map
                                    .entry(ji)
                                    .or_default()
                                    .push((temp_var, else_val.clone()));
                            }
                        }
                        _ => {}
                    }
                }
            }
        }

        // 4. 全局线程 ID 优化模式
        if self.need_global_invocation_id {
            let mut blockid_reg: Option<usize> = None;
            let mut blockdim_reg: Option<usize> = None;
            let mut threadid_reg: Option<usize> = None;
            let mut blockid_idx: Option<usize> = None;
            let mut blockdim_idx: Option<usize> = None;
            let mut threadid_idx: Option<usize> = None;
            let mut mul_idx: Option<usize> = None;
            let mut mul_dst: Option<usize> = None;
            let mut add_idx: Option<usize> = None;
            let mut add_dst: Option<usize> = None;
            for (i, instr) in instrs[..end].iter().enumerate() {
                match instr {
                    GirInstruction::BlockId { dst, .. } => {
                        blockid_reg = Some(*dst);
                        blockid_idx = Some(i);
                    }
                    GirInstruction::BlockDim { dst, .. } => {
                        blockdim_reg = Some(*dst);
                        blockdim_idx = Some(i);
                    }
                    GirInstruction::ThreadId { dst, .. } => {
                        threadid_reg = Some(*dst);
                        threadid_idx = Some(i);
                    }
                    GirInstruction::Mul { dst, src1, src2, .. } => {
                        if let (Some(br), Some(dr)) = (blockid_reg, blockdim_reg) {
                            let m1 = matches!(src1, GirOperand::Reg(r) if *r == br)
                                && matches!(src2, GirOperand::Reg(r) if *r == dr);
                            let m2 = matches!(src1, GirOperand::Reg(r) if *r == dr)
                                && matches!(src2, GirOperand::Reg(r) if *r == br);
                            if m1 || m2 {
                                mul_idx = Some(i);
                                mul_dst = Some(*dst);
                            }
                        }
                    }
                    GirInstruction::Add { dst, src1, src2, .. } => {
                        if let (Some(md), Some(tr)) = (mul_dst, threadid_reg) {
                            let m1 = matches!(src1, GirOperand::Reg(r) if *r == md)
                                && matches!(src2, GirOperand::Reg(r) if *r == tr);
                            let m2 = matches!(src1, GirOperand::Reg(r) if *r == tr)
                                && matches!(src2, GirOperand::Reg(r) if *r == md);
                            if m1 || m2 {
                                add_idx = Some(i);
                                add_dst = Some(*dst);
                            }
                        }
                    }
                    _ => {}
                }
            }
            if let Some(ai) = add_idx {
                for idx in [blockid_idx, blockdim_idx, threadid_idx, mul_idx, Some(ai)] {
                    if let Some(x) = idx {
                        self.skip_instrs.insert(x);
                    }
                }
                if let Some(dst) = add_dst {
                    self.pending_global_tid_dst = Some(dst);
                }
            }
        }

        // 5. 发射 Function 局部变量（必须在入口块首部，且使用去重指针类型！）
        if !self.temp_func_vars.is_empty() {
            let func_f32_ptr_type = self.get_or_create_ptr_type(SC_FUNCTION, self.type_f32);
            for &vid in &self.temp_func_vars.clone() {
                self.instr(OP_VARIABLE, &[func_f32_ptr_type, vid, SC_FUNCTION]);
            }
        }

        if let Some(dst) = self.pending_global_tid_dst.take() {
            let gid_vec =
                self.instr_with_result(OP_LOAD, self.type_v3_i32, &[self.builtin_global_invocation_id]);
            let gid_x = self.instr_with_result(OP_COMPOSITE_EXTRACT, self.type_i32, &[gid_vec, 0]);
            self.global_tid_remap.insert(dst, gid_x);
        }

        // 6. 逐条编译指令
        for (i, instr) in instrs[..end].iter().enumerate() {
            if self.skip_instrs.contains(&i) {
                continue;
            }
            self.current_instr_idx = i;
            self.compile_instruction(instr);
        }

        self.instr(OP_RETURN, &[]);
        self.instr(OP_FUNCTION_END, &[]);
        self.in_function = false;
    }

    /// 预扫描地址模式：
    /// - `Add(Mul(idx, Imm(elem_bytes)), Param(pid))`：仅当乘数精确等于 `elem_bytes` 且 `mdst` 单次使用时，跳过 `Mul` 并用 `ElementIndex(idx)`！
    /// - `Add(Imm(byte_off), Param(pid))`：当 `byte_off % elem_bytes == 0` 时，用 `ImmByteOffset(byte_off)`！
    /// - `Add(Reg(byte_off), Param(pid))`（例如 `Mul(row, Imm(16))`）：**绝不跳过 `Mul`!** 使用 `RuntimeByteOffset(Reg(byte_off))` 在访存处除以 `elem_bytes`！
    fn prescan_addr_patterns(&mut self, func: &GirFunction, instrs: &[GirInstruction]) {
        // 统计每个寄存器在所有指令中的总使用次数与使用指令类别
        let mut reg_use_sites: HashMap<usize, Vec<usize>> = HashMap::new();
        for (idx, ins) in instrs.iter().enumerate() {
            for r in ins.used_regs() {
                reg_use_sites.entry(r).or_default().push(idx);
            }
        }

        // 检查 dst 是否仅被同 dtype 的 GlobalLoad/GlobalStore/MaskedGlobal* 当作 addr 使用
        let is_pure_addr_dst = |dst: usize, add_idx: usize, expected_bytes: usize| -> bool {
            let Some(sites) = reg_use_sites.get(&dst) else {
                return false;
            };
            let mut found_after = false;
            for &s in sites {
                if s <= add_idx {
                    continue;
                }
                // 如果期间 dst 被重定义，后续使用属于新定义，停止检查
                if instrs[add_idx + 1..s]
                    .iter()
                    .any(|ins| ins.defined_regs().contains(&dst))
                {
                    break;
                }
                found_after = true;
                match &instrs[s] {
                    GirInstruction::GlobalLoad { addr: GirOperand::Reg(r), dtype, .. }
                    | GirInstruction::GlobalStore { addr: GirOperand::Reg(r), dtype, .. }
                    | GirInstruction::MaskedGlobalLoad { addr: GirOperand::Reg(r), dtype, .. }
                    | GirInstruction::MaskedGlobalStore { addr: GirOperand::Reg(r), dtype, .. }
                        if *r == dst && dtype.size_in_bytes() == expected_bytes => {}
                    _ => return false,
                }
            }
            found_after
        };

        for i in 0..instrs.len() {
            let GirInstruction::Add {
                dst,
                src1,
                src2,
                dtype: GirDType::I64,
            } = &instrs[i]
            else {
                continue;
            };

            let (pid, offset_op) = match (src1, src2) {
                (off, GirOperand::Param(p)) if *p < func.params.len() && func.params[*p].is_ptr => {
                    (*p, off)
                }
                (GirOperand::Param(p), off) if *p < func.params.len() && func.params[*p].is_ptr => {
                    (*p, off)
                }
                _ => continue,
            };

            let elem_bytes = func.params[pid].dtype.size_in_bytes();
            if !is_pure_addr_dst(*dst, i, elem_bytes) {
                continue;
            }

            let elem_bytes_i64 = elem_bytes as i64;
            match offset_op {
                GirOperand::Imm(byte_off) if *byte_off % elem_bytes_i64 == 0 => {
                    self.addr_pattern_map.insert(
                        *dst,
                        AddrPattern {
                            param_id: self.param_ids[pid],
                            offset: AddrOffsetKind::ImmByteOffset(*byte_off),
                            elem_bytes: elem_bytes_i64,
                        },
                    );
                    self.skip_instrs.insert(i);
                }
                GirOperand::Reg(offset_reg) => {
                    // 仅查找紧邻之前的最近一次定义 `offset_reg` 的 Mul 指令
                    let mut folded_mul = false;
                    for j in (0..i).rev() {
                        if instrs[j].defined_regs().contains(offset_reg) {
                            if let GirInstruction::Mul {
                                dst: mdst,
                                src1: msrc1,
                                src2: msrc2,
                                ..
                            } = &instrs[j]
                            {
                                if *mdst == *offset_reg {
                                    // 严格要求常量因子精确等于 elem_bytes！
                                    // 若是 row * 16 (16 != 4)，绝不折叠，保留 Mul！
                                    let exact_idx = match (msrc1, msrc2) {
                                        (idx, GirOperand::Imm(c)) if *c == elem_bytes_i64 => {
                                            Some(idx.clone())
                                        }
                                        (GirOperand::Imm(c), idx) if *c == elem_bytes_i64 => {
                                            Some(idx.clone())
                                        }
                                        _ => None,
                                    };
                                    if let Some(idx_op) = exact_idx {
                                        // 确认 offset_reg 在此期间只被当前 Add 使用（不破坏其他读者）
                                        let single_use = reg_use_sites
                                            .get(offset_reg)
                                            .map(|us| us.iter().filter(|&&u| u > j).count() == 1)
                                            .unwrap_or(false);
                                        // 确认 idx_op 若为寄存器则在 j..i 之间未被覆写
                                        let idx_unmodified = match &idx_op {
                                            GirOperand::Reg(ir) => !instrs[j + 1..i]
                                                .iter()
                                                .any(|ins| ins.defined_regs().contains(ir)),
                                            _ => true,
                                        };
                                        if single_use && idx_unmodified {
                                            self.addr_pattern_map.insert(
                                                *dst,
                                                AddrPattern {
                                                    param_id: self.param_ids[pid],
                                                    offset: AddrOffsetKind::ElementIndex(idx_op),
                                                    elem_bytes: elem_bytes_i64,
                                                },
                                            );
                                            self.skip_instrs.insert(i);
                                            self.skip_instrs.insert(j);
                                            folded_mul = true;
                                        }
                                    }
                                }
                            }
                            break;
                        }
                    }

                    if !folded_mul {
                        // offset_reg 是运行时字节偏移（例如 row * 16）：
                        // 保留产生 offset_reg 的所有指令，并在 GlobalLoad/GlobalStore 处除以 elem_bytes！
                        // 若 dst == offset_reg（就地覆写如 Add r1, r1, Param），则不能跳过 Add 后再用 r1 做字节偏移
                        if *dst != *offset_reg {
                            self.addr_pattern_map.insert(
                                *dst,
                                AddrPattern {
                                    param_id: self.param_ids[pid],
                                    offset: AddrOffsetKind::RuntimeByteOffset(offset_op.clone()),
                                    elem_bytes: elem_bytes_i64,
                                },
                            );
                            self.skip_instrs.insert(i);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// 预扫描自然循环，为循环头 BranchIf 记录 `(merge_label, continue_label)` 以发射 `OpLoopMerge`
    fn prescan_loops(&mut self, instrs: &[GirInstruction]) {
        let mut label_pos: HashMap<usize, usize> = HashMap::new();
        for (i, ins) in instrs.iter().enumerate() {
            if let GirInstruction::Label { id } = ins {
                label_pos.insert(*id, i);
            }
        }

        for (jump_idx, ins) in instrs.iter().enumerate() {
            let GirInstruction::Jump { target: header_lbl } = ins else {
                continue;
            };
            let Some(&header_pos) = label_pos.get(header_lbl) else {
                continue;
            };
            if header_pos >= jump_idx {
                continue;
            }

            // 在 header 块内找到第一条 BranchIf
            for k in (header_pos + 1)..jump_idx {
                match &instrs[k] {
                    GirInstruction::Label { .. } | GirInstruction::Jump { .. } | GirInstruction::Return => {
                        break;
                    }
                    GirInstruction::BranchIf {
                        then_label,
                        else_label,
                        ..
                    } => {
                        let then_in = label_pos
                            .get(then_label)
                            .map(|&p| p > header_pos && p < jump_idx)
                            .unwrap_or(false);
                        let else_in = label_pos
                            .get(else_label)
                            .map(|&p| p > header_pos && p < jump_idx)
                            .unwrap_or(false);

                        let merge_lbl = if then_in && !else_in {
                            Some(*else_label)
                        } else if else_in && !then_in {
                            Some(*then_label)
                        } else {
                            None
                        };

                        if let Some(ml) = merge_lbl {
                            // 找包含回边 Jump 的块标签作为 continue_target（若找不到退回 header_lbl）
                            let mut continue_lbl = *header_lbl;
                            for p in (header_pos..jump_idx).rev() {
                                if let GirInstruction::Label { id } = instrs[p] {
                                    continue_lbl = id;
                                    break;
                                }
                            }
                            self.loop_merge_map.insert(k, (ml, continue_lbl));
                        }
                        break;
                    }
                    _ => {}
                }
            }
        }
    }

    fn scan_reg_types(&mut self, func: &GirFunction) {
        for (i, param) in func.params.iter().enumerate() {
            self.reg_types.insert(i, param.dtype);
        }
        for instr in &func.instructions {
            match instr {
                GirInstruction::Add { dst, dtype, .. }
                | GirInstruction::Sub { dst, dtype, .. }
                | GirInstruction::Mul { dst, dtype, .. }
                | GirInstruction::Div { dst, dtype, .. }
                | GirInstruction::Mod { dst, dtype, .. }
                | GirInstruction::Fma { dst, dtype, .. }
                | GirInstruction::GlobalLoad { dst, dtype, .. }
                | GirInstruction::SharedLoad { dst, dtype, .. }
                | GirInstruction::MaskedGlobalLoad { dst, dtype, .. }
                | GirInstruction::WarpShuffle { dst, dtype, .. }
                | GirInstruction::Reduce { dst, dtype, .. }
                | GirInstruction::Where { dst, dtype, .. }
                | GirInstruction::Abs { dst, dtype, .. }
                | GirInstruction::Max { dst, dtype, .. }
                | GirInstruction::Min { dst, dtype, .. }
                | GirInstruction::Clamp { dst, dtype, .. } => {
                    self.reg_types.insert(*dst, *dtype);
                }
                GirInstruction::Exp { dst, .. }
                | GirInstruction::Recip { dst, .. }
                | GirInstruction::Sqrt { dst, .. }
                | GirInstruction::Log { dst, .. }
                | GirInstruction::Rsqrt { dst, .. }
                | GirInstruction::Tanh { dst, .. }
                | GirInstruction::Cos { dst, .. }
                | GirInstruction::Sin { dst, .. }
                | GirInstruction::Lerp { dst, .. }
                | GirInstruction::Ceil { dst, .. }
                | GirInstruction::Floor { dst, .. }
                | GirInstruction::Pow { dst, .. } => {
                    self.reg_types.insert(*dst, GirDType::F32);
                }
                GirInstruction::ThreadId { dst, .. }
                | GirInstruction::BlockId { dst, .. }
                | GirInstruction::BlockDim { dst, .. }
                | GirInstruction::GridDim { dst, .. } => {
                    self.reg_types.insert(*dst, GirDType::I32);
                }
                GirInstruction::SharedAlloc { dst, .. } => {
                    self.reg_types.insert(*dst, GirDType::I64);
                }
                GirInstruction::Cmp { dst, .. } => {
                    self.reg_types.insert(*dst, GirDType::F32);
                }
                GirInstruction::GlobalLoadV4 { dst_base, dtype, .. } => {
                    for i in 0..4 {
                        self.reg_types.insert(*dst_base + i, *dtype);
                    }
                }
                GirInstruction::GlobalLoadV2 { dst_base, dtype, .. } => {
                    for i in 0..2 {
                        self.reg_types.insert(*dst_base + i, *dtype);
                    }
                }
                _ => {}
            }
        }
        for instr in &func.instructions {
            if let GirInstruction::Move { dst, src } = instr {
                if self.reg_types.contains_key(dst) {
                    continue;
                }
                let inferred = match src {
                    GirOperand::Reg(id) => self.reg_types.get(id).copied().unwrap_or(GirDType::F32),
                    GirOperand::Imm(_) => GirDType::F32,
                    GirOperand::Param(id) => {
                        func.params.get(*id).map(|p| p.dtype).unwrap_or(GirDType::F32)
                    }
                    GirOperand::Label(_) => GirDType::I32,
                };
                self.reg_types.insert(*dst, inferred);
            }
        }
    }

    // —— 单条指令编译 ——

    fn compile_instruction(&mut self, instr: &GirInstruction) {
        match instr {
            GirInstruction::Move { dst, src } => {
                let dtype = self.reg_types.get(dst).copied().unwrap_or(GirDType::I64);
                let src_id = self.operand_id(src, dtype);
                let dst_type = self.type_id(dtype);
                let new_id = self.instr_with_result(OP_COPY_OBJECT, dst_type, &[src_id]);
                self.reg_map.insert(*dst, new_id);
            }

            // —— 标量算术 ——
            GirInstruction::Add { dst, src1, src2, dtype } => {
                let op = if dtype.is_float() { OP_F_ADD } else { OP_I_ADD };
                let s1 = self.operand_id(src1, *dtype);
                let s2 = self.operand_id(src2, *dtype);
                let r = self.instr_with_result(op, self.type_id(*dtype), &[s1, s2]);
                self.reg_map.insert(*dst, r);
            }
            GirInstruction::Sub { dst, src1, src2, dtype } => {
                let op = if dtype.is_float() { OP_F_SUB } else { OP_I_SUB };
                let s1 = self.operand_id(src1, *dtype);
                let s2 = self.operand_id(src2, *dtype);
                let r = self.instr_with_result(op, self.type_id(*dtype), &[s1, s2]);
                self.reg_map.insert(*dst, r);
            }
            GirInstruction::Mul { dst, src1, src2, dtype } => {
                let op = if dtype.is_float() { OP_F_MUL } else { OP_I_MUL };
                let s1 = self.operand_id(src1, *dtype);
                let s2 = self.operand_id(src2, *dtype);
                let r = self.instr_with_result(op, self.type_id(*dtype), &[s1, s2]);
                self.reg_map.insert(*dst, r);
            }
            GirInstruction::Div { dst, src1, src2, dtype } => {
                let op = if dtype.is_float() { OP_F_DIV } else { OP_S_DIV };
                let s1 = self.operand_id(src1, *dtype);
                let s2 = self.operand_id(src2, *dtype);
                let r = self.instr_with_result(op, self.type_id(*dtype), &[s1, s2]);
                self.reg_map.insert(*dst, r);
            }
            GirInstruction::Mod { dst, src1, src2, dtype } => {
                let op = if dtype.is_float() { OP_F_REM } else { OP_S_REM };
                let s1 = self.operand_id(src1, *dtype);
                let s2 = self.operand_id(src2, *dtype);
                let r = self.instr_with_result(op, self.type_id(*dtype), &[s1, s2]);
                self.reg_map.insert(*dst, r);
            }
            GirInstruction::Fma { dst, src1, src2, src3, dtype } => {
                let s1 = self.operand_id(src1, *dtype);
                let s2 = self.operand_id(src2, *dtype);
                let s3 = self.operand_id(src3, *dtype);
                let r = if dtype.is_float() {
                    self.instr_with_result(
                        OP_EXT_INST,
                        self.type_id(*dtype),
                        &[self.ext_inst_set, OCL_FMA, s1, s2, s3],
                    )
                } else {
                    let prod = self.instr_with_result(OP_I_MUL, self.type_id(*dtype), &[s1, s2]);
                    self.instr_with_result(OP_I_ADD, self.type_id(*dtype), &[prod, s3])
                };
                self.reg_map.insert(*dst, r);
            }
            GirInstruction::Exp { dst, src, .. } => {
                let s = self.operand_id(src, GirDType::F32);
                let r =
                    self.instr_with_result(OP_EXT_INST, self.type_f32, &[self.ext_inst_set, OCL_EXP, s]);
                self.reg_map.insert(*dst, r);
            }
            GirInstruction::Recip { dst, src, .. } => {
                let s = self.operand_id(src, GirDType::F32);
                let one = self.emit_const_f32(1.0);
                let r = self.instr_with_result(OP_F_DIV, self.type_f32, &[one, s]);
                self.reg_map.insert(*dst, r);
            }

            // —— 数学函数 (OpenCL.std) ——
            GirInstruction::Sqrt { dst, src, .. } => self.emit_ext_inst_1(dst, src, OCL_SQRT, GirDType::F32),
            GirInstruction::Log { dst, src, .. } => self.emit_ext_inst_1(dst, src, OCL_LOG, GirDType::F32),
            GirInstruction::Rsqrt { dst, src, .. } => self.emit_ext_inst_1(dst, src, OCL_RSQRT, GirDType::F32),
            GirInstruction::Abs { dst, src, dtype } => {
                let ext = if dtype.is_float() { OCL_FABS } else { OCL_SABS };
                self.emit_ext_inst_1(dst, src, ext, *dtype);
            }
            GirInstruction::Max { dst, src1, src2, dtype } => {
                let ext = if dtype.is_float() { OCL_FMAX } else { OCL_SMAX };
                self.emit_ext_inst_2(dst, src1, src2, ext, *dtype);
            }
            GirInstruction::Min { dst, src1, src2, dtype } => {
                let ext = if dtype.is_float() { OCL_FMIN } else { OCL_SMIN };
                self.emit_ext_inst_2(dst, src1, src2, ext, *dtype);
            }
            GirInstruction::Tanh { dst, src, .. } => self.emit_ext_inst_1(dst, src, OCL_TANH, GirDType::F32),
            GirInstruction::Cos { dst, src, .. } => self.emit_ext_inst_1(dst, src, OCL_COS, GirDType::F32),
            GirInstruction::Sin { dst, src, .. } => self.emit_ext_inst_1(dst, src, OCL_SIN, GirDType::F32),
            GirInstruction::Ceil { dst, src, .. } => self.emit_ext_inst_1(dst, src, OCL_CEIL, GirDType::F32),
            GirInstruction::Floor { dst, src, .. } => self.emit_ext_inst_1(dst, src, OCL_FLOOR, GirDType::F32),
            GirInstruction::Pow { dst, base, exp, .. } => {
                self.emit_ext_inst_2(dst, base, exp, OCL_POW, GirDType::F32)
            }
            GirInstruction::Clamp { dst, src, lo, hi, dtype } => {
                let ext = if dtype.is_float() { OCL_FCLAMP } else { OCL_SCLAMP };
                let s = self.operand_id(src, *dtype);
                let l = self.operand_id(lo, *dtype);
                let h = self.operand_id(hi, *dtype);
                let r = self.instr_with_result(
                    OP_EXT_INST,
                    self.type_id(*dtype),
                    &[self.ext_inst_set, ext, s, l, h],
                );
                self.reg_map.insert(*dst, r);
            }
            GirInstruction::Lerp { dst, a, b, t, .. } => {
                let av = self.operand_id(a, GirDType::F32);
                let bv = self.operand_id(b, GirDType::F32);
                let tv = self.operand_id(t, GirDType::F32);
                let r = self.instr_with_result(
                    OP_EXT_INST,
                    self.type_f32,
                    &[self.ext_inst_set, OCL_MIX, av, bv, tv],
                );
                self.reg_map.insert(*dst, r);
            }

            // —— 比较 ——
            GirInstruction::Cmp { dst, op, src1, src2, dtype } => {
                let cmp_op = match op {
                    CmpOp::Eq => if dtype.is_float() { OP_F_ORD_EQUAL } else { OP_I_EQUAL },
                    CmpOp::Ne => if dtype.is_float() { OP_F_ORD_NOT_EQUAL } else { OP_I_NOT_EQUAL },
                    CmpOp::Lt => if dtype.is_float() { OP_F_ORD_LESS_THAN } else { OP_S_LESS_THAN },
                    CmpOp::Le => if dtype.is_float() { OP_F_ORD_LESS_THAN_EQUAL } else { OP_S_LESS_THAN_EQUAL },
                    CmpOp::Gt => if dtype.is_float() { OP_F_ORD_GREATER_THAN } else { OP_S_GREATER_THAN },
                    CmpOp::Ge => if dtype.is_float() { OP_F_ORD_GREATER_THAN_EQUAL } else { OP_S_GREATER_THAN_EQUAL },
                };
                let s1 = self.operand_id(src1, *dtype);
                let s2 = self.operand_id(src2, *dtype);
                let bool_id = self.instr_with_result(cmp_op, self.type_bool, &[s1, s2]);
                let zero = self.emit_const_f32(0.0);
                let one = self.emit_const_f32(1.0);
                let r = self.instr_with_result(OP_SELECT, self.type_f32, &[bool_id, one, zero]);
                self.reg_map.insert(*dst, r);
            }

            // —— 控制流（OpLoopMerge / OpSelectionMerge + OpTypeBool 条件）——
            GirInstruction::BranchIf {
                cond,
                then_label,
                else_label,
            } => {
                let cond_bool_id = self.eval_to_bool(cond);
                let then_id = *self.label_map.get(then_label).unwrap_or(&self.const_zero_i32);
                let else_id = *self.label_map.get(else_label).unwrap_or(&self.const_zero_i32);
                self.branch_then_block = then_id;
                self.branch_else_block = else_id;

                if let Some(&(merge_lbl, cont_lbl)) = self.loop_merge_map.get(&self.current_instr_idx) {
                    let merge_id = *self.label_map.get(&merge_lbl).unwrap_or(&else_id);
                    let cont_id = *self.label_map.get(&cont_lbl).unwrap_or(&then_id);
                    self.instr(OP_LOOP_MERGE, &[merge_id, cont_id, 0]);
                } else if let Some(&merge_target) = self.branch_merge_map.get(&self.current_instr_idx) {
                    let merge_id = *self.label_map.get(&merge_target).unwrap_or(&else_id);
                    self.instr(OP_SELECTION_MERGE, &[merge_id, 0]);
                }
                self.instr(OP_BRANCH_CONDITIONAL, &[cond_bool_id, then_id, else_id]);
            }
            GirInstruction::Jump { target } => {
                if let Some(stores) = self.jump_store_map.get(&self.current_instr_idx).cloned() {
                    for (temp_var, val) in &stores {
                        let val_id = self.operand_id(val, GirDType::F32);
                        self.instr(OP_STORE, &[*temp_var, val_id]);
                    }
                }
                let tid = *self.label_map.get(target).unwrap_or(&self.const_zero_i32);
                self.instr(OP_BRANCH, &[tid]);
            }
            GirInstruction::Label { id } => {
                let lid = *self.label_map.get(id).unwrap_or(&self.const_zero_i32);
                self.instr(OP_LABEL, &[lid]);
                self.at_merge_point = self.branch_merge_map.values().any(|&v| v == *id);
            }
            GirInstruction::Return => {
                self.instr(OP_RETURN, &[]);
            }

            // —— GPU 内存（全局与向量化：全走去重类型缓存）——
            GirInstruction::GlobalLoad { dst, addr, dtype } => {
                let ptr_id = self.resolve_global_ptr(addr, *dtype);
                let r = self.instr_with_result(OP_LOAD, self.type_id(*dtype), &[ptr_id]);
                self.reg_map.insert(*dst, r);
            }
            GirInstruction::GlobalStore { addr, src, dtype } => {
                let val_id = self.operand_id(src, *dtype);
                let ptr_id = self.resolve_global_ptr(addr, *dtype);
                self.instr(OP_STORE, &[ptr_id, val_id]);
            }
            GirInstruction::GlobalLoadV4 { dst_base, addr, dtype } => {
                let addr_id = self.operand_id(addr, GirDType::I64);
                let elem_ty = self.type_id(*dtype);
                let vec4_type = self.get_or_create_vec_type(elem_ty, 4);
                let ptr_vec4 = self.get_or_create_ptr_type(SC_CROSS_WORKGROUP, vec4_type);
                let ptr_id = self.instr_with_result(OP_CONVERT_U_TO_PTR, ptr_vec4, &[addr_id]);
                let vec_id = self.instr_with_result(OP_LOAD, vec4_type, &[ptr_id]);
                for i in 0..4 {
                    let comp = self.instr_with_result(OP_COMPOSITE_EXTRACT, elem_ty, &[vec_id, i as u32]);
                    self.reg_map.insert(*dst_base + i, comp);
                }
            }
            GirInstruction::GlobalStoreV4 { addr, src_base, dtype } => {
                let addr_id = self.operand_id(addr, GirDType::I64);
                let v0 = self.operand_id(&GirOperand::Reg(*src_base), *dtype);
                let v1 = self.operand_id(&GirOperand::Reg(*src_base + 1), *dtype);
                let v2 = self.operand_id(&GirOperand::Reg(*src_base + 2), *dtype);
                let v3 = self.operand_id(&GirOperand::Reg(*src_base + 3), *dtype);
                let elem_ty = self.type_id(*dtype);
                let vec4_type = self.get_or_create_vec_type(elem_ty, 4);
                let vec_id = self.instr_with_result(OP_COMPOSITE_CONSTRUCT, vec4_type, &[v0, v1, v2, v3]);
                let ptr_vec4 = self.get_or_create_ptr_type(SC_CROSS_WORKGROUP, vec4_type);
                let ptr_id = self.instr_with_result(OP_CONVERT_U_TO_PTR, ptr_vec4, &[addr_id]);
                self.instr(OP_STORE, &[ptr_id, vec_id]);
            }
            GirInstruction::GlobalLoadV2 { dst_base, addr, dtype } => {
                let addr_id = self.operand_id(addr, GirDType::I64);
                let elem_ty = self.type_id(*dtype);
                let vec2_type = self.get_or_create_vec_type(elem_ty, 2);
                let ptr_vec2 = self.get_or_create_ptr_type(SC_CROSS_WORKGROUP, vec2_type);
                let ptr_id = self.instr_with_result(OP_CONVERT_U_TO_PTR, ptr_vec2, &[addr_id]);
                let vec_id = self.instr_with_result(OP_LOAD, vec2_type, &[ptr_id]);
                for i in 0..2 {
                    let comp = self.instr_with_result(OP_COMPOSITE_EXTRACT, elem_ty, &[vec_id, i as u32]);
                    self.reg_map.insert(*dst_base + i, comp);
                }
            }
            GirInstruction::GlobalStoreV2 { addr, src_base, dtype } => {
                let addr_id = self.operand_id(addr, GirDType::I64);
                let v0 = self.operand_id(&GirOperand::Reg(*src_base), *dtype);
                let v1 = self.operand_id(&GirOperand::Reg(*src_base + 1), *dtype);
                let elem_ty = self.type_id(*dtype);
                let vec2_type = self.get_or_create_vec_type(elem_ty, 2);
                let vec_id = self.instr_with_result(OP_COMPOSITE_CONSTRUCT, vec2_type, &[v0, v1]);
                let ptr_vec2 = self.get_or_create_ptr_type(SC_CROSS_WORKGROUP, vec2_type);
                let ptr_id = self.instr_with_result(OP_CONVERT_U_TO_PTR, ptr_vec2, &[addr_id]);
                self.instr(OP_STORE, &[ptr_id, vec_id]);
            }
            GirInstruction::SharedLoad { dst, addr, dtype } => {
                let byte_offset_id = self.operand_id(addr, GirDType::I64);
                let elem_size_const = self.emit_const_i64(4); // shared_mem_var 是 f32 数组
                let elem_index_id =
                    self.instr_with_result(OP_S_DIV, self.type_i64, &[byte_offset_id, elem_size_const]);
                let wg_ptr_ty = self.get_or_create_ptr_type(SC_WORKGROUP, self.type_f32);
                let elem_ptr = self.instr_with_result(
                    OP_ACCESS_CHAIN,
                    wg_ptr_ty,
                    &[self.shared_mem_var, elem_index_id],
                );
                let r = self.instr_with_result(OP_LOAD, self.type_f32, &[elem_ptr]);
                self.reg_map.insert(*dst, r);
                let _ = dtype;
            }
            GirInstruction::SharedStore { addr, src, dtype } => {
                let byte_offset_id = self.operand_id(addr, GirDType::I64);
                let val_id = self.operand_id(src, GirDType::F32);
                let elem_size_const = self.emit_const_i64(4);
                let elem_index_id =
                    self.instr_with_result(OP_S_DIV, self.type_i64, &[byte_offset_id, elem_size_const]);
                let wg_ptr_ty = self.get_or_create_ptr_type(SC_WORKGROUP, self.type_f32);
                let elem_ptr = self.instr_with_result(
                    OP_ACCESS_CHAIN,
                    wg_ptr_ty,
                    &[self.shared_mem_var, elem_index_id],
                );
                self.instr(OP_STORE, &[elem_ptr, val_id]);
                let _ = dtype;
            }
            GirInstruction::SharedAlloc { dst, .. } => {
                self.reg_map.insert(*dst, self.const_zero_i64);
            }

            // —— 同步与 Subgroup 通信 ——
            GirInstruction::Barrier => {
                self.instr(
                    OP_CONTROL_BARRIER,
                    &[
                        self.const_scope_workgroup,
                        self.const_scope_workgroup,
                        self.const_mem_sem_release,
                    ],
                );
            }
            GirInstruction::WarpShuffle {
                dst,
                src,
                src_lane,
                op,
                dtype,
            } => {
                // 使用规范 SPIR-V 1.3 Subgroup Shuffle（不再静默降级为 OpCopyObject！）
                let val_id = self.operand_id(src, *dtype);
                let lane_id = self.operand_id(src_lane, GirDType::I32);
                let shfl_op = match op {
                    ShuffleOp::Idx => OP_GROUP_NON_UNIFORM_SHUFFLE,
                    ShuffleOp::Bfly | ShuffleOp::Xor => OP_GROUP_NON_UNIFORM_SHUFFLE_XOR,
                    ShuffleOp::Up => OP_GROUP_NON_UNIFORM_SHUFFLE_UP,
                    ShuffleOp::Down => OP_GROUP_NON_UNIFORM_SHUFFLE_DOWN,
                };
                let r = self.instr_with_result(
                    shfl_op,
                    self.type_id(*dtype),
                    &[self.const_scope_subgroup, val_id, lane_id],
                );
                self.reg_map.insert(*dst, r);
            }
            GirInstruction::Reduce { dst, src, op, dtype } => {
                let s = self.operand_id(src, *dtype);
                let group_op = if dtype.is_float() {
                    match op {
                        ReduceOp::Sum => OP_GROUP_F_ADD,
                        ReduceOp::Max => OP_GROUP_F_MAX,
                        ReduceOp::Min => OP_GROUP_F_MIN,
                    }
                } else {
                    match op {
                        ReduceOp::Sum => OP_GROUP_I_ADD,
                        ReduceOp::Max => OP_GROUP_S_MAX,
                        ReduceOp::Min => OP_GROUP_S_MIN,
                    }
                };
                let r = self.instr_with_result(
                    group_op,
                    self.type_id(*dtype),
                    &[self.const_scope_workgroup, 0, s],
                );
                self.reg_map.insert(*dst, r);
            }

            // —— 线程索引 ——
            GirInstruction::ThreadId { dst, dim } => {
                let vec_id =
                    self.instr_with_result(OP_LOAD, self.type_v3_i32, &[self.builtin_local_invocation_id]);
                let idx = match dim {
                    ThreadDim::X => 0,
                    ThreadDim::Y => 1,
                    ThreadDim::Z => 2,
                };
                let r = self.instr_with_result(OP_COMPOSITE_EXTRACT, self.type_i32, &[vec_id, idx]);
                self.reg_map.insert(*dst, r);
            }
            GirInstruction::BlockId { dst, dim } => {
                let vec_id =
                    self.instr_with_result(OP_LOAD, self.type_v3_i32, &[self.builtin_workgroup_id]);
                let idx = match dim {
                    ThreadDim::X => 0,
                    ThreadDim::Y => 1,
                    ThreadDim::Z => 2,
                };
                let r = self.instr_with_result(OP_COMPOSITE_EXTRACT, self.type_i32, &[vec_id, idx]);
                self.reg_map.insert(*dst, r);
            }
            GirInstruction::BlockDim { dst, dim } => {
                let vec_id =
                    self.instr_with_result(OP_LOAD, self.type_v3_i32, &[self.builtin_workgroup_size]);
                let idx = match dim {
                    ThreadDim::X => 0,
                    ThreadDim::Y => 1,
                    ThreadDim::Z => 2,
                };
                let r = self.instr_with_result(OP_COMPOSITE_EXTRACT, self.type_i32, &[vec_id, idx]);
                self.reg_map.insert(*dst, r);
            }
            GirInstruction::GridDim { dst, dim } => {
                let vec_id =
                    self.instr_with_result(OP_LOAD, self.type_v3_i32, &[self.builtin_num_workgroups]);
                let idx = match dim {
                    ThreadDim::X => 0,
                    ThreadDim::Y => 1,
                    ThreadDim::Z => 2,
                };
                let r = self.instr_with_result(OP_COMPOSITE_EXTRACT, self.type_i32, &[vec_id, idx]);
                self.reg_map.insert(*dst, r);
            }

            // —— 条件选择与 CFG 保护的掩码访存 ——
            GirInstruction::Where {
                dst,
                cond,
                then_val,
                else_val,
                dtype,
            } => {
                if self.at_merge_point {
                    if let Some(&temp_var) = self.merge_var_map.get(&self.current_instr_idx) {
                        let r = self.instr_with_result(OP_LOAD, self.type_f32, &[temp_var]);
                        self.reg_map.insert(*dst, r);
                    } else {
                        let t = self.operand_id(then_val, *dtype);
                        let e = self.operand_id(else_val, *dtype);
                        let r = self.instr_with_result(
                            OP_PHI,
                            self.type_id(*dtype),
                            &[t, self.branch_then_block, e, self.branch_else_block],
                        );
                        self.reg_map.insert(*dst, r);
                    }
                } else {
                    let bool_id = self.eval_to_bool(cond);
                    let t = self.operand_id(then_val, *dtype);
                    let e = self.operand_id(else_val, *dtype);
                    let r = self.instr_with_result(OP_SELECT, self.type_id(*dtype), &[bool_id, t, e]);
                    self.reg_map.insert(*dst, r);
                }
            }
            GirInstruction::MaskedGlobalLoad {
                dst,
                addr,
                mask,
                default_val,
                dtype,
            } => {
                // 使用真实 CFG 分支保护：mask==0 的通道绝不执行 OpLoad，杜绝越界地址故障！
                let bool_id = self.eval_to_bool(mask);
                let default_id = self.operand_id(default_val, *dtype);

                let load_lbl = self.alloc_id();
                let default_lbl = self.alloc_id();
                let merge_lbl = self.alloc_id();

                self.instr(OP_SELECTION_MERGE, &[merge_lbl, 0]);
                self.instr(OP_BRANCH_CONDITIONAL, &[bool_id, load_lbl, default_lbl]);

                self.instr(OP_LABEL, &[load_lbl]);
                let ptr_id = self.resolve_global_ptr(addr, *dtype);
                let loaded = self.instr_with_result(OP_LOAD, self.type_id(*dtype), &[ptr_id]);
                self.instr(OP_BRANCH, &[merge_lbl]);

                self.instr(OP_LABEL, &[default_lbl]);
                self.instr(OP_BRANCH, &[merge_lbl]);

                self.instr(OP_LABEL, &[merge_lbl]);
                let res = self.instr_with_result(
                    OP_PHI,
                    self.type_id(*dtype),
                    &[loaded, load_lbl, default_id, default_lbl],
                );
                self.reg_map.insert(*dst, res);
            }
            GirInstruction::MaskedGlobalStore {
                addr,
                src,
                mask,
                dtype,
            } => {
                // 使用真实 CFG 分支保护：仅当 mask != 0 时执行 OpStore！
                let bool_id = self.eval_to_bool(mask);
                let val_id = self.operand_id(src, *dtype);

                let store_lbl = self.alloc_id();
                let merge_lbl = self.alloc_id();

                self.instr(OP_SELECTION_MERGE, &[merge_lbl, 0]);
                self.instr(OP_BRANCH_CONDITIONAL, &[bool_id, store_lbl, merge_lbl]);

                self.instr(OP_LABEL, &[store_lbl]);
                let ptr_id = self.resolve_global_ptr(addr, *dtype);
                self.instr(OP_STORE, &[ptr_id, val_id]);
                self.instr(OP_BRANCH, &[merge_lbl]);

                self.instr(OP_LABEL, &[merge_lbl]);
            }

            // —— Tile 操作（应由 tile_expansion pass 展开）——
            GirInstruction::TileZeros { dst, .. } => {
                for i in 0..4 {
                    let z = self.emit_const_f32(0.0);
                    self.reg_map.insert(*dst + i, z);
                }
            }
            GirInstruction::TileLoad { .. }
            | GirInstruction::TileStore { .. }
            | GirInstruction::TileMatmul { .. }
            | GirInstruction::Mma { .. } => {}
        }
    }

    // —— 扩展指令辅助 ——

    fn emit_ext_inst_1(&mut self, dst: &usize, src: &GirOperand, ext_num: u32, dtype: GirDType) {
        let s = self.operand_id(src, dtype);
        let r = self.instr_with_result(
            OP_EXT_INST,
            self.type_id(dtype),
            &[self.ext_inst_set, ext_num, s],
        );
        self.reg_map.insert(*dst, r);
    }

    fn emit_ext_inst_2(
        &mut self,
        dst: &usize,
        src1: &GirOperand,
        src2: &GirOperand,
        ext_num: u32,
        dtype: GirDType,
    ) {
        let s1 = self.operand_id(src1, dtype);
        let s2 = self.operand_id(src2, dtype);
        let r = self.instr_with_result(
            OP_EXT_INST,
            self.type_id(dtype),
            &[self.ext_inst_set, ext_num, s1, s2],
        );
        self.reg_map.insert(*dst, r);
    }
}

impl Default for SpirvCompiler {
    fn default() -> Self {
        Self::new()
    }
}

impl super::GpuBackend for SpirvCompiler {
    type Output = Vec<u32>;

    fn compile(&mut self, gir: &GirProgram) -> Self::Output {
        self.compile(gir)
    }

    fn target_name(&self) -> &str {
        "spirv"
    }
}

/// 将 SPIR-V word 序列转为十六进制 dump（调试用）
pub fn spirv_hex_dump(words: &[u32]) -> String {
    let mut out = String::new();
    for (i, w) in words.iter().enumerate() {
        if i % 4 == 0 {
            out.push_str(&format!("{:04x}: ", i * 4));
        }
        out.push_str(&format!("{:08x} ", w));
        if i % 4 == 3 {
            out.push('\n');
        }
    }
    if words.len() % 4 != 0 {
        out.push('\n');
    }
    out
}
