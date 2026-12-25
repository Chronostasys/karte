// Karte Language Server Protocol 实现
//
// 该模块提供 Karte 语言的 LSP 服务器实现，支持：
// - 语法诊断
// - 类型检查
// - 代码补全
// - 跳转定义
// - 悬停信息

pub mod backend;
pub mod call_graph;
pub mod compiler_bridge;
pub mod document_store;
pub mod formatter;
pub mod position;

pub use backend::Backend;
pub use call_graph::CallGraph;
pub use compiler_bridge::{CompilerBridge, DocumentAnalysis};
pub use document_store::DocumentStore;
pub use formatter::{FormatOptions, Formatter};
pub use position::SourceIndex;
