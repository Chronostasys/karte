mod expression;
mod module;
mod pattern;
mod statement;
mod types;

use karte_diagnostics::{DiagnosticBag, Span};
use karte_hir::type_checker::ExternalModuleInterface;
use karte_lexer::{Token, TokenWithSpan};
use std::collections::{HashMap, HashSet};

// 重新导出types模块的公共类型
pub use types::{
    ImportDecl, ImportSpecifier, ImportSymbol, ModuleDecl, ParseError, ParsedProgram, ParserMode,
};

// 重新导出HIR中的类型，保持向后兼容性
pub use karte_hir::{
    type_check, type_check_with_context, type_check_with_context_and_maps, BinaryOperator, Expr,
    ModuleContext, Statement, Type, UnaryOperator,
};

/// 语法分析器
pub struct Parser<'a> {
    tokens: &'a [TokenWithSpan],
    position: usize,
    diagnostics: DiagnosticBag,
    mode: ParserMode,
    module_decl: Option<ModuleDecl>,
    imports: Vec<ImportDecl>,
    prelude_parsed: bool,
    /// GPU kernel 函数名集合（parse "kernel fn" 时记录）
    pub kernel_functions: std::collections::HashSet<String>,
    /// 当前是否正在解析 kernel 函数
    parsing_kernel: bool,
    /// 解析嵌套泛型 `>>` 时拆分剩余的 `>` 计数
    pending_gt: usize,
    /// 当前函数签名作用域内的具名效应行变量映射（如 `with e` -> `RowVarId`）
    row_var_names: HashMap<String, karte_hir::RowVarId>,
    next_row_var_id: u32,
    /// 当前递归解析深度（防止恶意深嵌套输入导致栈溢出）
    recursion_depth: usize,
    /// 元组解构 `let (a, b) = expr;` 降糖临时变量计数器
    tuple_tmp_counter: usize,
}

impl<'a> Parser<'a> {
    pub(crate) const MAX_PARSE_DEPTH: usize = 128;

    pub fn new(tokens: &'a [TokenWithSpan]) -> Self {
        Self {
            tokens,
            position: 0,
            diagnostics: DiagnosticBag::new(),
            mode: ParserMode::Script, // 默认为脚本模式
            module_decl: None,
            imports: Vec::new(),
            prelude_parsed: false,
            kernel_functions: std::collections::HashSet::new(),
            parsing_kernel: false,
            pending_gt: 0,
            row_var_names: HashMap::new(),
            next_row_var_id: 0,
            recursion_depth: 0,
            tuple_tmp_counter: 0,
        }
    }

    pub(crate) fn enter_recursion(&mut self) -> Result<(), ParseError> {
        if self.recursion_depth >= Self::MAX_PARSE_DEPTH {
            let span = self
                .peek()
                .map(|t| t.span)
                .unwrap_or_else(|| self.current_span());
            return Err(ParseError::ExpressionTooDeep {
                max_depth: Self::MAX_PARSE_DEPTH,
                span,
            });
        }
        self.recursion_depth += 1;
        Ok(())
    }

    pub(crate) fn exit_recursion(&mut self) {
        self.recursion_depth = self.recursion_depth.saturating_sub(1);
    }

    pub(crate) fn next_tuple_tmp_name(&mut self) -> String {
        let id = self.tuple_tmp_counter;
        self.tuple_tmp_counter += 1;
        format!("__tuple_tmp_{}", id)
    }

    pub(crate) fn alloc_named_row_var(&mut self, name: &str) -> karte_hir::RowVarId {
        if let Some(&id) = self.row_var_names.get(name) {
            id
        } else {
            let id = karte_hir::RowVarId(self.next_row_var_id);
            self.next_row_var_id += 1;
            self.row_var_names.insert(name.to_string(), id);
            id
        }
    }

    /// 设置解析模式
    pub fn with_mode(mut self, mode: ParserMode) -> Self {
        self.mode = mode;
        self
    }

    /// 解析程序 - 可以是单个表达式或包含语句的块，带 module/import 前导
    pub fn parse(&mut self) -> Option<ParsedProgram> {
        if self.tokens.is_empty() {
            self.diagnostics.add_error("Empty input", Span::new(0, 0));
            return None;
        }

        self.parse_module_prelude();

        if self.peek().is_none() {
            self.diagnostics.add_error(
                "Expected declarations or expressions after module/import prelude",
                Span::new(0, 0),
            );
            return None;
        }

        let body_expr = if self.starts_with_statement() {
            match self.parse_program() {
                Ok(expr) => expr,
                Err(err) => {
                    self.add_parse_error(err);
                    return None;
                }
            }
        } else {
            // 单个表达式模式
            match self.parse_expression() {
                Ok(expr) => {
                    if self.position < self.tokens.len() {
                        let token = &self.tokens[self.position];
                        self.diagnostics
                            .add_error(format!("Unexpected token: {}", token.token), token.span);
                    }
                    expr
                }
                Err(err) => {
                    self.add_parse_error(err);
                    return None;
                }
            }
        };

        Some(ParsedProgram {
            module: self.module_decl.clone(),
            imports: self.imports.clone(),
            body: Box::new(body_expr),
        })
    }

    pub fn diagnostics(&self) -> &DiagnosticBag {
        &self.diagnostics
    }

    pub fn into_diagnostics(self) -> DiagnosticBag {
        self.diagnostics
    }

    fn add_parse_error(&mut self, error: ParseError) {
        match error {
            ParseError::UnexpectedToken {
                expected: _,
                found: _,
                span,
            }
            | ParseError::InvalidExpression { message: _, span } => {
                self.diagnostics.add_error(error.to_string(), span);
            }
            ParseError::UnexpectedEof { expected: _ } => {
                let span = if self.tokens.is_empty() {
                    Span::new(0, 0)
                } else {
                    let last = &self.tokens[self.tokens.len() - 1];
                    Span::new(last.span.end, last.span.end)
                };
                self.diagnostics.add_error(error.to_string(), span);
            }
            ParseError::MissingClosingParen {
                opening_span: _,
                current_span,
            } => {
                self.diagnostics.add_error(error.to_string(), current_span);
            }
            ParseError::MissingOperand {
                operator: _,
                operator_span,
            } => {
                self.diagnostics.add_error(error.to_string(), operator_span);
            }
            ParseError::ExpressionTooDeep { max_depth: _, span } => {
                self.diagnostics.add_error(error.to_string(), span);
            }
        }
    }

    pub(crate) fn peek(&self) -> Option<&TokenWithSpan> {
        self.tokens.get(self.position)
    }

    pub(crate) fn advance(&mut self) {
        if self.position < self.tokens.len() {
            self.position += 1;
        }
    }

    pub(crate) fn expect_token(&mut self, expected: Token) -> Result<(), ParseError> {
        if let Some(token) = self.peek() {
            if token.token == expected {
                self.advance();
                return Ok(());
            }
            return Err(ParseError::UnexpectedToken {
                expected: format!("{:?}", expected),
                found: token.token.clone(),
                span: token.span,
            });
        }
        Err(ParseError::UnexpectedEof {
            expected: format!("{:?}", expected),
        })
    }

    pub(crate) fn current_span(&self) -> Span {
        if self.position > 0 && self.position <= self.tokens.len() {
            self.tokens[self.position - 1].span
        } else {
            Span::new(0, 0)
        }
    }

    /// 错误恢复：跳过当前token并尝试继续解析
    fn recover_from_error(&mut self) {
        // 跳过当前错误的token
        self.advance();

        // 尝试找到下一个安全的同步点
        while let Some(token) = self.peek() {
            match &token.token {
                // 在这些 token 处可以安全地重新开始解析
                Token::RightBrace => break,
                Token::Semicolon => break,
                // 关键字通过 Identifier 匹配，检查值
                Token::Identifier(ref s)
                    if matches!(
                        s.as_str(),
                        "fn" | "let" | "struct" | "enum" | "if" | "match" | "while" | "for" | "return"
                    ) =>
                {
                    break
                }
                _ => self.advance(),
            }
        }
    }

    /// 改进的解析方法，支持错误恢复
    pub fn parse_with_recovery(&mut self) -> Vec<Expr> {
        let mut expressions = Vec::new();

        while self.position < self.tokens.len() {
            match self.parse_expression() {
                Ok(expr) => {
                    expressions.push(expr);
                    // 如果还有token，期望是分隔符或结束
                    if self.position < self.tokens.len() {
                        // 这里可以处理多个表达式的情况
                        break;
                    }
                }
                Err(err) => {
                    self.add_parse_error(err);
                    self.recover_from_error();

                    // 如果能恢复，继续尝试解析
                    if self.position < self.tokens.len() {
                        continue;
                    } else {
                        break;
                    }
                }
            }
        }

        expressions
    }
}

/// 解析结果，包含 AST、module/import 元数据以及类型信息
pub struct ParseResult {
    pub program: ParsedProgram,
    pub result_type: Type,
    pub module_context: ModuleContext,
    /// 表达式类型映射，用于从HIR传递类型信息到MIR
    pub expr_types: HashMap<usize, Type>,
    /// GPU kernel 函数名集合（通过 "kernel fn" 语法声明）
    pub kernel_functions: HashSet<String>,
}

impl ParseResult {
    pub fn expr(&self) -> &Expr {
        &self.program.body
    }

    pub fn module(&self) -> Option<&ModuleDecl> {
        self.program.module.as_ref()
    }

    pub fn imports(&self) -> &[ImportDecl] {
        &self.program.imports
    }

    pub fn module_context(&self) -> &ModuleContext {
        &self.module_context
    }
}

/// 便捷的解析函数（兼容性版本）
pub fn parse(tokens: &[TokenWithSpan]) -> (Option<Expr>, DiagnosticBag) {
    let mut parser = Parser::new(tokens);
    let program = parser.parse();
    (program.map(|p| *p.body), parser.into_diagnostics())
}

/// 返回包含 module/import 信息的解析结果
pub fn parse_program_with_metadata(
    tokens: &[TokenWithSpan],
    mode: ParserMode,
) -> (Option<ParsedProgram>, DiagnosticBag) {
    let mut parser = Parser::new(tokens).with_mode(mode);
    let program = parser.parse();
    (program, parser.into_diagnostics())
}

/// 带类型检查的解析函数
pub fn parse_with_type_check(
    tokens: &[TokenWithSpan],
    mode: ParserMode,
    dependency_interfaces: Option<&HashMap<String, ExternalModuleInterface>>,
) -> (Option<ParseResult>, DiagnosticBag) {
    let mut parser = Parser::new(tokens).with_mode(mode);
    let program = parser.parse();
    let kernel_functions = std::mem::take(&mut parser.kernel_functions);
    let mut diagnostics = parser.into_diagnostics();

    if let Some(program) = program {
        let mut module_context = build_module_context(&program);
        if let Some(interfaces) = dependency_interfaces {
            module_context.set_dependency_interfaces(interfaces.clone());
        }
        // 进行类型检查，获取lambda_types映射
        let (result_type, expr_types, type_diagnostics) =
            type_check_with_context_and_maps(&program.body, module_context.clone());

        // 合并诊断信息（保留原始级别和 help 字段）
        for diag in type_diagnostics.diagnostics {
            diagnostics.add(diag);
        }

        match &result_type {
            Type::Number | Type::Int(_) | Type::Bool | Type::Unit | Type::Var(_) | Type::Unknown => {}
            _ => {
                diagnostics.add_error(
                    format!("main 函数的返回类型不能是 `{}`，该类型无法作为退出码返回", result_type),
                    Span::dummy(),
                );
            }
        }

        (
            Some(ParseResult {
                program,
                result_type,
                module_context,
                expr_types,
                kernel_functions,
            }),
            diagnostics,
        )
    } else {
        (None, diagnostics)
    }
}

fn build_module_context(program: &ParsedProgram) -> ModuleContext {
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

#[cfg(test)]
mod assignment_tests {
    use super::*;

    use karte_lexer::tokenize;

    #[test]
    fn test_assignment_expression() {
        let input = "x = 42";
        let (tokens, _) = tokenize(input);
        let (expr, diagnostics) = parse(&tokens);

        assert!(diagnostics.is_empty(), "解析应该没有错误");
        assert!(expr.is_some(), "应该成功解析表达式");

        if let Some(Expr::Assignment { target, value, .. }) = expr {
            match target.as_ref() {
                Expr::Identifier { name, .. } => {
                    assert_eq!(name, "x");
                }
                _ => panic!("赋值目标应该是标识符"),
            }
            match value.as_ref() {
                Expr::Number { value, .. } => {
                    assert_eq!(*value, 42);
                }
                _ => panic!("赋值值应该是数字"),
            }
        } else {
            panic!("应该解析为赋值表达式");
        }
    }

    #[test]
    fn test_chained_assignment() {
        let input = "a = b = 5";
        let (tokens, _) = tokenize(input);
        let (expr, diagnostics) = parse(&tokens);

        assert!(diagnostics.is_empty(), "解析应该没有错误");
        assert!(expr.is_some(), "应该成功解析表达式");

        if let Some(Expr::Assignment { target, value, .. }) = expr {
            // 外层赋值：a = (b = 5)
            match target.as_ref() {
                Expr::Identifier { name, .. } => {
                    assert_eq!(name, "a");
                }
                _ => panic!("外层赋值目标应该是标识符 a"),
            }

            // 内层赋值：b = 5
            match value.as_ref() {
                Expr::Assignment {
                    target: inner_target,
                    value: inner_value,
                    ..
                } => {
                    match inner_target.as_ref() {
                        Expr::Identifier { name, .. } => {
                            assert_eq!(name, "b");
                        }
                        _ => panic!("内层赋值目标应该是标识符 b"),
                    }
                    match inner_value.as_ref() {
                        Expr::Number { value, .. } => {
                            assert_eq!(*value, 5);
                        }
                        _ => panic!("内层赋值值应该是数字 5"),
                    }
                }
                _ => panic!("右侧应该是另一个赋值表达式"),
            }
        } else {
            panic!("应该解析为赋值表达式");
        }
    }

    #[test]
    fn test_assignment_with_expression() {
        let input = "x = y + 1";
        let (tokens, _) = tokenize(input);
        let (expr, diagnostics) = parse(&tokens);

        assert!(diagnostics.is_empty(), "解析应该没有错误");
        assert!(expr.is_some(), "应该成功解析表达式");

        if let Some(Expr::Assignment { target, value, .. }) = expr {
            match target.as_ref() {
                Expr::Identifier { name, .. } => {
                    assert_eq!(name, "x");
                }
                _ => panic!("赋值目标应该是标识符"),
            }
            match value.as_ref() {
                Expr::BinaryOp {
                    op: BinaryOperator::Add,
                    ..
                } => {
                    // 正确，是加法表达式
                }
                _ => panic!("赋值值应该是加法表达式"),
            }
        } else {
            panic!("应该解析为赋值表达式");
        }
    }

    #[test]
    fn test_field_assignment_syntax() {
        let input = "obj.field = 100";
        let (tokens, _) = tokenize(input);
        let (expr, diagnostics) = parse(&tokens);

        assert!(diagnostics.is_empty(), "解析应该没有错误");
        assert!(expr.is_some(), "应该成功解析表达式");

        if let Some(Expr::Assignment { target, value, .. }) = expr {
            match target.as_ref() {
                Expr::FieldAccess { object, field, .. } => {
                    match object.as_ref() {
                        Expr::Identifier { name, .. } => {
                            assert_eq!(name, "obj");
                        }
                        _ => panic!("字段访问的对象应该是标识符"),
                    }
                    assert_eq!(field, "field");
                }
                _ => panic!("赋值目标应该是字段访问"),
            }
            match value.as_ref() {
                Expr::Number { value, .. } => {
                    assert_eq!(*value, 100);
                }
                _ => panic!("赋值值应该是数字"),
            }
        } else {
            panic!("应该解析为赋值表达式");
        }
    }

    #[test]
    fn test_assignment_precedence() {
        let input = "x = y + z * 2";
        let (tokens, _) = tokenize(input);
        let (expr, diagnostics) = parse(&tokens);

        assert!(diagnostics.is_empty(), "解析应该没有错误");
        assert!(expr.is_some(), "应该成功解析表达式");

        if let Some(Expr::Assignment { target, value, .. }) = expr {
            match target.as_ref() {
                Expr::Identifier { name, .. } => {
                    assert_eq!(name, "x");
                }
                _ => panic!("赋值目标应该是标识符"),
            }
            // 右侧应该是 y + (z * 2)，不是 (y + z) * 2
            match value.as_ref() {
                Expr::BinaryOp {
                    op: BinaryOperator::Add,
                    left,
                    right,
                    ..
                } => {
                    match left.as_ref() {
                        Expr::Identifier { name, .. } => {
                            assert_eq!(name, "y");
                        }
                        _ => panic!("加法左侧应该是标识符 y"),
                    }
                    match right.as_ref() {
                        Expr::BinaryOp {
                            op: BinaryOperator::Multiply,
                            ..
                        } => {
                            // 正确，乘法有更高优先级
                        }
                        _ => panic!("加法右侧应该是乘法表达式"),
                    }
                }
                _ => panic!("赋值值应该是加法表达式"),
            }
        } else {
            panic!("应该解析为赋值表达式");
        }
    }
}

#[cfg(test)]
mod module_context_tests {
    use super::*;
    use karte_hir::type_checker::ExternalFunctionSignature;
    use karte_lexer::tokenize;
    use std::collections::HashMap;

    #[test]
    fn parse_with_type_check_attaches_dependency_interfaces() {
        let input = "module main fn main() -> number { 0 }";
        let (tokens, _) = tokenize(input);

        let mut interfaces: HashMap<String, ExternalModuleInterface> = HashMap::new();
        let mut module_interface = ExternalModuleInterface::default();
        module_interface.functions.insert(
            "add".into(),
            ExternalFunctionSignature {
                name: "add".into(),
                params: 2,
            },
        );
        interfaces.insert("utils".into(), module_interface);

        let (result, diagnostics) =
            parse_with_type_check(&tokens, ParserMode::Project, Some(&interfaces));

        assert!(
            diagnostics.is_empty(),
            "Expected no diagnostics: {:?}",
            diagnostics
        );
        let parsed = result.expect("expected parse result");
        assert!(
            parsed
                .module_context()
                .dependency_interfaces()
                .contains_key("utils"),
            "module context should retain dependency interfaces"
        );
    }

    #[test]
    fn parses_alias_module_symbol_expression() {
        let (tokens, _) = tokenize("array::len");
        let mut parser = Parser::new(&tokens);
        let expr = parser
            .parse_expression()
            .expect("module symbol expression should parse");
        match expr {
            Expr::ModuleSymbolAccess {
                module_path,
                symbol,
                ..
            } => {
                assert_eq!(module_path, vec!["array".to_string()]);
                assert_eq!(symbol, "len");
            }
            other => panic!("expected ModuleSymbolAccess, got {:?}", other),
        }
    }

    #[test]
    fn parses_dotted_module_symbol_expression() {
        let (tokens, _) = tokenize("std.array::len");
        let mut parser = Parser::new(&tokens);
        let expr = parser
            .parse_expression()
            .expect("module symbol expression should parse");
        match expr {
            Expr::ModuleSymbolAccess {
                module_path,
                symbol,
                ..
            } => {
                assert_eq!(module_path, vec!["std".to_string(), "array".to_string()]);
                assert_eq!(symbol, "len");
            }
            other => panic!("expected ModuleSymbolAccess, got {:?}", other),
        }
    }
}

#[cfg(test)]
mod parser_mode_tests {
    use super::*;
    use karte_lexer::tokenize;

    #[test]
    fn test_script_mode_allows_top_level_statements() {
        let input = "let x = 1; x + 1;";
        let (tokens, _) = tokenize(input);
        let mut parser = Parser::new(&tokens).with_mode(ParserMode::Script);
        let result = parser.parse_program();
        assert!(result.is_ok());
    }

    #[test]
    fn test_project_mode_disallows_top_level_statements() {
        let input = "1 + 1;";
        let (tokens, _) = tokenize(input);
        let mut parser = Parser::new(&tokens).with_mode(ParserMode::Project);
        let result = parser.parse_program();
        assert!(result.is_err());
        match result.unwrap_err() {
            ParseError::InvalidExpression { message, .. } => {
                assert!(message.contains("Top-level statements must be declarations"));
            }
            _ => panic!("Expected InvalidExpression error"),
        }
    }

    #[test]
    fn test_project_mode_disallows_top_level_expressions() {
        let input = "1 + 2";
        let (tokens, _) = tokenize(input);
        let mut parser = Parser::new(&tokens).with_mode(ParserMode::Project);
        let result = parser.parse_program();
        assert!(result.is_err());
        match result.unwrap_err() {
            ParseError::InvalidExpression { message, .. } => {
                assert!(message.contains("Top-level expressions are not allowed"));
            }
            _ => panic!("Expected InvalidExpression error"),
        }
    }

    #[test]
    fn test_project_mode_allows_declarations() {
        let input = "fn main() {} struct Point { x: i32 } let CONST = 1;";
        let (tokens, _) = tokenize(input);
        let mut parser = Parser::new(&tokens).with_mode(ParserMode::Project);
        let result = parser.parse_program();
        assert!(result.is_ok());
    }
}

#[cfg(test)]
mod p0_parser_and_frontend_tests {
    use super::*;
    use karte_lexer::tokenize;

    #[test]
    fn test_bare_pub_at_eof_returns_error_not_panic() {
        let (tokens, _) = tokenize("pub");
        let (expr, diagnostics) = parse(&tokens);
        assert!(expr.is_none());
        assert!(diagnostics.has_errors(), "bare `pub` at EOF should produce a parse error");

        let mut parser = Parser::new(&tokens);
        let err = parser
            .parse_statement()
            .expect_err("parse_statement on bare `pub` at EOF must return Err");
        assert!(matches!(err, ParseError::UnexpectedEof { .. }));
    }

    #[test]
    fn test_pub_followed_by_non_decl_returns_unexpected_token() {
        let (tokens, _) = tokenize("pub 123");
        let mut parser = Parser::new(&tokens);
        let err = parser
            .parse_statement()
            .expect_err("`pub 123` must return UnexpectedToken");
        assert!(matches!(err, ParseError::UnexpectedToken { .. }));
    }

    #[test]
    fn test_bare_kernel_at_eof_returns_error_not_panic() {
        let (tokens, _) = tokenize("kernel");
        let mut parser = Parser::new(&tokens);
        let err = parser
            .parse_statement()
            .expect_err("bare `kernel` at EOF must return Err");
        assert!(matches!(err, ParseError::UnexpectedEof { .. }));
    }

    #[test]
    fn test_effect_keywords_parse_without_dead_identifier_branches() {
        let input = "handle eff(x) { resume(x + 1) } in perform eff(41)";
        let (tokens, lex_diag) = tokenize(input);
        assert!(!lex_diag.has_errors());
        let (expr, parse_diag) = parse(&tokens);
        assert!(
            !parse_diag.has_errors(),
            "effect syntax should parse cleanly via KwPerform/KwResume/KwHandle: {:?}",
            parse_diag
        );
        assert!(matches!(expr, Some(Expr::EffectHandle { .. })));
    }

    #[test]
    fn test_end_to_end_p0_soundness_rejections() {
        let negative_cases = [
            (
                "let-poly id(1) assigned to string",
                "fn id(x) { x } fn main() -> number { let s: string = id(1); 0 }",
            ),
            (
                "let-poly add1(\"oops\")",
                "fn add1(x) { x + 1 } fn main() -> number { add1(\"oops\") }",
            ),
            (
                "early return wrong type",
                "fn f(x: number) -> number { if x > 0 { return \"bad\"; }; x } fn main() -> number { f(1) }",
            ),
            (
                "break outside loop",
                "fn main() -> number { break; 0 }",
            ),
            (
                "continue outside loop",
                "fn main() -> number { continue; 0 }",
            ),
            (
                "string + struct",
                "struct Point { x: number, y: number } fn main() -> number { let s = \"hi\" + Point { x: 1, y: 2 }; 0 }",
            ),
        ];

        for (label, code) in negative_cases {
            let (tokens, lex_diag) = tokenize(code);
            assert!(!lex_diag.has_errors(), "lex error in `{}`: {:?}", label, lex_diag);
            let (_, diag) = parse_with_type_check(&tokens, ParserMode::Script, None);
            assert!(
                diag.has_errors(),
                "case `{}` MUST fail type checking, but passed!",
                label
            );
        }
    }

    #[test]
    fn test_end_to_end_nested_fn_in_block_passes() {
        let code = r#"
fn main() -> number {
    fn helper(x: number) -> number {
        x + 1
    }
    helper(41)
}
"#;
        let (tokens, lex_diag) = tokenize(code);
        assert!(!lex_diag.has_errors());
        let (_, diag) = parse_with_type_check(&tokens, ParserMode::Script, None);
        assert!(
            !diag.has_errors(),
            "nested fn in block should type-check cleanly without panic: {:?}",
            diag
        );
    }
}

#[cfg(test)]
mod wave2_effects_floats_generics_tests {
    use super::*;
    use karte_hir::{EffectId, FloatKind, ResumeCount, TypeChecker};
    use karte_lexer::tokenize;

    fn check_code(code: &str) -> (Option<Expr>, Type, TypeChecker) {
        let (tokens, lex_diag) = tokenize(code);
        assert!(
            !lex_diag.has_errors(),
            "lex errors in:\n{}\n{:?}",
            code,
            lex_diag
        );
        let (expr, parse_diag) = parse(&tokens);
        assert!(
            !parse_diag.has_errors(),
            "parse errors in:\n{}\n{:?}",
            code,
            parse_diag
        );
        let expr = expr.expect("expected parsed expr");
        let mut checker = TypeChecker::new();
        let ty = checker.check_program(&expr);
        (Some(expr), ty, checker)
    }

    #[test]
    fn test_wave2_real_float_ast_and_typing() {
        // 3.14 parses as Expr::Float (not Expr::Number)
        let (tokens, _) = tokenize("3.14");
        let (expr, diag) = parse(&tokens);
        assert!(!diag.has_errors());
        match expr.unwrap() {
            Expr::Float { value, .. } => assert!((value - 3.14).abs() < 1e-12),
            other => panic!("expected Expr::Float, got {:?}", other),
        }

        // Scientific notation float literal
        let (tokens_sci, _) = tokenize("1.5e-2");
        let (expr_sci, diag_sci) = parse(&tokens_sci);
        assert!(!diag_sci.has_errors());
        match expr_sci.unwrap() {
            Expr::Float { value, .. } => assert!((value - 0.015).abs() < 1e-12),
            other => panic!("expected Expr::Float, got {:?}", other),
        }

        // Float arithmetic, unary minus, comparisons, and numeric casts
        let code = r#"
fn add_f32(a: f32, b: f32) -> f32 {
    a + b
}
fn main() -> number {
    let x: f64 = -1.5 + 2.5 * 3.0 / 2.0;
    let cmp: bool = x > 1.0;
    let eq: bool = x == 2.25;
    let y: f32 = add_f32(x as f32, 1.0 as f32);
    let z: f64 = y as f64;
    let n: number = z as number;
    let _f: f64 = 42 as f64;
    if cmp && eq { n } else { 0 }
}
"#;
        let (_, _, checker) = check_code(code);
        assert!(
            !checker.diagnostics().has_errors(),
            "float ops & casts should pass: {:?}",
            checker.diagnostics()
        );

        // Mixing f64 + number without cast must fail
        let bad_mix = "fn main() -> number { let x = 1.5 + 1; 0 }";
        let (_, _, bad_checker) = check_code(bad_mix);
        assert!(
            bad_checker.diagnostics().has_errors(),
            "mixing f64 + number without cast must fail"
        );
    }

    #[test]
    fn test_wave2_nested_generics_right_shift_split() {
        let code = r#"
struct Box<T> {
    value: T
}
fn unwrap_nested(b: Box<Option<number>>) -> number {
    match b.value {
        Some(n) => n,
        None => 0
    }
}
fn main() -> number {
    0
}
"#;
        let (_, _, checker) = check_code(code);
        assert!(
            !checker.diagnostics().has_errors(),
            "Box<Option<number>> should parse and type-check: {:?}",
            checker.diagnostics()
        );

        // Deep 3-level nesting `A<B<Option<number>>>`
        let deep = r#"
struct Box<T> { value: T }
struct Wrap<T> { inner: T }
fn f(x: Wrap<Box<Option<number>>>) -> number { 0 }
fn main() -> number { 0 }
"#;
        let (_, _, deep_checker) = check_code(deep);
        assert!(
            !deep_checker.diagnostics().has_errors(),
            "3-level nested generics >>> should parse cleanly: {:?}",
            deep_checker.diagnostics()
        );
    }

    #[test]
    fn test_wave2_explicit_generic_fn_unit_array_type_and_ufcs_fix() {
        let code = r#"
fn id<T>(x: T) -> T {
    x
}
fn head_num(xs: [number]) -> number {
    xs[0]
}
fn noop() -> () {
    ()
}
struct CallbackHolder {
    cb: fn(number) -> number
}
fn add_one(n: number) -> number {
    n + 1
}
fn main() -> number {
    let a: number = id(41);
    let _s: string = id("hello");
    let _u: () = noop();
    let arr = [10, 20];
    let _h = head_num(arr);
    let holder = CallbackHolder { cb: add_one };
    (holder.cb)(a)
}
"#;
        let (_, _, checker) = check_code(code);
        assert!(
            !checker.diagnostics().has_errors(),
            "fn<T>, [T], (), and (holder.cb)(a) should all pass: {:?}",
            checker.diagnostics()
        );

        // Soundness check on explicit generic fn<T>: id(1) cannot be assigned to string
        let bad_id = "fn id<T>(x: T) -> T { x } fn main() -> number { let s: string = id(1); 0 }";
        let (_, _, bad_checker) = check_code(bad_id);
        assert!(
            bad_checker.diagnostics().has_errors(),
            "let s: string = id(1) with fn id<T> must fail"
        );

        // AST check: `(s.cb)(42)` must NOT desugar to `cb(s, 42)`
        let (tokens, _) = tokenize("(s.cb)(42)");
        let (expr, diag) = parse(&tokens);
        assert!(!diag.has_errors());
        match expr.unwrap() {
            Expr::FunctionCall { function, args, .. } => {
                assert_eq!(args.len(), 1);
                assert!(
                    matches!(function.as_ref(), Expr::FieldAccess { field, .. } if field == "cb"),
                    "expected FieldAccess callee for (s.cb)(42), got {:?}",
                    function
                );
            }
            other => panic!("expected FunctionCall, got {:?}", other),
        }
    }

    #[test]
    fn test_wave2_effect_declaration_handle_elimination_and_tail_resumptive() {
        let code = r#"
effect Ask {
    fn get_config() -> string
}
fn read_cfg() -> string with Ask {
    perform Ask.get_config()
}
fn main() -> number {
    let s: string = handle read_cfg() {
        Ask.get_config() => resume("prod")
    };
    let _len = len(s);
    0
}
"#;
        let (_, _, checker) = check_code(code);
        assert!(
            !checker.diagnostics().has_errors(),
            "handled Ask effect should type-check cleanly: {:?}",
            checker.diagnostics()
        );

        // Verify read_cfg's resolved effect row is <Ask>
        let eff = checker.get_function_effects("read_cfg").unwrap();
        assert!(eff.effects.contains(&EffectId::new("Ask")));
        assert!(eff.tail.is_none());

        // Verify tail-resumptive static classification was recorded by ExprId
        let analyses = checker.get_all_handler_analyses();
        assert_eq!(analyses.len(), 1);
        let analysis = analyses.values().next().unwrap();
        assert!(analysis.all_tail_resumptive);
        assert_eq!(analysis.arms.len(), 1);
        assert!(analysis.arms[0].is_tail_resumptive);
        assert_eq!(analysis.arms[0].resume_count, ResumeCount::ExactlyOne);
    }

    #[test]
    fn test_wave2_zero_shot_abort_and_return_clause_and_non_tail_classification() {
        let code = r#"
effect Fail {
    fn raise(msg: string) -> never
}
fn safe_div(a: number, b: number) -> number with Fail {
    if b == 0 {
        perform Fail.raise("div by zero")
    } else {
        a / b
    }
}
fn main() -> number {
    let res: number = handle safe_div(10, 0) {
        Fail.raise(_msg) => -1,
        return(v) => v + 1
    };
    res
}
"#;
        let (_, _, checker) = check_code(code);
        assert!(
            !checker.diagnostics().has_errors(),
            "0-shot aborting Fail handler with return(v) should pass: {:?}",
            checker.diagnostics()
        );
        let analysis = checker.get_all_handler_analyses().values().next().unwrap();
        assert!(analysis.has_return_clause);
        assert!(!analysis.all_tail_resumptive);
        assert!(!analysis.arms[0].is_tail_resumptive);
        assert_eq!(analysis.arms[0].resume_count, ResumeCount::Zero);

        // Non-tail 1-shot handler (`let r = resume(1); r + 1`) is valid 1-shot, NOT tail-resumptive
        let non_tail_code = r#"
effect Ask {
    fn get() -> number
}
fn main() -> number {
    handle (perform Ask.get()) {
        Ask.get() => {
            let r = resume(41);
            r + 1
        }
    }
}
"#;
        let (_, _, nt_checker) = check_code(non_tail_code);
        assert!(
            !nt_checker.diagnostics().has_errors(),
            "non-tail 1-shot handler should pass: {:?}",
            nt_checker.diagnostics()
        );
        let nt_analysis = nt_checker.get_all_handler_analyses().values().next().unwrap();
        assert!(!nt_analysis.all_tail_resumptive);
        assert!(!nt_analysis.arms[0].is_tail_resumptive);
        assert_eq!(nt_analysis.arms[0].resume_count, ResumeCount::ExactlyOne);

        // Legacy 0-shot non-resuming handle no longer fails with bogus fn-type constraint
        let legacy = "fn main() -> number { handle 1(x) { 42 } in perform 1(10) }";
        let (_, _, legacy_checker) = check_code(legacy);
        assert!(
            !legacy_checker.diagnostics().has_errors(),
            "legacy 0-shot handle should pass: {:?}",
            legacy_checker.diagnostics()
        );
    }

    #[test]
    fn test_wave2_row_polymorphism_annotated_and_unannotated() {
        let code = r#"
effect Ask {
    fn get() -> number
}
fn apply_annot(f: fn(number) -> number with e, x: number) -> number with e {
    f(x)
}
fn apply_inferred(f, x) {
    f(x)
}
fn main() -> number {
    let pure1 = apply_annot(|n: number| n + 1, 10);
    let pure2 = apply_inferred(|n: number| n + 2, 20);
    let eff1 = handle apply_annot(|n: number| (perform Ask.get()) + n, 5) {
        Ask.get() => resume(100)
    };
    let eff2 = handle apply_inferred(|n: number| (perform Ask.get()) + n, 5) {
        Ask.get() => resume(200)
    };
    pure1 + pure2 + eff1 + eff2
}
"#;
        let (_, _, checker) = check_code(code);
        assert!(
            !checker.diagnostics().has_errors(),
            "annotated and unannotated row-polymorphic HOFs should pass: {:?}",
            checker.diagnostics()
        );
    }

    #[test]
    fn test_wave2_effect_negative_checks_multishot_unhandled_kernel_and_resume_types() {
        let cases = [
            (
                "multi-shot resume sequential",
                r#"
effect Ask { fn get() -> number }
fn main() -> number {
    handle (perform Ask.get()) {
        Ask.get() => {
            let a = resume(1);
            let b = resume(2);
            a + b
        }
    }
}
"#,
            ),
            (
                "resume inside loop",
                r#"
effect Ask { fn get() -> number }
fn main() -> number {
    handle (perform Ask.get()) {
        Ask.get() => {
            while false { resume(1); };
            0
        }
    }
}
"#,
            ),
            (
                "resume captured by closure",
                r#"
effect Ask { fn get() -> number }
fn main() -> number {
    handle (perform Ask.get()) {
        Ask.get() => {
            let f = |x: number| resume(x);
            f(1)
        }
    }
}
"#,
            ),
            (
                "resume wrong argument type",
                r#"
effect Ask { fn get_config() -> string }
fn main() -> number {
    let _s = handle (perform Ask.get_config()) {
        Ask.get_config() => resume(123)
    };
    0
}
"#,
            ),
            (
                "unhandled effect in main",
                r#"
effect Ask { fn get() -> number }
fn main() -> number {
    perform Ask.get()
}
"#,
            ),
            (
                "undeclared effect in with-annotated fn",
                r#"
effect Ask { fn get() -> number }
effect Fail { fn raise(msg: string) -> never }
fn foo() -> number with Ask {
    perform Fail.raise("boom")
}
fn main() -> number { 0 }
"#,
            ),
            (
                "effect performed inside kernel fn",
                r#"
effect Ask { fn get() -> number }
kernel fn gpu_k(x: number) -> number {
    (perform Ask.get()) + x
}
fn main() -> number { 0 }
"#,
            ),
            (
                "kernel fn with explicit non-empty effect annotation",
                r#"
effect Ask { fn get() -> number }
kernel fn gpu_k(x: number) -> number with Ask {
    x
}
fn main() -> number { 0 }
"#,
            ),
            (
                "resume outside handler",
                r#"
fn main() -> number {
    resume(1);
    0
}
"#,
            ),
        ];

        for (label, code) in cases {
            let (_, _, checker) = check_code(code);
            assert!(
                checker.diagnostics().has_errors(),
                "negative effect case `{}` MUST fail type/effect checking!",
                label
            );
        }
    }

    #[test]
    fn test_wave2_stable_expr_id_foundation() {
        let code = "fn main() -> number { let x = 1.5 + 2.5; x as number }";
        let (tokens, lex_diag) = tokenize(code);
        assert!(!lex_diag.has_errors());
        let (expr, parse_diag) = parse(&tokens);
        assert!(!parse_diag.has_errors());
        let expr = expr.unwrap();

        let mut checker = TypeChecker::new();
        let _ = checker.check_program(&expr);

        // Root ExprId is deterministic and indexed in expr_types_by_id
        let root_id = checker.get_expr_id(&expr).expect("root expr must have ExprId");
        assert!(checker.get_expr_type_by_id(root_id).is_some());
        assert!(!checker.get_expr_types_by_id().is_empty());

        // Moving/cloning AST and re-building ExprIdIndex yields identical ExprId and resolves the same type!
        let cloned = expr.clone();
        let cloned_index = karte_hir::ExprIdIndex::build(&cloned);
        assert_eq!(cloned_index.len(), checker.expr_id_index().len());
        let cloned_root_id = cloned_index.id_of(&cloned).expect("cloned root must have ExprId");
        assert_eq!(cloned_root_id, root_id);
        assert_eq!(
            checker.get_expr_type_by_id(cloned_root_id),
            checker.get_expr_type_by_id(root_id)
        );

        // Verify float type recorded in expr_types_by_id
        let has_f64 = checker
            .get_expr_types_by_id()
            .values()
            .any(|ty| *ty == Type::Float(FloatKind::F64));
        assert!(has_f64, "expected Float(F64) in ExprId-keyed type map");
    }
}

#[cfg(test)]
mod wave3_ergonomics_and_never_panic_tests {
    use super::*;
    use karte_hir::TypeChecker;
    use karte_lexer::tokenize;

    fn parse_and_check(code: &str) -> (Option<Expr>, karte_diagnostics::DiagnosticBag) {
        let (tokens, lex_diag) = tokenize(code);
        assert!(
            !lex_diag.has_errors(),
            "unexpected lex errors in:\n{}\n{:?}",
            code,
            lex_diag
        );
        let (expr, parse_diag) = parse(&tokens);
        assert!(
            !parse_diag.has_errors(),
            "unexpected parse errors in:\n{}\n{:?}",
            code,
            parse_diag
        );
        let expr = expr.expect("expected parsed expr");
        let mut checker = TypeChecker::new();
        let _ = checker.check_program(&expr);
        (Some(expr), checker.into_diagnostics())
    }

    #[test]
    fn test_wave3_block_statement_semicolons_exempt_for_if_match_handle() {
        let code = r#"
effect Ask { fn get() -> number }

fn helper(x: number) -> () {
    if x > 0 {
        print(x);
    }
    if x > 1 {
        print(1);
    } else {
        print(2);
    }
    match x {
        0 => print(0),
        _ => print(x)
    }
    handle (perform Ask.get()) {
        Ask.get() => resume(1)
    }
    while false {
        break;
    }
}

fn main() -> number {
    helper(3);
    0
}
"#;
        let (_, diag) = parse_and_check(code);
        assert!(
            !diag.has_errors(),
            "if/if-else/match/handle/while statements without trailing semicolons should pass: {:?}",
            diag
        );
    }

    #[test]
    fn test_wave3_builtin_postfix_chaining_and_unary_operators() {
        let code = r#"
fn main() -> number {
    let s = "  hello  ";
    let a: number = trim(s).len();
    let b: number = to_string(42)[0];
    let c: f64 = abs(-5) as f64;
    let arr = [1, 2, 3];
    let d: number = len(arr) + 1;
    let e: number = -abs(-10);
    let f: number = --5;
    let g: bool = !!true;
    let x = 7;
    let rr: &&number = &&x;
    let val: number = **rr;
    if g { a + b + (c as number) + d + e + f + val } else { 0 }
}
"#;
        let (_, diag) = parse_and_check(code);
        assert!(
            !diag.has_errors(),
            "builtin postfix chaining & chained unary ops should parse and type-check: {:?}",
            diag
        );
    }

    #[test]
    fn test_wave3_if_let_without_else_passes_exhaustiveness() {
        let code = r#"
fn main() -> number {
    let opt = Some(42);
    if let Some(v) = opt {
        print(v);
    }
    if let Some(v) = opt {
        print(v)
    }
    0
}
"#;
        let (_, diag) = parse_and_check(code);
        assert!(
            !diag.has_errors(),
            "1-arm `if let` without else should desugar to exhaustive match: {:?}",
            diag
        );
    }

    #[test]
    fn test_wave3_tuple_destructuring_and_let_mut_and_loop_shadow_warning() {
        let code = r#"
fn main() -> number {
    let pair = (10, "hi");
    let (a, b) = pair;
    let triple = (1, 2, 3);
    let (mut x, _, z) = triple;
    x = x + a + z;
    let mut acc = 0;
    let mut i = 0;
    while i < 3 {
        acc = acc + i;
        i = i + 1;
    }
    x + acc + len(b)
}
"#;
        let (_, diag) = parse_and_check(code);
        assert!(
            !diag.has_errors(),
            "tuple destructuring and `let mut` should pass cleanly: {:?}",
            diag
        );

        // Shadowing outer variable with `let` inside a loop must emit a warning
        let shadow_in_loop = r#"
fn main() -> number {
    let mut result = 0;
    let mut i = 0;
    while i < 3 {
        let result = result + i;
        let _keep = result;
        i = i + 1;
    }
    result
}
"#;
        let (_, shadow_diag) = parse_and_check(shadow_in_loop);
        assert!(
            !shadow_diag.has_errors(),
            "shadowing inside loop should warn, not error: {:?}",
            shadow_diag
        );
        assert!(
            shadow_diag
                .diagnostics
                .iter()
                .any(|d| d.message.contains("循环体内") && d.message.contains("result")),
            "expected loop-shadowing warning, got: {:?}",
            shadow_diag.diagnostics
        );
    }

    #[test]
    fn test_wave3_adversarial_never_panic_fuzz_suite() {
        // 100+ adversarial / malformed / boundary inputs across Lexer + Parser + TypeChecker
        let mut cases: Vec<String> = vec![
            // Empty & whitespace
            "".into(),
            "   \n\t\r  ".into(),
            "// comment only".into(),
            "/* unterminated block comment".into(),
            "/* nested /* comment".into(),
            // Bare keywords & EOF after every single keyword / token
            "let".into(),
            "let mut".into(),
            "let mut x".into(),
            "let x =".into(),
            "let x:".into(),
            "let (".into(),
            "let (a,".into(),
            "let (a, b)".into(),
            "let (a, b) =".into(),
            "let Point {".into(),
            "let Point { x:".into(),
            "fn".into(),
            "fn f".into(),
            "fn f<".into(),
            "fn f<T".into(),
            "fn f<T>(".into(),
            "fn f(x:".into(),
            "fn f() ->".into(),
            "fn f() -> number with".into(),
            "fn f() -> number with <".into(),
            "fn f() -> number with Ask |".into(),
            "fn f() {".into(),
            "pub".into(),
            "pub fn".into(),
            "pub struct".into(),
            "pub enum".into(),
            "pub effect".into(),
            "kernel".into(),
            "kernel fn".into(),
            "kernel fn k(".into(),
            "struct".into(),
            "struct S".into(),
            "struct S<".into(),
            "struct S {".into(),
            "struct S { x:".into(),
            "enum".into(),
            "enum E".into(),
            "enum E {".into(),
            "enum E { A(".into(),
            "effect".into(),
            "effect Ask".into(),
            "effect Ask {".into(),
            "effect Ask { fn".into(),
            "effect Ask { fn op(".into(),
            "effect Ask { fn op() ->".into(),
            "if".into(),
            "if true".into(),
            "if true {".into(),
            "if true { 1 } else".into(),
            "if let".into(),
            "if let Some(x)".into(),
            "if let Some(x) =".into(),
            "if let Some(x) = opt".into(),
            "while".into(),
            "while true".into(),
            "for".into(),
            "for i".into(),
            "for i in".into(),
            "for i in 0..".into(),
            "match".into(),
            "match x".into(),
            "match x {".into(),
            "match x { 1 =>".into(),
            "match x { 1 if".into(),
            "perform".into(),
            "perform Ask".into(),
            "perform Ask.".into(),
            "perform Ask.op".into(),
            "perform Ask.op(".into(),
            "resume".into(),
            "resume(".into(),
            "handle".into(),
            "handle x".into(),
            "handle x {".into(),
            "handle x { Ask.".into(),
            "handle x { Ask.op(".into(),
            "handle x { Ask.op() =>".into(),
            "handle x { return(".into(),
            "handle x { return(v) =>".into(),
            "handle 1(x)".into(),
            "handle 1(x) { 1 }".into(),
            "handle 1(x) { 1 } in".into(),
            "return".into(),
            "break".into(),
            "continue".into(),
            "module".into(),
            "import".into(),
            "import a::".into(),
            "from".into(),
            "box".into(),
            "arc".into(),
            "free".into(),
            "retain".into(),
            "release".into(),
            "len(".into(),
            "abs(".into(),
            "min(1,".into(),
            "clamp(1, 2,".into(),
            "trim(".into(),
            "substring(\"a\", 0,".into(),
            "unsafe_load(".into(),
            "unsafe_store(1,".into(),
            // Malformed operators, literals, strings, chars, floats, Unicode
            "+".into(),
            "-".into(),
            "*".into(),
            "/".into(),
            "&&".into(),
            "||".into(),
            "!".into(),
            "~".into(),
            "=".into(),
            "==".into(),
            "->".into(),
            "=>".into(),
            "::".into(),
            "..".into(),
            "..=".into(),
            "\"unterminated string".into(),
            "\"bad \\q escape\"".into(),
            "'".into(),
            "''".into(),
            "'\\'".into(),
            "0x".into(),
            "0b".into(),
            "999999999999999999999999999999999999999".into(),
            "1.2.3.4".into(),
            "1.5e".into(),
            "1.5e+".into(),
            "fn f(x: Box<Option<) {}".into(),
            "fn f(x: fn(number) ->) {}".into(),
            "fn f(x: [) {}".into(),
            "fn f(x: (number,) ->) {}".into(),
            "let x = 1 as ;".into(),
            "let x = a.b.c.;".into(),
            "let x = a[;".into(),
            "let x = |a, b: |".into(),
            "let x = ||".into(),
            "@@@ ### $$$ ???".into(),
            "变量名 + 🚀 + λ".into(),
            "fn \u{0000}() {}".into(),
            // Deep nesting (must return ExpressionTooDeep, NEVER stack overflow!)
            format!("{}1{}", "(".repeat(400), ")".repeat(400)),
            format!("{}1{}", "{".repeat(400), "}".repeat(400)),
            format!("{}1", "-".repeat(400)),
            format!("{}true", "!".repeat(400)),
            format!("{}x", "*".repeat(400)),
            format!("{}x", "&".repeat(400)),
            format!(
                "fn f(x: {}number{}) -> number {{ 0 }}",
                "Box<".repeat(300),
                ">".repeat(300)
            ),
            format!(
                "fn main() -> number {{ {} 0 {} }}",
                "if true { ".repeat(300),
                " }".repeat(300)
            ),
        ];

        // Add 30 deterministic pseudo-random token streams
        let vocab = [
            "let", "mut", "fn", "pub", "struct", "enum", "effect", "perform", "handle", "resume",
            "with", "if", "else", "while", "for", "in", "match", "return", "break", "continue",
            "(", ")", "{", "}", "[", "]", "<", ">", ">>", "=>", "->", ":", "::", ".", ",", ";",
            "=", "+", "-", "*", "&", "&&", "!", "x", "Ask", "1", "3.14", "\"s\"", "_", "as",
        ];
        let mut seed: u64 = 0x5EED_CAFE_BABE_1234;
        for _ in 0..30 {
            let mut s = String::new();
            for _ in 0..24 {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                let idx = ((seed >> 33) as usize) % vocab.len();
                s.push_str(vocab[idx]);
                s.push(' ');
            }
            cases.push(s);
        }

        assert!(cases.len() >= 150, "fuzz suite must cover 100+ cases");

        for (idx, input) in cases.iter().enumerate() {
            let (tokens, _lex_diag) = tokenize(input);
            let (expr_opt, _parse_diag) = parse(&tokens);
            if let Some(expr) = expr_opt {
                let mut checker = TypeChecker::new();
                let _ = checker.check_program(&expr);
            }
            // Also exercise Project mode parsing
            let (proj_opt, _proj_diag) = parse_with_type_check(&tokens, ParserMode::Project, None);
            let _ = (idx, proj_opt);
        }
    }
}

#[cfg(test)]
mod wave5_inference_and_lsp_info_tests {
    use super::*;
    use karte_hir::effects::EffectId;
    use karte_hir::type_checker::{type_check_for_lsp, type_check_for_lsp_with_context};
    use karte_hir::{ModuleContext, Statement, Type};
    use karte_lexer::tokenize;

    fn parse_and_lsp_check(code: &str) -> (Expr, karte_hir::LspTypeInfo) {
        let (tokens, lex_diag) = tokenize(code);
        assert!(
            !lex_diag.has_errors(),
            "lex errors for `{}`: {:?}",
            code,
            lex_diag
        );
        let (expr_opt, parse_diag) = parse(&tokens);
        assert!(
            !parse_diag.has_errors(),
            "parse errors for `{}`: {:?}",
            code,
            parse_diag
        );
        let expr = expr_opt.expect("expected parsed AST");
        let lsp_info = type_check_for_lsp(&expr);
        (expr, lsp_info)
    }

    #[test]
    fn test_wave5_private_fn_omitted_return_type_and_effects_inferred() {
        let code = r#"
effect Ask {
    fn get_bias() -> number;
}

effect Fail {
    fn fail_with(code: number) -> number;
}

fn inner_add(x: number) {
    let base = perform Ask.get_bias();
    x + base
}

fn mid_compute(y: number) {
    let doubled = y * 2;
    doubled + inner_add(y)
}

fn explicit_ret_inferred_eff(y: number) -> number {
    inner_add(y)
}

pub fn safe_div(a: number, b: number) -> number with Fail {
    if b == 0 {
        perform Fail.fail_with(100)
    } else {
        a / b
    }
}

pub fn unannotated_pub_helper(x: number) {
    x + 1
}

fn main() -> number {
    let r = handle {
        let a = mid_compute(10);
        let b = explicit_ret_inferred_eff(5);
        let c = safe_div(a + b, 2);
        unannotated_pub_helper(c)
    } {
        Ask.get_bias() => resume(7),
        Fail.fail_with(code) => code,
    };
    r
}
"#;
        let (expr, info) = parse_and_lsp_check(code);
        assert!(
            !info.diagnostics.has_errors(),
            "expected clean type check, got: {:?}",
            info.diagnostics
        );

        // Verify parser kept omitted return_type as None (NOT Some(Type::Unit)) and effects as None
        if let Expr::Block { statements, .. } = &expr {
            let inner_stmt = statements.iter().find_map(|s| match s {
                Statement::FunctionDef {
                    name,
                    return_type,
                    effects,
                    ..
                } if name == "inner_add" => Some((return_type, effects)),
                _ => None,
            });
            let (ret_ann, eff_ann) = inner_stmt.expect("inner_add FunctionDef");
            assert!(
                ret_ann.is_none(),
                "omitted return type must parse as None, not Unit"
            );
            assert!(eff_ann.is_none(), "omitted effects must parse as None");
        }

        // Verify FunctionSignature metadata for private unannotated fns
        let inner_sig = info
            .function_signatures
            .get("inner_add")
            .expect("inner_add signature");
        assert_eq!(inner_sig.return_type, Type::Number);
        assert!(inner_sig.effects.effects.contains(&EffectId::new("Ask")));
        assert_eq!(inner_sig.effects.effects.len(), 1);
        assert!(inner_sig.effects.tail.is_none());
        assert!(!inner_sig.has_explicit_return_type);
        assert!(!inner_sig.has_explicit_effects);
        assert!(!inner_sig.is_pub);
        assert!(!inner_sig.is_kernel);

        let mid_sig = info
            .function_signatures
            .get("mid_compute")
            .expect("mid_compute signature");
        assert_eq!(mid_sig.return_type, Type::Number);
        assert!(mid_sig.effects.effects.contains(&EffectId::new("Ask")));
        assert_eq!(mid_sig.effects.effects.len(), 1);
        assert!(mid_sig.effects.tail.is_none());
        assert!(!mid_sig.has_explicit_return_type);
        assert!(!mid_sig.has_explicit_effects);
        assert!(!mid_sig.is_pub);

        let explicit_ret_sig = info
            .function_signatures
            .get("explicit_ret_inferred_eff")
            .expect("explicit_ret_inferred_eff signature");
        assert_eq!(explicit_ret_sig.return_type, Type::Number);
        assert!(explicit_ret_sig.effects.effects.contains(&EffectId::new("Ask")));
        assert!(explicit_ret_sig.has_explicit_return_type);
        assert!(!explicit_ret_sig.has_explicit_effects);

        // Verify pub fn explicit vs unannotated
        let safe_div_sig = info
            .function_signatures
            .get("safe_div")
            .expect("safe_div signature");
        assert_eq!(safe_div_sig.return_type, Type::Number);
        assert!(safe_div_sig.effects.effects.contains(&EffectId::new("Fail")));
        assert!(safe_div_sig.has_explicit_return_type);
        assert!(safe_div_sig.has_explicit_effects);
        assert!(safe_div_sig.is_pub);

        let pub_unann_sig = info
            .function_signatures
            .get("unannotated_pub_helper")
            .expect("unannotated_pub_helper signature");
        assert_eq!(pub_unann_sig.return_type, Type::Number);
        assert!(pub_unann_sig.effects.is_pure());
        assert!(!pub_unann_sig.has_explicit_return_type);
        assert!(!pub_unann_sig.has_explicit_effects);
        assert!(pub_unann_sig.is_pub);
    }

    #[test]
    fn test_wave5_forward_call_omitted_return_and_effects_converge_without_pollution() {
        // `mid_compute` is declared BEFORE `inner_add`, and performs `Log` in addition to calling `inner_add` (which performs `Ask`).
        // Both return types and effect rows must converge accurately, and `Log` must NOT leak into `inner_add`!
        let code = r#"
effect Ask {
    fn get_bias() -> number;
}

effect Log {
    fn emit(v: number) -> ();
}

fn mid_compute(y: number) {
    perform Log.emit(y);
    let doubled = y * 2;
    doubled + inner_add(y)
}

fn inner_add(x: number) {
    let base = perform Ask.get_bias();
    x + base
}

fn main() {
    handle {
        mid_compute(10)
    } {
        Ask.get_bias() => resume(5),
        Log.emit(_v) => resume(()),
    }
}
"#;
        let (_expr, info) = parse_and_lsp_check(code);
        assert!(
            !info.diagnostics.has_errors(),
            "forward-referenced unannotated fns should type-check cleanly: {:?}",
            info.diagnostics
        );

        let inner_sig = info
            .function_signatures
            .get("inner_add")
            .expect("inner_add signature");
        assert_eq!(inner_sig.return_type, Type::Number);
        assert!(inner_sig.effects.effects.contains(&EffectId::new("Ask")));
        assert!(
            !inner_sig.effects.effects.contains(&EffectId::new("Log")),
            "caller's Log effect must NOT pollute forward-called inner_add: {:?}",
            inner_sig.effects
        );
        assert!(inner_sig.effects.tail.is_none());

        let mid_sig = info
            .function_signatures
            .get("mid_compute")
            .expect("mid_compute signature");
        assert_eq!(mid_sig.return_type, Type::Number);
        assert!(mid_sig.effects.effects.contains(&EffectId::new("Ask")));
        assert!(mid_sig.effects.effects.contains(&EffectId::new("Log")));
        assert!(mid_sig.effects.tail.is_none());

        let main_sig = info.function_signatures.get("main").expect("main signature");
        assert_eq!(main_sig.return_type, Type::Number);
        assert!(main_sig.effects.is_pure());
        assert!(!main_sig.has_explicit_return_type);

        // Negative test: calling forward-declared unannotated effectful fn from main WITHOUT handle must error
        let unhandled_code = r#"
effect Ask {
    fn get_bias() -> number;
}

fn main() {
    mid_compute(10)
}

fn mid_compute(y: number) {
    y + inner_add(y)
}

fn inner_add(x: number) {
    x + perform Ask.get_bias()
}
"#;
        let (_uexpr, uinfo) = parse_and_lsp_check(unhandled_code);
        assert!(
            uinfo.diagnostics.has_errors(),
            "main forward-calling unannotated effectful fn without handle MUST report unhandled Ask"
        );
    }

    #[test]
    fn test_wave5_unit_bodies_and_let_binding_lsp_info() {
        let code = r#"
fn noop() {}

fn side_effect_only(x: number) {
    let _copy = x + 1;
}

fn pair_maker(n: number) {
    (n, n + 1)
}

fn main() {
    noop();
    side_effect_only(3);
    let inferred_num = 10 + 20;
    let mut mutable_num = inferred_num * 2;
    mutable_num = mutable_num + 1;
    let explicit_num: number = mutable_num;
    let (left, right) = pair_maker(explicit_num);
    let _sum = left + right;
}
"#;
        let (expr, info) = parse_and_lsp_check(code);
        assert!(
            !info.diagnostics.has_errors(),
            "unit bodies and let bindings should pass: {:?}",
            info.diagnostics
        );

        assert_eq!(
            info.function_signatures.get("noop").unwrap().return_type,
            Type::Unit
        );
        assert_eq!(
            info.function_signatures
                .get("side_effect_only")
                .unwrap()
                .return_type,
            Type::Unit
        );
        assert_eq!(
            info.function_signatures.get("main").unwrap().return_type,
            Type::Unit
        );
        assert_eq!(
            info.function_signatures
                .get("pair_maker")
                .unwrap()
                .return_type,
            Type::Tuple(vec![Type::Number, Type::Number])
        );

        // Verify LetBindingInfo & let_binding_types expose exact inferred types and explicit flags,
        // and omit synthetic `__tuple_tmp_*` bindings
        assert!(
            !info
                .let_bindings
                .iter()
                .any(|b| b.name.starts_with("__tuple_tmp_")),
            "synthetic tuple temps must not appear in let_bindings"
        );

        let find_binding = |name: &str| {
            info.let_bindings
                .iter()
                .find(|b| b.name == name)
                .unwrap_or_else(|| panic!("missing let_binding `{}`", name))
        };

        let b_inferred = find_binding("inferred_num");
        assert_eq!(b_inferred.inferred_type, Type::Number);
        assert!(!b_inferred.has_explicit_annotation);
        assert_eq!(
            info.let_binding_types
                .get(&(b_inferred.span.start, b_inferred.span.end)),
            Some(&Type::Number)
        );

        let b_mut = find_binding("mutable_num");
        assert_eq!(b_mut.inferred_type, Type::Number);
        assert!(!b_mut.has_explicit_annotation);

        let b_explicit = find_binding("explicit_num");
        assert_eq!(b_explicit.inferred_type, Type::Number);
        assert!(b_explicit.has_explicit_annotation);

        let b_left = find_binding("left");
        assert_eq!(b_left.inferred_type, Type::Number);
        assert!(!b_left.has_explicit_annotation);

        let b_right = find_binding("right");
        assert_eq!(b_right.inferred_type, Type::Number);
        assert!(!b_right.has_explicit_annotation);

        // Also verify type_check_for_lsp_with_context entry point and ExprId table
        let ctx_info = type_check_for_lsp_with_context(&expr, ModuleContext::default());
        assert!(!ctx_info.diagnostics.has_errors());
        assert!(!ctx_info.expr_types_by_id.is_empty());
        assert_eq!(ctx_info.let_bindings.len(), info.let_bindings.len());
    }
}

#[cfg(test)]
mod wave7c_modern_patterns_and_wave8_builtins_tests {
    use super::*;
    use karte_hir::{type_check, Type};
    use karte_lexer::tokenize;

    fn check_code(code: &str) -> (Type, karte_diagnostics::DiagnosticBag) {
        let (tokens, lex_diag) = tokenize(code);
        assert!(
            !lex_diag.has_errors(),
            "lex errors for `{}`: {:?}",
            code,
            lex_diag
        );
        let (expr_opt, parse_diag) = parse(&tokens);
        assert!(
            !parse_diag.has_errors(),
            "parse errors for `{}`: {:?}",
            code,
            parse_diag
        );
        let expr = expr_opt.expect("expected parsed AST");
        type_check(&expr)
    }

    #[test]
    fn test_wave7c_tuple_patterns_and_exhaustiveness() {
        // Exhaustive tuple pattern with nested Option
        let ok = r#"
fn f(pair: (number, Option<number>)) -> number {
    match pair {
        (0, Some(x)) => x + 1,
        (n, Some(x)) => n + x,
        (n, None) => n,
    }
}
"#;
        let (_, diag) = check_code(ok);
        assert!(!diag.has_errors(), "tuple pattern match should pass: {:?}", diag);

        // Non-exhaustive bool tuple missing `(false, false)`
        let miss = r#"
fn f(pair: (bool, bool)) -> number {
    match pair {
        (true, true) => 1,
        (true, false) => 2,
        (false, true) => 3,
    }
}
"#;
        let (_, miss_diag) = check_code(miss);
        assert!(miss_diag.has_errors(), "missing (false, false) must error");
        let msg: String = miss_diag
            .diagnostics
            .iter()
            .map(|d| d.message.as_str())
            .collect::<Vec<_>>()
            .join("; ");
        assert!(
            msg.contains("(false, false)"),
            "expected `(false, false)` witness, got: {}",
            msg
        );

        // Unit pattern `()`
        let unit_ok = r#"
fn f(u: ()) -> number {
    match u {
        () => 42,
    }
}
"#;
        let (_, unit_diag) = check_code(unit_ok);
        assert!(!unit_diag.has_errors(), "unit pattern should be exhaustive: {:?}", unit_diag);
    }

    #[test]
    fn test_wave7c_range_string_float_patterns() {
        // Inclusive, half-open, negative, and char ranges
        let range_ok = r#"
fn classify(n: number) -> number {
    match n {
        -10..=-1 => -1,
        0 => 0,
        1..=5 => 1,
        6..10 => 2,
        'a'..='z' => 3,
        _ => 99,
    }
}
"#;
        let (_, diag) = check_code(range_ok);
        assert!(!diag.has_errors(), "valid range patterns should pass: {:?}", diag);

        // Range subsumption redundancy: `5` after `1..=10` produces redundant warning
        let range_red = r#"
fn classify(n: number) -> number {
    match n {
        1..=10 => 1,
        5 => 2,
        _ => 0,
    }
}
"#;
        let (_, red_diag) = check_code(range_red);
        assert!(!red_diag.has_errors());
        assert!(
            red_diag
                .diagnostics
                .iter()
                .any(|d| d.message.contains("冗余")),
            "5 after 1..=10 should emit redundant warning: {:?}",
            red_diag
        );

        // Reversed/empty range error
        let bad_range = r#"
fn f(n: number) -> number {
    match n {
        10..=1 => 1,
        _ => 0,
    }
}
"#;
        let (_, bad_range_diag) = check_code(bad_range);
        assert!(bad_range_diag.has_errors(), "reversed range 10..=1 must fail");

        // String & Float literal patterns
        let str_float_ok = r#"
fn cmd(s: string) -> number {
    match s {
        "start" => 1,
        "stop" => 2,
        _ => 0,
    }
}

fn approx(x: f64) -> number {
    match x {
        0.0 => 0,
        3.14 => 1,
        -0.5 => 2,
        _ => 3,
    }
}
"#;
        let (_, sf_diag) = check_code(str_float_ok);
        assert!(
            !sf_diag.has_errors(),
            "string and float patterns should pass: {:?}",
            sf_diag
        );

        // Non-exhaustive string pattern without wildcard must error
        let str_miss = r#"
fn cmd(s: string) -> number {
    match s {
        "start" => 1,
    }
}
"#;
        let (_, str_miss_diag) = check_code(str_miss);
        assert!(str_miss_diag.has_errors(), "string match without _ must fail");
    }

    #[test]
    fn test_wave7c_binding_at_and_struct_rest_patterns() {
        let code = r#"
struct Point { x: number, y: number, z: number }

fn test_bindings(opt: Option<number>, n: number, p: Point) -> number {
    let a = match opt {
        whole @ Some(v) => {
            let _keep: Option<number> = whole;
            v
        },
        None => 0,
    };
    let b = match n {
        small @ 1..=10 => small * 2,
        _ => 0,
    };
    let c = match p {
        pt @ Point { x, .. } => pt.y + x,
    };
    a + b + c
}
"#;
        let (_, diag) = check_code(code);
        assert!(
            !diag.has_errors(),
            "@ binding and struct rest `..` patterns should pass: {:?}",
            diag
        );

        // Maranget exhaustiveness sees through `x @ Some(true)` -> missing `Some(false)`!
        let bind_miss = r#"
fn f(opt: Option<bool>) -> number {
    match opt {
        _w @ Some(true) => 1,
        None => 0,
    }
}
"#;
        let (_, bm_diag) = check_code(bind_miss);
        assert!(bm_diag.has_errors());
        assert!(
            bm_diag
                .diagnostics
                .iter()
                .any(|d| d.message.contains("Some(false)")),
            "expected Some(false) missing witness through @ binding: {:?}",
            bm_diag
        );

        // Struct rest with literal `Point { x: 0, .. }` is NOT exhaustive!
        let rest_miss = r#"
struct Point { x: number, y: number }
fn f(p: Point) -> number {
    match p {
        Point { x: 0, .. } => 1,
    }
}
"#;
        let (_, rm_diag) = check_code(rest_miss);
        assert!(
            rm_diag.has_errors(),
            "Point {{ x: 0, .. }} must be non-exhaustive"
        );
    }

    #[test]
    fn test_wave8_sys_and_string_builder_builtin_signatures() {
        let ok = r#"
fn exercise_builtins() -> string {
    let content: string = sys_read_file("a.txt");
    let w_rc: number = sys_write_file("b.txt", content);
    let exists: bool = sys_file_exists("b.txt");
    let rm_rc: number = sys_remove_file("b.txt");
    let _u: () = sys_eprintln("hello stderr");
    let home: string = sys_env_get("HOME");
    let t0: number = sys_clock_ns();

    let sb: number = sb_new(64);
    let sb = sb_push_str(sb, home);
    let sb = sb_push_char(sb, 32);
    let sb = sb_push_int(sb, w_rc + rm_rc + t0);
    let _n: number = sb_len(sb);
    let out: string = sb_finish(sb);
    if exists { out } else { "" }
}
"#;
        let (_, diag) = check_code(ok);
        assert!(
            !diag.has_errors(),
            "all 13 sys_* and sb_* builtins must type-check cleanly: {:?}",
            diag
        );

        // Negative: wrong argument type to sys_read_file
        let bad = r#"
fn bad_call() -> string {
    sys_read_file(123)
}
"#;
        let (_, bad_diag) = check_code(bad);
        assert!(
            bad_diag.has_errors(),
            "passing number to sys_read_file(path: string) must fail"
        );
    }
}
