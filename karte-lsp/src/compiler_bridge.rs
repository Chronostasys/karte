// 编译器桥接
//
// 负责与 Karte 编译器集成，提供语法分析、类型检查和诊断功能
// 增强版：支持多文件项目模式 (karte.mod.toml + std)、One-shot 代数效应、泛型签名、浮点类型、
// 悬停信息、跨文件跳转定义、智能补全、标识符引用收集

use crate::call_graph::CallGraph;
use crate::position::SourceIndex;
use karte_diagnostics::Span;
use karte_hir::effects::EffectRow;
use karte_hir::type_checker::{
    type_check_for_lsp_with_context, ExternalFunctionSignature, ExternalModuleInterface,
    ExternalStructField, ExternalStructSignature, FunctionSignature,
};
use karte_hir::types::Type;
use karte_hir::ModuleContext;
use karte_lexer::Lexer;
use karte_module_system::ModuleGraph;
use karte_parser::{ImportDecl, ImportSpecifier, ParsedProgram, Parser, ParserMode};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use tower_lsp::lsp_types::{Location, Position, Range, SignatureHelp, Url};

/// 符号信息
#[derive(Debug, Clone)]
pub struct SymbolInfo {
    pub name: String,
    pub kind: KarteSymbolKind,
    pub span: Span,
    pub type_signature: Option<String>,
    /// 精确的名称范围（只覆盖符号名，用于 selection_range）
    pub name_span: Option<Span>,
}

/// 符号类型
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KarteSymbolKind {
    Function,
    Variable,
    Parameter,
    Type,
    Enum,
    Struct,
    EnumVariant,
    Module,
    Effect,
    EffectOperation,
}

/// 跨文件跳转目标与悬停提示信息
#[derive(Debug, Clone)]
pub struct ExternalLocation {
    pub uri: Url,
    pub range: Range,
    pub hover_text: Option<String>,
    /// 目标模块名（供跨文件 rename / references 使用）
    pub module_name: Option<String>,
    /// 目标符号名（供跨文件 rename / references 使用）
    pub symbol_name: Option<String>,
}

/// 来自其他模块的外部符号定义
#[derive(Debug, Clone)]
pub struct ExternalSymbolInfo {
    pub module_name: String,
    pub name: String,
    pub kind: KarteSymbolKind,
    pub uri: Url,
    pub range: Range,
    pub name_range: Range,
    pub type_signature: Option<String>,
}

/// 重命名目标元数据（由 `prepare_rename` 返回，供同文件与跨文件 `rename` 使用）
#[derive(Debug, Clone)]
pub struct RenameTarget {
    pub name: String,
    pub local_def_key: Option<(usize, usize)>,
    pub external_location: Option<ExternalLocation>,
    pub cursor_range: Range,
}

/// 未显式标注类型的 `let` / `let mut` 绑定推断类型提示
#[derive(Debug, Clone)]
pub struct LetBindingHint {
    /// 绑定变量名结束位置的字节偏移（例如 `let doubled = ...` 中 `doubled` 之后的偏移）
    pub end_offset: usize,
    /// 推断出的简洁类型字符串（如 `"number"`, `"f64"`, `"string"`, `"bool"`）
    pub type_label: String,
}

/// 函数调用实参的参数名提示（如 `safe_div(a: 10, b: 0)`）
#[derive(Debug, Clone)]
pub struct CallParamHint {
    /// 实参表达式起始字节偏移
    pub offset: usize,
    /// 参数名称（如 `"a"`, `"b"`）
    pub param_name: String,
}

/// 函数声明的显式标注与推断信息（供智能 CodeLens 判断是否需要展示 `inferred: ...`）
#[derive(Debug, Clone)]
pub struct FunctionInferenceInfo {
    pub span: Span,
    pub has_explicit_return_type: bool,
    pub has_explicit_effects: bool,
    pub inferred_return_type: Option<String>,
    pub inferred_effects: Option<EffectRow>,
}

/// 编译分析结果
#[derive(Debug, Clone)]
pub struct AnalysisResult {
    pub parser_mode: ParserMode,
    pub module_name: Option<String>,
    pub diagnostics: Vec<LspDiagnostic>,
    pub symbols: Vec<SymbolInfo>,
    /// 标识符使用位置 (start,end) -> 定义位置 (start,end)（支持 go-to-definition 和 find-references）
    pub identifier_uses: HashMap<(usize, usize), (usize, usize)>,
    /// 定义位置 (start,end) -> 名称（反向映射，用于 find-references）
    pub definition_names: HashMap<(usize, usize), String>,
    /// 标识符/字面量位置 -> 类型字符串
    pub identifier_type_strings: HashMap<(usize, usize), String>,
    /// 标识符位置 -> 结构化推断类型（供 `goto_type_definition` 与闭包 `signature_help` 使用）
    pub identifier_types: HashMap<(usize, usize), Type>,
    /// `let` 绑定位置 -> 结构化推断类型（供 `goto_type_definition` 使用）
    pub let_types: HashMap<(usize, usize), Type>,
    /// 精确 span -> 悬停文本（如 `perform Ask.get_config()` 中的效应名与操作名）
    pub span_hovers: HashMap<(usize, usize), String>,
    /// 效应名 -> 声明 span
    pub effect_defs: HashMap<String, Span>,
    /// (效应名, 操作名) -> 操作声明 span
    pub effect_op_defs: HashMap<(String, String), Span>,
    /// 效应名 -> 签名文本
    pub effect_sigs: HashMap<String, String>,
    /// (效应名, 操作名) -> 签名文本
    pub effect_op_sigs: HashMap<(String, String), String>,
    /// 跨文件引用 span -> 目标文件位置与悬停文本
    pub external_definitions: HashMap<(usize, usize), ExternalLocation>,
    /// 当前文档可见的外部导入/prelude 符号（供补全与签名提示使用）
    pub imported_symbols: Vec<ExternalSymbolInfo>,
    /// 项目与 `std.*` 中全部可发现的外部符号（供 auto-import quick-fix 与跨文件类型跳转使用）
    pub project_symbols: HashMap<(String, String), ExternalSymbolInfo>,
    /// 未显式标注类型的 `let` / `let mut` 绑定推断类型 inlay hints
    pub let_hints: Vec<LetBindingHint>,
    /// 函数调用实参的参数名 inlay hints
    pub param_hints: Vec<CallParamHint>,
    /// 函数声明 span -> 显式标注与推断结果（供智能 CodeLens 决定是否展示 `inferred: ...`）
    pub function_inferences: HashMap<(usize, usize), FunctionInferenceInfo>,
    /// 基于 AST 构建的真实调用图（供 Call Hierarchy 使用）
    pub call_graph: CallGraph,
    /// 字段访问属性名的精确 span（供全量 semantic tokens 高亮 PROPERTY）
    pub field_access_spans: Vec<Span>,
    /// 赋值目标标识符 span（供 semantic tokens 标记 MODIFICATION modifier）
    pub assignment_target_spans: HashSet<(usize, usize)>,
    /// 函数调用点被调标识符 span（供 semantic tokens 高亮 FUNCTION）
    pub call_callee_spans: HashSet<(usize, usize)>,
}

impl Default for AnalysisResult {
    fn default() -> Self {
        Self {
            parser_mode: ParserMode::Script,
            module_name: None,
            diagnostics: Vec::new(),
            symbols: Vec::new(),
            identifier_uses: HashMap::new(),
            definition_names: HashMap::new(),
            identifier_type_strings: HashMap::new(),
            identifier_types: HashMap::new(),
            let_types: HashMap::new(),
            span_hovers: HashMap::new(),
            effect_defs: HashMap::new(),
            effect_op_defs: HashMap::new(),
            effect_sigs: HashMap::new(),
            effect_op_sigs: HashMap::new(),
            external_definitions: HashMap::new(),
            imported_symbols: Vec::new(),
            project_symbols: HashMap::new(),
            let_hints: Vec::new(),
            param_hints: Vec::new(),
            function_inferences: HashMap::new(),
            call_graph: CallGraph::default(),
            field_access_spans: Vec::new(),
            assignment_target_spans: HashSet::new(),
            call_callee_spans: HashSet::new(),
        }
    }
}

/// 补全项
#[derive(Debug, Clone)]
pub struct KarteCompletionItem {
    pub label: String,
    pub kind: KarteCompletionKind,
    pub detail: Option<String>,
    pub insert_text: Option<String>,
}

/// 补全项类型
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KarteCompletionKind {
    Keyword,
    Function,
    Variable,
    Class,
    Enum,
    Struct,
    EnumVariant,
    Module,
    Field,
    Snippet,
    Interface,
    Method,
}

/// LSP 诊断信息
#[derive(Debug, Clone)]
pub struct LspDiagnostic {
    pub range: Range,
    pub message: String,
    pub severity: KarteDiagnosticSeverity,
    pub help: Option<String>,
    /// 错误代码 (如 "E001", "E002" 等)
    pub code: Option<String>,
    /// 是否标记为 `DiagnosticTag::UNNECESSARY`（用于未使用变量/函数柔化淡显）
    pub unnecessary: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KarteDiagnosticSeverity {
    Error,
    Warning,
    Information,
    Hint,
}

/// 名称到定义位置的简单环境（用于标识符引用解析）
/// 使用 (start, end) 作为位置标识符
#[derive(Debug, Clone, Default)]
struct NameEnv {
    /// 各作用域层：index 0 是最内层
    scopes: Vec<HashMap<String, (usize, usize)>>,
}

impl NameEnv {
    fn new() -> Self {
        Self { scopes: vec![HashMap::new()] }
    }

    fn push_scope(&mut self) {
        self.scopes.push(HashMap::new());
    }

    fn pop_scope(&mut self) {
        if self.scopes.len() > 1 {
            self.scopes.pop();
        }
    }

    fn insert(&mut self, name: &str, pos: (usize, usize)) {
        if let Some(scope) = self.scopes.last_mut() {
            scope.insert(name.to_string(), pos);
        }
    }

    fn lookup(&self, name: &str) -> Option<(usize, usize)> {
        for scope in self.scopes.iter().rev() {
            if let Some(pos) = scope.get(name) {
                return Some(*pos);
            }
        }
        None
    }
}

/// 单个文档的完整分析结果（源码快照 + UTF-16 位置索引 + 符号/类型/引用/调用图信息）
#[derive(Debug, Clone)]
pub struct DocumentAnalysis {
    pub source: String,
    pub source_index: SourceIndex,
    pub result: AnalysisResult,
}

impl DocumentAnalysis {
    /// 获取分析结果引用
    pub fn result(&self) -> &AnalysisResult {
        &self.result
    }

    /// 查找指定位置的悬停信息，返回 (类型字符串, 精确 UTF-16 范围)
    pub fn get_hover_info(&self, position: Position) -> Option<(String, Range)> {
        let source = &self.source;
        let idx = &self.source_index;
        let result = &self.result;
        let offset = idx.position_to_offset(source, position);

        // 1. 最精确：显式记录的 span hover（如 perform/handle 中的效应名与操作名）
        if let Some((&(start, end), hover_text)) = result
            .span_hovers
            .iter()
            .filter(|(&(start, end), _)| offset >= start && offset <= end)
            .min_by_key(|(&(start, end), _)| end.saturating_sub(start))
        {
            let range = idx.span_to_range(source, Span::new(start, end));
            return Some((hover_text.clone(), range));
        }

        // 2. 跨文件符号引用 hover（如导入的外部函数/结构体/效应）
        if let Some((&(start, end), ext)) = result
            .external_definitions
            .iter()
            .filter(|(&(start, end), ext)| {
                offset >= start && offset <= end && ext.hover_text.is_some()
            })
            .min_by_key(|(&(start, end), _)| end.saturating_sub(start))
        {
            if let Some(hover_text) = &ext.hover_text {
                let range = idx.span_to_range(source, Span::new(start, end));
                return Some((hover_text.clone(), range));
            }
        }

        // 3. 精确的标识符/浮点字面量类型信息（避免外层函数体的宽 span 抢先吞掉函数体内的变量）
        if let Some((&(start, end), type_str)) = result
            .identifier_type_strings
            .iter()
            .filter(|(&(start, end), _)| offset >= start && offset <= end)
            .min_by_key(|(&(start, end), _)| end.saturating_sub(start))
        {
            let range = idx.span_to_range(source, Span::new(start, end));
            // 若该标识符指向某个本地定义的函数符号，优先显示包含泛型与效应行的完整签名
            if let Some(&def_pos) = result.identifier_uses.get(&(start, end)) {
                if let Some(sym) = result.symbols.iter().find(|s| {
                    s.kind == KarteSymbolKind::Function
                        && s.span.start == def_pos.0
                        && s.span.end == def_pos.1
                }) {
                    if let Some(sig) = &sym.type_signature {
                        let mut hover_text = format_symbol_hover(sym, sig);
                        if let Some(doc) = Self::extract_doc_comment(source, sym.span.start) {
                            hover_text = format!("{}\n\n{}", hover_text, doc);
                        }
                        return Some((hover_text, range));
                    }
                }
            }
            if let Some(binding_name) = result.definition_names.get(&(start, end)) {
                return Some((format!("{}: {}", binding_name, type_str), range));
            }
            return Some((format!(": {}", type_str), range));
        }

        // 3b. 标识符引用回退（如泛型函数调用点 `id(42)` 中 callee 未进入 expr_types，通过 identifier_uses 解析到完整签名）
        if let Some((&(start, end), &def_pos)) = result
            .identifier_uses
            .iter()
            .filter(|(&(start, end), _)| offset >= start && offset <= end)
            .min_by_key(|(&(start, end), _)| end.saturating_sub(start))
        {
            if let Some(sym) = result
                .symbols
                .iter()
                .find(|s| s.span.start == def_pos.0 && s.span.end == def_pos.1)
            {
                if let Some(sig) = &sym.type_signature {
                    let range = idx.span_to_range(source, Span::new(start, end));
                    let mut hover_text = format_symbol_hover(sym, sig);
                    if let Some(doc) = Self::extract_doc_comment(source, sym.span.start) {
                        hover_text = format!("{}\n\n{}", hover_text, doc);
                    }
                    return Some((hover_text, range));
                }
            }
        }

        // 4. 回退：优先匹配符号精确 `name_span`，其次仅匹配声明首行（绝不让多行 `let ppm = handle (...)` 或函数体吞掉内部悬停！）
        if let Some(sym) = result
            .symbols
            .iter()
            .filter_map(|sym| {
                sym.type_signature.as_ref()?;
                let ns = sym.name_span?;
                if offset >= ns.start && offset <= ns.end {
                    Some((sym, ns))
                } else {
                    None
                }
            })
            .min_by_key(|(_, ns)| ns.end.saturating_sub(ns.start))
            .map(|(sym, _)| sym)
        {
            if let Some(sig) = &sym.type_signature {
                let range = idx.span_to_range(source, sym.name_span.unwrap_or(sym.span));
                let doc_comment = Self::extract_doc_comment(source, sym.span.start);
                let mut hover_text = format_symbol_hover(sym, sig);
                if let Some(doc) = doc_comment {
                    hover_text = format!("{}\n\n{}", hover_text, doc);
                }
                return Some((hover_text, range));
            }
        }

        let cursor_line = idx.offset_to_position(source, offset).line;
        if let Some(sym) = result
            .symbols
            .iter()
            .filter(|sym| {
                if sym.type_signature.is_none()
                    || offset < sym.span.start
                    || offset > sym.span.end
                {
                    return false;
                }
                let start_line = idx.offset_to_position(source, sym.span.start).line;
                cursor_line == start_line
            })
            .min_by_key(|sym| sym.span.end.saturating_sub(sym.span.start))
        {
            if let Some(sig) = &sym.type_signature {
                let range = idx.span_to_range(source, sym.name_span.unwrap_or(sym.span));
                let doc_comment = Self::extract_doc_comment(source, sym.span.start);
                let mut hover_text = format_symbol_hover(sym, sig);
                if let Some(doc) = doc_comment {
                    hover_text = format!("{}\n\n{}", hover_text, doc);
                }

                return Some((hover_text, range));
            }
        }

        None
    }

    /// 提取符号上方的文档注释（// 开头的连续注释行）
    fn extract_doc_comment(source: &str, symbol_start: usize) -> Option<String> {
        let line_start = source[..symbol_start].rfind('\n').map(|p| p + 1).unwrap_or(0);
        let before = &source[..line_start];
        let lines: Vec<&str> = before.lines().rev().collect();

        let mut comment_lines = Vec::new();
        for line in lines {
            let trimmed = line.trim();
            if trimmed.starts_with("//") {
                let comment = trimmed[2..].trim_start();
                comment_lines.push(comment.to_string());
            } else if trimmed.is_empty() {
                continue;
            } else {
                break;
            }
        }

        if comment_lines.is_empty() {
            None
        } else {
            comment_lines.reverse();
            Some(comment_lines.join("\n"))
        }
    }

    /// 查找指定位置的本文件定义（支持标识符使用处 → 定义处跳转，以及 perform/handle → effect/op）
    pub fn get_definition(&self, position: Position) -> Option<Span> {
        let source = &self.source;
        let result = &self.result;
        let offset = self.source_index.position_to_offset(source, position);

        // 先查找最窄的标识符/效应使用→定义
        if let Some((_, &(def_start, def_end))) = result
            .identifier_uses
            .iter()
            .filter(|(&(use_start, use_end), _)| offset >= use_start && offset <= use_end)
            .min_by_key(|(&(use_start, use_end), _)| use_end.saturating_sub(use_start))
        {
            return Some(Span::new(def_start, def_end));
        }

        // 回退：光标是否在定义自身上（取最窄符号）
        if let Some(sym) = result
            .symbols
            .iter()
            .filter(|sym| offset >= sym.span.start && offset <= sym.span.end)
            .min_by_key(|sym| sym.span.end.saturating_sub(sym.span.start))
        {
            return Some(sym.span);
        }

        None
    }

    /// 查找指定位置的定义位置（支持同文件与跨文件 Go-to-Definition）
    pub fn get_definition_location(&self, current_uri: &Url, position: Position) -> Option<Location> {
        let offset = self.source_index.position_to_offset(&self.source, position);

        // 1. 优先匹配精确的跨文件引用（import 符号、外部函数调用、module::symbol、外部效应）
        if let Some((_, ext)) = self
            .result
            .external_definitions
            .iter()
            .filter(|(&(start, end), _)| offset >= start && offset <= end)
            .min_by_key(|(&(start, end), _)| end.saturating_sub(start))
        {
            return Some(Location {
                uri: ext.uri.clone(),
                range: ext.range,
            });
        }

        // 2. 同文件定义跳转
        self.get_definition(position).map(|span| Location {
            uri: current_uri.clone(),
            range: self.source_index.span_to_range(&self.source, span),
        })
    }

    /// 真正的 Go-to-Type-Definition：解析光标处符号/表达式的推断类型，跳转到对应的 struct/enum/effect 声明（支持跨文件）
    pub fn get_type_definition_location(
        &self,
        current_uri: &Url,
        position: Position,
    ) -> Option<Location> {
        let offset = self.source_index.position_to_offset(&self.source, position);
        let result = &self.result;

        // 0. 若光标正停留在跨文件类型注解或导入类型名上（如 `v: Vec3`、`-> Vec3`、`Option<Vec3>`），直接跳转到外部类型声明
        if let Some((_, ext)) = result
            .external_definitions
            .iter()
            .filter(|(&(s, e), _)| offset >= s && offset <= e)
            .min_by_key(|(&(s, e), _)| e.saturating_sub(s))
        {
            if let Some(sym_name) = &ext.symbol_name {
                let is_type_sym = result
                    .imported_symbols
                    .iter()
                    .chain(result.project_symbols.values())
                    .any(|s| {
                        s.name == *sym_name
                            && matches!(
                                s.kind,
                                KarteSymbolKind::Struct
                                    | KarteSymbolKind::Enum
                                    | KarteSymbolKind::Effect
                                    | KarteSymbolKind::Type
                            )
                    });
                if is_type_sym {
                    return Some(Location {
                        uri: ext.uri.clone(),
                        range: ext.range,
                    });
                }
            }
        }

        // 1. 尝试直接从光标处标识符获取结构化推断 Type（跳过 Unknown/Var）
        let mut target_type: Option<Type> = result
            .identifier_types
            .iter()
            .filter(|(&(s, e), ty)| {
                offset >= s && offset <= e && !matches!(ty, Type::Unknown | Type::Var(_))
            })
            .min_by_key(|(&(s, e), _)| e.saturating_sub(s))
            .map(|(_, ty)| ty.clone());

        // 2. 若光标位于 `let` 声明名上，使用 `let_types`
        if target_type.is_none() {
            target_type = result
                .let_types
                .iter()
                .filter(|(&(s, e), ty)| {
                    offset >= s && offset <= e && !matches!(ty, Type::Unknown | Type::Var(_))
                })
                .min_by_key(|(&(s, e), _)| e.saturating_sub(s))
                .map(|(_, ty)| ty.clone());
        }

        // 2b. 若光标位于标识符引用处，顺着 `identifier_uses` 追踪定义处的 `let_types` 或参数符号类型
        let mut def_pos_at_cursor: Option<(usize, usize)> = None;
        if target_type.is_none() {
            if let Some((_, &def_pos)) = result
                .identifier_uses
                .iter()
                .filter(|(&(s, e), _)| offset >= s && offset <= e)
                .min_by_key(|(&(s, e), _)| e.saturating_sub(s))
            {
                def_pos_at_cursor = Some(def_pos);
                if let Some(ty) = result.let_types.get(&def_pos) {
                    if !matches!(ty, Type::Unknown | Type::Var(_)) {
                        target_type = Some(ty.clone());
                    }
                }
            }
        }

        // 3. 若光标位于函数参数名或变量名（或其引用）上，尝试解析其符号声明类型名
        let mut nominal_name = target_type.as_ref().and_then(extract_nominal_type_name);
        if nominal_name.is_none() {
            let sym_opt = def_pos_at_cursor
                .and_then(|dp| {
                    result
                        .symbols
                        .iter()
                        .find(|s| s.span.start == dp.0 && s.span.end == dp.1)
                })
                .or_else(|| {
                    result
                        .symbols
                        .iter()
                        .filter(|sym| {
                            let s = sym.name_span.unwrap_or(sym.span);
                            offset >= s.start && offset <= s.end
                        })
                        .min_by_key(|sym| sym.span.end.saturating_sub(sym.span.start))
                });
            if let Some(sym) = sym_opt {
                match sym.kind {
                    KarteSymbolKind::Struct
                    | KarteSymbolKind::Enum
                    | KarteSymbolKind::Effect
                    | KarteSymbolKind::Type => {
                        nominal_name = Some(sym.name.clone());
                    }
                    KarteSymbolKind::Parameter | KarteSymbolKind::Variable => {
                        if let Some(sig) = &sym.type_signature {
                            let raw_ty = sig.split(':').last().unwrap_or(sig).trim();
                            let base = raw_ty
                                .trim_start_matches('&')
                                .trim_start_matches('[')
                                .trim_end_matches(']')
                                .split('<')
                                .next()
                                .unwrap_or("")
                                .trim();
                            if !base.is_empty() && !is_primitive_type_name(base) {
                                nominal_name = Some(base.to_string());
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        let raw_type_name = nominal_name?;
        let type_name = raw_type_name
            .rsplit("::")
            .next()
            .unwrap_or(&raw_type_name)
            .to_string();

        // 4. 在本地符号表中查找 Struct / Enum / Effect / Type 声明
        if let Some(sym) = result.symbols.iter().find(|s| {
            s.name == type_name
                && matches!(
                    s.kind,
                    KarteSymbolKind::Struct
                        | KarteSymbolKind::Enum
                        | KarteSymbolKind::Effect
                        | KarteSymbolKind::Type
                )
        }) {
            let target_span = sym.name_span.unwrap_or(sym.span);
            return Some(Location {
                uri: current_uri.clone(),
                range: self.source_index.span_to_range(&self.source, target_span),
            });
        }

        // 5. 在已导入符号和项目/std 模块符号表中查找跨文件类型声明
        if let Some(ext) = result.imported_symbols.iter().find(|s| {
            s.name == type_name
                && matches!(
                    s.kind,
                    KarteSymbolKind::Struct
                        | KarteSymbolKind::Enum
                        | KarteSymbolKind::Effect
                        | KarteSymbolKind::Type
                )
        }) {
            return Some(Location {
                uri: ext.uri.clone(),
                range: ext.name_range,
            });
        }

        if let Some(ext) = result.project_symbols.values().find(|s| {
            s.name == type_name
                && matches!(
                    s.kind,
                    KarteSymbolKind::Struct
                        | KarteSymbolKind::Enum
                        | KarteSymbolKind::Effect
                        | KarteSymbolKind::Type
                )
        }) {
            return Some(Location {
                uri: ext.uri.clone(),
                range: ext.name_range,
            });
        }

        None
    }

    /// 校验光标位置是否允许重命名并返回精确的标识符范围与目标元数据（拒绝关键字、字面量与无效位置）
    pub fn prepare_rename(&self, position: Position) -> Option<RenameTarget> {
        let source = &self.source;
        let idx = &self.source_index;
        let result = &self.result;
        let offset = idx.position_to_offset(source, position);

        // 1. 检查是否位于跨文件引用上（如 `add(x, y)`、`utils.sub::multiply(x, y)`、`import utils::{add}`）
        if let Some((&(use_start, use_end), ext)) = result
            .external_definitions
            .iter()
            .filter(|(&(s, e), _)| offset >= s && offset <= e)
            .min_by_key(|(&(s, e), _)| e.saturating_sub(s))
        {
            let sym_name = ext.symbol_name.as_deref()?;
            if is_karte_keyword(sym_name) || !is_valid_identifier(sym_name) {
                return None;
            }
            let ident_span = extract_identifier_subspan(source, Span::new(use_start, use_end), sym_name)?;
            if offset < ident_span.start || offset > ident_span.end {
                return None;
            }
            return Some(RenameTarget {
                name: sym_name.to_string(),
                local_def_key: None,
                external_location: Some(ext.clone()),
                cursor_range: idx.span_to_range(source, ident_span),
            });
        }

        // 2. 检查是否位于本地符号的引用处（最窄精确 span）
        if let Some((&(use_start, use_end), &def_pos)) = result
            .identifier_uses
            .iter()
            .filter(|(&(s, e), _)| offset >= s && offset <= e)
            .min_by_key(|(&(s, e), _)| e.saturating_sub(s))
        {
            let slice = source.get(use_start..use_end)?;
            if is_karte_keyword(slice) || !is_valid_identifier(slice) {
                return None;
            }
            return Some(RenameTarget {
                name: slice.to_string(),
                local_def_key: Some(def_pos),
                external_location: None,
                cursor_range: idx.span_to_range(source, Span::new(use_start, use_end)),
            });
        }

        // 3. 检查是否精确位于某个本地符号声明的 `name_span` 上（拒绝在函数体空白/关键字/字面量上触发 rename）
        if let Some(sym) = result
            .symbols
            .iter()
            .filter_map(|sym| {
                let ns = sym.name_span?;
                if offset >= ns.start && offset <= ns.end {
                    Some((sym, ns))
                } else {
                    None
                }
            })
            .min_by_key(|(_, ns)| ns.end.saturating_sub(ns.start))
            .map(|(sym, _)| sym)
        {
            let ns = sym.name_span?;
            let bare_name = sym.name.rsplit('.').next().unwrap_or(&sym.name);
            if is_karte_keyword(bare_name) || !is_valid_identifier(bare_name) {
                return None;
            }
            return Some(RenameTarget {
                name: bare_name.to_string(),
                local_def_key: Some((sym.span.start, sym.span.end)),
                external_location: None,
                cursor_range: idx.span_to_range(source, ns),
            });
        }

        // 4. 检查是否位于模式绑定定义名上（如 `match p { (a, b) => a + b }` 或 `x @ Some(v)`）
        if let Some((&(def_start, def_end), name)) = result
            .definition_names
            .iter()
            .filter(|(&(s, e), _)| offset >= s && offset <= e)
            .min_by_key(|(&(s, e), _)| e.saturating_sub(s))
        {
            if !is_karte_keyword(name) && is_valid_identifier(name) {
                if let Some(ident_span) =
                    extract_identifier_subspan(source, Span::new(def_start, def_end), name)
                {
                    if offset >= ident_span.start && offset <= ident_span.end {
                        return Some(RenameTarget {
                            name: name.clone(),
                            local_def_key: Some((def_start, def_end)),
                            external_location: None,
                            cursor_range: idx.span_to_range(source, ident_span),
                        });
                    }
                }
            }
        }

        None
    }

    /// 收集指定本地符号定义（`def_key`）的精确 `name_span` 与全部引用标识符 span（绝不包含整个函数体！）
    pub fn collect_rename_spans_for_def(&self, def_key: (usize, usize)) -> Vec<Span> {
        let mut spans = Vec::new();
        if let Some(sym) = self
            .result
            .symbols
            .iter()
            .find(|s| s.span.start == def_key.0 && s.span.end == def_key.1)
        {
            if let Some(ns) = sym.name_span {
                spans.push(ns);
            }
        } else if let Some(name) = self.result.definition_names.get(&def_key) {
            if let Some(ident_span) = extract_identifier_subspan(
                &self.source,
                Span::new(def_key.0, def_key.1),
                name,
            ) {
                spans.push(ident_span);
            }
        }
        for (&(use_start, use_end), &dp) in &self.result.identifier_uses {
            if dp == def_key {
                spans.push(Span::new(use_start, use_end));
            }
        }
        spans.sort_by_key(|s| (s.start, s.end));
        spans.dedup();
        spans
    }

    /// 收集当前文档中指向外部目标 `(target_uri, target_name)` 的所有精确标识符子 span（供跨文件 rename / references 使用）
    pub fn collect_external_ref_spans_for(
        &self,
        target_uri: &Url,
        target_name: &str,
    ) -> Vec<Span> {
        let mut spans = Vec::new();
        for (&(use_start, use_end), ext) in &self.result.external_definitions {
            if urls_match_canonical(&ext.uri, target_uri)
                && ext.symbol_name.as_deref() == Some(target_name)
            {
                if let Some(ident_span) =
                    extract_identifier_subspan(&self.source, Span::new(use_start, use_end), target_name)
                {
                    spans.push(ident_span);
                }
            }
        }
        spans.sort_by_key(|s| (s.start, s.end));
        spans.dedup();
        spans
    }

    /// 查找指定位置的所有引用（始终返回符号的精确 `name_span` 与所有引用标识符 span，绝不返回整个函数体！）
    pub fn find_references(&self, position: Position) -> Vec<Span> {
        let source = &self.source;
        let result = &self.result;
        let offset = self.source_index.position_to_offset(source, position);

        // 1. 优先匹配精确的标识符使用处（最窄 span）
        let mut target_def: Option<(usize, usize)> = result
            .identifier_uses
            .iter()
            .filter(|(&(use_start, use_end), _)| offset >= use_start && offset <= use_end)
            .min_by_key(|(&(use_start, use_end), _)| use_end.saturating_sub(use_start))
            .map(|(_, &def_pos)| def_pos);

        // 2. 匹配精确的符号 `name_span`
        if target_def.is_none() {
            target_def = result
                .symbols
                .iter()
                .filter_map(|sym| {
                    let ns = sym.name_span?;
                    if offset >= ns.start && offset <= ns.end {
                        Some((sym, ns))
                    } else {
                        None
                    }
                })
                .min_by_key(|(_, ns)| ns.end.saturating_sub(ns.start))
                .map(|(sym, _)| (sym.span.start, sym.span.end));
        }

        // 3. 回退：匹配最窄的声明 span（兼容光标落在 `fn ` 关键字等位置）
        if target_def.is_none() {
            target_def = result
                .symbols
                .iter()
                .filter(|sym| offset >= sym.span.start && offset <= sym.span.end)
                .min_by_key(|sym| sym.span.end.saturating_sub(sym.span.start))
                .map(|sym| (sym.span.start, sym.span.end));
        }

        if let Some(def_pos) = target_def {
            self.collect_rename_spans_for_def(def_pos)
        } else {
            Vec::new()
        }
    }

    /// 获取补全建议（上下文感知，按相关度排序）
    pub fn get_completions(&self, position: Position) -> Vec<KarteCompletionItem> {
        Self::completions_for_source(&self.source, Some(&self.source_index), Some(&self.result), position)
    }

    fn completions_for_source(
        source: &str,
        index: Option<&SourceIndex>,
        analysis: Option<&AnalysisResult>,
        position: Position,
    ) -> Vec<KarteCompletionItem> {
        let offset = match index {
            Some(idx) => idx.position_to_offset(source, position),
            None => position_to_offset(source, position),
        };
        let before = if offset <= source.len() { &source[..offset] } else { "" };
        let prefix = Self::get_completion_prefix(before);

        if let Some(field_items) = Self::try_dot_completion(before, analysis) {
            return field_items;
        }
        if let Some(enum_items) = Self::try_enum_variant_completion(before, analysis) {
            return enum_items;
        }
        if let Some(struct_field_items) = Self::try_struct_field_completion(before, analysis) {
            return struct_field_items;
        }

        let mut keywords_items = Vec::new();
        let mut symbol_items = Vec::new();

        let keywords = [
            ("let", "Variable binding", "let $1 = $0;"),
            ("fn", "Function definition", "fn $1($2) {\n    $0\n}"),
            ("effect", "Effect declaration", "effect $1 {\n    fn $2($3) -> $0\n}"),
            ("perform", "Perform effect operation", "perform $1.$2($0)"),
            ("handle", "Handle algebraic effects", "handle $1 {\n    $2 => $0\n}"),
            ("resume", "Resume one-shot continuation", "resume($0)"),
            ("with", "Effect row annotation", "with $0"),
            ("kernel", "GPU kernel function", "kernel fn $1($2) {\n    $0\n}"),
            ("import", "Import module or symbols", "import $1::{$0}"),
            ("module", "Module declaration", "module $0"),
            ("if", "Conditional", "if $1 {\n    $0\n}"),
            ("else", "Else branch", "else {\n    $0\n}"),
            ("while", "While loop", "while $1 {\n    $0\n}"),
            ("for", "For loop", "for $1 in $2 {\n    $0\n}"),
            ("match", "Pattern matching", "match $1 {\n    $2 => $0\n}"),
            ("enum", "Enum definition", "enum $1 {\n    $0\n}"),
            ("struct", "Struct definition", "struct $1 {\n    $0\n}"),
            ("return", "Return value", "return $0"),
            ("true", "Boolean true", "true"),
            ("false", "Boolean false", "false"),
            ("f32", "32-bit floating point", "f32"),
            ("f64", "64-bit floating point", "f64"),
            ("Some", "Option Some", "Some($1)"),
            ("None", "Option None", "None"),
            ("Ok", "Result Ok", "Ok($1)"),
            ("Err", "Result Err", "Err($1)"),
        ];

        for (kw, detail, snippet) in &keywords {
            if prefix.is_empty() || kw.starts_with(prefix.as_str()) {
                keywords_items.push(KarteCompletionItem {
                    label: kw.to_string(),
                    kind: KarteCompletionKind::Keyword,
                    detail: Some(detail.to_string()),
                    insert_text: Some(snippet.to_string()),
                });
            }
        }

        if let Some(result) = analysis {
            for sym in &result.symbols {
                if !prefix.is_empty() && !sym.name.starts_with(prefix.as_str()) {
                    continue;
                }
                if sym.name.contains("::") {
                    continue;
                }
                let kind = match sym.kind {
                    KarteSymbolKind::Function => KarteCompletionKind::Function,
                    KarteSymbolKind::Variable => KarteCompletionKind::Variable,
                    KarteSymbolKind::Parameter => KarteCompletionKind::Variable,
                    KarteSymbolKind::Type => KarteCompletionKind::Class,
                    KarteSymbolKind::Enum => KarteCompletionKind::Enum,
                    KarteSymbolKind::Struct => KarteCompletionKind::Struct,
                    KarteSymbolKind::EnumVariant => KarteCompletionKind::EnumVariant,
                    KarteSymbolKind::Module => KarteCompletionKind::Module,
                    KarteSymbolKind::Effect => KarteCompletionKind::Interface,
                    KarteSymbolKind::EffectOperation => KarteCompletionKind::Method,
                };
                let sort_priority = match sym.kind {
                    KarteSymbolKind::Parameter => 0,
                    KarteSymbolKind::Variable => 1,
                    KarteSymbolKind::Function => 2,
                    KarteSymbolKind::Effect => 3,
                    KarteSymbolKind::Struct => 3,
                    KarteSymbolKind::Enum => 3,
                    KarteSymbolKind::EffectOperation => 4,
                    KarteSymbolKind::EnumVariant => 4,
                    KarteSymbolKind::Type => 5,
                    KarteSymbolKind::Module => 6,
                };
                let (detail, insert_text) = match sym.kind {
                    KarteSymbolKind::Function => {
                        let insert = if let Some(sig) = &sym.type_signature {
                            let param_count = count_params_in_sig(sig);
                            if param_count > 0 {
                                let args: Vec<String> = (0..param_count).map(|i| format!("${}", i + 1)).collect();
                                Some(format!("{}({})", sym.name, args.join(", ")))
                            } else {
                                Some(format!("{}()", sym.name))
                            }
                        } else {
                            Some(format!("{}($1)", sym.name))
                        };
                        (sym.type_signature.clone(), insert)
                    }
                    _ => (sym.type_signature.clone(), None),
                };
                symbol_items.push((sort_priority, KarteCompletionItem {
                    label: sym.name.clone(),
                    kind,
                    detail,
                    insert_text,
                }));
            }

            // 来自其他已导入模块和 std.prelude 的外部符号补全
            for ext in &result.imported_symbols {
                if !prefix.is_empty() && !ext.name.starts_with(prefix.as_str()) {
                    continue;
                }
                let kind = match ext.kind {
                    KarteSymbolKind::Function => KarteCompletionKind::Function,
                    KarteSymbolKind::Struct => KarteCompletionKind::Struct,
                    KarteSymbolKind::Enum => KarteCompletionKind::Enum,
                    KarteSymbolKind::Effect => KarteCompletionKind::Interface,
                    KarteSymbolKind::EffectOperation => KarteCompletionKind::Method,
                    _ => KarteCompletionKind::Variable,
                };
                let detail = ext.type_signature.as_ref().map(|sig| {
                    format!("{} ({})", sig, ext.module_name)
                }).or_else(|| Some(format!("from {}", ext.module_name)));
                let insert_text = if ext.kind == KarteSymbolKind::Function {
                    let param_count = ext
                        .type_signature
                        .as_deref()
                        .map(count_params_in_sig)
                        .unwrap_or(0);
                    if param_count > 0 {
                        let args: Vec<String> = (0..param_count).map(|i| format!("${}", i + 1)).collect();
                        Some(format!("{}({})", ext.name, args.join(", ")))
                    } else {
                        Some(format!("{}()", ext.name))
                    }
                } else {
                    None
                };
                symbol_items.push((7, KarteCompletionItem {
                    label: ext.name.clone(),
                    kind,
                    detail,
                    insert_text,
                }));
            }
        }

        symbol_items.sort_by(|a, b| {
            a.0.cmp(&b.0).then_with(|| a.1.label.cmp(&b.1.label))
        });

        let mut items: Vec<KarteCompletionItem> = symbol_items.into_iter().map(|(_, item)| item).collect();

        // 内建 sys_* / sb_* 函数补全（Wave 8 跨平台系统库与 O(N) StringBuilder）
        for &(name, sig) in BUILTIN_SYS_SB_SIGNATURES {
            if !prefix.is_empty() && !name.starts_with(prefix.as_str()) {
                continue;
            }
            let param_count = count_params_in_sig(sig);
            let insert_text = if param_count > 0 {
                let args: Vec<String> = (0..param_count).map(|i| format!("${}", i + 1)).collect();
                Some(format!("{}({})", name, args.join(", ")))
            } else {
                Some(format!("{}()", name))
            };
            items.push(KarteCompletionItem {
                label: name.to_string(),
                kind: KarteCompletionKind::Function,
                detail: Some(sig.to_string()),
                insert_text,
            });
        }

        items.extend(keywords_items);

        let mut seen = std::collections::HashSet::new();
        items.retain(|item| seen.insert(item.label.clone()));

        items
    }

    fn get_completion_prefix(before: &str) -> String {
        let mut prefix = String::new();
        for ch in before.chars().rev() {
            if ch.is_alphanumeric() || ch == '_' {
                prefix.push(ch);
            } else {
                break;
            }
        }
        prefix.chars().rev().collect()
    }

    fn try_dot_completion(before: &str, cached_result: Option<&AnalysisResult>) -> Option<Vec<KarteCompletionItem>> {
        let result = cached_result?;
        let dot_pos = before.rfind('.')?;

        let after_dot = &before[dot_pos + 1..];
        let field_prefix: String = after_dot.chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect();

        let before_dot = &before[..dot_pos];
        let ident: String = before_dot.chars().rev()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect::<String>()
            .chars().rev()
            .collect();

        if ident.is_empty() {
            return None;
        }

        let ident_start = before_dot.len() - ident.len();
        let ident_end = before_dot.len();
        let ident_type = result.identifier_type_strings
            .get(&(ident_start, ident_end))
            .cloned();

        let type_name = ident_type.as_deref()?;
        let mut field_items = Vec::new();

        for sym in &result.symbols {
            if sym.kind == KarteSymbolKind::Struct && type_name.contains(&sym.name) {
                if let Some(sig) = &sym.type_signature {
                    if sig.starts_with('{') && sig.ends_with('}') {
                        let inner = &sig[1..sig.len() - 1];
                        for field in inner.split(',') {
                            let field = field.trim();
                            if let Some(colon_pos) = field.find(':') {
                                let field_name = field[..colon_pos].trim();
                                let field_type = field[colon_pos + 1..].trim();
                                if field_prefix.is_empty() || field_name.starts_with(&field_prefix) {
                                    field_items.push(KarteCompletionItem {
                                        label: field_name.to_string(),
                                        kind: KarteCompletionKind::Field,
                                        detail: Some(field_type.to_string()),
                                        insert_text: Some(field_name.to_string()),
                                    });
                                }
                            }
                        }
                    }
                }
            }
            if sym.kind == KarteSymbolKind::Enum && type_name.contains(&sym.name) {
                if let Some(sig) = &sym.type_signature {
                    for variant in sig.split('|') {
                        let variant = variant.trim();
                        let variant_name = if let Some(paren) = variant.find('(') {
                            &variant[..paren]
                        } else {
                            variant
                        };
                        let variant_name = variant_name.trim();
                        if !variant_name.is_empty()
                            && (field_prefix.is_empty() || variant_name.starts_with(&field_prefix))
                        {
                            field_items.push(KarteCompletionItem {
                                label: format!("{}::{}", sym.name, variant_name),
                                kind: KarteCompletionKind::EnumVariant,
                                detail: Some(variant.to_string()),
                                insert_text: Some(format!("{}::{}", sym.name, variant_name)),
                            });
                        }
                    }
                }
            }
        }

        if field_items.is_empty() {
            None
        } else {
            Some(field_items)
        }
    }

    fn try_enum_variant_completion(before: &str, cached_result: Option<&AnalysisResult>) -> Option<Vec<KarteCompletionItem>> {
        let result = cached_result?;
        let double_colon_pos = before.rfind("::")?;

        let before_colon = &before[..double_colon_pos];
        let type_name: String = before_colon.chars().rev()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect::<String>()
            .chars().rev()
            .collect();

        if type_name.is_empty() {
            return None;
        }

        let after_colon = &before[double_colon_pos + 2..];
        let variant_prefix: String = after_colon.chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect();

        let mut items = Vec::new();
        for sym in &result.symbols {
            if sym.kind == KarteSymbolKind::Enum && sym.name == type_name {
                if let Some(sig) = &sym.type_signature {
                    for variant in sig.split('|') {
                        let variant = variant.trim();
                        let variant_name = if let Some(paren) = variant.find('(') {
                            &variant[..paren]
                        } else {
                            variant
                        };
                        let variant_name = variant_name.trim();
                        if !variant_name.is_empty()
                            && (variant_prefix.is_empty() || variant_name.starts_with(&variant_prefix))
                        {
                            items.push(KarteCompletionItem {
                                label: format!("{}::{}", type_name, variant_name),
                                kind: KarteCompletionKind::EnumVariant,
                                detail: Some(variant.to_string()),
                                insert_text: Some(variant_name.to_string()),
                            });
                        }
                    }
                }
            }
        }

        if items.is_empty() {
            None
        } else {
            Some(items)
        }
    }

    fn try_struct_field_completion(before: &str, cached_result: Option<&AnalysisResult>) -> Option<Vec<KarteCompletionItem>> {
        let result = cached_result?;
        let mut brace_depth = 0i32;
        let mut brace_pos = None;
        for (i, c) in before.char_indices().rev() {
            match c {
                '}' => brace_depth += 1,
                '{' => {
                    brace_depth -= 1;
                    if brace_depth < 0 {
                        brace_pos = Some(i);
                        break;
                    }
                }
                _ => {}
            }
        }

        let open_brace = brace_pos?;
        let before_brace = &before[..open_brace];
        let type_name: String = before_brace.chars().rev()
            .skip_while(|c| c.is_whitespace())
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect::<String>()
            .chars().rev()
            .collect();

        if type_name.is_empty() {
            return None;
        }

        let struct_sym = result.symbols.iter().find(|sym| {
            sym.kind == KarteSymbolKind::Struct && sym.name == type_name
        })?;

        let sig = struct_sym.type_signature.as_ref()?;
        if !sig.starts_with('{') || !sig.ends_with('}') {
            return None;
        }

        let inner = &sig[1..sig.len() - 1];
        let mut field_items = Vec::new();

        let after_brace = &before[open_brace + 1..];
        let prefix: String = after_brace.chars().rev()
            .skip_while(|c| c.is_whitespace())
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect::<String>()
            .chars().rev()
            .collect();

        let mut used_fields = std::collections::HashSet::new();
        let content = &before[open_brace + 1..];
        for field in content.split(',') {
            let field = field.trim();
            if let Some(colon_pos) = field.find(':') {
                let name = field[..colon_pos].trim();
                if !name.is_empty() {
                    used_fields.insert(name.to_string());
                }
            }
        }

        for field in inner.split(',') {
            let field = field.trim();
            if let Some(colon_pos) = field.find(':') {
                let field_name = field[..colon_pos].trim();
                let field_type = field[colon_pos + 1..].trim();
                if used_fields.contains(field_name) {
                    continue;
                }
                if prefix.is_empty() || field_name.starts_with(&prefix) {
                    field_items.push(KarteCompletionItem {
                        label: field_name.to_string(),
                        kind: KarteCompletionKind::Field,
                        detail: Some(field_type.to_string()),
                        insert_text: Some(format!("{}: $0", field_name)),
                    });
                }
            }
        }

        if field_items.is_empty() {
            None
        } else {
            Some(field_items)
        }
    }

    /// 获取文档中的所有符号
    pub fn get_document_symbols(&self) -> Vec<SymbolInfo> {
        self.result.symbols.clone()
    }

    /// 获取 Signature Help 信息（支持调用括号内、UFCS 方法调用、闭包变量与泛型/效应行签名）
    pub fn get_signature_help(&self, position: Position) -> Option<SignatureHelp> {
        use tower_lsp::lsp_types::{ParameterInformation, SignatureInformation};

        let source = &self.source;
        let result = &self.result;
        let offset = self
            .source_index
            .position_to_offset(source, position)
            .min(source.len());

        let mut func_sigs: Vec<(String, String)> = Vec::new();
        for sym in &result.symbols {
            if matches!(
                sym.kind,
                KarteSymbolKind::Function | KarteSymbolKind::EffectOperation
            ) {
                if let Some(sig) = &sym.type_signature {
                    func_sigs.push((sym.name.clone(), sig.clone()));
                }
            } else if matches!(sym.kind, KarteSymbolKind::Variable | KarteSymbolKind::Parameter) {
                // 支持闭包/函数类型变量的签名帮助（如 `let f = |a: number, b: number| a + b; f(1, 2)`）
                if let Some(sig) = &sym.type_signature {
                    if sig.starts_with("fn(") || sig.starts_with("closure(") {
                        func_sigs.push((sym.name.clone(), format!("{}: {}", sym.name, sig)));
                    }
                }
            }
        }
        for ext in &result.imported_symbols {
            if matches!(
                ext.kind,
                KarteSymbolKind::Function | KarteSymbolKind::EffectOperation
            ) {
                if let Some(sig) = &ext.type_signature {
                    func_sigs.push((ext.name.clone(), sig.clone()));
                }
            }
        }
        for &(name, sig) in BUILTIN_SYS_SB_SIGNATURES {
            func_sigs.push((name.to_string(), sig.to_string()));
        }

        let build_sig_help = |sig: String, active_param: usize| -> SignatureHelp {
            let param_labels = extract_param_labels_from_sig(&sig);
            let clamped_active = if param_labels.is_empty() {
                0
            } else {
                active_param.min(param_labels.len() - 1)
            };
            let params: Vec<ParameterInformation> = param_labels
                .into_iter()
                .map(|label| ParameterInformation {
                    label: tower_lsp::lsp_types::ParameterLabel::Simple(label),
                    documentation: None,
                })
                .collect();
            SignatureHelp {
                signatures: vec![SignatureInformation {
                    label: sig,
                    documentation: None,
                    parameters: Some(params),
                    active_parameter: Some(clamped_active as u32),
                }],
                active_signature: Some(0),
                active_parameter: Some(clamped_active as u32),
            }
        };

        // 1. 优先检测光标是否位于函数/效应操作/UFCS 方法/闭包调用的 `callee(...)` 括号内部
        if let Some((callee_name, _open_paren_pos, active_param)) =
            find_enclosing_call(source, offset)
        {
            // 精确匹配（包含 `fn`、`Effect.op`、闭包变量 `f`）
            if let Some((_, sig)) = func_sigs.iter().find(|(n, _)| *n == callee_name) {
                return Some(build_sig_help(sig.clone(), active_param));
            }
            // 支持 `module::func(...)` 的末尾函数名匹配
            if let Some(short_name) = callee_name.rsplit("::").next() {
                if short_name != callee_name {
                    if let Some((_, sig)) = func_sigs.iter().find(|(n, _)| n == short_name) {
                        return Some(build_sig_help(sig.clone(), active_param));
                    }
                }
            }
            // 支持 UFCS 方法调用 `receiver.method(arg1, ...)`（非 Effect.op 时首参为 receiver，active_param + 1）
            if let Some((receiver, method_name)) = callee_name.rsplit_once('.') {
                if !result.effect_defs.contains_key(receiver) {
                    if let Some((_, sig)) = func_sigs.iter().find(|(n, _)| n == method_name) {
                        return Some(build_sig_help(sig.clone(), active_param + 1));
                    }
                }
            }
        }

        // 2. 回退：光标直接停留在函数/闭包标识符上
        for (&(start, end), type_str) in &result.identifier_type_strings {
            if offset >= start && offset <= end {
                if type_str.starts_with("fn(") || type_str.starts_with("closure(") {
                    let name = &source[start..end];
                    let sig = func_sigs
                        .iter()
                        .find(|(n, _)| n == name)
                        .map(|(_, s)| s.clone())
                        .unwrap_or_else(|| type_str.clone());

                    let active_param = estimate_active_param(source, offset, start);
                    return Some(build_sig_help(sig, active_param));
                }
            }
        }

        None
    }
}

/// 跨文件模块分析上下文（由 `karte.mod.toml` / `ModuleGraph` / 打开缓冲区构建）
#[derive(Debug, Default)]
struct ProjectAnalysisContext {
    parser_mode: Option<ParserMode>,
    manifest_dir: Option<PathBuf>,
    current_dir: Option<PathBuf>,
    dependency_interfaces: HashMap<String, ExternalModuleInterface>,
    /// (module_name, symbol_name) -> ExternalSymbolInfo
    module_symbols: HashMap<(String, String), ExternalSymbolInfo>,
    /// module_name -> 主源文件 URI
    module_file_uris: HashMap<String, Url>,
}

impl ProjectAnalysisContext {
    fn for_uri(uri: &Url, open_docs: &HashMap<Url, String>) -> Self {
        let mut ctx = Self::default();
        let Ok(file_path) = uri.to_file_path() else {
            return ctx;
        };
        ctx.current_dir = file_path.parent().map(Path::to_path_buf);

        let manifest_path = find_project_manifest(&file_path);
        if let Some(manifest) = manifest_path {
            ctx.parser_mode = Some(ParserMode::Project);
            ctx.manifest_dir = manifest.parent().map(Path::to_path_buf);

            if let Ok(graph) = ModuleGraph::load_for_entry(&file_path) {
                let canonical_current = fs::canonicalize(&file_path).ok();
                if let Ok(plan) = graph.plan_for_entry(&file_path) {
                    for mod_id in &plan.sequence {
                        if *mod_id == plan.entry {
                            continue;
                        }
                        if let Some(meta) = graph.metadata(mod_id) {
                            ctx.index_module_sources(
                                &meta.module_name,
                                &meta.sources,
                                canonical_current.as_deref(),
                                open_docs,
                            );
                        }
                    }
                }
            }
        }

        ctx
    }

    fn ensure_imported_modules_indexed(
        &mut self,
        imports: &[ImportDecl],
        open_docs: &HashMap<Url, String>,
    ) {
        for import in imports {
            let mod_name = import.path.join(".");
            if self.dependency_interfaces.contains_key(&mod_name) {
                continue;
            }
            if let Some(path) = self.resolve_module_file_fallback(&import.path) {
                self.index_module_sources(&mod_name, &[path], None, open_docs);
            }
        }
    }

    /// 扫描项目同级目录及 `karte.mod.toml` 下的其他 `.karte` 文件（用于 auto-import 与跨文件类型跳转）
    fn index_sibling_project_files_for_discovery(
        &mut self,
        current_uri: &Url,
        open_docs: &HashMap<Url, String>,
    ) {
        let Ok(current_path) = current_uri.to_file_path() else {
            return;
        };
        let canonical_current = fs::canonicalize(&current_path).ok();
        let project_files = discover_project_files(current_uri);
        for file in project_files {
            if canonical_current.as_deref() == Some(file.as_path()) {
                continue;
            }
            let Ok(dep_uri) = Url::from_file_path(&file) else {
                continue;
            };
            let content = if let Some(live) = open_docs.get(&dep_uri) {
                live.clone()
            } else if let Ok(disk) = fs::read_to_string(&file) {
                disk
            } else {
                continue;
            };
            let mut lexer = Lexer::new(&content);
            let tokens = lexer.tokenize();
            if lexer.into_diagnostics().has_errors() {
                continue;
            }
            let mut parser = Parser::new(&tokens).with_mode(ParserMode::Project);
            let Some(parsed) = parser.parse() else {
                continue;
            };
            let mod_name = parsed
                .module
                .as_ref()
                .map(|m| m.name.clone())
                .or_else(|| {
                    file.file_stem()
                        .and_then(|s| s.to_str())
                        .map(|s| s.to_string())
                })
                .unwrap_or_default();
            if mod_name.is_empty() || self.module_file_uris.contains_key(&mod_name) {
                continue;
            }
            self.module_file_uris.insert(mod_name.clone(), dep_uri.clone());
            let mut dummy_iface = ExternalModuleInterface::default();
            extract_external_module_exports(
                &mod_name,
                &dep_uri,
                &content,
                &parsed.body,
                &mut dummy_iface,
                &mut self.module_symbols,
            );
        }
    }

    fn resolve_module_file_fallback(&self, module_path: &[String]) -> Option<PathBuf> {
        if module_path.is_empty() {
            return None;
        }
        let rel = format!("{}.karte", module_path.join("/"));
        let mut candidates = Vec::new();
        if let Some(dir) = &self.current_dir {
            candidates.push(dir.join(&rel));
        }
        if let Some(mdir) = &self.manifest_dir {
            candidates.push(mdir.join("src").join(&rel));
            candidates.push(mdir.join(&rel));
            // 支持从项目祖先目录查找 std/
            if module_path.first().map(|s| s.as_str()) == Some("std") && module_path.len() >= 2 {
                let std_rel = format!("{}.karte", module_path[1..].join("/"));
                let mut cur = Some(mdir.as_path());
                while let Some(d) = cur {
                    candidates.push(d.join("std").join(&std_rel));
                    cur = d.parent();
                }
            }
        }
        candidates.into_iter().find(|p| p.exists())
    }

    fn index_module_sources(
        &mut self,
        module_name: &str,
        sources: &[PathBuf],
        skip_canonical: Option<&Path>,
        open_docs: &HashMap<Url, String>,
    ) {
        let iface = self
            .dependency_interfaces
            .entry(module_name.to_string())
            .or_default();

        for src_path in sources {
            if let Some(skip) = skip_canonical {
                if fs::canonicalize(src_path).ok().as_deref() == Some(skip) {
                    continue;
                }
            }
            let Ok(dep_uri) = Url::from_file_path(src_path) else {
                continue;
            };
            self.module_file_uris
                .entry(module_name.to_string())
                .or_insert_with(|| dep_uri.clone());

            let content = if let Some(live) = open_docs.get(&dep_uri) {
                live.clone()
            } else if let Ok(disk) = fs::read_to_string(src_path) {
                disk
            } else {
                continue;
            };

            let mut lexer = Lexer::new(&content);
            let tokens = lexer.tokenize();
            if lexer.into_diagnostics().has_errors() {
                continue;
            }
            let mut parser = Parser::new(&tokens).with_mode(ParserMode::Project);
            let Some(parsed) = parser.parse() else {
                continue;
            };

            extract_external_module_exports(
                module_name,
                &dep_uri,
                &content,
                &parsed.body,
                iface,
                &mut self.module_symbols,
            );
        }
    }
}

/// 向上查找最近的 `karte.mod.toml` 清单文件
pub fn find_project_manifest(start: &Path) -> Option<PathBuf> {
    let mut current = if start.is_dir() {
        start.to_path_buf()
    } else {
        start.parent()?.to_path_buf()
    };
    loop {
        let candidate = current.join("karte.mod.toml");
        if candidate.exists() {
            return Some(candidate);
        }
        if !current.pop() {
            break;
        }
    }
    None
}

/// 发现当前文档所属项目根目录下的所有 `.karte` 源文件（用于跨文件 rename / references / workspace_symbol）
pub fn discover_project_files(anchor_uri: &Url) -> Vec<PathBuf> {
    let Ok(anchor_path) = anchor_uri.to_file_path() else {
        return Vec::new();
    };
    let Some(manifest) = find_project_manifest(&anchor_path) else {
        return Vec::new();
    };
    let Some(project_root) = manifest.parent() else {
        return Vec::new();
    };
    let mut files = Vec::new();
    collect_karte_files_recursive(project_root, &mut files);
    files.sort();
    files.dedup();
    files
}

/// 递归收集目录下所有 `.karte` 文件（跳过 `target/`、`.git/`、`node_modules/`）
pub fn collect_karte_files_recursive(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let skip = path
                .file_name()
                .and_then(|n| n.to_str())
                .map(|n| matches!(n, "target" | ".git" | "node_modules" | ".karte-cache"))
                .unwrap_or(false);
            if !skip {
                collect_karte_files_recursive(&path, out);
            }
        } else if path.extension().and_then(|e| e.to_str()) == Some("karte") {
            let canonical = fs::canonicalize(&path).unwrap_or(path);
            out.push(canonical);
        }
    }
}

/// 从已解析的依赖模块 AST 提取外部接口与精确符号位置（供跨文件类型检查、Go-to-Definition 与跨文件 Rename 使用）
fn extract_external_module_exports(
    module_name: &str,
    dep_uri: &Url,
    source: &str,
    expr: &karte_hir::Expr,
    iface: &mut ExternalModuleInterface,
    module_symbols: &mut HashMap<(String, String), ExternalSymbolInfo>,
) {
    use karte_hir::{Expr, Statement};
    let statements: &[Statement] = match expr {
        Expr::Block { statements, .. } => statements,
        Expr::Statement { stmt, .. } => std::slice::from_ref(stmt.as_ref()),
        _ => return,
    };
    let idx = SourceIndex::new(source);

    for stmt in statements {
        match stmt {
            Statement::FunctionDef {
                name,
                type_params,
                params,
                return_type,
                effects,
                is_kernel,
                span,
                ..
            } => {
                iface.functions.insert(
                    name.clone(),
                    ExternalFunctionSignature {
                        name: name.clone(),
                        params: params.len(),
                    },
                );
                let sig = format_function_signature(
                    name,
                    type_params,
                    params,
                    return_type.as_ref(),
                    effects.as_ref(),
                    *is_kernel,
                );
                let name_span = find_decl_name_span(source, *span, "fn", name).unwrap_or(*span);
                module_symbols.insert(
                    (module_name.to_string(), name.clone()),
                    ExternalSymbolInfo {
                        module_name: module_name.to_string(),
                        name: name.clone(),
                        kind: KarteSymbolKind::Function,
                        uri: dep_uri.clone(),
                        range: idx.span_to_range(source, *span),
                        name_range: idx.span_to_range(source, name_span),
                        type_signature: Some(sig),
                    },
                );
            }
            Statement::StructDef {
                name,
                type_params,
                fields,
                span,
                ..
            } => {
                iface.structs.insert(
                    name.clone(),
                    ExternalStructSignature {
                        name: name.clone(),
                        fields: fields
                            .iter()
                            .map(|f| ExternalStructField {
                                name: f.name.clone(),
                                ty: format_type(&f.field_type),
                            })
                            .collect(),
                    },
                );
                let tp_str = format_type_params(type_params);
                let field_strs: Vec<String> = fields
                    .iter()
                    .map(|f| format!("{}: {}", f.name, format_type(&f.field_type)))
                    .collect();
                let name_span = find_decl_name_span(source, *span, "struct", name).unwrap_or(*span);
                module_symbols.insert(
                    (module_name.to_string(), name.clone()),
                    ExternalSymbolInfo {
                        module_name: module_name.to_string(),
                        name: name.clone(),
                        kind: KarteSymbolKind::Struct,
                        uri: dep_uri.clone(),
                        range: idx.span_to_range(source, *span),
                        name_range: idx.span_to_range(source, name_span),
                        type_signature: Some(format!(
                            "struct {}{} {{ {} }}",
                            name,
                            tp_str,
                            field_strs.join(", ")
                        )),
                    },
                );
            }
            Statement::TypeDef {
                name,
                type_params,
                variants,
                span,
                ..
            } => {
                let tp_str = format_type_params(type_params);
                let enum_sig = format!(
                    "enum {}{} {{ {} }}",
                    name,
                    tp_str,
                    variants
                        .iter()
                        .map(|v| v.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                );
                let name_span = find_decl_name_span(source, *span, "enum", name).unwrap_or(*span);
                module_symbols.insert(
                    (module_name.to_string(), name.clone()),
                    ExternalSymbolInfo {
                        module_name: module_name.to_string(),
                        name: name.clone(),
                        kind: KarteSymbolKind::Enum,
                        uri: dep_uri.clone(),
                        range: idx.span_to_range(source, *span),
                        name_range: idx.span_to_range(source, name_span),
                        type_signature: Some(enum_sig),
                    },
                );
            }
            Statement::EffectDef {
                name,
                operations,
                span,
                ..
            } => {
                let eff_sig = format_effect_signature(name, operations);
                let name_span = find_decl_name_span(source, *span, "effect", name).unwrap_or(*span);
                module_symbols.insert(
                    (module_name.to_string(), name.clone()),
                    ExternalSymbolInfo {
                        module_name: module_name.to_string(),
                        name: name.clone(),
                        kind: KarteSymbolKind::Effect,
                        uri: dep_uri.clone(),
                        range: idx.span_to_range(source, *span),
                        name_range: idx.span_to_range(source, name_span),
                        type_signature: Some(eff_sig),
                    },
                );
                for op in operations {
                    let op_sig = format_effect_op_signature(op);
                    let op_name_span =
                        find_decl_name_span(source, op.span, "fn", &op.name).unwrap_or(op.span);
                    module_symbols.insert(
                        (module_name.to_string(), format!("{}.{}", name, op.name)),
                        ExternalSymbolInfo {
                            module_name: module_name.to_string(),
                            name: format!("{}.{}", name, op.name),
                            kind: KarteSymbolKind::EffectOperation,
                            uri: dep_uri.clone(),
                            range: idx.span_to_range(source, op.span),
                            name_range: idx.span_to_range(source, op_name_span),
                            type_signature: Some(op_sig),
                        },
                    );
                }
            }
            _ => {}
        }
    }
}

/// 编译器桥接
pub struct CompilerBridge {
    cached: Option<DocumentAnalysis>,
}

impl CompilerBridge {
    pub fn new() -> Self {
        Self { cached: None }
    }

    /// 无状态分析单份源码并返回完整的文档分析快照（脚本模式，向后兼容）
    pub fn analyze_source(source: &str) -> DocumentAnalysis {
        let bridge = Self::new();
        let source_index = SourceIndex::new(source);
        let result = bridge.full_analysis(source, &source_index, None, &HashMap::new());
        DocumentAnalysis {
            source: source.to_string(),
            source_index,
            result,
        }
    }

    /// 结合文档 URI 与当前打开文档快照进行分析（自动检测 `karte.mod.toml` 项目模式与跨文件模块依赖）
    pub fn analyze_source_with_uri(
        uri: &Url,
        source: &str,
        open_docs: &HashMap<Url, String>,
    ) -> DocumentAnalysis {
        let bridge = Self::new();
        let source_index = SourceIndex::new(source);
        let result = bridge.full_analysis(source, &source_index, Some(uri), open_docs);
        DocumentAnalysis {
            source: source.to_string(),
            source_index,
            result,
        }
    }

    /// 分析源代码并返回诊断信息
    pub fn analyze(&mut self, source: &str) -> Vec<LspDiagnostic> {
        let analysis = Self::analyze_source(source);
        let diagnostics = analysis.result.diagnostics.clone();
        self.cached = Some(analysis);
        diagnostics
    }

    /// 获取缓存的分析结果
    pub fn get_cached_result(&self) -> Option<&AnalysisResult> {
        self.cached.as_ref().map(|a| &a.result)
    }

    /// 获取缓存的文档分析对象
    pub fn get_cached_analysis(&self) -> Option<&DocumentAnalysis> {
        self.cached.as_ref()
    }

    fn full_analysis(
        &self,
        source: &str,
        source_index: &SourceIndex,
        uri: Option<&Url>,
        open_docs: &HashMap<Url, String>,
    ) -> AnalysisResult {
        let mut project_ctx = uri
            .map(|u| ProjectAnalysisContext::for_uri(u, open_docs))
            .unwrap_or_default();
        let parser_mode = project_ctx.parser_mode.unwrap_or(ParserMode::Script);

        let mut result = AnalysisResult {
            parser_mode,
            ..Default::default()
        };

        // 1. 词法分析
        let mut lexer = Lexer::new(source);
        let tokens = lexer.tokenize();
        let lex_diagnostics = lexer.into_diagnostics();

        for diag in &lex_diagnostics.diagnostics {
            let severity = map_diagnostic_level(&diag.level);
            result.diagnostics.push(LspDiagnostic {
                range: source_index.span_to_range(source, diag.span),
                message: diag.message.clone(),
                severity,
                help: None,
                code: None,
                unnecessary: false,
            });
        }

        if lex_diagnostics.has_errors() {
            return result;
        }

        // 2. 语法分析（项目文件使用 ParserMode::Project，独立脚本使用 ParserMode::Script）
        let mut parser = Parser::new(&tokens).with_mode(parser_mode);
        let parsed_program = parser.parse();
        let parse_diagnostics = parser.diagnostics();

        for diag in &parse_diagnostics.diagnostics {
            let severity = map_diagnostic_level(&diag.level);
            result.diagnostics.push(LspDiagnostic {
                range: source_index.span_to_range(source, diag.span),
                message: diag.message.clone(),
                severity,
                help: None,
                code: None,
                unnecessary: false,
            });
        }

        if parse_diagnostics.has_errors() || parsed_program.is_none() {
            return result;
        }

        let parsed_program = parsed_program.unwrap();
        result.module_name = parsed_program.module.as_ref().map(|m| m.name.clone());

        // 2b. 确保显式 import 的相邻/std 模块已索引，同时索引同目录未列在 deps 的相邻模块供 auto-import 使用
        project_ctx.ensure_imported_modules_indexed(&parsed_program.imports, open_docs);
        if let Some(u) = uri {
            project_ctx.index_sibling_project_files_for_discovery(u, open_docs);
        }
        result.project_symbols = project_ctx.module_symbols.clone();

        // 3. 构建 ModuleContext 并使用 LSP 专用类型检查获取收敛后的函数签名、效应行与 let 绑定类型
        let mut module_context = build_lsp_module_context(&parsed_program);
        if !project_ctx.dependency_interfaces.is_empty() {
            module_context.set_dependency_interfaces(project_ctx.dependency_interfaces.clone());
        }

        let lsp_info = type_check_for_lsp_with_context(&parsed_program.body, module_context);
        let expr_types = lsp_info.expr_types;
        let fn_signatures = lsp_info.function_signatures;
        let let_binding_types = lsp_info.let_binding_types;
        let handler_arm_param_types = lsp_info.handler_arm_param_types;
        let handler_return_param_types = lsp_info.handler_return_param_types;
        let lambda_param_types = lsp_info.lambda_param_types;

        for diag in &lsp_info.diagnostics.diagnostics {
            let severity = map_diagnostic_level(&diag.level);
            result.diagnostics.push(LspDiagnostic {
                range: source_index.span_to_range(source, diag.span),
                message: diag.message.clone(),
                severity,
                help: diag.help.clone(),
                code: diag.code.clone(),
                unnecessary: false,
            });
        }

        // 4a. 先构建外部导入映射（供符号收集、let 推断回退、跨文件 Go-to-Definition、Hover、Rename 与 Completion 使用）
        let mut imported_map: HashMap<String, ExternalSymbolInfo> = HashMap::new();
        let mut module_alias_map: HashMap<String, String> = HashMap::new();

        // 若 std.prelude 在依赖接口中，注入 prelude 标准模块函数到未限定作用域
        if project_ctx.dependency_interfaces.contains_key("std.prelude") {
            let prelude_mods = ["std.core", "std.math", "std.io", "std.string", "std.result"];
            for m in &prelude_mods {
                for ((mod_key, _), sym) in &project_ctx.module_symbols {
                    if mod_key == m && !matches!(sym.kind, KarteSymbolKind::EffectOperation) {
                        imported_map
                            .entry(sym.name.clone())
                            .or_insert_with(|| sym.clone());
                    }
                }
            }
        }

        for import in &parsed_program.imports {
            let mod_name = import.path.join(".");
            if let Some(alias) = &import.alias {
                module_alias_map.insert(alias.clone(), mod_name.clone());
            }
            match &import.specifier {
                ImportSpecifier::Symbols(symbols) => {
                    for sym in symbols {
                        let local_name = sym.alias.clone().unwrap_or_else(|| sym.name.clone());
                        if let Some(ext) = project_ctx
                            .module_symbols
                            .get(&(mod_name.clone(), sym.name.clone()))
                        {
                            imported_map.insert(local_name, ext.clone());
                            result.external_definitions.insert(
                                (sym.span.start, sym.span.end),
                                ExternalLocation {
                                    uri: ext.uri.clone(),
                                    range: ext.range,
                                    hover_text: ext
                                        .type_signature
                                        .as_ref()
                                        .map(|s| format!("{} (from {})", s, ext.module_name)),
                                    module_name: Some(ext.module_name.clone()),
                                    symbol_name: Some(ext.name.clone()),
                                },
                            );
                        }
                    }
                }
                ImportSpecifier::EntireModule => {
                    if let Some(mod_uri) = project_ctx.module_file_uris.get(&mod_name) {
                        result.external_definitions.insert(
                            (import.span.start, import.span.end),
                            ExternalLocation {
                                uri: mod_uri.clone(),
                                range: Range::new(Position::new(0, 0), Position::new(0, 0)),
                                hover_text: Some(format!("module {}", mod_name)),
                                module_name: Some(mod_name.clone()),
                                symbol_name: None,
                            },
                        );
                    }
                }
            }
        }

        // 4b. 收集符号信息（第一遍：收集所有本地定义，含精确 name_span、效应声明、handler/lambda 参数与 let 类型）
        let mut env = NameEnv::new();
        let mut fn_param_names: HashMap<String, Vec<String>> = HashMap::new();
        let param_type_maps = HandlerLambdaParamTypes {
            handler_arm: &handler_arm_param_types,
            handler_return: &handler_return_param_types,
            lambda: &lambda_param_types,
        };
        self.collect_symbols_and_defs(
            source,
            &parsed_program.body,
            &expr_types,
            &fn_signatures,
            &let_binding_types,
            &param_type_maps,
            &imported_map,
            &project_ctx.module_symbols,
            &mut fn_param_names,
            &mut result,
            &mut env,
        );

        // 记录可见导入符号供补全、签名提示与调用参数 inlay hints 使用
        let mut seen_imported: HashSet<String> = HashSet::new();
        for (local_alias, ext) in &imported_map {
            if seen_imported.insert(local_alias.clone()) {
                if ext.kind == KarteSymbolKind::Function {
                    if let Some(sig) = &ext.type_signature {
                        let pnames: Vec<String> = extract_param_labels_from_sig(sig)
                            .into_iter()
                            .map(|label| {
                                label
                                    .split(':')
                                    .next()
                                    .unwrap_or("")
                                    .trim()
                                    .to_string()
                            })
                            .collect();
                        if !pnames.is_empty() {
                            fn_param_names.entry(local_alias.clone()).or_insert(pnames);
                        }
                    }
                }
                let mut item = ext.clone();
                item.name = local_alias.clone();
                result.imported_symbols.push(item);
            }
        }
        // 同时为模块限定调用（如 `utils.sub::multiply`）登记参数名
        for ((_, sym_name), ext) in &project_ctx.module_symbols {
            if ext.kind == KarteSymbolKind::Function {
                if let Some(sig) = &ext.type_signature {
                    let pnames: Vec<String> = extract_param_labels_from_sig(sig)
                        .into_iter()
                        .map(|label| {
                            label
                                .split(':')
                                .next()
                                .unwrap_or("")
                                .trim()
                                .to_string()
                        })
                        .collect();
                    if !pnames.is_empty() {
                        fn_param_names.entry(sym_name.clone()).or_insert(pnames);
                    }
                }
            }
        }

        // 5. 收集标识符与效应引用关系（第二遍：按词法作用域解析所有局部与顶层/外部定义）
        self.collect_identifier_references(
            source,
            &parsed_program.body,
            &mut env,
            &imported_map,
            &module_alias_map,
            &project_ctx.module_symbols,
            &mut result,
        );

        // 6. 收集标识符与浮点字面量类型信息（用于悬停）
        self.collect_identifier_types(&parsed_program.body, &expr_types, &mut result);

        // 6b. 将模式绑定变量、未标注 lambda 参数与 handler 分支参数的推断类型反传到绑定定义点
        let symbol_def_keys: HashSet<(usize, usize)> = result
            .symbols
            .iter()
            .map(|s| (s.span.start, s.span.end))
            .collect();
        let mut propagated_str: Vec<((usize, usize), String)> = Vec::new();
        let mut propagated_ty: Vec<((usize, usize), Type)> = Vec::new();
        let mut param_inferred_types: HashMap<(usize, usize), String> = HashMap::new();
        for (&use_span, &def_pos) in &result.identifier_uses {
            if let Some(ty_str) = result.identifier_type_strings.get(&use_span) {
                if ty_str != "unknown" && ty_str != "_" {
                    param_inferred_types
                        .entry(def_pos)
                        .or_insert_with(|| ty_str.clone());
                }
            }
            if symbol_def_keys.contains(&def_pos) || !result.definition_names.contains_key(&def_pos)
            {
                continue;
            }
            if !result.identifier_type_strings.contains_key(&def_pos) {
                if let Some(ty_str) = result.identifier_type_strings.get(&use_span) {
                    propagated_str.push((def_pos, ty_str.clone()));
                }
            }
            if !result.identifier_types.contains_key(&def_pos) {
                if let Some(ty) = result.identifier_types.get(&use_span) {
                    propagated_ty.push((def_pos, ty.clone()));
                }
            }
        }
        for (k, v) in propagated_str {
            result.identifier_type_strings.entry(k).or_insert(v);
        }
        for (k, v) in propagated_ty {
            result.identifier_types.entry(k).or_insert(v);
        }
        // 为未显式标注类型的 lambda / handler 参数补充从使用处反推的签名
        for sym in &mut result.symbols {
            if sym.kind == KarteSymbolKind::Parameter && sym.type_signature.is_none() {
                if let Some(ty_str) = param_inferred_types.get(&(sym.span.start, sym.span.end)) {
                    sym.type_signature = Some(format!("{}: {}", sym.name, ty_str));
                }
            }
        }

        // 7. 构建真实调用图并收集函数调用参数名 inlay hints
        result.call_graph = CallGraph::build(&parsed_program.body);
        collect_call_param_hints(source, &parsed_program.body, &fn_param_names, &mut result.param_hints);
        result.let_hints.sort_by_key(|h| h.end_offset);
        result.let_hints.dedup_by_key(|h| h.end_offset);
        result.param_hints.sort_by_key(|h| h.offset);
        result.param_hints.dedup_by_key(|h| h.offset);

        // 8. 过滤库模块中的假阳性 `未使用的函数` 诊断，并将真正未使用的函数/变量范围精确收窄到 `name_span` + `UNNECESSARY` 标签
        postprocess_unused_diagnostics(source, source_index, &mut result);

        result
    }

    /// 收集符号定义信息，同时构建名称环境、函数参数名表与 let 推断提示
    #[allow(clippy::too_many_arguments)]
    fn collect_symbols_and_defs(
        &self,
        source: &str,
        expr: &karte_hir::Expr,
        expr_types: &HashMap<usize, Type>,
        fn_signatures: &HashMap<String, FunctionSignature>,
        let_binding_types: &HashMap<(usize, usize), Type>,
        param_type_maps: &HandlerLambdaParamTypes<'_>,
        imported_map: &HashMap<String, ExternalSymbolInfo>,
        module_symbols: &HashMap<(String, String), ExternalSymbolInfo>,
        fn_param_names: &mut HashMap<String, Vec<String>>,
        result: &mut AnalysisResult,
        env: &mut NameEnv,
    ) {
        use karte_hir::Expr;
        macro_rules! walk {
            ($e:expr) => {
                self.collect_symbols_and_defs(
                    source,
                    $e,
                    expr_types,
                    fn_signatures,
                    let_binding_types,
                    param_type_maps,
                    imported_map,
                    module_symbols,
                    fn_param_names,
                    result,
                    env,
                )
            };
        }
        match expr {
            Expr::Block {
                statements,
                final_expr,
                ..
            } => {
                for stmt in statements {
                    self.collect_symbols_from_stmt(
                        source,
                        stmt,
                        expr_types,
                        fn_signatures,
                        let_binding_types,
                        param_type_maps,
                        imported_map,
                        module_symbols,
                        fn_param_names,
                        result,
                        env,
                    );
                }
                if let Some(fe) = final_expr {
                    walk!(fe);
                }
            }
            Expr::Statement { stmt, .. } => {
                self.collect_symbols_from_stmt(
                    source,
                    stmt,
                    expr_types,
                    fn_signatures,
                    let_binding_types,
                    param_type_maps,
                    imported_map,
                    module_symbols,
                    fn_param_names,
                    result,
                    env,
                );
            }
            Expr::FunctionCall { function, args, .. } => {
                walk!(function);
                for arg in args {
                    walk!(arg);
                }
            }
            Expr::BinaryOp { left, right, .. }
            | Expr::Min { left, right, .. }
            | Expr::Max { left, right, .. } => {
                walk!(left);
                walk!(right);
            }
            Expr::UnaryOp { operand, .. } => {
                walk!(operand);
            }
            Expr::If {
                condition,
                then_branch,
                else_branch,
                ..
            } => {
                walk!(condition);
                walk!(then_branch);
                if let Some(eb) = else_branch {
                    walk!(eb);
                }
            }
            Expr::While { condition, body, .. } => {
                walk!(condition);
                walk!(body);
            }
            Expr::ForIn { start, end, body, .. } => {
                walk!(start);
                walk!(end);
                walk!(body);
            }
            Expr::ForArray { array, body, .. } => {
                walk!(array);
                walk!(body);
            }
            Expr::Match { expr: scrutinee, arms, .. } => {
                walk!(scrutinee);
                for arm in arms {
                    env.push_scope();
                    self.collect_pattern_bindings(&arm.pattern, result, env);
                    if let Some(g) = &arm.guard {
                        walk!(g);
                    }
                    walk!(&arm.body);
                    env.pop_scope();
                }
            }
            Expr::Lambda { params, body, .. } => {
                env.push_scope();
                for p in params {
                    let p_pos = (p.span.start, p.span.end);
                    let p_name_span = find_param_name_span(source, p.span, &p.name);
                    let resolved_ty = p.type_annotation.as_ref().or_else(|| {
                        param_type_maps
                            .lambda
                            .get(&p_pos)
                            .filter(|t| !matches!(t, Type::Unknown | Type::Var(_)))
                    });
                    if let Some(ty) = resolved_ty {
                        result.let_types.insert(p_pos, ty.clone());
                        if let Some(ns) = p_name_span {
                            result.let_types.insert((ns.start, ns.end), ty.clone());
                        }
                    }
                    env.insert(&p.name, p_pos);
                    result.definition_names.insert(p_pos, p.name.clone());
                    result.symbols.push(SymbolInfo {
                        name: p.name.clone(),
                        kind: KarteSymbolKind::Parameter,
                        span: p.span,
                        type_signature: resolved_ty.map(|t| format!("{}: {}", p.name, format_type(t))),
                        name_span: p_name_span,
                    });
                }
                walk!(body);
                env.pop_scope();
            }
            Expr::EffectHandleStructured {
                body,
                arms,
                return_clause,
                ..
            } => {
                walk!(body);
                for arm in arms {
                    let hir_arm_params = param_type_maps
                        .handler_arm
                        .get(&(arm.span.start, arm.span.end));
                    let op_sig = result
                        .effect_op_sigs
                        .get(&(arm.effect_name.clone(), arm.op_name.clone()))
                        .cloned()
                        .or_else(|| {
                            let qual = format!("{}.{}", arm.effect_name, arm.op_name);
                            module_symbols
                                .values()
                                .find(|s| {
                                    s.kind == KarteSymbolKind::EffectOperation && s.name == qual
                                })
                                .and_then(|s| s.type_signature.clone())
                        });
                    let op_param_types: Vec<Option<String>> = op_sig
                        .as_deref()
                        .map(|sig| {
                            extract_param_labels_from_sig(sig)
                                .into_iter()
                                .map(|lbl| {
                                    lbl.split_once(':')
                                        .map(|(_, ty)| ty.trim().to_string())
                                        .or_else(|| {
                                            let t = lbl.trim();
                                            if t.is_empty() { None } else { Some(t.to_string()) }
                                        })
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    let param_spans = find_handler_arm_param_spans(source, arm.span, &arm.params);

                    env.push_scope();
                    for (idx, param_name) in arm.params.iter().enumerate() {
                        if let Some(ps) = param_spans.get(idx).copied().flatten() {
                            let p_pos = (ps.start, ps.end);
                            let hir_ty = hir_arm_params
                                .and_then(|list| list.get(idx))
                                .map(|(_, ty)| ty)
                                .filter(|t| !matches!(t, Type::Unknown | Type::Var(_)));
                            if let Some(ty) = hir_ty {
                                result.let_types.insert(p_pos, ty.clone());
                            }
                            let type_sig = hir_ty
                                .map(|ty| format!("{}: {}", param_name, format_type(ty)))
                                .or_else(|| {
                                    op_param_types
                                        .get(idx)
                                        .and_then(|t| t.as_ref())
                                        .map(|ty| format!("{}: {}", param_name, ty))
                                });
                            env.insert(param_name, p_pos);
                            result.definition_names.insert(p_pos, param_name.clone());
                            result.symbols.push(SymbolInfo {
                                name: param_name.clone(),
                                kind: KarteSymbolKind::Parameter,
                                span: ps,
                                type_signature: type_sig,
                                name_span: Some(ps),
                            });
                        }
                    }
                    walk!(&arm.body);
                    env.pop_scope();
                }
                if let Some(rc) = return_clause {
                    env.push_scope();
                    if let Some(ps) = find_return_clause_param_span(source, rc.span, &rc.param) {
                        let p_pos = (ps.start, ps.end);
                        let body_ptr = body.as_ref() as *const karte_hir::Expr as usize;
                        let resolved_ty = param_type_maps
                            .handler_return
                            .get(&(rc.span.start, rc.span.end))
                            .map(|(_, ty)| ty)
                            .or_else(|| expr_types.get(&body_ptr))
                            .filter(|t| !matches!(t, Type::Unknown | Type::Var(_)));
                        if let Some(ty) = resolved_ty {
                            result.let_types.insert(p_pos, ty.clone());
                        }
                        let ret_ty = resolved_ty.map(|t| format!("{}: {}", rc.param, format_type(t)));
                        env.insert(&rc.param, p_pos);
                        result.definition_names.insert(p_pos, rc.param.clone());
                        result.symbols.push(SymbolInfo {
                            name: rc.param.clone(),
                            kind: KarteSymbolKind::Parameter,
                            span: ps,
                            type_signature: ret_ty,
                            name_span: Some(ps),
                        });
                    }
                    walk!(&rc.body);
                    env.pop_scope();
                }
            }
            Expr::EffectResume { value, .. } => {
                walk!(value);
            }
            Expr::EffectPerformNamed { args, .. }
            | Expr::Constructor { args, .. }
            | Expr::QualifiedConstructor { args, .. } => {
                for arg in args {
                    walk!(arg);
                }
            }
            Expr::EffectPerform { tag, payload, .. } => {
                walk!(tag);
                walk!(payload);
            }
            Expr::EffectHandle { tag, handler, body, .. } => {
                walk!(tag);
                walk!(handler);
                walk!(body);
            }
            Expr::Assignment { target, value, .. } => {
                walk!(target);
                walk!(value);
            }
            Expr::ArrayLiteral { elements, .. } | Expr::TupleLiteral { elements, .. } => {
                for elem in elements {
                    walk!(elem);
                }
            }
            Expr::Index { array, index, .. } => {
                walk!(array);
                walk!(index);
            }
            Expr::StructLiteral { fields, .. } => {
                for f in fields {
                    walk!(&f.value);
                }
            }
            Expr::FieldAccess { object, .. } | Expr::TupleAccess { object, .. } => {
                walk!(object);
            }
            Expr::Reference { expr: inner, .. }
            | Expr::Dereference { expr: inner, .. }
            | Expr::TypeCast { expr: inner, .. }
            | Expr::CharToString { expr: inner, .. }
            | Expr::ToString { expr: inner, .. }
            | Expr::HeapAllocate { value: inner, .. } => {
                walk!(inner);
            }
            Expr::Abs { value, .. } => {
                walk!(value);
            }
            Expr::Clamp { value, min_val, max_val, .. } => {
                walk!(value);
                walk!(min_val);
                walk!(max_val);
            }
            Expr::ArrayLen { array, .. } => {
                walk!(array);
            }
            Expr::Trim { string, .. } => {
                walk!(string);
            }
            Expr::Return { value, .. } => {
                if let Some(v) = value {
                    walk!(v);
                }
            }
            _ => {}
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn collect_symbols_from_stmt(
        &self,
        source: &str,
        stmt: &karte_hir::Statement,
        expr_types: &HashMap<usize, Type>,
        fn_signatures: &HashMap<String, FunctionSignature>,
        let_binding_types: &HashMap<(usize, usize), Type>,
        param_type_maps: &HandlerLambdaParamTypes<'_>,
        imported_map: &HashMap<String, ExternalSymbolInfo>,
        module_symbols: &HashMap<(String, String), ExternalSymbolInfo>,
        fn_param_names: &mut HashMap<String, Vec<String>>,
        result: &mut AnalysisResult,
        env: &mut NameEnv,
    ) {
        use karte_hir::Statement;
        match stmt {
            Statement::FunctionDef {
                name,
                type_params,
                params,
                return_type,
                effects,
                is_kernel,
                span,
                body,
                ..
            } => {
                let body_ptr = body as *const karte_hir::Expr as usize;
                let checked_sig = fn_signatures.get(name);
                let inferred_ret_ty = checked_sig
                    .map(|s| &s.return_type)
                    .or_else(|| expr_types.get(&body_ptr));
                let inferred_ret_str = inferred_ret_ty
                    .filter(|t| !matches!(t, Type::Unknown | Type::Var(_)))
                    .map(format_type);
                let effective_return_type = return_type.as_ref().or(inferred_ret_ty);

                // 优先显示显式效应行或经收敛求解后的非纯效应行
                let inferred_eff = checked_sig.map(|s| s.effects.clone());
                let effective_effects = match (effects.as_ref(), inferred_eff.as_ref()) {
                    (Some(explicit), _) if !explicit.is_pure() => Some(explicit),
                    (_, Some(inferred)) if !inferred.is_pure() => Some(inferred),
                    (Some(explicit), _) => Some(explicit),
                    _ => None,
                };
                let sig = format_function_signature(
                    name,
                    type_params,
                    params,
                    effective_return_type,
                    effective_effects,
                    *is_kernel,
                );

                let def_pos = (span.start, span.end);
                let fn_name_span = find_decl_name_span(source, *span, "fn", name);
                result.symbols.push(SymbolInfo {
                    name: name.clone(),
                    kind: KarteSymbolKind::Function,
                    span: *span,
                    type_signature: Some(sig),
                    name_span: fn_name_span,
                });
                result.function_inferences.insert(
                    def_pos,
                    FunctionInferenceInfo {
                        span: *span,
                        has_explicit_return_type: checked_sig
                            .map(|s| s.has_explicit_return_type)
                            .unwrap_or(return_type.is_some()),
                        has_explicit_effects: checked_sig
                            .map(|s| s.has_explicit_effects)
                            .unwrap_or(effects.is_some()),
                        inferred_return_type: inferred_ret_str,
                        inferred_effects: inferred_eff,
                    },
                );
                fn_param_names.insert(
                    name.clone(),
                    params.iter().map(|p| p.name.clone()).collect(),
                );
                env.insert(name, def_pos);
                result.definition_names.insert(def_pos, name.clone());

                // 函数参数
                env.push_scope();
                for p in params {
                    let p_pos = (p.span.start, p.span.end);
                    let p_name_span = find_param_name_span(source, p.span, &p.name);
                    env.insert(&p.name, p_pos);
                    result.symbols.push(SymbolInfo {
                        name: p.name.clone(),
                        kind: KarteSymbolKind::Parameter,
                        span: p.span,
                        type_signature: p
                            .type_annotation
                            .as_ref()
                            .map(|t| format!("{}: {}", p.name, format_type(t))),
                        name_span: p_name_span,
                    });
                    result.definition_names.insert(p_pos, p.name.clone());
                }
                self.collect_symbols_and_defs(
                    source,
                    body,
                    expr_types,
                    fn_signatures,
                    let_binding_types,
                    param_type_maps,
                    imported_map,
                    module_symbols,
                    fn_param_names,
                    result,
                    env,
                );
                env.pop_scope();
            }
            Statement::EffectDef {
                name,
                operations,
                span,
                ..
            } => {
                let def_pos = (span.start, span.end);
                let eff_sig = format_effect_signature(name, operations);
                let eff_name_span = find_decl_name_span(source, *span, "effect", name);
                result.symbols.push(SymbolInfo {
                    name: name.clone(),
                    kind: KarteSymbolKind::Effect,
                    span: *span,
                    type_signature: Some(eff_sig.clone()),
                    name_span: eff_name_span,
                });
                env.insert(name, def_pos);
                result.definition_names.insert(def_pos, name.clone());
                result.effect_defs.insert(name.clone(), *span);
                result.effect_sigs.insert(name.clone(), eff_sig);

                for op in operations {
                    let op_sig = format_effect_op_signature(op);
                    let qualified_op = format!("{}.{}", name, op.name);
                    let op_pos = (op.span.start, op.span.end);
                    let op_name_span = find_decl_name_span(source, op.span, "fn", &op.name);
                    result.symbols.push(SymbolInfo {
                        name: qualified_op.clone(),
                        kind: KarteSymbolKind::EffectOperation,
                        span: op.span,
                        type_signature: Some(op_sig.clone()),
                        name_span: op_name_span,
                    });
                    result.definition_names.insert(op_pos, qualified_op);
                    result
                        .effect_op_defs
                        .insert((name.clone(), op.name.clone()), op.span);
                    result
                        .effect_op_sigs
                        .insert((name.clone(), op.name.clone()), op_sig);
                }
            }
            Statement::Let {
                name,
                pattern,
                type_annotation,
                value,
                span,
            } => {
                let sym_name = if let Some(pat) = pattern {
                    if let karte_hir::Pattern::Variable { name: vn, .. } = pat.as_ref() {
                        vn.clone()
                    } else {
                        name.clone()
                    }
                } else {
                    name.clone()
                };
                if let Some(pat) = pattern {
                    self.collect_pattern_bindings(pat, result, env);
                }
                let val_ptr = value as *const karte_hir::Expr as usize;
                let inferred_ty = let_binding_types
                    .get(&(span.start, span.end))
                    .or_else(|| expr_types.get(&val_ptr));
                let ast_fallback_ty = infer_fallback_expr_type(value, imported_map, module_symbols);
                let effective_inferred = inferred_ty
                    .filter(|t| !matches!(t, Type::Unknown | Type::Var(_)))
                    .cloned()
                    .or(ast_fallback_ty);
                let let_type = type_annotation
                    .as_ref()
                    .map(format_type)
                    .or_else(|| effective_inferred.as_ref().map(format_type))
                    .or_else(|| inferred_ty.map(format_type));
                let let_name_span =
                    find_let_binding_name_span(source, *span, pattern.as_deref(), &sym_name);

                if let Some(resolved_ty) = type_annotation.as_ref().or(effective_inferred.as_ref())
                {
                    if let Some(ns) = let_name_span {
                        result.let_types.insert((ns.start, ns.end), resolved_ty.clone());
                    }
                    result
                        .let_types
                        .insert((span.start, span.end), resolved_ty.clone());
                }

                // 为未显式标注类型的 `let` / `let mut` 绑定记录简洁的 TYPE inlay hint
                if type_annotation.is_none()
                    && sym_name != "_"
                    && !sym_name.starts_with("__tuple_tmp_")
                {
                    if let Some(ty) = effective_inferred.as_ref() {
                        if !matches!(ty, Type::Unknown | Type::Var(_)) {
                            let label = format_type(ty);
                            if label != "unknown" && label != "_" {
                                if let Some(ns) = let_name_span {
                                    let after = source.get(ns.end..).unwrap_or("");
                                    if !after.trim_start().starts_with(':') {
                                        result.let_hints.push(LetBindingHint {
                                            end_offset: ns.end,
                                            type_label: label,
                                        });
                                    }
                                }
                            }
                        }
                    }
                }

                let def_pos = (span.start, span.end);
                env.insert(&sym_name, def_pos);
                result.definition_names.insert(def_pos, sym_name.clone());
                result.symbols.push(SymbolInfo {
                    name: sym_name,
                    kind: KarteSymbolKind::Variable,
                    span: *span,
                    type_signature: let_type,
                    name_span: let_name_span,
                });

                // 递归进入 `let` 右值（如 `let r = handle ... { ... };` 内可能包含嵌套 `let`）
                self.collect_symbols_and_defs(
                    source,
                    value,
                    expr_types,
                    fn_signatures,
                    let_binding_types,
                    param_type_maps,
                    imported_map,
                    module_symbols,
                    fn_param_names,
                    result,
                    env,
                );
            }
            Statement::TypeDef {
                name,
                type_params,
                variants,
                span,
                ..
            } => {
                let def_pos = (span.start, span.end);
                let tp_str = format_type_params(type_params);
                let enum_sig = format!(
                    "{}{{ {} }}",
                    if tp_str.is_empty() {
                        String::new()
                    } else {
                        format!("{} ", tp_str)
                    },
                    variants
                        .iter()
                        .map(|v| v.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                );
                let enum_name_span = find_decl_name_span(source, *span, "enum", name);
                result.symbols.push(SymbolInfo {
                    name: name.clone(),
                    kind: KarteSymbolKind::Enum,
                    span: *span,
                    type_signature: Some(enum_sig),
                    name_span: enum_name_span,
                });
                env.insert(name, def_pos);
                result.definition_names.insert(def_pos, name.clone());

                for variant in variants {
                    let variant_name = &variant.name;
                    let variant_sig = if variant.data_types.is_empty() {
                        name.clone()
                    } else {
                        format!(
                            "{}({})",
                            variant_name,
                            variant
                                .data_types
                                .iter()
                                .map(format_type)
                                .collect::<Vec<_>>()
                                .join(", ")
                        )
                    };
                    result.symbols.push(SymbolInfo {
                        name: format!("{}::{}", name, variant_name),
                        kind: KarteSymbolKind::EnumVariant,
                        span: *span,
                        type_signature: Some(variant_sig),
                        name_span: None,
                    });
                    env.insert(variant_name, def_pos);
                }
            }
            Statement::StructDef {
                name,
                type_params,
                fields,
                span,
                ..
            } => {
                let field_strs: Vec<String> = fields
                    .iter()
                    .map(|f| format!("{}: {}", f.name, format_type(&f.field_type)))
                    .collect();
                let tp_str = format_type_params(type_params);
                let def_pos = (span.start, span.end);
                let struct_name_span = find_decl_name_span(source, *span, "struct", name);
                result.symbols.push(SymbolInfo {
                    name: name.clone(),
                    kind: KarteSymbolKind::Struct,
                    span: *span,
                    type_signature: Some(format!(
                        "struct{} {{ {} }}",
                        tp_str,
                        field_strs.join(", ")
                    )),
                    name_span: struct_name_span,
                });
                env.insert(name, def_pos);
                result.definition_names.insert(def_pos, name.clone());
            }
            Statement::Expression { expr, .. } => {
                self.collect_symbols_and_defs(
                    source,
                    expr,
                    expr_types,
                    fn_signatures,
                    let_binding_types,
                    param_type_maps,
                    imported_map,
                    module_symbols,
                    fn_param_names,
                    result,
                    env,
                );
            }
            Statement::Assignment { value, .. } => {
                self.collect_symbols_and_defs(
                    source,
                    value,
                    expr_types,
                    fn_signatures,
                    let_binding_types,
                    param_type_maps,
                    imported_map,
                    module_symbols,
                    fn_param_names,
                    result,
                    env,
                );
            }
        }
    }

    /// 从模式中提取变量绑定（支持 Variable、Tuple、Binding `@`、Constructor、Struct）
    fn collect_pattern_bindings(
        &self,
        pattern: &karte_hir::Pattern,
        result: &mut AnalysisResult,
        env: &mut NameEnv,
    ) {
        use karte_hir::Pattern;
        match pattern {
            Pattern::Variable { name, span } => {
                let pos = (span.start, span.end);
                env.insert(name, pos);
                result.definition_names.insert(pos, name.clone());
            }
            Pattern::Binding {
                name,
                pattern: inner,
                span,
            } => {
                let name_end = (span.start + name.len()).min(span.end);
                let pos = (span.start, name_end);
                env.insert(name, pos);
                result.definition_names.insert(pos, name.clone());
                self.collect_pattern_bindings(inner, result, env);
            }
            Pattern::Tuple { elements, .. } => {
                for elem in elements {
                    self.collect_pattern_bindings(elem, result, env);
                }
            }
            Pattern::Constructor { args, .. } | Pattern::QualifiedConstructor { args, .. } => {
                for arg in args {
                    self.collect_pattern_bindings(arg, result, env);
                }
            }
            Pattern::Struct { fields, .. } => {
                for field in fields {
                    self.collect_pattern_bindings(&field.pattern, result, env);
                }
            }
            _ => {}
        }
    }

    /// 收集标识符与效应引用关系（使用位置 → 本地/外部定义位置，严格遵循词法作用域）
    #[allow(clippy::too_many_arguments)]
    fn collect_identifier_references(
        &self,
        source: &str,
        expr: &karte_hir::Expr,
        env: &mut NameEnv,
        imported_map: &HashMap<String, ExternalSymbolInfo>,
        module_alias_map: &HashMap<String, String>,
        module_symbols: &HashMap<(String, String), ExternalSymbolInfo>,
        result: &mut AnalysisResult,
    ) {
        use karte_hir::Expr;
        match expr {
            Expr::Identifier { name, span } => {
                if let Some(def_pos) = env.lookup(name) {
                    result.identifier_uses.insert((span.start, span.end), def_pos);
                } else if let Some(ext) = imported_map.get(name) {
                    result.external_definitions.insert(
                        (span.start, span.end),
                        ExternalLocation {
                            uri: ext.uri.clone(),
                            range: ext.range,
                            hover_text: ext
                                .type_signature
                                .as_ref()
                                .map(|s| format!("{} (from {})", s, ext.module_name)),
                            module_name: Some(ext.module_name.clone()),
                            symbol_name: Some(ext.name.clone()),
                        },
                    );
                }
            }
            Expr::ModuleSymbolAccess {
                module_path,
                symbol,
                span,
            } => {
                let mod_key = if module_path.len() == 1 {
                    module_alias_map
                        .get(&module_path[0])
                        .cloned()
                        .unwrap_or_else(|| module_path[0].clone())
                } else {
                    module_path.join(".")
                };
                if let Some(ext) = module_symbols.get(&(mod_key, symbol.clone())) {
                    result.external_definitions.insert(
                        (span.start, span.end),
                        ExternalLocation {
                            uri: ext.uri.clone(),
                            range: ext.range,
                            hover_text: ext
                                .type_signature
                                .as_ref()
                                .map(|s| format!("{} (from {})", s, ext.module_name)),
                            module_name: Some(ext.module_name.clone()),
                            symbol_name: Some(ext.name.clone()),
                        },
                    );
                }
            }
            Expr::EffectPerformNamed {
                effect_name,
                op_name,
                args,
                span,
            } => {
                record_effect_ref_spans(
                    source,
                    *span,
                    effect_name,
                    op_name,
                    imported_map,
                    result,
                );
                for arg in args {
                    self.collect_identifier_references(
                        source,
                        arg,
                        env,
                        imported_map,
                        module_alias_map,
                        module_symbols,
                        result,
                    );
                }
            }
            Expr::EffectHandleStructured {
                body,
                arms,
                return_clause,
                ..
            } => {
                self.collect_identifier_references(
                    source,
                    body,
                    env,
                    imported_map,
                    module_alias_map,
                    module_symbols,
                    result,
                );
                for arm in arms {
                    record_effect_ref_spans(
                        source,
                        arm.span,
                        &arm.effect_name,
                        &arm.op_name,
                        imported_map,
                        result,
                    );
                    let param_spans = find_handler_arm_param_spans(source, arm.span, &arm.params);
                    env.push_scope();
                    for (idx, param) in arm.params.iter().enumerate() {
                        if let Some(ps) = param_spans.get(idx).copied().flatten() {
                            env.insert(param, (ps.start, ps.end));
                        } else {
                            env.insert(param, (arm.span.start, arm.span.end));
                        }
                    }
                    self.collect_identifier_references(
                        source,
                        &arm.body,
                        env,
                        imported_map,
                        module_alias_map,
                        module_symbols,
                        result,
                    );
                    env.pop_scope();
                }
                if let Some(rc) = return_clause {
                    env.push_scope();
                    if let Some(ps) = find_return_clause_param_span(source, rc.span, &rc.param) {
                        env.insert(&rc.param, (ps.start, ps.end));
                    } else {
                        env.insert(&rc.param, (rc.span.start, rc.span.end));
                    }
                    self.collect_identifier_references(
                        source,
                        &rc.body,
                        env,
                        imported_map,
                        module_alias_map,
                        module_symbols,
                        result,
                    );
                    env.pop_scope();
                }
            }
            Expr::EffectResume { value, .. } => {
                self.collect_identifier_references(
                    source,
                    value,
                    env,
                    imported_map,
                    module_alias_map,
                    module_symbols,
                    result,
                );
            }
            Expr::EffectPerform { tag, payload, .. } => {
                self.collect_identifier_references(
                    source,
                    tag,
                    env,
                    imported_map,
                    module_alias_map,
                    module_symbols,
                    result,
                );
                self.collect_identifier_references(
                    source,
                    payload,
                    env,
                    imported_map,
                    module_alias_map,
                    module_symbols,
                    result,
                );
            }
            Expr::EffectHandle {
                tag, handler, body, ..
            } => {
                self.collect_identifier_references(
                    source,
                    tag,
                    env,
                    imported_map,
                    module_alias_map,
                    module_symbols,
                    result,
                );
                self.collect_identifier_references(
                    source,
                    handler,
                    env,
                    imported_map,
                    module_alias_map,
                    module_symbols,
                    result,
                );
                self.collect_identifier_references(
                    source,
                    body,
                    env,
                    imported_map,
                    module_alias_map,
                    module_symbols,
                    result,
                );
            }
            Expr::Block {
                statements,
                final_expr,
                ..
            } => {
                env.push_scope();
                for stmt in statements {
                    self.collect_stmt_refs(
                        source,
                        stmt,
                        env,
                        imported_map,
                        module_alias_map,
                        module_symbols,
                        result,
                    );
                }
                if let Some(fe) = final_expr {
                    self.collect_identifier_references(
                        source,
                        fe,
                        env,
                        imported_map,
                        module_alias_map,
                        module_symbols,
                        result,
                    );
                }
                env.pop_scope();
            }
            Expr::Statement { stmt, .. } => {
                self.collect_stmt_refs(
                    source,
                    stmt,
                    env,
                    imported_map,
                    module_alias_map,
                    module_symbols,
                    result,
                );
            }
            Expr::BinaryOp { left, right, .. }
            | Expr::Min { left, right, .. }
            | Expr::Max { left, right, .. } => {
                self.collect_identifier_references(source, left, env, imported_map, module_alias_map, module_symbols, result);
                self.collect_identifier_references(source, right, env, imported_map, module_alias_map, module_symbols, result);
            }
            Expr::UnaryOp { operand, .. } => {
                self.collect_identifier_references(source, operand, env, imported_map, module_alias_map, module_symbols, result);
            }
            Expr::FunctionCall { function, args, .. } => {
                if let Expr::Identifier { span, .. } = function.as_ref() {
                    result.call_callee_spans.insert((span.start, span.end));
                }
                self.collect_identifier_references(source, function, env, imported_map, module_alias_map, module_symbols, result);
                for arg in args {
                    self.collect_identifier_references(source, arg, env, imported_map, module_alias_map, module_symbols, result);
                }
            }
            Expr::If { condition, then_branch, else_branch, .. } => {
                self.collect_identifier_references(source, condition, env, imported_map, module_alias_map, module_symbols, result);
                self.collect_identifier_references(source, then_branch, env, imported_map, module_alias_map, module_symbols, result);
                if let Some(eb) = else_branch {
                    self.collect_identifier_references(source, eb, env, imported_map, module_alias_map, module_symbols, result);
                }
            }
            Expr::While { condition, body, .. } => {
                self.collect_identifier_references(source, condition, env, imported_map, module_alias_map, module_symbols, result);
                self.collect_identifier_references(source, body, env, imported_map, module_alias_map, module_symbols, result);
            }
            Expr::Match { expr: scrutinee, arms, .. } => {
                self.collect_identifier_references(source, scrutinee, env, imported_map, module_alias_map, module_symbols, result);
                for arm in arms {
                    env.push_scope();
                    self.bind_pattern_vars_to_env(&arm.pattern, env);
                    if let Some(g) = &arm.guard {
                        self.collect_identifier_references(source, g, env, imported_map, module_alias_map, module_symbols, result);
                    }
                    self.collect_identifier_references(source, &arm.body, env, imported_map, module_alias_map, module_symbols, result);
                    env.pop_scope();
                }
            }
            Expr::Lambda { params, body, span, .. } => {
                index_lambda_header_type_refs(
                    source,
                    *span,
                    body.span().start,
                    imported_map,
                    module_alias_map,
                    module_symbols,
                    result,
                );
                env.push_scope();
                for p in params {
                    env.insert(&p.name, (p.span.start, p.span.end));
                }
                self.collect_identifier_references(source, body, env, imported_map, module_alias_map, module_symbols, result);
                env.pop_scope();
            }
            Expr::Assignment { target, value, .. } => {
                if let Expr::Identifier { span, .. } = target.as_ref() {
                    result
                        .assignment_target_spans
                        .insert((span.start, span.end));
                }
                self.collect_identifier_references(source, target, env, imported_map, module_alias_map, module_symbols, result);
                self.collect_identifier_references(source, value, env, imported_map, module_alias_map, module_symbols, result);
            }
            Expr::ArrayLiteral { elements, .. } | Expr::TupleLiteral { elements, .. } => {
                for elem in elements {
                    self.collect_identifier_references(source, elem, env, imported_map, module_alias_map, module_symbols, result);
                }
            }
            Expr::Index { array, index, .. } => {
                self.collect_identifier_references(source, array, env, imported_map, module_alias_map, module_symbols, result);
                self.collect_identifier_references(source, index, env, imported_map, module_alias_map, module_symbols, result);
            }
            Expr::StructLiteral { name, fields, span } => {
                let end = (span.start + name.len()).min(span.end);
                if end > span.start {
                    if let Some(def_pos) = env.lookup(name) {
                        result.identifier_uses.insert((span.start, end), def_pos);
                    } else if let Some(ext) = imported_map.get(name) {
                        result.external_definitions.insert(
                            (span.start, end),
                            ExternalLocation {
                                uri: ext.uri.clone(),
                                range: ext.range,
                                hover_text: ext
                                    .type_signature
                                    .as_ref()
                                    .map(|s| format!("{} (from {})", s, ext.module_name)),
                                module_name: Some(ext.module_name.clone()),
                                symbol_name: Some(ext.name.clone()),
                            },
                        );
                    }
                }
                for field in fields {
                    self.collect_identifier_references(source, &field.value, env, imported_map, module_alias_map, module_symbols, result);
                }
            }
            Expr::FieldAccess { object, field, span } => {
                // 精确定位 `.field` 中字段名的 span（供 semantic tokens 高亮 PROPERTY）
                let obj_end = object.span().end.min(source.len());
                let expr_end = span.end.min(source.len());
                if obj_end <= expr_end {
                    if let Some(rel) = source[obj_end..expr_end].rfind(field.as_str()) {
                        let f_start = obj_end + rel;
                        let f_end = f_start + field.len();
                        result.field_access_spans.push(Span::new(f_start, f_end));
                    }
                }
                self.collect_identifier_references(source, object, env, imported_map, module_alias_map, module_symbols, result);
            }
            Expr::TupleAccess { object, .. } => {
                self.collect_identifier_references(source, object, env, imported_map, module_alias_map, module_symbols, result);
            }
            Expr::Constructor { args, .. } => {
                for arg in args {
                    self.collect_identifier_references(source, arg, env, imported_map, module_alias_map, module_symbols, result);
                }
            }
            Expr::QualifiedConstructor { type_name, args, span, .. } => {
                let end = (span.start + type_name.len()).min(span.end);
                if end > span.start {
                    if let Some(def_pos) = env.lookup(type_name) {
                        result.identifier_uses.insert((span.start, end), def_pos);
                    } else if let Some(ext) = imported_map.get(type_name) {
                        result.external_definitions.insert(
                            (span.start, end),
                            ExternalLocation {
                                uri: ext.uri.clone(),
                                range: ext.name_range,
                                hover_text: ext
                                    .type_signature
                                    .as_ref()
                                    .map(|s| format!("{} (from {})", s, ext.module_name)),
                                module_name: Some(ext.module_name.clone()),
                                symbol_name: Some(ext.name.clone()),
                            },
                        );
                    }
                }
                for arg in args {
                    self.collect_identifier_references(source, arg, env, imported_map, module_alias_map, module_symbols, result);
                }
            }
            Expr::TypeCast { expr: inner, span, .. } => {
                index_type_tokens_in_slice(
                    source,
                    inner.span().end,
                    span.end,
                    imported_map,
                    module_alias_map,
                    module_symbols,
                    result,
                );
                self.collect_identifier_references(source, inner, env, imported_map, module_alias_map, module_symbols, result);
            }
            Expr::Reference { expr: inner, .. }
            | Expr::Dereference { expr: inner, .. }
            | Expr::CharToString { expr: inner, .. }
            | Expr::ToString { expr: inner, .. } => {
                self.collect_identifier_references(source, inner, env, imported_map, module_alias_map, module_symbols, result);
            }
            Expr::Abs { value, .. } => {
                self.collect_identifier_references(source, value, env, imported_map, module_alias_map, module_symbols, result);
            }
            Expr::Clamp { value, min_val, max_val, .. } => {
                self.collect_identifier_references(source, value, env, imported_map, module_alias_map, module_symbols, result);
                self.collect_identifier_references(source, min_val, env, imported_map, module_alias_map, module_symbols, result);
                self.collect_identifier_references(source, max_val, env, imported_map, module_alias_map, module_symbols, result);
            }
            Expr::ArrayLen { array, .. } => {
                self.collect_identifier_references(source, array, env, imported_map, module_alias_map, module_symbols, result);
            }
            Expr::Trim { string, .. } => {
                self.collect_identifier_references(source, string, env, imported_map, module_alias_map, module_symbols, result);
            }
            Expr::Return { value, .. } => {
                if let Some(v) = value {
                    self.collect_identifier_references(source, v, env, imported_map, module_alias_map, module_symbols, result);
                }
            }
            Expr::ForIn { var, start, end, body, span, .. } => {
                self.collect_identifier_references(source, start, env, imported_map, module_alias_map, module_symbols, result);
                self.collect_identifier_references(source, end, env, imported_map, module_alias_map, module_symbols, result);
                env.push_scope();
                env.insert(var, (span.start, span.end));
                self.collect_identifier_references(source, body, env, imported_map, module_alias_map, module_symbols, result);
                env.pop_scope();
            }
            Expr::ForArray { var, array, body, span } => {
                self.collect_identifier_references(source, array, env, imported_map, module_alias_map, module_symbols, result);
                env.push_scope();
                env.insert(var, (span.start, span.end));
                self.collect_identifier_references(source, body, env, imported_map, module_alias_map, module_symbols, result);
                env.pop_scope();
            }
            _ => {}
        }
    }

    fn bind_pattern_vars_to_env(&self, pattern: &karte_hir::Pattern, env: &mut NameEnv) {
        use karte_hir::Pattern;
        match pattern {
            Pattern::Variable { name, span } => {
                env.insert(name, (span.start, span.end));
            }
            Pattern::Binding {
                name,
                pattern: inner,
                span,
            } => {
                let name_end = (span.start + name.len()).min(span.end);
                env.insert(name, (span.start, name_end));
                self.bind_pattern_vars_to_env(inner, env);
            }
            Pattern::Tuple { elements, .. } => {
                for elem in elements {
                    self.bind_pattern_vars_to_env(elem, env);
                }
            }
            Pattern::Constructor { args, .. } | Pattern::QualifiedConstructor { args, .. } => {
                for arg in args {
                    self.bind_pattern_vars_to_env(arg, env);
                }
            }
            Pattern::Struct { fields, .. } => {
                for field in fields {
                    self.bind_pattern_vars_to_env(&field.pattern, env);
                }
            }
            _ => {}
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn collect_stmt_refs(
        &self,
        source: &str,
        stmt: &karte_hir::Statement,
        env: &mut NameEnv,
        imported_map: &HashMap<String, ExternalSymbolInfo>,
        module_alias_map: &HashMap<String, String>,
        module_symbols: &HashMap<(String, String), ExternalSymbolInfo>,
        result: &mut AnalysisResult,
    ) {
        use karte_hir::Statement;
        match stmt {
            Statement::Expression { expr, .. } => {
                self.collect_identifier_references(source, expr, env, imported_map, module_alias_map, module_symbols, result);
            }
            Statement::Let { name, pattern, type_annotation, value, span, .. } => {
                // 索引 `let x: Vec3 = ...` 中的显式类型注解引用
                if type_annotation.is_some() {
                    index_let_type_annotation_refs(
                        source,
                        *span,
                        value.span().start,
                        imported_map,
                        module_alias_map,
                        module_symbols,
                        result,
                    );
                }
                // 先在绑定生效前解析右值（确保 `let x = x + 1` 引用外层 `x`）
                self.collect_identifier_references(source, value, env, imported_map, module_alias_map, module_symbols, result);
                // 再将当前 `let` 绑定注入当前块作用域（精确匹配 `collect_symbols_and_defs` 的 `def_pos`）
                let sym_name = if let Some(pat) = pattern {
                    if let karte_hir::Pattern::Variable { name: vn, .. } = pat.as_ref() {
                        vn.as_str()
                    } else {
                        name.as_str()
                    }
                } else {
                    name.as_str()
                };
                if let Some(pat) = pattern {
                    self.bind_pattern_vars_to_env(pat, env);
                }
                env.insert(sym_name, (span.start, span.end));
            }
            Statement::FunctionDef { name, params, body, span, .. } => {
                // 索引函数头中的参数类型、返回类型与效应行引用（如 `fn vec_x(v: Vec3) -> f64 with Ask`）
                index_fn_header_type_refs(
                    source,
                    *span,
                    body.span().start,
                    imported_map,
                    module_alias_map,
                    module_symbols,
                    result,
                );
                env.insert(name, (span.start, span.end));
                env.push_scope();
                for p in params {
                    env.insert(&p.name, (p.span.start, p.span.end));
                }
                self.collect_identifier_references(source, body, env, imported_map, module_alias_map, module_symbols, result);
                env.pop_scope();
            }
            Statement::StructDef { span, .. } => {
                // 索引结构体字段类型注解（如 `orig: Vec3`, `items: [Sphere]`）
                index_struct_field_type_refs(
                    source,
                    *span,
                    imported_map,
                    module_alias_map,
                    module_symbols,
                    result,
                );
            }
            Statement::TypeDef { span, .. } => {
                // 索引枚举变体载荷类型注解（如 `Lambertian(Vec3)`, `Metal(Vec3, f64)`）
                index_enum_variant_type_refs(
                    source,
                    *span,
                    imported_map,
                    module_alias_map,
                    module_symbols,
                    result,
                );
            }
            Statement::EffectDef { operations, .. } => {
                // 索引效应操作签名中的参数与返回类型注解
                for op in operations {
                    index_fn_header_type_refs(
                        source,
                        op.span,
                        op.span.end,
                        imported_map,
                        module_alias_map,
                        module_symbols,
                        result,
                    );
                }
            }
            Statement::Assignment { target, value, .. } => {
                if let karte_hir::Expr::Identifier { span, .. } = target {
                    result
                        .assignment_target_spans
                        .insert((span.start, span.end));
                }
                self.collect_identifier_references(source, target, env, imported_map, module_alias_map, module_symbols, result);
                self.collect_identifier_references(source, value, env, imported_map, module_alias_map, module_symbols, result);
            }
        }
    }

    /// 收集标识符与浮点字面量的类型信息（用于悬停提示）
    fn collect_identifier_types(
        &self,
        expr: &karte_hir::Expr,
        expr_types: &HashMap<usize, Type>,
        result: &mut AnalysisResult,
    ) {
        use karte_hir::Expr;
        let ptr = expr as *const Expr as usize;

        match expr {
            Expr::Identifier { .. } | Expr::Float { .. } => {
                if let Some(ty) = expr_types.get(&ptr) {
                    let type_str = format_type(ty);
                    let key = (expr.span().start, expr.span().end);
                    result.identifier_type_strings.insert(key, type_str);
                    result.identifier_types.insert(key, ty.clone());
                }
            }
            _ => {}
        }

        match expr {
            Expr::Block { statements, final_expr, .. } => {
                for stmt in statements {
                    self.collect_stmt_types(stmt, expr_types, result);
                }
                if let Some(fe) = final_expr {
                    self.collect_identifier_types(fe, expr_types, result);
                }
            }
            Expr::Statement { stmt, .. } => {
                self.collect_stmt_types(stmt, expr_types, result);
            }
            Expr::BinaryOp { left, right, .. }
            | Expr::Min { left, right, .. }
            | Expr::Max { left, right, .. } => {
                self.collect_identifier_types(left, expr_types, result);
                self.collect_identifier_types(right, expr_types, result);
            }
            Expr::UnaryOp { operand, .. } => {
                self.collect_identifier_types(operand, expr_types, result);
            }
            Expr::FunctionCall { function, args, .. } => {
                self.collect_identifier_types(function, expr_types, result);
                for arg in args {
                    self.collect_identifier_types(arg, expr_types, result);
                }
            }
            Expr::If { condition, then_branch, else_branch, .. } => {
                self.collect_identifier_types(condition, expr_types, result);
                self.collect_identifier_types(then_branch, expr_types, result);
                if let Some(eb) = else_branch {
                    self.collect_identifier_types(eb, expr_types, result);
                }
            }
            Expr::While { condition, body, .. } => {
                self.collect_identifier_types(condition, expr_types, result);
                self.collect_identifier_types(body, expr_types, result);
            }
            Expr::Match { expr: scrutinee, arms, .. } => {
                self.collect_identifier_types(scrutinee, expr_types, result);
                for arm in arms {
                    if let Some(g) = &arm.guard {
                        self.collect_identifier_types(g, expr_types, result);
                    }
                    self.collect_identifier_types(&arm.body, expr_types, result);
                }
            }
            Expr::Lambda { body, .. } => {
                self.collect_identifier_types(body, expr_types, result);
            }
            Expr::Assignment { target, value, .. } => {
                self.collect_identifier_types(target, expr_types, result);
                self.collect_identifier_types(value, expr_types, result);
            }
            Expr::ArrayLiteral { elements, .. } | Expr::TupleLiteral { elements, .. } => {
                for elem in elements {
                    self.collect_identifier_types(elem, expr_types, result);
                }
            }
            Expr::Index { array, index, .. } => {
                self.collect_identifier_types(array, expr_types, result);
                self.collect_identifier_types(index, expr_types, result);
            }
            Expr::StructLiteral { fields, .. } => {
                for field in fields {
                    self.collect_identifier_types(&field.value, expr_types, result);
                }
            }
            Expr::FieldAccess { object, .. } | Expr::TupleAccess { object, .. } => {
                self.collect_identifier_types(object, expr_types, result);
            }
            Expr::Constructor { args, .. }
            | Expr::QualifiedConstructor { args, .. }
            | Expr::EffectPerformNamed { args, .. } => {
                for arg in args {
                    self.collect_identifier_types(arg, expr_types, result);
                }
            }
            Expr::EffectHandleStructured {
                body,
                arms,
                return_clause,
                ..
            } => {
                self.collect_identifier_types(body, expr_types, result);
                for arm in arms {
                    self.collect_identifier_types(&arm.body, expr_types, result);
                }
                if let Some(rc) = return_clause {
                    self.collect_identifier_types(&rc.body, expr_types, result);
                }
            }
            Expr::EffectResume { value, .. } => {
                self.collect_identifier_types(value, expr_types, result);
            }
            Expr::EffectPerform { tag, payload, .. } => {
                self.collect_identifier_types(tag, expr_types, result);
                self.collect_identifier_types(payload, expr_types, result);
            }
            Expr::EffectHandle {
                tag, handler, body, ..
            } => {
                self.collect_identifier_types(tag, expr_types, result);
                self.collect_identifier_types(handler, expr_types, result);
                self.collect_identifier_types(body, expr_types, result);
            }
            Expr::Reference { expr: inner, .. }
            | Expr::Dereference { expr: inner, .. }
            | Expr::TypeCast { expr: inner, .. }
            | Expr::CharToString { expr: inner, .. }
            | Expr::ToString { expr: inner, .. } => {
                self.collect_identifier_types(inner, expr_types, result);
            }
            Expr::Abs { value, .. } => {
                self.collect_identifier_types(value, expr_types, result);
            }
            Expr::Clamp { value, min_val, max_val, .. } => {
                self.collect_identifier_types(value, expr_types, result);
                self.collect_identifier_types(min_val, expr_types, result);
                self.collect_identifier_types(max_val, expr_types, result);
            }
            Expr::ArrayLen { array, .. } => {
                self.collect_identifier_types(array, expr_types, result);
            }
            Expr::Trim { string, .. } => {
                self.collect_identifier_types(string, expr_types, result);
            }
            Expr::Return { value, .. } => {
                if let Some(v) = value {
                    self.collect_identifier_types(v, expr_types, result);
                }
            }
            Expr::ForIn { start, end, body, .. } => {
                self.collect_identifier_types(start, expr_types, result);
                self.collect_identifier_types(end, expr_types, result);
                self.collect_identifier_types(body, expr_types, result);
            }
            Expr::ForArray { array, body, .. } => {
                self.collect_identifier_types(array, expr_types, result);
                self.collect_identifier_types(body, expr_types, result);
            }
            _ => {}
        }
    }

    fn collect_stmt_types(
        &self,
        stmt: &karte_hir::Statement,
        expr_types: &HashMap<usize, Type>,
        result: &mut AnalysisResult,
    ) {
        use karte_hir::Statement;
        match stmt {
            Statement::Expression { expr, .. } => {
                self.collect_identifier_types(expr, expr_types, result);
            }
            Statement::Let { value, .. } => {
                self.collect_identifier_types(value, expr_types, result);
            }
            Statement::FunctionDef { body, .. } => {
                self.collect_identifier_types(body, expr_types, result);
            }
            Statement::Assignment { target, value, .. } => {
                self.collect_identifier_types(target, expr_types, result);
                self.collect_identifier_types(value, expr_types, result);
            }
            _ => {}
        }
    }

    /// 查找指定位置的悬停信息，返回 (类型字符串, 精确范围)
    pub fn get_hover_info(&self, position: Position) -> Option<(String, Range)> {
        self.cached.as_ref()?.get_hover_info(position)
    }

    /// 查找指定位置的定义（支持标识符使用处 → 定义处跳转）
    pub fn get_definition(&self, position: Position) -> Option<Span> {
        self.cached.as_ref()?.get_definition(position)
    }

    /// 查找指定位置的所有引用
    pub fn find_references(&self, position: Position) -> Vec<Span> {
        self.cached
            .as_ref()
            .map(|a| a.find_references(position))
            .unwrap_or_default()
    }

    /// 获取补全建议（上下文感知，按相关度排序）
    pub fn get_completions(&self, position: Position) -> Vec<KarteCompletionItem> {
        match &self.cached {
            Some(analysis) => analysis.get_completions(position),
            None => DocumentAnalysis::completions_for_source("", None, None, position),
        }
    }

    /// 获取文档中的所有符号
    pub fn get_document_symbols(&self) -> Vec<SymbolInfo> {
        self.cached
            .as_ref()
            .map(|a| a.get_document_symbols())
            .unwrap_or_default()
    }

    /// 获取 Signature Help 信息
    pub fn get_signature_help(&self, position: Position) -> Option<SignatureHelp> {
        self.cached.as_ref()?.get_signature_help(position)
    }
}

impl Default for CompilerBridge {
    fn default() -> Self {
        Self::new()
    }
}

/// 在 `let [mut] ident = ...` 语句中精确定位绑定变量名的字节 Span
fn find_let_binding_name_span(
    source: &str,
    stmt_span: Span,
    pattern: Option<&karte_hir::Pattern>,
    name: &str,
) -> Option<Span> {
    if let Some(pat) = pattern {
        return match pat {
            karte_hir::Pattern::Variable { span, .. }
                if span.end > span.start && span.end <= source.len() =>
            {
                Some(*span)
            }
            _ => None,
        };
    }

    let start = stmt_span.start.min(source.len());
    let end = stmt_span.end.min(source.len());
    if start >= end {
        return None;
    }
    let slice = &source[start..end];
    let mut cursor = 0usize;

    // 跳过 `let`
    if !slice.starts_with("let") {
        return None;
    }
    cursor += "let".len();
    let rest = &slice[cursor..];
    let ws1 = rest.len() - rest.trim_start().len();
    if ws1 == 0 {
        return None;
    }
    cursor += ws1;

    // 跳过可选的 `mut` + 空白（仅当 `mut` 后紧跟空白和另一个标识符时，避免误伤 `let mut = 1`）
    if slice[cursor..].starts_with("mut") {
        let after_mut = &slice[cursor + "mut".len()..];
        let ws2 = after_mut.len() - after_mut.trim_start().len();
        if ws2 > 0 && after_mut[ws2..].starts_with(name) {
            cursor += "mut".len() + ws2;
        }
    }

    if slice[cursor..].starts_with(name) {
        Some(Span::new(start + cursor, start + cursor + name.len()))
    } else {
        None
    }
}

/// 在声明（`[pub] [kernel] fn name` / `struct name` / `enum name` / `effect name`）中精确定位声明标识符的 Span
fn find_decl_name_span(source: &str, decl_span: Span, keyword: &str, name: &str) -> Option<Span> {
    let start = decl_span.start.min(source.len());
    let end = decl_span.end.min(source.len());
    if start >= end || name.is_empty() {
        return None;
    }
    let slice = &source[start..end];
    let mut search_from = 0usize;
    while let Some(kw_rel) = slice[search_from..].find(keyword) {
        let kw_pos = search_from + kw_rel;
        let kw_end = kw_pos + keyword.len();
        // 确认 keyword 是独立单词边界
        let left_ok = kw_pos == 0
            || !slice[..kw_pos]
                .chars()
                .next_back()
                .map(|c| c.is_alphanumeric() || c == '_')
                .unwrap_or(false);
        let right_ok = kw_end < slice.len()
            && slice[kw_end..]
                .chars()
                .next()
                .map(|c| c.is_whitespace())
                .unwrap_or(false);
        if left_ok && right_ok {
            let after_kw = &slice[kw_end..];
            let ws = after_kw.len() - after_kw.trim_start().len();
            let name_pos = kw_end + ws;
            if slice[name_pos..].starts_with(name) {
                let name_end = name_pos + name.len();
                let boundary_ok = name_end == slice.len()
                    || !slice[name_end..]
                        .chars()
                        .next()
                        .map(|c| c.is_alphanumeric() || c == '_')
                        .unwrap_or(false);
                if boundary_ok {
                    return Some(Span::new(start + name_pos, start + name_end));
                }
            }
        }
        search_from = kw_end;
    }
    None
}

/// 精确定位函数参数名的 Span（跳过类型标注部分）
fn find_param_name_span(source: &str, param_span: Span, name: &str) -> Option<Span> {
    let start = param_span.start.min(source.len());
    let end = param_span.end.min(source.len());
    if start >= end || name.is_empty() {
        return None;
    }
    let slice = &source[start..end];
    let rel = slice.find(name)?;
    Some(Span::new(start + rel, start + rel + name.len()))
}

/// 从可能带有模块限定前缀的 span（如 `utils.sub::multiply` 或 `import utils::{add}`）中提取精确的标识符子 span
pub fn extract_identifier_subspan(source: &str, outer_span: Span, ident: &str) -> Option<Span> {
    let start = outer_span.start.min(source.len());
    let end = outer_span.end.min(source.len());
    if start >= end || ident.is_empty() {
        return None;
    }
    let slice = &source[start..end];
    if slice == ident {
        return Some(Span::new(start, end));
    }
    // 优先匹配末尾出现的独立标识符（处理 `utils.sub::multiply` -> `multiply`）
    let mut search_end = slice.len();
    while let Some(pos) = slice[..search_end].rfind(ident) {
        let left_ok = pos == 0
            || !slice[..pos]
                .chars()
                .next_back()
                .map(|c| c.is_alphanumeric() || c == '_')
                .unwrap_or(false);
        let after = pos + ident.len();
        let right_ok = after == slice.len()
            || !slice[after..]
                .chars()
                .next()
                .map(|c| c.is_alphanumeric() || c == '_')
                .unwrap_or(false);
        if left_ok && right_ok {
            return Some(Span::new(start + pos, start + after));
        }
        if pos == 0 {
            break;
        }
        search_end = pos;
    }
    None
}

/// 判断名称是否为 Karte 语言关键字（禁止作为 rename 目标）
pub fn is_karte_keyword(name: &str) -> bool {
    matches!(
        name,
        "let"
            | "mut"
            | "fn"
            | "struct"
            | "enum"
            | "effect"
            | "with"
            | "perform"
            | "handle"
            | "resume"
            | "kernel"
            | "pub"
            | "module"
            | "import"
            | "from"
            | "as"
            | "if"
            | "else"
            | "while"
            | "for"
            | "in"
            | "match"
            | "return"
            | "break"
            | "continue"
            | "true"
            | "false"
            | "box"
            | "arc"
            | "free"
    )
}

/// 判断字符串是否为合法的 Karte 标识符
pub fn is_valid_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_alphabetic() || first == '_') {
        return false;
    }
    chars.all(|c| c.is_alphanumeric() || c == '_')
}

/// 从结构化 `Type` 剥离引用/数组/GPU 容器，提取具名用户类型名称（Struct / Sum / Generic）
fn extract_nominal_type_name(ty: &Type) -> Option<String> {
    match ty {
        Type::Struct { name, .. } | Type::Sum { name, .. } => Some(name.clone()),
        Type::Generic { name, args } => {
            if !is_primitive_type_name(name) && name != "Option" && name != "Result" {
                Some(name.clone())
            } else {
                args.iter().find_map(extract_nominal_type_name)
            }
        }
        Type::Reference { inner } => extract_nominal_type_name(inner),
        Type::Array { element } => extract_nominal_type_name(element),
        Type::Tensor { dtype, .. } | Type::Tile { dtype, .. } | Type::SharedMem { dtype, .. } => {
            extract_nominal_type_name(dtype)
        }
        _ => None,
    }
}

fn is_primitive_type_name(name: &str) -> bool {
    matches!(
        name,
        "number"
            | "bool"
            | "string"
            | "char"
            | "never"
            | "()"
            | "Unit"
            | "f16"
            | "bf16"
            | "f32"
            | "f64"
            | "i8"
            | "i16"
            | "i32"
            | "i64"
            | "u8"
            | "u16"
            | "u32"
            | "u64"
            | "usize"
            | "isize"
            | "unknown"
            | "_"
    )
}

/// 递归遍历 AST 收集函数调用实参的参数名 inlay hints（遵循 rust-analyzer 降噪规则）
fn collect_call_param_hints(
    source: &str,
    expr: &karte_hir::Expr,
    fn_param_names: &HashMap<String, Vec<String>>,
    hints: &mut Vec<CallParamHint>,
) {
    use karte_hir::{Expr, Statement};

    match expr {
        Expr::FunctionCall { function, args, .. } => {
            let callee_name = match function.as_ref() {
                Expr::Identifier { name, .. } => Some(name.as_str()),
                Expr::ModuleSymbolAccess { symbol, .. } => Some(symbol.as_str()),
                _ => None,
            };

            if let Some(callee) = callee_name {
                let is_trivial_builtin = matches!(
                    callee,
                    "println" | "print" | "len" | "abs" | "to_string" | "trim" | "char_to_string"
                );
                if !is_trivial_builtin {
                    if let Some(param_names) = fn_param_names.get(callee) {
                        for (param_name, arg_expr) in param_names.iter().zip(args.iter()) {
                            if param_name.is_empty() || param_name.starts_with('_') {
                                continue;
                            }
                            let matches_arg_name = match arg_expr {
                                Expr::Identifier { name, .. } => name == param_name,
                                Expr::FieldAccess { field, .. } => field == param_name,
                                _ => false,
                            };
                            if matches_arg_name {
                                continue;
                            }
                            let arg_span = arg_expr.span();
                            if arg_span.start < source.len() && arg_span.start < arg_span.end {
                                hints.push(CallParamHint {
                                    offset: arg_span.start,
                                    param_name: param_name.clone(),
                                });
                            }
                        }
                    }
                }
            }

            collect_call_param_hints(source, function, fn_param_names, hints);
            for arg in args {
                collect_call_param_hints(source, arg, fn_param_names, hints);
            }
        }
        Expr::Block {
            statements,
            final_expr,
            ..
        } => {
            for stmt in statements {
                match stmt {
                    Statement::Let { value, .. } => {
                        collect_call_param_hints(source, value, fn_param_names, hints);
                    }
                    Statement::Expression { expr, .. } => {
                        collect_call_param_hints(source, expr, fn_param_names, hints);
                    }
                    Statement::FunctionDef { body, .. } => {
                        collect_call_param_hints(source, body, fn_param_names, hints);
                    }
                    Statement::Assignment { target, value, .. } => {
                        collect_call_param_hints(source, target, fn_param_names, hints);
                        collect_call_param_hints(source, value, fn_param_names, hints);
                    }
                    _ => {}
                }
            }
            if let Some(fe) = final_expr {
                collect_call_param_hints(source, fe, fn_param_names, hints);
            }
        }
        Expr::Statement { stmt, .. } => match stmt.as_ref() {
            Statement::Let { value, .. } => {
                collect_call_param_hints(source, value, fn_param_names, hints);
            }
            Statement::Expression { expr, .. } => {
                collect_call_param_hints(source, expr, fn_param_names, hints);
            }
            Statement::FunctionDef { body, .. } => {
                collect_call_param_hints(source, body, fn_param_names, hints);
            }
            Statement::Assignment { target, value, .. } => {
                collect_call_param_hints(source, target, fn_param_names, hints);
                collect_call_param_hints(source, value, fn_param_names, hints);
            }
            _ => {}
        },
        Expr::BinaryOp { left, right, .. }
        | Expr::Min { left, right, .. }
        | Expr::Max { left, right, .. } => {
            collect_call_param_hints(source, left, fn_param_names, hints);
            collect_call_param_hints(source, right, fn_param_names, hints);
        }
        Expr::UnaryOp { operand, .. } => {
            collect_call_param_hints(source, operand, fn_param_names, hints);
        }
        Expr::If {
            condition,
            then_branch,
            else_branch,
            ..
        } => {
            collect_call_param_hints(source, condition, fn_param_names, hints);
            collect_call_param_hints(source, then_branch, fn_param_names, hints);
            if let Some(eb) = else_branch {
                collect_call_param_hints(source, eb, fn_param_names, hints);
            }
        }
        Expr::While { condition, body, .. } => {
            collect_call_param_hints(source, condition, fn_param_names, hints);
            collect_call_param_hints(source, body, fn_param_names, hints);
        }
        Expr::ForIn { start, end, body, .. } => {
            collect_call_param_hints(source, start, fn_param_names, hints);
            collect_call_param_hints(source, end, fn_param_names, hints);
            collect_call_param_hints(source, body, fn_param_names, hints);
        }
        Expr::ForArray { array, body, .. } => {
            collect_call_param_hints(source, array, fn_param_names, hints);
            collect_call_param_hints(source, body, fn_param_names, hints);
        }
        Expr::Match { expr: scrutinee, arms, .. } => {
            collect_call_param_hints(source, scrutinee, fn_param_names, hints);
            for arm in arms {
                if let Some(g) = &arm.guard {
                    collect_call_param_hints(source, g, fn_param_names, hints);
                }
                collect_call_param_hints(source, &arm.body, fn_param_names, hints);
            }
        }
        Expr::Lambda { body, .. } => {
            collect_call_param_hints(source, body, fn_param_names, hints);
        }
        Expr::Assignment { target, value, .. } => {
            collect_call_param_hints(source, target, fn_param_names, hints);
            collect_call_param_hints(source, value, fn_param_names, hints);
        }
        Expr::ArrayLiteral { elements, .. } | Expr::TupleLiteral { elements, .. } => {
            for elem in elements {
                collect_call_param_hints(source, elem, fn_param_names, hints);
            }
        }
        Expr::Index { array, index, .. } => {
            collect_call_param_hints(source, array, fn_param_names, hints);
            collect_call_param_hints(source, index, fn_param_names, hints);
        }
        Expr::StructLiteral { fields, .. } => {
            for f in fields {
                collect_call_param_hints(source, &f.value, fn_param_names, hints);
            }
        }
        Expr::FieldAccess { object, .. } | Expr::TupleAccess { object, .. } => {
            collect_call_param_hints(source, object, fn_param_names, hints);
        }
        Expr::Constructor { args, .. }
        | Expr::QualifiedConstructor { args, .. }
        | Expr::EffectPerformNamed { args, .. } => {
            for arg in args {
                collect_call_param_hints(source, arg, fn_param_names, hints);
            }
        }
        Expr::EffectHandleStructured {
            body,
            arms,
            return_clause,
            ..
        } => {
            collect_call_param_hints(source, body, fn_param_names, hints);
            for arm in arms {
                collect_call_param_hints(source, &arm.body, fn_param_names, hints);
            }
            if let Some(rc) = return_clause {
                collect_call_param_hints(source, &rc.body, fn_param_names, hints);
            }
        }
        Expr::EffectResume { value, .. } => {
            collect_call_param_hints(source, value, fn_param_names, hints);
        }
        Expr::EffectPerform { tag, payload, .. } => {
            collect_call_param_hints(source, tag, fn_param_names, hints);
            collect_call_param_hints(source, payload, fn_param_names, hints);
        }
        Expr::EffectHandle {
            tag, handler, body, ..
        } => {
            collect_call_param_hints(source, tag, fn_param_names, hints);
            collect_call_param_hints(source, handler, fn_param_names, hints);
            collect_call_param_hints(source, body, fn_param_names, hints);
        }
        Expr::Reference { expr: inner, .. }
        | Expr::Dereference { expr: inner, .. }
        | Expr::TypeCast { expr: inner, .. }
        | Expr::CharToString { expr: inner, .. }
        | Expr::ToString { expr: inner, .. } => {
            collect_call_param_hints(source, inner, fn_param_names, hints);
        }
        Expr::Abs { value, .. } => {
            collect_call_param_hints(source, value, fn_param_names, hints);
        }
        Expr::Clamp {
            value,
            min_val,
            max_val,
            ..
        } => {
            collect_call_param_hints(source, value, fn_param_names, hints);
            collect_call_param_hints(source, min_val, fn_param_names, hints);
            collect_call_param_hints(source, max_val, fn_param_names, hints);
        }
        Expr::ArrayLen { array, .. } => {
            collect_call_param_hints(source, array, fn_param_names, hints);
        }
        Expr::Trim { string, .. } => {
            collect_call_param_hints(source, string, fn_param_names, hints);
        }
        Expr::Return { value, .. } => {
            if let Some(v) = value {
                collect_call_param_hints(source, v, fn_param_names, hints);
            }
        }
        _ => {}
    }
}

/// 映射诊断级别
fn map_diagnostic_level(level: &karte_diagnostics::DiagnosticLevel) -> KarteDiagnosticSeverity {
    match level {
        karte_diagnostics::DiagnosticLevel::Error => KarteDiagnosticSeverity::Error,
        karte_diagnostics::DiagnosticLevel::Warning => KarteDiagnosticSeverity::Warning,
        karte_diagnostics::DiagnosticLevel::Info => KarteDiagnosticSeverity::Information,
        karte_diagnostics::DiagnosticLevel::Hint => KarteDiagnosticSeverity::Hint,
    }
}

/// 从 ParsedProgram 构建 ModuleContext
fn build_lsp_module_context(program: &ParsedProgram) -> ModuleContext {
    let mut context = ModuleContext::default();
    if let Some(module_decl) = &program.module {
        context.module_name = Some(module_decl.name.clone());
    }
    for import in &program.imports {
        match &import.specifier {
            ImportSpecifier::Symbols(symbols) => {
                for symbol in symbols {
                    let alias = symbol.alias.clone().unwrap_or_else(|| symbol.name.clone());
                    context.add_import_symbol(import.path.clone(), symbol.name.clone(), alias);
                }
            }
            ImportSpecifier::EntireModule => {
                if let Some(alias) = &import.alias {
                    context.add_import_symbol(import.path.clone(), "*".to_string(), alias.clone());
                }
            }
        }
    }
    context
}

/// 在 `perform Eff.op(...)` 或 `handle ... { Eff.op(...) => ... }` 中精确定位效应名与操作名的子 span，
/// 注册 Go-to-Definition 与 Hover 信息
fn record_effect_ref_spans(
    source: &str,
    outer_span: Span,
    effect_name: &str,
    op_name: &str,
    imported_map: &HashMap<String, ExternalSymbolInfo>,
    result: &mut AnalysisResult,
) {
    let end = outer_span.end.min(source.len());
    let start = outer_span.start.min(end);
    let snippet = &source[start..end];
    let qualified = format!("{}.{}", effect_name, op_name);

    let (eff_range, op_range) = if let Some(rel) = snippet.find(&qualified) {
        let eff_start = start + rel;
        let eff_end = eff_start + effect_name.len();
        let op_start = eff_end + 1; // 跳过 '.'
        let op_end = op_start + op_name.len();
        ((eff_start, eff_end), (op_start, op_end))
    } else {
        ((start, end), (start, end))
    };

    // 绑定效应名 -> effect 声明
    if let Some(&eff_def_span) = result.effect_defs.get(effect_name) {
        result
            .identifier_uses
            .insert(eff_range, (eff_def_span.start, eff_def_span.end));
        if let Some(eff_sig) = result.effect_sigs.get(effect_name) {
            result.span_hovers.insert(eff_range, eff_sig.clone());
        }
    } else if let Some(ext) = imported_map.get(effect_name) {
        result.external_definitions.insert(
            eff_range,
            ExternalLocation {
                uri: ext.uri.clone(),
                range: ext.range,
                hover_text: ext
                    .type_signature
                    .as_ref()
                    .map(|s| format!("{} (from {})", s, ext.module_name)),
                module_name: Some(ext.module_name.clone()),
                symbol_name: Some(ext.name.clone()),
            },
        );
    }

    // 绑定操作名 -> effect 操作声明（回退到 effect 声明）
    if let Some(&op_def_span) = result
        .effect_op_defs
        .get(&(effect_name.to_string(), op_name.to_string()))
    {
        result
            .identifier_uses
            .insert(op_range, (op_def_span.start, op_def_span.end));
        if let Some(op_sig) = result
            .effect_op_sigs
            .get(&(effect_name.to_string(), op_name.to_string()))
        {
            result.span_hovers.insert(
                op_range,
                format!("effect op {}.{}: {}", effect_name, op_name, op_sig),
            );
        }
    } else if let Some(&eff_def_span) = result.effect_defs.get(effect_name) {
        result
            .identifier_uses
            .insert(op_range, (eff_def_span.start, eff_def_span.end));
    }
}

/// 格式化泛型类型参数列表，如 `<T, U>`
fn format_type_params(type_params: &[String]) -> String {
    if type_params.is_empty() {
        String::new()
    } else {
        format!("<{}>", type_params.join(", "))
    }
}

/// 格式化效应行子句，如 ` with Ask, Fail` 或 ` with Ask | e0`；纯效应行返回 None
pub fn format_effect_row_clause(row: &EffectRow) -> Option<String> {
    if row.is_pure() {
        return None;
    }
    let effs: Vec<String> = row.effects.iter().map(|e| e.to_string()).collect();
    if !effs.is_empty() {
        if let Some(rv) = row.tail {
            Some(format!(" with {} | {}", effs.join(", "), rv))
        } else {
            Some(format!(" with {}", effs.join(", ")))
        }
    } else {
        row.tail.map(|rv| format!(" with {}", rv))
    }
}

/// 格式化函数完整签名（含 `kernel`、`<T>` 泛型参数、参数类型、返回类型与 `with Eff` 效应行）
fn format_function_signature(
    name: &str,
    type_params: &[String],
    params: &[karte_hir::Parameter],
    return_type: Option<&Type>,
    effects: Option<&EffectRow>,
    is_kernel: bool,
) -> String {
    let prefix = if is_kernel { "kernel fn" } else { "fn" };
    let tp_str = format_type_params(type_params);
    let param_strs: Vec<String> = params
        .iter()
        .map(|p| {
            p.type_annotation
                .as_ref()
                .map(|t| format!("{}: {}", p.name, format_type(t)))
                .unwrap_or_else(|| p.name.clone())
        })
        .collect();
    let ret_str = return_type
        .map(|t| format!(" -> {}", format_type(t)))
        .unwrap_or_default();
    let eff_str = effects
        .and_then(format_effect_row_clause)
        .unwrap_or_default();
    format!(
        "{} {}{}({}){}{}",
        prefix,
        name,
        tp_str,
        param_strs.join(", "),
        ret_str,
        eff_str
    )
}

/// 格式化效应操作签名：`fn op_name(p: T) -> Ret`
fn format_effect_op_signature(op: &karte_hir::ast::EffectOperationDef) -> String {
    let param_strs: Vec<String> = op
        .params
        .iter()
        .map(|p| {
            p.type_annotation
                .as_ref()
                .map(|t| format!("{}: {}", p.name, format_type(t)))
                .unwrap_or_else(|| p.name.clone())
        })
        .collect();
    format!(
        "fn {}({}) -> {}",
        op.name,
        param_strs.join(", "),
        format_type(&op.return_type)
    )
}

/// 格式化效应声明签名：`effect Ask { fn get_config() -> string }`
fn format_effect_signature(
    name: &str,
    operations: &[karte_hir::ast::EffectOperationDef],
) -> String {
    let ops: Vec<String> = operations.iter().map(format_effect_op_signature).collect();
    if ops.is_empty() {
        format!("effect {} {{}}", name)
    } else {
        format!("effect {} {{ {} }}", name, ops.join(", "))
    }
}

/// 格式化类型为可读字符串
fn format_type(ty: &karte_hir::types::Type) -> String {
    use karte_hir::types::Type;
    match ty {
        Type::Number => "number".to_string(),
        Type::Int(kind) => kind.to_string(),
        Type::Float(kind) => kind.to_string(),
        Type::Bool => "bool".to_string(),
        Type::String => "string".to_string(),
        Type::Unit => "()".to_string(),
        Type::Never => "never".to_string(),
        Type::Var(_) => "_".to_string(),
        Type::Unknown => "unknown".to_string(),
        Type::Function {
            params,
            return_type,
            effects,
        } => {
            let param_strs: Vec<String> = params.iter().map(format_type).collect();
            let eff_str = format_effect_row_clause(effects).unwrap_or_default();
            format!(
                "fn({}) -> {}{}",
                param_strs.join(", "),
                format_type(return_type),
                eff_str
            )
        }
        Type::Closure {
            params,
            return_type,
            effects,
        } => {
            let param_strs: Vec<String> = params.iter().map(format_type).collect();
            let eff_str = format_effect_row_clause(effects).unwrap_or_default();
            format!(
                "closure({}) -> {}{}",
                param_strs.join(", "),
                format_type(return_type),
                eff_str
            )
        }
        Type::Array { element } => format!("[{}]", format_type(element)),
        Type::Sum { name, .. } => name.clone(),
        Type::Struct { name, .. } => name.clone(),
        Type::Tuple(types) => {
            let type_strs: Vec<String> = types.iter().map(format_type).collect();
            format!("({})", type_strs.join(", "))
        }
        Type::Reference { inner } => format!("&{}", format_type(inner)),
        Type::Tensor { dtype, ndim } => format!("Tensor<{}, {}>", format_type(dtype), ndim),
        Type::Tile { dtype, rows, cols } => {
            format!("Tile<{}, {}, {}>", format_type(dtype), rows, cols)
        }
        Type::SharedMem { dtype, len } => format!("SharedMem<{}, {}>", format_type(dtype), len),
        Type::Generic { name, args } => {
            if args.is_empty() {
                name.clone()
            } else {
                let arg_strs: Vec<String> = args.iter().map(format_type).collect();
                format!("{}<{}>", name, arg_strs.join(", "))
            }
        }
    }
}

/// 从签名字符串中提取参数标签列表，如 `fn id<T>(x: T) -> T` -> `["x: T"]`
fn extract_param_labels_from_sig(sig: &str) -> Vec<String> {
    let Some(start) = sig.find('(') else {
        return Vec::new();
    };
    let rest = &sig[start + 1..];
    let mut depth = 0usize;
    let mut end_rel = None;
    for (i, ch) in rest.char_indices() {
        match ch {
            '(' | '<' => depth += 1,
            ')' if depth == 0 => {
                end_rel = Some(i);
                break;
            }
            ')' | '>' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    let Some(end) = end_rel else {
        return Vec::new();
    };
    let params_str = rest[..end].trim();
    if params_str.is_empty() {
        return Vec::new();
    }
    // 按顶层逗号分割（忽略泛型 `<>` 或元组 `()` 内的逗号）
    let mut labels = Vec::new();
    let mut cur_start = 0usize;
    let mut nesting = 0usize;
    for (i, ch) in params_str.char_indices() {
        match ch {
            '<' | '(' => nesting += 1,
            '>' | ')' => nesting = nesting.saturating_sub(1),
            ',' if nesting == 0 => {
                let part = params_str[cur_start..i].trim();
                if !part.is_empty() {
                    labels.push(part.to_string());
                }
                cur_start = i + 1;
            }
            _ => {}
        }
    }
    let last = params_str[cur_start..].trim();
    if !last.is_empty() {
        labels.push(last.to_string());
    }
    labels
}

/// 向前扫描查找包含光标的最近未闭合函数调用，返回 `(callee_name, open_paren_offset, active_param_index)`
fn find_enclosing_call(source: &str, offset: usize) -> Option<(String, usize, usize)> {
    let before = &source[..offset.min(source.len())];
    let mut depth = 0i32;
    let mut comma_count = 0usize;
    let mut open_paren = None;

    for (i, ch) in before.char_indices().rev() {
        match ch {
            ')' => depth += 1,
            '(' => {
                if depth == 0 {
                    open_paren = Some(i);
                    break;
                }
                depth -= 1;
            }
            ',' if depth == 0 => {
                comma_count += 1;
            }
            _ => {}
        }
    }

    let open_pos = open_paren?;
    let pre = before[..open_pos].trim_end();
    // 跳过可选的显式泛型参数调用（如果有），提取标识符/限定名（允许 `.` 与 `::`）
    let callee: String = pre
        .chars()
        .rev()
        .take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '.' || *c == ':')
        .collect::<String>()
        .chars()
        .rev()
        .collect();

    if callee.is_empty() {
        return None;
    }

    Some((callee, open_pos, comma_count))
}

/// 将 Karte Span 转换为 LSP UTF-16 Range（委托 `SourceIndex`）
pub fn span_to_range(source: &str, span: Span) -> Range {
    SourceIndex::new(source).span_to_range(source, span)
}

/// 将 UTF-8 字节偏移量转换为 LSP UTF-16 Position（委托 `SourceIndex`）
pub fn offset_to_position(source: &str, offset: usize) -> Position {
    SourceIndex::new(source).offset_to_position(source, offset)
}

/// 将 LSP UTF-16 Position 转换为 UTF-8 字节偏移量（委托 `SourceIndex`）
pub fn position_to_offset(source: &str, position: Position) -> usize {
    SourceIndex::new(source).position_to_offset(source, position)
}

/// 从函数签名字符串中估计参数数量
fn count_params_in_sig(sig: &str) -> usize {
    // fn name(p1, p2) -> ret 或 fn(p1, p2) -> ret
    let start = sig.find('(').unwrap_or(0);
    let end = sig.find(')').unwrap_or(sig.len());
    if start >= end {
        return 0;
    }
    let params_str = &sig[start + 1..end];
    if params_str.trim().is_empty() {
        return 0;
    }
    params_str.split(',').count()
}

/// 估计光标在函数调用中的当前参数索引（基于逗号数量）
fn estimate_active_param(source: &str, cursor_offset: usize, func_start: usize) -> usize {
    let mut depth = 0;
    let mut comma_count = 0;
    let mut found_open_paren = false;

    for (i, ch) in source[func_start..].char_indices() {
        let abs_offset = func_start + i;
        if abs_offset >= cursor_offset {
            break;
        }
        match ch {
            '(' => {
                found_open_paren = true;
                depth += 1;
            }
            ')' => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            ',' if depth == 1 && found_open_paren => {
                comma_count += 1;
            }
            _ => {}
        }
    }

    comma_count
}

/// 来自 `karte-hir::LspTypeInfo` 的 handler 分支与 lambda 参数收敛类型视图
struct HandlerLambdaParamTypes<'a> {
    handler_arm: &'a HashMap<(usize, usize), Vec<(String, Type)>>,
    handler_return: &'a HashMap<(usize, usize), (String, Type)>,
    lambda: &'a HashMap<(usize, usize), Type>,
}

/// 精确定位 `Effect.op(p1, p2) => ...` 分支头部每个参数的源码 span
fn find_handler_arm_param_spans(
    source: &str,
    arm_span: Span,
    params: &[String],
) -> Vec<Option<Span>> {
    if params.is_empty() {
        return Vec::new();
    }
    let start = arm_span.start.min(source.len());
    let end = arm_span.end.min(source.len());
    if start >= end {
        return vec![None; params.len()];
    }
    let slice = &source[start..end];
    let (tokens, _) = karte_lexer::tokenize(slice);
    let mut found: Vec<Option<Span>> = vec![None; params.len()];
    let mut paren_depth: i32 = 0;
    let mut param_idx = 0usize;

    for tok in &tokens {
        match &tok.token {
            karte_lexer::Token::FatArrow | karte_lexer::Token::LeftBrace if paren_depth == 0 => {
                break;
            }
            karte_lexer::Token::LeftParen => paren_depth += 1,
            karte_lexer::Token::RightParen => {
                paren_depth = (paren_depth - 1).max(0);
                if paren_depth == 0 {
                    break;
                }
            }
            karte_lexer::Token::Identifier(ident) if paren_depth == 1 => {
                if param_idx < params.len() && ident == &params[param_idx] {
                    found[param_idx] = Some(Span::new(start + tok.span.start, start + tok.span.end));
                    param_idx += 1;
                }
            }
            _ => {}
        }
    }
    found
}

/// 精确定位 `return(v) => ...` 子句参数的源码 span
fn find_return_clause_param_span(source: &str, rc_span: Span, param: &str) -> Option<Span> {
    let start = rc_span.start.min(source.len());
    let end = rc_span.end.min(source.len());
    if start >= end {
        return None;
    }
    let slice = &source[start..end];
    let (tokens, _) = karte_lexer::tokenize(slice);
    let mut paren_depth: i32 = 0;
    for tok in &tokens {
        match &tok.token {
            karte_lexer::Token::FatArrow | karte_lexer::Token::LeftBrace if paren_depth == 0 => {
                break;
            }
            karte_lexer::Token::LeftParen => paren_depth += 1,
            karte_lexer::Token::RightParen => {
                paren_depth = (paren_depth - 1).max(0);
                if paren_depth == 0 {
                    break;
                }
            }
            karte_lexer::Token::Identifier(ident) if paren_depth == 1 && ident == param => {
                return Some(Span::new(start + tok.span.start, start + tok.span.end));
            }
            _ => {}
        }
    }
    None
}

/// 从函数签名字符串中提取返回类型（如 `"fn camera_get_ray(...) -> Ray with Rng"` -> `Some("Ray")`）
fn extract_return_type_from_fn_sig(sig: &str) -> Option<String> {
    let mut depth = 0i32;
    let mut close_paren_idx = None;
    for (i, ch) in sig.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    close_paren_idx = Some(i + 1);
                    break;
                }
            }
            _ => {}
        }
    }
    let after_params = &sig[close_paren_idx?..];
    let arrow = after_params.find("->")?;
    let after_arrow = after_params[arrow + 2..].trim();
    let ret = after_arrow
        .split(" with ")
        .next()
        .unwrap_or(after_arrow)
        .trim();
    if ret.is_empty() || ret == "unknown" || ret == "_" {
        None
    } else {
        Some(ret.to_string())
    }
}

/// 将类型字符串解析为结构化 `Type`（用于跨模块调用返回值的 `let` 类型推断回退）
fn parse_type_label_fallback(label: &str) -> Type {
    match label.trim() {
        "number" => Type::Number,
        "f16" => Type::Float(karte_hir::types::FloatKind::F16),
        "bf16" => Type::Float(karte_hir::types::FloatKind::BF16),
        "f32" => Type::Float(karte_hir::types::FloatKind::F32),
        "f64" => Type::Float(karte_hir::types::FloatKind::F64),
        "bool" => Type::Bool,
        "string" => Type::String,
        "()" => Type::Unit,
        "never" => Type::Never,
        other => Type::Struct {
            name: other.to_string(),
            fields: Vec::new(),
        },
    }
}

/// 当类型检查器因跨模块外接签名或未收敛变量返回 `Unknown` 时，结合 AST 与导入函数签名回退推断 `let` 绑定类型
fn infer_fallback_expr_type(
    value: &karte_hir::Expr,
    imported_map: &HashMap<String, ExternalSymbolInfo>,
    module_symbols: &HashMap<(String, String), ExternalSymbolInfo>,
) -> Option<Type> {
    match value {
        karte_hir::Expr::StructLiteral { name, .. } => Some(Type::Struct {
            name: name.clone(),
            fields: Vec::new(),
        }),
        karte_hir::Expr::QualifiedConstructor { type_name, .. } => Some(Type::Sum {
            name: type_name.clone(),
            variants: Vec::new(),
        }),
        karte_hir::Expr::ToString { .. } | karte_hir::Expr::CharToString { .. } => {
            Some(Type::String)
        }
        karte_hir::Expr::TypeCast { target_type, .. } => Some(target_type.clone()),
        karte_hir::Expr::FunctionCall { function, .. } => match function.as_ref() {
            karte_hir::Expr::Identifier { name, .. } => imported_map
                .get(name)
                .and_then(|ext| ext.type_signature.as_deref())
                .and_then(extract_return_type_from_fn_sig)
                .map(|ret| parse_type_label_fallback(&ret)),
            karte_hir::Expr::ModuleSymbolAccess {
                module_path,
                symbol,
                ..
            } => module_symbols
                .get(&(module_path.join("."), symbol.clone()))
                .and_then(|ext| ext.type_signature.as_deref())
                .and_then(extract_return_type_from_fn_sig)
                .map(|ret| parse_type_label_fallback(&ret)),
            _ => None,
        },
        _ => None,
    }
}

/// 记录单个类型/效应注解中的标识符引用（支持本地声明与跨文件导入）
fn record_type_ident_ref(
    ident: &str,
    abs_start: usize,
    abs_end: usize,
    imported_map: &HashMap<String, ExternalSymbolInfo>,
    result: &mut AnalysisResult,
) {
    if is_karte_keyword(ident) || is_primitive_type_name(ident) {
        return;
    }
    if let Some(sym) = result.symbols.iter().find(|s| {
        s.name == ident
            && matches!(
                s.kind,
                KarteSymbolKind::Struct
                    | KarteSymbolKind::Enum
                    | KarteSymbolKind::Effect
                    | KarteSymbolKind::Type
            )
    }) {
        // 跳过类型声明自身的名称 span
        if sym.name_span == Some(Span::new(abs_start, abs_end)) {
            return;
        }
        result
            .identifier_uses
            .insert((abs_start, abs_end), (sym.span.start, sym.span.end));
        return;
    }
    if let Some(ext) = imported_map.get(ident) {
        if matches!(
            ext.kind,
            KarteSymbolKind::Struct
                | KarteSymbolKind::Enum
                | KarteSymbolKind::Effect
                | KarteSymbolKind::Type
        ) {
            result.external_definitions.insert(
                (abs_start, abs_end),
                ExternalLocation {
                    uri: ext.uri.clone(),
                    range: ext.name_range,
                    hover_text: ext
                        .type_signature
                        .as_ref()
                        .map(|s| format!("{} (from {})", s, ext.module_name)),
                    module_name: Some(ext.module_name.clone()),
                    symbol_name: Some(ext.name.clone()),
                },
            );
        }
    }
}

/// 对纯类型表达式源码切片做词法扫描，索引所有普通/泛型/限定类型引用（如 `Vec3`, `Option<Vec3>`, `[Sphere]`, `vec3::Vec3`）
fn index_type_tokens_in_slice(
    source: &str,
    range_start: usize,
    range_end: usize,
    imported_map: &HashMap<String, ExternalSymbolInfo>,
    module_alias_map: &HashMap<String, String>,
    module_symbols: &HashMap<(String, String), ExternalSymbolInfo>,
    result: &mut AnalysisResult,
) {
    let start = range_start.min(source.len());
    let end = range_end.min(source.len());
    if start >= end {
        return;
    }
    let slice = &source[start..end];
    let (tokens, _) = karte_lexer::tokenize(slice);
    let mut i = 0;
    while i < tokens.len() {
        if let karte_lexer::Token::Identifier(ident) = &tokens[i].token {
            // 检查 `module::Type` 形式的跨模块限定类型引用
            if i + 2 < tokens.len()
                && matches!(tokens[i + 1].token, karte_lexer::Token::DoubleColon)
            {
                if let karte_lexer::Token::Identifier(sym_name) = &tokens[i + 2].token {
                    let mod_key = module_alias_map
                        .get(ident)
                        .cloned()
                        .unwrap_or_else(|| ident.clone());
                    if let Some(ext) = module_symbols.get(&(mod_key, sym_name.clone())) {
                        if matches!(
                            ext.kind,
                            KarteSymbolKind::Struct
                                | KarteSymbolKind::Enum
                                | KarteSymbolKind::Effect
                                | KarteSymbolKind::Type
                        ) {
                            let abs_s = start + tokens[i + 2].span.start;
                            let abs_e = start + tokens[i + 2].span.end;
                            result.external_definitions.insert(
                                (abs_s, abs_e),
                                ExternalLocation {
                                    uri: ext.uri.clone(),
                                    range: ext.name_range,
                                    hover_text: ext
                                        .type_signature
                                        .as_ref()
                                        .map(|s| format!("{} (from {})", s, ext.module_name)),
                                    module_name: Some(ext.module_name.clone()),
                                    symbol_name: Some(ext.name.clone()),
                                },
                            );
                        }
                    }
                    i += 3;
                    continue;
                }
            }
            let abs_s = start + tokens[i].span.start;
            let abs_e = start + tokens[i].span.end;
            record_type_ident_ref(ident, abs_s, abs_e, imported_map, result);
        }
        i += 1;
    }
}

/// 索引函数声明或效应操作头部的参数类型、返回类型与效应行（`fn foo(v: Vec3) -> Option<Ray> with Rng`）
fn index_fn_header_type_refs(
    source: &str,
    fn_span: Span,
    body_start: usize,
    imported_map: &HashMap<String, ExternalSymbolInfo>,
    module_alias_map: &HashMap<String, String>,
    module_symbols: &HashMap<(String, String), ExternalSymbolInfo>,
    result: &mut AnalysisResult,
) {
    let start = fn_span.start.min(source.len());
    let limit = body_start.min(fn_span.end).min(source.len());
    if start >= limit {
        return;
    }
    let slice = &source[start..limit];
    let (tokens, _) = karte_lexer::tokenize(slice);

    let mut paren_depth: i32 = 0;
    let mut angle_depth: i32 = 0;
    let mut bracket_depth: i32 = 0;
    let mut seen_param_list = false;
    let mut in_param_type = false;
    let mut type_start_rel: Option<usize> = None;
    let mut after_params_start: Option<usize> = None;

    for tok in &tokens {
        match tok.token {
            karte_lexer::Token::LeftBrace if paren_depth == 0 => {
                if let Some(ap_start) = after_params_start {
                    index_type_tokens_in_slice(
                        source,
                        start + ap_start,
                        start + tok.span.start,
                        imported_map,
                        module_alias_map,
                        module_symbols,
                        result,
                    );
                    after_params_start = None;
                }
                break;
            }
            karte_lexer::Token::LeftParen => {
                paren_depth += 1;
                if paren_depth == 1 && !seen_param_list {
                    in_param_type = false;
                }
            }
            karte_lexer::Token::RightParen => {
                if paren_depth == 1 && !seen_param_list {
                    if in_param_type {
                        if let Some(ts) = type_start_rel.take() {
                            index_type_tokens_in_slice(
                                source,
                                start + ts,
                                start + tok.span.start,
                                imported_map,
                                module_alias_map,
                                module_symbols,
                                result,
                            );
                        }
                        in_param_type = false;
                    }
                    seen_param_list = true;
                    after_params_start = Some(tok.span.end);
                }
                paren_depth = (paren_depth - 1).max(0);
            }
            karte_lexer::Token::Less => angle_depth += 1,
            karte_lexer::Token::Greater => angle_depth = (angle_depth - 1).max(0),
            karte_lexer::Token::LeftBracket => bracket_depth += 1,
            karte_lexer::Token::RightBracket => bracket_depth = (bracket_depth - 1).max(0),
            karte_lexer::Token::Colon
                if paren_depth == 1
                    && !seen_param_list
                    && angle_depth == 0
                    && bracket_depth == 0
                    && !in_param_type =>
            {
                in_param_type = true;
                type_start_rel = Some(tok.span.end);
            }
            karte_lexer::Token::Comma
                if paren_depth == 1
                    && !seen_param_list
                    && angle_depth == 0
                    && bracket_depth == 0
                    && in_param_type =>
            {
                if let Some(ts) = type_start_rel.take() {
                    index_type_tokens_in_slice(
                        source,
                        start + ts,
                        start + tok.span.start,
                        imported_map,
                        module_alias_map,
                        module_symbols,
                        result,
                    );
                }
                in_param_type = false;
            }
            _ => {}
        }
    }

    if let Some(ap_start) = after_params_start {
        index_type_tokens_in_slice(
            source,
            start + ap_start,
            limit,
            imported_map,
            module_alias_map,
            module_symbols,
            result,
        );
    }
}

/// 索引 `let x: Vec3 = ...` 显式类型注解中的类型引用
fn index_let_type_annotation_refs(
    source: &str,
    let_span: Span,
    value_start: usize,
    imported_map: &HashMap<String, ExternalSymbolInfo>,
    module_alias_map: &HashMap<String, String>,
    module_symbols: &HashMap<(String, String), ExternalSymbolInfo>,
    result: &mut AnalysisResult,
) {
    let start = let_span.start.min(source.len());
    let limit = value_start.min(let_span.end).min(source.len());
    if start >= limit {
        return;
    }
    let slice = &source[start..limit];
    let (tokens, _) = karte_lexer::tokenize(slice);
    let mut colon_end: Option<usize> = None;
    for tok in &tokens {
        match tok.token {
            karte_lexer::Token::Colon if colon_end.is_none() => {
                colon_end = Some(tok.span.end);
            }
            karte_lexer::Token::Equal => {
                if let Some(ce) = colon_end {
                    index_type_tokens_in_slice(
                        source,
                        start + ce,
                        start + tok.span.start,
                        imported_map,
                        module_alias_map,
                        module_symbols,
                        result,
                    );
                }
                return;
            }
            _ => {}
        }
    }
}

/// 索引 `struct Foo { a: Vec3, b: Option<Ray> }` 中所有字段的类型注解引用
fn index_struct_field_type_refs(
    source: &str,
    struct_span: Span,
    imported_map: &HashMap<String, ExternalSymbolInfo>,
    module_alias_map: &HashMap<String, String>,
    module_symbols: &HashMap<(String, String), ExternalSymbolInfo>,
    result: &mut AnalysisResult,
) {
    let start = struct_span.start.min(source.len());
    let end = struct_span.end.min(source.len());
    if start >= end {
        return;
    }
    let slice = &source[start..end];
    let (tokens, _) = karte_lexer::tokenize(slice);
    let mut brace_depth: i32 = 0;
    let mut angle_depth: i32 = 0;
    let mut paren_depth: i32 = 0;
    let mut bracket_depth: i32 = 0;
    let mut field_type_start: Option<usize> = None;

    for tok in &tokens {
        match tok.token {
            karte_lexer::Token::LeftBrace => brace_depth += 1,
            karte_lexer::Token::RightBrace => {
                if brace_depth == 1 {
                    if let Some(ts) = field_type_start.take() {
                        index_type_tokens_in_slice(
                            source,
                            start + ts,
                            start + tok.span.start,
                            imported_map,
                            module_alias_map,
                            module_symbols,
                            result,
                        );
                    }
                }
                brace_depth = (brace_depth - 1).max(0);
            }
            karte_lexer::Token::Less => angle_depth += 1,
            karte_lexer::Token::Greater => angle_depth = (angle_depth - 1).max(0),
            karte_lexer::Token::LeftParen => paren_depth += 1,
            karte_lexer::Token::RightParen => paren_depth = (paren_depth - 1).max(0),
            karte_lexer::Token::LeftBracket => bracket_depth += 1,
            karte_lexer::Token::RightBracket => bracket_depth = (bracket_depth - 1).max(0),
            karte_lexer::Token::Colon
                if brace_depth == 1
                    && angle_depth == 0
                    && paren_depth == 0
                    && bracket_depth == 0
                    && field_type_start.is_none() =>
            {
                field_type_start = Some(tok.span.end);
            }
            karte_lexer::Token::Comma
                if brace_depth == 1
                    && angle_depth == 0
                    && paren_depth == 0
                    && bracket_depth == 0 =>
            {
                if let Some(ts) = field_type_start.take() {
                    index_type_tokens_in_slice(
                        source,
                        start + ts,
                        start + tok.span.start,
                        imported_map,
                        module_alias_map,
                        module_symbols,
                        result,
                    );
                }
            }
            _ => {}
        }
    }
}

/// 索引 `enum Material { Lambertian(Vec3), Metal(Vec3, f64) }` 中所有变体载荷的类型注解引用
fn index_enum_variant_type_refs(
    source: &str,
    enum_span: Span,
    imported_map: &HashMap<String, ExternalSymbolInfo>,
    module_alias_map: &HashMap<String, String>,
    module_symbols: &HashMap<(String, String), ExternalSymbolInfo>,
    result: &mut AnalysisResult,
) {
    let start = enum_span.start.min(source.len());
    let end = enum_span.end.min(source.len());
    if start >= end {
        return;
    }
    let slice = &source[start..end];
    let (tokens, _) = karte_lexer::tokenize(slice);
    let mut brace_depth: i32 = 0;
    let mut paren_depth: i32 = 0;
    let mut payload_start: Option<usize> = None;

    for tok in &tokens {
        match tok.token {
            karte_lexer::Token::LeftBrace => brace_depth += 1,
            karte_lexer::Token::RightBrace => brace_depth = (brace_depth - 1).max(0),
            karte_lexer::Token::LeftParen if brace_depth == 1 => {
                if paren_depth == 0 {
                    payload_start = Some(tok.span.end);
                }
                paren_depth += 1;
            }
            karte_lexer::Token::RightParen if brace_depth == 1 => {
                paren_depth = (paren_depth - 1).max(0);
                if paren_depth == 0 {
                    if let Some(ps) = payload_start.take() {
                        index_type_tokens_in_slice(
                            source,
                            start + ps,
                            start + tok.span.start,
                            imported_map,
                            module_alias_map,
                            module_symbols,
                            result,
                        );
                    }
                }
            }
            _ => {}
        }
    }
}

/// 索引 Lambda 头部 `|a: Vec3, b: Ray| -> Vec3` 中的参数与返回类型注解引用
fn index_lambda_header_type_refs(
    source: &str,
    lambda_span: Span,
    body_start: usize,
    imported_map: &HashMap<String, ExternalSymbolInfo>,
    module_alias_map: &HashMap<String, String>,
    module_symbols: &HashMap<(String, String), ExternalSymbolInfo>,
    result: &mut AnalysisResult,
) {
    let start = lambda_span.start.min(source.len());
    let limit = body_start.min(lambda_span.end).min(source.len());
    if start >= limit {
        return;
    }
    let slice = &source[start..limit];
    let (tokens, _) = karte_lexer::tokenize(slice);
    let mut pipe_count = 0usize;
    let mut in_param_type = false;
    let mut type_start: Option<usize> = None;
    let mut ret_start: Option<usize> = None;
    let mut angle_depth: i32 = 0;
    let mut paren_depth: i32 = 0;

    for tok in &tokens {
        match tok.token {
            karte_lexer::Token::Pipe => {
                pipe_count += 1;
                if pipe_count == 2 {
                    if in_param_type {
                        if let Some(ts) = type_start.take() {
                            index_type_tokens_in_slice(
                                source,
                                start + ts,
                                start + tok.span.start,
                                imported_map,
                                module_alias_map,
                                module_symbols,
                                result,
                            );
                        }
                        in_param_type = false;
                    }
                    ret_start = Some(tok.span.end);
                }
            }
            karte_lexer::Token::Less => angle_depth += 1,
            karte_lexer::Token::Greater => angle_depth = (angle_depth - 1).max(0),
            karte_lexer::Token::LeftParen => paren_depth += 1,
            karte_lexer::Token::RightParen => paren_depth = (paren_depth - 1).max(0),
            karte_lexer::Token::Colon
                if pipe_count == 1 && angle_depth == 0 && paren_depth == 0 && !in_param_type =>
            {
                in_param_type = true;
                type_start = Some(tok.span.end);
            }
            karte_lexer::Token::Comma
                if pipe_count == 1 && angle_depth == 0 && paren_depth == 0 && in_param_type =>
            {
                if let Some(ts) = type_start.take() {
                    index_type_tokens_in_slice(
                        source,
                        start + ts,
                        start + tok.span.start,
                        imported_map,
                        module_alias_map,
                        module_symbols,
                        result,
                    );
                }
                in_param_type = false;
            }
            karte_lexer::Token::LeftBrace if pipe_count >= 2 => {
                if let Some(rs) = ret_start.take() {
                    index_type_tokens_in_slice(
                        source,
                        start + rs,
                        start + tok.span.start,
                        imported_map,
                        module_alias_map,
                        module_symbols,
                        result,
                    );
                }
                break;
            }
            _ => {}
        }
    }
    if let Some(rs) = ret_start {
        index_type_tokens_in_slice(
            source,
            start + rs,
            limit,
            imported_map,
            module_alias_map,
            module_symbols,
            result,
        );
    }
}

/// 格式化符号悬停文案，避免重复前缀（如避免 `fn vec3: fn vec3(...)`、`struct Vec3: struct { ... }`、`effect Ask: effect Ask { ... }`）
fn format_symbol_hover(sym: &SymbolInfo, sig: &str) -> String {
    let trimmed = sig.trim();
    match sym.kind {
        KarteSymbolKind::Function => {
            if trimmed.starts_with("fn ") || trimmed.starts_with("kernel fn ") {
                trimmed.to_string()
            } else {
                format!("fn {}: {}", sym.name, trimmed)
            }
        }
        KarteSymbolKind::Effect => {
            if trimmed.starts_with("effect ") {
                trimmed.to_string()
            } else {
                format!("effect {}: {}", sym.name, trimmed)
            }
        }
        KarteSymbolKind::Struct => {
            if trimmed.starts_with(&format!("struct {}", sym.name)) {
                trimmed.to_string()
            } else if let Some(rest) = trimmed.strip_prefix("struct") {
                format!("struct {}{}", sym.name, rest)
            } else {
                format!("struct {}: {}", sym.name, trimmed)
            }
        }
        KarteSymbolKind::Enum => {
            if trimmed.starts_with("enum ") {
                trimmed.to_string()
            } else {
                format!("enum {} {}", sym.name, trimmed)
            }
        }
        KarteSymbolKind::Parameter => {
            if trimmed.starts_with(&format!("{}:", sym.name)) {
                trimmed.to_string()
            } else {
                format!("{}: {}", sym.name, trimmed)
            }
        }
        KarteSymbolKind::Variable => format!("let {}: {}", sym.name, trimmed),
        KarteSymbolKind::EffectOperation => format!("effect op {}: {}", sym.name, trimmed),
        KarteSymbolKind::Type => format!("type {}: {}", sym.name, trimmed),
        KarteSymbolKind::EnumVariant => format!("variant {}: {}", sym.name, trimmed),
        KarteSymbolKind::Module => format!("module {}: {}", sym.name, trimmed),
    }
}

/// 从 `未使用的函数 \`foo\`` / `未使用的变量 \`x\`` 诊断消息中提取符号名
pub fn extract_unused_symbol_name(message: &str) -> Option<&str> {
    let open = message.find('`')?;
    let rest = &message[open + 1..];
    let close = rest.find('`')?;
    let name = rest[..close].trim();
    if name.is_empty() {
        None
    } else {
        Some(name)
    }
}

/// 对未使用函数/变量诊断执行库模块过滤、`name_span` 精确收窄与 `UNNECESSARY` 标记
fn postprocess_unused_diagnostics(
    source: &str,
    source_index: &SourceIndex,
    result: &mut AnalysisResult,
) {
    let is_library_module = result.module_name.is_some()
        && !result
            .symbols
            .iter()
            .any(|s| s.kind == KarteSymbolKind::Function && s.name == "main");

    let symbols = &result.symbols;
    result.diagnostics.retain_mut(|diag| {
        if diag.message.contains("未使用的函数") {
            if is_library_module {
                return false;
            }
            diag.unnecessary = true;
            let diag_start = source_index.position_to_offset(source, diag.range.start);
            let diag_end = source_index.position_to_offset(source, diag.range.end);
            let target_name = extract_unused_symbol_name(&diag.message);
            if let Some(sym) = symbols
                .iter()
                .filter(|s| {
                    s.kind == KarteSymbolKind::Function
                        && target_name.map_or(true, |n| s.name == n)
                })
                .min_by_key(|s| {
                    let overlaps = s.span.start <= diag_end && diag_start <= s.span.end;
                    (!overlaps, s.span.start.abs_diff(diag_start))
                })
            {
                if let Some(ns) = sym.name_span {
                    diag.range = source_index.span_to_range(source, ns);
                }
            }
            return true;
        }

        if diag.message.contains("未使用的变量") || diag.message.contains("未使用的参数") {
            diag.unnecessary = true;
            let diag_start = source_index.position_to_offset(source, diag.range.start);
            let diag_end = source_index.position_to_offset(source, diag.range.end);
            let target_name = extract_unused_symbol_name(&diag.message);
            if let Some(sym) = symbols
                .iter()
                .filter(|s| {
                    matches!(s.kind, KarteSymbolKind::Variable | KarteSymbolKind::Parameter)
                        && target_name.map_or(true, |n| s.name == n)
                })
                .min_by_key(|s| {
                    let overlaps = s.span.start <= diag_end && diag_start <= s.span.end;
                    (!overlaps, s.span.start.abs_diff(diag_start))
                })
            {
                if let Some(ns) = sym.name_span {
                    diag.range = source_index.span_to_range(source, ns);
                }
            }
        }

        true
    });
}

/// Wave 8 跨平台系统库与 O(N) StringBuilder 内建函数签名表
const BUILTIN_SYS_SB_SIGNATURES: &[(&str, &str)] = &[
    ("sys_read_file", "fn sys_read_file(path: string) -> string"),
    ("sys_write_file", "fn sys_write_file(path: string, content: string) -> number"),
    ("sys_file_exists", "fn sys_file_exists(path: string) -> bool"),
    ("sys_remove_file", "fn sys_remove_file(path: string) -> number"),
    ("sys_eprintln", "fn sys_eprintln(msg: string) -> ()"),
    ("sys_env_get", "fn sys_env_get(name: string) -> string"),
    ("sys_clock_ns", "fn sys_clock_ns() -> number"),
    ("sb_new", "fn sb_new(cap: number) -> number"),
    ("sb_push_str", "fn sb_push_str(sb: number, s: string) -> number"),
    ("sb_push_char", "fn sb_push_char(sb: number, ch: number) -> number"),
    ("sb_push_int", "fn sb_push_int(sb: number, val: number) -> number"),
    ("sb_len", "fn sb_len(sb: number) -> number"),
    ("sb_finish", "fn sb_finish(sb: number) -> string"),
];

fn urls_match_canonical(a: &Url, b: &Url) -> bool {
    if a == b {
        return true;
    }
    match (a.to_file_path(), b.to_file_path()) {
        (Ok(pa), Ok(pb)) => {
            let ca = fs::canonicalize(&pa).unwrap_or(pa);
            let cb = fs::canonicalize(&pb).unwrap_or(pb);
            ca == cb
        }
        _ => false,
    }
}
