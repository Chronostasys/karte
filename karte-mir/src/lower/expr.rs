/// 表达式降低模块
///
/// 本模块负责将HIR表达式降低为MIR，是lowering过程的核心部分。
/// 支持的表达式类型包括：
/// - 基础值：Number, Unit, Boolean, Identifier
/// - 运算：BinaryOp, UnaryOp
/// - 控制流：If, While, Block
/// - 函数：Lambda, FunctionCall
/// - 代数效应：EffectPerform, EffectResume, EffectHandle
/// - 模式匹配：Match, Constructor, QualifiedConstructor
/// - 结构体：StructLiteral, FieldAccess
/// - 数组：ArrayLiteral, Index, ArrayLen
/// - 引用：Reference, Dereference
/// - 堆操作：HeapAllocate, HeapFree, Retain, Release
/// - 赋值：Assignment
use super::helpers::{
    collect_referenced_variables, convert_binary_op, convert_unary_op,
    expr_creates_new_ref, infer_expr_ownership,
    infer_heap_layout_from_expr, lower_expression_to_temp, maybe_retain_for_escape,
    unknown_heap_layout,
};
use super::stmt::{handle_assignment, lower_statement};
use super::types::LoweringContext;
use crate::{
    BasicBlockId, BinaryOperator as MirBinaryOp, EscapeState, HeapLayout, MirFunction, OperandType,
    Statement, TempId, Terminator, Value,
};
use karte_common::memory::OwnershipKind;
use karte_hir::types::Type;
use karte_hir::Expr;

/// 降低单个表达式并将其结果存入 destination
pub(crate) fn lower_expression(
    ctx: &mut LoweringContext,
    expr: &Expr,
    destination: &Value,
) -> Result<(), Vec<String>> {
    let span = expr.span();
    match expr {
        Expr::Number { value, .. } => {
            ctx.add_statement(Statement::Assign {
                target: destination.clone(),
                source: Value::Number {
                    value: *value,
                    ty: None,
                },
                span,
            });
        }

        Expr::StringLiteral { value, span } => {
            // 字符串字面量：堆分配 [length: i64] [byte0 byte1 ... padding]
            let byte_len = value.len();
            // 对齐到 8 字节 + 8 字节头部（存储长度）
            let total_size = ((byte_len + 7) / 8) * 8 + 8;

            let str_ptr = ctx.new_temp();
            ctx.add_statement(Statement::Allocate {
                target: str_ptr.clone(),
                layout: HeapLayout {
                    type_id: format!("string:{}", byte_len),
                    size: total_size,
                    align: 8,
                    mutable: false,
                    escape: EscapeState::Global,
                    ownership: OwnershipKind::Manual,
                },
                span: *span,
            });

            // 写入长度到头部（offset 0）
            ctx.add_statement(Statement::Store {
                target: str_ptr.clone(),
                value: Value::Number {
                    value: byte_len as i64,
                    ty: None,
                },
                span: *span,
            });

            // 逐字节写入字符串数据（从 offset 8 开始）
            for (i, byte) in value.as_bytes().iter().enumerate() {
                let byte_offset = 8 + i;
                let byte_addr = ctx.new_temp();
                ctx.add_statement(Statement::BinaryOp {
                    target: byte_addr.clone(),
                    left: str_ptr.clone(),
                    op: MirBinaryOp::Add,
                    right: Value::Number {
                        value: byte_offset as i64,
                        ty: None,
                    },
                    operand_type: None,
                    span: *span,
                });
                ctx.add_statement(Statement::UnsafeStore {
                    addr: byte_addr,
                    value: Value::Number {
                        value: *byte as i64,
                        ty: None,
                    },
                    byte_size: 1,
                    span: *span,
                });
            }

            ctx.add_statement(Statement::Assign {
                target: destination.clone(),
                source: str_ptr,
                span: *span,
            });
        }

        Expr::Unit { .. } => {
            ctx.add_statement(Statement::Assign {
                target: destination.clone(),
                source: Value::Unit,
                span,
            });
        }

        Expr::Boolean { value, .. } => {
            // 使用新的Boolean值表示，用于简化逻辑操作符处理
            ctx.add_statement(Statement::Assign {
                target: destination.clone(),
                source: Value::Boolean {
                    value: *value,
                    ty: None,
                },
                span,
            });
        }

        Expr::Identifier { name, .. } => {
            if let Some(binding) = ctx.lookup_variable(name) {
                // 解析临时变量的实际值
                let resolved_value = ctx.resolve_value(&binding.value);
                match &resolved_value {
                    Value::Reference {
                        value: ref_target, ..
                    } => {
                        ctx.add_statement(Statement::Dereference {
                            target: destination.clone(),
                            reference: *ref_target.clone(),
                            span,
                        });
                    }
                    _ => {
                        ctx.add_statement(Statement::Assign {
                            target: destination.clone(),
                            source: resolved_value,
                            span,
                        });
                    }
                }
            } else if ctx.is_known_function(name) {
                // 如果是函数名，需要包装成闭包结构体以统一表示形式
                // 但普通函数和闭包的调用约定不同：
                // - 闭包: function_ptr(env_ptr, ...args)
                // - 普通函数: function(...args)
                //
                // 解决方案：创建一个wrapper lambda，它接收(env_ptr, ...args)并调用原函数(...args)

                // 获取原函数的类型信息
                let function_type = ctx.get_expr_type(expr);
                let (param_types, return_type) = match &function_type {
                    karte_hir::Type::Function {
                        params,
                        return_type,
                        ..
                    } => (params.clone(), return_type.clone()),
                    _ => {
                        // 类型未知时，从已编译的函数中获取参数数量
                        let param_count = ctx.program.functions.get(name)
                            .map(|f| f.params.len())
                            .unwrap_or(0);
                        let param_types: Vec<karte_hir::Type> = (0..param_count)
                            .map(|_| karte_hir::Type::Number)
                            .collect();
                        (param_types, Box::new(karte_hir::Type::Unknown))
                    }
                };

                // 创建wrapper lambda函数
                let wrapper_name = format!("{}$wrapper", name);
                let param_count = param_types.len();

                // wrapper的参数：__env + 原函数的参数（用通用名称）
                let mut wrapper_params = vec!["__env".to_string()];
                for i in 0..param_count {
                    wrapper_params.push(format!("__arg{}", i));
                }

                // 暂存当前函数上下文
                let original_function_name = ctx.current_function_name.clone();
                let original_block = ctx.current_block;
                let original_scopes = ctx.clone_scopes();

                // 创建wrapper函数（wrapper 参数没有类型标注）
                let wrapper_param_types: Vec<Option<karte_hir::types::Type>> =
                    wrapper_params.iter().map(|_| None).collect();
                ctx.start_function(wrapper_name.clone(), wrapper_params.clone(), wrapper_param_types);

                // 在wrapper中调用原函数，传递所有参数（除了__env）
                let wrapper_entry = ctx.current_block();
                let result_temp = ctx.new_temp();

                // 准备原函数调用的参数（跳过__env）
                let mut call_args = Vec::new();
                for i in 0..param_count {
                    let arg_name = format!("__arg{}", i);
                    if let Some(binding) = ctx.lookup_variable(&arg_name) {
                        call_args.push(binding.value.clone());
                    }
                }

                // 调用原函数
                ctx.add_statement(Statement::Call {
                    target: Some(result_temp.clone()),
                    function: Value::Function {
                        name: name.clone(),
                        ty: Some(function_type.clone()),
                    },
                    args: call_args,
                    span,
                });

                // 返回结果
                ctx.set_terminator(Terminator::Return {
                    value: Some(result_temp),
                    span,
                });

                ctx.finish_function();

                // 恢复原函数上下文
                ctx.current_function_name = original_function_name;
                ctx.current_block = original_block;
                ctx.restore_scopes(original_scopes);

                // 现在创建闭包结构体，指向wrapper而不是原函数
                let mut closure_fields = std::collections::BTreeMap::new();
                closure_fields.insert(
                    "function_ptr".to_string(),
                    Value::Function {
                        name: wrapper_name,
                        ty: Some(function_type.clone()),
                    },
                );
                closure_fields.insert("env_ptr".to_string(), Value::Number { value: 0, ty: None });

                ctx.add_statement(Statement::Assign {
                    target: destination.clone(),
                    source: Value::Struct {
                        name: "Closure".to_string(),
                        fields: closure_fields,
                        ty: Some(function_type),
                    },
                    span,
                });
            } else {
                ctx.errors.push(format!("Undefined variable: {}", name));
                return Err(ctx.errors.clone());
            }
        }

        Expr::ModuleSymbolAccess {
            module_path,
            symbol,
            ..
        } => {
            let canonical = ctx.canonical_module_symbol(module_path, symbol);
            ctx.add_statement(Statement::Assign {
                target: destination.clone(),
                source: Value::Function {
                    name: canonical,
                    ty: None,
                },
                span,
            });
        }

        Expr::BinaryOp {
            left, op, right, ..
        } => {
            let expr_ptr = expr as *const Expr as usize;

            // 检查是否为字符串连接：Add 且操作数类型为 String
            let is_string_concat = *op == karte_hir::BinaryOperator::Add
                && ctx
                    .expr_types
                    .get(&expr_ptr)
                    .map(|t| matches!(t, karte_hir::Type::String))
                    .unwrap_or(false);

            // 检查是否为字符串比较：Equal/NotEqual/Less/Greater/LessEqual/GreaterEqual 且操作数类型为 String
            // 注意：这些运算符的表达式类型是 bool，不是 String
            // 所以需要检查左操作数的类型
            let left_ty = ctx.get_expr_type(left);
            let right_ty = ctx.get_expr_type(right);
            let left_is_string = matches!(left_ty, karte_hir::Type::String);
            let is_string_eq_compare = matches!(op, karte_hir::BinaryOperator::Equal | karte_hir::BinaryOperator::NotEqual)
                && left_is_string;
            let is_string_ord_compare = matches!(op, karte_hir::BinaryOperator::Less | karte_hir::BinaryOperator::Greater | karte_hir::BinaryOperator::LessEqual | karte_hir::BinaryOperator::GreaterEqual)
                && left_is_string;

            let struct_or_enum_type = match &left_ty {
                karte_hir::Type::Struct { name, fields } => Some(OperandType::Struct {
                    name: name.clone(),
                    field_count: fields.len(),
                }),
                karte_hir::Type::Sum { .. } => Some(OperandType::TaggedUnion),
                karte_hir::Type::Float(karte_hir::types::FloatKind::F32) => {
                    Some(OperandType::Float32)
                }
                karte_hir::Type::Float(karte_hir::types::FloatKind::F64) => {
                    Some(OperandType::Float64)
                }
                _ => match &right_ty {
                    karte_hir::Type::Float(karte_hir::types::FloatKind::F32) => {
                        Some(OperandType::Float32)
                    }
                    karte_hir::Type::Float(karte_hir::types::FloatKind::F64) => {
                        Some(OperandType::Float64)
                    }
                    _ => None,
                },
            };

            if is_string_concat {
                // 字符串连接：Number 侧自动调用 to_string 转换为 string 再拼接
                let left_val = if matches!(left_ty, Type::Number) {
                    let num_val = lower_expression_to_temp(ctx, left)?;
                    let str_val = ctx.new_temp();
                    ctx.add_statement(Statement::Call {
                        target: Some(str_val.clone()),
                        function: Value::Function {
                            name: "__runtime_to_string".to_string(),
                            ty: None,
                        },
                        args: vec![num_val],
                        span,
                    });
                    str_val
                } else {
                    lower_expression_to_temp(ctx, left)?
                };

                let right_val = if matches!(right_ty, Type::Number) {
                    let num_val = lower_expression_to_temp(ctx, right)?;
                    let str_val = ctx.new_temp();
                    ctx.add_statement(Statement::Call {
                        target: Some(str_val.clone()),
                        function: Value::Function {
                            name: "__runtime_to_string".to_string(),
                            ty: None,
                        },
                        args: vec![num_val],
                        span,
                    });
                    str_val
                } else {
                    lower_expression_to_temp(ctx, right)?
                };

                ctx.add_statement(Statement::Call {
                    target: Some(destination.clone()),
                    function: Value::Function {
                        name: "__runtime_string_concat".to_string(),
                        ty: None,
                    },
                    args: vec![left_val, right_val],
                    span,
                });
            } else if is_string_eq_compare {
                // 字符串比较：调用运行时 string_equal 函数
                let left_val = lower_expression_to_temp(ctx, left)?;
                let right_val = lower_expression_to_temp(ctx, right)?;

                // 调用 string_equal 得到 0/1 结果
                let eq_result = ctx.new_temp();
                ctx.add_statement(Statement::Call {
                    target: Some(eq_result.clone()),
                    function: Value::Function {
                        name: "__runtime_string_equal".to_string(),
                        ty: None,
                    },
                    args: vec![left_val, right_val],
                    span,
                });

                if *op == karte_hir::BinaryOperator::Equal {
                    // Equal: 直接使用 string_equal 的结果 (Xor 0 = 恒等)
                    ctx.add_statement(Statement::BinaryOp {
                        target: destination.clone(),
                        left: eq_result,
                        op: MirBinaryOp::BitXor,
                        right: Value::Number { value: 0, ty: None },
                        operand_type: None,
                        span,
                    });
                } else {
                    // NotEqual: 对 string_equal 的结果取反 (Xor 1)
                    ctx.add_statement(Statement::BinaryOp {
                        target: destination.clone(),
                        left: eq_result,
                        op: MirBinaryOp::BitXor,
                        right: Value::Number { value: 1, ty: None },
                        operand_type: None,
                        span,
                    });
                }
            } else if is_string_ord_compare {
                // 字符串有序比较：调用运行时 __runtime_string_compare 函数
                // 返回 -1 (left < right), 0 (left == right), 1 (left > right)
                let left_val = lower_expression_to_temp(ctx, left)?;
                let right_val = lower_expression_to_temp(ctx, right)?;

                let cmp_result = ctx.new_temp();
                ctx.add_statement(Statement::Call {
                    target: Some(cmp_result.clone()),
                    function: Value::Function {
                        name: "__runtime_string_compare".to_string(),
                        ty: None,
                    },
                    args: vec![left_val, right_val],
                    span,
                });

                // 根据运算符类型生成比较：
                // <  : cmp_result < 0  → cmp_result == -1 (but easier: cmp_result < 0)
                // >  : cmp_result > 0
                // <= : cmp_result <= 0 → !(cmp_result > 0)
                // >= : cmp_result >= 0 → !(cmp_result < 0)
                let threshold = Value::Number { value: 0, ty: None };
                match op {
                    karte_hir::BinaryOperator::Less => {
                        ctx.add_statement(Statement::BinaryOp {
                            target: destination.clone(),
                            left: cmp_result,
                            op: MirBinaryOp::LessThan,
                            right: threshold,
                            operand_type: None,
                            span,
                        });
                    }
                    karte_hir::BinaryOperator::Greater => {
                        ctx.add_statement(Statement::BinaryOp {
                            target: destination.clone(),
                            left: cmp_result,
                            op: MirBinaryOp::GreaterThan,
                            right: threshold,
                            operand_type: None,
                            span,
                        });
                    }
                    karte_hir::BinaryOperator::LessEqual => {
                        // !(cmp > 0) = cmp <= 0
                        let gt_result = ctx.new_temp();
                        ctx.add_statement(Statement::BinaryOp {
                            target: gt_result.clone(),
                            left: cmp_result,
                            op: MirBinaryOp::GreaterThan,
                            right: threshold,
                            operand_type: None,
                            span,
                        });
                        ctx.add_statement(Statement::BinaryOp {
                            target: destination.clone(),
                            left: gt_result,
                            op: MirBinaryOp::BitXor,
                            right: Value::Number { value: 1, ty: None },
                            operand_type: None,
                            span,
                        });
                    }
                    karte_hir::BinaryOperator::GreaterEqual => {
                        // !(cmp < 0) = cmp >= 0
                        let lt_result = ctx.new_temp();
                        ctx.add_statement(Statement::BinaryOp {
                            target: lt_result.clone(),
                            left: cmp_result,
                            op: MirBinaryOp::LessThan,
                            right: threshold,
                            operand_type: None,
                            span,
                        });
                        ctx.add_statement(Statement::BinaryOp {
                            target: destination.clone(),
                            left: lt_result,
                            op: MirBinaryOp::BitXor,
                            right: Value::Number { value: 1, ty: None },
                            operand_type: None,
                            span,
                        });
                    }
                    _ => unreachable!(),
                }
            } else if matches!(op, karte_hir::BinaryOperator::LogicalAnd | karte_hir::BinaryOperator::LogicalOr) {
                // 短路求值：LogicalAnd 和 LogicalOr 需要分支控制流
                // 不能像普通二元操作那样先求值两侧再执行 op，
                // 因为 MIR BinaryOp 是三地址码，两侧必定都被求值，无法跳过右操作数的副作用。
                let left_val = lower_expression_to_temp(ctx, left)?;

                let is_and = matches!(op, karte_hir::BinaryOperator::LogicalAnd);

                // &&: left 为真 → 求值右，left 为假 → 短路为 false
                // ||: left 为真 → 短路为 true，left 为假 → 求值右
                let (right_block, shortcut_block) = if is_and {
                    (ctx.new_block(), ctx.new_block())
                } else {
                    (ctx.new_block(), ctx.new_block())
                };
                let merge_block = ctx.new_block();

                // Branch: && → then=right_block, else=shortcut(false)
                //        || → then=shortcut(true), else=right_block
                let (branch_then, branch_else) = if is_and {
                    (right_block, shortcut_block)
                } else {
                    (shortcut_block, right_block)
                };

                ctx.set_terminator(Terminator::Branch {
                    condition: left_val,
                    then_block: branch_then,
                    else_block: branch_else,
                    span,
                });

                // 保存求值左操作数后的变量绑定快照（遍历所有作用域）
                let pre_bindings: std::collections::HashMap<String, Value> = ctx
                    .scopes
                    .iter()
                    // .rev() removed for correct inner scope priority
                    .flat_map(|scope| {
                        scope.bindings.iter().map(|(k, v)| (k.clone(), v.value.clone()))
                    })
                    .collect();

                // 右操作数求值分支
                ctx.set_current_block(right_block);
                let right_val = lower_expression_to_temp(ctx, right)?;
                ctx.add_statement(Statement::Assign {
                    target: destination.clone(),
                    source: right_val,
                    span,
                });
                let actual_right_block = ctx.current_block();
                ctx.set_terminator(Terminator::Goto {
                    target: merge_block,
                    span,
                });

                // 记录右分支后的变量绑定
                let right_bindings: std::collections::HashMap<String, Value> = ctx
                    .scopes
                    .iter()
                    // .rev() removed for correct inner scope priority
                    .flat_map(|scope| {
                        scope.bindings.iter().map(|(k, v)| (k.clone(), v.value.clone()))
                    })
                    .collect();

                // 短路分支：恢复绑定到左操作数求值后的状态
                for scope in ctx.scopes.iter_mut() {
                    for (name, binding) in scope.bindings.iter_mut() {
                        if let Some(pre_val) = pre_bindings.get(name) {
                            binding.value = pre_val.clone();
                        }
                    }
                }
                ctx.set_current_block(shortcut_block);
                let shortcut_val = if is_and {
                    // && 短路：左为 false，结果 = 0
                    Value::Number { value: 0, ty: None }
                } else {
                    // || 短路：左为 true，结果 = 1
                    Value::Number { value: 1, ty: None }
                };
                ctx.add_statement(Statement::Assign {
                    target: destination.clone(),
                    source: shortcut_val,
                    span,
                });
                ctx.set_terminator(Terminator::Goto {
                    target: merge_block,
                    span,
                });

                // merge 块：为在右分支中被修改的变量插入 phi 节点
                // 短路分支不会修改变量（不执行右操作数），所以 phi 的一方是 pre_bindings
                ctx.set_current_block(merge_block);
                for (name, pre_value) in &pre_bindings {
                    let right_value = right_bindings.get(name).cloned().unwrap_or_else(|| pre_value.clone());
                    // shortcut 分支保持 pre_bindings 的值
                    let shortcut_value = pre_value.clone();

                    let right_changed = right_value != *pre_value;
                    // shortcut 分支不修改变量，所以 shortcut_changed 始终为 false
                    if right_changed {
                        // R8-2 修复：检查 incoming 值是否混合了 Reference 和非 Reference
                        let right_is_ref = matches!(&right_value, Value::Reference { .. });
                        let shortcut_is_ref = matches!(&shortcut_value, Value::Reference { .. });

                        if right_is_ref || shortcut_is_ref {
                            let right_loc = if let Value::Reference { value: ref_inner, .. } = &right_value {
                                ref_inner.as_ref().clone()
                            } else {
                                let loc = ctx.new_temp();
                                if !ctx.analysis_mode {
                                    let alloc_size = ctx.heap_alloc_size_for_value(&right_value);
                                    ctx.add_statement(Statement::HeapAlloc {
                                        target: loc.clone(),
                                        size: alloc_size,
                                        object_type: "shared_var".to_string(),
                                        span,
                                    });
                                    ctx.add_statement(Statement::Store {
                                        target: loc.clone(),
                                        value: right_value.clone(),
                                        span,
                                    });
                                }
                                loc
                            };

                            let shortcut_loc = if let Value::Reference { value: ref_inner, .. } = &shortcut_value {
                                ref_inner.as_ref().clone()
                            } else {
                                let loc = ctx.new_temp();
                                if !ctx.analysis_mode {
                                    let alloc_size = ctx.heap_alloc_size_for_value(&shortcut_value);
                                    ctx.add_statement(Statement::HeapAlloc {
                                        target: loc.clone(),
                                        size: alloc_size,
                                        object_type: "shared_var".to_string(),
                                        span,
                                    });
                                    ctx.add_statement(Statement::Store {
                                        target: loc.clone(),
                                        value: shortcut_value.clone(),
                                        span,
                                    });
                                }
                                loc
                            };

                            let phi_temp = ctx.new_temp();
                            if !ctx.analysis_mode {
                                ctx.add_statement(Statement::Phi {
                                    target: phi_temp.clone(),
                                    incoming: vec![
                                        (actual_right_block, right_loc),
                                        (shortcut_block, shortcut_loc),
                                    ],
                                    span,
                                });
                            }
                            ctx.update_variable(name, Value::Reference {
                                value: Box::new(phi_temp),
                                ty: None,
                            }, None);
                        } else {
                            // 正常情况：都不是 Reference
                            let phi_temp = ctx.new_temp();
                            if !ctx.analysis_mode {
                                ctx.add_statement(Statement::Phi {
                                    target: phi_temp.clone(),
                                    incoming: vec![
                                        (actual_right_block, right_value),
                                        (shortcut_block, shortcut_value),
                                    ],
                                    span,
                                });
                            }
                            ctx.update_variable(name, phi_temp, None);
                        }
                    }
                }
                return Ok(());
            } else {
                // 原有数字 / 浮点 / 结构体运算逻辑
                let left_val = lower_expression_to_temp(ctx, left)?;
                let right_val = lower_expression_to_temp(ctx, right)?;

                // 若 HIR 类型表缺失，根据已求值的 MIR 临时变量类型补充检测浮点运算
                let resolved_operand_type = struct_or_enum_type.clone().or_else(|| {
                    ctx.float_kind_of(left, &left_val)
                        .or_else(|| ctx.float_kind_of(right, &right_val))
                        .map(|kind| match kind {
                            karte_hir::types::FloatKind::F32
                            | karte_hir::types::FloatKind::F16
                            | karte_hir::types::FloatKind::BF16 => OperandType::Float32,
                            karte_hir::types::FloatKind::F64 => OperandType::Float64,
                        })
                });

                // 传播浮点算术结果类型到 destination 临时变量
                if let Some(op_ty) = &resolved_operand_type {
                    let result_ty = match (op_ty, op) {
                        (
                            OperandType::Float64 | OperandType::Float32,
                            karte_hir::BinaryOperator::Equal
                            | karte_hir::BinaryOperator::NotEqual
                            | karte_hir::BinaryOperator::Less
                            | karte_hir::BinaryOperator::LessEqual
                            | karte_hir::BinaryOperator::Greater
                            | karte_hir::BinaryOperator::GreaterEqual,
                        ) => Some(karte_hir::Type::Bool),
                        (OperandType::Float64, _) => {
                            Some(karte_hir::Type::Float(karte_hir::types::FloatKind::F64))
                        }
                        (OperandType::Float32, _) => {
                            Some(karte_hir::Type::Float(karte_hir::types::FloatKind::F32))
                        }
                        _ => None,
                    };
                    if let Some(rt) = result_ty {
                        ctx.record_temp_type(destination, rt);
                    }
                }

                match (&resolved_operand_type, &op) {
                    (
                        Some(OperandType::Struct { .. } | OperandType::TaggedUnion),
                        karte_hir::BinaryOperator::NotEqual,
                    ) => {
                        // struct/enum 的 != 拆解为 == 再 BitXor 1
                        // 这样 LIR 层面只需处理 Equal 的 struct/enum 值比较（不含 BitXor）
                        // BitXor 走普通数字运算路径，避免 LIR 中复杂的寄存器冲突
                        ctx.add_statement(Statement::BinaryOp {
                            target: destination.clone(),
                            left: left_val,
                            op: convert_binary_op(&karte_hir::BinaryOperator::Equal),
                            right: right_val,
                            operand_type: resolved_operand_type.clone(),
                            span,
                        });
                        // result = equal_result ^ 1 (取反)
                        let xor_temp = ctx.new_temp();
                        ctx.add_statement(Statement::BinaryOp {
                            target: xor_temp.clone(),
                            left: destination.clone(),
                            op: MirBinaryOp::BitXor,
                            right: Value::Number { value: 1, ty: None },
                            operand_type: None,
                            span,
                        });
                        ctx.add_statement(Statement::Assign {
                            target: destination.clone(),
                            source: xor_temp,
                            span,
                        });
                    }
                    _ => {
                        ctx.add_statement(Statement::BinaryOp {
                            target: destination.clone(),
                            left: left_val,
                            op: convert_binary_op(op),
                            right: right_val,
                            operand_type: resolved_operand_type,
                            span,
                        });
                    }
                }
            }
        }

        Expr::UnaryOp { op, operand, .. } => {
            let mut operand_val = lower_expression_to_temp(ctx, operand)?;
            let mut target_val = destination.clone();

            if let Some(float_kind) = ctx.float_kind_of(operand, &operand_val) {
                let fty = karte_hir::Type::Float(float_kind);
                set_value_type(&mut operand_val, fty.clone());
                set_value_type(&mut target_val, fty.clone());
                ctx.record_temp_type(destination, fty);
            }

            ctx.add_statement(Statement::UnaryOp {
                target: target_val,
                op: convert_unary_op(op),
                operand: operand_val,
                span,
            });
        }

        Expr::If {
            condition,
            then_branch,
            else_branch,
            ..
        } => {
            let condition_val = lower_expression_to_temp(ctx, condition)?;

            let then_block = ctx.new_block();
            let else_block = ctx.new_block();
            let merge_block = ctx.new_block();

            ctx.set_terminator(Terminator::Branch {
                condition: condition_val,
                then_block,
                else_block,
                span,
            });

            // 保存 if 之前的变量绑定快照（遍历所有作用域）
            let pre_if_bindings: std::collections::HashMap<String, Value> = ctx
                .scopes
                .iter()
                .flat_map(|scope| {
                    scope.bindings.iter().map(|(k, v)| (k.clone(), v.value.clone()))
                })
                .collect();

            // then 分支
            ctx.set_current_block(then_block);
            lower_expression(ctx, then_branch, destination)?;
            // 捕获实际跳转到 merge 的块（内嵌 if-else 会改变 current_block）
            let actual_then_block = ctx.current_block();
            ctx.set_terminator(Terminator::Goto {
                target: merge_block,
                span: then_branch.span(),
            });

            // 记录 then 分支后的变量绑定（遍历所有作用域）
            let then_bindings: std::collections::HashMap<String, Value> = ctx
                .scopes
                .iter()
                .flat_map(|scope| {
                    scope.bindings.iter().map(|(k, v)| (k.clone(), v.value.clone()))
                })
                .collect();

            // else 分支
            // 无论是否有 else 分支，都需要恢复绑定到 if 之前的状态
            // 否则无 else 时 else_bindings 会错误继承 then 分支的绑定
            for scope in ctx.scopes.iter_mut() {
                for (name, binding) in scope.bindings.iter_mut() {
                    if let Some(pre_val) = pre_if_bindings.get(name) {
                        binding.value = pre_val.clone();
                    }
                }
            }
            let actual_else_block;
            if let Some(else_branch) = else_branch {
                ctx.set_current_block(else_block);
                lower_expression(ctx, else_branch, destination)?;
                // 捕获实际跳转到 merge 的块
                actual_else_block = ctx.current_block();
                ctx.set_terminator(Terminator::Goto {
                    target: merge_block,
                    span: else_branch.span(),
                });
            } else {
                // 没有else分支时，else路径应该返回Unit
                actual_else_block = else_block;
                ctx.set_current_block(else_block);
                ctx.add_statement(Statement::Assign {
                    target: destination.clone(),
                    source: Value::Unit,
                    span,
                });
                ctx.set_terminator(Terminator::Goto {
                    target: merge_block,
                    span,
                });
            }

            // 记录 else 分支后的变量绑定（遍历所有作用域）
            let else_bindings: std::collections::HashMap<String, Value> = ctx
                .scopes
                .iter()
                    // .rev() removed for correct inner scope priority
                .flat_map(|scope| {
                    scope.bindings.iter().map(|(k, v)| (k.clone(), v.value.clone()))
                })
                .collect();

            // 在 merge 块中为被修改的变量插入 Phi 节点
            // 预分析模式也追踪变量变化（创建 phi temp 更新绑定），但不生成 Phi statement
            // R8-2 修复：当闭包在一个分支中捕获变量时（值变为 Reference），
            // 另一个分支的值是普通 Temp。Phi 不能直接合并不同类型，
            // 需要为 Reference 值插入 Dereference 获取实际值，
            // 并为非 Reference 值创建 shared_location 统一类型。
            // 最终 Phi 合并 shared_location 指针，变量绑定更新为 Reference。
            ctx.set_current_block(merge_block);
            for (name, pre_value) in &pre_if_bindings {
                let then_value = then_bindings.get(name).cloned().unwrap_or_else(|| pre_value.clone());
                let else_value = else_bindings.get(name).cloned().unwrap_or_else(|| pre_value.clone());

                let then_changed = then_value != *pre_value;
                let else_changed = else_value != *pre_value;

                if then_changed || else_changed {
                    // R8-2 修复：检查 incoming 值是否混合了 Reference 和非 Reference
                    let then_is_ref = matches!(&then_value, Value::Reference { .. });
                    let else_is_ref = matches!(&else_value, Value::Reference { .. });

                    if then_is_ref || else_is_ref {
                        // 至少一个分支有闭包捕获（Reference），需要统一为 shared_location
                        // 提取或创建 shared_location，Phi 合并指针
                        let then_loc = if let Value::Reference { value: ref_inner, .. } = &then_value {
                            ref_inner.as_ref().clone()
                        } else {
                            // 非Reference 值：创建 shared_location 并存储值
                            let loc = ctx.new_temp();
                            if !ctx.analysis_mode {
                                let alloc_size = ctx.heap_alloc_size_for_value(&then_value);
                                ctx.add_statement(Statement::HeapAlloc {
                                    target: loc.clone(),
                                    size: alloc_size,
                                    object_type: "shared_var".to_string(),
                                    span,
                                });
                                ctx.add_statement(Statement::Store {
                                    target: loc.clone(),
                                    value: then_value.clone(),
                                    span,
                                });
                            }
                            loc
                        };

                        let else_loc = if let Value::Reference { value: ref_inner, .. } = &else_value {
                            ref_inner.as_ref().clone()
                        } else {
                            let loc = ctx.new_temp();
                            if !ctx.analysis_mode {
                                let alloc_size = ctx.heap_alloc_size_for_value(&else_value);
                                ctx.add_statement(Statement::HeapAlloc {
                                    target: loc.clone(),
                                    size: alloc_size,
                                    object_type: "shared_var".to_string(),
                                    span,
                                });
                                ctx.add_statement(Statement::Store {
                                    target: loc.clone(),
                                    value: else_value.clone(),
                                    span,
                                });
                            }
                            loc
                        };

                        let phi_temp = ctx.new_temp();
                        if !ctx.analysis_mode {
                            ctx.add_statement(Statement::Phi {
                                target: phi_temp.clone(),
                                incoming: vec![
                                    (actual_then_block, then_loc),
                                    (actual_else_block, else_loc),
                                ],
                                span,
                            });
                        }
                        // 变量绑定更新为 Reference，指向 Phi 选出的 shared_location
                        ctx.update_variable(name, Value::Reference {
                            value: Box::new(phi_temp),
                            ty: None,
                        }, None);
                    } else {
                        // 正常情况：都不是 Reference
                        let phi_temp = ctx.new_temp();
                        if !ctx.analysis_mode {
                            ctx.add_statement(Statement::Phi {
                                target: phi_temp.clone(),
                                incoming: vec![
                                    (actual_then_block, then_value),
                                    (actual_else_block, else_value),
                                ],
                                span,
                            });
                        }
                        ctx.update_variable(name, phi_temp, None);
                    }
                }
            }
        }

        Expr::While {
            condition,
            body,
            span,
        } => {
            let loop_head = ctx.new_block();
            let loop_body = ctx.new_block();
            let loop_exit = ctx.new_block();

            // 记录循环前的块 ID
            let pre_loop_block = ctx.current_block();

            // 快照所有作用域的变量绑定（不仅仅是当前 scope）
                    // .rev() removed for correct inner scope priority
            let pre_loop_bindings: std::collections::HashMap<String, (Value, Option<OwnershipKind>)> =
                ctx.scopes
                    .iter()
                    .flat_map(|scope| scope.bindings.iter().map(|(k, v)| (k.clone(), (v.value.clone(), v.ownership))))
                    .collect();

            // === 第一步：预分析循环体，找出被更新的变量 ===
            // 推入循环上下文，使 break/continue 在预分析阶段也能正常工作
            ctx.loop_stack.push(super::types::LoopContext {
                continue_target: loop_head,
                break_target: loop_exit,
                continue_sources: Vec::new(),
                break_sources: Vec::new(),
            });
            // 预分析模式：不生成 Phi 节点，仅收集变量绑定变化
            ctx.analysis_mode = true;
            let pre_analysis_block_count = ctx.current_function_mut().basic_blocks.len();
            let saved_block = ctx.current_block();
            let saved_lambda_counter = ctx.lambda_counter;
            let analysis_block = ctx.new_block();
            ctx.set_current_block(analysis_block);
            let temp_result = ctx.new_temp();
            let _ = lower_expression(ctx, body, &temp_result);
            ctx.analysis_mode = false;
            // 恢复 lambda_counter，避免分析模式中的副作用
            ctx.lambda_counter = saved_lambda_counter;
            // 弹出预分析用的循环上下文
            ctx.loop_stack.pop();

            // 收集所有作用域中变量更新后的绑定
                    // .rev() removed for correct inner scope priority
            let post_loop_bindings: std::collections::HashMap<String, (Value, Option<OwnershipKind>)> =
                ctx.scopes
                    .iter()
                    .flat_map(|scope| scope.bindings.iter().map(|(k, v)| (k.clone(), (v.value.clone(), v.ownership))))
                    .collect();

            // 清理预分析产生的临时块（包括 if-else 创建的 then/else/merge 块）
            let all_block_ids: Vec<_> = ctx.current_function_mut().basic_blocks.keys().cloned().collect();
            let analysis_blocks: Vec<_> = all_block_ids[pre_analysis_block_count..].to_vec();
            for block_id in &analysis_blocks {
                ctx.remove_block(*block_id);
            }

            let mut updated_vars: Vec<(String, Value, Value)> = Vec::new();
            for (name, (post_value, _)) in &post_loop_bindings {
                if let Some((pre_value, _)) = pre_loop_bindings.get(name) {
                    if post_value != pre_value {
                        updated_vars.push((name.clone(), pre_value.clone(), post_value.clone()));
                    }
                }
            }

            // === 第二步：删除分析用的临时块，恢复状态 ===
            ctx.remove_block(analysis_block);
            // 恢复变量绑定到循环前的状态
            for (name, (value, ownership)) in &pre_loop_bindings {
                ctx.update_variable(name, value.clone(), *ownership);
            }

            // === 第 2.5 步：预转换结构体变量 ===
            // 对于在循环体内被闭包捕获的结构体变量，预先将其转换为 Reference，
            // 确保 loop_head Phi 能合并相同类型的值（shared_var 指针），
            // 避免迭代间 Struct VALUE 与堆指针类型不一致导致垃圾值。
            // 切换到 saved_block（循环前的块），确保堆分配语句插入到正确位置
            ctx.set_current_block(saved_block);
            let mut struct_ref_vars: std::collections::HashSet<String> = std::collections::HashSet::new();
            // 保存 struct 变量的 size（用于 HeapAlloc）
            let mut struct_sizes: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
            // 基本类型变量被闭包捕获变为 Reference 的集合
            let mut basic_ref_vars: std::collections::HashSet<String> = std::collections::HashSet::new();
            for (name, initial_value, loop_value) in &mut updated_vars {
                // 通过 scope 中的 binding.struct_name 判断是否为结构体变量
                let is_struct = ctx.scopes.iter().rev()
                    .find_map(|scope| scope.bindings.get(name))
                    .and_then(|b| b.struct_name.clone())
                    .is_some();
                // 如果初始值是 Reference，说明变量被闭包捕获
                let becomes_ref = matches!(initial_value, Value::Reference { .. }) || matches!(loop_value, Value::Reference { .. });
                if is_struct && becomes_ref {
                    // 从 scope 获取结构体名称，从 program 获取大小
                    let struct_name = ctx.scopes.iter().rev()
                        .find_map(|scope| scope.bindings.get(name))
                        .and_then(|b| b.struct_name.clone())
                        .unwrap();
                    let struct_size = ctx.program.get_struct_type(&struct_name)
                        .map(|t| t.fields.len().max(1) * 8)
                        .unwrap_or(8);
                    struct_sizes.insert(name.clone(), struct_size);

                    // 在 pre_loop_block 中插入堆分配（在 Goto loop_head 之前）
                    let heap_copy = ctx.new_temp();
                    ctx.add_statement(Statement::HeapAlloc {
                        target: heap_copy.clone(),
                        size: struct_size,
                        object_type: "struct_copy".to_string(),
                        span: *span,
                    });
                    // initial_value 是 Reference(shared_location)
                    // 结构体被闭包捕获后有双层间接：shared_var → struct_copy → struct value
                    // 需要二次 Dereference 得到实际 struct 值
                    let actual_struct_value = if let Value::Reference { value: inner, .. } = initial_value {
                        let derefed1 = ctx.new_temp();
                        ctx.add_statement(Statement::Dereference {
                            target: derefed1.clone(),
                            reference: *inner.clone(),
                            span: *span,
                        });
                        // derefed1 是 struct_copy 指针，需要再次 Dereference 得到 struct 值
                        let derefed2 = ctx.new_temp();
                        ctx.add_statement(Statement::Dereference {
                            target: derefed2.clone(),
                            reference: derefed1,
                            span: *span,
                        });
                        derefed2
                    } else {
                        initial_value.clone()
                    };
                    ctx.add_statement(Statement::Store {
                        target: heap_copy.clone(),
                        value: actual_struct_value,
                        span: *span,
                    });

                    let shared_location = ctx.new_temp();
                    ctx.add_statement(Statement::HeapAlloc {
                        target: shared_location.clone(),
                        size: 8,
                        object_type: "shared_var".to_string(),
                        span: *span,
                    });
                    ctx.add_statement(Statement::Store {
                        target: shared_location.clone(),
                        value: heap_copy,
                        span: *span,
                    });

                    // 更新 initial_value 为 Reference，Phi 将合并 shared_var 指针
                    let ref_value = Value::Reference {
                        value: Box::new(shared_location),
                        ty: None,
                    };
                    *initial_value = ref_value;
                    struct_ref_vars.insert(name.clone());
                    // 更新变量绑定
                    ctx.update_variable(name, initial_value.clone(), None);
                } else if becomes_ref {
                    // 基本类型变量被闭包捕获：Phi temp 存的是 shared_location 指针
                    // 循环结束后需要 Dereference 才能得到实际值
                    basic_ref_vars.insert(name.clone());
                }
            }
            // 这样后续 lower 循环体时会使用 phi 结果
            let mut phi_values: std::collections::HashMap<String, Value> = std::collections::HashMap::new();
            for (name, initial_value, loop_value) in &updated_vars {
                let phi_temp = ctx.new_temp();
                phi_values.insert(name.clone(), phi_temp);
                // 记录 phi 信息：(initial_value, loop_value) 用于后续生成
                // 注意：先不生成 phi 语句，等循环体 lower 后再生成
            }

            // 更新 context 中的变量绑定指向 phi temp
            // 对于预转换的结构体变量，绑定保持为 Reference(phi_temp)
            // 对于被闭包捕获的基本类型变量，Phi incoming 已经 Dereference，直接使用 phi_temp
            for (name, phi_val) in &phi_values {
                if struct_ref_vars.contains(name) {
                    ctx.update_variable(name, Value::Reference {
                        value: Box::new(phi_val.clone()),
                        ty: None,
                    }, None);
                } else {
                    ctx.update_variable(name, phi_val.clone(), None);
                }
            }
            // Jump to loop head (从 pre_loop 块)
            ctx.set_current_block(saved_block);
            ctx.set_terminator(Terminator::Goto {
                target: loop_head,
                span: *span,
            });

            // === 第四步：生成循环体（使用 phi 绑定后的 context）===
            ctx.set_current_block(loop_body);

            // 推入循环上下文（break/continue 需要）
            ctx.loop_stack.push(super::types::LoopContext {
                continue_target: loop_head,
                break_target: loop_exit,
                continue_sources: Vec::new(),
                break_sources: Vec::new(),
            });

            let temp_body_result = ctx.new_temp();
            lower_expression(ctx, body, &temp_body_result)?;
            let popped_loop_ctx = ctx.loop_stack.pop().unwrap();
            let while_continue_sources = popped_loop_ctx.continue_sources;
            let while_break_sources = popped_loop_ctx.break_sources;

            // 收集循环体中变量更新后的值（用于 phi incoming）
            // 遍历所有作用域，因为 if-else 的 phi 更新可能在内层作用域
                    // .rev() removed for correct inner scope priority
            let final_bindings: std::collections::HashMap<String, (Value, Option<OwnershipKind>)> =
                ctx.scopes
                    .iter()
                    .flat_map(|scope| {
                        scope.bindings.iter().map(|(k, v)| (k.clone(), (v.value.clone(), v.ownership)))
                    })
                    .collect();

            // R7-1 修复：对于被闭包捕获的变量（binding 变为 Reference），
            // 在 back-edge 块中插入 Dereference 获取实际值，避免 Phi incoming
            // 收到 Reference 而非数值
            let mut actual_backedge_values: std::collections::HashMap<String, Value> = std::collections::HashMap::new();
            let mut actual_continue_values: std::collections::HashMap<(String, crate::BasicBlockId), Value> = std::collections::HashMap::new();
            let mut actual_break_values: std::collections::HashMap<(String, crate::BasicBlockId), Value> = std::collections::HashMap::new();
            for (name, initial_value, _loop_value) in &updated_vars {
                // 处理 back-edge（循环体正常结束）的 Reference 值
                if let Some((final_value, _)) = final_bindings.get(name) {
                    if let Value::Reference { value: ref_target, .. } = final_value {
                        if struct_ref_vars.contains(name) {
                            // 结构体变量：提取内部 shared_var 指针，不做 Dereference
                            // （Dereference 会得到 struct_ptr，而非 struct VALUE）
                            actual_backedge_values.insert(name.clone(), ref_target.as_ref().clone());
                        } else {
                            // 基本类型变量：Dereference 获取实际值
                            let derefed = ctx.new_temp();
                            ctx.add_statement(Statement::Dereference {
                                target: derefed.clone(),
                                reference: *ref_target.clone(),
                                span: body.span(),
                            });
                            actual_backedge_values.insert(name.clone(), derefed);
                        }
                    } else if struct_ref_vars.contains(name) {
                        // 结构体变量的 back-edge 值是裸 struct 值（非 Reference）
                        // 需要包装成 shared_var 指针以匹配 Phi incoming 类型
                        // 在当前 block（可能是 break 死块或正常 block）中创建 HeapAlloc/Store
                        // 如果当前 block 不可达（break-only），这些代码不会执行，但 Phi incoming
                        // 引用了这些变量。LIR 不会为不可达 block 生成 Store。
                        let struct_val = final_value.clone();
                        let heap_alloc = ctx.new_temp();
                        ctx.add_statement(Statement::HeapAlloc {
                            target: heap_alloc.clone(),
                            size: *struct_sizes.get(name).unwrap_or(&8),
                            object_type: "struct_copy".to_string(),
                            span: *span,
                        });
                        ctx.add_statement(Statement::Store {
                            target: heap_alloc.clone(),
                            value: struct_val,
                            span: *span,
                        });
                        let shared_alloc = ctx.new_temp();
                        ctx.add_statement(Statement::HeapAlloc {
                            target: shared_alloc.clone(),
                            size: 8,
                            object_type: "shared_var".to_string(),
                            span: *span,
                        });
                        ctx.add_statement(Statement::Store {
                            target: shared_alloc.clone(),
                            value: heap_alloc,
                            span: *span,
                        });
                        actual_backedge_values.insert(name.clone(), shared_alloc);
                    }
                }
                // 处理 continue 路径的 Reference 值
                for (source_block, cont_bindings) in &while_continue_sources {
                    if let Some(cont_value) = cont_bindings.get(name) {
                        if let Value::Reference { value: ref_target, .. } = cont_value {
                            if struct_ref_vars.contains(name) {
                                // 结构体变量：提取内部 shared_var 指针，不做 Dereference
                                actual_continue_values.insert((name.clone(), *source_block), ref_target.as_ref().clone());
                            } else {
                                // 基本类型变量：Dereference 获取实际值
                                let derefed = ctx.new_temp();
                                ctx.add_statement(Statement::Dereference {
                                    target: derefed.clone(),
                                    reference: *ref_target.clone(),
                                    span: body.span(),
                                });
                                actual_continue_values.insert((name.clone(), *source_block), derefed);
                            }
                        } else if struct_ref_vars.contains(name) {
                            // 结构体变量的 continue 路径值是裸 struct 值（非 Reference）
                            // ⚠️ 必须在 continue 源块中创建 HeapAlloc/Store（不在 break 死块）
                            let saved = ctx.current_block();
                            ctx.set_current_block(*source_block);
                            let heap_alloc = ctx.new_temp();
                            ctx.add_statement(Statement::HeapAlloc {
                                target: heap_alloc.clone(),
                                size: *struct_sizes.get(name).unwrap_or(&8),
                                object_type: "struct_copy".to_string(),
                                span: body.span(),
                            });
                            ctx.add_statement(Statement::Store {
                                target: heap_alloc.clone(),
                                value: cont_value.clone(),
                                span: body.span(),
                            });
                            let shared_alloc = ctx.new_temp();
                            ctx.add_statement(Statement::HeapAlloc {
                                target: shared_alloc.clone(),
                                size: 8,
                                object_type: "shared_var".to_string(),
                                span: body.span(),
                            });
                            ctx.add_statement(Statement::Store {
                                target: shared_alloc.clone(),
                                value: heap_alloc,
                                span: body.span(),
                            });
                            ctx.set_current_block(saved);
                            actual_continue_values.insert((name.clone(), *source_block), shared_alloc);
                        }
                    }
                }
                // 处理 break 路径的 Reference 值
                for (source_block, break_bindings) in &while_break_sources {
                    if let Some(break_value) = break_bindings.get(name) {
                        if let Value::Reference { value: ref_target, .. } = break_value {
                            if struct_ref_vars.contains(name) {
                                // 结构体变量：提取内部 shared_var 指针，不做 Dereference
                                actual_break_values.insert((name.clone(), *source_block), ref_target.as_ref().clone());
                            } else {
                                // 基本类型变量：Dereference 获取实际值
                                let derefed = ctx.new_temp();
                                ctx.add_statement(Statement::Dereference {
                                    target: derefed.clone(),
                                    reference: *ref_target.clone(),
                                    span: body.span(),
                                });
                                actual_break_values.insert((name.clone(), *source_block), derefed);
                            }
                        } else if struct_ref_vars.contains(name) {
                            // 结构体变量的 break 路径值是裸 struct 值（非 Reference）
                            // ⚠️ 必须在 break 源块中创建 HeapAlloc/Store（不在 break 死块）
                            let saved = ctx.current_block();
                            ctx.set_current_block(*source_block);
                            let heap_alloc = ctx.new_temp();
                            ctx.add_statement(Statement::HeapAlloc {
                                target: heap_alloc.clone(),
                                size: *struct_sizes.get(name).unwrap_or(&8),
                                object_type: "struct_copy".to_string(),
                                span: body.span(),
                            });
                            ctx.add_statement(Statement::Store {
                                target: heap_alloc.clone(),
                                value: break_value.clone(),
                                span: body.span(),
                            });
                            let shared_alloc = ctx.new_temp();
                            ctx.add_statement(Statement::HeapAlloc {
                                target: shared_alloc.clone(),
                                size: 8,
                                object_type: "shared_var".to_string(),
                                span: body.span(),
                            });
                            ctx.add_statement(Statement::Store {
                                target: shared_alloc.clone(),
                                value: heap_alloc,
                                span: body.span(),
                            });
                            ctx.set_current_block(saved);
                            actual_break_values.insert((name.clone(), *source_block), shared_alloc);
                        }
                    }
                }
            }

            ctx.set_terminator(Terminator::Goto {
                target: loop_head,
                span: body.span(),
            });

            // 记录 Goto 终结符所在的基本块（可能是 if-else 的 merge_block）
            let loop_back_edge_block = ctx.current_block();

            // === 第五步：生成循环头（包含 phi 节点）===
            ctx.set_current_block(loop_head);

            // === 第五步：创建 phi temp ===
            // 在 pre_loop_block 中插入 basic_ref_vars 的 Dereference（避免在 loop_head 中执行）
            // 然后切回 loop_head 构建 Phi
            let mut phi_initials: std::collections::HashMap<String, Value> = std::collections::HashMap::new();
            let has_basic_ref = !basic_ref_vars.is_empty();
            if has_basic_ref {
                ctx.set_current_block(pre_loop_block);
            }
            for (name, initial_value, _loop_value) in &updated_vars {
                let phi_temp = phi_values.get(name).unwrap().clone();
                // 对于预转换的结构体变量，Phi incoming 使用 Reference 内部的 shared_var 指针
                let phi_initial = if struct_ref_vars.contains(name) {
                    if let Value::Reference { value: inner, .. } = initial_value {
                        inner.as_ref().clone()
                    } else {
                        initial_value.clone()
                    }
                } else if basic_ref_vars.contains(name) {
                    // 基本类型变量被闭包捕获：initial_value 是 Reference(shared_location)
                    // 在 pre_loop_block 中 Dereference 得到实际值
                    if let Value::Reference { value: inner, .. } = initial_value {
                        let derefed = ctx.new_temp();
                        ctx.add_statement(Statement::Dereference {
                            target: derefed.clone(),
                            reference: *inner.clone(),
                            span: body.span(),
                        });
                        derefed
                    } else {
                        initial_value.clone()
                    }
                } else {
                    initial_value.clone()
                };
                phi_initials.insert(name.clone(), phi_initial);
            }
            // 切回 loop_head 构建 Phi
            ctx.set_current_block(loop_head);

            for (name, initial_value, _loop_value) in &updated_vars {
                let phi_temp = phi_values.get(name).unwrap().clone();
                let phi_initial = phi_initials.get(name).unwrap().clone();
                // 获取循环体正常结束后的值（优先使用解引用后的值）
                let final_value = if let Some(actual) = actual_backedge_values.get(name) {
                    actual.clone()
                } else {
                    final_bindings.get(name)
                        .map(|(v, _)| v.clone())
                        .unwrap_or_else(|| phi_initial.clone())
                };
                // 构建 incoming 列表：初始值 + 正常结束值 + 所有 continue 路径的值
                let mut incoming = vec![
                    (pre_loop_block, phi_initial),
                    (loop_back_edge_block, final_value),
                ];
                // 为每个 continue 来源添加 incoming（优先使用解引用后的值）
                for (source_block, cont_bindings) in &while_continue_sources {
                    let cont_value = if let Some(actual) = actual_continue_values.get(&(name.clone(), *source_block)) {
                        actual.clone()
                    } else {
                        cont_bindings.get(name)
                            .cloned()
                            .unwrap_or_else(|| initial_value.clone())
                    };
                    incoming.push((*source_block, cont_value));
                }
                ctx.add_statement(Statement::Phi {
                    target: phi_temp,
                    incoming,
                    span: *span,
                });
            }

            // Phi 构建完成，切回 loop header
            ctx.set_current_block(loop_head);

            // 更新 context 指向 phi 结果
            // 对于预转换的结构体变量，绑定保持为 Reference(phi_temp)
            for (name, phi_val) in &phi_values {
                if struct_ref_vars.contains(name) {
                    ctx.update_variable(name, Value::Reference {
                        value: Box::new(phi_val.clone()),
                        ty: None,
                    }, None);
                } else {
                    ctx.update_variable(name, phi_val.clone(), None);
                }
            }

            // 条件求值
            let cond_val = lower_expression_to_temp(ctx, condition)?;
            ctx.set_terminator(Terminator::Branch {
                condition: cond_val,
                then_block: loop_body,
                else_block: loop_exit,
                span: condition.span(),
            });

            // === 第六步：R7-2 修复 — 处理 break 路径的 Phi 节点 ===
            // 如果有 break 路径，需要在 loop_exit 中为被修改的变量创建 Phi 节点，
            // 合并正常退出值（来自 loop_head 的 Phi temp）和 break 路径值
            if !while_break_sources.is_empty() {
                ctx.set_current_block(loop_exit);

                // 收集当前变量绑定（此时指向 loop_head 的 Phi temp）
                let normal_exit_bindings: std::collections::HashMap<String, Value> = ctx.scopes
                    .iter()
                    // .rev() removed for correct inner scope priority
                    .flat_map(|scope| scope.bindings.iter().map(|(k, v)| (k.clone(), v.value.clone())))
                    .collect();

                for (name, initial_value, _loop_value) in &updated_vars {
                    let normal_value = phi_values.get(name)
                        .map(|v| v.clone())
                        .unwrap_or_else(|| initial_value.clone());

                    // 检查是否有 break 路径的值与正常退出值不同
                    let mut need_phi = false;
                    for (source_block, break_bindings) in &while_break_sources {
                        let break_value = if let Some(actual) = actual_break_values.get(&(name.clone(), *source_block)) {
                            actual.clone()
                        } else {
                            break_bindings.get(name)
                                .cloned()
                                .unwrap_or_else(|| normal_value.clone())
                        };
                        if break_value != normal_value {
                            need_phi = true;
                            break;
                        }
                    }

                    if need_phi {
                        // 在 loop_exit 中创建 Phi 节点
                        let exit_phi_temp = ctx.new_temp();
                        // 对 struct_ref_vars：使用 shared_var 指针作为 Phi incoming
                        let normal_phi_value = if struct_ref_vars.contains(name) {
                            if let Value::Reference { value: ref_target, .. } = &normal_value {
                                ref_target.as_ref().clone()
                            } else {
                                normal_value.clone()
                            }
                        } else {
                            normal_value.clone()
                        };
                        let mut incoming = vec![
                            (loop_head, normal_phi_value),
                        ];
                        for (source_block, break_bindings) in &while_break_sources {
                            let break_value = if let Some(actual) = actual_break_values.get(&(name.clone(), *source_block)) {
                                actual.clone()
                            } else {
                                break_bindings.get(name)
                                    .cloned()
                                    .unwrap_or_else(|| normal_value.clone())
                            };
                            // 对 struct_ref_vars：处理 Phi incoming 值
                            // 如果 actual_break_values 已经有值，说明裸 struct 值已经在 break 源块中包装成 shared_var
                            // 直接使用它作为 Phi incoming，不再额外包装
                            let break_phi_value = if struct_ref_vars.contains(name) {
                                if actual_break_values.contains_key(&(name.clone(), *source_block)) {
                                    // actual_break_values 中的值已经是 shared_var，直接使用
                                    break_value.clone()
                                } else if let Value::Reference { value: ref_target, .. } = &break_value {
                                    ref_target.as_ref().clone()
                                } else {
                                    // 裸 struct 值：在 break 源块中包装成 shared_var
                                    let saved = ctx.current_block();
                                    ctx.set_current_block(*source_block);
                                    let heap_alloc = ctx.new_temp();
                                    ctx.add_statement(Statement::HeapAlloc {
                                        target: heap_alloc.clone(),
                                        size: *struct_sizes.get(name).unwrap_or(&8),
                                        object_type: "struct_copy".to_string(),
                                        span: *span,
                                    });
                                    ctx.add_statement(Statement::Store {
                                        target: heap_alloc.clone(),
                                        value: break_value,
                                        span: *span,
                                    });
                                    let shared_alloc = ctx.new_temp();
                                    ctx.add_statement(Statement::HeapAlloc {
                                        target: shared_alloc.clone(),
                                        size: 8,
                                        object_type: "shared_var".to_string(),
                                        span: *span,
                                    });
                                    ctx.add_statement(Statement::Store {
                                        target: shared_alloc.clone(),
                                        value: heap_alloc,
                                        span: *span,
                                    });
                                    ctx.set_current_block(saved);
                                    shared_alloc
                                }
                            } else {
                                break_value
                            };
                            incoming.push((*source_block, break_phi_value));
                        }
                        ctx.add_statement(Statement::Phi {
                            target: exit_phi_temp.clone(),
                            incoming,
                            span: *span,
                        });
                        // 更新变量绑定指向 loop_exit 的 Phi 结果
                        // 对 struct_ref_vars：Phi target 是 shared_var 指针，需要包装为 Reference
                        if struct_ref_vars.contains(name) {
                            ctx.update_variable(name, Value::Reference {
                                value: Box::new(exit_phi_temp),
                                ty: None,
                            }, None);
                        } else {
                            ctx.update_variable(name, exit_phi_temp, None);
                        }
                    }
                }
            }

            // Continue from exit block
            ctx.set_current_block(loop_exit);
            // while loops evaluate to Unit
            ctx.add_statement(Statement::Assign {
                target: destination.clone(),
                source: Value::Unit,
                span: *span,
            });
        }

        Expr::ForIn {
            var,
            start,
            end,
            body,
            inclusive,
            span,
        } => {
            // for var in start..end { body }
            // 展开为：
            //   let __for_start = start
            //   let __for_end = end
            //   let mut __for_var = __for_start
            //   loop {
            //       if __for_var < __for_end {
            //           let var = __for_var
            //           body         ← break → loop_exit, continue → increment_block
            //           __for_var = __for_var + 1   ← increment_block
            //       } else {
            //           break  → loop_exit
            //       }
            //   }

            let loop_head = ctx.new_block();
            let loop_body = ctx.new_block();
            let increment_block = ctx.new_block(); // 递增块（continue 的目标）
            let loop_exit = ctx.new_block();

            // 记录循环前的块 ID
            let pre_loop_block = ctx.current_block();

            // 计算 start 和 end
            let start_val = lower_expression_to_temp(ctx, start)?;
            let end_val = lower_expression_to_temp(ctx, end)?;

            // 创建循环变量 __for_var（使用递增计数器确保嵌套循环变量名唯一）
            let for_var_name = format!("__for_var_{}", ctx.lambda_counter);
            ctx.lambda_counter += 1;
            let for_var_temp = ctx.new_temp();
            ctx.add_statement(Statement::Assign {
                target: for_var_temp.clone(),
                source: start_val.clone(),
                span: *span,
            });
            ctx.bind_variable(for_var_name.clone(), for_var_temp.clone(), None);

            // 快照所有作用域的变量绑定
            let pre_loop_bindings: std::collections::HashMap<String, (Value, Option<OwnershipKind>)> =
                ctx.scopes
                    .iter()
                    // .rev() removed for correct inner scope priority
                    .flat_map(|scope| scope.bindings.iter().map(|(k, v)| (k.clone(), (v.value.clone(), v.ownership))))
                    .collect();

            // === 第一步：预分析循环体，找出被更新的变量 ===
            // 推入循环上下文，使 break/continue 在预分析阶段也能正常工作
            ctx.loop_stack.push(super::types::LoopContext {
                continue_target: increment_block,
                break_target: loop_exit,
                continue_sources: Vec::new(),
                break_sources: Vec::new(),
            });

            ctx.analysis_mode = true;
            let pre_analysis_block_count = ctx.current_function_mut().basic_blocks.len();
            let saved_block = ctx.current_block();
            let saved_lambda_counter = ctx.lambda_counter;
            let analysis_block = ctx.new_block();
            ctx.set_current_block(analysis_block);

            // 在分析块中绑定循环变量
            let analysis_var_temp = ctx.new_temp();
            ctx.bind_variable(var.clone(), analysis_var_temp, None);
            // 模拟递增
            let analysis_inc_temp = ctx.new_temp();
            ctx.add_statement(Statement::Assign {
                target: analysis_inc_temp.clone(),
                source: Value::Number { value: 1, ty: None },
                span: *span,
            });

            let temp_result = ctx.new_temp();
            let _ = lower_expression(ctx, body, &temp_result);
            ctx.analysis_mode = false;
            // 恢复 lambda_counter，避免分析模式中的副作用
            ctx.lambda_counter = saved_lambda_counter;

            // 弹出预分析用的循环上下文
            ctx.loop_stack.pop();

            // 收集所有作用域中变量更新后的绑定
            let post_loop_bindings: std::collections::HashMap<String, (Value, Option<OwnershipKind>)> =
                ctx.scopes
                    .iter()
                    // .rev() removed for correct inner scope priority
                    .flat_map(|scope| scope.bindings.iter().map(|(k, v)| (k.clone(), (v.value.clone(), v.ownership))))
                    .collect();

            // 清理预分析产生的临时块
            let all_block_ids: Vec<_> = ctx.current_function_mut().basic_blocks.keys().cloned().collect();
            let analysis_blocks: Vec<_> = all_block_ids[pre_analysis_block_count..].to_vec();
            for block_id in &analysis_blocks {
                ctx.remove_block(*block_id);
            }

            let mut updated_vars: Vec<(String, Value, Value)> = Vec::new();
            for (name, (post_value, _)) in &post_loop_bindings {
                if let Some((pre_value, _)) = pre_loop_bindings.get(name) {
                    if post_value != pre_value {
                        updated_vars.push((name.clone(), pre_value.clone(), post_value.clone()));
                    }
                }
            }

            // === 第二步：恢复状态 ===
            ctx.remove_block(analysis_block);
            for (name, (value, ownership)) in &pre_loop_bindings {
                ctx.update_variable(name, value.clone(), *ownership);
            }

            // 确保循环变量和 __for_var 在绑定中
            ctx.bind_variable(for_var_name.clone(), for_var_temp.clone(), None);

            // === 第 2.5 步：预转换结构体变量 ===
            // 对于在循环体内被闭包捕获的结构体变量，预先将其转换为 Reference，
            // 确保 loop_head Phi 能合并相同类型的值（shared_var 指针），
            // 避免迭代间 Struct VALUE 与堆指针类型不一致导致垃圾值。
            // 切换到 saved_block（循环前的块），确保堆分配语句插入到正确位置
            ctx.set_current_block(saved_block);
            let mut struct_ref_vars: std::collections::HashSet<String> = std::collections::HashSet::new();
            let mut struct_sizes: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
            let mut basic_ref_vars: std::collections::HashSet<String> = std::collections::HashSet::new();
            for (name, initial_value, loop_value) in &mut updated_vars {
                let is_struct = ctx.scopes.iter().rev()
                    .find_map(|scope| scope.bindings.get(name))
                    .and_then(|b| b.struct_name.clone())
                    .is_some();
                let becomes_ref = matches!(initial_value, Value::Reference { .. }) || matches!(loop_value, Value::Reference { .. });
                if is_struct && becomes_ref {
                    // 从 scope 获取结构体名称，从 program 获取大小
                    let struct_name = ctx.scopes.iter().rev()
                        .find_map(|scope| scope.bindings.get(name))
                        .and_then(|b| b.struct_name.clone())
                        .unwrap();
                    let struct_size = ctx.program.get_struct_type(&struct_name)
                        .map(|t| t.fields.len().max(1) * 8)
                        .unwrap_or(8);
                    struct_sizes.insert(name.clone(), struct_size);

                    // 在 pre_loop_block 中插入堆分配（在 Goto loop_head 之前）
                    let heap_copy = ctx.new_temp();
                    ctx.add_statement(Statement::HeapAlloc {
                        target: heap_copy.clone(),
                        size: struct_size,
                        object_type: "struct_copy".to_string(),
                        span: *span,
                    });
                    // initial_value 可能是 Reference(shared_location)
                    // 结构体被闭包捕获后有双层间接：shared_var → struct_copy → struct value
                    let actual_struct_value = if let Value::Reference { value: inner, .. } = initial_value {
                        let derefed1 = ctx.new_temp();
                        ctx.add_statement(Statement::Dereference {
                            target: derefed1.clone(),
                            reference: *inner.clone(),
                            span: *span,
                        });
                        let derefed2 = ctx.new_temp();
                        ctx.add_statement(Statement::Dereference {
                            target: derefed2.clone(),
                            reference: derefed1,
                            span: *span,
                        });
                        derefed2
                    } else {
                        initial_value.clone()
                    };
                    ctx.add_statement(Statement::Store {
                        target: heap_copy.clone(),
                        value: actual_struct_value,
                        span: *span,
                    });

                    let shared_location = ctx.new_temp();
                    ctx.add_statement(Statement::HeapAlloc {
                        target: shared_location.clone(),
                        size: 8,
                        object_type: "shared_var".to_string(),
                        span: *span,
                    });
                    ctx.add_statement(Statement::Store {
                        target: shared_location.clone(),
                        value: heap_copy,
                        span: *span,
                    });

                    // 更新 initial_value 为 Reference，Phi 将合并 shared_var 指针
                    let ref_value = Value::Reference {
                        value: Box::new(shared_location),
                        ty: None,
                    };
                    *initial_value = ref_value;
                    struct_ref_vars.insert(name.clone());
                    // 更新变量绑定
                    ctx.update_variable(name, initial_value.clone(), None);
                } else if becomes_ref {
                    basic_ref_vars.insert(name.clone());
                }
            }

            // === 第三步：创建 phi temp ===
            let mut phi_values: std::collections::HashMap<String, Value> = std::collections::HashMap::new();
            // __for_var 也需要 phi
            let for_var_phi = ctx.new_temp();
            phi_values.insert(for_var_name.clone(), for_var_phi.clone());

            for (name, initial_value, _loop_value) in &updated_vars {
                let phi_temp = ctx.new_temp();
                phi_values.insert(name.clone(), phi_temp);
            }

            // 更新 context 中的变量绑定指向 phi temp
            // 对于预转换的结构体变量，绑定保持为 Reference(phi_temp)
            for (name, phi_val) in &phi_values {
                if struct_ref_vars.contains(name) {
                    ctx.update_variable(name, Value::Reference {
                        value: Box::new(phi_val.clone()),
                        ty: None,
                    }, None);
                } else {
                    ctx.update_variable(name, phi_val.clone(), None);
                }
            }

            // Jump to loop head
            ctx.set_current_block(saved_block);
            ctx.set_terminator(Terminator::Goto {
                target: loop_head,
                span: *span,
            });

            // === 第四步：生成循环头（phi + 条件判断）===
            // 在 pre_loop_block 中插入 Phi initial 的 Dereference
            // 避免在 loop_head 中插入 Dereference（会在 Phi 之前执行，污染 incoming）
            let mut phi_initials: std::collections::HashMap<String, Value> = std::collections::HashMap::new();
            ctx.set_current_block(pre_loop_block);
            for (name, initial_value, _loop_value) in &updated_vars {
                let phi_initial = if struct_ref_vars.contains(name) {
                    if let Value::Reference { value: inner, .. } = initial_value {
                        inner.as_ref().clone()
                    } else {
                        initial_value.clone()
                    }
                } else if basic_ref_vars.contains(name) {
                    if let Value::Reference { value: inner, .. } = initial_value {
                        let derefed = ctx.new_temp();
                        ctx.add_statement(Statement::Dereference {
                            target: derefed.clone(),
                            reference: *inner.clone(),
                            span: *span,
                        });
                        derefed
                    } else {
                        initial_value.clone()
                    }
                } else {
                    initial_value.clone()
                };
                phi_initials.insert(name.clone(), phi_initial);
            }

            // 切到 loop_head 添加 Phi 节点
            ctx.set_current_block(loop_head);

            // Phi 节点（用户变量）
            for (name, _initial_value, _loop_value) in &updated_vars {
                let phi_temp = phi_values.get(name).unwrap().clone();
                let phi_initial = phi_initials.get(name).unwrap().clone();
                // back edge 的值稍后填入（先占位，第五步更新）
                ctx.add_statement(Statement::Phi {
                    target: phi_temp,
                    incoming: vec![
                        (pre_loop_block, phi_initial.clone()),
                        // 占位：increment_block 的值在循环体生成后更新
                        (increment_block, phi_initial),
                    ],
                    span: *span,
                });
            }
            // __for_var 的 phi（同样先占位）
            ctx.add_statement(Statement::Phi {
                target: for_var_phi.clone(),
                incoming: vec![
                    (pre_loop_block, for_var_temp.clone()),
                    (increment_block, for_var_temp.clone()),
                ],
                span: *span,
            });

            // 更新 context 中所有被循环修改的变量指向 phi 结果
            // 对于预转换的结构体变量，绑定保持为 Reference(phi_temp)
            for (name, phi_val) in &phi_values {
                if struct_ref_vars.contains(name) {
                    ctx.update_variable(name, Value::Reference {
                        value: Box::new(phi_val.clone()),
                        ty: None,
                    }, None);
                } else {
                    ctx.update_variable(name, phi_val.clone(), None);
                }
            }

            // 条件: __for_var < end (exclusive) 或 __for_var <= end (inclusive)
            let for_var_phi_val = phi_values.get(&for_var_name).unwrap().clone();
            let end_val_in_header = lower_expression_to_temp(ctx, end)?;
            let cond_temp = ctx.new_temp();
            let cmp_op = if *inclusive {
                crate::BinaryOperator::LessEqual
            } else {
                crate::BinaryOperator::LessThan
            };
            ctx.add_statement(Statement::BinaryOp {
                op: cmp_op,
                left: for_var_phi_val,
                right: end_val_in_header,
                target: cond_temp.clone(),
                operand_type: None,
                span: *span,
            });

            ctx.set_terminator(Terminator::Branch {
                condition: cond_temp,
                then_block: loop_body,
                else_block: loop_exit,
                span: *span,
            });

            // === 第五步：生成循环体 ===
            ctx.set_current_block(loop_body);

            // 在循环体内绑定用户变量 = __for_var 的 phi 值
            let user_var_temp = ctx.new_temp();
            ctx.add_statement(Statement::Assign {
                target: user_var_temp.clone(),
                source: for_var_phi.clone(),
                span: *span,
            });
            ctx.bind_variable(var.clone(), user_var_temp.clone(), None);

            // 推入循环上下文（break/continue 需要）
            // continue → increment_block（确保递增不会跳过）
            // break → loop_exit
            ctx.loop_stack.push(super::types::LoopContext {
                continue_target: increment_block,
                break_target: loop_exit,
                continue_sources: Vec::new(),
                break_sources: Vec::new(),
            });

            // 🔧 保存 struct_ref_vars 在循环体 lowering 前的正确 Reference 值。
            // ⚠️ 使用不带 .rev() 的迭代顺序（内层 scope 优先），避免外层 scope 覆盖内层 scope 的值。
            // 这与 pre_loop_bindings 的收集方式一致（inner scope priority）。
            let saved_struct_ref_values: std::collections::HashMap<String, Value> =
                ctx.scopes.iter()
                    .flat_map(|scope| scope.bindings.iter())
                    .filter(|(name, _)| struct_ref_vars.contains(name.as_str()))
                    .filter_map(|(name, binding)| {
                        if let Value::Reference { value: ref_target, .. } = &binding.value {
                            Some((name.clone(), ref_target.as_ref().clone()))
                        } else {
                            None
                        }
                    })
                    .collect();

            let temp_body_result = ctx.new_temp();
            lower_expression(ctx, body, &temp_body_result)?;
            let popped_for_ctx = ctx.loop_stack.pop().unwrap();
            let for_continue_sources = popped_for_ctx.continue_sources;
            let for_break_sources = popped_for_ctx.break_sources;

            // 收集循环体正常结束后的变量绑定
            let normal_end_bindings: std::collections::HashMap<String, (Value, Option<OwnershipKind>)> =
                ctx.scopes
                    .iter()
                    // .rev() removed for correct inner scope priority
                    .flat_map(|scope| {
                        scope.bindings.iter().map(|(k, v)| (k.clone(), (v.value.clone(), v.ownership)))
                    })
                    .collect();

            // 循环体正常结束 → 跳转到 increment_block
            ctx.set_terminator(Terminator::Goto {
                target: increment_block,
                span: body.span(),
            });

            // 记录循环体正常结束的块（用于 increment_block 的 phi）
            let normal_end_block = ctx.current_block();

            // 在 normal_end_block 中为 struct_ref_vars 包装 struct 值
            // 不能在 increment_block 中包装，因为 continue 路径不会经过 normal_end_block
            let mut wrapped_normal_values: std::collections::HashMap<String, Value> = std::collections::HashMap::new();
            ctx.set_current_block(normal_end_block);
            for (name, _initial_value, _loop_value) in &updated_vars {
                if struct_ref_vars.contains(name) {
                    let normal_value = normal_end_bindings.get(name)
                        .map(|(v, _)| v.clone())
                        .unwrap_or_else(|| _initial_value.clone());
                    let wrapped = if let Value::Reference { value: ref_target, .. } = &normal_value {
                        ref_target.as_ref().clone()
                    } else if let Some(Value::Reference { value: ref_target, .. }) = saved_struct_ref_values.get(name) {
                        ref_target.as_ref().clone()
                    } else {
                        // struct 值需要包装成 shared_var 指针
                        let heap_alloc = ctx.new_temp();
                        ctx.add_statement(Statement::HeapAlloc {
                            target: heap_alloc.clone(),
                            size: *struct_sizes.get(name).unwrap_or(&8),
                            object_type: "struct_copy".to_string(),
                            span: *span,
                        });
                        ctx.add_statement(Statement::Store {
                            target: heap_alloc.clone(),
                            value: normal_value,
                            span: *span,
                        });
                        let shared_alloc = ctx.new_temp();
                        ctx.add_statement(Statement::HeapAlloc {
                            target: shared_alloc.clone(),
                            size: 8,
                            object_type: "shared_var".to_string(),
                            span: *span,
                        });
                        ctx.add_statement(Statement::Store {
                            target: shared_alloc.clone(),
                            value: heap_alloc,
                            span: *span,
                        });
                        shared_alloc
                    };
                    wrapped_normal_values.insert(name.clone(), wrapped.clone());
                        if name == "a" {
                        }
                }
            }

            // === 第六步：生成递增块 ===
            ctx.set_current_block(increment_block);

            // 如果有 continue 路径，需要在 increment_block 中为用户变量添加 phi
            // 合并正常结束路径和 continue 路径的变量值
            let mut inc_phi_values: std::collections::HashMap<String, Value> = std::collections::HashMap::new();

            // ForArray 关键修复：为每个 continue 源块的 struct_ref_vars 预创建 wrapped 值
            // 不能在 increment_block 中创建 HeapAlloc/Store（MIR block 顺序问题），
            // 必须在对应的 continue 源块中创建
            let mut wrapped_continue_values: std::collections::HashMap<(BasicBlockId, String), Value> = std::collections::HashMap::new();
            {
                let saved_block = ctx.current_block();
                for (source_block, cont_bindings) in &for_continue_sources {
                    ctx.set_current_block(*source_block);
                    for (name, _initial_value, _loop_value) in &updated_vars {
                        if struct_ref_vars.contains(name) {
                            if let Some(cont_val) = cont_bindings.get(name).cloned() {
                                // 如果是 Reference，提取 ref_target（不需要包装）
                                if let Value::Reference { value: ref_target, .. } = cont_val {
                                    wrapped_continue_values.insert((*source_block, name.clone()), ref_target.as_ref().clone());
                                } else {
                                    // 裸 struct 值：需要包装成 shared_var
                                    let heap_alloc = ctx.new_temp();
                                    ctx.add_statement(Statement::HeapAlloc {
                                        target: heap_alloc.clone(),
                                        size: *struct_sizes.get(name).unwrap_or(&8),
                                        object_type: "struct_copy".to_string(),
                                        span: *span,
                                    });
                                    ctx.add_statement(Statement::Store {
                                        target: heap_alloc.clone(),
                                        value: cont_val.clone(),
                                        span: *span,
                                    });
                                    let shared_alloc = ctx.new_temp();
                                    ctx.add_statement(Statement::HeapAlloc {
                                        target: shared_alloc.clone(),
                                        size: 8,
                                        object_type: "shared_var".to_string(),
                                        span: *span,
                                    });
                                    ctx.add_statement(Statement::Store {
                                        target: shared_alloc.clone(),
                                        value: heap_alloc,
                                        span: *span,
                                    });
                                    wrapped_continue_values.insert((*source_block, name.clone()), shared_alloc);
                                }
                            }
                        }
                    }
                }
                ctx.set_current_block(saved_block);
            }

            if !for_continue_sources.is_empty() {
                for (name, _initial_value, _loop_value) in &updated_vars {
                    let inc_phi_temp = ctx.new_temp();
                    // 正常结束路径的值
                    let normal_value = if let Some(wrapped) = wrapped_normal_values.get(name) {
                        wrapped.clone()
                    } else {
                        normal_end_bindings.get(name)
                            .map(|(v, _)| v.clone())
                            .unwrap_or_else(|| _initial_value.clone())
                    };
                    // 对 struct_ref_vars 已在 normal_end_block 中包装
                    // 对基本类型 Reference：Dereference 获取实际值
                    let normal_value = if struct_ref_vars.contains(name) {
                        normal_value // 已包装
                    } else if let Value::Reference { value: ref_target, .. } = &normal_value {
                        let derefed = ctx.new_temp();
                        ctx.add_statement(Statement::Dereference {
                            target: derefed.clone(),
                            reference: *ref_target.clone(),
                            span: *span,
                        });
                        derefed
                    } else {
                        normal_value
                    };
                    // 构建 incoming：正常结束块 + 所有 continue 来源块
                    let mut incoming = vec![(normal_end_block, normal_value)];
                    for (source_block, cont_bindings) in &for_continue_sources {
                        let cont_value = cont_bindings.get(name)
                            .cloned()
                            .unwrap_or_else(|| _initial_value.clone());
                        // 处理 Reference 值
                        let cont_value = if struct_ref_vars.contains(name) {
                            if let Some(wrapped) = wrapped_continue_values.get(&(*source_block, name.clone())) {
                                wrapped.clone()
                            } else if let Value::Reference { value: ref_target, .. } = &cont_value {
                                ref_target.as_ref().clone()
                            } else {
                                cont_value
                            }
                        } else if let Value::Reference { value: ref_target, .. } = &cont_value {
                            // 基本类型变量：Dereference 获取实际值
                            let derefed = ctx.new_temp();
                            ctx.add_statement(Statement::Dereference {
                                target: derefed.clone(),
                                reference: *ref_target.clone(),
                                span: *span,
                            });
                            derefed
                        } else {
                            cont_value
                        };
                        incoming.push((*source_block, cont_value));
                    }
                    ctx.add_statement(Statement::Phi {
                        target: inc_phi_temp.clone(),
                        incoming,
                        span: *span,
                    });
                    inc_phi_values.insert(name.clone(), inc_phi_temp.clone());
                    // 对 struct_ref_vars：保持变量为 Reference 包装
                    if struct_ref_vars.contains(name) {
                        ctx.update_variable(name, Value::Reference {
                            value: Box::new(inc_phi_temp),
                            ty: None,
                        }, None);
                    } else {
                        ctx.update_variable(name, inc_phi_temp, None);
                    }
                }
            }

            // 递增 __for_var = __for_var + 1
            let inc_temp = lower_expression_to_temp(ctx, &Expr::BinaryOp {
                left: Box::new(Expr::Identifier {
                    name: for_var_name.clone(),
                    span: *span,
                }),
                op: karte_hir::BinaryOperator::Add,
                right: Box::new(Expr::Number { value: 1, span: *span }),
                span: *span,
            })?;
            ctx.update_variable(&for_var_name, inc_temp.clone(), None);

            // 收集 increment_block 中所有变量更新后的值（用于修正 loop_head 的 phi）
            let final_bindings: std::collections::HashMap<String, (Value, Option<OwnershipKind>)> =
                ctx.scopes
                    .iter()
                    // .rev() removed for correct inner scope priority
                    .flat_map(|scope| {
                        scope.bindings.iter().map(|(k, v)| (k.clone(), (v.value.clone(), v.ownership)))
                    })
                    .collect();

            // R8-1 修复：对被闭包捕获的变量（binding 变为 Reference），
            // 在 increment_block 中插入 Dereference 获取实际值，避免 Phi incoming
            // 收到 Reference 而非数值
            // 对于预转换的结构体变量，直接提取 Reference 内部的 shared_var 指针，
            // 不做 Dereference（因为 Dereference 会得到 struct_ptr，而非 struct VALUE）
            let mut actual_backedge_values: std::collections::HashMap<String, Value> = std::collections::HashMap::new();
            for (name, _initial_value, _loop_value) in &updated_vars {
                // 处理正常结束路径的 Reference 值
                if let Some((final_value, _)) = final_bindings.get(name) {
                    if let Value::Reference { value: ref_target, .. } = final_value {
                        if struct_ref_vars.contains(name) {
                            // 结构体变量：提取内部 shared_var 指针，不做 Dereference
                            actual_backedge_values.insert(name.clone(), ref_target.as_ref().clone());
                        } else {
                            // 基本类型变量：Dereference 获取实际值
                            let derefed = ctx.new_temp();
                            ctx.add_statement(Statement::Dereference {
                                target: derefed.clone(),
                                reference: *ref_target.clone(),
                                span: body.span(),
                            });
                            actual_backedge_values.insert(name.clone(), derefed);
                        }
                    } else if struct_ref_vars.contains(name) {
                        // 结构体变量的 back-edge 值是 struct 值（非 Reference）
                        //
                        // ⚠️ for-in 关键修复：不在 increment_block 中重新包装 struct 值。
                        // MIR block 顺序中 increment_block (bb3) 在 loop body (bb12) 之前，
                        // LIR 按此顺序处理。在 increment_block 中创建的 HeapAlloc/Store
                        // 会引用 loop body 中定义的变量，第一次迭代时这些变量未初始化。
                        //
                        // 修复：使用 wrapped_normal_values 中已创建的 shared_var。
                        // wrapped_normal_values 在 normal_end_block (bb12) 中执行，
                        // 已创建了正确的 HeapAlloc + Store + shared_var。
                        // 使用这个 shared_var 作为 Phi back-edge incoming。
                        if let Some(wrapped) = wrapped_normal_values.get(name) {
                            actual_backedge_values.insert(name.clone(), wrapped.clone());
                        }
                    }
                }

            }

            // 递增块 → loop_head
            ctx.set_terminator(Terminator::Goto {
                target: loop_head,
                span: *span,
            });

            // === 第七步：修正 loop_head 中 phi 的 back-edge incoming 值 ===
            // 遍历 loop_head 的语句，找到占位的 phi 节点，用实际值替换
            // 使用 R8-1 修复后的解引用值（如果变量被闭包捕获）
            let loop_head_block = ctx.current_function_mut().basic_blocks.get_mut(&loop_head).unwrap();
            for stmt in &mut loop_head_block.statements {
                if let Statement::Phi { target, incoming, .. } = stmt {
                    // 找到 increment_block 对应的 incoming，用实际值替换
                    for (block, value) in incoming.iter_mut() {
                        if *block == increment_block {
                            // 查找 target 对应的变量名
                            if *target == for_var_phi {
                                // __for_var 的 phi back edge
                                *value = final_bindings.get(&for_var_name)
                                    .map(|(v, _)| v.clone())
                                    .unwrap_or_else(|| for_var_temp.clone());
                            } else {
                                // 用户变量的 phi back edge
                                // 通过 phi_values 反查变量名
                                let var_name = phi_values.iter()
                                    .find(|(_, v)| **v == *target)
                                    .map(|(k, _)| k.clone());
                                if let Some(name) = var_name {
                                    // R8-1 修复：优先使用解引用后的值
                                    if let Some(actual) = actual_backedge_values.get(&name) {
                                        *value = actual.clone();
                                    } else {
                                        *value = final_bindings.get(&name)
                                            .map(|(v, _)| v.clone())
                                            .unwrap_or_else(|| {
                                                pre_loop_bindings.get(&name)
                                                    .map(|(v, _)| v.clone())
                                                    .unwrap_or_else(|| value.clone())
                                            });
                                    }
                                }
                            }
                        }
                    }

                }
            }

            // 修复 R12-1：恢复变量绑定指向 loop_head 的 phi temp
            // 循环体 lowering 可能修改了绑定（包括 break 后死块中的赋值），
            // 需要恢复到 phi temp 以确保 break phi 和循环后的代码使用正确的值。
            // 这与 while 循环在 line 822-833 的逻辑对应。
            for (name, phi_val) in &phi_values {
                if struct_ref_vars.contains(name) {
                    ctx.update_variable(name, Value::Reference {
                        value: Box::new(phi_val.clone()),
                        ty: None,
                    }, None);
                } else {
                    ctx.update_variable(name, phi_val.clone(), None);
                }
            }

            // === for_in_actual_break_values 预处理 ===
            // 对 struct_ref_vars 的 break 路径值提取 ref_target，
            // 如果和 wrapped_normal_values 中的 ref_target 相同（都来自同一个 shared_var），
            // 则不需要 exit Phi
            let mut for_in_actual_break_values: std::collections::HashMap<(String, crate::BasicBlockId), Value> = std::collections::HashMap::new();
            if !for_break_sources.is_empty() && !struct_ref_vars.is_empty() {
                for (source_block, break_bindings) in &for_break_sources {
                    for (name, _initial_value, _loop_value) in updated_vars.iter() {
                        if let Some(break_value) = break_bindings.get(name) {
                            if let Value::Reference { value: ref_target, .. } = break_value {
                                if struct_ref_vars.contains(name) {
                                    // 🔧 始终使用 break_bindings 中的实际 ref_target，
                                    // 而非 saved_struct_ref_values（外层 header phi temp）。
                                    // 嵌套循环中内层循环会更新 s 的 shared_var，
                                    // break 值的 ref_target 是内层循环的最新结果，
                                    // 而 saved 值是外层 header phi（已过时）。
                                    for_in_actual_break_values.insert((name.clone(), *source_block), ref_target.as_ref().clone());
                                }
                            }
                        }
                    }
                }
            }

            // R7-2 修复：处理 for-in 循环 break 路径的 Phi 节点
            if !for_break_sources.is_empty() {
                ctx.set_current_block(loop_exit);

                for (name, _initial_value, _loop_value) in &updated_vars {
                    // for-in 的正常退出值来自 increment Phi 的 shared_var ptr
                    let normal_value = if let Some(wrapped) = wrapped_normal_values.get(name) {
                        wrapped.clone()
                    } else {
                        phi_values.get(name)
                            .map(|v| v.clone())
                            .unwrap_or_else(|| _initial_value.clone())
                    };

                    // 检查是否有 break 路径值与正常退出值不同
                    let mut need_phi = false;
                    for (source_block, break_bindings) in &for_break_sources {
                        let break_value = if let Some(actual) = for_in_actual_break_values.get(&(name.clone(), *source_block)) {
                            actual.clone()
                        } else {
                            let bv = break_bindings.get(name)
                                .cloned()
                                .unwrap_or_else(|| normal_value.clone());
                            bv
                        };
                        if break_value != normal_value {
                            need_phi = true;
                            break;
                        }
                    }

                    if need_phi {
                        let exit_phi_temp = ctx.new_temp();
                        // 对 struct_ref_vars：提取 shared_location 指针作为 Phi incoming
                        let normal_phi_value = if struct_ref_vars.contains(name) {
                            if let Value::Reference { value: ref_target, .. } = &normal_value {
                                ref_target.as_ref().clone()
                            } else {
                                normal_value.clone()
                            }
                        } else {
                            normal_value.clone()
                        };
                        let mut incoming = vec![
                            (loop_head, normal_phi_value),
                        ];
                        for (source_block, break_bindings) in &for_break_sources {
                            // 🔧 修复：对 struct_ref_vars 使用 for_in_actual_break_values 提取的 ref_target
                            let break_value = if let Some(actual) = for_in_actual_break_values.get(&(name.clone(), *source_block)) {
                                Value::Reference { value: Box::new(actual.clone()), ty: None }
                            } else {
                                break_bindings.get(name)
                                    .cloned()
                                    .unwrap_or_else(|| normal_value.clone())
                            };
                            // 对 struct_ref_vars：提取 shared_location 指针
                            let break_phi_value = if struct_ref_vars.contains(name) {
                                if let Value::Reference { value: ref_target, .. } = &break_value {
                                    ref_target.as_ref().clone()
                                } else {
                                    // struct 值需要在 break 源块中包装成 shared_var
                                    // ⚠️ 关键修复：不能在 loop_exit block 中创建 HeapAlloc/Store，
                                    // 因为 exit Phi 的 incoming 值必须来自 predecessor block。
                                    // LIR 在 predecessor terminator 之前生成 Store64，
                                    // 如果 incoming 是 Phi 所在 block 的变量 → SIGSEGV
                                    let saved = ctx.current_block();
                                    ctx.set_current_block(*source_block);
                                    let heap_alloc = ctx.new_temp();
                                    ctx.add_statement(Statement::HeapAlloc {
                                        target: heap_alloc.clone(),
                                        size: *struct_sizes.get(name).unwrap_or(&8),
                                        object_type: "struct_copy".to_string(),
                                        span: *span,
                                    });
                                    ctx.add_statement(Statement::Store {
                                        target: heap_alloc.clone(),
                                        value: break_value,
                                        span: *span,
                                    });
                                    let shared_alloc = ctx.new_temp();
                                    ctx.add_statement(Statement::HeapAlloc {
                                        target: shared_alloc.clone(),
                                        size: 8,
                                        object_type: "shared_var".to_string(),
                                        span: *span,
                                    });
                                    ctx.add_statement(Statement::Store {
                                        target: shared_alloc.clone(),
                                        value: heap_alloc,
                                        span: *span,
                                    });
                                    ctx.set_current_block(saved);
                                    shared_alloc
                                }
                            } else {
                                break_value
                            };
                            incoming.push((*source_block, break_phi_value));
                        }
                        ctx.add_statement(Statement::Phi {
                            target: exit_phi_temp.clone(),
                            incoming,
                            span: *span,
                        });
                        // 对 struct_ref_vars：结果包装为 Reference
                        if struct_ref_vars.contains(name) {
                            ctx.update_variable(name, Value::Reference {
                                value: Box::new(exit_phi_temp),
                                ty: None,
                            }, None);
                        } else {
                            ctx.update_variable(name, exit_phi_temp, None);
                        }
                    } else if struct_ref_vars.contains(name) {
                        // 🔧 即使不需要 exit Phi，也要更新 struct_ref_vars 的绑定。
                        // phi_values 恢复将绑定设为外层 header phi temp，
                        // 但 break 路径上 header phi 已过时（被内层循环更新了）。
                        // normal_value 来自 wrapped_normal_values（指向正确的 shared_var temp），
                        // 需要包装为 Reference 更新绑定。
                        ctx.update_variable(name, Value::Reference {
                            value: Box::new(normal_value),
                            ty: None,
                        }, None);
                    }
                }
            }

            // Continue from exit block
            ctx.set_current_block(loop_exit);
            ctx.add_statement(Statement::Assign {
                target: destination.clone(),
                source: Value::Unit,
                span: *span,
            });
        }

        Expr::ForArray { var, array, body, span } => {
            // 数组遍历 for item in arr { body }
            // 展开为：
            //   let __arr = arr
            //   let __len = *__arr (解引用首8字节获取长度)
            //   let mut __for_idx = 0
            //   loop {
            //       if __for_idx < __len {
            //           let item = arr[__idx]  (数组下标访问)
            //           body
            //           __for_idx = __for_idx + 1
            //       } else {
            //           break
            //       }
            //   }

            let loop_head = ctx.new_block();
            let loop_body = ctx.new_block();
            let increment_block = ctx.new_block();
            let loop_exit = ctx.new_block();

            let pre_loop_block = ctx.current_block();

            // 预计算数组表达式
            let array_value = lower_expression_to_temp(ctx, array)?;

            // 获取数组长度: 解引用首8字节
            let arr_len = ctx.new_temp();
            ctx.add_statement(Statement::Dereference {
                target: arr_len.clone(),
                reference: array_value.clone(),
                span: *span,
            });

            // 创建循环计数器 __for_idx
            let for_idx_name = format!("__for_idx_{}", ctx.lambda_counter);
            ctx.lambda_counter += 1;
            let for_idx_temp = ctx.new_temp();
            ctx.add_statement(Statement::Assign {
                target: for_idx_temp.clone(),
                source: Value::Number { value: 0, ty: None },
                span: *span,
            });
            ctx.bind_variable(for_idx_name.clone(), for_idx_temp.clone(), None);

            // 快照所有作用域的变量绑定
            let pre_loop_bindings: std::collections::HashMap<String, (Value, Option<OwnershipKind>)> =
                ctx.scopes
                    .iter()
                    // .rev() removed for correct inner scope priority
                    .flat_map(|scope| scope.bindings.iter().map(|(k, v)| (k.clone(), (v.value.clone(), v.ownership))))
                    .collect();

            // === 第一步：预分析循环体，找出被更新的变量 ===
            ctx.loop_stack.push(super::types::LoopContext {
                continue_target: increment_block,
                break_target: loop_exit,
                continue_sources: Vec::new(),
                break_sources: Vec::new(),
            });

            ctx.analysis_mode = true;
            let pre_analysis_block_count = ctx.current_function_mut().basic_blocks.len();
            let saved_block = ctx.current_block();
            let saved_lambda_counter = ctx.lambda_counter;
            let analysis_block = ctx.new_block();
            ctx.set_current_block(analysis_block);

            // 在分析块中绑定循环变量（占位）
            let analysis_var_temp = ctx.new_temp();
            ctx.bind_variable(var.clone(), analysis_var_temp, None);
            // 模拟递增
            let analysis_inc_temp = ctx.new_temp();
            ctx.add_statement(Statement::Assign {
                target: analysis_inc_temp.clone(),
                source: Value::Number { value: 1, ty: None },
                span: *span,
            });

            let temp_result = ctx.new_temp();
            let _ = lower_expression(ctx, body, &temp_result);
            ctx.analysis_mode = false;
            // 恢复 lambda_counter，避免分析模式中的副作用
            ctx.lambda_counter = saved_lambda_counter;

            ctx.loop_stack.pop();

            let post_loop_bindings: std::collections::HashMap<String, (Value, Option<OwnershipKind>)> =
                ctx.scopes
                    .iter()
                    // .rev() removed for correct inner scope priority
                    .flat_map(|scope| scope.bindings.iter().map(|(k, v)| (k.clone(), (v.value.clone(), v.ownership))))
                    .collect();

            let all_block_ids: Vec<_> = ctx.current_function_mut().basic_blocks.keys().cloned().collect();
            let analysis_blocks: Vec<_> = all_block_ids[pre_analysis_block_count..].to_vec();
            for block_id in &analysis_blocks {
                ctx.remove_block(*block_id);
            }

            let mut updated_vars: Vec<(String, Value, Value)> = Vec::new();
            for (name, (post_value, _)) in &post_loop_bindings {
                if let Some((pre_value, _)) = pre_loop_bindings.get(name) {
                    if post_value != pre_value {
                        updated_vars.push((name.clone(), pre_value.clone(), post_value.clone()));
                    }
                }
            }

            // === 第二步：恢复状态 ===
            ctx.remove_block(analysis_block);
            for (name, (value, ownership)) in &pre_loop_bindings {
                ctx.update_variable(name, value.clone(), *ownership);
            }
            ctx.bind_variable(for_idx_name.clone(), for_idx_temp.clone(), None);

            // === 第 2.5 步：预转换结构体变量 ===
            ctx.set_current_block(saved_block);
            let mut struct_ref_vars: std::collections::HashSet<String> = std::collections::HashSet::new();
            let mut struct_sizes: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
            let mut basic_ref_vars: std::collections::HashSet<String> = std::collections::HashSet::new();
            for (name, initial_value, loop_value) in &mut updated_vars {
                let is_struct = ctx.scopes.iter().rev()
                    .find_map(|scope| scope.bindings.get(name))
                    .and_then(|b| b.struct_name.clone())
                    .is_some();
                let becomes_ref = matches!(initial_value, Value::Reference { .. }) || matches!(loop_value, Value::Reference { .. });
                if is_struct && becomes_ref {
                    let struct_name = ctx.scopes.iter().rev()
                        .find_map(|scope| scope.bindings.get(name))
                        .and_then(|b| b.struct_name.clone())
                        .unwrap();
                    let struct_size = ctx.program.get_struct_type(&struct_name)
                        .map(|t| t.fields.len().max(1) * 8)
                        .unwrap_or(8);
                    struct_sizes.insert(name.clone(), struct_size);

                    let heap_copy = ctx.new_temp();
                    ctx.add_statement(Statement::HeapAlloc {
                        target: heap_copy.clone(),
                        size: struct_size,
                        object_type: "struct_copy".to_string(),
                        span: *span,
                    });
                    // initial_value 可能是 Reference(shared_location)
                    // 结构体被闭包捕获后有双层间接：shared_var → struct_copy → struct value
                    let actual_struct_value = if let Value::Reference { value: inner, .. } = initial_value {
                        let derefed1 = ctx.new_temp();
                        ctx.add_statement(Statement::Dereference {
                            target: derefed1.clone(),
                            reference: *inner.clone(),
                            span: *span,
                        });
                        let derefed2 = ctx.new_temp();
                        ctx.add_statement(Statement::Dereference {
                            target: derefed2.clone(),
                            reference: derefed1,
                            span: *span,
                        });
                        derefed2
                    } else {
                        initial_value.clone()
                    };
                    ctx.add_statement(Statement::Store {
                        target: heap_copy.clone(),
                        value: actual_struct_value,
                        span: *span,
                    });

                    let shared_location = ctx.new_temp();
                    ctx.add_statement(Statement::HeapAlloc {
                        target: shared_location.clone(),
                        size: 8,
                        object_type: "shared_var".to_string(),
                        span: *span,
                    });
                    ctx.add_statement(Statement::Store {
                        target: shared_location.clone(),
                        value: heap_copy,
                        span: *span,
                    });

                    let ref_value = Value::Reference {
                        value: Box::new(shared_location),
                        ty: None,
                    };
                    *initial_value = ref_value;
                    struct_ref_vars.insert(name.clone());
                    ctx.update_variable(name, initial_value.clone(), None);
                } else if becomes_ref {
                    basic_ref_vars.insert(name.clone());
                }
            }

            // === 第三步：创建 phi temp ===
            let mut phi_values: std::collections::HashMap<String, Value> = std::collections::HashMap::new();
            let for_idx_phi = ctx.new_temp();
            phi_values.insert(for_idx_name.clone(), for_idx_phi.clone());

            for (name, initial_value, _loop_value) in &updated_vars {
                let phi_temp = ctx.new_temp();
                phi_values.insert(name.clone(), phi_temp);
            }

            for (name, phi_val) in &phi_values {
                if struct_ref_vars.contains(name) {
                    ctx.update_variable(name, Value::Reference {
                        value: Box::new(phi_val.clone()),
                        ty: None,
                    }, None);
                } else {
                    ctx.update_variable(name, phi_val.clone(), None);
                }
            }

            // Jump to loop head
            ctx.set_current_block(saved_block);
            ctx.set_terminator(Terminator::Goto {
                target: loop_head,
                span: *span,
            });

            // === 第四步：生成循环头（phi + 条件判断）===
            // 在 pre_loop_block 中插入 Phi initial 的 Dereference
            let mut phi_initials: std::collections::HashMap<String, Value> = std::collections::HashMap::new();
            ctx.set_current_block(pre_loop_block);
            for (name, initial_value, _loop_value) in &updated_vars {
                let phi_initial = if struct_ref_vars.contains(name) {
                    if let Value::Reference { value: inner, .. } = initial_value {
                        inner.as_ref().clone()
                    } else {
                        initial_value.clone()
                    }
                } else if basic_ref_vars.contains(name) {
                    if let Value::Reference { value: inner, .. } = initial_value {
                        let derefed = ctx.new_temp();
                        ctx.add_statement(Statement::Dereference {
                            target: derefed.clone(),
                            reference: *inner.clone(),
                            span: *span,
                        });
                        derefed
                    } else {
                        initial_value.clone()
                    }
                } else {
                    initial_value.clone()
                };
                phi_initials.insert(name.clone(), phi_initial);
            }

            // 切到 loop_head 添加 Phi 节点
            ctx.set_current_block(loop_head);

            // Phi 节点（用户变量）
            for (name, _initial_value, _loop_value) in &updated_vars {
                let phi_temp = phi_values.get(name).unwrap().clone();
                let phi_initial = phi_initials.get(name).unwrap().clone();
                ctx.add_statement(Statement::Phi {
                    target: phi_temp,
                    incoming: vec![
                        (pre_loop_block, phi_initial.clone()),
                        (increment_block, phi_initial),
                    ],
                    span: *span,
                });
            }
            // __for_idx 的 phi
            ctx.add_statement(Statement::Phi {
                target: for_idx_phi.clone(),
                incoming: vec![
                    (pre_loop_block, for_idx_temp.clone()),
                    (increment_block, for_idx_temp.clone()),
                ],
                span: *span,
            });

            // 更新 context 中变量指向 phi 结果
            for (name, phi_val) in &phi_values {
                if struct_ref_vars.contains(name) {
                    ctx.update_variable(name, Value::Reference {
                        value: Box::new(phi_val.clone()),
                        ty: None,
                    }, None);
                } else {
                    ctx.update_variable(name, phi_val.clone(), None);
                }
            }

            // 条件: __for_idx < __len
            let for_idx_phi_val = phi_values.get(&for_idx_name).unwrap().clone();
            let cond_temp = ctx.new_temp();
            ctx.add_statement(Statement::BinaryOp {
                op: crate::BinaryOperator::LessThan,
                left: for_idx_phi_val,
                right: arr_len.clone(),
                target: cond_temp.clone(),
                operand_type: None,
                span: *span,
            });

            ctx.set_terminator(Terminator::Branch {
                condition: cond_temp,
                then_block: loop_body,
                else_block: loop_exit,
                span: *span,
            });

            // === 第五步：生成循环体 ===
            ctx.set_current_block(loop_body);

            // 数组索引访问：获取 element_ptr = array_value + 8 + for_idx_phi * element_size
            let el_type = ctx.get_expr_type(array);
            let element_size = if let Type::Array { element } = &el_type {
                element.byte_size().max(8)
            } else {
                8
            };

            let current_idx = phi_values.get(&for_idx_name).unwrap().clone();

            // scaled_index = current_idx * element_size
            let scaled_index = ctx.new_temp();
            ctx.add_statement(Statement::BinaryOp {
                target: scaled_index.clone(),
                left: current_idx,
                op: MirBinaryOp::Multiply,
                right: Value::Number { value: element_size as i64, ty: None },
                operand_type: None,
                span: *span,
            });

            // data_base = array_value + 8
            let data_base = ctx.new_temp();
            ctx.add_statement(Statement::BinaryOp {
                target: data_base.clone(),
                left: array_value.clone(),
                op: MirBinaryOp::Add,
                right: Value::Number { value: 8, ty: None },
                operand_type: None,
                span: *span,
            });

            // element_ptr = data_base + scaled_index
            let element_ptr = ctx.new_temp();
            ctx.add_statement(Statement::BinaryOp {
                target: element_ptr.clone(),
                left: data_base,
                op: MirBinaryOp::Add,
                right: scaled_index,
                operand_type: None,
                span: *span,
            });

            // 区分结构体元素 vs 简单类型
            let is_struct = match &el_type {
                Type::Array { element } => matches!(element.as_ref(),
                    Type::Struct { .. } | Type::Tuple(_)
                ),
                _ => false,
            };

            // 绑定循环变量
            let user_var_temp = ctx.new_temp();
            if is_struct {
                ctx.add_statement(Statement::Assign {
                    target: user_var_temp.clone(),
                    source: element_ptr,
                    span: *span,
                });
            } else {
                ctx.add_statement(Statement::Dereference {
                    target: user_var_temp.clone(),
                    reference: element_ptr,
                    span: *span,
                });
            }
            ctx.bind_variable(var.clone(), user_var_temp.clone(), None);

            // 推入循环上下文（break/continue）
            ctx.loop_stack.push(super::types::LoopContext {
                continue_target: increment_block,
                break_target: loop_exit,
                continue_sources: Vec::new(),
                break_sources: Vec::new(),
            });

            let temp_body_result = ctx.new_temp();
            lower_expression(ctx, body, &temp_body_result)?;

            let popped_for_ctx = ctx.loop_stack.pop().unwrap();
            let for_continue_sources = popped_for_ctx.continue_sources;
            let for_break_sources = popped_for_ctx.break_sources;

            let normal_end_bindings: std::collections::HashMap<String, (Value, Option<OwnershipKind>)> =
                ctx.scopes
                    .iter()
                    // .rev() removed for correct inner scope priority
                    .flat_map(|scope| {
                        scope.bindings.iter().map(|(k, v)| (k.clone(), (v.value.clone(), v.ownership)))
                    })
                    .collect();

            ctx.set_terminator(Terminator::Goto {
                target: increment_block,
                span: body.span(),
            });

            let normal_end_block = ctx.current_block();

            // 在 normal_end_block 中为 struct_ref_vars 包装 struct 值
            // 不能在 increment_block 中包装，因为 increment_block 在 MIR block 顺序中
            // 先于 loop body，在 increment_block 中创建的 HeapAlloc/Store 会引用
            // loop body 中定义的变量，第一次迭代时这些变量未初始化
            let mut wrapped_normal_values: std::collections::HashMap<String, Value> = std::collections::HashMap::new();
            ctx.set_current_block(normal_end_block);
            for (name, _initial_value, _loop_value) in &updated_vars {
                if struct_ref_vars.contains(name) {
                    let normal_value = normal_end_bindings.get(name)
                        .map(|(v, _)| v.clone())
                        .unwrap_or_else(|| _initial_value.clone());
                    let wrapped = if let Value::Reference { value: ref_target, .. } = &normal_value {
                        ref_target.as_ref().clone()
                    } else {
                        let heap_alloc = ctx.new_temp();
                        ctx.add_statement(Statement::HeapAlloc {
                            target: heap_alloc.clone(),
                            size: *struct_sizes.get(name).unwrap_or(&8),
                            object_type: "struct_copy".to_string(),
                            span: *span,
                        });
                        ctx.add_statement(Statement::Store {
                            target: heap_alloc.clone(),
                            value: normal_value,
                            span: *span,
                        });
                        let shared_alloc = ctx.new_temp();
                        ctx.add_statement(Statement::HeapAlloc {
                            target: shared_alloc.clone(),
                            size: 8,
                            object_type: "shared_var".to_string(),
                            span: *span,
                        });
                        ctx.add_statement(Statement::Store {
                            target: shared_alloc.clone(),
                            value: heap_alloc,
                            span: *span,
                        });
                        shared_alloc
                    };
                    wrapped_normal_values.insert(name.clone(), wrapped);
                }
            }

            // === 第六步：生成递增块 ===
            ctx.set_current_block(increment_block);

            let mut inc_phi_values: std::collections::HashMap<String, Value> = std::collections::HashMap::new();

            // ForArray 关键修复：为每个 continue 源块的 struct_ref_vars 预创建 wrapped 值
            let mut wrapped_continue_values: std::collections::HashMap<(BasicBlockId, String), Value> = std::collections::HashMap::new();
            {
                let saved_block = ctx.current_block();
                for (source_block, cont_bindings) in &for_continue_sources {
                    ctx.set_current_block(*source_block);
                    for (name, _initial_value, _loop_value) in &updated_vars {
                        if struct_ref_vars.contains(name) {
                            if let Some(cont_val) = cont_bindings.get(name).cloned() {
                                if let Value::Reference { value: ref_target, .. } = cont_val {
                                    wrapped_continue_values.insert((*source_block, name.clone()), ref_target.as_ref().clone());
                                } else {
                                    let heap_alloc = ctx.new_temp();
                                    ctx.add_statement(Statement::HeapAlloc {
                                        target: heap_alloc.clone(),
                                        size: *struct_sizes.get(name).unwrap_or(&8),
                                        object_type: "struct_copy".to_string(),
                                        span: *span,
                                    });
                                    ctx.add_statement(Statement::Store {
                                        target: heap_alloc.clone(),
                                        value: cont_val.clone(),
                                        span: *span,
                                    });
                                    let shared_alloc = ctx.new_temp();
                                    ctx.add_statement(Statement::HeapAlloc {
                                        target: shared_alloc.clone(),
                                        size: 8,
                                        object_type: "shared_var".to_string(),
                                        span: *span,
                                    });
                                    ctx.add_statement(Statement::Store {
                                        target: shared_alloc.clone(),
                                        value: heap_alloc,
                                        span: *span,
                                    });
                                    wrapped_continue_values.insert((*source_block, name.clone()), shared_alloc);
                                }
                            }
                        }
                    }
                }
                ctx.set_current_block(saved_block);
            }

            if !for_continue_sources.is_empty() {
                for (name, _initial_value, _loop_value) in &updated_vars {
                    let inc_phi_temp = ctx.new_temp();
                    let normal_value = normal_end_bindings.get(name)
                        .map(|(v, _)| v.clone())
                        .unwrap_or_else(|| _initial_value.clone());
                    // 对 struct_ref_vars：从 Reference 中提取 shared_location 指针
                    // 对基本类型 Reference：Dereference 获取实际值
                    let normal_value = if struct_ref_vars.contains(name) {
                        // ⚠️ ForArray 关键修复：使用 wrapped_normal_values 中预创建的 shared_var，
                        // 而不是直接使用 normal_end_bindings 中的裸 struct 值。
                        // 裸 struct 值引用了 loop body 中的临时变量，由于 MIR block 顺序问题
                        // 在 increment_block 中执行时会读取未初始化的变量。
                        if let Some(wrapped) = wrapped_normal_values.get(name) {
                            wrapped.clone()
                        } else if let Value::Reference { value: ref_target, .. } = &normal_value {
                            ref_target.as_ref().clone()
                        } else {
                            normal_value
                        }
                    } else if let Value::Reference { value: ref_target, .. } = &normal_value {
                        let derefed = ctx.new_temp();
                        ctx.add_statement(Statement::Dereference {
                            target: derefed.clone(),
                            reference: *ref_target.clone(),
                            span: *span,
                        });
                        derefed
                    } else {
                        normal_value
                    };
                    let mut incoming = vec![(normal_end_block, normal_value)];
                    for (source_block, cont_bindings) in &for_continue_sources {
                        let cont_value = cont_bindings.get(name)
                            .cloned()
                            .unwrap_or_else(|| _initial_value.clone());
                        // 处理 Reference 值
                        let cont_value = if struct_ref_vars.contains(name) {
                            // ForArray 关键修复：使用 wrapped_continue_values 中预创建的 shared_var
                            if let Some(wrapped) = wrapped_continue_values.get(&(*source_block, name.clone())) {
                                wrapped.clone()
                            } else if let Value::Reference { value: ref_target, .. } = &cont_value {
                                ref_target.as_ref().clone()
                            } else {
                                cont_value
                            }
                        } else if let Value::Reference { value: ref_target, .. } = &cont_value {
                            // 基本类型变量：Dereference 获取实际值
                            let derefed = ctx.new_temp();
                            ctx.add_statement(Statement::Dereference {
                                target: derefed.clone(),
                                reference: *ref_target.clone(),
                                span: *span,
                            });
                            derefed
                        } else {
                            cont_value
                        };
                        incoming.push((*source_block, cont_value));
                    }
                    ctx.add_statement(Statement::Phi {
                        target: inc_phi_temp.clone(),
                        incoming,
                        span: *span,
                    });
                    inc_phi_values.insert(name.clone(), inc_phi_temp.clone());
                    // 对 struct_ref_vars：保持变量为 Reference 包装
                    if struct_ref_vars.contains(name) {
                        ctx.update_variable(name, Value::Reference {
                            value: Box::new(inc_phi_temp),
                            ty: None,
                        }, None);
                    } else {
                        ctx.update_variable(name, inc_phi_temp, None);
                    }
                }
            }

            // 递增 __for_idx = __for_idx + 1
            let inc_temp = lower_expression_to_temp(ctx, &Expr::BinaryOp {
                left: Box::new(Expr::Identifier {
                    name: for_idx_name.clone(),
                    span: *span,
                }),
                op: karte_hir::BinaryOperator::Add,
                right: Box::new(Expr::Number { value: 1, span: *span }),
                span: *span,
            })?;
            ctx.update_variable(&for_idx_name, inc_temp.clone(), None);

            let final_bindings: std::collections::HashMap<String, (Value, Option<OwnershipKind>)> =
                ctx.scopes
                    .iter()
                    // .rev() removed for correct inner scope priority
                    .flat_map(|scope| {
                        scope.bindings.iter().map(|(k, v)| (k.clone(), (v.value.clone(), v.ownership)))
                    })
                    .collect();

            let mut actual_backedge_values: std::collections::HashMap<String, Value> = std::collections::HashMap::new();
            for (name, _initial_value, _loop_value) in &updated_vars {
                if let Some((final_value, _)) = final_bindings.get(name) {
                    if let Value::Reference { value: ref_target, .. } = final_value {
                        if struct_ref_vars.contains(name) {
                            actual_backedge_values.insert(name.clone(), ref_target.as_ref().clone());
                        } else {
                            let derefed = ctx.new_temp();
                            ctx.add_statement(Statement::Dereference {
                                target: derefed.clone(),
                                reference: *ref_target.clone(),
                                span: body.span(),
                            });
                            actual_backedge_values.insert(name.clone(), derefed);
                        }
                    } else if struct_ref_vars.contains(name) {
                        // 结构体变量的 back-edge 值是 struct 值（非 Reference）
                        //
                        // ⚠️ ForArray 关键修复：与 ForIn 同理，不在 increment_block 中
                        // 重新包装 struct 值。MIR block 顺序中 increment_block 在 loop body
                        // 之前被 LIR 处理。使用 wrapped_normal_values 中已创建的 shared_var。
                        if let Some(wrapped) = wrapped_normal_values.get(name) {
                            actual_backedge_values.insert(name.clone(), wrapped.clone());
                        }
                    }
                }
            }

            ctx.set_terminator(Terminator::Goto {
                target: loop_head,
                span: *span,
            });

            // === 第七步：修正 loop_head 中 phi 的 back-edge incoming 值 ===
            let loop_head_block = ctx.current_function_mut().basic_blocks.get_mut(&loop_head).unwrap();
            for stmt in &mut loop_head_block.statements {
                if let Statement::Phi { target, incoming, .. } = stmt {
                    for (block, value) in incoming.iter_mut() {
                        if *block == increment_block {
                            if *target == for_idx_phi {
                                *value = final_bindings.get(&for_idx_name)
                                    .map(|(v, _)| v.clone())
                                    .unwrap_or_else(|| for_idx_temp.clone());
                            } else {
                                let var_name = phi_values.iter()
                                    .find(|(_, v)| **v == *target)
                                    .map(|(k, _)| k.clone());
                                if let Some(name) = var_name {
                                    if let Some(actual) = actual_backedge_values.get(&name) {
                                        *value = actual.clone();
                                    } else {
                                        *value = final_bindings.get(&name)
                                            .map(|(v, _)| v.clone())
                                            .unwrap_or_else(|| {
                                                pre_loop_bindings.get(&name)
                                                    .map(|(v, _)| v.clone())
                                                    .unwrap_or_else(|| value.clone())
                                            });
                                    }
                                }
                            }
                        }
                    }
                }
            }

            // 恢复变量绑定指向 loop_head 的 phi temp
            for (name, phi_val) in &phi_values {
                if struct_ref_vars.contains(name) {
                    ctx.update_variable(name, Value::Reference {
                        value: Box::new(phi_val.clone()),
                        ty: None,
                    }, None);
                } else {
                    ctx.update_variable(name, phi_val.clone(), None);
                }
            }

            // 处理 break 路径的 Phi 节点
            if !for_break_sources.is_empty() {
                ctx.set_current_block(loop_exit);

                for (name, _initial_value, _loop_value) in &updated_vars {
                    let normal_value = phi_values.get(name)
                        .map(|v| v.clone())
                        .unwrap_or_else(|| _initial_value.clone());

                    let mut need_phi = false;
                    for (_source_block, break_bindings) in &for_break_sources {
                        let break_value = break_bindings.get(name)
                            .cloned()
                            .unwrap_or_else(|| normal_value.clone());
                        if break_value != normal_value {
                            need_phi = true;
                            break;
                        }
                    }

                    if need_phi {
                        let exit_phi_temp = ctx.new_temp();
                        // 对 struct_ref_vars：提取 shared_location 指针作为 Phi incoming
                        let normal_phi_value = if struct_ref_vars.contains(name) {
                            if let Value::Reference { value: ref_target, .. } = &normal_value {
                                ref_target.as_ref().clone()
                            } else {
                                normal_value.clone()
                            }
                        } else {
                            normal_value.clone()
                        };
                        let mut incoming = vec![
                            (loop_head, normal_phi_value),
                        ];
                        for (source_block, break_bindings) in &for_break_sources {
                            let break_value = break_bindings.get(name)
                                .cloned()
                                .unwrap_or_else(|| normal_value.clone());
                            // 对 struct_ref_vars：提取 shared_location 指针
                            let break_phi_value = if struct_ref_vars.contains(name) {
                                if let Value::Reference { value: ref_target, .. } = &break_value {
                                    ref_target.as_ref().clone()
                                } else {
                                    // ⚠️ ForArray exit Phi 修复：裸 struct 值需要包装成 shared_var。
                                    // 在 break 源块中创建 HeapAlloc/Store，不能在 loop_exit block 中
                                    // （因为 exit Phi 的 incoming 值必须来自 predecessor block）。
                                    let saved = ctx.current_block();
                                    ctx.set_current_block(*source_block);
                                    let heap_alloc = ctx.new_temp();
                                    ctx.add_statement(Statement::HeapAlloc {
                                        target: heap_alloc.clone(),
                                        size: *struct_sizes.get(name).unwrap_or(&8),
                                        object_type: "struct_copy".to_string(),
                                        span: *span,
                                    });
                                    ctx.add_statement(Statement::Store {
                                        target: heap_alloc.clone(),
                                        value: break_value,
                                        span: *span,
                                    });
                                    let shared_alloc = ctx.new_temp();
                                    ctx.add_statement(Statement::HeapAlloc {
                                        target: shared_alloc.clone(),
                                        size: 8,
                                        object_type: "shared_var".to_string(),
                                        span: *span,
                                    });
                                    ctx.add_statement(Statement::Store {
                                        target: shared_alloc.clone(),
                                        value: heap_alloc,
                                        span: *span,
                                    });
                                    ctx.set_current_block(saved);
                                    shared_alloc
                                }
                            } else {
                                break_value
                            };
                            incoming.push((*source_block, break_phi_value));
                        }
                        ctx.add_statement(Statement::Phi {
                            target: exit_phi_temp.clone(),
                            incoming,
                            span: *span,
                        });
                        // 对 struct_ref_vars：结果包装为 Reference
                        if struct_ref_vars.contains(name) {
                            ctx.update_variable(name, Value::Reference {
                                value: Box::new(exit_phi_temp),
                                ty: None,
                            }, None);
                        } else {
                            ctx.update_variable(name, exit_phi_temp, None);
                        }
                    }
                }
            }

            // Continue from exit block
            ctx.set_current_block(loop_exit);
            ctx.add_statement(Statement::Assign {
                target: destination.clone(),
                source: Value::Unit,
                span: *span,
            });
        }


        Expr::Break { span, .. } => {
            // break: 跳转到当前循环的退出块，同时记录当前变量绑定
            if ctx.loop_stack.last().is_some() {
                // 记录 break 来源块 ID 和当时的变量绑定（与 continue 一致）
                let source_block = ctx.current_block();
                let bindings: std::collections::HashMap<String, Value> = ctx.scopes
                    .iter()
                    // .rev() removed for correct inner scope priority
                    .flat_map(|scope| scope.bindings.iter().map(|(k, v)| (k.clone(), v.value.clone())))
                    .collect();
                let break_target = ctx.loop_stack.last().unwrap().break_target;
                ctx.loop_stack.last_mut().unwrap().break_sources.push((source_block, bindings));

                ctx.set_terminator(Terminator::Goto {
                    target: break_target,
                    span: *span,
                });
                // 创建一个死块来放置后续代码（break 后的代码不会执行）
                let dead_block = ctx.new_block();
                ctx.set_current_block(dead_block);
            } else {
                // 不在循环中，break 是错误
                return Err(vec![format!("break outside of loop at {:?}", span)]);
            }
            // break 后赋值 Unit（不会执行，但满足 destination 要求）
            ctx.add_statement(Statement::Assign {
                target: destination.clone(),
                source: Value::Unit,
                span: *span,
            });
        }

        Expr::Continue { span, .. } => {
            // continue: 跳转到当前循环的 continue 目标块
            if ctx.loop_stack.last().is_some() {
                // 记录 continue 来源块 ID 和当时的变量绑定
                let source_block = ctx.current_block();
                let bindings: std::collections::HashMap<String, Value> = ctx.scopes
                    .iter()
                    // .rev() removed for correct inner scope priority
                    .flat_map(|scope| scope.bindings.iter().map(|(k, v)| (k.clone(), v.value.clone())))
                    .collect();
                let continue_target = ctx.loop_stack.last().unwrap().continue_target;
                // 记录到循环上下文中
                ctx.loop_stack.last_mut().unwrap().continue_sources.push((source_block, bindings));
                ctx.set_terminator(Terminator::Goto {
                    target: continue_target,
                    span: *span,
                });
                // 创建一个死块
                let dead_block = ctx.new_block();
                ctx.set_current_block(dead_block);
            } else {
                return Err(vec![format!("continue outside of loop at {:?}", span)]);
            }
            ctx.add_statement(Statement::Assign {
                target: destination.clone(),
                source: Value::Unit,
                span: *span,
            });
        }

        Expr::Return { value, span, .. } => {
            // return: 跳转到函数返回块
            // 对于脚本入口，我们创建一个提前返回块
            // 对于函数，跳转到 return 终结符
            let return_value = if let Some(v) = value {
                lower_expression_to_temp(ctx, v)?
            } else {
                // 无返回值，用 Unit
                let unit_temp = ctx.new_temp();
                ctx.add_statement(Statement::Assign {
                    target: unit_temp.clone(),
                    source: Value::Unit,
                    span: *span,
                });
                unit_temp
            };

            // 设置 Return 终结符
            ctx.set_terminator(Terminator::Return {
                value: Some(return_value),
                span: *span,
            });

            // 创建一个死块
            let dead_block = ctx.new_block();
            ctx.set_current_block(dead_block);

            // 赋值 Unit（不会执行）
            ctx.add_statement(Statement::Assign {
                target: destination.clone(),
                source: Value::Unit,
                span: *span,
            });
        }

        Expr::Lambda { .. } => {
            lower_lambda_expression(ctx, expr, destination)?;
        }

        Expr::FunctionCall { function, args, .. } => {
            lower_function_call(ctx, function, args, destination, span)?;
        }

        // 真实 IEEE-754 浮点字面量（保留类型信息供后续 FloatAdd/Sub/Mul/Div/Cmp 降级）
        Expr::Float { value, .. } => {
            let float_kind = match ctx.get_expr_type(expr) {
                karte_hir::Type::Float(kind) => kind,
                _ => karte_hir::types::FloatKind::F64,
            };
            let bits = match float_kind {
                karte_hir::types::FloatKind::F32
                | karte_hir::types::FloatKind::F16
                | karte_hir::types::FloatKind::BF16 => (*value as f32).to_bits() as u64 as i64,
                karte_hir::types::FloatKind::F64 => value.to_bits() as i64,
            };
            let fty = karte_hir::Type::Float(float_kind);
            ctx.record_temp_type(destination, fty.clone());
            let mut target = destination.clone();
            set_value_type(&mut target, fty.clone());
            ctx.add_statement(Statement::Assign {
                target,
                source: Value::Number {
                    value: bits,
                    ty: Some(fty),
                },
                span,
            });
        }

        // ===== 代数效应 =====
        Expr::EffectPerform { tag, payload, .. } => {
            let tag_val = lower_expression_to_temp(ctx, tag)?;
            let payload_val = lower_expression_to_temp(ctx, payload)?;
            // 在MIR里生成占位语句，最终在 MIR->LIR 时处理为 LIR 伪指令
            ctx.add_statement(Statement::EffectPerform {
                tag: tag_val,
                payload: payload_val,
                target: Some(destination.clone()),
                span,
            });
        }
        Expr::EffectResume { value, .. } => {
            let v = lower_expression_to_temp(ctx, value)?;
            if let Some(handler_ctx) = ctx.structured_handler_stack.last().cloned() {
                // One-shot 结构化处理器分支中的 resume(v)：
                // 恢复挂起的 Fiber，写回新状态并跳回分发循环头
                let new_status = ctx.new_temp();
                ctx.add_statement(Statement::Call {
                    target: Some(new_status.clone()),
                    function: Value::Function {
                        name: "__rt_fiber_resume".to_string(),
                        ty: None,
                    },
                    args: vec![handler_ctx.fiber_handle, v],
                    span,
                });
                if let Some(status_binding) = ctx.lookup_variable(&handler_ctx.status_var).cloned() {
                    if let Value::Reference {
                        value: status_slot, ..
                    } = status_binding.value
                    {
                        ctx.add_statement(Statement::Store {
                            target: *status_slot,
                            value: new_status,
                            span,
                        });
                    }
                }
                ctx.set_terminator(Terminator::Goto {
                    target: handler_ctx.dispatch_block,
                    span,
                });
                // 切到不可达续块，防止调用方继续追加指令到已终结块
                let dead_after = ctx.new_block();
                ctx.set_current_block(dead_after);
                ctx.set_terminator(Terminator::Goto {
                    target: handler_ctx.dispatch_block,
                    span,
                });
            } else {
                ctx.add_statement(Statement::EffectResume { value: v, span });
                // resume 表达式结果Unknown，这里置Unit占位
                ctx.add_statement(Statement::Assign {
                    target: destination.clone(),
                    source: Value::Unit,
                    span,
                });
            }
        }
        Expr::EffectHandle {
            tag,
            param,
            handler,
            body,
            ..
        } => {
            // 1) 创建 handler 所在的基本块（与当前函数同体，非独立函数）
            let handler_block = ctx.new_block();

            // 2) push handler（记录tag与handler入口块）
            let tag_val = lower_expression_to_temp(ctx, tag)?;
            ctx.add_statement(Statement::EffectHandlerPush {
                tag: tag_val,
                handler_block,
                param_name: param.clone(),
                span,
            });

            // 3) lower body（handler 安装期间生效）
            lower_expression(ctx, body, destination)?;

            // 4) pop handler
            ctx.add_statement(Statement::EffectHandlerPop { span });

            // 5) 切换到 handler_block，绑定形参名到变量环境，lower handler 代码
            let current_block = ctx.current_block;
            ctx.set_current_block(handler_block);
            // 在handler块内声明参数变量
            ctx.bind_variable(
                param.clone(),
                Value::Variable {
                    name: param.clone(),
                    ty: None,
                },
                None,
            );

            // handler 表达式不需要结果，因为它通常通过 resume 返回
            let dummy_temp = Value::Temp {
                id: TempId(0),
                ty: None,
            };
            lower_expression(ctx, handler, &dummy_temp)?;

            // 处理器里通常通过 resume 返回；若未 resume，这里不强制添加跳转
            ctx.set_current_block(current_block.unwrap());
        }
        Expr::EffectPerformNamed {
            effect_name,
            op_name,
            args,
            span: perform_span,
        } => {
            lower_effect_perform_named(ctx, effect_name, op_name, args, destination, *perform_span)?;
        }
        Expr::EffectHandleStructured {
            body,
            arms,
            return_clause,
            span: handle_span,
        } => {
            let _analysis = ctx.get_handler_analysis(expr).cloned();
            lower_effect_handle_structured(
                ctx,
                body,
                arms,
                return_clause.as_deref(),
                destination,
                *handle_span,
            )?;
        }

        Expr::Block {
            statements,
            final_expr,
            span,
        } => {
            // 修复 Phi 节点分析：analysis_mode 下不创建新 scope
            // 原因：while 循环的预分析需要检测循环体内的 let 重新绑定，
            // 如果 enter_scope/exit_scope 创建并销毁内层 scope，绑定变化会丢失
            let should_scope = !ctx.analysis_mode;
            if should_scope {
                ctx.enter_scope();
            }

            // Hoisting Pass: 预先注册当前块中的函数定义，支持相互递归
            for stmt in statements {
                if let karte_hir::Statement::FunctionDef { name, params, .. } = stmt {
                    // 仅当函数尚未定义时注册
                    if !ctx.program.functions.contains_key(name) {
                        let param_names: Vec<String> =
                            params.iter().map(|p| p.name.clone()).collect();
                        let function = MirFunction::new(name.clone(), param_names);
                        ctx.program.add_function(function);
                    }
                }
            }

            for stmt in statements {
                lower_statement(ctx, stmt)?;
            }
            if let Some(final_expr) = final_expr {
                lower_expression(ctx, final_expr, destination)?;
                maybe_retain_for_escape(ctx, final_expr, destination);
            } else {
                ctx.add_statement(Statement::Assign {
                    target: destination.clone(),
                    source: Value::Unit,
                    span: *span,
                });
            }
            if should_scope {
                let in_loop = !ctx.loop_stack.is_empty();
                ctx.exit_scope(*span, in_loop);
            }
        }

        Expr::Statement { stmt, .. } => {
            lower_statement(ctx, stmt)?;
            // Statements used as expressions evaluate to Unit
            ctx.add_statement(Statement::Assign {
                target: destination.clone(),
                source: Value::Unit,
                span,
            });
        }

        Expr::Constructor { name, args, span: expr_span } => {
            // 零参数 Constructor：可能是被 parser 误解析的大写变量名
            // 先检查环境是否已绑定同名变量
            if args.is_empty() {
                if let Some(binding) = ctx.lookup_variable(name) {
                    // 找到同名变量绑定，作为变量引用处理
                    let resolved_value = ctx.resolve_value(&binding.value);
                    match &resolved_value {
                        Value::Reference {
                            value: ref_target, ..
                        } => {
                            ctx.add_statement(Statement::Dereference {
                                target: destination.clone(),
                                reference: *ref_target.clone(),
                                span: *expr_span,
                            });
                        }
                        _ => {
                            ctx.add_statement(Statement::Assign {
                                target: destination.clone(),
                                source: resolved_value,
                                span: *expr_span,
                            });
                        }
                    }
                    return Ok(());
                }
            }
            // 有参数或不是变量，按枚举构造器处理；若可解析出所属枚举类型名则规范化为 QualifiedConstructor
            let arg_values: Vec<Value> = args
                .iter()
                .map(|a| lower_expression_to_temp(ctx, a))
                .collect::<Result<Vec<_>, _>>()?;
            let enum_hint = match ctx.get_expr_type(expr) {
                karte_hir::Type::Sum { name: enum_name, .. } => Some(enum_name),
                _ => None,
            };
            let constructor_value = match super::match_compiler::resolve_canonical_enum_for_variant(
                ctx,
                name,
                enum_hint.as_deref(),
            ) {
                Some(enum_name) => Value::QualifiedConstructor {
                    type_name: enum_name,
                    constructor_name: name.clone(),
                    args: arg_values,
                    ty: None,
                },
                None => Value::Constructor {
                    name: name.clone(),
                    args: arg_values,
                    ty: None,
                },
            };

            ctx.add_statement(Statement::Assign {
                target: destination.clone(),
                source: constructor_value,
                span: *expr_span,
            });
        }

        Expr::QualifiedConstructor {
            type_name,
            constructor_name,
            args,
            ..
        } => {
            let arg_values: Vec<Value> = args
                .iter()
                .map(|a| lower_expression_to_temp(ctx, a))
                .collect::<Result<Vec<_>, _>>()?;
            let constructor_value = Value::QualifiedConstructor {
                type_name: type_name.clone(),
                constructor_name: constructor_name.clone(),
                args: arg_values,
                ty: None,
            };

            ctx.add_statement(Statement::Assign {
                target: destination.clone(),
                source: constructor_value,
                span,
            });
        }

        Expr::Match { expr, arms, .. } => {
            super::match_compiler::lower_match(ctx, expr, arms, destination, span)?;
        }

        Expr::StructLiteral { name, fields, span } => {
            // 1. 计算所有字段的值（携带推断类型供泛型结构体单态化使用）
            let mut mir_fields = std::collections::BTreeMap::new();
            for field in fields {
                let mut field_value = lower_expression_to_temp(ctx, &field.value)?;
                let fty = ctx.get_expr_type(&field.value);
                if !matches!(fty, karte_hir::Type::Unknown) {
                    set_value_type(&mut field_value, fty);
                }
                mir_fields.insert(field.name.clone(), field_value);
            }

            let struct_ty = match ctx.get_expr_type(expr) {
                karte_hir::Type::Unknown => None,
                concrete => Some(concrete),
            };

            // 2. 创建结构体值并赋值给目标
            let struct_value = Value::Struct {
                name: name.clone(),
                fields: mir_fields,
                ty: struct_ty.clone(),
            };

            if let Some(st) = struct_ty {
                ctx.record_temp_type(destination, st);
            }

            ctx.add_statement(Statement::Assign {
                target: destination.clone(),
                source: struct_value,
                span: *span,
            });
        }

        Expr::FieldAccess {
            object,
            field,
            span,
        } => {
            // 检查是否为字符串 .len 属性
            let obj_type = ctx.get_expr_type(object);
            let is_string_len = field == "len"
                && matches!(obj_type, karte_hir::Type::String);

            if is_string_len {
                // 字符串 .len：从指针 offset 0 读取 i64 长度值
                let object_value = lower_expression_to_temp(ctx, object)?;
                ctx.add_statement(Statement::Dereference {
                    target: destination.clone(),
                    reference: object_value,
                    span: *span,
                });
            } else {
                // struct field access
                let object_value = lower_expression_to_temp(ctx, object)?;
                ctx.add_statement(Statement::FieldAccess {
                    target: destination.clone(),
                    object: object_value,
                    field: field.clone(),
                    span: *span,
                });
            }
        }

        Expr::ArrayLiteral { elements, span } => {
            // 计算元素大小：从数组表达式的类型中获取元素类型，计算其字节大小
            let element_size = if let Type::Array { element } = ctx.get_expr_type(expr) {
                element.byte_size().max(8) // 至少8字节步幅，保证对齐
            } else {
                8 // 默认回退
            };
            let slot_count = elements.len() + 1; // length slot + elements
            let array_data_size = elements.len() * element_size;
            let layout = HeapLayout {
                type_id: format!("array:{}", elements.len()),
                size: 8 + array_data_size,
                align: 8,
                mutable: true,
                escape: EscapeState::Global,
                ownership: OwnershipKind::Manual,
            };

            let array_ptr = ctx.new_temp();
            ctx.add_statement(Statement::Allocate {
                target: array_ptr.clone(),
                layout,
                span: *span,
            });

            // 写入长度信息
            ctx.add_statement(Statement::Store {
                target: array_ptr.clone(),
                value: Value::Number {
                    value: elements.len() as i64,
                    ty: None,
                },
                span: *span,
            });

            for (idx, element) in elements.iter().enumerate() {
                let element_value = lower_expression_to_temp(ctx, element)?;
                let element_ptr = ctx.new_temp();
                ctx.add_statement(Statement::BinaryOp {
                    target: element_ptr.clone(),
                    left: array_ptr.clone(),
                    op: MirBinaryOp::Add,
                    right: Value::Number {
                        value: (8 + idx * element_size) as i64,
                        ty: None,
                    },
                    operand_type: None,
                    span: *span,
                });
                ctx.add_statement(Statement::Store {
                    target: element_ptr,
                    value: element_value,
                    span: *span,
                });
            }

            ctx.add_statement(Statement::Assign {
                target: destination.clone(),
                source: array_ptr,
                span: *span,
            });
        }

        Expr::Index { array, index, span } => {
            let array_value = lower_expression_to_temp(ctx, array)?;
            let index_value = lower_expression_to_temp(ctx, index)?;

            // 从数组类型获取元素类型，计算元素大小
            let el_type = ctx.get_expr_type(array);
            let element_size = if let Type::Array { element } = &el_type {
                element.byte_size().max(8)
            } else {
                8
            };

            let scaled_index = ctx.new_temp();
            ctx.add_statement(Statement::BinaryOp {
                target: scaled_index.clone(),
                left: index_value,
                op: MirBinaryOp::Multiply,
                right: Value::Number { value: element_size as i64, ty: None },
                operand_type: None,
                span: *span,
            });

            let data_base = ctx.new_temp();
            ctx.add_statement(Statement::BinaryOp {
                target: data_base.clone(),
                left: array_value.clone(),
                op: MirBinaryOp::Add,
                right: Value::Number { value: 8, ty: None },
                operand_type: None,
                span: *span,
            });

            let element_ptr = ctx.new_temp();
            ctx.add_statement(Statement::BinaryOp {
                target: element_ptr.clone(),
                left: data_base,
                op: MirBinaryOp::Add,
                right: scaled_index,
                operand_type: None,
                span: *span,
            });

            // 对于结构体/元组元素，直接返回元素指针（不解引用），
            // 后续 FieldAccess 才能正确使用基地址计算字段偏移
            let is_struct = match &el_type {
                Type::Array { element } => matches!(element.as_ref(),
                    Type::Struct { .. } | Type::Tuple(_)
                ),
                _ => false,
            };

            if is_struct {
                // 结构体元素：直接赋值元素指针（地址）
                ctx.add_statement(Statement::Assign {
                    target: destination.clone(),
                    source: element_ptr,
                    span: *span,
                });
            } else {
                // 简单类型元素：解引用获取值
                ctx.add_statement(Statement::Dereference {
                    target: destination.clone(),
                    reference: element_ptr,
                    span: *span,
                });
            }
        }

        Expr::ArrayLen { array, span } => {
            let array_value = lower_expression_to_temp(ctx, array)?;
            ctx.add_statement(Statement::Dereference {
                target: destination.clone(),
                reference: array_value,
                span: *span,
            });
        }

        // abs(x) → if x < 0 then -x else x
        Expr::Abs { value, span } => {
            let value_temp = lower_expression_to_temp(ctx, value)?;
            
            // abs(x): 展开为 x < 0 ? -x : x
            let neg_block = ctx.new_block();
            let pos_block = ctx.new_block();
            let merge_block = ctx.new_block();
            
            // 比较: value < 0
            let cmp_temp = ctx.new_temp();
            ctx.add_statement(Statement::BinaryOp {
                target: cmp_temp.clone(),
                left: value_temp.clone(),
                op: MirBinaryOp::LessThan,
                right: Value::Number { value: 0, ty: None },
                operand_type: None,
                span: *span,
            });
            
            ctx.set_terminator(Terminator::Branch {
                condition: cmp_temp,
                then_block: neg_block,
                else_block: pos_block,
                span: *span,
            });
            
            // neg_block: result = -value
            ctx.set_current_block(neg_block);
            let neg_temp = ctx.new_temp();
            ctx.add_statement(Statement::UnaryOp {
                target: neg_temp.clone(),
                op: crate::ir::UnaryOperator::Minus,
                operand: value_temp.clone(),
                span: *span,
            });
            ctx.add_statement(Statement::Assign {
                target: destination.clone(),
                source: neg_temp,
                span: *span,
            });
            ctx.set_terminator(Terminator::Goto {
                target: merge_block,
                span: *span,
            });
            
            // pos_block: result = value
            ctx.set_current_block(pos_block);
            ctx.add_statement(Statement::Assign {
                target: destination.clone(),
                source: value_temp,
                span: *span,
            });
            ctx.set_terminator(Terminator::Goto {
                target: merge_block,
                span: *span,
            });
            
            // merge_block
            ctx.set_current_block(merge_block);
        }

        // min(a, b) → a < b ? a : b
        Expr::Min { left, right, span } => {
            let left_temp = lower_expression_to_temp(ctx, left)?;
            let right_temp = lower_expression_to_temp(ctx, right)?;
            
            let then_block = ctx.new_block();
            let else_block = ctx.new_block();
            let merge_block = ctx.new_block();
            
            // 比较: left < right
            let cmp_temp = ctx.new_temp();
            ctx.add_statement(Statement::BinaryOp {
                target: cmp_temp.clone(),
                left: left_temp.clone(),
                op: MirBinaryOp::LessThan,
                right: right_temp.clone(),
                operand_type: None,
                span: *span,
            });
            
            ctx.set_terminator(Terminator::Branch {
                condition: cmp_temp,
                then_block,
                else_block,
                span: *span,
            });
            
            // then_block: result = left (left < right)
            ctx.set_current_block(then_block);
            ctx.add_statement(Statement::Assign {
                target: destination.clone(),
                source: left_temp,
                span: *span,
            });
            ctx.set_terminator(Terminator::Goto {
                target: merge_block,
                span: *span,
            });
            
            // else_block: result = right
            ctx.set_current_block(else_block);
            ctx.add_statement(Statement::Assign {
                target: destination.clone(),
                source: right_temp,
                span: *span,
            });
            ctx.set_terminator(Terminator::Goto {
                target: merge_block,
                span: *span,
            });
            
            // merge_block
            ctx.set_current_block(merge_block);
        }

        // max(a, b) → a > b ? a : b
        Expr::Max { left, right, span } => {
            let left_temp = lower_expression_to_temp(ctx, left)?;
            let right_temp = lower_expression_to_temp(ctx, right)?;
            
            let then_block = ctx.new_block();
            let else_block = ctx.new_block();
            let merge_block = ctx.new_block();
            
            // 比较: left > right
            let cmp_temp = ctx.new_temp();
            ctx.add_statement(Statement::BinaryOp {
                target: cmp_temp.clone(),
                left: left_temp.clone(),
                op: MirBinaryOp::GreaterThan,
                right: right_temp.clone(),
                operand_type: None,
                span: *span,
            });
            
            ctx.set_terminator(Terminator::Branch {
                condition: cmp_temp,
                then_block,
                else_block,
                span: *span,
            });
            
            // then_block: result = left (left > right)
            ctx.set_current_block(then_block);
            ctx.add_statement(Statement::Assign {
                target: destination.clone(),
                source: left_temp,
                span: *span,
            });
            ctx.set_terminator(Terminator::Goto {
                target: merge_block,
                span: *span,
            });
            
            // else_block: result = right
            ctx.set_current_block(else_block);
            ctx.add_statement(Statement::Assign {
                target: destination.clone(),
                source: right_temp,
                span: *span,
            });
            ctx.set_terminator(Terminator::Goto {
                target: merge_block,
                span: *span,
            });
            
            // merge_block
            ctx.set_current_block(merge_block);
        }

        // clamp(v, lo, hi) → if v < lo then lo else if v > hi then hi else v
        Expr::Clamp { value, min_val, max_val, span } => {
            let value_temp = lower_expression_to_temp(ctx, value)?;
            let min_temp = lower_expression_to_temp(ctx, min_val)?;
            let max_temp = lower_expression_to_temp(ctx, max_val)?;

            // 5 个基本块
            let lo_result_block = ctx.new_block();   // v < lo → result = lo
            let cmp_hi_block = ctx.new_block();       // v >= lo → 比较 v > hi
            let hi_result_block = ctx.new_block();    // v > hi → result = hi
            let value_result_block = ctx.new_block(); // lo <= v <= hi → result = v
            let merge_block = ctx.new_block();        // 汇总

            // 当前块: 比较 v < lo
            let cmp_lo_temp = ctx.new_temp();
            ctx.add_statement(Statement::BinaryOp {
                target: cmp_lo_temp.clone(),
                left: value_temp.clone(),
                op: MirBinaryOp::LessThan,
                right: min_temp.clone(),
                operand_type: None,
                span: *span,
            });
            ctx.set_terminator(Terminator::Branch {
                condition: cmp_lo_temp,
                then_block: lo_result_block,
                else_block: cmp_hi_block,
                span: *span,
            });

            // lo_result_block: result = min_val
            ctx.set_current_block(lo_result_block);
            ctx.add_statement(Statement::Assign {
                target: destination.clone(),
                source: min_temp,
                span: *span,
            });
            ctx.set_terminator(Terminator::Goto {
                target: merge_block,
                span: *span,
            });

            // cmp_hi_block: 比较 v > hi
            ctx.set_current_block(cmp_hi_block);
            let cmp_hi_temp = ctx.new_temp();
            ctx.add_statement(Statement::BinaryOp {
                target: cmp_hi_temp.clone(),
                left: value_temp.clone(),
                op: MirBinaryOp::GreaterThan,
                right: max_temp.clone(),
                operand_type: None,
                span: *span,
            });
            ctx.set_terminator(Terminator::Branch {
                condition: cmp_hi_temp,
                then_block: hi_result_block,
                else_block: value_result_block,
                span: *span,
            });

            // hi_result_block: result = max_val
            ctx.set_current_block(hi_result_block);
            ctx.add_statement(Statement::Assign {
                target: destination.clone(),
                source: max_temp,
                span: *span,
            });
            ctx.set_terminator(Terminator::Goto {
                target: merge_block,
                span: *span,
            });

            // value_result_block: result = value
            ctx.set_current_block(value_result_block);
            ctx.add_statement(Statement::Assign {
                target: destination.clone(),
                source: value_temp,
                span: *span,
            });
            ctx.set_terminator(Terminator::Goto {
                target: merge_block,
                span: *span,
            });

            // merge_block
            ctx.set_current_block(merge_block);
        }

        // str_index(s, i) — 读取字符串第 i 个字节的 ASCII 值
        // 字符串内存布局: [length: i64 (8 bytes)] [byte0 byte1 ...]
        Expr::StrIndex { string, index, span } => {
            let str_temp = lower_expression_to_temp(ctx, string)?;
            let idx_temp = lower_expression_to_temp(ctx, index)?;

            // data_offset = 8 + idx
            let data_offset = ctx.new_temp();
            ctx.add_statement(Statement::BinaryOp {
                target: data_offset.clone(),
                left: Value::Number { value: 8, ty: None },
                op: MirBinaryOp::Add,
                right: idx_temp,
                operand_type: None,
                span: *span,
            });

            // addr = str_ptr + data_offset
            let addr = ctx.new_temp();
            ctx.add_statement(Statement::BinaryOp {
                target: addr.clone(),
                left: str_temp,
                op: MirBinaryOp::Add,
                right: data_offset,
                operand_type: None,
                span: *span,
            });

            // 读取 1 字节
            ctx.add_statement(Statement::UnsafeLoad {
                target: destination.clone(),
                addr,
                byte_size: 1,
                span: *span,
            });
        }

        // char_at(s, i) — 返回第 i 个字节位置的单字节字符串
        // 调用运行时 __runtime_string_char_at(str_ptr, idx) -> new_str_ptr
        Expr::CharAt { string, index, span } => {
            let string_val = lower_expression_to_temp(ctx, string)?;
            let index_val = lower_expression_to_temp(ctx, index)?;
            ctx.add_statement(Statement::Call {
                target: Some(destination.clone()),
                function: Value::Function {
                    name: "__runtime_string_char_at".to_string(),
                    ty: None,
                },
                args: vec![string_val, index_val],
                span: *span,
            });
        }

        // substring(s, start, len) — 返回子字符串
        // 调用运行时 __runtime_string_substring(str_ptr, start, len) -> new_str_ptr
        Expr::Substring { string, start, length, span } => {
            let string_val = lower_expression_to_temp(ctx, string)?;
            let start_val = lower_expression_to_temp(ctx, start)?;
            let length_val = lower_expression_to_temp(ctx, length)?;
            ctx.add_statement(Statement::Call {
                target: Some(destination.clone()),
                function: Value::Function {
                    name: "__runtime_string_substring".to_string(),
                    ty: None,
                },
                args: vec![string_val, start_val, length_val],
                span: *span,
            });
        }

        // str_contains(s, ch) — 检测字符串是否包含指定 ASCII 字节值
        // 调用运行时 __runtime_string_contains(str_ptr, char_code) -> 0|1
        Expr::StrContains { string, char_code, span } => {
            let string_val = lower_expression_to_temp(ctx, string)?;
            let char_code_val = lower_expression_to_temp(ctx, char_code)?;
            ctx.add_statement(Statement::Call {
                target: Some(destination.clone()),
                function: Value::Function {
                    name: "__runtime_string_contains".to_string(),
                    ty: None,
                },
                args: vec![string_val, char_code_val],
                span: *span,
            });
        }

        // split_count(s, sep) — 统计按分隔符分割后的字段数量
        // 调用运行时 __runtime_split_count(str_ptr, sep_code) -> count
        Expr::SplitCount { string, separator, span } => {
            let string_val = lower_expression_to_temp(ctx, string)?;
            let sep_val = lower_expression_to_temp(ctx, separator)?;
            ctx.add_statement(Statement::Call {
                target: Some(destination.clone()),
                function: Value::Function {
                    name: "__runtime_split_count".to_string(),
                    ty: None,
                },
                args: vec![string_val, sep_val],
                span: *span,
            });
        }

        // trim(s) — 去除字符串首尾空格
        // 调用运行时 __runtime_trim(str_ptr) -> new_str_ptr
        Expr::Trim { string, span } => {
            let string_val = lower_expression_to_temp(ctx, string)?;
            ctx.add_statement(Statement::Call {
                target: Some(destination.clone()),
                function: Value::Function {
                    name: "__runtime_trim".to_string(),
                    ty: None,
                },
                args: vec![string_val],
                span: *span,
            });
        }

        // char_to_string(expr) — 将 ASCII 码(number) 转换为单字符字符串
        // 调用运行时 __runtime_char_to_string(ascii_code) -> str_ptr
        Expr::CharToString { expr, span } => {
            let value = lower_expression_to_temp(ctx, expr)?;
            ctx.add_statement(Statement::Call {
                target: Some(destination.clone()),
                function: Value::Function {
                    name: "__runtime_char_to_string".to_string(),
                    ty: None,
                },
                args: vec![value],
                span: *span,
            });
        }

        // to_string(expr) — 将 number 转换为字符串
        // 调用运行时 __runtime_to_string(value) -> str_ptr
        Expr::ToString { expr, span } => {
            let value = lower_expression_to_temp(ctx, expr)?;
            ctx.add_statement(Statement::Call {
                target: Some(destination.clone()),
                function: Value::Function {
                    name: "__runtime_to_string".to_string(),
                    ty: None,
                },
                args: vec![value],
                span: *span,
            });
        }

        Expr::TupleLiteral { elements, span } => {
            // 将元组转换为匿名结构体: (a, b, c) → Struct { name: "__tuple_3", fields: { _0: a, _1: b, _2: c } }
            let n = elements.len();
            let struct_name = format!("__tuple_{}", n);

            // 🔧 注册元组 struct 类型到 program.struct_types，确保 LIR 能查找 layout 信息
            if ctx.program.struct_types.get(&struct_name).is_none() {
                let mir_fields: Vec<crate::ir::MirStructField> = (0..n)
                    .map(|i| crate::ir::MirStructField {
                        name: format!("_{}", i),
                        field_type: "number".to_string(),
                    })
                    .collect();
                ctx.program.add_struct_type(crate::ir::MirStructType {
                    name: struct_name.clone(),
                    fields: mir_fields,
                });
            }

            let mut mir_fields = std::collections::BTreeMap::new();
            for (i, elem) in elements.iter().enumerate() {
                let elem_value = lower_expression_to_temp(ctx, elem)?;
                mir_fields.insert(format!("_{}", i), elem_value);
            }

            let struct_value = Value::Struct {
                name: struct_name,
                fields: mir_fields,
                ty: None,
            };

            ctx.add_statement(Statement::Assign {
                target: destination.clone(),
                source: struct_value,
                span: *span,
            });
        }

        Expr::TupleAccess { object, index, span } => {
            // 元组索引访问转为字段访问: t.1 → field_access(t, "_1")
            let object_value = lower_expression_to_temp(ctx, object)?;
            ctx.add_statement(Statement::FieldAccess {
                target: destination.clone(),
                object: object_value,
                field: format!("_{}", index),
                span: *span,
            });
        }

        Expr::Reference { expr, span } => {
            // R7-3 修复：对于简单变量引用，直接使用变量的绑定值作为引用目标，
            // 避免创建副本导致引用和原变量不共享存储。
            // 当变量通过 FieldAssign 修改时，引用能正确看到更新。
            let reference_target = match expr.as_ref() {
                karte_hir::Expr::Identifier { name, .. } => {
                    if let Some(binding) = ctx.lookup_variable(name) {
                        // 变量已绑定为 Reference（如被闭包捕获），直接透传
                        if let Value::Reference { .. } = &binding.value {
                            // 已是引用类型，直接赋值（不再嵌套包装）
                            let existing_ref = binding.value.clone();
                            ctx.add_statement(Statement::Assign {
                                target: destination.clone(),
                                source: existing_ref,
                                span: *span,
                            });
                            return Ok(());
                        }
                        // 普通变量：直接使用绑定值，不创建副本
                        binding.value.clone()
                    } else {
                        // 未找到变量，走默认路径（会报错）
                        lower_expression_to_temp(ctx, expr)?
                    }
                }
                _ => {
                    // 非简单变量表达式，走默认路径
                    lower_expression_to_temp(ctx, expr)?
                }
            };

            // 创建引用值并赋值给目标
            let reference_value = Value::Reference {
                value: Box::new(reference_target),
                ty: None,
            };

            ctx.add_statement(Statement::Assign {
                target: destination.clone(),
                source: reference_value,
                span: *span,
            });
        }

        Expr::Dereference { expr, span } => {
            // 1. 计算被解引用表达式的值
            let reference_value = lower_expression_to_temp(ctx, expr)?;

            // 2. 添加解引用语句
            ctx.add_statement(Statement::Dereference {
                target: destination.clone(),
                reference: reference_value,
                span: *span,
            });
        }

        Expr::HeapAllocate {
            value,
            ownership,
            span,
        } => {
            let mut layout = infer_heap_layout_from_expr(value);
            layout.ownership = *ownership;
            let heap_ptr = ctx.new_temp();

            ctx.add_statement(Statement::Allocate {
                target: heap_ptr.clone(),
                layout: layout.clone(),
                span: *span,
            });

            let stored_value = lower_expression_to_temp(ctx, value)?;
            ctx.add_statement(Statement::Store {
                target: heap_ptr.clone(),
                value: stored_value,
                span: *span,
            });

            ctx.add_statement(Statement::Assign {
                target: destination.clone(),
                source: heap_ptr,
                span: *span,
            });
        }

        Expr::HeapFree { pointer, span } => {
            let pointer_value = lower_expression_to_temp(ctx, pointer)?;
            ctx.add_statement(Statement::Deallocate {
                pointer: pointer_value,
                layout: unknown_heap_layout(),
                span: *span,
            });

            ctx.add_statement(Statement::Assign {
                target: destination.clone(),
                source: Value::Unit,
                span: *span,
            });
        }

        Expr::Retain { pointer, span } => {
            let pointer_value = lower_expression_to_temp(ctx, pointer)?;
            ctx.add_statement(Statement::Retain {
                value: pointer_value,
                span: *span,
            });
            ctx.add_statement(Statement::Assign {
                target: destination.clone(),
                source: Value::Unit,
                span: *span,
            });
        }

        Expr::Release { pointer, span } => {
            let pointer_value = lower_expression_to_temp(ctx, pointer)?;
            ctx.add_statement(Statement::Release {
                value: pointer_value,
                span: *span,
            });
            ctx.add_statement(Statement::Assign {
                target: destination.clone(),
                source: Value::Unit,
                span: *span,
            });
        }

        Expr::UnsafeLoad { addr, byte_size, span } => {
            let addr_value = lower_expression_to_temp(ctx, addr)?;
            ctx.add_statement(Statement::UnsafeLoad {
                target: destination.clone(),
                addr: addr_value,
                byte_size: *byte_size,
                span: *span,
            });
        }

        Expr::UnsafeStore { addr, value, byte_size, span } => {
            let addr_value = lower_expression_to_temp(ctx, addr)?;
            let val_value = lower_expression_to_temp(ctx, value)?;
            ctx.add_statement(Statement::UnsafeStore {
                addr: addr_value,
                value: val_value,
                byte_size: *byte_size,
                span: *span,
            });
            ctx.add_statement(Statement::Assign {
                target: destination.clone(),
                source: Value::Unit,
                span: *span,
            });
        }

        Expr::RuntimeGlobal { name, span } => {
            ctx.add_statement(Statement::RuntimeGlobal {
                target: destination.clone(),
                global_name: name.clone(),
                span: *span,
            });
        }

        Expr::GcRegOp { is_push, span } => {
            ctx.add_statement(Statement::GcRegOp {
                target: destination.clone(),
                is_push: *is_push,
                span: *span,
            });
        }

        Expr::Assignment {
            target,
            value,
            span,
        } => {
            handle_assignment(ctx, target, value, *span)?;
            ctx.add_statement(Statement::Assign {
                target: destination.clone(),
                source: Value::Unit,
                span: *span,
            });
        }

        // ===== 类型转换 (as 表达式) =====
        Expr::TypeCast { expr: inner_expr, target_type, span } => {
            // 先 lower 内部表达式到临时变量
            let mut source = lower_expression_to_temp(ctx, inner_expr)?;
            let src_ty = ctx.get_expr_type(inner_expr);
            if !matches!(src_ty, Type::Unknown) {
                set_value_type(&mut source, src_ty);
            } else if let Some(fk) = ctx.float_kind_of(inner_expr, &source) {
                set_value_type(&mut source, Type::Float(fk));
            }

            // 从 target_type 提取位宽和符号性（支持真实 f32/f64 浮点转换）
            let (dst_bits, signed) = match target_type {
                Type::Int(kind) => ((kind.size_in_bytes() * 8) as u8, kind.is_signed()),
                Type::Number => (64, true), // Number 等同于 i64
                Type::Bool => (8, false),   // Bool 用 U8 表示
                Type::Float(karte_hir::types::FloatKind::F32) => (32, true),
                Type::Float(karte_hir::types::FloatKind::F64) => (64, true),
                _ => {
                    // 不支持的转换目标类型，直接透传
                    lower_expression(ctx, inner_expr, destination)?;
                    return Ok(());
                }
            };

            let mut target = ctx.new_temp();
            set_value_type(&mut target, target_type.clone());
            ctx.record_temp_type(&target, target_type.clone());
            ctx.record_temp_type(destination, target_type.clone());

            ctx.add_statement(Statement::TypeCast {
                target: target.clone(),
                source,
                dst_bits,
                signed,
                span: *span,
            });

            // 将结果移动到目标寄存器
            let mut dst_typed = destination.clone();
            set_value_type(&mut dst_typed, target_type.clone());
            ctx.add_statement(Statement::Assign {
                target: dst_typed,
                source: target,
                span: *span,
            });
        }
    }
    Ok(())
}

/// 降低Lambda表达式
///
/// Lambda表达式被转换为：
/// 1. 闭包结构体（包含function_ptr和env_ptr）
/// 2. 独立的MIR函数（带有__env参数）
fn lower_lambda_expression(
    ctx: &mut LoweringContext,
    expr: &karte_hir::Expr,
    destination: &Value,
) -> Result<(), Vec<String>> {
    // 提取Lambda表达式的各个部分
    let (params, body, span) = match expr {
        karte_hir::Expr::Lambda {
            params, body, span, ..
        } => (params, body, span),
        _ => unreachable!(),
    };
    let span = *span;

    // 获取Lambda的推断类型（如果存在）
    let lambda_type = ctx.get_lambda_type(expr);

    // 计算闭包结构体的类型
    let closure_type = match lambda_type.as_ref() {
        Some(karte_hir::Type::Function {
            params,
            return_type,
            effects,
        })
        | Some(karte_hir::Type::Closure {
            params,
            return_type,
            effects,
        }) => Some(karte_hir::Type::Closure {
            params: params.clone(),
            return_type: return_type.clone(),
            effects: effects.clone(),
        }),
        _ => None,
    };

    // 1. 分析Lambda体中使用的自由变量（闭包捕获）
    let mut free_vars = Vec::new();
    let mut captured_var_locations = Vec::new();

    // 收集Lambda体中引用的所有变量
    let referenced_vars = collect_referenced_variables(body);
    let param_names: Vec<String> = params.iter().map(|p| p.name.clone()).collect();

    // 找出不是参数的变量（即需要捕获的自由变量）
    for var_name in referenced_vars {
        if !param_names.contains(&var_name) {
            if let Some(binding) = ctx.lookup_variable(&var_name).cloned() {
                free_vars.push(var_name.clone());

                // 解析绑定值，检查变量是否已被外层闭包捕获
                let resolved_value = ctx.resolve_value(&binding.value);

                match &resolved_value {
                    // 变量已被外层闭包捕获（值为 Reference）
                    // 此时 Reference 内部的 Temp 已经持有 shared_location 的地址，
                    // 直接复用，不需要创建新的堆分配和间接层
                    Value::Reference { value: inner, .. } => {
                        captured_var_locations.push(inner.as_ref().clone());
                    }
                    // 变量首次被捕获，创建新的 shared_location（堆分配）
                    _ => {
                        // 结构体变量的闭包捕获需要特殊处理：
                        // 基本类型（number, bool）：shared_location 直接存储值（8字节）
                        // 结构体类型：需要先在堆上创建结构体副本，shared_location 存储
                        // 指向堆副本的指针。因为 lambda 中通过 Dereference + FieldAccess
                        // 访问字段，Dereference 返回的必须是指向结构体的指针（不是值）。
                        if let Some(ref struct_name) = binding.struct_name {
                            // 结构体变量：两步堆分配
                            let struct_type = ctx.program.get_struct_type(struct_name);
                            let struct_size = struct_type
                                .map(|t| t.fields.len().max(1) * 8)
                                .unwrap_or(8);
                            
                            // 第一步：在堆上分配结构体副本
                            let heap_copy = ctx.new_temp();
                            ctx.add_statement(Statement::HeapAlloc {
                                target: heap_copy.clone(),
                                size: struct_size,
                                object_type: "struct_copy".to_string(),
                                span,
                            });
                            // 将结构体值复制到堆副本
                            ctx.add_statement(Statement::Store {
                                target: heap_copy.clone(),
                                value: binding.value.clone(),
                                span,
                            });
                            
                            // 第二步：shared_location 存储指向堆副本的指针（8字节）
                            let shared_location = ctx.new_temp();
                            ctx.add_statement(Statement::HeapAlloc {
                                target: shared_location.clone(),
                                size: 8,
                                object_type: "shared_var".to_string(),
                                span,
                            });
                            // 存储堆副本的地址到 shared_location
                            ctx.add_statement(Statement::Store {
                                target: shared_location.clone(),
                                value: heap_copy,
                                span,
                            });

                            ctx.update_variable(
                                &var_name,
                                Value::Reference {
                                    value: Box::new(shared_location.clone()),
                                    ty: None,
                                },
                                None,
                            );

                            captured_var_locations.push(shared_location);
                        } else {
                            // 基本类型变量：shared_location 直接存储值
                            let shared_location = ctx.new_temp();
                            let alloc_size = ctx.heap_alloc_size_for_value(&binding.value);
                            ctx.add_statement(Statement::HeapAlloc {
                                target: shared_location.clone(),
                                size: alloc_size,
                                object_type: "shared_var".to_string(),
                                span,
                            });

                            ctx.add_statement(Statement::Store {
                                target: shared_location.clone(),
                                value: binding.value.clone(),
                                span,
                            });

                            ctx.update_variable(
                                &var_name,
                                Value::Reference {
                                    value: Box::new(shared_location.clone()),
                                    ty: None,
                                },
                                None,
                            );

                            captured_var_locations.push(shared_location);
                        }
                    }
                }
            }
        }
    }

    // 2. 生成唯一的函数名
    let lambda_name = format!("lambda${}", ctx.lambda_counter);
    ctx.lambda_counter += 1;

    // 3. 创建闭包结构体
    if captured_var_locations.is_empty() {
        // 无捕获变量，创建简单的函数闭包
        let mut closure_fields = std::collections::BTreeMap::new();
        closure_fields.insert(
            "function_ptr".to_string(),
            Value::Function {
                name: lambda_name.clone(),
                ty: lambda_type.clone(),
            },
        );
        closure_fields.insert("env_ptr".to_string(), Value::Number { value: 0, ty: None }); // 空环境

        ctx.add_statement(Statement::Assign {
            target: destination.clone(),
            source: Value::Struct {
                name: "Closure".to_string(),
                fields: closure_fields,
                ty: closure_type.clone(),
            },
            span,
        });
    } else {
        // 有捕获变量，需要分配堆环境存储共享位置指针
        let env_temp = ctx.new_temp();
        ctx.add_statement(Statement::HeapAlloc {
            target: env_temp.clone(),
            size: captured_var_locations.len() * 8, // 每个位置指针8字节
            object_type: "closure_env".to_string(),
            span,
        });

        // 将共享变量位置存储到环境中
        for (i, shared_location) in captured_var_locations.iter().enumerate() {
            let offset_temp = ctx.new_temp();
            ctx.add_statement(Statement::BinaryOp {
                target: offset_temp.clone(),
                left: env_temp.clone(),
                op: crate::ir::BinaryOperator::Add,
                right: Value::Number {
                    value: (i * 8) as i64,
                    ty: None,
                },
                operand_type: None,
                span,
            });
            ctx.add_statement(Statement::Store {
                target: offset_temp.clone(),
                value: shared_location.clone(),
                span,
            });
        }

        // 创建闭包结构体
        let mut closure_fields = std::collections::BTreeMap::new();
        closure_fields.insert(
            "function_ptr".to_string(),
            Value::Function {
                name: lambda_name.clone(),
                ty: lambda_type.clone(),
            },
        );
        closure_fields.insert("env_ptr".to_string(), env_temp);

        ctx.add_statement(Statement::Assign {
            target: destination.clone(),
            source: Value::Struct {
                name: "Closure".to_string(),
                fields: closure_fields,
                ty: closure_type.clone(),
            },
            span,
        });
    }

    // 4. 创建lambda函数，参数包含统一的__env + 原始参数（即使无捕获也保留__env以匹配统一ABI）
    let mut all_params = vec!["__env".to_string()];
    all_params.extend(param_names.clone());

    // 暂存当前函数上下文
    let original_function_name = ctx.current_function_name.clone();
    let original_block = ctx.current_block;
    let original_scopes = ctx.clone_scopes();

    // 5. 开始新函数
    // Lambda 参数类型：__env 无类型，其他参数从 lambda_type 中提取
    let mut all_param_types: Vec<Option<karte_hir::types::Type>> = vec![None]; // __env
    if let Some(karte_hir::Type::Function { params: ptypes, .. }) = &lambda_type {
        all_param_types.extend(ptypes.iter().map(|t| Some(t.clone())));
    } else {
        all_param_types.extend(param_names.iter().map(|_| None));
    }
    ctx.start_function(lambda_name.clone(), all_params, all_param_types);

    // 设置函数的类型信息（如果已知）
    if let Some(lambda_type) = lambda_type {
        let current_fn = ctx.current_function_mut();
        match lambda_type {
            karte_hir::Type::Function {
                params: param_types,
                return_type,
                ..
            }
            | karte_hir::Type::Closure {
                params: param_types,
                return_type,
                ..
            } => {
                // 注意：all_params 包含 __env 作为第一个参数，但 param_types 不包含 __env
                // 因此我们只设置原始参数的类型，跳过 __env
                if param_types.len() == params.len() {
                    current_fn.param_types = param_types;
                    current_fn.return_type = Some(*return_type);
                }
            }
            _ => {
                // 其他类型，如 Unknown、Var 等，不设置类型信息
            }
        }
    }

    if !free_vars.is_empty() {
        if let Some(env_binding) = ctx.lookup_variable("__env").cloned() {
            let env_value = env_binding.value.clone();
            for (index, captured_name) in free_vars.iter().enumerate() {
                let slot_ptr = ctx.new_temp();
                ctx.add_statement(Statement::BinaryOp {
                    target: slot_ptr.clone(),
                    left: env_value.clone(),
                    op: MirBinaryOp::Add,
                    right: Value::Number {
                        value: (index * 8) as i64,
                        ty: None,
                    },
                    operand_type: None,
                    span,
                });

                let shared_location = ctx.new_temp();
                ctx.add_statement(Statement::Dereference {
                    target: shared_location.clone(),
                    reference: slot_ptr,
                    span,
                });

                ctx.bind_variable(
                    captured_name.clone(),
                    Value::Reference {
                        value: Box::new(shared_location),
                        ty: None,
                    },
                    None,
                );
            }
        }
    }

    let return_val = ctx.new_temp();
    lower_expression(ctx, body, &return_val)?;
    maybe_retain_for_escape(ctx, body, &return_val);

    // 推断Lambda的返回类型并注册
    // 对于identity闭包等情况，返回值可能是函数或闭包类型
    infer_and_register_lambda_return_type(ctx, body, &lambda_name, &return_val);

    ctx.exit_scope(body.span(), false);
    ctx.set_terminator(Terminator::Return {
        value: Some(return_val),
        span: body.span(),
    });

    // 恢复原始函数上下文
    ctx.current_function_name = original_function_name;
    ctx.current_block = original_block;
    ctx.restore_scopes(original_scopes);

    Ok(())
}

/// 推断并注册Lambda的返回类型
///
/// 分析Lambda body表达式，尝试推断其返回类型
/// 特别处理identity闭包等返回函数/闭包的情况
fn infer_and_register_lambda_return_type(
    ctx: &mut LoweringContext,
    body: &Expr,
    lambda_name: &str,
    return_val: &Value,
) {
    // 检查返回值是否已经解析为函数或闭包
    let resolved_return_val = ctx.resolve_value(return_val);

    let should_register_callable = match &resolved_return_val {
        Value::Function { .. } | Value::Closure { .. } => true,
        Value::Struct { name, .. } => name == "Closure",
        _ => {
            // 如果body是简单的标识符，检查该标识符
            if let Expr::Identifier { name: var_name, .. } = body {
                if let Some(binding) = ctx.lookup_variable(var_name) {
                    let resolved_binding = ctx.resolve_value(&binding.value);
                    match &resolved_binding {
                        Value::Function { .. } | Value::Closure { .. } => true,
                        Value::Struct { name, .. } => name == "Closure",
                        _ => false,
                    }
                } else {
                    false
                }
            } else {
                false
            }
        }
    };

    if should_register_callable {
        // Lambda返回可调用类型，注册为闭包类型
        // 使用一个泛型的闭包签名
        let callable_type = karte_hir::Type::closure(
            vec![],                                  // 参数类型未知
            karte_hir::Type::Unknown,                // 返回类型未知
        );
        ctx.register_function_return_type(lambda_name.to_string(), callable_type);
    }
}

/// 闭包调用后检查并标注返回值类型
///
/// 对于identity闭包等运行时才能确定返回类型的情况，
/// 在调用后检查返回值实际内容并标注类型
fn annotate_closure_return_value(ctx: &mut LoweringContext, destination: &Value, args: &[Value]) {
    // 采用启发式方法：如果调用闭包时传入了函数类型参数，
    // 则该闭包可能返回该函数（比如identity闭包）
    // 单参数情况：假设返回值可能是该函数
    // 多参数情况：暂时不做假设，因为可能是高阶函数

    if args.len() == 1 {
        let arg = &args[0];
        let resolved = ctx.resolve_value(arg);

        let is_callable = matches!(&resolved, Value::Function { .. } | Value::Closure { .. })
            || matches!(&resolved, Value::Struct { name, .. } if name == "Closure");

        if is_callable {
            if let Value::Temp { id, .. } = destination {
                ctx.temp_value_map.insert(*id, resolved);
            }
        }
    }
    // 注意：对于多参数闭包如 |func, val| { func(val) }，
    // 我们不能简单假设返回值类型，因为需要更复杂的控制流分析
}

/// 在函数调用后标注返回值的类型信息
///
/// ~~旧版~~：如果函数返回类型是 Function 或 Closure，往 temp_value_map 插入虚假占位符。
/// 这导致运行时的真实 Closure 结构体被覆盖为 Value::Function（名字是虚假的），
/// 后续调用生成 Statement::Call 指向不存在的函数标签，JIT 报 "未定义的标签"。
///
/// 正确做法：不做任何覆盖。函数返回的实际运行时值（Closure 结构体或函数指针）
/// 已由 MIR lowering 正确生成（lower_lambda_expression / 函数体 lowering）。
/// 保持 Value::Temp 不被覆盖，后续 resolve_value 返回 Temp 本身，
/// 调用路径走通用的 Closure 结构体间接调用（FieldAccess + CallIndirect）。
fn annotate_function_return_type(
    _ctx: &mut LoweringContext,
    _function_name: &str,
    _destination: &Value,
) {
    // 故意为空：不再往 temp_value_map 插入虚假占位符。
    // 运行时值由 MIR lowering 正确生成，不需要类型注解覆盖。
}

/// 降低函数调用表达式
///
/// 支持三种调用模式：
/// 1. 直接全局函数调用
/// 2. 模块符号调用
/// 3. 闭包调用（通过结构体）
fn lower_function_call(
    ctx: &mut LoweringContext,
    function: &Expr,
    args: &[Expr],
    destination: &Value,
    span: karte_diagnostics::Span,
) -> Result<(), Vec<String>> {
    // Special handling for identifiers that might be functions or closures
    if let Expr::Identifier { name, .. } = function {
        // 处理 print 内建函数
        if name == "print" {
            // print 只接受一个参数
            if args.len() != 1 {
                ctx.errors.push("print 函数只接受一个参数".to_string());
                return Err(ctx.errors.clone());
            }
            let arg_val = lower_expression_to_temp(ctx, &args[0])?;

            // 根据参数的实际推断类型选择运行时函数
            let arg_type = ctx.get_expr_type(&args[0]);
            let runtime_fn = match &arg_type {
                karte_hir::Type::String => "__runtime_print_string",
                karte_hir::Type::Bool => "__runtime_print_bool",
                _ => "__runtime_print_number",
            };

            ctx.add_statement(Statement::Call {
                target: Some(destination.clone()),
                function: Value::Function {
                    name: runtime_fn.to_string(),
                    ty: None,
                },
                args: vec![arg_val],
                span,
            });
            return Ok(());
        }

        // 通用内存原语：gc_alloc, mem_load64, mem_store64
        if name == "gc_alloc" {
            if args.len() != 1 {
                ctx.errors.push("gc_alloc 需要一个参数 (size)".to_string());
                return Err(ctx.errors.clone());
            }
            let size_val = lower_expression_to_temp(ctx, &args[0])?;
            ctx.add_statement(Statement::Call {
                target: Some(destination.clone()),
                function: Value::Function {
                    name: "__runtime_gc_alloc".to_string(),
                    ty: None,
                },
                args: vec![size_val],
                span,
            });
            return Ok(());
        }
        // unsafe_cast(value) — 编译时类型转换，运行时 no-op
        if name == "unsafe_cast" {
            if args.len() != 1 {
                ctx.errors.push("unsafe_cast 需要一个参数".to_string());
                return Err(ctx.errors.clone());
            }
            let val = lower_expression_to_temp(ctx, &args[0])?;
            ctx.add_statement(Statement::Assign {
                target: destination.clone(),
                source: val,
                span,
            });
            return Ok(());
        }

        // raw_syscall6(sysno, a1, a2, a3, a4, a5, a6) -> result
        // 通用 syscall 入口（Go 风格），直接调用 Runtime
        if name == "raw_syscall6" {
            if args.len() != 7 {
                ctx.errors.push("raw_syscall6 需要 7 个参数 (sysno, a1..a6)".to_string());
                return Err(ctx.errors.clone());
            }
            let arg_vals: Vec<Value> = args.iter().map(|a| lower_expression_to_temp(ctx, a)).collect::<Result<_, _>>()?;
            ctx.add_statement(Statement::Call {
                target: Some(destination.clone()),
                function: Value::Function { name: "__runtime_raw_syscall6".to_string(), ty: None },
                args: arg_vals,
                span,
            });
            return Ok(());
        }

        // Wave 10: 硬件浮点开方内置函数 `sqrt(x: f64/f32) -> f64/f32`
        if name == "sqrt" && ctx.lookup_variable(name).is_none() && !ctx.program.functions.contains_key(name) {
            if args.len() != 1 {
                ctx.errors.push(format!("sqrt 需要 1 个参数，实际得到 {}", args.len()));
                return Err(ctx.errors.clone());
            }
            let mut arg_val = lower_expression_to_temp(ctx, &args[0])?;
            let float_kind = ctx
                .float_kind_of(&args[0], &arg_val)
                .unwrap_or(karte_hir::types::FloatKind::F64);
            let fty = karte_hir::Type::Float(float_kind);
            set_value_type(&mut arg_val, fty.clone());
            ctx.record_temp_type(destination, fty.clone());
            let mut target_val = destination.clone();
            set_value_type(&mut target_val, fty);
            ctx.add_statement(Statement::Call {
                target: Some(target_val),
                function: Value::Function {
                    name: "__builtin_sqrt".to_string(),
                    ty: None,
                },
                args: vec![arg_val],
                span,
            });
            return Ok(());
        }

        // Wave 8: 跨平台 OS Syslib 与 O(N) GC-safe StringBuilder 内置函数
        const EXTERN_SYS_SB_BUILTINS: &[(&str, &str, usize)] = &[
            ("sys_read_file", "__extern_karte_rt_sys_read_file", 1),
            ("sys_write_file", "__extern_karte_rt_sys_write_file", 2),
            ("sys_file_exists", "__extern_karte_rt_sys_file_exists", 1),
            ("sys_remove_file", "__extern_karte_rt_sys_remove_file", 1),
            ("sys_eprintln", "__extern_karte_rt_sys_eprintln", 1),
            ("sys_env_get", "__extern_karte_rt_sys_env_get", 1),
            ("sys_clock_ns", "__extern_karte_rt_sys_clock_monotonic_ns", 0),
            ("sb_new", "__extern_karte_rt_sb_new", 1),
            ("sb_push_str", "__extern_karte_rt_sb_push_str", 2),
            ("sb_push_char", "__extern_karte_rt_sb_push_char", 2),
            ("sb_push_int", "__extern_karte_rt_sb_push_int", 2),
            ("sb_len", "__extern_karte_rt_sb_len", 1),
            ("sb_finish", "__extern_karte_rt_sb_finish", 1),
        ];
        if let Some(&(_, extern_fn, expected_arity)) =
            EXTERN_SYS_SB_BUILTINS.iter().find(|&&(builtin, _, _)| builtin == name)
        {
            if args.len() != expected_arity {
                ctx.errors.push(format!(
                    "{} 需要 {} 个参数，实际得到 {}",
                    name,
                    expected_arity,
                    args.len()
                ));
                return Err(ctx.errors.clone());
            }
            let arg_vals: Vec<Value> = args
                .iter()
                .map(|a| lower_expression_to_temp(ctx, a))
                .collect::<Result<_, _>>()?;
            ctx.add_statement(Statement::Call {
                target: Some(destination.clone()),
                function: Value::Function {
                    name: extern_fn.to_string(),
                    ty: None,
                },
                args: arg_vals,
                span,
            });
            return Ok(());
        }

        if name == "mem_load64" {
            if args.len() != 1 {
                ctx.errors.push("mem_load64 需要一个参数 (addr)".to_string());
                return Err(ctx.errors.clone());
            }
            let addr_val = lower_expression_to_temp(ctx, &args[0])?;
            ctx.add_statement(Statement::Call {
                target: Some(destination.clone()),
                function: Value::Function {
                    name: "__runtime_mem_load64".to_string(),
                    ty: None,
                },
                args: vec![addr_val],
                span,
            });
            return Ok(());
        }
        if name == "mem_store64" {
            if args.len() != 2 {
                ctx.errors.push("mem_store64 需要两个参数 (addr, value)".to_string());
                return Err(ctx.errors.clone());
            }
            let addr_val = lower_expression_to_temp(ctx, &args[0])?;
            let val_val = lower_expression_to_temp(ctx, &args[1])?;
            ctx.add_statement(Statement::Call {
                target: Some(destination.clone()),
                function: Value::Function {
                    name: "__runtime_mem_store64".to_string(),
                    ty: None,
                },
                args: vec![addr_val, val_val],
                span,
            });
            return Ok(());
        }

        // 字符串内容比较
        if name == "str_equal" {
            if args.len() != 2 {
                ctx.errors.push("str_equal 需要两个参数 (left, right)".to_string());
                return Err(ctx.errors.clone());
            }
            let left_val = lower_expression_to_temp(ctx, &args[0])?;
            let right_val = lower_expression_to_temp(ctx, &args[1])?;
            ctx.add_statement(Statement::Call {
                target: Some(destination.clone()),
                function: Value::Function {
                    name: "__runtime_string_equal".to_string(),
                    ty: None,
                },
                args: vec![left_val, right_val],
                span,
            });
            return Ok(());
        }
        if name == "str_compare" {
            if args.len() != 2 {
                ctx.errors.push("str_compare 需要两个参数 (left, right)".to_string());
                return Err(ctx.errors.clone());
            }
            let left_val = lower_expression_to_temp(ctx, &args[0])?;
            let right_val = lower_expression_to_temp(ctx, &args[1])?;
            ctx.add_statement(Statement::Call {
                target: Some(destination.clone()),
                function: Value::Function {
                    name: "__runtime_string_compare".to_string(),
                    ty: None,
                },
                args: vec![left_val, right_val],
                span,
            });
            return Ok(());
        }

        // 处理 len 内建函数（方法调用解糖：arr.len() → len(arr)）
        if name == "len" && args.len() == 1 {
            let arg_type = ctx.get_expr_type(&args[0]);
            match &arg_type {
                karte_hir::Type::Array { .. } => {
                    // 数组长度：解引用数组指针（header 第一个字段）
                    let array_val = lower_expression_to_temp(ctx, &args[0])?;
                    ctx.add_statement(Statement::Dereference {
                        target: destination.clone(),
                        reference: array_val,
                        span,
                    });
                    return Ok(());
                }
                karte_hir::Type::String => {
                    // 字符串长度：调用运行时函数
                    let str_val = lower_expression_to_temp(ctx, &args[0])?;
                    ctx.add_statement(Statement::Call {
                        target: Some(destination.clone()),
                        function: Value::Function {
                            name: "__runtime_string_length".to_string(),
                            ty: None,
                        },
                        args: vec![str_val],
                        span,
                    });
                    return Ok(());
                }
                _ => {
                    // 未知类型，尝试作为数组处理
                    let array_val = lower_expression_to_temp(ctx, &args[0])?;
                    ctx.add_statement(Statement::Dereference {
                        target: destination.clone(),
                        reference: array_val,
                        span,
                    });
                    return Ok(());
                }
            }
        }

        // 处理 abs 内建函数（方法调用解糖：x.abs() → abs(x)）
        if name == "abs" && args.len() == 1 {
            let value_temp = lower_expression_to_temp(ctx, &args[0])?;

            let neg_block = ctx.new_block();
            let pos_block = ctx.new_block();
            let merge_block = ctx.new_block();

            let cmp_temp = ctx.new_temp();
            ctx.add_statement(Statement::BinaryOp {
                target: cmp_temp.clone(),
                left: value_temp.clone(),
                op: MirBinaryOp::LessThan,
                right: Value::Number { value: 0, ty: None },
                operand_type: None,
                span,
            });

            ctx.set_terminator(Terminator::Branch {
                condition: cmp_temp,
                then_block: neg_block,
                else_block: pos_block,
                span,
            });

            ctx.set_current_block(neg_block);
            let neg_temp = ctx.new_temp();
            ctx.add_statement(Statement::UnaryOp {
                target: neg_temp.clone(),
                op: crate::ir::UnaryOperator::Minus,
                operand: value_temp.clone(),
                span,
            });
            ctx.add_statement(Statement::Assign {
                target: destination.clone(),
                source: neg_temp,
                span,
            });
            ctx.set_terminator(Terminator::Goto {
                target: merge_block,
                span,
            });

            ctx.set_current_block(pos_block);
            ctx.add_statement(Statement::Assign {
                target: destination.clone(),
                source: value_temp,
                span,
            });
            ctx.set_terminator(Terminator::Goto {
                target: merge_block,
                span,
            });

            ctx.set_current_block(merge_block);
            return Ok(());
        }

        // 处理 min/max 内建函数
        if (name == "min" || name == "max") && args.len() == 2 {
            let left_temp = lower_expression_to_temp(ctx, &args[0])?;
            let right_temp = lower_expression_to_temp(ctx, &args[1])?;

            let op = if name == "min" { MirBinaryOp::LessThan } else { MirBinaryOp::GreaterThan };

            let then_block = ctx.new_block();
            let else_block = ctx.new_block();
            let merge_block = ctx.new_block();

            let cmp_temp = ctx.new_temp();
            ctx.add_statement(Statement::BinaryOp {
                target: cmp_temp.clone(),
                left: left_temp.clone(),
                op,
                right: right_temp.clone(),
                operand_type: None,
                span,
            });

            ctx.set_terminator(Terminator::Branch {
                condition: cmp_temp,
                then_block,
                else_block,
                span,
            });

            ctx.set_current_block(then_block);
            ctx.add_statement(Statement::Assign {
                target: destination.clone(),
                source: left_temp,
                span,
            });
            ctx.set_terminator(Terminator::Goto {
                target: merge_block,
                span,
            });

            ctx.set_current_block(else_block);
            ctx.add_statement(Statement::Assign {
                target: destination.clone(),
                source: right_temp,
                span,
            });
            ctx.set_terminator(Terminator::Goto {
                target: merge_block,
                span,
            });

            ctx.set_current_block(merge_block);
            return Ok(());
        }

        // 首先检查变量环境中的绑定，并解析实际值
        let resolved_value = if let Some(binding) = ctx.lookup_variable(name) {
            let resolved = ctx.resolve_value(&binding.value);
            Some(resolved)
        } else if ctx.is_known_function(name) {
            Some(Value::Function {
                name: name.clone(),
                ty: None,
            })
        } else {
            None
        };

        if let Some(Value::Function {
            name: func_name, ..
        }) = resolved_value
        {
            // 如果解析后的值是函数类型，直接调用
            let arg_vals: Vec<Value> = args
                .iter()
                .map(|a| lower_expression_to_temp(ctx, a))
                .collect::<Result<_, _>>()?;

            for (arg_expr, arg_val) in args.iter().zip(arg_vals.iter()) {
                if matches!(
                    infer_expr_ownership(ctx, arg_expr),
                    Some(OwnershipKind::RefCounted)
                ) && !expr_creates_new_ref(arg_expr)
                {
                    ctx.add_statement(Statement::Retain {
                        value: arg_val.clone(),
                        span: arg_expr.span(),
                    });
                }
            }

            ctx.add_statement(Statement::Call {
                target: Some(destination.clone()),
                function: Value::Function {
                    name: func_name.clone(),
                    ty: None,
                },
                args: arg_vals,
                span,
            });
            // 标注返回类型（如果返回函数/闭包）
            annotate_function_return_type(ctx, &func_name, destination);
            return Ok(());
        }
    }

    // Special-case: direct module symbol access (module::symbol(...))
    if let Expr::ModuleSymbolAccess {
        module_path,
        symbol,
        ..
    } = function
    {
        let canonical = ctx.canonical_module_symbol(module_path, symbol);
        let arg_vals: Vec<Value> = args
            .iter()
            .map(|a| lower_expression_to_temp(ctx, a))
            .collect::<Result<_, _>>()?;

        for (arg_expr, arg_val) in args.iter().zip(arg_vals.iter()) {
            if matches!(
                infer_expr_ownership(ctx, arg_expr),
                Some(OwnershipKind::RefCounted)
            ) && !expr_creates_new_ref(arg_expr)
            {
                ctx.add_statement(Statement::Retain {
                    value: arg_val.clone(),
                    span: arg_expr.span(),
                });
            }
        }

        ctx.add_statement(Statement::Call {
            target: Some(destination.clone()),
            function: Value::Function {
                name: canonical.clone(),
                ty: None,
            },
            args: arg_vals,
            span,
        });
        // 标注返回类型（如果返回函数/闭包）
        annotate_function_return_type(ctx, &canonical, destination);
        return Ok(());
    }

    // 统一闭包调用策略：
    // 1. 先将被调用表达式降级为值 func_val（可能是函数指针或Closure结构）
    // 2. 解析临时变量的实际值（如果是函数/闭包）
    // 3. 如果是直接函数（Value::Function），直接调用（与之前一致）
    // 4. 否则一律视为 Closure 结构体：提取 function_ptr 与 env_ptr，生成 call，参数序列为 (env_ptr, 原始参数...)
    //    即使 env_ptr == 0 也不做分支；保持统一 ABI，便于后端优化。

    // 🔧 关键修复：检查function是否是闭包类型的参数
    // 如果是参数且在当前函数的参数列表中，直接使用该参数值
    let is_closure_parameter = if let Expr::Identifier { name, .. } = function {
        // 检查是否是当前函数的参数
        if let Some(current_func_name) = &ctx.current_function_name {
            if let Some(func) = ctx.program.functions.get(current_func_name) {
                func.params.contains(name) && name != "__env" // __env不算闭包参数
            } else {
                false
            }
        } else {
            false
        }
    } else {
        false
    };

    let func_temp = lower_expression_to_temp(ctx, function)?;
    let func_val = ctx.resolve_value(&func_temp);
    // 移除了之前的类型变量特殊处理
    // 现在所有可调用对象（函数和闭包）都统一表示为闭包结构体
    // 所以不需要区分处理
    let arg_vals: Vec<Value> = args
        .iter()
        .map(|a| lower_expression_to_temp(ctx, a))
        .collect::<Result<_, _>>()?;

    for (arg_expr, arg_val) in args.iter().zip(arg_vals.iter()) {
        if matches!(
            infer_expr_ownership(ctx, arg_expr),
            Some(OwnershipKind::RefCounted)
        ) && !expr_creates_new_ref(arg_expr)
        {
            ctx.add_statement(Statement::Retain {
                value: arg_val.clone(),
                span: arg_expr.span(),
            });
        }
    }

    match &func_val {
        Value::Function { name, .. } => {
            // 为直接函数调用的实参附加推断类型（供 MIR 泛型单态化按具体类型特化调用点）
            let typed_args: Vec<Value> = arg_vals
                .into_iter()
                .zip(args.iter())
                .map(|(mut val, arg_expr)| {
                    let arg_ty = ctx.get_expr_type(arg_expr);
                    if !matches!(arg_ty, karte_hir::Type::Unknown) {
                        set_value_type(&mut val, arg_ty);
                    }
                    val
                })
                .collect();

            // 直接函数调用（不是闭包参数的情况）
            ctx.add_statement(Statement::Call {
                target: Some(destination.clone()),
                function: Value::Function {
                    name: name.clone(),
                    ty: None,
                },
                args: typed_args,
                span,
            });
            // 标注返回类型（如果返回函数/闭包）
            annotate_function_return_type(ctx, name, destination);
        }
        Value::Closure {
            captured_values,
            function_name,
            ..
        } => {
            // 旧式 Closure 表示：captured_values 作为 env 展开到前面（保持兼容）。
            // 在消费arg_vals之前，先标注返回值类型
            annotate_closure_return_value(ctx, destination, &arg_vals);

            let mut all_args = captured_values.clone();
            all_args.extend(arg_vals);
            ctx.add_statement(Statement::Call {
                target: Some(destination.clone()),
                function: Value::Function {
                    name: function_name.clone(),
                    ty: None,
                },
                args: all_args,
                span,
            });
            // 标注返回类型（如果返回函数/闭包）
            annotate_function_return_type(ctx, function_name, destination);
        }
        _ => {
            // 视为标准 Closure 结构体：必须含有 function_ptr / env_ptr 字段。
            let object_for_field_access = func_temp.clone();

            let function_ptr_temp = ctx.new_temp();
            ctx.add_statement(Statement::FieldAccess {
                target: function_ptr_temp.clone(),
                object: object_for_field_access.clone(),
                field: "function_ptr".to_string(),
                span,
            });
            let env_ptr_temp = ctx.new_temp();
            ctx.add_statement(Statement::FieldAccess {
                target: env_ptr_temp.clone(),
                object: object_for_field_access.clone(),
                field: "env_ptr".to_string(),
                span,
            });

            annotate_closure_return_value(ctx, destination, &arg_vals);

            let mut final_args = vec![env_ptr_temp];
            final_args.extend(arg_vals);

            let resolved_func_ptr = ctx.resolve_value(&function_ptr_temp);
            if let Value::Function {
                name: func_name, ..
            } = &resolved_func_ptr
            {
                ctx.add_statement(Statement::Call {
                    target: Some(destination.clone()),
                    function: Value::Function {
                        name: func_name.clone(),
                        ty: None,
                    },
                    args: final_args,
                    span,
                });
                annotate_function_return_type(ctx, func_name, destination);
            } else {
                ctx.add_statement(Statement::Call {
                    target: Some(destination.clone()),
                    function: function_ptr_temp,
                    args: final_args,
                    span,
                });
            }
        }
    }

    Ok(())
}

/// 为 MIR `Value` 附加类型标注（供浮点运算和单态化传播）
fn set_value_type(val: &mut Value, new_ty: karte_hir::Type) {
    match val {
        Value::Variable { ty, .. }
        | Value::Number { ty, .. }
        | Value::Boolean { ty, .. }
        | Value::StringLiteral { ty, .. }
        | Value::Temp { ty, .. }
        | Value::Constructor { ty, .. }
        | Value::QualifiedConstructor { ty, .. }
        | Value::Struct { ty, .. }
        | Value::Function { ty, .. }
        | Value::Closure { ty, .. }
        | Value::Reference { ty, .. } => {
            *ty = Some(new_ty);
        }
        Value::Unit => {}
    }
}

/// 为具名效应操作 `(effect_name, op_name)` 计算确定性 61 位正整数 tag（`>= 0x10_0000`），
/// 避免与旧式手工整数 tag（1, 2, 10 等）冲突。
pub(crate) fn compute_effect_op_tag(effect_name: &str, op_name: &str) -> i64 {
    const FNV_OFFSET: u64 = 0xcbf29ce484222325;
    const FNV_PRIME: u64 = 0x00000100000001B3;
    let mut hash = FNV_OFFSET;
    for &b in effect_name.as_bytes() {
        hash ^= b as u64;
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash ^= b'.' as u64;
    hash = hash.wrapping_mul(FNV_PRIME);
    for &b in op_name.as_bytes() {
        hash ^= b as u64;
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    let positive_60 = (hash & 0x0FFF_FFFF_FFFF_FFFF) as i64;
    0x10_0000 + positive_60
}

/// 降低具名效应调用：`perform Eff.op(args...)`
///
/// 优先通过线程本地 Evidence Stack 快速路径（零 Fiber 切换）直接调用尾恢复处理闭包；
/// 若未命中（返回 `0`）或被内层非尾恢复 Fiber 哨兵遮蔽，则回退到 `__rt_fiber_suspend`。
fn lower_effect_perform_named(
    ctx: &mut LoweringContext,
    effect_name: &str,
    op_name: &str,
    args: &[Expr],
    destination: &Value,
    span: karte_diagnostics::Span,
) -> Result<(), Vec<String>> {
    let tag = compute_effect_op_tag(effect_name, op_name);

    let payload = match args.len() {
        0 => Value::Number { value: 0, ty: None },
        1 => lower_expression_to_temp(ctx, &args[0])?,
        n => {
            let mut arg_vals = Vec::with_capacity(n);
            for arg in args {
                arg_vals.push(lower_expression_to_temp(ctx, arg)?);
            }
            let pack_ptr = ctx.new_temp();
            ctx.add_statement(Statement::HeapAlloc {
                target: pack_ptr.clone(),
                size: n * 8,
                object_type: "effect_args".to_string(),
                span,
            });
            for (idx, arg_val) in arg_vals.into_iter().enumerate() {
                let slot_addr = ctx.new_temp();
                ctx.add_statement(Statement::BinaryOp {
                    target: slot_addr.clone(),
                    left: pack_ptr.clone(),
                    op: MirBinaryOp::Add,
                    right: Value::Number {
                        value: (idx * 8) as i64,
                        ty: None,
                    },
                    operand_type: None,
                    span,
                });
                ctx.add_statement(Statement::UnsafeStore {
                    addr: slot_addr,
                    value: arg_val,
                    byte_size: 8,
                    span,
                });
            }
            pack_ptr
        }
    };

    // 1. 查线程本地 Evidence Stack：命中则走零 Fiber 切换快路径
    let ev_closure = ctx.new_temp();
    ctx.add_statement(Statement::Call {
        target: Some(ev_closure.clone()),
        function: Value::Function {
            name: "__extern_karte_rt_evidence_lookup".to_string(),
            ty: None,
        },
        args: vec![Value::Number { value: tag, ty: None }],
        span,
    });

    let is_ev_hit = ctx.new_temp();
    ctx.add_statement(Statement::BinaryOp {
        target: is_ev_hit.clone(),
        left: ev_closure.clone(),
        op: MirBinaryOp::NotEqual,
        right: Value::Number { value: 0, ty: None },
        operand_type: None,
        span,
    });

    let ev_fast_bb = ctx.new_block();
    let fiber_slow_bb = ctx.new_block();

    ctx.set_terminator(Terminator::Branch {
        condition: is_ev_hit,
        then_block: ev_fast_bb,
        else_block: fiber_slow_bb,
        span,
    });

    // 快路径：直接解包 Closure { function_ptr, env_ptr } 并调用 fn_ptr(env_ptr, payload)
    ctx.set_current_block(ev_fast_bb);
    let fn_ptr = ctx.new_temp();
    ctx.add_statement(Statement::FieldAccess {
        target: fn_ptr.clone(),
        object: ev_closure.clone(),
        field: "function_ptr".to_string(),
        span,
    });
    let env_ptr = ctx.new_temp();
    ctx.add_statement(Statement::FieldAccess {
        target: env_ptr.clone(),
        object: ev_closure,
        field: "env_ptr".to_string(),
        span,
    });
    ctx.add_statement(Statement::Call {
        target: Some(destination.clone()),
        function: fn_ptr,
        args: vec![env_ptr, payload.clone()],
        span,
    });

    // 慢路径：非尾恢复 Fiber suspend
    ctx.set_current_block(fiber_slow_bb);
    ctx.add_statement(Statement::Call {
        target: Some(destination.clone()),
        function: Value::Function {
            name: "__rt_fiber_suspend".to_string(),
            ty: None,
        },
        args: vec![Value::Number { value: tag, ty: None }, payload],
        span,
    });

    // 在两个分支后分配 done_bb（保持 BTreeMap 拓扑序）
    let done_bb = ctx.new_block();
    ctx.set_current_block(ev_fast_bb);
    ctx.set_terminator(Terminator::Goto {
        target: done_bb,
        span,
    });
    ctx.set_current_block(fiber_slow_bb);
    ctx.set_terminator(Terminator::Goto {
        target: done_bb,
        span,
    });
    ctx.set_current_block(done_bb);
    Ok(())
}

fn stmt_contains_resume(stmt: &karte_hir::Statement) -> bool {
    match stmt {
        karte_hir::Statement::Let { value, .. } => expr_contains_resume(value),
        karte_hir::Statement::Expression { expr, .. } => expr_contains_resume(expr),
        karte_hir::Statement::Assignment { target, value, .. } => {
            expr_contains_resume(target) || expr_contains_resume(value)
        }
        _ => false,
    }
}

fn expr_contains_resume(expr: &Expr) -> bool {
    match expr {
        Expr::EffectResume { .. } => true,
        Expr::Block {
            statements,
            final_expr,
            ..
        } => {
            statements.iter().any(stmt_contains_resume)
                || final_expr
                    .as_ref()
                    .map(|e| expr_contains_resume(e))
                    .unwrap_or(false)
        }
        Expr::If {
            condition,
            then_branch,
            else_branch,
            ..
        } => {
            expr_contains_resume(condition)
                || expr_contains_resume(then_branch)
                || else_branch
                    .as_ref()
                    .map(|e| expr_contains_resume(e))
                    .unwrap_or(false)
        }
        Expr::BinaryOp { left, right, .. } => {
            expr_contains_resume(left) || expr_contains_resume(right)
        }
        Expr::UnaryOp { operand, .. } => expr_contains_resume(operand),
        Expr::FunctionCall { function, args, .. } => {
            expr_contains_resume(function) || args.iter().any(expr_contains_resume)
        }
        Expr::Match { expr, arms, .. } => {
            expr_contains_resume(expr)
                || arms.iter().any(|a| {
                    a.guard
                        .as_ref()
                        .map(|g| expr_contains_resume(g))
                        .unwrap_or(false)
                        || expr_contains_resume(&a.body)
                })
        }
        Expr::While {
            condition, body, ..
        } => expr_contains_resume(condition) || expr_contains_resume(body),
        Expr::Return { value, .. } => value
            .as_ref()
            .map(|e| expr_contains_resume(e))
            .unwrap_or(false),
        Expr::Assignment { target, value, .. } => {
            expr_contains_resume(target) || expr_contains_resume(value)
        }
        Expr::EffectHandleStructured { .. } | Expr::EffectHandle { .. } | Expr::Lambda { .. } => {
            false
        }
        _ => false,
    }
}

fn expr_performs_effect(expr: &Expr, effect_name: &str) -> bool {
    match expr {
        Expr::EffectPerformNamed {
            effect_name: eff,
            args,
            ..
        } => eff == effect_name || args.iter().any(|a| expr_performs_effect(a, effect_name)),
        Expr::EffectResume { value, .. } => expr_performs_effect(value, effect_name),
        Expr::Block {
            statements,
            final_expr,
            ..
        } => {
            statements.iter().any(|s| match s {
                karte_hir::Statement::Let { value, .. } => expr_performs_effect(value, effect_name),
                karte_hir::Statement::Expression { expr, .. } => {
                    expr_performs_effect(expr, effect_name)
                }
                karte_hir::Statement::Assignment { target, value, .. } => {
                    expr_performs_effect(target, effect_name)
                        || expr_performs_effect(value, effect_name)
                }
                _ => false,
            }) || final_expr
                .as_ref()
                .map(|e| expr_performs_effect(e, effect_name))
                .unwrap_or(false)
        }
        Expr::If {
            condition,
            then_branch,
            else_branch,
            ..
        } => {
            expr_performs_effect(condition, effect_name)
                || expr_performs_effect(then_branch, effect_name)
                || else_branch
                    .as_ref()
                    .map(|e| expr_performs_effect(e, effect_name))
                    .unwrap_or(false)
        }
        Expr::BinaryOp { left, right, .. } => {
            expr_performs_effect(left, effect_name) || expr_performs_effect(right, effect_name)
        }
        Expr::UnaryOp { operand, .. } => expr_performs_effect(operand, effect_name),
        Expr::FunctionCall { function, args, .. } => {
            expr_performs_effect(function, effect_name)
                || args.iter().any(|a| expr_performs_effect(a, effect_name))
        }
        Expr::Match { expr, arms, .. } => {
            expr_performs_effect(expr, effect_name)
                || arms
                    .iter()
                    .any(|a| expr_performs_effect(&a.body, effect_name))
        }
        _ => false,
    }
}

/// 判断单个效应分支体是否为严格尾恢复（所有路径均以且仅以尾部 `resume(v)` 结束，不重触发自身效应）
fn is_tail_resumptive_arm(arm: &karte_hir::EffectHandlerArm) -> bool {
    !expr_performs_effect(&arm.body, &arm.effect_name) && is_tail_resumptive_expr(&arm.body)
}

fn is_tail_resumptive_expr(expr: &Expr) -> bool {
    match expr {
        Expr::EffectResume { value, .. } => !expr_contains_resume(value),
        Expr::Block {
            statements,
            final_expr,
            ..
        } => {
            if let Some(fe) = final_expr {
                !statements.iter().any(stmt_contains_resume) && is_tail_resumptive_expr(fe)
            } else if let Some((last, init)) = statements.split_last() {
                !init.iter().any(stmt_contains_resume)
                    && matches!(
                        last,
                        karte_hir::Statement::Expression { expr, .. }
                            if is_tail_resumptive_expr(expr)
                    )
            } else {
                false
            }
        }
        Expr::If {
            condition,
            then_branch,
            else_branch: Some(eb),
            ..
        } => {
            !expr_contains_resume(condition)
                && is_tail_resumptive_expr(then_branch)
                && is_tail_resumptive_expr(eb)
        }
        _ => false,
    }
}

/// 直接基于原始 `&Expr` 指针降级尾恢复分支体（保留 `expr_id_index` 与 `expr_types` 指针命中），
/// 将尾部 `resume(v)` 转换为直接向 `destination` 写入 `v`。
fn lower_tail_resumptive_body(
    ctx: &mut LoweringContext,
    expr: &Expr,
    destination: &Value,
) -> Result<(), Vec<String>> {
    match expr {
        Expr::EffectResume { value, .. } => lower_expression(ctx, value, destination),
        Expr::Block {
            statements,
            final_expr,
            span,
        } => {
            ctx.enter_scope();
            if let Some(fe) = final_expr {
                for stmt in statements {
                    lower_statement(ctx, stmt)?;
                }
                lower_tail_resumptive_body(ctx, fe, destination)?;
            } else if let Some((last, init)) = statements.split_last() {
                for stmt in init {
                    lower_statement(ctx, stmt)?;
                }
                if let karte_hir::Statement::Expression { expr: tail_e, .. } = last {
                    lower_tail_resumptive_body(ctx, tail_e, destination)?;
                }
            }
            ctx.exit_scope(*span, false);
            Ok(())
        }
        Expr::If {
            condition,
            then_branch,
            else_branch: Some(eb),
            span,
        } => {
            let cond_val = lower_expression_to_temp(ctx, condition)?;
            let then_bb = ctx.new_block();
            let else_bb = ctx.new_block();
            ctx.set_terminator(Terminator::Branch {
                condition: cond_val,
                then_block: then_bb,
                else_block: else_bb,
                span: *span,
            });
            ctx.set_current_block(then_bb);
            lower_tail_resumptive_body(ctx, then_branch, destination)?;
            let then_end = ctx.current_block();
            ctx.set_current_block(else_bb);
            lower_tail_resumptive_body(ctx, eb, destination)?;
            let else_end = ctx.current_block();
            let merge_bb = ctx.new_block();
            ctx.set_current_block(then_end);
            ctx.set_terminator(Terminator::Goto {
                target: merge_bb,
                span: *span,
            });
            ctx.set_current_block(else_end);
            ctx.set_terminator(Terminator::Goto {
                target: merge_bb,
                span: *span,
            });
            ctx.set_current_block(merge_bb);
            Ok(())
        }
        other => lower_expression(ctx, other, destination),
    }
}

/// 尾恢复结构化 `handle` 快速路径（零 Fiber 分配、零栈切换）：
/// 将每个尾恢复分支编译为普通闭包函数并压入线程本地 Evidence Stack，直接内联求值 `body`，
/// 退出时弹出 Evidence Stack 并按需执行 `return(v)` 子句。
fn lower_effect_handle_tail_resumptive(
    ctx: &mut LoweringContext,
    body: &Expr,
    arms: &[karte_hir::EffectHandlerArm],
    return_clause: Option<&karte_hir::EffectReturnClause>,
    destination: &Value,
    span: karte_diagnostics::Span,
) -> Result<(), Vec<String>> {
    // 1. 为每个尾恢复分支编译闭包 `__ev_handler_{id}(__env, __payload)` 并压入 Evidence Stack
    for arm in arms {
        let tag = compute_effect_op_tag(&arm.effect_name, &arm.op_name);
        let param_set: std::collections::HashSet<&str> =
            arm.params.iter().map(|s| s.as_str()).collect();

        // 收集分支体捕获的外层自由变量（排除分支形参），共享 shared_var 槽位以支持可变状态
        let mut free_vars: Vec<(String, Option<String>)> = Vec::new();
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut captured_locs: Vec<Value> = Vec::new();

        for var_name in collect_referenced_variables(&arm.body) {
            if param_set.contains(var_name.as_str()) || !seen.insert(var_name.clone()) {
                continue;
            }
            if let Some(binding) = ctx.lookup_variable(&var_name).cloned() {
                free_vars.push((var_name.clone(), binding.struct_name.clone()));
                let resolved = ctx.resolve_value(&binding.value);
                match &resolved {
                    Value::Reference { value: inner, .. } => {
                        captured_locs.push(inner.as_ref().clone());
                    }
                    _ => {
                        let shared_loc = ctx.new_temp();
                        let alloc_size = ctx.heap_alloc_size_for_value(&resolved);
                        ctx.add_statement(Statement::HeapAlloc {
                            target: shared_loc.clone(),
                            size: alloc_size,
                            object_type: "shared_var".to_string(),
                            span: arm.span,
                        });
                        ctx.add_statement(Statement::Store {
                            target: shared_loc.clone(),
                            value: resolved,
                            span: arm.span,
                        });
                        ctx.update_variable(
                            &var_name,
                            Value::Reference {
                                value: Box::new(shared_loc.clone()),
                                ty: None,
                            },
                            binding.ownership,
                        );
                        captured_locs.push(shared_loc);
                    }
                }
            }
        }

        let env_arg = if free_vars.is_empty() {
            Value::Number { value: 0, ty: None }
        } else {
            let env_temp = ctx.new_temp();
            ctx.add_statement(Statement::HeapAlloc {
                target: env_temp.clone(),
                size: free_vars.len() * 8,
                object_type: "ev_env".to_string(),
                span: arm.span,
            });
            for (idx, loc) in captured_locs.iter().enumerate() {
                let off_temp = ctx.new_temp();
                ctx.add_statement(Statement::BinaryOp {
                    target: off_temp.clone(),
                    left: env_temp.clone(),
                    op: MirBinaryOp::Add,
                    right: Value::Number {
                        value: (idx * 8) as i64,
                        ty: None,
                    },
                    operand_type: None,
                    span: arm.span,
                });
                ctx.add_statement(Statement::Store {
                    target: off_temp,
                    value: loc.clone(),
                    span: arm.span,
                });
            }
            env_temp
        };

        let handler_id = ctx.fiber_counter;
        ctx.fiber_counter += 1;
        let handler_fn_name = format!("__ev_handler_{}", handler_id);

        let saved_fn = ctx.current_function_name.clone();
        let saved_block = ctx.current_block;
        let saved_scopes = ctx.clone_scopes();
        let saved_temp_types = std::mem::take(&mut ctx.temp_types);
        let saved_temp_value_map = std::mem::take(&mut ctx.temp_value_map);
        let saved_loop_stack = std::mem::take(&mut ctx.loop_stack);
        let saved_return_target = ctx.return_target.take();
        let saved_handler_stack = std::mem::take(&mut ctx.structured_handler_stack);

        ctx.start_function(
            handler_fn_name.clone(),
            vec!["__env".to_string(), "__payload".to_string()],
            vec![None, None],
        );

        // 解包捕获的外层变量
        if !free_vars.is_empty() {
            if let Some(env_binding) = ctx.lookup_variable("__env").cloned() {
                let env_val = env_binding.value.clone();
                for (index, (cap_name, struct_name)) in free_vars.iter().enumerate() {
                    let slot_ptr = ctx.new_temp();
                    ctx.add_statement(Statement::BinaryOp {
                        target: slot_ptr.clone(),
                        left: env_val.clone(),
                        op: MirBinaryOp::Add,
                        right: Value::Number {
                            value: (index * 8) as i64,
                            ty: None,
                        },
                        operand_type: None,
                        span: arm.span,
                    });
                    let shared_loc = ctx.new_temp();
                    ctx.add_statement(Statement::Dereference {
                        target: shared_loc.clone(),
                        reference: slot_ptr,
                        span: arm.span,
                    });
                    ctx.bind_variable_with_struct_name(
                        cap_name.clone(),
                        Value::Reference {
                            value: Box::new(shared_loc),
                            ty: None,
                        },
                        None,
                        struct_name.clone(),
                    );
                }
            }
        }

        // 解包操作参数
        if let Some(payload_binding) = ctx.lookup_variable("__payload").cloned() {
            let payload_val = payload_binding.value.clone();
            match arm.params.len() {
                0 => {}
                1 => {
                    ctx.bind_variable(arm.params[0].clone(), payload_val, None);
                }
                _ => {
                    for (idx, pname) in arm.params.iter().enumerate() {
                        let slot_addr = ctx.new_temp();
                        ctx.add_statement(Statement::BinaryOp {
                            target: slot_addr.clone(),
                            left: payload_val.clone(),
                            op: MirBinaryOp::Add,
                            right: Value::Number {
                                value: (idx * 8) as i64,
                                ty: None,
                            },
                            operand_type: None,
                            span: arm.span,
                        });
                        let pval = ctx.new_temp();
                        ctx.add_statement(Statement::UnsafeLoad {
                            target: pval.clone(),
                            addr: slot_addr,
                            byte_size: 8,
                            span: arm.span,
                        });
                        ctx.bind_variable(pname.clone(), pval, None);
                    }
                }
            }
        }

        let handler_ret = ctx.new_temp();
        lower_tail_resumptive_body(ctx, &arm.body, &handler_ret)?;
        let cur_bb = ctx.current_block();
        if let Some(blk) = ctx.current_function_mut().basic_blocks.get_mut(&cur_bb) {
            if blk.terminator.is_none() {
                blk.terminator = Some(Terminator::Return {
                    value: Some(handler_ret),
                    span: arm.span,
                });
            }
        }
        ctx.finish_function();

        // 恢复外层函数上下文
        ctx.current_function_name = saved_fn;
        ctx.current_block = saved_block;
        ctx.restore_scopes(saved_scopes);
        ctx.temp_types = saved_temp_types;
        ctx.temp_value_map = saved_temp_value_map;
        ctx.loop_stack = saved_loop_stack;
        ctx.return_target = saved_return_target;
        ctx.structured_handler_stack = saved_handler_stack;

        // 构造堆上标准 Closure { function_ptr, env_ptr } 并压入 Evidence Stack
        let mut closure_fields = std::collections::BTreeMap::new();
        closure_fields.insert(
            "function_ptr".to_string(),
            Value::Function {
                name: handler_fn_name,
                ty: None,
            },
        );
        closure_fields.insert("env_ptr".to_string(), env_arg);
        let closure_temp = ctx.new_temp();
        ctx.add_statement(Statement::Assign {
            target: closure_temp.clone(),
            source: Value::Struct {
                name: "Closure".to_string(),
                fields: closure_fields,
                ty: None,
            },
            span: arm.span,
        });

        ctx.add_statement(Statement::Call {
            target: None,
            function: Value::Function {
                name: "__extern_karte_rt_evidence_push".to_string(),
                ty: None,
            },
            args: vec![Value::Number { value: tag, ty: None }, closure_temp],
            span: arm.span,
        });
    }

    // 2. 在当前栈帧直接内联执行 `body`（零 Fiber 切换！）
    let body_result = lower_expression_to_temp(ctx, body)?;

    // 3. 弹出本层 Evidence 记录
    ctx.add_statement(Statement::Call {
        target: None,
        function: Value::Function {
            name: "__extern_karte_rt_evidence_pop".to_string(),
            ty: None,
        },
        args: vec![Value::Number {
            value: arms.len() as i64,
            ty: None,
        }],
        span,
    });

    // 4. 若存在 `return(v)` 子句则对结果做最终变换
    if let Some(rc) = return_clause {
        ctx.enter_scope();
        ctx.bind_variable(rc.param.clone(), body_result, None);
        lower_expression(ctx, &rc.body, destination)?;
        ctx.exit_scope(rc.span, false);
    } else {
        ctx.add_statement(Statement::Assign {
            target: destination.clone(),
            source: body_result,
            span,
        });
    }

    Ok(())
}

/// 降低结构化 One-shot `handle body { Eff.op(...) => ..., return(v) => ... }`
///
/// - 当所有分支均为严格尾恢复时，走线程本地 Evidence Stack 快速路径（零 Fiber 切换）；
/// - 否则走 Wave 2 `karte_rt_fiber_*` 通用 One-shot Fiber 路径（支持 0-shot abort 与任意控制流），
///   并在进入 Fiber 前压入 `(tag, 0)` 遮蔽哨兵以正确遮蔽外层同 tag 尾恢复 handler。
fn lower_effect_handle_structured(
    ctx: &mut LoweringContext,
    body: &Expr,
    arms: &[karte_hir::EffectHandlerArm],
    return_clause: Option<&karte_hir::EffectReturnClause>,
    destination: &Value,
    span: karte_diagnostics::Span,
) -> Result<(), Vec<String>> {
    use super::types::StructuredHandlerContext;

    if !arms.is_empty() && arms.iter().all(is_tail_resumptive_arm) {
        return lower_effect_handle_tail_resumptive(
            ctx,
            body,
            arms,
            return_clause,
            destination,
            span,
        );
    }

    // 1. 收集 `body` 中引用的外层自由变量，复用闭包 shared_var 捕获机制
    let mut free_vars: Vec<(String, Option<String>)> = Vec::new();
    let mut seen_vars: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut captured_var_locations: Vec<Value> = Vec::new();

    for var_name in collect_referenced_variables(body) {
        if !seen_vars.insert(var_name.clone()) {
            continue;
        }
        if let Some(binding) = ctx.lookup_variable(&var_name).cloned() {
            free_vars.push((var_name.clone(), binding.struct_name.clone()));
            let resolved_value = ctx.resolve_value(&binding.value);
            match &resolved_value {
                Value::Reference { value: inner, .. } => {
                    captured_var_locations.push(inner.as_ref().clone());
                }
                _ => {
                    if let Some(ref struct_name) = binding.struct_name {
                        let struct_size = ctx
                            .program
                            .get_struct_type(struct_name)
                            .map(|t| t.fields.len().max(1) * 8)
                            .unwrap_or(8);
                        let heap_copy = ctx.new_temp();
                        ctx.add_statement(Statement::HeapAlloc {
                            target: heap_copy.clone(),
                            size: struct_size,
                            object_type: "struct_copy".to_string(),
                            span,
                        });
                        ctx.add_statement(Statement::Store {
                            target: heap_copy.clone(),
                            value: binding.value.clone(),
                            span,
                        });
                        let shared_location = ctx.new_temp();
                        ctx.add_statement(Statement::HeapAlloc {
                            target: shared_location.clone(),
                            size: 8,
                            object_type: "shared_var".to_string(),
                            span,
                        });
                        ctx.add_statement(Statement::Store {
                            target: shared_location.clone(),
                            value: heap_copy,
                            span,
                        });
                        ctx.update_variable(
                            &var_name,
                            Value::Reference {
                                value: Box::new(shared_location.clone()),
                                ty: None,
                            },
                            None,
                        );
                        captured_var_locations.push(shared_location);
                    } else {
                        let shared_location = ctx.new_temp();
                        let alloc_size = ctx.heap_alloc_size_for_value(&binding.value);
                        ctx.add_statement(Statement::HeapAlloc {
                            target: shared_location.clone(),
                            size: alloc_size,
                            object_type: "shared_var".to_string(),
                            span,
                        });
                        ctx.add_statement(Statement::Store {
                            target: shared_location.clone(),
                            value: binding.value.clone(),
                            span,
                        });
                        ctx.update_variable(
                            &var_name,
                            Value::Reference {
                                value: Box::new(shared_location.clone()),
                                ty: None,
                            },
                            None,
                        );
                        captured_var_locations.push(shared_location);
                    }
                }
            }
        }
    }

    // 2. 打包捕获环境（无捕获则传 0）
    let env_arg = if captured_var_locations.is_empty() {
        Value::Number { value: 0, ty: None }
    } else {
        let env_temp = ctx.new_temp();
        ctx.add_statement(Statement::HeapAlloc {
            target: env_temp.clone(),
            size: captured_var_locations.len() * 8,
            object_type: "fiber_env".to_string(),
            span,
        });
        for (i, shared_loc) in captured_var_locations.iter().enumerate() {
            let offset_temp = ctx.new_temp();
            ctx.add_statement(Statement::BinaryOp {
                target: offset_temp.clone(),
                left: env_temp.clone(),
                op: MirBinaryOp::Add,
                right: Value::Number {
                    value: (i * 8) as i64,
                    ty: None,
                },
                operand_type: None,
                span,
            });
            ctx.add_statement(Statement::Store {
                target: offset_temp,
                value: shared_loc.clone(),
                span,
            });
        }
        env_temp
    };

    // 3. 编译独立 Fiber body 入口函数 `__fiber_body_{id}(__env)`
    let fiber_id = ctx.fiber_counter;
    ctx.fiber_counter += 1;
    let body_fn_name = format!("__fiber_body_{}", fiber_id);

    let saved_fn = ctx.current_function_name.clone();
    let saved_block = ctx.current_block;
    let saved_scopes = ctx.clone_scopes();
    let saved_temp_types = std::mem::take(&mut ctx.temp_types);
    let saved_temp_value_map = std::mem::take(&mut ctx.temp_value_map);
    let saved_loop_stack = std::mem::take(&mut ctx.loop_stack);
    let saved_return_target = ctx.return_target.take();
    let saved_handler_stack = std::mem::take(&mut ctx.structured_handler_stack);

    ctx.start_function(body_fn_name.clone(), vec!["__env".to_string()], vec![None]);

    if !free_vars.is_empty() {
        if let Some(env_binding) = ctx.lookup_variable("__env").cloned() {
            let env_value = env_binding.value.clone();
            for (index, (captured_name, struct_name)) in free_vars.iter().enumerate() {
                let slot_ptr = ctx.new_temp();
                ctx.add_statement(Statement::BinaryOp {
                    target: slot_ptr.clone(),
                    left: env_value.clone(),
                    op: MirBinaryOp::Add,
                    right: Value::Number {
                        value: (index * 8) as i64,
                        ty: None,
                    },
                    operand_type: None,
                    span,
                });
                let shared_location = ctx.new_temp();
                ctx.add_statement(Statement::Dereference {
                    target: shared_location.clone(),
                    reference: slot_ptr,
                    span,
                });
                ctx.bind_variable_with_struct_name(
                    captured_name.clone(),
                    Value::Reference {
                        value: Box::new(shared_location),
                        ty: None,
                    },
                    None,
                    struct_name.clone(),
                );
            }
        }
    }

    let body_ret = lower_expression_to_temp(ctx, body)?;
    let body_cur_bb = ctx.current_block();
    if let Some(blk) = ctx.current_function_mut().basic_blocks.get_mut(&body_cur_bb) {
        if blk.terminator.is_none() {
            blk.terminator = Some(Terminator::Return {
                value: Some(body_ret),
                span,
            });
        }
    }
    ctx.finish_function();

    // 恢复外层函数上下文
    ctx.current_function_name = saved_fn;
    ctx.current_block = saved_block;
    ctx.restore_scopes(saved_scopes);
    ctx.temp_types = saved_temp_types;
    ctx.temp_value_map = saved_temp_value_map;
    ctx.loop_stack = saved_loop_stack;
    ctx.return_target = saved_return_target;
    ctx.structured_handler_stack = saved_handler_stack;

    // 4. 在进入 Fiber 之前先分配状态与结果槽，避免 enter 返回后、读取 suspend_payload 之前触发 GC 迁移
    let status_slot = ctx.new_temp();
    ctx.add_statement(Statement::HeapAlloc {
        target: status_slot.clone(),
        size: 8,
        object_type: "shared_var".to_string(),
        span,
    });

    let result_slot = ctx.new_temp();
    ctx.add_statement(Statement::HeapAlloc {
        target: result_slot.clone(),
        size: 8,
        object_type: "shared_var".to_string(),
        span,
    });

    // 在外层函数栈帧中创建并进入 Fiber，执行分发循环
    let fiber_handle = ctx.new_temp();
    ctx.add_statement(Statement::Call {
        target: Some(fiber_handle.clone()),
        function: Value::Function {
            name: "__rt_fiber_create".to_string(),
            ty: None,
        },
        args: vec![
            Value::Function {
                name: body_fn_name,
                ty: None,
            },
            env_arg,
            Value::Number { value: 0, ty: None },
        ],
        span,
    });

    // 为非尾恢复 Fiber handler 压入 Evidence 遮蔽哨兵 (tag, 0)，
    // 确保内层 Fiber 遮蔽外层同 tag 尾恢复 handler
    for arm in arms {
        let tag = compute_effect_op_tag(&arm.effect_name, &arm.op_name);
        ctx.add_statement(Statement::Call {
            target: None,
            function: Value::Function {
                name: "__extern_karte_rt_evidence_push".to_string(),
                ty: None,
            },
            args: vec![
                Value::Number { value: tag, ty: None },
                Value::Number { value: 0, ty: None },
            ],
            span: arm.span,
        });
    }

    let init_status = ctx.new_temp();
    ctx.add_statement(Statement::Call {
        target: Some(init_status.clone()),
        function: Value::Function {
            name: "__rt_fiber_enter".to_string(),
            ty: None,
        },
        args: vec![fiber_handle.clone()],
        span,
    });
    ctx.add_statement(Statement::Store {
        target: status_slot.clone(),
        value: init_status,
        span,
    });

    let status_var_name = format!("__fiber_status_{}", fiber_id);
    ctx.enter_scope();
    ctx.bind_variable(
        status_var_name.clone(),
        Value::Reference {
            value: Box::new(status_slot.clone()),
            ty: None,
        },
        None,
    );

    let dispatch_bb = ctx.new_block();
    let completed_bb = ctx.new_block();
    let suspended_bb = ctx.new_block();
    let done_bb = ctx.new_block();

    ctx.set_terminator(Terminator::Goto {
        target: dispatch_bb,
        span,
    });

    // dispatch_bb: 检查 status == FIBER_STATUS_COMPLETED (0)
    ctx.set_current_block(dispatch_bb);
    let cur_status = ctx.new_temp();
    ctx.add_statement(Statement::Dereference {
        target: cur_status.clone(),
        reference: status_slot.clone(),
        span,
    });
    let is_completed = ctx.new_temp();
    ctx.add_statement(Statement::BinaryOp {
        target: is_completed.clone(),
        left: cur_status,
        op: MirBinaryOp::Equal,
        right: Value::Number { value: 0, ty: None },
        operand_type: None,
        span,
    });
    ctx.set_terminator(Terminator::Branch {
        condition: is_completed,
        then_block: completed_bb,
        else_block: suspended_bb,
        span,
    });

    // completed_bb: 读取返回值，销毁 Fiber，可选执行 return(v) 子句
    ctx.set_current_block(completed_bb);
    let raw_result = ctx.new_temp();
    ctx.add_statement(Statement::Call {
        target: Some(raw_result.clone()),
        function: Value::Function {
            name: "__rt_fiber_result".to_string(),
            ty: None,
        },
        args: vec![fiber_handle.clone()],
        span,
    });
    ctx.add_statement(Statement::Call {
        target: None,
        function: Value::Function {
            name: "__rt_fiber_destroy".to_string(),
            ty: None,
        },
        args: vec![fiber_handle.clone()],
        span,
    });
    if let Some(ret_clause) = return_clause {
        ctx.enter_scope();
        ctx.bind_variable(ret_clause.param.clone(), raw_result, None);
        let transformed = lower_expression_to_temp(ctx, &ret_clause.body)?;
        ctx.exit_scope(ret_clause.span, false);
        ctx.add_statement(Statement::Store {
            target: result_slot.clone(),
            value: transformed,
            span: ret_clause.span,
        });
    } else {
        ctx.add_statement(Statement::Store {
            target: result_slot.clone(),
            value: raw_result,
            span,
        });
    }
    ctx.set_terminator(Terminator::Goto {
        target: done_bb,
        span,
    });

    // suspended_bb: 读取 tag 与 payload，按 arm 分派
    ctx.set_current_block(suspended_bb);
    let susp_tag = ctx.new_temp();
    ctx.add_statement(Statement::Call {
        target: Some(susp_tag.clone()),
        function: Value::Function {
            name: "__rt_fiber_suspend_tag".to_string(),
            ty: None,
        },
        args: vec![fiber_handle.clone()],
        span,
    });
    let susp_payload = ctx.new_temp();
    ctx.add_statement(Statement::Call {
        target: Some(susp_payload.clone()),
        function: Value::Function {
            name: "__rt_fiber_suspend_payload".to_string(),
            ty: None,
        },
        args: vec![fiber_handle.clone()],
        span,
    });

    for arm in arms {
        let arm_bb = ctx.new_block();
        let next_check_bb = ctx.new_block();
        let arm_tag = compute_effect_op_tag(&arm.effect_name, &arm.op_name);
        let is_arm_match = ctx.new_temp();
        ctx.add_statement(Statement::BinaryOp {
            target: is_arm_match.clone(),
            left: susp_tag.clone(),
            op: MirBinaryOp::Equal,
            right: Value::Number {
                value: arm_tag,
                ty: None,
            },
            operand_type: None,
            span: arm.span,
        });
        ctx.set_terminator(Terminator::Branch {
            condition: is_arm_match,
            then_block: arm_bb,
            else_block: next_check_bb,
            span: arm.span,
        });

        // 在外层函数作用域中执行 arm body（可直接读取与修改外层局部变量）
        ctx.set_current_block(arm_bb);
        ctx.enter_scope();
        match arm.params.len() {
            0 => {}
            1 => {
                ctx.bind_variable(arm.params[0].clone(), susp_payload.clone(), None);
            }
            _ => {
                for (idx, param_name) in arm.params.iter().enumerate() {
                    let slot_addr = ctx.new_temp();
                    ctx.add_statement(Statement::BinaryOp {
                        target: slot_addr.clone(),
                        left: susp_payload.clone(),
                        op: MirBinaryOp::Add,
                        right: Value::Number {
                            value: (idx * 8) as i64,
                            ty: None,
                        },
                        operand_type: None,
                        span: arm.span,
                    });
                    let param_val = ctx.new_temp();
                    ctx.add_statement(Statement::UnsafeLoad {
                        target: param_val.clone(),
                        addr: slot_addr,
                        byte_size: 8,
                        span: arm.span,
                    });
                    ctx.bind_variable(param_name.clone(), param_val, None);
                }
            }
        }

        ctx.structured_handler_stack.push(StructuredHandlerContext {
            fiber_handle: fiber_handle.clone(),
            status_var: status_var_name.clone(),
            dispatch_block: dispatch_bb,
        });
        let arm_val = lower_expression_to_temp(ctx, &arm.body)?;
        ctx.structured_handler_stack.pop();
        ctx.exit_scope(arm.span, false);

        // 若该分支路径未调用 resume（0-shot abort）：中止并销毁 Fiber，返回分支值
        let cur_arm_bb = ctx.current_block();
        let needs_abort = ctx
            .current_function_mut()
            .basic_blocks
            .get(&cur_arm_bb)
            .map(|b| b.terminator.is_none())
            .unwrap_or(false);
        if needs_abort {
            ctx.add_statement(Statement::Call {
                target: None,
                function: Value::Function {
                    name: "__rt_fiber_abort".to_string(),
                    ty: None,
                },
                args: vec![fiber_handle.clone()],
                span: arm.span,
            });
            ctx.add_statement(Statement::Call {
                target: None,
                function: Value::Function {
                    name: "__rt_fiber_destroy".to_string(),
                    ty: None,
                },
                args: vec![fiber_handle.clone()],
                span: arm.span,
            });
            ctx.add_statement(Statement::Store {
                target: result_slot.clone(),
                value: arm_val,
                span: arm.span,
            });
            ctx.set_terminator(Terminator::Goto {
                target: done_bb,
                span: arm.span,
            });
        }

        ctx.set_current_block(next_check_bb);
    }

    // 未匹配任何 arm：向上层嵌套 handle 转发挂起，并在外层 resume 后继续驱动本层 Fiber
    let forwarded_val = ctx.new_temp();
    ctx.add_statement(Statement::Call {
        target: Some(forwarded_val.clone()),
        function: Value::Function {
            name: "__rt_fiber_suspend".to_string(),
            ty: None,
        },
        args: vec![susp_tag, susp_payload],
        span,
    });
    let next_status = ctx.new_temp();
    ctx.add_statement(Statement::Call {
        target: Some(next_status.clone()),
        function: Value::Function {
            name: "__rt_fiber_resume".to_string(),
            ty: None,
        },
        args: vec![fiber_handle, forwarded_val],
        span,
    });
    ctx.add_statement(Statement::Store {
        target: status_slot,
        value: next_status,
        span,
    });
    ctx.set_terminator(Terminator::Goto {
        target: dispatch_bb,
        span,
    });

    // done_bb: 弹出 Fiber 遮蔽哨兵并读出最终结果赋给 destination
    ctx.set_current_block(done_bb);
    if !arms.is_empty() {
        ctx.add_statement(Statement::Call {
            target: None,
            function: Value::Function {
                name: "__extern_karte_rt_evidence_pop".to_string(),
                ty: None,
            },
            args: vec![Value::Number {
                value: arms.len() as i64,
                ty: None,
            }],
            span,
        });
    }
    ctx.exit_scope(span, false);
    ctx.add_statement(Statement::Dereference {
        target: destination.clone(),
        reference: result_slot,
        span,
    });

    Ok(())
}
