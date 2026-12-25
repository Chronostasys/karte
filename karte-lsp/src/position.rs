//! UTF-8 字节偏移与 LSP UTF-16 行列位置 (`Position` / `Range`) 双向转换索引
//!
//! 严格遵循 LSP 3.17 规范：所有 `Position.character` 与语义高亮长度均以 **UTF-16 code units** 计，
//! 正确处理纯 ASCII（O(1) 快速路径）、中文/多字节 UTF-8（1 个 UTF-16 码元）与代理对（Emoji / U+10000+，2 个 UTF-16 码元）。

use karte_diagnostics::Span;
use tower_lsp::lsp_types::{Position, Range};

/// 预计算行首字节偏移表的源码位置索引（查询复杂度 O(log L)）
#[derive(Debug, Clone)]
pub struct SourceIndex {
    /// 每一行的起始字节偏移（`line_starts[0] == 0`）
    line_starts: Vec<usize>,
    /// 对应行是否为纯 ASCII（纯 ASCII 行字节偏移与 UTF-16 列号 1:1 等价，O(1) 换算）
    line_is_ascii: Vec<bool>,
    /// 源码总字节长度
    total_len: usize,
}

impl Default for SourceIndex {
    fn default() -> Self {
        Self::new("")
    }
}

impl SourceIndex {
    /// 为给定源码构建行索引
    pub fn new(source: &str) -> Self {
        let mut line_starts = vec![0usize];
        let mut line_is_ascii = Vec::new();
        let mut current_ascii = true;

        for (i, b) in source.bytes().enumerate() {
            if b == b'\n' {
                line_is_ascii.push(current_ascii);
                line_starts.push(i + 1);
                current_ascii = true;
            } else if b >= 0x80 {
                current_ascii = false;
            }
        }
        line_is_ascii.push(current_ascii);

        Self {
            line_starts,
            line_is_ascii,
            total_len: source.len(),
        }
    }

    /// 源码总行数（至少为 1）
    pub fn line_count(&self) -> usize {
        self.line_starts.len()
    }

    /// 获取指定行的 `[start_byte, end_byte)`（不含行尾 `\n` 与 `\r\n`）
    pub fn line_byte_bounds(&self, source: &str, line: u32) -> (usize, usize) {
        let line_idx = (line as usize).min(self.line_starts.len().saturating_sub(1));
        let start = self.line_starts[line_idx];
        let raw_end = if line_idx + 1 < self.line_starts.len() {
            self.line_starts[line_idx + 1].saturating_sub(1)
        } else {
            source.len()
        };
        let end = if raw_end > start && source.as_bytes().get(raw_end - 1) == Some(&b'\r') {
            raw_end - 1
        } else {
            raw_end
        };
        (start, end)
    }

    /// 获取指定行的文本切片（不含 `\r`/`\n`）
    pub fn line_text<'a>(&self, source: &'a str, line: u32) -> &'a str {
        let (start, end) = self.line_byte_bounds(source, line);
        &source[start..end]
    }

    /// 计算指定行的 UTF-16 码元长度（不含 `\r`/`\n`）
    pub fn line_utf16_len(&self, source: &str, line: u32) -> u32 {
        let line_idx = (line as usize).min(self.line_starts.len().saturating_sub(1));
        let (start, end) = self.line_byte_bounds(source, line);
        if self.line_is_ascii[line_idx] {
            (end - start) as u32
        } else {
            source[start..end]
                .chars()
                .map(|c| c.len_utf16() as u32)
                .sum()
        }
    }

    /// 返回覆盖整行内容（不含换行符）的 LSP `Range`
    pub fn line_range(&self, source: &str, line: u32) -> Range {
        Range::new(
            Position::new(line, 0),
            Position::new(line, self.line_utf16_len(source, line)),
        )
    }

    /// 将 UTF-8 字节偏移转换为 LSP UTF-16 `Position`
    pub fn offset_to_position(&self, source: &str, offset: usize) -> Position {
        let clamped = snap_to_char_boundary(source, offset.min(self.total_len).min(source.len()));
        // 二分查找最后一个 `line_start <= clamped`
        let line_idx = self
            .line_starts
            .partition_point(|&start| start <= clamped)
            .saturating_sub(1);
        let line_start = self.line_starts[line_idx];
        let character = if self.line_is_ascii[line_idx] {
            (clamped - line_start) as u32
        } else {
            source[line_start..clamped]
                .chars()
                .map(|ch| ch.len_utf16() as u32)
                .sum()
        };
        Position::new(line_idx as u32, character)
    }

    /// 将 LSP UTF-16 `Position` 转换为 UTF-8 字节偏移
    pub fn position_to_offset(&self, source: &str, position: Position) -> usize {
        if self.line_starts.is_empty() {
            return 0;
        }
        let line_idx = (position.line as usize).min(self.line_starts.len() - 1);
        let (line_start, line_end) = self.line_byte_bounds(source, line_idx as u32);
        let target_utf16 = position.character;

        if self.line_is_ascii[line_idx] {
            return (line_start + target_utf16 as usize).min(line_end);
        }

        let mut utf16_col: u32 = 0;
        for (rel_byte, ch) in source[line_start..line_end].char_indices() {
            if utf16_col >= target_utf16 {
                return line_start + rel_byte;
            }
            utf16_col += ch.len_utf16() as u32;
        }
        line_end
    }

    /// 将字节 `Span` 转换为 LSP UTF-16 `Range`
    pub fn span_to_range(&self, source: &str, span: Span) -> Range {
        Range::new(
            self.offset_to_position(source, span.start),
            self.offset_to_position(source, span.end),
        )
    }

    /// 计算同一行上 `[start_byte, end_byte)` 的 UTF-16 码元长度（用于语义高亮 token length）
    pub fn utf16_len_of_slice(&self, source: &str, start_byte: usize, end_byte: usize) -> u32 {
        let start = snap_to_char_boundary(source, start_byte.min(source.len()));
        let end = snap_to_char_boundary(source, end_byte.min(source.len()));
        if end <= start {
            return 0;
        }
        source[start..end]
            .chars()
            .map(|ch| ch.len_utf16() as u32)
            .sum()
    }
}

/// 若字节偏移落在多字节 UTF-8 字符内部，安全向下对齐到字符边界
fn snap_to_char_boundary(source: &str, mut offset: usize) -> usize {
    if offset >= source.len() {
        return source.len();
    }
    while offset > 0 && !source.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_utf16_ascii_chinese_and_surrogate_pairs() {
        // 行 0: 纯 ASCII
        // 行 1: 中文注释 + 标识符（每个汉字 3 UTF-8 bytes = 1 UTF-16 unit）
        // 行 2: Emoji 😀（4 UTF-8 bytes = 2 UTF-16 units）+ 标识符
        let src = "fn main() {\n// 中文注释\nlet s = \"😀hi\";\n}";
        let idx = SourceIndex::new(src);

        // 行 1: "// 中文注释" -> 7 chars = 7 UTF-16 units, 15 UTF-8 bytes
        assert_eq!(idx.line_utf16_len(src, 1), 7);

        // 行 2: `let s = "😀hi";`
        // `let s = "` = 9 UTF-16 units (9 bytes)
        // `😀` = 2 UTF-16 units (4 bytes)
        // `hi";` = 4 UTF-16 units (4 bytes) -> total 15 UTF-16 units
        assert_eq!(idx.line_utf16_len(src, 2), 15);

        let hi_byte = src.find("hi").unwrap();
        let hi_pos = idx.offset_to_position(src, hi_byte);
        assert_eq!(hi_pos, Position::new(2, 11)); // 9 + 2 (surrogate pair)
        assert_eq!(idx.position_to_offset(src, hi_pos), hi_byte);
    }
}
