//! MIR 泛型单态化（Monomorphization）
//!
//! 对两类泛型构造执行确定性单态化，使后续 LIR 与 JIT 生成精确布局和机器码：
//! 1. **泛型结构体**（如 `struct Pair<T, U> { first: T, second: U }` 实例化为 `Pair<Point, number>`）：
//!    - 生成确定性名称 `Pair__Point__number` 并在 `MirProgram.struct_types` 中注册具体字段类型
//!      （使 LIR 正确识别嵌套结构体字段 `struct_type_name: Some("Point")`）。
//!    - 重写对应的 `Value::Struct`、`OperandType::Struct` 与 `Type::Struct` 引用。
//! 2. **泛型函数**（如 `fn id<T>(x: T) -> T` 在同一程序中被 `id(42)` 与 `id(true)` 调用）：
//!    - 根据调用点的实参具体类型生成特化副本（如 `id__number`、`id__bool`），
//!      替换函数体中的类型标注与浮点/结构体二元运算 `OperandType`。
//!    - 通过工作表递归单态化泛型函数之间的传递调用。

use crate::{
    MirFunction, MirProgram, MirStructField, MirStructType, OperandType, Statement, Terminator,
    Value,
};
use karte_hir::types::{FloatKind, StructField as HirStructField, Type};
use std::collections::{HashMap, HashSet, VecDeque};

/// 将具体 HIR 类型编码为合法且确定性的符号后缀（用于单态化名称）
pub fn mangle_type(ty: &Type) -> String {
    match ty {
        Type::Number => "number".to_string(),
        Type::Int(k) => format!("{:?}", k).to_lowercase(),
        Type::Float(FloatKind::F32) => "f32".to_string(),
        Type::Float(FloatKind::F64) => "f64".to_string(),
        Type::Bool => "bool".to_string(),
        Type::String => "string".to_string(),
        Type::Unit => "unit".to_string(),
        Type::Never => "never".to_string(),
        Type::Struct { name, fields } => {
            if fields.is_empty() {
                sanitize_ident(name)
            } else {
                // 若字段类型包含非泛型具体类型，仅当与模板不同或嵌套时仍保留名；
                // 使用基础名避免无限递归
                sanitize_ident(name)
            }
        }
        Type::Reference { inner } => format!("ref_{}", mangle_type(inner)),
        Type::Array { element, .. } => format!("arr_{}", mangle_type(element)),
        Type::Tuple(elements) => {
            let parts: Vec<String> = elements.iter().map(mangle_type).collect();
            format!("tup_{}", parts.join("_"))
        }
        Type::Sum { name, .. } => sanitize_ident(name),
        Type::Function { .. } | Type::Closure { .. } => "fn".to_string(),
        Type::Var(v) => format!("v{}", v.0),
        Type::Unknown => "any".to_string(),
        _ => "other".to_string(),
    }
}

fn sanitize_ident(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// 判断类型是否为完全具体的（不含 `Unknown` 或未解析 `Var`）
fn is_concrete_type(ty: &Type) -> bool {
    match ty {
        Type::Unknown | Type::Var(_) => false,
        Type::Reference { inner } => is_concrete_type(inner),
        Type::Array { element, .. } => is_concrete_type(element),
        Type::Tuple(elements) => elements.iter().all(is_concrete_type),
        Type::Struct { fields, .. } => fields.iter().all(|f| is_concrete_type(&f.field_type)),
        _ => true,
    }
}

/// 从 `MirStructType` 字段判断该结构体定义是否是泛型模板（字段类型名未在已知基元或结构体中定义）
fn is_generic_struct_template(
    struct_def: &MirStructType,
    known_structs: &HashSet<String>,
) -> bool {
    struct_def.fields.iter().any(|f| {
        let ft = f.field_type.trim();
        !matches!(
            ft,
            "number"
                | "bool"
                | "string"
                | "()"
                | "unit"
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
        ) && !known_structs.contains(ft)
            && !ft.starts_with('&')
            && !ft.starts_with('[')
            && !ft.starts_with("fn")
            && !ft.starts_with('(')
    })
}

/// 从 `Value` 上提取其类型（如果已标注）
fn value_type<'a>(val: &'a Value, temp_types: &'a HashMap<usize, Type>) -> Option<Type> {
    match val {
        Value::Number { ty, .. } => Some(ty.clone().unwrap_or(Type::Number)),
        Value::Boolean { ty, .. } => Some(ty.clone().unwrap_or(Type::Bool)),
        Value::StringLiteral { ty, .. } => Some(ty.clone().unwrap_or(Type::String)),
        Value::Unit => Some(Type::Unit),
        Value::Temp { id, ty } => ty.clone().or_else(|| temp_types.get(&id.0).cloned()),
        Value::Variable { ty, .. }
        | Value::Constructor { ty, .. }
        | Value::QualifiedConstructor { ty, .. }
        | Value::Struct { ty, .. }
        | Value::Function { ty, .. }
        | Value::Closure { ty, .. }
        | Value::Reference { ty, .. } => ty.clone(),
    }
}

fn collect_function_temp_types(func: &MirFunction) -> HashMap<usize, Type> {
    let mut map = HashMap::new();
    for block in func.basic_blocks.values() {
        for stmt in &block.statements {
            match stmt {
                Statement::Assign { target, source, .. } => {
                    if let Value::Temp { id, ty } = target {
                        if let Some(t) = ty.clone().or_else(|| value_type(source, &map)) {
                            map.insert(id.0, t);
                        }
                    }
                }
                Statement::BinaryOp {
                    target,
                    operand_type,
                    op,
                    ..
                } => {
                    if let Value::Temp { id, ty } = target {
                        let inferred = ty.clone().or_else(|| match operand_type {
                            Some(OperandType::Float64) => match op {
                                crate::BinaryOperator::Equal
                                | crate::BinaryOperator::NotEqual
                                | crate::BinaryOperator::LessThan
                                | crate::BinaryOperator::LessEqual
                                | crate::BinaryOperator::GreaterThan
                                | crate::BinaryOperator::GreaterEqual => Some(Type::Bool),
                                _ => Some(Type::Float(FloatKind::F64)),
                            },
                            Some(OperandType::Float32) => match op {
                                crate::BinaryOperator::Equal
                                | crate::BinaryOperator::NotEqual
                                | crate::BinaryOperator::LessThan
                                | crate::BinaryOperator::LessEqual
                                | crate::BinaryOperator::GreaterThan
                                | crate::BinaryOperator::GreaterEqual => Some(Type::Bool),
                                _ => Some(Type::Float(FloatKind::F32)),
                            },
                            _ => None,
                        });
                        if let Some(t) = inferred {
                            map.insert(id.0, t);
                        }
                    }
                }
                Statement::Call {
                    target: Some(Value::Temp { id, ty: Some(t) }),
                    ..
                }
                | Statement::TypeCast {
                    target: Value::Temp { id, ty: Some(t) },
                    ..
                }
                | Statement::FieldAccess {
                    target: Value::Temp { id, ty: Some(t) },
                    ..
                } => {
                    map.insert(id.0, t.clone());
                }
                _ => {}
            }
        }
    }
    map
}

fn format_concrete_field_type(ty: &Type) -> String {
    match ty {
        Type::Number => "number".to_string(),
        Type::Bool => "bool".to_string(),
        Type::String => "string".to_string(),
        Type::Unit => "()".to_string(),
        Type::Float(FloatKind::F32) => "f32".to_string(),
        Type::Float(FloatKind::F64) => "f64".to_string(),
        Type::Struct { name, .. } => name.clone(),
        other => other.to_string(),
    }
}

/// 阶段 1：对 `MirProgram` 中的泛型结构体实例化执行单态化
///
/// 例如 `struct Pair<T, U> { first: T, second: U }` 在实例化 `Pair { first: Point{..}, second: 10 }` 时，
/// 生成 `MirStructType { name: "Pair__Point__number", fields: [first: Point, second: number] }`
/// 并重写 `Value::Struct.name` 及相关类型引用。
fn monomorphize_generic_structs(program: &mut MirProgram) {
    let known_structs: HashSet<String> = program.struct_types.keys().cloned().collect();
    let generic_struct_names: HashSet<String> = program
        .struct_types
        .iter()
        .filter(|(_, def)| is_generic_struct_template(def, &known_structs))
        .map(|(name, _)| name.clone())
        .collect();

    if generic_struct_names.is_empty() {
        return;
    }

    let mut new_struct_types: HashMap<String, MirStructType> = HashMap::new();

    for func in program.functions.values_mut() {
        let temp_types = collect_function_temp_types(func);
        for block in func.basic_blocks.values_mut() {
            for stmt in &mut block.statements {
                rewrite_generic_struct_in_stmt(
                    stmt,
                    &generic_struct_names,
                    &program.struct_types,
                    &temp_types,
                    &mut new_struct_types,
                );
            }
        }
    }

    for (name, st) in new_struct_types {
        program.struct_types.insert(name, st);
    }
}

fn specialize_struct_value(
    val: &mut Value,
    generic_struct_names: &HashSet<String>,
    existing_structs: &HashMap<String, MirStructType>,
    temp_types: &HashMap<usize, Type>,
    new_struct_types: &mut HashMap<String, MirStructType>,
) {
    if let Value::Struct { name, fields, ty } = val {
        // 先递归处理嵌套字段值
        for field_val in fields.values_mut() {
            specialize_struct_value(
                field_val,
                generic_struct_names,
                existing_structs,
                temp_types,
                new_struct_types,
            );
        }

        if !generic_struct_names.contains(name.as_str()) {
            return;
        }

        let Some(template) = existing_structs.get(name.as_str()) else {
            return;
        };

        // 按模板字段顺序收集每个字段的具体类型
        let mut concrete_hir_fields = Vec::with_capacity(template.fields.len());
        let mut concrete_mir_fields = Vec::with_capacity(template.fields.len());
        let mut mangled_parts = Vec::with_capacity(template.fields.len());

        for tmpl_field in &template.fields {
            let field_ty = ty
                .as_ref()
                .and_then(|t| match t {
                    Type::Struct { fields: sf, .. } => sf
                        .iter()
                        .find(|f| f.name == tmpl_field.name)
                        .map(|f| f.field_type.clone()),
                    _ => None,
                })
                .or_else(|| {
                    fields
                        .get(&tmpl_field.name)
                        .and_then(|fv| value_type(fv, temp_types))
                })
                .unwrap_or(Type::Number);

            mangled_parts.push(mangle_type(&field_ty));
            concrete_mir_fields.push(MirStructField {
                name: tmpl_field.name.clone(),
                field_type: format_concrete_field_type(&field_ty),
            });
            concrete_hir_fields.push(HirStructField {
                name: tmpl_field.name.clone(),
                field_type: field_ty,
            });
        }

        let specialized_name = format!("{}__{}", name, mangled_parts.join("__"));
        new_struct_types
            .entry(specialized_name.clone())
            .or_insert_with(|| MirStructType {
                name: specialized_name.clone(),
                fields: concrete_mir_fields,
            });

        *name = specialized_name.clone();
        *ty = Some(Type::Struct {
            name: specialized_name,
            fields: concrete_hir_fields,
        });
    }
}

fn rewrite_generic_struct_in_stmt(
    stmt: &mut Statement,
    generic_struct_names: &HashSet<String>,
    existing_structs: &HashMap<String, MirStructType>,
    temp_types: &HashMap<usize, Type>,
    new_struct_types: &mut HashMap<String, MirStructType>,
) {
    match stmt {
        Statement::Assign { target, source, .. } => {
            specialize_struct_value(
                source,
                generic_struct_names,
                existing_structs,
                temp_types,
                new_struct_types,
            );
            if let Value::Struct {
                ty: Some(spec_ty), ..
            } = source
            {
                if let Value::Temp { ty, .. } = target {
                    *ty = Some(spec_ty.clone());
                }
            }
        }
        Statement::Store { value, .. } => {
            specialize_struct_value(
                value,
                generic_struct_names,
                existing_structs,
                temp_types,
                new_struct_types,
            );
        }
        Statement::Call { args, .. } => {
            for arg in args {
                specialize_struct_value(
                    arg,
                    generic_struct_names,
                    existing_structs,
                    temp_types,
                    new_struct_types,
                );
            }
        }
        _ => {}
    }
}

/// 收集泛型函数集合（显式 `fn foo<T>` 或签名含类型变量/泛型占位符的函数）
fn collect_generic_functions(program: &MirProgram) -> HashSet<String> {
    let mut generics = program.generic_functions.clone();
    let known_structs: HashSet<String> = program.struct_types.keys().cloned().collect();

    for (name, func) in &program.functions {
        if generics.contains(name) {
            continue;
        }
        let has_generic_param = func
            .param_types
            .iter()
            .any(|t| contains_type_var_or_param(t, &known_structs));
        let has_generic_ret = func
            .return_type
            .as_ref()
            .map(|t| contains_type_var_or_param(t, &known_structs))
            .unwrap_or(false);
        if has_generic_param || has_generic_ret {
            generics.insert(name.clone());
        }
    }
    generics
}

fn contains_type_var_or_param(ty: &Type, known_structs: &HashSet<String>) -> bool {
    match ty {
        Type::Var(_) => true,
        Type::Struct { name, fields } => {
            (fields.is_empty() && !known_structs.contains(name))
                || fields
                    .iter()
                    .any(|f| contains_type_var_or_param(&f.field_type, known_structs))
        }
        Type::Reference { inner } => contains_type_var_or_param(inner, known_structs),
        Type::Array { element, .. } => contains_type_var_or_param(element, known_structs),
        Type::Tuple(elements) => elements
            .iter()
            .any(|e| contains_type_var_or_param(e, known_structs)),
        _ => false,
    }
}

/// 将泛型函数克隆为具体类型的单态特化副本
fn instantiate_generic_function(
    template: &MirFunction,
    specialized_name: String,
    concrete_arg_types: &[Type],
) -> MirFunction {
    let mut cloned = template.clone();
    cloned.name = specialized_name;

    // 建立形参类型变量 -> 实参具体类型的替换映射
    let mut var_subst: HashMap<String, Type> = HashMap::new();
    for (param_ty, arg_ty) in template.param_types.iter().zip(concrete_arg_types.iter()) {
        bind_type_pattern(param_ty, arg_ty, &mut var_subst);
    }

    cloned.param_types = concrete_arg_types.to_vec();
    if let Some(ret_ty) = &template.return_type {
        cloned.return_type = Some(substitute_type(ret_ty, &var_subst));
    }

    // 在函数体内替换 Value 类型标注以及 BinaryOp OperandType
    for block in cloned.basic_blocks.values_mut() {
        for stmt in &mut block.statements {
            substitute_types_in_statement(stmt, &var_subst);
        }
        if let Some(term) = &mut block.terminator {
            substitute_types_in_terminator(term, &var_subst);
        }
    }

    cloned
}

fn bind_type_pattern(pattern: &Type, concrete: &Type, subst: &mut HashMap<String, Type>) {
    match pattern {
        Type::Var(v) => {
            subst.insert(format!("var#{}", v.0), concrete.clone());
        }
        Type::Struct { name, fields } if fields.is_empty() => {
            subst.insert(name.clone(), concrete.clone());
        }
        Type::Reference { inner: p_inner } => {
            if let Type::Reference { inner: c_inner } = concrete {
                bind_type_pattern(p_inner, c_inner, subst);
            }
        }
        Type::Array {
            element: p_elem, ..
        } => {
            if let Type::Array {
                element: c_elem, ..
            } = concrete
            {
                bind_type_pattern(p_elem, c_elem, subst);
            }
        }
        Type::Tuple(p_elems) => {
            if let Type::Tuple(c_elems) = concrete {
                for (p, c) in p_elems.iter().zip(c_elems.iter()) {
                    bind_type_pattern(p, c, subst);
                }
            }
        }
        _ => {}
    }
}

fn substitute_type(ty: &Type, subst: &HashMap<String, Type>) -> Type {
    match ty {
        Type::Var(v) => subst
            .get(&format!("var#{}", v.0))
            .cloned()
            .unwrap_or_else(|| ty.clone()),
        Type::Struct { name, fields } if fields.is_empty() => {
            subst.get(name).cloned().unwrap_or_else(|| ty.clone())
        }
        Type::Struct { name, fields } => Type::Struct {
            name: name.clone(),
            fields: fields
                .iter()
                .map(|f| HirStructField {
                    name: f.name.clone(),
                    field_type: substitute_type(&f.field_type, subst),
                })
                .collect(),
        },
        Type::Reference { inner } => Type::Reference {
            inner: Box::new(substitute_type(inner, subst)),
        },
        Type::Array { element } => Type::Array {
            element: Box::new(substitute_type(element, subst)),
        },
        Type::Tuple(elements) => {
            Type::Tuple(elements.iter().map(|e| substitute_type(e, subst)).collect())
        }
        other => other.clone(),
    }
}

fn substitute_type_in_value(val: &mut Value, subst: &HashMap<String, Type>) {
    match val {
        Value::Variable { ty, .. }
        | Value::Number { ty, .. }
        | Value::Boolean { ty, .. }
        | Value::StringLiteral { ty, .. }
        | Value::Temp { ty, .. }
        | Value::Function { ty, .. } => {
            if let Some(t) = ty.as_mut() {
                *t = substitute_type(t, subst);
            }
        }
        Value::Constructor { args, ty, .. } | Value::QualifiedConstructor { args, ty, .. } => {
            for a in args {
                substitute_type_in_value(a, subst);
            }
            if let Some(t) = ty.as_mut() {
                *t = substitute_type(t, subst);
            }
        }
        Value::Struct { fields, ty, .. } => {
            for v in fields.values_mut() {
                substitute_type_in_value(v, subst);
            }
            if let Some(t) = ty.as_mut() {
                *t = substitute_type(t, subst);
            }
        }
        Value::Closure {
            captured_values,
            ty,
            ..
        } => {
            for v in captured_values {
                substitute_type_in_value(v, subst);
            }
            if let Some(t) = ty.as_mut() {
                *t = substitute_type(t, subst);
            }
        }
        Value::Reference { value, ty } => {
            substitute_type_in_value(value, subst);
            if let Some(t) = ty.as_mut() {
                *t = substitute_type(t, subst);
            }
        }
        Value::Unit => {}
    }
}

fn substitute_types_in_statement(stmt: &mut Statement, subst: &HashMap<String, Type>) {
    match stmt {
        Statement::Assign { target, source, .. } => {
            substitute_type_in_value(target, subst);
            substitute_type_in_value(source, subst);
        }
        Statement::BinaryOp {
            target,
            left,
            right,
            operand_type,
            ..
        } => {
            substitute_type_in_value(target, subst);
            substitute_type_in_value(left, subst);
            substitute_type_in_value(right, subst);
            if operand_type.is_none() {
                let empty = HashMap::new();
                if let Some(lt) = value_type(left, &empty) {
                    match lt {
                        Type::Float(FloatKind::F64) => *operand_type = Some(OperandType::Float64),
                        Type::Float(FloatKind::F32) => *operand_type = Some(OperandType::Float32),
                        Type::Struct { name, fields } => {
                            *operand_type = Some(OperandType::Struct {
                                name,
                                field_count: fields.len(),
                            })
                        }
                        _ => {}
                    }
                }
            }
        }
        Statement::UnaryOp {
            target, operand, ..
        } => {
            substitute_type_in_value(target, subst);
            substitute_type_in_value(operand, subst);
        }
        Statement::TypeCast { target, source, .. } => {
            substitute_type_in_value(target, subst);
            substitute_type_in_value(source, subst);
        }
        Statement::Call {
            target,
            function,
            args,
            ..
        } => {
            if let Some(t) = target {
                substitute_type_in_value(t, subst);
            }
            substitute_type_in_value(function, subst);
            for a in args {
                substitute_type_in_value(a, subst);
            }
        }
        Statement::Store { target, value, .. } => {
            substitute_type_in_value(target, subst);
            substitute_type_in_value(value, subst);
        }
        Statement::FieldAccess { target, object, .. } => {
            substitute_type_in_value(target, subst);
            substitute_type_in_value(object, subst);
        }
        Statement::Dereference {
            target, reference, ..
        } => {
            substitute_type_in_value(target, subst);
            substitute_type_in_value(reference, subst);
        }
        Statement::Phi {
            target, incoming, ..
        } => {
            substitute_type_in_value(target, subst);
            for (_, v) in incoming {
                substitute_type_in_value(v, subst);
            }
        }
        _ => {}
    }
}

fn substitute_types_in_terminator(term: &mut Terminator, subst: &HashMap<String, Type>) {
    match term {
        Terminator::Branch { condition, .. } => substitute_type_in_value(condition, subst),
        Terminator::Return { value: Some(v), .. } => substitute_type_in_value(v, subst),
        Terminator::Match { value, .. } => substitute_type_in_value(value, subst),
        _ => {}
    }
}

/// 对整个 `MirProgram` 执行泛型结构体与泛型函数单态化。
///
/// - 对所有泛型结构体实例（如 `Pair<Point, number>`）生成具体 `MirStructType` 布局。
/// - 对所有指向泛型函数的调用点按实参具体类型生成特化副本（如 `id__number`、`id__bool`），
///   并重写调用目标；保留未特化的模板名以兼容动态/未标注调用。
pub fn monomorphize_mir_program(program: &mut MirProgram) {
    // 1. 先单态化泛型结构体，使函数调用实参携带具体单态结构体名
    monomorphize_generic_structs(program);

    // 2. 识别泛型函数模板
    let generic_names = collect_generic_functions(program);
    if generic_names.is_empty() {
        return;
    }

    // 用工作表驱动所有函数中的泛型调用点重写与按需实例化
    let mut worklist: VecDeque<String> = program
        .functions
        .keys()
        .filter(|name| !generic_names.contains(*name))
        .cloned()
        .collect();
    let mut processed: HashSet<String> = HashSet::new();
    let mut specialized_created: HashSet<String> = HashSet::new();

    while let Some(fn_name) = worklist.pop_front() {
        if !processed.insert(fn_name.clone()) {
            continue;
        }

        let Some(mut func) = program.functions.remove(&fn_name) else {
            continue;
        };
        let temp_types = collect_function_temp_types(&func);
        let mut pending_instantiations: Vec<(String, String, Vec<Type>)> = Vec::new();

        for block in func.basic_blocks.values_mut() {
            for stmt in &mut block.statements {
                if let Statement::Call {
                    function: Value::Function { name: callee, .. },
                    args,
                    ..
                } = stmt
                {
                    if !generic_names.contains(callee.as_str()) {
                        continue;
                    }
                    let arg_types: Vec<Type> = args
                        .iter()
                        .map(|a| value_type(a, &temp_types).unwrap_or(Type::Unknown))
                        .collect();

                    // 只有实参类型全部具体时才执行特化
                    if arg_types.is_empty() || !arg_types.iter().all(is_concrete_type) {
                        continue;
                    }

                    let suffix = arg_types
                        .iter()
                        .map(mangle_type)
                        .collect::<Vec<_>>()
                        .join("__");
                    let specialized_name = format!("{}__{}", callee, suffix);

                    if !specialized_created.contains(&specialized_name)
                        && !program.functions.contains_key(&specialized_name)
                    {
                        pending_instantiations.push((
                            callee.clone(),
                            specialized_name.clone(),
                            arg_types,
                        ));
                        specialized_created.insert(specialized_name.clone());
                    }

                    *callee = specialized_name;
                }
            }
        }

        program.functions.insert(fn_name, func);

        for (template_name, spec_name, concrete_args) in pending_instantiations {
            if let Some(template_fn) = program.functions.get(&template_name).cloned() {
                let spec_fn =
                    instantiate_generic_function(&template_fn, spec_name.clone(), &concrete_args);
                program.functions.insert(spec_name.clone(), spec_fn);
                if let Some(orig_sym) = program.function_symbol(&template_name).map(str::to_string)
                {
                    let spec_sym = if let Some((prefix, _)) = orig_sym.rsplit_once("::") {
                        format!("{}::{}", prefix, spec_name)
                    } else {
                        spec_name.clone()
                    };
                    program.set_function_symbol(&spec_name, spec_sym);
                }
                worklist.push_back(spec_name);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{verify_mir_program, BasicBlockId, TempId};
    use karte_diagnostics::Span;
    use std::collections::BTreeMap;

    #[test]
    fn monomorphizes_generic_identity_for_number_and_bool() {
        let mut prog = MirProgram::new();

        // fn id<T>(x: T) -> T { x }
        let mut id_fn = MirFunction::new("id".to_string(), vec!["x".to_string()]);
        id_fn.param_types = vec![Type::Var(karte_hir::types::TypeVar(0))];
        id_fn.return_type = Some(Type::Var(karte_hir::types::TypeVar(0)));
        id_fn
            .get_block_mut(BasicBlockId(0))
            .unwrap()
            .set_terminator(Terminator::Return {
                value: Some(Value::Variable {
                    name: "x".to_string(),
                    ty: Some(Type::Var(karte_hir::types::TypeVar(0))),
                }),
                span: Span::dummy(),
            });
        prog.add_function(id_fn);
        prog.generic_functions.insert("id".to_string());

        // fn main() { let a = id(42); let b = id(true); a }
        let mut main_fn = MirFunction::new("main".to_string(), vec![]);
        let t0 = Value::Temp {
            id: TempId(0),
            ty: Some(Type::Number),
        };
        let t1 = Value::Temp {
            id: TempId(1),
            ty: Some(Type::Bool),
        };
        let bb0 = main_fn.get_block_mut(BasicBlockId(0)).unwrap();
        bb0.add_statement(Statement::Call {
            target: Some(t0.clone()),
            function: Value::Function {
                name: "id".to_string(),
                ty: None,
            },
            args: vec![Value::Number {
                value: 42,
                ty: Some(Type::Number),
            }],
            span: Span::dummy(),
        });
        bb0.add_statement(Statement::Call {
            target: Some(t1),
            function: Value::Function {
                name: "id".to_string(),
                ty: None,
            },
            args: vec![Value::Boolean {
                value: true,
                ty: Some(Type::Bool),
            }],
            span: Span::dummy(),
        });
        bb0.set_terminator(Terminator::Return {
            value: Some(t0),
            span: Span::dummy(),
        });
        prog.add_function(main_fn);
        prog.set_main("main".to_string());

        monomorphize_mir_program(&mut prog);

        assert!(prog.functions.contains_key("id__number"));
        assert!(prog.functions.contains_key("id__bool"));
        assert_eq!(prog.functions["id__number"].param_types, vec![Type::Number]);
        assert_eq!(prog.functions["id__bool"].param_types, vec![Type::Bool]);

        let main_stmts = &prog.functions["main"].basic_blocks[&BasicBlockId(0)].statements;
        assert!(matches!(
            &main_stmts[0],
            Statement::Call {
                function: Value::Function { name, .. },
                ..
            } if name == "id__number"
        ));
        assert!(matches!(
            &main_stmts[1],
            Statement::Call {
                function: Value::Function { name, .. },
                ..
            } if name == "id__bool"
        ));
        assert_eq!(verify_mir_program(&prog), Ok(()));
    }

    #[test]
    fn monomorphizes_generic_struct_pair_with_nested_struct() {
        let mut prog = MirProgram::new();
        prog.add_struct_type(MirStructType {
            name: "Point".to_string(),
            fields: vec![
                MirStructField {
                    name: "x".to_string(),
                    field_type: "number".to_string(),
                },
                MirStructField {
                    name: "y".to_string(),
                    field_type: "number".to_string(),
                },
            ],
        });
        prog.add_struct_type(MirStructType {
            name: "Pair".to_string(),
            fields: vec![
                MirStructField {
                    name: "first".to_string(),
                    field_type: "T".to_string(),
                },
                MirStructField {
                    name: "second".to_string(),
                    field_type: "U".to_string(),
                },
            ],
        });

        let point_ty = Type::Struct {
            name: "Point".to_string(),
            fields: vec![
                HirStructField {
                    name: "x".to_string(),
                    field_type: Type::Number,
                },
                HirStructField {
                    name: "y".to_string(),
                    field_type: Type::Number,
                },
            ],
        };

        let mut main_fn = MirFunction::new("main".to_string(), vec![]);
        let p_temp = Value::Temp {
            id: TempId(0),
            ty: Some(point_ty.clone()),
        };
        let pair_temp = Value::Temp {
            id: TempId(1),
            ty: None,
        };
        let mut pair_fields = BTreeMap::new();
        pair_fields.insert("first".to_string(), p_temp.clone());
        pair_fields.insert(
            "second".to_string(),
            Value::Number {
                value: 10,
                ty: Some(Type::Number),
            },
        );
        let bb0 = main_fn.get_block_mut(BasicBlockId(0)).unwrap();
        bb0.add_statement(Statement::Assign {
            target: pair_temp.clone(),
            source: Value::Struct {
                name: "Pair".to_string(),
                fields: pair_fields,
                ty: Some(Type::Struct {
                    name: "Pair".to_string(),
                    fields: vec![
                        HirStructField {
                            name: "first".to_string(),
                            field_type: point_ty,
                        },
                        HirStructField {
                            name: "second".to_string(),
                            field_type: Type::Number,
                        },
                    ],
                }),
            },
            span: Span::dummy(),
        });
        bb0.set_terminator(Terminator::Return {
            value: Some(pair_temp),
            span: Span::dummy(),
        });
        prog.add_function(main_fn);
        prog.set_main("main".to_string());

        monomorphize_mir_program(&mut prog);

        let spec_pair = prog
            .get_struct_type("Pair__Point__number")
            .expect("Pair__Point__number must be registered");
        assert_eq!(spec_pair.fields[0].field_type, "Point");
        assert_eq!(spec_pair.fields[1].field_type, "number");
        assert_eq!(verify_mir_program(&prog), Ok(()));
    }
}
