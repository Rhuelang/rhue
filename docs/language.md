# The language

Rhue is Luau, mostly. Same syntax, same gradual types, same standard library where it makes sense in a sandbox. This page walks through what's there, and the end has the places it doesn't match Luau.

## Types

```lua
--!strict
type Item = { name: string, price: number, tags: {string}? }

local function total(items: {Item}): number
    local sum = 0
    for _, item in items do
        sum += item.price
    end
    return sum
end

local function firstTag(item: Item): string
    if not item.tags then        -- without this check: "Value of type '{string}?' could be nil"
        return "untagged"
    end
    return item.tags[1]
end
```

```bash
$ rhue --check examples/typed.rhue     # type-check only
$ rhue --strict script.rhue            # check every file strictly, then run
```

Types get checked when a chunk compiles, and a chunk with type errors doesn't run. No directive means no checking (`Engine::set_default_type_mode` changes that). Types never change how code runs, and anything the checker accepts without an `:: any` can't hit a type error at runtime. There's a property test throwing tens of thousands of random programs at that.

Type packs and defaults work too:

```lua
--!strict
local function call<A..., R...>(f: (A...) -> R..., ...: A...): R...
    return f(...)
end
local n: number = call(math.max, 1, 5)      -- call(math.max, "x") is an error

type Callback<A...> = (A...) -> ()
type Box<T = number> = { value: T }
local onHit: Callback<string, number> = function(who, damage) end
local b: Box = { value = 1 }                -- Box<number>
```

In strict mode, `local x` with no value gets its type from whatever's assigned to it later, through branches and loops. `local x = nil` is still `any`, for when you just want to fill it in later.

Read-only and write-only properties work like Luau's:

```lua
type Config = { read name: string, write log: (string) -> () }
local function setup(c: Config)
    print(c.name)
    c.name = "x"             -- error: Property 'name' is read-only
end
```

Rust functions you register show up to the checker with types from their signatures, so `|a: f64, b: Option<String>| -> Vec<String>` is `(number, string?) -> {string}`. `#[derive(UserData)]` types become typed classes, and `engine.declare("name", "type")` covers anything else.

## Constants

`const` works like `local`, except you can't assign to it after. It's Luau's.

```lua
const limit = 10
const function double(n) return n * 2 end
limit = 20                   -- error: `limit` is a constant
```

It's the name that's constant, not what's in it, so `const t = {}` and then `t.x = 1` is fine. Use `table.freeze` for the table. It needs a value right there, `const x` on its own is an error.

## Classes and metatables

```lua
--!strict
local Account = {}
Account.__index = Account

function Account.new(owner: string, balance: number)
    return setmetatable({ owner = owner, balance = balance }, Account)
end

function Account:deposit(n: number)
    self.balance += n                 -- `self` is typed: `self.balance = "x"` is an error
end

function Account.__add(a, b)          -- operators, `__eq`/`__lt`/`__le`, `__len`, `__concat`, `__call`, `__iter`...
    return Account.new(`{a.owner}&{b.owner}`, a.balance + b.balance)
end

Account.__tostring = function(a) return `{a.owner}: ${a.balance}` end

local joint = Account.new("Aalto", 10) + Account.new("Fern", 5)
joint:deposit(1)
print(joint)                          -- Aalto&Fern: $16
-- joint:withdraw(1)  -- type error: Key 'withdraw' not found in table '{ owner: string, balance: number } with metatable Account'
```

Metatables work like Lua 5.4 and Luau, every event plus `__iter`, `__tostring` and `__metatable`. `__mode` makes a table weak (`"k"`, `"v"` or `"kv"`), checked every collection like Luau. Strings and numbers never get cleared out of one. Strings share a metatable, so `s:upper()` works. The checker gets `setmetatable` classes, inheritance through `__index`, and fields that only a method adds (those come out optional).

Tail calls are real tail calls, and `Engine::set_memory_limit` caps the heap with an out-of-memory error `pcall` can't swallow.

## Coroutines

```lua
local function range(n)
    return coroutine.wrap(function()
        for i = 1, n do coroutine.yield(i) end
    end)
end
for i in range(3) do print(i) end      -- 1 2 3

local co = coroutine.create(function(a)
    local b = coroutine.yield(a * 2)     -- suspends; resume's arguments come back here
    return a + b
end)
print(coroutine.resume(co, 5))         -- true  10
print(coroutine.resume(co, 1))         -- true  6
print(coroutine.status(co))            -- dead
```

`coroutine.finally(co, callback)` is for cleaning up. The callback runs once `co` is done, with `"finished"` and what it returned, `"error"` and the error, or `"cancelled"` if something closed it:

```lua
local co = coroutine.create(function() return 5 end)
coroutine.finally(co, function(status, ...) print(status, ...) end)
coroutine.resume(co)                   -- finished  5
```

With a few of them the last one added goes first. They run in whoever resumed (or closed) the coroutine, before `resume` gives its results back, so they can yield there. If one fails the rest don't run, and `resume` gives `false` and that error. A `coroutine.wrap` function has nowhere to put that, so it raises an error instead of running them, same as Luau's.

The whole `coroutine` library's there. You can yield inside `pcall` and metamethods, just not inside a callback a native is running (a `table.sort` comparator, for example). A native that yields right inside `pcall` or `xpcall` is fine too, and so are `pcall(coroutine.yield, x)` and `pcall(pcall, coroutine.yield, x)`. Hosts can drive them too:

```rust
let worker: Function = engine.get("worker")?;
let mut cx = engine.context();
let co = cx.create_thread(&worker);
let first: String = cx.resume(&co, "job-1")?;   // runs until the first yield
let done: f64 = cx.resume(&co, 42)?;             // 42 is what `yield` returns inside
assert_eq!(cx.thread_status(&co), "dead");
```

## Patterns and text

```lua
local k, v = ("retries = 3"):match("^(%w+)%s*=%s*(%d+)$")      -- "retries", "3"
for word in ("the quick brown fox"):gmatch("%a+") do print(word) end
print(("$name is $age"):gsub("%$(%w+)", { name = "Aalto", age = 3 }))   -- Aalto is 3   2
print(("hello world"):gsub("%w+", string.upper))                       -- HELLO WORLD  2
print(utf8.len("héllo"), os.date("!%Y-%m-%d", 0))                      -- 5   1970-01-01
```

Patterns are Lua 5.4's, ported from `lstrlib.c`, and match bytes the same way Lua's do. `os` only has `time`, `clock`, `date` and `difftime`, so nothing gets out of the sandbox.

## Bits, buffers, vectors and frozen tables

```lua
local header = buffer.create(8)
buffer.writeu32(header, 0, 0x52485545)             -- little-endian, offsets from 0
buffer.writeu16(header, 4, 18)
buffer.writebits(header, 48, 3, 5)                  -- any bit range
print(buffer.readu16(header, 4), bit32.extract(buffer.readu32(header, 0), 24, 8))  -- 18  82

local Config = table.freeze({ retries = 3, hosts = { "a", "b" } })
Config.retries = 4                                  -- error: attempt to modify a readonly table
local mine = table.clone(Config)                    -- a shallow, writable copy
print(debug.info(1, "sl"), debug.traceback("here"))
```

All of this follows Luau. Buffers are bounds-checked and count against the memory limit.

Vectors are three f32s stored right in the value, so making one doesn't allocate. The `vector` library and the checker both know about them, and natives get them as `[f32; 3]`.

```lua
--!strict
local function step(position: vector, velocity: vector, dt: number): vector
    return position + velocity * dt
end
local p = step(vector.zero, vector.create(3, 0, 4), 0.5)   -- 1.5, 0, 2
print(p, vector.magnitude(p), vector.normalize(p))          -- 2.5   0.6, 0, 0.8
```

Strings are bytes, like Luau's, so `"\xff"` and `string.pack` work. A host asking for a Rust `String` gets an error if the bytes aren't UTF-8, `Value::Bytes` is how it gets them as they are.

## Modules

```rust
engine.add_module("vec", include_str!("scripts/vec.rhue"));            // a module from source
engine.set_module_loader(|name| std::fs::read_to_string(               // or look them up on demand
    format!("scripts/{}.rhue", name.replace('.', "/"))).ok());
engine.eval(r#"--!strict
    local Vec = require("vec")       -- typed: the checker checked vec.rhue first
    local v = Vec.new(3, 4)
    print(v:len())
"#)?;
```

`require` runs a module once and caches it. Rhue never touches the file system by itself, modules come from `add_module` or your loader (the CLI looks for `a/b.rhue` or `a/b/init.rhue` next to the script). Cycles are an error, and a required module keeps its types in checked code.

## Differences from Luau

Small list so far. If you hit something else that behaves differently, it's either a bug or it belongs here, so open an issue.

- `os` only has `time`, `clock`, `date` and `difftime`, and dates are UTC since there's no time zone database. `os.time` gives `nil` for a date before 1970, and for a field too big for a 32-bit int (Luau's answer for those depends on the machine). Nothing touches files, processes or the environment.
- `string.format("%d", n)` with a number past 64 bits prints the closest one that fits, and 0 for `nan`. Luau's depends on the CPU.
- There's no `io`, and `require` never reads files by itself, the host decides where modules come from.
- `--!strict` code with a type error doesn't run, the error comes back from `compile` or `eval` like a syntax error would.
- `#` on a list with holes is only the same as Luau's when the list was made that way (`{1, nil, 3}`, `table.pack`). Once a script sets things to nil itself it can be a different one of the spots before a hole.
- An `xpcall` handler that fails gives you its own error. Luau says `error in error handling`.
- `a:m(f())` looks up `m` before `f()` runs, like Lua does. Luau looks it up after, so you only see it if `f` errors or swaps the method out.
- A `for` with a step of 0 that would go round forever is an error. Luau just never stops.
- `string.format` writes NaN as `nan` on every system. Luau gives you whatever C has there, like `-nan(ind)` on Windows.
- `a < b` works when only one side has a `__lt`, or they have different ones. Luau wants the same one on both, and so do `<=` without a `__le` and `table.sort` here.
- `table.sort` is stable, and a comparison that contradicts itself (`function() return true end`) leaves the list in some order. Luau's isn't stable, and can raise `invalid order function for sorting` then.
- `string.gmatch` takes a start position as its third argument, Luau ignores it.
- `string.gsub` with a table looks things up raw, so an `__index` on it does nothing.
- `upper`, `lower`, `reverse`, `split("")` and the widths in `string.format` go by character, so `("é"):upper()` is `É`. Luau goes by byte, so `upper` and `lower` skip the `é` and the others cut it in half. `#`, `sub`, `byte` and patterns are bytes in both.
- `tonumber("-10", 2)` is -2, and a number too big for 64 bits is nil. Luau wraps the first one around to 18446744073709551616 and gives you the same for the second.
- `@native`, `@checked` and `@deprecated` before a function parse but don't do anything here. There's no native code, and only `@deprecated` in a `.d.rhue` file gives you a warning.
- The REPL keeps `local`s between entries, and `const`s too, but you can assign to those after.
