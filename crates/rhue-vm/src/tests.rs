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
    let count = |vm: &Vm, k| vm.pins.borrow().counts.get(&PinKey::Table(k)).copied();
    let spare = |vm: &Vm| vm.pins.borrow().spare.len();

    let a = vm.pin(Value::Table(t)).unwrap();
    let b = a.clone();
    let c = vm.pin(Value::Table(t)).unwrap();
    assert_eq!(count(&vm, t), Some(2));
    // b still holds what a did
    drop(a);
    assert_eq!((count(&vm, t), spare(&vm)), (Some(2), 0));
    drop(b);
    assert_eq!((count(&vm, t), spare(&vm)), (Some(1), 1));

    // the spare one comes back for another key
    let d = vm.pin(Value::Table(u)).unwrap();
    assert_eq!((count(&vm, u), spare(&vm)), (Some(1), 0));
    assert_eq!(format!("{d:?}"), format!("Pin({:?})", PinKey::Table(u)));
    drop(c);
    drop(d);
    assert_eq!((count(&vm, t), count(&vm, u), spare(&vm)), (None, None, 2));

    // unpinned, so the collector takes them
    let before = vm.heap_stats().tables;
    vm.collect_garbage();
    assert_eq!(vm.heap_stats().tables, before - 2);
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
