use crate::effects::EffectError;
use crate::types::{Type, TypeVar};
use karte_diagnostics::Span;
use std::fmt;

/// 类型检查错误
#[derive(Debug, Clone)]
pub enum TypeCheckError {
    UndefinedVariable {
        name: String,
        span: Span,
        /// 拼写建议（最相似的已定义变量名）
        suggestion: Option<String>,
    },
    TypeMismatch {
        expected: Type,
        found: Type,
        span: Span,
        context: Option<String>,
    },
    ArityMismatch {
        expected: usize,
        found: usize,
        span: Span,
    },
    NotCallable {
        found_type: Type,
        span: Span,
    },
    CannotInferType {
        span: Span,
    },
    InfiniteType {
        var: TypeVar,
        ty: Type,
        span: Span,
    },
    InvalidConstructor {
        name: String,
        span: Span,
    },
    InvalidPattern {
        message: String,
        span: Span,
    },
    EmptyMatch {
        span: Span,
    },
    MissingFields {
        struct_name: String,
        expected: usize,
        found: usize,
        missing: Vec<String>,
        span: Span,
    },
    UnknownField {
        struct_name: String,
        field_name: String,
        available_fields: Vec<String>,
        span: Span,
    },
    NotAStruct {
        name: String,
        span: Span,
    },
    UndefinedType {
        name: String,
        span: Span,
    },
    InvalidAssignmentTarget {
        span: Span,
    },
    ModuleInterfaceUnavailable {
        module: String,
        span: Span,
    },
    UndefinedModuleSymbol {
        module: String,
        symbol: String,
        span: Span,
    },
    IndexOutOfBounds {
        index: i64,
        length: i64,
        span: Span,
    },
    DuplicateFunctionDefinition {
        name: String,
        span: Span,
    },
    /// 函数参数名重复
    DuplicateParameterName {
        name: String,
        span: Span,
    },
    /// 内建函数使用错误
    BuiltinFunctionError {
        function: String,
        message: String,
        span: Span,
    },
    InvalidMainReturnType {
        found: Type,
        span: Span,
    },
    /// match 表达式非穷尽
    NonExhaustiveMatch {
        missing_patterns: Vec<String>,
        span: Span,
    },
    /// 不可达代码（在 return/break/continue 后的代码）
    UnreachableCode {
        after_control_flow: String,
        span: Span,
    },
    /// 非法控制流（例如循环外的 break/continue 或函数外的 return）
    InvalidControlFlow {
        keyword: String,
        message: String,
        span: Span,
    },
    /// 代数效应系统错误（行不匹配、未处理效应、multi-shot resume、kernel 效应等）
    EffectError {
        error: EffectError,
        span: Span,
    },
}

impl fmt::Display for TypeCheckError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TypeCheckError::UndefinedVariable { name, suggestion, .. } => {
                if let Some(s) = suggestion {
                    write!(f, "未定义的变量: {} (你是否想输入 '{}'?)", name, s)
                } else {
                    write!(f, "未定义的变量: {}", name)
                }
            }
            TypeCheckError::TypeMismatch {
                expected, found, context, ..
            } => {
                let suggestion = generate_type_suggestion(expected, found);
                if let Some(ctx) = context {
                    if let Some(sug) = suggestion {
                        write!(f, "类型不匹配: 期望 `{}`, 实际 `{}` ({})\n  提示: {}", expected, found, ctx, sug)
                    } else {
                        write!(f, "类型不匹配: 期望 `{}`, 实际 `{}` ({})", expected, found, ctx)
                    }
                } else {
                    if let Some(sug) = suggestion {
                        write!(f, "类型不匹配: 期望 `{}`, 实际 `{}`\n  提示: {}", expected, found, sug)
                    } else {
                        write!(f, "类型不匹配: 期望 `{}`, 实际 `{}`", expected, found)
                    }
                }
            }
            TypeCheckError::ArityMismatch {
                expected, found, ..
            } => {
                write!(
                    f,
                    "参数数量不匹配: 期望 {} 个参数, 实际 {} 个",
                    expected, found
                )
            }
            TypeCheckError::NotCallable { found_type, .. } => {
                write!(f, "无法调用类型为 `{}` 的值（只有函数和闭包可以被调用）", found_type)
            }
            TypeCheckError::CannotInferType { .. } => {
                write!(f, "无法推断类型，请添加类型标注")
            }
            TypeCheckError::InfiniteType { .. } => {
                write!(f, "无限类型：表达式的类型依赖于自身，请检查是否存在递归类型定义")
            }
            TypeCheckError::InvalidConstructor { name, .. } => {
                write!(f, "无效的构造器: `{}`（请检查构造器名称是否正确）", name)
            }
            TypeCheckError::InvalidPattern { message, .. } => {
                write!(f, "无效的模式: {}", message)
            }
            TypeCheckError::EmptyMatch { .. } => {
                write!(f, "空的 match 表达式，至少需要一个分支")
            }
            TypeCheckError::MissingFields {
                struct_name,
                expected,
                found,
                missing,
                ..
            } => {
                if missing.is_empty() {
                    write!(
                        f,
                        "结构体 `{}` 缺少字段: 期望 {} 个字段, 实际 {} 个",
                        struct_name, expected, found
                    )
                } else {
                    write!(
                        f,
                        "结构体 `{}` 缺少字段: {}（期望 {} 个字段, 实际 {} 个）",
                        struct_name, missing.join(", "), expected, found
                    )
                }
            }
            TypeCheckError::UnknownField {
                struct_name,
                field_name,
                available_fields,
                ..
            } => {
                // 尝试提供拼写建议
                let suggestion = available_fields.iter()
                    .filter_map(|f| {
                        let dist = levenshtein(field_name, f);
                        if dist > 0 && dist <= (field_name.len() / 2).max(2) {
                            Some((f.clone(), dist))
                        } else {
                            None
                        }
                    })
                    .min_by_key(|(_, d)| *d)
                    .map(|(s, _)| s);

                if let Some(sug) = suggestion {
                    write!(f, "结构体 `{}` 中不存在字段 `{}`。你是否想输入 '{}'?", struct_name, field_name, sug)
                } else if available_fields.is_empty() {
                    write!(f, "结构体 `{}` 中不存在字段 `{}`", struct_name, field_name)
                } else {
                    write!(f, "结构体 `{}` 中不存在字段 `{}`。可用字段: {}", struct_name, field_name, available_fields.join(", "))
                }
            }
            TypeCheckError::NotAStruct { name, .. } => {
                write!(f, "`{}` 不是结构体类型，无法使用构造器语法", name)
            }
            TypeCheckError::UndefinedType { name, .. } => {
                write!(f, "未定义的类型: `{}`（请检查类型名称是否正确）", name)
            }
            TypeCheckError::InvalidAssignmentTarget { .. } => {
                write!(f, "无效的赋值目标（只能对变量或结构体字段赋值）")
            }
            TypeCheckError::ModuleInterfaceUnavailable { module, .. } => {
                write!(
                    f,
                    "模块 `{}` 在当前编译单元中不可用",
                    module
                )
            }
            TypeCheckError::UndefinedModuleSymbol { module, symbol, .. } => {
                write!(f, "模块 `{}` 未导出 `{}`", module, symbol)
            }
            TypeCheckError::DuplicateFunctionDefinition { name, .. } => {
                write!(f, "重复的函数定义: `{}`（此名称已在此作用域中定义）", name)
            }
            TypeCheckError::DuplicateParameterName { name, .. } => {
                write!(f, "重复的参数名: `{}`", name)
            }
            TypeCheckError::IndexOutOfBounds { index, length, .. } => {
                write!(f, "索引 {} 超出范围（数组长度为 {}）", index, length)
            }
            TypeCheckError::BuiltinFunctionError { function, message, .. } => {
                write!(f, "内置函数 `{}`: {}", function, message)
            }
            TypeCheckError::InvalidMainReturnType { found, .. } => {
                write!(f, "main 函数的返回类型不能是 `{}`，该类型无法作为退出码返回", found)
            }
            TypeCheckError::NonExhaustiveMatch { missing_patterns, .. } => {
                if missing_patterns.len() == 1 {
                    write!(f, "非穷尽 match: 缺少模式 `{}`", missing_patterns[0])
                } else if missing_patterns.len() <= 3 {
                    write!(
                        f,
                        "非穷尽 match: 缺少模式 {}",
                        missing_patterns
                            .iter()
                            .map(|p| format!("`{}`", p))
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                } else {
                    write!(
                        f,
                        "非穷尽 match: 缺少 {} 个模式（{}, ...）",
                        missing_patterns.len(),
                        missing_patterns[..3]
                            .iter()
                            .map(|p| format!("`{}`", p))
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                }
            }
            TypeCheckError::UnreachableCode { after_control_flow, .. } => {
                write!(f, "不可达代码: {} 后的代码永远不会执行", after_control_flow)
            }
            TypeCheckError::InvalidControlFlow { message, .. } => {
                write!(f, "非法控制流: {}", message)
            }
            TypeCheckError::EffectError { error, .. } => {
                write!(f, "效应错误: {}", error)
            }
        }
    }
}

/// Levenshtein 编辑距离（用于拼写建议）
fn levenshtein(a: &str, b: &str) -> usize {
    let a_len = a.chars().count();
    let b_len = b.chars().count();
    if a_len == 0 { return b_len; }
    if b_len == 0 { return a_len; }

    let mut matrix = vec![vec![0; b_len + 1]; a_len + 1];
    for (i, row) in matrix.iter_mut().enumerate() {
        row[0] = i;
    }
    for j in 0..=b_len {
        matrix[0][j] = j;
    }
    for (i, a_char) in a.chars().enumerate() {
        for (j, b_char) in b.chars().enumerate() {
            let cost = if a_char == b_char { 0 } else { 1 };
            matrix[i + 1][j + 1] = (matrix[i][j + 1] + 1)
                .min(matrix[i + 1][j] + 1)
                .min(matrix[i][j] + cost);
        }
    }
    matrix[a_len][b_len]
}

impl TypeCheckError {
    pub fn span(&self) -> Span {
        match self {
            TypeCheckError::UndefinedVariable { span, .. } => *span,
            | TypeCheckError::TypeMismatch { span, .. }
            | TypeCheckError::ArityMismatch { span, .. }
            | TypeCheckError::NotCallable { span, .. }
            | TypeCheckError::CannotInferType { span }
            | TypeCheckError::InfiniteType { span, .. }
            | TypeCheckError::InvalidConstructor { span, .. }
            | TypeCheckError::InvalidPattern { span, .. }
            | TypeCheckError::EmptyMatch { span }
            | TypeCheckError::MissingFields { span, .. }
            | TypeCheckError::UnknownField { span, .. }
            | TypeCheckError::NotAStruct { span, .. }
            | TypeCheckError::UndefinedType { span, .. }
            | TypeCheckError::InvalidAssignmentTarget { span }
            | TypeCheckError::ModuleInterfaceUnavailable { span, .. }
            | TypeCheckError::UndefinedModuleSymbol { span, .. }
            | TypeCheckError::DuplicateFunctionDefinition { span, .. }
            | TypeCheckError::DuplicateParameterName { span, .. }
            | TypeCheckError::IndexOutOfBounds { span, .. }
            | TypeCheckError::BuiltinFunctionError { span, .. }
            | TypeCheckError::InvalidMainReturnType { span, .. }
            | TypeCheckError::NonExhaustiveMatch { span, .. }
            | TypeCheckError::UnreachableCode { span, .. }
            | TypeCheckError::InvalidControlFlow { span, .. }
            | TypeCheckError::EffectError { span, .. } => *span,
        }
    }

    /// 获取错误代码
    pub fn error_code(&self) -> &'static str {
        match self {
            TypeCheckError::TypeMismatch { .. } => "E001",
            TypeCheckError::UndefinedVariable { .. } => "E002",
            TypeCheckError::ArityMismatch { .. } => "E003",
            TypeCheckError::DuplicateFunctionDefinition { .. } => "E004",
            TypeCheckError::DuplicateParameterName { .. } => "E005",
            TypeCheckError::MissingFields { .. } => "E006",
            TypeCheckError::UnknownField { .. } => "E007",
            TypeCheckError::NotAStruct { .. } => "E008",
            TypeCheckError::NonExhaustiveMatch { .. } => "E009",
            TypeCheckError::EmptyMatch { .. } => "E010",
            TypeCheckError::InvalidPattern { .. } => "E011",
            TypeCheckError::InvalidConstructor { .. } => "E012",
            TypeCheckError::NotCallable { .. } => "E013",
            TypeCheckError::InfiniteType { .. } => "E014",
            TypeCheckError::InvalidMainReturnType { .. } => "E015",
            TypeCheckError::UndefinedType { .. } => "E016",
            TypeCheckError::InvalidAssignmentTarget { .. } => "E017",
            TypeCheckError::ModuleInterfaceUnavailable { .. } => "E018",
            TypeCheckError::UndefinedModuleSymbol { .. } => "E019",
            TypeCheckError::BuiltinFunctionError { .. } => "E020",
            TypeCheckError::IndexOutOfBounds { .. } => "E021",
            TypeCheckError::CannotInferType { .. } => "E022",
            TypeCheckError::UnreachableCode { .. } => "E023",
            TypeCheckError::InvalidControlFlow { .. } => "E024",
            TypeCheckError::EffectError { .. } => "E025",
        }
    }
}

/// 根据期望类型和实际类型生成智能建议
fn generate_type_suggestion(expected: &Type, found: &Type) -> Option<String> {
    match (expected, found) {
        // number vs bool: 可能是条件表达式忘记比较
        (Type::Number, Type::Bool) => {
            Some("布尔值不能用作数字，你可能需要添加比较运算符".to_string())
        }
        (Type::Bool, Type::Number) => {
            Some("数字不能用作布尔值，你可能需要比较运算符（如 == 0, > 0）".to_string())
        }
        // number vs string: 可能是字面量类型错误
        (Type::Number, Type::String) => {
            Some("字符串不能用作数字，请检查是否需要类型转换".to_string())
        }
        (Type::String, Type::Number) => {
            Some("数字不能用作字符串，如需转换为字符串请使用相关的转换函数".to_string())
        }
        // Unit vs 其他类型: 可能是缺少返回值
        (Type::Unit, other) => {
            Some(format!("表达式返回了 `{}`，但你期望的是空类型（Unit）。如果你需要返回值，请在函数末尾添加表达式", other))
        }
        (other, Type::Unit) => {
            Some(format!("表达式返回了空类型（Unit），但你期望的是 `{}`。可能缺少返回值", other))
        }
        // 函数类型 vs 非函数: 可能忘记调用
        (Type::Function { .. }, _) => {
            Some("表达式是一个函数，你可能忘记调用它（添加参数列表）".to_string())
        }
        (_, Type::Function { .. }) => {
            Some("这里需要一个值，但你提供了一个函数。你是否忘记调用它？".to_string())
        }
        // 闭包类型 vs 非闭包
        (Type::Closure { .. }, _) => {
            Some("表达式是一个闭包，你可能忘记调用它（添加参数列表）".to_string())
        }
        (_, Type::Closure { .. }) => {
            Some("这里需要一个值，但你提供了一个闭包。你是否忘记调用它？".to_string())
        }
        // 引用 vs 内部类型
        (Type::Reference { inner }, found) if inner.as_ref() == found => {
            Some("你可能需要使用取地址运算符 `&` 来创建引用".to_string())
        }
        (found, Type::Reference { inner }) if inner.as_ref() == found => {
            Some("你可能需要使用解引用运算符 `*` 来获取引用中的值".to_string())
        }
        // 数组 vs 元素类型
        (Type::Array { element }, found) if element.as_ref() == found => {
            Some("你需要将值放入数组中，使用 `[value]` 语法".to_string())
        }
        // 元组相关
        (Type::Tuple(expected_types), Type::Tuple(found_types)) if expected_types.len() != found_types.len() => {
            Some(format!("元组长度不匹配: 期望 {} 个元素, 实际 {} 个元素", expected_types.len(), found_types.len()))
        }
        _ => None,
    }
}
