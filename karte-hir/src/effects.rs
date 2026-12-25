//! One-shot 代数效应系统核心定义与静态分析
//!
//! 本模块提供：
//! - `EffectId`、`RowVarId`、`EffectRow`（Rémy/Leijen 风格效应行）
//! - `EffectRowUnifier`（支持行多态与效应消除的效应行统一化器）
//! - `check_one_shot_linearity`（一发线性检查：拒绝同一控制流路径上多次调用 `resume`）
//! - `is_tail_resumptive`（尾恢复静态分类：供后端进行零开销直接调用降级）

use crate::ast::{Expr, Statement};
use karte_diagnostics::Span;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt;

/// 效应标识符（如 `Ask`、`Fail`、`State`）
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EffectId(pub String);

impl EffectId {
    pub fn new(name: impl Into<String>) -> Self {
        Self(name.into())
    }
}

impl fmt::Display for EffectId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// 效应行变量 ID（用于行多态推断）
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RowVarId(pub u32);

impl fmt::Display for RowVarId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "e{}", self.0)
    }
}

/// Rémy/Leijen 风格效应行：`<Eff1, Eff2 | tail>`
///
/// - `effects` 为已知的具体效应集合
/// - `tail = None` 表示闭合行（如纯函数 `<>` 或显式 `with Ask, Fail`）
/// - `tail = Some(v)` 表示开放行变量（用于行多态，如 `fn(number) -> number with e`）
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct EffectRow {
    pub effects: BTreeSet<EffectId>,
    pub tail: Option<RowVarId>,
}

impl EffectRow {
    /// 空闭合效应行 `<>`（纯计算）
    pub fn empty() -> Self {
        Self {
            effects: BTreeSet::new(),
            tail: None,
        }
    }

    /// 单个具体效应的闭合行 `<Eff>`
    pub fn singleton(effect: EffectId) -> Self {
        let mut effects = BTreeSet::new();
        effects.insert(effect);
        Self {
            effects,
            tail: None,
        }
    }

    /// 仅包含行变量的开放行 `<| e>`
    pub fn open(var: RowVarId) -> Self {
        Self {
            effects: BTreeSet::new(),
            tail: Some(var),
        }
    }

    /// 由具体效应集合与可选尾部变量构造效应行
    pub fn from_effects<I: IntoIterator<Item = EffectId>>(
        iter: I,
        tail: Option<RowVarId>,
    ) -> Self {
        Self {
            effects: iter.into_iter().collect(),
            tail,
        }
    }

    /// 是否为空且闭合（纯函数）
    pub fn is_pure(&self) -> bool {
        self.effects.is_empty() && self.tail.is_none()
    }

    /// 是否为开放行
    pub fn is_open(&self) -> bool {
        self.tail.is_some()
    }

    /// 返回行中的所有自由行变量
    pub fn free_row_vars(&self) -> Vec<RowVarId> {
        self.tail.into_iter().collect()
    }

    /// 应用行变量替换
    pub fn substitute_rows(&self, subst: &HashMap<RowVarId, EffectRow>) -> EffectRow {
        let mut effects = self.effects.clone();
        let mut tail = self.tail;
        let mut visited = HashSet::new();
        while let Some(rv) = tail {
            if !visited.insert(rv) {
                break;
            }
            if let Some(bound) = subst.get(&rv) {
                effects.extend(bound.effects.iter().cloned());
                tail = bound.tail;
            } else {
                break;
            }
        }
        EffectRow { effects, tail }
    }
}

impl fmt::Display for EffectRow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.effects.is_empty() {
            if let Some(rv) = self.tail {
                write!(f, "<{}>", rv)
            } else {
                write!(f, "<>")
            }
        } else {
            let effs: Vec<String> = self.effects.iter().map(|e| e.to_string()).collect();
            if let Some(rv) = self.tail {
                write!(f, "<{} | {}>", effs.join(", "), rv)
            } else {
                write!(f, "<{}>", effs.join(", "))
            }
        }
    }
}

/// 效应系统错误
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EffectError {
    /// 违反 One-shot 线性约束：同一控制流路径上多次调用 `resume`
    MultiShotResume {
        message: String,
        span: Span,
    },
    /// 闭包或嵌套函数捕获了 `resume`（可能被多次调用，破坏 One-shot 线性性）
    ResumeCapturedInClosure {
        span: Span,
    },
    /// 在效应处理器分支之外调用了 `resume`
    ResumeOutsideHandler {
        span: Span,
    },
    /// 效应行不匹配
    RowMismatch {
        expected: EffectRow,
        found: EffectRow,
    },
    /// 未被处理的自定义效应
    UnhandledEffect {
        effect: EffectId,
        context: String,
    },
    /// `kernel fn` 不允许任何效应（必须保持空效应行 `<>`）
    EffectInKernel {
        kernel_name: String,
        effects: EffectRow,
    },
    /// 未定义的效应类型
    UndefinedEffect {
        name: String,
    },
    /// 效应中未定义的操作
    UndefinedEffectOperation {
        effect_name: String,
        op_name: String,
    },
}

impl fmt::Display for EffectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EffectError::MultiShotResume { message, .. } => {
                write!(f, "违反 one-shot 效应线性约束: {}", message)
            }
            EffectError::ResumeCapturedInClosure { .. } => {
                write!(
                    f,
                    "违反 one-shot 效应线性约束: 闭包或嵌套函数不能捕获 `resume`"
                )
            }
            EffectError::ResumeOutsideHandler { .. } => {
                write!(f, "`resume` 只能在效应处理器（handle）分支内部使用")
            }
            EffectError::RowMismatch { expected, found } => {
                write!(
                    f,
                    "效应行不匹配: 期望 {}, 实际 {}",
                    expected, found
                )
            }
            EffectError::UnhandledEffect { effect, context } => {
                write!(f, "未处理的效应 `{}` ({})", effect, context)
            }
            EffectError::EffectInKernel {
                kernel_name,
                effects,
            } => {
                write!(
                    f,
                    "GPU kernel 函数 `{}` 必须是纯函数（效应行 <>），但包含效应 {}",
                    kernel_name, effects
                )
            }
            EffectError::UndefinedEffect { name } => {
                write!(f, "未定义的效应: `{}`", name)
            }
            EffectError::UndefinedEffectOperation {
                effect_name,
                op_name,
            } => {
                write!(f, "效应 `{}` 中不存在操作 `{}`", effect_name, op_name)
            }
        }
    }
}

/// Rémy/Leijen 风格效应行统一化器
#[derive(Debug, Clone, Default)]
pub struct EffectRowUnifier {
    next_row_var: u32,
    subst: HashMap<RowVarId, EffectRow>,
}

impl EffectRowUnifier {
    pub fn new() -> Self {
        Self {
            next_row_var: 0,
            subst: HashMap::new(),
        }
    }

    /// 分配一个新的行变量
    pub fn fresh_row_var(&mut self) -> RowVarId {
        let id = RowVarId(self.next_row_var);
        self.next_row_var += 1;
        id
    }

    /// 解析效应行中的所有行变量替换，展平为规范形式
    pub fn resolve(&self, row: &EffectRow) -> EffectRow {
        row.substitute_rows(&self.subst)
    }

    /// 统一两个效应行（Rémy/Leijen 行统一化）
    pub fn unify_rows(
        &mut self,
        expected: &EffectRow,
        found: &EffectRow,
    ) -> Result<(), EffectError> {
        let a = self.resolve(expected);
        let b = self.resolve(found);

        let only_in_a: BTreeSet<EffectId> = a.effects.difference(&b.effects).cloned().collect();
        let only_in_b: BTreeSet<EffectId> = b.effects.difference(&a.effects).cloned().collect();

        match (a.tail, b.tail) {
            (None, None) => {
                if only_in_a.is_empty() && only_in_b.is_empty() {
                    Ok(())
                } else {
                    Err(EffectError::RowMismatch {
                        expected: a,
                        found: b,
                    })
                }
            }
            (Some(va), Some(vb)) if va == vb => {
                if only_in_a.is_empty() && only_in_b.is_empty() {
                    Ok(())
                } else {
                    let mut diff = only_in_a;
                    diff.extend(only_in_b);
                    let fresh = self.fresh_row_var();
                    self.subst.insert(
                        va,
                        EffectRow {
                            effects: diff,
                            tail: Some(fresh),
                        },
                    );
                    Ok(())
                }
            }
            (Some(va), Some(vb)) => {
                let fresh = self.fresh_row_var();
                self.subst.insert(
                    va,
                    EffectRow {
                        effects: only_in_b,
                        tail: Some(fresh),
                    },
                );
                self.subst.insert(
                    vb,
                    EffectRow {
                        effects: only_in_a,
                        tail: Some(fresh),
                    },
                );
                Ok(())
            }
            (Some(va), None) => {
                if !only_in_a.is_empty() {
                    return Err(EffectError::RowMismatch {
                        expected: a,
                        found: b,
                    });
                }
                self.subst.insert(
                    va,
                    EffectRow {
                        effects: only_in_b,
                        tail: None,
                    },
                );
                Ok(())
            }
            (None, Some(vb)) => {
                if !only_in_b.is_empty() {
                    return Err(EffectError::RowMismatch {
                        expected: a,
                        found: b,
                    });
                }
                self.subst.insert(
                    vb,
                    EffectRow {
                        effects: only_in_a,
                        tail: None,
                    },
                );
                Ok(())
            }
        }
    }

    /// 要求环境效应行 `ambient` 包含效应 `effect`（即 `ambient` 统一为 `<effect | fresh>`）
    pub fn require_effect(
        &mut self,
        ambient: &EffectRow,
        effect: EffectId,
    ) -> Result<(), EffectError> {
        let fresh = self.fresh_row_var();
        let req = EffectRow::from_effects([effect], Some(fresh));
        self.unify_rows(ambient, &req)
    }

    /// 将被调用函数的效应行 `callee` 合并到调用者环境效应行 `ambient` 中
    ///
    /// - 若 `callee` 仅包含具体效应，要求每个效应都被 `ambient` 允许（子集语义）
    /// - 若 `callee` 携带开放尾部变量 `rv`，且 `ambient` 也开放或需要吸收 `rv`，统一二者
    pub fn propagate_call_effects(
        &mut self,
        ambient: &EffectRow,
        callee: &EffectRow,
    ) -> Result<(), EffectError> {
        let resolved_callee = self.resolve(callee);
        for eff in &resolved_callee.effects {
            self.require_effect(ambient, eff.clone())?;
        }
        if let Some(callee_tail) = resolved_callee.tail {
            let resolved_ambient = self.resolve(ambient);
            match resolved_ambient.tail {
                Some(ambient_tail) => {
                    // ambient 开放：仅将 ambient 的尾部变量与 callee_tail 统一，
                    // 不把 ambient 已有具体效应反向强加给 callee
                    if ambient_tail != callee_tail {
                        self.unify_rows(
                            &EffectRow::open(ambient_tail),
                            &EffectRow::open(callee_tail),
                        )?;
                    }
                }
                None => {
                    // ambient 是闭合行（如纯函数 `<>` 或 `with Ask`），
                    // callee_tail 最多只能包含 ambient 中已允许的效应（对其无新增要求时可闭合到 ambient 的子集）
                    // 若 callee_tail 之后被约束为包含非法效应，unify_rows 会立刻报错
                    let subset = EffectRow {
                        effects: resolved_ambient.effects,
                        tail: None,
                    };
                    self.unify_rows(&subset, &EffectRow::open(callee_tail))?;
                }
            }
        }
        Ok(())
    }

    /// 消除 `handled` 效应集合：返回从 `body_row` 中移除已处理效应后的剩余效应行
    pub fn eliminate_effects(
        &self,
        body_row: &EffectRow,
        handled: &BTreeSet<EffectId>,
    ) -> EffectRow {
        let resolved = self.resolve(body_row);
        let remaining_effects = resolved
            .effects
            .into_iter()
            .filter(|e| !handled.contains(e))
            .collect();
        EffectRow {
            effects: remaining_effects,
            tail: resolved.tail,
        }
    }
}

/// 处理器单分支的 `resume` 使用次数抽象格
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeCount {
    /// 路径上不调用 `resume`（0-shot 中止处理器）
    Zero,
    /// 路径上最多调用一次 `resume`（例如部分分支调用、部分分支中止）
    AtMostOne,
    /// 每条路径上恰好调用一次 `resume`
    ExactlyOne,
    /// 存在控制流路径调用多次 `resume`（非法 multi-shot）
    Multi,
}

impl ResumeCount {
    /// 顺序执行两段表达式的 `resume` 次数合成
    pub fn seq(self, other: Self) -> Self {
        match (self, other) {
            (ResumeCount::Zero, x) | (x, ResumeCount::Zero) => x,
            (ResumeCount::Multi, _) | (_, ResumeCount::Multi) => ResumeCount::Multi,
            _ => ResumeCount::Multi,
        }
    }

    /// 互斥分支（if/else、match）的 `resume` 次数合并
    pub fn branch(self, other: Self) -> Self {
        match (self, other) {
            (ResumeCount::Multi, _) | (_, ResumeCount::Multi) => ResumeCount::Multi,
            (ResumeCount::Zero, ResumeCount::Zero) => ResumeCount::Zero,
            (ResumeCount::ExactlyOne, ResumeCount::ExactlyOne) => ResumeCount::ExactlyOne,
            _ => ResumeCount::AtMostOne,
        }
    }

    /// 是否可能调用 `resume`
    pub fn may_resume(self) -> bool {
        !matches!(self, ResumeCount::Zero)
    }
}

/// 单个处理器分支的静态分析结果（供后端降级使用）
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandlerArmAnalysis {
    pub effect_name: String,
    pub op_name: String,
    /// 是否为尾恢复（tail-resumptive）：分支直接以 `resume(expr)` 结束且不捕获 `resume`
    pub is_tail_resumptive: bool,
    /// 静态 `resume` 调用次数分类
    pub resume_count: ResumeCount,
}

/// 整个 `handle` 表达式的静态分析结果
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandlerAnalysis {
    pub handled_effects: BTreeSet<EffectId>,
    pub arms: Vec<HandlerArmAnalysis>,
    pub has_return_clause: bool,
    /// 所有处理器分支均为尾恢复且无 `return` 变换子句时，可走零栈切换快速路径
    pub all_tail_resumptive: bool,
}

/// 检查表达式中是否包含属于当前处理器的 `resume(...)` 调用
///
/// 注意：嵌套 `EffectHandle` / `EffectHandleStructured` 的处理器分支内部出现的 `resume`
/// 属于内层处理器，不计入外层处理器。
pub fn contains_resume(expr: &Expr) -> bool {
    match expr {
        Expr::EffectResume { .. } => true,
        Expr::Number { .. }
        | Expr::Float { .. }
        | Expr::StringLiteral { .. }
        | Expr::Unit { .. }
        | Expr::Identifier { .. }
        | Expr::ModuleSymbolAccess { .. }
        | Expr::Boolean { .. }
        | Expr::Break { .. }
        | Expr::Continue { .. }
        | Expr::RuntimeGlobal { .. }
        | Expr::GcRegOp { .. } => false,
        Expr::BinaryOp { left, right, .. }
        | Expr::Min { left, right, .. }
        | Expr::Max { left, right, .. } => contains_resume(left) || contains_resume(right),
        Expr::UnaryOp { operand, .. } => contains_resume(operand),
        Expr::Lambda { body, .. } => contains_resume(body),
        Expr::FunctionCall { function, args, .. } => {
            contains_resume(function) || args.iter().any(contains_resume)
        }
        Expr::Statement { stmt, .. } => statement_contains_resume(stmt),
        Expr::Block {
            statements,
            final_expr,
            ..
        } => {
            statements.iter().any(statement_contains_resume)
                || final_expr.as_deref().map_or(false, contains_resume)
        }
        Expr::Constructor { args, .. } | Expr::QualifiedConstructor { args, .. } => {
            args.iter().any(contains_resume)
        }
        Expr::Match { expr, arms, .. } => {
            contains_resume(expr)
                || arms.iter().any(|arm| {
                    arm.guard.as_deref().map_or(false, contains_resume)
                        || contains_resume(&arm.body)
                })
        }
        Expr::If {
            condition,
            then_branch,
            else_branch,
            ..
        } => {
            contains_resume(condition)
                || contains_resume(then_branch)
                || else_branch.as_deref().map_or(false, contains_resume)
        }
        Expr::While {
            condition, body, ..
        } => contains_resume(condition) || contains_resume(body),
        Expr::ForIn {
            start, end, body, ..
        } => contains_resume(start) || contains_resume(end) || contains_resume(body),
        Expr::ForArray { array, body, .. } => contains_resume(array) || contains_resume(body),
        Expr::Return { value, .. } => value.as_deref().map_or(false, contains_resume),
        Expr::StructLiteral { fields, .. } => fields.iter().any(|f| contains_resume(&f.value)),
        Expr::FieldAccess { object, .. } | Expr::TupleAccess { object, .. } => {
            contains_resume(object)
        }
        Expr::ArrayLiteral { elements, .. } | Expr::TupleLiteral { elements, .. } => {
            elements.iter().any(contains_resume)
        }
        Expr::Index { array, index, .. } => contains_resume(array) || contains_resume(index),
        Expr::ArrayLen { array, .. } => contains_resume(array),
        Expr::Abs { value, .. } => contains_resume(value),
        Expr::Clamp {
            value,
            min_val,
            max_val,
            ..
        } => contains_resume(value) || contains_resume(min_val) || contains_resume(max_val),
        Expr::StrIndex { string, index, .. } | Expr::CharAt { string, index, .. } => {
            contains_resume(string) || contains_resume(index)
        }
        Expr::Substring {
            string,
            start,
            length,
            ..
        } => contains_resume(string) || contains_resume(start) || contains_resume(length),
        Expr::StrContains {
            string, char_code, ..
        } => contains_resume(string) || contains_resume(char_code),
        Expr::SplitCount {
            string, separator, ..
        } => contains_resume(string) || contains_resume(separator),
        Expr::Trim { string, .. } => contains_resume(string),
        Expr::CharToString { expr, .. }
        | Expr::ToString { expr, .. }
        | Expr::Reference { expr, .. }
        | Expr::Dereference { expr, .. }
        | Expr::TypeCast { expr, .. } => contains_resume(expr),
        Expr::HeapAllocate { value, .. } => contains_resume(value),
        Expr::HeapFree { pointer, .. }
        | Expr::Retain { pointer, .. }
        | Expr::Release { pointer, .. } => contains_resume(pointer),
        Expr::UnsafeLoad { addr, .. } => contains_resume(addr),
        Expr::UnsafeStore { addr, value, .. } => contains_resume(addr) || contains_resume(value),
        Expr::Assignment { target, value, .. } => {
            contains_resume(target) || contains_resume(value)
        }
        Expr::EffectPerform { tag, payload, .. } => {
            contains_resume(tag) || contains_resume(payload)
        }
        Expr::EffectPerformNamed { args, .. } => args.iter().any(contains_resume),
        // 嵌套 handle：内层 handler 分支中的 resume 绑定到内层，只有 body/return_clause 属于外层
        Expr::EffectHandle { tag, body, .. } => contains_resume(tag) || contains_resume(body),
        Expr::EffectHandleStructured {
            body,
            return_clause,
            ..
        } => {
            contains_resume(body)
                || return_clause
                    .as_deref()
                    .map_or(false, |rc| contains_resume(&rc.body))
        }
    }
}

fn statement_contains_resume(stmt: &Statement) -> bool {
    match stmt {
        Statement::Let { value, .. } => contains_resume(value),
        Statement::Expression { expr, .. } => contains_resume(expr),
        Statement::Assignment { target, value, .. } => {
            contains_resume(target) || contains_resume(value)
        }
        Statement::FunctionDef { body, .. } => contains_resume(body),
        Statement::TypeDef { .. } | Statement::StructDef { .. } | Statement::EffectDef { .. } => {
            false
        }
    }
}

/// One-shot 线性检查：验证处理器分支在任意单条控制流路径上最多调用一次 `resume`，
/// 且不在循环内或闭包/嵌套函数内捕获调用 `resume`。
pub fn check_one_shot_linearity(expr: &Expr) -> Result<ResumeCount, EffectError> {
    match expr {
        Expr::EffectResume { value, span } => {
            let inner = check_one_shot_linearity(value)?;
            if inner.may_resume() {
                return Err(EffectError::MultiShotResume {
                    message: "`resume` 的参数表达式中不能嵌套调用 `resume`".to_string(),
                    span: *span,
                });
            }
            Ok(ResumeCount::ExactlyOne)
        }
        Expr::Number { .. }
        | Expr::Float { .. }
        | Expr::StringLiteral { .. }
        | Expr::Unit { .. }
        | Expr::Identifier { .. }
        | Expr::ModuleSymbolAccess { .. }
        | Expr::Boolean { .. }
        | Expr::Break { .. }
        | Expr::Continue { .. }
        | Expr::RuntimeGlobal { .. }
        | Expr::GcRegOp { .. } => Ok(ResumeCount::Zero),

        Expr::BinaryOp {
            left, right, span, ..
        }
        | Expr::Min { left, right, span }
        | Expr::Max { left, right, span } => {
            let l = check_one_shot_linearity(left)?;
            let r = check_one_shot_linearity(right)?;
            let combined = l.seq(r);
            if combined == ResumeCount::Multi {
                return Err(EffectError::MultiShotResume {
                    message: "同一表达式中多次调用了 `resume`".to_string(),
                    span: *span,
                });
            }
            Ok(combined)
        }

        Expr::UnaryOp { operand, .. } => check_one_shot_linearity(operand),

        Expr::Lambda { body, span, .. } => {
            if contains_resume(body) {
                return Err(EffectError::ResumeCapturedInClosure { span: *span });
            }
            Ok(ResumeCount::Zero)
        }

        Expr::FunctionCall {
            function,
            args,
            span,
        } => {
            let mut acc = check_one_shot_linearity(function)?;
            for arg in args {
                let arg_cnt = check_one_shot_linearity(arg)?;
                acc = acc.seq(arg_cnt);
                if acc == ResumeCount::Multi {
                    return Err(EffectError::MultiShotResume {
                        message: "函数调用参数中多次调用了 `resume`".to_string(),
                        span: *span,
                    });
                }
            }
            Ok(acc)
        }

        Expr::Statement { stmt, .. } => check_stmt_linearity(stmt),

        Expr::Block {
            statements,
            final_expr,
            ..
        } => {
            let mut acc = ResumeCount::Zero;
            for stmt in statements {
                let c = check_stmt_linearity(stmt)?;
                acc = acc.seq(c);
                if acc == ResumeCount::Multi {
                    return Err(EffectError::MultiShotResume {
                        message: "同一控制流路径上多次调用了 `resume`".to_string(),
                        span: stmt.span(),
                    });
                }
            }
            if let Some(fe) = final_expr {
                let c = check_one_shot_linearity(fe)?;
                acc = acc.seq(c);
                if acc == ResumeCount::Multi {
                    return Err(EffectError::MultiShotResume {
                        message: "同一控制流路径上多次调用了 `resume`".to_string(),
                        span: fe.span(),
                    });
                }
            }
            Ok(acc)
        }

        Expr::Constructor { args, span, .. }
        | Expr::QualifiedConstructor { args, span, .. }
        | Expr::EffectPerformNamed { args, span, .. }
        | Expr::ArrayLiteral {
            elements: args,
            span,
        }
        | Expr::TupleLiteral {
            elements: args,
            span,
        } => {
            let mut acc = ResumeCount::Zero;
            for arg in args {
                let c = check_one_shot_linearity(arg)?;
                acc = acc.seq(c);
                if acc == ResumeCount::Multi {
                    return Err(EffectError::MultiShotResume {
                        message: "同一表达式序列中多次调用了 `resume`".to_string(),
                        span: *span,
                    });
                }
            }
            Ok(acc)
        }

        Expr::If {
            condition,
            then_branch,
            else_branch,
            span,
        } => {
            let cond_c = check_one_shot_linearity(condition)?;
            let then_c = check_one_shot_linearity(then_branch)?;
            let else_c = if let Some(eb) = else_branch {
                check_one_shot_linearity(eb)?
            } else {
                ResumeCount::Zero
            };
            let branch_c = then_c.branch(else_c);
            let combined = cond_c.seq(branch_c);
            if combined == ResumeCount::Multi {
                return Err(EffectError::MultiShotResume {
                    message: "if 条件与分支中合计多次调用了 `resume`".to_string(),
                    span: *span,
                });
            }
            Ok(combined)
        }

        Expr::Match { expr, arms, span } => {
            let scr_c = check_one_shot_linearity(expr)?;
            let mut arms_c: Option<ResumeCount> = None;
            for arm in arms {
                let guard_c = if let Some(g) = &arm.guard {
                    check_one_shot_linearity(g)?
                } else {
                    ResumeCount::Zero
                };
                let body_c = check_one_shot_linearity(&arm.body)?;
                let arm_total = guard_c.seq(body_c);
                if arm_total == ResumeCount::Multi {
                    return Err(EffectError::MultiShotResume {
                        message: "match 分支守卫与分支体中多次调用了 `resume`".to_string(),
                        span: arm.span,
                    });
                }
                arms_c = Some(match arms_c {
                    None => arm_total,
                    Some(prev) => prev.branch(arm_total),
                });
            }
            let combined = scr_c.seq(arms_c.unwrap_or(ResumeCount::Zero));
            if combined == ResumeCount::Multi {
                return Err(EffectError::MultiShotResume {
                    message: "match 表达式中多次调用了 `resume`".to_string(),
                    span: *span,
                });
            }
            Ok(combined)
        }

        Expr::While {
            condition,
            body,
            span,
        } => {
            if contains_resume(condition) || contains_resume(body) {
                return Err(EffectError::MultiShotResume {
                    message: "不能在 while 循环中调用 `resume`（循环可能执行多次，违反 one-shot 约束）"
                        .to_string(),
                    span: *span,
                });
            }
            Ok(ResumeCount::Zero)
        }

        Expr::ForIn {
            start,
            end,
            body,
            span,
            ..
        } => {
            let s = check_one_shot_linearity(start)?;
            let e = check_one_shot_linearity(end)?;
            let range_c = s.seq(e);
            if range_c == ResumeCount::Multi {
                return Err(EffectError::MultiShotResume {
                    message: "for 范围表达式中多次调用了 `resume`".to_string(),
                    span: *span,
                });
            }
            if contains_resume(body) {
                return Err(EffectError::MultiShotResume {
                    message: "不能在 for 循环体中调用 `resume`（循环可能执行多次，违反 one-shot 约束）"
                        .to_string(),
                    span: *span,
                });
            }
            Ok(range_c)
        }

        Expr::ForArray {
            array, body, span, ..
        } => {
            let arr_c = check_one_shot_linearity(array)?;
            if contains_resume(body) {
                return Err(EffectError::MultiShotResume {
                    message: "不能在 for 循环体中调用 `resume`（循环可能执行多次，违反 one-shot 约束）"
                        .to_string(),
                    span: *span,
                });
            }
            Ok(arr_c)
        }

        Expr::Return { value, .. } => {
            if let Some(v) = value {
                check_one_shot_linearity(v)
            } else {
                Ok(ResumeCount::Zero)
            }
        }

        Expr::StructLiteral { fields, span, .. } => {
            let mut acc = ResumeCount::Zero;
            for f in fields {
                let c = check_one_shot_linearity(&f.value)?;
                acc = acc.seq(c);
                if acc == ResumeCount::Multi {
                    return Err(EffectError::MultiShotResume {
                        message: "结构体字面量字段中多次调用了 `resume`".to_string(),
                        span: *span,
                    });
                }
            }
            Ok(acc)
        }

        Expr::FieldAccess { object, .. } | Expr::TupleAccess { object, .. } => {
            check_one_shot_linearity(object)
        }
        Expr::Index { array, index, span } => {
            let a = check_one_shot_linearity(array)?;
            let i = check_one_shot_linearity(index)?;
            let c = a.seq(i);
            if c == ResumeCount::Multi {
                return Err(EffectError::MultiShotResume {
                    message: "下标访问表达式中多次调用了 `resume`".to_string(),
                    span: *span,
                });
            }
            Ok(c)
        }
        Expr::ArrayLen { array, .. } => check_one_shot_linearity(array),
        Expr::Abs { value, .. } | Expr::HeapAllocate { value, .. } => {
            check_one_shot_linearity(value)
        }
        Expr::Clamp {
            value,
            min_val,
            max_val,
            span,
        } => {
            let c = check_one_shot_linearity(value)?
                .seq(check_one_shot_linearity(min_val)?)
                .seq(check_one_shot_linearity(max_val)?);
            if c == ResumeCount::Multi {
                return Err(EffectError::MultiShotResume {
                    message: "clamp 参数中多次调用了 `resume`".to_string(),
                    span: *span,
                });
            }
            Ok(c)
        }
        Expr::StrIndex {
            string,
            index,
            span,
        }
        | Expr::CharAt {
            string,
            index,
            span,
        } => {
            let c = check_one_shot_linearity(string)?.seq(check_one_shot_linearity(index)?);
            if c == ResumeCount::Multi {
                return Err(EffectError::MultiShotResume {
                    message: "字符串操作参数中多次调用了 `resume`".to_string(),
                    span: *span,
                });
            }
            Ok(c)
        }
        Expr::Substring {
            string,
            start,
            length,
            span,
        } => {
            let c = check_one_shot_linearity(string)?
                .seq(check_one_shot_linearity(start)?)
                .seq(check_one_shot_linearity(length)?);
            if c == ResumeCount::Multi {
                return Err(EffectError::MultiShotResume {
                    message: "substring 参数中多次调用了 `resume`".to_string(),
                    span: *span,
                });
            }
            Ok(c)
        }
        Expr::StrContains {
            string,
            char_code,
            span,
        } => {
            let c = check_one_shot_linearity(string)?.seq(check_one_shot_linearity(char_code)?);
            if c == ResumeCount::Multi {
                return Err(EffectError::MultiShotResume {
                    message: "str_contains 参数中多次调用了 `resume`".to_string(),
                    span: *span,
                });
            }
            Ok(c)
        }
        Expr::SplitCount {
            string,
            separator,
            span,
        } => {
            let c = check_one_shot_linearity(string)?.seq(check_one_shot_linearity(separator)?);
            if c == ResumeCount::Multi {
                return Err(EffectError::MultiShotResume {
                    message: "split_count 参数中多次调用了 `resume`".to_string(),
                    span: *span,
                });
            }
            Ok(c)
        }
        Expr::Trim { string, .. } => check_one_shot_linearity(string),
        Expr::CharToString { expr, .. }
        | Expr::ToString { expr, .. }
        | Expr::Reference { expr, .. }
        | Expr::Dereference { expr, .. }
        | Expr::TypeCast { expr, .. } => check_one_shot_linearity(expr),
        Expr::HeapFree { pointer, .. }
        | Expr::Retain { pointer, .. }
        | Expr::Release { pointer, .. } => check_one_shot_linearity(pointer),
        Expr::UnsafeLoad { addr, .. } => check_one_shot_linearity(addr),
        Expr::UnsafeStore { addr, value, span, .. } => {
            let c = check_one_shot_linearity(addr)?.seq(check_one_shot_linearity(value)?);
            if c == ResumeCount::Multi {
                return Err(EffectError::MultiShotResume {
                    message: "unsafe_store 参数中多次调用了 `resume`".to_string(),
                    span: *span,
                });
            }
            Ok(c)
        }
        Expr::Assignment {
            target,
            value,
            span,
        } => {
            let c = check_one_shot_linearity(target)?.seq(check_one_shot_linearity(value)?);
            if c == ResumeCount::Multi {
                return Err(EffectError::MultiShotResume {
                    message: "赋值表达式中多次调用了 `resume`".to_string(),
                    span: *span,
                });
            }
            Ok(c)
        }
        Expr::EffectPerform { tag, payload, span } => {
            let c = check_one_shot_linearity(tag)?.seq(check_one_shot_linearity(payload)?);
            if c == ResumeCount::Multi {
                return Err(EffectError::MultiShotResume {
                    message: "perform 表达式中多次调用了 `resume`".to_string(),
                    span: *span,
                });
            }
            Ok(c)
        }
        // 嵌套 handle：只检查属于外层处理器的 body/tag/return_clause，不检查内层处理器分支
        Expr::EffectHandle {
            tag, body, span, ..
        } => {
            let c = check_one_shot_linearity(tag)?.seq(check_one_shot_linearity(body)?);
            if c == ResumeCount::Multi {
                return Err(EffectError::MultiShotResume {
                    message: "嵌套 handle 中多次调用了外层 `resume`".to_string(),
                    span: *span,
                });
            }
            Ok(c)
        }
        Expr::EffectHandleStructured {
            body,
            return_clause,
            span,
            ..
        } => {
            let body_c = check_one_shot_linearity(body)?;
            let ret_c = if let Some(rc) = return_clause {
                check_one_shot_linearity(&rc.body)?
            } else {
                ResumeCount::Zero
            };
            let c = body_c.seq(ret_c);
            if c == ResumeCount::Multi {
                return Err(EffectError::MultiShotResume {
                    message: "嵌套 handle 中多次调用了外层 `resume`".to_string(),
                    span: *span,
                });
            }
            Ok(c)
        }
    }
}

fn check_stmt_linearity(stmt: &Statement) -> Result<ResumeCount, EffectError> {
    match stmt {
        Statement::Let { value, .. } => check_one_shot_linearity(value),
        Statement::Expression { expr, .. } => check_one_shot_linearity(expr),
        Statement::Assignment {
            target,
            value,
            span,
        } => {
            let c = check_one_shot_linearity(target)?.seq(check_one_shot_linearity(value)?);
            if c == ResumeCount::Multi {
                return Err(EffectError::MultiShotResume {
                    message: "赋值语句中多次调用了 `resume`".to_string(),
                    span: *span,
                });
            }
            Ok(c)
        }
        Statement::FunctionDef { body, span, .. } => {
            if contains_resume(body) {
                return Err(EffectError::ResumeCapturedInClosure { span: *span });
            }
            Ok(ResumeCount::Zero)
        }
        Statement::TypeDef { .. } | Statement::StructDef { .. } | Statement::EffectDef { .. } => {
            Ok(ResumeCount::Zero)
        }
    }
}

/// 尾恢复（Tail-Resumptive）静态分类：
///
/// 当且仅当处理器分支的每条出口均以尾位置 `resume(expr)` 结束、
/// 且所有前序语句/条件/参数均不包含 `resume`（也不在闭包中捕获 `resume`）时返回 `true`。
pub fn is_tail_resumptive(expr: &Expr) -> bool {
    match expr {
        Expr::EffectResume { value, .. } => !contains_resume(value),
        Expr::Block {
            statements,
            final_expr,
            ..
        } => {
            if statements.iter().any(statement_contains_resume) {
                // 允许无 final_expr 时最后一条语句是 `resume(expr);` 的情况
                if final_expr.is_none() && !statements.is_empty() {
                    let (last, prefix) = statements.split_last().unwrap();
                    if prefix.iter().any(statement_contains_resume) {
                        return false;
                    }
                    return match last {
                        Statement::Expression { expr, .. } => is_tail_resumptive(expr),
                        _ => false,
                    };
                }
                return false;
            }
            match final_expr {
                Some(fe) => is_tail_resumptive(fe),
                None => false,
            }
        }
        Expr::If {
            condition,
            then_branch,
            else_branch,
            ..
        } => {
            if contains_resume(condition) {
                return false;
            }
            match else_branch {
                Some(eb) => is_tail_resumptive(then_branch) && is_tail_resumptive(eb),
                None => false,
            }
        }
        Expr::Match { expr, arms, .. } => {
            if contains_resume(expr) || arms.is_empty() {
                return false;
            }
            arms.iter().all(|arm| {
                !arm.guard.as_deref().map_or(false, contains_resume)
                    && is_tail_resumptive(&arm.body)
            })
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::BinaryOperator;

    fn sp(a: usize, b: usize) -> Span {
        Span::new(a, b)
    }

    #[test]
    fn test_effect_row_unification_open_and_closed() {
        let mut unifier = EffectRowUnifier::new();
        let e1 = unifier.fresh_row_var();
        let e2 = unifier.fresh_row_var();

        // <Ask | e1> ~ <Fail | e2> => both resolve to <Ask, Fail | e3>
        let r1 = EffectRow::from_effects([EffectId::new("Ask")], Some(e1));
        let r2 = EffectRow::from_effects([EffectId::new("Fail")], Some(e2));
        assert!(unifier.unify_rows(&r1, &r2).is_ok());

        let resolved1 = unifier.resolve(&r1);
        let resolved2 = unifier.resolve(&r2);
        assert_eq!(resolved1, resolved2);
        assert!(resolved1.effects.contains(&EffectId::new("Ask")));
        assert!(resolved1.effects.contains(&EffectId::new("Fail")));
        assert!(resolved1.tail.is_some());

        // Closed mismatch: <Ask> vs <Fail> fails
        let closed_ask = EffectRow::singleton(EffectId::new("Ask"));
        let closed_fail = EffectRow::singleton(EffectId::new("Fail"));
        assert!(matches!(
            unifier.unify_rows(&closed_ask, &closed_fail),
            Err(EffectError::RowMismatch { .. })
        ));
    }

    #[test]
    fn test_effect_row_elimination() {
        let mut unifier = EffectRowUnifier::new();
        let rv = unifier.fresh_row_var();
        let body_row = EffectRow::open(rv);
        assert!(unifier.require_effect(&body_row, EffectId::new("Ask")).is_ok());
        assert!(unifier.require_effect(&body_row, EffectId::new("Fail")).is_ok());

        let mut handled = BTreeSet::new();
        handled.insert(EffectId::new("Ask"));
        let remaining = unifier.eliminate_effects(&body_row, &handled);
        assert!(!remaining.effects.contains(&EffectId::new("Ask")));
        assert!(remaining.effects.contains(&EffectId::new("Fail")));
    }

    #[test]
    fn test_one_shot_linearity_accepts_single_and_branching_and_zero() {
        // 0-shot abort
        let zero = Expr::Number {
            value: 0,
            span: sp(0, 1),
        };
        assert_eq!(check_one_shot_linearity(&zero), Ok(ResumeCount::Zero));
        assert!(!is_tail_resumptive(&zero));

        // 1-shot tail-resumptive
        let tail = Expr::EffectResume {
            value: Box::new(Expr::Number {
                value: 42,
                span: sp(7, 9),
            }),
            span: sp(0, 10),
        };
        assert_eq!(check_one_shot_linearity(&tail), Ok(ResumeCount::ExactlyOne));
        assert!(is_tail_resumptive(&tail));

        // Branching 1-shot: if true { resume(1) } else { resume(2) }
        let branching = Expr::If {
            condition: Box::new(Expr::Boolean {
                value: true,
                span: sp(3, 7),
            }),
            then_branch: Box::new(Expr::EffectResume {
                value: Box::new(Expr::Number {
                    value: 1,
                    span: sp(17, 18),
                }),
                span: sp(10, 19),
            }),
            else_branch: Some(Box::new(Expr::EffectResume {
                value: Box::new(Expr::Number {
                    value: 2,
                    span: sp(34, 35),
                }),
                span: sp(27, 36),
            })),
            span: sp(0, 37),
        };
        assert_eq!(
            check_one_shot_linearity(&branching),
            Ok(ResumeCount::ExactlyOne)
        );
        assert!(is_tail_resumptive(&branching));
    }

    #[test]
    fn test_one_shot_linearity_rejects_multi_shot_and_loop_and_closure() {
        // let a = resume(1); let b = resume(2); a + b
        let multi = Expr::Block {
            statements: vec![
                Statement::Let {
                    name: "a".to_string(),
                    pattern: None,
                    type_annotation: None,
                    value: Expr::EffectResume {
                        value: Box::new(Expr::Number {
                            value: 1,
                            span: sp(15, 16),
                        }),
                        span: sp(8, 17),
                    },
                    span: sp(0, 18),
                },
                Statement::Let {
                    name: "b".to_string(),
                    pattern: None,
                    type_annotation: None,
                    value: Expr::EffectResume {
                        value: Box::new(Expr::Number {
                            value: 2,
                            span: sp(35, 36),
                        }),
                        span: sp(28, 37),
                    },
                    span: sp(20, 38),
                },
            ],
            final_expr: Some(Box::new(Expr::BinaryOp {
                left: Box::new(Expr::Identifier {
                    name: "a".to_string(),
                    span: sp(40, 41),
                }),
                op: BinaryOperator::Add,
                right: Box::new(Expr::Identifier {
                    name: "b".to_string(),
                    span: sp(44, 45),
                }),
                span: sp(40, 45),
            })),
            span: sp(0, 46),
        };
        assert!(matches!(
            check_one_shot_linearity(&multi),
            Err(EffectError::MultiShotResume { .. })
        ));

        // Non-tail resumptive: 1 + resume(2) is 1-shot valid, NOT tail-resumptive
        let non_tail = Expr::BinaryOp {
            left: Box::new(Expr::Number {
                value: 1,
                span: sp(0, 1),
            }),
            op: BinaryOperator::Add,
            right: Box::new(Expr::EffectResume {
                value: Box::new(Expr::Number {
                    value: 2,
                    span: sp(11, 12),
                }),
                span: sp(4, 13),
            }),
            span: sp(0, 13),
        };
        assert_eq!(
            check_one_shot_linearity(&non_tail),
            Ok(ResumeCount::ExactlyOne)
        );
        assert!(!is_tail_resumptive(&non_tail));

        // Closure capturing resume: |x| resume(x) -> rejected
        let closure_capture = Expr::Lambda {
            params: vec![crate::ast::Parameter::simple("x".to_string())],
            body: Box::new(Expr::EffectResume {
                value: Box::new(Expr::Identifier {
                    name: "x".to_string(),
                    span: sp(11, 12),
                }),
                span: sp(4, 13),
            }),
            return_type: None,
            inferred_type: None,
            span: sp(0, 14),
        };
        assert!(matches!(
            check_one_shot_linearity(&closure_capture),
            Err(EffectError::ResumeCapturedInClosure { .. })
        ));
    }
}
