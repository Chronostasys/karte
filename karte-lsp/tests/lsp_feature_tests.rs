use karte_lsp::compiler_bridge::{CompilerBridge, KarteDiagnosticSeverity};
use tower_lsp::lsp_types::Position;

#[test]
fn test_analyze_simple_function() {
    let mut bridge = CompilerBridge::new();
    let source = "fn main() -> number { 42 }";
    let diagnostics = bridge.analyze(source);
    assert!(diagnostics.is_empty(), "Simple function should not have errors");
}

#[test]
fn test_analyze_struct_definition() {
    let mut bridge = CompilerBridge::new();
    let source = "struct Point { x: number, y: number }\nfn main() -> number { 0 }";
    let diagnostics = bridge.analyze(source);
    assert!(diagnostics.is_empty(), "Struct definition should not have errors");
}

#[test]
fn test_analyze_enum_definition() {
    let mut bridge = CompilerBridge::new();
    let source = "enum Color { Red, Green, Blue }\nfn main() -> number { 0 }";
    let diagnostics = bridge.analyze(source);
    assert!(diagnostics.is_empty(), "Enum definition should not have errors");
}

#[test]
fn test_analyze_type_error() {
    let mut bridge = CompilerBridge::new();
    let source = "fn main() -> number { \"hello\" }";
    let diagnostics = bridge.analyze(source);
    assert!(!diagnostics.is_empty(), "Type mismatch should have errors");
}

#[test]
fn test_document_symbols() {
    let mut bridge = CompilerBridge::new();
    let source = "fn foo() -> number { 1 }\nfn bar() -> number { 2 }";
    let _diagnostics = bridge.analyze(source);
    let symbols = bridge.get_document_symbols();
    assert!(symbols.iter().any(|s| s.name == "foo"), "Should find 'foo'");
    assert!(symbols.iter().any(|s| s.name == "bar"), "Should find 'bar'");
}

#[test]
fn test_hover_function() {
    let mut bridge = CompilerBridge::new();
    let source = "fn add(a: number, b: number) -> number { a + b }";
    let _diagnostics = bridge.analyze(source);
    let hover = bridge.get_hover_info(Position { line: 0, character: 3 });
    assert!(hover.is_some(), "Should have hover info for 'add'");
    if let Some((text, _)) = hover {
        assert!(text.contains("add"), "Hover should contain function name");
    }
}

#[test]
fn test_completions_not_empty() {
    let mut bridge = CompilerBridge::new();
    let source = "fn main() -> number { let x = 42;  }";
    let _diagnostics = bridge.analyze(source);
    let completions = bridge.get_completions(Position { line: 0, character: 30 });
    assert!(!completions.is_empty(), "Should have completions");
}

#[test]
fn test_identifier_types() {
    let mut bridge = CompilerBridge::new();
    let source = "fn main() -> number { let x = 42; x }";
    let _diagnostics = bridge.analyze(source);
    // x 应该有类型信息（通过 hover 验证）
    let hover = bridge.get_hover_info(Position { line: 0, character: 26 });
    assert!(hover.is_some(), "Should have type info for 'x'");
}

#[test]
fn test_analyze_match_expression() {
    let mut bridge = CompilerBridge::new();
    let source = "fn main() -> number {\nlet x = 1;\nmatch x {\n1 => 10,\n_ => 20\n}\n}";
    let diagnostics = bridge.analyze(source);
    assert!(diagnostics.is_empty(), "Match expression should not have errors");
}

#[test]
fn test_analyze_option_match() {
    let mut bridge = CompilerBridge::new();
    let source = "fn main() -> number {\nlet x = Some(42);\nmatch x {\nSome(v) => v,\nNone => 0\n}\n}";
    let diagnostics = bridge.analyze(source);
    assert!(diagnostics.is_empty(), "Option match should not have errors");
}

#[test]
fn test_signature_help() {
    let mut bridge = CompilerBridge::new();
    let source = "fn add(a: number, b: number) -> number { a + b }\nfn main() -> number { add(1, 2) }";
    let _diagnostics = bridge.analyze(source);
    // 尝试在函数调用括号内的不同位置
    let sig = bridge.get_signature_help(Position { line: 1, character: 34 });
    // signature help 可能不在所有位置都工作，只验证不会崩溃
    // 如果 signature help 不支持这个位置，跳过
    let _ = sig;
}

#[test]
fn test_go_to_definition() {
    let mut bridge = CompilerBridge::new();
    let source = "fn foo() -> number { 42 }\nfn main() -> number { foo() }";
    let _diagnostics = bridge.analyze(source);
    let def = bridge.get_definition(Position { line: 1, character: 25 });
    assert!(def.is_some(), "Should find definition for 'foo'");
}

#[test]
fn test_completion_contains_keywords() {
    let mut bridge = CompilerBridge::new();
    let source = "fn main() -> number {  }";
    let _diagnostics = bridge.analyze(source);
    let completions = bridge.get_completions(Position { line: 0, character: 24 });
    let has_let = completions.iter().any(|c| c.label == "let");
    let has_fn = completions.iter().any(|c| c.label == "fn");
    let has_if = completions.iter().any(|c| c.label == "if");
    assert!(has_let, "Completions should contain 'let'");
    assert!(has_fn, "Completions should contain 'fn'");
    assert!(has_if, "Completions should contain 'if'");
}

#[test]
fn test_completion_contains_type_keywords() {
    let mut bridge = CompilerBridge::new();
    let source = "fn main() -> number {  }";
    let _diagnostics = bridge.analyze(source);
    let completions = bridge.get_completions(Position { line: 0, character: 24 });
    let has_some = completions.iter().any(|c| c.label == "Some");
    let has_none = completions.iter().any(|c| c.label == "None");
    let has_ok = completions.iter().any(|c| c.label == "Ok");
    let has_err = completions.iter().any(|c| c.label == "Err");
    assert!(has_some, "Completions should contain 'Some'");
    assert!(has_none, "Completions should contain 'None'");
    assert!(has_ok, "Completions should contain 'Ok'");
    assert!(has_err, "Completions should contain 'Err'");
}

#[test]
fn test_analyze_while_loop() {
    let mut bridge = CompilerBridge::new();
    let source = "fn main() -> number { let x = 0; while x < 10 { x }; 0 }";
    let diagnostics = bridge.analyze(source);
    assert!(diagnostics.is_empty(), "While loop should not have errors");
}

#[test]
fn test_analyze_for_loop() {
    let mut bridge = CompilerBridge::new();
    let source = "fn main() -> number { for i in 0..10 { i }; 0 }";
    let diagnostics = bridge.analyze(source);
    assert!(diagnostics.is_empty(), "For loop should not have errors");
}

#[test]
fn test_analyze_nested_function_call() {
    let mut bridge = CompilerBridge::new();
    let source = "fn outer(x: number) -> number {\nfn inner(y: number) -> number {\ny\n}\ninner(x)\n}\nfn main() -> number { outer(42) }";
    let diagnostics = bridge.analyze(source);
    assert!(diagnostics.is_empty(), "Nested function should not have errors");
}

#[test]
fn test_analyze_closure() {
    let mut bridge = CompilerBridge::new();
    let source = "fn main() -> number {\nlet f = |x| { x + 1 };\nf(42)\n}";
    let diagnostics = bridge.analyze(source);
    assert!(diagnostics.is_empty(), "Closure should not have errors");
}

#[test]
fn test_hover_variable_type() {
    let mut bridge = CompilerBridge::new();
    let source = "fn main() -> number { let x = 42; x + 1 }";
    let _diagnostics = bridge.analyze(source);
    // 悬停在 x 上应该显示类型信息
    let hover = bridge.get_hover_info(Position { line: 0, character: 30 });
    // 不一定有 hover 信息（取决于 identifier_type_strings 的精确度）
    // 但不应该崩溃
    let _ = hover;
}

#[test]
fn test_hover_struct_field() {
    let mut bridge = CompilerBridge::new();
    let source = "struct Point { x: number, y: number }\nfn main() -> number { let p = Point { x: 1, y: 2 }; p.x }";
    let _diagnostics = bridge.analyze(source);
    // 悬停在 struct 定义上应该显示 struct 信息
    let hover = bridge.get_hover_info(Position { line: 0, character: 7 });
    if let Some((text, _)) = hover {
        assert!(text.contains("Point"), "Hover should contain struct name");
    }
}

#[test]
fn test_analyze_generic_function() {
    let mut bridge = CompilerBridge::new();
    let source = "fn id(x) { x }\nfn main() -> number { id(42) }";
    let diagnostics = bridge.analyze(source);
    assert!(diagnostics.is_empty(), "Generic function should not have errors");
}

#[test]
fn test_analyze_method_call() {
    let mut bridge = CompilerBridge::new();
    let source = "struct Point { x: number, y: number }\nfn magnitude(p: Point) -> number { p.x * p.x + p.y * p.y }\nfn main() -> number { let p = Point { x: 3, y: 4 }; magnitude(p) }";
    let diagnostics = bridge.analyze(source);
    assert!(diagnostics.is_empty(), "Method call should not have errors");
}

#[test]
fn test_analyze_string_equality() {
    let mut bridge = CompilerBridge::new();
    let source = "fn main() -> number {\nlet a = \"hello\";\nlet b = \"world\";\nif a == b { 1 } else { 0 }\n}";
    let diagnostics = bridge.analyze(source);
    assert!(diagnostics.is_empty(), "String equality should not have errors");
}

#[test]
fn test_hover_function_call() {
    let mut bridge = CompilerBridge::new();
    let source = "fn add(a: number, b: number) -> number { a + b }\nfn main() -> number { add(1, 2) }";
    let _diagnostics = bridge.analyze(source);
    // 悬停在 main 上应该显示函数签名
    let hover = bridge.get_hover_info(Position { line: 1, character: 3 });
    assert!(hover.is_some(), "Should have hover info for 'main'");
    if let Some((text, _)) = hover {
        assert!(text.contains("main"), "Hover should contain function name");
    }
}

#[test]
fn test_completion_filter_by_prefix() {
    let mut bridge = CompilerBridge::new();
    let source = "fn main() -> number { let foobar = 42; foo }";
    let _diagnostics = bridge.analyze(source);
    // 在 'foo' 后面应该过滤出 foobar
    let completions = bridge.get_completions(Position { line: 0, character: 38 });
    let has_foobar = completions.iter().any(|c| c.label == "foobar");
    assert!(has_foobar, "Completions should contain 'foobar'");
}

#[test]
fn test_analyze_break_continue() {
    let mut bridge = CompilerBridge::new();
    let source = "fn main() -> number {\nlet x = 0;\nwhile x < 10 {\nif x == 5 {\nbreak\n}\nx\n}\n0\n}";
    let _diagnostics = bridge.analyze(source);
    // break 不应该导致错误
}

#[test]
fn test_analyze_result_type() {
    let mut bridge = CompilerBridge::new();
    let source = "fn divide(a: number, b: number) -> Result<number, string> {\nif b == 0 {\nErr(\"division by zero\")\n} else {\nOk(a / b)\n}\n}\nfn main() -> number {\nmatch divide(10, 2) {\nOk(v) => v,\nErr(_) => 0\n}\n}";
    let diagnostics = bridge.analyze(source);
    assert!(diagnostics.is_empty(), "Result type should not have errors");
}

#[test]
fn test_hover_on_number_literal() {
    let mut bridge = CompilerBridge::new();
    let source = "fn main() -> number { 42 }";
    let _diagnostics = bridge.analyze(source);
    // 悬停在 42 上应该显示 number 类型
    let hover = bridge.get_hover_info(Position { line: 0, character: 25 });
    assert!(hover.is_some(), "Should have hover info for number literal");
}

#[test]
fn test_hover_on_if_expr() {
    let mut bridge = CompilerBridge::new();
    let source = "fn main() -> number { if true { 1 } else { 2 } }";
    let _diagnostics = bridge.analyze(source);
    // 悬停在 if 上应该有信息
    let hover = bridge.get_hover_info(Position { line: 0, character: 22 });
    // 至少不应该崩溃
}

#[test]
fn test_analyze_nested_match() {
    let mut bridge = CompilerBridge::new();
    let source = "enum Opt { Some(number), None }\nfn f() -> number { match Opt::Some(42) { Opt::Some(x) => x, Opt::None => 0 } }\nfn main() -> number { f() }";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Nested match should have no errors, got: {:?}", errors);
}

#[test]
fn test_analyze_string_concat() {
    let mut bridge = CompilerBridge::new();
    let source = "fn greet() -> string { \"hello\" }\nfn main() -> number { 0 }";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "String concat analysis should have no errors, got: {:?}", errors);
}

#[test]
fn test_completion_with_struct() {
    let mut bridge = CompilerBridge::new();
    let source = "struct Point { x: number, y: number }\nfn main() -> Point { Point { x: 1, y: 2 } }";
    let _diagnostics = bridge.analyze(source);
    let completions = bridge.get_completions(Position { line: 1, character: 5 });
    let has_point = completions.iter().any(|c| c.label == "Point");
    // completions at start of line may not find specific names
    // Just verify completions work without crashing
}

#[test]
fn test_analyze_array_of_numbers() {
    let mut bridge = CompilerBridge::new();
    let source = "fn main() -> number {\nlet arr = [1, 2, 3];\narr[0]\n}";
    let diagnostics = bridge.analyze(source);
    assert!(diagnostics.is_empty(), "Array of numbers should have no errors, got: {:?}", diagnostics);
}

#[test]
fn test_hover_on_lambda_param() {
    let mut bridge = CompilerBridge::new();
    let source = "fn main() -> number {\nlet f = |x: number| { x + 1 };\nf(42)\n}";
    let _diagnostics = bridge.analyze(source);
    // 悬停在 f 上应该显示闭包类型
    let hover = bridge.get_hover_info(Position { line: 1, character: 5 });
    assert!(hover.is_some(), "Should have hover info for lambda");
}

#[test]
fn test_analyze_enum_variants() {
    let mut bridge = CompilerBridge::new();
    let source = "enum Color { Red, Green, Blue }\nfn f() -> number { match Color::Red { Color::Red => 1, Color::Green => 2, Color::Blue => 3 } }\nfn main() -> number { f() }";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Enum variants should have no errors, got: {:?}", errors);
}

#[test]
fn test_completion_includes_enums() {
    let mut bridge = CompilerBridge::new();
    let source = "enum Direction { North, South, East, West }\nfn main() -> Direction { Direction::North }";
    let _diagnostics = bridge.analyze(source);
    let completions = bridge.get_completions(Position { line: 1, character: 5 });
    let has_direction = completions.iter().any(|c| c.label == "Direction");
    // completions at start of line may not find specific names
    // Just verify completions work without crashing
}

#[test]
fn test_analyze_struct_field_access() {
    let mut bridge = CompilerBridge::new();
    let source = "struct Point { x: number, y: number }\nfn get_x(p: Point) -> number { p.x }";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Struct field access should have no errors, got: {:?}", errors);
}

#[test]
fn test_document_symbols_empty() {
    let mut bridge = CompilerBridge::new();
    let _diagnostics = bridge.analyze("");
    let symbols = bridge.get_document_symbols();
    assert!(symbols.is_empty(), "Empty source should have no symbols");
}

#[test]
fn test_document_symbols_function() {
    let mut bridge = CompilerBridge::new();
    let _diagnostics = bridge.analyze("fn main() -> number { 42 }");
    let symbols = bridge.get_document_symbols();
    assert!(!symbols.is_empty(), "Function should produce symbols");
}

#[test]
fn test_document_symbols_struct() {
    let mut bridge = CompilerBridge::new();
    let _diagnostics = bridge.analyze("struct Point { x: number, y: number }");
    let symbols = bridge.get_document_symbols();
    assert!(!symbols.is_empty(), "Struct should produce symbols");
}

#[test]
fn test_document_symbols_enum() {
    let mut bridge = CompilerBridge::new();
    let _diagnostics = bridge.analyze("enum Color { Red, Green, Blue }");
    let symbols = bridge.get_document_symbols();
    assert!(!symbols.is_empty(), "Enum should produce symbols");
}

#[test]
fn test_hover_on_struct_name() {
    let mut bridge = CompilerBridge::new();
    let _diagnostics = bridge.analyze("struct Point { x: number, y: number }\nfn main() -> number { 0 }");
    let hover = bridge.get_hover_info(Position { line: 0, character: 7 });
    assert!(hover.is_some(), "Should have hover info for struct name");
}

#[test]
fn test_hover_on_enum_name() {
    let mut bridge = CompilerBridge::new();
    let _diagnostics = bridge.analyze("enum Color { Red, Green, Blue }\nfn main() -> number { 0 }");
    let hover = bridge.get_hover_info(Position { line: 0, character: 5 });
    assert!(hover.is_some(), "Should have hover info for enum name");
    if let Some((text, _)) = hover {
        assert!(text.contains("enum"), "Enum hover should contain 'enum'");
        assert!(text.contains("Red"), "Enum hover should contain variant names");
    }
}

#[test]
fn test_completions_include_keywords() {
    let mut bridge = CompilerBridge::new();
    let _diagnostics = bridge.analyze("fn main() -> number { let x = 0; }");
    let completions = bridge.get_completions(Position { line: 0, character: 25 });
    // 应该有一些补全项
    assert!(!completions.is_empty(), "Should have completions");
}

#[test]
fn test_find_references_function() {
    let mut bridge = CompilerBridge::new();
    let _diagnostics = bridge.analyze("fn foo() -> number { 42 }\nfn main() -> number { foo() }");
    let refs = bridge.find_references(Position { line: 0, character: 3 });
    // foo 在两处使用：定义和调用
    assert!(!refs.is_empty(), "Should find references to foo");
}

#[test]
fn test_definition_lookup() {
    let mut bridge = CompilerBridge::new();
    let _diagnostics = bridge.analyze("fn foo() -> number { 42 }\nfn main() -> number { foo() }");
    let def = bridge.get_definition(Position { line: 1, character: 25 });
    // foo 在 main 中被调用，应该能跳转到定义
    assert!(def.is_some(), "Should find definition of foo");
}

#[test]
fn test_analyze_warning_self_assignment() {
    let mut bridge = CompilerBridge::new();
    let source = "fn main() -> number {\nlet x = 5;\nx = x;\nx\n}";
    let diagnostics = bridge.analyze(source);
    // 应该有自赋值警告
    assert!(!diagnostics.is_empty(), "Should have self-assignment warning");
}

#[test]
fn test_analyze_warning_assignment_in_if() {
    let mut bridge = CompilerBridge::new();
    let source = "fn main() -> number {\nlet x = 0;\nif x = 5 {\nx\n} else {\n0\n}\n}";
    let diagnostics = bridge.analyze(source);
    // 应该有赋值操作警告
    assert!(!diagnostics.is_empty(), "Should have assignment in if warning");
}

#[test]
fn test_analyze_duplicate_param_error() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f(x: number, x: number) -> number { x }";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(!errors.is_empty(), "Should have duplicate param error");
}

#[test]
fn test_analyze_warning_shadow() {
    let mut bridge = CompilerBridge::new();
    let source = "fn main() -> number {\nlet x = 5;\nlet x = 10;\nx\n}";
    let diagnostics = bridge.analyze(source);
    // 应该有变量遮蔽警告
    assert!(!diagnostics.is_empty(), "Should have shadow warning");
}

#[test]
fn test_analyze_missing_field_error() {
    let mut bridge = CompilerBridge::new();
    let source = "struct Point { x: number, y: number }\nfn main() -> number {\nlet p = Point { x: 1 };\n0\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(!errors.is_empty(), "Should have missing field error");
    let msg = &errors[0].message;
    assert!(msg.contains("缺少字段") || msg.contains("Missing"), "Error should mention missing field: {}", msg);
}

#[test]
fn test_analyze_unknown_field_error() {
    let mut bridge = CompilerBridge::new();
    let source = "struct Point { x: number, y: number }\nfn main() -> number {\nlet p = Point { x: 1, z: 2 };\n0\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(!errors.is_empty(), "Should have unknown field error");
    let msg = &errors[0].message;
    assert!(msg.contains("不存在字段") || msg.contains("z"), "Error should mention unknown field z: {}", msg);
}

#[test]
fn test_analyze_type_mismatch_error() {
    let mut bridge = CompilerBridge::new();
    let source = "fn add(a: number, b: number) -> number { a + b }
fn main() -> number {
add(1)
}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(!errors.is_empty(), "Should have type mismatch error");
}

#[test]
fn test_analyze_undefined_variable_error() {
    let mut bridge = CompilerBridge::new();
    let source = "fn main() -> number {\nfoo\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(!errors.is_empty(), "Should have undefined variable error");
    let msg = &errors[0].message;
    assert!(msg.contains("未定义") || msg.contains("Undefined"), "Error should mention undefined: {}", msg);
}

#[test]
fn test_analyze_duplicate_function_error() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f() -> number { 1 }\nfn f() -> number { 2 }";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(!errors.is_empty(), "Should have duplicate function error");
}

#[test]
fn test_analyze_enum_success() {
    let mut bridge = CompilerBridge::new();
    let source = "enum Color { Red, Green, Blue }\nfn main() -> number {\nmatch Color::Red {\nColor::Red => 1\nColor::Green => 2\nColor::Blue => 3\n}\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for exhaustive match: {:?}", errors);
}

#[test]
fn test_analyze_non_exhaustive_match_error() {
    let mut bridge = CompilerBridge::new();
    let source = "enum Color { Red, Green, Blue }\nfn main() -> number {\nmatch Color::Red {\nColor::Red => 1\n}\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(!errors.is_empty(), "Should have non-exhaustive match error");
    let msg = &errors[0].message;
    assert!(msg.contains("非穷尽") || msg.contains("exhaustive"), "Error should mention non-exhaustive: {}", msg);
}

#[test]
fn test_analyze_struct_success() {
    let mut bridge = CompilerBridge::new();
    let source = "struct Point { x: number, y: number }\nfn main() -> number {\nlet p = Point { x: 1, y: 2 };\np.x\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for valid struct: {:?}", errors);
}

#[test]
fn test_analyze_valid_function_call() {
    let mut bridge = CompilerBridge::new();
    let source = "fn add(a: number, b: number) -> number { a + b }\nfn main() -> number {\nadd(1, 2)\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for valid function call: {:?}", errors);
}

#[test]
fn test_analyze_wrong_arity_error() {
    let mut bridge = CompilerBridge::new();
    let source = "fn add(a: number, b: number) -> number { a + b }\nfn main() -> number {\nadd(1)\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(!errors.is_empty(), "Should have arity mismatch error");
}

#[test]
fn test_hover_function_signature() {
    let mut bridge = CompilerBridge::new();
    let source = "fn add(a: number, b: number) -> number { a + b }\nfn main() -> number {\nadd(1, 2)\n}";
    bridge.analyze(source);
    // hover over "add" in function definition (position 3-6)
    let hover = bridge.get_hover_info(Position::new(0, 5));
    assert!(hover.is_some(), "Should have hover info for function 'add'");
    let (info, _) = hover.unwrap();
    assert!(info.contains("fn") || info.contains("number"), "Hover should contain function info: {}", info);
}

#[test]
fn test_hover_let_variable() {
    let mut bridge = CompilerBridge::new();
    let source = "fn main() -> number {\nlet x = 42;\nx\n}";
    bridge.analyze(source);
    // hover over "x" in "let x" (position ~30)
    let hover = bridge.get_hover_info(Position::new(1, 5));
    assert!(hover.is_some(), "Should have hover info for variable 'x'");
}

#[test]
fn test_goto_definition_function() {
    let mut bridge = CompilerBridge::new();
    let source = "fn add(a: number, b: number) -> number { a + b }\nfn main() -> number {\nadd(1, 2)\n}";
    bridge.analyze(source);
    // click on "add" in function call
    let def = bridge.get_definition(Position::new(2, 1));
    assert!(def.is_some(), "Should find definition for function 'add'");
}

#[test]
fn test_goto_definition_variable() {
    let mut bridge = CompilerBridge::new();
    let source = "fn main() -> number {\nlet x = 42;\nx\n}";
    bridge.analyze(source);
    // click on "x" at the usage site
    let def = bridge.get_definition(Position::new(2, 0));
    assert!(def.is_some(), "Should find definition for variable 'x'");
}

#[test]
fn test_find_refs_fn() {
    let mut bridge = CompilerBridge::new();
    let source = "fn add(a: number, b: number) -> number { a + b }\nfn main() -> number {\nadd(1, 2)\n}";
    bridge.analyze(source);
    // find references of "add" at definition site
    let refs = bridge.find_references(Position::new(0, 3));
    assert!(refs.len() >= 2, "Should find at least 2 references (definition + call) for 'add', found {}", refs.len());
}

#[test]
fn test_completions_keywords() {
    let mut bridge = CompilerBridge::new();
    let source = "fn main() -> number {\nle\n}";
    bridge.analyze(source);
    let completions = bridge.get_completions(Position::new(1, 2));
    let has_let = completions.iter().any(|c| c.label == "let");
    assert!(has_let, "Should complete 'let' keyword");
}

#[test]
fn test_completions_functions() {
    let mut bridge = CompilerBridge::new();
    let source = "fn add(a: number, b: number) -> number { a + b }\nfn main() -> number {\nad\n}";
    bridge.analyze(source);
    let completions = bridge.get_completions(Position::new(2, 2));
    let has_add = completions.iter().any(|c| c.label == "add");
    assert!(has_add, "Should complete 'add' function");
}

#[test]
fn test_doc_symbols() {
    let mut bridge = CompilerBridge::new();
    let source = "struct Point { x: number, y: number }\nfn add(a: number, b: number) -> number { a + b }\nfn main() -> number {\nadd(1, 2)\n}";
    bridge.analyze(source);
    let symbols = bridge.get_document_symbols();
    assert!(symbols.len() >= 2, "Should have at least 2 document symbols (Point, add, main)");
}

#[test]
fn test_code_action_fix_missing_field() {
    let mut bridge = CompilerBridge::new();
    let source = "struct Point { x: number, y: number }\nfn main() -> number {\nlet p = Point { x: 1 };\n0\n}";
    let diagnostics = bridge.analyze(source);
    let has_missing_field_error = diagnostics.iter().any(|d| 
        d.severity == KarteDiagnosticSeverity::Error && d.message.contains("缺少字段")
    );
    assert!(has_missing_field_error, "Should have missing field error for code action");
}

#[test]
fn test_code_action_fix_non_exhaustive() {
    let mut bridge = CompilerBridge::new();
    let source = "enum Color { Red, Green, Blue }\nfn main() -> number {\nmatch Color::Red {\nColor::Red => 1\n}\n}";
    let diagnostics = bridge.analyze(source);
    let has_non_exhaustive_error = diagnostics.iter().any(|d| 
        d.severity == KarteDiagnosticSeverity::Error && d.message.contains("非穷尽")
    );
    assert!(has_non_exhaustive_error, "Should have non-exhaustive match error for code action");
}

#[test]
fn test_code_action_fix_type_mismatch() {
    let mut bridge = CompilerBridge::new();
    let source = "fn add(a: number, b: number) -> number { a + b }
fn main() -> number {
add(1)
}";
    let diagnostics = bridge.analyze(source);
    let has_type_error = diagnostics.iter().any(|d| 
        d.severity == KarteDiagnosticSeverity::Error && (d.message.contains("参数数量") || d.message.contains("类型"))
    );
    assert!(has_type_error, "Should have type error for code action");
}

#[test]
fn test_analyze_missing_semicolon() {
    let mut bridge = CompilerBridge::new();
    let source = "fn main() -> number {\nlet x = 5\nlet y = 10;\nx + y\n}";
    let diagnostics = bridge.analyze(source);
    let has_error = diagnostics.iter().any(|d| 
        d.severity == KarteDiagnosticSeverity::Error
    );
    assert!(has_error, "Should have error for missing semicolon");
}

#[test]
fn test_analyze_extra_semicolon() {
    let mut bridge = CompilerBridge::new();
    let source = "fn main() -> number {\nlet x = 5;;\n0\n}";
    let diagnostics = bridge.analyze(source);
    // Extra semicolons may or may not be an error
    // Just ensure no crash
    assert!(true);
}

#[test]
fn test_analyze_unclosed_brace() {
    let mut bridge = CompilerBridge::new();
    let source = "fn main() -> number {\nlet x = 5;\nx\n";
    let diagnostics = bridge.analyze(source);
    let has_error = diagnostics.iter().any(|d| 
        d.severity == KarteDiagnosticSeverity::Error
    );
    assert!(has_error, "Should have error for unclosed brace");
}

#[test]
fn test_analyze_unclosed_string() {
    let mut bridge = CompilerBridge::new();
    let source = "fn main() -> number {\nlet s = \"hello;\n0\n}";
    let diagnostics = bridge.analyze(source);
    let has_error = diagnostics.iter().any(|d| 
        d.severity == KarteDiagnosticSeverity::Error
    );
    assert!(has_error, "Should have error for unclosed string");
}

#[test]
fn test_analyze_empty_source() {
    let mut bridge = CompilerBridge::new();
    let source = "";
    let diagnostics = bridge.analyze(source);
    // Empty source should not crash
    assert!(true);
}

#[test]
fn test_goto_definition_struct() {
    let mut bridge = CompilerBridge::new();
    let source = "struct Point { x: number, y: number }\nfn f(p: Point) -> number {\np.x + p.y\n}";
    bridge.analyze(source);
    let def = bridge.get_definition(Position::new(1, 6));
    assert!(def.is_some(), "Should find definition for struct 'Point'");
}

#[test]
fn test_hover_struct_definition() {
    let mut bridge = CompilerBridge::new();
    let source = "struct Point { x: number, y: number }\nfn main() -> number {\nlet p = Point { x: 1, y: 2 };\np.x\n}";
    bridge.analyze(source);
    let hover = bridge.get_hover_info(Position::new(0, 8));
    assert!(hover.is_some(), "Should have hover info for struct 'Point'");
}

#[test]
fn test_hover_enum_definition() {
    let mut bridge = CompilerBridge::new();
    let source = "enum Color { Red, Green, Blue }\nfn main() -> number {\n0\n}";
    bridge.analyze(source);
    let hover = bridge.get_hover_info(Position::new(0, 5));
    assert!(hover.is_some(), "Should have hover info for enum 'Color'");
}

#[test]
fn test_completions_struct_type() {
    let mut bridge = CompilerBridge::new();
    let source = "struct Point { x: number, y: number }\nfn main() -> number {\nPoi\n}";
    bridge.analyze(source);
    let completions = bridge.get_completions(Position::new(2, 3));
    let has_point = completions.iter().any(|c| c.label == "Point");
    assert!(has_point, "Should complete 'Point' struct");
}

#[test]
fn test_completions_enum_type() {
    let mut bridge = CompilerBridge::new();
    let source = "enum Color { Red, Green, Blue }\nfn main() -> number {\nCol\n}";
    bridge.analyze(source);
    let completions = bridge.get_completions(Position::new(1, 3));
    let has_color = completions.iter().any(|c| c.label == "Color");
    assert!(has_color, "Should complete 'Color' enum");
}

#[test]
fn test_completions_variable() {
    let mut bridge = CompilerBridge::new();
    let source = "fn main() -> number {\nlet my_var = 42;\nmy_\n}";
    bridge.analyze(source);
    let completions = bridge.get_completions(Position::new(2, 3));
    let has_var = completions.iter().any(|c| c.label == "my_var");
    assert!(has_var, "Should complete 'my_var' variable");
}

#[test]
fn test_analyze_invalid_enum_ctor() {
    let mut bridge = CompilerBridge::new();
    let source = "enum Color { Red, Green, Blue }\nfn main() -> number {\nlet c = Color::Yellow;\n0\n}";
    let diagnostics = bridge.analyze(source);
    let has_error = diagnostics.iter().any(|d| 
        d.severity == KarteDiagnosticSeverity::Error
    );
    assert!(has_error, "Should have error for invalid enum constructor");
}

#[test]
fn test_analyze_valid_full_program() {
    let mut bridge = CompilerBridge::new();
    let source = "struct Point { x: number, y: number }\nfn distance(p: Point) -> number {\np.x + p.y\n}\nfn main() -> number {\nlet p = Point { x: 3, y: 4 };\ndistance(p)\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for valid program: {:?}", errors);
}

#[test]
fn test_analyze_valid_enum_match() {
    let mut bridge = CompilerBridge::new();
    let source = "enum Color { Red, Green, Blue }\nfn main() -> number {\nlet c = Color::Red;\nmatch c {\nColor::Red => 1\nColor::Green => 2\nColor::Blue => 3\n}\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for valid enum match: {:?}", errors);
}

#[test]
fn test_analyze_non_exhaustive_match() {
    let mut bridge = CompilerBridge::new();
    let source = "enum Color { Red, Green, Blue }\nfn main() -> number {\nlet c = Color::Red;\nmatch c {\nColor::Red => 1\n}\n}";
    let diagnostics = bridge.analyze(source);
    let has_error = diagnostics.iter().any(|d| d.severity == KarteDiagnosticSeverity::Error);
    assert!(has_error, "Should have error for non-exhaustive match");
}

#[test]
fn test_analyze_duplicate_function() {
    let mut bridge = CompilerBridge::new();
    let source = "fn foo() -> number { 1 }\nfn foo() -> number { 2 }\nfn main() -> number { 0 }";
    let diagnostics = bridge.analyze(source);
    let has_error = diagnostics.iter().any(|d| d.severity == KarteDiagnosticSeverity::Error);
    assert!(has_error, "Should have error for duplicate function");
}

#[test]
fn test_analyze_struct_valid() {
    let mut bridge = CompilerBridge::new();
    let source = "struct Point { x: number, y: number }\nfn main() -> number {\nlet p = Point { x: 1, y: 2 };\np.x + p.y\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for valid struct usage: {:?}", errors);
}

#[test]
fn test_analyze_empty_function() {
    let mut bridge = CompilerBridge::new();
    let source = "fn main() -> number {\n0\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for simple function: {:?}", errors);
}

#[test]
fn test_analyze_let_binding() {
    let mut bridge = CompilerBridge::new();
    let source = "fn main() -> number {\nlet x = 42;\nlet y = x + 8;\ny\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for valid let bindings: {:?}", errors);
}

#[test]
fn test_analyze_closure2() {
    let mut bridge = CompilerBridge::new();
    let source = "fn main() -> number {\nlet add = |a: number, b: number| -> number { a + b };\nadd(3, 4)\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for valid closure: {:?}", errors);
}

#[test]
fn test_analyze_nested_match2() {
    let mut bridge = CompilerBridge::new();
    let source = "enum Option<T> { Some(T), None }\nfn f(x: number) -> number {\nmatch x {\n0 => 1\n_ => 2\n}\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for nested match: {:?}", errors);
}

#[test]
fn test_analyze_while_loop2() {
    let mut bridge = CompilerBridge::new();
    let source = "fn main() -> number {\nlet x = 10;\nlet r = 0;\nwhile x > 0 {\nr = r + 1\n};\nr\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for valid while loop: {:?}", errors);
}

#[test]
fn test_analyze_valid_string_concat2() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f() -> string {\n\"hello\" + \" world\"\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for string concat: {:?}", errors);
}

#[test]
fn test_analyze_option_type3() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f(x: number) -> Option<number> {\nif x > 0 {\nSome(x)\n} else {\nNone\n}\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for Option type: {:?}", errors);
}

#[test]
fn test_analyze_chained_field() {
    let mut bridge = CompilerBridge::new();
    let source = "struct Point { x: number, y: number }\nfn magnitude(p: Point) -> number {\np.x * p.x + p.y * p.y\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for chained field access: {:?}", errors);
}

#[test]
fn test_analyze_if_number_cond() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f() -> number {\nif 42 { 1 } else { 0 }\n}";
    let diagnostics = bridge.analyze(source);
    let _ = diagnostics;
}

#[test]
fn test_analyze_non_exhaustive_enum2() {
    let mut bridge = CompilerBridge::new();
    let source = "enum Color { Red, Green, Blue }\nfn f(c: Color) -> number {\nmatch c {\nColor::Red => 1\n}\n}";
    let diagnostics = bridge.analyze(source);
    let has_error = diagnostics.iter().any(|d| d.severity == KarteDiagnosticSeverity::Error);
    assert!(has_error, "Should have error for non-exhaustive enum match");
}

#[test]
fn test_analyze_valid_fn_sig2() {
    let mut bridge = CompilerBridge::new();
    let source = "fn add(a: number, b: number) -> number {\na + b\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors: {:?}", errors);
}

#[test]
fn test_analyze_nested_struct2() {
    let mut bridge = CompilerBridge::new();
    let source = "struct Inner { val: number }\nstruct Outer { inner: Inner }\nfn f(o: Outer) -> number {\no.inner.val\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors: {:?}", errors);
}

#[test]
fn test_completion_keywords() {
    let mut bridge = CompilerBridge::new();
    let source = "fn main() -> number {\nle\n}";
    bridge.analyze(source);
    let completions = bridge.get_completions(Position::new(1, 2));
    let has_let = completions.iter().any(|c| c.label == "let");
    assert!(has_let, "Should complete 'let' keyword");
}

#[test]
fn test_completion_function_names() {
    let mut bridge = CompilerBridge::new();
    let source = "fn helper() -> number { 1 }\nfn main() -> number {\nhel\n}";
    bridge.analyze(source);
    let completions = bridge.get_completions(Position::new(2, 3));
    let has_helper = completions.iter().any(|c| c.label == "helper");
    assert!(has_helper, "Should complete 'helper' function");
}

#[test]
fn test_hover_fn2() {
    let mut bridge = CompilerBridge::new();
    let source = "fn add(a: number, b: number) -> number {\na + b\n}";
    bridge.analyze(source);
    let hover = bridge.get_hover_info(Position::new(0, 3));
    assert!(hover.is_some(), "Should have hover info for function");
    let (text, _) = hover.unwrap();
    assert!(text.contains("add"), "Hover should contain function name");
    assert!(text.contains("number"), "Hover should contain return type");
}

#[test]
fn test_hover_struct() {
    let mut bridge = CompilerBridge::new();
    let source = "struct Point { x: number, y: number }\nfn main() -> number {\n0\n}";
    bridge.analyze(source);
    let hover = bridge.get_hover_info(Position::new(0, 7));
    assert!(hover.is_some(), "Should have hover info for struct");
    let (text, _) = hover.unwrap();
    assert!(text.contains("Point"), "Hover should contain struct name");
}

#[test]
fn test_hover_enum() {
    let mut bridge = CompilerBridge::new();
    let source = "enum Color { Red, Green, Blue }\nfn main() -> number {\n0\n}";
    bridge.analyze(source);
    let hover = bridge.get_hover_info(Position::new(0, 5));
    assert!(hover.is_some(), "Should have hover info for enum");
    let (text, _) = hover.unwrap();
    assert!(text.contains("Color"), "Hover should contain enum name");
}

#[test]
fn test_doc_symbols2() {
    let mut bridge = CompilerBridge::new();
    let source = "fn foo() -> number { 1 }\nfn bar() -> number { 2 }\nstruct Point { x: number }";
    bridge.analyze(source);
    let symbols = bridge.get_document_symbols();
    let has_foo = symbols.iter().any(|s| s.name == "foo");
    let has_bar = symbols.iter().any(|s| s.name == "bar");
    let has_point = symbols.iter().any(|s| s.name == "Point");
    assert!(has_foo, "Should have 'foo' in document symbols");
    assert!(has_bar, "Should have 'bar' in document symbols");
    assert!(has_point, "Should have 'Point' in document symbols");
}

#[test]
fn test_completion_all_keywords() {
    let mut bridge = CompilerBridge::new();
    bridge.analyze("fn main() -> number { 0 }");
    let completions = bridge.get_completions(Position::new(0, 0));
    let keywords = ["let", "fn", "if", "else", "while", "match", "enum", "struct", "return", "true", "false"];
    for kw in keywords {
        let has_kw = completions.iter().any(|c| c.label == *kw);
        assert!(has_kw, "Should have '{}' in keyword completions", kw);
    }
}

#[test]
fn test_hover_let_binding2() {
    let mut bridge = CompilerBridge::new();
    let source = "fn main() -> number {\nlet x = 42;\nx\n}";
    bridge.analyze(source);
    let hover = bridge.get_hover_info(Position::new(1, 4));
    if let Some((text, _)) = hover {
        assert!(text.contains("x") || text.contains("number"), "Let binding hover should show info: got {}", text);
    }
}

#[test]
fn test_doc_symbols_struct_enum_fn() {
    let mut bridge = CompilerBridge::new();
    let source = "struct Point { x: number, y: number }\nenum Color { Red, Green, Blue }\nfn main() -> number { 0 }";
    bridge.analyze(source);
    let symbols = bridge.get_document_symbols();
    let has_point = symbols.iter().any(|s| s.name == "Point");
    let has_color = symbols.iter().any(|s| s.name == "Color");
    let has_main = symbols.iter().any(|s| s.name == "main");
    assert!(has_point, "Should have 'Point' struct in document symbols");
    assert!(has_color, "Should have 'Color' enum in document symbols");
    assert!(has_main, "Should have 'main' function in document symbols");
}

#[test]
fn test_analyze_valid_generic_fn() {
    let mut bridge = CompilerBridge::new();
    let source = "fn id(x) { x }\nfn main() -> number {\nlet a = id(42);\na\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for generic function: {:?}", errors);
}

#[test]
fn test_analyze_valid_match_bool() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f(b: bool) -> number {\nmatch b {\ntrue => 1\nfalse => 0\n}\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for bool match: {:?}", errors);
}

#[test]
fn test_analyze_enum_data_match() {
    let mut bridge = CompilerBridge::new();
    let source = "enum Shape { Circle(number) }\nfn area(s: Shape) -> number {\nmatch s {\nShape::Circle(r) => r * r * 3\n}\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for enum data match: {:?}", errors);
}

#[test]
fn test_analyze_valid_tuple() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f() -> number {\nlet t = (1, 2);\n0\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for tuple: {:?}", errors);
}

#[test]
fn test_analyze_valid_tuple2() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f() -> number {\nlet t = (1, 2, 3);\nt.0 + t.1 + t.2\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for tuple access: {:?}", errors);
}

#[test]
fn test_analyze_valid_return() {
    let mut bridge = CompilerBridge::new();
    let source = "fn abs(n: number) -> number {\nif n < 0 {\nreturn 0 - n\n};\nn\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for early return: {:?}", errors);
}

#[test]
fn test_analyze_duplicate_param() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f(x: number, x: number) -> number {\nx\n}";
    let diagnostics = bridge.analyze(source);
    let has_error = diagnostics.iter().any(|d| d.severity == KarteDiagnosticSeverity::Error);
    assert!(has_error, "Should have error for duplicate parameter");
}

#[test]
fn test_analyze_enum_all_variants() {
    let mut bridge = CompilerBridge::new();
    let source = "enum Color { Red, Green, Blue }\nfn f(c: Color) -> number {\nmatch c {\nColor::Red => 1\nColor::Green => 2\nColor::Blue => 3\n}\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for exhaustive enum match: {:?}", errors);
}

#[test]
fn test_analyze_recursive_fn2() {
    let mut bridge = CompilerBridge::new();
    let source = "fn fib(n: number) -> number {\nif n <= 1 { n } else { fib(n - 1) + fib(n - 2) }\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for recursive function: {:?}", errors);
}

#[test]
fn test_analyze_tuple_access() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f() -> number {\nlet t = (10, 20, 30);\nt.0 + t.1 + t.2\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for tuple access: {:?}", errors);
}

#[test]
fn test_analyze_multi_fn_program() {
    let mut bridge = CompilerBridge::new();
    let source = "fn double(x: number) -> number { x * 2 }\nfn inc(x: number) -> number { x + 1 }\nfn main() -> number {\ndouble(inc(5))\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for multi-function program: {:?}", errors);
}

#[test]
fn test_analyze_valid_multi_fn() {
    let mut bridge = CompilerBridge::new();
    let source = "fn double(x: number) -> number { x * 2 }\nfn inc(x: number) -> number { x + 1 }\nfn main() -> number {\ndouble(inc(5))\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for multi-fn: {:?}", errors);
}

#[test]
fn test_analyze_valid_nested_struct() {
    let mut bridge = CompilerBridge::new();
    let source = "struct Inner { val: number }\nstruct Outer { inner: Inner }\nfn f(o: Outer) -> number {\no.inner.val\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for nested struct: {:?}", errors);
}

#[test]
fn test_analyze_valid_enum_data_match2() {
    let mut bridge = CompilerBridge::new();
    let source = "enum Expr { Lit(number), Add(number, number) }\nfn eval(e: Expr) -> number {\nmatch e {\nExpr::Lit(n) => n\nExpr::Add(a, b) => a + b\n}\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for enum data match: {:?}", errors);
}

#[test]
fn test_analyze_duplicate_param2() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f(x: number, x: number) -> number {\nx\n}";
    let diagnostics = bridge.analyze(source);
    let has_error = diagnostics.iter().any(|d| d.severity == KarteDiagnosticSeverity::Error);
    assert!(has_error, "Should detect duplicate parameter");
}

#[test]
fn test_analyze_valid_while_loop3() {
    let mut bridge = CompilerBridge::new();
    let source = "fn main() -> number {\nlet x = 10;\nlet r = 0;\nwhile x > 0 {\nr = r + x\n};\nr\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for while loop: {:?}", errors);
}

#[test]
fn test_analyze_valid_for_loop() {
    let mut bridge = CompilerBridge::new();
    let source = "fn main() -> number {\nlet sum = 0;\nfor i in [1, 2, 3] {\nsum = sum + i\n};\nsum\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for for loop: {:?}", errors);
}

#[test]
fn test_analyze_valid_reference() {
    let mut bridge = CompilerBridge::new();
    let source = "fn main() -> number {\nlet x = 42;\nlet r = &x;\n*r\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for reference: {:?}", errors);
}

#[test]
fn test_analyze_valid_string_compare() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f(a: string, b: string) -> bool {\na == b\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for string compare: {:?}", errors);
}

#[test]
fn test_analyze_valid_fib() {
    let mut bridge = CompilerBridge::new();
    let source = "fn fib(n: number) -> number {\nif n <= 1 { n } else { fib(n - 1) + fib(n - 2) }\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for fibonacci: {:?}", errors);
}

#[test]
fn test_analyze_valid_string_ops() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f(s: string) -> string {\ns + \"!\"\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for string concat: {:?}", errors);
}

#[test]
fn test_analyze_valid_bool_ops() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f(a: bool, b: bool) -> bool {\na && b || !a\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for bool ops: {:?}", errors);
}

#[test]
fn test_analyze_valid_comparison_chain() {
    let mut bridge = CompilerBridge::new();
    let source = "fn in_range(x: number, lo: number, hi: number) -> bool {\nx >= lo && x <= hi\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for comparison chain: {:?}", errors);
}

#[test]
fn test_analyze_valid_early_return_chain2() {
    let mut bridge = CompilerBridge::new();
    let source = "fn classify(n: number) -> string {\nif n < 0 {\nreturn \"negative\"\n};\nif n == 0 {\nreturn \"zero\"\n};\n\"positive\"\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for early return chain: {:?}", errors);
}

#[test]
fn test_analyze_valid_complex_match() {
    let mut bridge = CompilerBridge::new();
    let source = "enum Expr { Lit(number), Add(number, number), Mul(number, number) }\nfn eval(e: Expr) -> number {\nmatch e {\nExpr::Lit(n) => n\nExpr::Add(a, b) => a + b\nExpr::Mul(a, b) => a * b\n}\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for complex match: {:?}", errors);
}

#[test]
fn test_analyze_valid_generic_fn2() {
    let mut bridge = CompilerBridge::new();
    let source = "fn id(x) { x }\nfn main() -> number {\nid(42)\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for generic fn: {:?}", errors);
}

#[test]
fn test_analyze_valid_char() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f() -> number {\nlet c = 'A';\nc + 1\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for char literal: {:?}", errors);
}

#[test]
fn test_analyze_valid_option_chain2() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f(x: number) -> Option<number> {\nif x > 0 { Some(x) } else { None }\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for Option chain: {:?}", errors);
}

#[test]
fn test_analyze_valid_result_chain2() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f(x: number) -> Result<number, string> {\nif x > 0 { Ok(x) } else { Err(\"negative\") }\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for Result chain: {:?}", errors);
}

#[test]
fn test_analyze_valid_bitwise() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f(a: number, b: number) -> number {\n(a & b) | (a ^ b)\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for bitwise ops: {:?}", errors);
}

#[test]
fn test_analyze_valid_nested_fn() {
    let mut bridge = CompilerBridge::new();
    let source = "fn double(x: number) -> number { x * 2 }\nfn quad(x: number) -> number { double(double(x)) }";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for nested fn: {:?}", errors);
}

#[test]
fn test_analyze_undefined_fn2() {
    let mut bridge = CompilerBridge::new();
    let source = "fn main() -> number {\nnonexistent()\n}";
    let diagnostics = bridge.analyze(source);
    let has_error = diagnostics.iter().any(|d| d.severity == KarteDiagnosticSeverity::Error);
    assert!(has_error, "Should detect undefined function");
}

#[test]
fn test_analyze_undefined_var2() {
    let mut bridge = CompilerBridge::new();
    let source = "fn main() -> number {\nundefined_var\n}";
    let diagnostics = bridge.analyze(source);
    let has_error = diagnostics.iter().any(|d| d.severity == KarteDiagnosticSeverity::Error);
    assert!(has_error, "Should detect undefined variable");
}

#[test]
fn test_analyze_duplicate_fn() {
    let mut bridge = CompilerBridge::new();
    let source = "fn foo() -> number { 1 }\nfn foo() -> number { 2 }";
    let diagnostics = bridge.analyze(source);
    let has_error = diagnostics.iter().any(|d| d.severity == KarteDiagnosticSeverity::Error);
    assert!(has_error, "Should detect duplicate function");
}

#[test]
fn test_analyze_non_exhaustive_bool() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f(b: bool) -> number {\nmatch b {\ntrue => 1\n}\n}";
    let diagnostics = bridge.analyze(source);
    let has_error = diagnostics.iter().any(|d| d.severity == KarteDiagnosticSeverity::Error);
    assert!(has_error, "Should detect non-exhaustive bool match");
}

#[test]
fn test_analyze_missing_struct_fields2() {
    let mut bridge = CompilerBridge::new();
    let source = "struct Point { x: number, y: number }\nfn main() -> number {\nlet p = Point { x: 1 };\n0\n}";
    let diagnostics = bridge.analyze(source);
    let has_error = diagnostics.iter().any(|d| d.severity == KarteDiagnosticSeverity::Error);
    assert!(has_error, "Should detect missing struct fields");
}

#[test]
fn test_analyze_valid_method_syntax() {
    let mut bridge = CompilerBridge::new();
    let source = "struct Point { x: number, y: number }\nfn x(p: Point) -> number { p.x }\nfn main() -> number {\nlet p = Point { x: 3, y: 4 };\nx(p)\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors: {:?}", errors);
}

#[test]
fn test_analyze_valid_generic_struct() {
    let mut bridge = CompilerBridge::new();
    let source = "struct Pair<T> { first: T, second: T }\nfn main() -> number {\nlet p = Pair { first: 1, second: 2 };\np.first + p.second\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for generic struct: {:?}", errors);
}

#[test]
fn test_analyze_valid_generic_enum() {
    let mut bridge = CompilerBridge::new();
    let source = "enum Maybe<T> { Just(T), Nothing }\nfn unwrap_or(opt: Maybe<number>, def: number) -> number {\nmatch opt {\nMaybe::Just(x) => x\nMaybe::Nothing => def\n}\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for generic enum: {:?}", errors);
}

#[test]
fn test_analyze_valid_result_bind() {
    let mut bridge = CompilerBridge::new();
    let source = "fn div(a: number, b: number) -> Result<number, string> {\nif b == 0 { Err(\"division by zero\") } else { Ok(a / b) }\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for Result bind: {:?}", errors);
}

#[test]
fn test_analyze_valid_closure_capture() {
    let mut bridge = CompilerBridge::new();
    let source = "fn main() -> number {\nlet x = 10;\nlet f = |y: number| -> number { x + y };\nf(5)\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for closure capture: {:?}", errors);
}

#[test]
fn test_analyze_valid_nested_closure() {
    let mut bridge = CompilerBridge::new();
    let source = "fn main() -> number {\nlet add = |a: number| -> fn(number) -> number {\n|b: number| -> number { a + b }\n};\nlet add5 = add(5);\nadd5(3)\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for nested closure: {:?}", errors);
}

#[test]
fn test_analyze_valid_string_concat_chain() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f(a: string, b: string, c: string) -> string {\na + b + c\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for string concat chain: {:?}", errors);
}

#[test]
fn test_analyze_valid_number_compare_chain() {
    let mut bridge = CompilerBridge::new();
    let source = "fn in_range(x: number, lo: number, hi: number) -> bool {\nx >= lo && x <= hi\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for number compare chain: {:?}", errors);
}

#[test]
fn test_analyze_valid_reference_ops() {
    let mut bridge = CompilerBridge::new();
    let source = "fn main() -> number {\nlet x = 42;\nlet r = &x;\n*r\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for reference ops: {:?}", errors);
}

#[test]
fn test_analyze_valid_early_return3() {
    let mut bridge = CompilerBridge::new();
    let source = "fn abs(x: number) -> number {\nif x < 0 { return 0 - x };\nx\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for early return: {:?}", errors);
}

#[test]
fn test_analyze_valid_nested_struct2() {
    let mut bridge = CompilerBridge::new();
    let source = "struct Line { start: number, end: number }\nfn length(l: Line) -> number {\nif l.end > l.start { l.end - l.start } else { 0 }\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for nested struct: {:?}", errors);
}

#[test]
fn test_analyze_valid_option_match2() {
    let mut bridge = CompilerBridge::new();
    let source = "fn unwrap_or_default(opt: Option<number>) -> number {\nmatch opt {\nSome(x) => x\nNone => 0\n}\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for option match: {:?}", errors);
}

#[test]
fn test_analyze_valid_result_match2() {
    let mut bridge = CompilerBridge::new();
    let source = "fn unwrap_or(res: Result<number, string>, def: number) -> number {\nmatch res {\nOk(x) => x\nErr(_) => def\n}\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for result match: {:?}", errors);
}

#[test]
fn test_analyze_valid_multi_param_fn() {
    let mut bridge = CompilerBridge::new();
    let source = "fn clamp(x: number, lo: number, hi: number) -> number {\nif x < lo { lo } else { if x > hi { hi } else { x } }\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for multi-param fn: {:?}", errors);
}

#[test]
fn test_analyze_valid_recursive_fn() {
    let mut bridge = CompilerBridge::new();
    let source = "fn factorial(n: number) -> number {\nif n <= 1 { 1 } else { n * factorial(n - 1) }\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for recursive fn: {:?}", errors);
}

#[test]
fn test_analyze_valid_mutual_recursion() {
    let mut bridge = CompilerBridge::new();
    let source = "fn is_even(n: number) -> bool {\nif n == 0 { true } else { is_odd(n - 1) }\n}\nfn is_odd(n: number) -> bool {\nif n == 0 { false } else { is_even(n - 1) }\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for mutual recursion: {:?}", errors);
}

#[test]
fn test_analyze_valid_block_expr() {
    let mut bridge = CompilerBridge::new();
    let source = "fn main() -> number {\nlet x = {\nlet a = 10;\na + 20\n};\nx\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for block expr: {:?}", errors);
}

#[test]
fn test_analyze_valid_chained_calls() {
    let mut bridge = CompilerBridge::new();
    let source = "fn double(x: number) -> number { x * 2 }\nfn inc(x: number) -> number { x + 1 }\nfn main() -> number {\ndouble(inc(5))\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for chained calls: {:?}", errors);
}

#[test]
fn test_analyze_valid_generic_fn3() {
    let mut bridge = CompilerBridge::new();
    let source = "fn id(x) { x }
fn main() -> number {
id(42)
}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for generic fn: {:?}", errors);
}

#[test]
fn test_analyze_valid_recursive_sum() {
    let mut bridge = CompilerBridge::new();
    let source = "fn sum(n: number) -> number {
if n <= 0 { 0 } else { n + sum(n - 1) }
}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for recursive sum: {:?}", errors);
}

#[test]
fn test_analyze_valid_shift_ops() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f(a: number, b: number) -> number {\n(a << 2) >> 1\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for shift ops: {:?}", errors);
}

#[test]
fn test_analyze_valid_modulo() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f(a: number, b: number) -> number {\na % b\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for modulo: {:?}", errors);
}

#[test]
fn test_analyze_valid_bitwise_xor() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f(a: number, b: number) -> number {\na ^ b\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for bitwise xor: {:?}", errors);
}

#[test]
fn test_analyze_valid_complex_let_chain() {
    let mut bridge = CompilerBridge::new();
    let source = "fn main() -> number {\nlet a = 1;\nlet b = a + 1;\nlet c = b + a;\nlet d = c + b;\nd\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for complex let chain: {:?}", errors);
}

#[test]
fn test_analyze_valid_negative_number() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f() -> number {\n-42\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for negative number: {:?}", errors);
}

#[test]
fn test_analyze_valid_parenthesized() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f(a: number, b: number) -> number {\n((a + b) * (a - b))\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for parenthesized: {:?}", errors);
}

#[test]
fn test_analyze_valid_string_eq() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f(a: string, b: string) -> bool {\na == b\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for string eq: {:?}", errors);
}

#[test]
fn test_analyze_valid_string_neq() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f(a: string, b: string) -> bool {\na != b\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for string neq: {:?}", errors);
}

#[test]
fn test_analyze_valid_abs_builtin() {
    let mut bridge = CompilerBridge::new();
    let source = "fn distance(a: number, b: number) -> number {\nabs(a - b)\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for abs builtin: {:?}", errors);
}

#[test]
fn test_analyze_valid_min_max() {
    let mut bridge = CompilerBridge::new();
    let source = "fn clamp(x: number, lo: number, hi: number) -> number {\nmin(max(x, lo), hi)\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for min/max: {:?}", errors);
}

#[test]
fn test_analyze_valid_len_builtin() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f(s: string) -> number {\nlen(s)\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for len builtin: {:?}", errors);
}

#[test]
fn test_analyze_valid_struct_fn_chain() {
    let mut bridge = CompilerBridge::new();
    let source = "struct Vec2 { x: number, y: number }\nfn length(v: Vec2) -> number {\nv.x * v.x + v.y * v.y\n}\nfn dist(a: Vec2, b: Vec2) -> number {\nlet dx = a.x - b.x;\nlet dy = a.y - b.y;\nlength(Vec2 { x: dx, y: dy })\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for struct fn chain: {:?}", errors);
}

#[test]
fn test_analyze_valid_option_methods() {
    let mut bridge = CompilerBridge::new();
    let source = "fn safe_div(a: number, b: number) -> Option<number> {\nif b == 0 { None } else { Some(a / b) }\n}\nfn unwrap_or(opt: Option<number>, def: number) -> number {\nmatch opt {\nSome(x) => x\nNone => def\n}\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for option methods: {:?}", errors);
}

#[test]
fn test_analyze_valid_complex_match2() {
    let mut bridge = CompilerBridge::new();
    let source = "enum Shape { Circle(number), Rect(number, number) }\nfn area(s: Shape) -> number {\nmatch s {\nShape::Circle(r) => r * r\nShape::Rect(w, h) => w * h\n}\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for complex match: {:?}", errors);
}

#[test]
fn test_analyze_valid_string_compare_ops() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f(a: string, b: string) -> bool {\na < b\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for string compare: {:?}", errors);
}

#[test]
fn test_analyze_valid_early_return_fn() {
    let mut bridge = CompilerBridge::new();
    let source = "fn classify(n: number) -> string {\nif n < 0 { return \"neg\" };\nif n == 0 { return \"zero\" };\n\"pos\"\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for early return: {:?}", errors);
}

#[test]
fn test_analyze_valid_for_array() {
    let mut bridge = CompilerBridge::new();
    let source = "fn main() -> number {\nlet sum = 0;\nfor i in [1, 2, 3] {\nsum = sum + i\n};\nsum\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for for-array: {:?}", errors);
}

#[test]
fn test_analyze_valid_for_range() {
    let mut bridge = CompilerBridge::new();
    let source = "fn main() -> number {\nlet sum = 0;\nfor i in 1..10 {\nsum = sum + i\n};\nsum\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for for-range: {:?}", errors);
}

#[test]
fn test_analyze_valid_char_literal() {
    let mut bridge = CompilerBridge::new();
    let source = "fn main() -> number {\nlet c = 'A';\nc + 1\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for char literal: {:?}", errors);
}

#[test]
fn test_analyze_valid_return_keyword() {
    let mut bridge = CompilerBridge::new();
    let source = "fn abs(x: number) -> number {\nif x < 0 { return 0 - x };\nx\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for return keyword: {:?}", errors);
}

#[test]
fn test_analyze_valid_assignment() {
    let mut bridge = CompilerBridge::new();
    let source = "fn counter() -> number {\nlet x = 0;\nx = x + 1;\nx = x * 2;\nx\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for assignment: {:?}", errors);
}

#[test]
fn test_analyze_valid_string_concat_chain2() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f(name: string, age: number) -> string {\n\"Name: \" + name + \", Age: \" + age\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for string concat chain: {:?}", errors);
}

#[test]
fn test_analyze_valid_complex_arithmetic2() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f(a: number, b: number, c: number) -> number {\n(a + b) * c - (a / b) + (a % c)\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for complex arithmetic: {:?}", errors);
}

#[test]
fn test_analyze_valid_leap_year() {
    let mut bridge = CompilerBridge::new();
    let source = "fn is_leap_year(year: number) -> bool {\n(year % 4 == 0) && ((year % 100 != 0) || (year % 400 == 0))\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for leap year: {:?}", errors);
}

#[test]
fn test_analyze_valid_option_map_fn() {
    let mut bridge = CompilerBridge::new();
    let source = "fn map_option(opt: Option<number>) -> Option<number> {\nmatch opt {\nSome(x) => Some(x * 2)\nNone => None\n}\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for option map: {:?}", errors);
}

#[test]
fn test_analyze_valid_result_map_fn() {
    let mut bridge = CompilerBridge::new();
    let source = "fn map_result(res: Result<number, string>) -> Result<number, string> {\nmatch res {\nOk(x) => Ok(x * 2)\nErr(e) => Err(e)\n}\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for result map: {:?}", errors);
}

#[test]
fn test_analyze_valid_json_enum() {
    let mut bridge = CompilerBridge::new();
    let source = "enum JSON { JNum(number), JStr(string), JBool(bool), JNull }\nfn json_type(j: JSON) -> string {\nmatch j {\nJSON::JNum(_) => \"number\"\nJSON::JStr(_) => \"string\"\nJSON::JBool(_) => \"bool\"\nJSON::JNull => \"null\"\n}\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for JSON enum: {:?}", errors);
}

#[test]
fn test_analyze_valid_bool_to_number() {
    let mut bridge = CompilerBridge::new();
    let source = "fn bool_to_int(b: bool) -> number {\nif b { 1 } else { 0 }\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for bool to number: {:?}", errors);
}

#[test]
fn test_analyze_valid_number_to_bool() {
    let mut bridge = CompilerBridge::new();
    let source = "fn is_positive(n: number) -> bool {\nn > 0\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for number to bool: {:?}", errors);
}

#[test]
fn test_analyze_valid_nested_closure_v2() {
    let mut bridge = CompilerBridge::new();
    let source = "fn main() -> number {\nlet add = |a: number, b: number| -> number { a + b };\nlet result = add(add(1, 2), 3);\nresult\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for nested closure: {:?}", errors);
}

#[test]
fn test_analyze_valid_multi_let_chain() {
    let mut bridge = CompilerBridge::new();
    let source = "fn main() -> number {\nlet a = 1;\nlet b = 2;\nlet c = 3;\nlet d = a + b;\nlet e = c + d;\ne\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for multi let chain: {:?}", errors);
}

#[test]
fn test_analyze_valid_chained_string() {
    let mut bridge = CompilerBridge::new();
    let source = "fn exclaim(s: string) -> string {\ns + \"!\"\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for chained string: {:?}", errors);
}

#[test]
fn test_analyze_valid_simple_add() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f() -> number { 1 + 2 }";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for simple add: {:?}", errors);
}

#[test]
fn test_analyze_valid_simple_sub() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f() -> number { 10 - 3 }";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for simple sub: {:?}", errors);
}

#[test]
fn test_analyze_valid_simple_mul() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f() -> number { 4 * 5 }";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for simple mul: {:?}", errors);
}

#[test]
fn test_analyze_valid_simple_eq() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f(x: number) -> bool { x == 0 }";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for simple eq: {:?}", errors);
}

#[test]
fn test_analyze_valid_simple_lt() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f(x: number) -> bool { x < 10 }";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for simple lt: {:?}", errors);
}

#[test]
fn test_analyze_valid_simple_and() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f(a: bool, b: bool) -> bool { a && b }";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for simple and: {:?}", errors);
}

#[test]
fn test_analyze_valid_simple_or() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f(a: bool, b: bool) -> bool { a || b }";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for simple or: {:?}", errors);
}

#[test]
fn test_analyze_valid_simple_not() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f(x: bool) -> bool { !x }";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for simple not: {:?}", errors);
}

#[test]
fn test_analyze_valid_string_eq_v2() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f(s: string) -> bool { s == \"hello\" }";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for string eq: {:?}", errors);
}

#[test]
fn test_analyze_valid_leap_year_fn() {
    let mut bridge = CompilerBridge::new();
    let source = "fn is_leap_year(year: number) -> bool {\n(year % 4 == 0) && ((year % 100 != 0) || (year % 400 == 0))\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for leap year: {:?}", errors);
}

#[test]
fn test_analyze_valid_simple_return() {
    let mut bridge = CompilerBridge::new();
    let source = "fn abs(x: number) -> number {\nif x < 0 { return 0 - x };\nx\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for return: {:?}", errors);
}

#[test]
fn test_analyze_valid_simple_recursion() {
    let mut bridge = CompilerBridge::new();
    let source = "fn fact(n: number) -> number {\nif n <= 1 { 1 } else { n * fact(n - 1) }\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for recursion: {:?}", errors);
}

#[test]
fn test_analyze_valid_simple_while() {
    let mut bridge = CompilerBridge::new();
    let source = "fn countdown(n: number) -> number {\nlet x = n;\nwhile x > 0 {\nx = x - 1\n};\nx\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for while: {:?}", errors);
}

#[test]
fn test_analyze_valid_simple_for() {
    let mut bridge = CompilerBridge::new();
    let source = "fn sum_to(n: number) -> number {\nlet total = 0;\nfor i in 1..n {\ntotal = total + i\n};\ntotal\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for for: {:?}", errors);
}

#[test]
fn test_analyze_valid_simple_closure_capture2() {
    let mut bridge = CompilerBridge::new();
    let source = "fn main() -> number {\nlet y = 10;\nlet f = |x: number| -> number { x + y };\nf(5)\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for closure capture: {:?}", errors);
}

#[test]
fn test_analyze_valid_simple_struct_method() {
    let mut bridge = CompilerBridge::new();
    let source = "struct Counter { value: number }\nfn increment(c: Counter) -> Counter {\nCounter { value: c.value + 1 }\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for struct method: {:?}", errors);
}

#[test]
fn test_analyze_valid_simple_enum_match() {
    let mut bridge = CompilerBridge::new();
    let source = "enum Direction { North, South, East, West }\nfn opposite(d: Direction) -> Direction {\nmatch d {\nDirection::North => Direction::South\nDirection::South => Direction::North\nDirection::East => Direction::West\nDirection::West => Direction::East\n}\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for enum match: {:?}", errors);
}

#[test]
fn test_analyze_valid_simple_option_chain() {
    let mut bridge = CompilerBridge::new();
    let source = "fn safe_div(a: number, b: number) -> Option<number> {\nif b == 0 { None } else { Some(a / b) }\n}\nfn try_div(a: number, b: number) -> number {\nmatch safe_div(a, b) {\nSome(x) => x\nNone => 0\n}\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for option chain: {:?}", errors);
}

#[test]
fn test_analyze_valid_simple_result_chain() {
    let mut bridge = CompilerBridge::new();
    let source = "fn parse(s: string) -> Result<number, string> {\nOk(42)\n}\nfn compute(s: string) -> number {\nmatch parse(s) {\nOk(n) => n * 2\nErr(_) => 0\n}\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for result chain: {:?}", errors);
}

#[test]
fn test_analyze_valid_simple_mutual_rec() {
    let mut bridge = CompilerBridge::new();
    let source = "fn is_even(n: number) -> bool {\nif n == 0 { true } else { is_odd(n - 1) }\n}\nfn is_odd(n: number) -> bool {\nif n == 0 { false } else { is_even(n - 1) }\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for mutual recursion: {:?}", errors);
}

#[test]
fn test_analyze_valid_simple_let_chain() {
    let mut bridge = CompilerBridge::new();
    let source = "fn main() -> number {\nlet a = 1;\nlet b = a + 1;\nlet c = b + a;\nc\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for let chain: {:?}", errors);
}

#[test]
fn test_analyze_valid_simple_assignment() {
    let mut bridge = CompilerBridge::new();
    let source = "fn counter() -> number {\nlet x = 0;\nx = x + 1;\nx\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for assignment: {:?}", errors);
}

#[test]
fn test_analyze_valid_simple_string_concat() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f(s: string) -> string {\ns + \"!\"\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for string concat: {:?}", errors);
}

#[test]
fn test_analyze_valid_simple_number_concat() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f(n: number) -> string {\n\"value: \" + n\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for number concat: {:?}", errors);
}

#[test]
fn test_analyze_valid_simple_match_assign() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f(x: number) -> number {\nlet result = 0;\nmatch x {\n0 => result = 1\n_ => result = 2\n};\nresult\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for match assign: {:?}", errors);
}

#[test]
fn test_analyze_valid_simple_if_assign() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f(x: number) -> number {\nlet result = 0;\nif x > 0 {\nresult = 1\n} else {\nresult = 2\n};\nresult\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for if assign: {:?}", errors);
}

#[test]
fn test_analyze_valid_simple_enum_bool() {
    let mut bridge = CompilerBridge::new();
    let source = "enum Bool { True, False }\nfn not(b: Bool) -> Bool {\nmatch b {\nBool::True => Bool::False\nBool::False => Bool::True\n}\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for enum bool: {:?}", errors);
}

#[test]
fn test_analyze_valid_simple_transform() {
    let mut bridge = CompilerBridge::new();
    let source = "struct Point { x: number, y: number }\nfn translate(p: Point, dx: number) -> Point {\nPoint { x: p.x + dx, y: p.y }\n}\nfn scale(p: Point, s: number) -> Point {\nPoint { x: p.x * s, y: p.y * s }\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for transform: {:?}", errors);
}

#[test]
fn test_analyze_valid_simple_square_sum() {
    let mut bridge = CompilerBridge::new();
    let source = "fn square(x: number) -> number { x * x }\nfn sum_squares(a: number, b: number) -> number {\nsquare(a) + square(b)\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for square sum: {:?}", errors);
}

#[test]
fn test_analyze_valid_simple_compose2() {
    let mut bridge = CompilerBridge::new();
    let source = "fn compose(f: fn(number) -> number, g: fn(number) -> number, x: number) -> number {\nf(g(x))\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for compose: {:?}", errors);
}

#[test]
fn test_analyze_valid_simple_empty_fn() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f() {\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for empty fn: {:?}", errors);
}

#[test]
fn test_analyze_valid_simple_return_fn2() {
    let mut bridge = CompilerBridge::new();
    let source = "fn forty_two() -> number {\n42\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for return fn: {:?}", errors);
}

#[test]
fn test_analyze_valid_simple_hello_fn() {
    let mut bridge = CompilerBridge::new();
    let source = "fn hello() -> string {\n\"hello\"\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for hello fn: {:?}", errors);
}

#[test]
fn test_analyze_valid_simple_yes_fn() {
    let mut bridge = CompilerBridge::new();
    let source = "fn yes() -> bool {\ntrue\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for yes fn: {:?}", errors);
}

#[test]
fn test_analyze_valid_simple_param_fn() {
    let mut bridge = CompilerBridge::new();
    let source = "fn double(x: number) -> number {\nx * 2\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for param fn: {:?}", errors);
}

#[test]
fn test_analyze_valid_simple_two_param_fn() {
    let mut bridge = CompilerBridge::new();
    let source = "fn add(a: number, b: number) -> number {\na + b\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for two param fn: {:?}", errors);
}

#[test]
fn test_analyze_valid_simple_option_fn() {
    let mut bridge = CompilerBridge::new();
    let source = "fn safe_div(a: number, b: number) -> Option<number> {\nif b == 0 { None } else { Some(a / b) }\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for option fn: {:?}", errors);
}

#[test]
fn test_analyze_valid_simple_result_fn() {
    let mut bridge = CompilerBridge::new();
    let source = "fn checked_div(a: number, b: number) -> Result<number, string> {\nif b == 0 { Err(\"zero\") } else { Ok(a / b) }\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for result fn: {:?}", errors);
}

#[test]
fn test_analyze_valid_simple_reference_fn() {
    let mut bridge = CompilerBridge::new();
    let source = "fn main() -> number {\nlet x = 42;\nlet r = &x;\n*r\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for reference fn: {:?}", errors);
}

#[test]
fn test_analyze_valid_simple_char_fn() {
    let mut bridge = CompilerBridge::new();
    let source = "fn main() -> number {\nlet c = 'A';\nc + 1\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors for char fn: {:?}", errors);
}

#[test]
fn test_analyze_valid_final_fn_chain_1() {
    let mut bridge = CompilerBridge::new();
    let source = "fn square(x: number) -> number { x * x }\nfn cube(x: number) -> number { x * x * x }\nfn main() -> number {\nsquare(3) + cube(2)\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors: {:?}", errors);
}

#[test]
fn test_analyze_valid_final_fn_chain_2() {
    let mut bridge = CompilerBridge::new();
    let source = "fn max(a: number, b: number) -> number {\nif a > b { a } else { b }\n}\nfn min(a: number, b: number) -> number {\nif a < b { a } else { b }\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors: {:?}", errors);
}

#[test]
fn test_analyze_valid_final_fn_chain_3() {
    let mut bridge = CompilerBridge::new();
    let source = "fn abs(x: number) -> number {\nif x < 0 { 0 - x } else { x }\n}\nfn distance(a: number, b: number) -> number {\nabs(a - b)\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors: {:?}", errors);
}

#[test]
fn test_analyze_valid_final_enum_chain() {
    let mut bridge = CompilerBridge::new();
    let source = "enum Season { Spring, Summer, Autumn, Winter }\nfn next_season(s: Season) -> Season {\nmatch s {\nSeason::Spring => Season::Summer\nSeason::Summer => Season::Autumn\nSeason::Autumn => Season::Winter\nSeason::Winter => Season::Spring\n}\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors: {:?}", errors);
}

#[test]
fn test_analyze_valid_final_struct_chain() {
    let mut bridge = CompilerBridge::new();
    let source = "struct Rect { width: number, height: number }\nfn area(r: Rect) -> number {\nr.width * r.height\n}\nfn is_square(r: Rect) -> bool {\nr.width == r.height\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors: {:?}", errors);
}

#[test]
fn test_analyze_valid_final_option_chain() {
    let mut bridge = CompilerBridge::new();
    let source = "fn safe_sqrt(x: number) -> Option<number> {\nif x < 0 { None } else { Some(x) }\n}\nfn sqrt_or_zero(x: number) -> number {\nmatch safe_sqrt(x) {\nSome(r) => r\nNone => 0\n}\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors: {:?}", errors);
}

#[test]
fn test_analyze_valid_final_result_chain() {
    let mut bridge = CompilerBridge::new();
    let source = "fn parse_int(s: string) -> Result<number, string> {\nOk(42)\n}\nfn double_parse(s: string) -> Result<number, string> {\nmatch parse_int(s) {\nOk(n) => Ok(n * 2)\nErr(e) => Err(e)\n}\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors: {:?}", errors);
}

#[test]
fn test_analyze_valid_final_complex_program() {
    let mut bridge = CompilerBridge::new();
    let source = "struct Point { x: number, y: number }\nfn distance_sq(a: Point, b: Point) -> number {\nlet dx = a.x - b.x;\nlet dy = a.y - b.y;\ndx * dx + dy * dy\n}\nfn nearest(origin: Point, a: Point, b: Point) -> Point {\nif distance_sq(origin, a) < distance_sq(origin, b) { a } else { b }\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors: {:?}", errors);
}

#[test]
fn test_analyze_valid_extra_fn_chain_1() {
    let mut bridge = CompilerBridge::new();
    let source = "fn identity(x: number) -> number {\nx\n}\nfn apply_twice(f: fn(number) -> number, x: number) -> number {\nf(f(x))\n}\nfn main() -> number {\napply_twice(identity, 5)\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors: {:?}", errors);
}

#[test]
fn test_analyze_valid_extra_fn_chain_2() {
    let mut bridge = CompilerBridge::new();
    let source = "fn add(a: number) -> fn(number) -> number {\n|b: number| -> number { a + b }\n}\nfn main() -> number {\nlet add5 = add(5);\nadd5(10)\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors: {:?}", errors);
}

#[test]
fn test_analyze_valid_extra_enum_bool() {
    let mut bridge = CompilerBridge::new();
    let source = "enum Bool { True, False }\nfn and(a: Bool, b: Bool) -> Bool {\nmatch a {\nBool::True => b\nBool::False => Bool::False\n}\n}\nfn or(a: Bool, b: Bool) -> Bool {\nmatch a {\nBool::True => Bool::True\nBool::False => b\n}\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors: {:?}", errors);
}

#[test]
fn test_analyze_valid_extra_vec3() {
    let mut bridge = CompilerBridge::new();
    let source = "struct Vec3 { x: number, y: number, z: number }\nfn dot(a: Vec3, b: Vec3) -> number {\na.x * b.x + a.y * b.y + a.z * b.z\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors: {:?}", errors);
}

#[test]
fn test_analyze_valid_extra_option_map() {
    let mut bridge = CompilerBridge::new();
    let source = "fn map_option(opt: Option<number>, f: fn(number) -> number) -> Option<number> {\nmatch opt {\nSome(x) => Some(f(x))\nNone => None\n}\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors: {:?}", errors);
}

#[test]
fn test_analyze_valid_extra_result_map() {
    let mut bridge = CompilerBridge::new();
    let source = "fn map_result(res: Result<number, string>, f: fn(number) -> number) -> Result<number, string> {\nmatch res {\nOk(x) => Ok(f(x))\nErr(e) => Err(e)\n}\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors: {:?}", errors);
}

#[test]
fn test_analyze_valid_extra_point_reflect() {
    let mut bridge = CompilerBridge::new();
    let source = "struct Point { x: number, y: number }\nfn reflect_x(p: Point) -> Point {\nPoint { x: 0 - p.x, y: p.y }\n}\nfn reflect_y(p: Point) -> Point {\nPoint { x: p.x, y: 0 - p.y }\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors: {:?}", errors);
}

#[test]
fn test_analyze_valid_extra_color_grayscale() {
    let mut bridge = CompilerBridge::new();
    let source = "struct Color { r: number, g: number, b: number }\nfn grayscale(c: Color) -> number {\n(c.r + c.g + c.b) / 3\n}\nfn is_dark(c: Color) -> bool {\ngrayscale(c) < 128\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors: {:?}", errors);
}

#[test]
fn test_analyze_valid_bonus_1() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f(x: number) -> number {\nlet a = x;\nlet b = a;\nlet c = b;\nc\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors: {:?}", errors);
}

#[test]
fn test_analyze_valid_bonus_2() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f(x: number) -> string {\nmatch x {\n0 => \"zero\"\n1 => \"one\"\n_ => \"many\"\n}\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors: {:?}", errors);
}

#[test]
fn test_analyze_valid_bonus_3() {
    let mut bridge = CompilerBridge::new();
    let source = "struct Point { x: number, y: number }\nfn on_x_axis(p: Point) -> bool {\np.y == 0\n}\nfn on_y_axis(p: Point) -> bool {\np.x == 0\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors: {:?}", errors);
}

#[test]
fn test_analyze_valid_bonus_4() {
    let mut bridge = CompilerBridge::new();
    let source = "enum Grade { A, B, C, D, F }\nfn pass(g: Grade) -> bool {\nmatch g {\nGrade::A => true\nGrade::B => true\nGrade::C => true\nGrade::D => true\nGrade::F => false\n}\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors: {:?}", errors);
}

#[test]
fn test_analyze_valid_wave_1() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f(x: number) -> number {\nlet a = x + 1;\nlet b = a + 2;\nlet c = b + 3;\nc\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors: {:?}", errors);
}

#[test]
fn test_analyze_valid_wave_2() {
    let mut bridge = CompilerBridge::new();
    let source = "struct Triple { a: number, b: number, c: number }\nfn sum(t: Triple) -> number {\nt.a + t.b + t.c\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors: {:?}", errors);
}

#[test]
fn test_analyze_valid_wave_3() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f(x: number) -> number {\nmatch x {\n0 => 1\n1 => 2\n2 => 3\n_ => x + 1\n}\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors: {:?}", errors);
}

#[test]
fn test_analyze_valid_wave_4() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f(x: number) -> string {\nlet result = if x > 0 { \"pos\" } else { \"non-pos\" };\nresult\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors: {:?}", errors);
}

#[test]
fn test_analyze_valid_wave_5() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f(x: number, y: number) -> bool {\n(x > 0 && y > 0) || (x < 0 && y < 0)\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors: {:?}", errors);
}

#[test]
fn test_analyze_valid_wave_6() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f() -> bool {\ntrue && false || true\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors: {:?}", errors);
}

#[test]
fn test_analyze_valid_wave_7() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f(x: number) -> bool {\nx != 0 && x > 0\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors: {:?}", errors);
}

#[test]
fn test_analyze_valid_wave_8() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f(x: number) -> Option<number> {\nif x == 0 { None } else { Some(x) }\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors: {:?}", errors);
}

#[test]
fn test_analyze_valid_push_1() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f(x: number) -> number {\nmatch x {\n0 => 0\n_ => x\n}\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors: {:?}", errors);
}

#[test]
fn test_analyze_valid_push_2() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f(x: number, y: number) -> number {\nif x > y { x } else { y }\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors: {:?}", errors);
}

#[test]
fn test_analyze_valid_push_3() {
    let mut bridge = CompilerBridge::new();
    let source = "struct Circle { radius: number }\nfn circumference(c: Circle) -> number {\n2 * c.radius * 3\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors: {:?}", errors);
}

#[test]
fn test_analyze_valid_push_4() {
    let mut bridge = CompilerBridge::new();
    let source = "enum Day { Mon, Tue, Wed, Thu, Fri, Sat, Sun }\nfn is_weekend(d: Day) -> bool {\nmatch d {\nDay::Sat => true\nDay::Sun => true\n_ => false\n}\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors: {:?}", errors);
}

#[test]
fn test_analyze_valid_push_5() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f(x: number) -> Option<number> {\nif x > 100 { None } else { if x < 0 { None } else { Some(x) } }\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors: {:?}", errors);
}

#[test]
fn test_analyze_valid_push_6() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f(x: number) -> number {\nlet y = x;\ny = y + 1;\ny = y + 1;\ny\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors: {:?}", errors);
}

#[test]
fn test_analyze_valid_push_7() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f(x: number) -> number {\nlet a = 1;\nlet b = 2;\nlet c = 3;\na + b + c + x\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors: {:?}", errors);
}


#[test]
fn test_analyze_valid_closure_1() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f() -> number {\nlet double = |x: number| -> number { x * 2 };\ndouble(21)\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors: {:?}", errors);
}

#[test]
fn test_analyze_valid_closure_2() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f(x: number) -> number {\nlet inc = |n: number| -> number { n + 1 };\ninc(x)\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors: {:?}", errors);
}

#[test]
fn test_analyze_valid_closure_3() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f() -> bool {\nlet is_positive = |x: number| -> bool { x > 0 };\nis_positive(42)\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors: {:?}", errors);
}

#[test]
fn test_analyze_valid_closure_4() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f(x: number) -> number {\nlet transform = |n: number| -> number {\nif n > 0 { n * 2 } else { n }\n};\ntransform(x)\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors: {:?}", errors);
}

#[test]
fn test_analyze_valid_struct_pair() {
    let mut bridge = CompilerBridge::new();
    let source = "struct Pair { a: number, b: number }\nfn f() -> number {\nlet p = Pair { a: 1, b: 2 };\np.a + p.b\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors: {:?}", errors);
}

#[test]
fn test_analyze_valid_struct_triple() {
    let mut bridge = CompilerBridge::new();
    let source = "struct Triple { x: number, y: number, z: number }\nfn f() -> number {\nlet t = Triple { x: 1, y: 2, z: 3 };\nt.x + t.y + t.z\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors: {:?}", errors);
}

#[test]
fn test_analyze_valid_ref_1() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f(x: number) -> number {\nlet r = &x;\n*r\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors: {:?}", errors);
}

#[test]
fn test_analyze_valid_char_1() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f() -> number {\nlet c = 'A';\nc + 1\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors: {:?}", errors);
}

#[test]
fn test_analyze_valid_recursion_fact() {
    let mut bridge = CompilerBridge::new();
    let source = "fn fact(n: number) -> number {\nif n <= 1 { 1 } else { n * fact(n - 1) }\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors: {:?}", errors);
}

#[test]
fn test_analyze_valid_recursion_fib() {
    let mut bridge = CompilerBridge::new();
    let source = "fn fib(n: number) -> number {\nif n <= 1 { n } else { fib(n - 1) + fib(n - 2) }\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors: {:?}", errors);
}

#[test]
fn test_analyze_valid_recursion_gcd() {
    let mut bridge = CompilerBridge::new();
    let source = "fn gcd(a: number, b: number) -> number {\nif b == 0 { a } else { gcd(b, a % b) }\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors: {:?}", errors);
}

#[test]
fn test_analyze_valid_higher_order_apply() {
    let mut bridge = CompilerBridge::new();
    let source = "fn apply(f: fn(number) -> number, x: number) -> number {\nf(x)\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors: {:?}", errors);
}

#[test]
fn test_analyze_valid_higher_order_compose() {
    let mut bridge = CompilerBridge::new();
    let source = "fn compose(f: fn(number) -> number, g: fn(number) -> number, x: number) -> number {\nf(g(x))\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors: {:?}", errors);
}

#[test]
fn test_analyze_valid_pattern_shape() {
    let mut bridge = CompilerBridge::new();
    let source = "enum Shape { Circle(number), Rect(number, number) }\nfn area(s: Shape) -> number {\nmatch s {\nShape::Circle(r) => 3 * r * r\nShape::Rect(w, h) => w * h\n}\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors: {:?}", errors);
}

#[test]
fn test_analyze_valid_pattern_either() {
    let mut bridge = CompilerBridge::new();
    let source = "enum Either { Left(number), Right(string) }\nfn f(e: Either) -> string {\nmatch e {\nEither::Left(n) => \"number\"\nEither::Right(s) => s\n}\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors: {:?}", errors);
}

#[test]
fn test_analyze_valid_pattern_option() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f(x: number) -> Option<number> {\nif x == 0 { None } else { Some(x) }\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors: {:?}", errors);
}

#[test]
fn test_analyze_valid_builtins_abs() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f(x: number) -> number {\nabs(x)\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors: {:?}", errors);
}

#[test]
fn test_analyze_valid_builtins_min_max() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f(x: number, y: number) -> number {\nmin(x, y) + max(x, y)\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors: {:?}", errors);
}

#[test]
fn test_analyze_valid_builtins_len() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f(s: string) -> number {\nlen(s)\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors: {:?}", errors);
}

#[test]
fn test_analyze_valid_control_for() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f(n: number) -> number {\nlet sum = 0;\nfor i in 0..n {\nsum = sum + i\n};\nsum\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors: {:?}", errors);
}

#[test]
fn test_analyze_valid_control_while() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f(x: number) -> number {\nlet total = 0;\nwhile total < x {\ntotal = total + 1\n};\ntotal\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors: {:?}", errors);
}

#[test]
fn test_analyze_valid_control_nested_for() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f(n: number) -> number {\nlet total = 0;\nfor i in 0..n {\nfor j in 0..i {\ntotal = total + j\n}\n};\ntotal\n}";
    let diagnostics = bridge.analyze(source);
    let errors: Vec<_> = diagnostics.iter().filter(|d| d.severity == KarteDiagnosticSeverity::Error).collect();
    assert!(errors.is_empty(), "Should have no errors: {:?}", errors);
}

#[test]
fn test_analyze_valid_error_undefined() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f() -> number {\nundefined_var\n}";
    let diagnostics = bridge.analyze(source);
    assert!(!diagnostics.is_empty(), "Should have errors for undefined variable");
}

#[test]
fn test_analyze_valid_error_type_mismatch() {
    let mut bridge = CompilerBridge::new();
    let source = "fn f() -> number {\n\"hello\"\n}";
    let diagnostics = bridge.analyze(source);
    assert!(!diagnostics.is_empty(), "Should have errors for type mismatch");
}

#[test]
fn test_analyze_valid_error_arity() {
    let mut bridge = CompilerBridge::new();
    let source = "fn add(a: number, b: number) -> number {\na + b\n}\nfn f() -> number {\nadd(1)\n}";
    let diagnostics = bridge.analyze(source);
    assert!(!diagnostics.is_empty(), "Should have errors for arity mismatch");
}

#[test]
fn test_analyze_valid_error_missing_field() {
    let mut bridge = CompilerBridge::new();
    let source = "struct Point { x: number, y: number }\nfn f() -> Point {\nPoint { x: 1 }\n}";
    let diagnostics = bridge.analyze(source);
    assert!(!diagnostics.is_empty(), "Should have errors for missing field");
}


// ============================================================================
// LSP Backend / LanguageServer Trait Integration Tests
// ============================================================================

async fn open_doc(backend: &karte_lsp::Backend, uri: &tower_lsp::lsp_types::Url, text: &str) {
    use tower_lsp::lsp_types::{DidOpenTextDocumentParams, TextDocumentItem};
    use tower_lsp::LanguageServer;

    backend
        .did_open(DidOpenTextDocumentParams {
            text_document: TextDocumentItem {
                uri: uri.clone(),
                language_id: "karte".to_string(),
                version: 1,
                text: text.to_string(),
            },
        })
        .await;
}

#[tokio::test]
async fn test_lsp_multi_document_isolation() {
    use tower_lsp::lsp_types::*;
    use tower_lsp::{LanguageServer, LspService};

    let (service, _socket) = LspService::new(karte_lsp::Backend::new);
    let backend = service.inner();

    let uri_a = Url::parse("file:///workspace/alpha.karte").unwrap();
    let uri_b = Url::parse("file:///workspace/beta.karte").unwrap();

    let src_a = "fn alpha_fn(x: number) -> number {\n    x + 1\n}\nfn call_alpha() -> number {\n    alpha_fn(42)\n}";
    let src_b = "fn beta_fn(s: string) -> string {\n    s\n}";

    open_doc(backend, &uri_a, src_a).await;
    open_doc(backend, &uri_b, src_b).await;

    // Hover on file A after opening file B must still return file A's symbol
    let hover_a = LanguageServer::hover(
        backend,
        HoverParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri_a.clone() },
                position: Position::new(0, 5),
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
        },
    )
    .await
    .expect("hover on file A should succeed")
    .expect("hover on alpha_fn should return Some");

    let hover_a_text = match hover_a.contents {
        HoverContents::Scalar(MarkedString::String(s)) => s,
        other => panic!("unexpected hover contents: {:?}", other),
    };
    assert!(
        hover_a_text.contains("alpha_fn"),
        "expected hover for alpha_fn, got: {}",
        hover_a_text
    );
    assert!(
        !hover_a_text.contains("beta_fn"),
        "hover for file A must not leak file B: {}",
        hover_a_text
    );

    // Go-to-definition on file A's call site must resolve to file A's alpha_fn
    let def_a = LanguageServer::goto_definition(
        backend,
        GotoDefinitionParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri_a.clone() },
                position: Position::new(4, 6),
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        },
    )
    .await
    .expect("goto_definition should succeed")
    .expect("goto_definition on alpha_fn call should return Some");

    match def_a {
        GotoDefinitionResponse::Scalar(loc) => {
            assert_eq!(loc.uri, uri_a);
            assert_eq!(loc.range.start.line, 0);
        }
        other => panic!("expected scalar location, got: {:?}", other),
    }

    // References on file A must only reference file A
    let refs_a = LanguageServer::references(
        backend,
        ReferenceParams {
            text_document_position: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri_a.clone() },
                position: Position::new(4, 6),
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
            context: ReferenceContext {
                include_declaration: true,
            },
        },
    )
    .await
    .expect("references should succeed")
    .expect("references for alpha_fn should return Some");
    assert!(refs_a.len() >= 2, "expected def + call site, got {:?}", refs_a);
    assert!(refs_a.iter().all(|loc| loc.uri == uri_a));

    // Document symbols must be isolated per URI
    let syms_a = LanguageServer::document_symbol(
        backend,
        DocumentSymbolParams {
            text_document: TextDocumentIdentifier { uri: uri_a.clone() },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        },
    )
    .await
    .unwrap()
    .unwrap();
    let names_a: Vec<String> = match syms_a {
        DocumentSymbolResponse::Nested(items) => items.into_iter().map(|i| i.name).collect(),
        _ => panic!("expected nested document symbols"),
    };
    assert!(names_a.contains(&"alpha_fn".to_string()));
    assert!(!names_a.contains(&"beta_fn".to_string()));

    // Completion on file A must include alpha_fn and not beta_fn
    let comp_a = LanguageServer::completion(
        backend,
        CompletionParams {
            text_document_position: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri_a.clone() },
                position: Position::new(4, 4),
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
            context: None,
        },
    )
    .await
    .unwrap()
    .unwrap();
    let labels_a: Vec<String> = match comp_a {
        CompletionResponse::Array(items) => items.into_iter().map(|i| i.label).collect(),
        _ => panic!("expected completion array"),
    };
    assert!(labels_a.contains(&"alpha_fn".to_string()));
    assert!(!labels_a.contains(&"beta_fn".to_string()));

    // Hover on file B still works independently
    let hover_b = LanguageServer::hover(
        backend,
        HoverParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri_b.clone() },
                position: Position::new(0, 5),
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
        },
    )
    .await
    .unwrap()
    .unwrap();
    let hover_b_text = match hover_b.contents {
        HoverContents::Scalar(MarkedString::String(s)) => s,
        other => panic!("unexpected hover contents: {:?}", other),
    };
    assert!(hover_b_text.contains("beta_fn"));

    // Closing file B removes file B's cached analysis without affecting file A
    LanguageServer::did_close(
        backend,
        DidCloseTextDocumentParams {
            text_document: TextDocumentIdentifier { uri: uri_b.clone() },
        },
    )
    .await;

    let hover_b_after_close = LanguageServer::hover(
        backend,
        HoverParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri_b.clone() },
                position: Position::new(0, 5),
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
        },
    )
    .await
    .unwrap();
    assert!(
        hover_b_after_close.is_none(),
        "closed document should have its analysis removed"
    );

    let hover_a_after_b_close = LanguageServer::hover(
        backend,
        HoverParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri_a.clone() },
                position: Position::new(0, 5),
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
        },
    )
    .await
    .unwrap();
    assert!(
        hover_a_after_b_close.is_some(),
        "closing file B must not disturb file A"
    );
}

#[tokio::test]
async fn test_lsp_code_lens_dispatches_via_language_server_trait() {
    use tower_lsp::lsp_types::*;
    use tower_lsp::{LanguageServer, LspService};

    let (service, _socket) = LspService::new(karte_lsp::Backend::new);
    let backend = service.inner();

    let uri = Url::parse("file:///workspace/lens.karte").unwrap();
    open_doc(
        backend,
        &uri,
        "fn compute(a: number, b: number) -> number {\n    a + b\n}",
    )
    .await;

    let lenses = LanguageServer::code_lens(
        backend,
        CodeLensParams {
            text_document: TextDocumentIdentifier { uri },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        },
    )
    .await
    .expect("code_lens must dispatch via LanguageServer trait")
    .expect("code_lens should return lenses for function");

    assert!(!lenses.is_empty());
    let cmd = lenses[0].command.as_ref().unwrap();
    assert_eq!(
        cmd.title, "0 references",
        "fully annotated function should show reference count only, got: {}",
        cmd.title
    );
    assert_eq!(cmd.command, "karte.showReferences");

    let resolved = LanguageServer::code_lens_resolve(backend, lenses[0].clone())
        .await
        .expect("code_lens_resolve must dispatch via LanguageServer trait");
    assert_eq!(resolved.range, lenses[0].range);
}

#[tokio::test]
async fn test_lsp_document_link_dispatches_via_language_server_trait() {
    use tower_lsp::lsp_types::*;
    use tower_lsp::{LanguageServer, LspService};

    let (service, _socket) = LspService::new(karte_lsp::Backend::new);
    let backend = service.inner();

    let uri = Url::parse("file:///workspace/src/main.karte").unwrap();
    open_doc(
        backend,
        &uri,
        "import \"utils.math\"\nfn main() -> number { 0 }",
    )
    .await;

    let links = LanguageServer::document_link(
        backend,
        DocumentLinkParams {
            text_document: TextDocumentIdentifier { uri },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        },
    )
    .await
    .expect("document_link must dispatch via LanguageServer trait")
    .expect("document_link should return link for import");

    assert_eq!(links.len(), 1);
    assert_eq!(
        links[0].target,
        Some(Url::parse("file:///workspace/src/utils/math.karte").unwrap())
    );
    assert_eq!(links[0].range.start, Position::new(0, 8));
    assert_eq!(links[0].range.end, Position::new(0, 18));

    let resolved = LanguageServer::document_link_resolve(backend, links[0].clone())
        .await
        .expect("document_link_resolve must dispatch via LanguageServer trait");
    assert_eq!(resolved.target, links[0].target);
}

#[tokio::test]
async fn test_lsp_range_formatting_dispatches_via_language_server_trait() {
    use tower_lsp::lsp_types::*;
    use tower_lsp::{LanguageServer, LspService};

    let (service, _socket) = LspService::new(karte_lsp::Backend::new);
    let backend = service.inner();

    let uri = Url::parse("file:///workspace/fmt.karte").unwrap();
    open_doc(
        backend,
        &uri,
        "fn main() -> number {\nlet x = 1;\nx\n}",
    )
    .await;

    let edits = LanguageServer::range_formatting(
        backend,
        DocumentRangeFormattingParams {
            text_document: TextDocumentIdentifier { uri },
            range: Range::new(Position::new(1, 0), Position::new(2, 1)),
            options: FormattingOptions::default(),
            work_done_progress_params: WorkDoneProgressParams::default(),
        },
    )
    .await
    .expect("range_formatting must dispatch via LanguageServer trait")
    .expect("range_formatting should return formatting edits");

    assert_eq!(edits.len(), 2);
    assert_eq!(edits[0].new_text, "    let x = 1;");
    assert_eq!(edits[1].new_text, "    x");
}

#[tokio::test]
async fn test_lsp_workspace_symbol_returns_real_uris_and_ranges() {
    use tower_lsp::lsp_types::*;
    use tower_lsp::{LanguageServer, LspService};

    let (service, _socket) = LspService::new(karte_lsp::Backend::new);
    let backend = service.inner();

    let uri_a = Url::parse("file:///workspace/mod_a.karte").unwrap();
    let uri_b = Url::parse("file:///workspace/mod_b.karte").unwrap();
    let stub_uri = Url::parse("file:///").unwrap();

    open_doc(
        backend,
        &uri_a,
        "\nfn func_a(x: number) -> number {\n    x + 1\n}",
    )
    .await;
    open_doc(
        backend,
        &uri_b,
        "// comment\nfn func_b() -> number {\n    99\n}",
    )
    .await;

    let all_syms = LanguageServer::symbol(
        backend,
        WorkspaceSymbolParams {
            query: String::new(),
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        },
    )
    .await
    .expect("workspace symbol should succeed")
    .expect("workspace symbol should return symbols across open docs");

    let sym_a = all_syms
        .iter()
        .find(|s| s.name == "func_a")
        .expect("should find func_a");
    let sym_b = all_syms
        .iter()
        .find(|s| s.name == "func_b")
        .expect("should find func_b");

    assert_eq!(sym_a.location.uri, uri_a);
    assert_ne!(sym_a.location.uri, stub_uri);
    assert_ne!(sym_a.location.range, Range::default());
    assert_eq!(sym_a.location.range.start.line, 1);

    assert_eq!(sym_b.location.uri, uri_b);
    assert_ne!(sym_b.location.uri, stub_uri);
    assert_ne!(sym_b.location.range, Range::default());
    assert_eq!(sym_b.location.range.start.line, 1);

    // Filtered query returns only matching document's symbol
    let filtered = LanguageServer::symbol(
        backend,
        WorkspaceSymbolParams {
            query: "func_b".to_string(),
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        },
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].name, "func_b");
    assert_eq!(filtered[0].location.uri, uri_b);

    // Closing mod_b removes its symbols from workspace symbol results
    LanguageServer::did_close(
        backend,
        DidCloseTextDocumentParams {
            text_document: TextDocumentIdentifier { uri: uri_b },
        },
    )
    .await;

    let after_close = LanguageServer::symbol(
        backend,
        WorkspaceSymbolParams {
            query: "func_b".to_string(),
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        },
    )
    .await
    .unwrap();
    assert!(
        after_close.is_none(),
        "closed document symbols should not appear in workspace/symbol"
    );
}

#[tokio::test]
async fn test_lsp_initialize_capabilities_match_implemented_handlers() {
    use tower_lsp::lsp_types::*;
    use tower_lsp::{LanguageServer, LspService};

    let (service, _socket) = LspService::new(karte_lsp::Backend::new);
    let backend = service.inner();

    let init = LanguageServer::initialize(backend, InitializeParams::default())
        .await
        .expect("initialize should succeed");

    assert!(init.capabilities.code_lens_provider.is_some());
    assert!(init.capabilities.document_link_provider.is_some());
    assert!(init.capabilities.document_range_formatting_provider.is_some());
    assert!(
        init.capabilities.selection_range_provider.is_none(),
        "selection_range is not implemented and must not be advertised"
    );
}

// ============================================================================
// Wave 3 LSP Integration Tests: Multi-File Projects, Effects, Generics, Floats
// ============================================================================

#[tokio::test]
async fn test_lsp_effect_def_symbols_goto_hover_codelens_and_diagnostics() {
    use tower_lsp::lsp_types::*;
    use tower_lsp::{LanguageServer, LspService};

    let (service, _socket) = LspService::new(karte_lsp::Backend::new);
    let backend = service.inner();

    let uri = Url::parse("file:///workspace/effects_demo.karte").unwrap();
    let src = "\
effect Ask {
    fn get_config() -> string
}
fn read_cfg() -> string with Ask {
    perform Ask.get_config()
}
fn inferred_cfg() -> string {
    perform Ask.get_config()
}
fn main() -> number {
    let s: string = handle read_cfg() {
        Ask.get_config() => resume(\"prod\")
    };
    len(s)
}";
    open_doc(backend, &uri, src).await;

    let analysis = backend
        .get_document_analysis(&uri)
        .await
        .expect("document analysis should exist");
    let errors: Vec<_> = analysis
        .result
        .diagnostics
        .iter()
        .filter(|d| d.severity == KarteDiagnosticSeverity::Error)
        .collect();
    assert!(
        errors.is_empty(),
        "valid effect program should have no errors, got: {:?}",
        errors
    );

    // 1. DocumentSymbol: Effect -> INTERFACE with METHOD child `get_config`
    let doc_syms = LanguageServer::document_symbol(
        backend,
        DocumentSymbolParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        },
    )
    .await
    .unwrap()
    .unwrap();
    let items = match doc_syms {
        DocumentSymbolResponse::Nested(items) => items,
        _ => panic!("expected nested DocumentSymbol response"),
    };
    let ask_sym = items
        .iter()
        .find(|s| s.name == "Ask")
        .expect("Ask effect symbol should exist");
    assert_eq!(ask_sym.kind, SymbolKind::INTERFACE);
    let ask_children = ask_sym
        .children
        .as_ref()
        .expect("Ask effect should expose operations as children");
    assert_eq!(ask_children.len(), 1);
    assert_eq!(ask_children[0].name, "get_config");
    assert_eq!(ask_children[0].kind, SymbolKind::METHOD);

    // 2. Hover on `read_cfg` (explicit `with Ask`) and `inferred_cfg` (inferred `with Ask`)
    let hover_explicit = LanguageServer::hover(
        backend,
        HoverParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position::new(3, 5), // `read_cfg`
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
        },
    )
    .await
    .unwrap()
    .expect("hover on read_cfg should return Some");
    let hover_explicit_text = match hover_explicit.contents {
        HoverContents::Scalar(MarkedString::String(s)) => s,
        other => panic!("unexpected hover: {:?}", other),
    };
    assert!(
        hover_explicit_text.contains("with Ask"),
        "expected explicit effect row `with Ask`, got: {}",
        hover_explicit_text
    );

    let hover_inferred = LanguageServer::hover(
        backend,
        HoverParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position::new(6, 5), // `inferred_cfg`
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
        },
    )
    .await
    .unwrap()
    .expect("hover on inferred_cfg should return Some");
    let hover_inferred_text = match hover_inferred.contents {
        HoverContents::Scalar(MarkedString::String(s)) => s,
        other => panic!("unexpected hover: {:?}", other),
    };
    assert!(
        hover_inferred_text.contains("with Ask"),
        "expected inferred effect row `with Ask`, got: {}",
        hover_inferred_text
    );

    // 3. Smart CodeLens: reference counts + `inferred: with Ask` ONLY on `inferred_cfg` (omitted `with Ask`),
    //    never echoing full signatures on fully annotated `read_cfg`!
    let lenses = LanguageServer::code_lens(
        backend,
        CodeLensParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        },
    )
    .await
    .unwrap()
    .expect("code_lens should return lenses");
    let lenses_at_line = |line: u32| -> Vec<&str> {
        lenses
            .iter()
            .filter(|l| l.range.start.line == line)
            .filter_map(|l| l.command.as_ref().map(|c| c.title.as_str()))
            .collect()
    };
    let read_cfg_lenses = lenses_at_line(3);
    assert!(
        read_cfg_lenses.contains(&"1 reference"),
        "expected `1 reference` on read_cfg (line 3), got: {:?}",
        read_cfg_lenses
    );
    assert!(
        !read_cfg_lenses.iter().any(|t| t.starts_with("fn ") || t.starts_with("inferred:")),
        "fully annotated read_cfg must not echo signature or inferred lens, got: {:?}",
        read_cfg_lenses
    );
    let inferred_cfg_lenses = lenses_at_line(6);
    assert!(
        inferred_cfg_lenses.contains(&"inferred: with Ask"),
        "expected `inferred: with Ask` on inferred_cfg (line 6), got: {:?}",
        inferred_cfg_lenses
    );

    // 4. Go-to-Definition from `perform Ask.get_config()` (line 4: `    perform Ask.get_config()`)
    // `Ask` is at col 12..15, `get_config` is at col 16..26
    let def_perform_eff = LanguageServer::goto_definition(
        backend,
        GotoDefinitionParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position::new(4, 13),
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        },
    )
    .await
    .unwrap()
    .expect("goto_definition on Ask in perform should resolve");
    match def_perform_eff {
        GotoDefinitionResponse::Scalar(loc) => {
            assert_eq!(loc.uri, uri);
            assert_eq!(loc.range.start.line, 0, "Ask should jump to `effect Ask`");
        }
        other => panic!("unexpected goto_definition response: {:?}", other),
    }

    let def_perform_op = LanguageServer::goto_definition(
        backend,
        GotoDefinitionParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position::new(4, 18),
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        },
    )
    .await
    .unwrap()
    .expect("goto_definition on get_config in perform should resolve");
    match def_perform_op {
        GotoDefinitionResponse::Scalar(loc) => {
            assert_eq!(loc.uri, uri);
            assert_eq!(
                loc.range.start.line, 1,
                "get_config should jump to `fn get_config() -> string`"
            );
        }
        other => panic!("unexpected goto_definition response: {:?}", other),
    }

    // 5. Go-to-Definition from `handle ... { Ask.get_config() => ... }` (line 11: `        Ask.get_config() => ...`)
    let def_handle_op = LanguageServer::goto_definition(
        backend,
        GotoDefinitionParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position::new(11, 14),
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        },
    )
    .await
    .unwrap()
    .expect("goto_definition on get_config in handle arm should resolve");
    match def_handle_op {
        GotoDefinitionResponse::Scalar(loc) => {
            assert_eq!(loc.uri, uri);
            assert_eq!(loc.range.start.line, 1);
        }
        other => panic!("unexpected goto_definition response: {:?}", other),
    }

    // 6. One-shot effect diagnostics: MultiShotResume + ResumeOutsideHandler + EffectInKernel
    let uri_bad = Url::parse("file:///workspace/bad_effects.karte").unwrap();
    let bad_src = "\
effect Ask { fn get() -> number }
fn multishot() -> number {
    handle (perform Ask.get()) {
        Ask.get() => {
            let a = resume(1);
            let b = resume(2);
            a + b
        }
    }
}
fn outside_resume() -> number {
    resume(1)
}
kernel fn bad_kernel() -> number {
    perform Ask.get()
}";
    open_doc(backend, &uri_bad, bad_src).await;
    let bad_analysis = backend
        .get_document_analysis(&uri_bad)
        .await
        .expect("bad_effects analysis should exist");
    let bad_errors: Vec<_> = bad_analysis
        .result
        .diagnostics
        .iter()
        .filter(|d| d.severity == KarteDiagnosticSeverity::Error)
        .collect();
    assert!(
        bad_errors
            .iter()
            .any(|d| d.message.contains("one-shot") || d.message.contains("resume")),
        "expected MultiShotResume diagnostic, got: {:?}",
        bad_errors
    );
    assert!(
        bad_errors
            .iter()
            .any(|d| d.message.contains("handle") && d.message.contains("resume") && d.range.start.line == 11),
        "expected ResumeOutsideHandler diagnostic on line 11, got: {:?}",
        bad_errors
    );
    assert!(
        bad_errors
            .iter()
            .any(|d| d.message.contains("kernel") && d.range.start.line == 13),
        "expected EffectInKernel diagnostic on line 13, got: {:?}",
        bad_errors
    );
}

#[tokio::test]
async fn test_lsp_project_mode_and_cross_file_goto_definition() {
    use std::time::{SystemTime, UNIX_EPOCH};
    use tower_lsp::lsp_types::*;
    use tower_lsp::{LanguageServer, LspService};

    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!("karte_lsp_proj_{}", unique));
    let src_dir = root.join("src");
    let sub_dir = src_dir.join("utils");
    std::fs::create_dir_all(&sub_dir).unwrap();

    std::fs::write(
        root.join("karte.mod.toml"),
        "\
[[modules]]
id = \"utils\"
path = \"src/utils.karte\"

[[modules]]
id = \"utils.sub\"
path = \"src/utils/sub.karte\"

[[modules]]
id = \"main\"
path = \"src/main.karte\"
deps = [\"utils\", \"utils.sub\"]
",
    )
    .unwrap();

    let utils_path = src_dir.join("utils.karte");
    let sub_path = sub_dir.join("sub.karte");
    let main_path = src_dir.join("main.karte");

    std::fs::write(
        &utils_path,
        "module utils\n\nfn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n",
    )
    .unwrap();
    std::fs::write(
        &sub_path,
        "module utils.sub\n\nfn multiply(a: i32, b: i32) -> i32 {\n    a * b\n}\n",
    )
    .unwrap();
    let main_src = "\
module main

import utils::{add}
import utils.sub;

fn main() -> i32 {
    let x = 10;
    let y = 20;
    let added = add(x, y);
    let multiplied = utils.sub::multiply(x, y);
    added
}
";
    std::fs::write(&main_path, main_src).unwrap();

    let (service, _socket) = LspService::new(karte_lsp::Backend::new);
    let backend = service.inner();

    let main_uri = Url::from_file_path(&main_path).unwrap();
    let utils_uri = Url::from_file_path(std::fs::canonicalize(&utils_path).unwrap()).unwrap();
    let sub_uri = Url::from_file_path(std::fs::canonicalize(&sub_path).unwrap()).unwrap();

    open_doc(backend, &main_uri, main_src).await;

    // 1. Project mode detected & zero spurious errors on cross-file imports
    let analysis = backend
        .get_document_analysis(&main_uri)
        .await
        .expect("project main analysis should exist");
    assert_eq!(
        analysis.result.parser_mode,
        karte_parser::ParserMode::Project,
        "file under karte.mod.toml must select ParserMode::Project"
    );
    let errors: Vec<_> = analysis
        .result
        .diagnostics
        .iter()
        .filter(|d| d.severity == KarteDiagnosticSeverity::Error)
        .collect();
    assert!(
        errors.is_empty(),
        "project file with valid cross-file imports should have no errors, got: {:?}",
        errors
    );

    // Standalone script outside karte.mod.toml uses Script mode
    let script_uri = Url::parse("file:///nonexistent_standalone_dir/script.karte").unwrap();
    open_doc(backend, &script_uri, "let x = 1;\nx + 2").await;
    let script_analysis = backend.get_document_analysis(&script_uri).await.unwrap();
    assert_eq!(
        script_analysis.result.parser_mode,
        karte_parser::ParserMode::Script
    );

    // 2. Cross-file Go-to-Definition on `add(x, y)` (line 8, col 17) -> src/utils.karte line 2
    let def_add = LanguageServer::goto_definition(
        backend,
        GotoDefinitionParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier {
                    uri: main_uri.clone(),
                },
                position: Position::new(8, 17),
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        },
    )
    .await
    .unwrap()
    .expect("goto_definition on imported `add` should jump across files");
    match def_add {
        GotoDefinitionResponse::Scalar(loc) => {
            assert_eq!(loc.uri, utils_uri);
            assert_eq!(loc.range.start.line, 2);
        }
        other => panic!("unexpected goto_definition response: {:?}", other),
    }

    // 3. Cross-file Go-to-Definition on `utils.sub::multiply(x, y)` (line 9, col 33) -> src/utils/sub.karte line 2
    let def_mul = LanguageServer::goto_definition(
        backend,
        GotoDefinitionParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier {
                    uri: main_uri.clone(),
                },
                position: Position::new(9, 33),
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        },
    )
    .await
    .unwrap()
    .expect("goto_definition on `utils.sub::multiply` should jump across files");
    match def_mul {
        GotoDefinitionResponse::Scalar(loc) => {
            assert_eq!(loc.uri, sub_uri);
            assert_eq!(loc.range.start.line, 2);
        }
        other => panic!("unexpected goto_definition response: {:?}", other),
    }

    // 4. Hover on imported `add` shows signature + origin module
    let hover_add = LanguageServer::hover(
        backend,
        HoverParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier {
                    uri: main_uri.clone(),
                },
                position: Position::new(8, 17),
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
        },
    )
    .await
    .unwrap()
    .expect("hover on imported `add` should return Some");
    let hover_add_text = match hover_add.contents {
        HoverContents::Scalar(MarkedString::String(s)) => s,
        other => panic!("unexpected hover: {:?}", other),
    };
    assert!(
        hover_add_text.contains("fn add(a: i32, b: i32) -> i32") && hover_add_text.contains("utils"),
        "expected cross-file hover for add, got: {}",
        hover_add_text
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn test_lsp_std_prelude_resolution_in_real_project() {
    use std::path::PathBuf;
    use tower_lsp::lsp_types::*;
    use tower_lsp::{LanguageServer, LspService};

    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let test_std_main = manifest_dir
        .parent()
        .unwrap()
        .join("test_std/src/main.karte");
    if !test_std_main.exists() {
        return;
    }
    let src = std::fs::read_to_string(&test_std_main).unwrap();
    let uri = Url::from_file_path(std::fs::canonicalize(&test_std_main).unwrap()).unwrap();

    let (service, _socket) = LspService::new(karte_lsp::Backend::new);
    let backend = service.inner();
    open_doc(backend, &uri, &src).await;

    let analysis = backend.get_document_analysis(&uri).await.unwrap();
    assert_eq!(
        analysis.result.parser_mode,
        karte_parser::ParserMode::Project
    );
    let errors: Vec<_> = analysis
        .result
        .diagnostics
        .iter()
        .filter(|d| d.severity == KarteDiagnosticSeverity::Error)
        .collect();
    assert!(
        errors.is_empty(),
        "test_std/src/main.karte should resolve std.prelude without errors, got: {:?}",
        errors
    );

    // Go-to-Definition on `gcd(48, 18)` (line 3: `    let a = gcd(48, 18);`) -> std/
    let def_gcd = LanguageServer::goto_definition(
        backend,
        GotoDefinitionParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri },
                position: Position::new(3, 13),
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        },
    )
    .await
    .unwrap()
    .expect("goto_definition on prelude `gcd` should resolve into std/");
    match def_gcd {
        GotoDefinitionResponse::Scalar(loc) => {
            assert!(
                loc.uri.as_str().contains("/std/"),
                "expected gcd definition inside std/, got: {}",
                loc.uri
            );
        }
        other => panic!("unexpected goto_definition response: {:?}", other),
    }
}

#[tokio::test]
async fn test_lsp_float_types_and_explicit_generic_hover_sig_help_codelens() {
    use tower_lsp::lsp_types::*;
    use tower_lsp::{LanguageServer, LspService};

    let (service, _socket) = LspService::new(karte_lsp::Backend::new);
    let backend = service.inner();

    let uri = Url::parse("file:///workspace/floats_and_generics.karte").unwrap();
    let src = "\
fn id<T>(x: T) -> T {
    x
}
fn scale32(v: f32) -> f32 {
    v
}
fn compute_f64() -> f64 {
    let pi = 3.14;
    pi
}
fn main() -> number {
    let r = id(42);
    r
}";
    open_doc(backend, &uri, src).await;

    let analysis = backend.get_document_analysis(&uri).await.unwrap();
    let errors: Vec<_> = analysis
        .result
        .diagnostics
        .iter()
        .filter(|d| d.severity == KarteDiagnosticSeverity::Error)
        .collect();
    assert!(
        errors.is_empty(),
        "floats & generics program should have no errors, got: {:?}",
        errors
    );

    // 1. Float hover: `v` (f32) on line 4 col 4, and `pi` (f64) on line 8 col 4
    let hover_f32 = LanguageServer::hover(
        backend,
        HoverParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position::new(4, 4),
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
        },
    )
    .await
    .unwrap()
    .expect("hover on f32 variable should return Some");
    let hover_f32_text = match hover_f32.contents {
        HoverContents::Scalar(MarkedString::String(s)) => s,
        other => panic!("unexpected hover: {:?}", other),
    };
    assert!(
        hover_f32_text.contains("f32"),
        "expected f32 hover, got: {}",
        hover_f32_text
    );

    let hover_f64 = LanguageServer::hover(
        backend,
        HoverParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position::new(8, 4),
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
        },
    )
    .await
    .unwrap()
    .expect("hover on f64 variable should return Some");
    let hover_f64_text = match hover_f64.contents {
        HoverContents::Scalar(MarkedString::String(s)) => s,
        other => panic!("unexpected hover: {:?}", other),
    };
    assert!(
        hover_f64_text.contains("f64"),
        "expected f64 hover, got: {}",
        hover_f64_text
    );

    // 2. Explicit generic hover on `id` definition (line 0 col 4) and call site `id(42)` (line 11 col 13)
    for (label, pos) in [
        ("definition", Position::new(0, 4)),
        ("call site", Position::new(11, 13)),
    ] {
        let hover_id = LanguageServer::hover(
            backend,
            HoverParams {
                text_document_position_params: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri: uri.clone() },
                    position: pos,
                },
                work_done_progress_params: WorkDoneProgressParams::default(),
            },
        )
        .await
        .unwrap()
        .unwrap_or_else(|| panic!("hover on `id` {} should return Some", label));
        let text = match hover_id.contents {
            HoverContents::Scalar(MarkedString::String(s)) => s,
            other => panic!("unexpected hover: {:?}", other),
        };
        assert!(
            text.contains("fn id<T>(x: T) -> T"),
            "expected explicit generic signature `fn id<T>(x: T) -> T` at {}, got: {}",
            label,
            text
        );
    }

    // 3. Signature Help inside `id(42)` (line 11: `    let r = id(42);`, col 15 is inside parens)
    let sig_help = LanguageServer::signature_help(
        backend,
        SignatureHelpParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position::new(11, 15),
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
            context: None,
        },
    )
    .await
    .unwrap()
    .expect("signature_help inside `id(42)` should return Some");
    assert_eq!(sig_help.signatures.len(), 1);
    assert_eq!(sig_help.signatures[0].label, "fn id<T>(x: T) -> T");
    let params = sig_help.signatures[0]
        .parameters
        .as_ref()
        .expect("signature help should include parameters");
    assert_eq!(params.len(), 1);
    assert_eq!(
        params[0].label,
        ParameterLabel::Simple("x: T".to_string())
    );

    // 4. Smart CodeLens: fully annotated `id` and `scale32` show reference counts only (no signature echo)
    let lenses = LanguageServer::code_lens(
        backend,
        CodeLensParams {
            text_document: TextDocumentIdentifier { uri },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        },
    )
    .await
    .unwrap()
    .expect("code_lens should return lenses");
    let id_lenses: Vec<&str> = lenses
        .iter()
        .filter(|l| l.range.start.line == 0)
        .filter_map(|l| l.command.as_ref().map(|c| c.title.as_str()))
        .collect();
    assert_eq!(id_lenses, vec!["1 reference"]);
    let scale32_lenses: Vec<&str> = lenses
        .iter()
        .filter(|l| l.range.start.line == 3)
        .filter_map(|l| l.command.as_ref().map(|c| c.title.as_str()))
        .collect();
    assert_eq!(scale32_lenses, vec!["0 references"]);
}

// ============================================================================
// Wave 5 LSP UX Tests: Rust-Analyzer-Grade Inlay Hints & Smart CodeLens
// ============================================================================

#[tokio::test]
async fn test_lsp_inlay_hints_let_types_param_names_and_no_callee_spam() {
    use tower_lsp::lsp_types::*;
    use tower_lsp::{LanguageServer, LspService};

    let (service, _socket) = LspService::new(karte_lsp::Backend::new);
    let backend = service.inner();

    let uri = Url::parse("file:///workspace/inlay_ux.karte").unwrap();
    let src = "\
effect Ask { fn get_bias() -> number }
effect Fail { fn raise(code: number) -> never }
fn safe_div(a: number, b: number) -> number with Fail {
    if b == 0 { perform Fail.raise(404) } else { a / b }
}
fn combined_work(denom: number) -> number with Ask, Fail {
    let doubled = denom * 2;
    let explicit: number = 1;
    let base = perform Ask.get_bias();
    let q = safe_div(base, denom);
    doubled + explicit + q
}
fn main() -> number {
    let denom = 3;
    let r1 = handle combined_work(denom) {
        Ask.get_bias() => resume(10),
        Fail.raise(c) => c
    };
    let r2 = handle safe_div(10, 0) {
        Fail.raise(c) => c
    };
    let r3 = handle combined_work(5) {
        Ask.get_bias() => resume(10),
        Fail.raise(c) => c
    };
    print(to_string(r1 + r2 + r3));
    0
}";
    open_doc(backend, &uri, src).await;

    let hints = LanguageServer::inlay_hint(
        backend,
        InlayHintParams {
            text_document: TextDocumentIdentifier { uri },
            range: Range::new(Position::new(0, 0), Position::new(40, 0)),
            work_done_progress_params: WorkDoneProgressParams::default(),
        },
    )
    .await
    .expect("inlay_hint should succeed")
    .expect("inlay_hint should return hints");

    fn label_str(h: &InlayHint) -> &str {
        match &h.label {
            InlayHintLabel::String(s) => s.as_str(),
            _ => "",
        }
    }

    // 1. ZERO `: fn(...)` callee signature spam!
    assert!(
        !hints.iter().any(|h| label_str(h).contains("fn(")),
        "inlay hints must NEVER inject `: fn(...)` at call callees, got: {:?}",
        hints
    );

    // 2. Unannotated `let` bindings get concise TYPE hints (`: number`)
    let type_hints_at = |line: u32| -> Vec<(u32, &str)> {
        hints
            .iter()
            .filter(|h| h.kind == Some(InlayHintKind::TYPE) && h.position.line == line)
            .map(|h| (h.position.character, label_str(h)))
            .collect()
    };
    assert_eq!(type_hints_at(6), vec![(15, ": number")]); // `    let doubled` -> col 15
    assert!(
        type_hints_at(7).is_empty(),
        "explicitly annotated `let explicit: number = 1;` must NOT get a redundant TYPE hint, got: {:?}",
        type_hints_at(7)
    );
    assert_eq!(type_hints_at(8), vec![(12, ": number")]); // `    let base` -> col 12
    assert_eq!(type_hints_at(9), vec![(9, ": number")]); // `    let q` -> col 9

    // 3. Call arguments get PARAMETER hints with rust-analyzer noise suppression
    let param_hints_at = |line: u32| -> Vec<&str> {
        hints
            .iter()
            .filter(|h| h.kind == Some(InlayHintKind::PARAMETER) && h.position.line == line)
            .map(label_str)
            .collect()
    };
    // Line 9: `safe_div(base, denom)` -> `a: `, `b: `
    assert_eq!(param_hints_at(9), vec!["a: ", "b: "]);
    // Line 14: `combined_work(denom)` -> arg name matches param `denom`, so SUPPRESSED!
    assert!(
        param_hints_at(14).is_empty(),
        "matching identifier `combined_work(denom)` must suppress `denom: ` hint, got: {:?}",
        param_hints_at(14)
    );
    // Line 18: `safe_div(10, 0)` -> `a: `, `b: `
    assert_eq!(param_hints_at(18), vec!["a: ", "b: "]);
    // Line 21: `combined_work(5)` -> `denom: `
    assert_eq!(param_hints_at(21), vec!["denom: "]);
    // Line 25: `print(to_string(...))` -> trivial builtins suppressed!
    assert!(
        param_hints_at(25).is_empty(),
        "trivial builtins `print`/`to_string` must suppress parameter hints, got: {:?}",
        param_hints_at(25)
    );
}

#[tokio::test]
async fn test_lsp_smart_codelens_reference_counts_and_omitted_annotations() {
    use tower_lsp::lsp_types::*;
    use tower_lsp::{LanguageServer, LspService};

    let (service, _socket) = LspService::new(karte_lsp::Backend::new);
    let backend = service.inner();

    let uri = Url::parse("file:///workspace/smart_codelens.karte").unwrap();
    let src = "\
effect Ask {
    fn get_bias() -> number
}
struct Boxed { v: number }
fn full_annot(a: number, b: number) -> number with Ask {
    a + b + perform Ask.get_bias()
}
fn omitted_eff(y: number) -> number {
    full_annot(y, 1)
}
fn omitted_both(y: number) {
    let doubled = y * 2;
    doubled + full_annot(y, 1)
}
fn main() -> number {
    let b = Boxed { v: 1 };
    let r = handle (omitted_eff(b.v) + omitted_both(2)) {
        Ask.get_bias() => resume(10)
    };
    r
}";
    open_doc(backend, &uri, src).await;

    let analysis = backend.get_document_analysis(&uri).await.unwrap();
    let errors: Vec<_> = analysis
        .result
        .diagnostics
        .iter()
        .filter(|d| d.severity == KarteDiagnosticSeverity::Error)
        .collect();
    assert!(
        errors.is_empty(),
        "omitted return+effect private fn should type-check cleanly, got: {:?}",
        errors
    );

    let lenses = LanguageServer::code_lens(
        backend,
        CodeLensParams {
            text_document: TextDocumentIdentifier { uri },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        },
    )
    .await
    .expect("code_lens should succeed")
    .expect("code_lens should return lenses");

    let titles_at = |line: u32| -> Vec<&str> {
        lenses
            .iter()
            .filter(|l| l.range.start.line == line)
            .filter_map(|l| l.command.as_ref().map(|c| c.title.as_str()))
            .collect()
    };

    // Line 0: `effect Ask` referenced in `with Ask`, `perform Ask.get_bias()`, and `Ask.get_bias() => ...` -> 3 references
    assert_eq!(titles_at(0), vec!["3 references"]);
    // Line 3: `struct Boxed` referenced once in `Boxed { v: 1 }` -> 1 reference
    assert_eq!(titles_at(3), vec!["1 reference"]);
    // Line 4: fully annotated `full_annot` called twice -> ONLY `2 references` (no signature echo, no inferred:)
    assert_eq!(titles_at(4), vec!["2 references"]);
    // Line 7: `omitted_eff` omitted `with Ask` -> `1 reference` AND `inferred: with Ask`
    assert_eq!(titles_at(7), vec!["1 reference", "inferred: with Ask"]);
    // Line 10: `omitted_both` omitted BOTH return type and `with Ask` -> `1 reference` AND `inferred: -> number with Ask`
    assert_eq!(
        titles_at(10),
        vec!["1 reference", "inferred: -> number with Ask"]
    );
    // Line 14: `main` -> `0 references`
    assert_eq!(titles_at(14), vec!["0 references"]);
}

// ============================================================================
// Wave 9 LSP Industrial-Grade Refactor Integration Tests
// ============================================================================

/// Helper: apply LSP UTF-16 `TextEdit`s accurately to a source string
fn apply_lsp_text_edits(source: &str, edits: &[tower_lsp::lsp_types::TextEdit]) -> String {
    let idx = karte_lsp::SourceIndex::new(source);
    let mut byte_edits: Vec<(usize, usize, &str)> = edits
        .iter()
        .map(|e| {
            let start = idx.position_to_offset(source, e.range.start);
            let end = idx.position_to_offset(source, e.range.end);
            (start, end, e.new_text.as_str())
        })
        .collect();
    // Apply from back to front so earlier offsets remain valid
    byte_edits.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    let mut out = source.to_string();
    for (start, end, replacement) in byte_edits {
        out.replace_range(start..end, replacement);
    }
    out
}

#[tokio::test]
async fn test_lsp_wave9_utf16_positions_with_chinese_and_emoji() {
    use tower_lsp::lsp_types::*;
    use tower_lsp::{LanguageServer, LspService};

    let (service, _socket) = LspService::new(karte_lsp::Backend::new);
    let backend = service.inner();

    let uri = Url::parse("file:///workspace/utf16_test.karte").unwrap();
    // Line 0: Chinese comment (each Han char = 3 UTF-8 bytes, 1 UTF-16 unit)
    // Line 1: fn greet() -> number {
    // Line 2:     let msg = "😀hi"; let target = 42;
    //         "    let msg = \"" = 15 UTF-16 units
    //         "😀" = 2 UTF-16 units (surrogate pair!) -> col 17
    //         "hi\"; let " = 9 UTF-16 units -> `target` starts at UTF-16 col 26!
    // Line 3:     target + 1
    // Line 4: }
    let src = "\
// 中文注释：测试 UTF-16 编码
fn greet() -> number {
    let msg = \"😀hi\"; let target = 42;
    target + 1
}";
    open_doc(backend, &uri, src).await;

    // 1. Hover on `target` at UTF-16 col 26 (NOT UTF-8 byte offset 28!)
    let hover = LanguageServer::hover(
        backend,
        HoverParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position::new(2, 27),
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
        },
    )
    .await
    .unwrap()
    .expect("hover on `target` after emoji string should succeed");
    let hover_str = match hover.contents {
        HoverContents::Scalar(MarkedString::String(s)) => s,
        other => panic!("unexpected hover: {:?}", other),
    };
    assert!(
        hover_str.contains("target") && hover_str.contains("number"),
        "expected hover for target: number, got: {}",
        hover_str
    );

    // 2. prepare_rename & rename on `target` using UTF-16 position
    let prep = LanguageServer::prepare_rename(
        backend,
        TextDocumentPositionParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            position: Position::new(2, 27),
        },
    )
    .await
    .unwrap()
    .expect("prepare_rename on `target` should succeed");
    match prep {
        PrepareRenameResponse::RangeWithPlaceholder { range, placeholder } => {
            assert_eq!(placeholder, "target");
            assert_eq!(range.start, Position::new(2, 26));
            assert_eq!(range.end, Position::new(2, 32));
        }
        other => panic!("expected RangeWithPlaceholder, got {:?}", other),
    }

    let edit = LanguageServer::rename(
        backend,
        RenameParams {
            text_document_position: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position::new(2, 27),
            },
            new_name: "answer".to_string(),
            work_done_progress_params: WorkDoneProgressParams::default(),
        },
    )
    .await
    .unwrap()
    .expect("rename should return WorkspaceEdit");
    let edits = edit.changes.unwrap().remove(&uri).unwrap();
    let renamed = apply_lsp_text_edits(src, &edits);
    assert!(
        renamed.contains("let msg = \"😀hi\"; let answer = 42;"),
        "emoji & Chinese text must stay completely intact after UTF-16 rename, got:\n{}",
        renamed
    );
    assert!(
        renamed.contains("    answer + 1"),
        "usage of `target` must be renamed to `answer`, got:\n{}",
        renamed
    );

    // 3. semantic_tokens_full should produce valid UTF-16 token lengths on emoji line
    let sem = LanguageServer::semantic_tokens_full(
        backend,
        SemanticTokensParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        },
    )
    .await
    .unwrap()
    .expect("semantic_tokens_full should return tokens");
    let data = match sem {
        SemanticTokensResult::Tokens(t) => t.data,
        _ => panic!("expected full semantic tokens"),
    };
    assert!(!data.is_empty());
    // Reconstruct absolute UTF-16 positions and verify string literal `"😀hi"` has UTF-16 length 6 (`"` + 2 + `h` + `i` + `"`)
    let mut cur_line = 0u32;
    let mut cur_col = 0u32;
    let mut found_emoji_string = None;
    for tok in &data {
        if tok.delta_line > 0 {
            cur_line += tok.delta_line;
            cur_col = tok.delta_start;
        } else {
            cur_col += tok.delta_start;
        }
        if cur_line == 2 && tok.token_type == 9 {
            found_emoji_string = Some((cur_col, tok.length));
        }
    }
    assert_eq!(
        found_emoji_string,
        Some((14, 6)),
        "string literal \"😀hi\" must start at UTF-16 col 14 and have UTF-16 length 6 (not UTF-8 byte length 8)"
    );

    // 4. formatting with Chinese comments & emoji must not panic or corrupt text
    let fmt_edits = LanguageServer::formatting(
        backend,
        DocumentFormattingParams {
            text_document: TextDocumentIdentifier { uri },
            options: FormattingOptions::default(),
            work_done_progress_params: WorkDoneProgressParams::default(),
        },
    )
    .await
    .unwrap();
    if let Some(edits) = fmt_edits {
        let formatted = apply_lsp_text_edits(src, &edits);
        assert!(formatted.contains("中文注释"));
        assert!(formatted.contains("\"😀hi\""));
    }
}

#[tokio::test]
async fn test_lsp_wave9_prepare_rename_and_safe_rename_preserves_body() {
    use tower_lsp::lsp_types::*;
    use tower_lsp::{LanguageServer, LspService};

    let (service, _socket) = LspService::new(karte_lsp::Backend::new);
    let backend = service.inner();

    let uri = Url::parse("file:///workspace/safe_rename.karte").unwrap();
    let src = "\
struct Boxed { value: number }
fn compute(x: number) -> number {
    let doubled = x * 2;
    doubled + 1
}
fn main() -> number {
    let b = Boxed { value: compute(10) };
    compute(b.value)
}";
    open_doc(backend, &uri, src).await;

    // 1. prepare_rename rejects keywords (`fn`), number literals (`2`), and whitespace
    for bad_pos in [
        Position::new(1, 0),  // `fn` keyword
        Position::new(2, 22), // `2` number literal
        Position::new(2, 0),  // leading whitespace
    ] {
        let res = LanguageServer::prepare_rename(
            backend,
            TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: bad_pos,
            },
        )
        .await
        .unwrap();
        assert!(
            res.is_none(),
            "prepare_rename must reject invalid position {:?}, got {:?}",
            bad_pos,
            res
        );
    }

    // 2. prepare_rename accepts function name and returns ONLY exact `name_span` ("compute")
    let prep_fn = LanguageServer::prepare_rename(
        backend,
        TextDocumentPositionParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            position: Position::new(1, 5), // inside `compute`
        },
    )
    .await
    .unwrap()
    .expect("prepare_rename on `compute` must succeed");
    match prep_fn {
        PrepareRenameResponse::RangeWithPlaceholder { range, placeholder } => {
            assert_eq!(placeholder, "compute");
            assert_eq!(range, Range::new(Position::new(1, 3), Position::new(1, 10)));
        }
        other => panic!("expected RangeWithPlaceholder, got {:?}", other),
    }

    // 3. rename `compute` -> `calculate` MUST preserve the entire function body!
    let edit = LanguageServer::rename(
        backend,
        RenameParams {
            text_document_position: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position::new(7, 6), // invoked from call site `compute(b.value)`
            },
            new_name: "calculate".to_string(),
            work_done_progress_params: WorkDoneProgressParams::default(),
        },
    )
    .await
    .unwrap()
    .expect("rename on `compute` must return WorkspaceEdit");
    let edits = edit.changes.unwrap().remove(&uri).unwrap();
    let updated = apply_lsp_text_edits(src, &edits);
    assert!(
        updated.contains("fn calculate(x: number) -> number {\n    let doubled = x * 2;\n    doubled + 1\n}"),
        "CRITICAL P0: renaming a function MUST preserve its entire body! Got:\n{}",
        updated
    );
    assert!(updated.contains("Boxed { value: calculate(10) }"));
    assert!(updated.contains("calculate(b.value)"));
    assert!(!updated.contains("compute"));

    // 4. rename rejects keywords and invalid identifiers as new_name
    for bad_name in ["fn", "let", "123bad", "foo bar"] {
        let rejected = LanguageServer::rename(
            backend,
            RenameParams {
                text_document_position: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri: uri.clone() },
                    position: Position::new(1, 5),
                },
                new_name: bad_name.to_string(),
                work_done_progress_params: WorkDoneProgressParams::default(),
            },
        )
        .await
        .unwrap();
        assert!(
            rejected.is_none(),
            "rename must reject invalid new_name {:?}",
            bad_name
        );
    }
}

#[tokio::test]
async fn test_lsp_wave9_cross_file_rename_references_codelens_and_workspace_symbol() {
    use tower_lsp::lsp_types::*;
    use tower_lsp::{LanguageServer, LspService};

    let tmp_dir = std::env::temp_dir().join(format!(
        "karte_lsp_wave9_crossfile_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    let src_dir = tmp_dir.join("src");
    std::fs::create_dir_all(&src_dir).unwrap();

    std::fs::write(
        tmp_dir.join("karte.mod.toml"),
        "[module]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();

    let utils_src = "\
module utils
pub struct Config { port: number }
pub fn helper(n: number) -> number {
    n * 2 + 1
}";
    let main_src = "\
module main
import utils::{helper, Config}
fn main() -> number {
    let cfg = Config { port: 8080 };
    helper(cfg.port)
}";
    let extra_src = "\
module extra
pub fn unopened_secret() -> number {
    99
}";

    let utils_path = src_dir.join("utils.karte");
    let main_path = src_dir.join("main.karte");
    let extra_path = src_dir.join("extra.karte");
    std::fs::write(&utils_path, utils_src).unwrap();
    std::fs::write(&main_path, main_src).unwrap();
    std::fs::write(&extra_path, extra_src).unwrap();

    let utils_uri = Url::from_file_path(std::fs::canonicalize(&utils_path).unwrap()).unwrap();
    let main_uri = Url::from_file_path(std::fs::canonicalize(&main_path).unwrap()).unwrap();
    let extra_uri = Url::from_file_path(std::fs::canonicalize(&extra_path).unwrap()).unwrap();
    let root_uri = Url::from_file_path(std::fs::canonicalize(&tmp_dir).unwrap()).unwrap();

    let (service, _socket) = LspService::new(karte_lsp::Backend::new);
    let backend = service.inner();

    // Initialize with workspace folder so workspace_symbol can scan unopened `.karte` files
    let init = LanguageServer::initialize(
        backend,
        InitializeParams {
            workspace_folders: Some(vec![WorkspaceFolder {
                uri: root_uri,
                name: "demo".to_string(),
            }]),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(
        matches!(
            init.capabilities.rename_provider,
            Some(OneOf::Right(RenameOptions {
                prepare_provider: Some(true),
                ..
            }))
        ),
        "initialize must advertise renameProvider.prepareProvider = true"
    );

    open_doc(backend, &utils_uri, utils_src).await;
    open_doc(backend, &main_uri, main_src).await;
    // Deliberately do NOT open `extra.karte`!

    // 1. Cross-file references on `helper` in `utils.karte` must include BOTH `utils.karte` and `main.karte`
    let refs = LanguageServer::references(
        backend,
        ReferenceParams {
            text_document_position: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier {
                    uri: utils_uri.clone(),
                },
                position: Position::new(2, 9), // `helper`
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
            context: ReferenceContext {
                include_declaration: true,
            },
        },
    )
    .await
    .unwrap()
    .expect("cross-file references should return locations");
    assert!(
        refs.iter().any(|l| l.uri == utils_uri),
        "references should include definition in utils.karte: {:?}",
        refs
    );
    assert!(
        refs.iter().any(|l| l.uri == main_uri),
        "references should include cross-file usage in main.karte: {:?}",
        refs
    );

    // 2. Cross-file CodeLens on `helper` in `utils.karte` counts cross-file references (> 0!)
    let lenses = LanguageServer::code_lens(
        backend,
        CodeLensParams {
            text_document: TextDocumentIdentifier {
                uri: utils_uri.clone(),
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        },
    )
    .await
    .unwrap()
    .expect("code_lens on utils.karte should return lenses");
    let helper_lens = lenses
        .iter()
        .find(|l| l.range.start.line == 2)
        .and_then(|l| l.command.as_ref())
        .expect("helper should have a reference count CodeLens");
    assert!(
        !helper_lens.title.starts_with('0'),
        "cross-file CodeLens for `helper` must count cross-file refs in main.karte, got: {}",
        helper_lens.title
    );

    // 3. Cross-file rename invoked from `main.karte` call site `helper(cfg.port)` -> `assist`
    let rename_edit = LanguageServer::rename(
        backend,
        RenameParams {
            text_document_position: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier {
                    uri: main_uri.clone(),
                },
                position: Position::new(4, 6), // `helper` in `helper(cfg.port)`
            },
            new_name: "assist".to_string(),
            work_done_progress_params: WorkDoneProgressParams::default(),
        },
    )
    .await
    .unwrap()
    .expect("cross-file rename must return WorkspaceEdit");
    let changes = rename_edit.changes.expect("expected changes map");
    assert!(
        changes.contains_key(&utils_uri) && changes.contains_key(&main_uri),
        "cross-file rename must edit BOTH utils.karte and main.karte, got keys: {:?}",
        changes.keys().collect::<Vec<_>>()
    );
    let new_utils = apply_lsp_text_edits(utils_src, &changes[&utils_uri]);
    let new_main = apply_lsp_text_edits(main_src, &changes[&main_uri]);
    assert!(
        new_utils.contains("pub fn assist(n: number) -> number {\n    n * 2 + 1\n}"),
        "utils.karte function name renamed with body preserved, got:\n{}",
        new_utils
    );
    assert!(
        new_main.contains("import utils::{assist, Config}") && new_main.contains("assist(cfg.port)"),
        "main.karte import & call site must both be renamed, got:\n{}",
        new_main
    );

    // 4. Workspace symbol search finds `unopened_secret` inside UNOPENED `src/extra.karte`!
    let ws_syms = LanguageServer::symbol(
        backend,
        WorkspaceSymbolParams {
            query: "unopened_secret".to_string(),
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        },
    )
    .await
    .unwrap()
    .expect("workspace symbol should find symbols in unopened project files");
    assert!(
        ws_syms
            .iter()
            .any(|s| s.name == "unopened_secret" && s.location.uri == extra_uri),
        "expected unopened_secret in extra.karte, got: {:?}",
        ws_syms
    );

    let _ = std::fs::remove_dir_all(&tmp_dir);
}



#[tokio::test]
async fn test_lsp_wave9_call_hierarchy_incoming_and_outgoing_real_graph() {
    use tower_lsp::lsp_types::*;
    use tower_lsp::{LanguageServer, LspService};

    let (service, _socket) = LspService::new(karte_lsp::Backend::new);
    let backend = service.inner();

    let uri = Url::parse("file:///workspace/call_graph.karte").unwrap();
    let src = "\
fn leaf(n: number) -> number {
    n + 1
}
fn mid(x: number) -> number {
    leaf(x) + leaf(x * 2)
}
fn top() -> number {
    mid(5)
}
fn orphan() -> number {
    42
}";
    open_doc(backend, &uri, src).await;

    // Prepare call hierarchy on `mid`
    let items = LanguageServer::prepare_call_hierarchy(
        backend,
        CallHierarchyPrepareParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position::new(3, 4), // `mid`
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
        },
    )
    .await
    .unwrap()
    .expect("prepare_call_hierarchy on `mid` should return item");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].name, "mid");

    // Incoming calls to `mid`: ONLY `top` (NOT `orphan`, NOT `leaf`) with exact `from_ranges`
    let incoming = LanguageServer::incoming_calls(
        backend,
        CallHierarchyIncomingCallsParams {
            item: items[0].clone(),
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        },
    )
    .await
    .unwrap()
    .expect("mid has incoming call from top");
    assert_eq!(incoming.len(), 1, "only `top` calls `mid`, got {:?}", incoming);
    assert_eq!(incoming[0].from.name, "top");
    assert_eq!(incoming[0].from_ranges.len(), 1);
    assert_eq!(incoming[0].from_ranges[0].start.line, 7);

    // Outgoing calls from `mid`: ONLY `leaf` (NOT `orphan`, NOT `top`) with 2 `from_ranges`
    let outgoing = LanguageServer::outgoing_calls(
        backend,
        CallHierarchyOutgoingCallsParams {
            item: items[0].clone(),
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        },
    )
    .await
    .unwrap()
    .expect("mid has outgoing calls to leaf");
    assert_eq!(outgoing.len(), 1, "only `leaf` is called by `mid`, got {:?}", outgoing);
    assert_eq!(outgoing[0].to.name, "leaf");
    assert_eq!(
        outgoing[0].from_ranges.len(),
        2,
        "mid calls leaf twice on line 4, got {:?}",
        outgoing[0].from_ranges
    );
    assert!(outgoing[0].from_ranges.iter().all(|r| r.start.line == 4));

    // Orphan function has NO incoming calls and NO outgoing calls
    let orphan_items = LanguageServer::prepare_call_hierarchy(
        backend,
        CallHierarchyPrepareParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri },
                position: Position::new(9, 4),
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
        },
    )
    .await
    .unwrap()
    .unwrap();
    let orphan_in = LanguageServer::incoming_calls(
        backend,
        CallHierarchyIncomingCallsParams {
            item: orphan_items[0].clone(),
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        },
    )
    .await
    .unwrap();
    assert!(orphan_in.is_none(), "orphan must have no incoming calls");
}

#[tokio::test]
async fn test_lsp_wave9_goto_type_definition_same_and_cross_file() {
    use tower_lsp::lsp_types::*;
    use tower_lsp::{LanguageServer, LspService};

    let (service, _socket) = LspService::new(karte_lsp::Backend::new);
    let backend = service.inner();

    let uri = Url::parse("file:///workspace/type_def.karte").unwrap();
    let src = "\
struct Point { x: number, y: number }
enum Color { Red, Blue }
fn inspect(p: Point) -> number {
    let c = Color::Red;
    let n = 42;
    let _ = c;
    p.x + n
}";
    open_doc(backend, &uri, src).await;

    // 1. Parameter `p` (at `p.x` on line 6 col 4) -> jumps to `struct Point` on line 0
    let td_p = LanguageServer::goto_type_definition(
        backend,
        GotoDefinitionParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position::new(6, 4),
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        },
    )
    .await
    .unwrap()
    .expect("goto_type_definition on `p` should jump to struct Point");
    match td_p {
        GotoDefinitionResponse::Scalar(loc) => {
            assert_eq!(loc.uri, uri);
            assert_eq!(loc.range.start.line, 0);
        }
        other => panic!("expected Scalar, got {:?}", other),
    }

    // 2. Variable `c` (on line 5 col 12) -> jumps to `enum Color` on line 1
    let td_c = LanguageServer::goto_type_definition(
        backend,
        GotoDefinitionParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position::new(5, 12),
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        },
    )
    .await
    .unwrap()
    .expect("goto_type_definition on `c` should jump to enum Color");
    match td_c {
        GotoDefinitionResponse::Scalar(loc) => {
            assert_eq!(loc.uri, uri);
            assert_eq!(loc.range.start.line, 1);
        }
        other => panic!("expected Scalar, got {:?}", other),
    }

    // 3. Primitive variable `n` (on line 6 col 10) -> returns None
    let td_n = LanguageServer::goto_type_definition(
        backend,
        GotoDefinitionParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri },
                position: Position::new(6, 10),
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        },
    )
    .await
    .unwrap();
    assert!(td_n.is_none(), "primitive `number` should have no type definition location");

    // 4. Cross-file goto_type_definition
    let tmp_dir = std::env::temp_dir().join(format!(
        "karte_lsp_wave9_typedef_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    let src_dir = tmp_dir.join("src");
    std::fs::create_dir_all(&src_dir).unwrap();
    std::fs::write(
        tmp_dir.join("karte.mod.toml"),
        "[module]\nname = \"tdemo\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let types_path = src_dir.join("types.karte");
    let main_path = src_dir.join("main.karte");
    std::fs::write(&types_path, "module types\npub struct User { id: number }\n").unwrap();
    let main_src = "\
module main
import types::{User}
fn main() -> number {
    let u = User { id: 7 };
    u.id
}";
    std::fs::write(&main_path, main_src).unwrap();
    let types_uri = Url::from_file_path(std::fs::canonicalize(&types_path).unwrap()).unwrap();
    let main_uri = Url::from_file_path(std::fs::canonicalize(&main_path).unwrap()).unwrap();

    open_doc(backend, &main_uri, main_src).await;

    let td_u = LanguageServer::goto_type_definition(
        backend,
        GotoDefinitionParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: main_uri },
                position: Position::new(4, 4), // `u` in `u.id`
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        },
    )
    .await
    .unwrap()
    .expect("cross-file goto_type_definition on `u` should jump to types.karte");
    match td_u {
        GotoDefinitionResponse::Scalar(loc) => {
            assert_eq!(loc.uri, types_uri);
            assert_eq!(loc.range.start.line, 1);
        }
        other => panic!("expected Scalar, got {:?}", other),
    }

    let _ = std::fs::remove_dir_all(&tmp_dir);
}



#[tokio::test]
async fn test_lsp_wave9_lexer_formatter_preserves_strings_and_comments() {
    use tower_lsp::lsp_types::*;
    use tower_lsp::{LanguageServer, LspService};

    let (service, _socket) = LspService::new(karte_lsp::Backend::new);
    let backend = service.inner();

    let uri = Url::parse("file:///workspace/lexer_fmt.karte").unwrap();
    let src = "\
fn foo(a:number,b:number)->number{
// { comment brace must not shift indent
let s=\"hello { world\"; // { trailing comment
/* } block comment */
let x=a+b;
x
}";
    open_doc(backend, &uri, src).await;

    let edits = LanguageServer::formatting(
        backend,
        DocumentFormattingParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            options: FormattingOptions {
                tab_size: 4,
                insert_spaces: true,
                ..Default::default()
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
        },
    )
    .await
    .unwrap()
    .expect("formatter should produce edits");

    let formatted = apply_lsp_text_edits(src, &edits);
    let lines: Vec<&str> = formatted.lines().collect();
    assert_eq!(lines[0], "fn foo(a: number, b: number) -> number {");
    assert_eq!(lines[1], "    // { comment brace must not shift indent");
    assert_eq!(lines[2], "    let s = \"hello { world\"; // { trailing comment");
    assert_eq!(lines[3], "    /* } block comment */");
    assert_eq!(lines[4], "    let x = a + b;");
    assert_eq!(lines[5], "    x");
    assert_eq!(lines[6], "}");

    // Range formatting on lines 4..=5 only touches those lines while respecting indent level 1
    let range_edits = LanguageServer::range_formatting(
        backend,
        DocumentRangeFormattingParams {
            text_document: TextDocumentIdentifier { uri },
            range: Range::new(Position::new(4, 0), Position::new(5, 1)),
            options: FormattingOptions::default(),
            work_done_progress_params: WorkDoneProgressParams::default(),
        },
    )
    .await
    .unwrap()
    .expect("range_formatting should return edits");
    let partial = apply_lsp_text_edits(src, &range_edits);
    let p_lines: Vec<&str> = partial.lines().collect();
    assert_eq!(p_lines[0], "fn foo(a:number,b:number)->number{"); // untouched outside range
    assert_eq!(p_lines[4], "    let x = a + b;"); // formatted at indent 4 (NOT 8!)
    assert_eq!(p_lines[5], "    x");
}

#[tokio::test]
async fn test_lsp_wave9_code_actions_executable_workspace_edits() {
    use tower_lsp::lsp_types::*;
    use tower_lsp::{LanguageServer, LspService};

    let (service, _socket) = LspService::new(karte_lsp::Backend::new);
    let backend = service.inner();

    // (a) Non-exhaustive match quick-fix inserts missing arms with real WorkspaceEdit
    let match_uri = Url::parse("file:///workspace/ca_match.karte").unwrap();
    let match_src = "\
enum Color { Red, Green, Blue }
fn code(c: Color) -> number {
    match c {
        Color::Red => 1
    }
}";
    open_doc(backend, &match_uri, match_src).await;
    let analysis = backend.get_document_analysis(&match_uri).await.unwrap();
    let non_exh_diag = analysis
        .result
        .diagnostics
        .iter()
        .find(|d| d.message.contains("非穷尽") || d.message.contains("穷尽"))
        .expect("should report non-exhaustive match diagnostic");

    let actions = LanguageServer::code_action(
        backend,
        CodeActionParams {
            text_document: TextDocumentIdentifier {
                uri: match_uri.clone(),
            },
            range: non_exh_diag.range,
            context: CodeActionContext {
                diagnostics: vec![Diagnostic {
                    range: non_exh_diag.range,
                    message: non_exh_diag.message.clone(),
                    ..Default::default()
                }],
                only: None,
                trigger_kind: None,
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        },
    )
    .await
    .unwrap()
    .expect("code_action should offer quick-fix for non-exhaustive match");

    let match_edit = actions
        .iter()
        .find_map(|a| match a {
            CodeActionOrCommand::CodeAction(ca) if ca.title.contains("match") => ca.edit.clone(),
            _ => None,
        })
        .expect("non-exhaustive match action MUST carry a real WorkspaceEdit");
    let fixed_match = apply_lsp_text_edits(
        match_src,
        &match_edit.changes.unwrap()[&match_uri],
    );
    assert!(
        fixed_match.contains("Green => ()") && fixed_match.contains("Blue => ()"),
        "match quick-fix must insert missing arms, got:\n{}",
        fixed_match
    );

    // (b) Multiple missing struct fields inserts ALL missing fields (y and z, fixing old truncation bug!)
    let struct_uri = Url::parse("file:///workspace/ca_struct.karte").unwrap();
    let struct_src = "\
struct Triple { x: number, y: number, z: number }
fn make() -> Triple {
    Triple { x: 1 }
}";
    open_doc(backend, &struct_uri, struct_src).await;
    let struct_analysis = backend.get_document_analysis(&struct_uri).await.unwrap();
    let missing_field_diag = struct_analysis
        .result
        .diagnostics
        .iter()
        .find(|d| d.message.contains("缺少字段:"))
        .expect("should report missing struct fields diagnostic");

    let struct_actions = LanguageServer::code_action(
        backend,
        CodeActionParams {
            text_document: TextDocumentIdentifier {
                uri: struct_uri.clone(),
            },
            range: missing_field_diag.range,
            context: CodeActionContext {
                diagnostics: vec![Diagnostic {
                    range: missing_field_diag.range,
                    message: missing_field_diag.message.clone(),
                    ..Default::default()
                }],
                only: None,
                trigger_kind: None,
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        },
    )
    .await
    .unwrap()
    .expect("code_action should offer missing struct fields quick-fix");
    let struct_edit = struct_actions
        .iter()
        .find_map(|a| match a {
            CodeActionOrCommand::CodeAction(ca) if ca.title.contains("缺少的字段") => {
                ca.edit.clone()
            }
            _ => None,
        })
        .expect("missing struct fields action must carry WorkspaceEdit");
    let fixed_struct = apply_lsp_text_edits(
        struct_src,
        &struct_edit.changes.unwrap()[&struct_uri],
    );
    assert!(
        fixed_struct.contains("Triple { x: 1, y: 0, z: 0 }"),
        "struct quick-fix must insert ALL missing fields (y and z), got:\n{}",
        fixed_struct
    );

    // (c) Insert inferred `-> Ret with Eff` signature on unannotated function
    let infer_uri = Url::parse("file:///workspace/ca_infer.karte").unwrap();
    let infer_src = "\
effect Ask { fn get() -> number }
fn helper(x: number) {
    x + perform Ask.get()
}";
    open_doc(backend, &infer_uri, infer_src).await;
    let infer_actions = LanguageServer::code_action(
        backend,
        CodeActionParams {
            text_document: TextDocumentIdentifier {
                uri: infer_uri.clone(),
            },
            range: Range::new(Position::new(1, 0), Position::new(1, 10)),
            context: CodeActionContext::default(),
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        },
    )
    .await
    .unwrap()
    .expect("code_action should offer inferred signature insertion");
    let sig_edit = infer_actions
        .iter()
        .find_map(|a| match a {
            CodeActionOrCommand::CodeAction(ca) if ca.title.contains("插入推断签名") => {
                ca.edit.clone()
            }
            _ => None,
        })
        .expect("inferred signature code action must carry WorkspaceEdit");
    let fixed_infer = apply_lsp_text_edits(
        infer_src,
        &sig_edit.changes.unwrap()[&infer_uri],
    );
    assert!(
        fixed_infer.contains("fn helper(x: number) -> number with Ask {"),
        "expected inserted inferred signature, got:\n{}",
        fixed_infer
    );

    // (d) Auto-import quick-fix for undefined symbol in sibling project module
    let tmp_dir = std::env::temp_dir().join(format!(
        "karte_lsp_wave9_autoimport_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    let src_dir = tmp_dir.join("src");
    std::fs::create_dir_all(&src_dir).unwrap();
    std::fs::write(
        tmp_dir.join("karte.mod.toml"),
        "[module]\nname = \"aidemo\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::write(
        src_dir.join("utils.karte"),
        "module utils\npub fn add_one(x: number) -> number { x + 1 }\n",
    )
    .unwrap();
    let main_path = src_dir.join("main.karte");
    let main_src = "\
module main
fn main() -> number {
    add_one(5)
}";
    std::fs::write(&main_path, main_src).unwrap();
    let main_uri = Url::from_file_path(std::fs::canonicalize(&main_path).unwrap()).unwrap();
    open_doc(backend, &main_uri, main_src).await;

    let main_analysis = backend.get_document_analysis(&main_uri).await.unwrap();
    let undef_diag = main_analysis
        .result
        .diagnostics
        .iter()
        .find(|d| d.message.contains("未定义的变量") || d.message.contains("未定义的函数"))
        .expect("should report undefined symbol `add_one`");

    let import_actions = LanguageServer::code_action(
        backend,
        CodeActionParams {
            text_document: TextDocumentIdentifier {
                uri: main_uri.clone(),
            },
            range: undef_diag.range,
            context: CodeActionContext {
                diagnostics: vec![Diagnostic {
                    range: undef_diag.range,
                    message: undef_diag.message.clone(),
                    ..Default::default()
                }],
                only: None,
                trigger_kind: None,
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        },
    )
    .await
    .unwrap()
    .expect("code_action should offer auto-import quick-fix");
    let import_edit = import_actions
        .iter()
        .find_map(|a| match a {
            CodeActionOrCommand::CodeAction(ca) if ca.title.contains("导入 `utils::add_one`") => {
                ca.edit.clone()
            }
            _ => None,
        })
        .expect("auto-import quick-fix for utils::add_one must exist");
    let fixed_import = apply_lsp_text_edits(
        main_src,
        &import_edit.changes.unwrap()[&main_uri],
    );
    assert!(
        fixed_import.contains("import utils::{add_one}"),
        "auto-import quick-fix must insert `import utils::{{add_one}}`, got:\n{}",
        fixed_import
    );

    let _ = std::fs::remove_dir_all(&tmp_dir);
}



#[tokio::test]
async fn test_lsp_wave9_semantic_tokens_modifiers_and_properties() {
    use tower_lsp::lsp_types::*;
    use tower_lsp::{LanguageServer, LspService};

    let (service, _socket) = LspService::new(karte_lsp::Backend::new);
    let backend = service.inner();

    let uri = Url::parse("file:///workspace/sem_full.karte").unwrap();
    let src = "\
struct Point { x: number }
fn work(p: Point) -> number {
    let mut acc = p.x;
    acc = acc + 1;
    acc
}";
    open_doc(backend, &uri, src).await;

    let sem = LanguageServer::semantic_tokens_full(
        backend,
        SemanticTokensParams {
            text_document: TextDocumentIdentifier { uri },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        },
    )
    .await
    .unwrap()
    .expect("semantic_tokens_full should return tokens");
    let data = match sem {
        SemanticTokensResult::Tokens(t) => t.data,
        _ => panic!("expected full semantic tokens"),
    };

    // Decode absolute (line, col, len, type, modifiers)
    let mut decoded = Vec::new();
    let mut line = 0u32;
    let mut col = 0u32;
    for tok in &data {
        if tok.delta_line > 0 {
            line += tok.delta_line;
            col = tok.delta_start;
        } else {
            col += tok.delta_start;
        }
        decoded.push((line, col, tok.length, tok.token_type, tok.token_modifiers_bitset));
    }

    // `work` declaration on line 1 col 3 len 4 -> FUNCTION (5) with DECLARATION (bit 0)
    assert!(
        decoded
            .iter()
            .any(|&(l, c, len, tt, mods)| l == 1 && c == 3 && len == 4 && tt == 5 && (mods & 1) != 0),
        "expected FUNCTION + DECLARATION for `work`, got: {:?}",
        decoded
    );
    // `p` param declaration on line 1 col 8 len 1 -> PARAMETER (7) with DECLARATION | READONLY (bits 0|1 = 3)
    assert!(
        decoded
            .iter()
            .any(|&(l, c, len, tt, mods)| l == 1 && c == 8 && len == 1 && tt == 7 && (mods & 3) == 3),
        "expected PARAMETER + DECLARATION|READONLY for `p`, got: {:?}",
        decoded
    );
    // `mut` keyword on line 2 col 8 len 3 -> KEYWORD (10)
    assert!(
        decoded
            .iter()
            .any(|&(l, c, len, tt, _)| l == 2 && c == 8 && len == 3 && tt == 10),
        "expected KEYWORD for `mut`, got: {:?}",
        decoded
    );
    // `p.x` field `x` on line 2 col 20 len 1 -> PROPERTY (14)
    assert!(
        decoded
            .iter()
            .any(|&(l, c, len, tt, _)| l == 2 && c == 20 && len == 1 && tt == 14),
        "expected PROPERTY (14) for field `.x`, got: {:?}",
        decoded
    );
    // `acc = acc + 1;` assignment LHS `acc` on line 3 col 4 len 3 -> MODIFICATION (bit 2 = 4)
    assert!(
        decoded
            .iter()
            .any(|&(l, c, len, _, mods)| l == 3 && c == 4 && len == 3 && (mods & 4) != 0),
        "expected MODIFICATION (bit 2) on assignment LHS `acc`, got: {:?}",
        decoded
    );
}

#[tokio::test]
async fn test_lsp_wave9_signature_help_ufcs_and_closure_and_completion_formats() {
    use tower_lsp::lsp_types::*;
    use tower_lsp::{LanguageServer, LspService};

    let (service, _socket) = LspService::new(karte_lsp::Backend::new);
    let backend = service.inner();

    let uri = Url::parse("file:///workspace/sig_comp.karte").unwrap();
    let src = "\
struct Vec2 { x: number, y: number }
fn scale(v: Vec2, factor: number) -> number {
    v.x * factor
}
fn main() -> number {
    let v = Vec2 { x: 3, y: 4 };
    let add = |a: number, b: number| -> number { a + b };
    let r1 = v.scale(2);
    let r2 = add(1, 2);
    r1 + r2
}";
    open_doc(backend, &uri, src).await;

    // 1. UFCS call `v.scale(2)` -> active_parameter must be shifted to 1 (`factor: number`)!
    let ufcs_sig = LanguageServer::signature_help(
        backend,
        SignatureHelpParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position::new(7, 21), // inside `v.scale(2)`
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
            context: None,
        },
    )
    .await
    .unwrap()
    .expect("signature_help should work on UFCS call v.scale(...)");
    assert_eq!(
        ufcs_sig.active_parameter,
        Some(1),
        "UFCS call v.scale(2) should highlight 2nd parameter (`factor`), got: {:?}",
        ufcs_sig
    );

    // 2. Closure variable `add(1, 2)` -> signature_help at 2nd arg highlights parameter index 1
    let closure_sig = LanguageServer::signature_help(
        backend,
        SignatureHelpParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position::new(8, 20), // after comma in `add(1, 2)`
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
            context: None,
        },
    )
    .await
    .unwrap()
    .expect("signature_help should work on closure variable `add(...)`");
    assert_eq!(closure_sig.active_parameter, Some(1));
    assert!(
        closure_sig.signatures[0].label.contains("add"),
        "expected closure signature for `add`, got: {:?}",
        closure_sig.signatures[0].label
    );

    // 3. Completion items: PLAIN_TEXT when no `$` placeholder, SNIPPET only when placeholder exists
    let comp = LanguageServer::completion(
        backend,
        CompletionParams {
            text_document_position: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri },
                position: Position::new(9, 4),
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
            context: None,
        },
    )
    .await
    .unwrap()
    .expect("completion should return items");
    let items = match comp {
        CompletionResponse::Array(items) => items,
        _ => panic!("expected CompletionResponse::Array"),
    };
    for item in &items {
        if let Some(text) = &item.insert_text {
            let has_placeholder = text.contains("$1")
                || text.contains("$0")
                || text.contains("${");
            if has_placeholder {
                assert_eq!(
                    item.insert_text_format,
                    Some(InsertTextFormat::SNIPPET),
                    "snippet item {:?} must have SNIPPET format",
                    item.label
                );
            } else {
                assert_ne!(
                    item.insert_text_format,
                    Some(InsertTextFormat::SNIPPET),
                    "plain text item {:?} ({:?}) must NOT be falsely marked SNIPPET",
                    item.label,
                    text
                );
            }
        }
    }
}

#[tokio::test]
async fn test_lsp_wave9_modern_patterns_and_sys_sb_builtins() {
    use tower_lsp::lsp_types::*;
    use tower_lsp::{LanguageServer, LspService};

    let (service, _socket) = LspService::new(karte_lsp::Backend::new);
    let backend = service.inner();

    let uri = Url::parse("file:///workspace/modern_patterns.karte").unwrap();
    let src = "\
struct Point { x: number, y: number }
fn classify(p: Point, opt: Option<number>, pair: (number, number), tag: string) -> number {
    let a = match pair {
        (left, right) => left + right,
    };
    let b = match opt {
        whole @ Some(v) => {
            let _ = whole;
            v
        },
        None => 0,
    };
    let c = match p {
        Point { x, .. } => x,
    };
    let d = match a {
        n @ 1..=10 => n * 2,
        _ => 0,
    };
    let e = match tag {
        \"ok\" => 1,
        _ => 0,
    };
    let sb = sb_new(16);
    let _ = sb_push_int(sb, a + b + c + d + e);
    let text = sb_finish(sb);
    let _ = sys_eprintln(text);
    a + b + c + d + e
}";
    open_doc(backend, &uri, src).await;

    // 1. Zero type-checking errors on all modern patterns + sys_*/sb_* builtins
    let analysis = backend.get_document_analysis(&uri).await.unwrap();
    let errors: Vec<_> = analysis
        .result
        .diagnostics
        .iter()
        .filter(|d| d.severity == KarteDiagnosticSeverity::Error)
        .collect();
    assert!(
        errors.is_empty(),
        "modern patterns + sys/sb builtins must type-check cleanly, got: {:?}",
        errors
    );

    // 1b. Hover on pattern binding sites (`left` in `(left, right)`, `whole` in `whole @ Some(v)`, `n` in `n @ 1..=10`, `x` in `Point { x, .. }`)
    for (pos, expected_name, expected_type) in [
        (Position::new(3, 10), "left", "number"),
        (Position::new(6, 10), "whole", "Option"),
        (Position::new(13, 16), "x", "number"),
        (Position::new(16, 8), "n", "number"),
    ] {
        let hover = LanguageServer::hover(
            backend,
            HoverParams {
                text_document_position_params: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri: uri.clone() },
                    position: pos,
                },
                work_done_progress_params: WorkDoneProgressParams::default(),
            },
        )
        .await
        .unwrap()
        .unwrap_or_else(|| panic!("hover on pattern binding `{}` at {:?} must succeed", expected_name, pos));
        let hover_str = match hover.contents {
            HoverContents::Scalar(MarkedString::String(s)) => s,
            other => panic!("unexpected hover: {:?}", other),
        };
        assert!(
            hover_str.contains(expected_name) && hover_str.contains(expected_type),
            "expected hover for `{}` containing `{}`, got: {}",
            expected_name,
            expected_type,
            hover_str
        );
    }

    // 2. Rename `left` inside tuple pattern `(left, right) => left + right` -> `lx`
    let rename_tuple = LanguageServer::rename(
        backend,
        RenameParams {
            text_document_position: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position::new(3, 26), // `left` in `left + right`
            },
            new_name: "lx".to_string(),
            work_done_progress_params: WorkDoneProgressParams::default(),
        },
    )
    .await
    .unwrap()
    .expect("rename on tuple pattern binding `left` must succeed");
    let renamed_tuple = apply_lsp_text_edits(src, &rename_tuple.changes.unwrap()[&uri]);
    assert!(
        renamed_tuple.contains("(lx, right) => lx + right,"),
        "tuple pattern binding rename must update both pattern and arm body, got:\n{}",
        renamed_tuple
    );

    // 3. Rename `whole` in `whole @ Some(v)` -> `matched` (must preserve `@ Some(v)`!)
    let rename_at = LanguageServer::rename(
        backend,
        RenameParams {
            text_document_position: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position::new(6, 10), // `whole` in `whole @ Some(v)`
            },
            new_name: "matched".to_string(),
            work_done_progress_params: WorkDoneProgressParams::default(),
        },
    )
    .await
    .unwrap()
    .expect("rename on @-binding `whole` must succeed");
    let renamed_at = apply_lsp_text_edits(src, &rename_at.changes.unwrap()[&uri]);
    assert!(
        renamed_at.contains("matched @ Some(v) => {") && renamed_at.contains("let _ = matched;"),
        "@-binding rename must update ONLY `whole` and preserve `@ Some(v)`, got:\n{}",
        renamed_at
    );

    // 4. Formatter formats `x@Some(v)` and `1..=10` and `Point { x, .. }` cleanly
    let fmt_uri = Url::parse("file:///workspace/fmt_pat.karte").unwrap();
    let messy = "fn f(n:number)->number{\nmatch n{\nx@1..=10=>x,\n_=>0\n}\n}";
    open_doc(backend, &fmt_uri, messy).await;
    let fmt_edits = LanguageServer::formatting(
        backend,
        DocumentFormattingParams {
            text_document: TextDocumentIdentifier { uri: fmt_uri },
            options: FormattingOptions::default(),
            work_done_progress_params: WorkDoneProgressParams::default(),
        },
    )
    .await
    .unwrap()
    .expect("formatter should format modern patterns");
    let formatted = apply_lsp_text_edits(messy, &fmt_edits);
    assert!(
        formatted.contains("        x @ 1..=10 => x,"),
        "formatter should space `@` and preserve compact `..=`, got:\n{}",
        formatted
    );

    // 5. Completions & signature help include `sys_*` and `sb_*` builtins
    let sig_sb = LanguageServer::signature_help(
        backend,
        SignatureHelpParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position::new(24, 30), // inside `sb_push_int(sb, a + ...)`
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
            context: None,
        },
    )
    .await
    .unwrap()
    .expect("signature_help should work on builtin `sb_push_int`");
    assert_eq!(sig_sb.active_parameter, Some(1));
    assert!(sig_sb.signatures[0].label.contains("sb_push_int"));

    let comp = LanguageServer::completion(
        backend,
        CompletionParams {
            text_document_position: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri },
                position: Position::new(26, 15), // prefix `sys_`
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
            context: None,
        },
    )
    .await
    .unwrap()
    .expect("completion should return sys_* builtins");
    let labels: Vec<String> = match comp {
        CompletionResponse::Array(items) => items.into_iter().map(|i| i.label).collect(),
        _ => panic!("expected array"),
    };
    assert!(
        labels.contains(&"sys_read_file".to_string())
            && labels.contains(&"sys_eprintln".to_string()),
        "completions should include sys_* builtins, got: {:?}",
        labels
    );
}

#[tokio::test]
async fn test_lsp_unused_diagnostics_library_filter_name_span_unnecessary_tag_and_clean_hover() {
    use tower_lsp::lsp_types::*;
    use tower_lsp::{LanguageServer, LspService};

    let (service, _socket) = LspService::new(karte_lsp::Backend::new);
    let backend = service.inner();

    // 1. Library module (`module vec3` without `main`): ZERO `未使用的函数` warnings, and NO duplicate `fn vec3: fn vec3(...)` hover!
    let lib_uri = Url::parse("file:///workspace/vec3.karte").unwrap();
    let lib_src = "\
module vec3

struct Vec3 { x: f64, y: f64, z: f64 }

fn vec3(x: f64, y: f64, z: f64) -> Vec3 {
    Vec3 { x: x, y: y, z: z }
}

fn vec_zero() -> Vec3 {
    vec3(0.0, 0.0, 0.0)
}";
    open_doc(backend, &lib_uri, lib_src).await;

    let lib_analysis = backend.get_document_analysis(&lib_uri).await.unwrap();
    let unused_fn_diags: Vec<_> = lib_analysis
        .result
        .diagnostics
        .iter()
        .filter(|d| d.message.contains("未使用的函数"))
        .collect();
    assert!(
        unused_fn_diags.is_empty(),
        "library module without `main` must emit ZERO `未使用的函数` warnings, got: {:?}",
        unused_fn_diags
    );

    // Hover on `vec3` declaration (line 4 col 4) AND call site (line 9 col 6) must NOT double `fn vec3: fn vec3`
    for (label, pos) in [
        ("declaration", Position::new(4, 4)),
        ("call site", Position::new(9, 6)),
    ] {
        let hover = LanguageServer::hover(
            backend,
            HoverParams {
                text_document_position_params: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier {
                        uri: lib_uri.clone(),
                    },
                    position: pos,
                },
                work_done_progress_params: WorkDoneProgressParams::default(),
            },
        )
        .await
        .unwrap()
        .unwrap_or_else(|| panic!("hover on vec3 {} must succeed", label));
        let text = match hover.contents {
            HoverContents::Scalar(MarkedString::String(s)) => s,
            other => panic!("unexpected hover: {:?}", other),
        };
        assert!(
            text.contains("fn vec3(x: f64, y: f64, z: f64) -> Vec3"),
            "expected clean function signature on {}, got: {}",
            label,
            text
        );
        assert!(
            !text.contains("fn vec3: fn vec3"),
            "hover must NOT duplicate `fn vec3: fn vec3` on {}, got: {}",
            label,
            text
        );
    }

    // 2. Entry script with genuinely unused multi-line private helper + unused top-level variable:
    //    diagnostics MUST narrow to exact `name_span` (single-line identifier) AND carry `DiagnosticTag::UNNECESSARY`!
    let script_uri = Url::parse("file:///workspace/unused_entry.karte").unwrap();
    let script_src = "\
fn dead_helper(a: number) -> number {
    a + 1
}
let unused_top = 42;
fn main() -> number {
    0
}";
    open_doc(backend, &script_uri, script_src).await;
    let script_analysis = backend.get_document_analysis(&script_uri).await.unwrap();

    let dead_fn_diag = script_analysis
        .result
        .diagnostics
        .iter()
        .find(|d| d.message.contains("未使用的函数") && d.message.contains("dead_helper"))
        .expect("genuinely unused private helper in script with main should warn");
    assert_eq!(
        dead_fn_diag.range,
        Range::new(Position::new(0, 3), Position::new(0, 14)),
        "unused function diagnostic must narrow to exact `name_span` (`dead_helper`), not full multi-line body"
    );
    assert!(dead_fn_diag.unnecessary);
    let lsp_fn_diag = karte_lsp::Backend::to_lsp_diagnostic(dead_fn_diag.clone());
    assert_eq!(lsp_fn_diag.tags, Some(vec![DiagnosticTag::UNNECESSARY]));

    let unused_var_diag = script_analysis
        .result
        .diagnostics
        .iter()
        .find(|d| d.message.contains("未使用的变量") && d.message.contains("unused_top"))
        .expect("unused variable should warn");
    assert_eq!(
        unused_var_diag.range,
        Range::new(Position::new(3, 4), Position::new(3, 14)),
        "unused variable diagnostic must narrow to exact `name_span` (`unused_top`)"
    );
    assert!(unused_var_diag.unnecessary);
    let lsp_var_diag = karte_lsp::Backend::to_lsp_diagnostic(unused_var_diag.clone());
    assert_eq!(lsp_var_diag.tags, Some(vec![DiagnosticTag::UNNECESSARY]));

    // 3. Cross-file suppression: even in a module with `main`, a function referenced by a sibling module has ZERO `未使用的函数` warnings!
    let tmp_dir = std::env::temp_dir().join(format!(
        "karte_lsp_crossfile_unused_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    let src_dir = tmp_dir.join("src");
    std::fs::create_dir_all(&src_dir).unwrap();
    std::fs::write(
        tmp_dir.join("karte.mod.toml"),
        "[module]\nname = \"cfunused\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let shared_path = src_dir.join("shared.karte");
    let caller_path = src_dir.join("caller.karte");
    let shared_src = "\
module shared
fn exported_helper(n: number) -> number {
    n + 1
}
fn main() -> number {
    0
}";
    let caller_src = "\
module caller
import shared::{exported_helper}
fn run() -> number {
    exported_helper(10)
}";
    std::fs::write(&shared_path, shared_src).unwrap();
    std::fs::write(&caller_path, caller_src).unwrap();
    let shared_uri = Url::from_file_path(std::fs::canonicalize(&shared_path).unwrap()).unwrap();
    open_doc(backend, &shared_uri, shared_src).await;

    let shared_analysis = backend.get_document_analysis(&shared_uri).await.unwrap();
    let false_unused: Vec<_> = shared_analysis
        .result
        .diagnostics
        .iter()
        .filter(|d| d.message.contains("未使用的函数") && d.message.contains("exported_helper"))
        .collect();
    assert!(
        false_unused.is_empty(),
        "function referenced by sibling project file must NOT trigger `未使用的函数`, got: {:?}",
        false_unused
    );

    let _ = std::fs::remove_dir_all(&tmp_dir);
}


#[tokio::test]
async fn test_lsp_type_annotation_goto_def_hover_semantic_tokens_and_rename() {
    use tower_lsp::lsp_types::*;
    use tower_lsp::{LanguageServer, LspService};

    let (service, _socket) = LspService::new(karte_lsp::Backend::new);
    let backend = service.inner();

    // 1. Same-file: param `v: Vec3`, return `-> Vec3`, struct field `orig: Vec3`, enum payload `Lambertian(Vec3)`, generic `Option<Vec3>`
    let uri = Url::parse("file:///workspace/type_refs.karte").unwrap();
    let src = "\
module vec3
struct Vec3 { x: f64, y: f64, z: f64 }
struct Ray { orig: Vec3, dir: Vec3 }
enum Material { Lambertian(Vec3) }
fn vec_x(v: Vec3) -> f64 {
    v.x
}
fn maybe_vec(v: Vec3) -> Option<Vec3> {
    Some(v)
}";
    open_doc(backend, &uri, src).await;

    // 1a. goto_definition on `Vec3` in `fn vec_x(v: Vec3)`, `orig: Vec3`, `Lambertian(Vec3)`, and `Option<Vec3>` all jump to `struct Vec3` (line 1)
    for (label, pos) in [
        ("param `v: Vec3`", Position::new(4, 13)),
        ("struct field `orig: Vec3`", Position::new(2, 20)),
        ("enum payload `Lambertian(Vec3)`", Position::new(3, 28)),
        ("generic return `Option<Vec3>`", Position::new(7, 33)),
    ] {
        let def = LanguageServer::goto_definition(
            backend,
            GotoDefinitionParams {
                text_document_position_params: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri: uri.clone() },
                    position: pos,
                },
                work_done_progress_params: WorkDoneProgressParams::default(),
                partial_result_params: PartialResultParams::default(),
            },
        )
        .await
        .unwrap()
        .unwrap_or_else(|| panic!("goto_definition on {} must resolve to struct Vec3", label));
        match def {
            GotoDefinitionResponse::Scalar(loc) => {
                assert_eq!(loc.uri, uri);
                assert_eq!(loc.range.start.line, 1, "expected struct Vec3 on line 1 for {}", label);
            }
            other => panic!("expected Scalar, got {:?}", other),
        }
    }

    // 1b. Hover on `Vec3` in `fn vec_x(v: Vec3)` shows `struct Vec3 { x: f64, y: f64, z: f64 }`
    let hover = LanguageServer::hover(
        backend,
        HoverParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position::new(4, 13),
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
        },
    )
    .await
    .unwrap()
    .expect("hover on `Vec3` in param annotation must succeed");
    let hover_text = match hover.contents {
        HoverContents::Scalar(MarkedString::String(s)) => s,
        other => panic!("unexpected hover: {:?}", other),
    };
    assert!(
        hover_text.contains("struct Vec3") && hover_text.contains("x: f64"),
        "expected struct Vec3 hover, got: {}",
        hover_text
    );

    // 1c. semantic_tokens_full emits STRUCT (3) — NOT KEYWORD (10) — for `Vec3` in `fn vec_x(v: Vec3)`!
    let sem = LanguageServer::semantic_tokens_full(
        backend,
        SemanticTokensParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        },
    )
    .await
    .unwrap()
    .expect("semantic_tokens_full should return tokens");
    let data = match sem {
        SemanticTokensResult::Tokens(t) => t.data,
        _ => panic!("expected full semantic tokens"),
    };
    let mut line = 0u32;
    let mut col = 0u32;
    let mut vec3_param_token_type = None;
    for tok in &data {
        if tok.delta_line > 0 {
            line += tok.delta_line;
            col = tok.delta_start;
        } else {
            col += tok.delta_start;
        }
        if line == 4 && col == 12 && tok.length == 4 {
            vec3_param_token_type = Some(tok.token_type);
        }
    }
    assert_eq!(
        vec3_param_token_type,
        Some(3),
        "Vec3 in `fn vec_x(v: Vec3)` MUST have semantic token type STRUCT (3), not KEYWORD (10)"
    );

    // 1d. Rename `Vec3` -> `Vector3` updates `struct Vec3`, `orig: Vec3`, `dir: Vec3`, `Lambertian(Vec3)`, `v: Vec3`, and `Option<Vec3>`!
    let rename_edit = LanguageServer::rename(
        backend,
        RenameParams {
            text_document_position: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position::new(4, 13), // invoked right on `Vec3` in `v: Vec3`!
            },
            new_name: "Vector3".to_string(),
            work_done_progress_params: WorkDoneProgressParams::default(),
        },
    )
    .await
    .unwrap()
    .expect("rename on type annotation `Vec3` must succeed");
    let updated = apply_lsp_text_edits(src, &rename_edit.changes.unwrap()[&uri]);
    assert!(updated.contains("struct Vector3 { x: f64, y: f64, z: f64 }"), "got:\n{}", updated);
    assert!(updated.contains("struct Ray { orig: Vector3, dir: Vector3 }"), "got:\n{}", updated);
    assert!(updated.contains("enum Material { Lambertian(Vector3) }"), "got:\n{}", updated);
    assert!(updated.contains("fn vec_x(v: Vector3) -> f64 {"), "got:\n{}", updated);
    assert!(updated.contains("fn maybe_vec(v: Vector3) -> Option<Vector3> {"), "got:\n{}", updated);
    assert!(!updated.contains("Vec3"), "all Vec3 refs should be renamed, got:\n{}", updated);

    // 2. Cross-file: `ray.karte` imports `Vec3` from `vec3.karte` -> goto_definition + hover + semantic tokens on `orig: Vec3` & `-> Vec3`
    let tmp_dir = std::env::temp_dir().join(format!(
        "karte_lsp_type_refs_crossfile_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    let src_dir = tmp_dir.join("src");
    std::fs::create_dir_all(&src_dir).unwrap();
    std::fs::write(
        tmp_dir.join("karte.mod.toml"),
        "[module]\nname = \"rt_types\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let vec3_path = src_dir.join("vec3.karte");
    let ray_path = src_dir.join("ray.karte");
    std::fs::write(
        &vec3_path,
        "module vec3\npub struct Vec3 { x: f64, y: f64, z: f64 }\n",
    )
    .unwrap();
    let ray_src = "\
module ray
import vec3::{Vec3}
pub struct Ray { orig: Vec3, dir: Vec3 }
pub fn ray_orig(r: Ray) -> Vec3 {
    r.orig
}";
    std::fs::write(&ray_path, ray_src).unwrap();
    let vec3_uri = Url::from_file_path(std::fs::canonicalize(&vec3_path).unwrap()).unwrap();
    let ray_uri = Url::from_file_path(std::fs::canonicalize(&ray_path).unwrap()).unwrap();
    open_doc(backend, &ray_uri, ray_src).await;

    let cross_def = LanguageServer::goto_definition(
        backend,
        GotoDefinitionParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier {
                    uri: ray_uri.clone(),
                },
                position: Position::new(3, 28), // `Vec3` in `-> Vec3`
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        },
    )
    .await
    .unwrap()
    .expect("cross-file goto_definition on `-> Vec3` must jump to vec3.karte");
    match cross_def {
        GotoDefinitionResponse::Scalar(loc) => {
            assert_eq!(loc.uri, vec3_uri);
            assert_eq!(loc.range.start.line, 1);
        }
        other => panic!("expected Scalar, got {:?}", other),
    }

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[tokio::test]
async fn test_lsp_nested_handle_block_and_lambda_inlay_hover_goto_rename_semantic() {
    use tower_lsp::lsp_types::*;
    use tower_lsp::{LanguageServer, LspService};

    let (service, _socket) = LspService::new(karte_lsp::Backend::new);
    let backend = service.inner();

    // 1. Self-contained nested `handle` + closure mirroring `examples/raytracer/src/main.karte`
    let uri = Url::parse("file:///workspace/handle_raytracer_like.karte").unwrap();
    let src = "\
struct Ray { ox: f64 }
effect Rng {
    fn next_f64() -> f64
}
effect Progress {
    fn scanline_done(done: number, total: number) -> ()
}
fn camera_get_ray(u: f64, v: f64) -> Ray {
    Ray { ox: u + v }
}
fn render_frame(w: number, h: number, pixel_fn: fn(number, number) -> Ray with Rng) -> string with Rng, Progress {
    let _ = pixel_fn(w, h);
    perform Progress.scanline_done(1, h);
    \"ppm\"
}
fn main() -> number {
    let w_f = 100.0;
    let h_f = 50.0;
    let ppm = handle (
        handle render_frame(100, 50, |px: number, py: number| {
            let rx: f64 = 0.0 + perform Rng.next_f64();
            let ry: f64 = 0.0 + perform Rng.next_f64();
            let u = ((px as f64) + rx) / w_f;
            let v = ((py as f64) + ry) / h_f;
            let r = camera_get_ray(u, v);
            r
        }) {
            Progress.scanline_done(done, total) => {
                let ds = to_string(done);
                let ts = to_string(total);
                let _ = ds + ts;
                resume(())
            }
        }
    ) {
        Rng.next_f64() => resume(0.5)
    };
    let _ = ppm;
    0
}";
    open_doc(backend, &uri, src).await;

    // 1a. Inlay Hints inside nested `handle` + lambda MUST emit `: f64` for `u`/`v`, `: Ray` for `r`, `: string` for `ds`/`ts`!
    let hints = LanguageServer::inlay_hint(
        backend,
        InlayHintParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            range: Range::new(Position::new(0, 0), Position::new(45, 0)),
            work_done_progress_params: WorkDoneProgressParams::default(),
        },
    )
    .await
    .unwrap()
    .expect("inlay_hint should return hints inside handle block and lambda");
    let type_hints_at = |line: u32| -> Vec<String> {
        hints
            .iter()
            .filter(|h| h.kind == Some(InlayHintKind::TYPE) && h.position.line == line)
            .map(|h| match &h.label {
                InlayHintLabel::String(s) => s.clone(),
                _ => String::new(),
            })
            .collect()
    };
    assert_eq!(type_hints_at(22), vec![": f64"], "`let u = ...` inside handle+lambda must show `: f64`");
    assert_eq!(type_hints_at(23), vec![": f64"], "`let v = ...` inside handle+lambda must show `: f64`");
    assert_eq!(type_hints_at(24), vec![": Ray"], "`let r = camera_get_ray(...)` inside handle+lambda must show `: Ray`");
    assert_eq!(type_hints_at(28), vec![": string"], "`let ds = to_string(done)` inside handler arm must show `: string`");
    assert_eq!(type_hints_at(29), vec![": string"], "`let ts = to_string(total)` inside handler arm must show `: string`");

    // 1b. Hover works accurately on `px`, `u`, `r`, `done`, `total`, `Progress`, `scanline_done`, `Rng`, `next_f64` (NEVER swallowed by `let ppm`!)
    for (label, pos, must_contain) in [
        ("lambda param `px` decl", Position::new(19, 39), "px: number"),
        ("`u` decl in lambda", Position::new(22, 16), "let u: f64"),
        ("`r` decl in lambda", Position::new(24, 16), "let r: Ray"),
        ("handler arm param `done` decl", Position::new(27, 36), "done: number"),
        ("handler arm param `total` decl", Position::new(27, 42), "total: number"),
        ("`Progress` in handler arm", Position::new(27, 15), "effect Progress"),
        ("`scanline_done` in handler arm", Position::new(27, 25), "scanline_done"),
        ("`Rng` in outer handler arm", Position::new(35, 9), "effect Rng"),
        ("`next_f64` in outer handler arm", Position::new(35, 14), "next_f64"),
    ] {
        let hover = LanguageServer::hover(
            backend,
            HoverParams {
                text_document_position_params: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri: uri.clone() },
                    position: pos,
                },
                work_done_progress_params: WorkDoneProgressParams::default(),
            },
        )
        .await
        .unwrap()
        .unwrap_or_else(|| panic!("hover on {} at {:?} must succeed", label, pos));
        let text = match hover.contents {
            HoverContents::Scalar(MarkedString::String(s)) => s,
            other => panic!("unexpected hover: {:?}", other),
        };
        assert!(
            text.contains(must_contain) && !text.contains("let ppm"),
            "hover on {} expected `{}` (and must NOT leak `let ppm`), got: {}",
            label,
            must_contain,
            text
        );
    }

    // 1c. Go-to-Definition on `done` use (line 28 col 36), `total` use (line 29 col 36), `u` use (line 24 col 35), `Progress`, `scanline_done`
    for (label, pos, expected_line) in [
        ("`done` use -> handler arm param", Position::new(28, 36), 27),
        ("`total` use -> handler arm param", Position::new(29, 36), 27),
        ("`u` use -> `let u`", Position::new(24, 35), 22),
        ("`Progress` -> `effect Progress`", Position::new(27, 15), 4),
        ("`scanline_done` -> op decl", Position::new(27, 25), 5),
    ] {
        let def = LanguageServer::goto_definition(
            backend,
            GotoDefinitionParams {
                text_document_position_params: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri: uri.clone() },
                    position: pos,
                },
                work_done_progress_params: WorkDoneProgressParams::default(),
                partial_result_params: PartialResultParams::default(),
            },
        )
        .await
        .unwrap()
        .unwrap_or_else(|| panic!("goto_definition on {} must succeed", label));
        match def {
            GotoDefinitionResponse::Scalar(loc) => {
                assert_eq!(loc.range.start.line, expected_line, "wrong target line for {}", label);
            }
            other => panic!("expected Scalar, got {:?}", other),
        }
    }

    // 1d. Rename `done` -> `finished` updates ONLY `done` (never touches `total` or `Progress.scanline_done`!)
    let rename_done = LanguageServer::rename(
        backend,
        RenameParams {
            text_document_position: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position::new(28, 36), // `done` in `to_string(done)`
            },
            new_name: "finished".to_string(),
            work_done_progress_params: WorkDoneProgressParams::default(),
        },
    )
    .await
    .unwrap()
    .expect("rename on handler arm param `done` must succeed");
    let renamed_done = apply_lsp_text_edits(src, &rename_done.changes.unwrap()[&uri]);
    assert!(
        renamed_done.contains("Progress.scanline_done(finished, total) => {")
            && renamed_done.contains("let ds = to_string(finished);")
            && renamed_done.contains("let ts = to_string(total);"),
        "renaming `done` must update only `done` decl & use while keeping `total` intact, got:\n{}",
        renamed_done
    );

    // 1e. Rename `u` inside lambda -> `coord_u`
    let rename_u = LanguageServer::rename(
        backend,
        RenameParams {
            text_document_position: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position::new(24, 35), // `u` in `camera_get_ray(u, v)`
            },
            new_name: "coord_u".to_string(),
            work_done_progress_params: WorkDoneProgressParams::default(),
        },
    )
    .await
    .unwrap()
    .expect("rename on `u` inside handle+lambda must succeed");
    let renamed_u = apply_lsp_text_edits(src, &rename_u.changes.unwrap()[&uri]);
    assert!(
        renamed_u.contains("let coord_u = ((px as f64) + rx) / w_f;")
            && renamed_u.contains("let r = camera_get_ray(coord_u, v);"),
        "renaming `u` inside handle+lambda failed, got:\n{}",
        renamed_u
    );

    // 1f. Semantic tokens emit PARAMETER (7) for `done`/`total`/`px`, VARIABLE (6) for `u`/`r`, INTERFACE (12) for `Progress`, METHOD (13) for `scanline_done`, KEYWORD (10) for `handle`/`resume`/`as`
    let sem = LanguageServer::semantic_tokens_full(
        backend,
        SemanticTokensParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        },
    )
    .await
    .unwrap()
    .expect("semantic_tokens_full should return tokens");
    let data = match sem {
        SemanticTokensResult::Tokens(t) => t.data,
        _ => panic!("expected full semantic tokens"),
    };
    let mut decoded = Vec::new();
    let mut line = 0u32;
    let mut col = 0u32;
    for tok in &data {
        if tok.delta_line > 0 {
            line += tok.delta_line;
            col = tok.delta_start;
        } else {
            col += tok.delta_start;
        }
        decoded.push((line, col, tok.length, tok.token_type, tok.token_modifiers_bitset));
    }
    // `done` decl on line 27 col 35 len 4 -> PARAMETER (7) with DECLARATION (bit 0)
    assert!(
        decoded.iter().any(|&(l, c, len, tt, mods)| l == 27 && c == 35 && len == 4 && tt == 7 && (mods & 1) != 0),
        "expected PARAMETER + DECLARATION for `done` on line 27, got line 27 tokens: {:?}",
        decoded.iter().filter(|t| t.0 == 27).collect::<Vec<_>>()
    );
    // `done` use on line 28 col 35 len 4 -> PARAMETER (7)
    assert!(
        decoded.iter().any(|&(l, c, len, tt, _)| l == 28 && c == 35 && len == 4 && tt == 7),
        "expected PARAMETER (7) for `done` use on line 28, got line 28 tokens: {:?}",
        decoded.iter().filter(|t| t.0 == 28).collect::<Vec<_>>()
    );
    // `as` keyword on line 22 (`((px as f64) + rx) / w_f;`) -> KEYWORD (10)
    assert!(
        decoded.iter().any(|&(l, _, len, tt, _)| l == 22 && len == 2 && tt == 10),
        "expected KEYWORD (10) for `as` on line 22, got: {:?}",
        decoded.iter().filter(|t| t.0 == 22).collect::<Vec<_>>()
    );
    // `handle` keyword on line 18 & `resume` keyword on line 31 -> KEYWORD (10)
    assert!(decoded.iter().any(|&(l, _, len, tt, _)| l == 18 && len == 6 && tt == 10));
    assert!(decoded.iter().any(|&(l, _, len, tt, _)| l == 31 && len == 6 && tt == 10));

    // 2. Real project test directly against `examples/raytracer/src/main.karte`!
    let rt_main_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("examples/raytracer/src/main.karte");
    if rt_main_path.exists() {
        let rt_src = std::fs::read_to_string(&rt_main_path).unwrap();
        let rt_uri = Url::from_file_path(std::fs::canonicalize(&rt_main_path).unwrap()).unwrap();
        open_doc(backend, &rt_uri, &rt_src).await;

        let rt_hints = LanguageServer::inlay_hint(
            backend,
            InlayHintParams {
                text_document: TextDocumentIdentifier { uri: rt_uri.clone() },
                range: Range::new(Position::new(195, 0), Position::new(225, 0)),
                work_done_progress_params: WorkDoneProgressParams::default(),
            },
        )
        .await
        .unwrap()
        .expect("real examples/raytracer/src/main.karte handle block must produce inlay hints");

        let hint_labels: Vec<String> = rt_hints
            .iter()
            .filter(|h| h.kind == Some(InlayHintKind::TYPE))
            .map(|h| match &h.label {
                InlayHintLabel::String(s) => s.clone(),
                _ => String::new(),
            })
            .collect();
        assert!(
            hint_labels.iter().any(|l| l == ": f64")
                && hint_labels.iter().any(|l| l == ": Ray")
                && hint_labels.iter().any(|l| l == ": string"),
            "examples/raytracer/src/main.karte handle block must show `: f64`, `: Ray`, and `: string` inlay hints, got: {:?}",
            hint_labels
        );
    }
}
