/// 上下文管理模块
///
/// 本模块包含LoweringContext的所有实现方法：
/// - 上下文创建和初始化
/// - 函数管理（开始、完成、获取当前函数）
/// - 基本块管理（创建、切换）
/// - 作用域管理（进入、退出、恢复）
/// - 变量绑定管理（绑定、查找、更新）
/// - 语句和终结器添加
use super::types::{LoweringContext, ScopeFrame, VariableBinding};
use crate::{BasicBlockId, MirFunction, Statement, Terminator, Value};
use karte_common::memory::OwnershipKind;
use karte_diagnostics::Span;

impl<'a> LoweringContext<'a> {
    /// 创建新的LoweringContext
    pub fn new(program: &'a mut crate::MirProgram) -> Self {
        let mut ctx = Self {
            program,
            current_function_name: None,
            current_block: None,
            scopes: Vec::new(),
            errors: Vec::new(),
            lambda_counter: 0,
            external_functions: Default::default(),
            module_context: None,
            temp_value_map: std::collections::HashMap::new(),
            function_return_types: std::collections::HashMap::new(),
            temp_types: std::collections::HashMap::new(),
            expr_types: std::collections::HashMap::new(),
            expr_id_index: None,
            expr_types_by_id: std::collections::HashMap::new(),
            handler_analyses: std::collections::HashMap::new(),
            fiber_counter: 0,
            structured_handler_stack: Vec::new(),
            analysis_mode: false,
            loop_stack: Vec::new(),
            return_target: None,
            variant_to_enums: std::collections::HashMap::new(),
        };
        ctx.enter_scope();
        ctx
    }

    /// 解析模块标识符的规范化名称
    ///
    /// 将模块路径转换为规范化的模块标识符，考虑别名和依赖关系
    pub(crate) fn canonical_module_symbol(&self, module_path: &[String], symbol: &str) -> String {
        let module_identifier = self
            .resolve_module_identifier(module_path)
            .unwrap_or_else(|| module_path.join("."));
        format!("{}::{}", module_identifier, symbol)
    }

    /// 解析模块路径为模块标识符
    ///
    /// 处理直接路径和别名引用
    pub(crate) fn resolve_module_identifier(&self, module_path: &[String]) -> Option<String> {
        if module_path.is_empty() {
            return None;
        }

        let direct = module_path.join(".");
        if let Some(ctx) = &self.module_context {
            if ctx.dependency_interfaces.contains_key(&direct) {
                return Some(direct);
            }

            let alias = module_path.first()?.as_str();
            if let Some(binding) = ctx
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
        }

        Some(direct)
    }

    /// 检查是否为已知函数
    pub(crate) fn is_known_function(&self, name: &str) -> bool {
        self.program.functions.contains_key(name) || self.external_functions.contains(name)
    }

    /// 计算值所需的堆分配大小
    /// 对于 struct，大小等于字段数 * 8；对于其他值，大小为 8
    pub(crate) fn heap_alloc_size_for_value(&self, value: &Value) -> usize {
        match value {
            Value::Struct { fields, .. } => {
                // 每个 struct 字段占 8 字节
                let size = fields.len() * 8;
                size.max(8) // 最小分配 8 字节
            }
            Value::Reference { .. } => 8, // 引用本身是 8 字节指针
            _ => 8, // number, string, function, closure 等都是 8 字节
        }
    }

    /// 计算类型所需的堆分配大小
    pub(crate) fn heap_alloc_size_for_type(&self, ty: Option<&karte_hir::types::Type>) -> usize {
        match ty {
            Some(karte_hir::types::Type::Struct { fields, .. }) => {
                let size = fields.len() * 8;
                size.max(8)
            }
            _ => 8,
        }
    }

    /// 开始新函数
    ///
    /// 创建新的MirFunction并初始化其作用域
    pub fn start_function(
        &mut self,
        name: String,
        params: Vec<String>,
        param_types: Vec<Option<karte_hir::types::Type>>,
    ) {
        let mut function = MirFunction::new(name.clone(), params.clone());
        // 🔧 修复：将参数类型信息保存到 MirFunction.param_types
        // 这使得 LIR lowering 时能识别 struct 类型参数并正确处理深拷贝
        function.param_types = param_types.iter().map(|t| t.clone().unwrap_or(karte_hir::types::Type::Unknown)).collect();
        let entry_block = function.entry_block;

        self.scopes.clear();
        self.temp_value_map.clear(); // 清空临时变量映射，避免不同函数间的TempId冲突
        self.enter_scope();

        // 将参数添加到变量作用域
        for (i, param) in params.iter().enumerate() {
            let ty = param_types.get(i).cloned().flatten();
            // 从参数类型中提取 struct 类型名称，用于后续闭包捕获
            let struct_name = match &ty {
                Some(karte_hir::types::Type::Struct { name, .. }) => Some(name.clone()),
                _ => None,
            };
            self.bind_variable_with_struct_name(
                param.clone(),
                Value::Variable {
                    name: param.clone(),
                    ty,
                },
                None,
                struct_name,
            );
        }

        self.program.add_function(function);
        self.current_function_name = Some(name);
        self.current_block = Some(entry_block);
    }

    /// 完成当前函数
    pub fn finish_function(&mut self) {
        self.current_function_name = None;
        self.current_block = None;
    }

    /// 获取当前函数的可变引用
    pub(crate) fn current_function_mut(&mut self) -> &mut MirFunction {
        let name = self
            .current_function_name
            .as_ref()
            .expect("No current function");
        self.program
            .functions
            .get_mut(name)
            .expect("Current function not found in program")
    }

    /// 获取当前基本块ID
    pub(crate) fn current_block(&self) -> BasicBlockId {
        self.current_block.expect("No current block")
    }

    /// 设置当前基本块
    pub(crate) fn set_current_block(&mut self, block: BasicBlockId) {
        self.current_block = Some(block);
    }

    /// 创建新的基本块
    pub(crate) fn new_block(&mut self) -> BasicBlockId {
        self.current_function_mut().new_block()
    }

    pub(crate) fn remove_block(&mut self, id: BasicBlockId) {
        self.current_function_mut().remove_block(id);
    }

    /// 创建新的临时变量
    pub(crate) fn new_temp(&mut self) -> Value {
        let id = self.current_function_mut().new_temp();
        Value::Temp { id, ty: None }
    }

    /// 进入新的作用域
    pub(crate) fn enter_scope(&mut self) {
        self.scopes.push(ScopeFrame::new());
    }

    /// 退出当前作用域
    ///
    /// 释放作用域内所有引用计数的变量
    pub(crate) fn exit_scope(&mut self, span: Span, propagate: bool) {
        if let Some(frame) = self.scopes.pop() {
            // 🔧 修复 Phi 节点：将内层 scope 中与外层同名的变量绑定传播到外层 scope
            // 但只在循环体中传播（propagate=true），普通块中不应泄露遮蔽变量
            if propagate {
                if let Some(outer) = self.scopes.last_mut() {
                    for (name, binding) in &frame.bindings {
                        if outer.bindings.contains_key(name) {
                            outer.bindings.insert(name.clone(), binding.clone());
                        }
                    }
                }
            }
            for name in frame.order.iter().rev() {
                if let Some(binding) = frame.bindings.get(name) {
                    self.release_binding(binding, span);
                }
            }
        }
    }

    /// 获取当前作用域的可变引用
    pub(crate) fn current_scope_mut(&mut self) -> &mut ScopeFrame {
        self.scopes
            .last_mut()
            .expect("at least one scope must exist")
    }

    /// 获取当前作用域的不可变引用
    pub(crate) fn current_scope(&self) -> &ScopeFrame {
        self.scopes
            .last()
            .expect("at least one scope must exist")
    }

    /// 绑定变量
    ///
    /// 在当前作用域中添加新的变量绑定
    pub(crate) fn bind_variable(
        &mut self,
        name: String,
        value: Value,
        ownership: Option<OwnershipKind>,
    ) {
        let struct_name = match &value {
            Value::Struct { name, .. } => Some(name.clone()),
            _ => None,
        };
        self.bind_variable_with_struct_name(name, value, ownership, struct_name);
    }

    /// 绑定变量（带结构体名称）
    ///
    /// 当变量的结构体类型信息已知时（如从 HIR StructLiteral 表达式中获取），
    /// 可以通过此方法将类型名称传入，用于后续闭包捕获分析
    pub(crate) fn bind_variable_with_struct_name(
        &mut self,
        name: String,
        value: Value,
        ownership: Option<OwnershipKind>,
        struct_name: Option<String>,
    ) {
        let frame = self.current_scope_mut();
        // 如果变量名在同一 scope 中已存在，先移除 order 中的旧条目
        if frame.bindings.contains_key(&name) {
            frame.order.retain(|n| n != &name);
        }
        frame.order.push(name.clone());
        frame.bindings.insert(
            name,
            VariableBinding {
                value,
                ownership,
                moved: false,
                struct_name,
            },
        );
    }

    /// 更新变量
    ///
    /// 在作用域链中查找变量并更新其值，返回旧的绑定
    pub(crate) fn update_variable(
        &mut self,
        name: &str,
        value: Value,
        ownership: Option<OwnershipKind>,
    ) -> Option<VariableBinding> {
        let new_struct_name = match &value {
            Value::Struct { name, .. } => Some(name.clone()),
            _ => None,
        };
        for frame in self.scopes.iter_mut().rev() {
            if let Some(binding) = frame.bindings.get_mut(name) {
                let old = binding.clone();
                binding.value = value;
                binding.ownership = ownership;
                binding.moved = false;
                // 如果新值是 Struct 类型，更新 struct_name
                if new_struct_name.is_some() {
                    binding.struct_name = new_struct_name;
                }
                return Some(old);
            }
        }
        None
    }

    /// 查找变量
    ///
    /// 在作用域链中查找变量绑定
    pub(crate) fn lookup_variable(&self, name: &str) -> Option<&VariableBinding> {
        for frame in self.scopes.iter().rev() {
            if let Some(binding) = frame.bindings.get(name) {
                return Some(binding);
            }
        }
        None
    }

    /// 释放变量绑定
    ///
    /// 对于引用计数的变量，生成Release语句
    pub(crate) fn release_binding(&mut self, binding: &VariableBinding, span: Span) {
        if binding.moved {
            return;
        }
        if matches!(binding.ownership, Some(OwnershipKind::RefCounted)) {
            self.add_statement(Statement::Release {
                value: binding.value.clone(),
                span,
            });
        }
    }

    /// 克隆作用域栈
    ///
    /// 用于保存上下文状态（如在处理嵌套函数时）
    pub(crate) fn clone_scopes(&self) -> Vec<ScopeFrame> {
        self.scopes.clone()
    }

    /// 恢复作用域栈
    ///
    /// 用于恢复之前保存的上下文状态
    pub(crate) fn restore_scopes(&mut self, scopes: Vec<ScopeFrame>) {
        self.scopes = scopes;
    }

    /// 添加语句到当前基本块
    pub(crate) fn add_statement(&mut self, stmt: Statement) {
        // 追踪函数值和闭包值的赋值
        if let Statement::Assign { target, source, .. } = &stmt {
            if let Value::Temp { id, .. } = target {
                let should_track = match source {
                    Value::Function { .. } => true,
                    Value::Closure { .. } => true,
                    Value::Struct { name, .. } => name == "Closure",
                    _ => false,
                };
                if should_track {
                    self.temp_value_map.insert(*id, source.clone());
                }
            }
        }

        let block_id = self.current_block();
        if let Some(block) = self.current_function_mut().get_block_mut(block_id) {
            block.add_statement(stmt);
        }
    }

    /// 解析值的实际类型
    ///
    /// 如果值是临时变量且映射到函数/闭包，返回实际的函数/闭包值
    pub(crate) fn resolve_value(&self, value: &Value) -> Value {
        if let Value::Temp { id, .. } = value {
            if let Some(actual_value) = self.temp_value_map.get(id) {
                return actual_value.clone();
            }
        }
        value.clone()
    }

    /// 设置当前基本块的终结语句
    pub(crate) fn set_terminator(&mut self, terminator: Terminator) {
        let block_id = self.current_block();
        if let Some(block) = self.current_function_mut().get_block_mut(block_id) {
            block.set_terminator(terminator);
        }
    }

    /// 解析类型注解字符串为HIR Type
    ///
    /// 支持的类型注解：
    /// - "number" -> Type::Number
    /// - "()" -> Type::Unit
    /// - "fn(...) -> ..." -> Type::Function
    /// - "&T" -> Type::Reference
    pub(crate) fn parse_type_annotation(&self, type_str: &str) -> Option<karte_hir::Type> {
        let trimmed = type_str.trim();

        // 基本类型
        match trimmed {
            "number" => return Some(karte_hir::Type::Number),
            "()" | "unit" => return Some(karte_hir::Type::Unit),
            _ => {}
        }

        // 引用类型：&T
        if let Some(inner_str) = trimmed.strip_prefix('&') {
            if let Some(inner_type) = self.parse_type_annotation(inner_str) {
                return Some(karte_hir::Type::reference(inner_type));
            }
        }

        // 函数类型：fn(...) -> ...
        // 简化实现：只支持基本的函数类型语法
        if trimmed.starts_with("fn") {
            // 对于复杂的函数类型，暂时返回None
            // 完整实现需要一个完整的类型解析器
            return None;
        }

        // 检查是否是自定义类型（如struct或enum）
        // 这里可以查询已知的自定义类型
        None
    }

    /// 注册函数的返回类型
    ///
    /// 从函数定义的返回类型注解中提取类型信息并存储
    pub(crate) fn register_function_return_type(
        &mut self,
        func_name: String,
        return_type: karte_hir::Type,
    ) {
        self.function_return_types.insert(func_name, return_type);
    }

    /// 查询函数的返回类型
    ///
    /// 如果函数返回类型已知，返回其类型；否则返回None
    pub(crate) fn get_function_return_type(&self, func_name: &str) -> Option<&karte_hir::Type> {
        self.function_return_types.get(func_name)
    }

    /// 检查类型是否为函数或闭包类型
    ///
    /// 用于判断函数调用的返回值是否需要特殊处理
    pub(crate) fn is_callable_type(ty: &karte_hir::Type) -> bool {
        matches!(
            ty,
            karte_hir::Type::Function { .. } | karte_hir::Type::Closure { .. }
        )
    }

    /// 获取表达式的推断类型
    ///
    /// 优先通过稳定的 `ExprId` 查询 `expr_types_by_id`，找不到时回退到旧 `*const Expr` 指针表。
    pub(crate) fn get_expr_type(&self, expr: &karte_hir::Expr) -> karte_hir::Type {
        if let Some(ref index) = self.expr_id_index {
            if let Some(id) = index.id_of(expr) {
                if let Some(ty) = self.expr_types_by_id.get(&id) {
                    return ty.clone();
                }
            }
        }
        let expr_ptr = expr as *const karte_hir::Expr;
        let key = expr_ptr as usize;
        self.expr_types
            .get(&key)
            .cloned()
            .unwrap_or(karte_hir::Type::Unknown)
    }

    /// 查询结构化 `handle` 表达式的静态分析结果（如 `is_tail_resumptive`）
    pub(crate) fn get_handler_analysis(
        &self,
        expr: &karte_hir::Expr,
    ) -> Option<&karte_hir::HandlerAnalysis> {
        let index = self.expr_id_index.as_ref()?;
        let id = index.id_of(expr)?;
        self.handler_analyses.get(&id)
    }

    /// 检查给定表达式或其 MIR 值是否为浮点类型（返回 `Some(FloatKind)`）
    pub(crate) fn float_kind_of(
        &self,
        expr: &karte_hir::Expr,
        val: &Value,
    ) -> Option<karte_hir::types::FloatKind> {
        if let karte_hir::Type::Float(kind) = self.get_expr_type(expr) {
            return Some(kind);
        }
        match val {
            Value::Temp { id, ty } => {
                if let Some(karte_hir::Type::Float(kind)) = ty {
                    return Some(*kind);
                }
                if let Some(karte_hir::Type::Float(kind)) = self.temp_types.get(id) {
                    return Some(*kind);
                }
            }
            Value::Number {
                ty: Some(karte_hir::Type::Float(kind)),
                ..
            }
            | Value::Variable {
                ty: Some(karte_hir::Type::Float(kind)),
                ..
            } => return Some(*kind),
            _ => {}
        }
        if matches!(expr, karte_hir::Expr::Float { .. }) {
            return Some(karte_hir::types::FloatKind::F64);
        }
        None
    }

    /// 为临时变量记录推断类型（供浮点传播与单态化使用）
    pub(crate) fn record_temp_type(&mut self, val: &Value, ty: karte_hir::Type) {
        if let Value::Temp { id, .. } = val {
            self.temp_types.insert(*id, ty);
        }
    }

    /// 获取Lambda表达式的推断类型
    ///
    /// 专门用于Lambda表达式，返回函数或闭包类型
    pub(crate) fn get_lambda_type(&self, expr: &karte_hir::Expr) -> Option<karte_hir::Type> {
        let expr_ptr = expr as *const karte_hir::Expr;
        let key = expr_ptr as usize;
        self.expr_types.get(&key).cloned()
    }
}
