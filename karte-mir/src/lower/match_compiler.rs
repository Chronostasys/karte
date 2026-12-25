//! 决策树模式匹配编译器（HIR `Expr::Match` -> MIR CFG）
//!
//! 解决旧线性匹配实现的两个结构性缺陷：
//! 1. **Guard 失败回退（P0）**：每个 arm 拥有独立的 `test_block[i]`、`guard` 检查与 `body_block[i]`；
//!    当 `arm[i]` 的 pattern 任意层级不匹配或 `arm[i].guard` 求值为 `false` 时，
//!    严格跳转到 `test_block[i + 1]` 重新测试下一个 arm 的模式，绝不跳过模式测试直接进入下一个 arm 体。
//! 2. **任意深度嵌套模式**：通过递归 `compile_pattern_test_and_bind` 原生支持嵌套构造器、
//!    混合字面量与变量参数、结构体嵌套枚举/字面量字段模式，无需依赖脆弱的 parser 展开。
//! 3. **兜底失败块**：若最后一条 arm 仍可能失败（如含 guard 或无兜底通配符），
//!    生成显式 `default_fail_block` 触发运行时 panic，绝不以未初始化的 `destination` 流入 `merge_block`。

use crate::{BasicBlockId, BinaryOperator as MirBinaryOp, MatchArm, Pattern as MirPattern, Statement, Terminator, Value};
use karte_diagnostics::Span;
use karte_hir::{Expr, Pattern as HirPattern};
use std::collections::HashMap;

use super::expr::lower_expression;
use super::helpers::lower_expression_to_temp;
use super::types::LoweringContext;

/// 判断模式是否必然匹配（irrefutable）
pub(crate) fn is_irrefutable_pattern(pattern: &HirPattern) -> bool {
    match pattern {
        HirPattern::Wildcard { .. } | HirPattern::Variable { .. } => true,
        HirPattern::Struct { fields, .. } => {
            fields.iter().all(|f| is_irrefutable_pattern(&f.pattern))
        }
        HirPattern::Tuple { elements, .. } => {
            elements.iter().all(is_irrefutable_pattern)
        }
        HirPattern::Binding { pattern, .. } => is_irrefutable_pattern(pattern),
        HirPattern::Number { .. }
        | HirPattern::Boolean { .. }
        | HirPattern::Range { .. }
        | HirPattern::String { .. }
        | HirPattern::Float { .. }
        | HirPattern::Constructor { .. }
        | HirPattern::QualifiedConstructor { .. } => false,
    }
}

/// 为未限定枚举构造器解析规范的枚举类型名，统一 `Enum::Variant` 与 `Variant` 的标签编码。
///
/// 内置 `Option`/`Bool` 构造器保持非限定形式（在 LIR 中已映射到规范内置标签）。
pub(crate) fn resolve_canonical_enum_for_variant(
    ctx: &LoweringContext,
    variant_name: &str,
    enum_hint: Option<&str>,
) -> Option<String> {
    if matches!(
        variant_name,
        "Some" | "None" | "true" | "True" | "false" | "False"
    ) {
        return None;
    }
    if let Some(enum_name) = enum_hint {
        return Some(enum_name.to_string());
    }
    if let Some(enums) = ctx.variant_to_enums.get(variant_name) {
        if enums.len() == 1 {
            return Some(enums[0].clone());
        }
    }
    if matches!(variant_name, "Ok" | "Err") {
        return Some("Result".to_string());
    }
    None
}

/// 递归测试 `pattern` 是否匹配 `scrutinee` 并绑定模式变量。
///
/// 约定：
/// - 若任意外层或嵌套子模式不匹配，立刻跳转到 `fail_block`；
/// - 若全部匹配成功，执行流停留在当前活跃基本块中，所有模式变量均已绑定到当前 arm 作用域。
fn compile_pattern_test_and_bind(
    ctx: &mut LoweringContext,
    pattern: &HirPattern,
    scrutinee: &Value,
    scrutinee_enum_hint: Option<&str>,
    fail_block: BasicBlockId,
    span: Span,
) -> Result<(), Vec<String>> {
    match pattern {
        HirPattern::Wildcard { .. } => Ok(()),

        HirPattern::Variable { name, .. } => {
            ctx.bind_variable(name.clone(), scrutinee.clone(), None);
            Ok(())
        }

        HirPattern::Number { value, span: pspan } => {
            let cond = ctx.new_temp();
            ctx.add_statement(Statement::BinaryOp {
                target: cond.clone(),
                left: scrutinee.clone(),
                op: MirBinaryOp::Equal,
                right: Value::Number {
                    value: *value,
                    ty: None,
                },
                operand_type: None,
                span: *pspan,
            });
            let ok_block = ctx.new_block();
            ctx.set_terminator(Terminator::Branch {
                condition: cond,
                then_block: ok_block,
                else_block: fail_block,
                span: *pspan,
            });
            ctx.set_current_block(ok_block);
            Ok(())
        }

        HirPattern::Boolean { value, span: pspan } => {
            let cond = ctx.new_temp();
            ctx.add_statement(Statement::BinaryOp {
                target: cond.clone(),
                left: scrutinee.clone(),
                op: MirBinaryOp::Equal,
                right: Value::Boolean {
                    value: *value,
                    ty: None,
                },
                operand_type: None,
                span: *pspan,
            });
            let ok_block = ctx.new_block();
            ctx.set_terminator(Terminator::Branch {
                condition: cond,
                then_block: ok_block,
                else_block: fail_block,
                span: *pspan,
            });
            ctx.set_current_block(ok_block);
            Ok(())
        }

        HirPattern::Constructor {
            name,
            args,
            span: pspan,
        } => {
            let full_name = match resolve_canonical_enum_for_variant(ctx, name, scrutinee_enum_hint)
            {
                Some(enum_name) => format!("{}::{}", enum_name, name),
                None => name.clone(),
            };
            compile_constructor_pattern(ctx, &full_name, args, scrutinee, fail_block, *pspan)
        }

        HirPattern::QualifiedConstructor {
            type_name,
            constructor_name,
            args,
            span: pspan,
        } => {
            let full_name = format!("{}::{}", type_name, constructor_name);
            compile_constructor_pattern(ctx, &full_name, args, scrutinee, fail_block, *pspan)
        }

        HirPattern::Struct {
            name,
            fields,
            rest: _,
            span: pspan,
        } => {
            // 为嵌套结构体（如从枚举参数提取出的 Temp）补充结构体类型标注，
            // 确保后续 LIR `FieldAccess` 能解析准确的字段偏移。
            let typed_scrutinee = attach_struct_type_if_missing(scrutinee, name);
            for field_pat in fields {
                if matches!(field_pat.pattern.as_ref(), HirPattern::Wildcard { .. }) {
                    continue;
                }
                let field_temp = ctx.new_temp();
                ctx.add_statement(Statement::FieldAccess {
                    target: field_temp.clone(),
                    object: typed_scrutinee.clone(),
                    field: field_pat.field.clone(),
                    span: *pspan,
                });
                let resolved_field = ctx.resolve_value(&field_temp);
                compile_pattern_test_and_bind(
                    ctx,
                    &field_pat.pattern,
                    &resolved_field,
                    None,
                    fail_block,
                    span,
                )?;
            }
            Ok(())
        }
        HirPattern::Tuple { elements, span: pspan } => {
            if elements.is_empty() {
                return Ok(());
            }
            let struct_name = format!("__tuple_{}", elements.len());
            if ctx.program.struct_types.get(&struct_name).is_none() {
                let mir_fields: Vec<crate::ir::MirStructField> = (0..elements.len())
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
            let typed_scrutinee = attach_struct_type_if_missing(scrutinee, &struct_name);
            for (idx, elem_pat) in elements.iter().enumerate() {
                if matches!(elem_pat, HirPattern::Wildcard { .. }) {
                    continue;
                }
                let elem_temp = ctx.new_temp();
                ctx.add_statement(Statement::FieldAccess {
                    target: elem_temp.clone(),
                    object: typed_scrutinee.clone(),
                    field: format!("_{}", idx),
                    span: *pspan,
                });
                let resolved_elem = ctx.resolve_value(&elem_temp);
                compile_pattern_test_and_bind(
                    ctx,
                    elem_pat,
                    &resolved_elem,
                    None,
                    fail_block,
                    span,
                )?;
            }
            Ok(())
        }

        HirPattern::Range {
            start,
            end,
            inclusive,
            span: pspan,
        } => {
            let lo_cond = ctx.new_temp();
            ctx.add_statement(Statement::BinaryOp {
                target: lo_cond.clone(),
                left: scrutinee.clone(),
                op: MirBinaryOp::GreaterEqual,
                right: Value::Number {
                    value: *start,
                    ty: None,
                },
                operand_type: None,
                span: *pspan,
            });
            let check_hi_block = ctx.new_block();
            ctx.set_terminator(Terminator::Branch {
                condition: lo_cond,
                then_block: check_hi_block,
                else_block: fail_block,
                span: *pspan,
            });
            ctx.set_current_block(check_hi_block);

            let hi_cond = ctx.new_temp();
            ctx.add_statement(Statement::BinaryOp {
                target: hi_cond.clone(),
                left: scrutinee.clone(),
                op: if *inclusive {
                    MirBinaryOp::LessEqual
                } else {
                    MirBinaryOp::LessThan
                },
                right: Value::Number {
                    value: *end,
                    ty: None,
                },
                operand_type: None,
                span: *pspan,
            });
            let ok_block = ctx.new_block();
            ctx.set_terminator(Terminator::Branch {
                condition: hi_cond,
                then_block: ok_block,
                else_block: fail_block,
                span: *pspan,
            });
            ctx.set_current_block(ok_block);
            Ok(())
        }

        HirPattern::String { value, span: pspan } => {
            let lit_expr = Expr::StringLiteral {
                value: value.clone(),
                span: *pspan,
            };
            let lit_temp = lower_expression_to_temp(ctx, &lit_expr)?;
            let eq_cond = ctx.new_temp();
            ctx.add_statement(Statement::Call {
                target: Some(eq_cond.clone()),
                function: Value::Function {
                    name: "__runtime_string_equal".to_string(),
                    ty: None,
                },
                args: vec![scrutinee.clone(), lit_temp],
                span: *pspan,
            });
            let ok_block = ctx.new_block();
            ctx.set_terminator(Terminator::Branch {
                condition: eq_cond,
                then_block: ok_block,
                else_block: fail_block,
                span: *pspan,
            });
            ctx.set_current_block(ok_block);
            Ok(())
        }

        HirPattern::Float { value, span: pspan } => {
            let float_kind = match scrutinee {
                Value::Temp {
                    ty: Some(karte_hir::Type::Float(k)),
                    ..
                }
                | Value::Variable {
                    ty: Some(karte_hir::Type::Float(k)),
                    ..
                }
                | Value::Number {
                    ty: Some(karte_hir::Type::Float(k)),
                    ..
                } => *k,
                Value::Temp { id, ty: None } => match ctx.temp_types.get(id) {
                    Some(karte_hir::Type::Float(k)) => *k,
                    _ => karte_hir::types::FloatKind::F64,
                },
                _ => karte_hir::types::FloatKind::F64,
            };
            let (bits, op_ty) = match float_kind {
                karte_hir::types::FloatKind::F32
                | karte_hir::types::FloatKind::F16
                | karte_hir::types::FloatKind::BF16 => (
                    (*value as f32).to_bits() as u64 as i64,
                    crate::OperandType::Float32,
                ),
                karte_hir::types::FloatKind::F64 => {
                    (value.to_bits() as i64, crate::OperandType::Float64)
                }
            };
            let fty = karte_hir::Type::Float(float_kind);
            let lit_temp = ctx.new_temp();
            ctx.record_temp_type(&lit_temp, fty.clone());
            ctx.add_statement(Statement::Assign {
                target: lit_temp.clone(),
                source: Value::Number {
                    value: bits,
                    ty: Some(fty),
                },
                span: *pspan,
            });
            let cond = ctx.new_temp();
            ctx.add_statement(Statement::BinaryOp {
                target: cond.clone(),
                left: scrutinee.clone(),
                op: MirBinaryOp::Equal,
                right: lit_temp,
                operand_type: Some(op_ty),
                span: *pspan,
            });
            let ok_block = ctx.new_block();
            ctx.set_terminator(Terminator::Branch {
                condition: cond,
                then_block: ok_block,
                else_block: fail_block,
                span: *pspan,
            });
            ctx.set_current_block(ok_block);
            Ok(())
        }

        HirPattern::Binding {
            name,
            pattern,
            span: pspan,
        } => {
            if let HirPattern::Struct {
                name: struct_name, ..
            } = pattern.as_ref()
            {
                let typed = attach_struct_type_if_missing(scrutinee, struct_name);
                ctx.bind_variable_with_struct_name(
                    name.clone(),
                    typed,
                    None,
                    Some(struct_name.clone()),
                );
            } else {
                ctx.bind_variable(name.clone(), scrutinee.clone(), None);
            }
            compile_pattern_test_and_bind(
                ctx,
                pattern,
                scrutinee,
                scrutinee_enum_hint,
                fail_block,
                *pspan,
            )
        }
    }
}

/// 编译构造器模式（含任意深度嵌套子模式）：
/// 先通过单臂 `Terminator::Match` 检查规范化 tag，再依次提取并递归检查每个非通配符子模式。
fn compile_constructor_pattern(
    ctx: &mut LoweringContext,
    full_name: &str,
    args: &[HirPattern],
    scrutinee: &Value,
    fail_block: BasicBlockId,
    span: Span,
) -> Result<(), Vec<String>> {
    let tag_ok_block = ctx.new_block();
    ctx.set_terminator(Terminator::Match {
        value: scrutinee.clone(),
        arms: vec![MatchArm {
            pattern: MirPattern::Constructor {
                name: full_name.to_string(),
                args: vec![],
            },
            target: tag_ok_block,
        }],
        default: Some(fail_block),
        span,
    });
    ctx.set_current_block(tag_ok_block);

    for (arg_index, sub_pattern) in args.iter().enumerate() {
        if matches!(sub_pattern, HirPattern::Wildcard { .. }) {
            continue;
        }
        let arg_temp = ctx.new_temp();
        ctx.add_statement(Statement::ConstructorArgExtract {
            target: arg_temp.clone(),
            constructor: scrutinee.clone(),
            arg_index,
            span,
        });
        let resolved_arg = ctx.resolve_value(&arg_temp);
        compile_pattern_test_and_bind(ctx, sub_pattern, &resolved_arg, None, fail_block, span)?;
    }
    Ok(())
}

/// 若 `Value::Temp` / `Value::Variable` 缺少具体结构体类型标注，补充 `Type::Struct { name }`
fn attach_struct_type_if_missing(val: &Value, struct_name: &str) -> Value {
    let make_ty = || karte_hir::Type::Struct {
        name: struct_name.to_string(),
        fields: Vec::new(),
    };
    match val {
        Value::Temp { id, ty: None } => Value::Temp {
            id: *id,
            ty: Some(make_ty()),
        },
        Value::Variable { name, ty: None } => Value::Variable {
            name: name.clone(),
            ty: Some(make_ty()),
        },
        other => other.clone(),
    }
}

/// 检测分支体是否在到达 `merge_block` 前已提前终止（`return` / `break` / `continue`）
fn detect_early_termination(
    ctx: &mut LoweringContext,
    body_start_block: BasicBlockId,
    actual_block: BasicBlockId,
) -> bool {
    // 情况 1：当前块本身已被终结
    let cur_terminated = ctx
        .current_function_mut()
        .basic_blocks
        .get(&actual_block)
        .map(|b| b.terminator.is_some())
        .unwrap_or(false);
    if cur_terminated {
        return true;
    }

    // 情况 2：break/continue/return 在 `body_start_block` 设置了终结器并切换到新死块
    if actual_block != body_start_block {
        let start_term = ctx
            .current_function_mut()
            .basic_blocks
            .get(&body_start_block)
            .and_then(|b| b.terminator.clone());
        return match start_term {
            Some(Terminator::Return { .. }) => true,
            Some(Terminator::Goto { target, .. }) => ctx
                .loop_stack
                .iter()
                .any(|lc| lc.continue_target == target || lc.break_target == target),
            _ => false,
        };
    }

    false
}

/// 将 `Expr::Match` 编译为显式决策树 CFG 并写入 `destination`
pub(crate) fn lower_match(
    ctx: &mut LoweringContext,
    scrutinee_expr: &Expr,
    arms: &[karte_hir::MatchArm],
    destination: &Value,
    span: Span,
) -> Result<(), Vec<String>> {
    // 1. 求值 scrutinee，并提取其枚举/浮点类型信息用于构造器标签解析与浮点模式比较
    let scrutinee_ty = ctx.get_expr_type(scrutinee_expr);
    let scrutinee_enum_hint: Option<String> = match &scrutinee_ty {
        karte_hir::Type::Sum { name, .. } => Some(name.clone()),
        _ => None,
    };
    let match_value = lower_expression_to_temp(ctx, scrutinee_expr)?;
    if let karte_hir::Type::Float(k) = scrutinee_ty {
        ctx.record_temp_type(&match_value, karte_hir::Type::Float(k));
    }

    // 保存进入 match 前的外层变量绑定快照（用于跨 arm 恢复与合并块 Phi）
    let pre_match_bindings: HashMap<String, Value> = ctx
        .scopes
        .iter()
        .flat_map(|scope| {
            scope
                .bindings
                .iter()
                .map(|(k, v)| (k.clone(), v.value.clone()))
        })
        .collect();

    // 2. 预分配每个 arm 的测试入口块与可选兜底失败块；
    //    注意：`merge_block` 必须在所有 arm 的测试/分支体块之后再分配，
    //    保证 `BTreeMap<BasicBlockId, BasicBlock>` 遍历顺序中所有 arm 块先于 `merge_block` 被降级到 LIR
    //    （确保 struct layout / 临时类型传播在到达 merge_block 前已完成）。
    let test_blocks: Vec<BasicBlockId> = (0..arms.len()).map(|_| ctx.new_block()).collect();

    // 若最后一条 arm 不是无 guard 的必然匹配模式（或 arms 为空），创建运行时 trap 兜底块
    let last_arm_is_unconditional = arms
        .last()
        .map(|arm| arm.guard.is_none() && is_irrefutable_pattern(&arm.pattern))
        .unwrap_or(false);
    let fail_block = if last_arm_is_unconditional {
        None
    } else {
        Some(ctx.new_block())
    };

    // 3. 跳转到首个 arm 的测试块（或直接跳至失败块）
    let first_target = test_blocks
        .first()
        .copied()
        .or(fail_block)
        .expect("empty match must have fail_block");
    ctx.set_terminator(Terminator::Goto {
        target: first_target,
        span,
    });

    // 4. 逐 arm 编译：test_block[i] -> (optional guard) -> body_block[i] -> (稍后统一 Goto 到 merge_block)
    //    任意 pattern/guard 失败均跳转至 test_block[i + 1]（或 fail_block）
    let mut arm_actual_blocks: Vec<BasicBlockId> = Vec::new();
    let mut arm_goto_spans: Vec<Span> = Vec::new();
    let mut arm_bindings_list: Vec<HashMap<String, Value>> = Vec::new();

    for (i, arm) in arms.iter().enumerate() {
        let next_fail_block = if i + 1 < arms.len() {
            test_blocks[i + 1]
        } else {
            // 若最后一条 arm 为无 guard 必然匹配模式，compile_pattern_test_and_bind 不会使用 fail_block
            fail_block.unwrap_or(test_blocks[i])
        };

        ctx.set_current_block(test_blocks[i]);
        ctx.enter_scope();

        // 递归测试所有外层与嵌套模式，并绑定模式变量
        compile_pattern_test_and_bind(
            ctx,
            &arm.pattern,
            &match_value,
            scrutinee_enum_hint.as_deref(),
            next_fail_block,
            arm.span,
        )?;

        // 若有 guard，在绑定完成后求值；guard 为 false 时严格跳到 next_fail_block（测试下一个 arm！）
        if let Some(ref guard_expr) = arm.guard {
            let guard_val = lower_expression_to_temp(ctx, guard_expr)?;
            let body_block = ctx.new_block();
            ctx.set_terminator(Terminator::Branch {
                condition: guard_val,
                then_block: body_block,
                else_block: next_fail_block,
                span: arm.span,
            });
            ctx.set_current_block(body_block);
        }

        let body_start_block = ctx.current_block();
        lower_expression(ctx, &arm.body, destination)?;

        let actual_block = ctx.current_block();
        let terminated_early = detect_early_termination(ctx, body_start_block, actual_block);

        if !terminated_early {
            arm_actual_blocks.push(actual_block);
            arm_goto_spans.push(arm.span);
        }

        // 先退出 arm 作用域，再收集外层变量快照（避免模式局部变量污染 Phi）
        ctx.exit_scope(arm.span, false);

        if !terminated_early {
            let arm_bindings: HashMap<String, Value> = ctx
                .scopes
                .iter()
                .flat_map(|scope| {
                    scope
                        .bindings
                        .iter()
                        .map(|(k, v)| (k.clone(), v.value.clone()))
                })
                .collect();
            arm_bindings_list.push(arm_bindings);
        }

        // 恢复所有外层变量绑定到进入 match 前的状态，保证下一个 arm 从干净状态开始
        for scope in ctx.scopes.iter_mut() {
            for (name, binding) in scope.bindings.iter_mut() {
                if let Some(pre_val) = pre_match_bindings.get(name) {
                    binding.value = pre_val.clone();
                }
            }
        }
    }

    // 5. 生成兜底失败块：所有 arm（含 guarded arms）都未匹配时触发运行时 trap，
    //    绝不以未初始化的 destination 流入 merge_block
    if let Some(fb) = fail_block {
        ctx.set_current_block(fb);
        let zero_temp = ctx.new_temp();
        ctx.add_statement(Statement::Assign {
            target: zero_temp.clone(),
            source: Value::Number { value: 0, ty: None },
            span,
        });
        let trap_temp = ctx.new_temp();
        ctx.add_statement(Statement::BinaryOp {
            target: trap_temp,
            left: Value::Number { value: 1, ty: None },
            op: MirBinaryOp::Divide,
            right: zero_temp,
            operand_type: None,
            span,
        });
        ctx.set_terminator(Terminator::Return { value: None, span });
    }

    // 6. 在所有 arm 块之后分配合并块，回填各 arm 的 Goto，并插入 N 路 Phi 节点
    let merge_block = ctx.new_block();
    for (&actual_block, &goto_span) in arm_actual_blocks.iter().zip(arm_goto_spans.iter()) {
        ctx.set_current_block(actual_block);
        ctx.set_terminator(Terminator::Goto {
            target: merge_block,
            span: goto_span,
        });
    }

    ctx.set_current_block(merge_block);

    if !arm_actual_blocks.is_empty() {
        for (name, pre_value) in &pre_match_bindings {
            let arm_values: Vec<Value> = arm_bindings_list
                .iter()
                .map(|bindings| {
                    bindings
                        .get(name)
                        .cloned()
                        .unwrap_or_else(|| pre_value.clone())
                })
                .collect();

            let any_changed = arm_values.iter().any(|v| v != pre_value);
            if !any_changed {
                continue;
            }

            let any_is_ref = arm_values
                .iter()
                .any(|v| matches!(v, Value::Reference { .. }));

            if any_is_ref {
                let mut incoming: Vec<(BasicBlockId, Value)> = Vec::new();
                for (arm_idx, arm_value) in arm_values.iter().enumerate() {
                    let arm_actual_block = arm_actual_blocks[arm_idx];
                    let loc = if let Value::Reference {
                        value: ref_inner, ..
                    } = arm_value
                    {
                        ref_inner.as_ref().clone()
                    } else {
                        let loc = ctx.new_temp();
                        if !ctx.analysis_mode {
                            let alloc_size = ctx.heap_alloc_size_for_value(arm_value);
                            ctx.add_statement(Statement::HeapAlloc {
                                target: loc.clone(),
                                size: alloc_size,
                                object_type: "shared_var".to_string(),
                                span,
                            });
                            ctx.add_statement(Statement::Store {
                                target: loc.clone(),
                                value: arm_value.clone(),
                                span,
                            });
                        }
                        loc
                    };
                    incoming.push((arm_actual_block, loc));
                }

                let phi_temp = ctx.new_temp();
                if !ctx.analysis_mode {
                    ctx.add_statement(Statement::Phi {
                        target: phi_temp.clone(),
                        incoming,
                        span,
                    });
                }
                ctx.update_variable(
                    name,
                    Value::Reference {
                        value: Box::new(phi_temp),
                        ty: None,
                    },
                    None,
                );
            } else {
                let incoming: Vec<(BasicBlockId, Value)> = arm_actual_blocks
                    .iter()
                    .zip(arm_values.iter())
                    .map(|(block, value)| (*block, value.clone()))
                    .collect();

                let phi_temp = ctx.new_temp();
                if !ctx.analysis_mode {
                    ctx.add_statement(Statement::Phi {
                        target: phi_temp.clone(),
                        incoming,
                        span,
                    });
                }
                ctx.update_variable(name, phi_temp, None);
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lower::helpers::collect_referenced_variables;
    use crate::lower::lower_expr_to_mir;
    use crate::verify::verify_mir_program;
    use karte_hir::{BinaryOperator, MatchArm as HirMatchArm, StructFieldPattern as HirStructFieldPattern};

    fn dummy_span() -> Span {
        Span::new(0, 0)
    }

    #[test]
    fn guard_failure_branches_to_next_arm_test_block_not_body() {
        let s = dummy_span();
        // match scrutinee {
        //   Some(x) if x > 0 => 100,
        //   None => 999,
        //   Some(y) => y,
        // }
        let match_expr = Expr::Match {
            expr: Box::new(Expr::Constructor {
                name: "Some".to_string(),
                args: vec![Expr::Number { value: -5, span: s }],
                span: s,
            }),
            arms: vec![
                HirMatchArm {
                    pattern: HirPattern::Constructor {
                        name: "Some".to_string(),
                        args: vec![HirPattern::Variable {
                            name: "x".to_string(),
                            span: s,
                        }],
                        span: s,
                    },
                    guard: Some(Box::new(Expr::BinaryOp {
                        left: Box::new(Expr::Identifier {
                            name: "x".to_string(),
                            span: s,
                        }),
                        op: BinaryOperator::Greater,
                        right: Box::new(Expr::Number { value: 0, span: s }),
                        span: s,
                    })),
                    body: Expr::Number { value: 100, span: s },
                    span: s,
                },
                HirMatchArm {
                    pattern: HirPattern::Constructor {
                        name: "None".to_string(),
                        args: vec![],
                        span: s,
                    },
                    guard: None,
                    body: Expr::Number { value: 999, span: s },
                    span: s,
                },
                HirMatchArm {
                    pattern: HirPattern::Constructor {
                        name: "Some".to_string(),
                        args: vec![HirPattern::Variable {
                            name: "y".to_string(),
                            span: s,
                        }],
                        span: s,
                    },
                    guard: None,
                    body: Expr::Identifier {
                        name: "y".to_string(),
                        span: s,
                    },
                    span: s,
                },
            ],
            span: s,
        };

        let program = lower_expr_to_mir(&match_expr).expect("MIR lowering should succeed");
        verify_mir_program(&program).expect("MIR verification should pass");

        let main_name = program.main_function.as_deref().expect("main_function set");
        let main_fn = program.functions.get(main_name).expect("main function exists");
        // Find the guard Branch terminator and verify its else_block is a Terminator::Match testing `None`
        let guard_else_targets: Vec<BasicBlockId> = main_fn
            .basic_blocks
            .values()
            .filter_map(|bb| match &bb.terminator {
                Some(Terminator::Branch { else_block, .. }) => Some(*else_block),
                _ => None,
            })
            .collect();
        assert_eq!(
            guard_else_targets.len(),
            1,
            "expected exactly one guard Branch terminator"
        );
        let else_bb = main_fn
            .basic_blocks
            .get(&guard_else_targets[0])
            .expect("else_block exists");
        match &else_bb.terminator {
            Some(Terminator::Match { arms, .. }) => {
                assert_eq!(arms.len(), 1);
                assert!(
                    matches!(&arms[0].pattern, MirPattern::Constructor { name, .. } if name == "None"),
                    "guard failure must branch to None's pattern test block, got {:?}",
                    arms[0].pattern
                );
            }
            other => panic!(
                "guard failure must jump to next arm's test block (Terminator::Match), got {:?}",
                other
            ),
        }
    }

    #[test]
    fn closure_collects_variables_referenced_only_in_match_guard() {
        let s = dummy_span();
        let match_expr = Expr::Match {
            expr: Box::new(Expr::Identifier {
                name: "v".to_string(),
                span: s,
            }),
            arms: vec![
                HirMatchArm {
                    pattern: HirPattern::Variable {
                        name: "x".to_string(),
                        span: s,
                    },
                    guard: Some(Box::new(Expr::BinaryOp {
                        left: Box::new(Expr::Identifier {
                            name: "x".to_string(),
                            span: s,
                        }),
                        op: BinaryOperator::Greater,
                        right: Box::new(Expr::Identifier {
                            name: "threshold".to_string(),
                            span: s,
                        }),
                        span: s,
                    })),
                    body: Expr::Number { value: 1, span: s },
                    span: s,
                },
                HirMatchArm {
                    pattern: HirPattern::Wildcard { span: s },
                    guard: None,
                    body: Expr::Number { value: 0, span: s },
                    span: s,
                },
            ],
            span: s,
        };

        let refs = collect_referenced_variables(&match_expr);
        assert!(
            refs.iter().any(|v| v == "threshold"),
            "collect_referenced_variables must include variables used only in match arm.guard"
        );
        assert!(refs.iter().any(|v| v == "v"));
    }

    #[test]
    fn nested_constructor_literal_and_struct_patterns_verify_cleanly() {
        let s = dummy_span();
        let match_expr = Expr::Match {
            expr: Box::new(Expr::Constructor {
                name: "Ok".to_string(),
                args: vec![Expr::Constructor {
                    name: "Some".to_string(),
                    args: vec![Expr::Number { value: 42, span: s }],
                    span: s,
                }],
                span: s,
            }),
            arms: vec![
                HirMatchArm {
                    pattern: HirPattern::Constructor {
                        name: "Ok".to_string(),
                        args: vec![HirPattern::Constructor {
                            name: "Some".to_string(),
                            args: vec![HirPattern::Number { value: 42, span: s }],
                            span: s,
                        }],
                        span: s,
                    },
                    guard: None,
                    body: Expr::Number { value: 1, span: s },
                    span: s,
                },
                HirMatchArm {
                    pattern: HirPattern::Struct {
                        name: "Pair".to_string(),
                        fields: vec![
                            HirStructFieldPattern {
                                field: "first".to_string(),
                                pattern: Box::new(HirPattern::Constructor {
                                    name: "Some".to_string(),
                                    args: vec![HirPattern::Number { value: 1, span: s }],
                                    span: s,
                                }),
                                span: s,
                            },
                            HirStructFieldPattern {
                                field: "second".to_string(),
                                pattern: Box::new(HirPattern::Variable {
                                    name: "y".to_string(),
                                    span: s,
                                }),
                                span: s,
                            },
                        ],
                        rest: false,
                        span: s,
                    },
                    guard: None,
                    body: Expr::Identifier {
                        name: "y".to_string(),
                        span: s,
                    },
                    span: s,
                },
                HirMatchArm {
                    pattern: HirPattern::Wildcard { span: s },
                    guard: None,
                    body: Expr::Number { value: 0, span: s },
                    span: s,
                },
            ],
            span: s,
        };

        let program = lower_expr_to_mir(&match_expr).expect("nested pattern MIR lowering");
        verify_mir_program(&program).expect("nested pattern MIR must verify cleanly");
    }

    #[test]
    fn guarded_last_arm_emits_explicit_trap_block() {
        let s = dummy_span();
        let match_expr = Expr::Match {
            expr: Box::new(Expr::Number { value: 5, span: s }),
            arms: vec![HirMatchArm {
                pattern: HirPattern::Variable {
                    name: "x".to_string(),
                    span: s,
                },
                guard: Some(Box::new(Expr::BinaryOp {
                    left: Box::new(Expr::Identifier {
                        name: "x".to_string(),
                        span: s,
                    }),
                    op: BinaryOperator::Greater,
                    right: Box::new(Expr::Number { value: 10, span: s }),
                    span: s,
                })),
                body: Expr::Identifier {
                    name: "x".to_string(),
                    span: s,
                },
                span: s,
            }],
            span: s,
        };

        let program = lower_expr_to_mir(&match_expr).expect("guarded last arm MIR lowering");
        verify_mir_program(&program).expect("MIR with trap block must verify cleanly");
        let main_name = program.main_function.as_deref().expect("main_function set");
        let main_fn = program.functions.get(main_name).expect("main exists");
        let has_div_zero_trap = main_fn.basic_blocks.values().any(|bb| {
            bb.statements.iter().any(|st| {
                matches!(
                    st,
                    Statement::BinaryOp {
                        op: MirBinaryOp::Divide,
                        ..
                    }
                )
            })
        });
        assert!(
            has_div_zero_trap,
            "match with guarded last arm must emit explicit fallback trap block"
        );
    }
}
