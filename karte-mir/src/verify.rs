//! MIR 完整性验证器（`verify_mir_program` / `verify_mir_function`）
//!
//! 在 MIR 降级或转换（如单态化）完成后检查以下不变量：
//! 1. 程序若声明了 `main_function`（且函数表非空），则主函数必须存在。
//! 2. 每个函数的 `entry_block` 必须存在于 `basic_blocks` 中。
//! 3. 每个基本块必须具有合法的 `Terminator`（不可缺失终结指令）。
//! 4. 所有 `Goto` / `Branch` / `Match` 跳转目标基本块必须存在。
//! 5. 所有 `EffectHandlerPush.handler_block` 与 `Phi.incoming` 前驱基本块必须存在。

use crate::{BasicBlockId, MirFunction, MirProgram, Statement, Terminator};
use std::fmt;

/// MIR 验证错误
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MirVerifyError {
    /// `program.main_function` 指定的函数不存在
    MissingMainFunction { name: String },
    /// 函数的入口基本块不存在
    MissingEntryBlock {
        function: String,
        entry_block: BasicBlockId,
    },
    /// 基本块缺少终结指令（`terminator == None`）
    MissingTerminator {
        function: String,
        block: BasicBlockId,
    },
    /// 终结指令或语句引用了不存在的目标基本块
    InvalidTargetBlock {
        function: String,
        from_block: BasicBlockId,
        target_block: BasicBlockId,
        context: &'static str,
    },
}

impl fmt::Display for MirVerifyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MirVerifyError::MissingMainFunction { name } => {
                write!(f, "MIR verify error: missing main function '{}'", name)
            }
            MirVerifyError::MissingEntryBlock {
                function,
                entry_block,
            } => write!(
                f,
                "MIR verify error in '{}': entry block bb{} does not exist",
                function, entry_block.0
            ),
            MirVerifyError::MissingTerminator { function, block } => write!(
                f,
                "MIR verify error in '{}': block bb{} has no terminator",
                function, block.0
            ),
            MirVerifyError::InvalidTargetBlock {
                function,
                from_block,
                target_block,
                context,
            } => write!(
                f,
                "MIR verify error in '{}': {} in bb{} references non-existent block bb{}",
                function, context, from_block.0, target_block.0
            ),
        }
    }
}

impl std::error::Error for MirVerifyError {}

/// 验证单个 `MirFunction` 的 CFG 完整性
pub fn verify_mir_function(function: &MirFunction) -> Result<(), Vec<MirVerifyError>> {
    let mut errors = Vec::new();
    let fn_name = &function.name;

    if !function.basic_blocks.contains_key(&function.entry_block) {
        errors.push(MirVerifyError::MissingEntryBlock {
            function: fn_name.clone(),
            entry_block: function.entry_block,
        });
    }

    for (&block_id, block) in &function.basic_blocks {
        // 检查语句中的基本块引用
        for stmt in &block.statements {
            match stmt {
                Statement::EffectHandlerPush { handler_block, .. } => {
                    if !function.basic_blocks.contains_key(handler_block) {
                        errors.push(MirVerifyError::InvalidTargetBlock {
                            function: fn_name.clone(),
                            from_block: block_id,
                            target_block: *handler_block,
                            context: "EffectHandlerPush handler_block",
                        });
                    }
                }
                Statement::Phi { incoming, .. } => {
                    for (pred_block, _) in incoming {
                        if !function.basic_blocks.contains_key(pred_block) {
                            errors.push(MirVerifyError::InvalidTargetBlock {
                                function: fn_name.clone(),
                                from_block: block_id,
                                target_block: *pred_block,
                                context: "Phi incoming predecessor",
                            });
                        }
                    }
                }
                _ => {}
            }
        }

        // 检查终结指令存在性及跳转目标有效性
        match &block.terminator {
            None => {
                errors.push(MirVerifyError::MissingTerminator {
                    function: fn_name.clone(),
                    block: block_id,
                });
            }
            Some(Terminator::Goto { target, .. }) => {
                if !function.basic_blocks.contains_key(target) {
                    errors.push(MirVerifyError::InvalidTargetBlock {
                        function: fn_name.clone(),
                        from_block: block_id,
                        target_block: *target,
                        context: "Goto target",
                    });
                }
            }
            Some(Terminator::Branch {
                then_block,
                else_block,
                ..
            }) => {
                if !function.basic_blocks.contains_key(then_block) {
                    errors.push(MirVerifyError::InvalidTargetBlock {
                        function: fn_name.clone(),
                        from_block: block_id,
                        target_block: *then_block,
                        context: "Branch then_block",
                    });
                }
                if !function.basic_blocks.contains_key(else_block) {
                    errors.push(MirVerifyError::InvalidTargetBlock {
                        function: fn_name.clone(),
                        from_block: block_id,
                        target_block: *else_block,
                        context: "Branch else_block",
                    });
                }
            }
            Some(Terminator::Match { arms, default, .. }) => {
                for arm in arms {
                    if !function.basic_blocks.contains_key(&arm.target) {
                        errors.push(MirVerifyError::InvalidTargetBlock {
                            function: fn_name.clone(),
                            from_block: block_id,
                            target_block: arm.target,
                            context: "Match arm target",
                        });
                    }
                }
                if let Some(def_bb) = default {
                    if !function.basic_blocks.contains_key(def_bb) {
                        errors.push(MirVerifyError::InvalidTargetBlock {
                            function: fn_name.clone(),
                            from_block: block_id,
                            target_block: *def_bb,
                            context: "Match default target",
                        });
                    }
                }
            }
            Some(Terminator::Return { .. }) => {}
        }
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

/// 验证整个 `MirProgram` 的 CFG 完整性
pub fn verify_mir_program(program: &MirProgram) -> Result<(), Vec<MirVerifyError>> {
    let mut errors = Vec::new();

    if let Some(ref main_name) = program.main_function {
        if !program.functions.contains_key(main_name) {
            errors.push(MirVerifyError::MissingMainFunction {
                name: main_name.clone(),
            });
        }
    }

    let mut fn_names: Vec<&String> = program.functions.keys().collect();
    fn_names.sort();
    for name in fn_names {
        let func = &program.functions[name];
        if let Err(mut fn_errs) = verify_mir_function(func) {
            errors.append(&mut fn_errs);
        }
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MatchArm, Pattern, Value};
    use karte_diagnostics::Span;

    #[test]
    fn verify_valid_mir_program_passes() {
        let mut prog = MirProgram::new();
        let mut f = MirFunction::new("main".to_string(), vec![]);
        let bb1 = f.new_block();
        let bb2 = f.new_block();
        f.get_block_mut(BasicBlockId(0))
            .unwrap()
            .set_terminator(Terminator::Branch {
                condition: Value::Boolean {
                    value: true,
                    ty: None,
                },
                then_block: bb1,
                else_block: bb2,
                span: Span::dummy(),
            });
        f.get_block_mut(bb1)
            .unwrap()
            .set_terminator(Terminator::Return {
                value: Some(Value::Number { value: 1, ty: None }),
                span: Span::dummy(),
            });
        f.get_block_mut(bb2)
            .unwrap()
            .set_terminator(Terminator::Return {
                value: Some(Value::Number { value: 2, ty: None }),
                span: Span::dummy(),
            });
        prog.add_function(f);
        prog.set_main("main".to_string());

        assert_eq!(verify_mir_program(&prog), Ok(()));
    }

    #[test]
    fn verify_catches_missing_terminator_and_dangling_targets() {
        let mut prog = MirProgram::new();
        let mut f = MirFunction::new("broken".to_string(), vec![]);
        let bb1 = f.new_block();
        f.get_block_mut(BasicBlockId(0))
            .unwrap()
            .set_terminator(Terminator::Match {
                value: Value::Number { value: 0, ty: None },
                arms: vec![MatchArm {
                    pattern: Pattern::Wildcard,
                    target: BasicBlockId(99),
                }],
                default: Some(BasicBlockId(100)),
                span: Span::dummy(),
            });
        // bb1 deliberately left without a terminator
        let _ = bb1;
        prog.add_function(f);
        prog.set_main("nonexistent_main".to_string());

        let errs = verify_mir_program(&prog).expect_err("broken MIR should fail verification");
        assert!(errs
            .iter()
            .any(|e| matches!(e, MirVerifyError::MissingMainFunction { .. })));
        assert!(errs.iter().any(|e| matches!(
            e,
            MirVerifyError::MissingTerminator {
                block: BasicBlockId(1),
                ..
            }
        )));
        assert!(errs.iter().any(|e| matches!(
            e,
            MirVerifyError::InvalidTargetBlock {
                target_block: BasicBlockId(99),
                ..
            }
        )));
        assert!(errs.iter().any(|e| matches!(
            e,
            MirVerifyError::InvalidTargetBlock {
                target_block: BasicBlockId(100),
                ..
            }
        )));
    }

    #[test]
    fn verify_catches_missing_entry_block() {
        let mut f = MirFunction::new("no_entry".to_string(), vec![]);
        f.basic_blocks.clear();
        let errs = verify_mir_function(&f).expect_err("missing entry block must fail");
        assert_eq!(
            errs,
            vec![MirVerifyError::MissingEntryBlock {
                function: "no_entry".to_string(),
                entry_block: BasicBlockId(0),
            }]
        );
    }
}
