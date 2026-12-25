//! One-shot Fiber 运行时端到端测试（真实 AArch64 / x86_64 汇编上下文切换）

use karte_rt::{
    defer_on_current_fiber, ffi, fiber_pool_cached_count, fiber_pool_clear, is_in_fiber,
    os_page_size, suspend_current, ContinuationState, FiberError, FiberStack, FiberStep,
    OneShotContinuation, DEFAULT_FIBER_POOL_CAP, DEFAULT_FIBER_STACK_SIZE,
    FIBER_STATUS_COMPLETED, FIBER_STATUS_SUSPENDED,
};
use serial_test::serial;
use std::cell::RefCell;
use std::rc::Rc;

#[test]
fn fiber_stack_has_guard_page_and_16_byte_alignment() {
    let page = os_page_size();
    assert!(page >= 4096 && page.is_power_of_two());

    let stack = FiberStack::allocate(DEFAULT_FIBER_STACK_SIZE).expect("allocate FiberStack");
    assert_eq!(stack.guard_size(), page);
    assert!(stack.usable_size() >= DEFAULT_FIBER_STACK_SIZE);
    assert_eq!(stack.usable_size() % page, 0);
    assert_eq!((stack.stack_top() as usize) % 16, 0);
    assert_eq!(
        stack.usable_base() as usize,
        stack.base() as usize + stack.guard_size()
    );

    // 验证可用栈体上下边界均可安全读写（不触碰 PROT_NONE guard page）
    unsafe {
        *(stack.usable_base() as *mut u64) = 0xDEAD_BEEF_CAFE_BABEu64;
        assert_eq!(*(stack.usable_base() as *const u64), 0xDEAD_BEEF_CAFE_BABEu64);
        let top_slot = stack.stack_top().sub(8) as *mut u64;
        *top_slot = 0x1122_3344_5566_7788u64;
        assert_eq!(*top_slot, 0x1122_3344_5566_7788u64);
    }
}

#[inline(never)]
fn nested_level_3(a: i64, b: i64, fp_val: f64) -> (i64, f64) {
    let local_sum = a + b;
    let fp_scaled = fp_val * 2.5 + 1.25;
    // 在深层调用栈上触发 suspend，校验 callee-saved 通用与浮点寄存器完整保存/恢复
    let resumed = suspend_current(7, local_sum).expect("suspend inside nested_level_3");
    (local_sum + resumed, fp_scaled + 0.5)
}

#[inline(never)]
fn nested_level_2(x: i64, y: i64, fp_val: f64) -> (i64, f64) {
    let guard_before = x * 3 - y;
    let (v, f) = nested_level_3(x + 10, y + 20, fp_val + 3.0);
    (guard_before + v, f * 2.0)
}

#[inline(never)]
fn nested_level_1(seed: i64) -> i64 {
    let outer_local_1 = seed + 100;
    let outer_local_2 = seed * 7;
    let (v, f) = nested_level_2(outer_local_1, outer_local_2, 4.0);
    // 校验浮点和整数局部变量都在上下文切换后精确无损:
    // ((4.0 + 3.0) * 2.5 + 1.25 + 0.5) * 2.0 = 38.5
    assert!((f - 38.5).abs() < 1e-9, "callee-saved float corrupted: {}", f);
    v + outer_local_1 + outer_local_2
}

#[test]
fn fiber_nested_calls_preserve_outer_and_inner_locals_and_floats() {
    assert!(!is_in_fiber());

    // 外层栈局部变量（用于验证切回 handler 后外层 fp/sp/locals 完全 intact）
    let mut outer_counter = 1000i64;
    let mut outer_fp = 123.456f64;
    let mut outer_vec = vec![10i64, 20, 30];

    let mut cont = OneShotContinuation::new_closure(|| nested_level_1(5), None)
        .expect("create continuation");

    let step1 = cont.enter().expect("enter fiber");
    assert!(!is_in_fiber(), "must be back on outer stack after suspend");

    // 校验外层栈局部变量完好无损，并在外层栈上执行修改和函数调用
    assert_eq!(outer_counter, 1000);
    assert!((outer_fp - 123.456).abs() < 1e-12);
    assert_eq!(outer_vec, vec![10, 20, 30]);
    outer_counter += 234;
    outer_fp += 0.544;
    outer_vec.push(outer_counter);

    let (tag, payload, token) = match step1 {
        FiberStep::Suspended {
            tag,
            payload,
            token,
        } => (tag, payload, token),
        other => panic!("expected Suspended, got {:?}", other),
    };
    assert_eq!(tag, 7);
    // nested_level_1(5): outer_local_1=105, outer_local_2=35
    // nested_level_2(105, 35): nested_level_3(115, 55) => local_sum = 170
    assert_eq!(payload, 170);

    let step2 = cont.resume_with_token(token, 42).expect("resume fiber");
    // nested_level_3 returns (170 + 42 = 212, (7.0*2.5+1.25)+0.5 = 19.25 -> wait: 18.75? let's trace:
    // fp_val = 4.0 -> level2 passes 7.0 -> 7.0*2.5+1.25 = 18.75 -> +0.5 = 19.25 -> *2.0 = 38.5?
    // Wait: let's verify exact math: 7.0 * 2.5 = 17.5; 17.5 + 1.25 = 18.75; 18.75 + 0.5 = 19.25; 19.25 * 2 = 38.5!
    // (fixed inside nested_level_1 check below if needed)
    let expected = (105 * 3 - 35) + (170 + 42) + 105 + 35;
    assert_eq!(step2, FiberStep::Completed(expected));
    assert_eq!(cont.state(), ContinuationState::Completed);

    // 校验外层局部变量在第二次切回后依然保持修改后的值
    assert_eq!(outer_counter, 1234);
    assert!((outer_fp - 124.0).abs() < 1e-12);
    assert_eq!(outer_vec, vec![10, 20, 30, 1234]);
}

#[test]
fn fiber_generator_100_sequential_suspend_resume_cycles() {
    let mut cont = OneShotContinuation::new_closure(
        || {
            let mut acc = 0i64;
            for i in 0..100i64 {
                let response = suspend_current(1, i).expect("yield i");
                acc += response;
            }
            acc
        },
        None,
    )
    .expect("create generator fiber");

    let mut step = cont.enter().expect("enter generator");
    let mut yielded = 0i64;
    let mut expected_acc = 0i64;

    loop {
        match step {
            FiberStep::Suspended {
                tag,
                payload,
                token,
            } => {
                assert_eq!(tag, 1);
                assert_eq!(payload, yielded);
                let reply = payload * 2 + 1;
                expected_acc += reply;
                yielded += 1;
                step = cont
                    .resume_with_token(token, reply)
                    .expect("resume generator");
            }
            FiberStep::Completed(total) => {
                assert_eq!(yielded, 100);
                assert_eq!(total, expected_acc);
                break;
            }
        }
    }
    assert_eq!(cont.state(), ContinuationState::Completed);
}

#[test]
fn fiber_deferred_resume_interleaved_coroutines() {
    let log = Rc::new(RefCell::new(Vec::<String>::new()));

    let log_a = Rc::clone(&log);
    let fiber_a = OneShotContinuation::new_closure(
        move || {
            log_a.borrow_mut().push("A:start".into());
            let r1 = suspend_current(10, 1).unwrap();
            log_a.borrow_mut().push(format!("A:mid({})", r1));
            let r2 = suspend_current(10, 2).unwrap();
            log_a.borrow_mut().push(format!("A:end({})", r2));
            r1 + r2
        },
        None,
    )
    .expect("create fiber A");

    let log_b = Rc::clone(&log);
    let fiber_b = OneShotContinuation::new_closure(
        move || {
            log_b.borrow_mut().push("B:start".into());
            let r1 = suspend_current(20, 100).unwrap();
            log_b.borrow_mut().push(format!("B:end({})", r1));
            r1 * 3
        },
        None,
    )
    .expect("create fiber B");

    // 移动两个 Box<OneShotContinuation> 进 Vec，测试延迟恢复与地址稳定性
    let mut fibers = vec![fiber_a, fiber_b];

    // 交错执行：A(start) -> B(start) -> 外层计算 -> A(mid) -> B(end) -> A(end)
    assert!(matches!(
        fibers[0].enter().unwrap(),
        FiberStep::Suspended {
            tag: 10,
            payload: 1,
            ..
        }
    ));
    assert!(matches!(
        fibers[1].enter().unwrap(),
        FiberStep::Suspended {
            tag: 20,
            payload: 100,
            ..
        }
    ));

    // 在两个 fiber 都挂起的情况下在外层栈做大量栈操作
    let outer_work: i64 = (1..=50).sum();
    assert_eq!(outer_work, 1275);

    assert!(matches!(
        fibers[0].resume(11).unwrap(),
        FiberStep::Suspended {
            tag: 10,
            payload: 2,
            ..
        }
    ));
    assert_eq!(fibers[1].resume(7).unwrap(), FiberStep::Completed(21));
    assert_eq!(fibers[0].resume(31).unwrap(), FiberStep::Completed(42));

    assert_eq!(
        *log.borrow(),
        vec![
            "A:start",
            "B:start",
            "A:mid(11)",
            "B:end(7)",
            "A:end(31)",
        ]
    );
}

#[test]
fn fiber_nested_fibers_handle_inside_fiber() {
    let mut outer = OneShotContinuation::new_closure(
        || {
            let mut inner = OneShotContinuation::new_closure(
                || {
                    let v = suspend_current(99, 5).unwrap();
                    v * 10
                },
                None,
            )
            .unwrap();

            let inner_step = inner.enter().unwrap();
            let inner_payload = match inner_step {
                FiberStep::Suspended {
                    tag: 99, payload, ..
                } => payload,
                other => panic!("expected inner suspend, got {:?}", other),
            };
            // 外层 fiber 自己也向顶层 handler 挂起
            let from_top = suspend_current(88, inner_payload + 1).unwrap();
            match inner.resume(from_top).unwrap() {
                FiberStep::Completed(res) => res + 3,
                other => panic!("expected inner complete, got {:?}", other),
            }
        },
        None,
    )
    .unwrap();

    let step = outer.enter().unwrap();
    assert!(matches!(
        step,
        FiberStep::Suspended {
            tag: 88,
            payload: 6,
            ..
        }
    ));
    let done = outer.resume(4).unwrap();
    assert_eq!(done, FiberStep::Completed(43));
}

#[test]
#[serial]
fn fiber_zero_shot_abort_runs_lifo_defers_and_reuses_pool_without_leaks() {
    fiber_pool_clear();
    let before_gc_fibers = karte_gc::active_fiber_stack_count();

    // 验证 LIFO defer 顺序
    let order = Rc::new(RefCell::new(Vec::<i32>::new()));
    {
        let o1 = Rc::clone(&order);
        let o2 = Rc::clone(&order);
        let mut cont = OneShotContinuation::new_closure(
            move || {
                defer_on_current_fiber(move || o1.borrow_mut().push(1)).unwrap();
                defer_on_current_fiber(move || o2.borrow_mut().push(2)).unwrap();
                let _ = suspend_current(42, 0).unwrap();
                999 // 0-shot abort 永远不会执行到这里
            },
            None,
        )
        .unwrap();

        assert!(matches!(
            cont.enter().unwrap(),
            FiberStep::Suspended { tag: 42, .. }
        ));
        assert_eq!(karte_gc::active_fiber_stack_count(), before_gc_fibers + 1);

        // 0-shot abort
        cont.abort();
        assert_eq!(cont.state(), ContinuationState::Aborted);
        assert_eq!(*order.borrow(), vec![2, 1], "defers must execute in LIFO order");
        assert_eq!(karte_gc::active_fiber_stack_count(), before_gc_fibers);
        assert_eq!(fiber_pool_cached_count(), 1);
    }

    // 压力测试：1000 次 create/suspend/abort 循环，确认 FiberPool 复用且无 GC 扫描器泄漏
    let cleanup_count = Rc::new(RefCell::new(0usize));
    for i in 0..1000 {
        let cc = Rc::clone(&cleanup_count);
        let mut cont = OneShotContinuation::new_closure(
            move || {
                defer_on_current_fiber(move || *cc.borrow_mut() += 1).unwrap();
                let _ = suspend_current(1, i).unwrap();
                0
            },
            None,
        )
        .unwrap();

        let _ = cont.enter().unwrap();
        if i % 2 == 0 {
            cont.abort();
        } else {
            // 测试直接 Drop（不显式调用 abort）也能运行 defer 并回收栈
            drop(cont);
        }
    }

    assert_eq!(*cleanup_count.borrow(), 1000);
    assert_eq!(karte_gc::active_fiber_stack_count(), before_gc_fibers);
    assert!(
        fiber_pool_cached_count() >= 1 && fiber_pool_cached_count() <= DEFAULT_FIBER_POOL_CAP
    );
}

#[test]
fn fiber_double_resume_is_rejected_with_already_resumed() {
    // 1) 完成后再次 resume -> AlreadyResumed
    let mut cont = OneShotContinuation::new_closure(
        || {
            let v = suspend_current(1, 10).unwrap();
            v + 5
        },
        None,
    )
    .unwrap();

    let token1 = match cont.enter().unwrap() {
        FiberStep::Suspended { token, .. } => token,
        other => panic!("expected Suspended, got {:?}", other),
    };
    assert_eq!(
        cont.resume_with_token(token1, 20).unwrap(),
        FiberStep::Completed(25)
    );
    assert_eq!(cont.resume(99), Err(FiberError::AlreadyResumed));
    assert_eq!(
        cont.resume_with_token(token1, 99),
        Err(FiberError::AlreadyResumed)
    );

    // 2) 中止后再次 resume -> AlreadyResumed
    let mut cont2 = OneShotContinuation::new_closure(
        || {
            let _ = suspend_current(2, 0).unwrap();
            0
        },
        None,
    )
    .unwrap();
    let _ = cont2.enter().unwrap();
    cont2.abort();
    assert_eq!(cont2.resume(1), Err(FiberError::AlreadyResumed));

    // 3) 同一 fiber 两次挂起时，复旧 token1 恢复挂起点 #2 -> AlreadyResumed
    let mut cont3 = OneShotContinuation::new_closure(
        || {
            let a = suspend_current(1, 1).unwrap();
            let b = suspend_current(1, 2).unwrap();
            a + b
        },
        None,
    )
    .unwrap();
    let stale_token = match cont3.enter().unwrap() {
        FiberStep::Suspended { token, .. } => token,
        other => panic!("expected Suspended, got {:?}", other),
    };
    let fresh_token = match cont3.resume_with_token(stale_token, 10).unwrap() {
        FiberStep::Suspended { token, .. } => token,
        other => panic!("expected second Suspended, got {:?}", other),
    };
    assert_eq!(
        cont3.resume_with_token(stale_token, 20),
        Err(FiberError::AlreadyResumed),
        "stale token from first suspension must be rejected"
    );
    assert_eq!(
        cont3.resume_with_token(fresh_token, 20).unwrap(),
        FiberStep::Completed(30)
    );
}

#[test]
#[serial]
fn fiber_gc_scan_safety_while_suspended_and_after_drop() {
    unsafe {
        karte_gc::initialize_gc();
    }
    let before_fibers = karte_gc::active_fiber_stack_count();
    let before_scanners = karte_gc::registered_virtual_stack_count();

    let mut cont = OneShotContinuation::new_closure(
        || {
            // 在 Fiber 内部分配 GC 对象，保存在 Fiber 栈上并写入魔数
            let mut rooted_ptrs = [0u64; 4];
            for (idx, slot) in rooted_ptrs.iter_mut().enumerate() {
                let ptr = ffi::karte_jit_runtime_alloc(64);
                assert_ne!(ptr, 0);
                unsafe {
                    *(ptr as *mut u64) = 0xCAFE_0000u64 + idx as u64;
                }
                *slot = ptr;
            }

            // 挂起：外层会触发多次 GC，此时 Fiber 栈与保存的寄存器被精确扫描
            let delta = suspend_current(55, rooted_ptrs[0] as i64).unwrap();

            // 恢复后校验所有根对象仍可安全读取（且若被 evacuate 也会被更新）
            let mut checksum = 0i64;
            for (idx, &slot) in rooted_ptrs.iter().enumerate() {
                assert_ne!(slot, 0);
                let val = unsafe { *(slot as *const u64) };
                assert_eq!(val, 0xCAFE_0000u64 + idx as u64);
                checksum += (val & 0xFFFF) as i64;
            }
            checksum + delta
        },
        None,
    )
    .unwrap();

    assert_eq!(karte_gc::active_fiber_stack_count(), before_fibers + 1);

    let step = cont.enter().unwrap();
    assert!(matches!(step, FiberStep::Suspended { tag: 55, .. }));

    // Fiber 挂起期间触发多次 GC + 额外分配压力
    for _ in 0..3 {
        let _tmp = ffi::karte_jit_runtime_alloc(256);
        unsafe {
            karte_gc::gc_trigger_collect();
        }
    }

    let done = cont.resume(100).unwrap();
    // 0 + 1 + 2 + 3 + 100 = 106
    assert_eq!(done, FiberStep::Completed(106));

    // Fiber 完成后应已注销 GC 扫描器
    assert_eq!(karte_gc::active_fiber_stack_count(), before_fibers);
    assert_eq!(karte_gc::registered_virtual_stack_count(), before_scanners);

    // 释放 continuation 后再次触发 GC，确保零悬空指针
    drop(cont);
    unsafe {
        karte_gc::gc_trigger_collect();
    }
}

extern "C" fn ffi_test_fiber_entry(arg: i64) -> i64 {
    let x = ffi::karte_rt_fiber_suspend(3, arg * 2);
    let y = ffi::karte_rt_fiber_suspend(4, x + 1);
    arg + x + y
}

#[test]
#[serial]
fn fiber_c_ffi_end_to_end_lifecycle() {
    let before_fibers = karte_gc::active_fiber_stack_count();

    let handle = ffi::karte_rt_fiber_create(ffi_test_fiber_entry as usize as u64, 10, 0);
    assert_ne!(handle, 0);

    assert_eq!(ffi::karte_rt_fiber_enter(handle), FIBER_STATUS_SUSPENDED);
    assert_eq!(ffi::karte_rt_fiber_suspend_tag(handle), 3);
    assert_eq!(ffi::karte_rt_fiber_suspend_payload(handle), 20);

    assert_eq!(
        ffi::karte_rt_fiber_resume(handle, 7),
        FIBER_STATUS_SUSPENDED
    );
    assert_eq!(ffi::karte_rt_fiber_suspend_tag(handle), 4);
    assert_eq!(ffi::karte_rt_fiber_suspend_payload(handle), 8);

    assert_eq!(
        ffi::karte_rt_fiber_resume(handle, 5),
        FIBER_STATUS_COMPLETED
    );
    assert_eq!(ffi::karte_rt_fiber_result(handle), 10 + 7 + 5);

    ffi::karte_rt_fiber_destroy(handle);
    assert_eq!(karte_gc::active_fiber_stack_count(), before_fibers);

    // 测试 FFI 0-shot abort + destroy
    let handle2 = ffi::karte_rt_fiber_create(ffi_test_fiber_entry as usize as u64, 99, 0);
    assert_ne!(handle2, 0);
    assert_eq!(ffi::karte_rt_fiber_enter(handle2), FIBER_STATUS_SUSPENDED);
    ffi::karte_rt_fiber_abort(handle2);
    ffi::karte_rt_fiber_destroy(handle2);
    assert_eq!(karte_gc::active_fiber_stack_count(), before_fibers);
}
