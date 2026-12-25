use crate::{
    tagged_union::TaggedUnionManager, AllocationType, Instruction, LabelId, LirFunction,
    LirProgram, Operand, Register, StructField, StructLayout,
};
use karte_mir::{
    BasicBlockId, BinaryOperator, MirProgram, Statement, TempId, Terminator, UnaryOperator, Value,
};
use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};

// 模块组织：将大型lower.rs拆分为多个模块
mod context;
mod helpers;
mod memory;
mod stmt;
mod terminator;
mod types;

// 重导出公共API
pub use types::LirLoweringContext;

// 内部使用的导入
use helpers::*;
use stmt::lower_statement;
use terminator::lower_terminator;

pub fn lower_mir_to_lir(mir_program: &MirProgram) -> Result<LirProgram, Vec<String>> {
    let mut context = LirLoweringContext::new();
    let mut lir_program = LirProgram::new();

    // 🔧 专业修复：从MIR传递结构体类型信息到LIR
    for (name, mir_struct_type) in &mir_program.struct_types {
        let lir_fields: Vec<crate::StructField> = mir_struct_type
            .fields
            .iter()
            .enumerate()
            .map(|(index, field)| {
                // 🔧 检查字段类型是否是 struct（优先精确匹配，避免短名前缀误匹配单态名）
                let struct_type_name = if mir_program.struct_types.contains_key(&field.field_type) {
                    Some(field.field_type.clone())
                } else {
                    mir_program
                        .struct_types
                        .keys()
                        .find(|name| field.field_type.starts_with(name.as_str()))
                        .cloned()
                };
                crate::StructField {
                    name: field.name.clone(),
                    offset: index * 8, // 简化：每个字段8字节，按顺序排列
                    size: 8,
                    alignment: 8,
                    struct_type_name,
                }
            })
            .collect();

        let lir_layout = crate::StructLayout {
            name: name.clone(),
            fields: lir_fields,
            total_size: mir_struct_type.fields.len() * 8,
            alignment: 8,
        };

        lir_program.add_global_struct_type(name.clone(), lir_layout.clone());
        context.global_struct_types.insert(name.clone(), lir_layout);
    }

    // 预处理，为所有函数创建入口标签
    // 我们需要先为所有函数分配标签ID，这样在处理函数调用时就能找到它们
    let mut function_names: Vec<_> = mir_program.functions.keys().cloned().collect();
    function_names.sort();

    let mut function_symbol_map = HashMap::new();
    for name in &function_names {
        let symbol = mir_program
            .function_symbol(name)
            .map(|s| s.to_string())
            .unwrap_or_else(|| name.clone());
        let label_id = stable_label_from_parts(&[&symbol]);
        context.function_labels.insert(name.clone(), label_id);
        function_symbol_map.insert(name.clone(), symbol);
        log::debug!("分配函数标签: {} -> {:?}", name, label_id);
    }
    context.function_symbols = function_symbol_map;

    for (alias, symbol) in &mir_program.external_function_symbols {
        let label_id = stable_label_from_parts(&[symbol]);
        // 注册时同时按 alias 和 canonical symbol 注册标签，
        // 以便在LIR降级阶段通过canonical name (e.g. "utils.sub::multiply")
        // 或者通过import alias访问时都能找到对应标签。
        context.function_labels.insert(alias.clone(), label_id);
        context.function_labels.insert(symbol.clone(), label_id);
        log::debug!("注册外部函数标签: {} / {} -> {:?}", alias, symbol, label_id);
    }

    // 额外扫描MIR中的所有Value，确保使用到的外部函数（以canonical name出现）
    // 也被预分配了label。这会捕获直接通过 module::symbol 引用但未通过
    // import alias 声明的符号（例如直接写 `utils.sub::multiply` 的情况）。
    let mut referenced_funcs: HashSet<String> = HashSet::new();
    for mir_fn in mir_program.functions.values() {
        for block in mir_fn.basic_blocks.values() {
            for stmt in &block.statements {
                collect_function_names_from_statement(stmt, &mut referenced_funcs);
            }
            if let Some(term) = &block.terminator {
                collect_function_names_from_terminator(term, &mut referenced_funcs);
            }
        }
    }

    for name in referenced_funcs {
        if !context.function_labels.contains_key(&name) {
            let label_id = stable_label_from_parts(&[&name]);
            context.function_labels.insert(name.clone(), label_id);
            log::debug!("预分配引用函数标签: {} -> {:?}", name, label_id);
        }
    }

    // 转换每个函数
    for name in &function_names {
        let mir_function = mir_program.functions.get(name).unwrap();
        // 🔧 修复：使用带参数信息的函数创建方法
        context.start_function_with_params(name.clone(), &mir_function.params);

        // 🔧 修复 struct / enum 返回值悬挂指针 bug：
        // 预扫描当前函数的所有 Return 终结符并沿 Assign / Phi 反向传递，
        // 收集所有会逃逸到函数返回值的 temp ID 和变量名（含结构体参数）。
        {
            let mut returned_temps = HashSet::new();
            let mut returned_vars = HashSet::new();
            for block in mir_function.basic_blocks.values() {
                if let Some(Terminator::Return { value: Some(val), .. }) = &block.terminator {
                    match val {
                        Value::Temp { id, .. } => {
                            returned_temps.insert(id.0);
                        }
                        Value::Variable { name, .. } => {
                            returned_vars.insert(name.clone());
                        }
                        _ => {}
                    }
                }
            }
            let mut changed = true;
            while changed {
                changed = false;
                for block in mir_function.basic_blocks.values() {
                    for stmt in &block.statements {
                        match stmt {
                            Statement::Assign { target, source, .. } => {
                                let target_escapes = match target {
                                    Value::Temp { id, .. } => returned_temps.contains(&id.0),
                                    Value::Variable { name, .. } => returned_vars.contains(name),
                                    _ => false,
                                };
                                if target_escapes {
                                    match source {
                                        Value::Temp { id, .. } => {
                                            if returned_temps.insert(id.0) {
                                                changed = true;
                                            }
                                        }
                                        Value::Variable { name, .. } => {
                                            if returned_vars.insert(name.clone()) {
                                                changed = true;
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                            }
                            Statement::Phi { target, incoming, .. } => {
                                let target_escapes = match target {
                                    Value::Temp { id, .. } => returned_temps.contains(&id.0),
                                    Value::Variable { name, .. } => returned_vars.contains(name),
                                    _ => false,
                                };
                                if target_escapes {
                                    for (_, val) in incoming {
                                        match val {
                                            Value::Temp { id, .. } => {
                                                if returned_temps.insert(id.0) {
                                                    changed = true;
                                                }
                                            }
                                            Value::Variable { name, .. } => {
                                                if returned_vars.insert(name.clone()) {
                                                    changed = true;
                                                }
                                            }
                                            _ => {}
                                        }
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            context.returned_temp_ids = returned_temps;
            context.returned_vars = returned_vars;
        }

        // 使用预分配的入口标签
        let entry_label = context
            .function_labels
            .get(name)
            .cloned()
            .expect("Function label should exist");
        context.add_instruction(Instruction::Label {
            id: entry_label,
            span: karte_diagnostics::Span::new(0, 0), // Dummy span
        });

        // 简化参数处理：直接让参数变量使用调用约定寄存器
        // 不需要额外的move指令，参数变量直接使用r1, r2, r3, r4

        // 🔧 关键修复：预分配所有临时变量的栈槽
        // 这确保了所有临时变量的栈分配都在函数开始处完成
        context.preallocate_temp_slots(mir_function);

        // 🚀 只读非逃逸 struct 参数优化：
        // 若 struct 参数在函数内严格只读（未被字段修改/重赋值/取地址）且不逃逸（不返回/不存入堆或闭包/不赋给可变别名），
        // 直接复用入参指针寄存器（零入口 Alloc + 零逐字段深拷贝）；
        // 否则在函数入口处统一生成深拷贝，保障跨互斥基本块的值语义与内存安全。
        {
            let span = karte_diagnostics::Span::dummy();
            for (param_idx, param_name) in mir_function.params.iter().enumerate() {
                // 跳过闭包的 __env 参数（不是用户参数，是环境指针）
                if param_name == "__env" {
                    continue;
                }
                if param_idx >= mir_function.param_types.len() {
                    continue;
                }
                let param_ty = &mir_function.param_types[param_idx];
                if let karte_hir::types::Type::Struct { name: struct_name, .. } = param_ty {
                    if let Some(layout) = context.global_struct_types.get(struct_name).cloned() {
                        let param_reg = Register::Virtual(param_idx + 1);
                        let copy_key = format!("__struct_copy__{}", param_name);

                        if is_struct_param_readonly_non_escaping(
                            mir_function,
                            param_name,
                            &context.returned_vars,
                            &context.returned_temp_ids,
                        ) {
                            // 严格只读且不逃逸：直接复用入参寄存器，零拷贝！
                            context.stack_allocations.insert(copy_key, param_reg);
                            context.set_struct_layout_for_value(
                                &Value::Variable {
                                    name: param_name.clone(),
                                    ty: Some(param_ty.clone()),
                                },
                                layout,
                            );
                            continue;
                        }

                        // 分配拷贝空间：若参数会逃逸到函数返回值（如 `fn id(v: Vec3) -> Vec3 { v }`）则直接堆分配
                        let param_alloc_type = if context.returned_vars.contains(param_name) {
                            AllocationType::Heap
                        } else {
                            AllocationType::Stack
                        };
                        let copy_reg = context.current_function_mut().new_register();
                        context.add_instruction(Instruction::Alloc {
                            dst: copy_reg,
                            size: layout.total_size,
                            alignment: layout.alignment,
                            allocation_type: param_alloc_type,
                            span,
                        });
                        // 逐字段从参数寄存器拷贝到新空间
                        for field in &layout.fields {
                            let field_val = context.current_function_mut().new_register();
                            context.add_instruction(Instruction::Load64 {
                                dst: field_val,
                                addr: param_reg,
                                offset: field.offset as i64,
                                span,
                            });
                            context.add_instruction(Instruction::Store64 {
                                addr: copy_reg,
                                offset: field.offset as i64,
                                src: Operand::Register { id: field_val },
                                span,
                            });
                        }
                        // 缓存到 stack_allocations，后续 lower_to_rvalue 直接返回
                        context.stack_allocations.insert(copy_key, copy_reg);
                        // 注册 struct layout
                        context.set_struct_layout_for_value(
                            &Value::Variable {
                                name: param_name.clone(),
                                ty: Some(param_ty.clone()),
                            },
                            layout,
                        );
                    }
                }
            }
        }

        // 预分配所有基本块的标签
        for &block_id in mir_function.basic_blocks.keys() {
            context.allocate_label_for_block(block_id);
        }

        // MIR Phi 节点收集：
        // MIR Phi 节点延迟收集：
        // 收集 Phi 信息，在 terminator 之前生成 Store64 传递变量值
        let mut phi_info_list: Vec<(BasicBlockId, Value, Vec<(BasicBlockId, Value)>)> = Vec::new();
        for (block_id, block) in &mir_function.basic_blocks {
            for statement in &block.statements {
                if let Statement::Phi {
                    target: phi_target,
                    incoming,
                    ..
                } = statement
                {
                    phi_info_list.push((*block_id, phi_target.clone(), incoming.clone()));
                }
            }
        }

        // 转换每个基本块
        let mut block_ids: Vec<_> = mir_function.basic_blocks.keys().copied().collect();
        block_ids.sort_by_key(|id| id.0);

        for block_id in block_ids {
            if let Some(block) = mir_function.basic_blocks.get(&block_id) {
                // 每个基本块边界清理常量缓存，防止跨控制流分支的常量污染
                // 常量传播优化由后续 ConstantFolding pass 负责
                context.known_constants.clear();
                let label = context.allocate_label_for_block(block_id);
                context.add_instruction(Instruction::Label {
                    id: label,
                    span: karte_diagnostics::Span::new(0, 0),
                });
                if let Some(param_name) = context.handler_block_param.get(&block_id) {
                    let var_value = Value::Variable {
                        name: param_name.clone(),
                        ty: None,
                    };
                    let var_addr = context.lower_to_lvalue(&var_value);
                    let addr_reg = match var_addr {
                        Operand::Register { id } => id,
                        _ => context.current_function_mut().new_register(),
                    };
                    context.add_instruction(Instruction::Store64 {
                        addr: addr_reg,
                        offset: 0,
                        src: Operand::Register {
                            id: Register::Physical(
                                karte_common::calling_convention::REG_EFFECT_PAYLOAD,
                            ),
                        },
                        span: karte_diagnostics::Span::dummy(),
                    });
                }

                // 转换基本块中的语句（跳过 Phi 节点）
                for statement in &block.statements {
                    if let Statement::Phi { .. } = statement {
                        continue;
                    }
                    if let Err(errors) = lower_statement(&mut context, statement) {
                        context.errors.extend(errors);
                    }
                }

                // 在 terminator 之前，为后继块的 phi 节点生成 Store64 指令
                // 延迟评估：在生成所有语句后才调用 lower_to_lvalue/lower_to_rvalue
                for (phi_block_id, phi_target, phi_incoming) in &phi_info_list {
                    for (pred_block, pred_value) in phi_incoming {
                        if *pred_block == block_id {
                            let phi_addr = match context.lower_to_lvalue(phi_target) {
                                Operand::Register { id } => id,
                                _ => continue,
                            };
                            let src = context.lower_to_rvalue_with_const_prop(pred_value);
                            context.add_instruction(Instruction::Store64 {
                                addr: phi_addr,
                                offset: 0,
                                src,
                                span: karte_diagnostics::Span { start: usize::MAX, end: usize::MAX },
                            });
                        }
                    }
                }

                // 转换终结语句
                if let Some(terminator) = &block.terminator {
                    if let Err(errors) = lower_terminator(&mut context, terminator) {
                        context.errors.extend(errors);
                    }
                }
            }
        }

        // 完成函数并添加到程序
        if let Some(mut lir_function) = context.finish_function() {
            // Ensure the stored function name is globally unique by using the
            // canonical symbol (module::symbol) when available.
            if let Some(canonical) = context.function_symbols.get(&lir_function.name).cloned() {
                if canonical != lir_function.name {
                    lir_function.name = canonical;
                }
            }
            lir_program.add_function(lir_function);
        }
    }

    // 设置主函数
    if let Some(main_name) = &mir_program.main_function {
        let canonical = mir_program
            .function_symbol(main_name)
            .unwrap_or(main_name.as_str())
            .to_string();
        lir_program.set_main(canonical);
    }

    // 返回未降级的LIR，让优化阶段处理Alloc指令
    if context.errors.is_empty() {
        log::debug!("=== 返回高级LIR (包含Alloc指令，待优化) ===");
        for (name, function) in &lir_program.functions {
            log::debug!(
                "function {} (stack_frame: {}):",
                name,
                function.stack_frame_size
            );
            for instruction in &function.instructions {
                log::debug!("  {:?}", instruction);
            }
        }
        log::debug!("================================================");

        Ok(lir_program)
    } else {
        Err(context.errors)
    }
}

/// 分析 MIR 函数中的 struct 参数是否“严格只读且不逃逸”。
///
/// 满足以下所有条件时返回 `true`（可跳过入口逐字段深拷贝，直接复用入参指针寄存器）：
/// 1. 未逃逸到函数返回值（不在 `returned_vars` 中，其临时别名也不在 `returned_temp_ids` 中）；
/// 2. 未被重赋值（不是 `Assign`/`Phi` 的目标变量）；
/// 3. 未被原地修改（不是 `FieldAssign.object` 或 `Store.target`）；
/// 4. 未被取地址（未出现在 `Value::Reference` 中）；
/// 5. 未被存入其它结构体、构造器、闭包环境、数组或字段值（避免通过外层堆对象逃逸或共享可变别名）；
/// 6. 未赋给其它命名变量（避免 `let q = p; q.x = 1` 通过局部可变变量改写调用方内存）；
/// 7. 仅用于直接字段读取 (`FieldAccess.object`)、二元值比较 (`BinaryOp`)、或传递给普通用户函数调用
///    （每个被调函数在入口自行保证其参数的值语义）。
fn is_struct_param_readonly_non_escaping(
    mir_function: &karte_mir::MirFunction,
    param_name: &str,
    returned_vars: &std::collections::HashSet<String>,
    returned_temp_ids: &std::collections::HashSet<usize>,
) -> bool {
    use karte_mir::{Statement, Terminator, Value};
    use std::collections::HashSet;

    if returned_vars.contains(param_name) {
        return false;
    }

    // 1. 收集从 param_name 通过 `Temp = Variable(param_name)` / `Temp = Temp` 复制出的只读临时别名
    let mut alias_temps: HashSet<usize> = HashSet::new();
    let mut changed = true;
    while changed {
        changed = false;
        for block in mir_function.basic_blocks.values() {
            for stmt in &block.statements {
                if let Statement::Assign {
                    target: Value::Temp { id: dst_id, .. },
                    source,
                    ..
                } = stmt
                {
                    let src_is_alias = match source {
                        Value::Variable { name, .. } => name == param_name,
                        Value::Temp { id, .. } => alias_temps.contains(&id.0),
                        _ => false,
                    };
                    if src_is_alias && alias_temps.insert(dst_id.0) {
                        changed = true;
                    }
                }
            }
        }
    }

    for &t in &alias_temps {
        if returned_temp_ids.contains(&t) {
            return false;
        }
    }

    let is_direct_alias = |v: &Value| -> bool {
        match v {
            Value::Variable { name, .. } => name == param_name,
            Value::Temp { id, .. } => alias_temps.contains(&id.0),
            _ => false,
        }
    };

    fn value_contains_alias(
        v: &Value,
        param_name: &str,
        alias_temps: &HashSet<usize>,
    ) -> bool {
        match v {
            Value::Variable { name, .. } => name == param_name,
            Value::Temp { id, .. } => alias_temps.contains(&id.0),
            Value::Constructor { args, .. } | Value::QualifiedConstructor { args, .. } => args
                .iter()
                .any(|a| value_contains_alias(a, param_name, alias_temps)),
            Value::Struct { fields, .. } => fields
                .values()
                .any(|fv| value_contains_alias(fv, param_name, alias_temps)),
            Value::Closure {
                captured_values, ..
            } => captured_values
                .iter()
                .any(|cv| value_contains_alias(cv, param_name, alias_temps)),
            Value::Reference { value, .. } => value_contains_alias(value, param_name, alias_temps),
            Value::Number { .. }
            | Value::Boolean { .. }
            | Value::StringLiteral { .. }
            | Value::Unit
            | Value::Function { .. } => false,
        }
    }

    // 检查复合值中是否嵌套引用了别名（如 Reference / Struct / Closure / Constructor）
    let contains_nested_escape = |v: &Value| -> bool {
        if is_direct_alias(v) {
            return false;
        }
        value_contains_alias(v, param_name, &alias_temps)
    };

    // 2. 逐语句验证所有使用均为只读非逃逸
    for block in mir_function.basic_blocks.values() {
        for stmt in &block.statements {
            match stmt {
                Statement::Assign { target, source, .. } => {
                    // 不允许重赋值 param_name
                    if matches!(target, Value::Variable { name, .. } if name == param_name) {
                        return false;
                    }
                    if value_contains_alias(source, param_name, &alias_temps) {
                        // 只允许直接透传给 Temp（已在 alias_temps 中追踪），不允许赋给命名变量或嵌套进复合值
                        if !matches!(target, Value::Temp { .. }) || !is_direct_alias(source) {
                            return false;
                        }
                    }
                }
                Statement::FieldAccess { target, object, .. } => {
                    if matches!(target, Value::Variable { name, .. } if name == param_name) {
                        return false;
                    }
                    if contains_nested_escape(object) {
                        return false;
                    }
                    // 直接读取 object.field：只读安全！
                }
                Statement::BinaryOp {
                    target,
                    left,
                    right,
                    ..
                } => {
                    if matches!(target, Value::Variable { name, .. } if name == param_name) {
                        return false;
                    }
                    if contains_nested_escape(left) || contains_nested_escape(right) {
                        return false;
                    }
                }
                Statement::Call {
                    target,
                    function,
                    args,
                    ..
                } => {
                    if let Some(t) = target {
                        if matches!(t, Value::Variable { name, .. } if name == param_name) {
                            return false;
                        }
                    }
                    if value_contains_alias(function, param_name, &alias_temps) {
                        return false;
                    }
                    // 禁止直接传入内部运行时/Effect/Fiber 内建函数
                    let is_runtime_call = matches!(
                        function,
                        Value::Function { name, .. } if name.starts_with("__")
                    );
                    for arg in args {
                        if value_contains_alias(arg, param_name, &alias_temps) {
                            if is_runtime_call || !is_direct_alias(arg) {
                                return false;
                            }
                        }
                    }
                }
                Statement::FieldAssign { object, value, .. } => {
                    // 作为被修改对象或被写入的字段值均不安全
                    if value_contains_alias(object, param_name, &alias_temps)
                        || value_contains_alias(value, param_name, &alias_temps)
                    {
                        return false;
                    }
                }
                Statement::Store { target, value, .. } => {
                    if value_contains_alias(target, param_name, &alias_temps)
                        || value_contains_alias(value, param_name, &alias_temps)
                    {
                        return false;
                    }
                }
                Statement::Phi {
                    target, incoming, ..
                } => {
                    if matches!(target, Value::Variable { name, .. } if name == param_name) {
                        return false;
                    }
                    if incoming
                        .iter()
                        .any(|(_, v)| value_contains_alias(v, param_name, &alias_temps))
                    {
                        return false;
                    }
                }
                Statement::UnaryOp {
                    target, operand, ..
                } => {
                    if matches!(target, Value::Variable { name, .. } if name == param_name)
                        || value_contains_alias(operand, param_name, &alias_temps)
                    {
                        return false;
                    }
                }
                Statement::TypeCast { target, source, .. } => {
                    if matches!(target, Value::Variable { name, .. } if name == param_name)
                        || value_contains_alias(source, param_name, &alias_temps)
                    {
                        return false;
                    }
                }
                Statement::Dereference {
                    target, reference, ..
                } => {
                    if matches!(target, Value::Variable { name, .. } if name == param_name)
                        || value_contains_alias(reference, param_name, &alias_temps)
                    {
                        return false;
                    }
                }
                Statement::ConstructorArgExtract {
                    target,
                    constructor,
                    ..
                } => {
                    if matches!(target, Value::Variable { name, .. } if name == param_name)
                        || value_contains_alias(constructor, param_name, &alias_temps)
                    {
                        return false;
                    }
                }
                Statement::Allocate { target, .. }
                | Statement::HeapAlloc { target, .. }
                | Statement::StackAllocate { target, .. } => {
                    if matches!(target, Value::Variable { name, .. } if name == param_name) {
                        return false;
                    }
                }
                Statement::Deallocate { pointer, .. } => {
                    if value_contains_alias(pointer, param_name, &alias_temps) {
                        return false;
                    }
                }
                Statement::Retain { value, .. }
                | Statement::Release { value, .. }
                | Statement::MarkGcRoot { value, .. } => {
                    if value_contains_alias(value, param_name, &alias_temps) {
                        return false;
                    }
                }
                Statement::WriteBarrier { object, value, .. } => {
                    if value_contains_alias(object, param_name, &alias_temps)
                        || value_contains_alias(value, param_name, &alias_temps)
                    {
                        return false;
                    }
                }
                Statement::ReadBarrier { target, object, .. } => {
                    if matches!(target, Value::Variable { name, .. } if name == param_name)
                        || contains_nested_escape(object)
                    {
                        return false;
                    }
                }
                Statement::EffectPerform {
                    tag,
                    payload,
                    target,
                    ..
                } => {
                    if value_contains_alias(tag, param_name, &alias_temps)
                        || value_contains_alias(payload, param_name, &alias_temps)
                        || target
                            .as_ref()
                            .map_or(false, |t| value_contains_alias(t, param_name, &alias_temps))
                    {
                        return false;
                    }
                }
                Statement::EffectResume { value, .. } => {
                    if value_contains_alias(value, param_name, &alias_temps) {
                        return false;
                    }
                }
                _ => {
                    // 其它未显式白名单覆盖的语句（如 TypeDef、EffectHandler 等）保守退出
                    return false;
                }
            }
        }

        if let Some(term) = &block.terminator {
            match term {
                Terminator::Return { value: Some(v), .. } => {
                    if value_contains_alias(v, param_name, &alias_temps) {
                        return false;
                    }
                }
                Terminator::Branch { condition, .. } => {
                    if value_contains_alias(condition, param_name, &alias_temps) {
                        return false;
                    }
                }
                Terminator::Return { value: None, .. }
                | Terminator::Goto { .. }
                | Terminator::Match { .. } => {}
            }
        }
    }

    true
}

#[cfg(test)]
mod tests {
    use super::lower_mir_to_lir;
    use karte_diagnostics::Span;
    use karte_mir::{MirFunction, MirProgram, Terminator};

    #[test]
    fn lower_uses_canonical_function_symbols() {
        let mut mir_program = MirProgram::new();
        let mut function = MirFunction::new("main".to_string(), vec![]);
        if let Some(entry_block) = function.get_block_mut(function.entry_block) {
            entry_block.set_terminator(Terminator::Return {
                value: None,
                span: Span::new(0, 0),
            });
        }
        mir_program.add_function(function);
        mir_program.set_main("main".to_string());
        mir_program.set_function_symbol("main", "foo.bar::main");

        let lir_program = lower_mir_to_lir(&mir_program).expect("lowering should succeed");

        assert!(lir_program.functions.contains_key("foo.bar::main"));
        assert!(!lir_program.functions.contains_key("main"));
        assert_eq!(lir_program.main_function.as_deref(), Some("foo.bar::main"));
    }
}
