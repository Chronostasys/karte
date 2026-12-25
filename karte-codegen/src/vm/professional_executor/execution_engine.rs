//! 执行引擎
//!
//! 负责管理虚拟机状态、内存和栈，提供基本的执行环境

use super::{HeapAllocator, ProgramManager};
use crate::vm::{CallingConvention, ComparisonFlags, MemoryManager, StackManager, VirtualMachine};
use karte_lir::{LirProgram, Operand, Register};
use log::{info, warn};
use std::collections::HashMap;

// JIT相关imports
use super::jit::code_buffer::patch_executable_memory;
use super::jit::{AArch64Compiler, JitCompiler, JitMemoryManager, X86Compiler};

// GC相关imports
use karte_gc::{initialize_gc, register_virtual_stack_range, unregister_virtual_stack_range};

/// 调用栈帧
#[derive(Debug, Clone)]
pub struct CallFrame {
    /// 返回地址（程序计数器）
    pub return_pc: usize,
    /// 结果寄存器（可选）
    pub result_register: Option<Register>,
}

/// 执行引擎
///
/// 管理虚拟机的核心状态，包括寄存器、内存和栈
#[derive(Debug)]
pub struct ExecutionEngine {
    /// 虚拟机状态
    vm: VirtualMachine,
    /// 内存管理器
    memory: MemoryManager,
    /// 栈管理器
    stack_manager: StackManager,
    /// 调用约定
    calling_convention: CallingConvention,
    /// 调试模式
    debug_mode: bool,
    /// 是否输出 JIT 反汇编
    emit_asm: bool,
    /// 调用栈
    call_stack: Vec<CallFrame>,
    /// 堆分配器
    heap_allocator: HeapAllocator,
    /// 虚拟栈（用于JIT执行）
    virtual_stack: Vec<i64>,
    /// 已注册到 GC 的虚拟栈扫描器句柄，在 Drop 时注销以避免 UAF
    virtual_stack_scanner_id: Option<u64>,
}

impl Drop for ExecutionEngine {
    fn drop(&mut self) {
        if let Some(scanner_id) = self.virtual_stack_scanner_id.take() {
            unregister_virtual_stack_range(scanner_id);
        }
    }
}

impl ExecutionEngine {
    /// 创建新的执行引擎
    pub fn new(debug_mode: bool) -> Self {
        let calling_convention = CallingConvention::standard();
        let stack_base = 1024 * 1024; // 1MB 栈基址

        // 堆从内存的前512KB开始
        let heap_start = 0x1000; // 4KB开始，避免NULL指针区域
        let heap_size = 512 * 1024; // 512KB堆空间

        // 🔧 GC初始化：在创建执行引擎时初始化GC
        unsafe {
            initialize_gc();
        }

        // 创建虚拟栈
        let virtual_stack = vec![0; 65536]; // 512KB虚拟栈空间 (65536 * 8字节)

        // 🔧 注册虚拟栈区间作为GC根
        // Karte使用自分配的虚拟栈（Vec<i64>），需要将其注册为GC根
        // 必须在创建后立即注册，确保任何GC都能扫描到虚拟栈
        let stack_start = virtual_stack.as_ptr() as *const u8;
        let stack_end = unsafe { stack_start.add(virtual_stack.len() * 8) };

        let scanner_id = unsafe { register_virtual_stack_range(stack_start, stack_end) };

        if debug_mode {
            info!("ExecutionEngine: GC已初始化");
            info!(
                "ExecutionEngine: 虚拟栈已注册为GC根: {:p} - {:p} ({} bytes, scanner_id={})",
                stack_start,
                stack_end,
                virtual_stack.len() * 8,
                scanner_id
            );
        }

        Self {
            vm: VirtualMachine::new(),
            memory: MemoryManager::new(),
            stack_manager: StackManager::new(calling_convention.clone(), stack_base as i64),
            calling_convention,
            debug_mode,
            emit_asm: false,
            call_stack: Vec::new(),
            heap_allocator: HeapAllocator::new(heap_start, heap_size),
            virtual_stack,
            virtual_stack_scanner_id: Some(scanner_id),
        }
    }

    /// 启用 JIT 反汇编输出
    pub fn enable_asm_dump(&mut self) {
        self.emit_asm = true;
    }

    /// 初始化执行环境
    pub fn initialize(&mut self, _program_manager: &ProgramManager) -> crate::Result<()> {
        // 注意：GC初始化和虚拟栈注册已经在 new() 中完成
        // 这里只需要重置虚拟机状态

        // 重置虚拟机状态
        self.vm.reset();
        self.memory.reset();

        // 初始化栈指针和帧指针（使用物理寄存器）
        // 栈从内存的高地址向低地址增长
        // 使用更安全的栈基址：从内存中间开始，留出足够的栈空间
        let stack_base = (super::super::MEMORY_SIZE / 2) as i64; // 使用内存中间作为栈基址
        self.vm
            .set_physical_register(self.calling_convention.stack_pointer, stack_base)?;
        self.vm
            .set_physical_register(self.calling_convention.frame_pointer, stack_base)?;
        self.vm
            .set_physical_register(self.calling_convention.return_address, 0)?;

        // 🔧 修复：现在寄存器分配已经在LIR Pass中完成，execution engine不需要做任何映射
        // 所有LIR指令中的寄存器ID现在直接对应物理寄存器ID
        // 建立1:1的映射关系
        for reg_id in 0..8 {
            self.vm
                .register_mapping
                .insert(karte_lir::Register::Physical(reg_id), reg_id);
        }

        if self.debug_mode {
            println!("执行引擎初始化完成");
            println!("  栈基址: {}", stack_base);
            println!("  内存大小: {} bytes", super::super::MEMORY_SIZE);
            println!("  调用约定: {:?}", self.calling_convention);
            println!("  寄存器映射: 1:1 直接映射 (RegisterId(i) -> r[i])");
            println!(
                "  物理寄存器r{}(SP): {}",
                self.calling_convention.stack_pointer, stack_base
            );
            println!(
                "  物理寄存器r{}(FP): {}",
                self.calling_convention.frame_pointer, stack_base
            );
        }

        Ok(())
    }

    /// 获取程序计数器
    pub fn get_pc(&self) -> usize {
        self.vm.pc
    }

    /// 设置程序计数器
    pub fn set_pc(&mut self, pc: usize) {
        self.vm.pc = pc;
    }

    /// 前进程序计数器
    pub fn advance_pc(&mut self) {
        self.vm.pc += 1;
    }

    /// 设置虚拟寄存器的值
    pub fn set_register(&mut self, reg: &Register, value: i64) -> crate::Result<()> {
        if self.debug_mode {
            println!(
                "设置寄存器 {:?} = {}, 映射状态: {:?}",
                reg,
                value,
                self.vm.register_mapping.get(reg)
            );
        }
        self.vm.set_virtual_register(reg, value)
    }

    /// 获取虚拟寄存器的值
    pub fn get_register(&self, reg: &Register) -> crate::Result<i64> {
        let value = self.vm.get_virtual_register(reg)?;
        if self.debug_mode {
            println!(
                "获取寄存器 {:?} = {}, 映射状态: {:?}",
                reg,
                value,
                self.vm.register_mapping.get(reg)
            );
        }
        Ok(value)
    }

    /// 获取操作数的值
    pub fn get_operand_value(&self, operand: &Operand) -> crate::Result<i64> {
        match operand {
            Operand::Register { id } => self.get_register(id),
            Operand::Immediate { value } => Ok(*value),
            Operand::Memory { base, offset } => {
                let base_addr = self.get_register(base)?;
                let addr = (base_addr + offset) as usize;
                if addr < self.vm.memory.len() {
                    Ok(self.vm.memory[addr])
                } else {
                    Err("Memory access out of bounds".into())
                }
            }
            Operand::Label { id } => Ok(id.0 as i64),
            _ => Err(format!("Unsupported operand type: {:?}", operand).into()),
        }
    }

    /// 比较两个值并设置标志位
    pub fn compare(&mut self, val1: i64, val2: i64) {
        self.vm.compare(val1, val2);
    }

    /// 检查比较条件
    pub fn check_equal(&self) -> bool {
        self.vm.flags == ComparisonFlags::Equal
    }

    /// 检查小于条件
    pub fn check_less(&self) -> bool {
        self.vm.flags == ComparisonFlags::Less
    }

    /// 检查大于条件
    pub fn check_greater(&self) -> bool {
        self.vm.flags == ComparisonFlags::Greater
    }

    /// 检查小于等于条件
    pub fn check_less_equal(&self) -> bool {
        self.vm.flags == ComparisonFlags::Less || self.vm.flags == ComparisonFlags::Equal
    }

    /// 检查大于等于条件
    pub fn check_greater_equal(&self) -> bool {
        self.vm.flags == ComparisonFlags::Greater || self.vm.flags == ComparisonFlags::Equal
    }

    /// 设置返回值寄存器
    pub fn set_return_value(&mut self, value: i64) -> crate::Result<()> {
        self.vm
            .set_physical_register(self.calling_convention.return_register, value)
    }

    /// 获取返回值寄存器的值
    pub fn get_return_value(&self) -> crate::Result<i64> {
        self.vm
            .get_physical_register(self.calling_convention.return_register)
    }

    /// 存储值到内存
    pub fn store_memory(&mut self, addr: usize, value: i64) -> crate::Result<()> {
        if addr < self.vm.memory.len() {
            self.vm.memory[addr] = value;
            Ok(())
        } else {
            Err("Memory store out of bounds".into())
        }
    }

    /// 从内存加载值
    pub fn load_memory(&self, addr: usize) -> crate::Result<i64> {
        if addr < self.vm.memory.len() {
            Ok(self.vm.memory[addr])
        } else {
            Err("Memory load out of bounds".into())
        }
    }

    /// 获取虚拟机引用（用于调试）
    pub fn get_vm(&self) -> &VirtualMachine {
        &self.vm
    }

    /// 获取内存管理器引用
    pub fn get_memory(&self) -> &MemoryManager {
        &self.memory
    }

    /// 获取栈管理器引用
    pub fn get_stack_manager(&self) -> &StackManager {
        &self.stack_manager
    }

    /// 获取调用约定
    pub fn get_calling_convention(&self) -> &CallingConvention {
        &self.calling_convention
    }

    /// 推送调用栈帧
    pub fn push_call_frame(
        &mut self,
        return_pc: usize,
        result_register: Option<Register>,
    ) -> crate::Result<()> {
        let frame = CallFrame {
            return_pc,
            result_register,
        };

        self.call_stack.push(frame);

        if self.debug_mode {
            println!(
                "推送调用栈帧: 返回PC={}, 结果寄存器={:?}",
                return_pc, result_register
            );
        }

        Ok(())
    }

    /// 弹出调用栈帧
    pub fn pop_call_frame(&mut self) -> crate::Result<Option<CallFrame>> {
        let frame = self.call_stack.pop();

        if self.debug_mode {
            if let Some(ref f) = frame {
                println!(
                    "弹出调用栈帧: 返回PC={}, 结果寄存器={:?}",
                    f.return_pc, f.result_register
                );
            } else {
                println!("调用栈为空，无法弹出栈帧");
            }
        }

        Ok(frame)
    }

    /// 分配闭包环境
    pub fn allocate_closure_env(&mut self, field_count: usize) -> crate::Result<i64> {
        let addr = self.heap_allocator.allocate_closure_env(field_count)?;
        Ok(addr as i64)
    }

    /// 分配堆内存
    pub fn allocate_heap(&mut self, size: usize, object_type: &str) -> crate::Result<i64> {
        let addr = match object_type {
            "closure_env" => {
                // 计算字段数量（每个字段8字节，减去8字节头部）
                let field_count = if size > 8 { (size - 8) / 8 } else { 0 };
                self.heap_allocator.allocate_closure_env(field_count)?
            }
            "struct" => {
                let field_count = if size > 8 { (size - 8) / 8 } else { 0 };
                self.heap_allocator
                    .allocate_struct(object_type.to_string(), field_count, size)?
            }
            _ => self.heap_allocator.allocate_raw(size)?,
        };
        Ok(addr as i64)
    }

    /// 存储值到堆地址
    pub fn store_heap(&mut self, address: i64, offset: usize, value: i64) -> crate::Result<()> {
        let heap_addr = address as usize + offset;
        if heap_addr < self.vm.memory.len() {
            self.vm.memory[heap_addr] = value;
            Ok(())
        } else {
            Err(format!("堆地址越界: 0x{:x}", heap_addr).into())
        }
    }

    /// 从堆地址加载值
    pub fn load_heap(&self, address: i64, offset: usize) -> crate::Result<i64> {
        let heap_addr = address as usize + offset;
        if heap_addr < self.vm.memory.len() {
            Ok(self.vm.memory[heap_addr])
        } else {
            Err(format!("堆地址越界: 0x{:x}", heap_addr).into())
        }
    }

    /// 获取堆分配器的引用
    pub fn get_heap_allocator(&self) -> &HeapAllocator {
        &self.heap_allocator
    }

    /// 获取堆分配器的可变引用
    pub fn get_heap_allocator_mut(&mut self) -> &mut HeapAllocator {
        &mut self.heap_allocator
    }

    /// 打印执行状态（调试用）
    pub fn print_state(&self) {
        if self.debug_mode {
            println!("=== 执行引擎状态 ===");
            println!("PC: {}", self.vm.pc);
            println!("调用栈深度: {}", self.call_stack.len());
            self.vm.print_state();
            self.memory.print_memory_state();
            self.stack_manager.print_state();

            println!("堆分配统计:");
            let heap_stats = self.heap_allocator.get_allocation_stats();
            println!("  分配对象数: {}", heap_stats.active_objects);
            println!("  总分配字节: {}", heap_stats.total_allocated);
            println!("  峰值使用: {}", heap_stats.peak_usage);
            println!("  堆利用率: {:.1}%", heap_stats.heap_utilization);
        }
    }

    /// 编译并执行程序（JIT版本）
    pub fn compile_and_execute_with_jit(&mut self, program: &LirProgram) -> crate::Result<i64> {
        info!("专业执行器: 开始JIT编译并执行程序 (连续内存架构)");
        info!("JIT执行器: 开始编译程序 (使用连续内存架构)");

        // 🔧 新架构：使用连续内存分配
        let mut memory_manager = JitMemoryManager::new(self.debug_mode);
        memory_manager.initialize()?; // 预分配连续内存段

        let mut compiled_functions = HashMap::new();
        let mut global_label_map = HashMap::new();

        info!("JIT编译: 第一轮编译所有函数到连续内存空间");

        // 第一轮：编译所有函数到连续内存空间（不修补跳转）
        for (function_name, function) in &program.functions {
            info!("编译函数: {}", function_name);

            // 根据当前架构选择编译器
            let compiled_function = if cfg!(target_arch = "aarch64") {
                let mut compiler = AArch64Compiler::new(self.debug_mode)?;
                compiler.compile_function(function, program)?
            } else if cfg!(target_arch = "x86_64") {
                let mut compiler = X86Compiler::new(self.debug_mode)?;
                compiler.compile_function(function, program)?
            } else {
                return Err("不支持的目标架构".into());
            };

            // 🔧 新架构：使用连续内存分配
            let executable_memory = memory_manager
                .allocate_function_memory(function_name, compiled_function.machine_code())?;

            info!(
                "函数 '{}' 分配到连续内存: 偏移=0x{:X}, 大小={}",
                function_name,
                executable_memory.offset(),
                executable_memory.size()
            );

            // 输出 JIT 反汇编
            if self.emit_asm {
                let code = compiled_function.machine_code();
                let base_addr = executable_memory.address();
                println!("\n=== 函数 '{}' (0x{:X}, {} bytes) ===", function_name, base_addr as usize, code.len());
                // 使用内置反汇编：逐字节输出十六进制 + 标签位置
                let mut offset = 0;
                let labels = &compiled_function.labels;
                while offset < code.len() {
                    // 检查是否有标签在此位置
                    for (label_name, &label_off) in labels {
                        if label_off == offset {
                            println!("{}:", label_name);
                        }
                    }
                    // 每行输出 16 字节
                    let end = std::cmp::min(offset + 16, code.len());
                    let hex: Vec<String> = (offset..end).map(|i| format!("{:02x}", code[i])).collect();
                    println!("  {:04x}: {}", offset, hex.join(" "));
                    offset = end;
                }
            }

            // 收集全局标签地址（函数地址）
            global_label_map.insert(
                format!("func_{}", function_name),
                executable_memory.address() as *const u8,
            );

            // 收集函数内部标签地址
            for (label_name, label_offset) in compiled_function.labels.iter() {
                let label_address =
                    (executable_memory.address() as usize + label_offset) as *const u8;
                global_label_map.insert(label_name.clone(), label_address);

                if self.debug_mode {
                    log::debug!(
                        "🔧 收集标签: {} -> 地址: 0x{:016X} (函数基址: 0x{:016X} + 偏移: {})",
                        label_name,
                        label_address as usize,
                        executable_memory.address() as usize,
                        label_offset
                    );
                }
            }

            compiled_functions.insert(
                function_name.clone(),
                (compiled_function, executable_memory),
            );
        }

        info!("JIT编译: 第二轮原地修补跳转地址（不重新编译）");

        // 🔧 优化：将全局标签地址转换为 usize 类型，供 patch_executable_memory 使用
        let global_labels_usize: HashMap<String, usize> = global_label_map
            .iter()
            .map(|(k, v)| (k.clone(), *v as usize))
            .collect();

          // 第二轮：原地修补跳转地址（不重新编译！）
        for (function_name, (compiled_function, executable_memory)) in &compiled_functions {
          info!("原地修补函数跳转: {}", function_name);

          // DEBUG: 转储 JIT 机器码到文件
          if std::env::var("KARTE_DUMP_JIT").is_ok() {
            let code = compiled_function.machine_code();
            let filename = format!("/tmp/jit_{}.bin", function_name);
            if let Ok(mut f) = std::fs::File::create(&filename) {
              use std::io::Write;
              let _ = f.write_all(code);
              info!("JIT 代码转储: {} ({} 字节) -> {}", function_name, code.len(), filename);
            }
            // 同时转储为文本格式（地址 + 字节）
            let txt_filename = format!("/tmp/jit_{}.txt", function_name);
            if let Ok(mut f) = std::fs::File::create(&txt_filename) {
              use std::io::Write;
              for (i, byte) in code.iter().enumerate() {
                let _ = writeln!(f, "{:04X}: {:02X}", i, byte);
              }
              info!("JIT 代码文本转储: {} -> {}", function_name, txt_filename);
            }
          }

            // 确保内存可写
            memory_manager.temporarily_make_writable(function_name)?;

            // 🔧 关键优化：使用 patch_executable_memory 进行原地修补
            // 不再重新编译整个函数，只修补跳转指令中的地址
            patch_executable_memory(
                executable_memory.address() as *mut u8,
                executable_memory.address() as usize,
                &compiled_function.labels,
                &global_labels_usize,
                &compiled_function.pending_jumps,
                &compiled_function.pending_adrs,
                &compiled_function.pending_label_addresses,
            )?;

            // 恢复为可执行
            memory_manager.make_executable_again(function_name)?;

            info!(
                "函数 '{}' 跳转修补完成: 地址=0x{:016X}",
                function_name,
                executable_memory.address() as usize
            );
        }

        // 🔧 新架构：所有函数现在都在连续地址空间中，已完成跳转修补
        info!("JIT编译: 函数间跳转修补完成，准备执行");

        // 获取main函数并执行
        let main_function_name = program.main_function.as_deref().unwrap_or("main");
        if let Some((_, executable_memory)) = compiled_functions.get(main_function_name) {
            info!("执行main函数: 地址={:p}", executable_memory.address());

            // 设置虚拟机参数
            if self.virtual_stack.is_empty() {
                return Err("虚拟栈未初始化".into());
            }

            let element_size = std::mem::size_of::<i64>();
            let stack_bottom = self.virtual_stack.as_ptr() as usize;
            let stack_top_uninitialized = stack_bottom + self.virtual_stack.len() * element_size;

            // 在进入JIT主函数前，预先压入宿主返回哨兵（0），避免回退时读取未初始化的栈空间
            let initial_sp = stack_top_uninitialized - element_size;
            unsafe {
                self.virtual_stack
                    .as_mut_ptr()
                    .add(self.virtual_stack.len() - 1)
                    .write(0);
            }

            // 确保initial_sp是16字节对齐的（AArch64 ABI要求）
            let initial_sp = initial_sp & !15; // 向下对齐到16字节

            // 创建函数指针并调用（使用 RAII 守卫确保退出时重置虚拟栈顶，避免影响后续 GC）
            struct VirtualStackTopGuard;
            impl Drop for VirtualStackTopGuard {
                fn drop(&mut self) {
                    karte_gc::reset_virtual_stack_top();
                }
            }
            unsafe {
                karte_gc::update_virtual_stack_top(initial_sp as *const u8);
                let _guard = VirtualStackTopGuard;
                let main_fn: extern "C" fn(usize, usize) -> i64 =
                    executable_memory.as_function_ptr()?;
                let result = main_fn(initial_sp, stack_bottom);

                info!("JIT执行完成，返回值: {}", result);
                Ok(result)
            }
        } else {
            Err("未找到main函数".into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use karte_gc::{gc_trigger_collect, registered_virtual_stack_count};

    #[test]
    fn test_execution_engine_drop_unregisters_gc_scanner() {
        let before = registered_virtual_stack_count();
        {
            let engine = ExecutionEngine::new(false);
            assert!(engine.virtual_stack_scanner_id.is_some());
            assert_eq!(registered_virtual_stack_count(), before + 1);
        }
        assert_eq!(
            registered_virtual_stack_count(),
            before,
            "ExecutionEngine Drop should unregister its virtual stack GC scanner"
        );

        // 释放 ExecutionEngine 后触发 GC，确保不会访问已释放的 virtual_stack
        unsafe {
            gc_trigger_collect();
        }
    }

    #[test]
    fn test_multiple_execution_engines_register_and_drop_independently() {
        let before = registered_virtual_stack_count();
        let e1 = ExecutionEngine::new(false);
        let e2 = ExecutionEngine::new(false);
        assert_eq!(registered_virtual_stack_count(), before + 2);
        assert_ne!(e1.virtual_stack_scanner_id, e2.virtual_stack_scanner_id);

        drop(e1);
        assert_eq!(registered_virtual_stack_count(), before + 1);
        unsafe {
            gc_trigger_collect();
        }

        drop(e2);
        assert_eq!(registered_virtual_stack_count(), before);
        unsafe {
            gc_trigger_collect();
        }
    }
}
