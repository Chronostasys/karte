//! 基于 AST 的真实函数调用图（Call Graph）
//!
//! 为 LSP Call Hierarchy（`prepare_call_hierarchy` / `incoming_calls` / `outgoing_calls`）
//! 提供精确的 `caller -> callee` 调用边与调用点源码范围（`from_ranges`）。

use karte_diagnostics::Span;
use karte_hir::{Expr, Statement};
use std::collections::HashMap;

/// 单条函数调用边
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallEdge {
    /// 调用方函数名
    pub caller_name: String,
    /// 调用方函数声明 span
    pub caller_span: Span,
    /// 被调用方函数名（局部名或模块限定末尾名）
    pub callee_name: String,
    /// 被调用方可选模块前缀（如 `utils.sub::multiply` 中的 `Some("utils.sub")`）
    pub callee_module: Option<String>,
    /// 调用点被调标识符的精确 span（用于 `from_ranges`）
    pub call_site_span: Span,
}

/// 单个文档的完整函数调用图
#[derive(Debug, Clone, Default)]
pub struct CallGraph {
    pub edges: Vec<CallEdge>,
}

impl CallGraph {
    /// 遍历 AST 构建调用图
    pub fn build(root: &Expr) -> Self {
        let mut graph = Self::default();
        let mut caller_stack: Vec<(String, Span)> = Vec::new();
        graph.walk_expr(root, &mut caller_stack);
        graph
    }

    /// 查询所有调用了 `callee_name` 的调用方，按 `(caller_name, caller_span)` 分组返回调用点 span 列表
    pub fn incoming_for(&self, callee_name: &str) -> Vec<(String, Span, Vec<Span>)> {
        let mut grouped: HashMap<(String, usize, usize), (String, Span, Vec<Span>)> =
            HashMap::new();
        for edge in &self.edges {
            if edge.callee_name == callee_name {
                let key = (
                    edge.caller_name.clone(),
                    edge.caller_span.start,
                    edge.caller_span.end,
                );
                grouped
                    .entry(key)
                    .or_insert_with(|| (edge.caller_name.clone(), edge.caller_span, Vec::new()))
                    .2
                    .push(edge.call_site_span);
            }
        }
        let mut result: Vec<(String, Span, Vec<Span>)> = grouped.into_values().collect();
        result.sort_by_key(|(_, span, _)| span.start);
        for (_, _, spans) in &mut result {
            spans.sort_by_key(|s| s.start);
        }
        result
    }

    /// 查询由 `caller_name` 发起的所有直接调用，按 `(callee_name, callee_module)` 分组返回调用点 span 列表
    pub fn outgoing_for(&self, caller_name: &str) -> Vec<(String, Option<String>, Vec<Span>)> {
        let mut grouped: HashMap<(String, Option<String>), Vec<Span>> = HashMap::new();
        for edge in &self.edges {
            if edge.caller_name == caller_name {
                grouped
                    .entry((edge.callee_name.clone(), edge.callee_module.clone()))
                    .or_default()
                    .push(edge.call_site_span);
            }
        }
        let mut result: Vec<(String, Option<String>, Vec<Span>)> = grouped
            .into_iter()
            .map(|((callee, module), mut spans)| {
                spans.sort_by_key(|s| s.start);
                (callee, module, spans)
            })
            .collect();
        result.sort_by_key(|(_, _, spans)| spans.first().map(|s| s.start).unwrap_or(0));
        result
    }

    fn walk_stmt(&mut self, stmt: &Statement, caller_stack: &mut Vec<(String, Span)>) {
        match stmt {
            Statement::FunctionDef {
                name, span, body, ..
            } => {
                caller_stack.push((name.clone(), *span));
                self.walk_expr(body, caller_stack);
                caller_stack.pop();
            }
            Statement::Let { value, .. } => {
                self.walk_expr(value, caller_stack);
            }
            Statement::Expression { expr, .. } => {
                self.walk_expr(expr, caller_stack);
            }
            Statement::Assignment { target, value, .. } => {
                self.walk_expr(target, caller_stack);
                self.walk_expr(value, caller_stack);
            }
            Statement::TypeDef { .. }
            | Statement::StructDef { .. }
            | Statement::EffectDef { .. } => {}
        }
    }

    fn walk_expr(&mut self, expr: &Expr, caller_stack: &mut Vec<(String, Span)>) {
        match expr {
            Expr::FunctionCall { function, args, .. } => {
                if let Some((caller_name, caller_span)) = caller_stack.last() {
                    let callee_info: Option<(String, Option<String>, Span)> = match function.as_ref()
                    {
                        Expr::Identifier { name, span } => Some((name.clone(), None, *span)),
                        Expr::ModuleSymbolAccess {
                            module_path,
                            symbol,
                            span,
                        } => Some((symbol.clone(), Some(module_path.join(".")), *span)),
                        Expr::FieldAccess { field, span, .. } => Some((field.clone(), None, *span)),
                        _ => None,
                    };
                    if let Some((callee_name, callee_module, call_site_span)) = callee_info {
                        self.edges.push(CallEdge {
                            caller_name: caller_name.clone(),
                            caller_span: *caller_span,
                            callee_name,
                            callee_module,
                            call_site_span,
                        });
                    }
                }
                self.walk_expr(function, caller_stack);
                for arg in args {
                    self.walk_expr(arg, caller_stack);
                }
            }
            Expr::Block {
                statements,
                final_expr,
                ..
            } => {
                for stmt in statements {
                    self.walk_stmt(stmt, caller_stack);
                }
                if let Some(fe) = final_expr {
                    self.walk_expr(fe, caller_stack);
                }
            }
            Expr::Statement { stmt, .. } => {
                self.walk_stmt(stmt, caller_stack);
            }
            Expr::BinaryOp { left, right, .. }
            | Expr::Min { left, right, .. }
            | Expr::Max { left, right, .. } => {
                self.walk_expr(left, caller_stack);
                self.walk_expr(right, caller_stack);
            }
            Expr::UnaryOp { operand, .. } => {
                self.walk_expr(operand, caller_stack);
            }
            Expr::Lambda { body, .. } => {
                self.walk_expr(body, caller_stack);
            }
            Expr::If {
                condition,
                then_branch,
                else_branch,
                ..
            } => {
                self.walk_expr(condition, caller_stack);
                self.walk_expr(then_branch, caller_stack);
                if let Some(eb) = else_branch {
                    self.walk_expr(eb, caller_stack);
                }
            }
            Expr::While {
                condition, body, ..
            } => {
                self.walk_expr(condition, caller_stack);
                self.walk_expr(body, caller_stack);
            }
            Expr::ForIn {
                start, end, body, ..
            } => {
                self.walk_expr(start, caller_stack);
                self.walk_expr(end, caller_stack);
                self.walk_expr(body, caller_stack);
            }
            Expr::ForArray { array, body, .. } => {
                self.walk_expr(array, caller_stack);
                self.walk_expr(body, caller_stack);
            }
            Expr::Match { expr, arms, .. } => {
                self.walk_expr(expr, caller_stack);
                for arm in arms {
                    if let Some(g) = &arm.guard {
                        self.walk_expr(g, caller_stack);
                    }
                    self.walk_expr(&arm.body, caller_stack);
                }
            }
            Expr::StructLiteral { fields, .. } => {
                for f in fields {
                    self.walk_expr(&f.value, caller_stack);
                }
            }
            Expr::FieldAccess { object, .. } | Expr::TupleAccess { object, .. } => {
                self.walk_expr(object, caller_stack);
            }
            Expr::ArrayLiteral { elements, .. } | Expr::TupleLiteral { elements, .. } => {
                for elem in elements {
                    self.walk_expr(elem, caller_stack);
                }
            }
            Expr::Index { array, index, .. } => {
                self.walk_expr(array, caller_stack);
                self.walk_expr(index, caller_stack);
            }
            Expr::Constructor { args, .. }
            | Expr::QualifiedConstructor { args, .. }
            | Expr::EffectPerformNamed { args, .. } => {
                for arg in args {
                    self.walk_expr(arg, caller_stack);
                }
            }
            Expr::EffectHandleStructured {
                body,
                arms,
                return_clause,
                ..
            } => {
                self.walk_expr(body, caller_stack);
                for arm in arms {
                    self.walk_expr(&arm.body, caller_stack);
                }
                if let Some(rc) = return_clause {
                    self.walk_expr(&rc.body, caller_stack);
                }
            }
            Expr::EffectResume { value, .. } => {
                self.walk_expr(value, caller_stack);
            }
            Expr::EffectPerform { tag, payload, .. } => {
                self.walk_expr(tag, caller_stack);
                self.walk_expr(payload, caller_stack);
            }
            Expr::EffectHandle {
                tag, handler, body, ..
            } => {
                self.walk_expr(tag, caller_stack);
                self.walk_expr(handler, caller_stack);
                self.walk_expr(body, caller_stack);
            }
            Expr::Reference { expr: inner, .. }
            | Expr::Dereference { expr: inner, .. }
            | Expr::TypeCast { expr: inner, .. }
            | Expr::CharToString { expr: inner, .. }
            | Expr::ToString { expr: inner, .. }
            | Expr::HeapAllocate { value: inner, .. } => {
                self.walk_expr(inner, caller_stack);
            }
            Expr::Abs { value, .. } => {
                self.walk_expr(value, caller_stack);
            }
            Expr::Clamp {
                value,
                min_val,
                max_val,
                ..
            } => {
                self.walk_expr(value, caller_stack);
                self.walk_expr(min_val, caller_stack);
                self.walk_expr(max_val, caller_stack);
            }
            Expr::ArrayLen { array, .. } => {
                self.walk_expr(array, caller_stack);
            }
            Expr::Trim { string, .. } => {
                self.walk_expr(string, caller_stack);
            }
            Expr::StrIndex { string, index, .. } | Expr::CharAt { string, index, .. } => {
                self.walk_expr(string, caller_stack);
                self.walk_expr(index, caller_stack);
            }
            Expr::Substring {
                string,
                start,
                length,
                ..
            } => {
                self.walk_expr(string, caller_stack);
                self.walk_expr(start, caller_stack);
                self.walk_expr(length, caller_stack);
            }
            Expr::StrContains {
                string, char_code, ..
            } => {
                self.walk_expr(string, caller_stack);
                self.walk_expr(char_code, caller_stack);
            }
            Expr::SplitCount {
                string, separator, ..
            } => {
                self.walk_expr(string, caller_stack);
                self.walk_expr(separator, caller_stack);
            }
            Expr::Assignment { target, value, .. } => {
                self.walk_expr(target, caller_stack);
                self.walk_expr(value, caller_stack);
            }
            Expr::Return { value, .. } => {
                if let Some(v) = value {
                    self.walk_expr(v, caller_stack);
                }
            }
            Expr::HeapFree { pointer, .. }
            | Expr::Retain { pointer, .. }
            | Expr::Release { pointer, .. } => {
                self.walk_expr(pointer, caller_stack);
            }
            Expr::UnsafeLoad { addr, .. } => {
                self.walk_expr(addr, caller_stack);
            }
            Expr::UnsafeStore { addr, value, .. } => {
                self.walk_expr(addr, caller_stack);
                self.walk_expr(value, caller_stack);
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
            | Expr::GcRegOp { .. } => {}
        }
    }
}
