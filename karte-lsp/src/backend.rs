//! LSP 后端实现
//!
//! 实现 `tower_lsp::LanguageServer` trait：
//! - 严格基于 `SourceIndex` 的 UTF-16 位置映射
//! - 安全的 `prepare_rename` 与同文件/跨文件 `rename`（仅编辑精确 `name_span` 与引用标识符）
//! - 基于 `CallGraph` 的真实 `incoming_calls` / `outgoing_calls`
//! - 真正的 `goto_type_definition`（支持跨文件）
//! - 基于 `karte-lexer` 的 `Formatter`（全文档与范围格式化）
//! - 真正可执行的 `code_action`（非穷尽 match 补全分支、结构体多缺失字段补全、插入推断签名、自动导入）
//! - 全作用域 UTF-16 `semantic_tokens_full`（含修饰符与字段/调用/声明高亮）
//! - 跨文件 `references`、`code_lens` 引用计数与工作区级 `symbol()`

use crate::compiler_bridge::{
    collect_karte_files_recursive, discover_project_files, extract_unused_symbol_name,
    format_effect_row_clause, is_karte_keyword, is_valid_identifier, CompilerBridge,
    DocumentAnalysis, KarteCompletionKind, KarteDiagnosticSeverity, KarteSymbolKind,
    LspDiagnostic,
};
use crate::document_store::DocumentStore;
use crate::formatter::{FormatOptions, Formatter};
use crate::position::SourceIndex;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::RwLock;
use tower_lsp::jsonrpc::Result;
use tower_lsp::lsp_types::*;
use tower_lsp::{Client, LanguageServer};

/// 语义高亮修饰符位掩码（与 `SemanticTokensLegend::token_modifiers` 顺序一致）
const MOD_DECLARATION: u32 = 1 << 0;
const MOD_READONLY: u32 = 1 << 1;
const MOD_MODIFICATION: u32 = 1 << 2;

/// 工作区扫描文件上限（避免误扫超大非项目目录）
const MAX_WORKSPACE_SCAN_FILES: usize = 256;

pub struct Backend {
    client: Client,
    document_store: Arc<RwLock<DocumentStore>>,
    document_analyses: Arc<RwLock<HashMap<Url, DocumentAnalysis>>>,
    workspace_roots: Arc<RwLock<Vec<PathBuf>>>,
}

impl Backend {
    pub fn new(client: Client) -> Self {
        Self {
            client,
            document_store: Arc::new(RwLock::new(DocumentStore::new())),
            document_analyses: Arc::new(RwLock::new(HashMap::new())),
            workspace_roots: Arc::new(RwLock::new(Vec::new())),
        }
    }

    /// 将内部 `LspDiagnostic` 转换为符合 LSP 3.17 的 `tower_lsp::lsp_types::Diagnostic`（含 `UNNECESSARY` 标签）
    pub fn to_lsp_diagnostic(diag: LspDiagnostic) -> Diagnostic {
        let message = match (&diag.help, &diag.code) {
            (Some(help), Some(code)) => {
                format!("[{}] {}\n  💡 {}", code, diag.message, help)
            }
            (None, Some(code)) => format!("[{}] {}", code, diag.message),
            (Some(help), None) => format!("{}\n  💡 {}", diag.message, help),
            (None, None) => diag.message,
        };
        let code = diag.code.map(NumberOrString::String);
        let tags = if diag.unnecessary {
            Some(vec![DiagnosticTag::UNNECESSARY])
        } else {
            None
        };
        Diagnostic {
            range: diag.range,
            severity: Some(match diag.severity {
                KarteDiagnosticSeverity::Error => DiagnosticSeverity::ERROR,
                KarteDiagnosticSeverity::Warning => DiagnosticSeverity::WARNING,
                KarteDiagnosticSeverity::Information => DiagnosticSeverity::INFORMATION,
                KarteDiagnosticSeverity::Hint => DiagnosticSeverity::HINT,
            }),
            code,
            message,
            source: Some("karte".to_string()),
            tags,
            ..Default::default()
        }
    }

    async fn publish_diagnostics(&self, uri: Url, diagnostics: Vec<LspDiagnostic>) {
        let lsp_diagnostics: Vec<Diagnostic> = diagnostics
            .into_iter()
            .map(Self::to_lsp_diagnostic)
            .collect();

        self.client
            .publish_diagnostics(uri, lsp_diagnostics, None)
            .await;
    }

    async fn analyze_document(&self, uri: &Url) {
        let (source, open_docs) = {
            let store = self.document_store.read().await;
            let Some(doc) = store.get(uri) else {
                return;
            };
            (doc.content.clone(), store.snapshot())
        };
        let mut analysis = CompilerBridge::analyze_source_with_uri(uri, &source, &open_docs);

        // 若当前文件仍有 `未使用的函数` 诊断，检查同项目其他文件是否存在跨文件引用；有引用则抑制假阳性
        let has_unused_fn = analysis
            .result
            .diagnostics
            .iter()
            .any(|d| d.message.contains("未使用的函数"));
        if has_unused_fn {
            let project_files = discover_project_files(uri);
            if project_files.len() > 1 {
                let workspace = self.collect_workspace_analyses(Some(uri)).await;
                let self_canon = canonical_uri(uri);
                analysis.result.diagnostics.retain(|diag| {
                    if !diag.message.contains("未使用的函数") {
                        return true;
                    }
                    let Some(fn_name) = extract_unused_symbol_name(&diag.message) else {
                        return true;
                    };
                    let has_cross_file_ref = workspace.iter().any(|(other_uri, other_analysis)| {
                        canonical_uri(other_uri) != self_canon
                            && !other_analysis
                                .collect_external_ref_spans_for(&self_canon, fn_name)
                                .is_empty()
                    });
                    !has_cross_file_ref
                });
            }
        }

        let diagnostics = analysis.result.diagnostics.clone();
        {
            let mut analyses = self.document_analyses.write().await;
            analyses.insert(uri.clone(), analysis);
        }
        self.publish_diagnostics(uri.clone(), diagnostics).await;
    }

    async fn get_or_analyze_document(&self, uri: &Url) -> Option<DocumentAnalysis> {
        if let Some(existing) = self.document_analyses.read().await.get(uri).cloned() {
            return Some(existing);
        }
        let (source, open_docs) = {
            let store = self.document_store.read().await;
            let doc = store.get(uri)?;
            (doc.content.clone(), store.snapshot())
        };
        let analysis = CompilerBridge::analyze_source_with_uri(uri, &source, &open_docs);
        self.document_analyses
            .write()
            .await
            .insert(uri.clone(), analysis.clone());
        Some(analysis)
    }

    /// 获取指定 URI 的缓存文档分析快照（供测试与诊断检查使用）
    pub async fn get_document_analysis(&self, uri: &Url) -> Option<DocumentAnalysis> {
        self.document_analyses.read().await.get(uri).cloned()
    }

    /// 汇总当前打开文档与项目/工作区内所有 `.karte` 文件的分析快照（支持跨文件 rename / references / code_lens / workspace_symbol）
    async fn collect_workspace_analyses(
        &self,
        anchor_uri: Option<&Url>,
    ) -> HashMap<Url, DocumentAnalysis> {
        let mut combined: HashMap<Url, DocumentAnalysis> =
            self.document_analyses.read().await.clone();
        let open_docs = self.document_store.read().await.snapshot();

        // 规范化已打开文件的路径集合，避免因符号链接导致重复条目
        let mut canonical_to_uri: HashMap<PathBuf, Url> = HashMap::new();
        for existing_uri in combined.keys() {
            if let Ok(p) = existing_uri.to_file_path() {
                let canon = fs::canonicalize(&p).unwrap_or(p);
                canonical_to_uri.insert(canon, existing_uri.clone());
            }
        }

        let mut candidate_files: Vec<PathBuf> = Vec::new();
        if let Some(anchor) = anchor_uri {
            candidate_files.extend(discover_project_files(anchor));
        } else {
            // 从所有已打开文档所属项目发现同项目文件
            let open_uris: Vec<Url> = combined.keys().cloned().collect();
            for u in &open_uris {
                candidate_files.extend(discover_project_files(u));
            }
            // 从 initialize() 捕获的工作区根目录扫描未打开的 .karte 文件
            let roots = self.workspace_roots.read().await.clone();
            for root in roots {
                collect_karte_files_recursive(&root, &mut candidate_files);
            }
        }

        candidate_files.sort();
        candidate_files.dedup();
        if candidate_files.len() > MAX_WORKSPACE_SCAN_FILES {
            candidate_files.truncate(MAX_WORKSPACE_SCAN_FILES);
        }

        for path in candidate_files {
            let canon = fs::canonicalize(&path).unwrap_or(path);
            if canonical_to_uri.contains_key(&canon) {
                continue;
            }
            let Ok(file_uri) = Url::from_file_path(&canon) else {
                continue;
            };
            if combined.contains_key(&file_uri) {
                continue;
            }
            let Ok(content) = fs::read_to_string(&canon) else {
                continue;
            };
            let analysis = CompilerBridge::analyze_source_with_uri(&file_uri, &content, &open_docs);
            canonical_to_uri.insert(canon, file_uri.clone());
            combined.insert(file_uri, analysis);
        }

        combined
    }
}

/// 将任意 file:// URI 尽量规范化为 canonical file:// URI（便于跨文件 URI 精确比对）
fn canonical_uri(uri: &Url) -> Url {
    if let Ok(path) = uri.to_file_path() {
        if let Ok(canon) = fs::canonicalize(&path) {
            if let Ok(u) = Url::from_file_path(canon) {
                return u;
            }
        }
    }
    uri.clone()
}

/// 判断 `insert_text` 是否实际包含 LSP snippet 占位符（避免纯文本误标 `SNIPPET`）
fn contains_snippet_placeholder(text: &str) -> bool {
    let bytes = text.as_bytes();
    for i in 0..bytes.len().saturating_sub(1) {
        if bytes[i] == b'$' {
            let next = bytes[i + 1];
            if next.is_ascii_digit() || next == b'{' {
                return true;
            }
        }
    }
    false
}

fn map_symbol_kind(kind: KarteSymbolKind) -> SymbolKind {
    match kind {
        KarteSymbolKind::Function => SymbolKind::FUNCTION,
        KarteSymbolKind::Variable => SymbolKind::VARIABLE,
        KarteSymbolKind::Parameter => SymbolKind::VARIABLE,
        KarteSymbolKind::Type => SymbolKind::CLASS,
        KarteSymbolKind::Enum => SymbolKind::ENUM,
        KarteSymbolKind::Struct => SymbolKind::STRUCT,
        KarteSymbolKind::EnumVariant => SymbolKind::ENUM_MEMBER,
        KarteSymbolKind::Module => SymbolKind::MODULE,
        KarteSymbolKind::Effect => SymbolKind::INTERFACE,
        KarteSymbolKind::EffectOperation => SymbolKind::METHOD,
    }
}

fn map_semantic_token_type(kind: KarteSymbolKind) -> u32 {
    match kind {
        KarteSymbolKind::Module => 0,
        KarteSymbolKind::Type => 1,
        KarteSymbolKind::Enum => 2,
        KarteSymbolKind::Struct => 3,
        KarteSymbolKind::EnumVariant => 4,
        KarteSymbolKind::Function => 5,
        KarteSymbolKind::Variable => 6,
        KarteSymbolKind::Parameter => 7,
        KarteSymbolKind::Effect => 12,
        KarteSymbolKind::EffectOperation => 13,
    }
}

#[tower_lsp::async_trait]
impl LanguageServer for Backend {
    async fn initialize(&self, params: InitializeParams) -> Result<InitializeResult> {
        let mut roots = Vec::new();
        if let Some(folders) = params.workspace_folders {
            for folder in folders {
                if let Ok(path) = folder.uri.to_file_path() {
                    roots.push(path);
                }
            }
        }
        #[allow(deprecated)]
        if roots.is_empty() {
            if let Some(root_uri) = params.root_uri {
                if let Ok(path) = root_uri.to_file_path() {
                    roots.push(path);
                }
            }
        }
        if !roots.is_empty() {
            *self.workspace_roots.write().await = roots;
        }

        Ok(InitializeResult {
            capabilities: ServerCapabilities {
                text_document_sync: Some(TextDocumentSyncCapability::Options(
                    TextDocumentSyncOptions {
                        open_close: Some(true),
                        change: Some(TextDocumentSyncKind::FULL),
                        will_save: None,
                        will_save_wait_until: None,
                        save: Some(TextDocumentSyncSaveOptions::SaveOptions(SaveOptions {
                            include_text: Some(false),
                        })),
                    },
                )),
                completion_provider: Some(CompletionOptions {
                    resolve_provider: Some(false),
                    trigger_characters: Some(vec![
                        ".".to_string(),
                        ":".to_string(),
                        " ".to_string(),
                    ]),
                    ..Default::default()
                }),
                definition_provider: Some(OneOf::Left(true)),
                type_definition_provider: Some(TypeDefinitionProviderCapability::Simple(true)),
                implementation_provider: Some(ImplementationProviderCapability::Simple(true)),
                references_provider: Some(OneOf::Left(true)),
                hover_provider: Some(HoverProviderCapability::Simple(true)),
                signature_help_provider: Some(SignatureHelpOptions {
                    trigger_characters: Some(vec!["(".to_string(), ",".to_string()]),
                    retrigger_characters: Some(vec![")".to_string()]),
                    ..Default::default()
                }),
                document_symbol_provider: Some(OneOf::Left(true)),
                workspace_symbol_provider: Some(OneOf::Left(true)),
                rename_provider: Some(OneOf::Right(RenameOptions {
                    prepare_provider: Some(true),
                    work_done_progress_options: WorkDoneProgressOptions::default(),
                })),
                folding_range_provider: Some(FoldingRangeProviderCapability::Simple(true)),
                code_action_provider: Some(CodeActionProviderCapability::Simple(true)),
                inlay_hint_provider: Some(OneOf::Left(true)),
                semantic_tokens_provider: Some(
                    SemanticTokensServerCapabilities::SemanticTokensOptions(SemanticTokensOptions {
                        work_done_progress_options: WorkDoneProgressOptions::default(),
                        legend: SemanticTokensLegend {
                            token_types: vec![
                                SemanticTokenType::NAMESPACE,   // 0 - module
                                SemanticTokenType::TYPE,        // 1 - type
                                SemanticTokenType::ENUM,        // 2 - enum
                                SemanticTokenType::STRUCT,      // 3 - struct
                                SemanticTokenType::ENUM_MEMBER, // 4 - enum variant
                                SemanticTokenType::FUNCTION,    // 5 - function
                                SemanticTokenType::VARIABLE,    // 6 - variable
                                SemanticTokenType::PARAMETER,   // 7 - parameter
                                SemanticTokenType::NUMBER,      // 8 - number / float / char
                                SemanticTokenType::STRING,      // 9 - string literal
                                SemanticTokenType::KEYWORD,     // 10 - keyword
                                SemanticTokenType::OPERATOR,    // 11 - operator
                                SemanticTokenType::INTERFACE,   // 12 - effect
                                SemanticTokenType::METHOD,      // 13 - effect operation
                                SemanticTokenType::PROPERTY,    // 14 - struct field access
                            ],
                            token_modifiers: vec![
                                SemanticTokenModifier::DECLARATION,  // bit 0
                                SemanticTokenModifier::READONLY,     // bit 1
                                SemanticTokenModifier::MODIFICATION, // bit 2
                            ],
                        },
                        range: None,
                        full: Some(SemanticTokensFullOptions::Bool(true)),
                    }),
                ),
                document_highlight_provider: Some(OneOf::Left(true)),
                document_formatting_provider: Some(OneOf::Left(true)),
                document_range_formatting_provider: Some(OneOf::Left(true)),
                document_on_type_formatting_provider: Some(DocumentOnTypeFormattingOptions {
                    first_trigger_character: "}".to_string(),
                    more_trigger_character: Some(vec![";".to_string()]),
                }),
                code_lens_provider: Some(CodeLensOptions {
                    resolve_provider: Some(true),
                }),
                document_link_provider: Some(DocumentLinkOptions {
                    resolve_provider: Some(true),
                    work_done_progress_options: WorkDoneProgressOptions {
                        work_done_progress: None,
                    },
                }),
                call_hierarchy_provider: Some(CallHierarchyServerCapability::Simple(true)),
                inline_value_provider: Some(OneOf::Left(true)),
                ..Default::default()
            },
            server_info: Some(ServerInfo {
                name: "karte-lsp".to_string(),
                version: Some(env!("CARGO_PKG_VERSION").to_string()),
            }),
        })
    }

    async fn initialized(&self, _: InitializedParams) {
        self.client
            .log_message(MessageType::INFO, "Karte LSP server initialized")
            .await;
    }

    async fn shutdown(&self) -> Result<()> {
        Ok(())
    }

    async fn did_open(&self, params: DidOpenTextDocumentParams) {
        let uri = params.text_document.uri;
        let content = params.text_document.text;
        let version = params.text_document.version;

        {
            let mut store = self.document_store.write().await;
            store.open(uri.clone(), content, version);
        }

        self.analyze_document(&uri).await;
    }

    async fn did_change(&self, params: DidChangeTextDocumentParams) {
        let uri = params.text_document.uri;
        let version = params.text_document.version;

        if let Some(change) = params.content_changes.into_iter().next() {
            {
                let mut store = self.document_store.write().await;
                store.update(&uri, change.text, version);
            }
            self.analyze_document(&uri).await;
        }
    }

    async fn did_save(&self, params: DidSaveTextDocumentParams) {
        self.analyze_document(&params.text_document.uri).await;
    }

    async fn did_close(&self, params: DidCloseTextDocumentParams) {
        let uri = params.text_document.uri;
        self.document_store.write().await.close(&uri);
        self.document_analyses.write().await.remove(&uri);
        self.client.publish_diagnostics(uri, vec![], None).await;
    }

    async fn completion(&self, params: CompletionParams) -> Result<Option<CompletionResponse>> {
        let uri = &params.text_document_position.text_document.uri;
        let position = params.text_document_position.position;
        let analyses = self.document_analyses.read().await;
        let Some(analysis) = analyses.get(uri) else {
            return Ok(None);
        };
        let completions = analysis.get_completions(position);

        let items: Vec<CompletionItem> = completions
            .into_iter()
            .map(|item| {
                let insert_text_format = item.insert_text.as_deref().map(|t| {
                    if contains_snippet_placeholder(t) {
                        InsertTextFormat::SNIPPET
                    } else {
                        InsertTextFormat::PLAIN_TEXT
                    }
                });
                CompletionItem {
                    label: item.label,
                    kind: Some(match item.kind {
                        KarteCompletionKind::Keyword => CompletionItemKind::KEYWORD,
                        KarteCompletionKind::Function => CompletionItemKind::FUNCTION,
                        KarteCompletionKind::Variable => CompletionItemKind::VARIABLE,
                        KarteCompletionKind::Class => CompletionItemKind::CLASS,
                        KarteCompletionKind::Enum => CompletionItemKind::ENUM,
                        KarteCompletionKind::Struct => CompletionItemKind::STRUCT,
                        KarteCompletionKind::EnumVariant => CompletionItemKind::ENUM_MEMBER,
                        KarteCompletionKind::Module => CompletionItemKind::MODULE,
                        KarteCompletionKind::Field => CompletionItemKind::FIELD,
                        KarteCompletionKind::Snippet => CompletionItemKind::SNIPPET,
                        KarteCompletionKind::Interface => CompletionItemKind::INTERFACE,
                        KarteCompletionKind::Method => CompletionItemKind::METHOD,
                    }),
                    detail: item.detail,
                    insert_text: item.insert_text,
                    insert_text_format,
                    ..Default::default()
                }
            })
            .collect();

        Ok(Some(CompletionResponse::Array(items)))
    }

    async fn goto_definition(
        &self,
        params: GotoDefinitionParams,
    ) -> Result<Option<GotoDefinitionResponse>> {
        let uri = params.text_document_position_params.text_document.uri;
        let position = params.text_document_position_params.position;

        let analyses = self.document_analyses.read().await;
        let Some(analysis) = analyses.get(&uri) else {
            return Ok(None);
        };
        if let Some(location) = analysis.get_definition_location(&uri, position) {
            return Ok(Some(GotoDefinitionResponse::Scalar(location)));
        }

        Ok(None)
    }

    async fn goto_type_definition(
        &self,
        params: GotoDefinitionParams,
    ) -> Result<Option<GotoDefinitionResponse>> {
        let uri = params.text_document_position_params.text_document.uri;
        let position = params.text_document_position_params.position;

        let analyses = self.document_analyses.read().await;
        let Some(analysis) = analyses.get(&uri) else {
            return Ok(None);
        };
        if let Some(location) = analysis.get_type_definition_location(&uri, position) {
            return Ok(Some(GotoDefinitionResponse::Scalar(location)));
        }

        Ok(None)
    }

    async fn goto_implementation(
        &self,
        params: GotoDefinitionParams,
    ) -> Result<Option<GotoDefinitionResponse>> {
        self.goto_definition(params).await
    }

    async fn references(&self, params: ReferenceParams) -> Result<Option<Vec<Location>>> {
        let uri = params.text_document_position.text_document.uri;
        let position = params.text_document_position.position;
        let include_declaration = params.context.include_declaration;

        let Some(analysis) = self.document_analyses.read().await.get(&uri).cloned() else {
            return Ok(None);
        };

        // 1. 解析光标目标（支持跨文件与本地符号）
        let mut locations: Vec<Location> = Vec::new();
        let workspace = self.collect_workspace_analyses(Some(&uri)).await;

        if let Some(target) = analysis.prepare_rename(position) {
            if let Some(ext) = target.external_location {
                let target_uri = canonical_uri(&ext.uri);
                // 声明文件内的定义与引用
                if let Some((def_uri, def_analysis)) = workspace
                    .iter()
                    .find(|(u, _)| canonical_uri(u) == target_uri)
                {
                    if let Some(sym) = def_analysis
                        .result
                        .symbols
                        .iter()
                        .find(|s| s.name == target.name)
                    {
                        let def_key = (sym.span.start, sym.span.end);
                        let name_span = sym.name_span;
                        for span in def_analysis.collect_rename_spans_for_def(def_key) {
                            if !include_declaration && Some(span) == name_span {
                                continue;
                            }
                            locations.push(Location {
                                uri: def_uri.clone(),
                                range: def_analysis
                                    .source_index
                                    .span_to_range(&def_analysis.source, span),
                            });
                        }
                    }
                }
                // 所有项目文件中的跨文件引用
                for (other_uri, other_analysis) in &workspace {
                    for span in other_analysis.collect_external_ref_spans_for(&target_uri, &target.name)
                    {
                        locations.push(Location {
                            uri: other_uri.clone(),
                            range: other_analysis
                                .source_index
                                .span_to_range(&other_analysis.source, span),
                        });
                    }
                }
            } else if let Some(def_key) = target.local_def_key {
                let def_name_span = analysis
                    .result
                    .symbols
                    .iter()
                    .find(|s| s.span.start == def_key.0 && s.span.end == def_key.1)
                    .and_then(|s| s.name_span);
                for span in analysis.collect_rename_spans_for_def(def_key) {
                    if !include_declaration && Some(span) == def_name_span {
                        continue;
                    }
                    locations.push(Location {
                        uri: uri.clone(),
                        range: analysis.source_index.span_to_range(&analysis.source, span),
                    });
                }
                // 扫描同项目中引用了该导出符号的其他文件
                let self_canon = canonical_uri(&uri);
                for (other_uri, other_analysis) in &workspace {
                    if canonical_uri(other_uri) == self_canon {
                        continue;
                    }
                    for span in
                        other_analysis.collect_external_ref_spans_for(&self_canon, &target.name)
                    {
                        locations.push(Location {
                            uri: other_uri.clone(),
                            range: other_analysis
                                .source_index
                                .span_to_range(&other_analysis.source, span),
                        });
                    }
                }
            }
        } else {
            // 回退：光标不在精确标识符上但仍在某个符号上
            for span in analysis.find_references(position) {
                locations.push(Location {
                    uri: uri.clone(),
                    range: analysis.source_index.span_to_range(&analysis.source, span),
                });
            }
        }

        // 去重并排序
        locations.sort_by(|a, b| {
            a.uri
                .as_str()
                .cmp(b.uri.as_str())
                .then_with(|| a.range.start.line.cmp(&b.range.start.line))
                .then_with(|| a.range.start.character.cmp(&b.range.start.character))
        });
        locations.dedup();

        if locations.is_empty() {
            Ok(None)
        } else {
            Ok(Some(locations))
        }
    }

    async fn signature_help(
        &self,
        params: SignatureHelpParams,
    ) -> Result<Option<SignatureHelp>> {
        let uri = &params.text_document_position_params.text_document.uri;
        let position = params.text_document_position_params.position;

        let analyses = self.document_analyses.read().await;
        let Some(analysis) = analyses.get(uri) else {
            return Ok(None);
        };
        Ok(analysis.get_signature_help(position))
    }

    async fn hover(&self, params: HoverParams) -> Result<Option<Hover>> {
        let uri = &params.text_document_position_params.text_document.uri;
        let position = params.text_document_position_params.position;

        let analyses = self.document_analyses.read().await;
        let Some(analysis) = analyses.get(uri) else {
            return Ok(None);
        };
        if let Some((info, range)) = analysis.get_hover_info(position) {
            return Ok(Some(Hover {
                contents: HoverContents::Scalar(MarkedString::String(format!(
                    "```karte\n{}\n```",
                    info
                ))),
                range: Some(range),
            }));
        }

        Ok(None)
    }

    #[allow(deprecated)]
    async fn document_symbol(
        &self,
        params: DocumentSymbolParams,
    ) -> Result<Option<DocumentSymbolResponse>> {
        let uri = &params.text_document.uri;
        let analyses = self.document_analyses.read().await;
        let Some(analysis) = analyses.get(uri) else {
            return Ok(None);
        };

        let source = &analysis.source;
        let idx = &analysis.source_index;
        let all_symbols = analysis.get_document_symbols();

        // 将效应操作按所属效应名分组，作为 Effect (INTERFACE) 的子符号 (METHOD)
        let mut effect_ops_by_parent: HashMap<String, Vec<DocumentSymbol>> = HashMap::new();
        for sym in &all_symbols {
            if sym.kind == KarteSymbolKind::EffectOperation {
                if let Some((parent, op_name)) = sym.name.split_once('.') {
                    let range = idx.span_to_range(source, sym.span);
                    let selection_range = sym
                        .name_span
                        .map(|ns| idx.span_to_range(source, ns))
                        .unwrap_or(range);
                    effect_ops_by_parent
                        .entry(parent.to_string())
                        .or_default()
                        .push(DocumentSymbol {
                            name: op_name.to_string(),
                            kind: SymbolKind::METHOD,
                            detail: sym.type_signature.clone(),
                            deprecated: None,
                            range,
                            selection_range,
                            children: None,
                            tags: None,
                        });
                }
            }
        }

        let items: Vec<DocumentSymbol> = all_symbols
            .into_iter()
            .filter(|sym| {
                !matches!(
                    sym.kind,
                    KarteSymbolKind::Parameter
                        | KarteSymbolKind::EnumVariant
                        | KarteSymbolKind::EffectOperation
                )
            })
            .map(|sym| {
                let kind = map_symbol_kind(sym.kind);
                let range = idx.span_to_range(source, sym.span);
                let selection_range = sym
                    .name_span
                    .map(|ns| idx.span_to_range(source, ns))
                    .unwrap_or(range);
                let children = if sym.kind == KarteSymbolKind::Effect {
                    effect_ops_by_parent.remove(&sym.name)
                } else {
                    None
                };
                DocumentSymbol {
                    name: sym.name,
                    kind,
                    detail: sym.type_signature,
                    deprecated: None,
                    range,
                    selection_range,
                    children,
                    tags: None,
                }
            })
            .collect();

        Ok(Some(DocumentSymbolResponse::Nested(items)))
    }

    #[allow(deprecated)]
    async fn symbol(
        &self,
        params: WorkspaceSymbolParams,
    ) -> Result<Option<Vec<SymbolInformation>>> {
        let workspace = self.collect_workspace_analyses(None).await;
        let query = params.query.to_lowercase();

        let mut results = Vec::new();
        for (uri, analysis) in &workspace {
            for sym in &analysis.result.symbols {
                if !query.is_empty() && !sym.name.to_lowercase().contains(&query) {
                    continue;
                }
                if matches!(sym.kind, KarteSymbolKind::Parameter) {
                    continue;
                }
                let range = analysis
                    .source_index
                    .span_to_range(&analysis.source, sym.span);
                results.push(SymbolInformation {
                    name: sym.name.clone(),
                    kind: map_symbol_kind(sym.kind),
                    tags: None,
                    deprecated: None,
                    location: Location {
                        uri: uri.clone(),
                        range,
                    },
                    container_name: analysis.result.module_name.clone(),
                });
            }
        }

        if results.is_empty() {
            Ok(None)
        } else {
            Ok(Some(results))
        }
    }

    async fn prepare_rename(
        &self,
        params: TextDocumentPositionParams,
    ) -> Result<Option<PrepareRenameResponse>> {
        let uri = &params.text_document.uri;
        let position = params.position;

        let analyses = self.document_analyses.read().await;
        let Some(analysis) = analyses.get(uri) else {
            return Ok(None);
        };

        let Some(target) = analysis.prepare_rename(position) else {
            return Ok(None);
        };

        Ok(Some(PrepareRenameResponse::RangeWithPlaceholder {
            range: target.cursor_range,
            placeholder: target.name,
        }))
    }

    async fn rename(&self, params: RenameParams) -> Result<Option<WorkspaceEdit>> {
        let position = params.text_document_position.position;
        let new_name = params.new_name;
        let uri = params.text_document_position.text_document.uri.clone();

        if !is_valid_identifier(&new_name) || is_karte_keyword(&new_name) {
            return Ok(None);
        }

        let Some(analysis) = self.document_analyses.read().await.get(&uri).cloned() else {
            return Ok(None);
        };

        let Some(target) = analysis.prepare_rename(position) else {
            return Ok(None);
        };

        let workspace = self.collect_workspace_analyses(Some(&uri)).await;
        let mut changes: HashMap<Url, Vec<TextEdit>> = HashMap::new();

        let push_edits = |map: &mut HashMap<Url, Vec<TextEdit>>,
                          file_uri: Url,
                          file_analysis: &DocumentAnalysis,
                          spans: Vec<karte_diagnostics::Span>,
                          replacement: &str| {
            let entry = map.entry(file_uri).or_default();
            for span in spans {
                let range = file_analysis
                    .source_index
                    .span_to_range(&file_analysis.source, span);
                if !entry.iter().any(|e| e.range == range) {
                    entry.push(TextEdit {
                        range,
                        new_text: replacement.to_string(),
                    });
                }
            }
        };

        if let Some(ext) = target.external_location {
            let target_canon = canonical_uri(&ext.uri);
            // 1. 更新定义文件中的符号声明 `name_span` 与文件内引用
            if let Some((def_uri, def_analysis)) = workspace
                .iter()
                .find(|(u, _)| canonical_uri(u) == target_canon)
            {
                if let Some(sym) = def_analysis
                    .result
                    .symbols
                    .iter()
                    .find(|s| s.name == target.name)
                {
                    let def_key = (sym.span.start, sym.span.end);
                    let spans = def_analysis.collect_rename_spans_for_def(def_key);
                    push_edits(&mut changes, def_uri.clone(), def_analysis, spans, &new_name);
                }
            }
            // 2. 更新工作区内所有引用了该外部符号的文件（含 import 与调用点）
            for (other_uri, other_analysis) in &workspace {
                let ext_spans =
                    other_analysis.collect_external_ref_spans_for(&target_canon, &target.name);
                if !ext_spans.is_empty() {
                    push_edits(
                        &mut changes,
                        other_uri.clone(),
                        other_analysis,
                        ext_spans,
                        &new_name,
                    );
                }
            }
        } else if let Some(def_key) = target.local_def_key {
            // 1. 仅重命名本文件中的精确 `name_span` 与标识符引用（绝不破坏函数体/结构体体）
            let local_spans = analysis.collect_rename_spans_for_def(def_key);
            if !local_spans.is_empty() {
                push_edits(&mut changes, uri.clone(), &analysis, local_spans, &new_name);
            }
            // 2. 跨文件：更新项目内所有导入/调用了该符号的其他文件
            let self_canon = canonical_uri(&uri);
            for (other_uri, other_analysis) in &workspace {
                if canonical_uri(other_uri) == self_canon {
                    continue;
                }
                let ext_spans =
                    other_analysis.collect_external_ref_spans_for(&self_canon, &target.name);
                if !ext_spans.is_empty() {
                    push_edits(
                        &mut changes,
                        other_uri.clone(),
                        other_analysis,
                        ext_spans,
                        &new_name,
                    );
                }
            }
        }

        changes.retain(|_, edits| !edits.is_empty());
        if changes.is_empty() {
            return Ok(None);
        }

        Ok(Some(WorkspaceEdit {
            changes: Some(changes),
            document_changes: None,
            change_annotations: None,
        }))
    }

    async fn document_highlight(
        &self,
        params: DocumentHighlightParams,
    ) -> Result<Option<Vec<DocumentHighlight>>> {
        let uri = &params.text_document_position_params.text_document.uri;
        let position = params.text_document_position_params.position;

        let analyses = self.document_analyses.read().await;
        let Some(analysis) = analyses.get(uri) else {
            return Ok(None);
        };
        let references = analysis.find_references(position);

        if references.is_empty() {
            Ok(None)
        } else {
            let highlights: Vec<DocumentHighlight> = references
                .iter()
                .map(|span| DocumentHighlight {
                    range: analysis
                        .source_index
                        .span_to_range(&analysis.source, *span),
                    kind: Some(DocumentHighlightKind::TEXT),
                })
                .collect();
            Ok(Some(highlights))
        }
    }

    async fn prepare_call_hierarchy(
        &self,
        params: CallHierarchyPrepareParams,
    ) -> Result<Option<Vec<CallHierarchyItem>>> {
        let uri = &params.text_document_position_params.text_document.uri;
        let position = params.text_document_position_params.position;

        let analyses = self.document_analyses.read().await;
        let Some(analysis) = analyses.get(uri) else {
            return Ok(None);
        };
        let offset = analysis
            .source_index
            .position_to_offset(&analysis.source, position);

        // 1. 若光标正停留在函数调用点上，优先定位到被调用函数
        if let Some((_, &def_pos)) = analysis
            .result
            .identifier_uses
            .iter()
            .filter(|(&(s, e), _)| offset >= s && offset <= e)
            .min_by_key(|(&(s, e), _)| e.saturating_sub(s))
        {
            if let Some(sym) = analysis.result.symbols.iter().find(|s| {
                s.kind == KarteSymbolKind::Function
                    && s.span.start == def_pos.0
                    && s.span.end == def_pos.1
            }) {
                let range = analysis
                    .source_index
                    .span_to_range(&analysis.source, sym.span);
                let selection_range = sym
                    .name_span
                    .map(|ns| analysis.source_index.span_to_range(&analysis.source, ns))
                    .unwrap_or(range);
                return Ok(Some(vec![CallHierarchyItem {
                    name: sym.name.clone(),
                    kind: SymbolKind::FUNCTION,
                    tags: None,
                    detail: sym.type_signature.clone(),
                    uri: uri.clone(),
                    range,
                    selection_range,
                    data: None,
                }]));
            }
        }

        // 2. 匹配包含光标的最窄函数声明
        if let Some(sym) = analysis
            .result
            .symbols
            .iter()
            .filter(|s| {
                s.kind == KarteSymbolKind::Function && offset >= s.span.start && offset <= s.span.end
            })
            .min_by_key(|s| s.span.end.saturating_sub(s.span.start))
        {
            let range = analysis
                .source_index
                .span_to_range(&analysis.source, sym.span);
            let selection_range = sym
                .name_span
                .map(|ns| analysis.source_index.span_to_range(&analysis.source, ns))
                .unwrap_or(range);
            return Ok(Some(vec![CallHierarchyItem {
                name: sym.name.clone(),
                kind: SymbolKind::FUNCTION,
                tags: None,
                detail: sym.type_signature.clone(),
                uri: uri.clone(),
                range,
                selection_range,
                data: None,
            }]));
        }

        Ok(None)
    }

    async fn incoming_calls(
        &self,
        params: CallHierarchyIncomingCallsParams,
    ) -> Result<Option<Vec<CallHierarchyIncomingCall>>> {
        let item = params.item;
        let workspace = self.collect_workspace_analyses(Some(&item.uri)).await;

        let mut incoming_calls = Vec::new();
        for (doc_uri, doc_analysis) in &workspace {
            let callers = doc_analysis.result.call_graph.incoming_for(&item.name);
            for (caller_name, caller_span, call_sites) in callers {
                let sym_opt = doc_analysis.result.symbols.iter().find(|s| {
                    s.kind == KarteSymbolKind::Function
                        && s.span.start == caller_span.start
                        && s.span.end == caller_span.end
                });
                let range = doc_analysis
                    .source_index
                    .span_to_range(&doc_analysis.source, caller_span);
                let selection_range = sym_opt
                    .and_then(|s| s.name_span)
                    .map(|ns| {
                        doc_analysis
                            .source_index
                            .span_to_range(&doc_analysis.source, ns)
                    })
                    .unwrap_or(range);
                let from_ranges: Vec<Range> = call_sites
                    .into_iter()
                    .map(|s| {
                        doc_analysis
                            .source_index
                            .span_to_range(&doc_analysis.source, s)
                    })
                    .collect();

                incoming_calls.push(CallHierarchyIncomingCall {
                    from: CallHierarchyItem {
                        name: caller_name,
                        kind: SymbolKind::FUNCTION,
                        tags: None,
                        detail: sym_opt.and_then(|s| s.type_signature.clone()),
                        uri: doc_uri.clone(),
                        range,
                        selection_range,
                        data: None,
                    },
                    from_ranges,
                });
            }
        }

        if incoming_calls.is_empty() {
            Ok(None)
        } else {
            Ok(Some(incoming_calls))
        }
    }

    async fn outgoing_calls(
        &self,
        params: CallHierarchyOutgoingCallsParams,
    ) -> Result<Option<Vec<CallHierarchyOutgoingCall>>> {
        let item = params.item;
        let uri = &item.uri;

        let Some(analysis) = self.document_analyses.read().await.get(uri).cloned() else {
            return Ok(None);
        };

        let callees = analysis.result.call_graph.outgoing_for(&item.name);
        let mut outgoing_calls = Vec::new();

        for (callee_name, callee_module, call_sites) in callees {
            let from_ranges: Vec<Range> = call_sites
                .iter()
                .map(|s| analysis.source_index.span_to_range(&analysis.source, *s))
                .collect();

            // 1. 先查找本文件内定义的目标函数
            if callee_module.is_none() {
                if let Some(sym) = analysis
                    .result
                    .symbols
                    .iter()
                    .find(|s| s.kind == KarteSymbolKind::Function && s.name == callee_name)
                {
                    let range = analysis
                        .source_index
                        .span_to_range(&analysis.source, sym.span);
                    let selection_range = sym
                        .name_span
                        .map(|ns| analysis.source_index.span_to_range(&analysis.source, ns))
                        .unwrap_or(range);
                    outgoing_calls.push(CallHierarchyOutgoingCall {
                        to: CallHierarchyItem {
                            name: sym.name.clone(),
                            kind: SymbolKind::FUNCTION,
                            tags: None,
                            detail: sym.type_signature.clone(),
                            uri: uri.clone(),
                            range,
                            selection_range,
                            data: None,
                        },
                        from_ranges,
                    });
                    continue;
                }
            }

            // 2. 再查找跨文件导入/模块函数
            let ext_opt = if let Some(mod_name) = &callee_module {
                analysis
                    .result
                    .project_symbols
                    .get(&(mod_name.clone(), callee_name.clone()))
            } else {
                analysis
                    .result
                    .imported_symbols
                    .iter()
                    .find(|s| s.kind == KarteSymbolKind::Function && s.name == callee_name)
            };
            if let Some(ext) = ext_opt {
                outgoing_calls.push(CallHierarchyOutgoingCall {
                    to: CallHierarchyItem {
                        name: ext.name.clone(),
                        kind: SymbolKind::FUNCTION,
                        tags: None,
                        detail: ext.type_signature.clone(),
                        uri: ext.uri.clone(),
                        range: ext.range,
                        selection_range: ext.name_range,
                        data: None,
                    },
                    from_ranges,
                });
            }
        }

        if outgoing_calls.is_empty() {
            Ok(None)
        } else {
            Ok(Some(outgoing_calls))
        }
    }

    async fn semantic_tokens_full(
        &self,
        params: SemanticTokensParams,
    ) -> Result<Option<SemanticTokensResult>> {
        let uri = &params.text_document.uri;
        let Some(doc_analysis) = self.get_or_analyze_document(uri).await else {
            return Ok(None);
        };
        let source = &doc_analysis.source;
        let idx = &doc_analysis.source_index;
        let result = &doc_analysis.result;

        // (byte_start, priority, line, utf16_col, utf16_len, token_type, modifiers)
        let mut raw_tokens: Vec<(usize, u8, u32, u32, u32, u32, u32)> = Vec::new();

        let push_span_token = |out: &mut Vec<(usize, u8, u32, u32, u32, u32, u32)>,
                               start: usize,
                               end: usize,
                               priority: u8,
                               token_type: u32,
                               modifiers: u32| {
            let s = start.min(source.len());
            let e = end.min(source.len());
            if e <= s {
                return;
            }
            let start_pos = idx.offset_to_position(source, s);
            let end_pos = idx.offset_to_position(source, e);
            let utf16_len = if start_pos.line == end_pos.line {
                end_pos.character.saturating_sub(start_pos.character)
            } else {
                idx.line_utf16_len(source, start_pos.line)
                    .saturating_sub(start_pos.character)
            };
            if utf16_len > 0 {
                out.push((
                    s,
                    priority,
                    start_pos.line,
                    start_pos.character,
                    utf16_len,
                    token_type,
                    modifiers,
                ));
            }
        };

        // 第一层 (priority = 0): 基于 lexer token 的词法高亮（关键字含 mut、类型、字面量、运算符）
        let (lexer_tokens, _) = karte_lexer::tokenize(source);
        for token in &lexer_tokens {
            let token_type_opt: Option<u32> = match &token.token {
                karte_lexer::Token::Identifier(ident) => match ident.as_str() {
                    "let" | "mut" | "match" | "enum" | "struct" | "true" | "false" | "if"
                    | "else" | "while" | "fn" | "effect" | "with" | "kernel" | "module"
                    | "import" | "as" | "pub" | "from" | "box" | "arc" | "free" => Some(10),
                    "f16" | "bf16" | "f32" | "f64" | "i8" | "i16" | "i32" | "i64" | "u8"
                    | "u16" | "u32" | "u64" | "usize" | "isize" | "number" | "string" | "bool"
                    | "char" | "never" | "Option" | "Result" | "Tensor" | "Tile" | "SharedMem" => {
                        Some(1)
                    }
                    _ => None,
                },
                karte_lexer::Token::KwFor
                | karte_lexer::Token::KwIn
                | karte_lexer::Token::KwReturn
                | karte_lexer::Token::KwContinue
                | karte_lexer::Token::KwBreak
                | karte_lexer::Token::KwPerform
                | karte_lexer::Token::KwResume
                | karte_lexer::Token::KwHandle
                | karte_lexer::Token::KwPub => Some(10),
                karte_lexer::Token::Number(_)
                | karte_lexer::Token::FloatLiteral(_)
                | karte_lexer::Token::CharLiteral(_) => Some(8),
                karte_lexer::Token::StringLiteral(_) => Some(9),
                karte_lexer::Token::Plus
                | karte_lexer::Token::Minus
                | karte_lexer::Token::Multiply
                | karte_lexer::Token::Divide
                | karte_lexer::Token::Percent
                | karte_lexer::Token::Equal
                | karte_lexer::Token::EqualEqual
                | karte_lexer::Token::NotEqual
                | karte_lexer::Token::Less
                | karte_lexer::Token::Greater
                | karte_lexer::Token::LessEqual
                | karte_lexer::Token::GreaterEqual
                | karte_lexer::Token::LogicalAnd
                | karte_lexer::Token::LogicalOr
                | karte_lexer::Token::LogicalNot
                | karte_lexer::Token::Ampersand
                | karte_lexer::Token::Pipe
                | karte_lexer::Token::Caret
                | karte_lexer::Token::Arrow
                | karte_lexer::Token::FatArrow
                | karte_lexer::Token::Dot
                | karte_lexer::Token::DoubleDot
                | karte_lexer::Token::DotDotEqual
                | karte_lexer::Token::DoubleColon
                | karte_lexer::Token::Tilde
                | karte_lexer::Token::PlusEqual
                | karte_lexer::Token::MinusEqual
                | karte_lexer::Token::StarEqual
                | karte_lexer::Token::SlashEqual
                | karte_lexer::Token::PercentEqual
                | karte_lexer::Token::ShiftLeftSym
                | karte_lexer::Token::ShiftRightSym
                | karte_lexer::Token::ShiftLeftEqual
                | karte_lexer::Token::ShiftRightEqual
                | karte_lexer::Token::PipeEqual
                | karte_lexer::Token::AmpersandEqual
                | karte_lexer::Token::CaretEqual
                | karte_lexer::Token::At => Some(11),
                _ => None,
            };
            if let Some(tt) = token_type_opt {
                push_span_token(&mut raw_tokens, token.span.start, token.span.end, 0, tt, 0);
            }
        }

        // 构建定义位置 -> 符号种类索引，用于精确高亮每个引用点
        let def_kind_map: HashMap<(usize, usize), KarteSymbolKind> = result
            .symbols
            .iter()
            .map(|s| ((s.span.start, s.span.end), s.kind))
            .collect();

        // 第二层 (priority = 1): 所有标识符引用点（变量、参数、函数调用、结构体/枚举/效应/操作使用）
        for (&(use_start, use_end), &def_pos) in &result.identifier_uses {
            let tt = if result.call_callee_spans.contains(&(use_start, use_end)) {
                5 // FUNCTION
            } else if let Some(&kind) = def_kind_map.get(&def_pos) {
                map_semantic_token_type(kind)
            } else {
                6 // VARIABLE
            };
            let mods = if result
                .assignment_target_spans
                .contains(&(use_start, use_end))
            {
                MOD_MODIFICATION
            } else {
                0
            };
            push_span_token(&mut raw_tokens, use_start, use_end, 1, tt, mods);
        }

        // 跨文件引用点（如导入的函数调用）
        for (&(use_start, use_end), ext) in &result.external_definitions {
            if let Some(sym_name) = &ext.symbol_name {
                if let Some(ident_span) = crate::compiler_bridge::extract_identifier_subspan(
                    source,
                    karte_diagnostics::Span::new(use_start, use_end),
                    sym_name,
                ) {
                    let tt = if result
                        .call_callee_spans
                        .contains(&(use_start, use_end))
                    {
                        5 // FUNCTION
                    } else if let Some(imported) = result
                        .imported_symbols
                        .iter()
                        .chain(result.project_symbols.values())
                        .find(|s| s.name == *sym_name)
                    {
                        map_semantic_token_type(imported.kind)
                    } else {
                        5
                    };
                    push_span_token(&mut raw_tokens, ident_span.start, ident_span.end, 1, tt, 0);
                }
            }
        }

        // 字段访问属性名高亮 (PROPERTY = 14)
        for field_span in &result.field_access_spans {
            push_span_token(
                &mut raw_tokens,
                field_span.start,
                field_span.end,
                2,
                14,
                0,
            );
        }

        // 第三层 (priority = 3): 符号声明（严格使用精确 `name_span`，附加 DECLARATION 修饰符！）
        for sym in &result.symbols {
            let Some(ns) = sym.name_span else {
                continue;
            };
            let tt = map_semantic_token_type(sym.kind);
            let mut mods = MOD_DECLARATION;
            if matches!(sym.kind, KarteSymbolKind::Parameter) {
                mods |= MOD_READONLY;
            }
            push_span_token(&mut raw_tokens, ns.start, ns.end, 3, tt, mods);
        }

        // 模式绑定变量声明（如 `(a, b)`, `x @ Some(v)`, `Point { x, .. }`）
        for (&(def_start, def_end), name) in &result.definition_names {
            if def_kind_map.contains_key(&(def_start, def_end)) {
                continue;
            }
            if let Some(ident_span) = crate::compiler_bridge::extract_identifier_subspan(
                source,
                karte_diagnostics::Span::new(def_start, def_end),
                name,
            ) {
                push_span_token(
                    &mut raw_tokens,
                    ident_span.start,
                    ident_span.end,
                    3,
                    6, // VARIABLE
                    MOD_DECLARATION,
                );
            }
        }

        // 按起始字节升序、优先级升序排序；同一位置仅保留最高优先级（最后一个）
        raw_tokens.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        let mut seen_positions: HashSet<usize> = HashSet::new();
        let mut deduped = Vec::new();
        for tok in raw_tokens.iter().rev() {
            if seen_positions.insert(tok.0) {
                deduped.push(*tok);
            }
        }
        deduped.reverse();

        // 生成严格 UTF-16 delta 编码的 SemanticToken 列表
        let mut tokens: Vec<SemanticToken> = Vec::with_capacity(deduped.len());
        let mut prev_line: u32 = 0;
        let mut prev_char: u32 = 0;
        for &(_byte, _prio, line, col, length, token_type, modifiers) in &deduped {
            let delta_line = line.saturating_sub(prev_line);
            let delta_start = if delta_line == 0 {
                col.saturating_sub(prev_char)
            } else {
                col
            };
            tokens.push(SemanticToken {
                delta_line,
                delta_start,
                length,
                token_type,
                token_modifiers_bitset: modifiers,
            });
            prev_line = line;
            prev_char = col;
        }

        Ok(Some(SemanticTokensResult::Tokens(SemanticTokens {
            result_id: None,
            data: tokens,
        })))
    }

    async fn code_action(&self, params: CodeActionParams) -> Result<Option<CodeActionResponse>> {
        let uri = &params.text_document.uri;
        let doc_analysis = self.get_or_analyze_document(uri).await;
        let source_owned;
        let (source, idx) = if let Some(a) = &doc_analysis {
            (a.source.as_str(), &a.source_index)
        } else {
            let store = self.document_store.read().await;
            let Some(doc) = store.get(uri) else {
                return Ok(None);
            };
            source_owned = doc.content.clone();
            return Ok(self.code_actions_without_analysis(uri, &source_owned, &params));
        };

        let mut actions = Vec::new();

        for diag in &params.context.diagnostics {
            // 1. 拼写建议快速修复
            if diag.message.contains("未定义的变量") && diag.message.contains("你是否想输入") {
                if let Some(end_q) = diag.message.rfind('\'') {
                    if let Some(start_q) = diag.message[..end_q].rfind('\'') {
                        let suggestion = &diag.message[start_q + 1..end_q];
                        if !suggestion.is_empty() {
                            let edit = TextEdit {
                                range: diag.range,
                                new_text: suggestion.to_string(),
                            };
                            actions.push(make_quickfix(
                                format!("替换为 '{}'", suggestion),
                                uri,
                                vec![edit],
                                Some(diag.clone()),
                                true,
                            ));
                        }
                    }
                }
            }

            // 2. 自动导入快速修复（在同项目模块或 `std.*` 中查找未定义符号并插入 `import mod::{sym}`）
            if diag.message.contains("未定义的变量") || diag.message.contains("未定义的函数") {
                if let Some(analysis) = &doc_analysis {
                    if let Some(missing_sym) =
                        extract_undefined_symbol_name(&diag.message, source, idx, diag.range)
                    {
                        let mut matching_mods: Vec<String> = analysis
                            .result
                            .project_symbols
                            .values()
                            .filter(|s| s.name == missing_sym)
                            .map(|s| s.module_name.clone())
                            .collect();
                        matching_mods.sort();
                        matching_mods.dedup();

                        let insert_pos = compute_import_insert_position(source);
                        for mod_name in matching_mods {
                            let edit = TextEdit {
                                range: Range::new(insert_pos, insert_pos),
                                new_text: format!("import {}::{{{}}}\n", mod_name, missing_sym),
                            };
                            actions.push(make_quickfix(
                                format!("导入 `{}::{}`", mod_name, missing_sym),
                                uri,
                                vec![edit],
                                Some(diag.clone()),
                                true,
                            ));
                        }
                    }
                }
            }

            // 3. 未使用变量快速修复：添加 `_` 前缀
            if diag.message.contains("未使用的变量") {
                if let Some(start) = diag.message.find('`') {
                    if let Some(end) = diag.message[start + 1..].find('`') {
                        let var_name = &diag.message[start + 1..start + 1 + end];
                        let edit = TextEdit {
                            range: diag.range,
                            new_text: format!("_{}", var_name),
                        };
                        actions.push(make_quickfix(
                            format!("重命名为 '_{}'（标记为故意未使用）", var_name),
                            uri,
                            vec![edit],
                            Some(diag.clone()),
                            true,
                        ));
                    }
                }
            }

            // 4. 非穷尽 `match` 快速修复：生成真实 `WorkspaceEdit` 插入缺失的模式分支！
            if diag.message.contains("非穷尽") || diag.message.contains("穷尽") {
                let missing_patterns = extract_backtick_items(&diag.message);
                let has_ellipsis = diag.message.contains("...");
                let diag_start_byte = idx.position_to_offset(source, diag.range.start);
                if let Some((close_brace_byte, base_indent)) =
                    find_enclosing_block_close_brace(source, diag_start_byte)
                {
                    let arm_indent = format!("{}    ", base_indent);
                    let mut arms_to_insert = Vec::new();
                    if missing_patterns.is_empty() {
                        arms_to_insert.push(format!("{}_ => (),", arm_indent));
                    } else {
                        for pat in &missing_patterns {
                            arms_to_insert.push(format!("{}{} => (),", arm_indent, pat));
                        }
                        if has_ellipsis {
                            arms_to_insert.push(format!("{}_ => (),", arm_indent));
                        }
                    }

                    // 确保前一行末尾有逗号或换行
                    let before_close = &source[..close_brace_byte];
                    let prev_non_ws = before_close.trim_end();
                    let needs_leading_comma = !prev_non_ws.is_empty()
                        && !prev_non_ws.ends_with(',')
                        && !prev_non_ws.ends_with('{');
                    let insert_text = if needs_leading_comma {
                        format!(",\n{}\n{}", arms_to_insert.join("\n"), base_indent)
                    } else {
                        format!("\n{}\n{}", arms_to_insert.join("\n"), base_indent)
                    };
                    let insert_byte = prev_non_ws.len();
                    let insert_pos = idx.offset_to_position(source, insert_byte);
                    let close_pos = idx.offset_to_position(source, close_brace_byte);

                    let title = if missing_patterns.is_empty() {
                        "添加缺失的通配符分支 `_ => ()`".to_string()
                    } else {
                        format!("补全缺失的 match 分支: {}", missing_patterns.join(", "))
                    };
                    let edit = TextEdit {
                        range: Range::new(insert_pos, close_pos),
                        new_text: insert_text,
                    };
                    actions.push(make_quickfix(title, uri, vec![edit], Some(diag.clone()), true));
                }
            }

            // 5. 结构体缺少字段快速修复：修复截断 bug，一次性补全 ALL 缺失字段到 `}` 之前！
            if diag.message.contains("缺少字段:") {
                let fields = extract_missing_struct_fields(&diag.message);
                if !fields.is_empty() {
                    let diag_start_byte = idx.position_to_offset(source, diag.range.start);
                    if let Some((close_brace_byte, _)) =
                        find_enclosing_block_close_brace(source, diag_start_byte)
                    {
                        let before_close = source[..close_brace_byte].trim_end();
                        let is_empty_literal = before_close.ends_with('{');
                        let has_trailing_comma = before_close.ends_with(',');
                        let assignments: Vec<String> =
                            fields.iter().map(|f| format!("{}: 0", f)).collect();
                        let joined = assignments.join(", ");
                        let new_text = if is_empty_literal {
                            format!(" {} ", joined)
                        } else if has_trailing_comma {
                            format!(" {} ", joined)
                        } else {
                            format!(", {} ", joined)
                        };
                        let insert_pos = idx.offset_to_position(source, before_close.len());
                        let close_pos = idx.offset_to_position(source, close_brace_byte);
                        let edit = TextEdit {
                            range: Range::new(insert_pos, close_pos),
                            new_text,
                        };
                        actions.push(make_quickfix(
                            format!("添加缺少的字段: {}", joined),
                            uri,
                            vec![edit],
                            Some(diag.clone()),
                            true,
                        ));
                    }
                }
            }
        }

        // 6. 重构/快速修复：为省略返回类型或效应行的函数插入推断签名 (`-> Ret with Eff`)
        if let Some(analysis) = &doc_analysis {
            let req_start_line = params.range.start.line;
            let req_end_line = params.range.end.line;
            for info in analysis.result.function_inferences.values() {
                let fn_range = idx.span_to_range(source, info.span);
                // 仅当光标/选区位于函数头部或函数范围内时提供该 CodeAction
                if req_end_line < fn_range.start.line || req_start_line > fn_range.end.line {
                    continue;
                }
                let mut insert_parts = Vec::new();
                if !info.has_explicit_return_type {
                    if let Some(ret) = &info.inferred_return_type {
                        if ret != "unknown" && ret != "_" {
                            insert_parts.push(format!("-> {}", ret));
                        }
                    }
                }
                if !info.has_explicit_effects {
                    if let Some(eff) = &info.inferred_effects {
                        if let Some(clause) = format_effect_row_clause(eff) {
                            insert_parts.push(clause.trim_start().to_string());
                        }
                    }
                }
                if insert_parts.is_empty() {
                    continue;
                }
                if let Some(brace_byte) = find_function_body_open_brace(source, info.span) {
                    let before_brace = source[..brace_byte].trim_end();
                    let insert_pos = idx.offset_to_position(source, before_brace.len());
                    let brace_pos = idx.offset_to_position(source, brace_byte);
                    let sig_addition = insert_parts.join(" ");
                    let edit = TextEdit {
                        range: Range::new(insert_pos, brace_pos),
                        new_text: format!(" {} ", sig_addition),
                    };
                    actions.push(CodeActionOrCommand::CodeAction(CodeAction {
                        title: format!("插入推断签名: {}", sig_addition),
                        kind: Some(CodeActionKind::REFACTOR_REWRITE),
                        diagnostics: None,
                        edit: Some(WorkspaceEdit {
                            changes: Some(vec![(uri.clone(), vec![edit])].into_iter().collect()),
                            document_changes: None,
                            change_annotations: None,
                        }),
                        is_preferred: Some(false),
                        disabled: None,
                        data: None,
                        command: None,
                    }));
                }
            }
        }

        if actions.is_empty() {
            Ok(None)
        } else {
            Ok(Some(actions))
        }
    }

    async fn folding_range(&self, params: FoldingRangeParams) -> Result<Option<Vec<FoldingRange>>> {
        let uri = &params.text_document.uri;
        let store = self.document_store.read().await;
        let Some(document) = store.get(uri) else {
            return Ok(None);
        };
        let source = &document.content;
        let idx = SourceIndex::new(source);
        let (tokens, _) = karte_lexer::tokenize(source);

        let mut ranges = Vec::new();
        let mut brace_stack: Vec<Position> = Vec::new();
        for tok in &tokens {
            match tok.token {
                karte_lexer::Token::LeftBrace => {
                    brace_stack.push(idx.offset_to_position(source, tok.span.start));
                }
                karte_lexer::Token::RightBrace => {
                    if let Some(start_pos) = brace_stack.pop() {
                        let end_pos = idx.offset_to_position(source, tok.span.start);
                        if start_pos.line < end_pos.line {
                            ranges.push(FoldingRange {
                                start_line: start_pos.line,
                                start_character: Some(start_pos.character),
                                end_line: end_pos.line,
                                end_character: Some(end_pos.character),
                                kind: Some(FoldingRangeKind::Region),
                                collapsed_text: None,
                            });
                        }
                    }
                }
                _ => {}
            }
        }

        if ranges.is_empty() {
            Ok(None)
        } else {
            Ok(Some(ranges))
        }
    }

    async fn inlay_hint(&self, params: InlayHintParams) -> Result<Option<Vec<InlayHint>>> {
        let uri = &params.text_document.uri;
        let Some(doc_analysis) = self.get_or_analyze_document(uri).await else {
            return Ok(None);
        };
        let source = &doc_analysis.source;
        let idx = &doc_analysis.source_index;
        let result = &doc_analysis.result;

        let mut hints = Vec::new();

        // 1. 未显式标注类型的 `let` / `let mut` 绑定推断类型提示
        for let_hint in &result.let_hints {
            let pos = idx.offset_to_position(source, let_hint.end_offset);
            if pos.line >= params.range.start.line && pos.line <= params.range.end.line {
                hints.push(InlayHint {
                    position: pos,
                    label: InlayHintLabel::String(format!(": {}", let_hint.type_label)),
                    kind: Some(InlayHintKind::TYPE),
                    text_edits: None,
                    tooltip: None,
                    padding_left: None,
                    padding_right: None,
                    data: None,
                });
            }
        }

        // 2. 函数调用实参的参数名提示（已自动过滤同名实参与平凡内建函数）
        for param_hint in &result.param_hints {
            let pos = idx.offset_to_position(source, param_hint.offset);
            if pos.line >= params.range.start.line && pos.line <= params.range.end.line {
                hints.push(InlayHint {
                    position: pos,
                    label: InlayHintLabel::String(format!("{}: ", param_hint.param_name)),
                    kind: Some(InlayHintKind::PARAMETER),
                    text_edits: None,
                    tooltip: None,
                    padding_left: None,
                    padding_right: Some(true),
                    data: None,
                });
            }
        }

        hints.sort_by_key(|h| (h.position.line, h.position.character));

        if hints.is_empty() {
            Ok(None)
        } else {
            Ok(Some(hints))
        }
    }

    async fn formatting(&self, params: DocumentFormattingParams) -> Result<Option<Vec<TextEdit>>> {
        let uri = &params.text_document.uri;
        let store = self.document_store.read().await;
        let Some(document) = store.get(uri) else {
            return Ok(None);
        };
        let options = format_options_from_lsp(&params.options);
        let edits = Formatter::format_document(&document.content, options);
        if edits.is_empty() {
            Ok(None)
        } else {
            Ok(Some(edits))
        }
    }

    async fn linked_editing_range(
        &self,
        params: LinkedEditingRangeParams,
    ) -> Result<Option<LinkedEditingRanges>> {
        let uri = &params.text_document_position_params.text_document.uri;
        let position = params.text_document_position_params.position;

        let store = self.document_store.read().await;
        let Some(document) = store.get(uri) else {
            return Ok(None);
        };
        let source = &document.content;
        let idx = SourceIndex::new(source);
        let offset = idx.position_to_offset(source, position);

        let (tokens, _) = karte_lexer::tokenize(source);
        let mut brace_stack: Vec<karte_diagnostics::Span> = Vec::new();
        let mut ranges = Vec::new();

        for tok in &tokens {
            match tok.token {
                karte_lexer::Token::LeftBrace => brace_stack.push(tok.span),
                karte_lexer::Token::RightBrace => {
                    if let Some(open_span) = brace_stack.pop() {
                        if (open_span.start >= offset.saturating_sub(2)
                            && open_span.start <= offset + 2)
                            || (tok.span.start >= offset.saturating_sub(2)
                                && tok.span.start <= offset + 2)
                        {
                            ranges.push(idx.span_to_range(source, open_span));
                            ranges.push(idx.span_to_range(source, tok.span));
                        }
                    }
                }
                _ => {}
            }
        }

        if ranges.is_empty() {
            Ok(None)
        } else {
            Ok(Some(LinkedEditingRanges {
                ranges,
                word_pattern: None,
            }))
        }
    }

    async fn on_type_formatting(
        &self,
        params: DocumentOnTypeFormattingParams,
    ) -> Result<Option<Vec<TextEdit>>> {
        if params.ch != "}" {
            return Ok(None);
        }

        let uri = &params.text_document_position.text_document.uri;
        let position = params.text_document_position.position;

        let store = self.document_store.read().await;
        let Some(document) = store.get(uri) else {
            return Ok(None);
        };
        let options = format_options_from_lsp(&params.options);
        let line_range = Range::new(
            Position::new(position.line, 0),
            Position::new(position.line, position.character),
        );
        let edits = Formatter::format_range(&document.content, line_range, options);
        if edits.is_empty() {
            Ok(None)
        } else {
            Ok(Some(edits))
        }
    }

    async fn prepare_type_hierarchy(
        &self,
        params: TypeHierarchyPrepareParams,
    ) -> Result<Option<Vec<TypeHierarchyItem>>> {
        let uri = &params.text_document_position_params.text_document.uri;
        let position = params.text_document_position_params.position;

        let analyses = self.document_analyses.read().await;
        let Some(analysis) = analyses.get(uri) else {
            return Ok(None);
        };

        for sym in &analysis.result.symbols {
            match sym.kind {
                KarteSymbolKind::Struct | KarteSymbolKind::Enum => {
                    let range = analysis
                        .source_index
                        .span_to_range(&analysis.source, sym.span);
                    if position.line >= range.start.line && position.line <= range.end.line {
                        let selection_range = sym
                            .name_span
                            .map(|ns| analysis.source_index.span_to_range(&analysis.source, ns))
                            .unwrap_or(range);
                        return Ok(Some(vec![TypeHierarchyItem {
                            name: sym.name.clone(),
                            kind: map_symbol_kind(sym.kind),
                            tags: None,
                            detail: sym.type_signature.clone(),
                            uri: uri.clone(),
                            range,
                            selection_range,
                            data: None,
                        }]));
                    }
                }
                _ => {}
            }
        }

        Ok(None)
    }

    async fn inline_value(&self, params: InlineValueParams) -> Result<Option<Vec<InlineValue>>> {
        let uri = &params.text_document.uri;
        let range = &params.range;

        let analyses = self.document_analyses.read().await;
        let Some(analysis) = analyses.get(uri) else {
            return Ok(None);
        };
        let source = &analysis.source;
        let idx = &analysis.source_index;
        let mut values = Vec::new();

        for sym in &analysis.result.symbols {
            let sym_range = idx.span_to_range(source, sym.span);
            if sym_range.start.line < range.start.line || sym_range.start.line > range.end.line {
                continue;
            }

            match sym.kind {
                KarteSymbolKind::Variable | KarteSymbolKind::Parameter => {
                    if let Some(type_str) = &sym.type_signature {
                        let line_end_col = idx.line_utf16_len(source, sym_range.start.line);
                        values.push(InlineValue::Text(InlineValueText {
                            range: Range {
                                start: Position::new(sym_range.start.line, line_end_col),
                                end: Position::new(sym_range.start.line, line_end_col),
                            },
                            text: format!(": {}", type_str),
                        }));
                    }
                }
                _ => {}
            }
        }

        if values.is_empty() {
            Ok(None)
        } else {
            Ok(Some(values))
        }
    }

    async fn moniker(&self, params: MonikerParams) -> Result<Option<Vec<Moniker>>> {
        let uri = &params.text_document_position_params.text_document.uri;
        let position = params.text_document_position_params.position;

        let analyses = self.document_analyses.read().await;
        let Some(analysis) = analyses.get(uri) else {
            return Ok(None);
        };
        let mut monikers = Vec::new();

        for sym in &analysis.result.symbols {
            let range = analysis
                .source_index
                .span_to_range(&analysis.source, sym.span);
            if position.line >= range.start.line && position.line <= range.end.line {
                monikers.push(Moniker {
                    scheme: "karte".to_string(),
                    identifier: sym.name.clone(),
                    unique: UniquenessLevel::Document,
                    kind: Some(MonikerKind::Export),
                });
            }
        }

        if monikers.is_empty() {
            Ok(None)
        } else {
            Ok(Some(monikers))
        }
    }

    async fn code_lens(&self, params: CodeLensParams) -> Result<Option<Vec<CodeLens>>> {
        let uri = &params.text_document.uri;
        let Some(analysis) = self.document_analyses.read().await.get(uri).cloned() else {
            return Ok(None);
        };
        let workspace = self.collect_workspace_analyses(Some(uri)).await;
        let self_canon = canonical_uri(uri);

        let source = &analysis.source;
        let idx = &analysis.source_index;
        let mut lenses = Vec::new();

        for sym in &analysis.result.symbols {
            if !matches!(
                sym.kind,
                KarteSymbolKind::Function
                    | KarteSymbolKind::Struct
                    | KarteSymbolKind::Enum
                    | KarteSymbolKind::Effect
            ) {
                continue;
            }

            let def_key = (sym.span.start, sym.span.end);
            let start_pos = idx.offset_to_position(source, sym.span.start);
            let lens_range = Range::new(start_pos, start_pos);

            // 1. 统计本文件 + 同项目跨文件引用次数（不含声明自身），生成可点击的引用计数 CodeLens
            let mut ref_locations: Vec<Location> = Vec::new();
            let mut local_ref_spans: Vec<(usize, usize)> = analysis
                .result
                .identifier_uses
                .iter()
                .filter_map(|(&use_span, &target_def)| {
                    if target_def == def_key && use_span != def_key {
                        Some(use_span)
                    } else {
                        None
                    }
                })
                .collect();
            local_ref_spans.sort_unstable();
            local_ref_spans.dedup();

            for (s, e) in local_ref_spans {
                ref_locations.push(Location {
                    uri: uri.clone(),
                    range: idx.span_to_range(source, karte_diagnostics::Span::new(s, e)),
                });
            }

            // 跨文件引用计数
            for (other_uri, other_analysis) in &workspace {
                if canonical_uri(other_uri) == self_canon {
                    continue;
                }
                for span in other_analysis.collect_external_ref_spans_for(&self_canon, &sym.name) {
                    ref_locations.push(Location {
                        uri: other_uri.clone(),
                        range: other_analysis
                            .source_index
                            .span_to_range(&other_analysis.source, span),
                    });
                }
            }

            let ref_count = ref_locations.len();
            let ref_title = if ref_count == 1 {
                "1 reference".to_string()
            } else {
                format!("{} references", ref_count)
            };

            lenses.push(CodeLens {
                range: lens_range,
                command: Some(Command {
                    title: ref_title,
                    command: "karte.showReferences".to_string(),
                    arguments: Some(vec![
                        serde_json::to_value(uri.as_str()).unwrap_or_default(),
                        serde_json::to_value(start_pos).unwrap_or_default(),
                        serde_json::to_value(&ref_locations).unwrap_or_default(),
                    ]),
                }),
                data: None,
            });

            // 2. 仅当函数省略了返回类型和/或非纯效应行标注时，展示 `inferred: ...` CodeLens
            if sym.kind == KarteSymbolKind::Function {
                if let Some(info) = analysis.result.function_inferences.get(&def_key) {
                    let mut inferred_parts: Vec<String> = Vec::new();
                    if !info.has_explicit_return_type {
                        if let Some(ret) = &info.inferred_return_type {
                            if ret != "unknown" && ret != "_" {
                                inferred_parts.push(format!("-> {}", ret));
                            }
                        }
                    }
                    if !info.has_explicit_effects {
                        if let Some(eff) = &info.inferred_effects {
                            if let Some(clause) = format_effect_row_clause(eff) {
                                inferred_parts.push(clause.trim_start().to_string());
                            }
                        }
                    }
                    if !inferred_parts.is_empty() {
                        lenses.push(CodeLens {
                            range: lens_range,
                            command: Some(Command {
                                title: format!("inferred: {}", inferred_parts.join(" ")),
                                command: String::new(),
                                arguments: None,
                            }),
                            data: None,
                        });
                    }
                }
            }
        }

        if lenses.is_empty() {
            Ok(None)
        } else {
            Ok(Some(lenses))
        }
    }

    async fn code_lens_resolve(&self, params: CodeLens) -> Result<CodeLens> {
        Ok(params)
    }

    async fn document_link(
        &self,
        params: DocumentLinkParams,
    ) -> Result<Option<Vec<DocumentLink>>> {
        let uri = &params.text_document.uri;
        let source = {
            let store = self.document_store.read().await;
            match store.get(uri) {
                Some(doc) => doc.content.clone(),
                None => return Ok(None),
            }
        };
        let idx = SourceIndex::new(&source);
        let mut links = Vec::new();

        for line_num in 0..idx.line_count() {
            let line_u32 = line_num as u32;
            let (line_start, _) = idx.line_byte_bounds(&source, line_u32);
            let line = idx.line_text(&source, line_u32);
            let trimmed = line.trim();
            if !trimmed.starts_with("import") {
                continue;
            }
            if let Some(path_start) = line.find('"') {
                if let Some(path_end) = line[path_start + 1..].find('"') {
                    let module_path = &line[path_start + 1..path_start + 1 + path_end];
                    let link_span = karte_diagnostics::Span::new(
                        line_start + path_start + 1,
                        line_start + path_start + 1 + path_end,
                    );
                    let link_range = idx.span_to_range(&source, link_span);
                    let file_path = if module_path.contains('.') {
                        module_path.replace('.', "/") + ".karte"
                    } else {
                        module_path.to_string() + ".karte"
                    };

                    if let Ok(target) = uri.join(&file_path) {
                        links.push(DocumentLink {
                            range: link_range,
                            target: Some(target),
                            tooltip: Some(format!("跳转到 {}", module_path)),
                            data: None,
                        });
                    }
                }
            } else if let Some(after_kw) = line.find("import").map(|i| i + "import".len()) {
                let rest = &line[after_kw..];
                let ws_len = rest.len() - rest.trim_start().len();
                let mod_start = after_kw + ws_len;
                let mod_rest = &line[mod_start..];
                let mod_len = mod_rest
                    .find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '.'))
                    .unwrap_or(mod_rest.len());
                if mod_len > 0 {
                    let module_path = &mod_rest[..mod_len];
                    let link_span = karte_diagnostics::Span::new(
                        line_start + mod_start,
                        line_start + mod_start + mod_len,
                    );
                    let link_range = idx.span_to_range(&source, link_span);
                    let file_path = module_path.replace('.', "/") + ".karte";
                    if let Ok(target) = uri.join(&file_path) {
                        links.push(DocumentLink {
                            range: link_range,
                            target: Some(target),
                            tooltip: Some(format!("跳转到 {}", module_path)),
                            data: None,
                        });
                    }
                }
            }
        }

        if links.is_empty() {
            Ok(None)
        } else {
            Ok(Some(links))
        }
    }

    async fn document_link_resolve(&self, params: DocumentLink) -> Result<DocumentLink> {
        Ok(params)
    }

    async fn range_formatting(
        &self,
        params: DocumentRangeFormattingParams,
    ) -> Result<Option<Vec<TextEdit>>> {
        let uri = &params.text_document.uri;
        let store = self.document_store.read().await;
        let Some(document) = store.get(uri) else {
            return Ok(None);
        };
        let options = format_options_from_lsp(&params.options);
        let edits = Formatter::format_range(&document.content, params.range, options);
        if edits.is_empty() {
            Ok(None)
        } else {
            Ok(Some(edits))
        }
    }
}

impl Backend {
    fn code_actions_without_analysis(
        &self,
        uri: &Url,
        source: &str,
        params: &CodeActionParams,
    ) -> Option<CodeActionResponse> {
        let idx = SourceIndex::new(source);
        let mut actions = Vec::new();
        for diag in &params.context.diagnostics {
            if diag.message.contains("缺少字段:") {
                let fields = extract_missing_struct_fields(&diag.message);
                if !fields.is_empty() {
                    let diag_start_byte = idx.position_to_offset(source, diag.range.start);
                    if let Some((close_brace_byte, _)) =
                        find_enclosing_block_close_brace(source, diag_start_byte)
                    {
                        let before_close = source[..close_brace_byte].trim_end();
                        let joined: String = fields
                            .iter()
                            .map(|f| format!("{}: 0", f))
                            .collect::<Vec<_>>()
                            .join(", ");
                        let new_text = if before_close.ends_with('{') || before_close.ends_with(',')
                        {
                            format!(" {} ", joined)
                        } else {
                            format!(", {} ", joined)
                        };
                        let edit = TextEdit {
                            range: Range::new(
                                idx.offset_to_position(source, before_close.len()),
                                idx.offset_to_position(source, close_brace_byte),
                            ),
                            new_text,
                        };
                        actions.push(make_quickfix(
                            format!("添加缺少的字段: {}", joined),
                            uri,
                            vec![edit],
                            Some(diag.clone()),
                            true,
                        ));
                    }
                }
            }
        }
        if actions.is_empty() {
            None
        } else {
            Some(actions)
        }
    }
}

fn format_options_from_lsp(opts: &FormattingOptions) -> FormatOptions {
    if opts.tab_size == 0 {
        FormatOptions::default()
    } else {
        FormatOptions {
            indent_size: opts.tab_size as usize,
            insert_spaces: opts.insert_spaces,
        }
    }
}

fn make_quickfix(
    title: String,
    uri: &Url,
    edits: Vec<TextEdit>,
    diag: Option<Diagnostic>,
    is_preferred: bool,
) -> CodeActionOrCommand {
    CodeActionOrCommand::CodeAction(CodeAction {
        title,
        kind: Some(CodeActionKind::QUICKFIX),
        diagnostics: diag.map(|d| vec![d]),
        edit: Some(WorkspaceEdit {
            changes: Some(vec![(uri.clone(), edits)].into_iter().collect()),
            document_changes: None,
            change_annotations: None,
        }),
        is_preferred: Some(is_preferred),
        disabled: None,
        data: None,
        command: None,
    })
}

/// 从诊断消息中提取所有反引号括起的条目（如 `非穷尽 match: 缺少模式 \`Color::Green\`, \`Color::Blue\``）
fn extract_backtick_items(message: &str) -> Vec<String> {
    let mut items = Vec::new();
    let mut rest = message;
    while let Some(open) = rest.find('`') {
        let after_open = &rest[open + 1..];
        let Some(close) = after_open.find('`') else {
            break;
        };
        let item = after_open[..close].trim();
        if !item.is_empty() {
            items.push(item.to_string());
        }
        rest = &after_open[close + 1..];
    }
    items
}

/// 从 `结构体 \`Point\` 缺少字段: y, z（期望 3 个字段, 实际 1 个）` 中提取全部缺失字段名（修复旧空格截断 bug）
fn extract_missing_struct_fields(message: &str) -> Vec<String> {
    let Some(start) = message.find("缺少字段:") else {
        return Vec::new();
    };
    let after = &message[start + "缺少字段:".len()..];
    let fields_segment = after
        .split(['（', '(', '\n', '💡'])
        .next()
        .unwrap_or("")
        .trim();
    // 排除纯数字描述（如 `期望 2 个字段`）
    if fields_segment.starts_with("期望") {
        return Vec::new();
    }
    fields_segment
        .split(',')
        .map(|f| f.trim().trim_matches('`'))
        .filter(|f| !f.is_empty() && is_valid_identifier(f))
        .map(|f| f.to_string())
        .collect()
}

/// 从未定义符号诊断或源码范围提取缺失的符号名（供 auto-import quick-fix 使用）
fn extract_undefined_symbol_name(
    message: &str,
    source: &str,
    idx: &SourceIndex,
    range: Range,
) -> Option<String> {
    for prefix in ["未定义的变量:", "未定义的函数:"] {
        if let Some(pos) = message.find(prefix) {
            let after = message[pos + prefix.len()..].trim_start();
            let ident: String = after
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect();
            if !ident.is_empty() && is_valid_identifier(&ident) {
                return Some(ident);
            }
        }
    }
    let start = idx.position_to_offset(source, range.start);
    let end = idx.position_to_offset(source, range.end);
    let slice = source.get(start..end)?.trim();
    if is_valid_identifier(slice) {
        Some(slice.to_string())
    } else {
        None
    }
}

/// 计算 `import` 语句在文件顶部的最佳插入位置（位于 `module` 与现有 `import` 语句之后）
fn compute_import_insert_position(source: &str) -> Position {
    let mut insert_line: u32 = 0;
    for (i, line) in source.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.starts_with("module ") || trimmed.starts_with("import ") {
            insert_line = (i as u32) + 1;
        } else if !trimmed.is_empty() && !trimmed.starts_with("//") {
            break;
        }
    }
    Position::new(insert_line, 0)
}

/// 使用词法 token 流从 `start_byte` 向前查找当前 `match` 或结构体字面量对应的闭合 `}` 字节偏移及其行缩进
fn find_enclosing_block_close_brace(source: &str, start_byte: usize) -> Option<(usize, String)> {
    let (tokens, _) = karte_lexer::tokenize(source);
    let mut depth: i32 = 0;
    let mut opened = false;
    for tok in &tokens {
        if tok.span.start < start_byte {
            continue;
        }
        match tok.token {
            karte_lexer::Token::LeftBrace => {
                depth += 1;
                opened = true;
            }
            karte_lexer::Token::RightBrace => {
                if opened {
                    depth -= 1;
                    if depth == 0 {
                        let close_byte = tok.span.start;
                        let line_start = source[..close_byte]
                            .rfind('\n')
                            .map(|p| p + 1)
                            .unwrap_or(0);
                        let indent: String = source[line_start..close_byte]
                            .chars()
                            .take_while(|c| *c == ' ' || *c == '\t')
                            .collect();
                        return Some((close_byte, indent));
                    }
                }
            }
            _ => {}
        }
    }
    None
}

/// 使用词法 token 流定位函数声明体 `{` 的起始字节偏移（位于参数列表 `)` 之后）
fn find_function_body_open_brace(source: &str, fn_span: karte_diagnostics::Span) -> Option<usize> {
    let (tokens, _) = karte_lexer::tokenize(source);
    let mut paren_depth: i32 = 0;
    let mut seen_params = false;
    for tok in &tokens {
        if tok.span.start < fn_span.start || tok.span.start >= fn_span.end {
            continue;
        }
        match tok.token {
            karte_lexer::Token::LeftParen => paren_depth += 1,
            karte_lexer::Token::RightParen => {
                paren_depth -= 1;
                if paren_depth == 0 {
                    seen_params = true;
                }
            }
            karte_lexer::Token::LeftBrace if seen_params && paren_depth == 0 => {
                return Some(tok.span.start);
            }
            _ => {}
        }
    }
    None
}
