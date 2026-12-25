//! 基于 `karte-lexer` 词法流的代码格式化器
//!
//! 相比逐字符数 `{`/`}` 的朴素实现，本格式化器严格依据词法 token 流计算缩进与空白：
//! - 字符串字面量（如 `"hello { world"`）、字符字面量、单行注释 `// {` 与块注释 `/* { */` 内的花括号/圆括号**绝不**干扰缩进；
//! - 原样保留注释行与行尾注释；
//! - 使用 `SourceIndex` 生成严格符合 LSP UTF-16 规范的 `TextEdit`；
//! - 遇到词法错误时安全回退为仅对齐缩进，绝不破坏用户正在输入的代码。

use crate::position::SourceIndex;
use karte_lexer::{Token, TokenWithSpan};
use tower_lsp::lsp_types::{Position, Range, TextEdit};

/// 格式化选项
#[derive(Debug, Clone, Copy)]
pub struct FormatOptions {
    pub indent_size: usize,
    pub insert_spaces: bool,
}

impl Default for FormatOptions {
    fn default() -> Self {
        Self {
            indent_size: 4,
            insert_spaces: true,
        }
    }
}

impl FormatOptions {
    fn indent_unit(&self) -> String {
        if self.insert_spaces {
            " ".repeat(self.indent_size)
        } else {
            "\t".to_string()
        }
    }
}

/// 基于 `karte-lexer` 的源码格式化器
pub struct Formatter;

impl Formatter {
    /// 格式化整个文档，返回最小化 `TextEdit` 列表
    pub fn format_document(source: &str, options: FormatOptions) -> Vec<TextEdit> {
        let index = SourceIndex::new(source);
        let last_line = index.line_count().saturating_sub(1) as u32;
        Self::format_lines(source, &index, 0, last_line, options, true)
    }

    /// 仅格式化选定行范围内的代码，精确基于前文词法 token 计算起始缩进层级
    pub fn format_range(source: &str, range: Range, options: FormatOptions) -> Vec<TextEdit> {
        let index = SourceIndex::new(source);
        let max_line = index.line_count().saturating_sub(1) as u32;
        let start_line = range.start.line.min(max_line);
        let end_line = range.end.line.min(max_line);
        if start_line > end_line {
            return Vec::new();
        }
        Self::format_lines(source, &index, start_line, end_line, options, false)
    }

    fn format_lines(
        source: &str,
        index: &SourceIndex,
        start_line: u32,
        end_line: u32,
        options: FormatOptions,
        collapse_blank_lines: bool,
    ) -> Vec<TextEdit> {
        let (tokens, lex_diags) = karte_lexer::tokenize(source);
        let has_lex_errors = lex_diags.has_errors();
        let line_count = index.line_count();

        // 按起始行将真实词法 token 分组（注释自动被 lexer 跳过，字符串/字符整体作为单 token）
        let mut tokens_by_line: Vec<Vec<&TokenWithSpan>> = vec![Vec::new(); line_count];
        for tok in &tokens {
            let line = index.offset_to_position(source, tok.span.start).line as usize;
            if line < line_count {
                tokens_by_line[line].push(tok);
            }
        }

        let indent_unit = options.indent_unit();
        let mut indent_level: usize = 0;
        let mut edits = Vec::new();
        let mut prev_was_blank = false;

        for line_idx in 0..line_count {
            let line_u32 = line_idx as u32;
            let raw_line = index.line_text(source, line_u32);
            let trimmed = raw_line.trim();
            let line_tokens = &tokens_by_line[line_idx];

            // 空白行处理
            if trimmed.is_empty() {
                if line_u32 >= start_line && line_u32 <= end_line {
                    if collapse_blank_lines && prev_was_blank && line_idx + 1 < line_count {
                        edits.push(TextEdit {
                            range: Range::new(
                                Position::new(line_u32, 0),
                                Position::new(line_u32 + 1, 0),
                            ),
                            new_text: String::new(),
                        });
                    } else if !raw_line.is_empty() {
                        // 去除空白行上的尾随空格
                        edits.push(TextEdit {
                            range: index.line_range(source, line_u32),
                            new_text: String::new(),
                        });
                    }
                }
                prev_was_blank = true;
                continue;
            }
            prev_was_blank = false;

            // 计算该行前导闭合括号数量（仅来自真实词法 token，忽略字符串/注释）
            let leading_closes = line_tokens
                .iter()
                .take_while(|t| is_close_delim(&t.token))
                .count();
            let effective_indent = indent_level.saturating_sub(leading_closes);

            if line_u32 >= start_line && line_u32 <= end_line {
                let formatted_body = if line_tokens.is_empty() || has_lex_errors {
                    // 纯注释行或存在词法错误：仅对齐缩进，绝不改写注释或残缺代码
                    trimmed.to_string()
                } else {
                    format_line_tokens(source, index, line_u32, line_tokens)
                };

                let formatted_line =
                    format!("{}{}", indent_unit.repeat(effective_indent), formatted_body);
                if formatted_line != raw_line {
                    edits.push(TextEdit {
                        range: index.line_range(source, line_u32),
                        new_text: formatted_line,
                    });
                }
            }

            // 依据该行所有真实词法 token 更新下一行的缩进层级
            let mut next_indent = effective_indent;
            for tok in line_tokens.iter().skip(leading_closes) {
                if is_open_delim(&tok.token) {
                    next_indent += 1;
                } else if is_close_delim(&tok.token) {
                    next_indent = next_indent.saturating_sub(1);
                }
            }
            indent_level = next_indent;
        }

        edits
    }
}

fn is_open_delim(tok: &Token) -> bool {
    matches!(
        tok,
        Token::LeftBrace | Token::LeftParen | Token::LeftBracket
    )
}

fn is_close_delim(tok: &Token) -> bool {
    matches!(
        tok,
        Token::RightBrace | Token::RightParen | Token::RightBracket
    )
}

/// 对单行非空代码按真实 token 边界规范化空格，同时完整保留所有字面量文本与行尾注释
fn format_line_tokens(
    source: &str,
    index: &SourceIndex,
    line: u32,
    line_tokens: &[&TokenWithSpan],
) -> String {
    let (line_start, line_end) = index.line_byte_bounds(source, line);
    let mut out = String::new();

    // 若行首在首个代码 token 前有块注释（如 `/* note */ let x = 1;`），保留该前导片段
    let first_start = line_tokens[0].span.start.clamp(line_start, line_end);
    if first_start > line_start {
        let prefix = source[line_start..first_start].trim();
        if !prefix.is_empty() {
            out.push_str(prefix);
            out.push(' ');
        }
    }

    for (idx, tok) in line_tokens.iter().enumerate() {
        let tok_start = tok.span.start.clamp(line_start, line_end);
        let tok_end = tok.span.end.clamp(tok_start, line_end);
        let slice = &source[tok_start..tok_end];

        if idx > 0 {
            let prev = line_tokens[idx - 1];
            let prev_end = prev.span.end.clamp(line_start, line_end);
            let gap = &source[prev_end..tok_start];

            // 若两 token 之间夹着内联块注释，原样保留
            if gap.contains("/*") {
                out.push(' ');
                out.push_str(gap.trim());
                out.push(' ');
            } else {
                let prev_prev = if idx >= 2 {
                    Some(&line_tokens[idx - 2].token)
                } else {
                    None
                };
                if needs_space_between(&prev.token, &tok.token, prev_prev, !gap.is_empty()) {
                    out.push(' ');
                }
            }
        }
        out.push_str(slice);
    }

    // 原样保留行尾注释（如 `let x = 1; // 注释`）
    let last_end = line_tokens
        .last()
        .map(|t| t.span.end.clamp(line_start, line_end))
        .unwrap_or(line_end);
    if last_end < line_end {
        let trailing = source[last_end..line_end].trim();
        if !trailing.is_empty() {
            out.push(' ');
            out.push_str(trailing);
        }
    }

    out
}

/// 判断相邻两个词法 token 之间是否应插入单个空格
fn needs_space_between(
    prev: &Token,
    curr: &Token,
    prev_prev: Option<&Token>,
    had_original_space: bool,
) -> bool {
    // 1. 绝不在这些符号前后加空格：`::`, `.`, `..`, `..=`, `;` 前, `,` 前, `:` 前, `)`/`]` 前
    if matches!(
        prev,
        Token::DoubleColon
            | Token::Dot
            | Token::DoubleDot
            | Token::DotDotEqual
            | Token::LeftParen
            | Token::LeftBracket
            | Token::LogicalNot
            | Token::Tilde
    ) {
        return false;
    }
    if matches!(
        curr,
        Token::DoubleColon
            | Token::Dot
            | Token::DoubleDot
            | Token::DotDotEqual
            | Token::Comma
            | Token::Semicolon
            | Token::Colon
            | Token::RightParen
            | Token::RightBracket
    ) {
        return false;
    }
    if matches!(prev, Token::Pipe) || matches!(curr, Token::Pipe) {
        return had_original_space;
    }

    // 2. 逗号与冒号后总是加空格
    if matches!(prev, Token::Comma | Token::Colon) {
        return true;
    }

    // 3. 箭头 `->` 与 `=>` 两侧总是加空格
    if matches!(prev, Token::Arrow | Token::FatArrow)
        || matches!(curr, Token::Arrow | Token::FatArrow)
    {
        return true;
    }

    // 4. `{` 前通常加空格（除非紧跟 `(`/`[`），非空 `{ ... }` 内侧加空格
    if matches!(curr, Token::LeftBrace) {
        return !matches!(prev, Token::LeftParen | Token::LeftBracket);
    }
    if matches!(prev, Token::LeftBrace) {
        return !matches!(curr, Token::RightBrace);
    }
    if matches!(curr, Token::RightBrace) {
        return !matches!(prev, Token::LeftBrace);
    }

    // 5. 函数调用 `foo(` 与数组下标 `arr[` 不加空格，但关键字后 `if (` / `handle (` 保留空格
    if matches!(curr, Token::LeftParen | Token::LeftBracket) {
        return is_space_before_paren_keyword(prev);
    }

    // 6. 泛型参数 `<T>` vs 小于/大于运算符 `a < b`：若原代码紧邻且像泛型（如 `Option<T>` / `fn id<T>`），保留紧凑
    if matches!(curr, Token::Less) && !had_original_space && is_ident_like(prev) {
        return false;
    }
    if matches!(prev, Token::Less) && !had_original_space && is_ident_like(curr) {
        return false;
    }
    if matches!(curr, Token::Greater) && !had_original_space {
        return false;
    }
    if matches!(prev, Token::Greater)
        && !had_original_space
        && matches!(curr, Token::LeftParen | Token::Comma | Token::Greater)
    {
        return false;
    }

    // 7. 一元运算符 `-x`, `&x`, `*p`：当运算符位于表达式起始位置（前一个 token 为运算符/左括号/关键字/None）时不加空格
    if matches!(prev, Token::Minus | Token::Plus | Token::Ampersand | Token::Multiply) {
        let is_unary = match prev_prev {
            None => true,
            Some(pp) => matches!(
                pp,
                Token::Equal
                    | Token::EqualEqual
                    | Token::NotEqual
                    | Token::Less
                    | Token::Greater
                    | Token::LessEqual
                    | Token::GreaterEqual
                    | Token::Plus
                    | Token::Minus
                    | Token::Multiply
                    | Token::Divide
                    | Token::Percent
                    | Token::LogicalAnd
                    | Token::LogicalOr
                    | Token::LogicalNot
                    | Token::LeftParen
                    | Token::LeftBracket
                    | Token::LeftBrace
                    | Token::Comma
                    | Token::Colon
                    | Token::Semicolon
                    | Token::Arrow
                    | Token::FatArrow
                    | Token::KwReturn
            ),
        };
        if is_unary && !had_original_space {
            return false;
        }
    }

    // 8. 其余二元运算符、赋值运算符两侧均加空格
    if is_spaced_operator(prev) || is_spaced_operator(curr) {
        return true;
    }

    // 9. 其余标识符/字面量/关键字相邻均以单空格分隔
    true
}

fn is_ident_like(tok: &Token) -> bool {
    matches!(tok, Token::Identifier(_))
}

fn is_space_before_paren_keyword(tok: &Token) -> bool {
    match tok {
        Token::KwReturn | Token::KwHandle | Token::KwFor | Token::KwIn => true,
        Token::Identifier(s) => matches!(s.as_str(), "if" | "while" | "match" | "else"),
        _ => false,
    }
}

fn is_spaced_operator(tok: &Token) -> bool {
    matches!(
        tok,
        Token::Plus
            | Token::Minus
            | Token::Multiply
            | Token::Divide
            | Token::Percent
            | Token::Equal
            | Token::EqualEqual
            | Token::NotEqual
            | Token::Less
            | Token::Greater
            | Token::LessEqual
            | Token::GreaterEqual
            | Token::LogicalAnd
            | Token::LogicalOr
            | Token::PlusEqual
            | Token::MinusEqual
            | Token::StarEqual
            | Token::SlashEqual
            | Token::PercentEqual
            | Token::ShiftLeftSym
            | Token::ShiftRightSym
            | Token::ShiftLeftEqual
            | Token::ShiftRightEqual
            | Token::PipeEqual
            | Token::AmpersandEqual
            | Token::CaretEqual
            | Token::Caret
            | Token::At
    )
}
