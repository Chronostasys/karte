//! 基于 Luc Maranget (JFP 2007) 模式矩阵算法的穷尽性与冗余性检查引擎。
//!
//! 核心抽象：
//! - [`Constructor`]: 模式构造器（Bool、EnumVariant、Struct、Tuple、Int/IntRange、Str、Float、Unit）
//! - [`DeconstructedPattern`]: 规范化后的嵌套模式树（Wildcard、Ctor、Or）
//! - [`PatternMatrix`]: 模式矩阵及其特化操作 `specialize` / `default_matrix`
//! - [`Witness`]: 精确的缺失模式反例见证（如 `Some(false)`、`Point { x: _, y: _ }`、`Ok(Some(false))`）
//!
//! 关键健全性保证：
//! 1. `Pattern::Struct` 递归展开字段子模式，不再被错误折叠为通配符；
//! 2. 嵌套模式（如 `Option<bool>`、`Result<Option<bool>, Color>`）完全递归检查，准确生成缺失见证且不误报冗余；
//! 3. 带守卫（`if guard`）的分支绝不计入穷尽覆盖集合，但仍可检测其是否被先前无守卫分支完全遮蔽；
//! 4. 无限域与复合类型（`number`/`int`/`float`/`string`/`array` 等）在无通配符时明确报非穷尽（见证 `_`）。

use crate::ast::Pattern;
use crate::types::{StructField, SumVariant, Type};
use std::collections::{HashMap, HashSet};
use std::fmt;

/// 单次穷尽性检查最多生成的缺失模式见证数量，避免多维乘积指数爆炸
pub const MAX_WITNESSES: usize = 5;

/// 单次 `is_useful` / `find_missing_witnesses` 调用允许的最大递归步数硬上限，
/// 防止恶意深嵌套或组合 Or-pattern 导致编译器 / LSP 卡死
pub const MAX_USEFULNESS_STEPS: usize = 4096;

/// 递归步数预算计数器
#[derive(Debug, Clone)]
struct StepBudget {
    remaining: usize,
    exhausted: bool,
}

impl StepBudget {
    fn new(limit: usize) -> Self {
        Self {
            remaining: limit,
            exhausted: false,
        }
    }

    #[inline]
    fn tick(&mut self) -> bool {
        if self.remaining == 0 {
            self.exhausted = true;
            return false;
        }
        self.remaining -= 1;
        true
    }
}

/// 穷尽性检查的结果
#[derive(Debug, Clone)]
pub struct ExhaustivenessResult {
    /// 是否穷尽
    pub is_exhaustive: bool,
    /// 未覆盖的模式见证描述（可直接用于编译器诊断与 LSP Quick-Fix 自动补全分支）
    pub missing_patterns: Vec<String>,
    /// 冗余 arm 的索引（被之前的无守卫 arms 完全覆盖）
    pub redundant_arms: Vec<usize>,
}

/// 规范化模式构造器（Maranget 矩阵列头）
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Constructor {
    /// 布尔字面量（`true` / `false`）
    Bool(bool),
    /// 代数数据类型（Sum / Enum）变体构造器
    EnumVariant {
        enum_name: String,
        variant_name: String,
        arity: usize,
    },
    /// 结构体构造器（按定义顺序排列全部字段）
    Struct {
        name: String,
        field_names: Vec<String>,
    },
    /// 元组构造器（为 Batch 2 AST Tuple 模式预留）
    Tuple(usize),
    /// 单元值 `()` 构造器
    Unit,
    /// 整数字面量
    Int(i64),
    /// 闭区间整数范围 `lo..=hi`（为 Batch 2 Range 模式预留）
    IntRange { lo: i64, hi: i64 },
    /// 字符串字面量（为 Batch 2 String 模式预留）
    Str(String),
    /// 浮点数字面量（按 IEEE-754 位模式归一化，为 Batch 2 Float 模式预留）
    Float(u64),
    /// 非穷尽无限域占位符（格式化为 `_`）
    NonExhaustive,
}

impl Constructor {
    /// 该构造器携带的子模式数量
    pub fn arity(&self) -> usize {
        match self {
            Constructor::Bool(_)
            | Constructor::Unit
            | Constructor::Int(_)
            | Constructor::IntRange { .. }
            | Constructor::Str(_)
            | Constructor::Float(_)
            | Constructor::NonExhaustive => 0,
            Constructor::EnumVariant { arity, .. } => *arity,
            Constructor::Struct { field_names, .. } => field_names.len(),
            Constructor::Tuple(n) => *n,
        }
    }

    /// 判断模式头构造器 `pat_ctor` 是否覆盖/匹配目标构造器 `target`
    pub fn matches(&self, target: &Constructor) -> bool {
        if self == target {
            return true;
        }
        match (self, target) {
            // 同名变体（即使一方缺少 enum_name）
            (
                Constructor::EnumVariant {
                    variant_name: v1,
                    arity: a1,
                    ..
                },
                Constructor::EnumVariant {
                    variant_name: v2,
                    arity: a2,
                    ..
                },
            ) => v1 == v2 && a1 == a2,
            // 区间范围覆盖单点或子区间
            (Constructor::IntRange { lo, hi }, Constructor::Int(v)) => *v >= *lo && *v <= *hi,
            (
                Constructor::IntRange { lo: l1, hi: h1 },
                Constructor::IntRange { lo: l2, hi: h2 },
            ) => l1 <= l2 && h1 >= h2,
            _ => false,
        }
    }
}

/// 解构后的规范化模式树
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum DeconstructedPattern {
    /// 不可反驳通配符（`_` 或变量绑定）
    Wildcard,
    /// 构造器及其子模式列表（长度恒等于 `ctor.arity()`）
    Ctor {
        ctor: Constructor,
        sub_patterns: Vec<DeconstructedPattern>,
    },
    /// Or 模式（`p1 | p2 | ...`），惰性保存，仅在对应列被选中时才拆分，绝不提前做笛卡尔积展开
    Or(Vec<DeconstructedPattern>),
}

impl DeconstructedPattern {
    pub fn ctor(ctor: Constructor, sub_patterns: Vec<DeconstructedPattern>) -> Self {
        debug_assert_eq!(ctor.arity(), sub_patterns.len());
        DeconstructedPattern::Ctor { ctor, sub_patterns }
    }

    #[inline]
    pub fn is_wildcard(&self) -> bool {
        matches!(self, DeconstructedPattern::Wildcard)
    }
}

/// 缺失模式的反例见证树
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Witness {
    Wildcard,
    Ctor {
        ctor: Constructor,
        args: Vec<Witness>,
    },
}

impl fmt::Display for Witness {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Witness::Wildcard => write!(f, "_"),
            Witness::Ctor { ctor, args } => match ctor {
                Constructor::Bool(b) => write!(f, "{}", b),
                Constructor::Unit => write!(f, "()"),
                Constructor::Int(n) => write!(f, "{}", n),
                Constructor::IntRange { lo, hi } => write!(f, "{}..={}", lo, hi),
                Constructor::Str(s) => write!(f, "{:?}", s),
                Constructor::Float(bits) => write!(f, "{}", f64::from_bits(*bits)),
                Constructor::NonExhaustive => write!(f, "_"),
                Constructor::EnumVariant { variant_name, .. } => {
                    if args.is_empty() {
                        write!(f, "{}", variant_name)
                    } else {
                        write!(f, "{}(", variant_name)?;
                        for (i, arg) in args.iter().enumerate() {
                            if i > 0 {
                                write!(f, ", ")?;
                            }
                            write!(f, "{}", arg)?;
                        }
                        write!(f, ")")
                    }
                }
                Constructor::Struct { name, field_names } => {
                    if field_names.is_empty() {
                        write!(f, "{} {{}}", name)
                    } else {
                        write!(f, "{} {{ ", name)?;
                        for (i, (fname, arg)) in field_names.iter().zip(args.iter()).enumerate() {
                            if i > 0 {
                                write!(f, ", ")?;
                            }
                            write!(f, "{}: {}", fname, arg)?;
                        }
                        write!(f, " }}")
                    }
                }
                Constructor::Tuple(_) => {
                    write!(f, "(")?;
                    for (i, arg) in args.iter().enumerate() {
                        if i > 0 {
                            write!(f, ", ")?;
                        }
                        write!(f, "{}", arg)?;
                    }
                    write!(f, ")")
                }
            },
        }
    }
}

/// 某列类型所对应的构造器全集分类
#[derive(Debug, Clone)]
enum ConstructorDomain {
    /// 有限构造器集合（`bool`、`()`、`enum`、`struct`、`tuple`），附带各子列类型
    Finite(Vec<(Constructor, Vec<Type>)>),
    /// 无限域（`number`、`int`、`float`、`string`、`array`、`fn` 等），必须有通配符才能穷尽
    Infinite,
    /// 空类型（`never` 或无变体枚举），0 个可能值，天然穷尽
    Empty,
    /// 未知或未约束类型（如前置类型错误恢复后的 `Type::Unknown`），跳过非穷尽报错以避免级联噪音
    Opaque,
}

/// 模式矩阵：每行代表一条无守卫模式行，列数恒等于 `col_types.len()`
#[derive(Debug, Clone)]
pub struct PatternMatrix {
    rows: Vec<Vec<DeconstructedPattern>>,
}

impl PatternMatrix {
    /// 创建空矩阵
    pub fn new() -> Self {
        Self { rows: Vec::new() }
    }

    /// 添加一行（自动展开第一列或行内的顶层 `Or` 模式）
    pub fn push_row(&mut self, row: Vec<DeconstructedPattern>) {
        self.rows.push(row);
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    pub fn rows(&self) -> &[Vec<DeconstructedPattern>] {
        &self.rows
    }

    /// 快速短路检测：矩阵中是否已存在全通配符行（一旦存在，任何后续查询必然已被完全覆盖）
    #[inline]
    pub fn has_all_wildcard_row(&self) -> bool {
        self.rows
            .iter()
            .any(|row| row.iter().all(|p| p.is_wildcard()))
    }

    /// 返回交换第 0 列与 `col_idx` 列后的新矩阵（用于列选择启发式）
    fn swap_column_to_front(&self, col_idx: usize) -> PatternMatrix {
        if col_idx == 0 {
            return self.clone();
        }
        let rows = self
            .rows
            .iter()
            .map(|row| {
                let mut r = row.clone();
                if col_idx < r.len() {
                    r.swap(0, col_idx);
                }
                r
            })
            .collect();
        PatternMatrix { rows }
    }

    /// 收集矩阵第 0 列出现过的所有不同头构造器（按首次出现顺序去重）
    fn head_constructors(&self) -> Vec<Constructor> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for row in &self.rows {
            if let Some(first) = row.first() {
                collect_head_ctors(first, &mut seen, &mut out);
            }
        }
        out
    }

    /// Maranget 特化矩阵 `S(c, P)`：
    /// 保留第 0 列可匹配构造器 `c`（arity = a）的所有行，将第 0 列展开为 `a` 个子列。
    /// 自动去重重复行，并在产生全通配符行时立即短路截断后续行。
    pub fn specialize(&self, ctor: &Constructor) -> PatternMatrix {
        let arity = ctor.arity();
        let mut new_rows = Vec::new();
        let mut seen_rows: HashSet<Vec<DeconstructedPattern>> = HashSet::new();
        let mut scratch = Vec::new();
        for row in &self.rows {
            if let Some((first, rest)) = row.split_first() {
                scratch.clear();
                specialize_pattern_into(first, rest, ctor, arity, &mut scratch);
                for candidate in scratch.drain(..) {
                    let is_all_wild = candidate.iter().all(|p| p.is_wildcard());
                    if is_all_wild {
                        return PatternMatrix {
                            rows: vec![candidate],
                        };
                    }
                    if seen_rows.insert(candidate.clone()) {
                        new_rows.push(candidate);
                    }
                }
            }
        }
        PatternMatrix { rows: new_rows }
    }

    /// Maranget 默认矩阵 `D(P)`：
    /// 仅保留第 0 列为 `Wildcard`（或含 `Wildcard` 的 `Or`）的行，并去掉第 0 列。
    /// 自动去重重复行，并在产生全通配符行时立即短路截断后续行。
    pub fn default_matrix(&self) -> PatternMatrix {
        let mut new_rows = Vec::new();
        let mut seen_rows: HashSet<Vec<DeconstructedPattern>> = HashSet::new();
        let mut scratch = Vec::new();
        for row in &self.rows {
            if let Some((first, rest)) = row.split_first() {
                scratch.clear();
                default_pattern_into(first, rest, &mut scratch);
                for candidate in scratch.drain(..) {
                    let is_all_wild = candidate.iter().all(|p| p.is_wildcard());
                    if is_all_wild {
                        return PatternMatrix {
                            rows: vec![candidate],
                        };
                    }
                    if seen_rows.insert(candidate.clone()) {
                        new_rows.push(candidate);
                    }
                }
            }
        }
        PatternMatrix { rows: new_rows }
    }
}

impl Default for PatternMatrix {
    fn default() -> Self {
        Self::new()
    }
}

fn collect_head_ctors(
    pat: &DeconstructedPattern,
    seen: &mut HashSet<Constructor>,
    out: &mut Vec<Constructor>,
) {
    match pat {
        DeconstructedPattern::Wildcard => {}
        DeconstructedPattern::Ctor { ctor, .. } => {
            if seen.insert(ctor.clone()) {
                out.push(ctor.clone());
            }
        }
        DeconstructedPattern::Or(alts) => {
            for alt in alts {
                collect_head_ctors(alt, seen, out);
            }
        }
    }
}

fn specialize_pattern_into(
    first: &DeconstructedPattern,
    rest: &[DeconstructedPattern],
    ctor: &Constructor,
    arity: usize,
    out: &mut Vec<Vec<DeconstructedPattern>>,
) {
    match first {
        DeconstructedPattern::Wildcard => {
            let mut row = Vec::with_capacity(arity + rest.len());
            for _ in 0..arity {
                row.push(DeconstructedPattern::Wildcard);
            }
            row.extend_from_slice(rest);
            out.push(row);
        }
        DeconstructedPattern::Ctor {
            ctor: pat_ctor,
            sub_patterns,
        } => {
            if pat_ctor.matches(ctor) {
                let mut row = Vec::with_capacity(arity + rest.len());
                if sub_patterns.len() == arity {
                    row.extend_from_slice(sub_patterns);
                } else {
                    // 容错：若上游存在参数个数错误，按目标 arity 截断或补 Wildcard，不 panic
                    for i in 0..arity {
                        row.push(
                            sub_patterns
                                .get(i)
                                .cloned()
                                .unwrap_or(DeconstructedPattern::Wildcard),
                        );
                    }
                }
                row.extend_from_slice(rest);
                out.push(row);
            }
        }
        DeconstructedPattern::Or(alts) => {
            for alt in alts {
                specialize_pattern_into(alt, rest, ctor, arity, out);
            }
        }
    }
}

fn default_pattern_into(
    first: &DeconstructedPattern,
    rest: &[DeconstructedPattern],
    out: &mut Vec<Vec<DeconstructedPattern>>,
) {
    match first {
        DeconstructedPattern::Wildcard => {
            out.push(rest.to_vec());
        }
        DeconstructedPattern::Ctor { .. } => {}
        DeconstructedPattern::Or(alts) => {
            for alt in alts {
                default_pattern_into(alt, rest, out);
            }
        }
    }
}

/// 穷尽性上下文（携带用户自定义类型定义表）
struct ExhaustivenessCtx<'a> {
    custom_types: &'a HashMap<String, Type>,
}

impl<'a> ExhaustivenessCtx<'a> {
    fn new(custom_types: &'a HashMap<String, Type>) -> Self {
        Self { custom_types }
    }

    /// 解析 Sum 类型的完整变体列表（保留泛型实例化后的参数类型，同时补全标准 Option/Result 变体）
    fn resolve_sum_variants(&self, name: &str, variants: &[SumVariant]) -> Vec<SumVariant> {
        if name == "Option" {
            let some_v = variants
                .iter()
                .find(|v| v.name == "Some")
                .cloned()
                .unwrap_or_else(|| SumVariant::with_data("Some".to_string(), Type::Unknown));
            let none_v = variants
                .iter()
                .find(|v| v.name == "None")
                .cloned()
                .unwrap_or_else(|| SumVariant::unit("None".to_string()));
            return vec![some_v, none_v];
        }
        if name == "Result" {
            let ok_v = variants
                .iter()
                .find(|v| v.name == "Ok")
                .cloned()
                .unwrap_or_else(|| SumVariant::with_data("Ok".to_string(), Type::Unknown));
            let err_v = variants
                .iter()
                .find(|v| v.name == "Err")
                .cloned()
                .unwrap_or_else(|| SumVariant::with_data("Err".to_string(), Type::Unknown));
            return vec![ok_v, err_v];
        }

        // 若 custom_types 中有更多变体（例如局部/不完整 Sum），以完整定义为准；
        // 否则保留当前已实例化的 variants（包含泛型实参类型）
        if let Some(Type::Sum {
            variants: full_variants,
            ..
        }) = self.custom_types.get(name)
        {
            if full_variants.len() > variants.len() {
                return full_variants.clone();
            }
        }
        variants.to_vec()
    }

    /// 解析 Struct 类型的完整字段列表（按定义顺序）
    fn resolve_struct_fields(&self, name: &str, fields: &[StructField]) -> Vec<StructField> {
        if !fields.is_empty() {
            return fields.to_vec();
        }
        if let Some(Type::Struct {
            fields: full_fields,
            ..
        }) = self.custom_types.get(name)
        {
            return full_fields.clone();
        }
        Vec::new()
    }

    /// 计算某列类型对应的完整构造器域
    fn constructor_domain(&self, ty: &Type) -> ConstructorDomain {
        match ty {
            Type::Bool => ConstructorDomain::Finite(vec![
                (Constructor::Bool(true), vec![]),
                (Constructor::Bool(false), vec![]),
            ]),
            Type::Unit => ConstructorDomain::Finite(vec![(Constructor::Unit, vec![])]),
            Type::Never => ConstructorDomain::Empty,
            Type::Unknown | Type::Var(_) | Type::Generic { .. } => ConstructorDomain::Opaque,
            Type::Sum { name, variants } => {
                let resolved = self.resolve_sum_variants(name, variants);
                if resolved.is_empty() {
                    return ConstructorDomain::Empty;
                }
                let ctors = resolved
                    .into_iter()
                    .map(|v| {
                        let ctor = Constructor::EnumVariant {
                            enum_name: name.clone(),
                            variant_name: v.name,
                            arity: v.data_types.len(),
                        };
                        (ctor, v.data_types)
                    })
                    .collect();
                ConstructorDomain::Finite(ctors)
            }
            Type::Struct { name, fields } => {
                let resolved = self.resolve_struct_fields(name, fields);
                let field_names = resolved.iter().map(|f| f.name.clone()).collect();
                let field_types = resolved.into_iter().map(|f| f.field_type).collect();
                ConstructorDomain::Finite(vec![(
                    Constructor::Struct {
                        name: name.clone(),
                        field_names,
                    },
                    field_types,
                )])
            }
            Type::Tuple(elems) => {
                ConstructorDomain::Finite(vec![(Constructor::Tuple(elems.len()), elems.clone())])
            }
            Type::Number
            | Type::Int(_)
            | Type::Float(_)
            | Type::String
            | Type::Array { .. }
            | Type::Reference { .. }
            | Type::Function { .. }
            | Type::Closure { .. }
            | Type::Tensor { .. }
            | Type::Tile { .. }
            | Type::SharedMem { .. } => ConstructorDomain::Infinite,
        }
    }

    /// 获取某构造器对应的子列类型列表
    fn sub_types_for_ctor(&self, ty: &Type, ctor: &Constructor) -> Vec<Type> {
        match self.constructor_domain(ty) {
            ConstructorDomain::Finite(ctors) => {
                for (c, sub_tys) in ctors {
                    if c.matches(ctor) {
                        return sub_tys;
                    }
                }
                vec![Type::Unknown; ctor.arity()]
            }
            _ => vec![Type::Unknown; ctor.arity()],
        }
    }

    /// 将 AST [`Pattern`] 按期望类型转换为规范化 [`DeconstructedPattern`]
    fn deconstruct_pattern(&self, pat: &Pattern, expected_ty: &Type) -> DeconstructedPattern {
        match pat {
            Pattern::Wildcard { .. } | Pattern::Variable { .. } => DeconstructedPattern::Wildcard,
            Pattern::Number { value, .. } => {
                DeconstructedPattern::ctor(Constructor::Int(*value), vec![])
            }
            Pattern::Boolean { value, .. } => {
                DeconstructedPattern::ctor(Constructor::Bool(*value), vec![])
            }
            Pattern::String { value, .. } => {
                DeconstructedPattern::ctor(Constructor::Str(value.clone()), vec![])
            }
            Pattern::Float { value, .. } => {
                // 归一化 -0.0 与 +0.0，避免浮点字面量冗余检测失配
                let bits = if *value == 0.0 {
                    0.0f64.to_bits()
                } else {
                    value.to_bits()
                };
                DeconstructedPattern::ctor(Constructor::Float(bits), vec![])
            }
            Pattern::Range {
                start,
                end,
                inclusive,
                ..
            } => {
                let hi = if *inclusive {
                    *end
                } else if *end > i64::MIN {
                    *end - 1
                } else {
                    return DeconstructedPattern::Or(vec![]);
                };
                if *start > hi {
                    // 空范围（如 5..5 或 5..=1）：不匹配任何值
                    DeconstructedPattern::Or(vec![])
                } else if *start == hi {
                    DeconstructedPattern::ctor(Constructor::Int(*start), vec![])
                } else {
                    DeconstructedPattern::ctor(Constructor::IntRange { lo: *start, hi }, vec![])
                }
            }
            Pattern::Tuple { elements, .. } => {
                if elements.is_empty() && matches!(expected_ty, Type::Unit) {
                    return DeconstructedPattern::ctor(Constructor::Unit, vec![]);
                }
                let elem_tys: &[Type] = match expected_ty {
                    Type::Tuple(ts) => ts.as_slice(),
                    _ => &[],
                };
                let subs = elements
                    .iter()
                    .enumerate()
                    .map(|(i, el)| {
                        let sub_ty = elem_tys.get(i).unwrap_or(&Type::Unknown);
                        self.deconstruct_pattern(el, sub_ty)
                    })
                    .collect();
                DeconstructedPattern::ctor(Constructor::Tuple(elements.len()), subs)
            }
            Pattern::Binding { pattern, .. } => {
                // `x @ pat` 与 `pat` 覆盖完全相同的值集合
                self.deconstruct_pattern(pattern, expected_ty)
            }
            Pattern::Constructor { name, args, .. } => {
                // 兼容 `True` / `False` 布尔构造器写法
                if matches!(expected_ty, Type::Bool) && args.is_empty() {
                    if name == "True" {
                        return DeconstructedPattern::ctor(Constructor::Bool(true), vec![]);
                    }
                    if name == "False" {
                        return DeconstructedPattern::ctor(Constructor::Bool(false), vec![]);
                    }
                }
                let enum_name = match expected_ty {
                    Type::Sum { name: en, .. } => en.clone(),
                    _ => String::new(),
                };
                let ctor = Constructor::EnumVariant {
                    enum_name,
                    variant_name: name.clone(),
                    arity: args.len(),
                };
                let sub_tys = self.sub_types_for_ctor(expected_ty, &ctor);
                let subs = args
                    .iter()
                    .enumerate()
                    .map(|(i, a)| {
                        let sub_ty = sub_tys.get(i).unwrap_or(&Type::Unknown);
                        self.deconstruct_pattern(a, sub_ty)
                    })
                    .collect();
                DeconstructedPattern::ctor(ctor, subs)
            }
            Pattern::QualifiedConstructor {
                type_name,
                constructor_name,
                args,
                ..
            } => {
                let enum_name = match expected_ty {
                    Type::Sum { name: en, .. } => en.clone(),
                    _ => type_name.clone(),
                };
                let ctor = Constructor::EnumVariant {
                    enum_name,
                    variant_name: constructor_name.clone(),
                    arity: args.len(),
                };
                let sub_tys = self.sub_types_for_ctor(expected_ty, &ctor);
                let subs = args
                    .iter()
                    .enumerate()
                    .map(|(i, a)| {
                        let sub_ty = sub_tys.get(i).unwrap_or(&Type::Unknown);
                        self.deconstruct_pattern(a, sub_ty)
                    })
                    .collect();
                DeconstructedPattern::ctor(ctor, subs)
            }
            Pattern::Struct { name, fields, .. } => {
                let def_fields = match expected_ty {
                    Type::Struct {
                        fields: ty_fields, ..
                    } if !ty_fields.is_empty() => ty_fields.clone(),
                    _ => self.resolve_struct_fields(name, &[]),
                };

                if def_fields.is_empty() {
                    // 零字段结构体或未知结构体定义：若模式无字段，构造 0 元结构体；否则按模式字段保底
                    if fields.is_empty() {
                        return DeconstructedPattern::ctor(
                            Constructor::Struct {
                                name: name.clone(),
                                field_names: vec![],
                            },
                            vec![],
                        );
                    }
                    let field_names: Vec<String> =
                        fields.iter().map(|f| f.field.clone()).collect();
                    let subs: Vec<DeconstructedPattern> = fields
                        .iter()
                        .map(|f| self.deconstruct_pattern(&f.pattern, &Type::Unknown))
                        .collect();
                    return DeconstructedPattern::ctor(
                        Constructor::Struct {
                            name: name.clone(),
                            field_names,
                        },
                        subs,
                    );
                }

                // 按结构体定义字段顺序展开；未显式写出的字段视为 Wildcard（部分解构）
                let mut field_names = Vec::with_capacity(def_fields.len());
                let mut subs = Vec::with_capacity(def_fields.len());
                for fdef in &def_fields {
                    field_names.push(fdef.name.clone());
                    if let Some(fpat) = fields.iter().find(|fp| fp.field == fdef.name) {
                        subs.push(self.deconstruct_pattern(&fpat.pattern, &fdef.field_type));
                    } else {
                        subs.push(DeconstructedPattern::Wildcard);
                    }
                }
                DeconstructedPattern::ctor(
                    Constructor::Struct {
                        name: name.clone(),
                        field_names,
                    },
                    subs,
                )
            }
        }
    }

    /// Maranget 列选择启发式：选择非通配符构造器密度最高（通配符最少）的列，
    /// 并在并列时优先选择非 Or、有限域、小构造器集合的列，避免在通配符列上盲目分裂。
    fn select_column(
        &self,
        matrix: &PatternMatrix,
        col_types: &[Type],
        query: Option<&[DeconstructedPattern]>,
    ) -> usize {
        if col_types.len() <= 1 {
            return 0;
        }
        let mut best_col = 0usize;
        // 评分元组（越大越优先）：
        // (empty_domain, query_non_wild, non_wild_row_count, non_or_row_count, finite_domain, neg_distinct_ctors)
        let mut best_score = (0u8, 0u8, 0usize, 0usize, 0u8, isize::MIN);

        for c in 0..col_types.len() {
            let domain = self.constructor_domain(&col_types[c]);
            let is_empty = u8::from(matches!(domain, ConstructorDomain::Empty));
            if is_empty == 1 {
                // 空类型列直接决定不可达/无缺失，最高优先级立即返回
                return c;
            }
            let is_finite = u8::from(matches!(domain, ConstructorDomain::Finite(_)));
            let query_non_wild = query
                .and_then(|q| q.get(c))
                .map(|p| match p {
                    DeconstructedPattern::Ctor { .. } => 2u8,
                    DeconstructedPattern::Or(_) => 1u8,
                    DeconstructedPattern::Wildcard => 0u8,
                })
                .unwrap_or(0);

            let mut non_wild_rows = 0usize;
            let mut non_or_ctor_rows = 0usize;
            let mut distinct_ctors: HashSet<Constructor> = HashSet::new();
            let mut tmp_ctors = Vec::new();
            for row in matrix.rows() {
                if let Some(cell) = row.get(c) {
                    match cell {
                        DeconstructedPattern::Wildcard => {}
                        DeconstructedPattern::Ctor { ctor, .. } => {
                            non_wild_rows += 1;
                            non_or_ctor_rows += 1;
                            distinct_ctors.insert(ctor.clone());
                        }
                        DeconstructedPattern::Or(_) => {
                            non_wild_rows += 1;
                            collect_head_ctors(cell, &mut distinct_ctors, &mut tmp_ctors);
                        }
                    }
                }
            }

            let neg_distinct = -(distinct_ctors.len() as isize);
            let score = (
                is_empty,
                query_non_wild,
                non_wild_rows,
                non_or_ctor_rows,
                is_finite,
                neg_distinct,
            );
            if score > best_score {
                best_score = score;
                best_col = c;
            }
        }
        best_col
    }

    /// Maranget `U(P, q)`：判断模式行 `query` 相对于无守卫模式矩阵 `matrix` 是否有用（可达）
    fn is_useful(
        &self,
        matrix: &PatternMatrix,
        query: &[DeconstructedPattern],
        col_types: &[Type],
        budget: &mut StepBudget,
    ) -> bool {
        if !budget.tick() {
            // 步数耗尽时保守返回 true（绝不误报冗余，也不挂死编译器/LSP）
            return true;
        }
        // 基本情况：0 列
        if query.is_empty() {
            return matrix.is_empty();
        }
        // 快速短路：任意列为空类型则不可能匹配任何值
        if col_types
            .iter()
            .any(|t| matches!(self.constructor_domain(t), ConstructorDomain::Empty))
        {
            return false;
        }
        // 快速短路：矩阵为空则必然可达
        if matrix.is_empty() {
            return true;
        }
        // 快速短路：矩阵中存在全通配符行则任何 query 都已被完全覆盖
        if matrix.has_all_wildcard_row() {
            return false;
        }

        // 列选择启发式：若最优列不在 0 号位，将其交换至 0 号位再进行特化/默认分裂
        let selected = self.select_column(matrix, col_types, Some(query));
        if selected != 0 {
            let swapped_matrix = matrix.swap_column_to_front(selected);
            let mut swapped_query = query.to_vec();
            swapped_query.swap(0, selected);
            let mut swapped_tys = col_types.to_vec();
            swapped_tys.swap(0, selected);
            return self.is_useful(&swapped_matrix, &swapped_query, &swapped_tys, budget);
        }

        let first = &query[0];
        let rest_query = &query[1..];
        let first_ty = &col_types[0];
        let rest_tys = &col_types[1..];

        match first {
            DeconstructedPattern::Or(alts) => {
                // 惰性 Or-pattern 拆分：仅在此列被选中时逐一测试备选分支
                let mut acc = matrix.clone();
                let mut any_useful = false;
                for alt in alts {
                    if budget.exhausted {
                        return true;
                    }
                    let mut alt_row = Vec::with_capacity(query.len());
                    alt_row.push(alt.clone());
                    alt_row.extend_from_slice(rest_query);
                    if self.is_useful(&acc, &alt_row, col_types, budget) {
                        any_useful = true;
                        acc.push_row(alt_row);
                    }
                }
                any_useful
            }
            DeconstructedPattern::Ctor { ctor, sub_patterns } => {
                let sub_tys = self.sub_types_for_ctor(first_ty, ctor);
                let mut new_query = Vec::with_capacity(sub_patterns.len() + rest_query.len());
                new_query.extend_from_slice(sub_patterns);
                new_query.extend_from_slice(rest_query);

                let mut new_tys = Vec::with_capacity(sub_tys.len() + rest_tys.len());
                new_tys.extend(sub_tys);
                new_tys.extend_from_slice(rest_tys);

                let spec = matrix.specialize(ctor);
                self.is_useful(&spec, &new_query, &new_tys, budget)
            }
            DeconstructedPattern::Wildcard => {
                let domain = self.constructor_domain(first_ty);
                match domain {
                    ConstructorDomain::Empty => false,
                    ConstructorDomain::Finite(all_ctors) => {
                        let present = matrix.head_constructors();
                        let is_complete = all_ctors
                            .iter()
                            .all(|(c, _)| present.iter().any(|p| p.matches(c)));

                        if is_complete {
                            for (ctor, sub_tys) in &all_ctors {
                                let arity = ctor.arity();
                                let mut new_query = Vec::with_capacity(arity + rest_query.len());
                                for _ in 0..arity {
                                    new_query.push(DeconstructedPattern::Wildcard);
                                }
                                new_query.extend_from_slice(rest_query);

                                let mut new_tys = Vec::with_capacity(sub_tys.len() + rest_tys.len());
                                new_tys.extend_from_slice(sub_tys);
                                new_tys.extend_from_slice(rest_tys);

                                let spec = matrix.specialize(ctor);
                                if self.is_useful(&spec, &new_query, &new_tys, budget) {
                                    return true;
                                }
                            }
                            false
                        } else {
                            let def = matrix.default_matrix();
                            self.is_useful(&def, rest_query, rest_tys, budget)
                        }
                    }
                    ConstructorDomain::Infinite | ConstructorDomain::Opaque => {
                        let def = matrix.default_matrix();
                        self.is_useful(&def, rest_query, rest_tys, budget)
                    }
                }
            }
        }
    }

    /// Maranget `I(P, n)`：计算未被矩阵 `matrix` 覆盖的缺失模式见证行（最多返回 `limit` 条）
    fn find_missing_witnesses(
        &self,
        matrix: &PatternMatrix,
        col_types: &[Type],
        limit: usize,
        budget: &mut StepBudget,
    ) -> Vec<Vec<Witness>> {
        if limit == 0 || !budget.tick() {
            return vec![];
        }
        if col_types.is_empty() {
            return if matrix.is_empty() {
                vec![vec![]]
            } else {
                vec![]
            };
        }
        // 快速短路：任意列为空类型则不可能存在缺失见证
        if col_types
            .iter()
            .any(|t| matches!(self.constructor_domain(t), ConstructorDomain::Empty))
        {
            return vec![];
        }
        // 快速短路：存在全通配符行则所有情况均已覆盖
        if matrix.has_all_wildcard_row() {
            return vec![];
        }
        // 快速短路：多列空矩阵直接生成单条紧凑全通配符行（避免 12+ 列空矩阵逐列展开）
        if matrix.is_empty() && col_types.len() > 1 {
            return vec![vec![Witness::Wildcard; col_types.len()]];
        }

        // 列选择启发式：将最约束的列交换到第 0 位，递归求见证后再换回原列位
        let selected = self.select_column(matrix, col_types, None);
        if selected != 0 {
            let swapped_matrix = matrix.swap_column_to_front(selected);
            let mut swapped_tys = col_types.to_vec();
            swapped_tys.swap(0, selected);
            let mut witnesses =
                self.find_missing_witnesses(&swapped_matrix, &swapped_tys, limit, budget);
            for w in &mut witnesses {
                if selected < w.len() {
                    w.swap(0, selected);
                }
            }
            return witnesses;
        }

        let first_ty = &col_types[0];
        let rest_tys = &col_types[1..];
        let domain = self.constructor_domain(first_ty);

        match domain {
            ConstructorDomain::Empty => vec![],
            ConstructorDomain::Infinite | ConstructorDomain::Opaque => {
                // 无限域或内层未实例化类型变量子列：签名永不完整，在默认矩阵 D(P) 上求剩余列见证并前置 `_`
                // （顶层 scrutinee 为 Unknown/Var 时的级联错误抑制在 check_deconstructed_exhaustiveness 入口处统一处理）
                let def = matrix.default_matrix();
                let rest_witnesses = self.find_missing_witnesses(&def, rest_tys, limit, budget);
                rest_witnesses
                    .into_iter()
                    .map(|rw| {
                        let mut combined = Vec::with_capacity(1 + rw.len());
                        combined.push(Witness::Wildcard);
                        combined.extend(rw);
                        combined
                    })
                    .collect()
            }
            ConstructorDomain::Finite(all_ctors) => {
                let present = matrix.head_constructors();
                let is_complete = all_ctors
                    .iter()
                    .all(|(c, _)| present.iter().any(|p| p.matches(c)));

                if is_complete {
                    let mut result = Vec::new();
                    for (ctor, sub_tys) in &all_ctors {
                        if result.len() >= limit || budget.exhausted {
                            break;
                        }
                        let arity = ctor.arity();
                        let mut new_tys = Vec::with_capacity(sub_tys.len() + rest_tys.len());
                        new_tys.extend_from_slice(sub_tys);
                        new_tys.extend_from_slice(rest_tys);

                        let spec = matrix.specialize(ctor);
                        let sub_witnesses = self.find_missing_witnesses(
                            &spec,
                            &new_tys,
                            limit - result.len(),
                            budget,
                        );
                        for mut w in sub_witnesses {
                            let rest_w = w.split_off(arity);
                            let head_w = Witness::Ctor {
                                ctor: ctor.clone(),
                                args: w,
                            };
                            let mut combined = Vec::with_capacity(1 + rest_w.len());
                            combined.push(head_w);
                            combined.extend(rest_w);
                            result.push(combined);
                            if result.len() >= limit {
                                break;
                            }
                        }
                    }
                    result
                } else {
                    let def = matrix.default_matrix();
                    let rest_witnesses = self.find_missing_witnesses(&def, rest_tys, limit, budget);
                    if rest_witnesses.is_empty() {
                        return vec![];
                    }

                    let missing_ctors: Vec<&Constructor> = all_ctors
                        .iter()
                        .filter(|(c, _)| !present.iter().any(|p| p.matches(c)))
                        .map(|(c, _)| c)
                        .collect();

                    let mut result = Vec::new();
                    if present.is_empty() && all_ctors.len() > 1 && col_types.len() > 1 {
                        for rw in rest_witnesses {
                            let mut combined = Vec::with_capacity(1 + rw.len());
                            combined.push(Witness::Wildcard);
                            combined.extend(rw);
                            result.push(combined);
                            if result.len() >= limit {
                                break;
                            }
                        }
                    } else {
                        for ctor in missing_ctors {
                            let head_w = Witness::Ctor {
                                ctor: ctor.clone(),
                                args: vec![Witness::Wildcard; ctor.arity()],
                            };
                            for rw in &rest_witnesses {
                                let mut combined = Vec::with_capacity(1 + rw.len());
                                combined.push(head_w.clone());
                                combined.extend(rw.iter().cloned());
                                result.push(combined);
                                if result.len() >= limit {
                                    break;
                                }
                            }
                            if result.len() >= limit {
                                break;
                            }
                        }
                    }
                    result
                }
            }
        }
    }
}

/// 检查规范化模式行列表的穷尽性与冗余性（供内部及未来 `Pattern::Or`/`Tuple`/`Range` 直接复用）
pub fn check_deconstructed_exhaustiveness(
    rows: &[DeconstructedPattern],
    scrutinee_type: &Type,
    custom_types: &HashMap<String, Type>,
    has_guard: &[bool],
) -> ExhaustivenessResult {
    let ctx = ExhaustivenessCtx::new(custom_types);
    let col_types = std::slice::from_ref(scrutinee_type);

    // 1. 逐 arm 检查有用性（冗余检测），仅将“无守卫”的 arm 累积进覆盖矩阵
    let mut covered_matrix = PatternMatrix::new();
    let mut redundant_arms = Vec::new();

    for (i, pat) in rows.iter().enumerate() {
        let query = std::slice::from_ref(pat);
        let mut arm_budget = StepBudget::new(MAX_USEFULNESS_STEPS);
        if !ctx.is_useful(&covered_matrix, query, col_types, &mut arm_budget) {
            redundant_arms.push(i);
        }
        let guarded = has_guard.get(i).copied().unwrap_or(false);
        if !guarded {
            covered_matrix.push_row(vec![pat.clone()]);
        }
    }

    // 2. 若顶层被匹配类型本身为 Unknown/未约束 Var（通常来自上游类型错误），跳过非穷尽报错以避免级联噪音
    if matches!(ctx.constructor_domain(scrutinee_type), ConstructorDomain::Opaque) {
        return ExhaustivenessResult {
            is_exhaustive: true,
            missing_patterns: vec![],
            redundant_arms,
        };
    }

    // 3. 对最终无守卫覆盖矩阵计算缺失模式见证（上限 MAX_WITNESSES，硬预算 MAX_USEFULNESS_STEPS）
    let mut witness_budget = StepBudget::new(MAX_USEFULNESS_STEPS);
    let witnesses =
        ctx.find_missing_witnesses(&covered_matrix, col_types, MAX_WITNESSES, &mut witness_budget);
    let missing_patterns: Vec<String> = witnesses
        .into_iter()
        .filter_map(|row| row.into_iter().next().map(|w| w.to_string()))
        .collect();

    ExhaustivenessResult {
        is_exhaustive: missing_patterns.is_empty(),
        missing_patterns,
        redundant_arms,
    }
}

/// 检查模式列表是否穷尽（无 guard）
pub fn check_exhaustiveness(
    patterns: &[&Pattern],
    scrutinee_type: &Type,
    custom_types: &HashMap<String, Type>,
) -> ExhaustivenessResult {
    check_exhaustiveness_with_guards(patterns, scrutinee_type, custom_types, &[])
}

/// 带 guard 信息的穷尽性与冗余性检查
/// `has_guard[i]` 为 true 表示第 i 个 arm 有 `if guard` 条件
pub fn check_exhaustiveness_with_guards(
    patterns: &[&Pattern],
    scrutinee_type: &Type,
    custom_types: &HashMap<String, Type>,
    has_guard: &[bool],
) -> ExhaustivenessResult {
    let ctx = ExhaustivenessCtx::new(custom_types);
    let deconstructed: Vec<DeconstructedPattern> = patterns
        .iter()
        .map(|p| ctx.deconstruct_pattern(p, scrutinee_type))
        .collect();
    check_deconstructed_exhaustiveness(&deconstructed, scrutinee_type, custom_types, has_guard)
}

/// 为未穷尽的 match 生成建议的错误信息
pub fn format_missing_patterns(missing: &[String]) -> String {
    if missing.len() == 1 {
        format!("非穷尽 match: 缺少模式 `{}`", missing[0])
    } else if missing.len() <= 3 {
        format!(
            "非穷尽 match: 缺少模式 {}",
            missing
                .iter()
                .map(|p| format!("`{}`", p))
                .collect::<Vec<_>>()
                .join(", ")
        )
    } else {
        format!(
            "非穷尽 match: 缺少 {} 个模式（{}, ...）",
            missing.len(),
            missing[..3]
                .iter()
                .map(|p| format!("`{}`", p))
                .collect::<Vec<_>>()
                .join(", ")
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::StructFieldPattern;
    use karte_diagnostics::Span;

    fn sp() -> Span {
        Span::dummy()
    }

    #[test]
    fn test_wildcard_is_exhaustive() {
        let pat = Pattern::Wildcard { span: sp() };
        let result = check_exhaustiveness(&[&pat], &Type::Bool, &HashMap::new());
        assert!(result.is_exhaustive);
        assert!(result.redundant_arms.is_empty());
    }

    #[test]
    fn test_bool_exhaustive() {
        let pat_true = Pattern::Boolean {
            value: true,
            span: sp(),
        };
        let pat_false = Pattern::Boolean {
            value: false,
            span: sp(),
        };
        let result = check_exhaustiveness(&[&pat_true, &pat_false], &Type::Bool, &HashMap::new());
        assert!(result.is_exhaustive);
        assert!(result.redundant_arms.is_empty());
    }

    #[test]
    fn test_bool_not_exhaustive() {
        let pat_true = Pattern::Boolean {
            value: true,
            span: sp(),
        };
        let result = check_exhaustiveness(&[&pat_true], &Type::Bool, &HashMap::new());
        assert!(!result.is_exhaustive);
        assert_eq!(result.missing_patterns, vec!["false"]);
    }

    #[test]
    fn test_enum_exhaustive() {
        let custom = HashMap::new();
        let ty = Type::sum(
            "Color".to_string(),
            vec![
                SumVariant::unit("Red".to_string()),
                SumVariant::unit("Green".to_string()),
                SumVariant::unit("Blue".to_string()),
            ],
        );

        let arms: Vec<Pattern> = vec![
            Pattern::Constructor {
                name: "Red".to_string(),
                args: vec![],
                span: sp(),
            },
            Pattern::Constructor {
                name: "Green".to_string(),
                args: vec![],
                span: sp(),
            },
            Pattern::Constructor {
                name: "Blue".to_string(),
                args: vec![],
                span: sp(),
            },
        ];

        let refs: Vec<&Pattern> = arms.iter().collect();
        let result = check_exhaustiveness(&refs, &ty, &custom);
        assert!(result.is_exhaustive);
        assert!(result.redundant_arms.is_empty());
    }

    #[test]
    fn test_enum_not_exhaustive() {
        let custom = HashMap::new();
        let ty = Type::sum(
            "Color".to_string(),
            vec![
                SumVariant::unit("Red".to_string()),
                SumVariant::unit("Green".to_string()),
                SumVariant::unit("Blue".to_string()),
            ],
        );

        let arms: Vec<Pattern> = vec![
            Pattern::Constructor {
                name: "Red".to_string(),
                args: vec![],
                span: sp(),
            },
            Pattern::Constructor {
                name: "Green".to_string(),
                args: vec![],
                span: sp(),
            },
        ];

        let refs: Vec<&Pattern> = arms.iter().collect();
        let result = check_exhaustiveness(&refs, &ty, &custom);
        assert!(!result.is_exhaustive);
        assert_eq!(result.missing_patterns, vec!["Blue"]);
    }

    #[test]
    fn test_redundant_arm_detection() {
        let pat_true = Pattern::Boolean {
            value: true,
            span: sp(),
        };
        let pat_false = Pattern::Boolean {
            value: false,
            span: sp(),
        };
        let pat_wildcard = Pattern::Wildcard { span: sp() };
        let result = check_exhaustiveness(
            &[&pat_true, &pat_false, &pat_wildcard],
            &Type::Bool,
            &HashMap::new(),
        );
        assert!(result.is_exhaustive);
        assert_eq!(result.redundant_arms, vec![2]);
    }

    #[test]
    fn test_number_without_wildcard_is_not_exhaustive() {
        let pat = Pattern::Number {
            value: 42,
            span: sp(),
        };
        let result = check_exhaustiveness(&[&pat], &Type::Number, &HashMap::new());
        assert!(
            !result.is_exhaustive,
            "match on number without wildcard must be non-exhaustive"
        );
        assert_eq!(result.missing_patterns, vec!["_"]);
    }

    #[test]
    fn test_number_wildcard_is_exhaustive() {
        let pat = Pattern::Number {
            value: 42,
            span: sp(),
        };
        let wildcard = Pattern::Wildcard { span: sp() };
        let result = check_exhaustiveness(&[&pat, &wildcard], &Type::Number, &HashMap::new());
        assert!(result.is_exhaustive);
        assert!(result.redundant_arms.is_empty());
    }

    #[test]
    fn test_option_exhaustive_with_some_none() {
        let option_ty = Type::option(Type::Number);
        let some_pat = Pattern::Constructor {
            name: "Some".to_string(),
            args: vec![Pattern::Wildcard { span: sp() }],
            span: sp(),
        };
        let none_pat = Pattern::Constructor {
            name: "None".to_string(),
            args: vec![],
            span: sp(),
        };

        let result = check_exhaustiveness(&[&some_pat, &none_pat], &option_ty, &HashMap::new());
        assert!(result.is_exhaustive);
        assert!(result.redundant_arms.is_empty());
    }

    #[test]
    fn test_option_non_exhaustive_only_some() {
        let option_ty = Type::option(Type::Number);
        let some_pat = Pattern::Constructor {
            name: "Some".to_string(),
            args: vec![Pattern::Wildcard { span: sp() }],
            span: sp(),
        };

        let result = check_exhaustiveness(&[&some_pat], &option_ty, &HashMap::new());
        assert!(!result.is_exhaustive);
        assert_eq!(result.missing_patterns, vec!["None"]);
    }

    #[test]
    fn test_maranget_nested_option_bool_missing_some_false() {
        let opt_bool = Type::option(Type::Bool);
        let some_true = Pattern::Constructor {
            name: "Some".to_string(),
            args: vec![Pattern::Boolean {
                value: true,
                span: sp(),
            }],
            span: sp(),
        };
        let none = Pattern::Constructor {
            name: "None".to_string(),
            args: vec![],
            span: sp(),
        };

        let result = check_exhaustiveness(&[&some_true, &none], &opt_bool, &HashMap::new());
        assert!(!result.is_exhaustive);
        assert_eq!(result.missing_patterns, vec!["Some(false)"]);
        assert!(result.redundant_arms.is_empty());

        // Adding Some(false) makes it exhaustive AND must NOT mark Some(false) redundant!
        let some_false = Pattern::Constructor {
            name: "Some".to_string(),
            args: vec![Pattern::Boolean {
                value: false,
                span: sp(),
            }],
            span: sp(),
        };
        let complete =
            check_exhaustiveness(&[&some_true, &some_false, &none], &opt_bool, &HashMap::new());
        assert!(complete.is_exhaustive);
        assert!(
            complete.redundant_arms.is_empty(),
            "Some(false) after Some(true) must NOT be redundant"
        );
    }

    #[test]
    fn test_maranget_deeply_nested_result_option_bool_and_color() {
        let color_ty = Type::sum(
            "Color".to_string(),
            vec![
                SumVariant::unit("Red".to_string()),
                SumVariant::unit("Green".to_string()),
                SumVariant::unit("Blue".to_string()),
            ],
        );
        let res_ty = Type::result(Type::option(Type::Bool), color_ty);

        let ok_some_true = Pattern::Constructor {
            name: "Ok".to_string(),
            args: vec![Pattern::Constructor {
                name: "Some".to_string(),
                args: vec![Pattern::Boolean {
                    value: true,
                    span: sp(),
                }],
                span: sp(),
            }],
            span: sp(),
        };
        let ok_none = Pattern::Constructor {
            name: "Ok".to_string(),
            args: vec![Pattern::Constructor {
                name: "None".to_string(),
                args: vec![],
                span: sp(),
            }],
            span: sp(),
        };
        let err_red = Pattern::Constructor {
            name: "Err".to_string(),
            args: vec![Pattern::Constructor {
                name: "Red".to_string(),
                args: vec![],
                span: sp(),
            }],
            span: sp(),
        };
        let err_green = Pattern::Constructor {
            name: "Err".to_string(),
            args: vec![Pattern::Constructor {
                name: "Green".to_string(),
                args: vec![],
                span: sp(),
            }],
            span: sp(),
        };

        let res = check_exhaustiveness(
            &[&ok_some_true, &ok_none, &err_red, &err_green],
            &res_ty,
            &HashMap::new(),
        );
        assert!(!res.is_exhaustive);
        assert_eq!(res.missing_patterns, vec!["Ok(Some(false))", "Err(Blue)"]);
        assert!(res.redundant_arms.is_empty());
    }

    #[test]
    fn test_maranget_struct_patterns_literal_vs_irrefutable() {
        let point_ty = Type::Struct {
            name: "Point".to_string(),
            fields: vec![
                StructField::new("x".to_string(), Type::Number),
                StructField::new("y".to_string(), Type::Number),
            ],
        };

        // Point { x: 0, y: 0 } is NOT exhaustive!
        let origin = Pattern::Struct {
            name: "Point".to_string(),
            fields: vec![
                StructFieldPattern {
                    field: "x".to_string(),
                    pattern: Box::new(Pattern::Number { value: 0, span: sp() }),
                    span: sp(),
                },
                StructFieldPattern {
                    field: "y".to_string(),
                    pattern: Box::new(Pattern::Number { value: 0, span: sp() }),
                    span: sp(),
                },
            ],
            rest: false,
            span: sp(),
        };
        let non_exh = check_exhaustiveness(&[&origin], &point_ty, &HashMap::new());
        assert!(!non_exh.is_exhaustive);
        assert_eq!(non_exh.missing_patterns, vec!["Point { x: _, y: _ }"]);

        // Point { x, y } IS exhaustive!
        let irrefutable = Pattern::Struct {
            name: "Point".to_string(),
            fields: vec![
                StructFieldPattern {
                    field: "x".to_string(),
                    pattern: Box::new(Pattern::Variable {
                        name: "x".to_string(),
                        span: sp(),
                    }),
                    span: sp(),
                },
                StructFieldPattern {
                    field: "y".to_string(),
                    pattern: Box::new(Pattern::Variable {
                        name: "y".to_string(),
                        span: sp(),
                    }),
                    span: sp(),
                },
            ],
            rest: false,
            span: sp(),
        };
        let exh = check_exhaustiveness(&[&origin, &irrefutable], &point_ty, &HashMap::new());
        assert!(exh.is_exhaustive);
        assert!(exh.redundant_arms.is_empty());

        // Reversing them flags Point { x: 0, y: 0 } as redundant!
        let red = check_exhaustiveness(&[&irrefutable, &origin], &point_ty, &HashMap::new());
        assert!(red.is_exhaustive);
        assert_eq!(red.redundant_arms, vec![1]);

        // Bool-field struct: exact missing witness Flags { a: false, b: false }
        let flags_ty = Type::Struct {
            name: "Flags".to_string(),
            fields: vec![
                StructField::new("a".to_string(), Type::Bool),
                StructField::new("b".to_string(), Type::Bool),
            ],
        };
        let mk_flags = |a: bool, b: bool| Pattern::Struct {
            name: "Flags".to_string(),
            fields: vec![
                StructFieldPattern {
                    field: "a".to_string(),
                    pattern: Box::new(Pattern::Boolean { value: a, span: sp() }),
                    span: sp(),
                },
                StructFieldPattern {
                    field: "b".to_string(),
                    pattern: Box::new(Pattern::Boolean { value: b, span: sp() }),
                    span: sp(),
                },
            ],
            rest: false,
            span: sp(),
        };
        let f_tt = mk_flags(true, true);
        let f_tf = mk_flags(true, false);
        let f_ft = mk_flags(false, true);
        let flags_res = check_exhaustiveness(&[&f_tt, &f_tf, &f_ft], &flags_ty, &HashMap::new());
        assert!(!flags_res.is_exhaustive);
        assert_eq!(
            flags_res.missing_patterns,
            vec!["Flags { a: false, b: false }"]
        );
    }

    #[test]
    fn test_maranget_guards_excluded_from_exhaustiveness_but_catch_redundancy() {
        let pat_true = Pattern::Boolean {
            value: true,
            span: sp(),
        };
        let pat_false = Pattern::Boolean {
            value: false,
            span: sp(),
        };
        let pat_wild = Pattern::Wildcard { span: sp() };

        // `true if cond => 1, false => 2` is NOT exhaustive (missing `true`)
        let res1 = check_exhaustiveness_with_guards(
            &[&pat_true, &pat_false],
            &Type::Bool,
            &HashMap::new(),
            &[true, false],
        );
        assert!(!res1.is_exhaustive);
        assert_eq!(res1.missing_patterns, vec!["true"]);
        assert!(res1.redundant_arms.is_empty());

        // `_ if cond => 1` on number is NOT exhaustive (missing `_`)
        let res2 = check_exhaustiveness_with_guards(
            &[&pat_wild],
            &Type::Number,
            &HashMap::new(),
            &[true],
        );
        assert!(!res2.is_exhaustive);
        assert_eq!(res2.missing_patterns, vec!["_"]);

        // `true if cond => 1, true => 2, false => 3, true => 4` -> arm 3 IS redundant!
        let res3 = check_exhaustiveness_with_guards(
            &[&pat_true, &pat_true, &pat_false, &pat_true],
            &Type::Bool,
            &HashMap::new(),
            &[true, false, false, false],
        );
        assert!(res3.is_exhaustive);
        assert_eq!(res3.redundant_arms, vec![3]);
    }

    #[test]
    fn test_maranget_tuple_and_or_deconstructed_readiness() {
        // Verify Tuple & Or support in PatternMatrix directly
        let tuple_ty = Type::Tuple(vec![Type::Bool, Type::Bool]);
        let rows = vec![
            DeconstructedPattern::Or(vec![
                DeconstructedPattern::ctor(
                    Constructor::Tuple(2),
                    vec![
                        DeconstructedPattern::ctor(Constructor::Bool(true), vec![]),
                        DeconstructedPattern::ctor(Constructor::Bool(true), vec![]),
                    ],
                ),
                DeconstructedPattern::ctor(
                    Constructor::Tuple(2),
                    vec![
                        DeconstructedPattern::ctor(Constructor::Bool(true), vec![]),
                        DeconstructedPattern::ctor(Constructor::Bool(false), vec![]),
                    ],
                ),
            ]),
            DeconstructedPattern::ctor(
                Constructor::Tuple(2),
                vec![
                    DeconstructedPattern::ctor(Constructor::Bool(false), vec![]),
                    DeconstructedPattern::ctor(Constructor::Bool(true), vec![]),
                ],
            ),
        ];
        let res = check_deconstructed_exhaustiveness(&rows, &tuple_ty, &HashMap::new(), &[]);
        assert!(!res.is_exhaustive);
        assert_eq!(res.missing_patterns, vec!["(false, false)"]);
    }

    #[test]
    fn test_maranget_generic_struct_with_opaque_field_still_checks_concrete_sibling_field() {
        let pair_ty = Type::Struct {
            name: "Pair".to_string(),
            fields: vec![
                StructField::new("first".to_string(), Type::Var(crate::types::TypeVar(0))),
                StructField::new("second".to_string(), Type::Bool),
            ],
        };
        let arm = Pattern::Struct {
            name: "Pair".to_string(),
            fields: vec![
                StructFieldPattern {
                    field: "first".to_string(),
                    pattern: Box::new(Pattern::Wildcard { span: sp() }),
                    span: sp(),
                },
                StructFieldPattern {
                    field: "second".to_string(),
                    pattern: Box::new(Pattern::Boolean {
                        value: true,
                        span: sp(),
                    }),
                    span: sp(),
                },
            ],
            rest: false,
            span: sp(),
        };
        let res = check_exhaustiveness(&[&arm], &pair_ty, &HashMap::new());
        assert!(!res.is_exhaustive);
        assert_eq!(res.missing_patterns, vec!["Pair { first: _, second: false }"]);
    }

    #[test]
    fn test_maranget_performance_wide_12_field_struct_nested_enums_and_lazy_or_patterns() {
        use std::time::Instant;

        let color_ty = Type::sum(
            "Color".to_string(),
            vec![
                SumVariant::unit("Red".to_string()),
                SumVariant::unit("Green".to_string()),
                SumVariant::unit("Blue".to_string()),
            ],
        );
        let opt_bool = Type::option(Type::Bool);

        // 12-field struct combining enums, nested Option<bool>, bools, and numbers
        let field_defs = vec![
            StructField::new("f0".to_string(), color_ty.clone()),
            StructField::new("f1".to_string(), opt_bool.clone()),
            StructField::new("f2".to_string(), Type::Bool),
            StructField::new("f3".to_string(), color_ty.clone()),
            StructField::new("f4".to_string(), Type::Bool),
            StructField::new("f5".to_string(), opt_bool.clone()),
            StructField::new("f6".to_string(), Type::Bool),
            StructField::new("f7".to_string(), color_ty.clone()),
            StructField::new("f8".to_string(), Type::Bool),
            StructField::new("f9".to_string(), Type::Bool),
            StructField::new("f10".to_string(), opt_bool.clone()),
            StructField::new("f11".to_string(), Type::Number),
        ];
        let field_names: Vec<String> = field_defs.iter().map(|f| f.name.clone()).collect();
        let wide_ty = Type::Struct {
            name: "WideConfig".to_string(),
            fields: field_defs,
        };
        let wide_ctor = Constructor::Struct {
            name: "WideConfig".to_string(),
            field_names,
        };

        let c_red = DeconstructedPattern::ctor(
            Constructor::EnumVariant {
                enum_name: "Color".to_string(),
                variant_name: "Red".to_string(),
                arity: 0,
            },
            vec![],
        );
        let c_green = DeconstructedPattern::ctor(
            Constructor::EnumVariant {
                enum_name: "Color".to_string(),
                variant_name: "Green".to_string(),
                arity: 0,
            },
            vec![],
        );
        let c_blue = DeconstructedPattern::ctor(
            Constructor::EnumVariant {
                enum_name: "Color".to_string(),
                variant_name: "Blue".to_string(),
                arity: 0,
            },
            vec![],
        );
        let some_true = DeconstructedPattern::ctor(
            Constructor::EnumVariant {
                enum_name: "Option".to_string(),
                variant_name: "Some".to_string(),
                arity: 1,
            },
            vec![DeconstructedPattern::ctor(Constructor::Bool(true), vec![])],
        );
        let some_false = DeconstructedPattern::ctor(
            Constructor::EnumVariant {
                enum_name: "Option".to_string(),
                variant_name: "Some".to_string(),
                arity: 1,
            },
            vec![DeconstructedPattern::ctor(Constructor::Bool(false), vec![])],
        );
        let none = DeconstructedPattern::ctor(
            Constructor::EnumVariant {
                enum_name: "Option".to_string(),
                variant_name: "None".to_string(),
                arity: 0,
            },
            vec![],
        );
        let p_true = DeconstructedPattern::ctor(Constructor::Bool(true), vec![]);
        let p_false = DeconstructedPattern::ctor(Constructor::Bool(false), vec![]);

        // Multi-branch Or patterns across multiple columns (would explode to 2^10+ rows if eagerly Cartesian-expanded!)
        let or_rg = DeconstructedPattern::Or(vec![c_red.clone(), c_green.clone()]);
        let or_opt_some = DeconstructedPattern::Or(vec![some_true.clone(), some_false.clone()]);
        let or_bool = DeconstructedPattern::Or(vec![p_true.clone(), p_false.clone()]);

        let start = Instant::now();

        // Case 1: Exhaustive wide 12-field struct using lazy Or-patterns across 10 columns
        let exhaustive_rows = vec![
            DeconstructedPattern::ctor(
                wide_ctor.clone(),
                vec![
                    or_rg.clone(),
                    or_opt_some.clone(),
                    or_bool.clone(),
                    DeconstructedPattern::Or(vec![c_red.clone(), c_green.clone(), c_blue.clone()]),
                    or_bool.clone(),
                    DeconstructedPattern::Or(vec![some_true.clone(), some_false.clone(), none.clone()]),
                    or_bool.clone(),
                    DeconstructedPattern::Wildcard,
                    or_bool.clone(),
                    or_bool.clone(),
                    DeconstructedPattern::Wildcard,
                    DeconstructedPattern::Wildcard,
                ],
            ),
            DeconstructedPattern::ctor(
                wide_ctor.clone(),
                vec![
                    c_blue.clone(),
                    DeconstructedPattern::Wildcard,
                    DeconstructedPattern::Wildcard,
                    DeconstructedPattern::Wildcard,
                    DeconstructedPattern::Wildcard,
                    DeconstructedPattern::Wildcard,
                    DeconstructedPattern::Wildcard,
                    DeconstructedPattern::Wildcard,
                    DeconstructedPattern::Wildcard,
                    DeconstructedPattern::Wildcard,
                    DeconstructedPattern::Wildcard,
                    DeconstructedPattern::Wildcard,
                ],
            ),
            DeconstructedPattern::ctor(
                wide_ctor.clone(),
                vec![
                    or_rg.clone(),
                    none.clone(),
                    DeconstructedPattern::Wildcard,
                    DeconstructedPattern::Wildcard,
                    DeconstructedPattern::Wildcard,
                    DeconstructedPattern::Wildcard,
                    DeconstructedPattern::Wildcard,
                    DeconstructedPattern::Wildcard,
                    DeconstructedPattern::Wildcard,
                    DeconstructedPattern::Wildcard,
                    DeconstructedPattern::Wildcard,
                    DeconstructedPattern::Wildcard,
                ],
            ),
        ];
        let res_exh =
            check_deconstructed_exhaustiveness(&exhaustive_rows, &wide_ty, &HashMap::new(), &[]);
        assert!(
            res_exh.is_exhaustive,
            "wide 12-field struct with Or-patterns should be exhaustive, missing: {:?}",
            res_exh.missing_patterns
        );

        // Case 2: Missing single nested case (`f1: None`) on wide 12-field struct (must report compact witness <= MAX_WITNESSES)
        let missing_rows = vec![exhaustive_rows[0].clone(), exhaustive_rows[1].clone()];
        let res_miss =
            check_deconstructed_exhaustiveness(&missing_rows, &wide_ty, &HashMap::new(), &[]);
        assert!(!res_miss.is_exhaustive);
        assert!(!res_miss.missing_patterns.is_empty());
        assert!(res_miss.missing_patterns.len() <= MAX_WITNESSES);

        // Case 3: Adversarial 20-column tuple of `true | false` Or-patterns (2^20 = 1,048,576 combinations if Cartesian-expanded!)
        let tuple20_ty = Type::Tuple(vec![Type::Bool; 20]);
        let adv_row = DeconstructedPattern::ctor(
            Constructor::Tuple(20),
            vec![or_bool.clone(); 20],
        );
        let adv_res =
            check_deconstructed_exhaustiveness(&[adv_row], &tuple20_ty, &HashMap::new(), &[]);
        assert!(adv_res.is_exhaustive);

        let elapsed = start.elapsed();
        assert!(
            elapsed.as_millis() < 50,
            "Maranget wide/nested/Or stress suite must finish in < 50ms even in debug mode, took {:?}",
            elapsed
        );
    }
}
