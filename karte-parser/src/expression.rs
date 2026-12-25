//! 表达式解析模块
//!
//! 本模块负责解析所有类型的表达式，包括：
//! - 赋值表达式
//! - 逻辑运算表达式（&&, ||）
//! - 比较运算表达式（==, !=, <, >, <=, >=）
//! - 算术运算表达式（+, -, *, /）
//! - 一元运算表达式（+, -, !, &, *）
//! - 主表达式（数字、标识符、lambda、括号表达式等）
//! - 控制流表达式（if, while, match）
//! - 复合表达式（函数调用、字段访问、数组下标等）
//!
//! ## 运算符优先级（从低到高）
//! 1. 赋值 (=)
//! 2. 逻辑或 (||)
//! 3. 逻辑与 (&&)
//! 4. 比较 (==, !=, <, >, <=, >=)
//! 5. 加减 (+, -)
//! 6. 乘除 (*, /)
//! 7. 一元运算 (+, -, !, &, *, box, free, arc, retain, release, len)
//! 8. 后缀运算（函数调用、字段访问、数组下标）
//! 9. 主表达式（字面量、标识符、括号表达式等）

use karte_common::memory::OwnershipKind;
use karte_diagnostics::Span;
use karte_hir::{BinaryOperator, Expr, UnaryOperator};
use karte_lexer::Token;

use crate::types::ParseError;
use crate::Parser;

impl<'a> Parser<'a> {
    // expression = assignment
    pub(crate) fn parse_expression(&mut self) -> Result<Expr, ParseError> {
        self.enter_recursion()?;
        let res = self.parse_assignment();
        self.exit_recursion();
        res
    }

    // assignment = logical_or (('=' | '+=' | '-=' | '*=' | '/=' | '%=' | 'bitand=' | 'bitor=' | 'bitxor=' | 'shl=' | 'shr=') assignment)?
    pub(crate) fn parse_assignment(&mut self) -> Result<Expr, ParseError> {
        let expr = self.parse_logical_or()?;

        // 检测复合赋值运算符（单 token: += -= *= /=）
        let compound_op = if let Some(token) = self.peek() {
            match &token.token {
                Token::PlusEqual => Some(BinaryOperator::Add),
                Token::MinusEqual => Some(BinaryOperator::Subtract),
                Token::StarEqual => Some(BinaryOperator::Multiply),
                Token::SlashEqual => Some(BinaryOperator::Divide),
                Token::PercentEqual => Some(BinaryOperator::Modulo),
                Token::AmpersandEqual => Some(BinaryOperator::BitAnd),
                Token::PipeEqual => Some(BinaryOperator::BitOr),
                Token::CaretEqual => Some(BinaryOperator::BitXor),
                Token::ShiftLeftEqual => Some(BinaryOperator::ShiftLeft),
                Token::ShiftRightEqual => Some(BinaryOperator::ShiftRight),
                _ => {
                    // 双 token 复合赋值：bitand= bitor= bitxor= shl= shr=
                    // 需要 lookahead 一个 token
                    let tok = &token.token;
                    let next_tok = self.tokens.get(self.position + 1).map(|t| &t.token);
                    match (tok, next_tok) {
                        (Token::BitAnd, Some(Token::Equal)) => Some(BinaryOperator::BitAnd),
                        (Token::BitOr, Some(Token::Equal)) => Some(BinaryOperator::BitOr),
                        (Token::BitXor, Some(Token::Equal)) => Some(BinaryOperator::BitXor),
                        (Token::ShiftLeft, Some(Token::Equal))
                        | (Token::ShiftLeftSym, Some(Token::Equal)) => {
                            Some(BinaryOperator::ShiftLeft)
                        }
                        (Token::ShiftRight, Some(Token::Equal))
                        | (Token::ShiftRightSym, Some(Token::Equal)) => {
                            Some(BinaryOperator::ShiftRight)
                        }
                        _ => None,
                    }
                }
            }
        } else {
            None
        };

        if let Some(op) = compound_op {
            let span_start = expr.span().start;
            // 判断是单 token 还是双 token 复合赋值
            let is_single_token = matches!(
                self.peek().map(|t| &t.token),
                Some(
                    Token::PlusEqual
                        | Token::MinusEqual
                        | Token::StarEqual
                        | Token::SlashEqual
                        | Token::PercentEqual
                        | Token::AmpersandEqual
                        | Token::PipeEqual
                        | Token::CaretEqual
                        | Token::ShiftLeftEqual
                        | Token::ShiftRightEqual
                )
            );

            if is_single_token {
                self.advance(); // 消费 += 等
            } else {
                self.advance(); // 消费 bitand 等
                self.advance(); // 消费 =
            }

            let right = self.parse_assignment()?; // 右结合
            let span = Span::new(span_start, right.span().end);
            let target = expr.clone();
            // 复合赋值展开为 target = target op right
            let value = Expr::BinaryOp {
                left: Box::new(target.clone()),
                op,
                right: Box::new(right),
                span,
            };
            return Ok(Expr::Assignment {
                target: Box::new(target),
                value: Box::new(value),
                span,
            });
        }

        // 普通赋值
        if let Some(token) = self.peek() {
            if matches!(token.token, Token::Equal) {
                self.advance(); // consume '='
                let value = self.parse_assignment()?; // 右结合
                let span = Span::new(expr.span().start, value.span().end);
                return Ok(Expr::Assignment {
                    target: Box::new(expr),
                    value: Box::new(value),
                    span,
                });
            }
        }

        Ok(expr)
    }

    // logical_or = logical_and ('||' logical_and)*
    pub(crate) fn parse_logical_or(&mut self) -> Result<Expr, ParseError> {
        let mut left = self.parse_logical_and()?;

        while let Some(token) = self.peek() {
            if matches!(token.token, Token::LogicalOr) {
                self.advance();
                let right = self.parse_logical_and()?;
                let span = Span::new(left.span().start, right.span().end);
                left = Expr::BinaryOp {
                    left: Box::new(left),
                    op: BinaryOperator::LogicalOr,
                    right: Box::new(right),
                    span,
                };
            } else {
                break;
            }
        }

        Ok(left)
    }

    // logical_and = comparison ('&&' comparison)*
    pub(crate) fn parse_logical_and(&mut self) -> Result<Expr, ParseError> {
        let mut left = self.parse_comparison()?;

        while let Some(token) = self.peek() {
            if matches!(token.token, Token::LogicalAnd) {
                self.advance();
                let right = self.parse_comparison()?;
                let span = Span::new(left.span().start, right.span().end);
                left = Expr::BinaryOp {
                    left: Box::new(left),
                    op: BinaryOperator::LogicalAnd,
                    right: Box::new(right),
                    span,
                };
            } else {
                break;
            }
        }

        Ok(left)
    }

    // comparison = additive (('==' | '>=' | '<=' | '>' | '<') additive)*
    pub(crate) fn parse_comparison(&mut self) -> Result<Expr, ParseError> {
        let mut left = self.parse_bitwise_or()?;

        while let Some(token) = self.peek() {
            match token.token {
                Token::EqualEqual => {
                    self.advance();
                    let right = self.parse_bitwise_or()?;
                    let span = Span::new(left.span().start, right.span().end);
                    left = Expr::BinaryOp {
                        left: Box::new(left),
                        op: BinaryOperator::Equal,
                        right: Box::new(right),
                        span,
                    };
                }
                Token::NotEqual => {
                    self.advance();
                    let right = self.parse_bitwise_or()?;
                    let span = Span::new(left.span().start, right.span().end);
                    left = Expr::BinaryOp {
                        left: Box::new(left),
                        op: BinaryOperator::NotEqual,
                        right: Box::new(right),
                        span,
                    };
                }
                Token::GreaterEqual => {
                    self.advance();
                    let right = self.parse_bitwise_or()?;
                    let span = Span::new(left.span().start, right.span().end);
                    left = Expr::BinaryOp {
                        left: Box::new(left),
                        op: BinaryOperator::GreaterEqual,
                        right: Box::new(right),
                        span,
                    };
                }
                Token::LessEqual => {
                    self.advance();
                    let right = self.parse_bitwise_or()?;
                    let span = Span::new(left.span().start, right.span().end);
                    left = Expr::BinaryOp {
                        left: Box::new(left),
                        op: BinaryOperator::LessEqual,
                        right: Box::new(right),
                        span,
                    };
                }
                Token::Greater => {
                    self.advance();
                    let right = self.parse_bitwise_or()?;
                    let span = Span::new(left.span().start, right.span().end);
                    left = Expr::BinaryOp {
                        left: Box::new(left),
                        op: BinaryOperator::Greater,
                        right: Box::new(right),
                        span,
                    };
                }
                Token::Less => {
                    self.advance();
                    let right = self.parse_bitwise_or()?;
                    let span = Span::new(left.span().start, right.span().end);
                    left = Expr::BinaryOp {
                        left: Box::new(left),
                        op: BinaryOperator::Less,
                        right: Box::new(right),
                        span,
                    };
                }
                _ => break,
            }
        }

        Ok(left)
    }

    // bitwise_or = bitwise_xor ((bitor | |) bitwise_xor)*
    // 注意：需要排除 bitor= 复合赋值的情况
    pub(crate) fn parse_bitwise_or(&mut self) -> Result<Expr, ParseError> {
        let mut left = self.parse_bitwise_xor()?;
        while let Some(token) = self.peek() {
            if token.token == Token::BitOr || token.token == Token::Pipe {
                // BitOr 关键字形式需要排除 bitor= 复合赋值
                // Pipe 符号形式不需要排除，因为 |= 已经是单 Token PipeEqual
                if token.token == Token::BitOr {
                    if let Some(next) = self.tokens.get(self.position + 1) {
                        if matches!(next.token, Token::Equal) {
                            break; // 交给 parse_assignment 处理
                        }
                    }
                }
                self.advance();
                let right = self.parse_bitwise_xor()?;
                let span = Span::new(left.span().start, right.span().end);
                left = Expr::BinaryOp {
                    left: Box::new(left),
                    op: BinaryOperator::BitOr,
                    right: Box::new(right),
                    span,
                };
            } else {
                break;
            }
        }
        Ok(left)
    }

    // bitwise_xor = bitwise_and ((bitxor | ^) bitwise_and)*
    // 注意：需要排除 bitxor= 复合赋值的情况
    pub(crate) fn parse_bitwise_xor(&mut self) -> Result<Expr, ParseError> {
        let mut left = self.parse_bitwise_and()?;
        while let Some(token) = self.peek() {
            if token.token == Token::BitXor || token.token == Token::Caret {
                // BitXor 关键字形式需要排除 bitxor= 复合赋值
                // Caret 符号形式不需要排除，因为 ^= 已经是单 Token CaretEqual
                if token.token == Token::BitXor {
                    if let Some(next) = self.tokens.get(self.position + 1) {
                        if matches!(next.token, Token::Equal) {
                            break; // 交给 parse_assignment 处理
                        }
                    }
                }
                self.advance();
                let right = self.parse_bitwise_and()?;
                let span = Span::new(left.span().start, right.span().end);
                left = Expr::BinaryOp {
                    left: Box::new(left),
                    op: BinaryOperator::BitXor,
                    right: Box::new(right),
                    span,
                };
            } else {
                break;
            }
        }
        Ok(left)
    }

    // bitwise_and = shift ((bitand | &) shift)*
    // 注意：需要排除 bitand= 复合赋值的情况
    pub(crate) fn parse_bitwise_and(&mut self) -> Result<Expr, ParseError> {
        let mut left = self.parse_shift()?;
        while let Some(token) = self.peek() {
            if token.token == Token::BitAnd || token.token == Token::Ampersand {
                // BitAnd 关键字形式需要排除 bitand= 复合赋值
                // Ampersand 符号形式不需要排除，因为 &= 已经是单 Token AmpersandEqual
                if token.token == Token::BitAnd {
                    if let Some(next) = self.tokens.get(self.position + 1) {
                        if matches!(next.token, Token::Equal) {
                            break; // 交给 parse_assignment 处理
                        }
                    }
                }
                self.advance();
                let right = self.parse_shift()?;
                let span = Span::new(left.span().start, right.span().end);
                left = Expr::BinaryOp {
                    left: Box::new(left),
                    op: BinaryOperator::BitAnd,
                    right: Box::new(right),
                    span,
                };
            } else {
                break;
            }
        }
        Ok(left)
    }

    // shift = additive ((shl | shr | << | >>) additive)*
    // 注意：需要排除 shl= / shr= 复合赋值的情况
    pub(crate) fn parse_shift(&mut self) -> Result<Expr, ParseError> {
        let mut left = self.parse_additive()?;
        while let Some(token) = self.peek() {
            match token.token {
                Token::ShiftLeft | Token::ShiftLeftSym => {
                    // 检查是否为 shl= 复合赋值（仅关键字形式）
                    if token.token == Token::ShiftLeft {
                        if let Some(next) = self.tokens.get(self.position + 1) {
                            if matches!(next.token, Token::Equal) {
                                break; // 交给 parse_assignment 处理
                            }
                        }
                    }
                    self.advance();
                    let right = self.parse_additive()?;
                    let span = Span::new(left.span().start, right.span().end);
                    left = Expr::BinaryOp {
                        left: Box::new(left),
                        op: BinaryOperator::ShiftLeft,
                        right: Box::new(right),
                        span,
                    };
                }
                Token::ShiftRight | Token::ShiftRightSym => {
                    // 检查是否为 shr= 复合赋值（仅关键字形式）
                    if token.token == Token::ShiftRight {
                        if let Some(next) = self.tokens.get(self.position + 1) {
                            if matches!(next.token, Token::Equal) {
                                break; // 交给 parse_assignment 处理
                            }
                        }
                    }
                    self.advance();
                    let right = self.parse_additive()?;
                    let span = Span::new(left.span().start, right.span().end);
                    left = Expr::BinaryOp {
                        left: Box::new(left),
                        op: BinaryOperator::ShiftRight,
                        right: Box::new(right),
                        span,
                    };
                }
                _ => break,
            }
        }
        Ok(left)
    }

    // additive = term (('+' | '-') term)*
    pub(crate) fn parse_additive(&mut self) -> Result<Expr, ParseError> {
        let mut left = self.parse_term()?;

        while let Some(token) = self.peek() {
            match token.token {
                Token::Plus => {
                    self.advance();
                    let right = self.parse_term()?;
                    let span = Span::new(left.span().start, right.span().end);
                    left = Expr::BinaryOp {
                        left: Box::new(left),
                        op: BinaryOperator::Add,
                        right: Box::new(right),
                        span,
                    };
                }
                Token::Minus => {
                    self.advance();
                    let right = self.parse_term()?;
                    let span = Span::new(left.span().start, right.span().end);
                    left = Expr::BinaryOp {
                        left: Box::new(left),
                        op: BinaryOperator::Subtract,
                        right: Box::new(right),
                        span,
                    };
                }
                _ => break,
            }
        }

        Ok(left)
    }

    // term = factor (('*' | '/') factor)*
    pub(crate) fn parse_term(&mut self) -> Result<Expr, ParseError> {
        let mut left = self.parse_factor()?;

        while let Some(token) = self.peek() {
            match token.token {
                Token::Multiply => {
                    self.advance();
                    let right = self.parse_factor()?;
                    let span = Span::new(left.span().start, right.span().end);
                    left = Expr::BinaryOp {
                        left: Box::new(left),
                        op: BinaryOperator::Multiply,
                        right: Box::new(right),
                        span,
                    };
                }
                Token::Divide => {
                    self.advance();
                    let right = self.parse_factor()?;
                    let span = Span::new(left.span().start, right.span().end);
                    left = Expr::BinaryOp {
                        left: Box::new(left),
                        op: BinaryOperator::Divide,
                        right: Box::new(right),
                        span,
                    };
                }
                Token::Percent => {
                    self.advance();
                    let right = self.parse_factor()?;
                    let span = Span::new(left.span().start, right.span().end);
                    left = Expr::BinaryOp {
                        left: Box::new(left),
                        op: BinaryOperator::Modulo,
                        right: Box::new(right),
                        span,
                    };
                }
                _ => break,
            }
        }

        Ok(left)
    }

    // factor = ('+' | '-' | '&' | '*' | '!' | 'box' | 'free')? primary
    pub(crate) fn parse_factor(&mut self) -> Result<Expr, ParseError> {
        self.enter_recursion()?;
        let res = self.parse_factor_inner();
        self.exit_recursion();
        res
    }

    fn parse_factor_inner(&mut self) -> Result<Expr, ParseError> {
        if let Some(token) = self.peek() {
            if let Token::Identifier(name) = &token.token {
                if name == "box" {
                    let start_span = token.span;
                    self.advance(); // consume 'box'
                    let value = self.parse_factor()?;
                    let span = Span::new(start_span.start, value.span().end);
                    return Ok(Expr::HeapAllocate {
                        value: Box::new(value),
                        ownership: OwnershipKind::Manual,
                        span,
                    });
                } else if name == "arc" {
                    let start_span = token.span;
                    self.advance(); // consume 'arc'
                    let value = self.parse_factor()?;
                    let span = Span::new(start_span.start, value.span().end);
                    return Ok(Expr::HeapAllocate {
                        value: Box::new(value),
                        ownership: OwnershipKind::RefCounted,
                        span,
                    });
                } else if name == "free" {
                    let start_span = token.span;
                    self.advance(); // consume 'free'
                    let pointer = self.parse_factor()?;
                    let span = Span::new(start_span.start, pointer.span().end);
                    return Ok(Expr::HeapFree {
                        pointer: Box::new(pointer),
                        span,
                    });
                } else if name == "retain" {
                    let start_span = token.span;
                    self.advance();
                    let pointer = self.parse_factor()?;
                    let span = Span::new(start_span.start, pointer.span().end);
                    return Ok(Expr::Retain {
                        pointer: Box::new(pointer),
                        span,
                    });
                } else if name == "release" {
                    let start_span = token.span;
                    self.advance();
                    let pointer = self.parse_factor()?;
                    let span = Span::new(start_span.start, pointer.span().end);
                    return Ok(Expr::Release {
                        pointer: Box::new(pointer),
                        span,
                    });
                }
            }

            // bitnot 一元运算符（支持 bitnot 关键字和 ~ 符号）
            if token.token == Token::BitNot || token.token == Token::Tilde {
                let start_span = token.span;
                self.advance();
                let operand = self.parse_factor()?;
                let span = Span::new(start_span.start, operand.span().end);
                return Ok(Expr::UnaryOp {
                    op: UnaryOperator::BitNot,
                    operand: Box::new(operand),
                    span,
                });
            }

            match token.token {
                Token::Plus => {
                    let op_span = token.span;
                    self.advance();
                    let operand = self.parse_factor()?;
                    let span = Span::new(op_span.start, operand.span().end);
                    Ok(Expr::UnaryOp {
                        op: UnaryOperator::Plus,
                        operand: Box::new(operand),
                        span,
                    })
                }
                Token::Minus => {
                    let op_span = token.span;
                    self.advance();
                    let operand = self.parse_factor()?;
                    let span = Span::new(op_span.start, operand.span().end);
                    Ok(Expr::UnaryOp {
                        op: UnaryOperator::Minus,
                        operand: Box::new(operand),
                        span,
                    })
                }
                Token::LogicalNot => {
                    let op_span = token.span;
                    self.advance();
                    let operand = self.parse_factor()?;
                    let span = Span::new(op_span.start, operand.span().end);
                    Ok(Expr::UnaryOp {
                        op: UnaryOperator::LogicalNot,
                        operand: Box::new(operand),
                        span,
                    })
                }
                Token::Ampersand => {
                    let op_span = token.span;
                    self.advance();
                    let expr = self.parse_factor()?;
                    let span = Span::new(op_span.start, expr.span().end);
                    Ok(Expr::Reference {
                        expr: Box::new(expr),
                        span,
                    })
                }
                Token::LogicalAnd => {
                    // 前缀位置的 `&&x` 是双重引用 `&(&x)`（词法器将连续两个 `&` 合并为 LogicalAnd）
                    let op_span = token.span;
                    self.advance();
                    let inner = self.parse_factor()?;
                    let inner_span = Span::new(op_span.start.saturating_add(1), inner.span().end);
                    let first_ref = Expr::Reference {
                        expr: Box::new(inner),
                        span: inner_span,
                    };
                    let outer_span = Span::new(op_span.start, first_ref.span().end);
                    Ok(Expr::Reference {
                        expr: Box::new(first_ref),
                        span: outer_span,
                    })
                }
                Token::Multiply => {
                    let op_span = token.span;
                    self.advance();
                    let expr = self.parse_factor()?;
                    let span = Span::new(op_span.start, expr.span().end);
                    Ok(Expr::Dereference {
                        expr: Box::new(expr),
                        span,
                    })
                }
                _ => self.parse_primary(),
            }
        } else {
            Err(ParseError::UnexpectedEof {
                expected: "表达式".to_string(),
            })
        }
    }

    /// 在 `parse_primary` 中解析内建调用主表达式（位于后缀链循环之前，确保
    /// `trim(s).len()`、`to_string(42)[0]`、`abs(x) as f64`、`-abs(x)` 等都能正常链式解析）
    fn try_parse_builtin_primary(&mut self) -> Option<Result<Expr, ParseError>> {
        let token = self.peek()?;
        match &token.token {
            Token::UnsafeLoad | Token::UnsafeLoad8 | Token::UnsafeLoad32 => {
                let byte_size = match &token.token {
                    Token::UnsafeLoad => 8,
                    Token::UnsafeLoad8 => 1,
                    Token::UnsafeLoad32 => 4,
                    _ => unreachable!(),
                };
                let start_span = token.span;
                self.advance();
                Some((|| {
                    self.expect_token(Token::LeftParen)?;
                    let addr = self.parse_expression()?;
                    self.expect_token(Token::RightParen)?;
                    let span = Span::new(start_span.start, self.current_span().end);
                    Ok(Expr::UnsafeLoad {
                        addr: Box::new(addr),
                        byte_size,
                        span,
                    })
                })())
            }
            Token::UnsafeStore | Token::UnsafeStore8 | Token::UnsafeStore32 => {
                let byte_size = match &token.token {
                    Token::UnsafeStore => 8,
                    Token::UnsafeStore8 => 1,
                    Token::UnsafeStore32 => 4,
                    _ => unreachable!(),
                };
                let start_span = token.span;
                self.advance();
                Some((|| {
                    self.expect_token(Token::LeftParen)?;
                    let addr = self.parse_expression()?;
                    self.expect_token(Token::Comma)?;
                    let value = self.parse_expression()?;
                    self.expect_token(Token::RightParen)?;
                    let span = Span::new(start_span.start, self.current_span().end);
                    Ok(Expr::UnsafeStore {
                        addr: Box::new(addr),
                        value: Box::new(value),
                        byte_size,
                        span,
                    })
                })())
            }
            Token::RuntimeHeapBase
            | Token::RuntimeHeapLimit
            | Token::RuntimeStackBottom
            | Token::RuntimeStackTop
            | Token::RuntimeVmSp => {
                let name = match &token.token {
                    Token::RuntimeHeapBase => "heap_base",
                    Token::RuntimeHeapLimit => "heap_limit",
                    Token::RuntimeStackBottom => "stack_bottom",
                    Token::RuntimeStackTop => "stack_top",
                    Token::RuntimeVmSp => "vm_sp",
                    _ => unreachable!(),
                };
                let start_span = token.span;
                self.advance();
                Some((|| {
                    self.expect_token(Token::LeftParen)?;
                    self.expect_token(Token::RightParen)?;
                    let span = Span::new(start_span.start, self.current_span().end);
                    Ok(Expr::RuntimeGlobal {
                        name: name.to_string(),
                        span,
                    })
                })())
            }
            Token::GcPushRegs | Token::GcPopRegs => {
                let is_push = matches!(&token.token, Token::GcPushRegs);
                let start_span = token.span;
                self.advance();
                Some((|| {
                    self.expect_token(Token::LeftParen)?;
                    self.expect_token(Token::RightParen)?;
                    let span = Span::new(start_span.start, self.current_span().end);
                    Ok(Expr::GcRegOp { is_push, span })
                })())
            }
            Token::Identifier(name) => {
                let next_is_lparen = self
                    .tokens
                    .get(self.position + 1)
                    .map_or(false, |t| matches!(t.token, Token::LeftParen));
                if !next_is_lparen {
                    return None;
                }
                let start_span = token.span;
                let builtin_name = name.clone();
                match builtin_name.as_str() {
                    "len" | "abs" | "to_string" | "char_to_string" | "trim" => {
                        self.advance(); // consume name
                        self.advance(); // consume '('
                        Some((|| {
                            let arg = self.parse_expression()?;
                            self.expect_token(Token::RightParen)?;
                            let span = Span::new(start_span.start, self.current_span().end);
                            Ok(match builtin_name.as_str() {
                                "len" => Expr::ArrayLen {
                                    array: Box::new(arg),
                                    span,
                                },
                                "abs" => Expr::Abs {
                                    value: Box::new(arg),
                                    span,
                                },
                                "to_string" => Expr::ToString {
                                    expr: Box::new(arg),
                                    span,
                                },
                                "char_to_string" => Expr::CharToString {
                                    expr: Box::new(arg),
                                    span,
                                },
                                "trim" => Expr::Trim {
                                    string: Box::new(arg),
                                    span,
                                },
                                _ => unreachable!(),
                            })
                        })())
                    }
                    "min" | "max" | "str_index" | "char_at" | "str_contains" | "split_count" => {
                        self.advance();
                        self.advance();
                        Some((|| {
                            let arg1 = self.parse_expression()?;
                            self.expect_token(Token::Comma)?;
                            let arg2 = self.parse_expression()?;
                            self.expect_token(Token::RightParen)?;
                            let span = Span::new(start_span.start, self.current_span().end);
                            Ok(match builtin_name.as_str() {
                                "min" => Expr::Min {
                                    left: Box::new(arg1),
                                    right: Box::new(arg2),
                                    span,
                                },
                                "max" => Expr::Max {
                                    left: Box::new(arg1),
                                    right: Box::new(arg2),
                                    span,
                                },
                                "str_index" => Expr::StrIndex {
                                    string: Box::new(arg1),
                                    index: Box::new(arg2),
                                    span,
                                },
                                "char_at" => Expr::CharAt {
                                    string: Box::new(arg1),
                                    index: Box::new(arg2),
                                    span,
                                },
                                "str_contains" => Expr::StrContains {
                                    string: Box::new(arg1),
                                    char_code: Box::new(arg2),
                                    span,
                                },
                                "split_count" => Expr::SplitCount {
                                    string: Box::new(arg1),
                                    separator: Box::new(arg2),
                                    span,
                                },
                                _ => unreachable!(),
                            })
                        })())
                    }
                    "clamp" | "substring" => {
                        self.advance();
                        self.advance();
                        Some((|| {
                            let arg1 = self.parse_expression()?;
                            self.expect_token(Token::Comma)?;
                            let arg2 = self.parse_expression()?;
                            self.expect_token(Token::Comma)?;
                            let arg3 = self.parse_expression()?;
                            self.expect_token(Token::RightParen)?;
                            let span = Span::new(start_span.start, self.current_span().end);
                            Ok(match builtin_name.as_str() {
                                "clamp" => Expr::Clamp {
                                    value: Box::new(arg1),
                                    min_val: Box::new(arg2),
                                    max_val: Box::new(arg3),
                                    span,
                                },
                                "substring" => Expr::Substring {
                                    string: Box::new(arg1),
                                    start: Box::new(arg2),
                                    length: Box::new(arg3),
                                    span,
                                },
                                _ => unreachable!(),
                            })
                        })())
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }

    // primary = NUMBER | FLOAT | BUILTIN_CALL | IDENTIFIER | 关键字(perform/resume/handle) | LAMBDA | '(' expression ')' | function_call
    pub(crate) fn parse_primary(&mut self) -> Result<Expr, ParseError> {
        let mut was_parenthesized = false;
        let mut expr = if let Some(builtin_res) = self.try_parse_builtin_primary() {
            builtin_res
        } else if let Some(token) = self.peek() {
            match &token.token {
                Token::Number(value) => {
                    let value = *value;
                    let span = token.span;
                    self.advance();
                    Ok(Expr::Number { value, span })
                }
                Token::FloatLiteral(bits) => {
                    let value = f64::from_bits(*bits as u64);
                    let span = token.span;
                    self.advance();
                    Ok(Expr::Float { value, span })
                }
                Token::CharLiteral(value) => {
                    let value = *value;
                    let span = token.span;
                    self.advance();
                    Ok(Expr::Number { value, span })
                }
                Token::StringLiteral(value) => {
                    let value = value.clone();
                    let span = token.span;
                    self.advance();
                    Ok(Expr::StringLiteral { value, span })
                }
                Token::KwPerform => {
                    let span = token.span;
                    self.advance(); // consume 'perform'

                    // 检查具名效应操作调用：`perform Ask.get_config()` / `perform Fail.raise("err")`
                    let is_named_perform = matches!(
                        (
                            self.tokens.get(self.position).map(|t| &t.token),
                            self.tokens.get(self.position + 1).map(|t| &t.token),
                            self.tokens.get(self.position + 2).map(|t| &t.token),
                            self.tokens.get(self.position + 3).map(|t| &t.token),
                        ),
                        (
                            Some(Token::Identifier(_)),
                            Some(Token::Dot),
                            Some(Token::Identifier(_)),
                            Some(Token::LeftParen),
                        )
                    );

                    if is_named_perform {
                        let effect_name = match &self.peek().unwrap().token {
                            Token::Identifier(n) => n.clone(),
                            _ => unreachable!(),
                        };
                        self.advance(); // consume effect_name
                        self.advance(); // consume '.'
                        let op_name = match &self.peek().unwrap().token {
                            Token::Identifier(n) => n.clone(),
                            _ => unreachable!(),
                        };
                        self.advance(); // consume op_name
                        self.advance(); // consume '('

                        let mut args = Vec::new();
                        if !matches!(self.peek().map(|t| &t.token), Some(Token::RightParen)) {
                            args.push(self.parse_expression()?);
                            while matches!(self.peek().map(|t| &t.token), Some(Token::Comma)) {
                                self.advance();
                                if matches!(self.peek().map(|t| &t.token), Some(Token::RightParen))
                                {
                                    break;
                                }
                                args.push(self.parse_expression()?);
                            }
                        }

                        if let Some(tok) = self.peek() {
                            if matches!(tok.token, Token::RightParen) {
                                let end_span = tok.span;
                                self.advance();
                                Ok(Expr::EffectPerformNamed {
                                    effect_name,
                                    op_name,
                                    args,
                                    span: Span::new(span.start, end_span.end),
                                })
                            } else {
                                Err(ParseError::UnexpectedToken {
                                    expected: "')'".to_string(),
                                    found: tok.token.clone(),
                                    span: tok.span,
                                })
                            }
                        } else {
                            Err(ParseError::UnexpectedEof {
                                expected: "')'".to_string(),
                            })
                        }
                    } else {
                        // 遗留整数/标识符标签语法：perform tag(payload)
                        let tag_expr = if let Some(tok) = self.peek() {
                            match &tok.token {
                                Token::Identifier(name) => {
                                    let name2 = name.clone();
                                    let s = tok.span;
                                    self.advance();
                                    Expr::Identifier {
                                        name: name2,
                                        span: s,
                                    }
                                }
                                Token::Number(n) => {
                                    let s = tok.span;
                                    let v = *n;
                                    self.advance();
                                    Expr::Number { value: v, span: s }
                                }
                                _ => {
                                    // 回退到通用表达式（可能仍会吞括号为调用，但覆盖常见用例）
                                    self.parse_expression()?
                                }
                            }
                        } else {
                            return Err(ParseError::UnexpectedEof {
                                expected: "tag 表达式".to_string(),
                            });
                        };
                        if let Some(tok) = self.peek() {
                            if matches!(tok.token, Token::LeftParen) {
                                self.advance();
                            } else {
                                return Err(ParseError::UnexpectedToken {
                                    expected: "'('".to_string(),
                                    found: tok.token.clone(),
                                    span: tok.span,
                                });
                            }
                        } else {
                            return Err(ParseError::UnexpectedEof {
                                expected: "'('".to_string(),
                            });
                        }
                        let payload_opt = if let Some(tok) = self.peek() {
                            if matches!(tok.token, Token::RightParen) {
                                None
                            } else {
                                Some(self.parse_expression()?)
                            }
                        } else {
                            return Err(ParseError::UnexpectedEof {
                                expected: ")".to_string(),
                            });
                        };
                        if let Some(tok) = self.peek() {
                            if matches!(tok.token, Token::RightParen) {
                                let end_span = tok.span;
                                self.advance();
                                let full_span = Span::new(span.start, end_span.end);
                                Ok(Expr::EffectPerform {
                                    tag: Box::new(tag_expr),
                                    payload: Box::new(
                                        payload_opt.unwrap_or(Expr::Unit { span: end_span }),
                                    ),
                                    span: full_span,
                                })
                            } else {
                                Err(ParseError::UnexpectedToken {
                                    expected: ")".to_string(),
                                    found: tok.token.clone(),
                                    span: tok.span,
                                })
                            }
                        } else {
                            Err(ParseError::UnexpectedEof {
                                expected: ")".to_string(),
                            })
                        }
                    }
                }
                Token::KwResume => {
                    let span = token.span;
                    self.advance(); // consume 'resume'
                    if let Some(tok) = self.peek() {
                        if matches!(tok.token, Token::LeftParen) {
                            self.advance();
                        } else {
                            return Err(ParseError::UnexpectedToken {
                                expected: "'('".to_string(),
                                found: tok.token.clone(),
                                span: tok.span,
                            });
                        }
                    } else {
                        return Err(ParseError::UnexpectedEof {
                            expected: "'('".to_string(),
                        });
                    }
                    let value_expr = self.parse_expression()?;
                    if let Some(tok) = self.peek() {
                        if matches!(tok.token, Token::RightParen) {
                            let end_span = tok.span;
                            self.advance();
                            let full_span = Span::new(span.start, end_span.end);
                            Ok(Expr::EffectResume {
                                value: Box::new(value_expr),
                                span: full_span,
                            })
                        } else {
                            Err(ParseError::UnexpectedToken {
                                expected: ")".to_string(),
                                found: tok.token.clone(),
                                span: tok.span,
                            })
                        }
                    } else {
                        Err(ParseError::UnexpectedEof {
                            expected: ")".to_string(),
                        })
                    }
                }
                Token::KwHandle => {
                    let span = token.span;
                    self.advance(); // consume 'handle'
                    if self.is_legacy_handle() {
                        // 遗留语法：`handle tag(param) { handler } in body`
                        let tag_expr = if let Some(tok) = self.peek() {
                            match &tok.token {
                                Token::Identifier(name) => {
                                    let s = tok.span;
                                    let name2 = name.clone();
                                    self.advance();
                                    Expr::Identifier {
                                        name: name2,
                                        span: s,
                                    }
                                }
                                Token::Number(n) => {
                                    let s = tok.span;
                                    let v = *n;
                                    self.advance();
                                    Expr::Number { value: v, span: s }
                                }
                                _ => self.parse_expression()?,
                            }
                        } else {
                            return Err(ParseError::UnexpectedEof {
                                expected: "tag 表达式".to_string(),
                            });
                        };
                        if let Some(tok) = self.peek() {
                            if matches!(tok.token, Token::LeftParen) {
                                self.advance();
                            } else {
                                return Err(ParseError::UnexpectedToken {
                                    expected: "'('".to_string(),
                                    found: tok.token.clone(),
                                    span: tok.span,
                                });
                            }
                        } else {
                            return Err(ParseError::UnexpectedEof {
                                expected: "'('".to_string(),
                            });
                        }
                        let param_name = if let Some(tok) = self.peek() {
                            if let Token::Identifier(s) = &tok.token {
                                let s2 = s.clone();
                                self.advance();
                                s2
                            } else {
                                return Err(ParseError::UnexpectedToken {
                                    expected: "标识符".to_string(),
                                    found: tok.token.clone(),
                                    span: tok.span,
                                });
                            }
                        } else {
                            return Err(ParseError::UnexpectedEof {
                                expected: "标识符".to_string(),
                            });
                        };
                        if let Some(tok) = self.peek() {
                            if matches!(tok.token, Token::RightParen) {
                                self.advance();
                            } else {
                                return Err(ParseError::UnexpectedToken {
                                    expected: ")".to_string(),
                                    found: tok.token.clone(),
                                    span: tok.span,
                                });
                            }
                        } else {
                            return Err(ParseError::UnexpectedEof {
                                expected: ")".to_string(),
                            });
                        }
                        if let Some(tok) = self.peek() {
                            if matches!(tok.token, Token::LeftBrace) {
                                self.advance();
                            } else {
                                return Err(ParseError::UnexpectedToken {
                                    expected: "'{'".to_string(),
                                    found: tok.token.clone(),
                                    span: tok.span,
                                });
                            }
                        } else {
                            return Err(ParseError::UnexpectedEof {
                                expected: "'{'".to_string(),
                            });
                        }
                        let handler_expr = self.parse_expression()?;
                        if let Some(tok) = self.peek() {
                            if matches!(tok.token, Token::RightBrace) {
                                self.advance();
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
                        }
                        if let Some(tok) = self.peek() {
                            match &tok.token {
                                Token::KwIn => {
                                    self.advance();
                                }
                                Token::Identifier(id) if id == "in" => {
                                    self.advance();
                                }
                                _ => {
                                    return Err(ParseError::UnexpectedToken {
                                        expected: "in".to_string(),
                                        found: tok.token.clone(),
                                        span: tok.span,
                                    });
                                }
                            }
                        } else {
                            return Err(ParseError::UnexpectedEof {
                                expected: "in".to_string(),
                            });
                        }
                        let body_expr = self.parse_expression()?;
                        let full_span = Span::new(span.start, body_expr.span().end);
                        Ok(Expr::EffectHandle {
                            tag: Box::new(tag_expr),
                            param: param_name,
                            handler: Box::new(handler_expr),
                            body: Box::new(body_expr),
                            span: full_span,
                        })
                    } else {
                        // 结构化语法：`handle body_expr { Ask.get_config() => resume("val"), return(v) => v }`
                        self.parse_structured_handle(span)
                    }
                }
                Token::Identifier(name) => {
                    let name = name.clone();
                    let span = token.span;
                    self.advance();

                    // 检查是否为布尔字面量
                    if name == "true" {
                        Ok(Expr::Boolean { value: true, span })
                    } else if name == "false" {
                        Ok(Expr::Boolean { value: false, span })
                    } else if name == "match" {
                        // 回退并解析match表达式
                        self.position -= 1;
                        self.parse_match()
                    } else if name == "if" {
                        // 回退并解析if表达式
                        self.position -= 1;
                        self.parse_if()
                    } else if name == "while" {
                        // 回退并解析while表达式
                        self.position -= 1;
                        self.parse_while()
                    } else if let Some(module_access) =
                        self.try_parse_module_symbol_access(&name, span)
                    {
                        Ok(module_access)
                    } else {
                        // 检查是否为限定构造器 TypeName::Constructor
                        if let Some(next_token) = self.peek() {
                            if matches!(next_token.token, Token::DoubleColon) {
                                self.advance(); // consume '::'

                                // 期望构造器名
                                if let Some(constructor_token) = self.peek() {
                                    if let Token::Identifier(constructor_name) =
                                        &constructor_token.token
                                    {
                                        let constructor_name = constructor_name.clone();
                                        let constructor_span = constructor_token.span;
                                        self.advance();

                                        // 检查是否有参数
                                        if let Some(arg_token) = self.peek() {
                                            if matches!(arg_token.token, Token::LeftParen) {
                                                self.advance(); // consume '('
                                                let mut args = Vec::new();
                                                if let Some(peeked) = self.peek() {
                                                    if !matches!(peeked.token, Token::RightParen) {
                                                        args.push(self.parse_expression()?);
                                                        while let Some(next) = self.peek() {
                                                            if matches!(next.token, Token::Comma) {
                                                                self.advance();
                                                                args.push(self.parse_expression()?);
                                                            } else {
                                                                break;
                                                            }
                                                        }
                                                    }
                                                } else {
                                                    return Err(ParseError::UnexpectedEof {
                                                        expected: "表达式或 ')'".to_string(),
                                                    });
                                                };

                                                if let Some(close_token) = self.peek() {
                                                    if matches!(
                                                        close_token.token,
                                                        Token::RightParen
                                                    ) {
                                                        let end_span = close_token.span;
                                                        self.advance(); // consume ')'
                                                        let full_span =
                                                            Span::new(span.start, end_span.end);
                                                        Ok(Expr::QualifiedConstructor {
                                                            type_name: name,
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
                                                // 无参数限定构造器
                                                let full_span =
                                                    Span::new(span.start, constructor_span.end);
                                                Ok(Expr::QualifiedConstructor {
                                                    type_name: name,
                                                    constructor_name,
                                                    args: vec![],
                                                    span: full_span,
                                                })
                                            }
                                        } else {
                                            // 无参数限定构造器
                                            let full_span =
                                                Span::new(span.start, constructor_span.end);
                                            Ok(Expr::QualifiedConstructor {
                                                type_name: name,
                                                constructor_name,
                                                args: vec![],
                                                span: full_span,
                                            })
                                        }
                                    } else {
                                        Err(ParseError::UnexpectedToken {
                                            expected: "构造器名".to_string(),
                                            found: constructor_token.token.clone(),
                                            span: constructor_token.span,
                                        })
                                    }
                                } else {
                                    Err(ParseError::UnexpectedEof {
                                        expected: "构造器名".to_string(),
                                    })
                                }
                            } else if matches!(next_token.token, Token::LeftParen)
                                && self.is_constructor(&name)
                            {
                                // 只有已知构造器才处理构造器调用 Constructor(arg, ...)
                                self.advance(); // consume '('
                                let mut args = Vec::new();
                                if let Some(peeked) = self.peek() {
                                    if !matches!(peeked.token, Token::RightParen) {
                                        args.push(self.parse_expression()?);
                                        while let Some(next) = self.peek() {
                                            if matches!(next.token, Token::Comma) {
                                                self.advance();
                                                args.push(self.parse_expression()?);
                                            } else {
                                                break;
                                            }
                                        }
                                    }
                                };

                                if let Some(token) = self.peek() {
                                    if matches!(token.token, Token::RightParen) {
                                        let end_span = token.span;
                                        self.advance(); // consume ')'
                                        let full_span = Span::new(span.start, end_span.end);
                                        Ok(Expr::Constructor {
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
                            } else if matches!(next_token.token, Token::LeftBrace) {
                                // 检查是否是结构体字面量
                                // 我们需要向前看一些token来确定这是struct字面量还是其他东西
                                if self.is_likely_struct_literal() {
                                    // 结构体字面量: StructName { field1: value1, field2: value2 }
                                    self.advance(); // consume '{'

                                    let mut fields = Vec::new();

                                    // 解析字段初始化列表
                                    while let Some(token) = self.peek() {
                                        if matches!(token.token, Token::RightBrace) {
                                            break;
                                        }

                                        // 解析字段名
                                        let field_name = if let Token::Identifier(field_name) =
                                            &token.token
                                        {
                                            let field_name = field_name.clone();
                                            let field_span = token.span;
                                            self.advance();

                                            // 期望 ':'
                                            if let Some(colon_token) = self.peek() {
                                                if matches!(colon_token.token, Token::Colon) {
                                                    self.advance(); // consume ':'

                                                    // 解析字段值
                                                    let field_value = self.parse_expression()?;

                                                    karte_hir::ast::FieldInit {
                                                        name: field_name,
                                                        value: field_value,
                                                        span: field_span,
                                                    }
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
                                                    expected: "',' or '}'".to_string(),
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
                                            self.advance(); // consume '}'
                                            let full_span = Span::new(span.start, end_span.end);
                                            Ok(Expr::StructLiteral {
                                                name,
                                                fields,
                                                span: full_span,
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
                                } else {
                                    // 不是struct字面量，作为普通标识符处理
                                    if self.is_constructor(&name) {
                                        Ok(Expr::Constructor {
                                            name,
                                            args: vec![],
                                            span,
                                        })
                                    } else {
                                        Ok(Expr::Identifier { name, span })
                                    }
                                }
                            } else {
                                // 检查是否为已知的无参数构造器
                                if self.is_constructor(&name) {
                                    Ok(Expr::Constructor {
                                        name,
                                        args: vec![],
                                        span,
                                    })
                                } else {
                                    Ok(Expr::Identifier { name, span })
                                }
                            }
                        } else {
                            // 检查是否为已知的无参数构造器
                            if self.is_constructor(&name) {
                                Ok(Expr::Constructor {
                                    name,
                                    args: vec![],
                                    span,
                                })
                            } else {
                                Ok(Expr::Identifier { name, span })
                            }
                        }
                    }
                }
                Token::KwFor => {
                    self.parse_for_in()
                }
                Token::KwBreak => {
                    let span = token.span;
                    self.advance();
                    Ok(Expr::Break { span })
                }
                Token::KwContinue => {
                    let span = token.span;
                    self.advance();
                    Ok(Expr::Continue { span })
                }
                Token::KwReturn => {
                    let start_span = token.span;
                    self.advance();
                    // return 后面可以跟表达式，也可以没有
                    let value = if let Some(tok) = self.peek() {
                        // 检查下一个 token 是否可以开始一个表达式
                        match &tok.token {
                            Token::RightBrace | Token::Semicolon | Token::Comma => None,
                            _ => Some(Box::new(self.parse_expression()?)),
                        }
                    } else {
                        None
                    };
                    let end_span = if let Some(v) = &value {
                        v.span()
                    } else {
                        start_span
                    };
                    Ok(Expr::Return {
                        value,
                        span: Span::new(start_span.start, end_span.end),
                    })
                }
                Token::Pipe => {
                    // 解析lambda表达式: |param1, param2| body
                    self.parse_lambda()
                }
                Token::LogicalOr => {
                    // 解析空参数lambda表达式: || body
                    self.parse_lambda_no_params()
                }
                Token::LeftParen => {
                    let start_span = token.span;
                    self.advance(); // consume '('
                    // 空括号 `()` 解析为 Unit 字面量
                    if let Some(next) = self.peek() {
                        if matches!(next.token, Token::RightParen) {
                            let end_span = next.span;
                            self.advance(); // consume ')'
                            Ok(Expr::Unit {
                                span: Span::new(start_span.start, end_span.end),
                            })
                        } else {
                            let first_expr = self.parse_expression()?;

                            if let Some(token) = self.peek() {
                                if matches!(token.token, Token::RightParen) {
                                    // 单表达式 + ')' → 括号分组；标记 was_parenthesized 以阻止 UFCS 误改写 `(s.cb)(42)`
                                    self.advance(); // consume ')'
                                    was_parenthesized = true;
                                    Ok(first_expr)
                                } else if matches!(token.token, Token::Comma) {
                                    // 逗号 → 元组字面量
                                    let tuple_start = first_expr.span();
                                    self.advance(); // consume ','
                                    let mut elements = vec![first_expr];
                                    loop {
                                        let elem = self.parse_expression()?;
                                        elements.push(elem);
                                        if let Some(tok) = self.peek() {
                                            if matches!(tok.token, Token::Comma) {
                                                self.advance(); // consume ','
                                            } else if matches!(tok.token, Token::RightParen) {
                                                self.advance(); // consume ')'
                                                break;
                                            } else {
                                                return Err(ParseError::UnexpectedToken {
                                                    expected: "',' or ')'".to_string(),
                                                    found: tok.token.clone(),
                                                    span: tok.span,
                                                });
                                            }
                                        } else {
                                            return Err(ParseError::UnexpectedEof {
                                                expected: "',' or ')'".to_string(),
                                            });
                                        }
                                    }
                                    let end_span = elements.last().unwrap().span();
                                    let span = Span::new(tuple_start.start, end_span.end);
                                    Ok(Expr::TupleLiteral { elements, span })
                                } else {
                                    Err(ParseError::UnexpectedToken {
                                        expected: "',' or ')'".to_string(),
                                        found: token.token.clone(),
                                        span: token.span,
                                    })
                                }
                            } else {
                                Err(ParseError::UnexpectedEof {
                                    expected: "',' or ')'".to_string(),
                                })
                            }
                        }
                    } else {
                        Err(ParseError::UnexpectedEof {
                            expected: "表达式或 ')'".to_string(),
                        })
                    }
                }
                Token::LeftBrace => self.parse_block_expression(),
                Token::LogicalNot => {
                    // 处理连续的否定操作符，如 !!true, !!!false
                    self.parse_factor()
                }
                Token::LeftBracket => {
                    let start_span = token.span;
                    self.advance(); // consume '['
                    let mut elements = Vec::new();

                    loop {
                        if let Some(next) = self.peek() {
                            if matches!(next.token, Token::RightBracket) {
                                break;
                            }
                        } else {
                            return Err(ParseError::UnexpectedEof {
                                expected: "']'".to_string(),
                            });
                        }

                        elements.push(self.parse_expression()?);

                        if let Some(next) = self.peek() {
                            if matches!(next.token, Token::Comma) {
                                self.advance();
                            } else if matches!(next.token, Token::RightBracket) {
                                break;
                            } else {
                                return Err(ParseError::UnexpectedToken {
                                    expected: "',' or ']'".to_string(),
                                    found: next.token.clone(),
                                    span: next.span,
                                });
                            }
                        }
                    }

                    if let Some(end_token) = self.peek() {
                        if matches!(end_token.token, Token::RightBracket) {
                            let end_span = end_token.span;
                            self.advance(); // consume ']'
                            let span = Span::new(start_span.start, end_span.end);
                            Ok(Expr::ArrayLiteral { elements, span })
                        } else {
                            Err(ParseError::UnexpectedToken {
                                expected: "']'".to_string(),
                                found: end_token.token.clone(),
                                span: end_token.span,
                            })
                        }
                    } else {
                        Err(ParseError::UnexpectedEof {
                            expected: "']'".to_string(),
                        })
                    }
                }
                _ => Err(ParseError::UnexpectedToken {
                    expected: "number, identifier, lambda, '{', or '('".to_string(),
                    found: token.token.clone(),
                    span: token.span,
                }),
            }
        } else {
            Err(ParseError::UnexpectedEof {
                expected: "数字、标识符、lambda 或 '('".to_string(),
            })
        }?;

        // 处理调用 / 下标 / 字段访问的后缀操作
        loop {
            let mut progressed = false;
            if let Some(token) = self.peek() {
                match token.token {
                    Token::LeftParen => {
                        progressed = true;
                        self.advance(); // consume '('
                        let mut args = Vec::new();

                        if let Some(next) = self.peek() {
                            if !matches!(next.token, Token::RightParen) {
                                args.push(self.parse_expression()?);
                                while let Some(next) = self.peek() {
                                    if matches!(next.token, Token::Comma) {
                                        self.advance();
                                        args.push(self.parse_expression()?);
                                    } else {
                                        break;
                                    }
                                }
                            }
                        }

                        if let Some(next) = self.peek() {
                            if matches!(next.token, Token::RightParen) {
                                let end_span = next.span;
                                self.advance();

                                // 方法调用解糖：obj.method(args) → method(obj, args)
                                // 但加括号的 `(s.cb)(args)` 表示调用字段中存储的函数值，不执行 UFCS 解糖
                                if !was_parenthesized {
                                    if let Expr::FieldAccess {
                                        object,
                                        field,
                                        span: field_span,
                                    } = &expr
                                    {
                                        let mut method_args = vec![object.as_ref().clone()];
                                        method_args.extend(args.iter().cloned());
                                        let call_span = Span::new(field_span.start, end_span.end);
                                        expr = Expr::FunctionCall {
                                            function: Box::new(Expr::Identifier {
                                                name: field.clone(),
                                                span: *field_span,
                                            }),
                                            args: method_args,
                                            span: call_span,
                                        };
                                    } else {
                                        let span = Span::new(expr.span().start, end_span.end);
                                        expr = Expr::FunctionCall {
                                            function: Box::new(expr),
                                            args,
                                            span,
                                        };
                                    }
                                } else {
                                    let span = Span::new(expr.span().start, end_span.end);
                                    expr = Expr::FunctionCall {
                                        function: Box::new(expr),
                                        args,
                                        span,
                                    };
                                }
                                was_parenthesized = false;
                            } else {
                                return Err(ParseError::UnexpectedToken {
                                    expected: "')'".to_string(),
                                    found: next.token.clone(),
                                    span: next.span,
                                });
                            }
                        } else {
                            return Err(ParseError::UnexpectedEof {
                                expected: "')'".to_string(),
                            });
                        }
                    }
                    Token::LeftBracket => {
                        progressed = true;
                        was_parenthesized = false;
                        self.advance(); // consume '['
                        let index_expr = self.parse_expression()?;
                        if let Some(close) = self.peek() {
                            if matches!(close.token, Token::RightBracket) {
                                let end_span = close.span;
                                self.advance();
                                let span = Span::new(expr.span().start, end_span.end);
                                expr = Expr::Index {
                                    array: Box::new(expr),
                                    index: Box::new(index_expr),
                                    span,
                                };
                            } else {
                                return Err(ParseError::UnexpectedToken {
                                    expected: "']'".to_string(),
                                    found: close.token.clone(),
                                    span: close.span,
                                });
                            }
                        } else {
                            return Err(ParseError::UnexpectedEof {
                                expected: "']'".to_string(),
                            });
                        }
                    }
                    Token::Dot => {
                        progressed = true;
                        was_parenthesized = false;
                        self.advance(); // consume '.'
                        if let Some(field_token) = self.peek() {
                            if let Token::Identifier(field_name) = &field_token.token {
                                let field_name = field_name.clone();
                                let end_span = field_token.span;
                                self.advance();
                                let span = Span::new(expr.span().start, end_span.end);
                                expr = Expr::FieldAccess {
                                    object: Box::new(expr),
                                    field: field_name,
                                    span,
                                };
                            } else if let Token::Number(n) = &field_token.token {
                                // 数字索引 → 元组访问 t.0, t.1
                                if *n >= 0 {
                                    let index = *n as usize;
                                    let end_span = field_token.span;
                                    self.advance();
                                    let span = Span::new(expr.span().start, end_span.end);
                                    expr = Expr::TupleAccess {
                                        object: Box::new(expr),
                                        index,
                                        span,
                                    };
                                } else {
                                    return Err(ParseError::UnexpectedToken {
                                        expected: "非负元组索引".to_string(),
                                        found: field_token.token.clone(),
                                        span: field_token.span,
                                    });
                                }
                            } else {
                                return Err(ParseError::UnexpectedToken {
                                    expected: "字段名或元组索引".to_string(),
                                    found: field_token.token.clone(),
                                    span: field_token.span,
                                });
                            }
                        } else {
                            return Err(ParseError::UnexpectedEof {
                                expected: "字段名或元组索引".to_string(),
                            });
                        }
                    }
                    Token::Identifier(ref name) if name == "as" => {
                        progressed = true;
                        let start_span = expr.span();
                        self.advance(); // consume 'as'
                        let target_type = self.parse_type_expression()?;
                        let end_span = self.peek().map(|t| t.span).unwrap_or(start_span);
                        let span = Span::new(start_span.start, end_span.end);
                        expr = Expr::TypeCast {
                            expr: Box::new(expr),
                            target_type,
                            span,
                        };
                    }
                    _ => {}
                }
            }

            if !progressed {
                break;
            }
        }

        Ok(expr)
    }

    /// 前瞻判断当前 `handle` 是否为遗留语法 `handle tag(param) { handler } in body`
    fn is_legacy_handle(&self) -> bool {
        let p = self.position;
        let matches_prefix = matches!(
            (
                self.tokens.get(p).map(|t| &t.token),
                self.tokens.get(p + 1).map(|t| &t.token),
                self.tokens.get(p + 2).map(|t| &t.token),
                self.tokens.get(p + 3).map(|t| &t.token),
                self.tokens.get(p + 4).map(|t| &t.token),
            ),
            (
                Some(Token::Number(_) | Token::Identifier(_)),
                Some(Token::LeftParen),
                Some(Token::Identifier(_)),
                Some(Token::RightParen),
                Some(Token::LeftBrace),
            )
        );
        if !matches_prefix {
            return false;
        }
        // 扫描匹配的 `{ ... }`，检查右大括号之后是否紧跟 `in`
        let mut depth = 0usize;
        let mut idx = p + 4;
        while let Some(tok) = self.tokens.get(idx) {
            match tok.token {
                Token::LeftBrace => depth += 1,
                Token::RightBrace => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return matches!(
                            self.tokens.get(idx + 1).map(|t| &t.token),
                            Some(Token::KwIn) | Some(Token::Identifier(_)) if match self.tokens.get(idx + 1).map(|t| &t.token) {
                                Some(Token::KwIn) => true,
                                Some(Token::Identifier(id)) => id == "in",
                                _ => false,
                            }
                        );
                    }
                }
                _ => {}
            }
            idx += 1;
        }
        false
    }

    /// 解析结构化 handle 表达式：
    /// `handle body_expr { Ask.get_config() => resume("val"), return(v) => v }`
    fn parse_structured_handle(&mut self, handle_span: Span) -> Result<Expr, ParseError> {
        let body = Box::new(self.parse_expression()?);
        self.expect_token(Token::LeftBrace)?;

        let mut arms = Vec::new();
        let mut return_clause = None;

        while let Some(tok) = self.peek() {
            if matches!(tok.token, Token::RightBrace) {
                break;
            }
            if matches!(tok.token, Token::Comma | Token::Semicolon) {
                self.advance();
                continue;
            }

            if matches!(tok.token, Token::KwReturn) {
                let rc_start = tok.span;
                self.advance(); // consume 'return'
                self.expect_token(Token::LeftParen)?;
                let param = if let Some(ptok) = self.peek() {
                    if let Token::Identifier(p) = &ptok.token {
                        let p = p.clone();
                        self.advance();
                        p
                    } else {
                        return Err(ParseError::UnexpectedToken {
                            expected: "return 子句参数名".to_string(),
                            found: ptok.token.clone(),
                            span: ptok.span,
                        });
                    }
                } else {
                    return Err(ParseError::UnexpectedEof {
                        expected: "return 子句参数名".to_string(),
                    });
                };
                self.expect_token(Token::RightParen)?;
                if matches!(
                    self.peek().map(|t| &t.token),
                    Some(Token::FatArrow | Token::Arrow)
                ) {
                    self.advance();
                } else if let Some(t) = self.peek() {
                    return Err(ParseError::UnexpectedToken {
                        expected: "'=>' 或 '->'".to_string(),
                        found: t.token.clone(),
                        span: t.span,
                    });
                } else {
                    return Err(ParseError::UnexpectedEof {
                        expected: "'=>'".to_string(),
                    });
                }
                let rc_body = self.parse_expression()?;
                let rc_end = rc_body.span();
                return_clause = Some(Box::new(karte_hir::EffectReturnClause {
                    param,
                    body: rc_body,
                    span: Span::new(rc_start.start, rc_end.end),
                }));
            } else {
                let arm_start = tok.span;
                let effect_name = if let Token::Identifier(n) = &tok.token {
                    let n = n.clone();
                    self.advance();
                    n
                } else {
                    return Err(ParseError::UnexpectedToken {
                        expected: "效应名或 'return'".to_string(),
                        found: tok.token.clone(),
                        span: tok.span,
                    });
                };
                self.expect_token(Token::Dot)?;
                let op_name = if let Some(op_tok) = self.peek() {
                    if let Token::Identifier(n) = &op_tok.token {
                        let n = n.clone();
                        self.advance();
                        n
                    } else {
                        return Err(ParseError::UnexpectedToken {
                            expected: "效应操作名".to_string(),
                            found: op_tok.token.clone(),
                            span: op_tok.span,
                        });
                    }
                } else {
                    return Err(ParseError::UnexpectedEof {
                        expected: "效应操作名".to_string(),
                    });
                };
                self.expect_token(Token::LeftParen)?;
                let mut params = Vec::new();
                while let Some(ptok) = self.peek() {
                    if matches!(ptok.token, Token::RightParen) {
                        break;
                    }
                    if let Token::Identifier(p) = &ptok.token {
                        params.push(p.clone());
                        self.advance();
                    } else if matches!(ptok.token, Token::Underscore) {
                        params.push("_".to_string());
                        self.advance();
                    } else {
                        return Err(ParseError::UnexpectedToken {
                            expected: "处理器参数名".to_string(),
                            found: ptok.token.clone(),
                            span: ptok.span,
                        });
                    }
                    if matches!(self.peek().map(|t| &t.token), Some(Token::Comma)) {
                        self.advance();
                    } else {
                        break;
                    }
                }
                self.expect_token(Token::RightParen)?;
                if matches!(
                    self.peek().map(|t| &t.token),
                    Some(Token::FatArrow | Token::Arrow)
                ) {
                    self.advance();
                } else if let Some(t) = self.peek() {
                    return Err(ParseError::UnexpectedToken {
                        expected: "'=>' 或 '->'".to_string(),
                        found: t.token.clone(),
                        span: t.span,
                    });
                } else {
                    return Err(ParseError::UnexpectedEof {
                        expected: "'=>'".to_string(),
                    });
                }
                let arm_body = self.parse_expression()?;
                let arm_end = arm_body.span();
                arms.push(karte_hir::EffectHandlerArm {
                    effect_name,
                    op_name,
                    params,
                    body: arm_body,
                    span: Span::new(arm_start.start, arm_end.end),
                });
            }

            if matches!(
                self.peek().map(|t| &t.token),
                Some(Token::Comma | Token::Semicolon)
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

        Ok(Expr::EffectHandleStructured {
            body,
            arms,
            return_clause,
            span: Span::new(handle_span.start, end_span.end),
        })
    }

    /// 解析match表达式: match expr { pattern1 -> expr1, pattern2 -> expr2, ... }
    pub(crate) fn parse_match(&mut self) -> Result<Expr, ParseError> {
        let start_span = self.peek().unwrap().span;
        self.advance(); // consume 'match'

        // 解析被匹配的表达式
        let expr = Box::new(self.parse_expression()?);

        // 期望 '{'
        if let Some(token) = self.peek() {
            if matches!(token.token, Token::LeftBrace) {
                self.advance(); // consume '{'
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

        // 解析match分支
        let mut arms = Vec::new();
        while let Some(token) = self.peek() {
            if matches!(token.token, Token::RightBrace) {
                break;
            }

            // 解析模式（支持 or-pattern: P1 | P2 | P3）
            let first_pattern = self.parse_pattern()?;
            let mut patterns = vec![first_pattern];
            while let Some(next_token) = self.peek() {
                if matches!(next_token.token, Token::Pipe) {
                    self.advance(); // consume '|'
                    patterns.push(self.parse_pattern()?);
                } else {
                    break;
                }
            }

            // 解析可选的 if 守卫表达式: Pattern if guard_expr => body
            let guard = if let Some(token) = self.peek() {
                if let Token::Identifier(name) = &token.token {
                    if name == "if" {
                        self.advance(); // consume 'if'
                        Some(Box::new(self.parse_expression()?))
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            };

            // 期望 '->' 或 '=>'（match arm 分隔符，向后兼容两种语法）
            if let Some(token) = self.peek() {
                if matches!(token.token, Token::Arrow | Token::FatArrow) {
                    self.advance(); // consume '->' or '=>'
                } else {
                    return Err(ParseError::UnexpectedToken {
                        expected: "'->' or '=>'".to_string(),
                        found: token.token.clone(),
                        span: token.span,
                    });
                }
            } else {
                return Err(ParseError::UnexpectedEof {
                    expected: "'->'".to_string(),
                });
            }

            // 解析分支体
            let body = self.parse_expression()?;
            let arm_span_start = patterns[0].span().start;
            let arm_span_end = body.span().end;

            // 为每个 pattern 创建一个 arm（共享 body 和 guard）
            for pattern in patterns {
                arms.push(karte_hir::MatchArm {
                    pattern,
                    body: body.clone(),
                    guard: guard.clone(),
                    span: Span::new(arm_span_start, arm_span_end),
                });
            }

            // 检查是否有更多分支
            if let Some(token) = self.peek() {
                if matches!(token.token, Token::Comma) {
                    self.advance(); // consume ','
                } else if matches!(token.token, Token::RightBrace) {
                    break;
                } else {
                    // 尝试无逗号分隔符继续解析
                    // 如果下一个 token 看起来像是 match arm 的开始（模式），则继续
                    // 否则报错
                    let looks_like_arm_start = matches!(token.token,
                        Token::Identifier(_)
                        | Token::Number(_)
                        | Token::FloatLiteral(_)
                        | Token::StringLiteral(_)
                        | Token::CharLiteral(_)
                        | Token::LeftParen
                        | Token::Underscore
                        | Token::Minus
                    );
                    if looks_like_arm_start {
                        // 无逗号分隔符，继续解析下一个 arm
                    } else {
                        return Err(ParseError::UnexpectedToken {
                            expected: "',' or '}'".to_string(),
                            found: token.token.clone(),
                            span: token.span,
                        });
                    }
                }
            }
        }

        // 期望 '}'
        if let Some(token) = self.peek() {
            if matches!(token.token, Token::RightBrace) {
                let end_span = token.span;
                self.advance(); // consume '}'
                let span = Span::new(start_span.start, end_span.end);
                Ok(Expr::Match { expr, arms, span })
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

    /// 解析空参数lambda表达式: || body
    pub(crate) fn parse_lambda_no_params(&mut self) -> Result<Expr, ParseError> {
        let start_span = self.peek().unwrap().span;
        self.advance(); // consume '||'

        // 检查是否有返回类型标注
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

        // 解析lambda体
        let body = self.parse_expression()?;
        let end_span = body.span();
        let span = Span::new(start_span.start, end_span.end);

        Ok(Expr::Lambda {
            params: Vec::new(), // 空参数列表
            body: Box::new(body),
            return_type,
            inferred_type: None,
            span,
        })
    }

    /// 解析lambda表达式: |param1, param2| body 或 |param1: type1, param2: type2| body
    pub(crate) fn parse_lambda(&mut self) -> Result<Expr, ParseError> {
        let start_span = self.peek().unwrap().span;
        self.advance(); // consume first '|'

        let mut params = Vec::new();

        // 解析参数列表
        while let Some(token) = self.peek() {
            match &token.token {
                Token::Identifier(name) => {
                    let param_name = name.clone();
                    let param_span = token.span;
                    self.advance();

                    // 检查是否有类型注解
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

                    params.push(karte_hir::Parameter {
                        name: param_name,
                        type_annotation,
                        span: param_span,
                    });

                    // 检查是否有更多参数
                    if let Some(next_token) = self.peek() {
                        if matches!(next_token.token, Token::Comma) {
                            self.advance(); // consume ','
                            continue;
                        } else if matches!(next_token.token, Token::Pipe) {
                            break; // 结束参数列表
                        } else {
                            return Err(ParseError::UnexpectedToken {
                                expected: "',' or '|'".to_string(),
                                found: next_token.token.clone(),
                                span: next_token.span,
                            });
                        }
                    } else {
                        return Err(ParseError::UnexpectedEof {
                            expected: "'|'".to_string(),
                        });
                    }
                }
                Token::Pipe => {
                    break; // 空参数列表
                }
                _ => {
                    return Err(ParseError::UnexpectedToken {
                        expected: "parameter name or '|'".to_string(),
                        found: token.token.clone(),
                        span: token.span,
                    });
                }
            }
        }

        // 期望第二个'|'
        if let Some(token) = self.peek() {
            if matches!(token.token, Token::Pipe) {
                self.advance(); // consume second '|'
            } else {
                return Err(ParseError::UnexpectedToken {
                    expected: "'|'".to_string(),
                    found: token.token.clone(),
                    span: token.span,
                });
            }
        } else {
            return Err(ParseError::UnexpectedEof {
                expected: "'|'".to_string(),
            });
        }

        // 检查是否有返回类型标注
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

        // 解析lambda体
        let body = self.parse_expression()?;
        let end_span = body.span();
        let span = Span::new(start_span.start, end_span.end);

        Ok(Expr::Lambda {
            params,
            body: Box::new(body),
            return_type,
            inferred_type: None,
            span,
        })
    }

    /// 解析if表达式: if condition then branch else branch
    /// 也处理 if let 模式匹配: if let pattern = expr then branch else branch
    pub(crate) fn parse_if(&mut self) -> Result<Expr, ParseError> {
        let start_span = self.peek().unwrap().span;

        // 期望 'if'
        if let Some(token) = self.peek() {
            if let Token::Identifier(name) = &token.token {
                if name == "if" {
                    self.advance(); // consume 'if'
                } else {
                    return Err(ParseError::UnexpectedToken {
                        expected: "'if'".to_string(),
                        found: token.token.clone(),
                        span: token.span,
                    });
                }
            } else {
                return Err(ParseError::UnexpectedToken {
                    expected: "'if'".to_string(),
                    found: token.token.clone(),
                    span: token.span,
                });
            }
        } else {
            return Err(ParseError::UnexpectedEof {
                expected: "'if'".to_string(),
            });
        }

        // 检测 if let 语法
        if let Some(token) = self.peek() {
            if let Token::Identifier(name) = &token.token {
                if name == "let" {
                    return self.parse_if_let(start_span);
                }
            }
        }

        // 普通条件 if
        // 解析条件表达式
        let condition = self.parse_expression()?;

        // 期望 'then' 或 '{'
        if let Some(token) = self.peek() {
            if let Token::Identifier(name) = &token.token {
                if name == "then" {
                    self.advance(); // consume 'then'
                } else if matches!(token.token, Token::LeftBrace) {
                    // 允许 if condition { ... } 语法
                } else {
                    return Err(ParseError::UnexpectedToken {
                        expected: "'then' or '{'".to_string(),
                        found: token.token.clone(),
                        span: token.span,
                    });
                }
            } else if matches!(token.token, Token::LeftBrace) {
                // 允许 if condition { ... } 语法
            } else {
                return Err(ParseError::UnexpectedToken {
                    expected: "'then' or '{'".to_string(),
                    found: token.token.clone(),
                    span: token.span,
                });
            }
        } else {
            return Err(ParseError::UnexpectedEof {
                expected: "'then' or '{'".to_string(),
            });
        }

        // 解析then分支
        let then_branch = self.parse_expression()?;

        // 检查是否有else分支
        let else_branch = if let Some(token) = self.peek() {
            if let Token::Identifier(name) = &token.token {
                if name == "else" {
                    self.advance(); // consume 'else'
                    Some(Box::new(self.parse_expression()?))
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };

        let end_span = if let Some(else_branch) = &else_branch {
            else_branch.span()
        } else {
            then_branch.span()
        };

        let span = Span::new(start_span.start, end_span.end);
        Ok(Expr::If {
            condition: Box::new(condition),
            then_branch: Box::new(then_branch),
            else_branch,
            span,
        })
    }

    /// 解析 if let 模式匹配: if let pattern = expr then branch else branch
    /// 降糖为 match expr { pattern => branch, _ => else_branch }
    fn parse_if_let(&mut self, start_span: karte_diagnostics::Span) -> Result<Expr, ParseError> {
        self.advance(); // consume 'let'

        // 解析模式
        let pattern = self.parse_pattern()?;

        // 期望 '='
        if let Some(token) = self.peek() {
            if matches!(token.token, Token::Equal) {
                self.advance(); // consume '='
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

        // 解析被匹配的表达式
        let scrutinee = self.parse_expression()?;

        // 期望 'then' 或 '{'
        if let Some(token) = self.peek() {
            if let Token::Identifier(name) = &token.token {
                if name == "then" {
                    self.advance(); // consume 'then'
                } else if matches!(token.token, Token::LeftBrace) {
                    // 允许 if let ... { ... } 语法
                } else {
                    return Err(ParseError::UnexpectedToken {
                        expected: "'then' or '{'".to_string(),
                        found: token.token.clone(),
                        span: token.span,
                    });
                }
            } else if matches!(token.token, Token::LeftBrace) {
                // 允许 if let ... { ... } 语法
            } else {
                return Err(ParseError::UnexpectedToken {
                    expected: "'then' or '{'".to_string(),
                    found: token.token.clone(),
                    span: token.span,
                });
            }
        } else {
            return Err(ParseError::UnexpectedEof {
                expected: "'then' or '{'".to_string(),
            });
        }

        // 解析 then 分支
        let then_branch = self.parse_expression()?;

        // 检查是否有 else 分支
        let else_branch = if let Some(token) = self.peek() {
            if let Token::Identifier(name) = &token.token {
                if name == "else" {
                    self.advance(); // consume 'else'
                    Some(self.parse_expression()?)
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };

        // 降糖为 match 表达式
        let then_span = then_branch.span();
        let match_arms = if let Some(else_expr) = else_branch {
            let else_span = else_expr.span();
            vec![
                karte_hir::MatchArm {
                    pattern,
                    body: then_branch,
                    guard: None,
                    span: then_span,
                },
                karte_hir::MatchArm {
                    pattern: karte_hir::Pattern::Wildcard { span: else_span },
                    body: else_expr,
                    guard: None,
                    span: else_span,
                },
            ]
        } else {
            // 无 else 分支时降糖为 2 分支 match（补齐 `_ => ()`），确保穷尽性检查通过且整体返回 `()`
            let unit_span = Span::new(then_span.end, then_span.end);
            let wrapped_then = Expr::Block {
                statements: vec![karte_hir::Statement::Expression {
                    expr: then_branch,
                    span: then_span,
                }],
                final_expr: None,
                span: then_span,
            };
            vec![
                karte_hir::MatchArm {
                    pattern,
                    body: wrapped_then,
                    guard: None,
                    span: then_span,
                },
                karte_hir::MatchArm {
                    pattern: karte_hir::Pattern::Wildcard { span: unit_span },
                    body: Expr::Unit { span: unit_span },
                    guard: None,
                    span: unit_span,
                },
            ]
        };

        let end_span = match_arms.last().map(|a| a.span).unwrap_or(start_span);
        let span = Span::new(start_span.start, end_span.end);

        Ok(Expr::Match {
            expr: Box::new(scrutinee),
            arms: match_arms,
            span,
        })
    }

    /// 解析while表达式: while condition do body
    pub(crate) fn parse_while(&mut self) -> Result<Expr, ParseError> {
        let start_span = self.peek().unwrap().span;

        // 期望 'while'
        if let Some(token) = self.peek() {
            if let Token::Identifier(name) = &token.token {
                if name == "while" {
                    self.advance(); // consume 'while'
                } else {
                    return Err(ParseError::UnexpectedToken {
                        expected: "'while'".to_string(),
                        found: token.token.clone(),
                        span: token.span,
                    });
                }
            } else {
                return Err(ParseError::UnexpectedToken {
                    expected: "'while'".to_string(),
                    found: token.token.clone(),
                    span: token.span,
                });
            }
        } else {
            return Err(ParseError::UnexpectedEof {
                expected: "'while'".to_string(),
            });
        }

        // 解析条件表达式
        let condition = self.parse_expression()?;

        // 期望 'do' 或 '{'
        if let Some(token) = self.peek() {
            if let Token::Identifier(name) = &token.token {
                if name == "do" {
                    self.advance(); // consume 'do'
                } else if matches!(token.token, Token::LeftBrace) {
                    // 允许 while condition { ... } 语法
                } else {
                    return Err(ParseError::UnexpectedToken {
                        expected: "'do' or '{'".to_string(),
                        found: token.token.clone(),
                        span: token.span,
                    });
                }
            } else if matches!(token.token, Token::LeftBrace) {
                // 允许 while condition { ... } 语法
            } else {
                return Err(ParseError::UnexpectedToken {
                    expected: "'do' or '{'".to_string(),
                    found: token.token.clone(),
                    span: token.span,
                });
            }
        } else {
            return Err(ParseError::UnexpectedEof {
                expected: "'do' or '{'".to_string(),
            });
        }

        // 解析循环体
        let body = self.parse_expression()?;
        let end_span = body.span();
        let span = Span::new(start_span.start, end_span.end);

        Ok(Expr::While {
            condition: Box::new(condition),
            body: Box::new(body),
            span,
        })
    }

    /// 解析 for-in 表达式: for ident in start..end { body }
    pub(crate) fn parse_for_in(&mut self) -> Result<Expr, ParseError> {
        let start_span = self.peek().unwrap().span;
        self.advance(); // consume 'for'

        // 解析循环变量名
        let var = if let Some(tok) = self.peek() {
            if let Token::Identifier(name) = &tok.token {
                name.clone()
            } else {
                return Err(ParseError::UnexpectedToken {
                    expected: "标识符".to_string(),
                    found: tok.token.clone(),
                    span: tok.span,
                });
            }
        } else {
            return Err(ParseError::UnexpectedEof {
                expected: "loop variable name".to_string(),
            });
        };
        self.advance(); // consume var name

        // 期望 'in'
        if let Some(tok) = self.peek() {
            match &tok.token {
                Token::KwIn => {
                    self.advance();
                }
                Token::Identifier(id) if id == "in" => {
                    self.advance();
                }
                _ => {
                    return Err(ParseError::UnexpectedToken {
                        expected: "'in'".to_string(),
                        found: tok.token.clone(),
                        span: tok.span,
                    });
                }
            }
        } else {
            return Err(ParseError::UnexpectedEof {
                expected: "'in'".to_string(),
            });
        }

        // 解析 start/array 表达式
        let start = self.parse_expression()?;

        // 检查下一个 token 决定是范围遍历还是数组遍历
        if let Some(tok) = self.peek() {
            match &tok.token {
                Token::DoubleDot | Token::DotDotEqual => {
                    // 范围遍历: for ident in start..end { body }
                    let inclusive = if matches!(tok.token, Token::DotDotEqual) {
                        self.advance(); // consume '..='
                        true
                    } else {
                        self.advance(); // consume '..'
                        false
                    };

                    // 解析 end 表达式
                    let end = self.parse_expression()?;

                    // 期望 '{' (或 do)
                    if let Some(tok) = self.peek() {
                        match &tok.token {
                            Token::LeftBrace => {
                                // 允许 for x in 0..10 { ... } 语法，不需要 consume
                            }
                            Token::Identifier(name) if name == "do" => {
                                self.advance(); // consume 'do'
                            }
                            _ => {
                                return Err(ParseError::UnexpectedToken {
                                    expected: "'{' or 'do'".to_string(),
                                    found: tok.token.clone(),
                                    span: tok.span,
                                });
                            }
                        }
                    } else {
                        return Err(ParseError::UnexpectedEof {
                            expected: "'{' or 'do'".to_string(),
                        });
                    }

                    // 解析循环体
                    let body = self.parse_expression()?;
                    let end_span = body.span();
                    let span = Span::new(start_span.start, end_span.end);

                    Ok(Expr::ForIn {
                        var,
                        start: Box::new(start),
                        end: Box::new(end),
                        body: Box::new(body),
                        inclusive,
                        span,
                    })
                }
                Token::LeftBrace => {
                    // 数组遍历: for ident in array { body }
                    // 不需要 consume '{'，parse_expression 内部的 parse_block 会处理
                    let array_expr = start;
                    let body = self.parse_expression()?;
                    let end_span = body.span();
                    let span = Span::new(start_span.start, end_span.end);

                    Ok(Expr::ForArray {
                        var,
                        array: Box::new(array_expr),
                        body: Box::new(body),
                        span,
                    })
                }
                Token::Identifier(name) if name == "do" => {
                    // 数组遍历: for ident in array do body
                    self.advance(); // consume 'do'
                    let array_expr = start;
                    let body = self.parse_expression()?;
                    let end_span = body.span();
                    let span = Span::new(start_span.start, end_span.end);

                    Ok(Expr::ForArray {
                        var,
                        array: Box::new(array_expr),
                        body: Box::new(body),
                        span,
                    })
                }
                _ => {
                    Err(ParseError::UnexpectedToken {
                        expected: "'..' or '..=' or '{'".to_string(),
                        found: tok.token.clone(),
                        span: tok.span,
                    })
                }
            }
        } else {
            Err(ParseError::UnexpectedEof {
                expected: "'..' or '..=' or '{'".to_string(),
            })
        }
    }
}
