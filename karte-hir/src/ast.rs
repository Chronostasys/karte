use karte_common::memory::OwnershipKind;
use karte_diagnostics::Span;
use std::collections::HashMap;
use std::fmt;

use crate::effects::EffectRow;
use crate::types::Type;

/// 稳定的 AST 表达式节点 ID（替代裸指针 `*const Expr` 作为类型表与分析表键）
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ExprId(pub u32);

/// 节点 ID 别名
pub type NodeId = ExprId;

/// 确定性 `ExprId` 分配器
#[derive(Debug, Clone, Default)]
pub struct ExprIdAllocator {
    next: u32,
}

impl ExprIdAllocator {
    pub fn new() -> Self {
        Self { next: 0 }
    }

    pub fn alloc(&mut self) -> ExprId {
        let id = ExprId(self.next);
        self.next += 1;
        id
    }

    pub fn count(&self) -> usize {
        self.next as usize
    }
}

/// 确定性 AST 表达式 ID 索引表：按前序遍历为整棵 AST 的每个 `Expr` 分配稳定 `ExprId`
#[derive(Debug, Clone, Default)]
pub struct ExprIdIndex {
    allocator: ExprIdAllocator,
    ptr_to_id: HashMap<usize, ExprId>,
    id_to_span: HashMap<ExprId, Span>,
}

impl ExprIdIndex {
    pub fn new() -> Self {
        Self::default()
    }

    /// 对根表达式执行确定性前序遍历，建立完整 `ExprId` 索引
    pub fn build(root: &Expr) -> Self {
        let mut index = Self::new();
        index.index_expr(root);
        index
    }

    /// 查询表达式对应的 `ExprId`
    pub fn id_of(&self, expr: &Expr) -> Option<ExprId> {
        self.ptr_to_id.get(&(expr as *const Expr as usize)).copied()
    }

    /// 查询或分配表达式的 `ExprId`（用于独立 `infer_expr` 调用）
    pub fn get_or_alloc(&mut self, expr: &Expr) -> ExprId {
        let ptr = expr as *const Expr as usize;
        if let Some(&id) = self.ptr_to_id.get(&ptr) {
            id
        } else {
            let id = self.allocator.alloc();
            self.ptr_to_id.insert(ptr, id);
            self.id_to_span.insert(id, expr.span());
            id
        }
    }

    /// 获取指定 `ExprId` 对应的源码 `Span`
    pub fn span_of(&self, id: ExprId) -> Option<Span> {
        self.id_to_span.get(&id).copied()
    }

    /// 已索引表达式总数
    pub fn len(&self) -> usize {
        self.allocator.count()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 按确定性前序递归索引表达式节点
    pub fn index_expr(&mut self, expr: &Expr) -> ExprId {
        let id = self.get_or_alloc(expr);
        match expr {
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
            Expr::BinaryOp { left, right, .. }
            | Expr::Min { left, right, .. }
            | Expr::Max { left, right, .. } => {
                self.index_expr(left);
                self.index_expr(right);
            }
            Expr::UnaryOp { operand, .. } => {
                self.index_expr(operand);
            }
            Expr::Lambda { body, .. } => {
                self.index_expr(body);
            }
            Expr::FunctionCall { function, args, .. } => {
                self.index_expr(function);
                for arg in args {
                    self.index_expr(arg);
                }
            }
            Expr::Statement { stmt, .. } => {
                self.index_statement(stmt);
            }
            Expr::Block {
                statements,
                final_expr,
                ..
            } => {
                for stmt in statements {
                    self.index_statement(stmt);
                }
                if let Some(fe) = final_expr {
                    self.index_expr(fe);
                }
            }
            Expr::Constructor { args, .. }
            | Expr::QualifiedConstructor { args, .. }
            | Expr::EffectPerformNamed { args, .. } => {
                for arg in args {
                    self.index_expr(arg);
                }
            }
            Expr::Match { expr, arms, .. } => {
                self.index_expr(expr);
                for arm in arms {
                    if let Some(g) = &arm.guard {
                        self.index_expr(g);
                    }
                    self.index_expr(&arm.body);
                }
            }
            Expr::If {
                condition,
                then_branch,
                else_branch,
                ..
            } => {
                self.index_expr(condition);
                self.index_expr(then_branch);
                if let Some(eb) = else_branch {
                    self.index_expr(eb);
                }
            }
            Expr::While {
                condition, body, ..
            } => {
                self.index_expr(condition);
                self.index_expr(body);
            }
            Expr::ForIn {
                start, end, body, ..
            } => {
                self.index_expr(start);
                self.index_expr(end);
                self.index_expr(body);
            }
            Expr::ForArray { array, body, .. } => {
                self.index_expr(array);
                self.index_expr(body);
            }
            Expr::Return { value, .. } => {
                if let Some(v) = value {
                    self.index_expr(v);
                }
            }
            Expr::StructLiteral { fields, .. } => {
                for f in fields {
                    self.index_expr(&f.value);
                }
            }
            Expr::FieldAccess { object, .. } | Expr::TupleAccess { object, .. } => {
                self.index_expr(object);
            }
            Expr::ArrayLiteral { elements, .. } | Expr::TupleLiteral { elements, .. } => {
                for elem in elements {
                    self.index_expr(elem);
                }
            }
            Expr::Index { array, index, .. } => {
                self.index_expr(array);
                self.index_expr(index);
            }
            Expr::ArrayLen { array, .. } => {
                self.index_expr(array);
            }
            Expr::Abs { value, .. } | Expr::HeapAllocate { value, .. } => {
                self.index_expr(value);
            }
            Expr::Clamp {
                value,
                min_val,
                max_val,
                ..
            } => {
                self.index_expr(value);
                self.index_expr(min_val);
                self.index_expr(max_val);
            }
            Expr::StrIndex { string, index, .. } | Expr::CharAt { string, index, .. } => {
                self.index_expr(string);
                self.index_expr(index);
            }
            Expr::Substring {
                string,
                start,
                length,
                ..
            } => {
                self.index_expr(string);
                self.index_expr(start);
                self.index_expr(length);
            }
            Expr::StrContains {
                string, char_code, ..
            } => {
                self.index_expr(string);
                self.index_expr(char_code);
            }
            Expr::SplitCount {
                string, separator, ..
            } => {
                self.index_expr(string);
                self.index_expr(separator);
            }
            Expr::Trim { string, .. } => {
                self.index_expr(string);
            }
            Expr::CharToString { expr, .. }
            | Expr::ToString { expr, .. }
            | Expr::Reference { expr, .. }
            | Expr::Dereference { expr, .. }
            | Expr::TypeCast { expr, .. } => {
                self.index_expr(expr);
            }
            Expr::HeapFree { pointer, .. }
            | Expr::Retain { pointer, .. }
            | Expr::Release { pointer, .. } => {
                self.index_expr(pointer);
            }
            Expr::UnsafeLoad { addr, .. } => {
                self.index_expr(addr);
            }
            Expr::UnsafeStore { addr, value, .. } => {
                self.index_expr(addr);
                self.index_expr(value);
            }
            Expr::Assignment { target, value, .. } => {
                self.index_expr(target);
                self.index_expr(value);
            }
            Expr::EffectPerform { tag, payload, .. } => {
                self.index_expr(tag);
                self.index_expr(payload);
            }
            Expr::EffectResume { value, .. } => {
                self.index_expr(value);
            }
            Expr::EffectHandle {
                tag, handler, body, ..
            } => {
                self.index_expr(tag);
                self.index_expr(handler);
                self.index_expr(body);
            }
            Expr::EffectHandleStructured {
                body,
                arms,
                return_clause,
                ..
            } => {
                self.index_expr(body);
                for arm in arms {
                    self.index_expr(&arm.body);
                }
                if let Some(rc) = return_clause {
                    self.index_expr(&rc.body);
                }
            }
        }
        id
    }

    fn index_statement(&mut self, stmt: &Statement) {
        match stmt {
            Statement::Let { value, .. } => {
                self.index_expr(value);
            }
            Statement::Expression { expr, .. } => {
                self.index_expr(expr);
            }
            Statement::Assignment { target, value, .. } => {
                self.index_expr(target);
                self.index_expr(value);
            }
            Statement::FunctionDef { body, .. } => {
                self.index_expr(body);
            }
            Statement::TypeDef { .. }
            | Statement::StructDef { .. }
            | Statement::EffectDef { .. } => {}
        }
    }
}

/// 格式化模式用于显示
fn format_pattern(pattern: &Pattern) -> String {
    match pattern {
        Pattern::Wildcard { .. } => "_".to_string(),
        Pattern::Variable { name, .. } => name.clone(),
        Pattern::Constructor { name, args, .. } => {
            if !args.is_empty() {
                let args_str = args.iter().map(|a| format_pattern(a)).collect::<Vec<_>>().join(", ");
                format!("{}({})", name, args_str)
            } else {
                name.clone()
            }
        }
        Pattern::QualifiedConstructor {
            type_name,
            constructor_name,
            args,
            ..
        } => {
            if !args.is_empty() {
                let args_str = args.iter().map(|a| format_pattern(a)).collect::<Vec<_>>().join(", ");
                format!(
                    "{}::{}({})",
                    type_name,
                    constructor_name,
                    args_str
                )
            } else {
                format!("{}::{}", type_name, constructor_name)
            }
        }
        Pattern::Number { value, .. } => value.to_string(),
        Pattern::Boolean { value, .. } => value.to_string(),
        Pattern::String { value, .. } => format!("{:?}", value),
        Pattern::Float { value, .. } => value.to_string(),
        Pattern::Range {
            start,
            end,
            inclusive,
            ..
        } => {
            if *inclusive {
                format!("{}..={}", start, end)
            } else {
                format!("{}..{}", start, end)
            }
        }
        Pattern::Tuple { elements, .. } => {
            let elems = elements
                .iter()
                .map(format_pattern)
                .collect::<Vec<_>>()
                .join(", ");
            format!("({})", elems)
        }
        Pattern::Binding { name, pattern, .. } => {
            format!("{} @ {}", name, format_pattern(pattern))
        }
        Pattern::Struct {
            name,
            fields,
            rest,
            ..
        } => {
            let mut parts: Vec<String> = fields
                .iter()
                .map(|f| {
                    let pat_str = format_pattern(&f.pattern);
                    if f.field == pat_str {
                        f.field.clone()
                    } else {
                        format!("{}: {}", f.field, pat_str)
                    }
                })
                .collect();
            if *rest {
                parts.push("..".to_string());
            }
            format!("{} {{ {} }}", name, parts.join(", "))
        }
    }
}

/// 抽象语法树节点
#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    // 基础值
    Number {
        value: i64,
        span: Span,
    },
    /// 浮点数字面量（真实 f64，不再编码为 Expr::Number）
    Float {
        value: f64,
        span: Span,
    },
    /// 字符串字面量
    StringLiteral {
        value: String,
        span: Span,
    },
    Unit {
        span: Span,
    },
    Identifier {
        name: String,
        span: Span,
    },
    /// 模块符号访问（module::symbol）
    ModuleSymbolAccess {
        module_path: Vec<String>,
        symbol: String,
        span: Span,
    },

    // 二元和一元操作
    BinaryOp {
        left: Box<Expr>,
        op: BinaryOperator,
        right: Box<Expr>,
        span: Span,
    },
    UnaryOp {
        op: UnaryOperator,
        operand: Box<Expr>,
        span: Span,
    },

    // 函数相关
    Lambda {
        params: Vec<Parameter>,
        body: Box<Expr>,
        return_type: Option<Type>,
        inferred_type: Option<Type>,
        span: Span,
    },
    FunctionCall {
        function: Box<Expr>,
        args: Vec<Expr>,
        span: Span,
    },

    // 语句作为表达式
    Statement {
        stmt: Box<Statement>,
        span: Span,
    },

    // 块表达式（语句序列）
    Block {
        statements: Vec<Statement>,
        final_expr: Option<Box<Expr>>, // 最后的表达式作为返回值
        span: Span,
    },

    // 加法类型相关
    /// 构造器调用 (例如: Some(42), None, Left(value))
    Constructor {
        name: String,
        args: Vec<Expr>,
        span: Span,
    },

    /// 限定构造器调用 (例如: Color::Red, Option::Some(42))
    QualifiedConstructor {
        type_name: String,
        constructor_name: String,
        args: Vec<Expr>,
        span: Span,
    },

    /// 模式匹配表达式
    Match {
        expr: Box<Expr>,
        arms: Vec<MatchArm>,
        span: Span,
    },

    /// 布尔字面量 (语法糖，实际对应True/False构造器)
    Boolean {
        value: bool,
        span: Span,
    },

    /// If表达式 - 条件表达式
    If {
        condition: Box<Expr>,
        then_branch: Box<Expr>,
        else_branch: Option<Box<Expr>>,
        span: Span,
    },

    /// While表达式 - 循环表达式
    While {
        condition: Box<Expr>,
        body: Box<Expr>,
        span: Span,
    },

    /// ForIn表达式 - 范围循环 for ident in start..end { body } 或 for ident in start..=end { body }
    ForIn {
        var: String,
        start: Box<Expr>,
        end: Box<Expr>,
        body: Box<Expr>,
        inclusive: bool, // true 表示 ..= (inclusive), false 表示 .. (exclusive)
        span: Span,
    },

    /// ForArray表达式 - 数组遍历 for ident in array_expr { body }
    ForArray {
        var: String,
        array: Box<Expr>,
        body: Box<Expr>,
        span: Span,
    },

    /// Break表达式 - 跳出当前循环
    Break {
        span: Span,
    },

    /// Continue表达式 - 跳到当前循环的条件检查
    Continue {
        span: Span,
    },

    /// Return表达式 - 从当前函数返回
    Return {
        value: Option<Box<Expr>>,
        span: Span,
    },

    /// 结构体字面量 - 创建结构体实例
    StructLiteral {
        name: String,
        fields: Vec<FieldInit>,
        span: Span,
    },

    /// 字段访问 - 访问结构体的字段
    FieldAccess {
        object: Box<Expr>,
        field: String,
        span: Span,
    },
    /// 数组字面量
    ArrayLiteral {
        elements: Vec<Expr>,
        span: Span,
    },
    /// 下标访问
    Index {
        array: Box<Expr>,
        index: Box<Expr>,
        span: Span,
    },
    /// 数组长度
    ArrayLen {
        array: Box<Expr>,
        span: Span,
    },
    /// 绝对值 abs(x)
    Abs {
        value: Box<Expr>,
        span: Span,
    },
    /// 最小值 min(a, b)
    Min {
        left: Box<Expr>,
        right: Box<Expr>,
        span: Span,
    },
    /// 最大值 max(a, b)
    Max {
        left: Box<Expr>,
        right: Box<Expr>,
        span: Span,
    },
    /// 限制值范围 clamp(value, min_val, max_val)
    Clamp {
        value: Box<Expr>,
        min_val: Box<Expr>,
        max_val: Box<Expr>,
        span: Span,
    },
    /// 字符串索引 str_index(s, i) — 返回第 i 个字节的 ASCII 值
    StrIndex {
        string: Box<Expr>,
        index: Box<Expr>,
        span: Span,
    },
    /// 字符取值 char_at(s, i) — 返回第 i 个字节位置的单字节字符串
    CharAt {
        string: Box<Expr>,
        index: Box<Expr>,
        span: Span,
    },
    /// 子字符串截取 substring(s, start, len)
    Substring {
        string: Box<Expr>,
        start: Box<Expr>,
        length: Box<Expr>,
        span: Span,
    },
    /// 字符串包含检测 str_contains(s, ch) — ch 为 ASCII 字节值，返回 0 或 1
    StrContains {
        string: Box<Expr>,
        char_code: Box<Expr>,
        span: Span,
    },
    /// 字符串分割计数 split_count(s, sep) — 返回按分隔符分割后的字段数量
    SplitCount {
        string: Box<Expr>,
        separator: Box<Expr>,
        span: Span,
    },
    /// 去除字符串首尾空格 trim(s)
    Trim {
        string: Box<Expr>,
        span: Span,
    },
    /// ASCII 码转字符串 char_to_string(expr) — 将 number(ASCII码) 转换为单字符字符串
    CharToString {
        expr: Box<Expr>,
        span: Span,
    },
    /// 数字转字符串 to_string(expr) — 将 number 转换为字符串
    ToString {
        expr: Box<Expr>,
        span: Span,
    },
    /// 元组字面量
    TupleLiteral {
        elements: Vec<Expr>,
        span: Span,
    },
    /// 元组字段访问 (t.0, t.1)
    TupleAccess {
        object: Box<Expr>,
        index: usize,
        span: Span,
    },

    /// 引用表达式 - 创建对表达式的不可变引用
    Reference {
        expr: Box<Expr>,
        span: Span,
    },

    /// 解引用表达式 - 显式解引用操作
    Dereference {
        expr: Box<Expr>,
        span: Span,
    },

    /// 堆分配表达式 - 将值移动到堆上，返回指针
    HeapAllocate {
        value: Box<Expr>,
        ownership: OwnershipKind,
        span: Span,
    },

    /// 显式释放表达式 - 对堆指针执行释放操作
    HeapFree {
        pointer: Box<Expr>,
        span: Span,
    },
    /// 引用计数保留表达式 - 保留对表达式的引用
    Retain {
        pointer: Box<Expr>,
        span: Span,
    },
    /// 引用计数释放表达式 - 释放对表达式的引用
    Release {
        pointer: Box<Expr>,
        span: Span,
    },

    /// unsafe 内存读取 - 从任意地址读取指定字节数的值
    UnsafeLoad {
        addr: Box<Expr>,
        byte_size: u8, // 1, 4, or 8
        span: Span,
    },
    /// unsafe 内存写入 - 向任意地址写入指定字节数的值
    UnsafeStore {
        addr: Box<Expr>,
        value: Box<Expr>,
        byte_size: u8, // 1, 4, or 8
        span: Span,
    },

    /// runtime 内建函数 - 读取 runtime 全局变量
    RuntimeGlobal {
        name: String, // "heap_start", "heap_limit", "vstack_bottom" 等
        span: Span,
    },

    /// GC 寄存器保存/恢复内建函数
    GcRegOp {
        is_push: bool, // true = gc_push_regs, false = gc_pop_regs
        span: Span,
    },

    /// 赋值表达式 - 为变量或字段赋值
    Assignment {
        target: Box<Expr>,
        value: Box<Expr>,
        span: Span,
    },

    // ===== 代数效应 =====
    /// perform 表达式（遗留整数标签语法）：触发某个效应，传入载荷
    EffectPerform {
        tag: Box<Expr>,
        payload: Box<Expr>,
        span: Span,
    },

    /// 具名效应操作调用：`perform Ask.get_config()` / `perform Fail.raise("err")`
    EffectPerformNamed {
        effect_name: String,
        op_name: String,
        args: Vec<Expr>,
        span: Span,
    },

    /// resume 表达式：在处理器中恢复到触发点
    EffectResume {
        value: Box<Expr>,
        span: Span,
    },

    /// handle 表达式（遗留语法）：`handle tag(param) { handler } in body`
    EffectHandle {
        tag: Box<Expr>,
        param: String,
        handler: Box<Expr>,
        body: Box<Expr>,
        span: Span,
    },

    /// 结构化 handle 表达式：`handle body_expr { Ask.get_config() => resume("val"), return(v) => v }`
    EffectHandleStructured {
        body: Box<Expr>,
        arms: Vec<EffectHandlerArm>,
        return_clause: Option<Box<EffectReturnClause>>,
        span: Span,
    },

    // ===== 类型转换 (as 表达式) =====
    /// 显式类型转换: expr as TargetType
    TypeCast {
        expr: Box<Expr>,
        target_type: Type,
        span: Span,
    },
}

/// 语句类型
#[derive(Debug, Clone, PartialEq)]
pub enum Statement {
    // let语句
    Let {
        name: String,
        pattern: Option<Box<Pattern>>,
        type_annotation: Option<Type>,
        value: Expr,
        span: Span,
    },
    // 表达式语句（丢弃返回值）
    Expression {
        expr: Expr,
        span: Span,
    },
    // 类型定义语句 (enum定义)
    TypeDef {
        name: String,
        variants: Vec<TypeVariant>,
        is_pub: bool,
        span: Span,
        /// 泛型类型参数名称列表，如 enum Option<T> { ... } 中为 vec!["T"]
        type_params: Vec<String>,
    },

    // 结构体定义语句
    StructDef {
        name: String,
        fields: Vec<FieldDef>,
        is_pub: bool,
        span: Span,
        /// 泛型类型参数名称列表，如 struct Pair<T> { ... } 中为 vec!["T"]
        type_params: Vec<String>,
    },

    // 赋值语句
    Assignment {
        target: Expr,
        value: Expr,
        span: Span,
    },

    // 函数定义语句
    FunctionDef {
        name: String,
        /// 显式泛型类型参数名称列表，如 `fn id<T>(x: T) -> T` 中为 `vec!["T"]`
        type_params: Vec<String>,
        params: Vec<Parameter>,
        return_type: Option<Type>,
        /// 可选效应行标注，如 `with Ask, Fail` 或 `with e`
        effects: Option<EffectRow>,
        /// 是否为 GPU `kernel fn`（必须保持纯效应行 `<>`）
        is_kernel: bool,
        body: Expr,
        is_pub: bool,
        span: Span,
    },

    /// 效应声明语句：`effect Ask { fn get_config() -> string }`
    EffectDef {
        name: String,
        operations: Vec<EffectOperationDef>,
        is_pub: bool,
        span: Span,
    },
}

/// 效应声明中的单个操作签名：`fn op_name(p1: T1, ...) -> Ret`
#[derive(Debug, Clone, PartialEq)]
pub struct EffectOperationDef {
    pub name: String,
    pub params: Vec<Parameter>,
    pub return_type: Type,
    pub span: Span,
}

/// 结构化 `handle` 中的操作分支：`Eff.op(p1, p2) => body`
#[derive(Debug, Clone, PartialEq)]
pub struct EffectHandlerArm {
    pub effect_name: String,
    pub op_name: String,
    pub params: Vec<String>,
    pub body: Expr,
    pub span: Span,
}

/// 结构化 `handle` 中的可选返回子句：`return(v) => body`
#[derive(Debug, Clone, PartialEq)]
pub struct EffectReturnClause {
    pub param: String,
    pub body: Expr,
    pub span: Span,
}

/// 模式匹配的分支
#[derive(Debug, Clone, PartialEq)]
pub struct MatchArm {
    pub pattern: Pattern,
    pub guard: Option<Box<Expr>>,
    pub body: Expr,
    pub span: Span,
}


/// 结构体字段模式 (用于 struct 解构)
#[derive(Debug, Clone, PartialEq)]
pub struct StructFieldPattern {
    /// 字段名（struct 定义中的名称）
    pub field: String,
    /// 绑定的模式（可以是 Variable、Wildcard、Number、Struct 等）
    pub pattern: Box<Pattern>,
    pub span: Span,
}

/// 模式
#[derive(Debug, Clone, PartialEq)]
pub enum Pattern {
    /// 通配符模式 _
    Wildcard { span: Span },
    /// 变量绑定模式
    Variable { name: String, span: Span },
    /// 构造器模式 (例如: Some(x), None)
    Constructor {
        name: String,
        args: Vec<Pattern>,
        span: Span,
    },
    /// 数字字面量模式
    Number { value: i64, span: Span },
    /// 布尔字面量模式
    Boolean { value: bool, span: Span },
    /// 限定构造器模式 (例如: Color::Red, Option::Some(x))
    QualifiedConstructor {
        type_name: String,
        constructor_name: String,
        args: Vec<Pattern>,
        span: Span,
    },
    /// 结构体解构模式 (例如: Point { x, y }, Point { x: a, y: 0 }, Point { x, .. })
    Struct {
        name: String,
        fields: Vec<StructFieldPattern>,
        /// 是否使用了 `..` 省略剩余字段
        rest: bool,
        span: Span,
    },
    /// 元组模式 (例如: (a, b), (0, Some(x)), ())
    Tuple {
        elements: Vec<Pattern>,
        span: Span,
    },
    /// 整数/字符范围模式 (例如: 1..=5, 0..10, 'a'..='z')
    Range {
        start: i64,
        end: i64,
        inclusive: bool,
        span: Span,
    },
    /// 字符串字面量模式 (例如: "ok")
    String {
        value: String,
        span: Span,
    },
    /// 浮点数字面量模式 (例如: 3.14, -0.5)
    Float {
        value: f64,
        span: Span,
    },
    /// 绑定模式 (例如: x @ Some(v), n @ 1..=10)
    Binding {
        name: String,
        pattern: Box<Pattern>,
        span: Span,
    },
}

/// 类型定义中的变体
#[derive(Debug, Clone, PartialEq)]
pub struct TypeVariant {
    pub name: String,
    pub data_types: Vec<Type>,
    pub span: Span,
}

/// 结构体字段初始化
#[derive(Debug, Clone, PartialEq)]
pub struct FieldInit {
    pub name: String,
    pub value: Expr,
    pub span: Span,
}

/// 结构体字段定义
#[derive(Debug, Clone, PartialEq)]
pub struct FieldDef {
    pub name: String,
    pub field_type: Type, // 结构化类型
    pub span: Span,
}

/// Lambda参数定义（支持类型注解）
#[derive(Debug, Clone, PartialEq)]
pub struct Parameter {
    pub name: String,
    pub type_annotation: Option<Type>, // 结构化类型注解
    pub span: Span,
}

impl Parameter {
    /// 创建一个简单的参数（无类型注解）
    pub fn simple(name: String) -> Self {
        Self {
            name,
            type_annotation: None,
            span: Span::new(0, 0),
        }
    }

    /// 创建一个带类型注解的参数
    pub fn typed(name: String, type_annotation: Type) -> Self {
        Self {
            name,
            type_annotation: Some(type_annotation),
            span: Span::new(0, 0),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum BinaryOperator {
    Add,
    Subtract,
    Multiply,
    Divide,
    Modulo,
    Equal,
    NotEqual,
    GreaterEqual,
    LessEqual,
    Greater,
    Less,
    // 逻辑运算符
    LogicalAnd,
    LogicalOr,
    // 位运算符
    BitAnd,
    BitOr,
    BitXor,
    ShiftLeft,
    ShiftRight,
}

#[derive(Debug, Clone, PartialEq)]
pub enum UnaryOperator {
    Plus,
    Minus,
    // 逻辑非运算符
    LogicalNot,
    // 位非运算符
    BitNot,
}

impl fmt::Display for BinaryOperator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BinaryOperator::Add => write!(f, "+"),
            BinaryOperator::Subtract => write!(f, "-"),
            BinaryOperator::Multiply => write!(f, "*"),
            BinaryOperator::Divide => write!(f, "/"),
            BinaryOperator::Modulo => write!(f, "%"),
            BinaryOperator::Equal => write!(f, "=="),
            BinaryOperator::NotEqual => write!(f, "!="),
            BinaryOperator::GreaterEqual => write!(f, ">="),
            BinaryOperator::LessEqual => write!(f, "<="),
            BinaryOperator::Greater => write!(f, ">"),
            BinaryOperator::Less => write!(f, "<"),
            BinaryOperator::LogicalAnd => write!(f, "&&"),
            BinaryOperator::LogicalOr => write!(f, "||"),
            BinaryOperator::BitAnd => write!(f, "&"),
            BinaryOperator::BitOr => write!(f, "|"),
            BinaryOperator::BitXor => write!(f, "^"),
            BinaryOperator::ShiftLeft => write!(f, "<<"),
            BinaryOperator::ShiftRight => write!(f, ">>"),
        }
    }
}

impl fmt::Display for UnaryOperator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            UnaryOperator::Plus => write!(f, "+"),
            UnaryOperator::Minus => write!(f, "-"),
            UnaryOperator::LogicalNot => write!(f, "!"),
            UnaryOperator::BitNot => write!(f, "~"),
        }
    }
}

impl fmt::Display for Statement {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Statement::Let { name, pattern, type_annotation, value, .. } => {
                match pattern {
                    Some(pat) => {
                        write!(f, "let {} = {};", format_pattern(pat), value)
                    }
                    None => {
                        if let Some(annot) = type_annotation {
                            write!(f, "let {}: {} = {};", name, annot, value)
                        } else {
                            write!(f, "let {} = {};", name, value)
                        }
                    }
                }
            }
            Statement::Expression { expr, .. } => write!(f, "{};", expr),
            Statement::TypeDef { name, variants, is_pub, .. } => {
                let pub_str = if *is_pub { "pub " } else { "" };
                let variants_str = variants
                    .iter()
                    .map(|v| {
                        if !v.data_types.is_empty() {
                            let types_str = v.data_types.iter().map(|t| t.to_string()).collect::<Vec<_>>().join(", ");
                            format!("{}({})", v.name, types_str)
                        } else {
                            v.name.clone()
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(" | ");
                write!(f, "{}enum {} = {};", pub_str, name, variants_str)
            }
            Statement::StructDef { name, fields, is_pub, .. } => {
                let pub_str = if *is_pub { "pub " } else { "" };
                let fields_str = fields
                    .iter()
                    .map(|f| format!("{}: {}", f.name, f.field_type))
                    .collect::<Vec<_>>()
                    .join(", ");
                write!(f, "{}struct {} = {{ {} }};", pub_str, name, fields_str)
            }
            Statement::Assignment { target, value, .. } => {
                write!(f, "{} = {};", target, value)
            }
            Statement::FunctionDef {
                name,
                type_params,
                params,
                return_type,
                effects,
                is_kernel,
                body,
                is_pub,
                ..
            } => {
                let pub_str = if *is_pub { "pub " } else { "" };
                let kernel_str = if *is_kernel { "kernel " } else { "" };
                let tp_str = if type_params.is_empty() {
                    String::new()
                } else {
                    format!("<{}>", type_params.join(", "))
                };
                let params_str = params
                    .iter()
                    .map(|p| {
                        if let Some(ty) = &p.type_annotation {
                            format!("{}: {}", p.name, ty)
                        } else {
                            p.name.clone()
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                let ret_str = if let Some(ret) = return_type {
                    format!(" -> {}", ret)
                } else {
                    "".to_string()
                };
                let eff_str = if let Some(eff) = effects {
                    format!(" with {}", eff)
                } else {
                    String::new()
                };
                write!(
                    f,
                    "{}{}fn {}{}({}){}{} {}",
                    pub_str, kernel_str, name, tp_str, params_str, ret_str, eff_str, body
                )
            }
            Statement::EffectDef {
                name,
                operations,
                is_pub,
                ..
            } => {
                let pub_str = if *is_pub { "pub " } else { "" };
                let ops_str = operations
                    .iter()
                    .map(|op| {
                        let ps = op
                            .params
                            .iter()
                            .map(|p| {
                                if let Some(ty) = &p.type_annotation {
                                    format!("{}: {}", p.name, ty)
                                } else {
                                    p.name.clone()
                                }
                            })
                            .collect::<Vec<_>>()
                            .join(", ");
                        format!("fn {}({}) -> {}", op.name, ps, op.return_type)
                    })
                    .collect::<Vec<_>>()
                    .join("; ");
                write!(f, "{}effect {} {{ {} }}", pub_str, name, ops_str)
            }
        }
    }
}

impl fmt::Display for Expr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Expr::Number { value, .. } => write!(f, "{}", value),
            Expr::Float { value, .. } => write!(f, "{}", value),
            Expr::StringLiteral { value, .. } => write!(f, "\"{}\"", value),
            Expr::Unit { .. } => write!(f, "()"),
            Expr::Identifier { name, .. } => write!(f, "{}", name),
            Expr::ModuleSymbolAccess {
                module_path,
                symbol,
                ..
            } => {
                let path = module_path.join(".");
                if path.is_empty() {
                    write!(f, "::{}", symbol)
                } else {
                    write!(f, "{}::{}", path, symbol)
                }
            }
            Expr::BinaryOp {
                left, op, right, ..
            } => write!(f, "({} {} {})", left, op, right),
            Expr::UnaryOp { op, operand, .. } => write!(f, "({} {})", op, operand),
            Expr::Lambda { params, body, return_type, .. } => {
                let params_str = params
                    .iter()
                    .map(|p| {
                        if let Some(ref type_ann) = p.type_annotation {
                            format!("{}: {}", p.name, type_ann)
                        } else {
                            p.name.clone()
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                if let Some(ref ret) = return_type {
                    write!(f, "|{}| -> {} {}", params_str, ret, body)
                } else {
                    write!(f, "|{}| {}", params_str, body)
                }
            }
            Expr::FunctionCall { function, args, .. } => {
                write!(f, "{}(", function)?;
                for (i, arg) in args.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{}", arg)?;
                }
                write!(f, ")")
            }
            Expr::Statement { stmt, .. } => {
                write!(f, "{}", stmt)
            }
            Expr::Block {
                statements,
                final_expr,
                ..
            } => {
                write!(f, "{{ ")?;
                for stmt in statements {
                    write!(f, "{}; ", stmt)?;
                }
                if let Some(expr) = final_expr {
                    write!(f, "{}", expr)?;
                }
                write!(f, " }}")
            }
            Expr::Match { expr, arms, .. } => {
                write!(f, "match {} {{ ", expr)?;
                for arm in arms {
                    let guard_str = if let Some(ref g) = arm.guard { format!(" if {}", g) } else { String::new() };
                    write!(f, "{}{} -> {}, ", format_pattern(&arm.pattern), guard_str, arm.body)?;
                }
                write!(f, "}}")
            }
            Expr::Constructor { name, args, .. } => {
                if !args.is_empty() {
                    let args_str = args.iter().map(|a| a.to_string()).collect::<Vec<_>>().join(", ");
                    write!(f, "{}({})", name, args_str)
                } else {
                    write!(f, "{}", name)
                }
            }
            Expr::QualifiedConstructor {
                type_name,
                constructor_name,
                args,
                ..
            } => {
                if !args.is_empty() {
                    let args_str = args.iter().map(|a| a.to_string()).collect::<Vec<_>>().join(", ");
                    write!(f, "{}::{}({})", type_name, constructor_name, args_str)
                } else {
                    write!(f, "{}::{}", type_name, constructor_name)
                }
            }
            Expr::Boolean { value, .. } => {
                write!(f, "{}", if *value { "true" } else { "false" })
            }
            Expr::If {
                condition,
                then_branch,
                else_branch,
                ..
            } => {
                if let Some(else_branch) = else_branch {
                    write!(
                        f,
                        "if {} then {} else {}",
                        condition, then_branch, else_branch
                    )
                } else {
                    write!(f, "if {} then {}", condition, then_branch)
                }
            }
            Expr::While {
                condition, body, ..
            } => {
                write!(f, "while {} do {}", condition, body)
            }
            Expr::ForIn {
                var, start, end, body, inclusive, ..
            } => {
                let range_op = if *inclusive { "..=" } else { ".." };
                write!(f, "for {} in {}{}{} {{ {} }}", var, start, range_op, end, body)
            }
            Expr::ForArray { var, array, body, .. } => {
                write!(f, "for {} in {} {{ {} }}", var, array, body)
            }
            Expr::Break { .. } => write!(f, "break"),
            Expr::Continue { .. } => write!(f, "continue"),
            Expr::Return { value, .. } => {
                if let Some(v) = value {
                    write!(f, "return {}", v)
                } else {
                    write!(f, "return")
                }
            }
            Expr::StructLiteral { name, fields, .. } => {
                let fields_str = fields
                    .iter()
                    .map(|f| format!("{}: {}", f.name, f.value))
                    .collect::<Vec<_>>()
                    .join(", ");
                write!(f, "{} = {{ {} }};", name, fields_str)
            }
            Expr::FieldAccess { object, field, .. } => {
                write!(f, "{}.{}", object, field)
            }
            Expr::ArrayLiteral { elements, .. } => {
                let elems = elements
                    .iter()
                    .map(|e| e.to_string())
                    .collect::<Vec<_>>()
                    .join(", ");
                write!(f, "[{}]", elems)
            }
            Expr::Index { array, index, .. } => {
                write!(f, "{}[{}]", array, index)
            }
            Expr::ArrayLen { array, .. } => {
                write!(f, "len {}", array)
            }
            Expr::Abs { value, .. } => {
                write!(f, "abs {}", value)
            }
            Expr::Min { left, right, .. } => {
                write!(f, "min({}, {})", left, right)
            }
            Expr::Max { left, right, .. } => {
                write!(f, "max({}, {})", left, right)
            }
            Expr::Clamp { value, min_val, max_val, .. } => {
                write!(f, "clamp({}, {}, {})", value, min_val, max_val)
            }
            Expr::StrIndex { string, index, .. } => {
                write!(f, "str_index({}, {})", string, index)
            }
            Expr::CharAt { string, index, .. } => {
                write!(f, "char_at({}, {})", string, index)
            }
            Expr::Substring { string, start, length, .. } => {
                write!(f, "substring({}, {}, {})", string, start, length)
            }
            Expr::StrContains { string, char_code, .. } => {
                write!(f, "str_contains({}, {})", string, char_code)
            }
            Expr::SplitCount { string, separator, .. } => {
                write!(f, "split_count({}, {})", string, separator)
            }
            Expr::Trim { string, .. } => {
                write!(f, "trim({})", string)
            }
            Expr::CharToString { expr, .. } => {
                write!(f, "char_to_string({})", expr)
            }
            Expr::ToString { expr, .. } => {
                write!(f, "to_string({})", expr)
            }
            Expr::TupleLiteral { elements, .. } => {
                let elems = elements
                    .iter()
                    .map(|e| e.to_string())
                    .collect::<Vec<_>>()
                    .join(", ");
                write!(f, "({})", elems)
            }
            Expr::TupleAccess { object, index, .. } => {
                write!(f, "{}.{}", object, index)
            }
            Expr::Reference { expr, .. } => {
                write!(f, "&{}", expr)
            }
            Expr::Dereference { expr, .. } => {
                write!(f, "*{}", expr)
            }
            Expr::HeapAllocate { value, .. } => {
                write!(f, "box {}", value)
            }
            Expr::HeapFree { pointer, .. } => {
                write!(f, "free {}", pointer)
            }
            Expr::Retain { pointer, .. } => {
                write!(f, "retain {}", pointer)
            }
            Expr::Release { pointer, .. } => {
                write!(f, "release {}", pointer)
            }
            Expr::UnsafeLoad { addr, byte_size, .. } => {
                write!(f, "unsafe_load{}({})", byte_size, addr)
            }
            Expr::UnsafeStore { addr, value, byte_size, .. } => {
                write!(f, "unsafe_store{}({}, {})", byte_size, addr, value)
            }
            Expr::RuntimeGlobal { name, .. } => {
                write!(f, "runtime_{}()", name)
            }
            Expr::GcRegOp { is_push, .. } => {
                if *is_push {
                    write!(f, "gc_push_regs()")
                } else {
                    write!(f, "gc_pop_regs()")
                }
            }
            Expr::Assignment { target, value, .. } => {
                write!(f, "{} = {}", target, value)
            }
            Expr::EffectPerform { tag, payload, .. } => {
                write!(f, "perform {}({})", tag, payload)
            }
            Expr::EffectPerformNamed {
                effect_name,
                op_name,
                args,
                ..
            } => {
                let args_str = args
                    .iter()
                    .map(|a| a.to_string())
                    .collect::<Vec<_>>()
                    .join(", ");
                write!(f, "perform {}.{}({})", effect_name, op_name, args_str)
            }
            Expr::EffectResume { value, .. } => {
                write!(f, "resume({})", value)
            }
            Expr::EffectHandle {
                tag,
                param,
                handler,
                body,
                ..
            } => {
                write!(f, "handle {}({}) {{ {} }} in {}", tag, param, handler, body)
            }
            Expr::EffectHandleStructured {
                body,
                arms,
                return_clause,
                ..
            } => {
                let mut parts: Vec<String> = arms
                    .iter()
                    .map(|arm| {
                        format!(
                            "{}.{}({}) => {}",
                            arm.effect_name,
                            arm.op_name,
                            arm.params.join(", "),
                            arm.body
                        )
                    })
                    .collect();
                if let Some(rc) = return_clause {
                    parts.push(format!("return({}) => {}", rc.param, rc.body));
                }
                write!(f, "handle {} {{ {} }}", body, parts.join(", "))
            }
            Expr::TypeCast { expr, target_type, .. } => {
                write!(f, "({} as {})", expr, target_type)
            }
        }
    }
}

impl Expr {
    pub fn span(&self) -> Span {
        match self {
            Expr::Number { span, .. } => *span,
            Expr::Float { span, .. } => *span,
            Expr::StringLiteral { span, .. } => *span,
            Expr::Unit { span, .. } => *span,
            Expr::Identifier { span, .. } => *span,
            Expr::ModuleSymbolAccess { span, .. } => *span,
            Expr::BinaryOp { span, .. } => *span,
            Expr::UnaryOp { span, .. } => *span,
            Expr::Lambda { span, .. } => *span,
            Expr::FunctionCall { span, .. } => *span,
            Expr::Statement { span, .. } => *span,
            Expr::Block { span, .. } => *span,
            Expr::Match { span, .. } => *span,
            Expr::Constructor { span, .. } => *span,
            Expr::QualifiedConstructor { span, .. } => *span,
            Expr::Boolean { span, .. } => *span,
            Expr::If { span, .. } => *span,
            Expr::While { span, .. } => *span,
            Expr::ForIn { span, .. } => *span,
            Expr::ForArray { span, .. } => *span,
            Expr::Break { span, .. } => *span,
            Expr::Continue { span, .. } => *span,
            Expr::Return { span, .. } => *span,
            Expr::StructLiteral { span, .. } => *span,
            Expr::FieldAccess { span, .. } => *span,
            Expr::ArrayLiteral { span, .. } => *span,
            Expr::Index { span, .. } => *span,
            Expr::ArrayLen { span, .. } => *span,
            Expr::Abs { span, .. } => *span,
            Expr::Min { span, .. } => *span,
            Expr::Max { span, .. } => *span,
            Expr::Clamp { span, .. } => *span,
            Expr::StrIndex { span, .. } => *span,
            Expr::CharAt { span, .. } => *span,
            Expr::Substring { span, .. } => *span,
            Expr::StrContains { span, .. } => *span,
            Expr::SplitCount { span, .. } => *span,
            Expr::Trim { span, .. } => *span,
            Expr::CharToString { span, .. } => *span,
            Expr::ToString { span, .. } => *span,
            Expr::TupleLiteral { span, .. } => *span,
            Expr::TupleAccess { span, .. } => *span,
            Expr::Reference { span, .. } => *span,
            Expr::Dereference { span, .. } => *span,
            Expr::HeapAllocate { span, .. } => *span,
            Expr::HeapFree { span, .. } => *span,
            Expr::Retain { span, .. } => *span,
            Expr::Release { span, .. } => *span,
            Expr::UnsafeLoad { span, .. } => *span,
            Expr::UnsafeStore { span, .. } => *span,
            Expr::RuntimeGlobal { span, .. } => *span,
            Expr::GcRegOp { span, .. } => *span,
            Expr::Assignment { span, .. } => *span,
            Expr::EffectPerform { span, .. } => *span,
            Expr::EffectPerformNamed { span, .. } => *span,
            Expr::EffectResume { span, .. } => *span,
            Expr::EffectHandle { span, .. } => *span,
            Expr::EffectHandleStructured { span, .. } => *span,
            Expr::TypeCast { span, .. } => *span,
        }
    }
}

impl Statement {
    pub fn span(&self) -> Span {
        match self {
            Statement::Let { span, .. } => *span,
            Statement::Expression { span, .. } => *span,
            Statement::TypeDef { span, .. } => *span,
            Statement::StructDef { span, .. } => *span,
            Statement::Assignment { span, .. } => *span,
            Statement::FunctionDef { span, .. } => *span,
            Statement::EffectDef { span, .. } => *span,
        }
    }
}

impl Pattern {
    pub fn span(&self) -> Span {
        match self {
            Pattern::Wildcard { span } => *span,
            Pattern::Variable { span, .. } => *span,
            Pattern::Constructor { span, .. } => *span,
            Pattern::Number { span, .. } => *span,
            Pattern::Boolean { span, .. } => *span,
            Pattern::QualifiedConstructor { span, .. } => *span,
            Pattern::Struct { span, .. } => *span,
            Pattern::Tuple { span, .. } => *span,
            Pattern::Range { span, .. } => *span,
            Pattern::String { span, .. } => *span,
            Pattern::Float { span, .. } => *span,
            Pattern::Binding { span, .. } => *span,
        }
    }
}
