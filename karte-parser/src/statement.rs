//! 语句和声明解析模块
//!
//! 本模块包含所有与语句和声明解析相关的功能，包括：
//! - 语句解析（let、enum、struct、fn等）
//! - 块表达式解析
//! - 类型表达式解析
//! - 程序结构解析

use karte_diagnostics::Span;
use karte_hir::{EffectId, EffectOperationDef, EffectRow, Expr, FloatKind, IntKind, Statement, Type};
use karte_lexer::Token;

use crate::types::{ParseError, ParserMode};
use crate::Parser;

impl<'a> Parser<'a> {
    /// 检查当前位置是否是语句的开始
    pub(crate) fn starts_with_statement(&self) -> bool {
        if let Some(token) = self.peek() {
            if let Token::Identifier(name) = &token.token {
                return matches!(
                    name.as_str(),
                    "let" | "enum" | "struct" | "fn" | "kernel" | "effect"
                );
            }
            if matches!(token.token, Token::KwPub) {
                return true;
            }
        }
        false
    }

    /// 解析程序（语句序列）
    pub(crate) fn parse_program(&mut self) -> Result<Expr, ParseError> {
        let start_span = self.peek().map(|t| t.span).unwrap_or_default();
        let mut statements = Vec::new();
        let mut final_expr = None;

        while let Some(token) = self.peek() {
            // 检查是否为语句
            if let Token::Identifier(name) = &token.token {
                if name == "let" {
                    statements.extend(self.parse_let_statements()?);
                    continue;
                }
                if matches!(
                    name.as_str(),
                    "enum" | "struct" | "fn" | "kernel" | "effect"
                ) {
                    statements.push(self.parse_statement()?);
                    continue;
                }

                // 检查是否为赋值语句 (identifier = ...) 或复合赋值语句 (identifier += ...)
                if self.position + 1 < self.tokens.len() {
                    if let Some(next_token) = self.tokens.get(self.position + 1) {
                        if matches!(
                            next_token.token,
                            Token::Equal
                                | Token::PlusEqual
                                | Token::MinusEqual
                                | Token::StarEqual
                                | Token::SlashEqual
                                | Token::PercentEqual
                        ) {
                            // 这是一个赋值语句
                            statements.push(self.parse_statement()?);
                            continue;
                        }
                    }
                }
            }

            // 检查是否为 pub 声明
            if matches!(token.token, Token::KwPub) {
                statements.push(self.parse_statement()?);
                continue;
            }

            // 不是语句，尝试解析表达式
            let expr = self.parse_expression()?;

            // 检查是否有分号 - 如果有分号，这是一个表达式语句
            if let Some(token) = self.peek() {
                if matches!(token.token, Token::Semicolon) {
                    self.advance(); // consume ';'
                    let expr_span = expr.span();
                    statements.push(Statement::Expression {
                        expr,
                        span: expr_span,
                    });
                    continue;
                }
                // 块结尾表达式（if / match / handle / while / for / block）后紧跟更多语句时无需分号
                if Self::is_block_like_expr(&expr) {
                    let expr_span = expr.span();
                    statements.push(Statement::Expression {
                        expr,
                        span: expr_span,
                    });
                    continue;
                }
            }

            // 没有分号，这是最终表达式
            final_expr = Some(Box::new(expr));
            break;
        }

        // 验证项目模式约束
        if self.mode == ParserMode::Project {
            if let Some(expr) = &final_expr {
                return Err(ParseError::InvalidExpression {
                    message: "Top-level expressions are not allowed in Project mode".to_string(),
                    span: expr.span(),
                });
            }

            for stmt in &statements {
                match stmt {
                    Statement::FunctionDef { .. }
                    | Statement::StructDef { .. }
                    | Statement::TypeDef { .. }
                    | Statement::EffectDef { .. }
                    | Statement::Let { .. } => {
                        // 允许的声明
                    }
                    Statement::Expression { span, .. } | Statement::Assignment { span, .. } => {
                        return Err(ParseError::InvalidExpression {
                            message: "Top-level statements must be declarations in Project mode"
                                .to_string(),
                            span: *span,
                        });
                    }
                }
            }
        }

        let end_span = if let Some(expr) = &final_expr {
            expr.span()
        } else if let Some(last_stmt) = statements.last() {
            last_stmt.span()
        } else {
            start_span
        };

        let span = Span::new(start_span.start, end_span.end);
        Ok(Expr::Block {
            statements,
            final_expr,
            span,
        })
    }

    /// 解析语句
    pub(crate) fn parse_statement(&mut self) -> Result<Statement, ParseError> {
        if let Some(token) = self.peek() {
            if let Token::Identifier(name) = &token.token {
                if name == "let" {
                    return self.parse_let_statement();
                } else if name == "enum" {
                    return self.parse_enum_statement(false);
                } else if name == "struct" {
                    return self.parse_struct_statement(false);
                } else if name == "fn" {
                    return self.parse_function_definition(false);
                } else if name == "effect" {
                    return self.parse_effect_statement(false);
                } else if name == "kernel" {
                    // kernel fn → 消费 'kernel' 关键字后按普通函数解析
                    self.advance(); // consume 'kernel'
                    // 设置标志，让 parse_function_definition 知道这是 kernel
                    self.parsing_kernel = true;
                    // 期望 'fn'
                    if let Some(next) = self.peek() {
                        if let Token::Identifier(n) = &next.token {
                            if n == "fn" {
                                return self.parse_function_definition(false);
                            }
                        }
                        let found = next.token.clone();
                        let span = next.span;
                        self.parsing_kernel = false;
                        return Err(ParseError::UnexpectedToken {
                            expected: "'fn' (在 'kernel' 之后)".to_string(),
                            found,
                            span,
                        });
                    }
                    self.parsing_kernel = false;
                    return Err(ParseError::UnexpectedEof {
                        expected: "'fn' (在 'kernel' 之后)".to_string(),
                    });
                }
            }
            // pub 声明
            if matches!(token.token, Token::KwPub) {
                self.advance(); // consume 'pub'
                if let Some(next) = self.peek() {
                    if let Token::Identifier(name) = &next.token {
                        if name == "fn" {
                            return self.parse_function_definition(true);
                        } else if name == "struct" {
                            return self.parse_struct_statement(true);
                        } else if name == "enum" {
                            return self.parse_enum_statement(true);
                        } else if name == "effect" {
                            return self.parse_effect_statement(true);
                        }
                    }
                    return Err(ParseError::UnexpectedToken {
                        expected: "'fn', 'struct', 'enum', 或 'effect' (在 'pub' 之后)".to_string(),
                        found: next.token.clone(),
                        span: next.span,
                    });
                }
                return Err(ParseError::UnexpectedEof {
                    expected: "'fn', 'struct', 'enum', 或 'effect' (在 'pub' 之后)".to_string(),
                });
            }
        }

        // 表达式语句 - 这里可能是赋值或其他表达式
        let expr = self.parse_expression()?;

        // 如果是赋值表达式，将其转换为赋值语句
        match expr {
            Expr::Assignment {
                target,
                value,
                span,
            } => {
                // 期望分号
                if let Some(token) = self.peek() {
                    if matches!(token.token, Token::Semicolon) {
                        self.advance();
                    } else {
                        return Err(ParseError::UnexpectedToken {
                            expected: "';'".to_string(),
                            found: token.token.clone(),
                            span: token.span,
                        });
                    }
                } else {
                    return Err(ParseError::UnexpectedEof {
                        expected: "';'".to_string(),
                    });
                }

                Ok(Statement::Assignment {
                    target: *target,
                    value: *value,
                    span,
                })
            }
            _ => {
                // 普通表达式语句
                let span = expr.span();

                // 期望分号
                if let Some(token) = self.peek() {
                    if matches!(token.token, Token::Semicolon) {
                        self.advance();
                    } else {
                        return Err(ParseError::UnexpectedToken {
                            expected: "';'".to_string(),
                            found: token.token.clone(),
                            span: token.span,
                        });
                    }
                } else {
                    return Err(ParseError::UnexpectedEof {
                        expected: "';'".to_string(),
                    });
                }

                Ok(Statement::Expression { expr, span })
            }
        }
    }

    /// 判断表达式是否为以块结尾的控制流表达式（作为语句时免除尾随分号）
    fn is_block_like_expr(expr: &Expr) -> bool {
        matches!(
            expr,
            Expr::While { .. }
                | Expr::ForIn { .. }
                | Expr::ForArray { .. }
                | Expr::If { .. }
                | Expr::Match { .. }
                | Expr::EffectHandleStructured { .. }
                | Expr::Block { .. }
        )
    }

    /// 解析一条或多条 let 语句：支持 `let x = ...;`、`let mut x = ...;`、
    /// `let Point { x, y } = ...;` 以及元组解构 `let (a, b) = pair;`（降糖为临时变量 + `.0`/`.1` 访问）
    pub(crate) fn parse_let_statements(&mut self) -> Result<Vec<Statement>, ParseError> {
        let start_span = self
            .peek()
            .ok_or_else(|| ParseError::UnexpectedEof {
                expected: "'let'".to_string(),
            })?
            .span;

        // 前瞻检查是否为元组解构：`let (` 或 `let mut (`
        let is_tuple_destructure = match (
            self.tokens.get(self.position + 1).map(|t| &t.token),
            self.tokens.get(self.position + 2).map(|t| &t.token),
        ) {
            (Some(Token::LeftParen), _) => true,
            (Some(Token::Identifier(kw)), Some(Token::LeftParen)) if kw == "mut" => true,
            _ => false,
        };

        if !is_tuple_destructure {
            return Ok(vec![self.parse_let_statement()?]);
        }

        self.advance(); // consume 'let'
        if matches!(
            self.peek().map(|t| &t.token),
            Some(Token::Identifier(kw)) if kw == "mut"
        ) {
            self.advance(); // consume optional outer 'mut'
        }
        self.expect_token(Token::LeftParen)?;

        let mut bindings: Vec<(String, Span)> = Vec::new();
        while let Some(tok) = self.peek().cloned() {
            if matches!(tok.token, Token::RightParen) {
                break;
            }
            // 允许元素级 `mut`，如 `let (mut a, b) = pair;`
            if let Token::Identifier(kw) = &tok.token {
                if kw == "mut" {
                    let next_is_name = matches!(
                        self.tokens.get(self.position + 1).map(|t| &t.token),
                        Some(Token::Identifier(_) | Token::Underscore)
                    );
                    if next_is_name {
                        self.advance(); // consume 'mut'
                    }
                }
            }
            if let Some(name_tok) = self.peek().cloned() {
                match &name_tok.token {
                    Token::Identifier(name) => {
                        bindings.push((name.clone(), name_tok.span));
                        self.advance();
                    }
                    Token::Underscore => {
                        bindings.push(("_".to_string(), name_tok.span));
                        self.advance();
                    }
                    _ => {
                        return Err(ParseError::UnexpectedToken {
                            expected: "元组解构绑定名或 '_'".to_string(),
                            found: name_tok.token.clone(),
                            span: name_tok.span,
                        });
                    }
                }
            } else {
                return Err(ParseError::UnexpectedEof {
                    expected: "元组解构绑定名或 ')'".to_string(),
                });
            }

            if matches!(self.peek().map(|t| &t.token), Some(Token::Comma)) {
                self.advance();
            } else {
                break;
            }
        }
        self.expect_token(Token::RightParen)?;

        let type_annotation = if matches!(self.peek().map(|t| &t.token), Some(Token::Colon)) {
            self.advance();
            Some(self.parse_field_type_name()?)
        } else {
            None
        };

        self.expect_token(Token::Equal)?;
        let value = self.parse_expression()?;
        self.expect_token(Token::Semicolon)?;

        let full_span = Span::new(start_span.start, value.span().end);
        let tmp_name = self.next_tuple_tmp_name();
        let mut stmts = Vec::with_capacity(bindings.len() + 1);
        stmts.push(Statement::Let {
            name: tmp_name.clone(),
            pattern: None,
            type_annotation,
            value,
            span: full_span,
        });
        for (idx, (elem_name, elem_span)) in bindings.into_iter().enumerate() {
            if elem_name == "_" {
                continue;
            }
            stmts.push(Statement::Let {
                name: elem_name,
                pattern: None,
                type_annotation: None,
                value: Expr::TupleAccess {
                    object: Box::new(Expr::Identifier {
                        name: tmp_name.clone(),
                        span: elem_span,
                    }),
                    index: idx,
                    span: elem_span,
                },
                span: elem_span,
            });
        }
        Ok(stmts)
    }

    /// 解析let语句（支持 `let x = ...;`、`let mut x = ...;` 及结构体解构 `let Point { x, y } = p;`）
    pub(crate) fn parse_let_statement(&mut self) -> Result<Statement, ParseError> {
        let start_span = self
            .peek()
            .ok_or_else(|| ParseError::UnexpectedEof {
                expected: "'let'".to_string(),
            })?
            .span;
        self.advance(); // consume 'let'

        // 支持显式规范可变绑定 `let mut x = ...;`（同时保留 `let mut = 1;` 不破坏旧标识符）
        if let Some(tok) = self.peek() {
            if let Token::Identifier(kw) = &tok.token {
                if kw == "mut" {
                    let next_is_binding = !matches!(
                        self.tokens.get(self.position + 1).map(|t| &t.token),
                        None | Some(Token::Equal | Token::Colon)
                    );
                    if next_is_binding {
                        self.advance(); // consume 'mut'
                    }
                }
            }
        }

        // 解析左侧：简单变量名、通配符 `_` 或结构体解构模式
        // 先检查是否为 struct pattern（大写 Identifier + {）
        let (name, pattern) = if let Some(token) = self.peek().cloned() {
            match &token.token {
                Token::Underscore => {
                    self.advance();
                    ("_".to_string(), None)
                }
                Token::Identifier(id) => {
                    let id = id.clone();
                    let token_span = token.span;
                    self.advance();
                    // 检查后面是否是 { （struct 解构模式）
                    if let Some(next) = self.peek() {
                        if matches!(next.token, Token::LeftBrace) && id.chars().next().map_or(false, |c| c.is_uppercase()) {
                            // struct 解构模式
                            let pat = self.parse_struct_pattern(id, token_span)?;
                            (String::new(), Some(Box::new(pat)))
                        } else {
                            // 普通变量名（包括大写变量名）
                            (id, None)
                        }
                    } else {
                        (id, None)
                    }
                }
                _ => {
                    return Err(ParseError::UnexpectedToken {
                        expected: "identifier".to_string(),
                        found: token.token.clone(),
                        span: token.span,
                    });
                }
            }
        } else {
            return Err(ParseError::UnexpectedEof {
                expected: "identifier".to_string(),
            });
        };

        // 解析可选的类型标注（仅简单变量绑定支持）
        let type_annotation = if pattern.is_none() {
            if let Some(token) = self.peek() {
                if matches!(token.token, Token::Colon) {
                    self.advance(); // consume ':'
                    Some(self.parse_field_type_name()?)
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };

        // 期望 '='
        if let Some(token) = self.peek() {
            if matches!(token.token, Token::Equal) {
                self.advance();
            } else {
                return Err(ParseError::UnexpectedToken {
                    expected: "'='".to_string(),
                    found: token.token.clone(),
                    span: token.span,
                });
            }
        } else {
            return Err(ParseError::UnexpectedEof {
                expected: "'='".to_string(),
            });
        }

        // 解析值表达式
        let value = self.parse_expression()?;

        // 期望分号
        if let Some(token) = self.peek() {
            if matches!(token.token, Token::Semicolon) {
                self.advance();
            } else {
                return Err(ParseError::UnexpectedToken {
                    expected: "';'".to_string(),
                    found: token.token.clone(),
                    span: token.span,
                });
            }
        } else {
            return Err(ParseError::UnexpectedEof {
                expected: "';'".to_string(),
            });
        }

        let end_span = value.span();
        let span = Span::new(start_span.start, end_span.end);

        Ok(Statement::Let { name, pattern, type_annotation, value, span })
    }

    /// 解析enum语句
    pub(crate) fn parse_enum_statement(&mut self, is_pub: bool) -> Result<Statement, ParseError> {
        let start_span = self.peek().unwrap().span;
        self.advance(); // consume 'enum'

        // 解析类型名
        let type_name = if let Some(token) = self.peek() {
            if let Token::Identifier(name) = &token.token {
                let name = name.clone();
                self.advance();
                name
            } else {
                return Err(ParseError::UnexpectedToken {
                    expected: "type name".to_string(),
                    found: token.token.clone(),
                    span: token.span,
                });
            }
        } else {
            return Err(ParseError::UnexpectedEof {
                expected: "type name".to_string(),
            });
        };

        // 可选的泛型类型参数：<T> 或 <T, E>
        let type_params = self.parse_type_params()?;

        // 期望 '{'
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

        // 解析变体列表
        let mut variants = Vec::new();
        while let Some(token) = self.peek() {
            if matches!(token.token, Token::RightBrace) {
                break;
            }

            // 解析变体名
            let variant_name = if let Token::Identifier(name) = &token.token {
                let name = name.clone();
                let variant_span = token.span;
                self.advance();

                // 检查是否有数据类型（解析为结构化 Type，支持多参数）
                let data_types = if let Some(next_token) = self.peek() {
                    if matches!(next_token.token, Token::LeftParen) {
                        self.advance(); // consume '('

                        let mut types = vec![];
                        // 解析逗号分隔的类型列表
                        loop {
                            let ty = self.parse_type_expression()?;
                            types.push(ty);

                            if let Some(next) = self.peek() {
                                if matches!(next.token, Token::Comma) {
                                    self.advance(); // consume ','
                                } else if matches!(next.token, Token::RightParen) {
                                    self.advance(); // consume ')'
                                    break;
                                } else {
                                    return Err(ParseError::UnexpectedToken {
                                        expected: "',' 或 ')'".to_string(),
                                        found: next.token.clone(),
                                        span: next.span,
                                    });
                                }
                            } else {
                                return Err(ParseError::UnexpectedEof {
                                    expected: "',' 或 ')'".to_string(),
                                });
                            }
                        }
                        types
                    } else {
                        vec![]
                    }
                } else {
                    vec![]
                };

                karte_hir::ast::TypeVariant {
                    name,
                    data_types,
                    span: variant_span,
                }
            } else {
                return Err(ParseError::UnexpectedToken {
                    expected: "variant name".to_string(),
                    found: token.token.clone(),
                    span: token.span,
                });
            };

            variants.push(variant_name);

            // 检查是否有逗号
            if let Some(token) = self.peek() {
                if matches!(token.token, Token::Comma) {
                    self.advance(); // consume ','
                } else if matches!(token.token, Token::RightBrace) {
                    break;
                } else {
                    return Err(ParseError::UnexpectedToken {
                        expected: "',' 或 '}'".to_string(),
                        found: token.token.clone(),
                        span: token.span,
                    });
                }
            }
        }

        // 期望 '}'
        if let Some(token) = self.peek() {
            if matches!(token.token, Token::RightBrace) {
                let end_span = token.span;
                self.advance();

                // 期望分号（在块表达式中）
                if let Some(token) = self.peek() {
                    if matches!(token.token, Token::Semicolon) {
                        self.advance();
                    }
                    // 注意：不强制要求分号，因为enum可能是程序的最后一个语句
                }

                let span = Span::new(start_span.start, end_span.end);

                Ok(Statement::TypeDef {
                    name: type_name,
                    variants,
                    is_pub,
                    span,
                    type_params,
                })
            } else {
                Err(ParseError::UnexpectedToken {
                    expected: "'}'".to_string(),
                    found: token.token.clone(),
                    span: token.span,
                })
            }
        } else {
            Err(ParseError::UnexpectedEof {
                expected: "'}'".to_string(),
            })
        }
    }

    /// 解析struct语句
    pub(crate) fn parse_struct_statement(&mut self, is_pub: bool) -> Result<Statement, ParseError> {
        let start_span = self.peek().unwrap().span;
        self.advance(); // consume 'struct'

        // 解析结构体名
        let struct_name = if let Some(token) = self.peek() {
            if let Token::Identifier(name) = &token.token {
                let name = name.clone();
                self.advance();
                name
            } else {
                return Err(ParseError::UnexpectedToken {
                    expected: "结构体名".to_string(),
                    found: token.token.clone(),
                    span: token.span,
                });
            }
        } else {
            return Err(ParseError::UnexpectedEof {
                expected: "结构体名".to_string(),
            });
        };

        // 可选的泛型类型参数：<T> 或 <T, E>
        let type_params = self.parse_type_params()?;

        // 期望 '{'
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

        // 解析字段列表
        let mut fields = Vec::new();
        while let Some(token) = self.peek() {
            if matches!(token.token, Token::RightBrace) {
                break;
            }

            // 解析字段名
            let field_name = if let Token::Identifier(name) = &token.token {
                let name = name.clone();
                let field_span = token.span;
                self.advance();

                // 期望 ":"
                if let Some(colon_token) = self.peek() {
                    if matches!(colon_token.token, Token::Colon) {
                        self.advance(); // consume ':'
                    } else {
                        return Err(ParseError::UnexpectedToken {
                            expected: "':'".to_string(),
                            found: colon_token.token.clone(),
                            span: colon_token.span,
                        });
                    }
                } else {
                    return Err(ParseError::UnexpectedEof {
                        expected: "':'".to_string(),
                    });
                }

                // 解析字段类型（支持引用类型）
                let field_type = self.parse_field_type_name()?;

                karte_hir::ast::FieldDef {
                    name,
                    field_type,
                    span: field_span,
                }
            } else {
                return Err(ParseError::UnexpectedToken {
                    expected: "字段名".to_string(),
                    found: token.token.clone(),
                    span: token.span,
                });
            };

            fields.push(field_name);

            // 检查是否有逗号
            if let Some(token) = self.peek() {
                if matches!(token.token, Token::Comma) {
                    self.advance(); // consume ','
                } else if matches!(token.token, Token::RightBrace) {
                    break;
                } else {
                    return Err(ParseError::UnexpectedToken {
                        expected: "',' 或 '}'".to_string(),
                        found: token.token.clone(),
                        span: token.span,
                    });
                }
            }
        }

        // 期望 '}'
        if let Some(token) = self.peek() {
            if matches!(token.token, Token::RightBrace) {
                let end_span = token.span;
                self.advance();

                // 期望分号（在块表达式中）
                if let Some(token) = self.peek() {
                    if matches!(token.token, Token::Semicolon) {
                        self.advance();
                    }
                    // 注意：不强制要求分号，因为struct可能是程序的最后一个语句
                }

                let span = Span::new(start_span.start, end_span.end);

                Ok(Statement::StructDef {
                    name: struct_name,
                    fields,
                    is_pub,
                    span,
                    type_params,
                })
            } else {
                Err(ParseError::UnexpectedToken {
                    expected: "'}'".to_string(),
                    found: token.token.clone(),
                    span: token.span,
                })
            }
        } else {
            Err(ParseError::UnexpectedEof {
                expected: "'}'".to_string(),
            })
        }
    }

    /// 解析效应声明：`effect Ask { fn get_config() -> string }`
    pub(crate) fn parse_effect_statement(&mut self, is_pub: bool) -> Result<Statement, ParseError> {
        let start_span = self.peek().unwrap().span;
        self.advance(); // consume 'effect'

        let name = if let Some(token) = self.peek() {
            if let Token::Identifier(eff_name) = &token.token {
                let eff_name = eff_name.clone();
                self.advance();
                eff_name
            } else {
                return Err(ParseError::UnexpectedToken {
                    expected: "effect 名称".to_string(),
                    found: token.token.clone(),
                    span: token.span,
                });
            }
        } else {
            return Err(ParseError::UnexpectedEof {
                expected: "effect 名称".to_string(),
            });
        };

        self.expect_token(Token::LeftBrace)?;

        let mut operations = Vec::new();
        while let Some(token) = self.peek() {
            if matches!(token.token, Token::RightBrace) {
                break;
            }
            if matches!(token.token, Token::Semicolon | Token::Comma) {
                self.advance();
                continue;
            }

            let op_start = token.span;
            if let Token::Identifier(kw) = &token.token {
                if kw == "fn" {
                    self.advance();
                } else {
                    return Err(ParseError::UnexpectedToken {
                        expected: "'fn' 或 '}'".to_string(),
                        found: token.token.clone(),
                        span: token.span,
                    });
                }
            } else {
                return Err(ParseError::UnexpectedToken {
                    expected: "'fn' 或 '}'".to_string(),
                    found: token.token.clone(),
                    span: token.span,
                });
            }

            let op_name = if let Some(tok) = self.peek() {
                if let Token::Identifier(n) = &tok.token {
                    let n = n.clone();
                    self.advance();
                    n
                } else {
                    return Err(ParseError::UnexpectedToken {
                        expected: "效应操作名".to_string(),
                        found: tok.token.clone(),
                        span: tok.span,
                    });
                }
            } else {
                return Err(ParseError::UnexpectedEof {
                    expected: "效应操作名".to_string(),
                });
            };

            self.expect_token(Token::LeftParen)?;

            let mut params = Vec::new();
            while let Some(tok) = self.peek() {
                if matches!(tok.token, Token::RightParen) {
                    break;
                }
                if let Token::Identifier(pname) = &tok.token {
                    let pname = pname.clone();
                    let pspan = tok.span;
                    self.advance();
                    let type_annotation = if matches!(
                        self.peek().map(|t| &t.token),
                        Some(Token::Colon)
                    ) {
                        self.advance();
                        Some(self.parse_field_type_name()?)
                    } else {
                        None
                    };
                    params.push(karte_hir::Parameter {
                        name: pname,
                        type_annotation,
                        span: pspan,
                    });
                } else {
                    return Err(ParseError::UnexpectedToken {
                        expected: "参数名".to_string(),
                        found: tok.token.clone(),
                        span: tok.span,
                    });
                }
                if matches!(self.peek().map(|t| &t.token), Some(Token::Comma)) {
                    self.advance();
                } else {
                    break;
                }
            }
            self.expect_token(Token::RightParen)?;

            let return_type = if matches!(self.peek().map(|t| &t.token), Some(Token::Arrow)) {
                self.advance();
                self.parse_field_type_name()?
            } else {
                Type::Unit
            };

            let op_end = self.current_span();
            operations.push(EffectOperationDef {
                name: op_name,
                params,
                return_type,
                span: Span::new(op_start.start, op_end.end),
            });

            if matches!(
                self.peek().map(|t| &t.token),
                Some(Token::Semicolon | Token::Comma)
            ) {
                self.advance();
            }
        }

        let end_span = if let Some(tok) = self.peek() {
            if matches!(tok.token, Token::RightBrace) {
                let s = tok.span;
                self.advance();
                s
            } else {
                return Err(ParseError::UnexpectedToken {
                    expected: "'}'".to_string(),
                    found: tok.token.clone(),
                    span: tok.span,
                });
            }
        } else {
            return Err(ParseError::UnexpectedEof {
                expected: "'}'".to_string(),
            });
        };

        Ok(Statement::EffectDef {
            name,
            operations,
            is_pub,
            span: Span::new(start_span.start, end_span.end),
        })
    }

    /// 解析函数定义
    pub(crate) fn parse_function_definition(&mut self, is_pub: bool) -> Result<Statement, ParseError> {
        let start_span = self.peek().unwrap().span;
        self.advance(); // consume 'fn'

        let name = if let Some(token) = self.peek() {
            if let Token::Identifier(name) = &token.token {
                let name = name.clone();
                self.advance();
                name
            } else {
                return Err(ParseError::UnexpectedToken {
                    expected: "函数名".to_string(),
                    found: token.token.clone(),
                    span: token.span,
                });
            }
        } else {
            return Err(ParseError::UnexpectedEof {
                expected: "函数名".to_string(),
            });
        };

        // 如果是从 kernel fn 解析路径来的，记录 kernel 函数名
        let is_kernel = self.parsing_kernel;
        if self.parsing_kernel {
            self.kernel_functions.insert(name.clone());
            self.parsing_kernel = false;
        }

        // 为当前函数签名建立独立的具名效应行变量作用域
        let saved_row_vars = std::mem::take(&mut self.row_var_names);

        // 可选的显式泛型类型参数：`fn id<T, U>(...)`
        let type_params = self.parse_type_params()?;

        // 解析参数列表 (...)
        if let Some(token) = self.peek() {
            if matches!(token.token, Token::LeftParen) {
                self.advance();
            } else {
                let found = token.token.clone();
                let span = token.span;
                self.row_var_names = saved_row_vars;
                return Err(ParseError::UnexpectedToken {
                    expected: "'('".to_string(),
                    found,
                    span,
                });
            }
        } else {
            self.row_var_names = saved_row_vars;
            return Err(ParseError::UnexpectedEof {
                expected: "'('".to_string(),
            });
        }

        let mut params = Vec::new();
        while let Some(token) = self.peek() {
            if matches!(token.token, Token::RightParen) {
                break;
            }

            let param_name = if let Token::Identifier(name) = &token.token {
                let name = name.clone();
                let param_span = token.span;
                self.advance();

                let type_annotation = if let Some(colon_token) = self.peek() {
                    if matches!(colon_token.token, Token::Colon) {
                        self.advance(); // consume ':'
                        Some(self.parse_field_type_name()?)
                    } else {
                        None
                    }
                } else {
                    None
                };

                karte_hir::Parameter {
                    name,
                    type_annotation,
                    span: param_span,
                }
            } else {
                let found = token.token.clone();
                let span = token.span;
                self.row_var_names = saved_row_vars;
                return Err(ParseError::UnexpectedToken {
                    expected: "参数名".to_string(),
                    found,
                    span,
                });
            };

            params.push(param_name);

            if let Some(token) = self.peek() {
                if matches!(token.token, Token::Comma) {
                    self.advance(); // consume ','
                } else if matches!(token.token, Token::RightParen) {
                    break;
                } else {
                    let found = token.token.clone();
                    let span = token.span;
                    self.row_var_names = saved_row_vars;
                    return Err(ParseError::UnexpectedToken {
                        expected: "',' 或 ')'".to_string(),
                        found,
                        span,
                    });
                }
            }
        }

        if let Some(token) = self.peek() {
            if matches!(token.token, Token::RightParen) {
                self.advance();
            } else {
                let found = token.token.clone();
                let span = token.span;
                self.row_var_names = saved_row_vars;
                return Err(ParseError::UnexpectedToken {
                    expected: "')'".to_string(),
                    found,
                    span,
                });
            }
        } else {
            self.row_var_names = saved_row_vars;
            return Err(ParseError::UnexpectedEof {
                expected: "')'".to_string(),
            });
        }

        // 解析返回类型 -> Type (可选)
        let return_type = if let Some(token) = self.peek() {
            if matches!(token.token, Token::Arrow) {
                self.advance(); // consume '->'
                Some(self.parse_field_type_name()?)
            } else {
                None
            }
        } else {
            None
        };

        // 解析可选效应行标注：with Ask, Fail 或 with e
        let effects = self.parse_optional_effect_row()?;

        self.row_var_names = saved_row_vars;

        // 解析函数体 { ... }
        let body = self.parse_block_expression()?;
        let end_span = body.span();
        let span = Span::new(start_span.start, end_span.end);

        Ok(Statement::FunctionDef {
            name,
            type_params,
            params,
            return_type,
            effects,
            is_kernel,
            body,
            is_pub,
            span,
        })
    }

    /// 解析块表达式 { ... }
    pub(crate) fn parse_block_expression(&mut self) -> Result<Expr, ParseError> {
        self.enter_recursion()?;
        let res = self.parse_block_expression_inner();
        self.exit_recursion();
        res
    }

    fn parse_block_expression_inner(&mut self) -> Result<Expr, ParseError> {
        let start_span = if let Some(token) = self.peek() {
            if matches!(token.token, Token::LeftBrace) {
                token.span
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
        };

        self.advance(); // consume '{'

        let mut statements = Vec::new();
        let mut final_expr = None;

        while let Some(token) = self.peek() {
            if matches!(token.token, Token::RightBrace) {
                break;
            }

            // 检查是否为语句
            if let Token::Identifier(name) = &token.token {
                if name == "let" {
                    statements.extend(self.parse_let_statements()?);
                    continue;
                }
                if matches!(
                    name.as_str(),
                    "enum" | "struct" | "fn" | "kernel" | "effect"
                ) {
                    statements.push(self.parse_statement()?);
                    continue;
                }
            }

            // 尝试解析表达式
            let expr = self.parse_expression()?;

            // 检查是否有分号
            if let Some(next_token) = self.peek() {
                if matches!(next_token.token, Token::Semicolon) {
                    self.advance(); // consume ';'
                                    // 这是一个表达式语句，加入statements
                    let expr_span = expr.span();
                    statements.push(Statement::Expression {
                        expr,
                        span: expr_span,
                    });
                } else if matches!(next_token.token, Token::RightBrace) {
                    // 没有分号，这是最终表达式
                    final_expr = Some(Box::new(expr));
                    break;
                } else if Self::is_block_like_expr(&expr) {
                    // if / match / handle / while / for / block 作为语句时免除强制尾随分号
                    let expr_span = expr.span();
                    statements.push(Statement::Expression {
                        expr,
                        span: expr_span,
                    });
                } else {
                    return Err(ParseError::UnexpectedToken {
                        expected: "';' or '}'".to_string(),
                        found: next_token.token.clone(),
                        span: next_token.span,
                    });
                }
            } else {
                return Err(ParseError::UnexpectedEof {
                    expected: "';' or '}'".to_string(),
                });
            }
        }

        // 期望 '}'
        if let Some(token) = self.peek() {
            if matches!(token.token, Token::RightBrace) {
                let end_span = token.span;
                self.advance(); // consume '}'
                let span = Span::new(start_span.start, end_span.end);
                Ok(Expr::Block {
                    statements,
                    final_expr,
                    span,
                })
            } else {
                Err(ParseError::UnexpectedToken {
                    expected: "'}'".to_string(),
                    found: token.token.clone(),
                    span: token.span,
                })
            }
        } else {
            Err(ParseError::UnexpectedEof {
                expected: "'}'".to_string(),
            })
        }
    }

    /// 解析可选效应行标注：`with Ask, Fail`、`with e`、`with Ask | e`、`with <>`
    pub(crate) fn parse_optional_effect_row(&mut self) -> Result<Option<EffectRow>, ParseError> {
        if self.pending_gt > 0 {
            return Ok(None);
        }
        let is_with = matches!(
            self.peek().map(|t| &t.token),
            Some(Token::Identifier(id)) if id == "with"
        );
        if !is_with {
            return Ok(None);
        }
        self.advance(); // consume 'with'

        if matches!(self.peek().map(|t| &t.token), Some(Token::LeftParen)) {
            self.advance();
            self.expect_token(Token::RightParen)?;
            return Ok(Some(EffectRow::empty()));
        }

        let angle_bracketed = matches!(self.peek().map(|t| &t.token), Some(Token::Less));
        if angle_bracketed {
            self.advance(); // consume '<'
            if matches!(self.peek().map(|t| &t.token), Some(Token::Greater)) {
                self.advance();
                return Ok(Some(EffectRow::empty()));
            }
        }

        let mut effects = std::collections::BTreeSet::new();
        let mut tail = None;

        loop {
            if let Some(tok) = self.peek() {
                if let Token::Identifier(name) = &tok.token {
                    let name = name.clone();
                    self.advance();
                    let starts_upper = name.chars().next().map_or(false, |c| c.is_uppercase());
                    if starts_upper {
                        effects.insert(EffectId::new(name));
                    } else {
                        tail = Some(self.alloc_named_row_var(&name));
                        break;
                    }
                } else {
                    return Err(ParseError::UnexpectedToken {
                        expected: "效应名或效应行变量".to_string(),
                        found: tok.token.clone(),
                        span: tok.span,
                    });
                }
            } else {
                return Err(ParseError::UnexpectedEof {
                    expected: "效应名或效应行变量".to_string(),
                });
            }

            if matches!(self.peek().map(|t| &t.token), Some(Token::Pipe)) {
                self.advance(); // consume '|'
                if let Some(tok) = self.peek() {
                    if let Token::Identifier(rv_name) = &tok.token {
                        let rv_name = rv_name.clone();
                        self.advance();
                        tail = Some(self.alloc_named_row_var(&rv_name));
                        break;
                    } else {
                        return Err(ParseError::UnexpectedToken {
                            expected: "效应行变量".to_string(),
                            found: tok.token.clone(),
                            span: tok.span,
                        });
                    }
                } else {
                    return Err(ParseError::UnexpectedEof {
                        expected: "效应行变量".to_string(),
                    });
                }
            }

            if matches!(self.peek().map(|t| &t.token), Some(Token::Comma)) {
                if angle_bracketed {
                    self.advance();
                    continue;
                }
                let next_tok = self.tokens.get(self.position + 1).map(|t| &t.token);
                let after_next = self.tokens.get(self.position + 2).map(|t| &t.token);
                let should_continue = match next_tok {
                    Some(Token::Identifier(next_id)) => {
                        let is_param_with_colon = matches!(after_next, Some(Token::Colon));
                        let starts_upper =
                            next_id.chars().next().map_or(false, |c| c.is_uppercase());
                        !is_param_with_colon
                            && (starts_upper
                                || !matches!(
                                    after_next,
                                    Some(Token::RightParen | Token::Comma)
                                ))
                    }
                    _ => false,
                };
                if should_continue {
                    self.advance(); // consume ','
                    continue;
                }
            }
            break;
        }

        if angle_bracketed {
            self.consume_generic_gt()?;
        }

        Ok(Some(EffectRow { effects, tail }))
    }

    /// 消费泛型闭合 `>`，自动拆分嵌套泛型产生的 `>>` (`Token::ShiftRightSym`)
    fn consume_generic_gt(&mut self) -> Result<(), ParseError> {
        if self.pending_gt > 0 {
            self.pending_gt -= 1;
            return Ok(());
        }
        if let Some(tok) = self.peek() {
            match &tok.token {
                Token::Greater => {
                    self.advance();
                    Ok(())
                }
                Token::ShiftRightSym => {
                    self.advance();
                    self.pending_gt += 1;
                    Ok(())
                }
                _ => Err(ParseError::UnexpectedToken {
                    expected: "'>'".to_string(),
                    found: tok.token.clone(),
                    span: tok.span,
                }),
            }
        } else {
            Err(ParseError::UnexpectedEof {
                expected: "'>'".to_string(),
            })
        }
    }

    /// 解析字段类型名，支持引用类型和泛型类型语法
    pub(crate) fn parse_field_type_name(&mut self) -> Result<Type, ParseError> {
        self.parse_type_expression()
    }

    /// 解析类型表达式，支持函数类型语法 T -> R 和 (T1, T2) -> R [with Eff]
    /// 右结合递归：number -> number -> number 解析为 number -> (number -> number)
    pub(crate) fn parse_type_expression(&mut self) -> Result<Type, ParseError> {
        self.enter_recursion()?;
        let res = self.parse_type_expression_inner();
        self.exit_recursion();
        res
    }

    fn parse_type_expression_inner(&mut self) -> Result<Type, ParseError> {
        let base_type = self.parse_base_type()?;

        if self.pending_gt == 0 {
            if let Some(token) = self.peek() {
                if matches!(token.token, Token::Arrow) {
                    self.advance(); // consume '->'
                    let return_type = self.parse_type_expression()?;
                    let effects = self
                        .parse_optional_effect_row()?
                        .unwrap_or_else(EffectRow::empty);
                    return Ok(Type::function_with_effects(
                        vec![base_type],
                        return_type,
                        effects,
                    ));
                }
            }
        }

        Ok(base_type)
    }

    /// 解析基础类型：标识符类型、引用类型、数组类型 `[T]`、泛型类型、括号类型、底类型 `!`/`never`
    fn parse_base_type(&mut self) -> Result<Type, ParseError> {
        if let Some(token) = self.peek() {
            match &token.token {
                Token::LogicalNot => {
                    self.advance(); // consume '!'
                    Ok(Type::Never)
                }
                Token::LeftBracket => {
                    // 数组类型: [T]
                    self.advance(); // consume '['
                    let elem_type = self.parse_type_expression()?;
                    self.expect_token(Token::RightBracket)?;
                    Ok(Type::array(elem_type))
                }
                Token::Ampersand => {
                    self.advance(); // consume '&'
                    let inner_type = self.parse_base_type()?;
                    Ok(Type::reference(inner_type))
                }
                Token::LogicalAnd => {
                    // 双重引用类型 `&&T`（词法器将连续两个 `&` 合并为 LogicalAnd）
                    self.advance(); // consume '&&'
                    let inner_type = self.parse_base_type()?;
                    Ok(Type::reference(Type::reference(inner_type)))
                }
                Token::LeftParen => {
                    self.advance(); // consume '('
                    let mut types = Vec::new();
                    if !matches!(self.peek().map(|t| &t.token), Some(Token::RightParen)) {
                        types.push(self.parse_type_expression()?);
                        while matches!(self.peek().map(|t| &t.token), Some(Token::Comma)) {
                            self.advance(); // consume ','
                            types.push(self.parse_type_expression()?);
                        }
                    }
                    self.expect_token(Token::RightParen)?;

                    if self.pending_gt == 0 {
                        if let Some(next_token) = self.peek() {
                            if matches!(next_token.token, Token::Arrow) {
                                self.advance(); // consume '->'
                                let return_type = self.parse_type_expression()?;
                                let effects = self
                                    .parse_optional_effect_row()?
                                    .unwrap_or_else(EffectRow::empty);
                                return Ok(Type::function_with_effects(
                                    types,
                                    return_type,
                                    effects,
                                ));
                            }
                        }
                    }

                    if types.is_empty() {
                        Ok(Type::Unit)
                    } else if types.len() == 1 {
                        Ok(types.into_iter().next().unwrap())
                    } else {
                        Ok(Type::Tuple(types))
                    }
                }
                Token::Identifier(type_name) => {
                    let type_name = type_name.clone();
                    self.advance();

                    // fn 关键字：函数类型 fn(params) -> return_type [with Eff]
                    if type_name == "fn" {
                        if let Some(next) = self.peek() {
                            if matches!(next.token, Token::LeftParen) {
                                self.advance(); // consume '('
                                let mut param_types = Vec::new();
                                if !matches!(self.peek().map(|t| &t.token), Some(Token::RightParen)) {
                                    param_types.push(self.parse_type_expression()?);
                                    while matches!(self.peek().map(|t| &t.token), Some(Token::Comma)) {
                                        self.advance(); // consume ','
                                        param_types.push(self.parse_type_expression()?);
                                    }
                                }
                                self.expect_token(Token::RightParen)?;

                                let return_type = if let Some(arrow) = self.peek() {
                                    if matches!(arrow.token, Token::Arrow) {
                                        self.advance(); // consume '->'
                                        self.parse_type_expression()?
                                    } else {
                                        Type::Unit
                                    }
                                } else {
                                    Type::Unit
                                };

                                let effects = self
                                    .parse_optional_effect_row()?
                                    .unwrap_or_else(EffectRow::empty);
                                return Ok(Type::Function {
                                    params: param_types,
                                    return_type: Box::new(return_type),
                                    effects,
                                });
                            }
                        }
                        return Ok(Type::Unknown);
                    }

                    // 检查是否有泛型参数（支持 `Box<Option<number>>` 自动拆分 `>>`）
                    if self.pending_gt == 0
                        && matches!(self.peek().map(|t| &t.token), Some(Token::Less))
                    {
                        self.advance(); // consume '<'

                        let mut generic_args = Vec::new();

                        loop {
                            let arg_type = self.parse_type_expression()?;
                            generic_args.push(arg_type);

                            if self.pending_gt > 0 {
                                self.pending_gt -= 1;
                                break;
                            } else if let Some(comma_token) = self.peek() {
                                if matches!(comma_token.token, Token::Comma) {
                                    self.advance(); // consume ','
                                    continue;
                                } else if matches!(
                                    comma_token.token,
                                    Token::Greater | Token::ShiftRightSym
                                ) {
                                    self.consume_generic_gt()?;
                                    break;
                                } else {
                                    return Err(ParseError::UnexpectedToken {
                                        expected: "',' or '>'".to_string(),
                                        found: comma_token.token.clone(),
                                        span: comma_token.span,
                                    });
                                }
                            } else {
                                return Err(ParseError::UnexpectedEof {
                                    expected: "'>'".to_string(),
                                });
                            }
                        }

                        match type_name.as_str() {
                            "Option" => {
                                if generic_args.len() == 1 {
                                    Ok(Type::option(generic_args[0].clone()))
                                } else {
                                    Ok(Type::Unknown)
                                }
                            }
                            "Result" => {
                                if generic_args.len() == 2 {
                                    Ok(Type::result(
                                        generic_args[0].clone(),
                                        generic_args[1].clone(),
                                    ))
                                } else {
                                    Ok(Type::Unknown)
                                }
                            }
                            "Tensor" => {
                                if !generic_args.is_empty() {
                                    let ndim = if generic_args.len() >= 2 { 0 } else { 1 };
                                    Ok(Type::Tensor {
                                        dtype: Box::new(generic_args[0].clone()),
                                        ndim,
                                    })
                                } else {
                                    Ok(Type::Unknown)
                                }
                            }
                            "Tile" => {
                                if !generic_args.is_empty() {
                                    Ok(Type::Tile {
                                        dtype: Box::new(generic_args[0].clone()),
                                        rows: 0,
                                        cols: 0,
                                    })
                                } else {
                                    Ok(Type::Unknown)
                                }
                            }
                            "SharedMem" => {
                                if !generic_args.is_empty() {
                                    Ok(Type::SharedMem {
                                        dtype: Box::new(generic_args[0].clone()),
                                        len: 0,
                                    })
                                } else {
                                    Ok(Type::Unknown)
                                }
                            }
                            _ => Ok(Type::Generic {
                                name: type_name.clone(),
                                args: generic_args,
                            }),
                        }
                    } else {
                        Ok(Self::type_name_to_type(&type_name))
                    }
                }
                _ => Err(ParseError::UnexpectedToken {
                    expected: "type name".to_string(),
                    found: token.token.clone(),
                    span: token.span,
                }),
            }
        } else {
            Err(ParseError::UnexpectedEof {
                expected: "type name".to_string(),
            })
        }
    }

    /// 将类型名称字符串转换为 Type enum
    fn type_name_to_type(name: &str) -> Type {
        match name {
            "number" => Type::Number,
            "char" => Type::Number,
            "string" => Type::string(),
            "unit" => Type::Unit,
            "never" => Type::Never,
            "bool" => Type::bool(),
            "i8" => Type::Int(IntKind::I8),
            "i16" => Type::Int(IntKind::I16),
            "i32" => Type::Int(IntKind::I32),
            "i64" => Type::Int(IntKind::I64),
            "u8" => Type::Int(IntKind::U8),
            "u16" => Type::Int(IntKind::U16),
            "u32" => Type::Int(IntKind::U32),
            "u64" => Type::Int(IntKind::U64),
            "usize" => Type::Int(IntKind::USize),
            "f16" => Type::Float(FloatKind::F16),
            "bf16" => Type::Float(FloatKind::BF16),
            "f32" => Type::Float(FloatKind::F32),
            "f64" => Type::Float(FloatKind::F64),
            _ => Type::struct_type(name.to_string(), vec![]),
        }
    }

    /// 检查接下来的token是否看起来像struct字面量
    /// 通过向前看来判断 { 后面是否跟着 identifier: value 模式
    pub(crate) fn is_likely_struct_literal(&self) -> bool {
        // 向前看，跳过当前的 '{'
        if self.position + 1 < self.tokens.len() {
            // 检查 { 后面的第一个token
            if let Some(first_token) = self.tokens.get(self.position + 1) {
                match &first_token.token {
                    Token::Identifier(_) => {
                        // 如果第一个token是标识符，检查它后面是否是 ':'
                        if self.position + 2 < self.tokens.len() {
                            if let Some(second_token) = self.tokens.get(self.position + 2) {
                                matches!(second_token.token, Token::Colon)
                            } else {
                                false
                            }
                        } else {
                            false
                        }
                    }
                    Token::RightBrace => {
                        // 空的 {} 也可能是struct字面量
                        true
                    }
                    _ => {
                        // 其他token（如 _、数字、match等）不是struct字面量
                        false
                    }
                }
            } else {
                false
            }
        } else {
            false
        }
    }

    /// 解析可选的泛型类型参数：<T> 或 <T, E>
    fn parse_type_params(&mut self) -> Result<Vec<String>, ParseError> {
        if let Some(token) = self.peek() {
            if matches!(token.token, Token::Less) {
                self.advance(); // consume '<'

                let mut params = Vec::new();
                loop {
                    if let Some(token) = self.peek() {
                        if let Token::Identifier(name) = &token.token {
                            // 类型参数名必须是大写字母开头的标识符
                            params.push(name.clone());
                            self.advance();
                        } else {
                            return Err(ParseError::UnexpectedToken {
                                expected: "type parameter name".to_string(),
                                found: token.token.clone(),
                                span: token.span,
                            });
                        }
                    } else {
                        return Err(ParseError::UnexpectedEof {
                            expected: "type parameter name".to_string(),
                        });
                    }

                    if let Some(token) = self.peek() {
                        if matches!(token.token, Token::Comma) {
                            self.advance(); // consume ','
                            continue;
                        } else if matches!(token.token, Token::Greater) {
                            self.advance(); // consume '>'
                            break;
                        } else {
                            return Err(ParseError::UnexpectedToken {
                                expected: "',' or '>'".to_string(),
                                found: token.token.clone(),
                                span: token.span,
                            });
                        }
                    } else {
                        return Err(ParseError::UnexpectedEof {
                            expected: "',' or '>'".to_string(),
                        });
                    }
                }
                Ok(params)
            } else {
                Ok(vec![])
            }
        } else {
            Ok(vec![])
        }
    }
}
