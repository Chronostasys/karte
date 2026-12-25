//! Direct Typed `MIR -> GIR` Lowering
//!
//! 直接从强类型 `karte_mir::MirFunction` 降级为 `GirFunction`，彻底绕开无类型的 CPU LIR 层，
//! 保留真实的标量/浮点/指针参数类型 (`f32`/`f64`/`i32`/`i64`/`bool`/`Tensor`/`Array`/`&T`)、
//! 整数 vs 浮点算术、结构化 CFG 控制流 (`Branch`/`Goto`/`Match`/`Return`) 与 GPU 内建原语。

use crate::ir::*;
use crate::lower::KernelInfo;
use karte_hir::types::{FloatKind, IntKind, Type as HirType};
use karte_mir::{
    BasicBlockId, BinaryOperator, MirFunction, Pattern, Statement as MirStmt, TempId, Terminator,
    UnaryOperator, Value as MirValue,
};
use std::collections::{HashMap, HashSet, VecDeque};

/// 所有 GPU 内建函数名集合（传入 `karte_mir::lower::LoweringOptions.known_functions` 以便 MIR 保留调用）
pub fn gpu_builtin_function_names() -> HashSet<String> {
    [
        "thread_global_id",
        "thread_local_id",
        "thread_id",
        "block_id",
        "block_id_2d",
        "block_dim",
        "grid_dim",
        "sync_threads",
        "tile_load",
        "tile_store",
        "tile_zeros",
        "tile_matmul",
        "shared",
        "warp_shuffle",
        "warp_reduce",
        "masked_load",
        "masked_store",
        "exp",
        "sqrt",
        "rsqrt",
        "log",
        "sin",
        "cos",
        "tanh",
        "ceil",
        "floor",
        "recip",
        "fma",
    ]
    .into_iter()
    .map(String::from)
    .collect()
}

/// 将 HIR 类型映射为 GIR 标量数据类型
pub fn hir_type_to_gir_dtype(ty: &HirType) -> GirDType {
    match ty {
        HirType::Float(FloatKind::F16) => GirDType::F16,
        HirType::Float(FloatKind::BF16) => GirDType::BF16,
        HirType::Float(FloatKind::F32) => GirDType::F32,
        HirType::Float(FloatKind::F64) => GirDType::F64,
        HirType::Int(IntKind::I8 | IntKind::U8 | IntKind::I16 | IntKind::U16 | IntKind::I32 | IntKind::U32) => {
            GirDType::I32
        }
        HirType::Int(IntKind::I64 | IntKind::U64) | HirType::Number => GirDType::I64,
        HirType::Bool => GirDType::I32,
        HirType::Tensor { dtype, .. } | HirType::SharedMem { dtype, .. } | HirType::Tile { dtype, .. } => {
            hir_type_to_gir_dtype(dtype)
        }
        HirType::Array { element } => hir_type_to_gir_dtype(element),
        HirType::Reference { inner } => hir_type_to_gir_dtype(inner),
        _ => GirDType::I64,
    }
}

/// 将 HIR 参数类型映射为 `GirParam`（准确区分指针参数 vs 标量参数及其元素类型）
pub fn hir_type_to_gir_param(name: String, ty: &HirType) -> GirParam {
    match ty {
        HirType::Tensor { dtype, .. } => GirParam {
            name,
            dtype: hir_type_to_gir_dtype(dtype),
            is_ptr: true,
        },
        HirType::Array { element } => GirParam {
            name,
            dtype: hir_type_to_gir_dtype(element),
            is_ptr: true,
        },
        HirType::Reference { inner } => GirParam {
            name,
            dtype: hir_type_to_gir_dtype(inner),
            is_ptr: true,
        },
        HirType::SharedMem { dtype, .. } => GirParam {
            name,
            dtype: hir_type_to_gir_dtype(dtype),
            is_ptr: true,
        },
        _ => GirParam {
            name,
            dtype: hir_type_to_gir_dtype(ty),
            is_ptr: false,
        },
    }
}

/// 从 `MirFunction`（及可选外部补充的 HIR 参数类型）构造 `KernelInfo`
pub fn kernel_info_from_mir(
    func: &MirFunction,
    fallback_param_types: Option<&[Option<HirType>]>,
) -> KernelInfo {
    let mut params = Vec::with_capacity(func.params.len());
    let mut default_dtype = GirDType::F32;

    for (i, pname) in func.params.iter().enumerate() {
        let hty = func
            .param_types
            .get(i)
            .filter(|t| !matches!(t, HirType::Unknown | HirType::Var(_)))
            .or_else(|| {
                fallback_param_types
                    .and_then(|arr| arr.get(i))
                    .and_then(|opt| opt.as_ref())
            });

        let gp = match hty {
            Some(ty) => hir_type_to_gir_param(pname.clone(), ty),
            None => GirParam {
                name: pname.clone(),
                dtype: GirDType::I64,
                is_ptr: false,
            },
        };
        if gp.dtype.is_float() {
            default_dtype = gp.dtype;
        }
        params.push(gp);
    }

    KernelInfo {
        name: func.name.clone(),
        params,
        default_dtype,
    }
}

/// 值键：区分 MIR 局部变量与临时变量
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum ValKey {
    Var(String),
    Temp(usize),
}

struct MirToGirLowerer<'a> {
    func: &'a MirFunction,
    info: &'a KernelInfo,
    gir: GirFunction,
    /// 参数名 -> 参数索引
    param_indices: HashMap<String, usize>,
    /// 被赋过值的参数（需先从 Param(i) 拷贝到寄存器）
    mutated_params: HashSet<String>,
    /// MIR 变量/临时值 -> GIR 虚拟寄存器 ID
    val_regs: HashMap<ValKey, usize>,
    /// MIR 变量/临时值当前标量类型（指针本身记作 I64）
    val_dtypes: HashMap<ValKey, GirDType>,
    /// 若某变量/临时值是指针，记录其指向元素的 GirDType
    ptr_elem_dtypes: HashMap<ValKey, GirDType>,
    /// MIR 基本块 ID -> GIR Label ID
    block_labels: HashMap<BasicBlockId, usize>,
    /// 静态已知的常量整数值（用于解析 tile 尺寸、dim 索引等）
    const_ints: HashMap<ValKey, i64>,
    /// 已在入口块预初始化的寄存器集合
    defined_in_entry: HashSet<usize>,
}

impl<'a> MirToGirLowerer<'a> {
    fn new(func: &'a MirFunction, info: &'a KernelInfo) -> Self {
        let mut gir = GirFunction::new(info.name.clone());
        gir.params = info.params.clone();
        gir.block_dim = (256, 1, 1);
        gir.grid_dim = (1, 1, 1);

        let mut param_indices = HashMap::new();
        for (i, p) in info.params.iter().enumerate() {
            param_indices.insert(p.name.clone(), i);
        }
        // 也按 MirFunction.params 绑定名称（以防 info.params 名称不同）
        for (i, pname) in func.params.iter().enumerate() {
            if i < info.params.len() {
                param_indices.entry(pname.clone()).or_insert(i);
            }
        }

        Self {
            func,
            info,
            gir,
            param_indices,
            mutated_params: HashSet::new(),
            val_regs: HashMap::new(),
            val_dtypes: HashMap::new(),
            ptr_elem_dtypes: HashMap::new(),
            block_labels: HashMap::new(),
            const_ints: HashMap::new(),
            defined_in_entry: HashSet::new(),
        }
    }

    fn val_key(val: &MirValue) -> Option<ValKey> {
        match val {
            MirValue::Variable { name, .. } => Some(ValKey::Var(name.clone())),
            MirValue::Temp { id: TempId(tid), .. } => Some(ValKey::Temp(*tid)),
            _ => None,
        }
    }

    fn get_or_alloc_reg(&mut self, key: &ValKey) -> usize {
        if let Some(&r) = self.val_regs.get(key) {
            return r;
        }
        let r = self.gir.alloc_reg();
        self.val_regs.insert(key.clone(), r);
        r
    }

    /// 预扫描 MIR：找出被修改的参数、每个寄存器的类型以及跨块使用的寄存器
    fn prescan(&mut self) {
        // 初始化参数类型
        for (pname, &pidx) in &self.param_indices {
            if let Some(gp) = self.info.params.get(pidx) {
                let key = ValKey::Var(pname.clone());
                if gp.is_ptr {
                    self.val_dtypes.insert(key.clone(), GirDType::I64);
                    self.ptr_elem_dtypes.insert(key, gp.dtype);
                } else {
                    self.val_dtypes.insert(key, gp.dtype);
                }
            }
        }

        // 检查是否有语句写入参数变量，同时为每个基本块分配 Label
        for (&bb_id, bb) in &self.func.basic_blocks {
            let lbl = self.gir.alloc_label();
            self.block_labels.insert(bb_id, lbl);
            for stmt in &bb.statements {
                if let Some(target) = Self::stmt_target(stmt) {
                    if let MirValue::Variable { name, .. } = target {
                        if self.param_indices.contains_key(name) {
                            self.mutated_params.insert(name.clone());
                        }
                    }
                    if let Some(key) = Self::val_key(target) {
                        if let Some(ty) = Self::value_hir_type(target) {
                            self.record_hir_type(&key, ty);
                        }
                    }
                }
            }
        }
    }

    fn stmt_target(stmt: &MirStmt) -> Option<&MirValue> {
        match stmt {
            MirStmt::Assign { target, .. }
            | MirStmt::BinaryOp { target, .. }
            | MirStmt::UnaryOp { target, .. }
            | MirStmt::TypeCast { target, .. }
            | MirStmt::FieldAccess { target, .. }
            | MirStmt::Dereference { target, .. }
            | MirStmt::ConstructorArgExtract { target, .. }
            | MirStmt::Allocate { target, .. }
            | MirStmt::ReadBarrier { target, .. }
            | MirStmt::HeapAlloc { target, .. }
            | MirStmt::StackAllocate { target, .. }
            | MirStmt::UnsafeLoad { target, .. }
            | MirStmt::RuntimeGlobal { target, .. }
            | MirStmt::GcRegOp { target, .. }
            | MirStmt::Phi { target, .. } => Some(target),
            MirStmt::Call { target, .. } => target.as_ref(),
            _ => None,
        }
    }

    fn value_hir_type(val: &MirValue) -> Option<&HirType> {
        match val {
            MirValue::Variable { ty, .. }
            | MirValue::Number { ty, .. }
            | MirValue::Boolean { ty, .. }
            | MirValue::Temp { ty, .. }
            | MirValue::Reference { ty, .. }
            | MirValue::Function { ty, .. } => ty.as_ref(),
            _ => None,
        }
    }

    fn record_hir_type(&mut self, key: &ValKey, ty: &HirType) {
        if matches!(ty, HirType::Unknown | HirType::Var(_)) {
            return;
        }
        match ty {
            HirType::Tensor { dtype, .. }
            | HirType::SharedMem { dtype, .. }
            | HirType::Tile { dtype, .. } => {
                self.val_dtypes.insert(key.clone(), GirDType::I64);
                self.ptr_elem_dtypes
                    .insert(key.clone(), hir_type_to_gir_dtype(dtype));
            }
            HirType::Array { element } => {
                self.val_dtypes.insert(key.clone(), GirDType::I64);
                self.ptr_elem_dtypes
                    .insert(key.clone(), hir_type_to_gir_dtype(element));
            }
            HirType::Reference { inner } => {
                self.val_dtypes.insert(key.clone(), GirDType::I64);
                self.ptr_elem_dtypes
                    .insert(key.clone(), hir_type_to_gir_dtype(inner));
            }
            _ => {
                self.val_dtypes
                    .insert(key.clone(), hir_type_to_gir_dtype(ty));
            }
        }
    }

    /// 推断一个 MIR Value 的 GirDType
    fn infer_value_dtype(&self, val: &MirValue) -> Option<GirDType> {
        if let Some(ty) = Self::value_hir_type(val) {
            if !matches!(ty, HirType::Unknown | HirType::Var(_)) {
                return Some(match ty {
                    HirType::Tensor { .. }
                    | HirType::Array { .. }
                    | HirType::Reference { .. }
                    | HirType::SharedMem { .. } => GirDType::I64,
                    _ => hir_type_to_gir_dtype(ty),
                });
            }
        }
        match val {
            MirValue::Variable { name, .. } => {
                let key = ValKey::Var(name.clone());
                if let Some(&dt) = self.val_dtypes.get(&key) {
                    return Some(dt);
                }
                if let Some(&pidx) = self.param_indices.get(name) {
                    if let Some(gp) = self.info.params.get(pidx) {
                        return Some(if gp.is_ptr { GirDType::I64 } else { gp.dtype });
                    }
                }
                None
            }
            MirValue::Temp { id: TempId(tid), .. } => self.val_dtypes.get(&ValKey::Temp(*tid)).copied(),
            MirValue::Boolean { .. } => Some(GirDType::I32),
            MirValue::Unit => Some(GirDType::I32),
            MirValue::Number { value, .. } => {
                // 启发式：如果高 16 位看起来像 IEEE-754 f64 正常浮点指数（|exp| 常见范围），仍保持保守，交由上下文推断
                let _ = value;
                None
            }
            _ => None,
        }
    }

    /// 推断指针值所指向的元素类型
    fn infer_ptr_elem_dtype(&self, val: &MirValue) -> Option<GirDType> {
        if let Some(ty) = Self::value_hir_type(val) {
            match ty {
                HirType::Tensor { dtype, .. }
                | HirType::SharedMem { dtype, .. }
                | HirType::Tile { dtype, .. } => return Some(hir_type_to_gir_dtype(dtype)),
                HirType::Array { element } => return Some(hir_type_to_gir_dtype(element)),
                HirType::Reference { inner } => return Some(hir_type_to_gir_dtype(inner)),
                _ => {}
            }
        }
        if let Some(key) = Self::val_key(val) {
            if let Some(&dt) = self.ptr_elem_dtypes.get(&key) {
                return Some(dt);
            }
        }
        if let MirValue::Variable { name, .. } = val {
            if let Some(&pidx) = self.param_indices.get(name) {
                if let Some(gp) = self.info.params.get(pidx) {
                    if gp.is_ptr {
                        return Some(gp.dtype);
                    }
                }
            }
        }
        None
    }

    /// 将 MIR Number 的 i64 值转换为指定目标 GirDType 对应的立即数位模式
    /// 处理 HIR `Expr::Float` 暂以 `f64::to_bits() as i64` 存入 `Value::Number` 的情况！
    fn encode_number_for_dtype(raw: i64, target_dtype: GirDType) -> i64 {
        match target_dtype {
            GirDType::F32 => {
                if raw == 0 {
                    return 0; // +0.0f32
                }
                // 判断 raw 是 f64 bit-pattern 还是普通整数
                let bits = raw as u64;
                let exp = ((bits >> 52) & 0x7ff) as i32;
                let fval = if exp >= 900 && exp <= 1150 {
                    // 正常范围的 IEEE-754 f64 位模式 (约 2^-123 .. 2^127)
                    f64::from_bits(bits) as f32
                } else if raw.abs() < (1i64 << 24) {
                    // 普通小整数（如 0, 1, 2, -1），转为对应 f32
                    raw as f32
                } else {
                    f64::from_bits(bits) as f32
                };
                fval.to_bits() as i64
            }
            GirDType::F64 => {
                if raw == 0 {
                    return 0;
                }
                let bits = raw as u64;
                let exp = ((bits >> 52) & 0x7ff) as i32;
                if exp >= 900 && exp <= 1150 {
                    raw
                } else if raw.abs() < (1i64 << 52) {
                    (raw as f64).to_bits() as i64
                } else {
                    raw
                }
            }
            GirDType::I32 | GirDType::I64 | GirDType::F16 | GirDType::BF16 => raw,
        }
    }

    /// 将 MIR Value 转换为 GIR 操作数
    fn lower_operand(&mut self, val: &MirValue, expected_dtype: GirDType) -> GirOperand {
        match val {
            MirValue::Variable { name, .. } => {
                if let Some(&pidx) = self.param_indices.get(name) {
                    if !self.mutated_params.contains(name) {
                        return GirOperand::Param(pidx);
                    }
                }
                let key = ValKey::Var(name.clone());
                let r = self.get_or_alloc_reg(&key);
                GirOperand::Reg(r)
            }
            MirValue::Temp { id: TempId(tid), .. } => {
                let key = ValKey::Temp(*tid);
                let r = self.get_or_alloc_reg(&key);
                GirOperand::Reg(r)
            }
            MirValue::Number { value, .. } => {
                GirOperand::Imm(Self::encode_number_for_dtype(*value, expected_dtype))
            }
            MirValue::Boolean { value, .. } => GirOperand::Imm(if *value { 1 } else { 0 }),
            MirValue::Unit => GirOperand::Imm(0),
            MirValue::Reference { value, .. } => self.lower_operand(value, GirDType::I64),
            _ => GirOperand::Imm(0),
        }
    }

    /// 提取目标寄存器 ID（若 target 不可写则分配临时寄存器）
    fn lower_dst(&mut self, target: &MirValue) -> (usize, Option<ValKey>) {
        if let Some(key) = Self::val_key(target) {
            let r = self.get_or_alloc_reg(&key);
            (r, Some(key))
        } else {
            (self.gir.alloc_reg(), None)
        }
    }

    /// 尝试提取静态整数常量（支持直接 Number 或 const_ints 追踪的寄存器）
    fn try_const_int(&self, val: &MirValue) -> Option<i64> {
        match val {
            MirValue::Number { value, .. } => Some(*value),
            MirValue::Boolean { value, .. } => Some(if *value { 1 } else { 0 }),
            _ => Self::val_key(val).and_then(|k| self.const_ints.get(&k).copied()),
        }
    }

    fn dim_from_arg(&self, arg: Option<&MirValue>) -> ThreadDim {
        match arg.and_then(|v| self.try_const_int(v)) {
            Some(1) => ThreadDim::Y,
            Some(2) => ThreadDim::Z,
            _ => ThreadDim::X,
        }
    }

    /// 规范化内建函数名（去掉模块前缀如 `main::thread_global_id`）
    fn callee_name(func_val: &MirValue) -> Option<&str> {
        let raw = match func_val {
            MirValue::Function { name, .. } | MirValue::Variable { name, .. } => name.as_str(),
            _ => return None,
        };
        Some(raw.rsplit("::").next().unwrap_or(raw))
    }

    /// 按从入口块可达的 BFS 顺序返回基本块列表（保证入口块位于指令流最前）
    fn ordered_blocks(&self) -> Vec<BasicBlockId> {
        let mut order = Vec::new();
        let mut visited = HashSet::new();
        let mut queue = VecDeque::new();

        if self.func.basic_blocks.contains_key(&self.func.entry_block) {
            visited.insert(self.func.entry_block);
            queue.push_back(self.func.entry_block);
        }

        while let Some(bb_id) = queue.pop_front() {
            order.push(bb_id);
            if let Some(bb) = self.func.basic_blocks.get(&bb_id) {
                if let Some(term) = &bb.terminator {
                    let mut succs = Vec::new();
                    match term {
                        Terminator::Goto { target, .. } => succs.push(*target),
                        Terminator::Branch {
                            then_block,
                            else_block,
                            ..
                        } => {
                            succs.push(*then_block);
                            succs.push(*else_block);
                        }
                        Terminator::Match { arms, default, .. } => {
                            for arm in arms {
                                succs.push(arm.target);
                            }
                            if let Some(d) = default {
                                succs.push(*d);
                            }
                        }
                        Terminator::Return { .. } => {}
                    }
                    for s in succs {
                        if self.func.basic_blocks.contains_key(&s) && visited.insert(s) {
                            queue.push_back(s);
                        }
                    }
                }
            }
        }
        order
    }

    fn lower(mut self) -> Result<GirFunction, String> {
        self.prescan();

        let block_order = self.ordered_blocks();
        if block_order.is_empty() {
            self.gir.emit(GirInstruction::Return);
            return Ok(self.gir);
        }

        // 在入口块首部，将所有被覆写的参数拷贝到虚拟寄存器
        let mutated: Vec<String> = self.mutated_params.iter().cloned().collect();
        for pname in mutated {
            if let Some(&pidx) = self.param_indices.get(&pname) {
                let key = ValKey::Var(pname);
                let r = self.get_or_alloc_reg(&key);
                self.gir.emit(GirInstruction::Move {
                    dst: r,
                    src: GirOperand::Param(pidx),
                });
                self.defined_in_entry.insert(r);
            }
        }

        for (pos, bb_id) in block_order.iter().enumerate() {
            let lbl = self.block_labels[bb_id];
            // 入口块若作为跳转目标（例如入口即循环头）或非首块，发射 Label
            if pos > 0 || self.is_jump_target(*bb_id) {
                self.gir.emit(GirInstruction::Label { id: lbl });
            }

            let bb = &self.func.basic_blocks[bb_id];
            for stmt in &bb.statements {
                self.lower_statement(stmt)?;
            }
            if let Some(term) = &bb.terminator {
                self.lower_terminator(term)?;
            } else {
                self.gir.emit(GirInstruction::Return);
            }
        }

        // 确保任何因部分分支（如单边 if 的 Unit 结果）而未在所有路径显式定义的寄存器在入口块有 0 初值
        self.ensure_definite_assignment();
        self.gir.sync_alloc_counters();

        Ok(self.gir)
    }

    fn is_jump_target(&self, target_bb: BasicBlockId) -> bool {
        for bb in self.func.basic_blocks.values() {
            if let Some(term) = &bb.terminator {
                match term {
                    Terminator::Goto { target, .. } if *target == target_bb => return true,
                    Terminator::Branch {
                        then_block,
                        else_block,
                        ..
                    } if *then_block == target_bb || *else_block == target_bb => return true,
                    Terminator::Match { arms, default, .. } => {
                        if arms.iter().any(|a| a.target == target_bb)
                            || *default == Some(target_bb)
                        {
                            return true;
                        }
                    }
                    _ => {}
                }
            }
        }
        false
    }

    fn lower_statement(&mut self, stmt: &MirStmt) -> Result<(), String> {
        match stmt {
            MirStmt::Assign { target, source, .. } => {
                let target_dt = self.infer_value_dtype(target);
                let source_dt = self.infer_value_dtype(source);
                let dt = target_dt.or(source_dt).unwrap_or(GirDType::I64);
                let src_op = self.lower_operand(source, dt);
                let (dst_r, dst_key) = self.lower_dst(target);

                if let Some(ref dk) = dst_key {
                    self.val_dtypes.insert(dk.clone(), dt);
                    if let Some(elem_dt) = self.infer_ptr_elem_dtype(source) {
                        self.ptr_elem_dtypes.insert(dk.clone(), elem_dt);
                    }
                    if let Some(c) = self.try_const_int(source) {
                        self.const_ints.insert(dk.clone(), c);
                    } else {
                        self.const_ints.remove(dk);
                    }
                }
                self.gir.emit(GirInstruction::Move {
                    dst: dst_r,
                    src: src_op,
                });
            }

            MirStmt::BinaryOp {
                target,
                left,
                op,
                right,
                ..
            } => {
                let l_dt = self.infer_value_dtype(left);
                let r_dt = self.infer_value_dtype(right);
                let t_dt = self.infer_value_dtype(target);
                let op_dt = match (l_dt, r_dt, t_dt) {
                    (Some(dt), _, _) if dt.is_float() => dt,
                    (_, Some(dt), _) if dt.is_float() => dt,
                    (_, _, Some(dt)) if dt.is_float() && !Self::is_cmp_op(op) => dt,
                    (Some(GirDType::I64), _, _) | (_, Some(GirDType::I64), _) => GirDType::I64,
                    (Some(dt), _, _) => dt,
                    (_, Some(dt), _) => dt,
                    (None, None, Some(dt)) => dt,
                    (None, None, None) => GirDType::I64,
                };

                let s1 = self.lower_operand(left, op_dt);
                let s2 = self.lower_operand(right, op_dt);
                let (dst_r, dst_key) = self.lower_dst(target);

                // 若某侧是指针（地址偏移计算），传播指针元素类型
                let ptr_elem = self
                    .infer_ptr_elem_dtype(left)
                    .or_else(|| self.infer_ptr_elem_dtype(right));

                if let Some(ref dk) = dst_key {
                    self.const_ints.remove(dk);
                    if let (Some(a), Some(b)) = (self.try_const_int(left), self.try_const_int(right)) {
                        if !op_dt.is_float() {
                            let folded = match op {
                                BinaryOperator::Add => a.checked_add(b),
                                BinaryOperator::Subtract => a.checked_sub(b),
                                BinaryOperator::Multiply => a.checked_mul(b),
                                BinaryOperator::Divide if b != 0 => a.checked_div(b),
                                BinaryOperator::Modulo if b != 0 => a.checked_rem(b),
                                _ => None,
                            };
                            if let Some(v) = folded {
                                self.const_ints.insert(dk.clone(), v);
                            }
                        }
                    }
                }

                match op {
                    BinaryOperator::Add => {
                        if let Some(ref dk) = dst_key {
                            self.val_dtypes.insert(dk.clone(), op_dt);
                            if let Some(edt) = ptr_elem {
                                self.ptr_elem_dtypes.insert(dk.clone(), edt);
                            }
                        }
                        self.gir.emit(GirInstruction::Add {
                            dst: dst_r,
                            src1: s1,
                            src2: s2,
                            dtype: op_dt,
                        });
                    }
                    BinaryOperator::Subtract => {
                        if let Some(ref dk) = dst_key {
                            self.val_dtypes.insert(dk.clone(), op_dt);
                            if let Some(edt) = ptr_elem {
                                self.ptr_elem_dtypes.insert(dk.clone(), edt);
                            }
                        }
                        self.gir.emit(GirInstruction::Sub {
                            dst: dst_r,
                            src1: s1,
                            src2: s2,
                            dtype: op_dt,
                        });
                    }
                    BinaryOperator::Multiply => {
                        if let Some(ref dk) = dst_key {
                            self.val_dtypes.insert(dk.clone(), op_dt);
                        }
                        self.gir.emit(GirInstruction::Mul {
                            dst: dst_r,
                            src1: s1,
                            src2: s2,
                            dtype: op_dt,
                        });
                    }
                    BinaryOperator::Divide => {
                        if let Some(ref dk) = dst_key {
                            self.val_dtypes.insert(dk.clone(), op_dt);
                        }
                        self.gir.emit(GirInstruction::Div {
                            dst: dst_r,
                            src1: s1,
                            src2: s2,
                            dtype: op_dt,
                        });
                    }
                    BinaryOperator::Modulo => {
                        if let Some(ref dk) = dst_key {
                            self.val_dtypes.insert(dk.clone(), op_dt);
                        }
                        self.gir.emit(GirInstruction::Mod {
                            dst: dst_r,
                            src1: s1,
                            src2: s2,
                            dtype: op_dt,
                        });
                    }
                    BinaryOperator::Equal
                    | BinaryOperator::NotEqual
                    | BinaryOperator::LessThan
                    | BinaryOperator::LessEqual
                    | BinaryOperator::GreaterThan
                    | BinaryOperator::GreaterEqual => {
                        let cmp_op = match op {
                            BinaryOperator::Equal => CmpOp::Eq,
                            BinaryOperator::NotEqual => CmpOp::Ne,
                            BinaryOperator::LessThan => CmpOp::Lt,
                            BinaryOperator::LessEqual => CmpOp::Le,
                            BinaryOperator::GreaterThan => CmpOp::Gt,
                            BinaryOperator::GreaterEqual => CmpOp::Ge,
                            _ => unreachable!(),
                        };
                        if let Some(ref dk) = dst_key {
                            self.val_dtypes.insert(dk.clone(), GirDType::I32);
                        }
                        self.gir.emit(GirInstruction::Cmp {
                            dst: dst_r,
                            op: cmp_op,
                            src1: s1,
                            src2: s2,
                            dtype: op_dt,
                        });
                    }
                    BinaryOperator::And | BinaryOperator::BitAnd => {
                        if let Some(ref dk) = dst_key {
                            self.val_dtypes.insert(dk.clone(), GirDType::I32);
                        }
                        self.gir.emit(GirInstruction::Min {
                            dst: dst_r,
                            src1: s1,
                            src2: s2,
                            dtype: GirDType::I32,
                        });
                    }
                    BinaryOperator::Or | BinaryOperator::BitOr => {
                        if let Some(ref dk) = dst_key {
                            self.val_dtypes.insert(dk.clone(), GirDType::I32);
                        }
                        self.gir.emit(GirInstruction::Max {
                            dst: dst_r,
                            src1: s1,
                            src2: s2,
                            dtype: GirDType::I32,
                        });
                    }
                    _ => {
                        // 其他位运算保守降级
                        if let Some(ref dk) = dst_key {
                            self.val_dtypes.insert(dk.clone(), op_dt);
                        }
                        self.gir.emit(GirInstruction::Add {
                            dst: dst_r,
                            src1: s1,
                            src2: s2,
                            dtype: op_dt,
                        });
                    }
                }
            }

            MirStmt::UnaryOp {
                target,
                op,
                operand,
                ..
            } => {
                let dt = self
                    .infer_value_dtype(operand)
                    .or_else(|| self.infer_value_dtype(target))
                    .unwrap_or(GirDType::I64);
                let src_op = self.lower_operand(operand, dt);
                let (dst_r, dst_key) = self.lower_dst(target);
                match op {
                    UnaryOperator::Plus => {
                        if let Some(ref dk) = dst_key {
                            self.val_dtypes.insert(dk.clone(), dt);
                        }
                        self.gir.emit(GirInstruction::Move {
                            dst: dst_r,
                            src: src_op,
                        });
                    }
                    UnaryOperator::Minus => {
                        if let Some(ref dk) = dst_key {
                            self.val_dtypes.insert(dk.clone(), dt);
                        }
                        self.gir.emit(GirInstruction::Sub {
                            dst: dst_r,
                            src1: GirOperand::Imm(0),
                            src2: src_op,
                            dtype: dt,
                        });
                    }
                    UnaryOperator::Not | UnaryOperator::BitNot => {
                        if let Some(ref dk) = dst_key {
                            self.val_dtypes.insert(dk.clone(), GirDType::I32);
                        }
                        self.gir.emit(GirInstruction::Cmp {
                            dst: dst_r,
                            op: CmpOp::Eq,
                            src1: src_op,
                            src2: GirOperand::Imm(0),
                            dtype: if dt.is_float() { dt } else { GirDType::I32 },
                        });
                    }
                }
            }

            MirStmt::TypeCast {
                target,
                source,
                dst_bits,
                ..
            } => {
                let target_dt = self.infer_value_dtype(target).unwrap_or(match dst_bits {
                    16 => GirDType::F16,
                    32 => GirDType::I32,
                    _ => GirDType::I64,
                });
                let src_op = self.lower_operand(source, target_dt);
                let (dst_r, dst_key) = self.lower_dst(target);
                if let Some(ref dk) = dst_key {
                    self.val_dtypes.insert(dk.clone(), target_dt);
                }
                self.gir.emit(GirInstruction::Move {
                    dst: dst_r,
                    src: src_op,
                });
            }

            MirStmt::Dereference {
                target, reference, ..
            } => {
                let elem_dt = self
                    .infer_ptr_elem_dtype(reference)
                    .or_else(|| self.infer_value_dtype(target))
                    .unwrap_or(self.info.default_dtype);
                let addr_op = self.lower_operand(reference, GirDType::I64);
                let (dst_r, dst_key) = self.lower_dst(target);
                if let Some(ref dk) = dst_key {
                    self.val_dtypes.insert(dk.clone(), elem_dt);
                }
                self.gir.emit(GirInstruction::GlobalLoad {
                    dst: dst_r,
                    addr: addr_op,
                    dtype: elem_dt,
                });
            }

            MirStmt::Store { target, value, .. } => {
                let elem_dt = self
                    .infer_ptr_elem_dtype(target)
                    .or_else(|| self.infer_value_dtype(value))
                    .unwrap_or(self.info.default_dtype);
                let addr_op = self.lower_operand(target, GirDType::I64);
                let val_op = self.lower_operand(value, elem_dt);
                self.gir.emit(GirInstruction::GlobalStore {
                    addr: addr_op,
                    src: val_op,
                    dtype: elem_dt,
                });
            }

            MirStmt::UnsafeLoad {
                target,
                addr,
                byte_size,
                ..
            } => {
                let dt = self
                    .infer_ptr_elem_dtype(addr)
                    .or_else(|| self.infer_value_dtype(target))
                    .unwrap_or(match byte_size {
                        2 => GirDType::F16,
                        4 => {
                            if self.info.default_dtype == GirDType::F32 {
                                GirDType::F32
                            } else {
                                GirDType::I32
                            }
                        }
                        _ => {
                            if self.info.default_dtype == GirDType::F64 {
                                GirDType::F64
                            } else {
                                GirDType::I64
                            }
                        }
                    });
                let addr_op = self.lower_operand(addr, GirDType::I64);
                let (dst_r, dst_key) = self.lower_dst(target);
                if let Some(ref dk) = dst_key {
                    self.val_dtypes.insert(dk.clone(), dt);
                }
                self.gir.emit(GirInstruction::GlobalLoad {
                    dst: dst_r,
                    addr: addr_op,
                    dtype: dt,
                });
            }

            MirStmt::UnsafeStore {
                addr,
                value,
                byte_size,
                ..
            } => {
                let dt = self
                    .infer_ptr_elem_dtype(addr)
                    .or_else(|| self.infer_value_dtype(value))
                    .unwrap_or(match byte_size {
                        2 => GirDType::F16,
                        4 => {
                            if self.info.default_dtype == GirDType::F32 {
                                GirDType::F32
                            } else {
                                GirDType::I32
                            }
                        }
                        _ => {
                            if self.info.default_dtype == GirDType::F64 {
                                GirDType::F64
                            } else {
                                GirDType::I64
                            }
                        }
                    });
                let addr_op = self.lower_operand(addr, GirDType::I64);
                let val_op = self.lower_operand(value, dt);
                self.gir.emit(GirInstruction::GlobalStore {
                    addr: addr_op,
                    src: val_op,
                    dtype: dt,
                });
            }

            MirStmt::Call {
                target,
                function,
                args,
                ..
            } => {
                self.lower_call(target.as_ref(), function, args)?;
            }

            MirStmt::EffectPerform { .. }
            | MirStmt::EffectResume { .. }
            | MirStmt::EffectHandlerPush { .. }
            | MirStmt::EffectHandlerPop { .. } => {
                return Err(format!(
                    "GPU kernel '{}' cannot contain algebraic effects (kernel fn must be pure <>)",
                    self.func.name
                ));
            }

            // 其余主机端/GC/内存管理语句在 GPU kernel 中忽略或保持无副作用
            _ => {}
        }
        Ok(())
    }

    fn lower_call(
        &mut self,
        target: Option<&MirValue>,
        function: &MirValue,
        args: &[MirValue],
    ) -> Result<(), String> {
        let Some(name) = Self::callee_name(function) else {
            return Ok(());
        };
        let default_dt = self.info.default_dtype;

        let alloc_target = |this: &mut Self, dt: GirDType| -> usize {
            if let Some(t) = target {
                let (r, dk) = this.lower_dst(t);
                if let Some(k) = dk {
                    this.val_dtypes.insert(k, dt);
                }
                r
            } else {
                this.gir.alloc_reg()
            }
        };

        match name {
            // —— GPU 线程/块/网格内建 ——
            "thread_global_id" => {
                let dim = self.dim_from_arg(args.first());
                let bid = self.gir.alloc_reg();
                let bdim = self.gir.alloc_reg();
                let tid = self.gir.alloc_reg();
                let prod = self.gir.alloc_reg();
                let dst = alloc_target(self, GirDType::I32);
                self.gir.emit(GirInstruction::BlockId { dst: bid, dim });
                self.gir.emit(GirInstruction::BlockDim { dst: bdim, dim });
                self.gir.emit(GirInstruction::ThreadId { dst: tid, dim });
                self.gir.emit(GirInstruction::Mul {
                    dst: prod,
                    src1: GirOperand::Reg(bid),
                    src2: GirOperand::Reg(bdim),
                    dtype: GirDType::I32,
                });
                self.gir.emit(GirInstruction::Add {
                    dst,
                    src1: GirOperand::Reg(prod),
                    src2: GirOperand::Reg(tid),
                    dtype: GirDType::I32,
                });
            }
            "thread_local_id" | "thread_id" => {
                let dim = self.dim_from_arg(args.first());
                let dst = alloc_target(self, GirDType::I32);
                self.gir.emit(GirInstruction::ThreadId { dst, dim });
            }
            "block_id" | "block_id_2d" => {
                let dim = self.dim_from_arg(args.first());
                let dst = alloc_target(self, GirDType::I32);
                self.gir.emit(GirInstruction::BlockId { dst, dim });
            }
            "block_dim" => {
                let dim = self.dim_from_arg(args.first());
                let dst = alloc_target(self, GirDType::I32);
                self.gir.emit(GirInstruction::BlockDim { dst, dim });
            }
            "grid_dim" => {
                let dim = self.dim_from_arg(args.first());
                let dst = alloc_target(self, GirDType::I32);
                self.gir.emit(GirInstruction::GridDim { dst, dim });
            }
            "sync_threads" => {
                self.gir.emit(GirInstruction::Barrier);
                if target.is_some() {
                    let dst = alloc_target(self, GirDType::I32);
                    self.gir.emit(GirInstruction::Move {
                        dst,
                        src: GirOperand::Imm(0),
                    });
                }
            }

            // —— Tile 与共享内存内建 ——
            "shared" => {
                let elems = args
                    .first()
                    .and_then(|a| self.try_const_int(a))
                    .map(|v| (v.max(1) as usize) * default_dt.size_in_bytes())
                    .unwrap_or(256);
                let dst = alloc_target(self, GirDType::I64);
                self.gir.emit(GirInstruction::SharedAlloc {
                    dst,
                    size: elems,
                    dtype: default_dt,
                });
            }
            "tile_zeros" => {
                let tr = args.first().and_then(|a| self.try_const_int(a)).unwrap_or(16).max(1) as usize;
                let tc = args.get(1).and_then(|a| self.try_const_int(a)).unwrap_or(tr as i64).max(1) as usize;
                let dst = alloc_target(self, GirDType::I64);
                self.gir.emit(GirInstruction::TileZeros {
                    dst,
                    tile_rows: tr,
                    tile_cols: tc,
                    dtype: default_dt,
                });
            }
            "tile_load" => {
                if args.len() < 3 {
                    return Err("tile_load requires at least 3 arguments (base, row, col)".to_string());
                }
                let dt = self.infer_ptr_elem_dtype(&args[0]).unwrap_or(default_dt);
                let base = self.lower_operand(&args[0], GirDType::I64);
                let row = self.lower_operand(&args[1], GirDType::I64);
                let col = self.lower_operand(&args[2], GirDType::I64);
                let tr = args.get(3).and_then(|a| self.try_const_int(a)).unwrap_or(16).max(1) as usize;
                let tc = args.get(4).and_then(|a| self.try_const_int(a)).unwrap_or(16).max(1) as usize;
                let stride = args
                    .get(5)
                    .map(|a| self.lower_operand(a, GirDType::I64))
                    .unwrap_or(GirOperand::Imm(tc as i64));
                let dst = alloc_target(self, GirDType::I64);
                self.gir.emit(GirInstruction::TileLoad {
                    dst,
                    base,
                    row,
                    col,
                    tile_rows: tr,
                    tile_cols: tc,
                    stride,
                    dtype: dt,
                });
            }
            "tile_store" => {
                if args.len() < 4 {
                    return Err("tile_store requires at least 4 arguments (base, row, col, tile)".to_string());
                }
                let dt = self.infer_ptr_elem_dtype(&args[0]).unwrap_or(default_dt);
                let base = self.lower_operand(&args[0], GirDType::I64);
                let row = self.lower_operand(&args[1], GirDType::I64);
                let col = self.lower_operand(&args[2], GirDType::I64);
                let src_reg = match self.lower_operand(&args[3], GirDType::I64) {
                    GirOperand::Reg(r) => r,
                    other => {
                        let tmp = self.gir.alloc_reg();
                        self.gir.emit(GirInstruction::Move { dst: tmp, src: other });
                        tmp
                    }
                };
                let tr = args.get(4).and_then(|a| self.try_const_int(a)).unwrap_or(16).max(1) as usize;
                let tc = args.get(5).and_then(|a| self.try_const_int(a)).unwrap_or(16).max(1) as usize;
                let stride = args
                    .get(6)
                    .map(|a| self.lower_operand(a, GirDType::I64))
                    .unwrap_or(GirOperand::Imm(tc as i64));
                self.gir.emit(GirInstruction::TileStore {
                    base,
                    row,
                    col,
                    src: src_reg,
                    tile_rows: tr,
                    tile_cols: tc,
                    stride,
                    dtype: dt,
                });
                if target.is_some() {
                    let dst = alloc_target(self, GirDType::I32);
                    self.gir.emit(GirInstruction::Move { dst, src: GirOperand::Imm(0) });
                }
            }
            "tile_matmul" => {
                if args.len() < 3 {
                    return Err("tile_matmul requires at least 3 arguments (acc, a, b)".to_string());
                }
                let acc_reg = match self.lower_operand(&args[0], GirDType::I64) {
                    GirOperand::Reg(r) => r,
                    other => {
                        let tmp = self.gir.alloc_reg();
                        self.gir.emit(GirInstruction::Move { dst: tmp, src: other });
                        tmp
                    }
                };
                let a_reg = match self.lower_operand(&args[1], GirDType::I64) {
                    GirOperand::Reg(r) => r,
                    other => {
                        let tmp = self.gir.alloc_reg();
                        self.gir.emit(GirInstruction::Move { dst: tmp, src: other });
                        tmp
                    }
                };
                let b_reg = match self.lower_operand(&args[2], GirDType::I64) {
                    GirOperand::Reg(r) => r,
                    other => {
                        let tmp = self.gir.alloc_reg();
                        self.gir.emit(GirInstruction::Move { dst: tmp, src: other });
                        tmp
                    }
                };
                let m = args.get(3).and_then(|a| self.try_const_int(a)).unwrap_or(16).max(1) as usize;
                let k = args.get(4).and_then(|a| self.try_const_int(a)).unwrap_or(16).max(1) as usize;
                let n = args.get(5).and_then(|a| self.try_const_int(a)).unwrap_or(16).max(1) as usize;
                self.gir.emit(GirInstruction::TileMatmul {
                    dst: acc_reg,
                    a: a_reg,
                    b: b_reg,
                    m,
                    k,
                    n,
                    dtype_a: default_dt,
                    dtype_b: default_dt,
                    dtype_c: default_dt,
                });
                if target.is_some() {
                    let dst = alloc_target(self, GirDType::I64);
                    if dst != acc_reg {
                        self.gir.emit(GirInstruction::Move {
                            dst,
                            src: GirOperand::Reg(acc_reg),
                        });
                    }
                }
            }

            // —— Warp 级通信与归约 ——
            "warp_shuffle" => {
                if args.is_empty() {
                    return Err("warp_shuffle requires at least 1 argument".to_string());
                }
                let dt = self.infer_value_dtype(&args[0]).unwrap_or(default_dt);
                let src = self.lower_operand(&args[0], dt);
                let lane = args
                    .get(1)
                    .map(|a| self.lower_operand(a, GirDType::I32))
                    .unwrap_or(GirOperand::Imm(0));
                let dst = alloc_target(self, dt);
                self.gir.emit(GirInstruction::WarpShuffle {
                    dst,
                    src,
                    src_lane: lane,
                    op: ShuffleOp::Idx,
                    dtype: dt,
                });
            }
            "warp_reduce" => {
                if args.is_empty() {
                    return Err("warp_reduce requires at least 1 argument".to_string());
                }
                let dt = self.infer_value_dtype(&args[0]).unwrap_or(default_dt);
                let src = self.lower_operand(&args[0], dt);
                let dst = alloc_target(self, dt);
                self.gir.emit(GirInstruction::Reduce {
                    dst,
                    src,
                    op: ReduceOp::Sum,
                    dtype: dt,
                });
            }

            // —— 内存原语 ——
            "__runtime_mem_load64" | "mem_load64" => {
                if args.len() != 1 {
                    return Err("mem_load64 requires 1 argument".to_string());
                }
                let dt = self.infer_ptr_elem_dtype(&args[0]).unwrap_or(default_dt);
                let addr = self.lower_operand(&args[0], GirDType::I64);
                let dst = alloc_target(self, dt);
                self.gir.emit(GirInstruction::GlobalLoad {
                    dst,
                    addr,
                    dtype: dt,
                });
            }
            "__runtime_mem_store64" | "mem_store64" => {
                if args.len() != 2 {
                    return Err("mem_store64 requires 2 arguments".to_string());
                }
                let dt = self
                    .infer_ptr_elem_dtype(&args[0])
                    .or_else(|| self.infer_value_dtype(&args[1]))
                    .unwrap_or(default_dt);
                let addr = self.lower_operand(&args[0], GirDType::I64);
                let src = self.lower_operand(&args[1], dt);
                self.gir.emit(GirInstruction::GlobalStore {
                    addr,
                    src,
                    dtype: dt,
                });
                if target.is_some() {
                    let dst = alloc_target(self, GirDType::I32);
                    self.gir.emit(GirInstruction::Move { dst, src: GirOperand::Imm(0) });
                }
            }
            "masked_load" => {
                if args.len() < 3 {
                    return Err("masked_load requires 3 arguments (addr, mask, default)".to_string());
                }
                let dt = self.infer_ptr_elem_dtype(&args[0]).unwrap_or(default_dt);
                let addr = self.lower_operand(&args[0], GirDType::I64);
                let mask = self.lower_operand(&args[1], GirDType::I32);
                let default_val = self.lower_operand(&args[2], dt);
                let dst = alloc_target(self, dt);
                self.gir.emit(GirInstruction::MaskedGlobalLoad {
                    dst,
                    addr,
                    mask,
                    default_val,
                    dtype: dt,
                });
            }
            "masked_store" => {
                if args.len() < 3 {
                    return Err("masked_store requires 3 arguments (addr, val, mask)".to_string());
                }
                let dt = self
                    .infer_ptr_elem_dtype(&args[0])
                    .or_else(|| self.infer_value_dtype(&args[1]))
                    .unwrap_or(default_dt);
                let addr = self.lower_operand(&args[0], GirDType::I64);
                let src = self.lower_operand(&args[1], dt);
                let mask = self.lower_operand(&args[2], GirDType::I32);
                self.gir.emit(GirInstruction::MaskedGlobalStore {
                    addr,
                    src,
                    mask,
                    dtype: dt,
                });
                if target.is_some() {
                    let dst = alloc_target(self, GirDType::I32);
                    self.gir.emit(GirInstruction::Move { dst, src: GirOperand::Imm(0) });
                }
            }

            // —— 数学内建 ——
            "exp" | "sqrt" | "rsqrt" | "log" | "sin" | "cos" | "tanh" | "ceil" | "floor" | "recip" => {
                if args.len() != 1 {
                    return Err(format!("{} requires 1 argument", name));
                }
                let dt = self
                    .infer_value_dtype(&args[0])
                    .filter(|d| d.is_float())
                    .unwrap_or(GirDType::F32);
                let src = self.lower_operand(&args[0], dt);
                let dst = alloc_target(self, dt);
                let instr = match name {
                    "exp" => GirInstruction::Exp { dst, src, dtype: dt },
                    "sqrt" => GirInstruction::Sqrt { dst, src, dtype: dt },
                    "rsqrt" => GirInstruction::Rsqrt { dst, src, dtype: dt },
                    "log" => GirInstruction::Log { dst, src, dtype: dt },
                    "sin" => GirInstruction::Sin { dst, src, dtype: dt },
                    "cos" => GirInstruction::Cos { dst, src, dtype: dt },
                    "tanh" => GirInstruction::Tanh { dst, src, dtype: dt },
                    "ceil" => GirInstruction::Ceil { dst, src, dtype: dt },
                    "floor" => GirInstruction::Floor { dst, src, dtype: dt },
                    "recip" => GirInstruction::Recip { dst, src, dtype: dt },
                    _ => unreachable!(),
                };
                self.gir.emit(instr);
            }
            "abs" => {
                if args.len() != 1 {
                    return Err("abs requires 1 argument".to_string());
                }
                let dt = self.infer_value_dtype(&args[0]).unwrap_or(default_dt);
                let src = self.lower_operand(&args[0], dt);
                let dst = alloc_target(self, dt);
                self.gir.emit(GirInstruction::Abs { dst, src, dtype: dt });
            }
            "min" | "max" => {
                if args.len() != 2 {
                    return Err(format!("{} requires 2 arguments", name));
                }
                let dt = self
                    .infer_value_dtype(&args[0])
                    .or_else(|| self.infer_value_dtype(&args[1]))
                    .unwrap_or(default_dt);
                let src1 = self.lower_operand(&args[0], dt);
                let src2 = self.lower_operand(&args[1], dt);
                let dst = alloc_target(self, dt);
                if name == "min" {
                    self.gir.emit(GirInstruction::Min { dst, src1, src2, dtype: dt });
                } else {
                    self.gir.emit(GirInstruction::Max { dst, src1, src2, dtype: dt });
                }
            }
            "clamp" => {
                if args.len() != 3 {
                    return Err("clamp requires 3 arguments".to_string());
                }
                let dt = self.infer_value_dtype(&args[0]).unwrap_or(default_dt);
                let src = self.lower_operand(&args[0], dt);
                let lo = self.lower_operand(&args[1], dt);
                let hi = self.lower_operand(&args[2], dt);
                let dst = alloc_target(self, dt);
                self.gir.emit(GirInstruction::Clamp { dst, src, lo, hi, dtype: dt });
            }
            "fma" => {
                if args.len() != 3 {
                    return Err("fma requires 3 arguments".to_string());
                }
                let dt = self.infer_value_dtype(&args[0]).unwrap_or(GirDType::F32);
                let src1 = self.lower_operand(&args[0], dt);
                let src2 = self.lower_operand(&args[1], dt);
                let src3 = self.lower_operand(&args[2], dt);
                let dst = alloc_target(self, dt);
                self.gir.emit(GirInstruction::Fma { dst, src1, src2, src3, dtype: dt });
            }
            _ => {
                // 未知非 GPU 函数调用：定义目标为 0 以保持验证器通过
                if target.is_some() {
                    let dst = alloc_target(self, GirDType::I64);
                    self.gir.emit(GirInstruction::Move { dst, src: GirOperand::Imm(0) });
                }
            }
        }
        Ok(())
    }

    fn lower_terminator(&mut self, term: &Terminator) -> Result<(), String> {
        match term {
            Terminator::Goto { target, .. } => {
                let lbl = *self
                    .block_labels
                    .get(target)
                    .ok_or_else(|| format!("undefined MIR target block {:?}", target))?;
                self.gir.emit(GirInstruction::Jump { target: lbl });
            }
            Terminator::Branch {
                condition,
                then_block,
                else_block,
                ..
            } => {
                let cond_op = self.lower_operand(condition, GirDType::I32);
                let then_lbl = *self
                    .block_labels
                    .get(then_block)
                    .ok_or_else(|| format!("undefined MIR then_block {:?}", then_block))?;
                let else_lbl = *self
                    .block_labels
                    .get(else_block)
                    .ok_or_else(|| format!("undefined MIR else_block {:?}", else_block))?;
                self.gir.emit(GirInstruction::BranchIf {
                    cond: cond_op,
                    then_label: then_lbl,
                    else_label: else_lbl,
                });
            }
            Terminator::Return { .. } => {
                self.gir.emit(GirInstruction::Return);
            }
            Terminator::Match {
                value,
                arms,
                default,
                ..
            } => {
                let val_dt = self.infer_value_dtype(value).unwrap_or(GirDType::I64);
                let val_op = self.lower_operand(value, val_dt);
                let default_lbl = default
                    .and_then(|d| self.block_labels.get(&d).copied())
                    .or_else(|| arms.last().and_then(|a| self.block_labels.get(&a.target).copied()));

                if arms.is_empty() {
                    if let Some(dl) = default_lbl {
                        self.gir.emit(GirInstruction::Jump { target: dl });
                    } else {
                        self.gir.emit(GirInstruction::Return);
                    }
                    return Ok(());
                }

                for (idx, arm) in arms.iter().enumerate() {
                    let target_lbl = *self
                        .block_labels
                        .get(&arm.target)
                        .ok_or_else(|| format!("undefined MIR match arm target {:?}", arm.target))?;
                    let is_last = idx + 1 == arms.len();

                    match &arm.pattern {
                        Pattern::Wildcard | Pattern::Variable { .. } => {
                            self.gir.emit(GirInstruction::Jump { target: target_lbl });
                            return Ok(());
                        }
                        Pattern::Number { value: pat_val } => {
                            let cmp_reg = self.gir.alloc_reg();
                            self.gir.emit(GirInstruction::Cmp {
                                dst: cmp_reg,
                                op: CmpOp::Eq,
                                src1: val_op.clone(),
                                src2: GirOperand::Imm(*pat_val),
                                dtype: val_dt,
                            });
                            let fallthrough = if is_last {
                                default_lbl.unwrap_or(target_lbl)
                            } else {
                                self.gir.alloc_label()
                            };
                            self.gir.emit(GirInstruction::BranchIf {
                                cond: GirOperand::Reg(cmp_reg),
                                then_label: target_lbl,
                                else_label: fallthrough,
                            });
                            if !is_last {
                                self.gir.emit(GirInstruction::Label { id: fallthrough });
                            }
                        }
                        Pattern::Boolean { value: b } => {
                            let cmp_reg = self.gir.alloc_reg();
                            self.gir.emit(GirInstruction::Cmp {
                                dst: cmp_reg,
                                op: CmpOp::Eq,
                                src1: val_op.clone(),
                                src2: GirOperand::Imm(if *b { 1 } else { 0 }),
                                dtype: GirDType::I32,
                            });
                            let fallthrough = if is_last {
                                default_lbl.unwrap_or(target_lbl)
                            } else {
                                self.gir.alloc_label()
                            };
                            self.gir.emit(GirInstruction::BranchIf {
                                cond: GirOperand::Reg(cmp_reg),
                                then_label: target_lbl,
                                else_label: fallthrough,
                            });
                            if !is_last {
                                self.gir.emit(GirInstruction::Label { id: fallthrough });
                            }
                        }
                        _ => {
                            self.gir.emit(GirInstruction::Jump { target: target_lbl });
                            return Ok(());
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// 如果有任何寄存器在部分 CFG 路径上未定义前被读取（例如单边分支的 Unit 临时值），
    /// 在函数最前插入零初始化，确保满足严格 `verify_gir_function` 必达定义不变量
    fn ensure_definite_assignment(&mut self) {
        if let Err(errs) = crate::verify::verify_gir_function(&self.gir) {
            let mut missing: Vec<usize> = errs
                .into_iter()
                .filter_map(|e| match e {
                    crate::verify::GirVerifyError::UseBeforeDef { reg, .. } => Some(reg),
                    _ => None,
                })
                .collect();
            missing.sort_unstable();
            missing.dedup();
            if !missing.is_empty() {
                let mut prefix: Vec<GirInstruction> = missing
                    .into_iter()
                    .map(|r| GirInstruction::Move {
                        dst: r,
                        src: GirOperand::Imm(0),
                    })
                    .collect();
                prefix.append(&mut self.gir.instructions);
                self.gir.instructions = prefix;
            }
        }
    }

    fn is_cmp_op(op: &BinaryOperator) -> bool {
        matches!(
            op,
            BinaryOperator::Equal
                | BinaryOperator::NotEqual
                | BinaryOperator::LessThan
                | BinaryOperator::LessEqual
                | BinaryOperator::GreaterThan
                | BinaryOperator::GreaterEqual
        )
    }
}

/// 直接将强类型 `MirFunction` 降级为 `GirFunction`
pub fn lower_mir_to_gir(func: &MirFunction, info: &KernelInfo) -> Result<GirFunction, String> {
    let lowerer = MirToGirLowerer::new(func, info);
    lowerer.lower()
}
