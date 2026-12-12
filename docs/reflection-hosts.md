# Reflection-driven hosts

For a host that already has its own engine: objects in a tree, class data it reads at startup, and scripts that expect to reach into all of it by name (`world.Lamp.Transparency = 0.5`). The derive path in [embedding.md](embedding.md) doesn't fit there, there's one Rust type behind everything and the classes are data. This goes through putting a host like that on Rhue, and the end has notes for moving one over from Rhai.

`cargo run -p rhue --example reflection` is the whole thing in one file, a made-up host with `Node`, `Folder` and `Shape`. The snippets here are cut down from it.

## One handle, classes from data

Scripts hold a handle, an id into the host's world. Every class uses the same type, and members get `&Handle`, so there's no `RefCell` and a callback that touches the same object doesn't trip over anything.

```rust
#[derive(Clone)]
struct Handle {
    world: Rc<RefCell<World>>,
    id: u64,
}
```

The class tree comes from the host's own data, one loop, parents before children. The `_dyn` builders take the script type as a string and work in `Value`s, which is what a reflected property type turns into anyway.

```rust
for info in CLASSES {
    let mut class = engine.define_class::<Handle>(info.name);
    if let Some(parent) = info.parent {
        class.parent(&classes.borrow()[parent]);
    }
    for prop in info.props {
        let name = prop.name;
        class.getter_dyn(name, prop.ty, move |_, h| Ok(h.get(name)))?;
        if prop.writable {
            class.setter_dyn(name, prop.ty, move |_, h, v| h.set(name, v))?;
        }
    }
    classes.borrow_mut().insert(info.name, class.finish());
}
```

A type string that doesn't parse is an `Err` at startup, not a surprise later. A name the checker hasn't seen yet becomes a class, so `"Node?"` works before `Node` exists. The setter gets whatever the script wrote though, the checker only covers strict scripts, so check the kind in the setter and return a `ScriptError` if it's wrong.

Members every object has (`Name`, `ClassName`, `Parent`, `FindFirstChild`) go on the root with `extend_class`, and every class under it gets them. A member that needs the host's state (to make an object for `Parent`, say) captures an `Rc` of it.

## One script object per thing

Hand objects to scripts with `cx.object`, never `create_object`. It gives back the object scripts already have for that id, so the same thing reached two ways is `==` and works as a table key.

```rust
fn object(cx: &mut Context<'_>, classes: &Classes, world: &Rc<RefCell<World>>, id: u64) -> Value {
    let class = classes.borrow()[world.borrow().objects[&id].class].clone();
    cx.object(&class, id, || Handle { world: world.clone(), id })
}
```

Ids are per class tree, so pick the class from the object's real class every time and a `Shape` comes out as a `Shape`. Nothing on the Rust side keeps the script object alive. Once no script holds it, it's collected, and the next `cx.object` makes a new one, which no script can tell apart. Weak tables (`__mode = "k"`) work, so a script's per-object cache doesn't keep destroyed objects around.

## Children by name

`world.Lamp` isn't a member, so it goes to the class's index hook. Members always win, a child named `Name` can't hide the property. `declare_index` tells strict scripts what it gives.

```rust
root.index(move |cx, h, name| {
    let found = w.borrow().child(h.id, name);
    Ok(found.map(|id| object(cx, &c, &w, id)))
});
engine.declare_index("Node", "Node")?;
```

Only reads go through it. Writing a name that isn't a property is still an error, which is what you want, a typo in a property name shouldn't just quietly go nowhere.

## Class names in strings

All the checker knows about `world.Lamp` is that it's a `Node`. Mark the arguments that name a class and it learns the rest from string literals:

```rust
engine.declare_class_param("Node", "IsA", 0)?;
engine.declare_class_param("Node", "FindFirstChildOfClass", 0)?;
engine.declare_global_class_param("Instance.new", 0)?;
```

```lua
--!strict
local lamp = world.Lamp
if lamp:IsA("Shape") then
    lamp.Transparency = 0.5 -- a Shape in here
end
```

Without the `IsA` that line's a type error in a strict script, `Key 'Transparency' not found in class 'Node'`, which is the point.

`--!nonstrict` doesn't ask for it. If other classes extend `Node`, a member it doesn't have is `any` and a `Node` goes where a `Shape` is wanted, so `world.Lamp.Transparency = 0.5` compiles and it's a runtime error if the lamp isn't a `Shape`. And if you know what's in the tree while checking, `set_path_type_resolver` tells the checker, see [embedding.md](embedding.md#whats-at-a-path).

## Events

The simplest version: a method takes a `Function`, the host keeps it, and fires it later. A `Function` held in Rust is pinned, the collector leaves it alone.

```rust
root.method("OnTouched", |h: &Handle, f: Function| {
    h.world.borrow_mut().objects.get_mut(&h.id).unwrap().touched.push(f);
});

// later, when it happens
for f in handlers {
    engine.spawn_function(&f, vec![by.clone()])?;
}
```

`spawn_function` runs each handler on a thread of its own, so a handler can `task.wait()` and one that errors doesn't stop the rest. Calling it with `cx.call` works too, but then it can't wait. A real signal is a read-only property that returns the host's signal object (another class with `Connect`, `Once`, `Wait`), and a `Signal<T...>` alias in the definitions file types it.

## A script is an environment

Each script gets its own globals with `create_environment`. Reads fall through to the engine's (the stdlib and whatever you registered), writes stay put. That's where `script` goes, and anything the host wants to know about who's running:

```rust
let env = engine.create_environment();
env.set_data(Identity::Game);
engine.context().set(env.globals(), "script", me)?;
let chunk = engine.compile_in(&env, name, source)?;
engine.spawn_chunk_in(&env, &chunk)?;
```

A native finds the caller's with `cx.caller_environment()`, which is the environment the calling function was defined in, wherever it got called from. That's enough for a permission check without a lookup table.

The same source running once per player only needs compiling once, `spawn_chunk_in` takes the chunk to as many environments as you like. The library tables are frozen and shared, so one script doing `math.floor = nil` gets an error instead of breaking everyone else's.

## Stopping scripts

- `cx.kill_thread(task.thread())` when a script gets disabled or its object's destroyed. Works on a thread in any state, and the script can't `pcall` its way out. `cancel_thread` is the polite one, it dies the next time it waits.
- `set_instruction_limit` stops runaway loops. With `set_pause_on_budget(true)` a task that runs out parks instead and picks up next `step`.
- `interrupt_handle()` stops whatever's running from another thread.
- `set_max_call_depth` caps recursion, 10,000 by default.

## require

If scripts require the module object instead of a name (`require(script.Parent.Gun)`), the host maps that to a module name twice, once for the checker with `set_module_path_resolver` and once at run time with `set_module_value_resolver`. Both are in [embedding.md](embedding.md#require-paths). Either way it's the same cache as `require("Gun")`, so a module runs once per engine.

## The tools

`rhue --check` and `rhue-lsp` don't have your host. `engine.definitions()` writes everything the engine knows out as a `.d.rhue` file, classes, parents, index hooks, `@class` params and globals, and nothing has to run first. Check it in, point the tools at it, and keep it honest with `check_definitions` in a test. [embedding.md](embedding.md#definitions-files) has the details.

## Coming from Rhai

Most of a Rhai host maps over one call at a time. The list after the table is what doesn't.

| Rhai | Rhue |
| --- | --- |
| `register_fn` | `register` |
| `register_type_with_name` | `define_class` (one handle, many classes) or `register_type` (one Rust type, one class) |
| `register_get`, `register_set`, `register_get_set` | `getter`, `setter`, `property`, or the `_dyn` and `_with` versions |
| `register_indexer_get` | `.index(...)` on the class, plus `declare_index` |
| `register_indexer_set` | nothing, writes to unknown names error |
| `Dynamic` | `Value` |
| `Dynamic::from`, `cast`, `try_cast` | `IntoValue` and `FromValue`, mostly just typed closure arguments |
| `FnPtr` | `Function` |
| `FnPtr::call` | `cx.call`, `engine.call`, or `spawn_function` for a thread |
| `NativeCallContext` | `&mut Context` as the first argument |
| `Scope` | `Environment` |
| `AST`, `Engine::compile` | `Chunk`, `compile` or `compile_in` |
| `run_ast_with_scope`, `eval_ast_with_scope` | `run_in`, or `spawn_chunk_in` for a task |
| `call_fn` | `call_global`, or `cx.get` the function from `env.globals()` and `cx.call` it |
| `EvalAltResult` | `rhue::Error` for the host, `ScriptError` (or `Err(String)`) from a native |
| `set_max_operations` | `set_instruction_limit` |
| `set_max_call_levels` | `set_max_call_depth` |
| `on_progress` | `kill_thread`, `interrupt_handle`, `set_pause_on_budget` |
| `on_print` | `on_print` |
| `set_module_resolver` | `set_module_loader`, plus the two resolvers |
| `Engine::new_raw` | `Engine::bare` |

The things that don't map one to one:

- Numbers are all `f64`, like Luau. A native taking `i64` gets whole numbers only, `2.5` is an `integer (i64)` argument error. Take `f64` where a fraction's fine.
- A `Scope` holds variables, an `Environment` holds globals. A script's top-level `local`s are gone once it finishes, so anything the host reads back has to be a global.
- A Rhai kill flag checked in `on_progress` stops whatever's running. `kill_thread` stops one script's thread and leaves the rest alone, which is usually what the flag was trying to do.
- Methods take the object as their first argument and scripts call them with `:`. There's no `this`.
- Rhai arrays and object maps are both tables here. `cx.new_table`, `cx.get`, `cx.set` and `cx.pairs` work on them from Rust.
- Strict scripts get type-checked before they run, so a host class with no types (all `any`) works but gives strict scripts nothing to check against. The `_dyn` type strings and `declare` are where those types come from.
