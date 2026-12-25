//! 通用 MIR 小函数内联器（Wave 10）
//!
//! 在 MIR 阶段对小型非递归叶/纯函数执行卫生内联（如 `vec3`/`vec_add`/`vec_sub`/`vec_dot`/
//! `vec_length_sq`/`ray_at`/`abs_f64`/`min_f64`/`max_f64`/`clamp_f64` 等）：
//! - 消除热循环内海量函数调用与 caller-save 溢出开销；
//! - 暴露内联后不再逃逸的局部结构体（如 `hit_sphere` 内的 `oc = vec_sub(...)`），
//!   让 LIR 自动将其降级为栈分配而非堆分配；
//! - 对修改后的调用者函数执行逆后序（RPO）基本块重编号，保持 `BTreeMap<BasicBlockId, BasicBlock>`
//!   拓扑序与所有 `Phi` 前驱引用 100% 合法，通过 `verify_mir_program` 验证。

use crate::{
    BasicBlock, BasicBlockId, MirFunction, MirProgram, Statement, TempId, Terminator, Value,
};
use std::collections::{BTreeMap, HashMap, HashSet};

/// 单次内联允许的被调函数最大 MIR 语句数（覆盖 `hit_sphere` 等热几何辅助函数）
const MAX_CALLEE_STATEMENTS: usize = 160;
/// 单次内联允许的被调函数最大基本块数
const MAX_CALLEE_BLOCKS: usize = 24;
/// 内联后调用者函数的语句数上限（防止代码膨胀与寄存器压力失控）
const MAX_CALLER_STATEMENTS: usize = 1600;
/// 多轮自底向上内联的最大迭代轮数（例如 `vec_dot` -> `hit_sphere` -> `hit_world`）
const MAX_INLINE_ROUNDS: usize = 4;

/// 对整个 `MirProgram` 执行多轮小函数内联优化，返回实际内联的调用点总数
pub fn inline_mir_program(program: &mut MirProgram) -> usize {
    let mut total_inlined = 0usize;
    let mut inline_seq = 0usize;

    // 构建别名 -> 规范函数名映射（兼容跨模块调用）
    let mut symbol_aliases: HashMap<String, String> = HashMap::new();
    for (alias, canonical) in &program.function_symbols {
        symbol_aliases.insert(alias.clone(), canonical.clone());
    }
    for (alias, canonical) in &program.external_function_symbols {
        symbol_aliases.insert(alias.clone(), canonical.clone());
    }

    for _round in 0..MAX_INLINE_ROUNDS {
        // 1. 收集本轮可安全内联的候选被调函数快照
        let eligible_names: HashSet<String> = program
            .functions
            .iter()
            .filter(|(name, func)| is_inlinable_callee(name, func, &symbol_aliases))
            .map(|(name, _)| name.clone())
            .collect();

        if eligible_names.is_empty() {
            break;
        }

        let callee_snapshots: HashMap<String, MirFunction> = eligible_names
            .iter()
            .filter_map(|name| program.functions.get(name).map(|f| (name.clone(), f.clone())))
            .collect();

        // 统计全程序各候选函数的被调用次数（单调用点函数优先内联，零代码膨胀）
        let callsite_counts = count_program_callsites(program, &callee_snapshots, &symbol_aliases);

        let caller_names: Vec<String> = program.functions.keys().cloned().collect();
        let mut round_inlined = 0usize;

        for caller_name in caller_names {
            let mut caller = match program.functions.get(&caller_name) {
                Some(f) => f.clone(),
                None => continue,
            };

            let mut caller_stmt_count = count_function_statements(&caller);
            if caller_stmt_count >= MAX_CALLER_STATEMENTS {
                continue;
            }

            let mut changed = false;
            // 在当前 caller 内反复扫描并内联可命中调用点（优先内联循环体内与单调用点被调函数）
            loop {
                if caller_stmt_count >= MAX_CALLER_STATEMENTS {
                    break;
                }
                let next_site = find_next_inline_site(
                    &caller_name,
                    &caller,
                    &callee_snapshots,
                    &symbol_aliases,
                    &callsite_counts,
                    caller_stmt_count,
                );
                let Some((bb_id, stmt_idx, callee_key)) = next_site else {
                    break;
                };
                let callee = &callee_snapshots[&callee_key];
                let callee_stmts = count_function_statements(callee);
                inline_seq += 1;
                if inline_call_site(&mut caller, bb_id, stmt_idx, callee, inline_seq) {
                    caller_stmt_count += callee_stmts;
                    round_inlined += 1;
                    total_inlined += 1;
                    changed = true;
                } else {
                    break;
                }
            }

            if changed {
                renumber_blocks_rpo(&mut caller);
                program.functions.insert(caller_name, caller);
            }
        }

        if round_inlined == 0 {
            break;
        }
    }

    total_inlined
}

fn count_function_statements(func: &MirFunction) -> usize {
    func.basic_blocks.values().map(|b| b.statements.len()).sum()
}

fn resolve_callee_name<'a>(
    raw_name: &'a str,
    functions: &'a HashMap<String, MirFunction>,
    aliases: &'a HashMap<String, String>,
) -> Option<&'a str> {
    if functions.contains_key(raw_name) {
        return Some(raw_name);
    }
    if let Some(canon) = aliases.get(raw_name) {
        if functions.contains_key(canon.as_str()) {
            return Some(canon.as_str());
        }
    }
    None
}

fn is_inlinable_callee(
    name: &str,
    func: &MirFunction,
    aliases: &HashMap<String, String>,
) -> bool {
    if name == "main"
        || name == "__script_entry__"
        || name.starts_with("__")
        || name.starts_with("lambda$")
    {
        return false;
    }
    if !func.basic_blocks.contains_key(&func.entry_block) {
        return false;
    }
    if func.basic_blocks.is_empty() || func.basic_blocks.len() > MAX_CALLEE_BLOCKS {
        return false;
    }
    let stmt_count = count_function_statements(func);
    if stmt_count == 0 || stmt_count > MAX_CALLEE_STATEMENTS {
        return false;
    }

    let param_set: HashSet<&str> = func.params.iter().map(|s| s.as_str()).collect();
    let canonical_self = aliases.get(name).map(|s| s.as_str()).unwrap_or(name);

    for block in func.basic_blocks.values() {
        for stmt in &block.statements {
            match stmt {
                // 不内联含效应栈帧操作、Fiber 操作、原始内存写或嵌套闭包创建的函数
                Statement::EffectHandlerPush { .. }
                | Statement::EffectHandlerPop { .. }
                | Statement::EffectPerform { .. }
                | Statement::EffectResume { .. }
                | Statement::UnsafeStore { .. } => return false,

                Statement::Call { function, args, .. } => {
                    if let Value::Function { name: target, .. } = function {
                        if target == name
                            || target == canonical_self
                            || aliases.get(target).map(|s| s.as_str()) == Some(canonical_self)
                        {
                            // 直接自递归不可内联
                            return false;
                        }
                        if target.starts_with("__rt_fiber_")
                            || target.starts_with("__extern_karte_rt_evidence_")
                            || target == "__runtime_mem_store64"
                        {
                            return false;
                        }
                    }
                    if value_disqualifies_inline(function, &param_set)
                        || args.iter().any(|a| value_disqualifies_inline(a, &param_set))
                    {
                        return false;
                    }
                }

                // 若被调函数修改了参数本身或参数结构体字段，跳过内联以保持严格按值语义
                Statement::FieldAssign { object, value, .. } => {
                    if let Value::Variable { name: v, .. } = object {
                        if param_set.contains(v.as_str()) {
                            return false;
                        }
                    }
                    if value_disqualifies_inline(object, &param_set)
                        || value_disqualifies_inline(value, &param_set)
                    {
                        return false;
                    }
                }
                Statement::Assign { target, source, .. } => {
                    if let Value::Variable { name: v, .. } = target {
                        if param_set.contains(v.as_str()) {
                            return false;
                        }
                    }
                    if value_disqualifies_inline(target, &param_set)
                        || value_disqualifies_inline(source, &param_set)
                    {
                        return false;
                    }
                }
                Statement::Store { target, value, .. } => {
                    if let Value::Variable { name: v, .. } = target {
                        if param_set.contains(v.as_str()) {
                            return false;
                        }
                    }
                    if value_disqualifies_inline(target, &param_set)
                        || value_disqualifies_inline(value, &param_set)
                    {
                        return false;
                    }
                }
                Statement::BinaryOp { left, right, .. } => {
                    if value_disqualifies_inline(left, &param_set)
                        || value_disqualifies_inline(right, &param_set)
                    {
                        return false;
                    }
                }
                Statement::UnaryOp { operand, .. } => {
                    if value_disqualifies_inline(operand, &param_set) {
                        return false;
                    }
                }
                Statement::FieldAccess { object, .. } => {
                    if value_disqualifies_inline(object, &param_set) {
                        return false;
                    }
                }
                Statement::Dereference { reference, .. } => {
                    if value_disqualifies_inline(reference, &param_set) {
                        return false;
                    }
                }
                Statement::ConstructorArgExtract { constructor, .. } => {
                    if value_disqualifies_inline(constructor, &param_set) {
                        return false;
                    }
                }
                Statement::Phi { incoming, .. } => {
                    if incoming
                        .iter()
                        .any(|(_, v)| value_disqualifies_inline(v, &param_set))
                    {
                        return false;
                    }
                }
                _ => {}
            }
        }
        if let Some(term) = &block.terminator {
            match term {
                Terminator::Return { value: Some(v), .. }
                | Terminator::Branch { condition: v, .. }
                | Terminator::Match { value: v, .. } => {
                    if value_disqualifies_inline(v, &param_set) {
                        return false;
                    }
                }
                _ => {}
            }
        }
    }

    true
}

fn value_disqualifies_inline(val: &Value, param_set: &HashSet<&str>) -> bool {
    match val {
        Value::Closure { .. } => true,
        Value::Struct { name, fields, .. } => {
            name == "Closure"
                || fields
                    .values()
                    .any(|f| value_disqualifies_inline(f, param_set))
        }
        Value::Reference { value, .. } => {
            if let Value::Variable { name, .. } = value.as_ref() {
                if param_set.contains(name.as_str()) {
                    return true;
                }
            }
            value_disqualifies_inline(value, param_set)
        }
        Value::Constructor { args, .. } | Value::QualifiedConstructor { args, .. } => {
            args.iter().any(|a| value_disqualifies_inline(a, param_set))
        }
        _ => false,
    }
}

fn function_has_raw_store(func: &MirFunction) -> bool {
    for block in func.basic_blocks.values() {
        for stmt in &block.statements {
            match stmt {
                Statement::UnsafeStore { .. } => return true,
                Statement::Call {
                    function: Value::Function { name, .. },
                    ..
                } if name == "__runtime_mem_store64" => return true,
                _ => {}
            }
        }
    }
    false
}

fn value_contains_aggregate(val: &Value) -> bool {
    match val {
        Value::Struct { .. }
        | Value::Constructor { .. }
        | Value::QualifiedConstructor { .. } => true,
        Value::Reference { value, .. } => value_contains_aggregate(value),
        _ => false,
    }
}

fn function_constructs_aggregate(func: &MirFunction) -> bool {
    let mut found = false;
    for block in func.basic_blocks.values() {
        for stmt in &block.statements {
            visit_statement_values(stmt, &mut |v| {
                if value_contains_aggregate(v) {
                    found = true;
                }
            });
            if found {
                return true;
            }
        }
        if let Some(Terminator::Return { value: Some(v), .. }) = &block.terminator {
            if value_contains_aggregate(v) {
                return true;
            }
        }
    }
    false
}

fn count_program_callsites(
    program: &MirProgram,
    callees: &HashMap<String, MirFunction>,
    aliases: &HashMap<String, String>,
) -> HashMap<String, usize> {
    let mut counts: HashMap<String, usize> = HashMap::new();
    for func in program.functions.values() {
        for block in func.basic_blocks.values() {
            for stmt in &block.statements {
                if let Statement::Call {
                    function: Value::Function { name, .. },
                    ..
                } = stmt
                {
                    if let Some(callee_key) = resolve_callee_name(name, callees, aliases) {
                        *counts.entry(callee_key.to_string()).or_insert(0) += 1;
                    }
                }
            }
        }
    }
    counts
}

/// 识别函数 CFG 中处于循环体内的基本块集合（通过检测回边 `dst <= src` 或后向可达性）
fn find_loop_blocks(func: &MirFunction) -> HashSet<BasicBlockId> {
    let mut loop_blocks = HashSet::new();
    let mut preds: HashMap<BasicBlockId, Vec<BasicBlockId>> = HashMap::new();
    let mut back_edges: Vec<(BasicBlockId, BasicBlockId)> = Vec::new();

    for (&bb_id, block) in &func.basic_blocks {
        let mut succs = Vec::new();
        if let Some(term) = &block.terminator {
            match term {
                Terminator::Goto { target, .. } => succs.push(*target),
                Terminator::Branch {
                    then_block,
                    else_block,
                    ..
                } => {
                    succs.push(*then_block);
                    succs.push(*else_block);
                }
                Terminator::Match { arms, default, .. } => {
                    for arm in arms {
                        succs.push(arm.target);
                    }
                    if let Some(d) = default {
                        succs.push(*d);
                    }
                }
                Terminator::Return { .. } => {}
            }
        }
        for succ in succs {
            preds.entry(succ).or_default().push(bb_id);
            if succ.0 <= bb_id.0 {
                back_edges.push((bb_id, succ));
            }
        }
    }

    for (tail, header) in back_edges {
        loop_blocks.insert(header);
        let mut worklist = vec![tail];
        while let Some(curr) = worklist.pop() {
            if loop_blocks.insert(curr) && curr != header {
                if let Some(ps) = preds.get(&curr) {
                    for &p in ps {
                        if !loop_blocks.contains(&p) {
                            worklist.push(p);
                        }
                    }
                }
            }
        }
    }
    loop_blocks
}

fn find_next_inline_site(
    caller_name: &str,
    caller: &MirFunction,
    callees: &HashMap<String, MirFunction>,
    aliases: &HashMap<String, String>,
    callsite_counts: &HashMap<String, usize>,
    caller_stmt_count: usize,
) -> Option<(BasicBlockId, usize, String)> {
    let canonical_caller = aliases
        .get(caller_name)
        .map(|s| s.as_str())
        .unwrap_or(caller_name);
    let caller_has_raw_store = function_has_raw_store(caller);
    let loop_blocks = find_loop_blocks(caller);

    let mut best: Option<(i64, BasicBlockId, usize, String)> = None;

    for (&bb_id, block) in &caller.basic_blocks {
        let in_loop = loop_blocks.contains(&bb_id);
        for (stmt_idx, stmt) in block.statements.iter().enumerate() {
            if let Statement::Call {
                function: Value::Function { name, .. },
                args,
                ..
            } = stmt
            {
                let Some(callee_key) = resolve_callee_name(name, callees, aliases) else {
                    continue;
                };
                if callee_key == caller_name || callee_key == canonical_caller {
                    continue;
                }
                let callee = &callees[callee_key];
                if args.len() != callee.params.len() {
                    continue;
                }
                // LIR 依赖函数返回逃逸分析决定聚合体堆分配；
                // 若 caller 含 mem_store64 / UnsafeStore，禁止将构造聚合体的被调函数内联进来，
                // 防止经由原始指针逃逸的聚合体退化为悬空栈分配！
                if caller_has_raw_store && function_constructs_aggregate(callee) {
                    continue;
                }
                let callee_stmts = count_function_statements(callee);
                if caller_stmt_count + callee_stmts > MAX_CALLER_STATEMENTS {
                    continue;
                }
                // 优先级打分（越低越优先）：优先内联小叶函数、循环体内调用、以及单调用点函数
                let is_single_site = callsite_counts.get(callee_key).copied().unwrap_or(2) <= 1;
                let mut score = callee_stmts as i64;
                if in_loop {
                    score -= 100;
                }
                if is_single_site {
                    score -= 60;
                }
                let replace = match &best {
                    None => true,
                    Some((best_score, _, _, _)) => score < *best_score,
                };
                if replace {
                    best = Some((score, bb_id, stmt_idx, callee_key.to_string()));
                }
            }
        }
    }
    best.map(|(_, bb_id, stmt_idx, callee_key)| (bb_id, stmt_idx, callee_key))
}

fn inline_call_site(
    caller: &mut MirFunction,
    call_bb_id: BasicBlockId,
    call_stmt_idx: usize,
    callee: &MirFunction,
    inline_seq: usize,
) -> bool {
    let (call_target, call_args, call_span) = match caller
        .basic_blocks
        .get(&call_bb_id)
        .and_then(|b| b.statements.get(call_stmt_idx))
    {
        Some(Statement::Call {
            target, args, span, ..
        }) => (target.clone(), args.clone(), *span),
        _ => return false,
    };

    let mut next_temp = max_temp_id_in_function(caller) + 1;
    let mut next_bb = max_bb_id_in_function(caller) + 1;

    // 1. 拆分 call_bb_id 为 head（0..call_stmt_idx）和 cont_bb（call_stmt_idx+1..）
    let cont_bb_id = BasicBlockId(next_bb);
    next_bb += 1;

    let orig_block = caller.basic_blocks.get_mut(&call_bb_id).unwrap();
    let tail_stmts = orig_block.statements.split_off(call_stmt_idx + 1);
    // 移除 Call 语句本身
    orig_block.statements.pop();
    let orig_terminator = orig_block.terminator.take();

    // 更新 caller 中所有 Phi：原来来自 call_bb_id 的边现在来自 cont_bb_id
    for block in caller.basic_blocks.values_mut() {
        for stmt in &mut block.statements {
            if let Statement::Phi { incoming, .. } = stmt {
                for (pred_bb, _) in incoming.iter_mut() {
                    if *pred_bb == call_bb_id {
                        *pred_bb = cont_bb_id;
                    }
                }
            }
        }
    }

    // 2. 在 head 末尾将调用实参绑定到新临时变量，保留被调参数类型标注
    let mut param_map: HashMap<String, Value> = HashMap::new();
    for (idx, param_name) in callee.params.iter().enumerate() {
        let param_ty = callee.param_types.get(idx).cloned();
        let arg_temp = Value::Temp {
            id: TempId(next_temp),
            ty: param_ty.clone(),
        };
        next_temp += 1;
        caller
            .basic_blocks
            .get_mut(&call_bb_id)
            .unwrap()
            .statements
            .push(Statement::Assign {
                target: arg_temp.clone(),
                source: call_args[idx].clone(),
                span: call_span,
            });
        param_map.insert(param_name.clone(), arg_temp);
    }

    // 3. 为 callee 的每个基本块分配新 BasicBlockId，并计算 TempId 偏移量
    let temp_base = next_temp;
    let mut bb_map: HashMap<BasicBlockId, BasicBlockId> = HashMap::new();
    for &callee_bb in callee.basic_blocks.keys() {
        bb_map.insert(callee_bb, BasicBlockId(next_bb));
        next_bb += 1;
    }

    let callee_entry_mapped = bb_map[&callee.entry_block];
    caller
        .basic_blocks
        .get_mut(&call_bb_id)
        .unwrap()
        .terminator = Some(Terminator::Goto {
        target: callee_entry_mapped,
        span: call_span,
    });

    // 4. 克隆并重映射 callee 所有基本块，将 Return 转换为 Assign(call_target) + Goto(cont_bb)
    for (&orig_callee_bb, block) in &callee.basic_blocks {
        let new_bb_id = bb_map[&orig_callee_bb];
        let mut new_stmts: Vec<Statement> = block
            .statements
            .iter()
            .map(|s| remap_statement(s, temp_base, &bb_map, &param_map, inline_seq))
            .collect();

        let new_term = match &block.terminator {
            Some(Terminator::Return { value, span }) => {
                if let (Some(dst), Some(ret_v)) = (&call_target, value) {
                    let mapped_ret = remap_value(ret_v, temp_base, &param_map, inline_seq);
                    new_stmts.push(Statement::Assign {
                        target: dst.clone(),
                        source: mapped_ret,
                        span: *span,
                    });
                }
                Some(Terminator::Goto {
                    target: cont_bb_id,
                    span: *span,
                })
            }
            Some(other) => Some(remap_terminator(other, temp_base, &bb_map, &param_map, inline_seq)),
            None => None,
        };

        caller.basic_blocks.insert(
            new_bb_id,
            BasicBlock {
                id: new_bb_id,
                statements: new_stmts,
                terminator: new_term,
            },
        );
    }

    // 5. 插入续接块 cont_bb
    caller.basic_blocks.insert(
        cont_bb_id,
        BasicBlock {
            id: cont_bb_id,
            statements: tail_stmts,
            terminator: orig_terminator,
        },
    );

    true
}

fn max_bb_id_in_function(func: &MirFunction) -> usize {
    func.basic_blocks
        .keys()
        .map(|b| b.0)
        .max()
        .unwrap_or(0)
}

fn max_temp_id_in_function(func: &MirFunction) -> usize {
    let mut max_id = 0usize;
    let mut visit_val = |v: &Value| {
        collect_max_temp_in_value(v, &mut max_id);
    };
    for block in func.basic_blocks.values() {
        for stmt in &block.statements {
            visit_statement_values(stmt, &mut visit_val);
        }
        if let Some(term) = &block.terminator {
            match term {
                Terminator::Return { value: Some(v), .. }
                | Terminator::Branch { condition: v, .. }
                | Terminator::Match { value: v, .. } => visit_val(v),
                _ => {}
            }
        }
    }
    max_id
}

fn collect_max_temp_in_value(val: &Value, max_id: &mut usize) {
    match val {
        Value::Temp { id, .. } => {
            if id.0 > *max_id {
                *max_id = id.0;
            }
        }
        Value::Reference { value, .. } => collect_max_temp_in_value(value, max_id),
        Value::Constructor { args, .. } | Value::QualifiedConstructor { args, .. } => {
            for a in args {
                collect_max_temp_in_value(a, max_id);
            }
        }
        Value::Struct { fields, .. } => {
            for f in fields.values() {
                collect_max_temp_in_value(f, max_id);
            }
        }
        Value::Closure {
            captured_values, ..
        } => {
            for c in captured_values {
                collect_max_temp_in_value(c, max_id);
            }
        }
        _ => {}
    }
}

fn visit_statement_values<F: FnMut(&Value)>(stmt: &Statement, f: &mut F) {
    match stmt {
        Statement::Assign { target, source, .. } => {
            f(target);
            f(source);
        }
        Statement::BinaryOp {
            target,
            left,
            right,
            ..
        } => {
            f(target);
            f(left);
            f(right);
        }
        Statement::UnaryOp {
            target, operand, ..
        } => {
            f(target);
            f(operand);
        }
        Statement::Call {
            target,
            function,
            args,
            ..
        } => {
            if let Some(t) = target {
                f(t);
            }
            f(function);
            for a in args {
                f(a);
            }
        }
        Statement::Store { target, value, .. } => {
            f(target);
            f(value);
        }
        Statement::Dereference {
            target, reference, ..
        } => {
            f(target);
            f(reference);
        }
        Statement::FieldAccess { target, object, .. } => {
            f(target);
            f(object);
        }
        Statement::FieldAssign { object, value, .. } => {
            f(object);
            f(value);
        }
        Statement::ConstructorArgExtract {
            target,
            constructor,
            ..
        } => {
            f(target);
            f(constructor);
        }
        Statement::HeapAlloc { target, .. }
        | Statement::Allocate { target, .. }
        | Statement::StackAllocate { target, .. } => {
            f(target);
        }
        Statement::Deallocate { pointer, .. }
        | Statement::Retain { value: pointer, .. }
        | Statement::Release { value: pointer, .. } => {
            f(pointer);
        }
        Statement::MarkGcRoot { value, .. } | Statement::WriteBarrier { object: value, .. } => {
            f(value);
        }
        Statement::ReadBarrier { target, object, .. } => {
            f(target);
            f(object);
        }
        Statement::Phi {
            target, incoming, ..
        } => {
            f(target);
            for (_, v) in incoming {
                f(v);
            }
        }
        Statement::EffectHandlerPush { tag, .. } => {
            f(tag);
        }
        Statement::EffectPerform {
            tag,
            payload,
            target,
            ..
        } => {
            f(tag);
            f(payload);
            if let Some(t) = target {
                f(t);
            }
        }
        Statement::EffectResume { value, .. } => {
            f(value);
        }
        Statement::TypeCast { target, source, .. } => {
            f(target);
            f(source);
        }
        Statement::UnsafeLoad { target, addr, .. } => {
            f(target);
            f(addr);
        }
        Statement::UnsafeStore { addr, value, .. } => {
            f(addr);
            f(value);
        }
        Statement::RuntimeGlobal { target, .. } | Statement::GcRegOp { target, .. } => {
            f(target);
        }
        Statement::EffectHandlerPop { .. } => {}
    }
}

fn remap_value(
    val: &Value,
    temp_base: usize,
    param_map: &HashMap<String, Value>,
    inline_seq: usize,
) -> Value {
    match val {
        Value::Temp { id, ty } => Value::Temp {
            id: TempId(temp_base + id.0),
            ty: ty.clone(),
        },
        Value::Variable { name, ty } => {
            if let Some(mapped) = param_map.get(name) {
                match mapped {
                    Value::Temp { id, ty: mapped_ty } => Value::Temp {
                        id: *id,
                        ty: ty.clone().or_else(|| mapped_ty.clone()),
                    },
                    other => other.clone(),
                }
            } else {
                Value::Variable {
                    name: format!("__inl_{}_{}", inline_seq, name),
                    ty: ty.clone(),
                }
            }
        }
        Value::Reference { value, ty } => Value::Reference {
            value: Box::new(remap_value(value, temp_base, param_map, inline_seq)),
            ty: ty.clone(),
        },
        Value::Constructor { name, args, ty } => Value::Constructor {
            name: name.clone(),
            args: args
                .iter()
                .map(|a| remap_value(a, temp_base, param_map, inline_seq))
                .collect(),
            ty: ty.clone(),
        },
        Value::QualifiedConstructor {
            type_name,
            constructor_name,
            args,
            ty,
        } => Value::QualifiedConstructor {
            type_name: type_name.clone(),
            constructor_name: constructor_name.clone(),
            args: args
                .iter()
                .map(|a| remap_value(a, temp_base, param_map, inline_seq))
                .collect(),
            ty: ty.clone(),
        },
        Value::Struct { name, fields, ty } => Value::Struct {
            name: name.clone(),
            fields: fields
                .iter()
                .map(|(k, v)| (k.clone(), remap_value(v, temp_base, param_map, inline_seq)))
                .collect(),
            ty: ty.clone(),
        },
        Value::Closure {
            function_name,
            captured_values,
            ty,
        } => Value::Closure {
            function_name: function_name.clone(),
            captured_values: captured_values
                .iter()
                .map(|c| remap_value(c, temp_base, param_map, inline_seq))
                .collect(),
            ty: ty.clone(),
        },
        other => other.clone(),
    }
}

fn remap_statement(
    stmt: &Statement,
    temp_base: usize,
    bb_map: &HashMap<BasicBlockId, BasicBlockId>,
    param_map: &HashMap<String, Value>,
    inline_seq: usize,
) -> Statement {
    let rv = |v: &Value| remap_value(v, temp_base, param_map, inline_seq);
    match stmt {
        Statement::Assign {
            target,
            source,
            span,
        } => Statement::Assign {
            target: rv(target),
            source: rv(source),
            span: *span,
        },
        Statement::BinaryOp {
            target,
            left,
            op,
            right,
            operand_type,
            span,
        } => Statement::BinaryOp {
            target: rv(target),
            left: rv(left),
            op: op.clone(),
            right: rv(right),
            operand_type: operand_type.clone(),
            span: *span,
        },
        Statement::UnaryOp {
            target,
            op,
            operand,
            span,
        } => Statement::UnaryOp {
            target: rv(target),
            op: op.clone(),
            operand: rv(operand),
            span: *span,
        },
        Statement::Call {
            target,
            function,
            args,
            span,
        } => Statement::Call {
            target: target.as_ref().map(rv),
            function: rv(function),
            args: args.iter().map(rv).collect(),
            span: *span,
        },
        Statement::Store {
            target,
            value,
            span,
        } => Statement::Store {
            target: rv(target),
            value: rv(value),
            span: *span,
        },
        Statement::Dereference {
            target,
            reference,
            span,
        } => Statement::Dereference {
            target: rv(target),
            reference: rv(reference),
            span: *span,
        },
        Statement::FieldAccess {
            target,
            object,
            field,
            span,
        } => Statement::FieldAccess {
            target: rv(target),
            object: rv(object),
            field: field.clone(),
            span: *span,
        },
        Statement::FieldAssign {
            object,
            field,
            value,
            span,
        } => Statement::FieldAssign {
            object: rv(object),
            field: field.clone(),
            value: rv(value),
            span: *span,
        },
        Statement::ConstructorArgExtract {
            target,
            constructor,
            arg_index,
            span,
        } => Statement::ConstructorArgExtract {
            target: rv(target),
            constructor: rv(constructor),
            arg_index: *arg_index,
            span: *span,
        },
        Statement::HeapAlloc {
            target,
            size,
            object_type,
            span,
        } => Statement::HeapAlloc {
            target: rv(target),
            size: *size,
            object_type: object_type.clone(),
            span: *span,
        },
        Statement::Allocate {
            target,
            layout,
            span,
        } => Statement::Allocate {
            target: rv(target),
            layout: layout.clone(),
            span: *span,
        },
        Statement::StackAllocate {
            target,
            size,
            alignment,
            offset,
            span,
        } => Statement::StackAllocate {
            target: rv(target),
            size: *size,
            alignment: *alignment,
            offset: *offset,
            span: *span,
        },
        Statement::Deallocate {
            pointer,
            layout,
            span,
        } => Statement::Deallocate {
            pointer: rv(pointer),
            layout: layout.clone(),
            span: *span,
        },
        Statement::Retain { value, span } => Statement::Retain {
            value: rv(value),
            span: *span,
        },
        Statement::Release { value, span } => Statement::Release {
            value: rv(value),
            span: *span,
        },
        Statement::MarkGcRoot { value, root, span } => Statement::MarkGcRoot {
            value: rv(value),
            root: root.clone(),
            span: *span,
        },
        Statement::WriteBarrier {
            object,
            slot,
            value,
            span,
        } => Statement::WriteBarrier {
            object: rv(object),
            slot: slot.clone(),
            value: rv(value),
            span: *span,
        },
        Statement::ReadBarrier {
            target,
            object,
            slot,
            span,
        } => Statement::ReadBarrier {
            target: rv(target),
            object: rv(object),
            slot: slot.clone(),
            span: *span,
        },
        Statement::Phi {
            target,
            incoming,
            span,
        } => Statement::Phi {
            target: rv(target),
            incoming: incoming
                .iter()
                .map(|(bb, v)| (bb_map.get(bb).copied().unwrap_or(*bb), rv(v)))
                .collect(),
            span: *span,
        },
        Statement::EffectHandlerPush {
            tag,
            handler_block,
            param_name,
            span,
        } => Statement::EffectHandlerPush {
            tag: rv(tag),
            handler_block: bb_map
                .get(handler_block)
                .copied()
                .unwrap_or(*handler_block),
            param_name: param_name.clone(),
            span: *span,
        },
        Statement::EffectHandlerPop { span } => Statement::EffectHandlerPop { span: *span },
        Statement::EffectPerform {
            tag,
            payload,
            target,
            span,
        } => Statement::EffectPerform {
            tag: rv(tag),
            payload: rv(payload),
            target: target.as_ref().map(rv),
            span: *span,
        },
        Statement::EffectResume { value, span } => Statement::EffectResume {
            value: rv(value),
            span: *span,
        },
        Statement::TypeCast {
            target,
            source,
            dst_bits,
            signed,
            span,
        } => Statement::TypeCast {
            target: rv(target),
            source: rv(source),
            dst_bits: *dst_bits,
            signed: *signed,
            span: *span,
        },
        Statement::UnsafeLoad {
            target,
            addr,
            byte_size,
            span,
        } => Statement::UnsafeLoad {
            target: rv(target),
            addr: rv(addr),
            byte_size: *byte_size,
            span: *span,
        },
        Statement::UnsafeStore {
            addr,
            value,
            byte_size,
            span,
        } => Statement::UnsafeStore {
            addr: rv(addr),
            value: rv(value),
            byte_size: *byte_size,
            span: *span,
        },
        Statement::RuntimeGlobal {
            target,
            global_name,
            span,
        } => Statement::RuntimeGlobal {
            target: rv(target),
            global_name: global_name.clone(),
            span: *span,
        },
        Statement::GcRegOp {
            target,
            is_push,
            span,
        } => Statement::GcRegOp {
            target: rv(target),
            is_push: *is_push,
            span: *span,
        },
    }
}

fn remap_terminator(
    term: &Terminator,
    temp_base: usize,
    bb_map: &HashMap<BasicBlockId, BasicBlockId>,
    param_map: &HashMap<String, Value>,
    inline_seq: usize,
) -> Terminator {
    let rv = |v: &Value| remap_value(v, temp_base, param_map, inline_seq);
    let rb = |bb: &BasicBlockId| bb_map.get(bb).copied().unwrap_or(*bb);
    match term {
        Terminator::Goto { target, span } => Terminator::Goto {
            target: rb(target),
            span: *span,
        },
        Terminator::Branch {
            condition,
            then_block,
            else_block,
            span,
        } => Terminator::Branch {
            condition: rv(condition),
            then_block: rb(then_block),
            else_block: rb(else_block),
            span: *span,
        },
        Terminator::Return { value, span } => Terminator::Return {
            value: value.as_ref().map(rv),
            span: *span,
        },
        Terminator::Match {
            value,
            arms,
            default,
            span,
        } => Terminator::Match {
            value: rv(value),
            arms: arms
                .iter()
                .map(|a| crate::MatchArm {
                    pattern: a.pattern.clone(),
                    target: rb(&a.target),
                })
                .collect(),
            default: default.as_ref().map(rb),
            span: *span,
        },
    }
}

/// 将函数基本块按逆后序（Reverse Post-Order）重编号为 `bb0..bbN`，
/// 确保所有支配块在 `BTreeMap<BasicBlockId, BasicBlock>` 遍历顺序中位于汇合块之前。
fn renumber_blocks_rpo(func: &mut MirFunction) {
    let mut visited = HashSet::new();
    let mut postorder = Vec::with_capacity(func.basic_blocks.len());

    fn dfs(
        bb: BasicBlockId,
        blocks: &BTreeMap<BasicBlockId, BasicBlock>,
        visited: &mut HashSet<BasicBlockId>,
        postorder: &mut Vec<BasicBlockId>,
    ) {
        if !visited.insert(bb) {
            return;
        }
        if let Some(block) = blocks.get(&bb) {
            let mut succs = Vec::new();
            for stmt in &block.statements {
                if let Statement::EffectHandlerPush { handler_block, .. } = stmt {
                    succs.push(*handler_block);
                }
            }
            if let Some(term) = &block.terminator {
                match term {
                    Terminator::Goto { target, .. } => succs.push(*target),
                    Terminator::Branch {
                        then_block,
                        else_block,
                        ..
                    } => {
                        succs.push(*then_block);
                        succs.push(*else_block);
                    }
                    Terminator::Match { arms, default, .. } => {
                        for arm in arms {
                            succs.push(arm.target);
                        }
                        if let Some(d) = default {
                            succs.push(*d);
                        }
                    }
                    Terminator::Return { .. } => {}
                }
            }
            for s in succs {
                dfs(s, blocks, visited, postorder);
            }
        }
        postorder.push(bb);
    }

    dfs(func.entry_block, &func.basic_blocks, &mut visited, &mut postorder);
    postorder.reverse();

    // 追加不可达块（若有），保持验证完整性
    for &bb in func.basic_blocks.keys() {
        if !visited.contains(&bb) {
            postorder.push(bb);
        }
    }

    let id_map: HashMap<BasicBlockId, BasicBlockId> = postorder
        .iter()
        .enumerate()
        .map(|(new_idx, &old_bb)| (old_bb, BasicBlockId(new_idx)))
        .collect();

    let mut new_blocks = BTreeMap::new();
    for (old_id, mut block) in std::mem::take(&mut func.basic_blocks) {
        let new_id = id_map[&old_id];
        block.id = new_id;
        for stmt in &mut block.statements {
            match stmt {
                Statement::Phi { incoming, .. } => {
                    for (pred, _) in incoming.iter_mut() {
                        if let Some(&mapped) = id_map.get(pred) {
                            *pred = mapped;
                        }
                    }
                }
                Statement::EffectHandlerPush { handler_block, .. } => {
                    if let Some(&mapped) = id_map.get(handler_block) {
                        *handler_block = mapped;
                    }
                }
                _ => {}
            }
        }
        if let Some(term) = &mut block.terminator {
            match term {
                Terminator::Goto { target, .. } => {
                    if let Some(&mapped) = id_map.get(target) {
                        *target = mapped;
                    }
                }
                Terminator::Branch {
                    then_block,
                    else_block,
                    ..
                } => {
                    if let Some(&mapped) = id_map.get(then_block) {
                        *then_block = mapped;
                    }
                    if let Some(&mapped) = id_map.get(else_block) {
                        *else_block = mapped;
                    }
                }
                Terminator::Match { arms, default, .. } => {
                    for arm in arms.iter_mut() {
                        if let Some(&mapped) = id_map.get(&arm.target) {
                            arm.target = mapped;
                        }
                    }
                    if let Some(d) = default {
                        if let Some(&mapped) = id_map.get(d) {
                            *d = mapped;
                        }
                    }
                }
                Terminator::Return { .. } => {}
            }
        }
        new_blocks.insert(new_id, block);
    }

    func.entry_block = id_map[&func.entry_block];
    func.basic_blocks = new_blocks;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::verify::verify_mir_program;
    use crate::BinaryOperator;
    use karte_diagnostics::Span;

    #[test]
    fn inlines_small_leaf_helper_and_passes_verifier() {
        let s = Span::dummy();
        let mut prog = MirProgram::new();

        // fn add1(x) { return x + 1; }
        let mut add1 = MirFunction::new("add1".to_string(), vec!["x".to_string()]);
        let b0 = add1.entry_block;
        add1.basic_blocks.get_mut(&b0).unwrap().statements.push(Statement::BinaryOp {
            target: Value::Temp { id: TempId(0), ty: None },
            left: Value::Variable { name: "x".to_string(), ty: None },
            op: BinaryOperator::Add,
            right: Value::Number { value: 1, ty: None },
            operand_type: None,
            span: s,
        });
        add1.basic_blocks.get_mut(&b0).unwrap().terminator = Some(Terminator::Return {
            value: Some(Value::Temp { id: TempId(0), ty: None }),
            span: s,
        });
        prog.add_function(add1);

        // fn main() { let r = add1(41); return r; }
        let mut main_fn = MirFunction::new("main".to_string(), vec![]);
        let mb0 = main_fn.entry_block;
        main_fn.basic_blocks.get_mut(&mb0).unwrap().statements.push(Statement::Call {
            target: Some(Value::Temp { id: TempId(0), ty: None }),
            function: Value::Function { name: "add1".to_string(), ty: None },
            args: vec![Value::Number { value: 41, ty: None }],
            span: s,
        });
        main_fn.basic_blocks.get_mut(&mb0).unwrap().terminator = Some(Terminator::Return {
            value: Some(Value::Temp { id: TempId(0), ty: None }),
            span: s,
        });
        prog.add_function(main_fn);
        prog.set_main("main".to_string());

        let count = inline_mir_program(&mut prog);
        assert_eq!(count, 1);
        verify_mir_program(&prog).expect("inlined MIR must verify cleanly");

        let main_after = &prog.functions["main"];
        let remaining_calls = main_after
            .basic_blocks
            .values()
            .flat_map(|b| b.statements.iter())
            .filter(|st| matches!(st, Statement::Call { .. }))
            .count();
        assert_eq!(remaining_calls, 0, "add1 call should be fully inlined");
    }
}
