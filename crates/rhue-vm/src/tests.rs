use super::*;
use rhue_bytecode::Instr;

fn proto(code: Vec<Instr>, constants: Vec<Constant>, max_stack: u8) -> Rc<Proto> {
    let spans = vec![Span::new(0, 0); code.len()];
    Rc::new(Proto {
        code,
        constants,
        spans,
        max_stack,
        is_vararg: true,
        ..Proto::default()
    })
}

#[test]
fn runs_hand_written_bytecode() {
    let p = proto(
        vec![
            Instr::asbx(Op::LoadN, 0, 1),
            Instr::abc(Op::AddK, 0, 0, 0),
            Instr::asbx(Op::LoadN, 1, 4),
            Instr::abc(Op::Mul, 0, 0, 1),
            Instr::abc(Op::Return, 0, 1, 0),
        ],
        vec![Constant::Number(2.5)],
        2,
    );
    assert_eq!(Vm::new().execute(&p).unwrap(), vec![Value::Number(14.0)]);
}

// the checked loop raises an error for code that didn't pass the verifier
#[cfg(not(feature = "unsafe-dispatch"))]
#[test]
fn rejects_corrupt_bytecode_without_panicking() {
    let p = proto(vec![Instr(0xff)], vec![], 1);
    assert!(
        Vm::new()
            .execute(&p)
            .unwrap_err()
            .message
            .starts_with("invalid opcode")
    );
    let p = proto(vec![Instr::asbx(Op::LoadN, 0, 1)], vec![], 1);
    assert_eq!(
        Vm::new().execute(&p).unwrap_err().message,
        "fell off the end of the bytecode"
    );
}

// the unchecked one needs verified code, so `load` won't take it
#[cfg(feature = "unsafe-dispatch")]
#[test]
#[should_panic(expected = "invalid opcode")]
fn unsafe_dispatch_refuses_corrupt_bytecode() {
    let code = vec![Instr(0xff), Instr::abc(Op::Return, 0, 1, 0)];
    let _ = Vm::new().execute(&proto(code, vec![], 1));
}

#[cfg(feature = "unsafe-dispatch")]
#[test]
#[should_panic(expected = "doesn't end with RETURN or JMP")]
fn unsafe_dispatch_refuses_code_that_runs_off_the_end() {
    let _ = Vm::new().execute(&proto(vec![Instr::asbx(Op::LoadN, 0, 1)], vec![], 1));
}

#[test]
fn instruction_limit_stops_infinite_loops() {
    let p = proto(vec![Instr::asax(Op::Jmp, -1)], vec![], 0);
    let mut vm = Vm::new();
    vm.set_instruction_limit(Some(1000));
    assert_eq!(
        vm.execute(&p).unwrap_err().message,
        "script exceeded its instruction limit (1000)"
    );
}

#[test]
fn globals_persist_across_executions() {
    let mut vm = Vm::new();
    vm.set_global("answer", Value::Number(42.0));
    let k = vec![Constant::String("answer".into())];
    let p = proto(
        vec![
            Instr::abx(Op::GetGlobal, 0, 0),
            Instr::abc(Op::Return, 0, 1, 0),
        ],
        k,
        1,
    );
    assert_eq!(vm.execute(&p).unwrap(), vec![Value::Number(42.0)]);
    vm.set_global("answer", Value::Nil);
    assert_eq!(vm.execute(&p).unwrap(), vec![Value::Nil]);
}

#[test]
fn natives_are_callable_and_print_is_captured() {
    use std::cell::RefCell;
    let out = Rc::new(RefCell::new(Vec::<String>::new()));
    let mut vm = Vm::new();
    let sink = out.clone();
    vm.set_output(move |line| sink.borrow_mut().push(line.to_string()));
    // print("hi", 1)
    let k = vec![
        Constant::String("print".into()),
        Constant::String("hi".into()),
    ];
    let p = proto(
        vec![
            Instr::abx(Op::GetGlobal, 0, 0),
            Instr::abx(Op::LoadK, 1, 1),
            Instr::asbx(Op::LoadN, 2, 1),
            Instr::abc(Op::Call, 0, 3, 1),
            Instr::abc(Op::Return, 0, 0, 0),
        ],
        k,
        3,
    );
    vm.execute(&p).unwrap();
    assert_eq!(*out.borrow(), ["hi\t1"]);
}

#[test]
fn calling_a_non_function_is_an_error() {
    let p = proto(
        vec![
            Instr::abc(Op::LoadNil, 0, 0, 0),
            Instr::abc(Op::Call, 0, 1, 1),
            Instr::abc(Op::Return, 0, 1, 0),
        ],
        vec![],
        1,
    );
    assert_eq!(
        Vm::new().execute(&p).unwrap_err().message,
        "attempt to call a nil value"
    );
}

#[test]
fn concat_interns_its_result() {
    let mut vm = Vm::new();
    let k = vec![
        Constant::String("ab".into()),
        Constant::String("a".into()),
        Constant::String("b".into()),
    ];
    let p = proto(
        vec![
            Instr::abx(Op::LoadK, 0, 1),
            Instr::abx(Op::LoadK, 1, 2),
            Instr::abc(Op::Concat, 0, 0, 1),
            Instr::abx(Op::LoadK, 1, 0),
            Instr::abc(Op::Return, 0, 2, 0),
        ],
        k,
        2,
    );
    let out = vm.execute(&p).unwrap();
    assert_eq!(
        out[0], out[1],
        "\"a\" .. \"b\" should be the same handle as \"ab\""
    );
}

#[test]
fn builtins_get_fast_paths() {
    let mut vm = Vm::new();
    for name in ["type", "setmetatable", "getmetatable", "rawget", "next"] {
        let f = vm.global(name);
        assert!(fastcall::has_fast_path(&vm, f), "{name}");
    }
    let Value::Table(math) = vm.global("math") else {
        panic!("no math")
    };
    let floor = vm.heap.intern("floor");
    let f = vm.heap.table(math).get_str(floor);
    assert!(fastcall::has_fast_path(&vm, f));
    // natives the host registers, and the rest of the library, don't
    let print = vm.global("print");
    assert!(!fastcall::has_fast_path(&vm, print));
    let user = vm.native("mine", Rc::new(|_, _| Ok(Rets::new())));
    assert!(!fastcall::has_fast_path(&vm, user));
    // `ipairs` hands out an iterator that has one
    let p = proto(
        vec![
            Instr::abx(Op::GetGlobal, 0, 0),
            Instr::abc(Op::NewTable, 1, 0, 0),
            Instr::abc(Op::Call, 0, 2, 4),
            Instr::abc(Op::Return, 0, 1, 0),
        ],
        vec![Constant::String("ipairs".into())],
        4,
    );
    let iter = vm.execute(&p).unwrap()[0];
    assert!(fastcall::has_fast_path(&vm, iter));
}

#[test]
fn pins_are_shared_and_their_allocations_reused() {
    let mut vm = Vm::new();
    let t = vm.heap.alloc_table(Table::default());
    let u = vm.heap.alloc_table(Table::default());
    let count = |vm: &Vm, k| {
        let pins = vm.pins.borrow();
        let k = Some(PinKey::Table(k));
        pins.keys.iter().filter(|&&p| p == k).count()
    };
    let spare = |vm: &Vm| vm.pins.borrow().spare.len();

    let a = vm.pin(Value::Table(t)).unwrap();
    let b = a.clone();
    let c = vm.pin(Value::Table(t)).unwrap();
    assert_eq!(count(&vm, t), 2);
    // b still holds what a did
    drop(a);
    assert_eq!((count(&vm, t), spare(&vm)), (2, 0));
    drop(b);
    assert_eq!((count(&vm, t), spare(&vm)), (1, 1));

    // the spare one comes back for another key
    let d = vm.pin(Value::Table(u)).unwrap();
    assert_eq!((count(&vm, u), spare(&vm)), (1, 0));
    assert_eq!(format!("{d:?}"), format!("Pin({:?})", PinKey::Table(u)));
    drop(c);
    drop(d);
    assert_eq!((count(&vm, t), count(&vm, u), spare(&vm)), (0, 0, 2));

    // unpinned, so the collector takes them
    let before = vm.heap_stats().tables;
    vm.collect_garbage();
    assert_eq!(vm.heap_stats().tables, before - 2);
}

#[test]
fn collected_closures_leave_their_parts() {
    use heap::Upvalue::Closed;
    let mut vm = Vm::new();
    let code = proto(vec![Instr::abc(Op::Return, 0, 1, 0)], vec![], 1);
    let make = |vm: &mut Vm, upvalues: Rc<[UpvalRef]>| {
        let tree = Rc::new(Constants::default());
        let c = vm.heap.spare_closures.closure(LuaClosure {
            proto: code.clone(),
            upvalues,
            constants: tree.values.clone(),
            tree,
            env: None,
            main: false,
        });
        vm.heap.alloc_function(Function::Lua(c))
    };
    let cell = |n| Rc::new(Cell::new(Closed(Value::Number(n))));

    let shared = cell(1.0);
    make(&mut vm, Rc::from([shared.clone(), cell(2.0)]));
    make(
        &mut vm,
        Rc::from([cell(0.0), cell(0.0), cell(0.0), cell(0.0), cell(0.0)]),
    );
    make(&mut vm, Rc::from([]));
    vm.collect_garbage();
    // five's too many to keep and none is nothing to keep
    assert_eq!(vm.heap.spare_closures.kept(), ([0, 1, 0, 0], 3));
    // and the empty ones let go of the code
    assert_eq!(Rc::strong_count(&code), 1);

    // a cell something else still has gets replaced, not written to
    let mut list = vm.heap.spare_closures.list(2).unwrap();
    let old = Rc::as_ptr(&list[1]);
    for (slot, n) in Rc::get_mut(&mut list).unwrap().iter_mut().zip([8.0, 9.0]) {
        closures::reuse_cell(slot, Closed(Value::Number(n)));
    }
    assert_eq!(shared.get(), Closed(Value::Number(1.0)));
    assert_eq!(list[0].get(), Closed(Value::Number(8.0)));
    assert_eq!(list[1].get(), Closed(Value::Number(9.0)));
    assert_eq!(Rc::as_ptr(&list[1]), old);

    // one that's still in use somewhere (a call that outlived a reload) stays whole
    let f = make(&mut vm, list);
    assert_eq!(vm.heap.spare_closures.kept(), ([0; 4], 2));
    let Function::Lua(running) = vm.heap.function(f) else {
        unreachable!()
    };
    let running = running.clone();
    vm.collect_garbage();
    assert_eq!(vm.heap.spare_closures.kept(), ([0; 4], 2));
    assert_eq!(running.upvalues[0].get(), Closed(Value::Number(8.0)));

    // there's a limit
    for _ in 0..5000 {
        make(
            &mut vm,
            Rc::from([cell(0.0), cell(0.0), cell(0.0), cell(0.0)]),
        );
    }
    vm.collect_garbage();
    assert_eq!(vm.heap.spare_closures.kept(), ([0, 0, 0, 1024], 4096));
}

#[test]
fn pins_outlive_their_vm() {
    let mut vm = Vm::new();
    let t = vm.heap.alloc_table(Table::default());
    let pin = vm.pin(Value::Table(t)).unwrap();
    drop(vm);
    assert!(pin.vm_id() > 0);
    drop(pin);
}

#[test]
fn pin_slots_get_reused() {
    let mut vm = Vm::new();
    let t = vm.heap.alloc_table(Table::default());
    let n = SPARE_PINS + 40;
    // more than the spares can hold, so the rest give their slots back
    for _ in 0..3 {
        let pins: Vec<_> = (0..n).map(|_| vm.pin(Value::Table(t)).unwrap()).collect();
        assert_eq!(vm.pins.borrow().keys.iter().flatten().count(), n);
        drop(pins);
        let pins = vm.pins.borrow();
        assert_eq!(pins.keys.iter().flatten().count(), 0);
        assert_eq!((pins.keys.len(), pins.spare.len()), (n, SPARE_PINS));
        assert_eq!(pins.free.len(), n - SPARE_PINS);
    }
}

#[cfg(feature = "unsafe-dispatch")]
fn returns_one() -> Rc<Proto> {
    let code = vec![
        Instr::asbx(Op::LoadN, 0, 1),
        Instr::abc(Op::Return, 0, 1, 0),
    ];
    proto(code, vec![], 1)
}

#[cfg(feature = "unsafe-dispatch")]
#[test]
fn a_checked_chunk_cant_be_edited_in_place() {
    let mut p = returns_one();
    assert!(Rc::get_mut(&mut p).is_some());
    let mut vm = Vm::new();
    vm.execute(&p).unwrap();
    vm.execute(&p).unwrap();
    assert_eq!(vm.checked.len(), 1);
    vm.collect_garbage();
    // only the VM's weak reference is left
    assert_eq!(Rc::strong_count(&p), 1);
    assert!(Rc::get_mut(&mut p).is_none());
}

// `make_mut` moves it when only a `Weak` is in the way, `verified` flag and all
#[cfg(feature = "unsafe-dispatch")]
#[test]
#[should_panic(expected = "invalid opcode")]
fn an_edited_chunk_gets_checked_again() {
    let mut p = returns_one();
    rhue_bytecode::verify_once(&p).unwrap();
    let mut vm = Vm::new();
    vm.execute(&p).unwrap();
    vm.collect_garbage();
    assert_eq!(Rc::strong_count(&p), 1);
    Rc::make_mut(&mut p).code[0] = Instr(0xff);
    assert!(p.verified.get());
    let _ = vm.execute(&p);
}

#[cfg(feature = "unsafe-dispatch")]
#[test]
fn dropped_chunks_get_forgotten() {
    let mut vm = Vm::new();
    for _ in 0..1000 {
        vm.execute(&returns_one()).unwrap();
        vm.collect_garbage();
    }
    assert!(vm.checked.len() <= 65, "{}", vm.checked.len());
}

// there's a separate loop for when a hook is set, so one that comes or goes in
// the middle of a script has to switch over
#[test]
fn a_native_can_set_and_clear_the_hook_mid_script() {
    let seen = Rc::new(std::cell::Cell::new(0));
    let mut vm = Vm::new();
    let count = seen.clone();
    vm.register_native(
        "hook",
        Rc::new(move |ctx, _| {
            let count = count.clone();
            let hook: DebugHook = Box::new(move |_, _| {
                count.set(count.get() + 1);
                Ok(())
            });
            ctx.vm()
                .set_debug_hook(HookMask::new().ret(true), Some(hook));
            Ok(Rets::new())
        }),
    );
    vm.register_native(
        "unhook",
        Rc::new(|ctx, _| {
            ctx.vm().set_debug_hook(HookMask::default(), None);
            Ok(Rets::new())
        }),
    );
    let calls = |names: &[&str]| {
        let mut code = Vec::new();
        for i in 0..u16::try_from(names.len()).unwrap() {
            code.push(Instr::abx(Op::GetGlobal, 0, i));
            code.push(Instr::abc(Op::Call, 0, 1, 1));
        }
        code.push(Instr::asbx(Op::LoadN, 0, 7));
        code.push(Instr::abc(Op::Return, 0, 1, 0));
        let names = names.iter().map(|&n| Constant::String(n.into())).collect();
        proto(code, names, 2)
    };
    let mut run = |names: &[&str]| {
        assert_eq!(vm.execute(&calls(names)).unwrap(), [Value::Number(7.0)]);
        seen.replace(0)
    };
    assert_eq!(run(&["hook"]), 1);
    // still set from last time
    assert_eq!(run(&[]), 1);
    assert_eq!(run(&["unhook"]), 0);
    assert_eq!(run(&["hook", "unhook"]), 0);
    assert_eq!(run(&["hook", "unhook", "hook"]), 1);
}

/// Leaves `n` spare frames in `frames`, all running `cl`.
fn add_spares(frames: &mut Frames, n: usize, callee: FnRef, cl: &Rc<LuaClosure>) {
    let made: Vec<Frame> = (0..n).map(|_| frames.take(callee, cl)).collect();
    for f in made {
        frames.keep(f);
    }
}

#[test]
fn spare_frames_get_reused_blank() {
    let mut vm = Vm::new();
    let cl = vm.placeholder.clone();
    let callee = vm.heap.alloc_function(Function::Lua(cl.clone()));
    let mut frames = Frames::default();
    let mut f = frames.take(callee, &cl);
    let new = frames.take(callee, &cl);
    frames.enter(&mut f, new);
    assert_eq!((frames.len(), frames.spares()), (1, 0));
    f.protected = true;
    f.xpcall = true;
    f.after = After::Cond(true);
    f.call_reported = true;
    f.varargs = Some(Box::new(vec![Value::Nil].into()));
    f.trail = Some(Box::default());
    let used: *const FrameData = &*f;
    frames.leave(&mut f);
    assert_eq!((frames.len(), frames.spares()), (0, 1));
    // the same one again, with nothing left on it
    let next = frames.next_for(callee, &cl);
    assert!(std::ptr::eq(used, &**next));
    assert!(!next.protected && !next.xpcall && !next.call_reported);
    assert!(next.after == After::Nothing);
    assert!(next.varargs.is_none() && next.trail.is_none());
}

#[test]
fn collecting_drops_spare_frames() {
    let mut vm = Vm::new();
    let cl = Rc::new(LuaClosure {
        proto: vm.placeholder.proto.clone(),
        upvalues: Rc::from(Vec::new()),
        constants: Rc::from(Vec::new()),
        tree: Rc::default(),
        env: None,
        main: false,
    });
    let callee = vm
        .heap
        .alloc_function(Function::Lua(vm.placeholder.clone()));
    add_spares(&mut vm.frames, 3, callee, &cl);
    // a thread waiting in `coroutine.resume` doesn't get to drop its own
    let Value::Thread(waiting) = vm.new_thread(Value::Nil) else {
        unreachable!()
    };
    let state = vm.heap.thread_state_mut(waiting);
    add_spares(&mut state.frames, 3, callee, &cl);
    vm.resumers.push(waiting);
    assert_eq!(Rc::strong_count(&cl), 7);
    vm.collect(None);
    assert_eq!(Rc::strong_count(&cl), 1);

    // one that yields does
    let mut frames = Frames::default();
    add_spares(&mut frames, 20, callee, &cl);
    frames.trim_spares(&vm.placeholder);
    assert!(frames.spares() <= 4);
    assert_eq!(Rc::strong_count(&cl), 1);
}
