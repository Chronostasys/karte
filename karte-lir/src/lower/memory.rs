//! LIR降低过程的内存和寄存器管理
//!
//! 本模块包含栈分配、寄存器分配、结构体布局管理等功能。

use super::helpers::{
    collect_function_names_from_statement, collect_function_names_from_value, value_to_key,
};
use super::types::LirLoweringContext;
use crate::{AllocationType, Instruction, Operand, Register, StructField, StructLayout};
use karte_mir::{MirFunction, Statement, TempId, Terminator, Value};
use std::collections::HashSet;

impl LirLoweringContext {
    pub(super) fn set_struct_layout_for_value(&mut self, value: &Value, layout: StructLayout) {
        self.struct_value_layouts
            .insert(value_to_key(value), layout);
    }

    /// 清理某个值的结构体布局记录
    pub(super) fn clear_struct_layout_for_value(&mut self, value: &Value) {
        self.struct_value_layouts.remove(&value_to_key(value));
    }

    /// 如果源值携带结构体布局，则将其传播到目标值
    pub(super) fn propagate_struct_layout(&mut self, target: &Value, source: &Value) {
        if let Some(layout) = self.get_struct_layout_for_value(source) {
            self.set_struct_layout_for_value(target, layout);
        } else {
            self.clear_struct_layout_for_value(target);
        }
    }

    /// 获取某个值对应的结构体布局（如有）
    pub(super) fn get_struct_layout_for_value(&self, value: &Value) -> Option<StructLayout> {
        match value {
            Value::Struct { name, .. } => self.global_struct_types.get(name).cloned(),
            Value::Temp { id, .. } => {
                // 🔧 修复：通过 temp_struct_names 查找 temp 对应的 struct 类型
                if let Some(struct_name) = self.temp_struct_names.get(&id.0) {
                    self.global_struct_types.get(struct_name).cloned()
                } else {
                    self.struct_value_layouts.get(&value_to_key(value)).cloned()
                }
            }
            Value::Variable { .. } => {
                self.struct_value_layouts.get(&value_to_key(value)).cloned()
            }
            _ => None,
        }
    }

    pub(super) fn allocate_stack_slot_for_value(&mut self, value: &Value) -> Register {
        self.allocate_stack_slot_for_value_with_instruction(value, true)
    }

    /// 为值分配栈槽，可以选择是否生成alloc指令
    /// 🔧 递归堆深拷贝 struct
    /// 当外层 struct 或 enum(Tagged Union) 是 Heap 分配时，内层 struct 字段也需要堆分配。
    /// 递归处理任意深度的嵌套 struct 字段（如 `ScatterResult -> Ray -> Vec3`），确保所有层级都在堆上。
    fn heap_deep_copy_struct(
        &mut self,
        field_value: &Value,
        field_value_op: &Operand,
    ) -> Option<Operand> {
        let inner_layout = self.get_struct_layout_for_value(field_value)?;
        let src_addr = match field_value_op {
            Operand::Register { id } => *id,
            _ => return None,
        };
        let heap_copy = self.heap_deep_copy_struct_by_layout(&inner_layout, src_addr, 0);
        Some(Operand::Register { id: heap_copy })
    }

    /// 按 `StructLayout` 递归执行堆深拷贝（带最大深度保护防止循环类型无限展开）
    fn heap_deep_copy_struct_by_layout(
        &mut self,
        layout: &StructLayout,
        src_addr: Register,
        depth: usize,
    ) -> Register {
        let heap_copy = self.current_function_mut().new_register();
        self.add_instruction(Instruction::Alloc {
            dst: heap_copy,
            size: layout.total_size,
            alignment: layout.alignment,
            allocation_type: AllocationType::Heap,
            span: karte_diagnostics::Span::dummy(),
        });

        for field in &layout.fields {
            let field_temp = self.current_function_mut().new_register();
            self.add_instruction(Instruction::Load64 {
                dst: field_temp,
                addr: src_addr,
                offset: field.offset as i64,
                span: karte_diagnostics::Span::dummy(),
            });

            let final_value = if depth < 16 {
                if let Some(nested_name) = field.struct_type_name.as_deref() {
                    if let Some(nested_layout) = self.global_struct_types.get(nested_name).cloned()
                    {
                        let nested_heap =
                            self.heap_deep_copy_struct_by_layout(&nested_layout, field_temp, depth + 1);
                        Operand::Register { id: nested_heap }
                    } else {
                        Operand::Register { id: field_temp }
                    }
                } else {
                    Operand::Register { id: field_temp }
                }
            } else {
                Operand::Register { id: field_temp }
            };

            self.add_instruction(Instruction::Store64 {
                addr: heap_copy,
                offset: field.offset as i64,
                src: final_value,
                span: karte_diagnostics::Span::dummy(),
            });
        }

        heap_copy
    }

    pub(super) fn allocate_stack_slot_for_value_with_instruction(
        &mut self,
        value: &Value,
        generate_alloc: bool,
    ) -> Register {
        let key = value_to_key(value);

        // 🔧 关键修复：检查是否已经为这个值分配了栈槽
        // 如果已经分配，重用现有的栈槽，确保同一个值在整个函数中使用相同的地址
        if let Some(&existing_addr) = self.stack_allocations.get(&key) {
            return existing_addr;
        }

        // 为新值分配栈空间
        let address_register = self.current_function_mut().new_register();

        // 根据值类型确定需要的空间大小
        let size = match value {
            Value::Boolean { .. } => 16, // Tagged Union需要16字节（tag + data）
            Value::Constructor { args, .. }
            | Value::QualifiedConstructor { args, .. } => {
                // tag(8字节) + 每个参数8字节
                8 + args.len() * 8
            }
            _ => 8, // 其他值8字节
        };

        // 只有在需要时才生成alloc指令
        if generate_alloc {
            // 在栈上分配空间来存储这个值
            self.add_instruction(Instruction::Alloc {
                dst: address_register,
                size: size as usize,
                alignment: 8,
                allocation_type: AllocationType::Stack,
                span: karte_diagnostics::Span::dummy(),
            });
        }

        // 记录分配的栈地址，供后续使用
        self.stack_allocations.insert(key, address_register);
        address_register
    }

    /// Stack-First策略的Store操作
    /// 将值存储到已分配的栈位置
    pub fn store_value_to_stack(&mut self, value: &Value, src_operand: Operand) {
        let value_key = value_to_key(value);

        // 🔧 常量追踪：记录存储到栈的立即数，或清除非常量记录
        match &src_operand {
            Operand::Immediate { value: const_val } => {
                self.known_constants.insert(value_key.clone(), *const_val);
            }
            _ => {
                self.known_constants.remove(&value_key);
            }
        }

        // 确保值已经有栈空间分配
        let stack_addr = if let Some(&existing_addr) = self.stack_allocations.get(&value_key) {
            log::debug!(
                "💾 store_value_to_stack: value={:?}, existing_addr={:?}, src={:?}",
                value,
                existing_addr,
                src_operand
            );
            existing_addr
        } else {
            // 如果没有分配，现在分配
            let addr = self.allocate_stack_slot_for_value(value);
            self.stack_allocations.insert(value_key.clone(), addr);
            log::debug!(
                "💾 store_value_to_stack: value={:?}, NEW_addr={:?}, src={:?}",
                value,
                addr,
                src_operand
            );
            addr
        };

        // 存储值到栈上
        log::debug!(
            "💾 Store64: stack_addr={:?}, src={:?}",
            stack_addr,
            src_operand
        );
        self.add_instruction(Instruction::Store64 {
            addr: stack_addr,
            offset: 0,
            src: src_operand,
            span: karte_diagnostics::Span::dummy(),
        });
    }

    pub(super) fn allocate_register_for_value(&mut self, value: &Value) -> Register {
        // 检查是否是函数参数 - 函数参数仍然使用寄存器传递
        if let Value::Variable { name, .. } = value {
            if let Some(param_index) = self.current_function_params.iter().position(|p| p == name) {
                // 函数参数使用固定的寄存器：r1, r2, r3, r4（跳过r0作为特殊用途）
                return Register::Virtual(param_index + 1);
            }
        }

        // 🔧 修复：检查是否已经为这个值分配了寄存器
        let value_key = value_to_key(value);
        if let Some(&existing_reg) = self.stack_allocations.get(&value_key) {
            return existing_reg;
        }

        // 对于非参数变量，使用栈分配
        self.allocate_stack_slot_for_value(value)
    }

    pub(super) fn lower_to_lvalue(&mut self, value: &Value) -> Operand {
        let value_key = value_to_key(value);

        // 🔧 专业修复：正确处理结构体与构造器值的初始化（每次求值独立分配，避免跨分支复用未执行槽位）
        match value {
            Value::Struct { name, fields, .. } => {
                match self.handle_struct_value(name, fields) {
                    Ok(struct_addr) => {
                        return Operand::Register { id: struct_addr };
                    }
                    Err(e) => {
                        self.errors.push(e);
                        let fallback_reg = self.current_function_mut().new_register();
                        return Operand::Register { id: fallback_reg };
                    }
                }
            }
            Value::Constructor { name, args, .. } => {
                let union_addr = self.create_tagged_union_for_constructor(name, args);
                return Operand::Register { id: union_addr };
            }
            Value::QualifiedConstructor {
                type_name,
                constructor_name,
                args,
                ..
            } => {
                let union_addr = self.create_tagged_union_for_qualified_constructor(
                    type_name,
                    constructor_name,
                    args,
                );
                return Operand::Register { id: union_addr };
            }
            _ => {
                // 其他值类型的原有逻辑
            }
        }

        // 对于函数参数，我们需要为其分配栈空间
        if let Value::Variable { name, .. } = value {
            if self.current_function_params.contains(name) {
                // 函数参数：如果还没有栈分配，先创建一个
                if let Some(&stack_addr) = self.stack_allocations.get(&value_key) {
                    return Operand::Register { id: stack_addr };
                } else {
                    // 为参数分配栈空间
                    let stack_addr = self.allocate_stack_slot_for_value(value);
                    self.stack_allocations.insert(value_key, stack_addr);

                    // 将参数值存储到栈（如果需要）
                    if let Some(param_index) =
                        self.current_function_params.iter().position(|p| p == name)
                    {
                        let param_reg = Register::Virtual(param_index + 1);
                        self.add_instruction(Instruction::Store64 {
                            addr: stack_addr,
                            offset: 0,
                            src: Operand::Register { id: param_reg },
                            span: karte_diagnostics::Span::dummy(),
                        });
                    }

                    return Operand::Register { id: stack_addr };
                }
            }
        }

        // 🔧 关键修复：对于临时变量，优先查找FieldAccess创建的独立栈槽
        if let Value::Temp { .. } = value {
            // 检查是否有FieldAccess为这个临时变量创建的独立栈槽
            // 按优先级顺序查找：function_ptr > env_ptr > 其他字段
            let field_keys = [
                format!("field_function_ptr:{}", value_key),
                format!("field_env_ptr:{}", value_key),
            ];

            for field_key in &field_keys {
                if let Some(&field_stack_addr) = self.stack_allocations.get(field_key) {
                    log::debug!(
                        "🔧 lower_to_lvalue: 找到FieldAccess栈槽 {} -> {:?} (来自{})",
                        value_key,
                        field_stack_addr,
                        field_key
                    );
                    // 将这个栈槽也注册到常规的value_key下，便于后续查找
                    self.stack_allocations.insert(value_key, field_stack_addr);
                    return Operand::Register {
                        id: field_stack_addr,
                    };
                }
            }

            // 如果没有找到FieldAccess栈槽，检查是否有其他field_*键
            for (key, &addr) in self.stack_allocations.iter() {
                if key.ends_with(&format!(":{}", value_key)) && key.starts_with("field_") {
                    log::debug!(
                        "🔧 lower_to_lvalue: 找到其他FieldAccess栈槽 {} -> {:?} (来自{})",
                        value_key,
                        addr,
                        key
                    );
                    // 将这个栈槽也注册到常规的value_key下
                    self.stack_allocations.insert(value_key, addr);
                    return Operand::Register { id: addr };
                }
            }
        }

        // 检查是否已经有栈分配
        if let Some(&stack_addr) = self.stack_allocations.get(&value_key) {
            log::debug!(
                "🔧 lower_to_lvalue: 找到已分配的栈槽 {} -> {:?}",
                value_key,
                stack_addr
            );
            // 对于构造器值（Constructor/QualifiedConstructor），即使栈槽已存在，
            // 也需要重新生成初始化代码。因为同一个构造器可能出现在多个互斥的基本块中
            //（例如 match 的不同 arm），它们不能共享同一次初始化。
            // 每个引用点都必须独立初始化该栈槽，否则运行时可能读到未初始化的数据。
            match value {
                Value::Constructor { .. } | Value::QualifiedConstructor { .. } => {
                    self.initialize_stack_value(value, stack_addr);
                }
                _ => {}
            }
            return Operand::Register { id: stack_addr };
        }

        // 分配新的栈空间
        log::debug!("🔧 lower_to_lvalue: 需要分配新栈槽 {}", value_key);
        let stack_addr = self.allocate_stack_slot_for_value(value);
        log::debug!(
            "🔧 lower_to_lvalue: 分配了新栈槽 {} -> {:?}",
            value_key,
            stack_addr
        );
        self.stack_allocations.insert(value_key, stack_addr);

        // 对于引用值，需要特殊处理
        match value {
            Value::Reference { .. } => {
                // 引用值的初始化将在其他地方处理
            }
            _ => {
                // 其他值类型可能需要初始化（但变量通常通过赋值设置）
                match value {
                    Value::Variable { .. } | Value::Temp { .. } => {
                        // 变量和临时值不需要在这里初始化
                    }
                    _ => {
                        self.initialize_stack_value(value, stack_addr);
                    }
                }
            }
        }

        Operand::Register { id: stack_addr }
    }

    /// 🔧 带常量传播的 R-Value 降级
    /// 与 lower_to_rvalue 类似，但对于被追踪为常量的 Temp/Variable 值，
    /// 直接返回 Operand::Immediate 而不是从栈加载。
    /// 仅在算术运算（Add/Sub/Mul/Div/位运算）中使用，
    /// 避免在 Compare 等不支持双 Immediate 操作数的指令中使用。
    pub(super) fn lower_to_rvalue_with_const_prop(&mut self, value: &Value) -> Operand {
        // 检查该值是否被追踪为已知常量
        if matches!(value, Value::Temp { .. } | Value::Variable { .. }) {
            let key = value_to_key(value);
            if let Some(&const_val) = self.known_constants.get(&key) {
                log::debug!(
                    "🔧 常量传播: {} -> 立即数 {} (跳过栈加载)",
                    key,
                    const_val
                );
                return Operand::Immediate { value: const_val };
            }
        }
        // 非常量值，使用标准路径
        self.lower_to_rvalue(value)
    }

    /// 🔧 新增：R-Value降级 - 返回值的内容
    /// 这个函数返回一个表示值内容的操作数

    pub(super) fn lower_to_rvalue(&mut self, value: &Value) -> Operand {
        // 🔧 修复：特殊处理函数参数 - 直接使用参数寄存器
        if let Value::Variable { name, ty, .. } = value {
            if self.current_function_params.contains(name) {
                if let Some(param_index) =
                    self.current_function_params.iter().position(|p| p == name)
                {
                    let param_reg = Register::Virtual(param_index + 1); // 参数寄存器: r1, r2, r3, r4

                    // 🔧 修复 struct 值语义：struct 参数必须深拷贝
                    // struct 在 Karte 中是值类型，函数内部修改不应影响调用者
                    let is_struct = ty.as_ref().map_or(false, |t| {
                        matches!(t, karte_hir::types::Type::Struct { .. })
                    });
                    if is_struct {
                        // 检查是否已为该参数创建了拷贝（缓存）
                        let copy_key = format!("__struct_copy__{}", name);
                        if let Some(&copy_reg) = self.stack_allocations.get(&copy_key) {
                            return Operand::Register { id: copy_reg };
                        }

                        // 获取 struct 布局信息
                        if let Some(karte_hir::types::Type::Struct { name: struct_name, .. }) = ty {
                            if let Some(layout) = self.global_struct_types.get(struct_name).cloned() {
                                // 分配新的内存空间用于深拷贝；若该参数会逃逸到函数返回值则直接堆分配
                                let param_alloc_type = if self.returned_vars.contains(name) {
                                    AllocationType::Heap
                                } else {
                                    AllocationType::Stack
                                };
                                let copy_reg = self.current_function_mut().new_register();
                                self.add_instruction(Instruction::Alloc {
                                    dst: copy_reg,
                                    size: layout.total_size,
                                    alignment: layout.alignment,
                                    allocation_type: param_alloc_type,
                                    span: karte_diagnostics::Span::dummy(),
                                });
                                // 逐字段从原始地址拷贝到新地址
                                for field in &layout.fields {
                                    let field_val = self.current_function_mut().new_register();
                                    self.add_instruction(Instruction::Load64 {
                                        dst: field_val,
                                        addr: param_reg,
                                        offset: field.offset as i64,
                                        span: karte_diagnostics::Span::dummy(),
                                    });
                                    self.add_instruction(Instruction::Store64 {
                                        addr: copy_reg,
                                        offset: field.offset as i64,
                                        src: Operand::Register { id: field_val },
                                        span: karte_diagnostics::Span::dummy(),
                                    });
                                }
                                // 缓存拷贝地址，后续访问直接使用拷贝
                                self.stack_allocations.insert(copy_key, copy_reg);
                                // 注册 struct layout，使后续 Store 能识别为 struct 并逐字段复制
                                self.set_struct_layout_for_value(
                                    &Value::Variable { name: name.clone(), ty: ty.clone() },
                                    layout,
                                );
                                return Operand::Register { id: copy_reg };
                            }
                        }
                    }

                    return Operand::Register { id: param_reg };
                }
            }
        }

        match value {
            // 立即数值直接返回
            Value::Number { value, .. } => Operand::Immediate { value: *value },
            Value::Boolean { value, .. } => Operand::Immediate {
                value: if *value { 1 } else { 0 },
            },
            Value::Unit => Operand::Immediate { value: 0 },

            // 函数值
            Value::Function { name, .. } => {
                if let Some(&label_id) = self.function_labels.get(name) {
                    Operand::Label { id: label_id }
                } else {
                    // 🔧 关键修复：如果函数不在映射中，这是一个错误，不应该分配新标签
                    // 所有函数标签都应该在预处理阶段分配好
                    panic!("函数 {} 的标签未找到！这表明函数标签预分配有问题。", name);
                }
            }

            // 对于引用值，返回被引用值的地址
            Value::Reference {
                value: referenced_value,
                ..
            } => {
                // 🔧 关键修复：区分两种情况
                // 1. & x (x 是栈变量) -> 返回 x 的地址（L-Value）
                // 2. & %10000 (堆分配的临时变量) -> 返回 %10000 存储的值（R-Value），即堆地址本身

                // 检查是否是逃逸分析插入的堆地址临时变量（ID >= 10000）
                match referenced_value.as_ref() {
                    Value::Temp { id, .. } if id.0 >= 10000 => {
                        // 这是逃逸分析插入的堆地址临时变量
                        // 应该返回它的值（堆地址），而不是它的栈位置
                        self.lower_to_rvalue(referenced_value)
                    }
                    _ => {
                        // 普通引用：返回被引用值的地址
                        self.lower_to_lvalue(referenced_value)
                    }
                }
            }

            // 🔧 修复：正确处理结构体与 Tagged Union 构造器值
            Value::Struct { .. } => {
                self.lower_to_lvalue(value)
            }
            Value::Constructor { name, args, .. } => {
                let union_addr = self.create_tagged_union_for_constructor(name, args);
                Operand::Register { id: union_addr }
            }
            Value::QualifiedConstructor {
                type_name,
                constructor_name,
                args,
                ..
            } => {
                let union_addr = self.create_tagged_union_for_qualified_constructor(
                    type_name,
                    constructor_name,
                    args,
                );
                Operand::Register { id: union_addr }
            }

            // 对于其他值，我们需要从存储位置加载
            _ => {
                // 首先获取存储地址
                let lvalue = self.lower_to_lvalue(value);

                // 对于某些特殊类型，直接返回地址而不是加载内容
                match value {
                    Value::Constructor { .. } | Value::QualifiedConstructor { .. } => {
                        // Tagged Union构造器：返回地址
                        lvalue
                    }
                    _ => {
                        // 其他值：从地址加载内容
                        if let Operand::Register { id: addr_reg } = lvalue {
                            let temp_reg = self.current_function_mut().new_register();
                            log::debug!(
                                "🔍 lower_to_rvalue: 为 {:?} 生成Load64指令: addr={:?}, dst={:?}",
                                value,
                                addr_reg,
                                temp_reg
                            );
                            self.add_instruction(Instruction::Load64 {
                                dst: temp_reg,
                                addr: addr_reg,
                                offset: 0,
                                span: karte_diagnostics::Span::dummy(),
                            });
                            Operand::Register { id: temp_reg }
                        } else {
                            // 如果L-Value不是寄存器，直接返回
                            log::warn!("⚠️ lower_to_rvalue: lvalue不是Register，直接返回地址！value={:?}, lvalue={:?}",
                                value, lvalue);
                            lvalue
                        }
                    }
                }
            }
        }
    }

    /// 初始化栈上的值

    pub(super) fn initialize_stack_value(&mut self, value: &Value, stack_addr: Register) {
        match value {
            Value::Boolean { value, .. } => {
                // Bool特殊处理：直接存储0/1值，不使用Tagged Union
                let bool_value = if *value { 1 } else { 0 };
                self.add_instruction(Instruction::Store64 {
                    addr: stack_addr,
                    offset: 0,
                    src: Operand::Immediate { value: bool_value },
                    span: karte_diagnostics::Span::dummy(),
                });
            }

            Value::Constructor { name, args, .. } => {
                // 创建Tagged Union for constructor
                let struct_addr = self.create_tagged_union_for_constructor(name, &args);

                // 复制tag字段（8字节）
                let temp_tag = self.current_function_mut().new_register();
                self.add_instruction(Instruction::Load64 {
                    dst: temp_tag,
                    addr: struct_addr,
                    offset: 0,
                    span: karte_diagnostics::Span::dummy(),
                });
                self.add_instruction(Instruction::Store64 {
                    addr: stack_addr,
                    offset: 0,
                    src: Operand::Register { id: temp_tag },
                    span: karte_diagnostics::Span::dummy(),
                });

                // 复制data字段（8字节）
                let temp_data = self.current_function_mut().new_register();
                self.add_instruction(Instruction::Load64 {
                    dst: temp_data,
                    addr: struct_addr,
                    offset: 8,
                    span: karte_diagnostics::Span::dummy(),
                });
                self.add_instruction(Instruction::Store64 {
                    addr: stack_addr,
                    offset: 8,
                    src: Operand::Register { id: temp_data },
                    span: karte_diagnostics::Span::dummy(),
                });

                // 多参数：存储额外参数到 offset 16, 24, ...
                for (i, arg_val) in args.iter().skip(1).enumerate() {
                    let arg_rvalue = self.lower_to_rvalue(arg_val);
                    self.add_instruction(Instruction::Store64 {
                        addr: stack_addr,
                        offset: (16 + i * 8) as i64,
                        src: arg_rvalue,
                        span: karte_diagnostics::Span::dummy(),
                    });
                }
            }

            Value::QualifiedConstructor {
                type_name,
                constructor_name,
                args,
                ..
            } => {
                let struct_addr = self.create_tagged_union_for_qualified_constructor(
                    type_name,
                    constructor_name,
                    args,
                );

                // 将Tagged Union的内容复制到栈位置（16字节）
                // 复制tag字段（8字节）
                let temp_tag = self.current_function_mut().new_register();
                self.add_instruction(Instruction::Load64 {
                    dst: temp_tag,
                    addr: struct_addr,
                    offset: 0,
                    span: karte_diagnostics::Span::dummy(),
                });
                self.add_instruction(Instruction::Store64 {
                    addr: stack_addr,
                    offset: 0,
                    src: Operand::Register { id: temp_tag },
                    span: karte_diagnostics::Span::dummy(),
                });

                // 复制data字段（8字节）
                let temp_data = self.current_function_mut().new_register();
                self.add_instruction(Instruction::Load64 {
                    dst: temp_data,
                    addr: struct_addr,
                    offset: 8,
                    span: karte_diagnostics::Span::dummy(),
                });
                self.add_instruction(Instruction::Store64 {
                    addr: stack_addr,
                    offset: 8,
                    src: Operand::Register { id: temp_data },
                    span: karte_diagnostics::Span::dummy(),
                });

                // 多参数：存储额外参数到 offset 16, 24, ...
                for (i, arg_val) in args.iter().skip(1).enumerate() {
                    let arg_rvalue = self.lower_to_rvalue(arg_val);
                    self.add_instruction(Instruction::Store64 {
                        addr: stack_addr,
                        offset: (16 + i * 8) as i64,
                        src: arg_rvalue,
                        span: karte_diagnostics::Span::dummy(),
                    });
                }
            }

            Value::Variable { .. } | Value::Temp { .. } => {
                // 变量和临时值：不应该在这里初始化
                // 它们的值应该通过赋值语句来设置
                // 这里不做任何操作，让它们保持未初始化状态
                // 如果需要，可以存储一个特殊的未初始化标记，但通常不需要
            }

            Value::Reference {
                value: referenced_value,
                ..
            } => {
                // 🔧 关键修复：引用值需要存储被引用值的地址
                log::debug!("🔧 初始化引用值: referenced_value={:?}", referenced_value);

                // 获取被引用值的操作数（这应该是被引用值的地址）
                let referenced_operand = self.lower_to_lvalue(referenced_value);

                match referenced_operand {
                    Operand::Register { id: ref_addr_reg } => {
                        // 将被引用值的地址存储到引用的栈位置
                        self.add_instruction(Instruction::Store64 {
                            addr: stack_addr,
                            offset: 0,
                            src: Operand::Register { id: ref_addr_reg },
                            span: karte_diagnostics::Span::dummy(),
                        });
                        log::debug!(
                            "🔧 引用值初始化完成: 存储地址{:?}到栈位置{:?}",
                            ref_addr_reg,
                            stack_addr
                        );
                    }
                    _ => {
                        // 对于非寄存器操作数，我们需要先将其移动到寄存器，然后获取地址
                        let temp_reg = self.current_function_mut().new_register();
                        self.add_instruction(Instruction::Move {
                            dst: temp_reg,
                            src: referenced_operand,
                            span: karte_diagnostics::Span::dummy(),
                        });

                        // 存储临时寄存器的地址作为引用值
                        self.add_instruction(Instruction::Store64 {
                            addr: stack_addr,
                            offset: 0,
                            src: Operand::Register { id: temp_reg },
                            span: karte_diagnostics::Span::dummy(),
                        });
                        log::debug!(
                            "🔧 引用值初始化完成: 通过临时寄存器{:?}存储到栈位置{:?}",
                            temp_reg,
                            stack_addr
                        );
                    }
                }
            }

            _ => {
                // 其他情况存储默认值
                self.add_instruction(Instruction::Store64 {
                    addr: stack_addr,
                    offset: 0,
                    src: Operand::Immediate { value: 0 },
                    span: karte_diagnostics::Span::dummy(),
                });
            }
        }
    }

    /// 处理结构体值，分配内存并初始化字段

    pub(super) fn handle_struct_value(
        &mut self,
        name: &str,
        fields: &std::collections::BTreeMap<String, Value>,
    ) -> Result<Register, String> {
        // 🔧 修复：按照fix_struct.md文档的正确实现，同时兼容内置结构体
        // 1. 计算布局：根据结构体类型定义，计算出结构体的总大小和每个字段的偏移量
        let layout = if let Some(global_layout) = self.global_struct_types.get(name) {
            // 使用从MIR传递过来的用户定义结构体
            global_layout.clone()
        } else {
            // 处理内置结构体（如Closure）
            match name {
                "Closure" => {
                    // Closure结构体有两个字段：function_ptr和env_ptr
                    let fields = vec![
                        StructField {
                            name: "function_ptr".to_string(),
                            offset: 0,
                            size: 8,
                            alignment: 8,
                            struct_type_name: None,
                        },
                        StructField {
                            name: "env_ptr".to_string(),
                            offset: 8,
                            size: 8,
                            alignment: 8,
                            struct_type_name: None,
                        },
                    ];

                    StructLayout {
                        name: name.to_string(),
                        fields,
                        total_size: 16, // 2个字段，每个8字节
                        alignment: 8,
                    }
                }
                n if n.starts_with("__tuple_") => {
                    // 匿名元组结构体：所有字段都是 8 字节对齐
                    let field_count = fields.len();
                    let struct_fields: Vec<StructField> = (0..field_count)
                        .map(|i| StructField {
                            name: format!("_{}", i),
                            offset: i * 8,
                            size: 8,
                            alignment: 8,
                            struct_type_name: None,
                        })
                        .collect();
                    StructLayout {
                        name: name.to_string(),
                        fields: struct_fields,
                        total_size: field_count * 8,
                        alignment: 8,
                    }
                }
                _ => {
                    return Err(format!("未知的结构体类型: {}", name));
                }
            }
        };

        // 2. 分配内存
        // 闭包结构体（Closure）会在创建函数返回后被调用方使用，
        // 栈分配的内存在函数返回后会被后续调用覆盖，因此必须使用堆分配。
        // 同理，任何通过 return 逃逸的 struct 也必须使用堆分配：
        // 如果 struct 值被赋给一个将被 return 返回的 temp，则 force_struct_heap 标志
        // 会在 stmt lowering 阶段被设置，确保此处使用堆分配。
        let is_heap_alloc = name == "Closure" || self.force_struct_heap;
        let all_scalar_fields = name != "Closure"
            && !fields.is_empty()
            && layout.fields.iter().all(|fl| fl.struct_type_name.is_none())
            && fields.values().all(|v| {
                matches!(
                    v,
                    Value::Number { .. }
                        | Value::Boolean { .. }
                        | Value::Unit
                        | Value::Temp {
                            ty: Some(
                                karte_hir::Type::Number
                                    | karte_hir::Type::Int(_)
                                    | karte_hir::Type::Float(_)
                                    | karte_hir::Type::Bool
                                    | karte_hir::Type::Unit
                            ),
                            ..
                        }
                        | Value::Variable {
                            ty: Some(
                                karte_hir::Type::Number
                                    | karte_hir::Type::Int(_)
                                    | karte_hir::Type::Float(_)
                                    | karte_hir::Type::Bool
                                    | karte_hir::Type::Unit
                            ),
                            ..
                        }
                )
            });
        let alloc_type = if is_heap_alloc {
            if all_scalar_fields {
                AllocationType::HeapAtomic
            } else {
                AllocationType::Heap
            }
        } else {
            AllocationType::Stack
        };
        // 消费 force_struct_heap 标志
        self.force_struct_heap = false;

        // 🔧 关键修复：如果外层 struct 是 Heap 分配（逃逸/返回值），
        // 则所有嵌套的 struct 也必须 Heap 分配，因为嵌套 struct 的地址
        // 存储在外层 struct 中，如果内层在栈上，函数返回后栈帧失效导致指针悬空
        let prev_force_heap = self.force_struct_heap;
        if is_heap_alloc {
            self.force_struct_heap = true;
        }

        let struct_ptr = self.current_function_mut().new_register();
        self.add_instruction(Instruction::Alloc {
            dst: struct_ptr,
            size: layout.total_size,
            alignment: layout.alignment,
            allocation_type: alloc_type,
            span: karte_diagnostics::Span::dummy(),
        });

        // 3. 填充字段：遍历MIR中提供的每个(field_name, field_expr)对
        for field_layout in &layout.fields {
            if let Some(field_value) = fields.get(&field_layout.name) {
                let field_value_op = self.lower_to_rvalue(field_value);

                log::debug!(
                    "🔧 结构体字段初始化: {}.{} = {:?} at offset {}",
                    name,
                    field_layout.name,
                    field_value_op,
                    field_layout.offset
                );

                // 🔧 关键修复：如果外层 struct 是 Heap 分配（逃逸/返回值），
                // 且字段值是另一个 struct 的地址，需要在堆上创建递归深拷贝。
                // 否则函数返回后栈帧失效，外层 struct 中存储的内层地址变成悬空指针。
                let final_field_op = if is_heap_alloc {
                    self.heap_deep_copy_struct(field_value, &field_value_op)
                        .unwrap_or(field_value_op.clone())
                } else {
                    field_value_op
                };

                // 修复：始终用struct_ptr作为基地址
                self.add_instruction(Instruction::Store64 {
                    addr: struct_ptr,
                    offset: field_layout.offset as i64,
                    src: final_field_op,
                    span: karte_diagnostics::Span::dummy(),
                });
            }
        }

        // 4. 恢复 force_struct_heap 状态
        self.force_struct_heap = prev_force_heap;

        // 5. 返回地址：整个结构体初始化表达式的结果就是struct_ptr
        log::debug!("🔧 结构体初始化完成: {} -> {:?}", name, struct_ptr);
        Ok(struct_ptr)
    }

    /// 添加指令

    pub(super) fn get_field_offset_from_struct_layout(
        &self,
        object: &Value,
        field_name: &str,
    ) -> Result<usize, String> {
        // 首先尝试从 struct_value_layouts 获取精确的结构体布局
        if let Some(layout) = self.get_struct_layout_for_value(object) {
            for field in &layout.fields {
                if field.name == field_name {
                    return Ok(field.offset);
                }
            }
            return Err(format!(
                "Field '{}' not found in struct '{}'",
                field_name, layout.name
            ));
        }

        // 获取对象的结构体类型名称
        let struct_name = match object {
            Value::Struct { name, .. } => name.clone(),
            Value::Temp { .. } | Value::Variable { .. } => {
                // 基于字段名称推断结构体类型
                match field_name {
                    "function_ptr" | "env_ptr" => "Closure".to_string(),
                    _ => {
                        // 元组字段: _0, _1, _2...
                        if let Some(index_str) = field_name.strip_prefix('_') {
                            if let Ok(index) = index_str.parse::<usize>() {
                                return Ok(index * 8);
                            }
                        }
                        // 回退：遍历所有已知类型查找包含该字段的类型
                        // 注意：当多个结构体有同名字段时，结果可能不准确
                        for layout in self.global_struct_types.values() {
                            if layout.fields.iter().any(|f| f.name == field_name) {
                                return Ok(layout
                                    .fields
                                    .iter()
                                    .find(|f| f.name == field_name)
                                    .unwrap()
                                    .offset);
                            }
                        }
                        return Err(format!(
                            "Cannot infer struct type for field '{}' on temp/variable value",
                            field_name
                        ));
                    }
                }
            }
            _ => return Err("Cannot get field offset for non-struct value".to_string()),
        };

        // 从全局结构体类型信息中查找
        if let Some(layout) = self.global_struct_types.get(&struct_name) {
            for field in &layout.fields {
                if field.name == field_name {
                    return Ok(field.offset);
                }
            }
            Err(format!(
                "Field '{}' not found in struct '{}'",
                field_name, struct_name
            ))
        } else {
            // 对于内部结构体（如Closure），使用硬编码
            match struct_name.as_str() {
                "Closure" => match field_name {
                    "function_ptr" => Ok(0),
                    "env_ptr" => Ok(8),
                    _ => Err(format!("Unknown field '{}' in Closure", field_name)),
                },
                n if n.starts_with("__tuple_") => {
                    // 元组字段偏移: _0 → 0, _1 → 8, _2 → 16
                    if let Some(index_str) = field_name.strip_prefix('_') {
                        if let Ok(index) = index_str.parse::<usize>() {
                            return Ok(index * 8);
                        }
                    }
                    Err(format!("Invalid tuple field '{}' in {}", field_name, struct_name))
                }
                _ => Err(format!("Unknown struct type: {}", struct_name)),
            }
        }
    }

    /// 在 Immix GC 堆上一次性分配并初始化 Tagged Union（支持 0 / 1 / 多参数构造器）。
    ///
    /// - 无参数构造器且 `0 <= tag_id < 256`：直接通过 `LoadGlobal("enum_singleton_<tag>")`
    ///   加载 `karte-rt` 的不朽零分配静态单例指针（零堆分配、零 GC 压力、零函数调用）；
    /// - 其它无参数构造器回退至 `AllocationType::HeapAtomic`（免 GC 扫描）；
    /// - 含参数构造器使用 `AllocationType::Heap`，并对任意结构体参数递归执行堆深拷贝，
    ///   彻底避免返回 `Option<T>` / 自定义 `enum` 或将其存入容器/结构体时产生悬垂栈指针。
    fn allocate_tagged_union(&mut self, tag_id: i64, args: &[Value]) -> Register {
        let union_addr = self.current_function_mut().new_register();
        let span = karte_diagnostics::Span::dummy();

        if args.is_empty() && (0..256).contains(&tag_id) {
            self.add_instruction(Instruction::LoadGlobal {
                dst: union_addr,
                name: format!("enum_singleton_{}", tag_id),
                span,
            });
            return union_addr;
        }

        let total_size = std::cmp::max(16, 8 + args.len() * 8);
        let alloc_type = if args.is_empty() {
            AllocationType::HeapAtomic
        } else {
            AllocationType::Heap
        };

        self.add_instruction(Instruction::Alloc {
            dst: union_addr,
            size: total_size,
            alignment: 8,
            allocation_type: alloc_type,
            span,
        });

        // 写入 tag（offset 0）
        self.add_instruction(Instruction::Store64 {
            addr: union_addr,
            offset: 0,
            src: Operand::Immediate { value: tag_id },
            span,
        });

        if args.is_empty() {
            // 无参构造器填充 0 占位，保持 16 字节规范布局
            self.add_instruction(Instruction::Store64 {
                addr: union_addr,
                offset: 8,
                src: Operand::Immediate { value: 0 },
                span,
            });
        } else {
            let prev_force_heap = self.force_struct_heap;
            self.force_struct_heap = true;
            for (i, arg_value) in args.iter().enumerate() {
                let arg_op = self.lower_to_rvalue(arg_value);
                let final_arg_op = self
                    .heap_deep_copy_struct(arg_value, &arg_op)
                    .unwrap_or(arg_op);
                self.add_instruction(Instruction::Store64 {
                    addr: union_addr,
                    offset: (8 + i * 8) as i64,
                    src: final_arg_op,
                    span,
                });
            }
            self.force_struct_heap = prev_force_heap;
        }

        union_addr
    }

    /// 为构造器创建Tagged Union结构体
    pub(super) fn create_tagged_union_for_constructor(
        &mut self,
        name: &str,
        args: &[Value],
    ) -> Register {
        let tag_id = self.tagged_union_manager.get_constructor_id(name);
        self.allocate_tagged_union(tag_id, args)
    }

    /// 为限定构造器创建Tagged Union结构体
    pub(super) fn create_tagged_union_for_qualified_constructor(
        &mut self,
        type_name: &str,
        constructor_name: &str,
        args: &[Value],
    ) -> Register {
        let tag_id = self
            .tagged_union_manager
            .get_qualified_constructor_id(type_name, constructor_name);
        self.allocate_tagged_union(tag_id, args)
    }


    /// 简化的值解析（移除复杂的value_mapping逻辑）

    pub(super) fn resolve_value(&self, value: &Value) -> Value {
        // 简化逻辑：直接返回原值，不做复杂的映射解析
        // 这样可以避免复杂的value_mapping逻辑
        // Stack-First策略会将所有值都明确地分配到栈上，
        // 不需要复杂的间接引用解析
        value.clone()
    }

    /// 预分配函数中所有临时变量的栈槽

    pub(super) fn preallocate_temp_slots(&mut self, mir_function: &karte_mir::MirFunction) {
        log::debug!("🔧 开始预分配临时变量栈槽");
        // 遍历所有基本块，收集所有临时变量
        let mut temp_values = HashSet::new();

        for (block_id, block) in &mir_function.basic_blocks {
            log::debug!("🔧 检查基本块 {:?}", block_id);
            // 检查语句中的临时变量
            for statement in &block.statements {
                log::debug!("🔧 检查语句: {:?}", statement);
                match statement {
                    Statement::Assign { target, source, .. } => {
                        // 收集目标临时变量
                        if let Value::Temp { .. } = target {
                            let key = value_to_key(target);
                            log::debug!("🔧 发现临时变量(assign target): {}", key);
                            temp_values.insert(key);
                        }
                        // 也检查源值中的临时变量
                        self.collect_temp_values_from_value(source, &mut temp_values);
                    }
                    Statement::BinaryOp {
                        target,
                        left,
                        right,
                        ..
                    } => {
                        if let Value::Temp { .. } = target {
                            let key = value_to_key(target);
                            log::debug!("🔧 发现临时变量(binop target): {}", key);
                            temp_values.insert(key);
                        }
                        self.collect_temp_values_from_value(left, &mut temp_values);
                        self.collect_temp_values_from_value(right, &mut temp_values);
                    }
                    Statement::UnaryOp {
                        target, operand, ..
                    } => {
                        if let Value::Temp { .. } = target {
                            let key = value_to_key(target);
                            log::debug!("🔧 发现临时变量(unop target): {}", key);
                            temp_values.insert(key);
                        }
                        self.collect_temp_values_from_value(operand, &mut temp_values);
                    }
                    Statement::TypeCast {
                        target, source, ..
                    } => {
                        if let Value::Temp { .. } = target {
                            let key = value_to_key(target);
                            log::debug!("🔧 发现临时变量(cast target): {}", key);
                            temp_values.insert(key);
                        }
                        self.collect_temp_values_from_value(source, &mut temp_values);
                    }
                    _ => {}
                }
            }

            // 检查终结器中的临时变量
            if let Some(terminator) = &block.terminator {
                log::debug!("🔧 检查终结器: {:?}", terminator);
                match terminator {
                    Terminator::Return { value, .. } => {
                        if let Some(v) = value {
                            self.collect_temp_values_from_value(v, &mut temp_values);
                        }
                    }
                    Terminator::Branch { condition, .. } => {
                        self.collect_temp_values_from_value(condition, &mut temp_values);
                    }
                    _ => {}
                }
            }
        }

        log::debug!("🔧 收集到的临时变量: {:?}", temp_values);

        // 🔧 关键修复：确保临时变量处理的确定性顺序
        let mut temp_keys: Vec<_> = temp_values.into_iter().collect();
        temp_keys.sort(); // 按字符串排序确保确定性

        let mut temp_values_to_allocate = Vec::new();
        for temp_key in temp_keys {
            log::debug!("🔧 处理临时变量key: {}", temp_key);
            // 从key重建Value（这是一个简化，实际可能需要更复杂的逻辑）
            if temp_key.starts_with("temp:") {
                // 修复：应该是 "temp:" 而不是 "temp_"
                if let Ok(id) = temp_key[5..].parse::<usize>() {
                    let temp_value = Value::Temp {
                        id: TempId(id),
                        ty: None,
                    };
                    temp_values_to_allocate.push(temp_value);
                }
            }
        }

        // 🔧 关键修复：在函数开始处生成所有临时变量的alloc指令
        for temp_value in temp_values_to_allocate {
            // 分配栈槽并生成alloc指令
            let key = value_to_key(&temp_value);
            log::debug!("🔧 预分配临时变量: {} -> {:?}", key, temp_value);
            let allocated_reg = self.allocate_stack_slot_for_value(&temp_value);
            log::debug!("🔧 预分配结果: {} -> {:?}", key, allocated_reg);
        }
    }

    /// 从值中收集临时变量

    pub(super) fn collect_temp_values_from_value(
        &self,
        value: &Value,
        temp_values: &mut HashSet<String>,
    ) {
        match value {
            Value::Temp { .. } => {
                temp_values.insert(value_to_key(value));
            }
            Value::Reference { value: inner, .. } => {
                self.collect_temp_values_from_value(inner, temp_values);
            }
            _ => {}
        }
    }
}
