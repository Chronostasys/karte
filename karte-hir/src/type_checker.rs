use crate::ast::{
    BinaryOperator, EffectOperationDef, Expr, ExprId, ExprIdIndex, FieldDef, Statement,
    UnaryOperator,
};
use crate::effects::{
    check_one_shot_linearity, is_tail_resumptive, EffectError, EffectId, EffectRow,
    EffectRowUnifier, HandlerAnalysis, HandlerArmAnalysis, RowVarId,
};
use crate::errors::TypeCheckError;
use crate::types::{FloatKind, IntKind, Type, TypeScheme, TypeValue, TypeVar};
use ena::unify::InPlaceUnificationTable;
use karte_diagnostics::DiagnosticBag;
use std::collections::{BTreeSet, HashMap, HashSet};

/// 类型环境 - 存储变量的类型信息
type TypeEnvironment = HashMap<String, Type>;

/// 约束条件
#[derive(Debug, Clone)]
pub struct Constraint {
    pub left: Type,
    pub right: Type,
    pub span: karte_diagnostics::Span,
    /// 约束的上下文描述（用于改进错误消息）
    pub context: Option<String>,
}

/// 延迟效应传播约束：要求被调用函数的效应行 `callee` 被调用者环境 `ambient` 所允许
#[derive(Debug, Clone)]
struct EffectConstraint {
    ambient: EffectRow,
    callee: EffectRow,
    span: karte_diagnostics::Span,
}

/// 已声明的效应信息（操作名 -> 参数类型与返回类型）
#[derive(Debug, Clone)]
struct EffectDefInfo {
    operations: HashMap<String, EffectOpSignature>,
}

#[derive(Debug, Clone)]
struct EffectOpSignature {
    param_types: Vec<Type>,
    return_type: Type,
}

/// 当前效应处理器分支中的 `resume` 类型上下文
#[derive(Debug, Clone)]
enum ResumeContext {
    /// 结构化 handle 分支：`resume(val)` 接收操作返回类型，返回处理器结果类型
    Structured {
        expected_arg_type: Type,
        result_type: Type,
    },
    /// 遗留 `handle tag(param) { handler } in body` 过渡兼容
    Legacy,
}

/// 模块上下文：携带 module/import 元信息
#[derive(Debug, Clone, Default)]
pub struct ModuleContext {
    pub module_name: Option<String>,
    pub imports: Vec<ImportBinding>,
    pub dependency_interfaces: HashMap<String, ExternalModuleInterface>,
}

impl ModuleContext {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_import_symbol(&mut self, module_path: Vec<String>, symbol: String, alias: String) {
        self.imports.push(ImportBinding {
            module_path,
            symbol,
            alias,
        });
    }

    pub fn set_dependency_interfaces(
        &mut self,
        interfaces: HashMap<String, ExternalModuleInterface>,
    ) {
        self.dependency_interfaces = interfaces;
    }

    pub fn dependency_interfaces(&self) -> &HashMap<String, ExternalModuleInterface> {
        &self.dependency_interfaces
    }
}

/// 单个 import 绑定信息
#[derive(Debug, Clone)]
pub struct ImportBinding {
    pub module_path: Vec<String>,
    pub symbol: String,
    pub alias: String,
}

#[derive(Debug, Clone, Default)]
pub struct ExternalModuleInterface {
    pub functions: HashMap<String, ExternalFunctionSignature>,
    pub structs: HashMap<String, ExternalStructSignature>,
}

#[derive(Debug, Clone)]
pub struct ExternalFunctionSignature {
    pub name: String,
    pub params: usize,
}

#[derive(Debug, Clone)]
pub struct ExternalStructSignature {
    pub name: String,
    pub fields: Vec<ExternalStructField>,
}

#[derive(Debug, Clone)]
pub struct ExternalStructField {
    pub name: String,
    pub ty: String,
}

/// 改进的类型检查器，支持类型推断
pub struct TypeChecker {
    diagnostics: DiagnosticBag,
    unification_table: InPlaceUnificationTable<TypeVar>,
    next_type_var: u32,
    constraints: Vec<Constraint>,
    custom_types: HashMap<String, Type>, // 存储自定义类型
    /// 存储泛型类型定义模板（带类型参数的 struct/enum 定义）
    /// key = 类型名（如 "Pair"），value = (type_params, 模板类型)
    generic_type_defs: HashMap<String, GenericTypeDef>,
    module_context: ModuleContext,
    function_signatures: HashMap<String, FunctionSignature>, // 缓存函数签名，避免重复解析
    /// 存储Lambda表达式的推断类型（保持向后兼容）
    lambda_types: HashMap<*const Expr, Type>,
    /// 存储所有表达式的推断类型（兼容桥：用于尚未迁移到 ExprId 的 MIR lowering）
    expr_types: HashMap<*const Expr, Type>,
    /// 稳定确定性 AST ExprId 索引表
    expr_id_index: ExprIdIndex,
    /// 按稳定 ExprId 键索引的表达式类型表（主表）
    expr_types_by_id: HashMap<ExprId, Type>,
    /// 泛型函数的类型方案（TypeScheme），用于 let-polymorphism 与效应行多态
    function_schemes: HashMap<String, TypeScheme>,
    /// 追踪重复函数定义的 span（与 primary 不同），用于 infer_stmt 阶段报告错误
    duplicate_function_spans: HashSet<(usize, usize)>,
    /// 追踪已在 hoisting pass 中处理过的函数 span，用于区分重复定义与二次遍历
    primary_function_spans: HashSet<(usize, usize)>,
    /// 未使用变量/函数警告追踪：记录定义的变量 (span.start, span.end) -> name
    defined_locals: Vec<HashMap<(usize, usize), String>>,
    /// 记录已使用的定义 span
    used_definitions: HashSet<(usize, usize)>,
    /// 当前所处的循环嵌套深度（用于校验 break / continue 必须在循环内）
    loop_depth: usize,
    /// 当前所在函数/闭包的期望返回类型栈（用于校验 return 表达式类型）
    return_type_stack: Vec<Type>,
    /// 当前块的嵌套深度（0 表示顶层程序块，>0 表示嵌套块）
    block_depth: usize,
    /// 已声明的代数效应表：效应名 -> 操作签名集合
    effect_defs: HashMap<String, EffectDefInfo>,
    /// Rémy/Leijen 风格效应行统一化器
    effect_unifier: EffectRowUnifier,
    /// 延迟求解的效应传播约束队列
    effect_constraints: Vec<EffectConstraint>,
    /// 当前词法/函数体的环境效应行栈
    ambient_effect_stack: Vec<EffectRow>,
    /// 当前效应处理器分支的 resume 上下文栈
    resume_stack: Vec<ResumeContext>,
    /// 按稳定 ExprId 记录每个 `handle` 表达式的静态分析（尾恢复、one-shot 计数等）
    handler_analyses: HashMap<ExprId, HandlerAnalysis>,
    /// 当前活跃的显式泛型类型参数作用域栈（如 `fn id<T>(x: T) -> T` 中的 `T`）
    active_type_params: Vec<HashMap<String, Type>>,
    /// 记录所有 `let` / `let mut` 绑定的推断类型（供 LSP Inlay Hints 使用）
    let_bindings: Vec<LetBindingInfo>,
    /// 记录所有结构化 `handle` 处理器分支参数的推断类型：(arm.span.start, arm.span.end) -> [(param_name, Type)]
    handler_arm_param_types: HashMap<(usize, usize), Vec<(String, Type)>>,
    /// 记录所有结构化 `handle` 返回子句 `return(v)` 参数的推断类型：(rc.span.start, rc.span.end) -> (param_name, Type)
    handler_return_param_types: HashMap<(usize, usize), (String, Type)>,
    /// 记录所有 Lambda 参数的推断类型：(param.span.start, param.span.end) -> Type
    lambda_param_types: HashMap<(usize, usize), Type>,
    /// 延迟到约束求解之后执行的 `match` 穷尽性/冗余性检查队列（确保 `Type::Var` 与前向调用均已解析）
    pending_exhaustiveness_checks: Vec<PendingExhaustivenessCheck>,
}

/// 延迟执行的模式匹配穷尽性检查项
#[derive(Debug, Clone)]
struct PendingExhaustivenessCheck {
    scrutinee_type: Type,
    patterns: Vec<crate::ast::Pattern>,
    has_guard: Vec<bool>,
    span: karte_diagnostics::Span,
}

/// 单个 `let` / `let mut` 绑定的推断类型信息（供 LSP Inlay Hints / Hover 使用）
#[derive(Debug, Clone)]
pub struct LetBindingInfo {
    pub name: String,
    /// `let` 语句的源码 span
    pub span: karte_diagnostics::Span,
    /// 推断并替换后的具体类型
    pub inferred_type: Type,
    /// 源码中是否已显式编写 `: Type` 标注
    pub has_explicit_annotation: bool,
}

/// 泛型类型定义模板
#[derive(Debug, Clone)]
struct GenericTypeDef {
    /// 类型参数名称列表，如 ["T", "E"]
    type_params: Vec<String>,
    /// 模板类型（字段/变体中使用 Type::Var 作为类型参数占位符）
    template: Type,
}

/// 函数签名，包含参数类型、返回类型、效应行以及源码显式标注标记
#[derive(Debug, Clone)]
pub struct FunctionSignature {
    pub param_types: Vec<Type>,
    pub return_type: Type,
    pub effects: EffectRow,
    /// 是否有显式的返回类型标注
    pub has_explicit_return_type: bool,
    /// 是否有显式的 `with ...` 效应行标注
    pub has_explicit_effects: bool,
    /// 是否为 GPU `kernel fn`（必须保持纯效应行 `<>`）
    pub is_kernel: bool,
    /// 是否为 `pub fn`
    pub is_pub: bool,
    /// 显式泛型类型参数名 -> 对应的 TypeVar
    pub(crate) type_param_vars: HashMap<String, Type>,
}

impl Default for TypeChecker {
    fn default() -> Self {
        Self::new()
    }
}

impl TypeChecker {
    pub fn new() -> Self {
        Self {
            diagnostics: DiagnosticBag::new(),
            unification_table: InPlaceUnificationTable::new(),
            next_type_var: 0,
            constraints: Vec::new(),
            custom_types: HashMap::new(),
            generic_type_defs: HashMap::new(),
            module_context: ModuleContext::default(),
            function_signatures: HashMap::new(),
            lambda_types: HashMap::new(),
            expr_types: HashMap::new(),
            expr_id_index: ExprIdIndex::new(),
            expr_types_by_id: HashMap::new(),
            function_schemes: HashMap::new(),
            duplicate_function_spans: HashSet::new(),
            primary_function_spans: HashSet::new(),
            defined_locals: vec![HashMap::new()],
            used_definitions: HashSet::new(),
            loop_depth: 0,
            return_type_stack: Vec::new(),
            block_depth: 0,
            effect_defs: HashMap::new(),
            effect_unifier: EffectRowUnifier::new(),
            effect_constraints: Vec::new(),
            ambient_effect_stack: Vec::new(),
            resume_stack: Vec::new(),
            handler_analyses: HashMap::new(),
            active_type_params: Vec::new(),
            let_bindings: Vec::new(),
            handler_arm_param_types: HashMap::new(),
            handler_return_param_types: HashMap::new(),
            lambda_param_types: HashMap::new(),
            pending_exhaustiveness_checks: Vec::new(),
        }
    }

    /// 获取所有表达式的类型映射，转换为usize键
    /// 注意：方法名保持为get_lambda_types以保持向后兼容，但实际返回所有表达式类型
    pub fn get_lambda_types(&self) -> HashMap<usize, Type> {
        self.expr_types
            .iter()
            .map(|(expr_ptr, ty)| (*expr_ptr as usize, ty.clone()))
            .collect()
    }

    /// 获取表达式的稳定 `ExprId`
    pub fn get_expr_id(&self, expr: &Expr) -> Option<ExprId> {
        self.expr_id_index.id_of(expr)
    }

    /// 按稳定 `ExprId` 查询表达式推断类型
    pub fn get_expr_type_by_id(&self, id: ExprId) -> Option<&Type> {
        self.expr_types_by_id.get(&id)
    }

    /// 获取按稳定 `ExprId` 索引的完整表达式类型表
    pub fn get_expr_types_by_id(&self) -> &HashMap<ExprId, Type> {
        &self.expr_types_by_id
    }

    /// 获取确定性 `ExprId` 索引表
    pub fn expr_id_index(&self) -> &ExprIdIndex {
        &self.expr_id_index
    }

    /// 获取指定 `handle` 表达式的静态效应处理分析结果（尾恢复标记等）
    pub fn get_handler_analysis(&self, id: ExprId) -> Option<&HandlerAnalysis> {
        self.handler_analyses.get(&id)
    }

    /// 获取所有 `handle` 表达式的静态效应处理分析结果
    pub fn get_all_handler_analyses(&self) -> &HashMap<ExprId, HandlerAnalysis> {
        &self.handler_analyses
    }

    /// 查询函数的解析后效应行
    pub fn get_function_effects(&self, name: &str) -> Option<EffectRow> {
        self.function_signatures
            .get(name)
            .map(|sig| self.effect_unifier.resolve(&sig.effects))
    }

    /// 查询函数的完整签名信息（含推断返回类型、效应行及显式标注标记）
    pub fn get_function_signature(&self, name: &str) -> Option<&FunctionSignature> {
        self.function_signatures.get(name)
    }

    /// 获取所有 `let` / `let mut` 绑定的推断类型列表
    pub fn get_let_bindings(&self) -> &[LetBindingInfo] {
        &self.let_bindings
    }

    /// 生成新的类型变量
    fn fresh_type_var(&mut self) -> TypeVar {
        let var = TypeVar(self.next_type_var);
        self.next_type_var += 1;
        self.unification_table.new_key(TypeValue(None));
        var
    }

    /// 记录变量定义
    fn define_local(&mut self, name: &str, span: karte_diagnostics::Span) {
        if let Some(scope) = self.defined_locals.last_mut() {
            scope.insert((span.start, span.end), name.to_string());
        }
    }

    /// 记录变量使用（通过变量名在所有作用域中查找）
    fn mark_used_by_name(&mut self, name: &str) {
        for scope in self.defined_locals.iter().rev() {
            for (span_key, var_name) in scope.iter() {
                if var_name == name {
                    self.used_definitions.insert(*span_key);
                    return;
                }
            }
        }
    }

    /// 调试用：打印当前 defined_locals 的状态
    #[allow(dead_code)]
    fn debug_print_locals(&self, context: &str) {
        eprintln!("[DEBUG defined_locals: {}]", context);
        for (i, scope) in self.defined_locals.iter().enumerate() {
            eprintln!("  scope[{}]: {:?}", i, scope);
        }
        eprintln!("  used: {:?}", self.used_definitions);
    }

    /// 描述类型不匹配的上下文
    fn describe_type_mismatch(&self, expected: &Type, found: &Type) -> Option<String> {
        match (expected, found) {
            (Type::Number, Type::String) => Some("算术运算需要 number 类型，但得到了 string".to_string()),
            (Type::String, Type::Number) => Some("期望 string 类型，但得到了 number".to_string()),
            (Type::Number, Type::Bool) => Some("期望 number 类型，但得到了 bool".to_string()),
            (Type::Bool, Type::Number) => Some("期望 bool 类型，但得到了 number".to_string()),
            (Type::Number, Type::Unit) => Some("期望 number 类型，但得到了空值 (())".to_string()),
            (Type::Function { .. }, Type::Number) => Some("期望函数类型，但得到了 number".to_string()),
            (Type::Function { .. }, Type::String) => Some("期望函数类型，但得到了 string".to_string()),
            (Type::Array { .. }, Type::Number) => Some("期望数组类型，但得到了 number".to_string()),
            (Type::Array { .. }, Type::String) => Some("期望数组类型，但得到了 string".to_string()),
            (Type::Sum { name, .. }, Type::Number) => Some(format!("期望 {} 类型，但得到了 number", name)),
            (Type::Sum { name, .. }, Type::String) => Some(format!("期望 {} 类型，但得到了 string", name)),
            (Type::Struct { name, .. }, Type::Number) => Some(format!("期望 struct {} 类型，但得到了 number", name)),
            _ => None,
        }
    }

    /// 从模式中提取变量定义
    fn define_pattern_locals(&mut self, pattern: &crate::ast::Pattern) {
        use crate::ast::Pattern;
        match pattern {
            Pattern::Variable { name, span } => {
                self.define_local(name, *span);
            }
            Pattern::Constructor { args, .. } => {
                for arg in args {
                    self.define_pattern_locals(arg);
                }
            }
            Pattern::QualifiedConstructor { args, .. } => {
                for arg in args {
                    self.define_pattern_locals(arg);
                }
            }
            Pattern::Struct { fields, .. } => {
                for field in fields {
                    self.define_pattern_locals(&field.pattern);
                }
            }
            Pattern::Tuple { elements, .. } => {
                for el in elements {
                    self.define_pattern_locals(el);
                }
            }
            Pattern::Binding { name, pattern, span } => {
                self.define_local(name, *span);
                self.define_pattern_locals(pattern);
            }
            _ => {}
        }
    }

    /// 进入新的作用域
    fn push_local_scope(&mut self) {
        self.defined_locals.push(HashMap::new());
    }

    /// 退出作用域，检查未使用的变量和函数并发出警告
    fn pop_local_scope(&mut self, suppress_warnings: bool) {
        if let Some(scope) = self.defined_locals.pop() {
            if !suppress_warnings {
                // 顶层作用域且当前文件为库模块（声明了 `module ...` 且无 `main` 入口）时，
                // 顶层函数供其他模块调用，不应误报 `未使用的函数`
                let is_top_level_scope = self.defined_locals.is_empty();
                let is_library_module = self.module_context.module_name.is_some()
                    && !self.function_signatures.contains_key("main");

                for (span_key, name) in &scope {
                    // 跳过以 _ 开头的变量（约定为 intentionally unused）
                    if name.starts_with('_') {
                        continue;
                    }
                    // 跳过 main 函数（入口点，不需要被使用）
                    if name == "main" {
                        continue;
                    }
                    if !self.used_definitions.contains(span_key) {
                        if let Some(sig) = self.function_signatures.get(name.as_str()) {
                            // `pub fn` 显式导出，或库模块顶层函数均不报“未使用的函数”
                            if sig.is_pub || (is_top_level_scope && is_library_module) {
                                continue;
                            }
                            // 未使用的函数，发出警告
                            self.diagnostics.diagnostics.push(
                                karte_diagnostics::Diagnostic::warning(
                                    format!("未使用的函数: `{}` (如果故意不使用，请添加下划线前缀: `_{}`)", name, name),
                                    karte_diagnostics::Span::new(span_key.0, span_key.1),
                                )
                            );
                        } else {
                            // 未使用的变量，发出警告
                            self.diagnostics.diagnostics.push(
                                karte_diagnostics::Diagnostic::warning(
                                    format!("未使用的变量: `{}` (如果故意不使用，请添加下划线前缀: `_{})", name, name),
                                    karte_diagnostics::Span::new(span_key.0, span_key.1),
                                )
                            );
                        }
                    }
                }
            }
        }
    }

    /// 计算两个字符串之间的编辑距离（Levenshtein distance）
    fn levenshtein(a: &str, b: &str) -> usize {
        let a_len = a.chars().count();
        let b_len = b.chars().count();
        if a_len == 0 { return b_len; }
        if b_len == 0 { return a_len; }

        let mut matrix = vec![vec![0; b_len + 1]; a_len + 1];
        for (i, row) in matrix.iter_mut().enumerate() {
            row[0] = i;
        }
        for j in 0..=b_len {
            matrix[0][j] = j;
        }

        for (i, ca) in a.chars().enumerate() {
            for (j, cb) in b.chars().enumerate() {
                let cost = if ca == cb { 0 } else { 1 };
                matrix[i + 1][j + 1] = (matrix[i][j + 1] + 1)
                    .min(matrix[i + 1][j] + 1)
                    .min(matrix[i][j] + cost);
            }
        }

        matrix[a_len][b_len]
    }

    /// 为未定义的变量名找到最相似的已定义变量名
    fn suggest_variable(&self, name: &str, env: &TypeEnvironment) -> Option<String> {
        let mut best: Option<(String, usize)> = None;
        let max_dist = (name.len() / 2).max(2); // 最大允许距离

        for var_name in env.keys() {
            // 跳过完全不同的长度
            if var_name.len().abs_diff(name.len()) > max_dist {
                continue;
            }
            let dist = Self::levenshtein(name, var_name);
            if dist <= max_dist {
                match &best {
                    None => best = Some((var_name.clone(), dist)),
                    Some((_, best_dist)) if dist < *best_dist => {
                        best = Some((var_name.clone(), dist));
                    }
                    _ => {}
                }
            }
        }

        // 也检查函数名
        for fn_name in self.function_signatures.keys() {
            if fn_name.len().abs_diff(name.len()) > max_dist {
                continue;
            }
            let dist = Self::levenshtein(name, fn_name);
            if dist <= max_dist {
                match &best {
                    None => best = Some((fn_name.clone(), dist)),
                    Some((_, best_dist)) if dist < *best_dist => {
                        best = Some((fn_name.clone(), dist));
                    }
                    _ => {}
                }
            }
        }

        best.map(|(name, _)| name)
    }

    /// 实例化类型方案：将 bound_vars 和 bound_row_vars 替换为新的类型变量与效应行变量
    /// 每次调用泛型/行多态函数时，生成一组新的类型变量与行变量
    fn instantiate(&mut self, scheme: &TypeScheme) -> Type {
        let mut ty = scheme.body.clone();
        if !scheme.bound_vars.is_empty() {
            let subst: HashMap<TypeVar, Type> = scheme
                .bound_vars
                .iter()
                .map(|var| (*var, Type::Var(self.fresh_type_var())))
                .collect();
            ty = ty.substitute(&subst);
        }
        if !scheme.bound_row_vars.is_empty() {
            let row_subst: HashMap<RowVarId, EffectRow> = scheme
                .bound_row_vars
                .iter()
                .map(|rv| (*rv, EffectRow::open(self.effect_unifier.fresh_row_var())))
                .collect();
            ty = ty.substitute_rows(&row_subst);
        }
        ty
    }

    /// 在当前环境效应行上记录一次具体效应触发
    fn emit_effect_to_ambient(&mut self, effect: EffectId, span: karte_diagnostics::Span) {
        if let Some(ambient) = self.ambient_effect_stack.last().cloned() {
            if let Err(err) = self.effect_unifier.require_effect(&ambient, effect) {
                self.add_error(TypeCheckError::EffectError { error: err, span });
            }
        }
    }

    /// 记录延迟效应传播约束：被调函数的效应行必须在调用者的环境效应行内被允许
    fn propagate_effects_to_ambient(
        &mut self,
        callee_effects: &EffectRow,
        span: karte_diagnostics::Span,
    ) {
        if callee_effects.is_pure() {
            return;
        }
        if let Some(ambient) = self.ambient_effect_stack.last().cloned() {
            self.effect_constraints.push(EffectConstraint {
                ambient,
                callee: callee_effects.clone(),
                span,
            });
        }
    }

    /// 求解所有延迟效应传播约束（在类型约束求解之后运行，确保参数中的行变量已统一）
    fn solve_effect_constraints(&mut self) {
        let eff_constraints = std::mem::take(&mut self.effect_constraints);
        for ec in eff_constraints {
            if let Err(err) = self
                .effect_unifier
                .propagate_call_effects(&ec.ambient, &ec.callee)
            {
                self.add_error(TypeCheckError::EffectError {
                    error: err,
                    span: ec.span,
                });
            }
        }
    }

    /// 将解析得到的函数签名中的具名行变量重映射为 TypeChecker 内的新鲜行变量
    fn freshen_parsed_row_vars_in_type(
        &mut self,
        ty: &Type,
        row_map: &mut HashMap<RowVarId, EffectRow>,
    ) -> Type {
        for rv in ty.free_row_vars() {
            row_map
                .entry(rv)
                .or_insert_with(|| EffectRow::open(self.effect_unifier.fresh_row_var()));
        }
        if row_map.is_empty() {
            ty.clone()
        } else {
            ty.substitute_rows(row_map)
        }
    }

    fn freshen_parsed_row_vars_in_row(
        &mut self,
        row: &EffectRow,
        row_map: &mut HashMap<RowVarId, EffectRow>,
    ) -> EffectRow {
        for rv in row.free_row_vars() {
            row_map
                .entry(rv)
                .or_insert_with(|| EffectRow::open(self.effect_unifier.fresh_row_var()));
        }
        if row_map.is_empty() {
            row.clone()
        } else {
            row.substitute_rows(row_map)
        }
    }

    /// 添加约束条件
    ///
    /// 一般来说，期望的类型在左边，实际的类型在右边
    fn add_constraint(&mut self, left: Type, right: Type, span: karte_diagnostics::Span) {
        self.constraints.push(Constraint { left, right, span, context: None });
    }

    /// 添加带上下文描述的约束条件
    fn add_constraint_with_context(
        &mut self,
        left: Type,
        right: Type,
        span: karte_diagnostics::Span,
        context: impl Into<String>,
    ) {
        self.constraints.push(Constraint { left, right, span, context: Some(context.into()) });
    }

    /// 统一两个类型
    fn unify(
        &mut self,
        t1: &Type,
        t2: &Type,
        span: karte_diagnostics::Span,
        orig_t1: &Type,
        orig_t2: &Type,
    ) -> Result<(), ()> {
        let mut visited = HashSet::new();
        self.unify_recursive(t1, t2, span, orig_t1, orig_t2, &mut visited)
    }

    fn unify_recursive(
        &mut self,
        t1: &Type,
        t2: &Type,
        span: karte_diagnostics::Span,
        orig_t1: &Type,
        orig_t2: &Type,
        visited: &mut HashSet<(String, String)>,
    ) -> Result<(), ()> {
        // 解析骨架占位符：将 Struct{name, fields: []} 替换为 custom_types 中的实际类型
        // 这对递归枚举至关重要（如 enum List { Nil, Cons(number, List) } 中 List 自引用）
        // 利用 visited 集合防止递归类型的无限循环
        let resolved_t1;
        let t1 = match t1 {
            Type::Struct { name, fields } if fields.is_empty() => {
                if let Some(resolved) = self.custom_types.get(name) {
                    resolved_t1 = resolved.clone();
                    &resolved_t1
                } else {
                    t1
                }
            }
            _ => t1,
        };
        let resolved_t2;
        let t2 = match t2 {
            Type::Struct { name, fields } if fields.is_empty() => {
                if let Some(resolved) = self.custom_types.get(name) {
                    resolved_t2 = resolved.clone();
                    &resolved_t2
                } else {
                    t2
                }
            }
            _ => t2,
        };

        match (t1, t2) {
            (Type::Number, Type::Number) => Ok(()),
            // Number 与具体整数类型兼容：number 字面量可以传递给 Int 类型参数
            (Type::Number, Type::Int(_)) | (Type::Int(_), Type::Number) => Ok(()),
            (Type::Unit, Type::Unit) => Ok(()),
            (Type::Bool, Type::Bool) => Ok(()),
            (Type::String, Type::String) => Ok(()),
            (Type::Int(k1), Type::Int(k2)) if k1 == k2 => Ok(()),
            (Type::Float(k1), Type::Float(k2)) if k1 == k2 => Ok(()),
            // 底类型 `never` 可以兼容任意期望类型（位于 Var 之前避免用 Never 污染类型变量）
            (_, Type::Never) => Ok(()),
            (Type::Array { element: e1 }, Type::Array { element: e2 }) => {
                self.unify_recursive(e1, e2, span, orig_t1, orig_t2, visited)
            }

            (Type::Var(v1), Type::Var(v2)) => {
                let r1 = self.unification_table.find(*v1);
                let r2 = self.unification_table.find(*v2);
                if r1 == r2 {
                    return Ok(());
                }
                let val1 = self.unification_table.probe_value(r1).0;
                let val2 = self.unification_table.probe_value(r2).0;
                match (val1, val2) {
                    (None, None) => {
                        self.unification_table
                            .unify_var_var(r1, r2)
                            .map_err(|_| ())?;
                        Ok(())
                    }
                    (Some(t1), None) => {
                        let resolved_t1 = self.apply_substitution(t1);
                        if resolved_t1.contains_var(&r2) {
                            self.add_error(TypeCheckError::InfiniteType {
                                var: r2,
                                ty: resolved_t1,
                                span,
                            });
                            return Err(());
                        }
                        self.unification_table
                            .unify_var_var(r1, r2)
                            .map_err(|_| ())?;
                        Ok(())
                    }
                    (None, Some(t2)) => {
                        let resolved_t2 = self.apply_substitution(t2);
                        if resolved_t2.contains_var(&r1) {
                            self.add_error(TypeCheckError::InfiniteType {
                                var: r1,
                                ty: resolved_t2,
                                span,
                            });
                            return Err(());
                        }
                        self.unification_table
                            .unify_var_var(r1, r2)
                            .map_err(|_| ())?;
                        Ok(())
                    }
                    (Some(t1), Some(t2)) => {
                        self.unify_recursive(&t1, &t2, span, orig_t1, orig_t2, visited)
                    }
                }
            }

            (Type::Var(var), ty) | (ty, Type::Var(var)) => {
                let root = self.unification_table.find(*var);
                let current_value = self.unification_table.probe_value(root);
                match &current_value.0 {
                    None => {
                        // 应用当前替换后再检查是否会产生无限类型，防止间接循环引用
                        let resolved_ty = self.apply_substitution(ty.clone());
                        if resolved_ty.contains_var(&root) {
                            self.add_error(TypeCheckError::InfiniteType {
                                var: root,
                                ty: resolved_ty,
                                span,
                            });
                            return Err(());
                        }
                        if let Err((expected, found)) = self
                            .unification_table
                            .unify_var_value(root, TypeValue(Some(ty.clone())))
                        {
                            self.add_error(TypeCheckError::TypeMismatch {
                                expected,
                                found,
                                span,
                                context: None,
                            });
                            return Err(());
                        }
                        Ok(())
                    }
                    Some(existing) => {
                        self.unify_recursive(existing, ty, span, orig_t1, orig_t2, visited)
                    }
                }
            }

            (
                Type::Function {
                    params: p1,
                    return_type: r1,
                    effects: e1,
                },
                Type::Function {
                    params: p2,
                    return_type: r2,
                    effects: e2,
                },
            ) => {
                if p1.len() != p2.len() {
                    self.add_error(TypeCheckError::ArityMismatch {
                        expected: p1.len(),
                        found: p2.len(),
                        span,
                    });
                    return Err(());
                }

                // 统一参数类型
                for (param1, param2) in p1.iter().zip(p2.iter()) {
                    self.unify_recursive(param1, param2, span, orig_t1, orig_t2, visited)?;
                }

                // 统一返回类型
                self.unify_recursive(r1, r2, span, orig_t1, orig_t2, visited)?;

                // 统一效应行（Rémy/Leijen 行统一化）
                if let Err(err) = self.effect_unifier.unify_rows(e1, e2) {
                    self.add_error(TypeCheckError::EffectError { error: err, span });
                    return Err(());
                }
                Ok(())
            }

            // Function 和 Closure 可以统一（它们在语义上是兼容的）
            (
                Type::Function {
                    params: p1,
                    return_type: r1,
                    effects: e1,
                },
                Type::Closure {
                    params: p2,
                    return_type: r2,
                    effects: e2,
                },
            )
            | (
                Type::Closure {
                    params: p1,
                    return_type: r1,
                    effects: e1,
                },
                Type::Function {
                    params: p2,
                    return_type: r2,
                    effects: e2,
                },
            )
            | (
                Type::Closure {
                    params: p1,
                    return_type: r1,
                    effects: e1,
                },
                Type::Closure {
                    params: p2,
                    return_type: r2,
                    effects: e2,
                },
            ) => {
                if p1.len() != p2.len() {
                    self.add_error(TypeCheckError::ArityMismatch {
                        expected: p1.len(),
                        found: p2.len(),
                        span,
                    });
                    return Err(());
                }

                // 统一参数类型
                for (param1, param2) in p1.iter().zip(p2.iter()) {
                    self.unify_recursive(param1, param2, span, orig_t1, orig_t2, visited)?;
                }

                // 统一返回类型
                self.unify_recursive(r1, r2, span, orig_t1, orig_t2, visited)?;

                // 统一效应行
                if let Err(err) = self.effect_unifier.unify_rows(e1, e2) {
                    self.add_error(TypeCheckError::EffectError { error: err, span });
                    return Err(());
                }
                Ok(())
            }

            (
                Type::Sum {
                    name: n1,
                    variants: v1,
                },
                Type::Sum {
                    name: n2,
                    variants: v2,
                },
            ) => {
                let key = if n1 < n2 {
                    (n1.clone(), n2.clone())
                } else {
                    (n2.clone(), n1.clone())
                };
                if visited.contains(&key) {
                    return Ok(());
                }

                if n1 == n2 && v1.len() == v2.len() {
                    visited.insert(key);
                    // 检查每个变体的名称和数据类型是否能够统一
                    let mut all_unified = true;
                    for (variant1, variant2) in v1.iter().zip(v2.iter()) {
                        if variant1.name != variant2.name {
                            all_unified = false;
                            break;
                        }
                        match (&variant1.data_types, &variant2.data_types) {
                            (v1, v2) if v1.is_empty() && v2.is_empty() => {
                                // 两个都没有数据类型，匹配
                            }
                            (v1, v2) if v1.len() == v2.len() => {
                                // 尝试统一每个对应位置的类型
                                for (t1, t2) in v1.iter().zip(v2.iter()) {
                                    if self
                                        .unify_recursive(t1, t2, span, orig_t1, orig_t2, visited)
                                        .is_err()
                                    {
                                        all_unified = false;
                                        break;
                                    }
                                }
                            }
                            _ => {
                                // 数据类型数量不匹配
                                all_unified = false;
                                break;
                            }
                        }
                    }

                    if all_unified {
                        Ok(())
                    } else {
                        let expected = self.apply_substitution(orig_t1.clone());
                        let found = self.apply_substitution(orig_t2.clone());
                        self.add_error(TypeCheckError::TypeMismatch {
                            expected,
                            found,
                            span,
                            context: None,
                        });
                        Err(())
                    }
                } else {
                    let expected = self.apply_substitution(orig_t1.clone());
                    let found = self.apply_substitution(orig_t2.clone());
                    let context = self.describe_type_mismatch(&expected, &found);
                    self.add_error(TypeCheckError::TypeMismatch {
                        expected,
                        found,
                        span,
                        context,
                    });
                    Err(())
                }
            }

            (Type::Reference { inner: i1 }, Type::Reference { inner: i2 }) => {
                // 统一引用的内部类型
                self.unify_recursive(i1, i2, span, orig_t1, orig_t2, visited)
            }

            (Type::Tuple(ts1), Type::Tuple(ts2)) => {
                if ts1.len() != ts2.len() {
                    let expected = self.apply_substitution(orig_t1.clone());
                    let found = self.apply_substitution(orig_t2.clone());
                    self.add_error(TypeCheckError::TypeMismatch {
                        expected,
                        found,
                        span,
                        context: None,
                    });
                    return Err(());
                }
                for (t1_elem, t2_elem) in ts1.iter().zip(ts2.iter()) {
                    self.unify_recursive(t1_elem, t2_elem, span, orig_t1, orig_t2, visited)?;
                }
                Ok(())
            }

            (
                Type::Struct {
                    name: n1,
                    fields: f1,
                },
                Type::Struct {
                    name: n2,
                    fields: f2,
                },
            ) => {
                let key = if n1 < n2 {
                    (n1.clone(), n2.clone())
                } else {
                    (n2.clone(), n1.clone())
                };
                if visited.contains(&key) {
                    return Ok(());
                }

                if n1 != n2 {
                    let expected = self.apply_substitution(orig_t1.clone());
                    let found = self.apply_substitution(orig_t2.clone());
                    self.add_error(TypeCheckError::TypeMismatch {
                        expected,
                        found,
                        span,
                        context: None,
                    });
                    return Err(());
                }

                visited.insert(key);

                if f1.len() == f2.len() {
                    // 检查每个字段的类型是否匹配
                    for (field1, field2) in f1.iter().zip(f2.iter()) {
                        if field1.name != field2.name {
                            let expected = self.apply_substitution(orig_t1.clone());
                            let found = self.apply_substitution(orig_t2.clone());
                            self.add_error(TypeCheckError::TypeMismatch {
                                expected,
                                found,
                                span,
                                context: None,
                            });
                            return Err(());
                        }
                        // 递归统一字段类型
                        self.unify_recursive(
                            &field1.field_type,
                            &field2.field_type,
                            span,
                            orig_t1,
                            orig_t2,
                            visited,
                        )?;
                    }
                    Ok(())
                } else {
                    let expected = self.apply_substitution(orig_t1.clone());
                    let found = self.apply_substitution(orig_t2.clone());
                    self.add_error(TypeCheckError::TypeMismatch {
                        expected,
                        found,
                        span,
                        context: None,
                    });
                    Err(())
                }
            }

            (Type::Unknown, _) | (_, Type::Unknown) => Ok(()),

            // 特殊处理：当尝试统一非函数类型与函数/闭包类型时
            (non_func, Type::Function { .. })
            | (Type::Function { .. }, non_func)
            | (non_func, Type::Closure { .. })
            | (Type::Closure { .. }, non_func) => {
                if !matches!(non_func, Type::Var(_) | Type::Unknown) {
                    // 报告类型不匹配错误，而不是"not callable"错误
                    // 因为这里的问题是类型无法统一，而不是直接的函数调用问题
                    let expected = self.apply_substitution(orig_t1.clone());
                    let found = self.apply_substitution(orig_t2.clone());
                    self.add_error(TypeCheckError::TypeMismatch {
                        expected,
                        found,
                        span,
                        context: None,
                    });
                    return Err(());
                }
                Err(())
            }

            _ => {
                let expected = self.apply_substitution(orig_t1.clone());
                let found = self.apply_substitution(orig_t2.clone());
                self.add_error(TypeCheckError::TypeMismatch {
                    expected,
                    found,
                    span,
                    context: None,
                });
                Err(())
            }
        }
    }

    /// 检查整个程序
    pub fn check_program(&mut self, expr: &Expr) -> Type {
        self.check_program_with_context(expr, &ModuleContext::default())
    }

    pub fn check_program_with_context(&mut self, expr: &Expr, context: &ModuleContext) -> Type {
        // 预先构建确定性 AST ExprId 索引表
        self.expr_id_index = ExprIdIndex::build(expr);

        // 首先收集所有结构体定义
        self.collect_struct_definitions(expr);

        // 在收集函数定义之前，先收集所有枚举（TypeDef）定义
        self.collect_enum_definitions(expr);

        // 收集泛型类型定义模板（泛型 struct/enum）
        self.collect_generic_type_defs(expr);

        // 收集所有代数效应声明（effect Name { ... }）
        self.collect_effect_definitions(expr);

        let mut env = TypeEnvironment::new();

        // 🔧 Hoisting Pass: 收集顶层函数定义
        self.collect_function_definitions(expr, &mut env);

        // 预置 import 别名，避免“未定义”诊断
        self.apply_module_context(context, &mut env);

        // 顶层脚本作用域的环境效应行（用于捕获顶层未处理的自定义效应）
        let top_row = EffectRow::open(self.effect_unifier.fresh_row_var());
        self.ambient_effect_stack.push(top_row.clone());

        let result_type = self.infer_expr(expr, &env);

        self.ambient_effect_stack.pop();

        // 解决所有类型约束与效应约束
        self.solve_constraints();
        self.solve_effect_constraints();

        // 在所有约束求解完成后运行延迟的模式匹配穷尽性与冗余性检查
        // （保证未标注函数参数、泛型实例化与前向调用返回值均已解析为具体类型）
        self.run_pending_exhaustiveness_checks();

        // 检查顶层未处理的自定义效应
        let resolved_top_row = self.effect_unifier.resolve(&top_row);
        for eff in resolved_top_row.effects {
            self.add_error(TypeCheckError::EffectError {
                error: EffectError::UnhandledEffect {
                    effect: eff,
                    context: "顶层表达式中存在未处理的自定义效应".to_string(),
                },
                span: expr.span(),
            });
        }

        // 对所有 expr_types、expr_types_by_id、function_signatures 与 let_bindings 应用最终统一化结果
        for key in self.expr_types.keys().copied().collect::<Vec<_>>() {
            if let Some(old_ty) = self.expr_types.remove(&key) {
                let resolved = self.apply_substitution(old_ty);
                self.expr_types.insert(key, resolved);
            }
        }
        for key in self.expr_types_by_id.keys().copied().collect::<Vec<_>>() {
            if let Some(old_ty) = self.expr_types_by_id.remove(&key) {
                let resolved = self.apply_substitution(old_ty);
                self.expr_types_by_id.insert(key, resolved);
            }
        }
        // 最终解析所有函数签名（确保前向调用/互递归函数的返回类型与效应行全部收敛）
        for fn_name in self.function_signatures.keys().cloned().collect::<Vec<_>>() {
            if let Some(mut sig) = self.function_signatures.remove(&fn_name) {
                sig.param_types = sig
                    .param_types
                    .into_iter()
                    .map(|p| self.apply_substitution(p))
                    .collect();
                sig.return_type = self.apply_substitution(sig.return_type);
                sig.effects = self.effect_unifier.resolve(&sig.effects);
                if !sig.has_explicit_effects && !sig.is_kernel {
                    let sig_param_ret_rows: HashSet<RowVarId> = sig
                        .param_types
                        .iter()
                        .flat_map(|p| p.free_row_vars())
                        .chain(sig.return_type.free_row_vars())
                        .collect();
                    if let Some(tail_rv) = sig.effects.tail {
                        if !sig_param_ret_rows.contains(&tail_rv) {
                            sig.effects.tail = None;
                        }
                    }
                }
                self.function_signatures.insert(fn_name, sig);
            }
        }
        // 最终解析所有 `let` 绑定、handle 处理器参数与 lambda 参数的推断类型
        let mut resolved_lets = std::mem::take(&mut self.let_bindings);
        for binding in &mut resolved_lets {
            binding.inferred_type = self.apply_substitution(binding.inferred_type.clone());
        }
        self.let_bindings = resolved_lets;

        let mut resolved_arm_params = std::mem::take(&mut self.handler_arm_param_types);
        for params in resolved_arm_params.values_mut() {
            for (_, ty) in params.iter_mut() {
                *ty = self.apply_substitution(ty.clone());
            }
        }
        self.handler_arm_param_types = resolved_arm_params;

        let mut resolved_ret_params = std::mem::take(&mut self.handler_return_param_types);
        for (_, ty) in resolved_ret_params.values_mut() {
            *ty = self.apply_substitution(ty.clone());
        }
        self.handler_return_param_types = resolved_ret_params;

        let mut resolved_lambda_params = std::mem::take(&mut self.lambda_param_types);
        for ty in resolved_lambda_params.values_mut() {
            *ty = self.apply_substitution(ty.clone());
        }
        self.lambda_param_types = resolved_lambda_params;

        // 应用统一化结果
        let final_type = self.apply_substitution(result_type);

        if let Some(main_sig) = self.function_signatures.get("main").cloned() {
            let resolved_ret = self.apply_substitution(main_sig.return_type.clone());
            match &resolved_ret {
                Type::Number | Type::Int(_) | Type::Bool | Type::Unit | Type::Var(_) => {}
                _ => {
                    self.add_error(TypeCheckError::InvalidMainReturnType {
                        found: resolved_ret,
                        span: karte_diagnostics::Span::dummy(),
                    });
                }
            }
            if !main_sig.has_explicit_effects {
                for eff in &main_sig.effects.effects {
                    self.add_error(TypeCheckError::EffectError {
                        error: EffectError::UnhandledEffect {
                            effect: eff.clone(),
                            context: "main 函数不能包含未处理的效应".to_string(),
                        },
                        span: karte_diagnostics::Span::dummy(),
                    });
                }
            }
        }

        // 检查顶层未使用的变量和函数（只在无编译错误时，避免噪音）
        if !self.diagnostics.has_errors() {
            self.pop_local_scope(false);
        }

        // 如果有错误且类型仍然是变量，返回 Unknown
        if self.diagnostics.has_errors() && matches!(final_type, Type::Var(_)) {
            Type::Unknown
        } else {
            final_type
        }
    }

    fn apply_module_context(&mut self, context: &ModuleContext, env: &mut TypeEnvironment) {
        self.module_context = context.clone();
        for binding in &context.imports {
            let ty = self
                .resolve_import_binding(context, binding)
                .unwrap_or_else(|| Type::Var(self.fresh_type_var()));
            env.entry(binding.alias.clone()).or_insert(ty);
        }

        let prelude_key = "std.prelude";
        if context.dependency_interfaces().contains_key(prelude_key) {
            let prelude_std_modules = ["std.core", "std.math", "std.io", "std.string", "std.result"];
            for module_key in &prelude_std_modules {
                if let Some(iface) = context.dependency_interfaces().get(*module_key) {
                    for (func_name, function) in &iface.functions {
                        env.entry(func_name.clone()).or_insert_with(|| {
                            let params = vec![Type::Unknown; function.params];
                            Type::function(params, Type::Unknown)
                        });
                    }
                }
            }
        }
    }

    fn resolve_import_binding(
        &self,
        context: &ModuleContext,
        binding: &ImportBinding,
    ) -> Option<Type> {
        if binding.symbol == "*" {
            return None;
        }

        let module_key = binding.module_path.join(".");
        let module_iface = context.dependency_interfaces().get(&module_key)?;
        if let Some(function) = module_iface.functions.get(&binding.symbol) {
            let params = vec![Type::Unknown; function.params];
            return Some(Type::function(params, Type::Unknown));
        }
        None
    }

    fn resolve_module_symbol(
        &mut self,
        module_path: &[String],
        symbol: &str,
        span: karte_diagnostics::Span,
    ) -> Type {
        if module_path.is_empty() {
            self.add_error(TypeCheckError::ModuleInterfaceUnavailable {
                module: "<unknown>".to_string(),
                span,
            });
            return Type::Unknown;
        }

        let module_identifier = self
            .resolve_module_identifier(module_path)
            .unwrap_or_else(|| module_path.join("."));

        let interface = if let Some(iface) = self
            .module_context
            .dependency_interfaces()
            .get(&module_identifier)
        {
            iface
        } else {
            self.add_error(TypeCheckError::ModuleInterfaceUnavailable {
                module: module_identifier,
                span,
            });
            return Type::Unknown;
        };

        if let Some(function) = interface.functions.get(symbol) {
            let params = vec![Type::Unknown; function.params];
            return Type::function(params, Type::Unknown);
        }

        self.add_error(TypeCheckError::UndefinedModuleSymbol {
            module: module_identifier,
            symbol: symbol.to_string(),
            span,
        });
        Type::Unknown
    }

    fn resolve_module_identifier(&self, module_path: &[String]) -> Option<String> {
        if module_path.is_empty() {
            return None;
        }

        let direct = module_path.join(".");
        if self
            .module_context
            .dependency_interfaces()
            .contains_key(&direct)
        {
            return Some(direct);
        }

        let alias = module_path.first()?.as_str();
        if let Some(binding) = self
            .module_context
            .imports
            .iter()
            .find(|binding| binding.symbol == "*" && binding.alias == alias)
        {
            let mut resolved = binding.module_path.clone();
            if module_path.len() > 1 {
                resolved.extend_from_slice(&module_path[1..]);
            }
            return Some(resolved.join("."));
        }

        Some(direct)
    }

    /// 递归收集所有结构体定义并预处理它们
    fn collect_struct_definitions(&mut self, expr: &Expr) {
        // 先收集所有结构体定义的名称和字段信息
        let mut struct_defs = HashMap::new();
        self.gather_struct_defs(expr, &mut struct_defs);

        // 现在解析这些结构体定义，支持相互引用和自引用
        self.process_struct_definitions(struct_defs);
    }

    /// 注册单个效应声明到 `self.effect_defs`
    fn register_effect_def(&mut self, name: &str, operations: &[EffectOperationDef]) {
        let mut ops = HashMap::new();
        for op in operations {
            let param_types: Vec<Type> = op
                .params
                .iter()
                .map(|p| {
                    if let Some(ann) = &p.type_annotation {
                        self.resolve_struct_field_from_parsed(ann)
                    } else {
                        Type::Var(self.fresh_type_var())
                    }
                })
                .collect();
            let return_type = self.resolve_struct_field_from_parsed(&op.return_type);
            ops.insert(
                op.name.clone(),
                EffectOpSignature {
                    param_types,
                    return_type,
                },
            );
        }
        self.effect_defs
            .insert(name.to_string(), EffectDefInfo { operations: ops });
    }

    /// 预收集所有代数效应声明（effect Name { ... }）
    fn collect_effect_definitions(&mut self, expr: &Expr) {
        if let Expr::Block {
            statements,
            final_expr,
            ..
        } = expr
        {
            for stmt in statements {
                if let Statement::EffectDef {
                    name, operations, ..
                } = stmt
                {
                    self.register_effect_def(name, operations);
                }
            }
            if let Some(fe) = final_expr {
                self.collect_effect_definitions(fe);
            }
        } else if let Expr::Statement { stmt, .. } = expr {
            if let Statement::EffectDef {
                name, operations, ..
            } = stmt.as_ref()
            {
                self.register_effect_def(name, operations);
            }
        }
    }

    /// 根据函数参数、返回类型、显式泛型参数和效应行标注构建函数签名（并检测重复参数名）
    fn build_function_signature(
        &mut self,
        type_params: &[String],
        params: &[crate::ast::Parameter],
        return_type: &Option<Type>,
        effects_ann: &Option<EffectRow>,
        is_kernel: bool,
        is_pub: bool,
    ) -> FunctionSignature {
        // 为显式泛型类型参数分配独立 TypeVar，并压入活跃作用域以便解析参数与返回类型中的 T
        let mut type_param_vars = HashMap::new();
        for tp in type_params {
            type_param_vars.insert(tp.clone(), Type::Var(self.fresh_type_var()));
        }
        if !type_param_vars.is_empty() {
            self.active_type_params.push(type_param_vars.clone());
        }

        let mut param_types = Vec::new();
        let mut row_var_map: HashMap<RowVarId, EffectRow> = HashMap::new();

        // 检查参数名重复
        let mut param_names = std::collections::HashSet::new();
        for param in params {
            if param_names.contains(&param.name) {
                self.add_error(TypeCheckError::DuplicateParameterName {
                    name: param.name.clone(),
                    span: param.span,
                });
            }
            param_names.insert(param.name.clone());
        }

        // 解析参数类型并刷新解析期行变量 ID
        for param in params {
            let param_ty = if let Some(type_ann) = &param.type_annotation {
                let resolved = self.resolve_struct_field_from_parsed(type_ann);
                self.freshen_parsed_row_vars_in_type(&resolved, &mut row_var_map)
            } else {
                Type::Var(self.fresh_type_var())
            };
            param_types.push(param_ty);
        }

        // 解析返回类型
        let ret_ty = if let Some(ret) = return_type {
            let resolved = self.resolve_struct_field_from_parsed(ret);
            self.freshen_parsed_row_vars_in_type(&resolved, &mut row_var_map)
        } else {
            Type::Var(self.fresh_type_var())
        };

        if !type_param_vars.is_empty() {
            self.active_type_params.pop();
        }

        // 解析效应行：kernel fn 强制为空闭合行 `<>`；显式 `with ...` 刷新行变量；无标注则分配新鲜开放行
        let effects = if is_kernel {
            EffectRow::empty()
        } else if let Some(ann_row) = effects_ann {
            self.freshen_parsed_row_vars_in_row(ann_row, &mut row_var_map)
        } else {
            EffectRow::open(self.effect_unifier.fresh_row_var())
        };

        FunctionSignature {
            param_types,
            return_type: ret_ty,
            effects,
            has_explicit_return_type: return_type.is_some(),
            has_explicit_effects: effects_ann.is_some() || is_kernel,
            is_kernel,
            is_pub,
            type_param_vars,
        }
    }

    /// 收集当前块内的函数定义，支持相互递归
    fn collect_function_definitions(&mut self, expr: &Expr, env: &mut TypeEnvironment) {
        if let Expr::Block { statements, .. } = expr {
            let mut seen_in_block: HashSet<String> = HashSet::new();
            for stmt in statements {
                if let Statement::FunctionDef {
                    name,
                    type_params,
                    params,
                    return_type,
                    effects,
                    is_kernel,
                    is_pub,
                    span,
                    ..
                } = stmt
                {
                    let span_key = (span.start, span.end);
                    // 如果是同一块内的重复函数定义，记录 span，后续由 infer_statement 统一报告错误
                    if seen_in_block.contains(name) {
                        self.duplicate_function_spans.insert(span_key);
                        continue;
                    }
                    seen_in_block.insert(name.clone());

                    // 如果是已处理过的主定义（二次遍历中的同一 span），静默跳过
                    if self.primary_function_spans.contains(&span_key) {
                        continue;
                    }

                    let signature = self.build_function_signature(
                        type_params,
                        params,
                        return_type,
                        effects,
                        *is_kernel,
                        *is_pub,
                    );

                    // 缓存函数签名，供后续检查函数体时使用
                    self.function_signatures.insert(name.clone(), signature.clone());

                    // 记录此 span 为已处理的主定义（用于后续检测二次遍历）
                    self.primary_function_spans.insert(span_key);

                    let func_type = Type::Function {
                        params: signature.param_types,
                        return_type: Box::new(signature.return_type),
                        effects: signature.effects,
                    };
                    env.insert(name.clone(), func_type);
                }
            }
        }
    }

    /// 递归遍历AST收集结构体定义
    fn gather_struct_defs(&self, expr: &Expr, struct_defs: &mut HashMap<String, Vec<FieldDef>>) {
        match expr {
            Expr::Block {
                statements,
                final_expr,
                ..
            } => {
                for stmt in statements {
                    self.gather_struct_defs_from_statement(stmt, struct_defs);
                }
                if let Some(final_expr) = final_expr {
                    self.gather_struct_defs(final_expr, struct_defs);
                }
            }
            Expr::Statement { stmt, .. } => {
                self.gather_struct_defs_from_statement(stmt, struct_defs);
            }
            // 其他表达式可能包含嵌套的语句/块
            Expr::If {
                condition,
                then_branch,
                else_branch,
                ..
            } => {
                self.gather_struct_defs(condition, struct_defs);
                self.gather_struct_defs(then_branch, struct_defs);
                if let Some(else_branch) = else_branch {
                    self.gather_struct_defs(else_branch, struct_defs);
                }
            }
            Expr::While {
                condition, body, ..
            } => {
                self.gather_struct_defs(condition, struct_defs);
                self.gather_struct_defs(body, struct_defs);
            }
            Expr::Match { expr, arms, .. } => {
                self.gather_struct_defs(expr, struct_defs);
                for arm in arms {
                    self.gather_struct_defs(&arm.body, struct_defs);
                }
            }
            Expr::FunctionCall { function, args, .. } => {
                self.gather_struct_defs(function, struct_defs);
                for arg in args {
                    self.gather_struct_defs(arg, struct_defs);
                }
            }
            Expr::Lambda { body, .. } => {
                self.gather_struct_defs(body, struct_defs);
            }
            // ... 其他表达式类型（它们不包含结构体定义）
            _ => {}
        }
    }

    /// 从语句中收集结构体定义
    fn gather_struct_defs_from_statement(
        &self,
        stmt: &Statement,
        struct_defs: &mut HashMap<String, Vec<FieldDef>>,
    ) {
        if let Statement::StructDef { name, fields, type_params, .. } = stmt {
            // 泛型 struct 不在普通收集阶段处理
            if !type_params.is_empty() {
                return;
            }
            struct_defs.insert(name.clone(), fields.clone());
        }
    }

    /// 🔧 预收集枚举定义（TypeDef），在函数签名解析之前注册到 custom_types
    /// 否则 `fn eval(e: Expr)` 中的 `Expr` 类型在函数签名解析时尚未注册，
    /// resolve_struct_field_from_parsed 会返回空 Struct 骨架导致类型检查失败
    fn collect_enum_definitions(&mut self, expr: &Expr) {
        let mut enum_defs: Vec<(String, Vec<(String, Vec<Type>)>)> = Vec::new();
        self.gather_enum_defs(expr, &mut enum_defs);

        // 第一轮：注册所有枚举 Sum 到 custom_types（建立类型引用基础）
        for (name, variants) in &enum_defs {
            let sum_variants: Vec<crate::types::SumVariant> = variants
                .iter()
                .map(|(variant_name, data_types)| crate::types::SumVariant {
                    name: variant_name.clone(),
                    data_types: data_types.clone(),
                })
                .collect();

            let sum_type = Type::sum(name.clone(), sum_variants);
            self.custom_types.insert(name.clone(), sum_type);
        }

        // 第二轮：将变体 data_types 中的骨架占位符替换为实际类型
        // 处理递归枚举（如 enum List { Nil, Cons(number, List) }）和互引用枚举
        for (name, variants) in &enum_defs {
            let mut resolved_variants = Vec::new();
            for (variant_name, data_types) in variants {
                let mut resolved_data_types = Vec::new();
                for dt in data_types {
                    resolved_data_types.push(self.resolve_struct_field_from_parsed(dt));
                }
                resolved_variants.push(crate::types::SumVariant {
                    name: variant_name.clone(),
                    data_types: resolved_data_types,
                });
            }

            let sum_type = Type::sum(name.clone(), resolved_variants);
            self.custom_types.insert(name.clone(), sum_type);
        }
    }

    fn gather_enum_defs(
        &self,
        expr: &Expr,
        enum_defs: &mut Vec<(String, Vec<(String, Vec<Type>)>)>,
    ) {
        match expr {
            Expr::Block {
                statements,
                final_expr,
                ..
            } => {
                for stmt in statements {
                    self.gather_enum_defs_from_statement(stmt, enum_defs);
                }
                if let Some(final_expr) = final_expr {
                    self.gather_enum_defs(final_expr, enum_defs);
                }
            }
            _ => {}
        }
    }

    /// 收集泛型类型定义模板（泛型 struct/enum）
    /// 必须在 collect_function_definitions 之前调用，
    /// 以便 resolve_struct_field_from_parsed 能找到泛型类型并用 fresh type var 实例化
    fn collect_generic_type_defs(&mut self, expr: &Expr) {
        if let Expr::Block { statements, .. } = expr {
            for stmt in statements {
                match stmt {
                    Statement::StructDef { name, fields, type_params, .. } if !type_params.is_empty() => {
                        let struct_fields: Vec<crate::types::StructField> = fields
                            .iter()
                            .map(|field| crate::types::StructField {
                                name: field.name.clone(),
                                field_type: field.field_type.clone(),
                            })
                            .collect();
                        let template = Type::struct_type(name.clone(), struct_fields);
                        self.generic_type_defs.insert(name.clone(), GenericTypeDef {
                            type_params: type_params.clone(),
                            template,
                        });
                    }
                    Statement::TypeDef { name, variants, type_params, .. } if !type_params.is_empty() => {
                        let sum_variants: Vec<crate::types::SumVariant> = variants
                            .iter()
                            .map(|v| crate::types::SumVariant {
                                name: v.name.clone(),
                                data_types: v.data_types.clone(),
                            })
                            .collect();
                        let template = Type::sum(name.clone(), sum_variants);
                        self.generic_type_defs.insert(name.clone(), GenericTypeDef {
                            type_params: type_params.clone(),
                            template,
                        });
                    }
                    _ => {}
                }
            }
        }
    }

    fn gather_enum_defs_from_statement(
        &self,
        stmt: &Statement,
        enum_defs: &mut Vec<(String, Vec<(String, Vec<Type>)>)>,
    ) {
        if let Statement::TypeDef { name, variants, type_params, .. } = stmt {
            // 泛型枚举不在普通收集阶段处理
            if !type_params.is_empty() {
                return;
            }
            let variant_list: Vec<(String, Vec<Type>)> = variants
                .iter()
                .map(|v| (v.name.clone(), v.data_types.clone()))
                .collect();
            enum_defs.push((name.clone(), variant_list));
        }
    }

    /// 处理收集到的结构体定义，解析字段类型并检测循环引用
    fn process_struct_definitions(&mut self, struct_defs: HashMap<String, Vec<FieldDef>>) {
        // 🔧 修复：先创建所有结构体的完整骨架（只有名字，没有字段）
        // 这样在解析字段类型时，至少能通过名字引用其他结构体
        for name in struct_defs.keys() {
            let placeholder_type = Type::struct_type(name.clone(), vec![]);
            self.custom_types.insert(name.clone(), placeholder_type);
        }

        // 🔧 修复：按依赖顺序解析字段类型
        // 使用拓扑排序确保被依赖的 struct 先解析
        // 对于简单情况（无循环依赖），按源码顺序解析即可
        let struct_defs_copy = struct_defs.clone();

        // 🔧 关键修复：多轮解析，每轮尝试解析尚未完成的结构体
        // 直到没有新的结构体被解析为止
        let mut resolved: HashMap<String, Vec<crate::types::StructField>> = HashMap::new();
        let mut remaining: Vec<(String, Vec<FieldDef>)> = struct_defs.into_iter().collect();

        // 最多迭代 remaining.len() 次（每次至少解析一个）
        let max_iterations = remaining.len();
        for _ in 0..max_iterations {
            let mut next_remaining = Vec::new();
            let mut progress = false;

            for (name, fields) in remaining {
                let mut struct_fields = Vec::new();
                let mut all_resolved = true;

                for field in &fields {
                    let field_type = self.resolve_parsed_type(&field.field_type, &struct_defs_copy);

                    // 检查字段类型是否还是空骨架（未完全解析）
                    if let Type::Struct { name: ref type_name, fields: ref type_fields } = field_type {
                        if type_fields.is_empty() && struct_defs_copy.contains_key(type_name) && type_name != &name {
                            // 引用了其他尚未解析完成的 struct，跳过本轮
                            all_resolved = false;
                            break;
                        }
                    }

                    struct_fields.push(crate::types::StructField {
                        name: field.name.clone(),
                        field_type,
                    });
                }

                if all_resolved {
                    // 检查是否有非法的递归
                    if Self::has_illegal_recursion(&name, &struct_fields, &mut vec![]) {
                        self.add_error(TypeCheckError::InvalidPattern {
                            message: format!(
                                "Illegal recursion in struct {}: recursive types must use references",
                                name
                            ),
                            span: karte_diagnostics::Span::new(0, 0),
                        });
                    }
                    resolved.insert(name.clone(), struct_fields);
                    // 🔧 关键：解析完成后立即更新 custom_types，让后续 struct 能引用
                    let struct_type = Type::struct_type(name.clone(), resolved[&name].clone());
                    self.custom_types.insert(name, struct_type);
                    progress = true;
                } else {
                    next_remaining.push((name, fields));
                }
            }

            remaining = next_remaining;
            if !progress || remaining.is_empty() {
                break;
            }
        }

        // 处理剩余无法解析的（循环依赖等情况）
        for (name, fields) in remaining {
            let mut struct_fields = Vec::new();
            for field in &fields {
                let field_type = self.resolve_parsed_type(&field.field_type, &struct_defs_copy);
                struct_fields.push(crate::types::StructField {
                    name: field.name.clone(),
                    field_type,
                });
            }

            // 🔧 检查循环依赖是否为非法递归（没有通过引用的递归）
            if Self::has_illegal_recursion(&name, &struct_fields, &mut vec![]) {
                self.add_error(TypeCheckError::InvalidPattern {
                    message: format!(
                        "Illegal recursion in struct {}: recursive types must use references",
                        name
                    ),
                    span: karte_diagnostics::Span::new(0, 0),
                });
            }

            let struct_type = Type::struct_type(name.clone(), struct_fields);
            self.custom_types.insert(name, struct_type);
        }
    }

    /// 检查结构体是否有非法的递归（没有通过引用的递归）
    fn has_illegal_recursion(
        struct_name: &str,
        fields: &[crate::types::StructField],
        visited: &mut Vec<String>,
    ) -> bool {
        if visited.contains(&struct_name.to_string()) {
            return true; // 找到循环
        }

        visited.push(struct_name.to_string());

        for field in fields {
            match &field.field_type {
                Type::Reference { .. } => {
                    // 引用类型打破了递归，这是合法的
                    continue;
                }
                Type::Struct {
                    name: field_struct_name,
                    fields: field_struct_fields,
                } => {
                    if Self::has_illegal_recursion(field_struct_name, field_struct_fields, visited)
                    {
                        visited.pop();
                        return true;
                    }
                }
                Type::Array { element } => {
                    // 检查数组元素类型是否构成非法递归
                    match element.as_ref() {
                        Type::Struct {
                            name: elem_name,
                            ..
                        } if elem_name == struct_name => {
                            return true; // 非法递归：struct S { arr: [S; N] }
                        }
                        _ => continue,
                    }
                }
                _ => {
                    // 其他类型不会导致递归
                    continue;
                }
            }
        }

        visited.pop();
        false
    }

    /// 推断表达式的类型
    fn infer_expr(&mut self, expr: &Expr, env: &TypeEnvironment) -> Type {
        let expr_id = self.expr_id_index.get_or_alloc(expr);
        let inferred_type = match expr {
            Expr::Number { .. } => Type::Number,

            Expr::Float { .. } => Type::Float(FloatKind::F64),

            Expr::StringLiteral { .. } => Type::String,

            Expr::Unit { .. } => Type::Unit,

            Expr::Identifier { name, span } => {
                // 内建函数
                if name == "print" {
                    let alpha = self.fresh_type_var();
                    return Type::function(vec![Type::Var(alpha)], Type::Number);
                }
                // 字符串内容比较
                if name == "str_equal" {
                    return Type::function(vec![Type::String, Type::String], Type::Number);
                }
                // 字符串比较（有序）
                if name == "str_compare" {
                    return Type::function(vec![Type::String, Type::String], Type::Number);
                }
                // 通用内存原语 — 供标准库实现数组、哈希表等数据结构
                if name == "gc_alloc" {
                    return Type::function(vec![Type::Number], Type::Number);
                }
                if name == "mem_load64" {
                    return Type::function(vec![Type::Number], Type::Number);
                }
                if name == "unsafe_cast" {
                    let alpha = self.fresh_type_var();
                    let beta = self.fresh_type_var();
                    return Type::function(vec![Type::Var(alpha)], Type::Var(beta));
                }
                // 通用 syscall 入口（Go 风格 raw_syscall6）
                if name == "raw_syscall6" {
                    return Type::function(
                        vec![Type::Number, Type::Number, Type::Number, Type::Number, Type::Number, Type::Number, Type::Number],
                        Type::Number,
                    );
                }
                if name == "mem_store64" {
                    let alpha = self.fresh_type_var();
                    return Type::function(vec![Type::Number, Type::Var(alpha)], Type::Number);
                }
                // Wave 8 跨平台 OS 系统原语与 O(N) StringBuilder 内建函数签名
                match name.as_str() {
                    "sys_read_file" => {
                        return Type::function(vec![Type::String], Type::String);
                    }
                    "sys_write_file" => {
                        return Type::function(vec![Type::String, Type::String], Type::Number);
                    }
                    "sys_file_exists" => {
                        return Type::function(vec![Type::String], Type::Bool);
                    }
                    "sys_remove_file" => {
                        return Type::function(vec![Type::String], Type::Number);
                    }
                    "sys_eprintln" => {
                        return Type::function(vec![Type::String], Type::Unit);
                    }
                    "sys_env_get" => {
                        return Type::function(vec![Type::String], Type::String);
                    }
                    "sys_clock_ns" => {
                        return Type::function(vec![], Type::Number);
                    }
                    "sb_new" => {
                        return Type::function(vec![Type::Number], Type::Number);
                    }
                    "sb_push_str" => {
                        return Type::function(vec![Type::Number, Type::String], Type::Number);
                    }
                    "sb_push_char" => {
                        return Type::function(vec![Type::Number, Type::Number], Type::Number);
                    }
                    "sb_push_int" => {
                        return Type::function(vec![Type::Number, Type::Number], Type::Number);
                    }
                    "sb_len" => {
                        return Type::function(vec![Type::Number], Type::Number);
                    }
                    "sb_finish" => {
                        return Type::function(vec![Type::Number], Type::String);
                    }
                    "sqrt" if !env.contains_key("sqrt") => {
                        return Type::function(
                            vec![Type::Float(FloatKind::F64)],
                            Type::Float(FloatKind::F64),
                        );
                    }
                    _ => {}
                }
                // 优先检查作用域内的泛型函数，若匹配且未被局部非函数变量遮蔽则实例化
                if matches!(env.get(name), Some(Type::Function { .. })) {
                    if let Some(scheme) = self.function_schemes.get(name).cloned() {
                        self.mark_used_by_name(name);
                        return self.instantiate(&scheme);
                    }
                }
                if let Some(ty) = env.get(name) {
                    self.mark_used_by_name(name);
                    ty.clone()
                } else {
                    let suggestion = self.suggest_variable(name, env);
                    self.add_error(TypeCheckError::UndefinedVariable {
                        name: name.clone(),
                        span: *span,
                        suggestion,
                    });
                    Type::Unknown
                }
            }

            Expr::ModuleSymbolAccess {
                module_path,
                symbol,
                span,
            } => self.resolve_module_symbol(&module_path, &symbol, *span),

            Expr::BinaryOp {
                left,
                op,
                right,
                span: _,
            } => {
                let left_type = self.infer_expr(left, env);
                let right_type = self.infer_expr(right, env);
                let resolved_left = self.apply_substitution(left_type.clone());
                let resolved_right = self.apply_substitution(right_type.clone());

                // 根据操作符类型添加不同的类型约束
                match op {
                    BinaryOperator::Add => {
                        // Add 支持数字加法、浮点加法和字符串拼接
                        // 字符串拼接仅允许 String + String、String + Number、Number + String
                        match (&resolved_left, &resolved_right) {
                            (Type::String, Type::String)
                            | (Type::String, Type::Number)
                            | (Type::Number, Type::String)
                            | (Type::String, Type::Unknown)
                            | (Type::Unknown, Type::String) => {}
                            (Type::String, _) => {
                                self.add_constraint_with_context(
                                    Type::String,
                                    right_type.clone(),
                                    right.span(),
                                    format!(
                                        "字符串拼接要求 string 或 number 类型, 但右侧为 `{}`",
                                        resolved_right
                                    ),
                                );
                            }
                            (_, Type::String) => {
                                self.add_constraint_with_context(
                                    Type::String,
                                    left_type.clone(),
                                    left.span(),
                                    format!(
                                        "字符串拼接要求 string 或 number 类型, 但左侧为 `{}`",
                                        resolved_left
                                    ),
                                );
                            }
                            (Type::Float(kind), _) | (_, Type::Float(kind)) => {
                                let fty = Type::Float(*kind);
                                self.add_constraint_with_context(
                                    fty.clone(),
                                    left_type.clone(),
                                    left.span(),
                                    format!(
                                        "浮点加法要求 `{}` 类型, 但左侧为 `{}`",
                                        fty, resolved_left
                                    ),
                                );
                                self.add_constraint_with_context(
                                    fty.clone(),
                                    right_type.clone(),
                                    right.span(),
                                    format!(
                                        "浮点加法要求 `{}` 类型, 但右侧为 `{}`",
                                        fty, resolved_right
                                    ),
                                );
                            }
                            _ => {
                                self.add_constraint_with_context(
                                    Type::Number,
                                    left_type.clone(),
                                    left.span(),
                                    format!("加法运算要求 number 类型, 但左侧为 `{}`", resolved_left),
                                );
                                self.add_constraint_with_context(
                                    Type::Number,
                                    right_type.clone(),
                                    right.span(),
                                    format!("加法运算要求 number 类型, 但右侧为 `{}`", resolved_right),
                                );
                            }
                        }
                    }
                    BinaryOperator::Equal | BinaryOperator::NotEqual => {
                        self.add_constraint_with_context(
                            left_type.clone(),
                            right_type.clone(),
                            left.span(),
                            format!(
                                "比较运算要求两边类型一致: 左侧为 `{}`, 右侧为 `{}`",
                                resolved_left, resolved_right
                            ),
                        );
                    }
                    BinaryOperator::Subtract
                    | BinaryOperator::Multiply
                    | BinaryOperator::Divide => {
                        // 算术运算支持 number 与真实浮点类型 (f16/bf16/f32/f64)
                        match (&resolved_left, &resolved_right) {
                            (Type::Float(kind), _) | (_, Type::Float(kind)) => {
                                let fty = Type::Float(*kind);
                                self.add_constraint_with_context(
                                    fty.clone(),
                                    left_type.clone(),
                                    left.span(),
                                    format!(
                                        "浮点算术运算要求 `{}` 类型, 但左侧为 `{}`",
                                        fty, resolved_left
                                    ),
                                );
                                self.add_constraint_with_context(
                                    fty.clone(),
                                    right_type.clone(),
                                    right.span(),
                                    format!(
                                        "浮点算术运算要求 `{}` 类型, 但右侧为 `{}`",
                                        fty, resolved_right
                                    ),
                                );
                            }
                            _ => {
                                self.add_constraint_with_context(
                                    Type::Number,
                                    left_type.clone(),
                                    left.span(),
                                    format!("算术运算要求 number 类型, 但左侧为 `{}`", resolved_left),
                                );
                                self.add_constraint_with_context(
                                    Type::Number,
                                    right_type.clone(),
                                    right.span(),
                                    format!("算术运算要求 number 类型, 但右侧为 `{}`", resolved_right),
                                );
                            }
                        }
                    }
                    BinaryOperator::Modulo
                    | BinaryOperator::BitAnd
                    | BinaryOperator::BitOr
                    | BinaryOperator::BitXor
                    | BinaryOperator::ShiftLeft
                    | BinaryOperator::ShiftRight => {
                        // 取模与位运算：左右操作数都必须是整数/number类型
                        self.add_constraint_with_context(
                            Type::Number,
                            left_type.clone(),
                            left.span(),
                            format!("算术运算要求 number 类型, 但左侧为 `{}`", resolved_left),
                        );
                        self.add_constraint_with_context(
                            Type::Number,
                            right_type.clone(),
                            right.span(),
                            format!("算术运算要求 number 类型, 但右侧为 `{}`", resolved_right),
                        );
                    }
                    BinaryOperator::GreaterEqual
                    | BinaryOperator::LessEqual
                    | BinaryOperator::Greater
                    | BinaryOperator::Less => {
                        // 有序比较运算符：支持 number、float 和 string 类型
                        match (&resolved_left, &resolved_right) {
                            (Type::String, _) | (_, Type::String) => {
                                self.add_constraint_with_context(
                                    Type::String,
                                    left_type.clone(),
                                    left.span(),
                                    format!("字符串比较要求 string 类型, 但左侧为 `{}`", resolved_left),
                                );
                                self.add_constraint_with_context(
                                    Type::String,
                                    right_type.clone(),
                                    right.span(),
                                    format!("字符串比较要求 string 类型, 但右侧为 `{}`", resolved_right),
                                );
                            }
                            (Type::Float(kind), _) | (_, Type::Float(kind)) => {
                                let fty = Type::Float(*kind);
                                self.add_constraint_with_context(
                                    fty.clone(),
                                    left_type.clone(),
                                    left.span(),
                                    format!("浮点比较要求 `{}` 类型, 但左侧为 `{}`", fty, resolved_left),
                                );
                                self.add_constraint_with_context(
                                    fty.clone(),
                                    right_type.clone(),
                                    right.span(),
                                    format!("浮点比较要求 `{}` 类型, 但右侧为 `{}`", fty, resolved_right),
                                );
                            }
                            _ => {
                                self.add_constraint_with_context(
                                    Type::Number,
                                    left_type.clone(),
                                    left.span(),
                                    format!("比较运算要求 number 类型, 但左侧为 `{}`", resolved_left),
                                );
                                self.add_constraint_with_context(
                                    Type::Number,
                                    right_type.clone(),
                                    right.span(),
                                    format!("比较运算要求 number 类型, 但右侧为 `{}`", resolved_right),
                                );
                            }
                        }
                    }
                    BinaryOperator::LogicalAnd | BinaryOperator::LogicalOr => {
                        // 逻辑运算符接受 bool 或 number（与 if/while 条件一致）
                        match (&resolved_left, &resolved_right) {
                            (Type::Number, _) | (_, Type::Number) => {
                                self.add_constraint_with_context(
                                    Type::Number,
                                    left_type.clone(),
                                    left.span(),
                                    format!("逻辑运算符要求 number 类型, 但左侧为 `{}`", resolved_left),
                                );
                                self.add_constraint_with_context(
                                    Type::Number,
                                    right_type.clone(),
                                    right.span(),
                                    format!("逻辑运算符要求 number 类型, 但右侧为 `{}`", resolved_right),
                                );
                            }
                            _ => {
                                self.add_constraint_with_context(
                                    Type::bool(),
                                    left_type.clone(),
                                    left.span(),
                                    format!("逻辑运算符 (&&/||) 要求 bool 类型, 但左侧为 `{}`", resolved_left),
                                );
                                self.add_constraint_with_context(
                                    Type::bool(),
                                    right_type.clone(),
                                    right.span(),
                                    format!("逻辑运算符 (&&/||) 要求 bool 类型, 但右侧为 `{}`", resolved_right),
                                );
                            }
                        }
                    }
                }

                // 根据操作符类型返回不同的结果类型
                match op {
                    BinaryOperator::Add => match (&resolved_left, &resolved_right) {
                        (Type::String, _) | (_, Type::String) => Type::String,
                        (Type::Float(kind), _) | (_, Type::Float(kind)) => Type::Float(*kind),
                        _ => Type::Number,
                    },
                    BinaryOperator::Subtract
                    | BinaryOperator::Multiply
                    | BinaryOperator::Divide => match (&resolved_left, &resolved_right) {
                        (Type::Float(kind), _) | (_, Type::Float(kind)) => Type::Float(*kind),
                        _ => Type::Number,
                    },
                    BinaryOperator::Modulo
                    | BinaryOperator::BitAnd
                    | BinaryOperator::BitOr
                    | BinaryOperator::BitXor
                    | BinaryOperator::ShiftLeft
                    | BinaryOperator::ShiftRight => Type::Number,
                    BinaryOperator::Equal
                    | BinaryOperator::NotEqual
                    | BinaryOperator::GreaterEqual
                    | BinaryOperator::LessEqual
                    | BinaryOperator::Greater
                    | BinaryOperator::Less => Type::bool(),
                    BinaryOperator::LogicalAnd | BinaryOperator::LogicalOr => {
                        match (&resolved_left, &resolved_right) {
                            (Type::Number, _) | (_, Type::Number) => Type::Number,
                            _ => Type::bool(),
                        }
                    }
                }
            }

            Expr::UnaryOp { operand, op, .. } => {
                let operand_type = self.infer_expr(operand, env);
                let resolved_operand = self.apply_substitution(operand_type.clone());

                match op {
                    UnaryOperator::Plus | UnaryOperator::Minus => {
                        if let Type::Float(kind) = resolved_operand {
                            Type::Float(kind)
                        } else {
                            self.add_constraint_with_context(
                                Type::Number,
                                operand_type.clone(),
                                operand.span(),
                                format!(
                                    "一元运算符 (+/-) 要求 number 或浮点类型, 但操作数为 `{}`",
                                    resolved_operand
                                ),
                            );
                            Type::Number
                        }
                    }
                    UnaryOperator::LogicalNot => {
                        self.add_constraint_with_context(
                            Type::bool(),
                            operand_type.clone(),
                            operand.span(),
                            format!("逻辑非运算符 (!) 要求 bool 类型, 但操作数为 `{}`", resolved_operand),
                        );
                        Type::bool()
                    }
                    UnaryOperator::BitNot => {
                        self.add_constraint_with_context(
                            Type::Number,
                            operand_type.clone(),
                            operand.span(),
                            format!("位非运算符 (~) 要求 number 类型, 但操作数为 `{}`", resolved_operand),
                        );
                        Type::Number
                    }
                }
            }

            Expr::Lambda {
                params,
                body,
                return_type,
                inferred_type: _,
                span: _,
            } => {
                let mut new_env = env.clone();
                let mut param_types = Vec::new();
                // 检查闭包参数名重复
                let mut seen_params = std::collections::HashSet::new();
                for param in params {
                    if seen_params.contains(&param.name) {
                        self.add_error(TypeCheckError::DuplicateFunctionDefinition {
                            name: param.name.clone(),
                            span: param.span,
                        });
                    }
                    seen_params.insert(param.name.clone());
                    let param_type = if let Some(ref type_ann) = param.type_annotation {
                        self.resolve_struct_field_from_parsed(type_ann)
                    } else {
                        Type::Var(self.fresh_type_var())
                    };
                    new_env.insert(param.name.clone(), param_type.clone());
                    self.lambda_param_types
                        .insert((param.span.start, param.span.end), param_type.clone());
                    param_types.push(param_type);
                }

                let expected_ret_type = if let Some(ref ret_annotation) = return_type {
                    self.resolve_struct_field_from_parsed(ret_annotation)
                } else {
                    Type::Var(self.fresh_type_var())
                };

                // 隔离闭包的效应行与局部效应约束，推断闭包自身携带的效应行
                let lambda_row_var = self.effect_unifier.fresh_row_var();
                let lambda_ambient_row = EffectRow::open(lambda_row_var);
                let saved_constraints = std::mem::take(&mut self.constraints);
                let saved_eff_constraints = std::mem::take(&mut self.effect_constraints);
                let saved_loop_depth = self.loop_depth;
                self.loop_depth = 0;
                self.return_type_stack.push(expected_ret_type.clone());
                self.ambient_effect_stack.push(lambda_ambient_row.clone());

                let body_type = self.infer_expr(body, &new_env);

                self.ambient_effect_stack.pop();
                self.return_type_stack.pop();
                self.loop_depth = saved_loop_depth;

                // 统一返回类型约束（包括无显式标注时与内部 return 的一致性）
                self.add_constraint_with_context(
                    expected_ret_type.clone(),
                    body_type.clone(),
                    body.span(),
                    format!(
                        "Lambda 返回类型与标注不匹配: 期望 `{}`, 实际 `{}`",
                        expected_ret_type, body_type
                    ),
                );

                // 先求解闭包体内的局部约束以确定其效应行，再恢复外层约束
                self.solve_constraints();
                self.solve_effect_constraints();
                self.constraints = saved_constraints;
                self.effect_constraints = saved_eff_constraints;

                let mut resolved_lambda_eff = self.effect_unifier.resolve(&lambda_ambient_row);
                // 若尾部行变量未出现在参数/返回类型中，说明是闭包的局部自由尾，闭合之（纯闭包 -> <>，带 Ask -> <Ask>）
                let mut sig_row_vars: HashSet<RowVarId> = HashSet::new();
                for p in &param_types {
                    for rv in self.apply_substitution(p.clone()).free_row_vars() {
                        sig_row_vars.insert(rv);
                    }
                }
                for rv in self.apply_substitution(body_type.clone()).free_row_vars() {
                    sig_row_vars.insert(rv);
                }
                if let Some(tail_rv) = resolved_lambda_eff.tail {
                    if !sig_row_vars.contains(&tail_rv) {
                        resolved_lambda_eff.tail = None;
                    }
                }

                // 存储Lambda类型到映射中
                let lambda_type = Type::closure_with_effects(
                    param_types.clone(),
                    body_type.clone(),
                    resolved_lambda_eff,
                );
                self.lambda_types
                    .insert(expr as *const Expr, lambda_type.clone());

                lambda_type
            }

            Expr::FunctionCall {
                function,
                args,
                span,
            } => {
                // 检测内置函数调用（通过方法调用语法解糖产生的）
                if let Expr::Identifier { name, .. } = function.as_ref() {
                    match name.as_str() {
                        "len" => {
                            // len(x) - 返回数组/字符串长度
                            if args.len() == 1 {
                                let arg_type = self.infer_expr(&args[0], env);
                                match &arg_type {
                                    Type::Array { .. } => {
                                        self.expr_types.insert(&args[0] as *const Expr, arg_type);
                                        return Type::Number;
                                    }
                                    Type::String => {
                                        return Type::Number;
                                    }
                                    _ => {
                                        // 尝试作为数组处理
                                        return Type::Number;
                                    }
                                }
                            }
                        }
                        "sqrt" if !env.contains_key("sqrt") => {
                            if args.len() != 1 {
                                self.add_error(TypeCheckError::ArityMismatch {
                                    expected: 1,
                                    found: args.len(),
                                    span: *span,
                                });
                                let ret = Type::Float(FloatKind::F64);
                                self.expr_types.insert(expr as *const Expr, ret.clone());
                                if let Some(id) = self.expr_id_index.id_of(expr) {
                                    self.expr_types_by_id.insert(id, ret.clone());
                                }
                                return ret;
                            }
                            let arg_type = self.infer_expr(&args[0], env);
                            let resolved = self.apply_substitution(arg_type.clone());
                            let ret_ty = match resolved {
                                Type::Float(kind) => Type::Float(kind),
                                _ => {
                                    self.add_constraint_with_context(
                                        Type::Float(FloatKind::F64),
                                        arg_type.clone(),
                                        args[0].span(),
                                        format!(
                                            "sqrt() 要求浮点类型参数 (f64/f32), 实际为 `{}`",
                                            resolved
                                        ),
                                    );
                                    Type::Float(FloatKind::F64)
                                }
                            };
                            self.expr_types.insert(expr as *const Expr, ret_ty.clone());
                            if let Some(id) = self.expr_id_index.id_of(expr) {
                                self.expr_types_by_id.insert(id, ret_ty.clone());
                            }
                            return ret_ty;
                        }
                        "abs" => {
                            if args.len() == 1 {
                                let arg_type = self.infer_expr(&args[0], env);
                                self.add_constraint_with_context(Type::Number, arg_type.clone(), *span, 
                                    format!("abs() 要求 number 类型参数, 实际为 `{}`", arg_type));
                                return Type::Number;
                            }
                        }
                        "min" | "max" => {
                            if args.len() == 2 {
                                let t1 = self.infer_expr(&args[0], env);
                                let t2 = self.infer_expr(&args[1], env);
                                self.add_constraint_with_context(Type::Number, t1.clone(), *span, 
                                    format!("min()/max() 要求 number 类型参数, 第一个参数为 `{}`", t1));
                                self.add_constraint_with_context(Type::Number, t2.clone(), *span, 
                                    format!("min()/max() 要求 number 类型参数, 第二个参数为 `{}`", t2));
                                return Type::Number;
                            }
                        }
                        "clamp" => {
                            if args.len() == 3 {
                                let t1 = self.infer_expr(&args[0], env);
                                let t2 = self.infer_expr(&args[1], env);
                                let t3 = self.infer_expr(&args[2], env);
                                self.add_constraint_with_context(Type::Number, t1.clone(), *span,
                                    format!("clamp() 要求 number 类型参数, 第一个参数为 `{}`", t1));
                                self.add_constraint_with_context(Type::Number, t2.clone(), *span,
                                    format!("clamp() 要求 number 类型参数, 第二个参数为 `{}`", t2));
                                self.add_constraint_with_context(Type::Number, t3.clone(), *span,
                                    format!("clamp() 要求 number 类型参数, 第三个参数为 `{}`", t3));
                                return Type::Number;
                            }
                        }
                        // —— GPU 内建函数 ——
                        "thread_global_id" | "thread_local_id" | "block_id" |
                        "block_dim" | "grid_dim" => {
                            for arg in args.iter() {
                                let _ = self.infer_expr(arg, env);
                            }
                            return Type::Number;
                        }
                        "block_id_2d" => {
                            return Type::Number;
                        }
                        "sync_threads" => {
                            return Type::Unit;
                        }
                        "tile_load" | "tile_zeros" | "tile_matmul" => {
                            for arg in args.iter() {
                                let _ = self.infer_expr(arg, env);
                            }
                            return Type::Number;
                        }
                        "tile_store" => {
                            for arg in args.iter() {
                                let _ = self.infer_expr(arg, env);
                            }
                            return Type::Unit;
                        }
                        "shared" => {
                            for arg in args.iter() {
                                let _ = self.infer_expr(arg, env);
                            }
                            return Type::Number;
                        }
                        "warp_shuffle" | "warp_reduce" => {
                            for arg in args.iter() {
                                let _ = self.infer_expr(arg, env);
                            }
                            return Type::Number;
                        }
                        _ => {}
                    }
                }

                let func_type = self.infer_expr(function, env);
                let arg_types: Vec<Type> =
                    args.iter().map(|arg| self.infer_expr(arg, env)).collect();

                // 检查函数类型是否可调用
                match &func_type {
                    Type::Function {
                        params,
                        return_type,
                        effects,
                    } => {
                        // 检查参数数量
                        if params.len() != args.len() {
                            self.add_error(TypeCheckError::ArityMismatch {
                                expected: params.len(),
                                found: args.len(),
                                span: *span,
                            });
                            return *return_type.clone();
                        }

                        // 统一参数类型
                        for (i, (param_type, arg_type)) in
                            params.iter().zip(arg_types.iter()).enumerate()
                        {
                            self.add_constraint_with_context(
                                param_type.clone(),
                                arg_type.clone(),
                                *span,
                                format!(
                                    "函数调用第 {} 个参数类型不匹配: 期望 `{}`, 实际 `{}`",
                                    i + 1,
                                    param_type,
                                    arg_type
                                ),
                            );
                        }

                        // 传播被调函数效应到当前环境效应行
                        self.propagate_effects_to_ambient(effects, *span);

                        *return_type.clone()
                    }
                    Type::Closure {
                        params,
                        return_type,
                        effects,
                    } => {
                        if params.len() != args.len() {
                            self.add_error(TypeCheckError::ArityMismatch {
                                expected: params.len(),
                                found: args.len(),
                                span: *span,
                            });
                            return *return_type.clone();
                        }

                        for (i, (param_type, arg_type)) in
                            params.iter().zip(arg_types.iter()).enumerate()
                        {
                            self.add_constraint_with_context(
                                param_type.clone(),
                                arg_type.clone(),
                                *span,
                                format!(
                                    "闭包调用第 {} 个参数类型不匹配: 期望 `{}`, 实际 `{}`",
                                    i + 1,
                                    param_type,
                                    arg_type
                                ),
                            );
                        }

                        self.propagate_effects_to_ambient(effects, *span);

                        *return_type.clone()
                    }
                    Type::Var(_) => {
                        // 对于未标注的高阶函数参数，自动携带新鲜开放行变量实现行多态
                        let return_type = Type::Var(self.fresh_type_var());
                        let call_row_var = self.effect_unifier.fresh_row_var();
                        let call_effects = EffectRow::open(call_row_var);
                        let expected_func_type = Type::function_with_effects(
                            arg_types.clone(),
                            return_type.clone(),
                            call_effects.clone(),
                        );
                        self.add_constraint_with_context(
                            func_type.clone(),
                            expected_func_type,
                            *span,
                            format!(
                                "函数调用参数类型不匹配: 期望函数类型, 实际为 `{}`",
                                func_type
                            ),
                        );
                        self.propagate_effects_to_ambient(&call_effects, *span);
                        return_type
                    }
                    Type::Unknown => Type::Unknown,
                    _ => {
                        // 不可调用的类型
                        self.add_error(TypeCheckError::NotCallable {
                            found_type: func_type,
                            span: *span,
                        });
                        Type::Unknown
                    }
                }
            }

            Expr::Statement { stmt, .. } => {
                let mut env_copy = env.clone();
                self.infer_statement(stmt, &mut env_copy);
                Type::Unit
            }

            Expr::Block {
                statements,
                final_expr,
                ..
            } => {
                let is_nested_block = self.block_depth > 0;
                self.block_depth += 1;

                // 对于嵌套块，保存外层的函数签名与泛型方案，退出块时恢复，避免局部函数泄漏到外层作用域
                let saved_nested_fns = if is_nested_block {
                    Some((
                        self.function_signatures.clone(),
                        self.function_schemes.clone(),
                    ))
                } else {
                    None
                };

                let mut current_env = env.clone();

                // 🔧 Hoisting Pass: 预先收集函数定义，支持相互递归
                self.collect_function_definitions(expr, &mut current_env);

                // 检测死代码：在 return/break/continue 后的语句不可达
                let mut found_control_flow = false;
                for (i, stmt) in statements.iter().enumerate() {
                    if found_control_flow {
                        // 死代码警告
                        let span = stmt.span();
                        let msg = "不可达代码: return/break/continue 后的代码永远不会执行".to_string();
                        self.add_warning(msg, span);
                        break; // 只报告第一个死代码警告
                    }
                    // 检查当前语句是否是控制流表达式
                    if let Statement::Expression { expr, .. } = stmt {
                        if matches!(expr, Expr::Return { .. } | Expr::Break { .. } | Expr::Continue { .. }) {
                            found_control_flow = true;
                        }
                    }
                }
                if found_control_flow && final_expr.is_some() {
                    if let Some(fe) = final_expr {
                        let span = fe.span();
                        let msg = format!("不可达代码: {} 后的代码永远不会执行", "return/break/continue");
                        self.add_warning(msg, span);
                    }
                }

                // 推断所有语句
                for stmt in statements {
                    self.infer_statement(stmt, &mut current_env);
                }

                // 推断最终表达式
                let block_type = if let Some(expr) = final_expr {
                    self.infer_expr(expr, &current_env)
                } else if let Some(Statement::Expression { expr, .. }) = statements.last() {
                    // 如果没有 final_expr，检查最后一个语句是否是 return/break/continue 表达式
                    // 这些控制流表达式已在上面的语句循环中推断过，直接复用缓存类型避免重复检查与重复诊断
                    if matches!(
                        expr,
                        Expr::Return { .. } | Expr::Break { .. } | Expr::Continue { .. }
                    ) {
                        self.expr_types
                            .get(&(expr as *const Expr))
                            .cloned()
                            .unwrap_or(Type::Unit)
                    } else {
                        Type::Unit
                    }
                } else {
                    Type::Unit
                };

                if let Some((saved_sigs, saved_schemes)) = saved_nested_fns {
                    self.function_signatures = saved_sigs;
                    self.function_schemes = saved_schemes;
                }
                self.block_depth -= 1;

                block_type
            }

            Expr::Boolean { .. } => Type::bool(),

            Expr::Constructor { name, args, span } => {
                // 首先检查是否是已知的内置构造器
                match name.as_str() {
                    "True" | "False" => Type::bool(),
                    "Some" | "None" => {
                        // 根据参数推断Option的内部类型
                        if let Some(arg_expr) = args.get(0) {
                            let arg_type = self.infer_expr(arg_expr, env);
                            Type::option(arg_type)
                        } else {
                            Type::option(Type::Var(self.fresh_type_var()))
                        }
                    }
                    "Ok" => {
                        // Ok(value) 构造 Result<T, E>
                        if let Some(arg_expr) = args.get(0) {
                            let ok_type = self.infer_expr(arg_expr, env);
                            Type::result(ok_type, Type::Var(self.fresh_type_var()))
                        } else {
                            self.add_error(TypeCheckError::InvalidConstructor {
                                name: name.clone(),
                                span: *span,
                            });
                            Type::Unknown
                        }
                    }
                    "Err" => {
                        // Err(error) 构造 Result<T, E>
                        if let Some(arg_expr) = args.get(0) {
                            let err_type = self.infer_expr(arg_expr, env);
                            Type::result(Type::Var(self.fresh_type_var()), err_type)
                        } else {
                            self.add_error(TypeCheckError::InvalidConstructor {
                                name: name.clone(),
                                span: *span,
                            });
                            Type::Unknown
                        }
                    }
                    _ => {
                        // 检查是否是泛型 enum 的构造器
                        let mut found_generic = None;
                        for (gen_name, gen_def) in &self.generic_type_defs {
                            if let Type::Sum { variants, .. } = &gen_def.template {
                                if variants.iter().any(|v| v.name == *name) {
                                    found_generic = Some((gen_name.clone(), gen_def.type_params.clone(), variants.clone()));
                                    break;
                                }
                            }
                        }
                        if let Some((enum_name, type_params, variants)) = found_generic {
                            let variant = variants.iter().find(|v| v.name == *name).unwrap();
                            let mut inferred_args: HashMap<String, Type> = HashMap::new();
                            
                            if !variant.data_types.is_empty() {
                                if args.len() != variant.data_types.len() {
                                    self.add_error(TypeCheckError::InvalidConstructor {
                                        name: name.clone(),
                                        span: *span,
                                    });
                                    return Type::Unknown;
                                }
                                for (i, arg_expr) in args.iter().enumerate() {
                                    let arg_type = self.infer_expr(arg_expr, env);
                                    self.infer_type_params_from_value(
                                        &variant.data_types[i],
                                        &arg_type,
                                        &type_params,
                                        &mut inferred_args,
                                    );
                                }
                            } else if !args.is_empty() {
                                self.add_error(TypeCheckError::InvalidConstructor {
                                    name: name.clone(),
                                    span: *span,
                                });
                                return Type::Unknown;
                            }

                            let concrete_args: Vec<Type> = type_params.iter().map(|param| {
                                inferred_args.get(param).cloned().unwrap_or(Type::Var(self.fresh_type_var()))
                            }).collect();

                            let instantiated = self.instantiate_generic_type(&enum_name, &concrete_args);

                            return instantiated;
                        }

                        // 检查是否是环境中的构造器
                        if let Some(constructor_type) = env.get(name) {
                            // 如果是函数类型（有参数的构造器），需要应用参数
                            match constructor_type {
                                Type::Function {
                                    params,
                                    return_type,
                                    ..
                                } => {
                                    if !args.is_empty() {
                                        if params.len() == args.len() {
                                            for (i, arg_expr) in args.iter().enumerate() {
                                                let arg_type = self.infer_expr(arg_expr, env);
                                                self.add_constraint_with_context(
                                                    arg_type,
                                                    params[i].clone(),
                                                    arg_expr.span(),
                                                    "函数参数类型不匹配",
                                                );
                                            }
                                            (**return_type).clone()
                                        } else {
                                            self.add_error(TypeCheckError::InvalidConstructor {
                                                name: name.clone(),
                                                span: *span,
                                            });
                                            Type::Unknown
                                        }
                                    } else {
                                        self.add_error(TypeCheckError::InvalidConstructor {
                                            name: name.clone(),
                                            span: *span,
                                        });
                                        Type::Unknown
                                    }
                                }
                                _ => {
                                    // 无参数构造器
                                    if !args.is_empty() {
                                        self.add_error(TypeCheckError::InvalidConstructor {
                                            name: name.clone(),
                                            span: *span,
                                        });
                                        Type::Unknown
                                    } else {
                                        constructor_type.clone()
                                    }
                                }
                            }
                        } else {
                            // 对于未知构造器，创建一个类型变量
                            self.add_error(TypeCheckError::InvalidConstructor {
                                name: name.clone(),
                                span: *span,
                            });
                            Type::Unknown
                        }
                    }
                }
            }

            Expr::QualifiedConstructor {
                type_name,
                constructor_name,
                args,
                span,
            } => {
                // 检查类型是否存在：先查 custom_types，再查 generic_type_defs
                let sum_type = if let Some(sum_type) = self.custom_types.get(type_name).cloned() {
                    Some(sum_type)
                } else if self.generic_type_defs.contains_key(type_name) {
                    // 泛型类型：用 fresh type var 实例化
                    let param_count = self.generic_type_defs.get(type_name).unwrap().type_params.len();
                    let fresh_args: Vec<Type> = (0..param_count)
                        .map(|_| Type::Var(self.fresh_type_var()))
                        .collect();
                    Some(self.instantiate_generic_type(type_name, &fresh_args))
                } else {
                    None
                };

                if let Some(sum_type) = sum_type {
                    if let Type::Sum { name: _, variants } = &sum_type {
                        // 查找对应的构造器
                        if let Some(variant) = variants.iter().find(|v| v.name == *constructor_name)
                        {
                            if !args.is_empty() {
                                // 有参数的构造器
                                if !variant.data_types.is_empty() {
                                    // 检查参数数量是否匹配
                                    if args.len() == variant.data_types.len() {
                                        for (i, arg_expr) in args.iter().enumerate() {
                                            let arg_type = self.infer_expr(arg_expr, env);
                                            self.add_constraint_with_context(
                                                arg_type,
                                                variant.data_types[i].clone(),
                                                arg_expr.span(),
                                                "构造器参数类型不匹配",
                                            );
                                        }
                                        sum_type.clone()
                                    } else {
                                        self.add_error(TypeCheckError::InvalidConstructor {
                                            name: format!("{}::{}", type_name, constructor_name),
                                            span: *span,
                                        });
                                        Type::Unknown
                                    }
                                } else {
                                    self.add_error(TypeCheckError::InvalidConstructor {
                                        name: format!("{}::{}", type_name, constructor_name),
                                        span: *span,
                                    });
                                    Type::Unknown
                                }
                            } else {
                                // 无参数的构造器
                                if variant.data_types.is_empty() {
                                    sum_type.clone()
                                } else {
                                    self.add_error(TypeCheckError::InvalidConstructor {
                                        name: format!("{}::{}", type_name, constructor_name),
                                        span: *span,
                                    });
                                    Type::Unknown
                                }
                            }
                        } else {
                            self.add_error(TypeCheckError::InvalidConstructor {
                                name: format!("{}::{}", type_name, constructor_name),
                                span: *span,
                            });
                            Type::Unknown
                        }
                    } else {
                        self.add_error(TypeCheckError::InvalidConstructor {
                            name: format!("{}::{}", type_name, constructor_name),
                            span: *span,
                        });
                        Type::Unknown
                    }
                } else {
                    self.add_error(TypeCheckError::InvalidConstructor {
                        name: format!("{}::{}", type_name, constructor_name),
                        span: *span,
                    });
                    Type::Unknown
                }
            }

            Expr::Match { expr, arms, span } => {
                let expr_type = self.infer_expr(expr, env);

                if arms.is_empty() {
                    self.add_error(TypeCheckError::EmptyMatch { span: *span });
                    return Type::Unknown;
                }

                // 逐个分支进行模式检查与分支体推断，并收集每个分支新绑定的模式变量（用于 or-pattern 一致性校验）
                let mut result_type: Option<Type> = None;
                let mut arm_bound_vars: Vec<HashMap<String, (Type, karte_diagnostics::Span)>> =
                    Vec::with_capacity(arms.len());

                for (idx, arm) in arms.iter().enumerate() {
                    let mut arm_env = env.clone();
                    let mut var_spans = HashMap::new();
                    Self::collect_pattern_var_names(&arm.pattern, &mut var_spans);

                    self.check_pattern(&arm.pattern, &expr_type, &mut arm_env);

                    let mut bound_map = HashMap::new();
                    for (var_name, var_span) in var_spans {
                        if let Some(var_ty) = arm_env.get(&var_name).cloned() {
                            bound_map.insert(var_name, (var_ty, var_span));
                        }
                    }
                    arm_bound_vars.push(bound_map);

                    if let Some(ref guard) = arm.guard {
                        let guard_type = self.infer_expr(guard, &arm_env);
                        self.add_constraint_with_context(
                            guard_type.clone(),
                            Type::bool(),
                            guard.span(),
                            format!("match guard 必须是 bool 类型, 实际为 `{}`", guard_type),
                        );
                    }

                    let arm_type = self.infer_expr(&arm.body, &arm_env);
                    if idx == 0 {
                        result_type = Some(arm_type);
                    } else if let Some(ref expected_res) = result_type {
                        self.add_constraint_with_context(
                            expected_res.clone(),
                            arm_type.clone(),
                            arm.body.span(),
                            format!(
                                "match 分支类型不一致: 期望 `{}`, 实际 `{}`",
                                expected_res, arm_type
                            ),
                        );
                    }
                }

                // Or-pattern 绑定一致性校验：
                // 解析器将 `P1 | P2 => body` 展开为共享同一非空 `arm.span` 与 `body.span()` 的相邻分支。
                // 要求所有备选分支绑定完全相同的变量名集合，且同名变量类型必须统一。
                {
                    let mut i = 0;
                    while i < arms.len() {
                        let arm_span = arms[i].span;
                        let body_span = arms[i].body.span();
                        let is_real_span = arm_span.start != 0 || arm_span.end != 0;
                        let mut j = i + 1;
                        if is_real_span {
                            while j < arms.len()
                                && arms[j].span == arm_span
                                && arms[j].body.span() == body_span
                            {
                                j += 1;
                            }
                        }
                        if j - i >= 2 {
                            self.validate_or_pattern_group(&arm_bound_vars[i..j], arm_span);
                        }
                        i = j;
                    }
                }

                // 将穷尽性与冗余性检查登记到延迟队列，在约束求解完成后以解析后的具体 scrutinee 类型执行 Maranget 检查
                self.pending_exhaustiveness_checks
                    .push(PendingExhaustivenessCheck {
                        scrutinee_type: expr_type,
                        patterns: arms.iter().map(|arm| arm.pattern.clone()).collect(),
                        has_guard: arms.iter().map(|arm| arm.guard.is_some()).collect(),
                        span: *span,
                    });

                result_type.unwrap_or(Type::Unknown)
            }

            Expr::If {
                condition,
                then_branch,
                else_branch,
                span: _,
            } => {
                // 🔧 检测 if 条件中的赋值（常见错误: if x = 5 而非 if x == 5）
                if let Expr::Assignment { .. } = condition.as_ref() {
                    self.add_warning(
                        "if 条件中使用了赋值操作 (=)，请确认是否应该使用比较操作 (==)".to_string(),
                        condition.span(),
                    );
                }

                // 🔧 检测条件中的非零数字字面量（始终为 true）
                if let Expr::Number { value: n, .. } = condition.as_ref() {
                    if *n != 0 {
                        self.add_warning(
                            "if 条件是一个非零数字字面量, 始终为 true".to_string(),
                            condition.span(),
                        );
                    } else {
                        self.add_warning(
                            "if 条件是数字 0, 始终为 false".to_string(),
                            condition.span(),
                        );
                    }
                }

                // 🔧 检测始终为 true/false 的条件
                if let Expr::Boolean { value, .. } = condition.as_ref() {
                    if *value {
                        self.add_warning(
                            "if 条件始终为 true, 这个分支总是会被执行".to_string(),
                            condition.span(),
                        );
                    } else {
                        self.add_warning(
                            "if 条件始终为 false, 这个分支永远不会被执行".to_string(),
                            condition.span(),
                        );
                    }
                }

                // 推断条件的类型，条件可以是布尔或数字类型（非零为 true）
                let condition_type = self.infer_expr(condition, env);
                // 允许 number 和 bool 作为条件
                match condition_type {
                    Type::Number | Type::Int(_) | Type::Bool => {}
                    _ => self.add_constraint_with_context(condition_type.clone(), Type::bool(), condition.span(), 
                        format!("if 条件必须是 bool 或 number 类型, 实际为 `{}`", condition_type)),
                };

                // 推断then分支的类型
                let then_type = self.infer_expr(then_branch, env);

                // 推断else分支的类型（如果存在）
                if let Some(else_branch) = else_branch {
                    let else_type = self.infer_expr(else_branch, env);
                    // 约束：then和else分支的类型必须兼容
                    // 特殊处理：如果一个分支是 Unit 或 Never（底类型），if-else 返回另一个分支的类型
                    match (&then_type, &else_type) {
                        (Type::Never, _) => else_type,
                        (_, Type::Never) => then_type.clone(),
                        (Type::Unit, _) => else_type,
                        (_, Type::Unit) => then_type.clone(),
                        _ => {
                            self.add_constraint_with_context(
                                then_type.clone(),
                                else_type.clone(),
                                else_branch.span(),
                                format!("if-else 分支类型不一致: then 分支为 `{}`, else 分支为 `{}`", then_type, else_type),
                            );
                            then_type
                        }
                    }
                } else {
                    // 如果没有else分支，if表达式返回unit类型
                    // 但不强制then分支必须是unit（允许表达式求值但丢弃结果）
                    Type::Unit
                }
            }

            Expr::While {
                condition, body, ..
            } => {
                // 🔧 检测 while 条件中的赋值
                if let Expr::Assignment { .. } = condition.as_ref() {
                    self.add_warning(
                        "while 条件中使用了赋值操作 (=)，请确认是否应该使用比较操作 (==)".to_string(),
                        condition.span(),
                    );
                }

                // 🔧 检测 while false（循环体永远不会执行）
                if let Expr::Boolean { value: false, .. } = condition.as_ref() {
                    self.add_warning(
                        "while 条件始终为 false, 循环体永远不会被执行".to_string(),
                        condition.span(),
                    );
                }

                // 🔧 检测数字字面量作为 while 条件
                if let Expr::Number { value: n, .. } = condition.as_ref() {
                    if *n == 0 {
                        self.add_warning(
                            "while 条件是数字 0, 循环体永远不会被执行".to_string(),
                            condition.span(),
                        );
                    }
                    // 不警告 while 42，因为可能是有意的无限循环
                }

                // 条件可以是布尔或数字类型（非零为 true）
                let condition_type = self.infer_expr(condition, env);
                match condition_type {
                    Type::Number | Type::Int(_) | Type::Bool => {}
                    _ => self.add_constraint_with_context(condition_type.clone(), Type::bool(), condition.span(), 
                        format!("while 条件必须是 bool 或 number 类型, 实际为 `{}`", condition_type)),
                };

                // while循环的body可以是任何类型，但while表达式本身返回Unit
                self.loop_depth += 1;
                self.infer_expr(body, env);
                self.loop_depth -= 1;
                Type::Unit
            }

            Expr::StructLiteral { name, fields, span } => {
                // 首先检查是否是泛型 struct，如果是则推断类型参数
                if let Some(gen_def) = self.generic_type_defs.get(name).cloned() {
                    if let Type::Struct { fields: template_fields, .. } = &gen_def.template {
                        // 检查字段数量匹配
                        if fields.len() != template_fields.len() {
                            // 计算缺少的字段
                            let provided_names: Vec<&str> = fields.iter().map(|f| f.name.as_str()).collect();
                            let missing: Vec<String> = template_fields.iter()
                                .filter_map(|f| {
                                    if !provided_names.contains(&f.name.as_str()) {
                                        Some(f.name.clone())
                                    } else {
                                        None
                                    }
                                })
                                .collect();
                            self.add_error(TypeCheckError::MissingFields {
                                struct_name: name.clone(),
                                expected: template_fields.len(),
                                found: fields.len(),
                                missing,
                                span: *span,
                            });
                            return Type::Unknown;
                        }

                        // 从字段值推断泛型参数
                        let mut inferred_args: HashMap<String, Type> = HashMap::new();
                        for field_init in fields {
                            if let Some(field_def) = template_fields.iter().find(|f| f.name == field_init.name) {
                                let field_value_type = self.infer_expr(&field_init.value, env);
                                // 尝试从字段类型推断泛型参数
                                self.infer_type_params_from_value(
                                    &field_def.field_type,
                                    &field_value_type,
                                    &gen_def.type_params,
                                    &mut inferred_args,
                                );
                            } else {
                                let available: Vec<String> = template_fields.iter().map(|f| f.name.clone()).collect();
                                self.add_error(TypeCheckError::UnknownField {
                                    struct_name: name.clone(),
                                    field_name: field_init.name.clone(),
                                    available_fields: available,
                                    span: field_init.span,
                                });
                            }
                        }

                        // 构建具体类型参数列表
                        let concrete_args: Vec<Type> = gen_def.type_params.iter().map(|param| {
                            inferred_args.get(param).cloned().unwrap_or(Type::Unknown)
                        }).collect();

                        // 实例化泛型类型
                        let instantiated = self.instantiate_generic_type(name, &concrete_args);

                        return instantiated;
                    }
                }

                // 查找非泛型结构体类型定义
                if let Some(struct_type) = self.custom_types.get(name).cloned() {
                    match struct_type {
                        Type::Struct {
                            name: struct_name,
                            fields: field_defs,
                        } => {
                            // 检查字段是否完整匹配
                            if fields.len() != field_defs.len() {
                                // 计算缺少的字段
                                let provided_names: Vec<&str> = fields.iter().map(|f| f.name.as_str()).collect();
                                let missing: Vec<String> = field_defs.iter()
                                    .filter_map(|f| {
                                        if !provided_names.contains(&f.name.as_str()) {
                                            Some(f.name.clone())
                                        } else {
                                            None
                                        }
                                    })
                                    .collect();
                                self.add_error(TypeCheckError::MissingFields {
                                    struct_name: struct_name.clone(),
                                    expected: field_defs.len(),
                                    found: fields.len(),
                                    missing,
                                    span: *span,
                                });
                                return Type::Unknown;
                            }

                            // 检查每个字段的类型
                            for field_init in fields {
                                if let Some(field_def) =
                                    field_defs.iter().find(|f| f.name == field_init.name)
                                {
                                    let field_value_type = self.infer_expr(&field_init.value, env);
                                    self.add_constraint_with_context(
                                        field_def.field_type.clone(),
                                        field_value_type,
                                        field_init.span,
                                    "结构体字段类型不匹配",
                                    );
                                } else {
                                    let available: Vec<String> = field_defs.iter().map(|f| f.name.clone()).collect();
                                    self.add_error(TypeCheckError::UnknownField {
                                        struct_name: struct_name.clone(),
                                        field_name: field_init.name.clone(),
                                        available_fields: available,
                                        span: field_init.span,
                                    });
                                }
                            }

                            // 返回结构体类型
                            Type::Struct {
                                name: struct_name,
                                fields: field_defs,
                            }
                        }
                        _ => {
                            self.add_error(TypeCheckError::NotAStruct {
                                name: name.clone(),
                                span: *span,
                            });
                            Type::Unknown
                        }
                    }
                } else {
                    self.add_error(TypeCheckError::UndefinedType {
                        name: name.clone(),
                        span: *span,
                    });
                    Type::Unknown
                }
            }
            Expr::ArrayLiteral { elements, span } => {
                if elements.is_empty() {
                    let elem_type = Type::Var(self.fresh_type_var());
                    Type::array(elem_type)
                } else {
                    let element_type = self.infer_expr(&elements[0], env);
                    for element in &elements[1..] {
                        let current_type = self.infer_expr(element, env);
                        self.add_constraint_with_context(element_type.clone(), current_type.clone(), element.span(), 
                            format!("数组元素类型不一致: 期望 `{}`, 实际 `{}`", element_type, current_type));
                    }
                    Type::array(element_type)
                }
            }
            Expr::FieldAccess {
                object,
                field,
                span,
            } => {
                let object_type = self.infer_expr(object, env);

                // 如果是引用类型，提取内部类型
                let actual_type = match &object_type {
                    Type::Reference { inner } => inner.as_ref(),
                    _ => &object_type,
                };

                // 字符串 .len 属性
                if matches!(actual_type, Type::String) {
                    if field == "len" {
                        return Type::Number;
                    } else {
                        self.add_error(TypeCheckError::NotAStruct {
                            name: format!("字符串类型没有属性 '{}'", field),
                            span: *span,
                        });
                        return Type::Unknown;
                    }
                }

                match actual_type {
                    Type::Struct { name: struct_name, fields } => {
                        if let Some(field_def) = fields.iter().find(|f| f.name == *field) {
                            field_def.field_type.clone()
                        } else {
                            let available: Vec<String> = fields.iter().map(|f| f.name.clone()).collect();
                            self.add_error(TypeCheckError::UnknownField {
                                struct_name: struct_name.clone(),
                                field_name: field.clone(),
                                available_fields: available,
                                span: *span,
                            });
                            Type::Unknown
                        }
                    }
                    Type::Var(_) => {
                        // 对于类型变量，我们不能立即确定字段类型，需要更复杂的约束求解
                        // 简化处理：返回一个新的类型变量
                        Type::Var(self.fresh_type_var())
                    }
                    Type::Unknown => Type::Unknown,
                    _ => {
                        self.add_error(TypeCheckError::NotAStruct {
                            name: "".to_string(),
                            span: *span,
                        });
                        Type::Unknown
                    }
                }
            }
            Expr::ArrayLen { array, span } => {
                let array_type = self.infer_expr(array, env);
                match array_type {
                    Type::Array { .. } => Type::Number,
                    Type::String => Type::Number,
                    Type::Reference { inner } => match *inner {
                        Type::Array { .. } => Type::Number,
                        Type::String => Type::Number,
                        other => {
                            self.add_error(TypeCheckError::TypeMismatch {
                                expected: Type::array(Type::Unknown),
                                found: Type::Reference {
                                    inner: Box::new(other),
                                },
                                span: *span,
                                context: Some("len() 的参数必须是数组或字符串".to_string()),
                            });
                            Type::Unknown
                        }
                    },
                    Type::Var(_) => {
                        let element_var = Type::Var(self.fresh_type_var());
                        let expected = Type::array(element_var);
                        self.add_constraint_with_context(array_type.clone(), expected, array.span(), 
                            format!("数组类型不匹配: 期望数组, 实际 `{}`", array_type));
                        Type::Number
                    }
                    Type::Unknown => Type::Unknown,
                    Type::Number => {
                        self.add_error(TypeCheckError::BuiltinFunctionError {
                            function: "len".to_string(),
                            message: "expects an array or string, but got a number. len() measures the length of arrays and strings, not numbers.".to_string(),
                            span: *span,
                        });
                        Type::Unknown
                    }
                    other => {
                        self.add_error(TypeCheckError::BuiltinFunctionError {
                            function: "len".to_string(),
                            message: format!("expects an array or string, but got {}", other),
                            span: *span,
                        });
                        Type::Unknown
                    }
                }
            }
            Expr::Abs { value, span } => {
                let value_type = self.infer_expr(value, env);
                match value_type {
                    Type::Number => Type::Number,
                    Type::Unknown => Type::Unknown,
                    other => {
                        self.add_error(TypeCheckError::TypeMismatch {
                            expected: Type::Number,
                            found: other,
                            span: *span,
                            context: Some("abs() 的参数必须是 number 类型".to_string()),
                        });
                        Type::Unknown
                    }
                }
            }
            Expr::Min { left, right, span } => {
                let left_type = self.infer_expr(left, env);
                let right_type = self.infer_expr(right, env);
                let mut ok = true;
                if left_type != Type::Number && left_type != Type::Unknown {
                    self.add_error(TypeCheckError::TypeMismatch {
                        expected: Type::Number,
                        found: left_type,
                        span: left.span(),
                        context: Some("min() 的左操作数必须是 number 类型".to_string()),
                    });
                    ok = false;
                }
                if right_type != Type::Number && right_type != Type::Unknown {
                    self.add_error(TypeCheckError::TypeMismatch {
                        expected: Type::Number,
                        found: right_type,
                        span: right.span(),
                        context: Some("min() 的右操作数必须是 number 类型".to_string()),
                    });
                    ok = false;
                }
                if ok { Type::Number } else { Type::Unknown }
            }
            Expr::Max { left, right, span } => {
                let left_type = self.infer_expr(left, env);
                let right_type = self.infer_expr(right, env);
                let mut ok = true;
                if left_type != Type::Number && left_type != Type::Unknown {
                    self.add_error(TypeCheckError::TypeMismatch {
                        expected: Type::Number,
                        found: left_type,
                        span: left.span(),
                        context: Some("max() 的左操作数必须是 number 类型".to_string()),
                    });
                    ok = false;
                }
                if right_type != Type::Number && right_type != Type::Unknown {
                    self.add_error(TypeCheckError::TypeMismatch {
                        expected: Type::Number,
                        found: right_type,
                        span: right.span(),
                        context: Some("max() 的右操作数必须是 number 类型".to_string()),
                    });
                    ok = false;
                }
                if ok { Type::Number } else { Type::Unknown }
            }
            Expr::Clamp { value, min_val, max_val, span } => {
                let value_type = self.infer_expr(value, env);
                let min_type = self.infer_expr(min_val, env);
                let max_type = self.infer_expr(max_val, env);
                let mut ok = true;
                if value_type != Type::Number && value_type != Type::Unknown {
                    self.add_error(TypeCheckError::TypeMismatch {
                        expected: Type::Number,
                        found: value_type,
                        span: value.span(),
                        context: Some("clamp() 的值参数必须是 number 类型".to_string()),
                    });
                    ok = false;
                }
                if min_type != Type::Number && min_type != Type::Unknown {
                    self.add_error(TypeCheckError::TypeMismatch {
                        expected: Type::Number,
                        found: min_type,
                        span: min_val.span(),
                        context: Some("clamp() 的最小值参数必须是 number 类型".to_string()),
                    });
                    ok = false;
                }
                if max_type != Type::Number && max_type != Type::Unknown {
                    self.add_error(TypeCheckError::TypeMismatch {
                        expected: Type::Number,
                        found: max_type,
                        span: max_val.span(),
                        context: Some("clamp() 的最大值参数必须是 number 类型".to_string()),
                    });
                    ok = false;
                }
                if ok { Type::Number } else { Type::Unknown }
            }
            Expr::StrIndex { string, index, span } => {
                let string_type = self.infer_expr(string, env);
                let index_type = self.infer_expr(index, env);
                let mut ok = true;
                if string_type != Type::String && string_type != Type::Unknown {
                    self.add_error(TypeCheckError::TypeMismatch {
                        expected: Type::String,
                        found: string_type,
                        span: string.span(),
                        context: Some("字符串索引操作要求 string 类型".to_string()),
                    });
                    ok = false;
                }
                if index_type != Type::Number && index_type != Type::Unknown {
                    self.add_error(TypeCheckError::TypeMismatch {
                        expected: Type::Number,
                        found: index_type,
                        span: index.span(),
                        context: Some("字符串索引要求 number 类型索引".to_string()),
                    });
                    ok = false;
                }
                if ok { Type::Number } else { Type::Unknown }
            }
            Expr::CharAt { string, index, span } => {
                let string_type = self.infer_expr(string, env);
                let index_type = self.infer_expr(index, env);
                let mut ok = true;
                if string_type != Type::String && string_type != Type::Unknown {
                    self.add_error(TypeCheckError::TypeMismatch {
                        expected: Type::String,
                        found: string_type,
                        span: string.span(),
                        context: Some("charAt() 的字符串参数必须是 string 类型".to_string()),
                    });
                    ok = false;
                }
                if index_type != Type::Number && index_type != Type::Unknown {
                    self.add_error(TypeCheckError::TypeMismatch {
                        expected: Type::Number,
                        found: index_type,
                        span: index.span(),
                        context: Some("charAt() 的索引参数必须是 number 类型".to_string()),
                    });
                    ok = false;
                }
                if ok { Type::String } else { Type::Unknown }
            }
            Expr::Substring { string, start, length, span } => {
                let string_type = self.infer_expr(string, env);
                let start_type = self.infer_expr(start, env);
                let length_type = self.infer_expr(length, env);
                let mut ok = true;
                if string_type != Type::String && string_type != Type::Unknown {
                    self.add_error(TypeCheckError::TypeMismatch {
                        expected: Type::String,
                        found: string_type,
                        span: string.span(),
                        context: Some("substring() 的字符串参数必须是 string 类型".to_string()),
                    });
                    ok = false;
                }
                if start_type != Type::Number && start_type != Type::Unknown {
                    self.add_error(TypeCheckError::TypeMismatch {
                        expected: Type::Number,
                        found: start_type,
                        span: start.span(),
                        context: Some("substring() 的起始位置必须是 number 类型".to_string()),
                    });
                    ok = false;
                }
                if length_type != Type::Number && length_type != Type::Unknown {
                    self.add_error(TypeCheckError::TypeMismatch {
                        expected: Type::Number,
                        found: length_type,
                        span: length.span(),
                        context: Some("substring() 的长度参数必须是 number 类型".to_string()),
                    });
                    ok = false;
                }
                if ok { Type::String } else { Type::Unknown }
            }
            Expr::StrContains { string, char_code, span } => {
                let string_type = self.infer_expr(string, env);
                let char_code_type = self.infer_expr(char_code, env);
                let mut ok = true;
                if string_type != Type::String && string_type != Type::Unknown {
                    self.add_error(TypeCheckError::TypeMismatch {
                        expected: Type::String,
                        found: string_type,
                        span: string.span(),
                        context: Some("字符串查找操作要求 string 类型".to_string()),
                    });
                    ok = false;
                }
                if char_code_type != Type::Number && char_code_type != Type::Unknown {
                    self.add_error(TypeCheckError::TypeMismatch {
                        expected: Type::Number,
                        found: char_code_type,
                        span: char_code.span(),
                        context: Some("字符串查找的子串参数必须是 string 或 number 类型".to_string()),
                    });
                    ok = false;
                }
                if ok { Type::Number } else { Type::Unknown }
            }
            Expr::SplitCount { string, separator, span } => {
                let string_type = self.infer_expr(string, env);
                let sep_type = self.infer_expr(separator, env);
                let mut ok = true;
                if string_type != Type::String && string_type != Type::Unknown {
                    self.add_error(TypeCheckError::TypeMismatch {
                        expected: Type::String,
                        found: string_type,
                        span: string.span(),
                        context: Some("字符串分割操作要求 string 类型".to_string()),
                    });
                    ok = false;
                }
                if sep_type != Type::Number && sep_type != Type::Unknown {
                    self.add_error(TypeCheckError::TypeMismatch {
                        expected: Type::Number,
                        found: sep_type,
                        span: separator.span(),
                        context: Some("字符串分割的分隔符参数类型不匹配".to_string()),
                    });
                    ok = false;
                }
                if ok { Type::Number } else { Type::Unknown }
            }
            Expr::Trim { string, span } => {
                let string_type = self.infer_expr(string, env);
                if string_type != Type::String && string_type != Type::Unknown {
                    self.add_error(TypeCheckError::TypeMismatch {
                        expected: Type::String,
                        found: string_type,
                        span: string.span(),
                        context: Some("trim() 的参数必须是 string 类型".to_string()),
                    });
                    Type::Unknown
                } else {
                    Type::String
                }
            }
            Expr::CharToString { expr, span } => {
                let expr_type = self.infer_expr(expr, env);
                let mut ok = true;
                if expr_type != Type::Number && expr_type != Type::Unknown {
                    self.add_error(TypeCheckError::TypeMismatch {
                        expected: Type::Number,
                        found: expr_type,
                        span: expr.span(),
                        context: Some("char_to_string() 的参数必须是 number 类型（字符编码）".to_string()),
                    });
                    ok = false;
                }
                if ok { Type::String } else { Type::Unknown }
            }
            Expr::ToString { expr, span } => {
                let expr_type = self.infer_expr(expr, env);
                let mut ok = true;
                if expr_type != Type::Number && expr_type != Type::Unknown {
                    self.add_error(TypeCheckError::TypeMismatch {
                        expected: Type::Number,
                        found: expr_type,
                        span: expr.span(),
                        context: Some("to_string() 的参数必须是 number 类型".to_string()),
                    });
                    ok = false;
                }
                if ok { Type::String } else { Type::Unknown }
            }
            Expr::Index { array, index, span } => {
                let array_type = self.infer_expr(array, env);
                let index_type = self.infer_expr(index, env);
                self.add_constraint_with_context(index_type.clone(), Type::Number, index.span(), 
                    format!("数组索引必须是 number 类型, 实际为 `{}`", index_type));

                match array_type {
                    Type::Array { element } => *element,
                    Type::String => Type::Number,
                    Type::Reference { inner } => match *inner {
                        Type::Array { element } => *element,
                        Type::String => Type::Number,
                        other => {
                            self.add_error(TypeCheckError::TypeMismatch {
                                expected: Type::array(Type::Unknown),
                                found: Type::Reference {
                                    inner: Box::new(other),
                                },
                                span: *span,
                                context: Some("数组元素类型访问：表达式必须是数组类型".to_string()),
                            });
                            Type::Unknown
                        }
                    },
                    Type::Var(_) => {
                        let element_var = Type::Var(self.fresh_type_var());
                        let expected = Type::array(element_var.clone());
                        self.add_constraint_with_context(array_type.clone(), expected, array.span(), 
                            format!("数组类型不匹配: 期望数组, 实际 `{}`", array_type));
                        element_var
                    }
                    Type::Unknown => Type::Unknown,
                    other => {
                        self.add_error(TypeCheckError::TypeMismatch {
                            expected: Type::array(Type::Unknown),
                            found: other,
                            span: *span,
                            context: Some("数组元素类型访问：表达式必须是数组类型".to_string()),
                        });
                        Type::Unknown
                    }
                }
            }

            Expr::TupleLiteral { elements, span } => {
                let elem_types: Vec<Type> = elements
                    .iter()
                    .map(|e| self.infer_expr(e, env))
                    .collect();
                Type::tuple(elem_types)
            }
            Expr::TupleAccess { object, index, span } => {
                let obj_type = self.infer_expr(object, env);
                // 自动解引用
                let actual_type = match &obj_type {
                    Type::Reference { inner } => inner.as_ref(),
                    _ => &obj_type,
                };
                match actual_type {
                    Type::Tuple(types) => {
                        if *index >= types.len() {
                            self.add_error(TypeCheckError::IndexOutOfBounds {
                                index: *index as i64,
                                length: types.len() as i64,
                                span: *span,
                            });
                            Type::Unknown
                        } else {
                            types[*index].clone()
                        }
                    }
                    Type::Var(_) => {
                        // 类型变量，无法立即确定，返回新的类型变量
                        Type::Var(self.fresh_type_var())
                    }
                    Type::Unknown => Type::Unknown,
                    _ => {
                        self.add_error(TypeCheckError::NotAStruct {
                            name: format!("不是元组类型，无法使用 .{} 索引访问", index),
                            span: *span,
                        });
                        Type::Unknown
                    }
                }
            }

            Expr::Reference { expr, .. } => {
                // 引用表达式的类型是对内部表达式类型的引用
                let inner_type = self.infer_expr(expr, env);
                Type::reference(inner_type)
            }

            Expr::Dereference { expr, span } => {
                // 解引用表达式：从引用类型中提取内部类型
                let expr_type = self.infer_expr(expr, env);
                match expr_type {
                    Type::Reference { inner } => *inner,
                    // 类型变量：添加约束，要求该类型变量必须为引用类型
                    Type::Var(_) => {
                        let inner_type = Type::Var(self.fresh_type_var());
                        let expected_ref_type = Type::reference(inner_type.clone());
                        self.add_constraint_with_context(expr_type.clone(), expected_ref_type, *span, 
                            format!("解引用操作要求引用类型 (&T), 但操作数为 `{}`", expr_type));
                        inner_type
                    }
                    _ => {
                        // 创建一个占位符引用类型用于错误报告
                        let expected_ref_type = Type::reference(Type::Unknown);
                        self.add_error(TypeCheckError::TypeMismatch {
                            expected: expected_ref_type,
                            found: expr_type.clone(),
                            span: *span,
                            context: Some(format!("解引用操作要求引用类型 (&T), 但操作数为 `{}`", expr_type)),
                        });
                        Type::Unknown
                    }
                }
            }

            Expr::HeapAllocate { value, .. } => {
                let inner_type = self.infer_expr(value, env);
                Type::reference(inner_type)
            }

            Expr::HeapFree { pointer, span } => {
                let pointer_type = self.infer_expr(pointer, env);
                match pointer_type {
                    Type::Reference { .. } => Type::Unit,
                    _ => {
                        let expected = Type::reference(Type::Unknown);
                        self.add_error(TypeCheckError::TypeMismatch {
                            expected,
                            found: pointer_type.clone(),
                            span: *span,
                            context: Some(format!("释放操作要求引用类型 (&T), 但操作数为 `{}`", pointer_type)),
                        });
                        Type::Unit
                    }
                }
            }

            Expr::Retain { pointer, span } | Expr::Release { pointer, span } => {
                let pointer_type = self.infer_expr(pointer, env);
                match pointer_type {
                    Type::Reference { .. } => Type::Unit,
                    _ => {
                        let expected = Type::reference(Type::Unknown);
                        self.add_error(TypeCheckError::TypeMismatch {
                            expected,
                            found: pointer_type,
                            span: *span,
                            context: Some("引用赋值操作要求引用类型 (&T)".to_string()),
                        });
                        Type::Unit
                    }
                }
            }

            Expr::UnsafeLoad { addr, byte_size, span } => {
                let addr_type = self.infer_expr(addr, env);
                if addr_type != Type::Number {
                    self.add_error(TypeCheckError::TypeMismatch {
                        expected: Type::Number,
                        found: addr_type,
                        span: *span,
                        context: Some("unsafe_load 地址参数必须是 number 类型".to_string()),
                    });
                }
                Type::Number
            }

            Expr::UnsafeStore { addr, value, byte_size, span } => {
                let addr_type = self.infer_expr(addr, env);
                if addr_type != Type::Number {
                    self.add_error(TypeCheckError::TypeMismatch {
                        expected: Type::Number,
                        found: addr_type,
                        span: *span,
                        context: Some("unsafe_store 地址参数必须是 number 类型".to_string()),
                    });
                }
                let val_type = self.infer_expr(value, env);
                if val_type != Type::Number {
                    self.add_error(TypeCheckError::TypeMismatch {
                        expected: Type::Number,
                        found: val_type,
                        span: *span,
                        context: Some("unsafe_store 值参数必须是 number 类型".to_string()),
                    });
                }
                Type::Number
            }

            Expr::RuntimeGlobal { span: _, .. } => {
                Type::Number
            }

            Expr::GcRegOp { span: _, .. } => {
                Type::Number
            }

            Expr::Assignment {
                target,
                value,
                span,
            } => {
                // 🔧 检测无意义的自赋值 (x = x)
                if let (Expr::Identifier { name: target_name, .. }, Expr::Identifier { name: value_name, .. }) = 
                    (target.as_ref(), value.as_ref()) {
                    if target_name == value_name {
                        self.add_warning(
                            format!("变量 `{}` 被赋值为自身, 这可能是无意义的操作", target_name),
                            *span,
                        );
                    }
                }

                // 赋值表达式：检查目标是否可赋值，并统一类型
                let target_type = self.infer_expr(target, env);
                let value_type = self.infer_expr(value, env);

                // 检查赋值目标的有效性
                match &**target {
                    Expr::Identifier { .. } => {
                        // 变量赋值：统一类型
                        self.add_constraint_with_context(target_type.clone(), value_type.clone(), *span, 
                            format!("赋值类型不匹配: 变量为 `{}`, 值为 `{}`", target_type, value_type));
                    }
                    Expr::Constructor { args, .. } if args.is_empty() => {
                        // 大写字母开头的变量被 parser 误解析为零参数 Constructor
                        // 在赋值目标位置应视为普通变量
                        self.add_constraint_with_context(target_type.clone(), value_type.clone(), *span, 
                            format!("赋值类型不匹配: 变量为 `{}`, 值为 `{}`", target_type, value_type));
                    }
                    Expr::FieldAccess { .. } => {
                        // 字段赋值：统一类型
                        self.add_constraint_with_context(target_type.clone(), value_type.clone(), *span, 
                            format!("字段赋值类型不匹配: 字段为 `{}`, 值为 `{}`", target_type, value_type));
                    }
                    Expr::Index { .. } => {
                        // 数组下标赋值：统一类型
                        self.add_constraint_with_context(target_type.clone(), value_type.clone(), *span, 
                            format!("数组元素赋值类型不匹配: 元素为 `{}`, 值为 `{}`", target_type, value_type));
                    }
                    _ => {
                        // 其他表达式不能作为赋值目标
                        self.add_error(TypeCheckError::InvalidAssignmentTarget { span: *span });
                    }
                }

                // 赋值表达式返回单元类型
                Type::Unit
            }
            // ===== 代数效应（One-shot 效应系统 + 遗留语法过渡兼容） =====
            Expr::EffectPerform { tag, payload, .. } => {
                // 遗留整数标签 perform tag(payload)
                let _ = self.infer_expr(tag, env);
                let _ = self.infer_expr(payload, env);
                Type::Unknown
            }
            Expr::EffectPerformNamed {
                effect_name,
                op_name,
                args,
                span,
            } => {
                let arg_types: Vec<Type> = args.iter().map(|a| self.infer_expr(a, env)).collect();
                let effect_info = self.effect_defs.get(effect_name).cloned();
                match effect_info {
                    Some(info) => {
                        if let Some(op_sig) = info.operations.get(op_name).cloned() {
                            if op_sig.param_types.len() != arg_types.len() {
                                self.add_error(TypeCheckError::ArityMismatch {
                                    expected: op_sig.param_types.len(),
                                    found: arg_types.len(),
                                    span: *span,
                                });
                            } else {
                                for (i, (expected, found)) in
                                    op_sig.param_types.iter().zip(arg_types.iter()).enumerate()
                                {
                                    self.add_constraint_with_context(
                                        expected.clone(),
                                        found.clone(),
                                        args[i].span(),
                                        format!(
                                            "效应操作 `{}.{}` 第 {} 个参数类型不匹配",
                                            effect_name,
                                            op_name,
                                            i + 1
                                        ),
                                    );
                                }
                            }
                            // 将该效应发射到当前环境效应行
                            self.emit_effect_to_ambient(EffectId::new(effect_name), *span);
                            op_sig.return_type
                        } else {
                            self.add_error(TypeCheckError::EffectError {
                                error: EffectError::UndefinedEffectOperation {
                                    effect_name: effect_name.clone(),
                                    op_name: op_name.clone(),
                                },
                                span: *span,
                            });
                            Type::Unknown
                        }
                    }
                    None => {
                        self.add_error(TypeCheckError::EffectError {
                            error: EffectError::UndefinedEffect {
                                name: effect_name.clone(),
                            },
                            span: *span,
                        });
                        Type::Unknown
                    }
                }
            }
            Expr::EffectResume { value, span } => {
                let val_ty = self.infer_expr(value, env);
                match self.resume_stack.last().cloned() {
                    Some(ResumeContext::Structured {
                        expected_arg_type,
                        result_type,
                    }) => {
                        self.add_constraint_with_context(
                            expected_arg_type.clone(),
                            val_ty.clone(),
                            value.span(),
                            format!(
                                "`resume` 参数类型与效应操作返回类型不匹配: 期望 `{}`, 实际 `{}`",
                                expected_arg_type, val_ty
                            ),
                        );
                        result_type
                    }
                    Some(ResumeContext::Legacy) => Type::Unknown,
                    None => {
                        self.add_error(TypeCheckError::EffectError {
                            error: EffectError::ResumeOutsideHandler { span: *span },
                            span: *span,
                        });
                        Type::Unknown
                    }
                }
            }
            Expr::EffectHandle {
                tag,
                param,
                handler,
                body,
                ..
            } => {
                // 遗留语法 `handle tag(param) { handler } in body`：
                // 修复旧 bug：handler 是表达式而非函数类型，允许 0-shot 非恢复处理器正常通过类型检查
                let _ = self.infer_expr(tag, env);
                let param_ty = Type::Var(self.fresh_type_var());
                let mut handler_env = env.clone();
                handler_env.insert(param.clone(), param_ty);

                self.resume_stack.push(ResumeContext::Legacy);
                let handler_ty = self.infer_expr(handler, &handler_env);
                self.resume_stack.pop();

                if let Err(err) = check_one_shot_linearity(handler) {
                    self.add_error(TypeCheckError::EffectError {
                        error: err,
                        span: handler.span(),
                    });
                }

                let body_ty = self.infer_expr(body, env);
                if !matches!(handler_ty, Type::Unknown) && !matches!(body_ty, Type::Unknown) {
                    self.add_constraint_with_context(
                        body_ty.clone(),
                        handler_ty,
                        handler.span(),
                        "effect handler 返回值类型与 body 不匹配",
                    );
                }
                body_ty
            }
            Expr::EffectHandleStructured {
                body,
                arms,
                return_clause,
                span,
            } => {
                // 收集当前 handle 所处理的效应集合 H
                let mut handled_effects: BTreeSet<EffectId> = BTreeSet::new();
                for arm in arms {
                    handled_effects.insert(EffectId::new(&arm.effect_name));
                }

                // 1. 在独立的新鲜开放效应行下推断 body，并先求解 body 局部约束以执行效应消除
                let body_row_var = self.effect_unifier.fresh_row_var();
                let body_row = EffectRow::open(body_row_var);
                let saved_constraints = std::mem::take(&mut self.constraints);
                let saved_eff_constraints = std::mem::take(&mut self.effect_constraints);
                self.ambient_effect_stack.push(body_row.clone());

                let body_ty = self.infer_expr(body, env);

                self.ambient_effect_stack.pop();
                self.solve_constraints();
                self.solve_effect_constraints();
                self.constraints = saved_constraints;
                self.effect_constraints = saved_eff_constraints;

                // 2. 效应消除：从 body 产生的效应中移除 handled_effects，仅把剩余未处理效应传播到外层环境
                let remaining = self
                    .effect_unifier
                    .eliminate_effects(&body_row, &handled_effects);
                for rem_eff in &remaining.effects {
                    self.emit_effect_to_ambient(rem_eff.clone(), *span);
                }

                // 3. 确定 handle 表达式的最终结果类型（由可选 return(v) => ... 子句决定，默认等于 body_ty）
                let resolved_body_ty = self.apply_substitution(body_ty);
                let handle_result_ty = if let Some(rc) = return_clause {
                    let mut ret_env = env.clone();
                    ret_env.insert(rc.param.clone(), resolved_body_ty.clone());
                    self.handler_return_param_types.insert(
                        (rc.span.start, rc.span.end),
                        (rc.param.clone(), resolved_body_ty.clone()),
                    );
                    self.infer_expr(&rc.body, &ret_env)
                } else if matches!(resolved_body_ty, Type::Never) {
                    // body 永不正常返回（如必定触发 Fail.raise）时，结果类型由处理器分支确定
                    Type::Var(self.fresh_type_var())
                } else {
                    resolved_body_ty
                };

                // 4. 逐分支检查处理器参数、resume 类型、分支返回类型、One-shot 线性性与尾恢复分类
                let mut arm_analyses = Vec::with_capacity(arms.len());
                for arm in arms {
                    let op_sig = match self.effect_defs.get(&arm.effect_name) {
                        Some(info) => match info.operations.get(&arm.op_name).cloned() {
                            Some(sig) => Some(sig),
                            None => {
                                self.add_error(TypeCheckError::EffectError {
                                    error: EffectError::UndefinedEffectOperation {
                                        effect_name: arm.effect_name.clone(),
                                        op_name: arm.op_name.clone(),
                                    },
                                    span: arm.span,
                                });
                                None
                            }
                        },
                        None => {
                            self.add_error(TypeCheckError::EffectError {
                                error: EffectError::UndefinedEffect {
                                    name: arm.effect_name.clone(),
                                },
                                span: arm.span,
                            });
                            None
                        }
                    };

                    let mut arm_env = env.clone();
                    let mut recorded_arm_params: Vec<(String, Type)> = Vec::new();
                    let op_ret_ty = if let Some(sig) = op_sig {
                        if arm.params.len() != sig.param_types.len() {
                            self.add_error(TypeCheckError::ArityMismatch {
                                expected: sig.param_types.len(),
                                found: arm.params.len(),
                                span: arm.span,
                            });
                        }
                        for (pname, pty) in arm.params.iter().zip(sig.param_types.iter()) {
                            recorded_arm_params.push((pname.clone(), pty.clone()));
                            if pname != "_" {
                                arm_env.insert(pname.clone(), pty.clone());
                            }
                        }
                        sig.return_type
                    } else {
                        for pname in &arm.params {
                            recorded_arm_params.push((pname.clone(), Type::Unknown));
                            if pname != "_" {
                                arm_env.insert(pname.clone(), Type::Unknown);
                            }
                        }
                        Type::Unknown
                    };
                    self.handler_arm_param_types
                        .insert((arm.span.start, arm.span.end), recorded_arm_params);

                    // One-shot 线性检查与尾恢复静态分类
                    let resume_count = match check_one_shot_linearity(&arm.body) {
                        Ok(cnt) => cnt,
                        Err(err) => {
                            self.add_error(TypeCheckError::EffectError {
                                error: err,
                                span: arm.span,
                            });
                            crate::effects::ResumeCount::Multi
                        }
                    };
                    let tail_resumptive =
                        resume_count != crate::effects::ResumeCount::Multi
                            && is_tail_resumptive(&arm.body);
                    arm_analyses.push(HandlerArmAnalysis {
                        effect_name: arm.effect_name.clone(),
                        op_name: arm.op_name.clone(),
                        is_tail_resumptive: tail_resumptive,
                        resume_count,
                    });

                    // 在外层环境效应行下检查处理器分支体（deep handler 语义），并压入 resume 类型上下文
                    self.resume_stack.push(ResumeContext::Structured {
                        expected_arg_type: op_ret_ty,
                        result_type: handle_result_ty.clone(),
                    });
                    let arm_ty = self.infer_expr(&arm.body, &arm_env);
                    self.resume_stack.pop();

                    self.add_constraint_with_context(
                        handle_result_ty.clone(),
                        arm_ty.clone(),
                        arm.body.span(),
                        format!(
                            "效应处理器分支 `{}.{}` 的返回类型与 handle 结果类型不匹配: 期望 `{}`, 实际 `{}`",
                            arm.effect_name, arm.op_name, handle_result_ty, arm_ty
                        ),
                    );
                }

                let has_return_clause = return_clause.is_some();
                let all_tail_resumptive = !has_return_clause
                    && !arm_analyses.is_empty()
                    && arm_analyses.iter().all(|a| a.is_tail_resumptive);
                self.handler_analyses.insert(
                    expr_id,
                    HandlerAnalysis {
                        handled_effects,
                        arms: arm_analyses,
                        has_return_clause,
                        all_tail_resumptive,
                    },
                );

                handle_result_ty
            }

            Expr::TypeCast { expr, target_type, span } => {
                let inner_type = self.infer_expr(expr, env);
                let resolved_inner = self.apply_substitution(inner_type);
                let resolved_target = self.resolve_struct_field_from_parsed(target_type);

                let allowed = matches!(
                    (&resolved_inner, &resolved_target),
                    (Type::Number, Type::Number)
                        | (Type::Number, Type::Int(_))
                        | (Type::Int(_), Type::Number)
                        | (Type::Int(_), Type::Int(_))
                        | (Type::Number, Type::Float(_))
                        | (Type::Float(_), Type::Number)
                        | (Type::Int(_), Type::Float(_))
                        | (Type::Float(_), Type::Int(_))
                        | (Type::Float(_), Type::Float(_))
                        | (Type::Int(_), Type::Bool)
                        | (Type::Number, Type::Bool)
                        | (Type::Bool, Type::Number)
                        | (Type::Bool, Type::Int(_))
                        | (Type::Unknown, _)
                        | (_, Type::Unknown)
                        | (Type::Never, _)
                ) || (matches!(resolved_inner, Type::Var(_))
                    && (resolved_target.is_numeric() || resolved_target == Type::Bool));

                if !allowed {
                    self.add_error(TypeCheckError::TypeMismatch {
                        expected: resolved_target.clone(),
                        found: resolved_inner,
                        span: *span,
                        context: Some("不支持的类型转换 (as)".to_string()),
                    });
                }

                resolved_target
            }

            Expr::ForIn {
                var, start, end, body, inclusive: _, ..
            } => {
                // start 和 end 必须是数字类型
                let start_type = self.infer_expr(start, env);
                self.add_constraint_with_context(start_type.clone(), Type::Number, start.span(), 
                    format!("for 循环范围起始必须是 number 类型, 实际为 `{}`", start_type));
                let end_type = self.infer_expr(end, env);
                self.add_constraint_with_context(end_type.clone(), Type::Number, end.span(), 
                    format!("for 循环范围结束必须是 number 类型, 实际为 `{}`", end_type));

                // 循环变量是数字类型
                let mut loop_env = env.clone();
                loop_env.insert(var.clone(), Type::Number);

                // for 循环的 body 可以是任何类型，但 for 表达式本身返回 Unit
                self.loop_depth += 1;
                self.infer_expr(body, &loop_env);
                self.loop_depth -= 1;
                Type::Unit
            }

            Expr::ForArray { var, array, body, .. } => {
                let array_type = self.infer_expr(array, env);

                let element_type = match &array_type {
                    Type::Array { element } => element.as_ref().clone(),
                    _ => {
                        self.add_error(TypeCheckError::TypeMismatch {
                            expected: Type::array(Type::Unknown),
                            found: array_type.clone(),
                            span: array.span(),
                            context: Some(format!("for 循环的迭代对象必须是数组类型, 实际为 `{}`", array_type)),
                        });
                        Type::Number
                    }
                };

                let mut loop_env = env.clone();
                loop_env.insert(var.clone(), element_type);

                self.loop_depth += 1;
                self.infer_expr(body, &loop_env);
                self.loop_depth -= 1;
                Type::Unit
            }

            Expr::Break { span } => {
                if self.loop_depth == 0 {
                    self.add_error(TypeCheckError::InvalidControlFlow {
                        keyword: "break".to_string(),
                        message: "`break` 只能在循环内部使用".to_string(),
                        span: *span,
                    });
                }
                // break 返回 Unit（实际上会跳转，不会使用返回值）
                Type::Unit
            }

            Expr::Continue { span } => {
                if self.loop_depth == 0 {
                    self.add_error(TypeCheckError::InvalidControlFlow {
                        keyword: "continue".to_string(),
                        message: "`continue` 只能在循环内部使用".to_string(),
                        span: *span,
                    });
                }
                // continue 返回 Unit（实际上会跳转，不会使用返回值）
                Type::Unit
            }

            Expr::Return { value, span } => {
                let ret_ty = if let Some(v) = value {
                    self.infer_expr(v, env)
                } else {
                    Type::Unit
                };

                if let Some(expected_ret) = self.return_type_stack.last().cloned() {
                    self.add_constraint_with_context(
                        expected_ret.clone(),
                        ret_ty.clone(),
                        *span,
                        format!(
                            "`return` 返回值类型与函数返回类型不匹配: 期望 `{}`, 实际 `{}`",
                            expected_ret, ret_ty
                        ),
                    );
                } else {
                    self.add_error(TypeCheckError::InvalidControlFlow {
                        keyword: "return".to_string(),
                        message: "`return` 只能在函数内部使用".to_string(),
                        span: *span,
                    });
                }

                ret_ty
            }
        };

        // 同时写入稳定 ExprId 类型表与向后兼容指针表
        self.expr_types_by_id
            .insert(expr_id, inferred_type.clone());
        self.expr_types
            .insert(expr as *const Expr, inferred_type.clone());

        inferred_type
    }

    /// 推断语句并更新环境
    fn infer_statement(&mut self, stmt: &Statement, env: &mut TypeEnvironment) {
        match stmt {
            Statement::Let { name, pattern, value, type_annotation, span, .. } => {
                // 检查是否为解构模式绑定（如 let Point { x, y } = p）
                if let Some(pat) = pattern {
                    let value_type = self.infer_expr(value, env);
                    let mut var_spans = HashMap::new();
                    Self::collect_pattern_var_names(pat.as_ref(), &mut var_spans);
                    // 对解构模式进行类型检查，并绑定变量到 env
                    self.check_pattern(pat.as_ref(), &value_type, env);
                    // 记录解构模式中的变量定义与 LSP 推断类型
                    self.define_pattern_locals(pat.as_ref());
                    for (var_name, var_span) in var_spans {
                        if !var_name.starts_with("__tuple_tmp_") {
                            if let Some(var_ty) = env.get(&var_name).cloned() {
                                self.let_bindings.push(LetBindingInfo {
                                    name: var_name,
                                    span: var_span,
                                    inferred_type: var_ty,
                                    has_explicit_annotation: false,
                                });
                            }
                        }
                    }
                } else if let Expr::Lambda { .. } = value {
                    // 检查是否为递归闭包（let f = |...| { ... f ... }）
                    let rec_type_var = self.fresh_type_var();
                    let mut rec_env = env.clone();
                    rec_env.insert(name.clone(), Type::Var(rec_type_var));

                    // 推断 lambda 体，此时 f 在环境中
                    let value_type = self.infer_expr(value, &rec_env);

                    // 统一递归类型变量和实际推断出的类型
                    let _ = self.unify(
                        &Type::Var(rec_type_var),
                        &value_type,
                        *span,
                        &Type::Var(rec_type_var),
                        &value_type,
                    );

                    // 如果有类型标注，将标注类型与推断类型统一
                    if let Some(annotated_type) = type_annotation {
                        let resolved_ann = self.resolve_struct_field_from_parsed(annotated_type);
                        let _ = self.unify(
                            &resolved_ann,
                            &value_type,
                            *span,
                            &resolved_ann,
                            &value_type,
                        );
                    }

                    // 检查变量遮蔽（shadow）：循环内 let 遮蔽外层变量给出更精确的修复提示
                    if env.contains_key(name) && !name.starts_with('_') {
                        if self.loop_depth > 0 {
                            self.add_warning(
                                format!(
                                    "循环体内 `let {}` 遮蔽了外层变量 `{}`（不会修改外层变量；如需原地更新请直接赋值 `{} = ...`）",
                                    name, name, name
                                ),
                                *span,
                            );
                        } else {
                            self.add_warning(
                                format!("变量 `{}` 遮蔽了外层作用域中的同名变量", name),
                                *span,
                            );
                        }
                    }

                    env.insert(name.clone(), value_type.clone());
                    self.define_local(name, *span);
                    if !name.starts_with("__tuple_tmp_") {
                        self.let_bindings.push(LetBindingInfo {
                            name: name.clone(),
                            span: *span,
                            inferred_type: value_type,
                            has_explicit_annotation: type_annotation.is_some(),
                        });
                    }
                } else {
                    let value_type = self.infer_expr(value, env);

                    // 如果有类型标注，将标注类型与推断类型统一
                    if let Some(annotated_type) = type_annotation {
                        let resolved_ann = self.resolve_struct_field_from_parsed(annotated_type);
                        let _ = self.unify(
                            &resolved_ann,
                            &value_type,
                            *span,
                            &resolved_ann,
                            &value_type,
                        );
                    }

                    // 检查变量遮蔽（shadow）：循环内 let 遮蔽外层变量给出更精确的修复提示
                    if env.contains_key(name) && !name.starts_with('_') {
                        if self.loop_depth > 0 {
                            self.add_warning(
                                format!(
                                    "循环体内 `let {}` 遮蔽了外层变量 `{}`（不会修改外层变量；如需原地更新请直接赋值 `{} = ...`）",
                                    name, name, name
                                ),
                                *span,
                            );
                        } else {
                            self.add_warning(
                                format!("变量 `{}` 遮蔽了外层作用域中的同名变量", name),
                                *span,
                            );
                        }
                    }

                    env.insert(name.clone(), value_type.clone());
                    self.define_local(name, *span);
                    if !name.starts_with("__tuple_tmp_") {
                        self.let_bindings.push(LetBindingInfo {
                            name: name.clone(),
                            span: *span,
                            inferred_type: value_type,
                            has_explicit_annotation: type_annotation.is_some(),
                        });
                    }
                }
            }
            Statement::Expression { expr, .. } => {
                self.infer_expr(expr, env);
            }
            Statement::TypeDef { name, variants, type_params, .. } => {
                // 如果是泛型枚举，存储为模板
                if !type_params.is_empty() {
                    let sum_variants: Vec<crate::types::SumVariant> = variants
                        .iter()
                        .map(|variant| {
                            crate::types::SumVariant {
                                name: variant.name.clone(),
                                data_types: variant.data_types.clone(),
                            }
                        })
                        .collect();
                    let template = Type::sum(name.clone(), sum_variants);
                    self.generic_type_defs.insert(name.clone(), GenericTypeDef {
                        type_params: type_params.clone(),
                        template,
                    });
                    return;
                }

                // 解析变体 data_types 中的骨架占位符（递归枚举自引用等场景）
                let mut sum_variants = Vec::new();
                for variant in variants {
                    let mut resolved_data_types = Vec::new();
                    for dt in &variant.data_types {
                        resolved_data_types.push(self.resolve_struct_field_from_parsed(dt));
                    }
                    sum_variants.push(crate::types::SumVariant {
                        name: variant.name.clone(),
                        data_types: resolved_data_types,
                    });
                }

                let sum_type = Type::sum(name.clone(), sum_variants.clone());

                // 将类型添加到自定义类型表中
                self.custom_types.insert(name.clone(), sum_type.clone());

                // 为每个构造器添加类型到环境中
                for variant in &sum_variants {
                    if !variant.data_types.is_empty() {
                        // 有数据的构造器是函数类型
                        let constructor_type =
                            Type::function(variant.data_types.clone(), sum_type.clone());
                        env.insert(variant.name.clone(), constructor_type);
                    } else {
                        // 无数据的构造器直接是该类型
                        env.insert(variant.name.clone(), sum_type.clone());
                    }
                }
            }
            Statement::StructDef { name, fields, type_params, .. } => {
                // 如果是泛型结构体，存储为模板
                if !type_params.is_empty() {
                    let struct_fields: Vec<crate::types::StructField> = fields
                        .iter()
                        .map(|field| {
                            crate::types::StructField {
                                name: field.name.clone(),
                                field_type: field.field_type.clone(),
                            }
                        })
                        .collect();
                    let template = Type::struct_type(name.clone(), struct_fields);
                    self.generic_type_defs.insert(name.clone(), GenericTypeDef {
                        type_params: type_params.clone(),
                        template,
                    });
                    return;
                }

                // 构建结构体类型的字段
                // field.field_type 已经是 parser 生成的结构化 Type，但自定义类型名可能是骨架占位符
                // 需要用 process_struct_definitions 中创建的完整类型替换
                let mut struct_fields = Vec::new();
                for field in fields {
                    let resolved_type = self.resolve_struct_field_from_parsed(&field.field_type);
                    struct_fields.push(crate::types::StructField {
                        name: field.name.clone(),
                        field_type: resolved_type,
                    });
                }

                let struct_type = Type::struct_type(name.clone(), struct_fields);

                // 将类型添加到自定义类型表中
                self.custom_types.insert(name.clone(), struct_type);
            }
            Statement::Assignment { target, value, .. } => {
                // 赋值语句：推断目标和值的类型，并进行约束检查
                let target_type = self.infer_expr(target, env);
                let value_type = self.infer_expr(value, env);

                // 检查赋值目标的有效性
                match target {
                    Expr::Identifier { name, .. } => {
                        // 变量赋值：更新环境中的变量类型
                        if env.contains_key(name) {
                            // 变量已存在，统一类型
                            self.add_constraint_with_context(target_type.clone(), value_type.clone(), target.span(), 
                                format!("赋值类型不匹配: 变量 `{}` 为 `{}`, 值为 `{}`", name, target_type, value_type));
                            env.insert(name.clone(), value_type);
                        } else {
                            // 变量不存在，报告错误（或者可以选择自动创建）
                            let suggestion = self.suggest_variable(name, env);
                            self.add_error(TypeCheckError::UndefinedVariable {
                                name: name.clone(),
                                span: target.span(),
                                suggestion,
                            });
                        }
                    }
                    Expr::Constructor { name, args, .. } if args.is_empty() => {
                        // 大写字母开头的变量被 parser 误解析为零参数 Constructor
                        // 在赋值目标位置应视为普通变量
                        if env.contains_key(name) {
                            self.add_constraint_with_context(target_type.clone(), value_type.clone(), target.span(), 
                                format!("赋值类型不匹配: 变量 `{}` 为 `{}`, 值为 `{}`", name, target_type, value_type));
                            env.insert(name.clone(), value_type);
                        } else {
                            let suggestion = self.suggest_variable(name, env);
                            self.add_error(TypeCheckError::UndefinedVariable {
                                name: name.clone(),
                                span: target.span(),
                                suggestion,
                            });
                        }
                    }
                    Expr::FieldAccess { .. } => {
                        // 字段赋值：统一类型
                        self.add_constraint_with_context(target_type.clone(), value_type.clone(), target.span(), 
                            format!("字段赋值类型不匹配: 字段为 `{}`, 值为 `{}`", target_type, value_type));
                    }
                    Expr::Index { .. } => {
                        // 数组下标赋值：统一类型
                        self.add_constraint_with_context(target_type.clone(), value_type.clone(), target.span(), 
                            format!("数组元素赋值类型不匹配: 元素为 `{}`, 值为 `{}`", target_type, value_type));
                    }
                    _ => {
                        // 其他表达式不能作为赋值目标
                        self.add_error(TypeCheckError::InvalidAssignmentTarget {
                            span: target.span(),
                        });
                    }
                }
            }
            Statement::EffectDef {
                name, operations, ..
            } => {
                // 如果尚未预收集（例如块内局部效应声明），现场注册
                if !self.effect_defs.contains_key(name) {
                    self.register_effect_def(name, operations);
                }
            }
            Statement::FunctionDef {
                name,
                type_params,
                params,
                return_type,
                effects,
                is_kernel,
                is_pub,
                body,
                span,
            } => {
                // 如果是重复定义（已在 collect_function_definitions 中标记），报告错误并跳过函数体检查
                if self.duplicate_function_spans.contains(&(span.start, span.end)) {
                    self.add_error(TypeCheckError::DuplicateFunctionDefinition {
                        name: name.clone(),
                        span: *span,
                    });
                    return;
                }

                // kernel fn 不能显式声明非空效应行
                if *is_kernel {
                    if let Some(eff_ann) = effects {
                        if !eff_ann.is_pure() {
                            self.add_error(TypeCheckError::EffectError {
                                error: EffectError::EffectInKernel {
                                    kernel_name: name.clone(),
                                    effects: eff_ann.clone(),
                                },
                                span: *span,
                            });
                        }
                    }
                }

                // 从缓存中获取函数签名；若是未经过 hoisting 的局部/嵌套函数，现场构建并注册，避免 panic
                let signature = if let Some(sig) = self.function_signatures.get(name).cloned() {
                    sig
                } else {
                    let sig = self.build_function_signature(
                        type_params,
                        params,
                        return_type,
                        effects,
                        *is_kernel,
                        *is_pub,
                    );
                    self.function_signatures.insert(name.clone(), sig.clone());
                    let func_type = Type::Function {
                        params: sig.param_types.clone(),
                        return_type: Box::new(sig.return_type.clone()),
                        effects: sig.effects.clone(),
                    };
                    env.insert(name.clone(), func_type);
                    sig
                };

                // 记录函数定义
                self.define_local(name, *span);

                // 为函数体创建新的局部作用域
                self.push_local_scope();

                // 若函数带有显式泛型类型参数（如 fn id<T>），将其压入活跃作用域以支持函数体内的类型标注
                if !signature.type_param_vars.is_empty() {
                    self.active_type_params
                        .push(signature.type_param_vars.clone());
                }

                // 隔离函数体内的局部类型约束与效应约束，以便在 generalize 之前先求解函数体约束
                let saved_constraints = std::mem::take(&mut self.constraints);
                let saved_eff_constraints = std::mem::take(&mut self.effect_constraints);
                let saved_loop_depth = self.loop_depth;
                self.loop_depth = 0;
                self.return_type_stack.push(signature.return_type.clone());

                // 为函数体建立环境效应行：
                // - kernel fn / 显式 with 标注函数使用新鲜开放行收集实际效应，求解后对照声明校验以生成精确诊断
                // - 无标注普通函数直接使用 signature.effects（已为新鲜开放行）收集实际效应
                let body_ambient_row = if signature.has_explicit_effects || signature.is_kernel {
                    EffectRow::open(self.effect_unifier.fresh_row_var())
                } else {
                    signature.effects.clone()
                };
                self.ambient_effect_stack.push(body_ambient_row.clone());

                // 1. 创建新的作用域
                let mut func_env = env.clone();

                // 2. 将参数及其类型添加到函数环境中（使用缓存的类型）
                for (param, param_ty) in params.iter().zip(signature.param_types.iter()) {
                    func_env.insert(param.name.clone(), param_ty.clone());
                    self.define_local(&param.name, param.span);
                }

                // 3. 推断函数体类型
                let body_ty = self.infer_expr(body, &mut func_env);

                // 恢复环境效应行栈、返回类型栈、循环深度与泛型类型参数栈
                self.ambient_effect_stack.pop();
                self.return_type_stack.pop();
                self.loop_depth = saved_loop_depth;
                if !signature.type_param_vars.is_empty() {
                    self.active_type_params.pop();
                }

                // 4. 添加约束：函数体的类型必须与声明的返回类型一致
                self.add_constraint_with_context(
                    signature.return_type.clone(),
                    body_ty,
                    *span,
                    format!("函数 `{}` 的返回值类型与函数体不一致", name),
                );

                // 5. 先求解当前函数体的所有局部类型约束与效应约束，再恢复外层未求解约束
                self.solve_constraints();
                self.solve_effect_constraints();
                self.constraints = saved_constraints;
                self.effect_constraints = saved_eff_constraints;

                // 5b. 校验函数体的实际效应行是否满足 kernel / 显式 with / main 的效应要求
                let resolved_body_eff = self.effect_unifier.resolve(&body_ambient_row);
                let final_effects = if signature.is_kernel {
                    if !resolved_body_eff.effects.is_empty() {
                        self.add_error(TypeCheckError::EffectError {
                            error: EffectError::EffectInKernel {
                                kernel_name: name.clone(),
                                effects: EffectRow {
                                    effects: resolved_body_eff.effects,
                                    tail: None,
                                },
                            },
                            span: *span,
                        });
                    }
                    EffectRow::empty()
                } else if signature.has_explicit_effects {
                    let declared_eff = self.effect_unifier.resolve(&signature.effects);
                    if declared_eff.tail.is_none() {
                        for actual_eff in &resolved_body_eff.effects {
                            if !declared_eff.effects.contains(actual_eff) {
                                self.add_error(TypeCheckError::EffectError {
                                    error: EffectError::UnhandledEffect {
                                        effect: actual_eff.clone(),
                                        context: format!(
                                            "函数 `{}` 的效应声明 {} 不允许此效应",
                                            name, declared_eff
                                        ),
                                    },
                                    span: *span,
                                });
                            }
                        }
                    } else if let Err(err) = self
                        .effect_unifier
                        .unify_rows(&declared_eff, &resolved_body_eff)
                    {
                        self.add_error(TypeCheckError::EffectError {
                            error: err,
                            span: *span,
                        });
                    }
                    self.effect_unifier.resolve(&signature.effects)
                } else {
                    // main 函数的未处理效应检查统一在 check_program_with_context 末尾执行，
                    // 以支持 main 前向调用定义在后的私有效应推断函数
                    resolved_body_eff
                };

                // 6. 提前收集外层环境中的自由类型变量与效应行变量（含尚未检查的前向/互递归函数）
                let mut env_free_vars: HashSet<TypeVar> = HashSet::new();
                let mut env_free_row_vars: HashSet<RowVarId> = HashSet::new();
                for (var_name, var_ty) in env.iter() {
                    if var_name == name {
                        continue;
                    }
                    let resolved_ty = self.apply_substitution(var_ty.clone());
                    for fv in resolved_ty.free_vars() {
                        env_free_vars.insert(fv);
                    }
                    for rv in resolved_ty.free_row_vars() {
                        env_free_row_vars.insert(rv);
                    }
                }
                for ret_ty in self.return_type_stack.clone() {
                    let resolved_ret = self.apply_substitution(ret_ty);
                    for fv in resolved_ret.free_vars() {
                        env_free_vars.insert(fv);
                    }
                    for rv in resolved_ret.free_row_vars() {
                        env_free_row_vars.insert(rv);
                    }
                }

                // 应用替换得到求解后的函数类型，仅当尾部行变量既不在参数/返回类型中、
                // 也不被外层/前向函数共享时才提前闭合之
                let resolved_params: Vec<Type> = signature
                    .param_types
                    .iter()
                    .map(|p| self.apply_substitution(p.clone()))
                    .collect();
                let resolved_return = self.apply_substitution(signature.return_type.clone());

                let mut resolved_effects = self.effect_unifier.resolve(&final_effects);
                if !signature.has_explicit_effects && !signature.is_kernel {
                    let sig_param_ret_rows: HashSet<RowVarId> = resolved_params
                        .iter()
                        .flat_map(|p| p.free_row_vars())
                        .chain(resolved_return.free_row_vars())
                        .collect();
                    if let Some(tail_rv) = resolved_effects.tail {
                        if !sig_param_ret_rows.contains(&tail_rv)
                            && !env_free_row_vars.contains(&tail_rv)
                        {
                            resolved_effects.tail = None;
                        }
                    }
                }

                let resolved_func_type = Type::Function {
                    params: resolved_params.clone(),
                    return_type: Box::new(resolved_return.clone()),
                    effects: resolved_effects.clone(),
                };

                self.function_signatures.insert(
                    name.clone(),
                    FunctionSignature {
                        param_types: resolved_params,
                        return_type: resolved_return,
                        effects: resolved_effects,
                        has_explicit_return_type: signature.has_explicit_return_type,
                        has_explicit_effects: signature.has_explicit_effects,
                        is_kernel: signature.is_kernel,
                        is_pub: signature.is_pub,
                        type_param_vars: signature.type_param_vars,
                    },
                );
                env.insert(name.clone(), resolved_func_type.clone());

                // 7. 仅量化未被外层环境约束的自由类型变量与自由效应行变量
                let mut bound_vars = Vec::new();
                let mut seen_vars = HashSet::new();
                for fv in resolved_func_type.free_vars() {
                    if !env_free_vars.contains(&fv) && seen_vars.insert(fv) {
                        bound_vars.push(fv);
                    }
                }

                let mut bound_row_vars = Vec::new();
                let mut seen_row_vars = HashSet::new();
                for rv in resolved_func_type.free_row_vars() {
                    if !env_free_row_vars.contains(&rv) && seen_row_vars.insert(rv) {
                        bound_row_vars.push(rv);
                    }
                }

                if !bound_vars.is_empty() || !bound_row_vars.is_empty() {
                    self.function_schemes.insert(
                        name.clone(),
                        TypeScheme::with_rows(bound_vars, bound_row_vars, resolved_func_type),
                    );
                } else {
                    self.function_schemes.remove(name);
                }

                // 退出函数体作用域（抑制参数未使用警告，函数参数可能不被使用）
                self.pop_local_scope(true);
            }
        }
    }

    /// 递归收集单个模式中引入的所有变量名及其 span
    fn collect_pattern_var_names(
        pattern: &crate::ast::Pattern,
        out: &mut HashMap<String, karte_diagnostics::Span>,
    ) {
        match pattern {
            crate::ast::Pattern::Variable { name, span } => {
                out.entry(name.clone()).or_insert(*span);
            }
            crate::ast::Pattern::Constructor { args, .. }
            | crate::ast::Pattern::QualifiedConstructor { args, .. } => {
                for arg in args {
                    Self::collect_pattern_var_names(arg, out);
                }
            }
            crate::ast::Pattern::Struct { fields, .. } => {
                for field in fields {
                    Self::collect_pattern_var_names(&field.pattern, out);
                }
            }
            crate::ast::Pattern::Tuple { elements, .. } => {
                for el in elements {
                    Self::collect_pattern_var_names(el, out);
                }
            }
            crate::ast::Pattern::Binding { name, pattern, span } => {
                out.entry(name.clone()).or_insert(*span);
                Self::collect_pattern_var_names(pattern, out);
            }
            crate::ast::Pattern::Wildcard { .. }
            | crate::ast::Pattern::Number { .. }
            | crate::ast::Pattern::Boolean { .. }
            | crate::ast::Pattern::Range { .. }
            | crate::ast::Pattern::String { .. }
            | crate::ast::Pattern::Float { .. } => {}
        }
    }

    /// 校验 Or-pattern (`P1 | P2 | ...`) 各备选分支绑定完全一致的变量集合与兼容类型
    fn validate_or_pattern_group(
        &mut self,
        group_bindings: &[HashMap<String, (Type, karte_diagnostics::Span)>],
        group_span: karte_diagnostics::Span,
    ) {
        if group_bindings.len() < 2 {
            return;
        }
        let mut all_vars: Vec<String> = group_bindings
            .iter()
            .flat_map(|m| m.keys().cloned())
            .collect();
        all_vars.sort();
        all_vars.dedup();

        for var_name in all_vars {
            let mut present_entries: Vec<(Type, karte_diagnostics::Span)> = Vec::new();
            let mut missing_in_some = false;
            for alt in group_bindings {
                if let Some((ty, sp)) = alt.get(&var_name) {
                    present_entries.push((ty.clone(), *sp));
                } else {
                    missing_in_some = true;
                }
            }

            if missing_in_some {
                let err_span = present_entries
                    .first()
                    .map(|(_, sp)| *sp)
                    .unwrap_or(group_span);
                self.add_error(TypeCheckError::InvalidPattern {
                    message: format!(
                        "or-pattern 各分支绑定的变量不一致：变量 `{}` 未在所有分支中绑定",
                        var_name
                    ),
                    span: err_span,
                });
            } else if let Some((first_ty, _)) = present_entries.first() {
                for (other_ty, other_span) in present_entries.iter().skip(1) {
                    self.add_constraint_with_context(
                        first_ty.clone(),
                        other_ty.clone(),
                        *other_span,
                        format!(
                            "or-pattern 变量 `{}` 在不同分支中类型不一致: 期望 `{}`, 实际 `{}`",
                            var_name, first_ty, other_ty
                        ),
                    );
                }
            }
        }
    }

    /// 执行队列中全部延迟的 `match` 穷尽性与冗余性检查
    fn run_pending_exhaustiveness_checks(&mut self) {
        let pending = std::mem::take(&mut self.pending_exhaustiveness_checks);
        for check in pending {
            let resolved_scrutinee = self.apply_substitution(check.scrutinee_type);
            let pattern_refs: Vec<&crate::ast::Pattern> = check.patterns.iter().collect();
            let exhaust_result = crate::exhaustiveness::check_exhaustiveness_with_guards(
                &pattern_refs,
                &resolved_scrutinee,
                &self.custom_types,
                &check.has_guard,
            );
            if !exhaust_result.is_exhaustive {
                self.add_error(TypeCheckError::NonExhaustiveMatch {
                    missing_patterns: exhaust_result.missing_patterns,
                    span: check.span,
                });
            }
            for arm_idx in &exhaust_result.redundant_arms {
                if let Some(pat) = check.patterns.get(*arm_idx) {
                    self.add_warning(
                        "冗余的 match arm：该模式被之前的 arm 完全覆盖".to_string(),
                        pat.span(),
                    );
                }
            }
        }
    }

    /// 检查模式并更新环境
    fn check_pattern(
        &mut self,
        pattern: &crate::ast::Pattern,
        expected_type: &Type,
        env: &mut TypeEnvironment,
    ) {
        let resolved_expected = self.apply_substitution(expected_type.clone());
        match pattern {
            crate::ast::Pattern::Wildcard { .. } => {
                // 通配符模式匹配任何类型，不绑定变量
            }
            crate::ast::Pattern::Variable { name, .. } => {
                // 变量模式绑定整个值
                env.insert(name.clone(), resolved_expected);
            }
            crate::ast::Pattern::Number { value: _, span } => {
                // 数字模式必须匹配数字类型
                self.add_constraint_with_context(
                    resolved_expected.clone(),
                    Type::Number,
                    *span,
                    format!("数字模式期望 number 类型, 实际为 `{}`", resolved_expected),
                );
            }
            crate::ast::Pattern::Boolean { value: _, span } => {
                // 布尔模式必须匹配布尔类型
                self.add_constraint_with_context(
                    resolved_expected.clone(),
                    Type::bool(),
                    *span,
                    format!("布尔模式期望 bool 类型, 实际为 `{}`", resolved_expected),
                );
            }
            crate::ast::Pattern::String { value: _, span } => {
                self.add_constraint_with_context(
                    resolved_expected.clone(),
                    Type::String,
                    *span,
                    format!("字符串模式期望 string 类型, 实际为 `{}`", resolved_expected),
                );
            }
            crate::ast::Pattern::Float { value: _, span } => {
                if !matches!(resolved_expected, Type::Float(_)) {
                    self.add_constraint_with_context(
                        resolved_expected.clone(),
                        Type::Float(FloatKind::F64),
                        *span,
                        format!("浮点模式期望 f64 浮点类型, 实际为 `{}`", resolved_expected),
                    );
                }
            }
            crate::ast::Pattern::Range {
                start,
                end,
                inclusive,
                span,
            } => {
                self.add_constraint_with_context(
                    resolved_expected.clone(),
                    Type::Number,
                    *span,
                    format!("范围模式期望 number 类型, 实际为 `{}`", resolved_expected),
                );
                let is_empty = if *inclusive { start > end } else { start >= end };
                if is_empty {
                    let op = if *inclusive { "..=" } else { ".." };
                    self.add_error(TypeCheckError::InvalidPattern {
                        message: format!("空范围或逆序范围模式: {}{}{}", start, op, end),
                        span: *span,
                    });
                }
            }
            crate::ast::Pattern::Tuple { elements, span } => {
                if elements.is_empty() {
                    self.add_constraint_with_context(
                        resolved_expected.clone(),
                        Type::Unit,
                        *span,
                        format!("单元模式 `()` 期望 () 类型, 实际为 `{}`", resolved_expected),
                    );
                } else {
                    match &resolved_expected {
                        Type::Tuple(elem_types) => {
                            if elem_types.len() != elements.len() {
                                self.add_error(TypeCheckError::InvalidPattern {
                                    message: format!(
                                        "元组模式元素个数不匹配: 期望 {} 个, 实际 {} 个",
                                        elem_types.len(),
                                        elements.len()
                                    ),
                                    span: *span,
                                });
                            } else {
                                for (pat, ty) in elements.iter().zip(elem_types.iter()) {
                                    self.check_pattern(pat, ty, env);
                                }
                            }
                        }
                        _ => {
                            let fresh_elem_tys: Vec<Type> = (0..elements.len())
                                .map(|_| Type::Var(self.fresh_type_var()))
                                .collect();
                            let tuple_ty = Type::Tuple(fresh_elem_tys.clone());
                            self.add_constraint_with_context(
                                resolved_expected.clone(),
                                tuple_ty.clone(),
                                *span,
                                format!(
                                    "元组模式类型不匹配: 期望 `{}`, 实际 `{}`",
                                    resolved_expected, tuple_ty
                                ),
                            );
                            for (pat, ty) in elements.iter().zip(fresh_elem_tys.iter()) {
                                self.check_pattern(pat, ty, env);
                            }
                        }
                    }
                }
            }
            crate::ast::Pattern::Binding { name, pattern, .. } => {
                // `x @ pat`: 绑定整个值到 `name`，并继续用同一类型检查内部子模式 `pat`
                env.insert(name.clone(), resolved_expected.clone());
                self.check_pattern(pattern, &resolved_expected, env);
            }
            crate::ast::Pattern::Constructor { name, args, span } => {
                match name.as_str() {
                    "True" | "False" => {
                        if !args.is_empty() {
                            self.add_error(TypeCheckError::InvalidPattern {
                                message: format!(
                                    "{} expects 0 argument(s), but got {}",
                                    name,
                                    args.len()
                                ),
                                span: *span,
                            });
                        }
                        self.add_constraint_with_context(
                            resolved_expected.clone(),
                            Type::bool(),
                            *span,
                            format!(
                                "布尔构造器期望 bool 类型, 实际为 `{}`",
                                resolved_expected
                            ),
                        );
                    }
                    "Some" => {
                        if args.len() != 1 {
                            self.add_error(TypeCheckError::InvalidPattern {
                                message: format!(
                                    "Some constructor expects 1 argument, but got {}",
                                    args.len()
                                ),
                                span: *span,
                            });
                            return;
                        }
                        let arg_pattern = &args[0];
                        match &resolved_expected {
                            Type::Sum { name, variants } if name == "Option" => {
                                if let Some(some_variant) =
                                    variants.iter().find(|v| v.name == "Some")
                                {
                                    if let Some(inner_type) = some_variant.data_types.first() {
                                        self.check_pattern(arg_pattern, inner_type, env);
                                    } else {
                                        self.add_error(TypeCheckError::InvalidPattern {
                                            message: "Some variant should have data type"
                                                .to_string(),
                                            span: *span,
                                        });
                                    }
                                } else {
                                    self.add_error(TypeCheckError::InvalidPattern {
                                        message: "Expected Option type with Some variant"
                                            .to_string(),
                                        span: *span,
                                    });
                                }
                            }
                            _ => {
                                let inner_type = Type::Var(self.fresh_type_var());
                                let option_type = Type::option(inner_type.clone());
                                self.add_constraint_with_context(
                                    resolved_expected.clone(),
                                    option_type.clone(),
                                    *span,
                                    format!(
                                        "Option 类型不匹配: 期望 `{}`, 实际 `{}`",
                                        resolved_expected, option_type
                                    ),
                                );
                                self.check_pattern(arg_pattern, &inner_type, env);
                            }
                        }
                    }
                    "None" => {
                        if !args.is_empty() {
                            self.add_error(TypeCheckError::InvalidPattern {
                                message: format!(
                                    "None constructor expects 0 arguments, but got {}",
                                    args.len()
                                ),
                                span: *span,
                            });
                        }
                        match &resolved_expected {
                            Type::Sum { name, .. } if name == "Option" => {}
                            _ => {
                                let inner_type = Type::Var(self.fresh_type_var());
                                let option_type = Type::option(inner_type);
                                self.add_constraint_with_context(
                                    resolved_expected.clone(),
                                    option_type.clone(),
                                    *span,
                                    format!(
                                        "Option 类型不匹配: 期望 `{}`, 实际 `{}`",
                                        resolved_expected, option_type
                                    ),
                                );
                            }
                        }
                    }
                    "Ok" => {
                        if args.len() != 1 {
                            self.add_error(TypeCheckError::InvalidPattern {
                                message: format!(
                                    "Ok constructor expects 1 argument, but got {}",
                                    args.len()
                                ),
                                span: *span,
                            });
                            return;
                        }
                        let arg_pattern = &args[0];
                        match &resolved_expected {
                            Type::Sum { name, variants } if name == "Result" => {
                                if let Some(ok_variant) =
                                    variants.iter().find(|v| v.name == "Ok")
                                {
                                    if let Some(ok_type) = ok_variant.data_types.first() {
                                        self.check_pattern(arg_pattern, ok_type, env);
                                    } else {
                                        self.add_error(TypeCheckError::InvalidPattern {
                                            message: "Ok variant should have data type"
                                                .to_string(),
                                            span: *span,
                                        });
                                    }
                                }
                            }
                            _ => {
                                let ok_type = Type::Var(self.fresh_type_var());
                                let err_type = Type::Var(self.fresh_type_var());
                                let result_type = Type::result(ok_type.clone(), err_type);
                                self.add_constraint_with_context(
                                    resolved_expected.clone(),
                                    result_type.clone(),
                                    *span,
                                    format!(
                                        "Result 类型不匹配: 期望 `{}`, 实际 `{}`",
                                        resolved_expected, result_type
                                    ),
                                );
                                self.check_pattern(arg_pattern, &ok_type, env);
                            }
                        }
                    }
                    "Err" => {
                        if args.len() != 1 {
                            self.add_error(TypeCheckError::InvalidPattern {
                                message: format!(
                                    "Err constructor expects 1 argument, but got {}",
                                    args.len()
                                ),
                                span: *span,
                            });
                            return;
                        }
                        let arg_pattern = &args[0];
                        match &resolved_expected {
                            Type::Sum { name, variants } if name == "Result" => {
                                if let Some(err_variant) =
                                    variants.iter().find(|v| v.name == "Err")
                                {
                                    if let Some(err_type) = err_variant.data_types.first() {
                                        self.check_pattern(arg_pattern, err_type, env);
                                    } else {
                                        self.add_error(TypeCheckError::InvalidPattern {
                                            message: "Err variant should have data type"
                                                .to_string(),
                                            span: *span,
                                        });
                                    }
                                }
                            }
                            _ => {
                                let ok_type = Type::Var(self.fresh_type_var());
                                let err_type = Type::Var(self.fresh_type_var());
                                let result_type = Type::result(ok_type, err_type.clone());
                                self.add_constraint_with_context(
                                    resolved_expected.clone(),
                                    result_type.clone(),
                                    *span,
                                    format!(
                                        "Result 类型不匹配: 期望 `{}`, 实际 `{}`",
                                        resolved_expected, result_type
                                    ),
                                );
                                self.check_pattern(arg_pattern, &err_type, env);
                            }
                        }
                    }
                    _ => {
                        // 1. 检查是否为泛型 enum 的无限定构造器
                        let mut found_generic = None;
                        for (gen_name, gen_def) in &self.generic_type_defs {
                            if let Type::Sum { variants, .. } = &gen_def.template {
                                if variants.iter().any(|v| v.name == *name) {
                                    found_generic =
                                        Some((gen_name.clone(), gen_def.type_params.len()));
                                    break;
                                }
                            }
                        }
                        if let Some((enum_name, param_count)) = found_generic {
                            let fresh_args: Vec<Type> = (0..param_count)
                                .map(|_| Type::Var(self.fresh_type_var()))
                                .collect();
                            let instantiated =
                                self.instantiate_generic_type(&enum_name, &fresh_args);
                            // 强制将 expected_type 与实例化的泛型枚举类型统一（禁止匹配 number 等无关类型）
                            self.add_constraint_with_context(
                                resolved_expected.clone(),
                                instantiated.clone(),
                                *span,
                                format!(
                                    "match 分支类型与被匹配值不匹配: 期望 `{}`, 实际 `{}`",
                                    resolved_expected, instantiated
                                ),
                            );

                            // 若 resolved_expected 已是具体化的该泛型枚举，优先直接取具体变体参数类型；
                            // 否则取实例化后的新鲜类型变量（由上述约束统一，绝不回退 Type::Unknown）
                            let variant_param_types: Option<Vec<Type>> =
                                match &resolved_expected {
                                    Type::Sum {
                                        name: exp_name,
                                        variants: exp_variants,
                                    } if *exp_name == enum_name => exp_variants
                                        .iter()
                                        .find(|v| v.name == *name)
                                        .map(|v| v.data_types.clone()),
                                    _ => match &instantiated {
                                        Type::Sum { variants, .. } => variants
                                            .iter()
                                            .find(|v| v.name == *name)
                                            .map(|v| v.data_types.clone()),
                                        _ => None,
                                    },
                                };

                            if let Some(param_types) = variant_param_types {
                                if args.len() != param_types.len() {
                                    self.add_error(TypeCheckError::InvalidPattern {
                                        message: format!(
                                            "{}::{} expects {} argument(s), but got {}",
                                            enum_name,
                                            name,
                                            param_types.len(),
                                            args.len()
                                        ),
                                        span: *span,
                                    });
                                } else {
                                    for (arg_pattern, param_ty) in
                                        args.iter().zip(param_types.iter())
                                    {
                                        self.check_pattern(arg_pattern, param_ty, env);
                                    }
                                }
                            }
                            return;
                        }

                        // 2. 动态查找非泛型构造器所属的 enum 类型
                        let mut found = false;
                        let mut matched_type: Option<Type> = None;
                        let mut arg_types: Vec<Type> = Vec::new();
                        for (_, custom_type) in &self.custom_types {
                            if let Type::Sum {
                                name: _sum_name,
                                variants,
                            } = custom_type
                            {
                                if let Some(variant) = variants.iter().find(|v| v.name == *name) {
                                    found = true;
                                    matched_type = Some(custom_type.clone());
                                    arg_types = variant.data_types.clone();
                                    break;
                                }
                            }
                        }
                        if found {
                            if let Some(ct) = matched_type {
                                self.add_constraint_with_context(
                                    resolved_expected.clone(),
                                    ct.clone(),
                                    *span,
                                    format!(
                                        "match 分支类型与被匹配值不匹配: 期望 `{}`, 实际 `{}`",
                                        resolved_expected, ct
                                    ),
                                );
                            }
                            if args.len() != arg_types.len() {
                                self.add_error(TypeCheckError::InvalidPattern {
                                    message: format!(
                                        "{} expects {} argument(s), but got {}",
                                        name,
                                        arg_types.len(),
                                        args.len()
                                    ),
                                    span: *span,
                                });
                            } else {
                                for (arg_pattern, param_type) in args.iter().zip(arg_types.iter()) {
                                    self.check_pattern(arg_pattern, param_type, env);
                                }
                            }
                        } else {
                            self.add_error(TypeCheckError::InvalidPattern {
                                message: format!("Unknown constructor: {}", name),
                                span: *span,
                            });
                        }
                    }
                }
            }

            crate::ast::Pattern::QualifiedConstructor {
                type_name,
                constructor_name,
                args,
                span,
            } => {
                // 检查类型是否存在：先查 custom_types，再查 generic_type_defs
                let sum_type = if let Some(sum_type) = self.custom_types.get(type_name).cloned() {
                    Some(sum_type)
                } else if let Some(gen_def) = self.generic_type_defs.get(type_name) {
                    let param_count = gen_def.type_params.len();
                    let fresh_args: Vec<Type> = (0..param_count)
                        .map(|_| Type::Var(self.fresh_type_var()))
                        .collect();
                    Some(self.instantiate_generic_type(type_name, &fresh_args))
                } else {
                    None
                };

                if let Some(sum_type) = sum_type {
                    if let Type::Sum { name: _, variants } = &sum_type {
                        if let Some(variant) = variants.iter().find(|v| v.name == *constructor_name)
                        {
                            // 约束 expected_type 必须是此 sum type
                            self.add_constraint_with_context(
                                resolved_expected.clone(),
                                sum_type.clone(),
                                *span,
                                format!(
                                    "match 分支类型与被匹配值不匹配: 期望 `{}`, 实际 `{}`",
                                    resolved_expected, sum_type
                                ),
                            );

                            // 若 resolved_expected 已是具体化的同名枚举，优先直接取其变体参数类型
                            let param_types: Vec<Type> = match &resolved_expected {
                                Type::Sum {
                                    name: exp_name,
                                    variants: exp_variants,
                                } if exp_name == type_name => exp_variants
                                    .iter()
                                    .find(|v| v.name == *constructor_name)
                                    .map(|v| v.data_types.clone())
                                    .unwrap_or_else(|| variant.data_types.clone()),
                                _ => variant.data_types.clone(),
                            };

                            if args.len() != param_types.len() {
                                self.add_error(TypeCheckError::InvalidPattern {
                                    message: format!(
                                        "{}::{} expects {} argument(s), but got {}",
                                        type_name,
                                        constructor_name,
                                        param_types.len(),
                                        args.len()
                                    ),
                                    span: *span,
                                });
                            } else {
                                for (arg_pattern, param_type) in
                                    args.iter().zip(param_types.iter())
                                {
                                    self.check_pattern(arg_pattern, param_type, env);
                                }
                            }
                        } else {
                            self.add_error(TypeCheckError::InvalidPattern {
                                message: format!(
                                    "Constructor {}::{} not found",
                                    type_name, constructor_name
                                ),
                                span: *span,
                            });
                        }
                    } else {
                        self.add_error(TypeCheckError::InvalidPattern {
                            message: format!("{} is not a sum type", type_name),
                            span: *span,
                        });
                    }
                } else {
                    self.add_error(TypeCheckError::InvalidPattern {
                        message: format!("Type {} not found", type_name),
                        span: *span,
                    });
                }
            }
            crate::ast::Pattern::Struct {
                name,
                fields,
                rest: _,
                span,
            } => {
                // 结构体解构模式类型检查：同时支持非泛型 custom_types 与泛型 generic_type_defs
                let struct_type = if let Some(st) = self.custom_types.get(name).cloned() {
                    Some(st)
                } else if let Some(gen_def) = self.generic_type_defs.get(name) {
                    if matches!(&gen_def.template, Type::Struct { .. }) {
                        let param_count = gen_def.type_params.len();
                        let fresh_args: Vec<Type> = (0..param_count)
                            .map(|_| Type::Var(self.fresh_type_var()))
                            .collect();
                        Some(self.instantiate_generic_type(name, &fresh_args))
                    } else {
                        Some(gen_def.template.clone())
                    }
                } else {
                    None
                };

                match struct_type {
                    Some(Type::Struct {
                        name: _,
                        fields: instantiated_fields,
                    }) => {
                        let full_type = Type::Struct {
                            name: name.clone(),
                            fields: instantiated_fields.clone(),
                        };
                        self.add_constraint_with_context(
                            resolved_expected.clone(),
                            full_type.clone(),
                            *span,
                            format!(
                                "match 分支类型与被匹配值不匹配: 期望 `{}`, 实际 `{}`",
                                resolved_expected, full_type
                            ),
                        );

                        // 若 resolved_expected 已是具体化的同名结构体，优先直接取其具体字段类型
                        let effective_fields = match &resolved_expected {
                            Type::Struct {
                                name: exp_name,
                                fields: exp_fields,
                            } if exp_name == name && !exp_fields.is_empty() => exp_fields,
                            _ => &instantiated_fields,
                        };

                        for field_pattern in fields {
                            if let Some(field_def) =
                                effective_fields.iter().find(|f| f.name == field_pattern.field)
                            {
                                let field_type = field_def.field_type.clone();
                                self.check_pattern(field_pattern.pattern.as_ref(), &field_type, env);
                            } else {
                                self.add_error(TypeCheckError::InvalidPattern {
                                    message: format!(
                                        "Struct {} has no field {}",
                                        name, field_pattern.field
                                    ),
                                    span: field_pattern.span,
                                });
                            }
                        }
                    }
                    Some(_) => {
                        self.add_error(TypeCheckError::InvalidPattern {
                            message: format!("{} is not a struct type", name),
                            span: *span,
                        });
                    }
                    None => {
                        self.add_error(TypeCheckError::InvalidPattern {
                            message: format!("Unknown struct type: {}", name),
                            span: *span,
                        });
                    }
                }
            }
        }
    }

    /// 解决所有约束条件
    fn solve_constraints(&mut self) {
        let constraints = std::mem::take(&mut self.constraints);
        for constraint in constraints {
            let result = self.unify(
                &constraint.left,
                &constraint.right,
                constraint.span,
                &constraint.left,
                &constraint.right,
            );
            // 如果 unify 失败且有上下文信息，在最近的错误消息中附加上下文
            if result.is_err() {
                if let Some(ctx) = constraint.context {
                    // 找到最后一个 TypeMismatch 错误并附加上下文
                    for diag in self.diagnostics.diagnostics.iter_mut().rev() {
                        if diag.message.contains("类型不匹配") || diag.message.contains("Type mismatch") {
                            diag.message = format!("{} ({})", diag.message, ctx);
                            break;
                        }
                    }
                }
            }
        }
    }

    /// 应用统一化结果到类型上
    /// 使用 visited 集合检测类型变量循环引用，防止无限递归
    /// 应用统一化结果到类型上
    /// 使用循环展开 Type::Var 链，并用 visited 集合检测循环引用
    fn apply_substitution(&mut self, mut ty: Type) -> Type {
        // 循环展开 Type::Var 链，检测循环引用
        let mut visited = std::collections::HashSet::new();
        loop {
            match ty {
                Type::Var(var) => {
                    // 检测循环引用：如果已经访问过此类型变量，保持为 Var
                    if !visited.insert(var) {
                        return Type::Var(var);
                    }
                    let root = self.unification_table.find(var);
                    let value = self.unification_table.probe_value(root);
                    match value.0 {
                        Some(resolved_type) => ty = resolved_type,
                        None => return Type::Var(root),
                    }
                }
                _ => break,
            }
        }
        // ty 不再是 Type::Var，处理复杂类型
        match ty {
            Type::Function {
                params,
                return_type,
                effects,
            } => Type::Function {
                params: params
                    .into_iter()
                    .map(|p| self.apply_substitution(p))
                    .collect(),
                return_type: Box::new(self.apply_substitution(*return_type)),
                effects: self.effect_unifier.resolve(&effects),
            },
            Type::Closure {
                params,
                return_type,
                effects,
            } => Type::Closure {
                params: params
                    .into_iter()
                    .map(|p| self.apply_substitution(p))
                    .collect(),
                return_type: Box::new(self.apply_substitution(*return_type)),
                effects: self.effect_unifier.resolve(&effects),
            },
            Type::Sum { name, variants } => Type::Sum {
                name,
                variants: variants
                    .into_iter()
                    .map(|v| crate::types::SumVariant {
                        name: v.name,
                        data_types: v.data_types.into_iter().map(|t| self.apply_substitution(t)).collect(),
                    })
                    .collect(),
            },
            Type::Struct { name, fields } => Type::Struct {
                name,
                fields: fields
                    .into_iter()
                    .map(|f| crate::types::StructField {
                        name: f.name,
                        field_type: self.apply_substitution(f.field_type),
                    })
                    .collect(),
            },
            Type::Tuple(types) => Type::Tuple(
                types
                    .into_iter()
                    .map(|t| self.apply_substitution(t))
                    .collect(),
            ),
            Type::Reference { inner } => Type::Reference {
                inner: Box::new(self.apply_substitution(*inner)),
            },
            Type::Array { element } => Type::Array {
                element: Box::new(self.apply_substitution(*element)),
            },
            Type::Tensor { dtype, ndim } => Type::Tensor {
                dtype: Box::new(self.apply_substitution(*dtype)),
                ndim,
            },
            Type::Tile { dtype, rows, cols } => Type::Tile {
                dtype: Box::new(self.apply_substitution(*dtype)),
                rows,
                cols,
            },
            Type::SharedMem { dtype, len } => Type::SharedMem {
                dtype: Box::new(self.apply_substitution(*dtype)),
                len,
            },
            Type::Generic { name, args } => Type::Generic {
                name,
                args: args.into_iter().map(|t| self.apply_substitution(t)).collect(),
            },
            _ => ty,
        }
    }

    /// 解析字段类型字符串，支持引用类型、结构体名称引用和泛型类型
    fn parse_field_type(&mut self, type_str: &str) -> Type {
        self.parse_generic_type(type_str)
    }

    /// 解析类型标注，严格模式下遇到未定义类型会报错
    ///
    /// # 参数
    /// - `type_str`: 类型字符串
    /// - `span`: 源代码位置，用于报错
    /// - `strict`: 是否启用严格模式。严格模式下遇到未定义类型会返回 Err
    ///
    /// # 返回
    /// - Ok(Type): 解析成功的类型
    /// - Err(TypeCheckError): 严格模式下遇到未定义类型
    fn parse_type_annotation(
        &mut self,
        type_str: &str,
        span: karte_diagnostics::Span,
        strict: bool,
    ) -> Result<Type, TypeCheckError> {
        self.parse_generic_type_strict(type_str, span, strict)
    }

    /// 严格模式的泛型类型解析
    fn parse_generic_type_strict(
        &mut self,
        type_str: &str,
        span: karte_diagnostics::Span,
        strict: bool,
    ) -> Result<Type, TypeCheckError> {
        // 检查是否是引用类型
        if let Some(inner_type_str) = type_str.strip_prefix('&') {
            let inner_type = self.parse_generic_type_strict(inner_type_str, span, strict)?;
            return Ok(Type::reference(inner_type));
        }

        // 检查是否是泛型类型
        if let Some(open_bracket) = type_str.find('<') {
            if let Some(close_bracket) = type_str.rfind('>') {
                let base_type = &type_str[..open_bracket];
                let args_str = &type_str[open_bracket + 1..close_bracket];

                // 解析泛型参数
                let generic_args = self.parse_generic_args_strict(args_str, span, strict)?;

                match base_type {
                    "Option" => {
                        if generic_args.len() == 1 {
                            return Ok(Type::option(generic_args[0].clone()));
                        } else {
                            return Ok(Type::Unknown); // 错误的参数数量
                        }
                    }
                    "Result" => {
                        if generic_args.len() == 2 {
                            return Ok(Type::result(generic_args[0].clone(), generic_args[1].clone()));
                        } else {
                            return Ok(Type::Unknown); // 错误的参数数量
                        }
                    }
                    _ => {
                        // 其他泛型类型可以在将来支持
                        return Ok(Type::Unknown);
                    }
                }
            } else {
                return Ok(Type::Unknown); // 没有匹配的 >
            }
        } else {
            // 非泛型类型
            match type_str {
                "number" => return Ok(Type::Number),
                "i32" => return Ok(Type::Int(IntKind::I32)),
                "i64" => return Ok(Type::Int(IntKind::I64)),
                "bool" => return Ok(Type::Bool),
                "i8" => return Ok(Type::Int(IntKind::I8)),
                "i16" => return Ok(Type::Int(IntKind::I16)),
                "u8" => return Ok(Type::Int(IntKind::U8)),
                "u16" => return Ok(Type::Int(IntKind::U16)),
                "u32" => return Ok(Type::Int(IntKind::U32)),
                "u64" => return Ok(Type::Int(IntKind::U64)),
                "usize" => return Ok(Type::Int(IntKind::USize)),
                "unit" => return Ok(Type::Unit),
                _ => {
                    // 检查是否是已定义的类型
                    if let Some(custom_type) = self.custom_types.get(type_str) {
                        return Ok(custom_type.clone());
                    } else {
                        // 未定义的类型
                        if strict {
                            return Err(TypeCheckError::UndefinedType {
                                name: type_str.to_string(),
                                span,
                            });
                        } else {
                            // 非严格模式：创建类型变量作为占位符
                            return Ok(Type::Var(self.fresh_type_var()));
                        }
                    }
                }
            }
        }
    }

    /// 严格模式的泛型参数解析
    fn parse_generic_args_strict(
        &mut self,
        args_str: &str,
        span: karte_diagnostics::Span,
        strict: bool,
    ) -> Result<Vec<Type>, TypeCheckError> {
        if args_str.trim().is_empty() {
            return Ok(vec![]);
        }

        // 简单的逗号分隔解析（不处理嵌套的泛型）
        let parts: Vec<&str> = args_str.split(',').collect();
        let mut types = Vec::new();
        for part in parts {
            let ty = self.parse_generic_type_strict(part.trim(), span, strict)?;
            types.push(ty);
        }
        Ok(types)
    }

    /// 解析泛型类型字符串，例如 "Option<&Node>" 或 "&Option<number>"
    fn parse_generic_type(&mut self, type_str: &str) -> Type {
        // 检查是否是引用类型
        if let Some(inner_type_str) = type_str.strip_prefix('&') {
            let inner_type = self.parse_generic_type(inner_type_str);
            return Type::reference(inner_type);
        }

        // 检查是否是泛型类型
        if let Some(open_bracket) = type_str.find('<') {
            if let Some(close_bracket) = type_str.rfind('>') {
                let base_type = &type_str[..open_bracket];
                let args_str = &type_str[open_bracket + 1..close_bracket];

                // 解析泛型参数
                let generic_args = self.parse_generic_args(args_str);

                match base_type {
                    "Option" => {
                        if generic_args.len() == 1 {
                            Type::option(generic_args[0].clone())
                        } else {
                            Type::Unknown // 错误的参数数量
                        }
                    }
                    "Result" => {
                        if generic_args.len() == 2 {
                            Type::result(generic_args[0].clone(), generic_args[1].clone())
                        } else {
                            Type::Unknown // 错误的参数数量
                        }
                    }
                    _ => {
                        // 其他泛型类型可以在将来支持
                        Type::Unknown
                    }
                }
            } else {
                Type::Unknown // 没有匹配的 >
            }
        } else {
            // 非泛型类型
            match type_str {
                "number" => Type::Number,
                "i32" => Type::Int(IntKind::I32),
                "i64" => Type::Int(IntKind::I64),
                "bool" => Type::Bool,
                "i8" => Type::Int(IntKind::I8),
                "i16" => Type::Int(IntKind::I16),
                "u8" => Type::Int(IntKind::U8),
                "u16" => Type::Int(IntKind::U16),
                "u32" => Type::Int(IntKind::U32),
                "u64" => Type::Int(IntKind::U64),
                "usize" => Type::Int(IntKind::USize),
                "unit" => Type::Unit,
                _ => {
                    // 检查是否是已定义的类型
                    if let Some(custom_type) = self.custom_types.get(type_str) {
                        custom_type.clone()
                    } else {
                        // 对于未知类型名称，创建一个类型变量作为占位符
                        // 这允许前向引用和相互引用
                        Type::Var(self.fresh_type_var())
                    }
                }
            }
        }
    }

    /// 解析泛型参数列表，例如 "&Node" 或 "number, string"
    fn parse_generic_args(&mut self, args_str: &str) -> Vec<Type> {
        if args_str.trim().is_empty() {
            return vec![];
        }

        // 简单的参数分割（不处理嵌套的 <> ）
        let args: Vec<&str> = args_str.split(',').map(|s| s.trim()).collect();
        let mut result = Vec::new();
        for arg in args {
            result.push(self.parse_generic_type(arg));
        }
        result
    }

    /// 解析 parser 生成的结构化类型中的自定义类型引用
    /// 解析类型注解中的骨架占位符，替换为完整类型
    /// 需要 &mut self 以便在遇到泛型类型时创建 fresh type variable
    fn resolve_struct_field_from_parsed(&mut self, ty: &Type) -> Type {
        match ty {
            Type::Struct { name, fields } if fields.is_empty() => {
                // 0. 优先检查当前活跃的显式泛型类型参数（如 fn id<T>(x: T) -> T 中的 T）
                for scope in self.active_type_params.iter().rev() {
                    if let Some(tp_ty) = scope.get(name) {
                        return tp_ty.clone();
                    }
                }
                // 1. 先查找 custom_types（非泛型类型）
                if let Some(struct_type) = self.custom_types.get(name) {
                    return struct_type.clone();
                }
                // 2. 查找泛型类型定义，用 fresh type variable 实例化类型参数
                let param_count = self.generic_type_defs.get(name)
                    .map(|gen_def| gen_def.type_params.len());
                if let Some(count) = param_count {
                    let fresh_args: Vec<Type> = (0..count)
                        .map(|_| Type::Var(self.fresh_type_var()))
                        .collect();
                    return self.instantiate_generic_type(name, &fresh_args);
                }
                // 3. 内置泛型类型
                match name.as_str() {
                    "Option" => return Type::option(Type::Var(self.fresh_type_var())),
                    "Result" => return Type::result(Type::Var(self.fresh_type_var()), Type::Var(self.fresh_type_var())),
                    _ => {}
                }
                ty.clone()
            }
            Type::Function {
                params,
                return_type,
                effects,
            } => Type::Function {
                params: params
                    .iter()
                    .map(|p| self.resolve_struct_field_from_parsed(p))
                    .collect(),
                return_type: Box::new(self.resolve_struct_field_from_parsed(return_type)),
                effects: effects.clone(),
            },
            Type::Closure {
                params,
                return_type,
                effects,
            } => Type::Closure {
                params: params
                    .iter()
                    .map(|p| self.resolve_struct_field_from_parsed(p))
                    .collect(),
                return_type: Box::new(self.resolve_struct_field_from_parsed(return_type)),
                effects: effects.clone(),
            },
            Type::Reference { inner } => {
                let resolved_inner = self.resolve_struct_field_from_parsed(inner);
                Type::reference(resolved_inner)
            }
            Type::Array { element } => {
                let resolved_element = self.resolve_struct_field_from_parsed(element);
                Type::array(resolved_element)
            }
            // Sum 类型的内部参数也需要递归解析
            Type::Sum { name: sum_name, variants } => {
                let mut resolved_variants = Vec::new();
                for v in variants {
                    let mut resolved_data = Vec::new();
                    for dt in &v.data_types {
                        resolved_data.push(self.resolve_struct_field_from_parsed(dt));
                    }
                    resolved_variants.push(crate::types::SumVariant {
                        name: v.name.clone(),
                        data_types: resolved_data,
                    });
                }
                Type::sum(sum_name.clone(), resolved_variants)
            }
            Type::Generic { name, args } => {
                // 实例化泛型类型
                self.instantiate_generic_type(name, args)
            }
            // 🔧 修复：递归解析元组类型中的元素类型（如 (Point, Point) 中的 Point 骨架）
            Type::Tuple(types) => {
                let resolved: Vec<Type> = types
                    .iter()
                    .map(|t| self.resolve_struct_field_from_parsed(t))
                    .collect();
                Type::tuple(resolved)
            }
            _ => ty.clone(),
        }
    }

    /// 实例化泛型类型：将泛型模板中的类型参数替换为具体参数
    fn instantiate_generic_type(&mut self, name: &str, args: &[Type]) -> Type {
        // 内置泛型类型
        match name {
            "Option" => {
                if args.len() == 1 {
                    return Type::option(args[0].clone());
                }
                return Type::Unknown;
            }
            "Result" => {
                if args.len() == 2 {
                    return Type::result(args[0].clone(), args[1].clone());
                }
                return Type::Unknown;
            }
            _ => {}
        }

        // 用户自定义泛型类型
        // 先克隆定义数据，避免借用冲突
        let gen_def_clone = self.generic_type_defs.get(name).cloned();
        if let Some(gen_def) = gen_def_clone {
            if gen_def.type_params.len() != args.len() {
                return Type::Unknown;
            }

            // 解析泛型参数中的类型
            let mut resolved_args = Vec::new();
            for t in args {
                resolved_args.push(self.resolve_struct_field_from_parsed(t));
            }

            // 构建替换映射：type_param -> 具体类型（HashMap O(1) 查找）
            let subst: std::collections::HashMap<String, Type> = gen_def
                .type_params
                .iter()
                .zip(resolved_args.iter())
                .map(|(param, arg)| (param.clone(), arg.clone()))
                .collect();

            // 在模板中替换类型参数为具体类型，保持 base name
            // 这样在 unify 时同名类型可以直接统一字段
            let instantiated = self.substitute_type_params(&gen_def.template, &subst);

            // 检查是否所有参数都是具体类型（非 Type::Var）
            let all_concrete = resolved_args.iter().all(|t| !matches!(t, Type::Var(_)));

            // 当所有参数都是具体类型时，用单态化名称缓存到 custom_types
            // 但 Type 本身保持 base name
            if all_concrete {
                let mono_name = format!("{}<{}>", name, resolved_args.iter().map(|t| t.to_string()).collect::<Vec<_>>().join(", "));
                if !self.custom_types.contains_key(&mono_name) {
                    self.custom_types.insert(mono_name, instantiated.clone());
                }
            }

            instantiated
        } else {
            Type::Unknown
        }
    }

    /// 在类型模板中替换类型参数为具体类型
    /// 类型参数在模板中以 Type::Struct { name: param_name, fields: [] } 骨架形式存在
    fn substitute_type_params(&mut self, ty: &Type, subst: &std::collections::HashMap<String, Type>) -> Type {
        match ty {
            Type::Struct { name, fields } if fields.is_empty() => {
                // 检查是否是类型参数（HashMap O(1) 查找）
                if let Some(concrete_type) = subst.get(name) {
                    return concrete_type.clone();
                }
                // 不是类型参数，是实际的自定义类型引用
                if let Some(resolved) = self.custom_types.get(name) {
                    resolved.clone()
                } else {
                    ty.clone()
                }
            }
            Type::Struct { name, fields } => {
                let resolved_fields = fields
                    .iter()
                    .map(|f| crate::types::StructField {
                        name: f.name.clone(),
                        field_type: self.substitute_type_params(&f.field_type, subst),
                    })
                    .collect();
                Type::struct_type(name.clone(), resolved_fields)
            }
            Type::Sum { name, variants } => {
                let resolved_variants = variants
                    .iter()
                    .map(|v| crate::types::SumVariant {
                        name: v.name.clone(),
                        data_types: v
                            .data_types
                            .iter()
                            .map(|dt| self.substitute_type_params(dt, subst))
                            .collect(),
                    })
                    .collect();
                Type::sum(name.clone(), resolved_variants)
            }
            Type::Reference { inner } => {
                Type::reference(self.substitute_type_params(inner, subst))
            }
            Type::Array { element } => {
                Type::array(self.substitute_type_params(element, subst))
            }
            Type::Tuple(types) => {
                Type::tuple(types.iter().map(|t| self.substitute_type_params(t, subst)).collect())
            }
            Type::Function {
                params,
                return_type,
                effects,
            } => Type::Function {
                params: params
                    .iter()
                    .map(|p| self.substitute_type_params(p, subst))
                    .collect(),
                return_type: Box::new(self.substitute_type_params(return_type, subst)),
                effects: effects.clone(),
            },
            Type::Closure {
                params,
                return_type,
                effects,
            } => Type::Closure {
                params: params
                    .iter()
                    .map(|p| self.substitute_type_params(p, subst))
                    .collect(),
                return_type: Box::new(self.substitute_type_params(return_type, subst)),
                effects: effects.clone(),
            },
            Type::Generic { name, args } => {
                // 递归替换泛型参数中的类型变量，然后实例化泛型类型
                let resolved_args: Vec<Type> = args.iter()
                    .map(|a| self.substitute_type_params(a, subst))
                    .collect();
                self.instantiate_generic_type(name, &resolved_args)
            }
            _ => ty.clone(),
        }
    }

    /// 重命名类型（用于单态化）
    /// 从字段值推断泛型类型参数
    /// template_field_type 是模板中的字段类型（可能包含类型参数骨架）
    /// value_type 是实际的字段值类型
    /// type_params 是泛型参数名列表
    /// inferred_args 是推断出的参数映射
    fn infer_type_params_from_value(
        &self,
        template_field_type: &Type,
        value_type: &Type,
        type_params: &[String],
        inferred_args: &mut HashMap<String, Type>,
    ) {
        match template_field_type {
            Type::Struct { name, fields } if fields.is_empty() => {
                // 可能是类型参数骨架
                if type_params.contains(name) && !inferred_args.contains_key(name) {
                    inferred_args.insert(name.clone(), value_type.clone());
                }
            }
            _ => {}
        }
    }

    /// 解析 parser 生成的结构化类型，将 Struct 骨架等占位替换为实际自定义类型
    /// 在 process_struct_definitions 阶段使用，此时 custom_types 可能只有骨架
    fn resolve_parsed_type(
        &mut self,
        ty: &Type,
        struct_defs: &HashMap<String, Vec<FieldDef>>,
    ) -> Type {
        match ty {
            Type::Unknown => Type::Unknown,
            Type::Struct { name, fields } if fields.is_empty() => {
                // Parser 创建的 Struct 骨架占位符，检查是否是已定义的结构体
                if let Some(struct_type) = self.custom_types.get(name) {
                    struct_type.clone()
                } else {
                    // 未知类型名，保留骨架
                    ty.clone()
                }
            }
            Type::Reference { inner } => {
                let resolved_inner = self.resolve_parsed_type(inner, struct_defs);
                Type::reference(resolved_inner)
            }
            Type::Array { element } => {
                let resolved_element = self.resolve_parsed_type(element, struct_defs);
                Type::array(resolved_element)
            }
            // Sum 类型的内部参数也需要递归解析
            Type::Sum { name: sum_name, variants } => {
                let mut resolved_variants = Vec::new();
                for v in variants {
                    let mut resolved_data = Vec::new();
                    for dt in &v.data_types {
                        resolved_data.push(self.resolve_parsed_type(dt, struct_defs));
                    }
                    resolved_variants.push(crate::types::SumVariant {
                        name: v.name.clone(),
                        data_types: resolved_data,
                    });
                }
                Type::sum(sum_name.clone(), resolved_variants)
            }
            Type::Generic { name, args } => {
                // 实例化泛型类型
                let mut resolved_args = Vec::new();
                for t in args {
                    resolved_args.push(self.resolve_parsed_type(t, struct_defs));
                }
                self.instantiate_generic_type(name, &resolved_args)
            }
            Type::Struct { name, fields } => {
                // 完整的 struct 类型，递归解析字段
                let mut resolved_fields = Vec::new();
                for f in fields {
                    let field_type = self.resolve_parsed_type(&f.field_type, struct_defs);
                    resolved_fields.push(crate::types::StructField {
                        name: f.name.clone(),
                        field_type,
                    });
                }
                Type::struct_type(name.clone(), resolved_fields)
            }
            Type::Tuple(types) => {
                let mut resolved = Vec::new();
                for t in types {
                    resolved.push(self.resolve_parsed_type(t, struct_defs));
                }
                Type::tuple(resolved)
            }
            _ => ty.clone(),
        }
    }

    /// 解析结构体字段类型，支持延迟解析、循环检测和泛型类型
    fn resolve_struct_field_type(
        &self,
        type_str: &str,
        struct_defs: &HashMap<String, Vec<FieldDef>>,
    ) -> Type {
        self.resolve_generic_type(type_str, struct_defs)
    }

    /// 解析泛型类型字符串，在结构体定义解析阶段使用
    fn resolve_generic_type(
        &self,
        type_str: &str,
        struct_defs: &HashMap<String, Vec<FieldDef>>,
    ) -> Type {
        // 检查是否是引用类型
        if let Some(inner_type_str) = type_str.strip_prefix('&') {
            let inner_type = self.resolve_generic_type(inner_type_str, struct_defs);
            return Type::reference(inner_type);
        }

        // 检查是否是泛型类型
        if let Some(open_bracket) = type_str.find('<') {
            if let Some(close_bracket) = type_str.rfind('>') {
                let base_type = &type_str[..open_bracket];
                let args_str = &type_str[open_bracket + 1..close_bracket];

                // 解析泛型参数
                let generic_args = self.resolve_generic_args(args_str, struct_defs);

                match base_type {
                    "Option" => {
                        if generic_args.len() == 1 {
                            Type::option(generic_args[0].clone())
                        } else {
                            Type::Unknown // 错误的参数数量
                        }
                    }
                    "Result" => {
                        if generic_args.len() == 2 {
                            Type::result(generic_args[0].clone(), generic_args[1].clone())
                        } else {
                            Type::Unknown // 错误的参数数量
                        }
                    }
                    _ => {
                        // 其他泛型类型可以在将来支持
                        Type::Unknown
                    }
                }
            } else {
                Type::Unknown // 没有匹配的 >
            }
        } else {
            // 非泛型类型
            match type_str {
                "number" => Type::Number,
                "bool" => Type::Bool,
                "i8" => Type::Int(IntKind::I8),
                "i16" => Type::Int(IntKind::I16),
                "u8" => Type::Int(IntKind::U8),
                "u16" => Type::Int(IntKind::U16),
                "u32" => Type::Int(IntKind::U32),
                "u64" => Type::Int(IntKind::U64),
                "usize" => Type::Int(IntKind::USize),
                "unit" => Type::Unit,
                _ => {
                    // 检查是否是已定义的结构体类型
                    if struct_defs.contains_key(type_str) {
                        // 获取已经创建的结构体类型骨架
                        if let Some(struct_type) = self.custom_types.get(type_str) {
                            struct_type.clone()
                        } else {
                            // 如果还没有创建骨架，创建一个临时的
                            Type::struct_type(type_str.to_string(), vec![])
                        }
                    } else if let Some(custom_type) = self.custom_types.get(type_str) {
                        custom_type.clone()
                    } else {
                        Type::Unknown
                    }
                }
            }
        }
    }

    /// 解析泛型参数列表，在结构体定义解析阶段使用
    fn resolve_generic_args(
        &self,
        args_str: &str,
        struct_defs: &HashMap<String, Vec<FieldDef>>,
    ) -> Vec<Type> {
        if args_str.trim().is_empty() {
            return vec![];
        }

        // 简单的参数分割（不处理嵌套的 <> ）
        let args: Vec<&str> = args_str.split(',').map(|s| s.trim()).collect();
        args.into_iter()
            .map(|arg| self.resolve_generic_type(arg, struct_defs))
            .collect()
    }

    /// 添加类型检查错误
    fn add_error(&mut self, error: TypeCheckError) {
        let message = error.to_string();
        let span = error.span();
        let code = error.error_code().to_string();
        let help = match &error {
            TypeCheckError::TypeMismatch { expected, found, context, .. } => {
                // 根据类型不匹配的上下文提供不同的帮助信息
                if let Some(ctx) = context {
                    Some(ctx.clone())
                } else {
                    // 根据类型给出通用建议
                    let expected_str = format!("{:?}", expected);
                    let found_str = format!("{:?}", found);
                    if expected_str.contains("number") && found_str.contains("string") {
                        Some("数字和字符串不能直接运算。如果需要拼接，可以使用 `+` 运算符".to_string())
                    } else if expected_str.contains("string") && found_str.contains("number") {
                        Some("数字不能直接用作字符串。可以使用 `\"\" + number` 转换为字符串".to_string())
                    } else if expected_str.contains("bool") && found_str.contains("number") {
                        Some("数字不能用作布尔值。请使用比较运算符 (如 `x > 0`) 代替".to_string())
                    } else if expected_str.contains("number") && found_str.contains("bool") {
                        Some("布尔值不能用作数字。可以使用 `if b { 1 } else { 0 }` 转换".to_string())
                    } else {
                        None
                    }
                }
            }
            TypeCheckError::MissingFields { missing, expected, found, .. } => {
                if !missing.is_empty() {
                    Some(format!("请添加缺少的字段: {}", missing.join(", ")))
                } else if found > expected {
                    Some(format!("请移除多余的 {} 个字段", found - expected))
                } else {
                    None
                }
            }
            TypeCheckError::UnknownField { field_name, available_fields, .. } => {
                // 查找最接近的字段名
                let suggestion = available_fields.iter()
                    .filter(|f| Self::levenshtein(field_name, f) <= 3)
                    .min_by_key(|f| Self::levenshtein(field_name, f));
                suggestion.map(|s| format!("你是否想使用 `{}`?", s))
            }
            TypeCheckError::NonExhaustiveMatch { missing_patterns, .. } => {
                Some(format!("请添加缺少的模式: {}", missing_patterns.join(", ")))
            }
            TypeCheckError::ArityMismatch { expected, found, .. } => {
                if found < expected {
                    Some(format!("请添加缺少的 {} 个参数", expected - found))
                } else {
                    Some(format!("请移除多余的 {} 个参数", found - expected))
                }
            }
            TypeCheckError::UndefinedVariable { name, .. } => {
                Some(format!("请确保 '{}' 在使用前已定义。可以使用 'let {} = ...' 来定义它", name, name))
            }
            TypeCheckError::DuplicateFunctionDefinition { name, .. } => {
                Some(format!("请重命名其中一个 '{}' 函数，或删除重复的定义", name))
            }
            TypeCheckError::DuplicateParameterName { name, .. } => {
                Some(format!("参数名 '{}' 重复，请使用不同的参数名", name))
            }
            TypeCheckError::NotCallable { .. } => {
                Some("只有函数和闭包可以被调用。请检查表达式是否为可调用类型".to_string())
            }
            TypeCheckError::InfiniteType { .. } => {
                Some("类型推断出现了无限递归。请检查函数或表达式是否存在循环类型引用".to_string())
            }
            TypeCheckError::InvalidMainReturnType { .. } => {
                Some("main 函数的返回类型必须是 number（或省略类型标注）".to_string())
            }
            TypeCheckError::InvalidPattern { message, .. } => {
                Some(message.clone())
            }
            _ => None,
        };
        self.diagnostics.add_error_with_code(message, span, code, help);
    }

    /// 添加编译器警告
    fn add_warning(&mut self, message: impl Into<String>, span: karte_diagnostics::Span) {
        self.diagnostics.add_warning(message, span);
    }

    /// 获取诊断信息
    pub fn diagnostics(&self) -> &DiagnosticBag {
        &self.diagnostics
    }

    /// 消费并返回诊断信息
    pub fn into_diagnostics(self) -> DiagnosticBag {
        self.diagnostics
    }
}

/// 便捷函数：对表达式进行类型检查
pub fn type_check(expr: &Expr) -> (Type, DiagnosticBag) {
    type_check_with_context(expr, ModuleContext::default())
}

pub fn type_check_with_context(expr: &Expr, context: ModuleContext) -> (Type, DiagnosticBag) {
    let mut checker = TypeChecker::new();
    let result_type = checker.check_program_with_context(expr, &context);
    (result_type, checker.into_diagnostics())
}

/// 带lambda_types的类型检查
pub fn type_check_with_context_and_maps(
    expr: &Expr,
    context: ModuleContext,
) -> (Type, HashMap<usize, Type>, DiagnosticBag) {
    let mut checker = TypeChecker::new();
    let result_type = checker.check_program_with_context(expr, &context);
    let expr_types = checker.get_lambda_types(); // 方法名保持不变以保持兼容性
    (result_type, expr_types, checker.into_diagnostics())
}

/// LSP 专用类型检查，返回完整的分析结果
pub fn type_check_for_lsp(expr: &Expr) -> LspTypeInfo {
    type_check_for_lsp_with_context(expr, ModuleContext::default())
}

/// 带模块上下文的 LSP 专用类型检查
pub fn type_check_for_lsp_with_context(expr: &Expr, context: ModuleContext) -> LspTypeInfo {
    let mut checker = TypeChecker::new();
    let result_type = checker.check_program_with_context(expr, &context);
    let expr_types = checker.get_lambda_types();
    let expr_types_by_id = checker.expr_types_by_id.clone();
    let expr_id_index = checker.expr_id_index.clone();
    let function_signatures = checker.function_signatures.clone();
    let function_schemes = checker.function_schemes.clone();
    let let_bindings = checker.let_bindings.clone();
    let let_binding_types = let_bindings
        .iter()
        .map(|b| ((b.span.start, b.span.end), b.inferred_type.clone()))
        .collect();
    let handler_arm_param_types = checker.handler_arm_param_types.clone();
    let handler_return_param_types = checker.handler_return_param_types.clone();
    let lambda_param_types = checker.lambda_param_types.clone();
    let diagnostics = checker.into_diagnostics();

    LspTypeInfo {
        result_type,
        expr_types,
        expr_types_by_id,
        expr_id_index,
        function_signatures,
        function_schemes,
        let_bindings,
        let_binding_types,
        handler_arm_param_types,
        handler_return_param_types,
        lambda_param_types,
        diagnostics,
    }
}

/// LSP 类型信息结果
#[derive(Debug)]
pub struct LspTypeInfo {
    pub result_type: Type,
    pub expr_types: HashMap<usize, Type>,
    /// 按稳定 ExprId 索引的表达式类型表
    pub expr_types_by_id: HashMap<ExprId, Type>,
    /// 确定性 AST ExprId 索引表
    pub expr_id_index: ExprIdIndex,
    /// 函数签名信息（函数名 -> 完整解析后的签名，含推断返回类型、推断效应行与显式标注标记）
    pub function_signatures: HashMap<String, FunctionSignature>,
    /// 泛型函数的类型方案
    pub function_schemes: HashMap<String, TypeScheme>,
    /// 所有 `let` / `let mut` 绑定的推断类型列表
    pub let_bindings: Vec<LetBindingInfo>,
    /// 按 `(stmt_span.start, stmt_span.end)` 索引的 `let` 绑定推断类型（O(1) 查找）
    pub let_binding_types: HashMap<(usize, usize), Type>,
    /// 按 `(arm.span.start, arm.span.end)` 索引的结构化 `handle` 分支参数类型列表
    pub handler_arm_param_types: HashMap<(usize, usize), Vec<(String, Type)>>,
    /// 按 `(return_clause.span.start, return_clause.span.end)` 索引的 `return(v)` 参数类型
    pub handler_return_param_types: HashMap<(usize, usize), (String, Type)>,
    /// 按 `(param.span.start, param.span.end)` 索引的 Lambda 参数推断类型
    pub lambda_param_types: HashMap<(usize, usize), Type>,
    pub diagnostics: DiagnosticBag,
}

#[cfg(test)]
mod assignment_type_check_tests {
    use super::*;
    use crate::ast::*;
    use karte_diagnostics::Span;

    fn make_span() -> Span {
        Span::new(0, 0)
    }

    #[test]
    fn test_variable_assignment_type_check() {
        let mut checker = TypeChecker::new();
        let mut env = TypeEnvironment::new();

        // let x = 5; x = 10;
        let assignment = Expr::Assignment {
            target: Box::new(Expr::Identifier {
                name: "x".to_string(),
                span: make_span(),
            }),
            value: Box::new(Expr::Number {
                value: 10,
                span: make_span(),
            }),
            span: make_span(),
        };

        // 先添加x到环境中
        env.insert("x".to_string(), Type::Number);

        let result_type = checker.infer_expr(&assignment, &env);
        assert_eq!(result_type, Type::Unit, "赋值表达式应该返回Unit类型");
        assert!(checker.diagnostics().is_empty(), "不应该有类型错误");
    }

    #[cfg(test)]
    mod module_context_type_tests {
        use super::*;

        #[test]
        fn dependency_interfaces_seed_function_types() {
            let mut context = ModuleContext::default();
            context.add_import_symbol(vec!["utils".into()], "add".into(), "add".into());

            let mut iface = ExternalModuleInterface::default();
            iface.functions.insert(
                "add".into(),
                ExternalFunctionSignature {
                    name: "add".into(),
                    params: 2,
                },
            );
            let mut interfaces = HashMap::new();
            interfaces.insert("utils".into(), iface);
            context.set_dependency_interfaces(interfaces);

            let mut checker = TypeChecker::new();
            let mut env = TypeEnvironment::new();
            checker.apply_module_context(&context, &mut env);

            match env.get("add") {
                Some(Type::Function { params, .. }) => assert_eq!(params.len(), 2),
                other => panic!(
                    "expected function type seeded from interface, got {:?}",
                    other
                ),
            }
        }

        #[test]
        fn unknown_dependencies_stay_unbound() {
            let mut context = ModuleContext::default();
            context.add_import_symbol(vec!["utils".into()], "missing".into(), "missing".into());

            let mut checker = TypeChecker::new();
            let mut env = TypeEnvironment::new();
            checker.apply_module_context(&context, &mut env);

            match env.get("missing") {
                Some(Type::Var(_)) => {} // fallback to fresh type variable
                other => panic!(
                    "expected fresh type variable for missing symbol, got {:?}",
                    other
                ),
            }
        }

        #[test]
        fn module_symbol_alias_resolves_function_type() {
            let mut context = ModuleContext::default();
            context.add_import_symbol(
                vec!["std".into(), "array".into()],
                "*".into(),
                "array".into(),
            );

            let mut iface = ExternalModuleInterface::default();
            iface.functions.insert(
                "len".into(),
                ExternalFunctionSignature {
                    name: "len".into(),
                    params: 1,
                },
            );
            let mut interfaces = HashMap::new();
            interfaces.insert("std.array".into(), iface);
            context.set_dependency_interfaces(interfaces);

            let expr = Expr::ModuleSymbolAccess {
                module_path: vec!["array".into()],
                symbol: "len".into(),
                span: Span::new(0, 0),
            };

            let (ty, diagnostics) = type_check_with_context(&expr, context);
            assert!(
                diagnostics.is_empty(),
                "unexpected diagnostics: {:?}",
                diagnostics
            );

            match ty {
                Type::Function { params, .. } => assert_eq!(params.len(), 1),
                other => panic!("expected function type, got {:?}", other),
            }
        }

        #[test]
        fn module_symbol_without_interface_reports_error() {
            let mut context = ModuleContext::default();
            context.add_import_symbol(
                vec!["std".into(), "array".into()],
                "*".into(),
                "array".into(),
            );

            let expr = Expr::ModuleSymbolAccess {
                module_path: vec!["array".into()],
                symbol: "len".into(),
                span: Span::new(0, 0),
            };

            let (_, diagnostics) = type_check_with_context(&expr, context);
            assert!(diagnostics.has_errors(), "expected availability error");
            assert!(diagnostics
                .diagnostics
                .iter()
                .any(|diag| diag.message.contains("std.array")));
        }

        #[test]
        fn module_symbol_undefined_export_reports_error() {
            let mut context = ModuleContext::default();
            context.add_import_symbol(
                vec!["std".into(), "array".into()],
                "*".into(),
                "array".into(),
            );

            let mut iface = ExternalModuleInterface::default();
            iface.functions.insert(
                "len".into(),
                ExternalFunctionSignature {
                    name: "len".into(),
                    params: 1,
                },
            );
            let mut interfaces = HashMap::new();
            interfaces.insert("std.array".into(), iface);
            context.set_dependency_interfaces(interfaces);

            let expr = Expr::ModuleSymbolAccess {
                module_path: vec!["array".into()],
                symbol: "missing".into(),
                span: Span::new(0, 0),
            };

            let (_, diagnostics) = type_check_with_context(&expr, context);
            assert!(diagnostics.has_errors(), "expected export error");
            assert!(diagnostics
                .diagnostics
                .iter()
                .any(|diag| diag.message.contains("未导出 `missing`")));
        }
    }
    #[test]
    fn test_assignment_to_undefined_variable() {
        let mut checker = TypeChecker::new();
        let env = TypeEnvironment::new();

        // y = 42; (y未定义)
        let assignment = Expr::Assignment {
            target: Box::new(Expr::Identifier {
                name: "y".to_string(),
                span: make_span(),
            }),
            value: Box::new(Expr::Number {
                value: 42,
                span: make_span(),
            }),
            span: make_span(),
        };

        let _result_type = checker.infer_expr(&assignment, &env);
        assert!(!checker.diagnostics().is_empty(), "应该有未定义变量的错误");
    }

    #[test]
    fn test_assignment_type_compatibility() {
        let mut checker = TypeChecker::new();
        let mut env = TypeEnvironment::new();

        // let x = 5; x = true; (类型不兼容)
        env.insert("x".to_string(), Type::Number);

        let field_assignment = Expr::Assignment {
            target: Box::new(Expr::FieldAccess {
                object: Box::new(Expr::Identifier {
                    name: "p".to_string(),
                    span: make_span(),
                }),
                field: "x".to_string(),
                span: make_span(),
            }),
            value: Box::new(Expr::Number {
                value: 42,
                span: make_span(),
            }),
            span: make_span(),
        };

        let result_type = checker.infer_expr(&field_assignment, &env);
        assert_eq!(result_type, Type::Unit, "字段赋值表达式应该返回Unit类型");
    }

    #[test]
    fn test_assignment_statement_type_check() {
        let mut checker = TypeChecker::new();
        let mut env = TypeEnvironment::new();

        env.insert("x".to_string(), Type::Number);

        let assignment_statement = Statement::Assignment {
            target: Expr::Identifier {
                name: "x".to_string(),
                span: make_span(),
            },
            value: Expr::Number {
                value: 100,
                span: make_span(),
            },
            span: make_span(),
        };

        checker.infer_statement(&assignment_statement, &mut env);
        assert!(checker.diagnostics().is_empty(), "赋值语句不应该有类型错误");
    }

    #[test]
    fn test_invalid_assignment_target() {
        let mut checker = TypeChecker::new();
        let env = TypeEnvironment::new();

        // 5 = 10; (数字字面量不能作为赋值目标)
        let invalid_assignment = Expr::Assignment {
            target: Box::new(Expr::Number {
                value: 5,
                span: make_span(),
            }),
            value: Box::new(Expr::Number {
                value: 10,
                span: make_span(),
            }),
            span: make_span(),
        };

        let _result_type = checker.infer_expr(&invalid_assignment, &env);
        assert!(
            !checker.diagnostics().is_empty(),
            "应该有无效赋值目标的错误"
        );
    }
}

#[cfg(test)]
mod p0_soundness_tests {
    use super::*;
    use crate::ast::*;
    use crate::types::StructField;
    use karte_diagnostics::Span;

    fn sp(start: usize, end: usize) -> Span {
        Span::new(start, end)
    }

    fn id_fn_stmt(span: Span) -> Statement {
        Statement::FunctionDef {
            name: "id".to_string(),
            type_params: vec![],
            params: vec![Parameter {
                name: "x".to_string(),
                type_annotation: None,
                span: sp(span.start + 1, span.start + 2),
            }],
            return_type: None,
            effects: None,
            is_kernel: false,
            body: Expr::Identifier {
                name: "x".to_string(),
                span: sp(span.start + 3, span.start + 4),
            },
            is_pub: false,
            span,
        }
    }

    fn add1_fn_stmt(span: Span) -> Statement {
        Statement::FunctionDef {
            name: "add1".to_string(),
            type_params: vec![],
            params: vec![Parameter {
                name: "x".to_string(),
                type_annotation: None,
                span: sp(span.start + 1, span.start + 2),
            }],
            return_type: None,
            effects: None,
            is_kernel: false,
            body: Expr::BinaryOp {
                left: Box::new(Expr::Identifier {
                    name: "x".to_string(),
                    span: sp(span.start + 3, span.start + 4),
                }),
                op: BinaryOperator::Add,
                right: Box::new(Expr::Number {
                    value: 1,
                    span: sp(span.start + 5, span.start + 6),
                }),
                span: sp(span.start + 3, span.start + 6),
            },
            is_pub: false,
            span,
        }
    }

    #[test]
    fn test_let_polymorphism_id_rejects_string_from_number() {
        // fn id(x) { x }; let s: string = id(1); s
        let program = Expr::Block {
            statements: vec![
                id_fn_stmt(sp(0, 10)),
                Statement::Let {
                    name: "s".to_string(),
                    pattern: None,
                    type_annotation: Some(Type::String),
                    value: Expr::FunctionCall {
                        function: Box::new(Expr::Identifier {
                            name: "id".to_string(),
                            span: sp(20, 22),
                        }),
                        args: vec![Expr::Number {
                            value: 1,
                            span: sp(23, 24),
                        }],
                        span: sp(20, 25),
                    },
                    span: sp(12, 26),
                },
            ],
            final_expr: Some(Box::new(Expr::Identifier {
                name: "s".to_string(),
                span: sp(27, 28),
            })),
            span: sp(0, 30),
        };

        let (_, diagnostics) = type_check(&program);
        assert!(
            diagnostics.has_errors(),
            "let s: string = id(1) MUST fail type checking"
        );
    }

    #[test]
    fn test_let_polymorphism_id_allows_multiple_valid_instantiations() {
        // fn id(x) { x }; let a: number = id(1); let b: string = id("ok"); a
        let program = Expr::Block {
            statements: vec![
                id_fn_stmt(sp(0, 10)),
                Statement::Let {
                    name: "a".to_string(),
                    pattern: None,
                    type_annotation: Some(Type::Number),
                    value: Expr::FunctionCall {
                        function: Box::new(Expr::Identifier {
                            name: "id".to_string(),
                            span: sp(20, 22),
                        }),
                        args: vec![Expr::Number {
                            value: 1,
                            span: sp(23, 24),
                        }],
                        span: sp(20, 25),
                    },
                    span: sp(12, 26),
                },
                Statement::Let {
                    name: "b".to_string(),
                    pattern: None,
                    type_annotation: Some(Type::String),
                    value: Expr::FunctionCall {
                        function: Box::new(Expr::Identifier {
                            name: "id".to_string(),
                            span: sp(35, 37),
                        }),
                        args: vec![Expr::StringLiteral {
                            value: "ok".to_string(),
                            span: sp(38, 42),
                        }],
                        span: sp(35, 43),
                    },
                    span: sp(28, 44),
                },
            ],
            final_expr: Some(Box::new(Expr::Identifier {
                name: "a".to_string(),
                span: sp(45, 46),
            })),
            span: sp(0, 50),
        };

        let (ty, diagnostics) = type_check(&program);
        assert!(
            !diagnostics.has_errors(),
            "valid polymorphic id instantiations should pass, got: {:?}",
            diagnostics
        );
        assert_eq!(ty, Type::Number);
    }

    #[test]
    fn test_let_polymorphism_add1_rejects_string_argument() {
        // fn add1(x) { x + 1 }; add1("oops")
        let program = Expr::Block {
            statements: vec![add1_fn_stmt(sp(0, 15))],
            final_expr: Some(Box::new(Expr::FunctionCall {
                function: Box::new(Expr::Identifier {
                    name: "add1".to_string(),
                    span: sp(20, 24),
                }),
                args: vec![Expr::StringLiteral {
                    value: "oops".to_string(),
                    span: sp(25, 31),
                }],
                span: sp(20, 32),
            })),
            span: sp(0, 35),
        };

        let (_, diagnostics) = type_check(&program);
        assert!(
            diagnostics.has_errors(),
            "add1(\"oops\") MUST fail type checking"
        );
    }

    #[test]
    fn test_let_polymorphism_does_not_quantify_outer_env_var() {
        // fn outer(y) { fn inner(x) { y }; inner(1) }; let s: string = outer(42); s
        let inner_fn = Statement::FunctionDef {
            name: "inner".to_string(),
            type_params: vec![],
            params: vec![Parameter {
                name: "x".to_string(),
                type_annotation: None,
                span: sp(12, 13),
            }],
            return_type: None,
            effects: None,
            is_kernel: false,
            body: Expr::Identifier {
                name: "y".to_string(),
                span: sp(15, 16),
            },
            is_pub: false,
            span: sp(10, 18),
        };
        let outer_fn = Statement::FunctionDef {
            name: "outer".to_string(),
            type_params: vec![],
            params: vec![Parameter {
                name: "y".to_string(),
                type_annotation: None,
                span: sp(5, 6),
            }],
            return_type: None,
            effects: None,
            is_kernel: false,
            body: Expr::Block {
                statements: vec![inner_fn],
                final_expr: Some(Box::new(Expr::FunctionCall {
                    function: Box::new(Expr::Identifier {
                        name: "inner".to_string(),
                        span: sp(20, 25),
                    }),
                    args: vec![Expr::Number {
                        value: 1,
                        span: sp(26, 27),
                    }],
                    span: sp(20, 28),
                })),
                span: sp(8, 30),
            },
            is_pub: false,
            span: sp(0, 31),
        };
        let program = Expr::Block {
            statements: vec![
                outer_fn,
                Statement::Let {
                    name: "s".to_string(),
                    pattern: None,
                    type_annotation: Some(Type::String),
                    value: Expr::FunctionCall {
                        function: Box::new(Expr::Identifier {
                            name: "outer".to_string(),
                            span: sp(40, 45),
                        }),
                        args: vec![Expr::Number {
                            value: 42,
                            span: sp(46, 48),
                        }],
                        span: sp(40, 49),
                    },
                    span: sp(32, 50),
                },
            ],
            final_expr: Some(Box::new(Expr::Identifier {
                name: "s".to_string(),
                span: sp(51, 52),
            })),
            span: sp(0, 55),
        };

        let (_, diagnostics) = type_check(&program);
        assert!(
            diagnostics.has_errors(),
            "outer env type var captured by nested fn must not be generalized"
        );
    }

    #[test]
    fn test_string_add_struct_rejected() {
        // struct Point { x: number, y: number }; "hi" + Point { x: 1, y: 2 }
        let struct_def = Statement::StructDef {
            name: "Point".to_string(),
            type_params: vec![],
            fields: vec![
                FieldDef {
                    name: "x".to_string(),
                    field_type: Type::Number,
                    span: sp(1, 5),
                },
                FieldDef {
                    name: "y".to_string(),
                    field_type: Type::Number,
                    span: sp(6, 10),
                },
            ],
            is_pub: false,
            span: sp(0, 12),
        };
        let point_lit = Expr::StructLiteral {
            name: "Point".to_string(),
            fields: vec![
                FieldInit {
                    name: "x".to_string(),
                    value: Expr::Number {
                        value: 1,
                        span: sp(25, 26),
                    },
                    span: sp(23, 26),
                },
                FieldInit {
                    name: "y".to_string(),
                    value: Expr::Number {
                        value: 2,
                        span: sp(29, 30),
                    },
                    span: sp(27, 30),
                },
            ],
            span: sp(20, 31),
        };

        let program_rhs = Expr::Block {
            statements: vec![struct_def.clone()],
            final_expr: Some(Box::new(Expr::BinaryOp {
                left: Box::new(Expr::StringLiteral {
                    value: "hi".to_string(),
                    span: sp(15, 19),
                }),
                op: BinaryOperator::Add,
                right: Box::new(point_lit.clone()),
                span: sp(15, 31),
            })),
            span: sp(0, 35),
        };
        let (_, diag_rhs) = type_check(&program_rhs);
        assert!(
            diag_rhs.has_errors(),
            "\"hi\" + Point {{ x: 1, y: 2 }} MUST fail type checking"
        );

        let program_lhs = Expr::Block {
            statements: vec![struct_def],
            final_expr: Some(Box::new(Expr::BinaryOp {
                left: Box::new(point_lit),
                op: BinaryOperator::Add,
                right: Box::new(Expr::StringLiteral {
                    value: "hi".to_string(),
                    span: sp(32, 36),
                }),
                span: sp(15, 36),
            })),
            span: sp(0, 40),
        };
        let (_, diag_lhs) = type_check(&program_lhs);
        assert!(
            diag_lhs.has_errors(),
            "Point {{ x: 1, y: 2 }} + \"hi\" MUST fail type checking"
        );
    }

    #[test]
    fn test_string_concat_with_string_and_number_allowed() {
        let program = Expr::Block {
            statements: vec![],
            final_expr: Some(Box::new(Expr::BinaryOp {
                left: Box::new(Expr::BinaryOp {
                    left: Box::new(Expr::StringLiteral {
                        value: "val=".to_string(),
                        span: sp(0, 6),
                    }),
                    op: BinaryOperator::Add,
                    right: Box::new(Expr::Number {
                        value: 42,
                        span: sp(9, 11),
                    }),
                    span: sp(0, 11),
                }),
                op: BinaryOperator::Add,
                right: Box::new(Expr::StringLiteral {
                    value: "!".to_string(),
                    span: sp(14, 17),
                }),
                span: sp(0, 17),
            })),
            span: sp(0, 20),
        };
        let (ty, diag) = type_check(&program);
        assert!(!diag.has_errors(), "unexpected errors: {:?}", diag);
        assert_eq!(ty, Type::String);
    }

    #[test]
    fn test_break_and_continue_outside_loop_rejected() {
        let break_program = Expr::Block {
            statements: vec![Statement::Expression {
                expr: Expr::Break { span: sp(0, 5) },
                span: sp(0, 5),
            }],
            final_expr: None,
            span: sp(0, 6),
        };
        let (_, break_diag) = type_check(&break_program);
        assert!(
            break_diag.has_errors(),
            "break outside loop MUST fail type checking"
        );

        let continue_program = Expr::Block {
            statements: vec![Statement::Expression {
                expr: Expr::Continue { span: sp(0, 8) },
                span: sp(0, 8),
            }],
            final_expr: None,
            span: sp(0, 9),
        };
        let (_, cont_diag) = type_check(&continue_program);
        assert!(
            cont_diag.has_errors(),
            "continue outside loop MUST fail type checking"
        );
    }

    #[test]
    fn test_break_inside_loop_allowed_but_not_inside_nested_fn() {
        let valid = Expr::While {
            condition: Box::new(Expr::Boolean {
                value: true,
                span: sp(6, 10),
            }),
            body: Box::new(Expr::Block {
                statements: vec![Statement::Expression {
                    expr: Expr::Break { span: sp(12, 17) },
                    span: sp(12, 17),
                }],
                final_expr: None,
                span: sp(11, 19),
            }),
            span: sp(0, 20),
        };
        let (_, valid_diag) = type_check(&valid);
        assert!(
            !valid_diag.has_errors(),
            "break directly inside while loop should pass, got: {:?}",
            valid_diag
        );

        let invalid = Expr::While {
            condition: Box::new(Expr::Boolean {
                value: true,
                span: sp(6, 10),
            }),
            body: Box::new(Expr::Block {
                statements: vec![Statement::FunctionDef {
                    name: "inner".to_string(),
                    type_params: vec![],
                    params: vec![],
                    return_type: Some(Type::Unit),
                    effects: None,
                    is_kernel: false,
                    body: Expr::Block {
                        statements: vec![Statement::Expression {
                            expr: Expr::Break { span: sp(20, 25) },
                            span: sp(20, 25),
                        }],
                        final_expr: None,
                        span: sp(18, 27),
                    },
                    is_pub: false,
                    span: sp(12, 28),
                }],
                final_expr: None,
                span: sp(11, 30),
            }),
            span: sp(0, 31),
        };
        let (_, invalid_diag) = type_check(&invalid);
        assert!(
            invalid_diag.has_errors(),
            "break inside a nested fn declared inside a loop MUST fail"
        );
    }

    #[test]
    fn test_return_type_mismatch_and_return_outside_function_rejected() {
        // fn f() -> number { if true { return "bad"; }; 0 }
        let wrong_return = Expr::Block {
            statements: vec![Statement::FunctionDef {
                name: "f".to_string(),
                type_params: vec![],
                params: vec![],
                return_type: Some(Type::Number),
                effects: None,
                is_kernel: false,
                body: Expr::Block {
                    statements: vec![Statement::Expression {
                        expr: Expr::If {
                            condition: Box::new(Expr::Boolean {
                                value: true,
                                span: sp(15, 19),
                            }),
                            then_branch: Box::new(Expr::Block {
                                statements: vec![Statement::Expression {
                                    expr: Expr::Return {
                                        value: Some(Box::new(Expr::StringLiteral {
                                            value: "bad".to_string(),
                                            span: sp(28, 33),
                                        })),
                                        span: sp(21, 33),
                                    },
                                    span: sp(21, 34),
                                }],
                                final_expr: None,
                                span: sp(20, 35),
                            }),
                            else_branch: None,
                            span: sp(12, 35),
                        },
                        span: sp(12, 36),
                    }],
                    final_expr: Some(Box::new(Expr::Number {
                        value: 0,
                        span: sp(37, 38),
                    })),
                    span: sp(10, 40),
                },
                is_pub: false,
                span: sp(0, 41),
            }],
            final_expr: None,
            span: sp(0, 42),
        };
        let (_, wrong_diag) = type_check(&wrong_return);
        assert!(
            wrong_diag.has_errors(),
            "early return with string inside -> number function MUST fail"
        );

        // top-level return outside any function
        let top_level_return = Expr::Return {
            value: Some(Box::new(Expr::Number {
                value: 1,
                span: sp(7, 8),
            })),
            span: sp(0, 8),
        };
        let (_, top_diag) = type_check(&top_level_return);
        assert!(
            top_diag.has_errors(),
            "return outside function MUST fail type checking"
        );
    }

    #[test]
    fn test_nested_fn_in_statement_and_block_never_panics() {
        // Standalone Expr::Statement { stmt: FunctionDef } (never passed through Block hoisting)
        let standalone_fn = Expr::Statement {
            stmt: Box::new(Statement::FunctionDef {
                name: "local_add".to_string(),
                type_params: vec![],
                params: vec![Parameter {
                    name: "x".to_string(),
                    type_annotation: Some(Type::Number),
                    span: sp(1, 2),
                }],
                return_type: Some(Type::Number),
                effects: None,
                is_kernel: false,
                body: Expr::BinaryOp {
                    left: Box::new(Expr::Identifier {
                        name: "x".to_string(),
                        span: sp(5, 6),
                    }),
                    op: BinaryOperator::Add,
                    right: Box::new(Expr::Number {
                        value: 1,
                        span: sp(9, 10),
                    }),
                    span: sp(5, 10),
                },
                is_pub: false,
                span: sp(0, 12),
            }),
            span: sp(0, 12),
        };
        let (_, standalone_diag) = type_check(&standalone_fn);
        assert!(
            !standalone_diag.has_errors(),
            "standalone FunctionDef statement should not panic or error: {:?}",
            standalone_diag
        );

        // Nested fn inside another function's block, and ensuring its scheme does not leak out
        let program = Expr::Block {
            statements: vec![
                Statement::FunctionDef {
                    name: "outer".to_string(),
                    type_params: vec![],
                    params: vec![],
                    return_type: Some(Type::Number),
                    effects: None,
                    is_kernel: false,
                    body: Expr::Block {
                        statements: vec![id_fn_stmt(sp(10, 20))],
                        final_expr: Some(Box::new(Expr::FunctionCall {
                            function: Box::new(Expr::Identifier {
                                name: "id".to_string(),
                                span: sp(22, 24),
                            }),
                            args: vec![Expr::Number {
                                value: 7,
                                span: sp(25, 26),
                            }],
                            span: sp(22, 27),
                        })),
                        span: sp(8, 28),
                    },
                    is_pub: false,
                    span: sp(0, 29),
                },
                Statement::FunctionDef {
                    name: "leaker".to_string(),
                    type_params: vec![],
                    params: vec![],
                    return_type: Some(Type::Number),
                    effects: None,
                    is_kernel: false,
                    body: Expr::FunctionCall {
                        function: Box::new(Expr::Identifier {
                            name: "id".to_string(),
                            span: sp(40, 42),
                        }),
                        args: vec![Expr::Number {
                            value: 1,
                            span: sp(43, 44),
                        }],
                        span: sp(40, 45),
                    },
                    is_pub: false,
                    span: sp(30, 46),
                },
            ],
            final_expr: None,
            span: sp(0, 50),
        };
        let (_, diag) = type_check(&program);
        assert!(
            diag.has_errors(),
            "nested polymorphic fn `id` must NOT leak into sibling function `leaker`"
        );
        // Suppress unused import warning on StructField if needed
        let _ = StructField::new("x".to_string(), Type::Number);
    }

    #[test]
    fn test_wave7a_generic_struct_pattern_matching() {
        use crate::ast::{FieldDef, FieldInit, MatchArm, Pattern, StructFieldPattern};
        // struct Pair<A, B> { first: A, second: B }
        let pair_def = Statement::StructDef {
            name: "Pair".to_string(),
            type_params: vec!["A".to_string(), "B".to_string()],
            fields: vec![
                FieldDef {
                    name: "first".to_string(),
                    field_type: Type::Struct {
                        name: "A".to_string(),
                        fields: vec![],
                    },
                    span: sp(1, 2),
                },
                FieldDef {
                    name: "second".to_string(),
                    field_type: Type::Struct {
                        name: "B".to_string(),
                        fields: vec![],
                    },
                    span: sp(3, 4),
                },
            ],
            is_pub: false,
            span: sp(0, 10),
        };

        let make_pair_lit = Expr::StructLiteral {
            name: "Pair".to_string(),
            fields: vec![
                FieldInit {
                    name: "first".to_string(),
                    value: Expr::Number {
                        value: 10,
                        span: sp(20, 22),
                    },
                    span: sp(15, 22),
                },
                FieldInit {
                    name: "second".to_string(),
                    value: Expr::StringLiteral {
                        value: "hi".to_string(),
                        span: sp(30, 34),
                    },
                    span: sp(24, 34),
                },
            ],
            span: sp(12, 35),
        };

        // Positive: `match Pair { first: 10, second: "hi" } { Pair { first, second } => first + 1 }`
        let ok_prog = Expr::Block {
            statements: vec![pair_def.clone()],
            final_expr: Some(Box::new(Expr::Match {
                expr: Box::new(make_pair_lit.clone()),
                arms: vec![MatchArm {
                    pattern: Pattern::Struct {
                        name: "Pair".to_string(),
                        fields: vec![
                            StructFieldPattern {
                                field: "first".to_string(),
                                pattern: Box::new(Pattern::Variable {
                                    name: "first".to_string(),
                                    span: sp(40, 45),
                                }),
                                span: sp(40, 45),
                            },
                            StructFieldPattern {
                                field: "second".to_string(),
                                pattern: Box::new(Pattern::Variable {
                                    name: "second".to_string(),
                                    span: sp(47, 53),
                                }),
                                span: sp(47, 53),
                            },
                        ],
                        rest: false,
                        span: sp(36, 55),
                    },
                    guard: None,
                    body: Expr::BinaryOp {
                        left: Box::new(Expr::Identifier {
                            name: "first".to_string(),
                            span: sp(60, 65),
                        }),
                        op: BinaryOperator::Add,
                        right: Box::new(Expr::Number {
                            value: 1,
                            span: sp(68, 69),
                        }),
                        span: sp(60, 69),
                    },
                    span: sp(36, 70),
                }],
                span: sp(11, 72),
            })),
            span: sp(0, 75),
        };
        let (ty, diag) = type_check(&ok_prog);
        assert!(
            !diag.has_errors(),
            "generic struct pattern Pair<number, string> should succeed: {:?}",
            diag
        );
        assert_eq!(ty, Type::Number);

        // Negative 1: using `second` (which is string!) in `second - 1` MUST fail (subtraction requires number)
        let bad_field_use = Expr::Block {
            statements: vec![pair_def.clone()],
            final_expr: Some(Box::new(Expr::Match {
                expr: Box::new(make_pair_lit),
                arms: vec![MatchArm {
                    pattern: Pattern::Struct {
                        name: "Pair".to_string(),
                        fields: vec![
                            StructFieldPattern {
                                field: "first".to_string(),
                                pattern: Box::new(Pattern::Variable {
                                    name: "first".to_string(),
                                    span: sp(40, 45),
                                }),
                                span: sp(40, 45),
                            },
                            StructFieldPattern {
                                field: "second".to_string(),
                                pattern: Box::new(Pattern::Variable {
                                    name: "second".to_string(),
                                    span: sp(47, 53),
                                }),
                                span: sp(47, 53),
                            },
                        ],
                        rest: false,
                        span: sp(36, 55),
                    },
                    guard: None,
                    body: Expr::BinaryOp {
                        left: Box::new(Expr::Identifier {
                            name: "second".to_string(),
                            span: sp(60, 66),
                        }),
                        op: BinaryOperator::Subtract,
                        right: Box::new(Expr::Number {
                            value: 1,
                            span: sp(69, 70),
                        }),
                        span: sp(60, 70),
                    },
                    span: sp(36, 71),
                }],
                span: sp(11, 72),
            })),
            span: sp(0, 75),
        };
        let (_, bad_diag) = type_check(&bad_field_use);
        assert!(
            bad_diag.has_errors(),
            "subtracting number from Pair.second (string) MUST fail"
        );

        // Negative 2: matching `number` against generic `Pair { first, second }` MUST fail
        let bad_scrutinee = Expr::Block {
            statements: vec![pair_def],
            final_expr: Some(Box::new(Expr::Match {
                expr: Box::new(Expr::Number {
                    value: 42,
                    span: sp(12, 14),
                }),
                arms: vec![MatchArm {
                    pattern: Pattern::Struct {
                        name: "Pair".to_string(),
                        fields: vec![StructFieldPattern {
                            field: "first".to_string(),
                            pattern: Box::new(Pattern::Wildcard { span: sp(20, 21) }),
                            span: sp(20, 21),
                        }],
                        rest: false,
                        span: sp(16, 25),
                    },
                    guard: None,
                    body: Expr::Number {
                        value: 0,
                        span: sp(28, 29),
                    },
                    span: sp(16, 29),
                }],
                span: sp(11, 30),
            })),
            span: sp(0, 31),
        };
        let (_, bad_scrutinee_diag) = type_check(&bad_scrutinee);
        assert!(
            bad_scrutinee_diag.has_errors(),
            "matching number against generic Pair struct pattern MUST fail"
        );
    }

    #[test]
    fn test_wave7a_unqualified_generic_enum_pattern_soundness_and_arity() {
        use crate::ast::{MatchArm, Pattern, TypeVariant};
        // enum Either<A, B> { Left(A), Right(B) }
        let either_def = Statement::TypeDef {
            name: "Either".to_string(),
            type_params: vec!["A".to_string(), "B".to_string()],
            variants: vec![
                TypeVariant {
                    name: "Left".to_string(),
                    data_types: vec![Type::Struct {
                        name: "A".to_string(),
                        fields: vec![],
                    }],
                    span: sp(1, 5),
                },
                TypeVariant {
                    name: "Right".to_string(),
                    data_types: vec![Type::Struct {
                        name: "B".to_string(),
                        fields: vec![],
                    }],
                    span: sp(6, 10),
                },
            ],
            is_pub: false,
            span: sp(0, 12),
        };

        // Negative 1: matching `number` against unqualified generic `Left(x)` MUST fail!
        let bad_scrutinee = Expr::Block {
            statements: vec![either_def.clone()],
            final_expr: Some(Box::new(Expr::Match {
                expr: Box::new(Expr::Number {
                    value: 99,
                    span: sp(15, 17),
                }),
                arms: vec![
                    MatchArm {
                        pattern: Pattern::Constructor {
                            name: "Left".to_string(),
                            args: vec![Pattern::Variable {
                                name: "x".to_string(),
                                span: sp(25, 26),
                            }],
                            span: sp(20, 27),
                        },
                        guard: None,
                        body: Expr::Number {
                            value: 1,
                            span: sp(31, 32),
                        },
                        span: sp(20, 32),
                    },
                    MatchArm {
                        pattern: Pattern::Wildcard { span: sp(34, 35) },
                        guard: None,
                        body: Expr::Number {
                            value: 0,
                            span: sp(39, 40),
                        },
                        span: sp(34, 40),
                    },
                ],
                span: sp(14, 42),
            })),
            span: sp(0, 45),
        };
        let (_, bad_scrut_diag) = type_check(&bad_scrutinee);
        assert!(
            bad_scrut_diag.has_errors(),
            "matching number against unqualified generic enum Left(x) MUST fail"
        );

        // Negative 2: arity mismatch `Left(a, b)` MUST fail!
        let bad_arity = Expr::Block {
            statements: vec![either_def],
            final_expr: Some(Box::new(Expr::Match {
                expr: Box::new(Expr::QualifiedConstructor {
                    type_name: "Either".to_string(),
                    constructor_name: "Left".to_string(),
                    args: vec![Expr::Number {
                        value: 1,
                        span: sp(20, 21),
                    }],
                    span: sp(14, 22),
                }),
                arms: vec![
                    MatchArm {
                        pattern: Pattern::Constructor {
                            name: "Left".to_string(),
                            args: vec![
                                Pattern::Wildcard { span: sp(30, 31) },
                                Pattern::Wildcard { span: sp(33, 34) },
                            ],
                            span: sp(25, 35),
                        },
                        guard: None,
                        body: Expr::Number {
                            value: 1,
                            span: sp(39, 40),
                        },
                        span: sp(25, 40),
                    },
                    MatchArm {
                        pattern: Pattern::Constructor {
                            name: "Right".to_string(),
                            args: vec![Pattern::Wildcard { span: sp(47, 48) }],
                            span: sp(42, 49),
                        },
                        guard: None,
                        body: Expr::Number {
                            value: 2,
                            span: sp(53, 54),
                        },
                        span: sp(42, 54),
                    },
                ],
                span: sp(13, 55),
            })),
            span: sp(0, 56),
        };
        let (_, bad_arity_diag) = type_check(&bad_arity);
        assert!(
            bad_arity_diag.has_errors(),
            "arity mismatch Left(a, b) on 1-arg generic enum variant MUST fail"
        );
    }

    #[test]
    fn test_wave7a_or_pattern_binding_consistency_and_deferred_exhaustiveness() {
        use crate::ast::{MatchArm, Pattern};

        // Or-pattern with mismatched variable sets: `Some(x) | None => 0`
        // (represented as consecutive MatchArms sharing arm.span and body.span, matching parser output)
        let shared_arm_span = sp(20, 45);
        let shared_body = Expr::Number {
            value: 0,
            span: sp(44, 45),
        };
        let mismatch_vars = Expr::Match {
            expr: Box::new(Expr::Constructor {
                name: "Some".to_string(),
                args: vec![Expr::Number {
                    value: 1,
                    span: sp(10, 11),
                }],
                span: sp(5, 12),
            }),
            arms: vec![
                MatchArm {
                    pattern: Pattern::Constructor {
                        name: "Some".to_string(),
                        args: vec![Pattern::Variable {
                            name: "x".to_string(),
                            span: sp(25, 26),
                        }],
                        span: sp(20, 27),
                    },
                    guard: None,
                    body: shared_body.clone(),
                    span: shared_arm_span,
                },
                MatchArm {
                    pattern: Pattern::Constructor {
                        name: "None".to_string(),
                        args: vec![],
                        span: sp(30, 34),
                    },
                    guard: None,
                    body: shared_body,
                    span: shared_arm_span,
                },
            ],
            span: sp(0, 46),
        };
        let (_, mismatch_vars_diag) = type_check(&mismatch_vars);
        assert!(
            mismatch_vars_diag.has_errors(),
            "or-pattern `Some(x) | None => 0` binding inconsistent vars MUST fail"
        );

        // Or-pattern with mismatched types for same var `x`: `Ok(x) | Err(x) => 0` on Result<number, string>
        let shared_arm_span2 = sp(30, 60);
        let shared_body2 = Expr::Number {
            value: 0,
            span: sp(59, 60),
        };
        let mismatch_types = Expr::Block {
            statements: vec![Statement::Let {
                name: "r".to_string(),
                pattern: None,
                type_annotation: Some(Type::result(Type::Number, Type::String)),
                value: Expr::Constructor {
                    name: "Ok".to_string(),
                    args: vec![Expr::Number {
                        value: 1,
                        span: sp(15, 16),
                    }],
                    span: sp(12, 17),
                },
                span: sp(0, 18),
            }],
            final_expr: Some(Box::new(Expr::Match {
                expr: Box::new(Expr::Identifier {
                    name: "r".to_string(),
                    span: sp(25, 26),
                }),
                arms: vec![
                    MatchArm {
                        pattern: Pattern::Constructor {
                            name: "Ok".to_string(),
                            args: vec![Pattern::Variable {
                                name: "x".to_string(),
                                span: sp(33, 34),
                            }],
                            span: sp(30, 35),
                        },
                        guard: None,
                        body: shared_body2.clone(),
                        span: shared_arm_span2,
                    },
                    MatchArm {
                        pattern: Pattern::Constructor {
                            name: "Err".to_string(),
                            args: vec![Pattern::Variable {
                                name: "x".to_string(),
                                span: sp(42, 43),
                            }],
                            span: sp(38, 44),
                        },
                        guard: None,
                        body: shared_body2,
                        span: shared_arm_span2,
                    },
                ],
                span: sp(20, 62),
            })),
            span: sp(0, 65),
        };
        let (_, mismatch_types_diag) = type_check(&mismatch_types);
        assert!(
            mismatch_types_diag.has_errors(),
            "or-pattern `Ok(x) | Err(x)` with number vs string MUST fail"
        );

        // Deferred Maranget exhaustiveness on unannotated function parameter:
        // `fn check(x) { match x { Some(true) => 1, None => 0 } }` MUST detect missing `Some(false)`!
        let deferred_prog = Expr::Block {
            statements: vec![Statement::FunctionDef {
                name: "check".to_string(),
                type_params: vec![],
                params: vec![Parameter {
                    name: "x".to_string(),
                    type_annotation: None,
                    span: sp(9, 10),
                }],
                return_type: None,
                effects: None,
                is_kernel: false,
                is_pub: false,
                body: Expr::Match {
                    expr: Box::new(Expr::Identifier {
                        name: "x".to_string(),
                        span: sp(20, 21),
                    }),
                    arms: vec![
                        MatchArm {
                            pattern: Pattern::Constructor {
                                name: "Some".to_string(),
                                args: vec![Pattern::Boolean {
                                    value: true,
                                    span: sp(30, 34),
                                }],
                                span: sp(25, 35),
                            },
                            guard: None,
                            body: Expr::Number {
                                value: 1,
                                span: sp(39, 40),
                            },
                            span: sp(25, 40),
                        },
                        MatchArm {
                            pattern: Pattern::Constructor {
                                name: "None".to_string(),
                                args: vec![],
                                span: sp(42, 46),
                            },
                            guard: None,
                            body: Expr::Number {
                                value: 0,
                                span: sp(50, 51),
                            },
                            span: sp(42, 51),
                        },
                    ],
                    span: sp(14, 53),
                },
                span: sp(0, 55),
            }],
            final_expr: None,
            span: sp(0, 56),
        };
        let (_, deferred_diag) = type_check(&deferred_prog);
        assert!(
            deferred_diag.has_errors(),
            "unannotated fn param matched on Some(true) & None MUST detect missing Some(false)"
        );
        let msgs: String = deferred_diag
            .diagnostics
            .iter()
            .map(|d| d.message.as_str())
            .collect::<Vec<_>>()
            .join("; ");
        assert!(
            msgs.contains("Some(false)"),
            "missing witness should be `Some(false)`, got: {}",
            msgs
        );
    }

    #[test]
    fn test_unused_function_warnings_respect_pub_and_library_modules() {
        let mk_fn = |name: &str, is_pub: bool, start: usize, end: usize| Statement::FunctionDef {
            name: name.to_string(),
            type_params: vec![],
            params: vec![],
            return_type: Some(Type::Number),
            effects: None,
            is_kernel: false,
            is_pub,
            body: Expr::Number {
                value: 1,
                span: sp(start + 1, end - 1),
            },
            span: sp(start, end),
        };

        // 1. `pub fn helper() -> number { 1 }` produces ZERO unused-function warnings (even in script / with main)
        let pub_prog = Expr::Block {
            statements: vec![mk_fn("helper", true, 0, 20), mk_fn("main", false, 22, 42)],
            final_expr: None,
            span: sp(0, 45),
        };
        let (_, pub_diag) = type_check(&pub_prog);
        assert!(
            !pub_diag
                .diagnostics
                .iter()
                .any(|d| d.message.contains("未使用的函数")),
            "pub fn must NOT emit unused-function warning: {:?}",
            pub_diag
        );

        // 2. Library module (`module vec3` without `main`) top-level functions produce ZERO unused-function warnings
        let lib_prog = Expr::Block {
            statements: vec![
                mk_fn("vec3", false, 0, 20),
                mk_fn("vec_zero", false, 22, 42),
            ],
            final_expr: None,
            span: sp(0, 45),
        };
        let mut lib_ctx = ModuleContext::default();
        lib_ctx.module_name = Some("vec3".to_string());
        let (_, lib_diag) = type_check_with_context(&lib_prog, lib_ctx);
        assert!(
            !lib_diag
                .diagnostics
                .iter()
                .any(|d| d.message.contains("未使用的函数")),
            "library module top-level fns must NOT emit unused-function warnings: {:?}",
            lib_diag
        );

        // 3. Private unused helper inside a script / entry module WITH `main` STILL emits unused-function warning
        let main_prog = Expr::Block {
            statements: vec![
                mk_fn("dead_helper", false, 0, 20),
                mk_fn("main", false, 22, 42),
            ],
            final_expr: None,
            span: sp(0, 45),
        };
        let mut entry_ctx = ModuleContext::default();
        entry_ctx.module_name = Some("main".to_string());
        let (_, main_diag) = type_check_with_context(&main_prog, entry_ctx);
        assert!(
            main_diag
                .diagnostics
                .iter()
                .any(|d| d.message.contains("未使用的函数: `dead_helper`")),
            "private unused helper in entry module with main MUST still emit warning: {:?}",
            main_diag
        );

        // Standalone script without `module ...` also still warns on private unused helper
        let (_, script_diag) = type_check(&main_prog);
        assert!(
            script_diag
                .diagnostics
                .iter()
                .any(|d| d.message.contains("未使用的函数: `dead_helper`")),
            "private unused helper in standalone script MUST still emit warning: {:?}",
            script_diag
        );
    }

    #[test]
    fn test_hardware_sqrt_builtin_typing_f64_f32_and_errors() {
        // 1. sqrt(f64) -> f64
        let call_f64 = Expr::FunctionCall {
            function: Box::new(Expr::Identifier {
                name: "sqrt".to_string(),
                span: sp(0, 4),
            }),
            args: vec![Expr::Float {
                value: 4.0,
                span: sp(5, 8),
            }],
            span: sp(0, 9),
        };
        let (ty_f64, diag_f64) = type_check(&call_f64);
        assert!(
            !diag_f64.has_errors(),
            "sqrt(4.0) should type-check cleanly: {:?}",
            diag_f64
        );
        assert_eq!(ty_f64, Type::Float(crate::types::FloatKind::F64));

        // 2. sqrt(x: f32) -> f32
        let call_f32 = Expr::Block {
            statements: vec![Statement::FunctionDef {
                name: "my_sqrt32".to_string(),
                type_params: vec![],
                params: vec![Parameter {
                    name: "x".to_string(),
                    type_annotation: Some(Type::Float(crate::types::FloatKind::F32)),
                    span: sp(12, 13),
                }],
                return_type: Some(Type::Float(crate::types::FloatKind::F32)),
                effects: None,
                is_kernel: false,
                is_pub: true,
                body: Expr::FunctionCall {
                    function: Box::new(Expr::Identifier {
                        name: "sqrt".to_string(),
                        span: sp(20, 24),
                    }),
                    args: vec![Expr::Identifier {
                        name: "x".to_string(),
                        span: sp(25, 26),
                    }],
                    span: sp(20, 27),
                },
                span: sp(0, 30),
            }],
            final_expr: None,
            span: sp(0, 32),
        };
        let (_, diag_f32) = type_check(&call_f32);
        assert!(
            !diag_f32.has_errors(),
            "sqrt(x: f32) -> f32 should type-check cleanly: {:?}",
            diag_f32
        );

        // 3. sqrt("oops") and sqrt(42) (non-float) MUST fail
        let bad_str = Expr::FunctionCall {
            function: Box::new(Expr::Identifier {
                name: "sqrt".to_string(),
                span: sp(0, 4),
            }),
            args: vec![Expr::StringLiteral {
                value: "oops".to_string(),
                span: sp(5, 11),
            }],
            span: sp(0, 12),
        };
        let (_, bad_str_diag) = type_check(&bad_str);
        assert!(bad_str_diag.has_errors(), "sqrt(\"oops\") must fail");

        let bad_num = Expr::FunctionCall {
            function: Box::new(Expr::Identifier {
                name: "sqrt".to_string(),
                span: sp(0, 4),
            }),
            args: vec![Expr::Number {
                value: 4,
                span: sp(5, 6),
            }],
            span: sp(0, 7),
        };
        let (_, bad_num_diag) = type_check(&bad_num);
        assert!(bad_num_diag.has_errors(), "sqrt(4) (int) must fail");

        // 4. sqrt() arity mismatch MUST fail
        let bad_arity = Expr::FunctionCall {
            function: Box::new(Expr::Identifier {
                name: "sqrt".to_string(),
                span: sp(0, 4),
            }),
            args: vec![],
            span: sp(0, 6),
        };
        let (_, bad_arity_diag) = type_check(&bad_arity);
        assert!(bad_arity_diag.has_errors(), "sqrt() arity mismatch must fail");
    }

    #[test]
    fn test_lsp_type_info_records_handle_and_lambda_bindings_and_params() {
        use crate::ast::{EffectHandlerArm, EffectOperationDef, EffectReturnClause};

        let progress_def = Statement::EffectDef {
            name: "Progress".to_string(),
            operations: vec![EffectOperationDef {
                name: "scanline_done".to_string(),
                params: vec![
                    Parameter::typed("done".to_string(), Type::Number),
                    Parameter::typed("total".to_string(), Type::Number),
                ],
                return_type: Type::Unit,
                span: sp(10, 40),
            }],
            is_pub: false,
            span: sp(0, 42),
        };

        // Lambda: |px: number, py| { let u = (px as f64) + 0.5; let _sum = py + 1; u }
        let px_span = sp(55, 57);
        let py_span = sp(66, 68);
        let u_let_span = sp(72, 95);
        let lambda_expr = Expr::Lambda {
            params: vec![
                Parameter {
                    name: "px".to_string(),
                    type_annotation: Some(Type::Number),
                    span: px_span,
                },
                Parameter {
                    name: "py".to_string(),
                    type_annotation: None,
                    span: py_span,
                },
            ],
            return_type: None,
            inferred_type: None,
            body: Box::new(Expr::Block {
                statements: vec![
                    Statement::Let {
                        name: "u".to_string(),
                        pattern: None,
                        type_annotation: None,
                        value: Expr::BinaryOp {
                            left: Box::new(Expr::TypeCast {
                                expr: Box::new(Expr::Identifier {
                                    name: "px".to_string(),
                                    span: sp(81, 83),
                                }),
                                target_type: Type::Float(crate::types::FloatKind::F64),
                                span: sp(80, 90),
                            }),
                            op: BinaryOperator::Add,
                            right: Box::new(Expr::Float {
                                value: 0.5,
                                span: sp(93, 96),
                            }),
                            span: sp(80, 96),
                        },
                        span: u_let_span,
                    },
                    Statement::Let {
                        name: "_sum".to_string(),
                        pattern: None,
                        type_annotation: None,
                        value: Expr::BinaryOp {
                            left: Box::new(Expr::Identifier {
                                name: "py".to_string(),
                                span: sp(105, 107),
                            }),
                            op: BinaryOperator::Add,
                            right: Box::new(Expr::Number {
                                value: 1,
                                span: sp(110, 111),
                            }),
                            span: sp(105, 111),
                        },
                        span: sp(98, 112),
                    },
                ],
                final_expr: Some(Box::new(Expr::Identifier {
                    name: "u".to_string(),
                    span: sp(114, 115),
                })),
                span: sp(70, 117),
            }),
            span: sp(50, 118),
        };

        let arm_span = sp(130, 180);
        let ds_let_span = sp(145, 165);
        let rc_span = sp(185, 210);
        let rc_let_span = sp(192, 205);

        let handle_expr = Expr::EffectHandleStructured {
            body: Box::new(Expr::Block {
                statements: vec![Statement::Expression {
                    expr: Expr::EffectPerformNamed {
                        effect_name: "Progress".to_string(),
                        op_name: "scanline_done".to_string(),
                        args: vec![
                            Expr::Number {
                                value: 1,
                                span: sp(120, 121),
                            },
                            Expr::Number {
                                value: 10,
                                span: sp(123, 125),
                            },
                        ],
                        span: sp(119, 126),
                    },
                    span: sp(119, 127),
                }],
                final_expr: Some(Box::new(Expr::FunctionCall {
                    function: Box::new(lambda_expr),
                    args: vec![
                        Expr::Number {
                            value: 3,
                            span: sp(127, 128),
                        },
                        Expr::Number {
                            value: 4,
                            span: sp(128, 129),
                        },
                    ],
                    span: sp(50, 129),
                })),
                span: sp(48, 129),
            }),
            arms: vec![EffectHandlerArm {
                effect_name: "Progress".to_string(),
                op_name: "scanline_done".to_string(),
                params: vec!["done".to_string(), "total".to_string()],
                body: Expr::Block {
                    statements: vec![Statement::Let {
                        name: "ds".to_string(),
                        pattern: None,
                        type_annotation: None,
                        value: Expr::ToString {
                            expr: Box::new(Expr::Identifier {
                                name: "done".to_string(),
                                span: sp(158, 162),
                            }),
                            span: sp(150, 164),
                        },
                        span: ds_let_span,
                    }],
                    final_expr: Some(Box::new(Expr::EffectResume {
                        value: Box::new(Expr::Unit { span: sp(172, 174) }),
                        span: sp(166, 175),
                    })),
                    span: sp(142, 178),
                },
                span: arm_span,
            }],
            return_clause: Some(Box::new(EffectReturnClause {
                param: "res".to_string(),
                body: Expr::Block {
                    statements: vec![Statement::Let {
                        name: "doubled".to_string(),
                        pattern: None,
                        type_annotation: None,
                        value: Expr::BinaryOp {
                            left: Box::new(Expr::Identifier {
                                name: "res".to_string(),
                                span: sp(198, 201),
                            }),
                            op: BinaryOperator::Add,
                            right: Box::new(Expr::Float {
                                value: 1.0,
                                span: sp(202, 205),
                            }),
                            span: sp(198, 205),
                        },
                        span: rc_let_span,
                    }],
                    final_expr: Some(Box::new(Expr::Identifier {
                        name: "doubled".to_string(),
                        span: sp(206, 209),
                    })),
                    span: sp(190, 210),
                },
                span: rc_span,
            })),
            span: sp(45, 212),
        };

        let prog = Expr::Block {
            statements: vec![progress_def],
            final_expr: Some(Box::new(handle_expr)),
            span: sp(0, 215),
        };

        let info = type_check_for_lsp(&prog);
        assert!(
            !info.diagnostics.has_errors(),
            "handle + lambda program should type-check cleanly: {:?}",
            info.diagnostics
        );

        // 1. All `let` bindings inside lambda, handle arm, and return_clause are recorded & resolved
        assert_eq!(
            info.let_binding_types.get(&(u_let_span.start, u_let_span.end)),
            Some(&Type::Float(crate::types::FloatKind::F64))
        );
        assert_eq!(
            info.let_binding_types.get(&(ds_let_span.start, ds_let_span.end)),
            Some(&Type::String)
        );
        assert_eq!(
            info.let_binding_types.get(&(rc_let_span.start, rc_let_span.end)),
            Some(&Type::Float(crate::types::FloatKind::F64))
        );

        // 2. Handler arm params & return_clause param are exposed with exact resolved types
        assert_eq!(
            info.handler_arm_param_types.get(&(arm_span.start, arm_span.end)),
            Some(&vec![
                ("done".to_string(), Type::Number),
                ("total".to_string(), Type::Number),
            ])
        );
        assert_eq!(
            info.handler_return_param_types.get(&(rc_span.start, rc_span.end)),
            Some(&("res".to_string(), Type::Float(crate::types::FloatKind::F64)))
        );

        // 3. Lambda params (both explicit `px` and inferred `py`) are exposed with exact resolved types
        assert_eq!(
            info.lambda_param_types.get(&(px_span.start, px_span.end)),
            Some(&Type::Number)
        );
        assert_eq!(
            info.lambda_param_types.get(&(py_span.start, py_span.end)),
            Some(&Type::Number)
        );
    }
}
