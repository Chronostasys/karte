//! 模式匹配解析
//!
//! 本模块包含解析Karte模式匹配语法的功能，支持以下模式：
//! - 通配符模式（`_`）
//! - 整数 / 字符 / 范围模式（`42`、`-5`、`'a'`、`1..=5`、`0..10`、`'a'..='z'`）
//! - 浮点 / 字符串 / 布尔字面量模式（`3.14`、`-0.5`、`"ok"`、`true`、`false`）
//! - 元组与单元模式（`(a, b)`、`(0, Some(x))`、`()`）
//! - 变量与 `@` 绑定模式（`x`、`x @ Some(v)`、`n @ 1..=10`）
//! - 构造器与限定构造器模式（`Some(x)`、`Option::Some(x)`）
//! - 结构体解构与 `..` 省略剩余字段模式（`Point { x, y }`、`Point { x, .. }`）

use crate::types::ParseError;
use crate::Parser;
use karte_diagnostics::Span;
use karte_lexer::Token;

impl<'a> Parser<'a> {
    /// 解析整数/字符边界字面量（用于 `Pattern::Number` 与 `Pattern::Range`）
    fn parse_pattern_int_bound(&mut self) -> Result<(i64, Span), ParseError> {
        if let Some(token) = self.peek() {
            match &token.token {
                Token::Number(value) => {
                    let value = *value;
                    let span = token.span;
                    self.advance();
                    Ok((value, span))
                }
                Token::CharLiteral(value) => {
                    let value = *value;
                    let span = token.span;
                    self.advance();
                    Ok((value, span))
                }
                Token::Minus => {
                    let minus_span = token.span;
                    self.advance();
                    if let Some(next_token) = self.peek() {
                        if let Token::Number(value) = &next_token.token {
                            let value = *value;
                            let end_span = next_token.span;
                            self.advance();
                            let neg_value = if value == i64::MIN { value } else { -value };
                            Ok((neg_value, Span::new(minus_span.start, end_span.end)))
                        } else {
                            Err(ParseError::UnexpectedToken {
                                expected: "number after '-'".to_string(),
                                found: next_token.token.clone(),
                                span: next_token.span,
                            })
                        }
                    } else {
                        Err(ParseError::UnexpectedEof {
                            expected: "number after '-'".to_string(),
                        })
                    }
                }
                _ => Err(ParseError::UnexpectedToken {
                    expected: "integer or char bound".to_string(),
                    found: token.token.clone(),
                    span: token.span,
                }),
            }
        } else {
            Err(ParseError::UnexpectedEof {
                expected: "integer or char bound".to_string(),
            })
        }
    }

    /// 尝试将刚解析出的整数/字符字面量升级为范围模式 `start..=end` / `start..end`
    fn finish_int_or_range_pattern(
        &mut self,
        start_val: i64,
        start_span: Span,
    ) -> Result<karte_hir::Pattern, ParseError> {
        if let Some(next) = self.peek() {
            if matches!(next.token, Token::DotDotEqual | Token::DoubleDot) {
                let inclusive = matches!(next.token, Token::DotDotEqual);
                self.advance(); // consume '..=' or '..'
                let (end_val, end_span) = self.parse_pattern_int_bound()?;
                return Ok(karte_hir::Pattern::Range {
                    start: start_val,
                    end: end_val,
                    inclusive,
                    span: Span::new(start_span.start, end_span.end),
                });
            }
        }
        Ok(karte_hir::Pattern::Number {
            value: start_val,
            span: start_span,
        })
    }

    /// 解析模式
    pub(crate) fn parse_pattern(&mut self) -> Result<karte_hir::Pattern, ParseError> {
        if let Some(token) = self.peek() {
            match &token.token {
                Token::Underscore => {
                    let span = token.span;
                    self.advance();
                    Ok(karte_hir::Pattern::Wildcard { span })
                }
                Token::Number(value) => {
                    let value = *value;
                    let span = token.span;
                    self.advance();
                    self.finish_int_or_range_pattern(value, span)
                }
                Token::CharLiteral(value) => {
                    let value = *value;
                    let span = token.span;
                    self.advance();
                    self.finish_int_or_range_pattern(value, span)
                }
                Token::FloatLiteral(bits) => {
                    let value = f64::from_bits(*bits as u64);
                    let span = token.span;
                    self.advance();
                    Ok(karte_hir::Pattern::Float { value, span })
                }
                Token::StringLiteral(value) => {
                    let value = value.clone();
                    let span = token.span;
                    self.advance();
                    Ok(karte_hir::Pattern::String { value, span })
                }
                Token::LeftParen => self.parse_tuple_or_grouped_pattern(),
                Token::Identifier(name) => {
                    let name = name.clone();
                    let span = token.span;
                    self.advance();

                    if name == "true" {
                        Ok(karte_hir::Pattern::Boolean { value: true, span })
                    } else if name == "false" {
                        Ok(karte_hir::Pattern::Boolean { value: false, span })
                    } else if let Some(next_token) = self.peek() {
                        if matches!(next_token.token, Token::At) {
                            // 绑定模式: `x @ Some(v)`, `n @ 1..=10`
                            self.advance(); // consume '@'
                            let inner = self.parse_pattern()?;
                            let full_span = Span::new(span.start, inner.span().end);
                            Ok(karte_hir::Pattern::Binding {
                                name,
                                pattern: Box::new(inner),
                                span: full_span,
                            })
                        } else if matches!(next_token.token, Token::DoubleColon) {
                            self.parse_qualified_constructor_pattern(name, span)
                        } else if matches!(next_token.token, Token::LeftParen) {
                            self.parse_constructor_pattern(name, span)
                        } else if matches!(next_token.token, Token::LeftBrace) {
                            // 大写字母开头 + { → 结构体解构模式
                            if name.chars().next().map_or(false, |c| c.is_uppercase()) {
                                self.parse_struct_pattern(name, span)
                            } else {
                                Err(ParseError::UnexpectedToken {
                                    expected: "identifier".to_string(),
                                    found: next_token.token.clone(),
                                    span: next_token.span,
                                })
                            }
                        } else {
                            // 大写字母开头的标识符视为零参数构造器模式
                            // （枚举变体如 Red、Green、Blue），小写字母开头视为变量绑定
                            if name.chars().next().map_or(false, |c| c.is_uppercase()) {
                                Ok(karte_hir::Pattern::Constructor {
                                    name,
                                    args: vec![],
                                    span,
                                })
                            } else {
                                Ok(karte_hir::Pattern::Variable { name, span })
                            }
                        }
                    } else if name.chars().next().map_or(false, |c| c.is_uppercase()) {
                        Ok(karte_hir::Pattern::Constructor {
                            name,
                            args: vec![],
                            span,
                        })
                    } else {
                        Ok(karte_hir::Pattern::Variable { name, span })
                    }
                }
                Token::Minus => {
                    let minus_span = token.span;
                    self.advance();
                    if let Some(next_token) = self.peek() {
                        match &next_token.token {
                            Token::Number(value) => {
                                let value = *value;
                                let end_span = next_token.span;
                                self.advance();
                                // 处理 i64::MIN 的特殊情况：lexer 将 9223372036854775808 解析为 i64::MIN
                                let neg_value = if value == i64::MIN { value } else { -value };
                                let span = Span::new(minus_span.start, end_span.end);
                                self.finish_int_or_range_pattern(neg_value, span)
                            }
                            Token::FloatLiteral(bits) => {
                                let value = -f64::from_bits(*bits as u64);
                                let end_span = next_token.span;
                                self.advance();
                                let span = Span::new(minus_span.start, end_span.end);
                                Ok(karte_hir::Pattern::Float { value, span })
                            }
                            _ => Err(ParseError::UnexpectedToken {
                                expected: "number or float after '-'".to_string(),
                                found: next_token.token.clone(),
                                span: next_token.span,
                            }),
                        }
                    } else {
                        Err(ParseError::UnexpectedEof {
                            expected: "number or float after '-'".to_string(),
                        })
                    }
                }
                _ => Err(ParseError::UnexpectedToken {
                    expected: "模式".to_string(),
                    found: token.token.clone(),
                    span: token.span,
                }),
            }
        } else {
            Err(ParseError::UnexpectedEof {
                expected: "模式".to_string(),
            })
        }
    }

    /// 解析元组模式 `(a, b)` / `(p,)` / `()` 或括号分组模式 `(p)`
    fn parse_tuple_or_grouped_pattern(&mut self) -> Result<karte_hir::Pattern, ParseError> {
        let start_span = self.peek().unwrap().span;
        self.advance(); // consume '('

        // 空元组 / 单元模式 `()`
        if let Some(tok) = self.peek() {
            if matches!(tok.token, Token::RightParen) {
                let end_span = tok.span;
                self.advance();
                return Ok(karte_hir::Pattern::Tuple {
                    elements: vec![],
                    span: Span::new(start_span.start, end_span.end),
                });
            }
        } else {
            return Err(ParseError::UnexpectedEof {
                expected: "pattern or ')'".to_string(),
            });
        }

        let first = self.parse_pattern()?;

        // 无逗号则为括号分组模式 `(p)`
        if let Some(tok) = self.peek() {
            if matches!(tok.token, Token::RightParen) {
                self.advance();
                return Ok(first);
            }
        }

        // 有逗号则为元组模式 `(p1, p2, ...)` 或单元素元组 `(p1,)`
        let mut elements = vec![first];
        while let Some(tok) = self.peek() {
            if matches!(tok.token, Token::Comma) {
                self.advance(); // consume ','
                if let Some(after) = self.peek() {
                    if matches!(after.token, Token::RightParen) {
                        break; // 允许尾随逗号
                    }
                }
                elements.push(self.parse_pattern()?);
            } else {
                break;
            }
        }

        if let Some(close_tok) = self.peek() {
            if matches!(close_tok.token, Token::RightParen) {
                let end_span = close_tok.span;
                self.advance();
                Ok(karte_hir::Pattern::Tuple {
                    elements,
                    span: Span::new(start_span.start, end_span.end),
                })
            } else {
                Err(ParseError::UnexpectedToken {
                    expected: "',' or ')'".to_string(),
                    found: close_tok.token.clone(),
                    span: close_tok.span,
                })
            }
        } else {
            Err(ParseError::UnexpectedEof {
                expected: "')'".to_string(),
            })
        }
    }

    /// 解析限定构造器模式（如 `Option::Some(x)`）
    fn parse_qualified_constructor_pattern(
        &mut self,
        type_name: String,
        start_span: Span,
    ) -> Result<karte_hir::Pattern, ParseError> {
        self.advance(); // consume '::'

        // 期望构造器名
        if let Some(constructor_token) = self.peek() {
            if let Token::Identifier(constructor_name) = &constructor_token.token {
                let constructor_name = constructor_name.clone();
                let constructor_span = constructor_token.span;
                self.advance();

                // 检查是否有参数模式
                if let Some(arg_token) = self.peek() {
                    if matches!(arg_token.token, Token::LeftParen) {
                        self.advance(); // consume '('
                        let mut args = Vec::new();
                        if let Some(peeked) = self.peek() {
                            if !matches!(peeked.token, Token::RightParen) {
                                args.push(self.parse_pattern()?);
                                while let Some(next) = self.peek() {
                                    if matches!(next.token, Token::Comma) {
                                        self.advance();
                                        if let Some(after) = self.peek() {
                                            if matches!(after.token, Token::RightParen) {
                                                break;
                                            }
                                        }
                                        args.push(self.parse_pattern()?);
                                    } else {
                                        break;
                                    }
                                }
                            }
                        } else {
                            return Err(ParseError::UnexpectedEof {
                                expected: "pattern or ')'".to_string(),
                            });
                        };

                        if let Some(close_token) = self.peek() {
                            if matches!(close_token.token, Token::RightParen) {
                                let end_span = close_token.span;
                                self.advance(); // consume ')'
                                let full_span = Span::new(start_span.start, end_span.end);
                                Ok(karte_hir::Pattern::QualifiedConstructor {
                                    type_name,
                                    constructor_name,
                                    args,
                                    span: full_span,
                                })
                            } else {
                                Err(ParseError::UnexpectedToken {
                                    expected: "')'".to_string(),
                                    found: close_token.token.clone(),
                                    span: close_token.span,
                                })
                            }
                        } else {
                            Err(ParseError::UnexpectedEof {
                                expected: "')'".to_string(),
                            })
                        }
                    } else {
                        // 无参数限定构造器模式
                        let full_span = Span::new(start_span.start, constructor_span.end);
                        Ok(karte_hir::Pattern::QualifiedConstructor {
                            type_name,
                            constructor_name,
                            args: vec![],
                            span: full_span,
                        })
                    }
                } else {
                    // 无参数限定构造器模式
                    let full_span = Span::new(start_span.start, constructor_span.end);
                    Ok(karte_hir::Pattern::QualifiedConstructor {
                        type_name,
                        constructor_name,
                        args: vec![],
                        span: full_span,
                    })
                }
            } else {
                Err(ParseError::UnexpectedToken {
                    expected: "constructor name".to_string(),
                    found: constructor_token.token.clone(),
                    span: constructor_token.span,
                })
            }
        } else {
            Err(ParseError::UnexpectedEof {
                expected: "constructor name".to_string(),
            })
        }
    }

    /// 解析构造器模式（如 `Some(x)`）
    fn parse_constructor_pattern(
        &mut self,
        name: String,
        start_span: Span,
    ) -> Result<karte_hir::Pattern, ParseError> {
        self.advance(); // consume '('
        let mut args = Vec::new();
        if let Some(peeked) = self.peek() {
            if !matches!(peeked.token, Token::RightParen) {
                args.push(self.parse_pattern()?);
                while let Some(next) = self.peek() {
                    if matches!(next.token, Token::Comma) {
                        self.advance();
                        if let Some(after) = self.peek() {
                            if matches!(after.token, Token::RightParen) {
                                break;
                            }
                        }
                        args.push(self.parse_pattern()?);
                    } else {
                        break;
                    }
                }
            }
        } else {
            return Err(ParseError::UnexpectedEof {
                expected: "pattern or ')'".to_string(),
            });
        };

        if let Some(token) = self.peek() {
            if matches!(token.token, Token::RightParen) {
                let end_span = token.span;
                self.advance(); // consume ')'
                let full_span = Span::new(start_span.start, end_span.end);
                Ok(karte_hir::Pattern::Constructor {
                    name,
                    args,
                    span: full_span,
                })
            } else {
                Err(ParseError::UnexpectedToken {
                    expected: "')'".to_string(),
                    found: token.token.clone(),
                    span: token.span,
                })
            }
        } else {
            Err(ParseError::UnexpectedEof {
                expected: "')'".to_string(),
            })
        }
    }

    /// 解析结构体解构模式（如 `Point { x, y }`、`Point { x: a, y: 0 }`、`Point { x, .. }`）
    pub(crate) fn parse_struct_pattern(
        &mut self,
        name: String,
        start_span: Span,
    ) -> Result<karte_hir::Pattern, ParseError> {
        // consume {
        if let Some(token) = self.peek() {
            if matches!(token.token, Token::LeftBrace) {
                self.advance();
            } else {
                return Err(ParseError::UnexpectedToken {
                    expected: "'{'".to_string(),
                    found: token.token.clone(),
                    span: token.span,
                });
            }
        } else {
            return Err(ParseError::UnexpectedEof {
                expected: "'{'".to_string(),
            });
        }

        let mut fields = Vec::new();
        let mut rest = false;
        loop {
            // 检查是否到达 }
            if let Some(token) = self.peek() {
                if matches!(token.token, Token::RightBrace) {
                    let end_span = token.span;
                    self.advance();
                    let span = Span::new(start_span.start, end_span.end);
                    return Ok(karte_hir::Pattern::Struct {
                        name,
                        fields,
                        rest,
                        span,
                    });
                }
                // 结构体剩余省略语法 `..`（如 `Point { x, .. }` 或 `Point { .. }`）
                if matches!(token.token, Token::DoubleDot) {
                    self.advance(); // consume '..'
                    rest = true;
                    // 允许 `..` 后可选的尾随逗号
                    if let Some(after) = self.peek() {
                        if matches!(after.token, Token::Comma) {
                            self.advance();
                        }
                    }
                    if let Some(close_tok) = self.peek() {
                        if matches!(close_tok.token, Token::RightBrace) {
                            let end_span = close_tok.span;
                            self.advance();
                            let span = Span::new(start_span.start, end_span.end);
                            return Ok(karte_hir::Pattern::Struct {
                                name,
                                fields,
                                rest,
                                span,
                            });
                        } else {
                            return Err(ParseError::UnexpectedToken {
                                expected: "'}' after '..'".to_string(),
                                found: close_tok.token.clone(),
                                span: close_tok.span,
                            });
                        }
                    } else {
                        return Err(ParseError::UnexpectedEof {
                            expected: "'}' after '..'".to_string(),
                        });
                    }
                }
            } else {
                return Err(ParseError::UnexpectedEof {
                    expected: "'}'".to_string(),
                });
            }

            // 解析字段名
            if let Some(token) = self.peek() {
                if let Token::Identifier(id) = &token.token {
                    let id = id.clone();
                    let field_span = token.span;
                    self.advance();

                    // 检查后面是否是 : （字段重命名或嵌套模式）
                    if let Some(next) = self.peek() {
                        if matches!(next.token, Token::Colon) {
                            self.advance(); // consume :
                            let pattern = self.parse_pattern()?;
                            fields.push(karte_hir::StructFieldPattern {
                                field: id,
                                pattern: Box::new(pattern),
                                span: field_span,
                            });
                        } else {
                            // shorthand: 字段名同时也是绑定变量名
                            let bind_name = id.clone();
                            fields.push(karte_hir::StructFieldPattern {
                                field: id,
                                pattern: Box::new(karte_hir::Pattern::Variable {
                                    name: bind_name,
                                    span: field_span,
                                }),
                                span: field_span,
                            });
                        }
                    } else {
                        return Err(ParseError::UnexpectedEof {
                            expected: "':' or ',' or '}'".to_string(),
                        });
                    }
                } else {
                    return Err(ParseError::UnexpectedToken {
                        expected: "field name or '..'".to_string(),
                        found: token.token.clone(),
                        span: token.span,
                    });
                }
            } else {
                return Err(ParseError::UnexpectedEof {
                    expected: "field name".to_string(),
                });
            }

            // 检查逗号分隔符
            if let Some(token) = self.peek() {
                if matches!(token.token, Token::Comma) {
                    self.advance(); // consume ,
                    continue;
                }
            }
        }
    }
}
