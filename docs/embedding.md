# Embedding

Everything about running Rhue inside a Rust program: registering functions and types, limits, pausing scripts, async hosts, hot reload, environments, serde and saved chunks. The API docs on [docs.rs](https://docs.rs/rhue) have the rest.

```rust
use rhue::{Context, Engine, Function, ScriptError, UserData, Variadic};

#[derive(UserData, Clone)]
struct Player {
    name: String,
    hp: f64,
    #[rhue(readonly)]
    level: u32,
}

let mut engine = Engine::new();

// typed signatures, arguments get checked and converted
engine.register("add", |a: f64, b: f64| a + b);
engine.register("sum", |xs: Variadic<f64>| xs.iter().sum::<f64>());
engine.register("half", |n: i64| -> Result<i64, String> {
    if n % 2 == 0 { Ok(n / 2) } else { Err(format!("{n} is odd")) } // Err = script error
});
// take `&mut Context` first to call back into scripts
engine.register("twice", |cx: &mut Context, f: Function, x: f64| -> Result<f64, ScriptError> {
    let once: f64 = cx.call(&f, x)?;
    cx.call(&f, once)
});

// Rust types as script objects
engine
    .register_type::<Player>()
    .function("new", |name: String| Player { name, hp: 100.0, level: 1 })
    .constant("MAX_LEVEL", 99) // Player.MAX_LEVEL
    .method("heal", |p: &mut Player, amount: f64| p.hp += amount);

engine.eval(r#"
    hero = Player.new("Aalto")
    hero:heal(25)
    hero.name ..= "!"
    function on_tick(dt) return twice(function(x) return x * 2 end, dt) end
"#)?;

let quadrupled: f64 = engine.call_global("on_tick", 1.5)?; // 6
let hero: Player = engine.get("hero")?;                     // a copy; Ud<Player> for the live object
```

Wrong argument types turn into script errors like `invalid argument #1 to 'add' (number expected, got string)`. `cargo run -p rhue --example embed` has a fuller version.

A `String` argument is a copy of the script's string, one allocation every call. Take `Rc<str>` instead and you get the string the script already has (it derefs to `&str`). On a loop of 2M calls that was about 20ns on top of a call with no argument, against 100ns for a short `String` and 160ns for a 200 character one, so it's worth it for anything called per frame. There's no `&str`, it'd need a lifetime through the conversion traits and would only save a refcount bump on top of `Rc<str>`.

A method that takes `&mut Player` has the player to itself while it runs, so a callback it calls that touches the same player gets `Player is already in use`. One that only reads it can take `&Player` instead, and then callbacks can read it too.

```rust
engine.register_type::<Player>()
    .method("each_turn", |cx: &mut Context, p: &Player, f: Function| -> Result<(), ScriptError> {
        cx.call::<()>(&f, p.hp) // f can read p.hp, call other &Player methods, and so on
    });
```

```rust
use rhue::{Engine, Value};

let mut engine = Engine::new();
engine.set_global("name", "Aalto");
engine.set_instruction_limit(Some(1_000_000)); // stop runaway scripts
engine.set_memory_limit(Some(64 << 20));       // and runaway allocation (64 MB)
engine.set_max_call_depth(200);                // and runaway recursion (10,000 by default)
engine.on_print(|line| eprintln!("[script] {line}")); // route `print`

let values = engine.eval(r#"
    local function counter()
        local n = 0
        return function() n += 1 return n end
    end
    local next = counter()
    next() next()
    print("about to return")
    return next(), "hello, " .. name
"#)?;
assert_eq!(values, [Value::Number(3.0), Value::from("hello, Aalto")]);

match engine.eval_expr("1 + true") {
    Err(e) => eprint!("{}", e.render(true)), // ariadne-rendered, with source and traceback
    Ok(v) => println!("{v}"),
}
```

For an output panel that links to each line, `e.traceback()` has the same stack as data: a `StackFrame` per frame (`function`, `source`, `line`), innermost first. It's every frame, where `render` collapses deep recursion into one line, and it's empty for errors that never got to run. A `ScriptError` out of `cx.call` or `cx.resume` has `traceback()` too, its message doesn't say where it happened.

Globals stick around between `eval`s on the same engine, locals don't. Anything handed back to Rust is pinned, so the GC leaves it alone while you're holding it.

The collector runs on its own whenever the heap doubles, which can land in the middle of a frame. A game that would rather pick the moment can `engine.set_auto_gc(false)` and call `engine.gc()` between frames. A script's `collectgarbage()` still collects, and so does going over the memory limit, but a big string or table that wouldn't fit next to the garbage gets refused, so with a limit, collect often enough to leave room.

Or skip the pause altogether: `engine.set_incremental_gc(true)` makes the collector do a little at a time between instructions as scripts allocate, instead of all of it at once. The longest stop left is the end of marking, and that goes with the stacks, globals and whatever changed during the cycle, not with how big the heap is. On a heap of 300k live tables (`cargo run --release -p rhue --example gc_pause`) the slowest frame went from 30 to 60ms down to 5 to 7. With auto collection off, `engine.gc_step(kb)` does one slice by hand, say once a frame, and returns true when that finished a cycle. Scripts get `collectgarbage("step")` for the same thing.

`constant` puts a value in the table named after the type, next to `new`. It's on `define_class` and `vector()` builders too, and the value can be anything that converts, one of your own types included. Assigning to one is a type error, but a script that isn't checked can still do it.

## Vector members

`vector` is a plain value, not userdata, but a host can still give it members. Scripts written against an engine with `Vector3.new` and `v.Magnitude` then run as they are:

```rust
engine.vector()
    .property("Magnitude", |v: [f32; 3]| (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt())
    .method("Dot", |a: [f32; 3], b: [f32; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2])
    .constructor("Vector3") // Vector3.new(x, y, z?), Vector3.zero, Vector3.one
    .function("Vector3", "fromX", |x: f32| [x, 0.0, 0.0])
    .constant("Vector3", "xAxis", [1.0, 0.0, 0.0]);
```

Methods take the vector first. The checker gets all of it, so strict scripts can use them. `x`, `y`, `z` and the capitals always win, and reading them costs what it did before, the members only get looked at when the name isn't a component.

## Class trees

`register_type` is one Rust type, one script class. Coming from 2.x with a wrapper type per class, [migrating.md](migrating.md) goes through moving over. A host whose objects all sit behind one handle type, with a tree of classes on top (a `Box` is a `Shape` is a `Node`), uses `define_class` instead. Members get `&Handle`, there's no `RefCell`, so a member that calls back into a script that touches the same object just works. [reflection-hosts.md](reflection-hosts.md) puts all of this together for a host that reads its classes from data.

```rust
let node = engine.define_class::<Handle>("Node")
    .property("Name", |h: &Handle| h.name(), |h: &Handle, v: String| h.set_name(v))
    .finish();
let shape = engine.define_class::<Handle>("Shape")
    .parent(&node)
    .method("Grow", |h: &Handle, by: f64| h.grow(by))
    .finish();
engine.set_global("thing", engine.context().create_object(&shape, handle));
```

A child has everything its parent has, and the checker takes a `Shape` wherever a `Node` goes. `typeof(thing)` is the root's name, `"Node"`, and `tostring` shows the class's own. `engine.extend_class(&node)` adds members later, and the classes under it get them too.

`getter_with` and `setter_with` take the `Context` too and return a `Result`, so a setter can refuse a value or fire a changed signal, and an `Err` raises in the script at the read or write.

```rust
engine.extend_class(&node)
    .setter_with("Size", |cx: &mut Context, h: &Handle, v: f64| {
        if v < 0.0 {
            return Err(ScriptError::new("Size can't be negative"));
        }
        h.set_size(v);
        h.fire_changed(cx, "Size")
    });
```

A host that registers its classes from its own reflection data can't write a closure per Rust type, so `getter_dyn`, `setter_dyn`, `property_dyn` and `method_dyn` take the script type as a string and work in `Value`s. They return an `Err` when the type string doesn't parse.

```rust
let mut class = engine.define_class::<Handle>(&info.name);
for prop in &info.props {
    class.getter_dyn(&prop.name, &prop.ty, read(prop))?;
    if prop.writable {
        class.setter_dyn(&prop.name, &prop.ty, write(prop))?;
    }
}
class.method_dyn("FindFirstChild", "(Node, string, boolean?) -> Node?", find_first_child)?;
```

For names that aren't members, like a child found by name (`world.Box`), a class gets an index hook. Members always win, so a hook can't hide a property, and `Ok(None)` errors the same as if there were no hook. Classes under it use the nearest one up. It's only for reads, writing a name that isn't a property still errors.

```rust
engine.extend_class(&node).index(|cx: &mut Context, h: &Handle, name: &str| {
    Ok(h.find_child(name).map(|c| cx.create_object(&node_class, c)))
});
engine.declare_index("Node", "Node")?; // so strict scripts know world.Box is a Node
```

`create_object` makes a new script object every time. When the same host object can come back more than once (a child found by name, a handler's argument), use `cx.object(&class, id, || handle)` instead. It gives back the object scripts already have for that `u64` id, so `==` and table keys work, and only calls the closure when there isn't one. Ids are per class tree. Nothing on the host side keeps the object alive, so once no script holds it, it gets collected and the next call makes a fresh one. A weak-keyed table entry for it goes too, even if the host still has the thing.

## Operators

Value types want math. `.operator` works on `register_type` and on `define_class`:

```rust
use rhue::Operator;

engine.register_type::<Vec2>()
    .operator(Operator::Add, |a: Vec2, b: Vec2| Vec2::new(a.x + b.x, a.y + b.y))
    .operator(Operator::Mul, |a: Vec2, b: Vec2| Vec2::new(a.x * b.x, a.y * b.y))
    .operator(Operator::Mul, |a: Vec2, n: f64| Vec2::new(a.x * n, a.y * n))
    .operator(Operator::Mul, |n: f64, a: Vec2| Vec2::new(a.x * n, a.y * n))
    .operator(Operator::Eq, |a: Vec2, b: Vec2| a == b)
    .operator(Operator::ToString, |a: Vec2| format!("{}, {}", a.x, a.y));
```

The same operator given twice is overloaded, and the operands' types pick one, the same way at run time and in the checker. It works like a metatable, so the left operand's handler goes first and then the right's: `2 * v` reaches `v`'s `__mul` as `(2, v)` and needs that `(f64, Vec2)` overload. There's arithmetic, `Unm`, `Concat`, `Len`, `Eq`, `Lt`, `Le`, `ToString` (which `print` and `` `{v}` `` use too), `Call` and `Iter`. A child class has its parent's, and its own go first.

`==` only reaches `Eq` for two different objects. The same object is always equal to itself, so objects from `cx.object` keep their identity no matter what `Eq` says. Table keys stay on identity too, like in Luau, so two equal `Vec2`s are still two keys.

Scripts can't change any of this, `getmetatable(v)` gives `"The metatable is locked"`.

## Definitions files

`rhue --check` and `rhue-lsp` don't have your host, so they don't know `Node` or `world`. Write what the engine knows out as a `.d.rhue` file and they will:

```rust
std::fs::write("host.d.rhue", engine.definitions())?;
```

It's Luau's declaration syntax, sorted by name so it diffs cleanly, and nothing has to run first:

```lua
type Signal<T...> = {
    Connect: (any, (T...) -> ()) -> Connection,
}

declare class Node
    read ClassName: string
    Name: string
    function FindFirstChild(self, arg1: string): Node?
    [string]: Node
end

declare class Shape extends Node
    read Touched: Signal<Shape>
end

declare world: Node
```

Types don't keep parameter names, so they come out as `arg1`, `arg2` and so on. Hand-written files can name them. Aliases only come along if they came from a loaded file, a host declaring things from Rust doesn't have any. Members you gave `vector` come out as a `declare class vector` with only yours in it, and a built-in you declared with another type (your own `require`, say) comes along too. `engine.load_definitions(name, source)` reads one in (types only, nothing exists at run time), and scripts can name its aliases.

To keep a checked-in file from going stale, check it in a test:

```rust
let missing = engine.check_definitions("host.d.rhue", include_str!("host.d.rhue"))?;
assert!(missing.is_empty(), "host.d.rhue has things the host doesn't: {missing:?}");
```

That compares names (classes, parents, members, operators, which properties can be set, index hooks, globals), not types.

Operators go in as Luau writes them, `function __add(self, arg1: Vec2): Vec2`, one line an overload. One with the object second skips `self` and names everything: `function __mul(arg1: number, arg2: Vec2): Vec2`.

A method that takes a class's name gets `@class(param)` in a file, or `declare_class_param` from Rust (the argument counts from 0 after the object):

```rust
engine.declare_class_param("Node", "IsA", 0)?;
engine.declare_class_param("Node", "FindFirstChildOfClass", 0)?;
engine.declare_global_class_param("Instance.new", 0)?;
```

Then a string literal there means that class to the checker. `world:FindFirstChildOfClass("Box")` is a `Box?`, `Instance.new("Box")` is a `Box`, and `if n:IsA("Box") then` makes `n` a `Box` inside. In a file a global one is `@class(name) declare function Instance.new(name: string): Node`, and a dotted name adds a field to that global table. A literal that isn't a class is an error in strict scripts, and a string that isn't a literal just gets the declared type.

Something you'd rather scripts stopped using gets `@deprecated`, with what to use instead if there's a replacement. It goes on a global, a `declare function` or a class member:

```lua
@deprecated("task.wait") declare function wait(n: number?): number

declare class Node
    function Destroy(self): ()
    @deprecated("Destroy") function Remove(self): ()
end
```

Scripts still get to use it, they just get a `deprecated` [lint](#lints) with a fix that swaps the name. Reading and writing a property both count.

Classes declared from Rust do it on the builder, after the member's there:

```rust
engine
    .define_class::<Part>("BodyGyro")
    .property("MaxTorque", get_torque, set_torque)
    .property("maxTorque", get_torque, set_torque)
    .deprecated("maxTorque", Some("MaxTorque"));
engine.deprecate_global("wait", Some("task.wait"));
```

`register_type` builders have `deprecated` too. A parent's deprecated member is deprecated on its children, and `engine.definitions()` writes all of it out as `@deprecated`.

## Tasks

A native can pause a script by returning `ScriptError::yield_with(values)`. The host gets the values, and whatever it passes to `resume` becomes the call's result. Scripts stay straight-line code and the host decides when they move on (a dialog waiting on the player, a request waiting on the network).

```rust
use rhue::{Engine, ScriptError, TaskState, Value};

engine.register("ask", |question: String| -> Result<String, ScriptError> {
    Err(ScriptError::yield_with(vec![Value::from(question)])) // stop here
});
let mut dialog = engine.spawn("npc.rhue", r#"
    local name = ask("What's your name?")
    return "Nice to meet you, " .. name
"#)?;
// dialog.state() == Suspended(["What's your name?"])
engine.resume(&mut dialog, vec![Value::from("Aalto")])?;
// dialog.state() == Finished(["Nice to meet you, Aalto"])
```

If whatever it was waiting on fails, `resume_error` makes the call raise instead. A `pcall` around it gets `false, err` and the script carries on, otherwise the task dies and you get the error back. A string gets the position of the call, like `error("msg")` there would.

```rust
let mut load = engine.spawn("load.rhue", r#"
    local ok, err = pcall(fetch, "/save")
    if not ok then print("couldn't load: " .. err) end
"#)?;
engine.resume_error(&mut load, "not found")?; // couldn't load: load.rhue:2: not found
```

A native that calls a script function with `cx.call` can't let that function wait, the call runs nested inside the native and there's no pausing halfway through Rust. Return `ScriptError::call_then` instead and Rhue makes the call for you, as if the script had made it, then hands the results to your closure. Whatever that returns is what the native returns. The callback can `task.wait`, yield or hit an async native, and an error in it goes up through the native like any other, so `pcall` still catches it.

```rust
use rhue::{Function, ScriptError, Value, Variadic};

// fires a handler and hands back what it returned, even if the handler waits first
engine.register("invoke", |handler: Function, args: Variadic<Value>| -> Result<(), ScriptError> {
    Err(ScriptError::call_then(&handler, args.0, |_cx, results| Variadic(results)))
});
```

The closure can return another `call_then`, so firing a list of handlers one after another is a chain of them. Outside a coroutine, or when the native got called by another native, it still works, the callback just can't yield there.

To stop a thread for good, `cx.kill_thread(&thread)` works on it in any state, and scripts can't `pcall` their way out of it. A suspended one dies on the spot, without running any more of its code. That goes for its `coroutine.finally` callbacks too, use `cx.close_thread(&thread)` if those should run. One that's running, or waiting on a coroutine it resumed, keeps going until its next call, loop back-edge or pause, or until it returns, since plain instructions don't check for it. So a native killing its own thread should return `ScriptError::killed()`, or the rest of the script runs up to that point. Whoever resumed it sees it as dead: `coroutine.resume` gives `false, "thread killed"`, and the host gets an error where `is_killed()` is `true`. `cx.cancel_thread` is the polite one, the thread keeps going and dies the next time it waits. `cx.thread_end(&thread)` says how a dead one went (finished, failed, killed or cancelled).

```rust
// the script's been disabled, stop whatever it was doing
engine.context().kill_thread(task.thread());
```

`engine.open_tasks()` adds Roblox's `task` library (`wait`, `delay`, `spawn`, `defer`, `cancel`). Time only moves when you call `engine.step(dt)`, and one task erroring doesn't take the rest down with it.

```rust
engine.open_tasks();
engine.spawn("blink.rhue", r#"
    while true do
        light.on = not light.on
        task.wait(0.5)
    end
"#)?;
loop {
    for error in engine.step(frame_time) {
        eprint!("{}", error.render(true));
    }
}
```

With an instruction limit, a task that runs out normally dies. `engine.set_pause_on_budget(true)` makes it pause instead, so one long script gets spread over a few frames. Its state says `Paused`, and the next `resume` (or `step`, which picks up paused tasks first) carries on from the exact instruction it stopped at, with a fresh budget. Anything you pass to that resume gets dropped since there's no call for it to go to. It pauses inside a coroutine the task resumed too, and the script can't tell. Only tasks pause: code outside one, or inside a native's callback (a `table.sort` comparator, say), still dies when it runs out, and scripts can't `coroutine.resume` a task you've paused.

```rust
engine.set_instruction_limit(Some(50_000));
engine.set_pause_on_budget(true);
let mut gen = engine.spawn("worldgen.rhue", source)?;
while gen.state() == TaskState::Paused {
    engine.resume(&mut gen, vec![])?; // once a frame
}
```

A debug hook can do the same with `dbg.park()`, which is how a debugger stops on a breakpoint without blocking the host. The task stops right where the hook fired, and resuming it carries on without calling the hook for that spot again. Inside a `coroutine.wrap` or `coroutine.resume` the whole task stops, and you still resume the task, not the coroutine. `dbg.stack()` there has the coroutine's frames and then the ones that resumed it, all the way out to the task. `park` returns `Err` saying why when it can't (outside a task, or inside a native's callback).

## Async hosts

If your host is async, register async functions with `register_async` and run scripts with `eval_async`. The script calls the function like normal and just sits there until the future's done, without blocking anything.

```rust
engine.register_async("fetch", |url: String| async move {
    let res = reqwest::get(url).await.map_err(|e| e.to_string())?;
    res.text().await.map_err(|e| e.to_string())
});
engine.set_sleep(tokio::time::sleep); // lets task.wait run on real time

let page = engine.eval_async(r#"return fetch("https://example.com")"#).await?;
```

An `Err` from the future gets raised where the script called it, so `pcall` works on it. `task.spawn` a few calls and they all wait at once, and `run_until_idle` finishes off whatever's left after the main script's done.

Any runtime works, but the futures aren't `Send`, so on tokio use a current-thread runtime or a `LocalSet`. Dropping the `eval_async` future (like with a tokio timeout) cancels the script too.

`engine.interrupt_handle()` stops a script from somewhere else with an error `pcall` can't catch. A script stuck in a loop is hogging its thread, so on a single-threaded runtime the interrupt has to come from another thread. It only gets checked when the instruction budget refills, so it costs basically nothing.

The standard library counts against the instruction limit too when a call does a lot of work (patterns, big strings, tables and buffers), so a pattern that backtracks forever or a huge `table.move` gets stopped the same way a loop does. Your own natives can do the same with `cx.charge(n)` when they do a lot of work in one call.

Compiling doesn't count against it, there's no script running yet. Type checking has its own limit that grows with the size of the source, and code that goes over it fails to compile with "This code is too complex to type-check". So if scripts come from players, cap how long they can be.

## WebAssembly

Rhue builds for `wasm32-unknown-unknown`, there's just no clock there. `os.time`, `os.clock` and the `task` timers error until you give the engine one:

```rust
engine.set_clock(|| Duration::from_secs_f64(js_sys::Date::now() / 1000.0));
```

It takes the time since the Unix epoch, and works anywhere else too if you want scripts on a fake clock.

## Hot reload

`reload_module` swaps a module over to new source while everything keeps running. Functions in it change in place, so anything already holding one (a callback you stored, a field another module copied) runs the new code from its next call. The module's tables stay the same tables and keep their values, and locals its functions capture keep theirs, so state carries over. A broken edit comes back as an `Err` and the old code keeps going.

```rust
engine.set_module_loader(|name| std::fs::read_to_string(format!("scripts/{name}.rhue")).ok());
engine.eval("npc = require('npc')")?;

// later, when scripts/npc.rhue changes
for name in engine.loaded_modules() {
    if changed(&name) {
        engine.reload(&name)?; // asks the loader again
    }
}
```

A call that's already running finishes on the old code, and closures the old code built at runtime keep theirs until something builds them again. `rhue-dap` does this for you, save a module mid-session and it reloads. `cargo run -p rhue --example hot_reload` has the whole loop.

The built-in `require` runs the module again for that. If yours isn't the built-in one, `forget_module(name)` only drops the type the checker had for it, and the next chunk that requires it asks the loader again. `add_module` with a new source does that on its own.

## Require paths

Some hosts don't require by name, scripts pass the module itself, `require(script.Parent.Gun)`. The checker has no idea what that is, so it asks you. `set_module_path_resolver` gets the requiring chunk's name and the names along the path, and hands back a module name (the same names `add_module` and the loader use), or `None` and it's `any`.

```rust
engine.set_module_path_resolver(|from, path| match path {
    ["script", "Parent", name] => Some(sibling_of(from, name)),
    _ => None,
});
```

`:WaitForChild("X")` and `:FindFirstChild("X")` count as steps. A path starts at a global, or at a local that's only ever set to a path, so `local util = script:FindFirstChild("Util")` then `require(util)` still asks you about `script.Util`, and `assert(script.Parent)` is the same path as `script.Parent`. A local that gets reassigned is just `any`.

That's the type side. For running it, `set_module_value_resolver` gets whatever value got passed to `require` (strings still mean names) and hands back the module name, or `None` and the script gets an error. The name goes through `add_module`, the loader and the cache same as `require("Gun")`, so a module runs once per engine however it's reached.

```rust
engine.set_module_value_resolver(|v| match v {
    Value::UserData(u) => u.handle::<Instance>().and_then(|i| module_name_of(&i)),
    _ => None,
});
```

Setting it also lets the checker take any value as `require`'s argument. If you want a cache per object instead of per name, register your own `require` over the built-in one.

## What's at a path

`script.Parent` is a `Node?` to the checker, since that's what `Parent` is declared as. If you've got the tree right there and know it's a `Part`, say so:

```rust
engine.set_path_type_resolver(|chunk, path| type_at(chunk, path)); // ["script", "Parent"] -> Some("Part")
```

Same paths as the require one, plus the global itself (`["script"]`). What you return replaces the declared type, so `script.Parent.Anchored = true` works in `--!strict` without an `IsA`, and a typo in it is an error. `None` keeps the declared type. You only get asked where an object could be, once per path.

If you can tell a child isn't there (the parent's in your tree and has nothing by that name), `set_path_lookup` is the same thing with a third answer:

```rust
engine.set_path_lookup(|chunk, path| match lookup(chunk, path) {
    Found(class) => PathType::Type(class),
    NoChild(siblings) => PathType::Missing(siblings), // the parent's children's names
    _ => PathType::Unknown,
});
```

`script.Parent.Doorr` then gets an `unknown-child` lint, with the closest child or member as the fix. The declared type stays, so it's not an error. Say `Unknown` for anything you're not sure of.

It's only as good as your tree is while checking. Once the script assigns `script.Parent` the declared type's back, and if it asks `IsA("Model")` it gets a `Model`, but it can't see something else moving the object. Editors want `analyze_named` instead of `analyze`, so you know whose `script` it is.

## Lints

Code that runs fine but probably isn't what was meant gets a warning with a code, and a fix where there's an obvious one:

- `unused`: a local that's never read. Fix: rename it to `_name`, which also keeps it quiet.
- `unused-parameter`: same for a parameter (not `self`), as `Severity::Information`.
- `shadowed-global`: `local workspace = ...` hides the global.
- `unreachable`: code after an `error(...)` or `do return end` in the same block. After a `break` or `continue` it's a syntax error.
- `deprecated`: something your definitions mark [`@deprecated`](#definitions-files).
- `unknown-child`: a path [`set_path_lookup`](#whats-at-a-path) says isn't there.

```rust
for warning in engine.lint("door", source) {
    eprint!("{}", warning.render("door", source, true));
}
engine.set_lint(Lint::Unused, false); // off for this engine
```

A script turns them off with a `--!nolint` line before the code, all of them, or just some with `--!nolint unused shadowed-global`. `analyze` has them after the errors. They don't depend on the type mode. The last two come from the checker, which infers types for them even in a `--!nocheck` script.

## Your own require

The built-in `require` runs every module on the engine's globals, and a module can't pause. If yours need their own globals (a `script` each, say) or have to wait on something, a native can do the whole job. `cx.compile_in` compiles into an environment, `cx.load_in` gives you the chunk as a function without running it, and `call_then` calls it as if the script had, so it can pause.

```rust
engine.register("require", |cx: &mut Context<'_>, name: String| -> Result<Value, ScriptError> {
    if let Some(v) = cached(&name) {
        return Ok(v);
    }
    let env = cx.create_environment();
    cx.set(env.globals(), "script", name.as_str())?;
    let chunk = cx
        .compile_in(&env, &name, &source_of(&name))
        .map_err(|e| ScriptError::new(format!("{}: {e}", e.location())))?;
    let module = cx.load_in(&env, &chunk)?;
    Err(ScriptError::call_then(&module, vec![], move |_cx, results| {
        let v = results.into_iter().next().unwrap_or(Value::Nil);
        remember(&name, &v);
        v
    }))
});
```

The rest of the rules are yours. This one doesn't notice two scripts requiring a module that's still paused, so it'd run twice, or a module requiring itself. `call_then` also doesn't tell you when the module errors, the error just goes up to the script. If you need to see it (to fail everyone else who's waiting), run the module on its own thread with `cx.create_thread` and `cx.resume`. Compiling doesn't count towards the instruction limit either, do `cx.charge(source.len() as u64)?` first if scripts can ask for a lot of it, or requiring a pile of big modules holds everything up.

If `script` is a different type in every module, `cx.declare("script", "ModuleScript")` before `compile_in` tells the checker, so `--!strict` modules can use it. That's for the whole engine, so put the old type back once it's compiled (also when it didn't compile).

## Environments

`create_environment` gives scripts their own globals, so plugins or mods can share one engine without seeing each other's stuff. Reads fall back to the engine's globals (the stdlib and whatever you registered), writes stay in the environment, and the checker knows about it.

```rust
let plugin_a = engine.create_environment();
let plugin_b = engine.create_environment();
engine.eval_in(&plugin_a, "name = 'A'; function greet() print('hi from ' .. name) end")?;
engine.eval_in(&plugin_b, "name = 'B'")?;     // its own `name`; `greet` is nil here
engine.eval_in(&plugin_a, "greet()")?;         // hi from A
```

Random numbers are separate too. `math.randomseed` only changes the ones of the environment calling it, and a new environment gets its first seed from the engine's. So seed the engine once before you make any (`engine.eval("math.randomseed(os.time())")`) and they're all different on every run. Without that they're different from each other, but the same every run.

A chunk isn't tied to the environment it was compiled in, so copies of a script can share one: compile it once, then `spawn_chunk_in` (or `load_in`) per copy. Errors would all blame the name it was compiled under, so `env.set_name("Door2")` says what to call the code in this one. It covers everything that runs there, functions that get called later too, and it can change while they're running.

```rust
let chunk = engine.compile("Door", &source)?;
for door in doors {
    let env = engine.create_environment();
    env.set_name(door.full_name());
    engine.spawn_chunk_in(&env, &chunk)?;
}
```

A native can tell who's calling it. `env.set_data(...)` hangs anything on an environment and `cx.caller_environment()` finds the one the calling function runs in (the one it was defined in, wherever it's called from). `None` can be the engine's own globals, but also a native that a script handed you as a callback, so don't trust it with anything. Threads get the same with `cx.set_thread_data` and `cx.thread_data`, and a `Thread` works as a map key if you'd rather keep your own table.

An environment's data stays as long as anything uses the environment, so an event handler still has it after you've dropped your `Environment`. Just don't put one of the environment's own functions in there (or the `Environment` itself), they'd keep each other alive.

```rust
plugin_a.set_data(Permissions::Trusted);
engine.register("delete_save", |cx: &mut Context<'_>| -> Result<(), ScriptError> {
    let trusted = cx
        .caller_environment()
        .and_then(|env| env.data::<Permissions>())
        .is_some_and(|p| *p == Permissions::Trusted);
    if !trusted {
        return Err(ScriptError::new("not allowed"));
    }
    Ok(())
});
```

One script that runs once per player (or per anything) only needs compiling once. `spawn_chunk_in` starts it as a task in an environment, each on its own thread, and the chunk isn't tied to the environment it was compiled for. `spawn_chunk` does the same on the engine's globals.

```rust
let chunk = engine.compile("character.rhue", &source)?;
for player in players {
    let env = engine.create_environment();
    engine.context().set(env.globals(), "player", player)?;
    engine.spawn_chunk_in(&env, &chunk)?;
}
```

The libraries are shared though. `math`, `string` and the rest are one table each, so a plugin doing `math.floor = nil` would break it for every other plugin and for the host too. That's why `Engine::new` freezes them:

```rust
assert!(engine.eval_in(&plugin_a, "math.floor = nil").is_err());  // attempt to modify a readonly table
engine.eval_in(&plugin_a, "math = {}")?;  // fine, that's plugin_a's own `math` now
```

Every library table and the metatable strings share go read-only. Libraries opened after it (`open_tasks`) get frozen too, tables you added yourself don't (`table.freeze` those if you want). Plenty of Lua code likes adding its own helpers to `string` though, so `Engine::unfrozen()` gives an engine with them writable, and `freeze_libraries()` freezes one later (after the host adds its own helpers, say).

## serde

With the `serde` feature on, `rhue::serde::to_value` and `from_value` convert anything `Serialize`/`Deserialize`, mapped about the way JSON would.

```rust
#[derive(Serialize, Deserialize)]
struct Config { retries: u32, hosts: Vec<String> }

let value = rhue::serde::to_value(&mut engine.context(), &config)?;
engine.set_global("config", value);
engine.eval("config.retries += 1; table.insert(config.hosts, 'backup')")?;
let value = engine.global("config");
let config: Config = rhue::serde::from_value(&mut engine.context(), value)?;
```

## Compiled chunks

Compile once, load later without parsing or type-checking (about 9× faster than compiling):

```rust
let bytes = engine.compile_to_bytes("main.rhue", &source)?; // or chunk.to_bytes(), without the types
std::fs::write("main.rhuec", &bytes)?;

let chunk = other_engine.load(&std::fs::read("main.rhuec")?)?; // ErrorKind::Load if it's not valid
other_engine.run(&chunk)?;
```

```bash
$ rhue compile main.rhue          # writes main.rhuec (-o to choose; --strict to check strictly)
$ rhue main.rhuec                 # runs it; the source file isn't needed
```

Loading runs the bytecode verifier first, so a broken or hand-made chunk gets refused instead of run. Chunks keep their source for error lines and keep their types, so a compiled module is still checked like the source was there:

```rust
let bytes = Engine::new().compile_to_bytes("counter", &source)?;
engine.add_module_bytes("counter", &bytes)?;
engine.check("main.rhue", "--!strict\nlocal c = require('counter').new(1)\nc:bump('x')")?; // error
```

A chunk carries its format number in the byte right after `Rhue`, and a newer Rhue reads every format back to 4 (what 1.0 to 3.0 saved), so chunks you shipped keep loading after an upgrade. It only goes one way: an older Rhue refuses a newer chunk, and the error says which formats it reads, so it never runs bytes it doesn't understand.

A minor or a patch never stops reading a format. A major can, and its changelog says so, so that's when to recompile what you've saved. The changelog also says whenever a release starts writing a new one.
