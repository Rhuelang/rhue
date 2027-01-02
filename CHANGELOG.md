# Changelog

Everything that changed in Rhue. It got built in milestones before the first release, so 1.0.0 is all of them. [`docs/DESIGN.md`](docs/DESIGN.md) has the reasoning behind each one, and the README has the numbers.

This file is generated from [`changelog/`](changelog/) by `cargo xtask gen`, edit those instead.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and versions follow [Semantic Versioning](https://semver.org/). Only the `rhue` crate's API is meant to be stable, the other crates are its insides.

## [3.16.1] - 2027-01-02

A security fix for environments. Update if you run scripts you don't trust in their own environments, and seed the engine before making them if you use `math.randomseed`.

- Fix: Every environment has its own random numbers, `math.randomseed` only changes them for the one calling it. A new environment gets its first seed from the engine's, so seed the engine before making them. One that's already there keeps its numbers.
- Fix: `caller_environment()` finds the caller of a native that's run as a coroutine or a task (`coroutine.wrap(native)()`, `task.defer(native)`). It used to give `None`, same as the engine's own globals.

## [3.16.0] - 2027-01-02

Rhue gives the same answers as Luau in a lot more places now, from numbers and dates to what counts as an error, plus `const` and `coroutine.finally` from newer Luau. Some scripts that ran before raise an error or get a different answer, so run yours before updating. The first four below are the likeliest.

- Fix: Things Luau refuses are errors here too. If a script that ran before stops, it's probably one of these:
  - `%s` and `%q` in `string.format` with something that isn't a string or a number. Use `%*`, or `tostring` it first.
  - `setmetatable(t)`, `s:sub()` and `vector.create(x, y, nil)`, with an argument left out or nil where there has to be one.
  - `math.random` with three arguments, and `table.find` starting before 1.
  - Widths and precisions over 99, more than 5 flags, and `%5%` in `string.format`.
  - A `__len` that doesn't return a number, and a `__call` that's a callable table and not a function.
  - A `;` with no statement before it (`;;`), and code after a `break` or `continue` in the same block.
- Fix: `j`, `J`, `T` and the length of an `s` are 4 bytes in `string.pack`, like Luau. They were 8, so unpack anything you saved with `l`, `L` and `s8` instead.
- Fix: `string.rep` ignores a third argument, like Luau. It went between the copies, use `table.concat` for that.
- Fix: `error(5)` says where it happened, like `error("5")` does, so what `pcall` gives back is a string. `error(5, 0)` still gives you the number.
- Feat: `const x = 5` and `const function f()`, a `local` you can't assign to again. From newer Luau.
- Feat: `coroutine.finally(co, callback)` runs `callback` once `co` is done, with `"finished"`, `"error"` or `"cancelled"` and the results. From newer Luau.
- Feat: Strings with a number in them work as numbers in arithmetic, `for` loops and the built-in functions, like in Luau. `"5" + 1` is 6 and `("x"):rep("3")` is `xxx`.
- Fix: Built-in functions cut off a fraction where they need a whole number, like Luau, instead of raising an error. `("hello"):sub(1.9, 3.9)` is `hel`.
- Fix: `#` counts past nils in a constructor, `{...}`, `table.pack`, `table.move` and lists from the host, the way Luau does. `#{1, nil, 3}` was 1 and it's 3 now, and `table.unpack` gives all three.
- Fix: `xpcall` runs its handler where the error happened, so `debug.traceback` as the handler shows the functions that led there. It only showed the `xpcall` itself.
- Fix: `xpcall` gives one result from its handler, any after that got passed on too.
- Fix: `table.insert` and `table.remove` take positions outside the list, like in Luau. `table.insert(t, 100, "x")` sets `t[100]`, and `table.remove(t, 100)` does nothing instead of raising an error.
- Fix: `a .. f()` and `a ..= f()` use the `a` from before `f` ran, like in Luau. If `f` changed it you'd get the new one.
- Fix: `math.max`, `math.min` and `math.clamp` treat NaN like Luau. A NaN in front stays NaN, and `math.clamp` refuses one as a limit.
- Fix: `tonumber` takes `inf`, `nan` and hex with a fraction or exponent (`0x1p4`), and so does everything else that reads a number out of a string.
- Fix: `string.format` handles precision on `%x`, `%X` and `%o`, zeros after the `0x`, `-0`, `%u` with a negative number, and `%g` when rounding adds a digit.
- Fix: `for i = 1, 3, 0` doesn't loop, like in Luau. It's still an error when it would never stop.
- Fix: `os.difftime` counts whole seconds, like Luau.
- Fix: Numbers print like Luau's. `1e16` is `10000000000000000` and `1e-6` is `0.000001`, the exponent starts at `1e+21` and `1e-07`.
- Fix: NaN is always `nan`. It could be `-nan` depending on the CPU.
- Fix: Vectors print their components in full, like Luau (`0.10000000149011612`, not `0.1`).
- Feat: `math.e`, `tau`, `phi`, `sqrt2` and `nan`, plus `math.isnan`, `math.isinf` and `math.isfinite`.
- Feat: `vector.lerp`, and `buffer.readvectorf32x2`, `readvectorf32x3`, `writevectorf32x2` and `writevectorf32x3` for vectors in buffers.
- Feat: `%*` in `string.format` takes any value and prints it like `tostring`, `__tostring` included.
- Fix: `7 // v` works on a vector, like `7 / v` already did.
- Fix: `//` on vectors rounds down the exact result, like Luau. `vector.one // 0.1` is 9, and it was 10 because the division got rounded first.
- Feat: `<=` and `>=` use `__lt` when there's no `__le`, like Luau.
- Feat: `table.sort` sorts objects that share a `__lt`, no function needed.
- Fix: `__tostring` can return a number.
- Fix: `table.clear` on the table you're looping over ends the loop. It raised `invalid key to 'next'`.
- Fix: `tonumber` with a base takes numbers, and `0x` in base 16. Base 10 reads everything it does without one.
- Fix: `string.unpack` and `utf8.codes` take a number as the string, like the rest of the library.
- Fix: `string.unpack` with a start before the string starts at 1. It was an error.
- Fix: `{1, 2, [2] = 9, 3}` keeps the 9, fields go in in the order they're written.
- Fix: `vector.angle` is worked out as doubles, like Luau's. It was off after about 7 digits.
- Feat: Luau's function attributes parse, `@native`, `@checked`, `@deprecated` and the `@[...]` list. They don't change how anything runs.
- Fix: An escape that doesn't mean anything is just the character, like Luau. `"\q"` is `q`.
- Fix: `\z` skips new lines too, so a string can go over a few lines with it. A `\` at the end of a line works in files with Windows line endings.
- Fix: `\u{41}` works in an interpolated string, the `{` got read as a hole.
- Fix: `\u{D800}` and the other surrogates are allowed in strings.
- Fix: You can yield inside a `pcall` or `xpcall` that's called by another one, `pcall(pcall, coroutine.yield, 1)`. It was an R-call boundary error.
- Fix: `os.time` gives `nil` for a date before 1970 or one that's way too big, like Luau's. So does `os.date` for a time it can't do.
- Fix: `string.format`'s `%d %i %u %x %X %o %c` take numbers that don't fit in 64 bits, they were an error.
- Feat: `%U`, `%W`, `%z` and `%Z` in `os.date`.

## [3.15.3] - 2026-12-26

A fix for `os.time`, and a few places where scripts quietly got a different answer than Luau gives. Update if you run scripts you don't trust in a build with overflow checks on.

- Fix: `os.time` takes any date. A huge one overflowed, which panicked in builds with overflow checks on (debug builds have them).
- Fix: Assigning to `math.pi`, `math.huge`, `utf8.charpattern`, `vector.zero` or `vector.one` is a type error. The libraries are frozen, so it only failed once the script ran.
- Fix: Loops call a table with `__call`, `for x in callable do` went over its fields instead.
- Fix: `coroutine.close` gives `false` and the error for a coroutine that died of one, it always said `true`.
- Fix: String interpolation asks for `__tostring` even next to a string that isn't UTF-8, and keeps the exact bytes it returns.
- Fix: `==` between two tables only calls `__eq` when both have the same one, like Luau. Host classes still pick for themselves.

## [3.15.2] - 2026-12-26

A security fix for metamethods, and calling them is faster. Update if you run scripts you don't trust next to ones you do.

- Fix: A metamethod that returns more than one value doesn't overwrite the caller's other local variables anymore.
- Fix: Calling metamethods is faster, `__index` functions, `__add` and the like take about 20% less time.

## [3.15.1] - 2026-12-25

Calling host functions and switching coroutines is faster, and clearing a table in a loop works in every order.

- Fix: Calling a host function that only takes and returns numbers, booleans and vectors is a lot faster, about 40% less work for something like `add(a, b)`.
- Fix: Coroutines switch faster, so `coroutine.wrap` generators and resume loops take about 15% less time.
- Fix: Clearing a table while looping over it doesn't skip entries anymore when a number key was set before the ones below it, like `t[2]` before `t[1]`.

## [3.15.0] - 2026-12-25

Most things are faster. The benchmarks take about 20% less time than on 3.14.3, and method calls about 40% less.

- Feat: Small local functions get compiled right into the code calling them, like Luau does at `-O2`. Calling a little helper takes about 60% less time, and tracebacks still show it. It's for functions that never get reassigned and don't have calls or loops in them. `CompileOptions::inline_functions(false)` turns it off.
- Feat: `constant` on every builder. `register_type::<Player>().constant("MAX_LEVEL", 99)` makes `Player.MAX_LEVEL`, `define_class` does the same with the class's name, and `engine.vector().constant("Vector3", "xAxis", [1.0, 0.0, 0.0])` takes the table to put it in. The checker knows its type, and assigning to one is a type error.
- Fix: Making a closure that captures something reuses memory from collected ones, so code that makes a lot of callbacks spends about 60% less time on that. It holds on to a bit over 1 MB at most.
- Fix: Calling a method remembers where in the class it was, and goes through parent classes without starting over. Inherited methods and ones from big classes are about 15 to 20% faster to call. Fields read through a class go the same way.
- Fix: Arithmetic and comparing numbers is faster, a loop that's mostly math takes about 9% less time.
- Fix: Making small tables and objects is about 30% faster, and calls to builtins like `rawequal` and `setmetatable` are a bit faster too. It holds on to about 2 MB of memory from collected tables at most, up from 1 MB.
- Fix: Reading `t[i]` takes about half as long, and writing it or using a field like `t.x` takes about 40% less time.
- Fix: Looping over a table is faster. Arrays take about 40% less time per step and string keys 30 to 55%, `pairs` and `ipairs` included.
- Fix: Making small arrays is about 20 to 40% faster, whether it's `{a, b, c}`, filling one up or `table.create`. Arrays up to 128 long reuse memory from collected ones, and that's another 2 MB kept at most.
- Fix: Set a debug hook before loading scripts if it needs to hear about every call. Ones compiled without a hook can have small functions inlined, and those don't get call events.
- Fix: Setting an array's elements to nil while looping over it works, it used to stop with "invalid key to 'next'".
- Fix: The VM takes instructions apart with less work, so everything runs up to 5% fewer machine instructions.
- Fix: Calling functions is faster. Code that's mostly calls takes 10 to 18% less time, depending on the CPU.
- Fix: Making strings is faster. Ones up to 22 bytes don't need their own allocation anymore, so `..` with a number in it takes about a third less time, and keeping a lot of short strings around is cheaper too.
- Fix: Functions with `...` are a lot faster to call with extra arguments, about half the time. They used to allocate memory for them on every call.
- Fix: Turning whole numbers into strings is faster. `tostring` and `string.format` with a plain `%d` or `%s` take about half as long, and `table.concat` on a list of numbers about 70% less.
- Fix: `string.format` takes strings with a number in them for `%d`, `%f` and the other number formats, like Luau does. `string.format("%d", "12")` used to be an error.
- Fix: `table.sort` with a compare function takes about a third less time, and `string.gsub` with a function about 12% less. `table.foreach` and `table.foreachi` call theirs the same way now.
- Fix: Compiled chunks have a new format. Ones from older versions still load, but an older Rhue can't read ones compiled with this.
- Fix: `zero` and `one` from `engine.vector().constructor("Vector3")` are constants too, so assigning to them is a type error now.

## [3.14.3] - 2026-12-24

Calls and small tables are faster, and the limits cover more of the standard library.

- Fix: Script functions calling each other is faster, and so is reading and writing fields and array elements. Recursive calls take about 12% less time.
- Fix: Small tables with fields reuse memory from collected ones instead of asking the system for it every time, so code that makes a lot of objects runs about 10% faster. It holds on to 1 MB at most.
- Fix: Scripts don't check for a debug hook on every instruction anymore when there isn't one.
- Fix: More of the standard library counts against the instruction limit, and checks the memory limit while it builds something. Loops over big strings or tables use up a limit sooner than before, so you might have to raise a tight one.
- Fix: `string.format` gives an error for a width or precision that's way too long.
- Fix: `string.find`, `string.match`, `string.unpack` and the `utf8` functions don't copy the whole string on every call anymore, so going through a big one piece by piece is a lot faster.

## [3.14.2] - 2026-12-23

Calling into a script from Rust costs less than half of what it did.

- Fix: `Context::call` and `Context::call_value` skip work that was already done, like wiping the whole register stack before and after every call. Calling a script function from Rust takes about 59% less time, and a native calling back into a script about 47% less.
- Fix: Passing a table, function or object to a native is 14 to 21% faster, keeping it alive doesn't go through a hash map anymore.
- Fix: With `unsafe-dispatch`, a chunk gets verified the first time an engine runs it instead of every time. Rerunning one with 300 functions is about 3.4x faster. `Rc::get_mut` won't give you a prototype that's been loaded anymore (only matters if you use `rhue-vm` directly).
- Fix: A native returning a new table next to a value whose `IntoValue` runs a script doesn't panic with "stale table handle" anymore. The collector could take the table while the other one was still converting.
- Fix: A call that was still going when its module got reloaded keeps everything its old code uses until it's done. The collector could take some of it before.
- Fix: Reloading a module that had one function in two fields gives each field its own new function when the new code has different ones. Both used to get the same one. The other way round, two old functions that became one both run it.
- Fix: The same goes for tables, one table in two fields comes apart on a reload when the new code has different functions in each. Both start with what the old one held. Objects your script put in two spots while it ran stay one object.
- Fix: The default build takes 0.5 to 6.7% fewer instructions on every benchmark (loops get the most), it borrows a function's registers once instead of on every instruction. Still no `unsafe` without `unsafe-dispatch`.

## [3.14.1] - 2026-12-23

What a host hangs on an environment stays as long as the environment does.

- Fix: `Environment::set_data` lasts as long as anything uses the environment, like its name does. It used to go when the host dropped its last `Environment`, so `caller_environment()` gave `None` for an event handler or a waiting script that was still running in it.
- Fix: The data gets dropped by the first collection after nothing uses the environment anymore, not right when the last handle goes. Data holding a value that leads back to its own environment keeps both alive now, `set_data(())` breaks that up.
- Fix: Calling a native registered through the typed API is a bit faster, it borrows the arguments instead of copying the list first.

## [3.14.0] - 2026-12-19

A host that resumes its own threads can tell a pause from a yield now.

- Feat: `Context::thread_paused` says why a thread resumed with `Context::resume` came back suspended somewhere that isn't a `yield`, `Pause::Budget` for out of instructions or `Pause::Hook` for parked by a debug hook. `Pause` is exported from `rhue` now. Before this only `Task`s could tell, so a host driving its own threads couldn't tell a `while true do end` from a `coroutine.yield()`.
- Fix: The docs for `set_pause_on_budget` and `DebugCtx::park` said only a task can pause. A thread the host resumes through `Context::resume` can too, and always could.

## [3.13.2] - 2026-12-18

Huge whole numbers don't overflow the standard library anymore.

- Fix: `string.format("%d", -2^63)` prints `-9223372036854775808`. It used to panic in a debug build (which takes the host down with it) and print `--9223372036854775808` in release.
- Fix: `string.format`'s `%d %i %u %c %x %X %o` error with "number has no integer representation" for a whole number past 64 bits, like they do for a fraction, instead of printing the nearest one that fits.
- Fix: `bit32.rshift` and `bit32.arshift` with a shift of -2^63, `string.find`, `string.match` and `string.gmatch` starting at -2^63, `bit32.extract` and `bit32.replace` with a huge field and width, `table.move` with both ends past 64 bits, `buffer.copy` and `buffer.fill` with an offset of -2^63, and `ipairs`'s iterator past 2^64 don't overflow anymore. They panicked in a debug build too.

## [3.13.1] - 2026-12-18

An intersection reads the same either way round.

- Fix: `A & B` and `B & A` give the same type when you read a name off them. Every side gets asked now, and one that names the key beats one that only has an indexer for it, so `(x :: Workspace & { Baseplate: Part }).Baseplate` is `Part` instead of whatever the class's indexer says.

## [3.13.0] - 2026-12-15

A host can mark its own classes and globals deprecated from Rust now.

- Feat: Classes declared from Rust can mark members deprecated, `ClassBuilder::deprecated("maxTorque", Some("MaxTorque"))` (on `register_type` builders too), and `Engine::deprecate_global` does globals. It's the same as `@deprecated` in a definitions file, and `definitions()` writes it out.
- Fix: Writing a deprecated property gets the `deprecated` lint too, not just reading it.

## [3.12.0] - 2026-12-15

The language server's features work from any engine now, Rhue has a linter, and hard-to-check scripts can't hang or crash the host anymore.

- Fix: Nested calls don't crash the host anymore. Around 900 of them inside each other (`f(f(f(...)))`) ran the checker out of stack, in nonstrict too, and that takes the whole process down. Types nested that deep did the same.
- Fix: Types that hold the same thing more than once check quickly. Every `{ a = t, b = t }` around the last one doubled the time, so under 30 lines of `--!strict` could hang the engine. Aliases that mention each other had it too, and so did big tables of methods (2,000 took 10 seconds, now it's under one).
- Fix: Huge types get cut off with `...` in errors and hovers. One message came out at 50 MB.
- Fix: Passing tables, functions and host objects to natives doesn't allocate anymore once a few have gone through.
- Feat: Checking has a limit. A script that's still too much work gets "This code is too complex to type-check" instead of holding up the host. It goes by the script's size and not by time, so it's the same on every machine.
- Feat: Completions, signature help, rename, hover, go to definition and find references are on `Engine` and `Analysis` with the `tooling` feature, by byte offset. They were stuck inside `rhue-lsp`, so an editor with its own engine couldn't use them. The language server uses these now.
- Feat: Signature help shows every overload, and gets parameter names from the local being called rather than the first function in the file with that name.
- Feat: A linter. `Engine::lint` and `analyze` warn about unused locals and parameters, locals that hide a global, unreachable code, things definitions mark `@deprecated`, and children the host says aren't there. Each has a code, most have a fix. `--!nolint` turns them off in a script, `Engine::set_lint` for an engine, and `rhue.nolint` for a project in the language server. `rhue --check` prints them as warnings.
- Feat: `@deprecated` and `@deprecated("Replacement")` in definitions files, on globals, functions and class members.
- Feat: `Engine::set_path_lookup` is the path type resolver with a third answer, `PathType::Missing`, for a child that isn't there.
- Feat: `Severity::Information`, and `Diagnostic::code` for lints. The language server sends both, and fades unused code.
- Feat: `outline` knows requires by path. `local util = require(script.Parent.Util)` comes back as `["script", "Parent", "Util"]`, the same path the module path resolver gets.

### Changed

- `Outline::requires` and `Base::Module` hold a `Required` now, a name or a path. That's under `tooling`, which isn't covered by semver.
- A type nested more than 200 deep is `any`.

## [3.11.1] - 2026-12-15

A debugger stopped in a coroutine sees the code that resumed it now.

- Fix: A debug hook's stack goes through the code that resumed a coroutine, instead of stopping at the coroutine's first frame. Locals and `eval` work on those frames too, and stepping out of a coroutine in `rhue-dap` stops back where it was resumed.

## [3.11.0] - 2026-12-14

Breakpoints work inside coroutines now, plus a few things debuggers tripped on.

- Feat: `park()` works in a coroutine the script resumed, so a breakpoint in a `coroutine.wrap` body stops. Everything waiting on it pauses too, and resuming the task carries on from inside the coroutine. `set_pause_on_budget` gets the same.
- Fix: A chunk's own code is `<main>` in tracebacks and `Debugger::frame` however it's run. Spawned ones said `<anonymous>`.
- Fix: Parking on a call or line event doesn't lose the line or return event that comes after it at the same spot.
- Fix: A script trying to resume its own thread, or one that's already running, doesn't stop async functions and pausing from working in it.

## [3.10.0] - 2026-12-12

Type checking for hosts with a tree of objects. `script.Parent` is declared as anything at all, and that got in the way in both modes.

- Feat: `set_path_type_resolver`, for hosts that know what's at `script.Parent`. Return `"Part"` and it's a `Part` to the checker, so `script.Parent.Anchored = true` works in `--!strict` without an `IsA`, and completion sees it too.
- Feat: `analyze_named` is `analyze` with a chunk name, so the path resolvers know which script they're being asked about.
- Fix: `--!nonstrict` lets you use a subclass's members through the base class. `script.Parent.Anchored = true` and `hit.Anchored = true` used to not compile, now what's really there decides when it runs. Passing a base class where a subclass is wanted works too.

## [3.9.2] - 2026-12-12

Checker fixes, all from porting real scripts to `--!strict`. If one of yours ever hung the engine while compiling, it's the first one.

- Fix: Big tables of methods don't hang strict mode anymore. Every method on a table a module returns doubled the time to compile it (24 took 8 minutes), and `setmetatable` classes weren't far behind. Both take a few milliseconds now.
- Fix: A closure keeps what's known about a local from outside it, if nothing ever assigns that local. `local player = players.LocalPlayer assert(player)` holds inside event handlers.
- Fix: `while true do` without a `break` counts as never ending, so a function that only returns from inside one returns on every path. Same for `repeat ... until false`.
- Fix: Paths from a global narrow too, `assert(script.Parent)` and then `script.Parent.Name`.
- Fix: `definitions` writes a built-in the host gave another type, like its own `require`.

## [3.9.1] - 2026-12-12

One fix for definitions files. If your host adds to `vector`, write its file again.

- Fix: `definitions` writes the members a host gave `vector`, and `check_definitions` looks at them. Strict scripts using `v.Magnitude` checked in the host and failed in `rhue --check` and `rhue-lsp`.

## [3.9.0] - 2026-12-12

Mostly for hosts that run their own threads and their own `require`: errors say where they came from, and modules stop holding on to old types. It's a minor since there's new API, and saved chunks are still format 7.

- Feat: `ScriptError::traceback` gives the same frames as `Error::traceback`, so a host that resumes threads itself can say where one failed.
- Feat: `Environment::set_name` says what errors, tracebacks and `debug.info` call the code running in an environment, so copies of a script can share one compiled chunk and still get blamed by their own name.
- Feat: `forget_module` drops the type the checker has for a module, for a loader whose source changed when the host does its own `require`.
- Fix: `add_module` with a new source gives checked code the module's new type, it kept the first one.
- Fix: `require(assert(script.Parent).Gun)` gets the module's type. `assert` ended the path, so it was `any` without a word.

## [3.8.0] - 2026-12-11

One new method, `Context::declare`. It's the piece 3.7's `require` support was missing, strict modules couldn't use their own `script`. It's a minor since it's new API, nothing else changed, and saved chunks are still format 7.

- Feat: `Context::declare` tells the checker a global's type from inside a native, like `Engine::declare`. A host's own `require` needs it for `--!strict` modules, where `script` is a different type in each one.

## [3.7.0] - 2026-12-11

Natives can compile and load scripts now, so a host can write its own `require`, with modules that get their own globals and can pause while they load. It's a minor, all of it is new API and nothing changes for scripts. Saved chunks are still format 7. How to write one is in `docs/embedding.md`, under "Your own require".

- Feat: Natives can compile. `Context` has `create_environment`, `compile_in` and the new `load_in`, which gives you a chunk as a function without running it. That's what a host needs to write its own `require`, where each module gets its own globals and can pause.
- Feat: `Error::location` is public. It's the `name:line` of the first problem, for when an error has to become a string.

## [3.6.2] - 2026-12-11

Two fixes: the checker lets an intersection type fit itself, and `coroutine.running()` returns one value like Luau's. If a script used the second one to ask whether it's on the main thread, that's `nil` now. Saved chunks are still format 7.

- Fix: An intersection type fits itself now. A table with an overloaded function in it, like `task` with generic overloads next to a thread one, couldn't be passed to `table.freeze` (or anything else generic), it was "could not be converted" into its own type, even in nonstrict.
- Fix: `coroutine.running()` returns just the thread, like Luau's. It used to return whether it was the main thread too (Lua 5.2 does), so `task.cancel(coroutine.running())` was an argument count error.

## [3.6.1] - 2026-12-11

One type checker fix: a class with an index hook takes a key that's only known at run time, like `t[name]`. It's a patch, nothing else changed, and saved chunks are still format 7.

- Fix: The checker lets a class with an index hook take a key it only knows at run time, like `t[name]` with `name` a `string`. It used to say "Cannot index a value of type ... with 'string'" unless the key was a literal.

## [3.6.0] - 2026-12-10

3.6 is a speed bump you have to ask for. The new `unsafe-dispatch` feature lets the dispatch loop skip bounds checks the verifier already covers, for 1 to 17% fewer instructions on the benchmarks. It's off by default, so without it nothing changes and there's still no `unsafe` in Rhue. The only other change is `LuaClosure` being `#[non_exhaustive]`, which only matters if you were building closures by hand through `rhue-vm`.

- Feat: An `unsafe-dispatch` feature (on `rhue` and `rhue-vm`, off by default) for a faster dispatch loop, 1 to 17% fewer instructions on the benchmarks, up to −16.5% on `loops`. It keeps a pointer to the running frame's registers instead of bounds-checking them, and fetches instructions without checking what the verifier already proved. Miri and a debug-build guard check it. With it on, `Vm::load` verifies every chunk itself and panics on bad bytecode.
- Changed: `rhue_vm::heap::LuaClosure` is `#[non_exhaustive]`, so only `rhue-vm` can make one. Nothing outside it did.

## [3.5.0] - 2026-12-10

Strings are bytes now, like Luau's, so `"\xff"` and `string.char(200)` are one byte each, and `string.pack`/`unpack` are in for binary data. It's a minor: valid UTF-8 text works the same as on 3.4, and hosts only see the new `Value::Bytes` for strings that aren't. Saved chunks are format 7, and older ones still load. What can change a script's output is below under Changed.

- Feat: Strings are bytes now, like Luau's. `"\xff"` used to be a compile error, now it's a one-byte string, and `string.char`, `sub`, patterns and buffers all give back exactly the bytes. Text that's valid UTF-8 is stored and handled the same as before.
- Feat: Added `string.pack`, `string.unpack` and `string.packsize`, ported from Lua 5.3 with the same formats and errors.
- Feat: Added `utf8.charpattern`.
- Feat: `Value::Bytes` is what a host sees for a string that isn't UTF-8, and it can hand one back in. Asking for a `String` or `Rc<str>` gets an error instead of mangled text.
- Feat: Saved chunks are format 7, which adds a constant kind for strings that aren't UTF-8. Every older format still loads.

### Changed

- `string.char(200)` is the byte 200 now, not the character U+00C8 (two bytes). `%c` in `string.format` is a byte too.
- `string.sub` and patterns that cut a character in half give back that half, where they used to give U+FFFD. Put the halves back together and you get the character.
- `buffer.tostring` and `buffer.readstring` don't refuse bytes that aren't UTF-8 anymore.
- `utf8.codepoint`, `utf8.codes` and `utf8.len` see the real bytes, so a bad byte errors (or `len` returns `nil` and where it is) like Lua's.

## [3.4.1] - 2026-12-10

Two type checker fixes: a host class's own `*` with a vector on the other side, and `any` arithmetic in nonstrict, which came out as a number. It's a patch, nothing else changed, and saved chunks are still format 6.

- Fix: A host class with its own `*` for vectors (`transform * vector`) type-checks now. The checker used to reject anything but a number next to a vector before it looked at the other side's metamethods.
- Fix: In `--!nonstrict`, arithmetic on `any` is `any`, like in Luau, so `(a - b).Magnitude` on unannotated locals isn't an error anymore.

## [3.4.0] - 2026-12-09

The rest of Luau's `math`, plus `_VERSION` and `gcinfo`, and the table functions Luau deprecated for older scripts, off unless the host turns them on. It's a minor, everything that worked on 3.3 works the same, and saved chunks are still format 6.

- Feat: Added the rest of Luau's `math`: `atan2`, `atan`, `asin`, `acos`, `sinh`, `cosh`, `tanh`, `pow`, `log10`, `deg`, `rad`, `modf`, `frexp`, `ldexp` and `map`. `atan2`, `deg` and `rad` (and `sin` and `cos`, which didn't have one) get fast paths, since camera code calls them every frame.
- Feat: Added `_VERSION` (`"Luau"`, so scripts that check for Luau take that branch) and `gcinfo()`.
- Feat: `Engine::allow_deprecated` puts back what Luau deprecated, one function at a time: `table.getn`, `maxn`, `foreach` and `foreachi`. They're off by default, and `rhue --deprecated` turns them all on.

## [3.3.0] - 2026-12-05

Things a big host needed. Errors hand out their stack as data, the collector can run when the host says or a little at a time, tasks can pause where they run out instead of dying and debuggers can park them, `require` types and takes host values, and natives can call script functions that yield. Editor features keep working while a file doesn't parse, and starting a thread costs about a third less. It's a minor, everything that worked on 3.2 works the same, and saved chunks are still format 6.

- Feat: `Error::traceback()` gives a runtime error's stack as frames (function, source, line), innermost first, so a host can link each one to its script instead of parsing the rendered text. Empty for errors that never ran.
- Feat: `Engine::set_auto_gc(false)` stops the collector from running on its own, so a host can call `gc()` between frames instead. Going over the memory limit and `collectgarbage()` still collect.
- Feat: `Engine::set_incremental_gc(true)` collects a little at a time between instructions instead of stopping the script for a whole collection. The slowest frame on a 300k-table heap went from 30 to 60ms down to 5 to 7. Off by default for now.
- Feat: `Engine::gc_step(kb)` and `collectgarbage("step")` do one slice of collecting and return true when that finished a cycle.
- Feat: `Engine::set_pause_on_budget(true)` makes a task that runs out of instructions pause instead of dying. It shows up as `TaskState::Paused`, and the next resume or `step` carries on from the same instruction with a fresh budget.
- Feat: Debug hooks can `park()` a task where they fired, so a debugger can stop on a breakpoint without blocking the host. `can_park()` says whether that works there, and `Vm::thread_paused` says why a thread stopped.
- Feat: `Engine::set_module_path_resolver` lets the checker type `require(script.Parent.Foo)`. The host gets the requiring chunk's name and the path of names and says which module that is. Nothing back means `any`.
- Feat: `Engine::set_module_value_resolver` lets the built-in `require` take a host value, like `require(script.Parent.Gun)`. The host says which module name it is, and it shares the cache with `require("Gun")`, so it still runs once.
- Feat: `docs/reflection-hosts.md` goes through putting a host with its own reflection on Rhue (one handle type, classes from data, a script per environment, events, stopping scripts), with a table for moving over from Rhai. `cargo run -p rhue --example reflection` is the same thing in one file.
- Feat: `docs/embedding.md` says to take `Rc<str>` instead of `String` in natives that get called a lot. It's the script's own string, so there's no copy, about 20ns a call against 100ns or more for `String`.
- Feat: Added `math.lerp` and `math.noise`, the same as Luau's. Noise uses Luau's permutation table and f32 maths, so a script gets the same values it would in Luau.
- Feat: `ScriptError::call_then` lets a native call a script function that can yield. Rhue makes the call as if the script had, so the callback can `task.wait` or yield, and a closure gets its results after. `NativeError::call_then` is the same thing in `rhue-vm`.
- Feat: Hover, go to definition, inlay hints and the outline keep working while a file has syntax errors. They use whatever parsed, and a missing `end` or a half-typed `local x =` doesn't take the rest of the file with it. Only the syntax errors show until it parses again.
- Feat: Starting a thread is cheaper. A new coroutine or task takes the stack of one that finished instead of growing its own from nothing, so creating, running and finishing a short one takes about 35% fewer instructions, and `spawn_function` about 39% fewer.

## [3.2.0] - 2026-11-29

Cheaper calls and library lookups. Script functions calling each other build frames in place now, and `math.floor` and the like get cached instead of looked up twice per call, so `natives` runs in 13% fewer instructions and `fib` in 9%, and nothing got more than 0.2% slower. Nothing in the API changed, but saved chunks are format 6 (5 and 4 still load).

- Fix: Calling a script function from a script is cheaper. Its frame got smaller and gets built where it goes instead of being moved there, so recursive code like `fib` runs in about 9% fewer instructions.
- Fix: `math.floor`, `string.sub` and other library functions get looked up once and cached, instead of twice per call. Anything that could change the answer (reassigning the global, a table that isn't frozen, an environment) still looks them up every time.
- Fix: Saved chunks are format 6 now. Format 5 and 4 chunks still load, and an older Rhue refuses a format 6 chunk instead of misreading it.

## [3.1.0] - 2026-11-28

Faster, four rounds of perf work after 3.0. Host objects got the most out of it: `instances` runs in about half the instructions it did, and Rhue beats Luau there now. It's a minor, nothing in the API changed, but two things can show. Closures that capture nothing compare equal now, the way they do in Luau, and saved chunks are format 5 (4 still loads).

- Fix: Faster table indexing with numbers. Checking a key was a whole number went through libm on most x86-64 builds.
- Fix: The collector runs less often for scripts that make lots of closures. They were being charged for constants they share.
- Fix: `..`, string interpolation and `tostring` allocate less, and whole numbers format without going through float formatting.
- Fix: `string.match`, `gmatch` and `gsub` stop copying every capture twice, and `gsub` hands back the original string when it replaced nothing.
- Fix: Tail calls don't allocate anymore once a few have run.
- Fix: Appending to a list (`t[#t + 1] = v`, `table.move` onto the end) skips the hash part when there isn't one.
- Fix: Registered functions are cheaper to call. The calling frame only gets moved aside when the function actually calls back into a script, and numbers, booleans and vectors convert straight from the VM's values.
- Fix: Number, boolean and vector properties on userdata and handle classes get read and written without a native call. Anything else, wrong types and busy objects included, takes the old path and errors the same way.
- Fix: Passing a host object to a registered function costs one allocation less, and keeping objects pinned for the host doesn't use SipHash anymore.
- Fix: Setting a property on a host object stopped pinning the object just to skip past it.
- Fix: Making a closure is cheaper when it captures locals nothing ever writes. They get copied in when the closure's made, so there's no open upvalue to track and close later.
- Fix: A closure that would come out the same every time gets made once and reused, like Luau's `DUPCLOSURE`: one capturing nothing, or only top-level locals nothing writes. That means `mk() == mk()` is now `true` for `local function mk() return function() end end`, same as in Luau.
- Fix: Saved chunks are format 5 now. Format 4 chunks (everything 1.0 to 3.0 saved) still load, and an older Rhue refuses a format 5 chunk instead of misreading it.
- Fix: `string.find`, `match`, `gmatch` and `gsub` skip straight to where a match could start when the pattern begins with a plain character, a class like `%d` or a set, instead of trying every position.
- Fix: Builtins with a fast path (`math.floor`, `math.max` and friends) put their result straight into place when the call wants one value.
- Fix: Script functions called from natives (a `table.sort` comparator, a `gsub` replacement function) hand back their results without going through a growable list.
- Fix: The README said to add `rhue = "2"`, it says `"3"` now.

## [3.0.0] - 2026-11-28

The class model. One Rust type can stand behind a whole tree of classes now, host objects keep their identity, they can have operators, and definitions files let the tools check scripts without the host. Plus everything that was going to be 2.3, since that never got its own release.

It's a major because the libraries come frozen now and `rhue_types` changed shape. `docs/migrating.md` says what a 2.x host has to check, and how to move a handle host over to class trees.

### Breaking

- Changed: `Engine::new` freezes the library tables, so scripts can't write to `math`, `string` and the rest. `Engine::unfrozen` makes an engine that doesn't, for scripts that add their own helpers there.
- Changed: `@` is a token, so a stray one in a script is a parse error now instead of a lex error.
- Changed: `rhue_types::Env::declare_class` takes the class's parent, `None` for a class without one.
- Changed: `rhue_types::ClassType` has an `index` field, the type an index hook gives.
- Changed: `rhue_types::ClassType` has a `class_params` field, the methods that take a class name.
- Changed: `rhue_types::ClassType` has an `operators` field, and `Env::declare_operator` adds to it.

### Host classes

- Feat: `Engine::define_class` makes classes whose objects are all one host handle type, with parents: a `Box` that's a `Shape` that's a `Node`. Members get `&H` and no `RefCell`, a child has its parent's members, and the checker takes a child wherever its parent goes. `extend_class` adds members later.
- Feat: Handle class getters and setters can take the `Context` and fail (`getter_with`, `setter_with`), so a setter can refuse a value or fire a changed signal. `getter_dyn`, `setter_dyn`, `property_dyn` and `method_dyn` take script types as strings, for hosts that register classes from their own reflection data.
- Feat: `ClassBuilder::index` gives a class a hook for names that aren't members, for children by name (`world.Box`). Members come first, and `Engine::declare_index` tells the checker what the hook returns.
- Feat: `Context::object(&class, id, make)` gives back the script object for a host object id if scripts already have one, so the same object reached twice is `==` and the same table key.
- Feat: Weak tables. `__mode` with `"k"`, `"v"` or `"kv"` on the metatable, as in Luau.
- Feat: Operators on host classes. `TypeBuilder::operator` and `ClassBuilder::operator` take an `Operator` (arithmetic, `Unm`, `Concat`, `Len`, `Eq`, `Lt`, `Le`, `ToString`, `Call`, `Iter`), and giving one more than once overloads it by operand type, so `Vec2 * Vec2`, `Vec2 * number` and `number * Vec2` all work. The checker picks the same overload, and errors when none takes the operands.
- Feat: Definitions files can have operators, `function __add(self, arg1: Vec2): Vec2`, and one with the object second (`2 * v`) can leave out `self`.
- Feat: `Engine::vector` gives the built-in `vector` host properties and methods (`v.Magnitude`, `v:Dot(w)`) and a constructor table under a name the host picks (`Vector3.new`). The checker knows them too, and `v.x` costs the same.
- Feat: Method calls on host objects (`obj:Method()`) are cached per call site, about 1.4% fewer instructions on `bench/instances.rhue`.
- Feat: Userdata methods can take `&T` instead of `&mut T`. They borrow the object shared, so a callback the method calls can read the same object without getting "already in use".

### Types and tools

- Feat: Definitions files (`.d.rhue`), Luau's declaration syntax for what a host has. `Engine::definitions` writes one, `Engine::load_definitions` reads one, and `Engine::check_definitions` lists what a file has that the engine doesn't, for a test that keeps a checked-in one honest.
- Feat: `rhue --check --definitions FILE` checks against a host's definitions file. `rhue-lsp` reads the `rhue.definitions` setting, or every `*.d.rhue` at the top of the workspace, and shows a definitions file's own errors.
- Feat: Class names as strings. `@class(param)` in a definitions file, or `Engine::declare_class_param` and `declare_global_class_param`, says an argument names a class, so `FindFirstChildOfClass("Box")` is a `Box?`, `Instance.new("Box")` is a `Box`, and `if n:IsA("Box") then` makes `n` a `Box`. A literal that isn't a class is an error in strict scripts.

### Threads, tasks and the sandbox

- Feat: Hosts can hang their own data on threads (`Context::set_thread_data`) and environments (`Environment::set_data`), and a native can find the environment its caller runs in with `Context::caller_environment`. `Thread` works as a map key now.
- Feat: `Engine::spawn_chunk` and `spawn_chunk_in` start an already compiled chunk as a task, so one script can run as many tasks (in as many environments) without compiling it each time.
- Feat: `Engine::set_max_call_depth` lowers how deep script calls can nest before `stack overflow`. It's 10,000 by default, which is also the most.
- Feat: `pcall` and `xpcall` work directly around a native that yields, so `pcall(require, m)` can wait on the host. `pcall(coroutine.yield, x)` yields now too, instead of erroring.
- Feat: `Engine::resume_error` and `Context::resume_error` resume a waiting script so the call it waited in raises instead. Under `pcall` that gives `false, err`, for a native that waited on the host and then failed.
- Feat: `Context::kill_thread` and `cancel_thread` stop a thread in any state, and scripts can't catch it. `coroutine.resume` sees a dead coroutine, the host gets an error with `is_killed()`, and a killed task isn't an error `step()` reports. `Context::thread_end` says how a thread ended.
- Feat: `Engine::freeze_libraries` makes `math`, `string`, `table` and the other library tables read-only, along with the metatable strings share. Without it a script in one environment could replace `math.floor` or `string.format` for every other environment and the host.
- Fix: Async natives are plain natives now, without the script wrapper they used to sit in. Tracebacks lose the `[async name]` frame, and an error from one is raised at the script's own call.
- Fix: The "attempt to yield across a C-call boundary" error says R-call now, since Rhue is Rust and not C, and it names the native in the way (`table.sort`'s comparator says 'sort') and says to wait before or after calling it. Yielding outside a coroutine says what to use instead.

### Docs

- Feat: `docs/migrating.md` says what a 2.x host has to check for 3.0, and walks a host with one handle type over to class trees.

## [2.2.0] - 2026-11-20

The rest of the tech debt audit. It's a minor since `Engine::set_clock` and the two new libraries are new API.

- Feat: `Engine::set_clock`. `os.time`, `os.date`, `os.clock` and the `task` timers read the engine's clock now, so Rhue runs on `wasm32-unknown-unknown` once the host hands it one, and anywhere else scripts can be put on a fake clock. With no clock to read they're an error instead of a panic.
- Feat: `rhue-dap` is a library too. `rhue_dap::serve` runs the adapter over any pair of streams and `rhue_dap::run` is the session fed from a channel.
- Feat: So is `rhue-cli`, `rhue_cli::main(args)` is the whole command.
- Feat: `cargo xtask gen` writes `CHANGELOG.md` from `changelog/` and the README's benchmark table from `bench/results.json`, and `bench/compare --write` fills in `results.json`.
- Feat: Fuzz targets in `fuzz/` for compiling, loading chunks, patterns and running scripts.
- Fix: Every narrowing cast is checked or says why it can't overflow, and clippy's `cast_possible_truncation` is on for the whole workspace.
- Fix: syn 3, rustyline 17, lsp-server 0.10 and lsp-types 0.97.
- Fix: The README's language, embedding and tooling sections moved to `docs/`, with a list of where Rhue differs from Luau and a short page on how it works now.

## [2.1.0] - 2026-11-19

Fixes from reviewing 2.0.0. It's a minor and not a patch since `is_module_name` is new API.

- Fix: An interrupt reaches a loop that keeps calling pattern functions now. Each call used to hand the VM a fresh slice, so it never ran dry and never looked at the flag.
- Fix: `string.rep("", 1e12)` returns `""` instead of taking the host down trying to build it.
- Fix: `table.concat` with a huge `j` is an error `pcall` catches again, instead of using up the instruction limit before it even looks at the table.
- Feat: `rhue::is_module_name`. `module_paths` doesn't check names, so `require("/etc/passwd")` could reach outside the scripts folder. The CLI, test runner, language server, debugger and hot reload example all check first now.
- Fix: The README says which parts of the standard library count against the instruction limit, instead of all of it.
- Fix: CI tests `rhue` with its default features too.

## [2.0.0] - 2026-11-19

1.0.0 promised more than I meant it to, so 2.0.0 cleans up the API a day later instead of living with it for years. Nobody should have to wait for 3.0 just because a value kind got added.

### Breaking

- Feat: The public enums and data structs are `#[non_exhaustive]`, so new value kinds or error kinds can come in minor releases. A `match` on `Value` needs a `_` arm now.
- Feat: `HookMask` and `CompileOptions` can't be struct literals anymore, use `HookMask::new().line(true)` and `CompileOptions::new().fold_constants(false)`.
- Feat: `Engine::compile`, `load` and `compile_in` hand out a `Chunk` instead of an `Rc<Proto>`. It can be saved, disassembled and run, and what's inside is free to change between releases.
- Feat: `Engine::analyze`, `outline` and inlay hints are behind a `tooling` feature that isn't covered by semver. They're for the language server and change with it.
- Fix: Only chunk format 4 loads. Formats 1 to 3 never shipped.
- Fix: The internal crates are pinned to the exact same version as `rhue`, so `cargo update` can't mix and match them.

### Sandbox

- Fix: Natives count against the instruction limit and interrupts reach them. A `string.find` with a few `.-` in a row could hang a host that set every limit before.
- Feat: `Context::charge`, for host natives that do a lot of work in one call.

### Other

- Feat: `rhue::module_paths`, the one place `require("a.b")` turns into a path. The CLI, language server, debugger and test runner all use it.
- Feat: `bench/counts.sh` checks callgrind instruction counts against `bench/counts.json`. The budget change costs `patterns` about 2%.
- Feat: `CONTRIBUTING.md` and `SECURITY.md`.
- Fix: The tests are grouped by feature into two binaries instead of 32.

## [1.0.0] - 2026-11-18

### Release

- Feat: First release on crates.io, every crate at 1.0.0.
- Feat: The repository moved to [rhuelang/rhue](https://github.com/rhuelang/rhue), and the site's up at [rhue.dev](https://rhue.dev).
- Feat: `changelog/` and `bench/results.json`, what rhue.dev reads for its changelog, "What's next" and benchmark table.

### Hot reload (milestone 26)

- Feat: `Engine::reload_module` swaps a module over to new source while scripts keep running. Functions change in place, so every handle to them runs the new code.
- Feat: State carries over. The module's tables stay the same tables and keep their values, and locals its functions capture keep theirs.
- Feat: A broken edit (syntax, types, or an error while it runs) changes nothing and comes back as an `Err`.
- Feat: `Engine::reload` asks the loader again, `Engine::loaded_modules` lists what's been `require`d, and `Context::reload_module` reloads from inside a native or a debug hook.
- Feat: Checked code compiled after a reload sees the module's new type.
- Feat: `rhue-dap` reloads a module when you save it mid-session.
- Feat: The `hot_reload` example, a game loop that reloads modules when their files change.

### Async hosts (milestone 25)

- Feat: Async Rust functions scripts can call and wait on (`register_async`). An `Err` gets raised where the script called it.
- Feat: `eval_async`, `call_async` and `run_until_idle` to run those scripts. Dropping the future cancels the script.
- Feat: `task.wait` and `task.delay` run on real time under the async drivers, through whatever sleep function the host passes to `set_sleep`.
- Feat: `interrupt_handle()` stops a running or waiting script from any thread. Doesn't cost anything until the instruction budget's slice runs out.
- Feat: `Error::is_interrupted`, and the `async_host` example on tokio.

### Release readiness (milestone 24)

- Continuous integration on GitHub Actions: build and tests on Linux, macOS
  and Windows, the examples, the benchmark scripts' expected results,
  `rustfmt`, clippy with warnings denied, docs with warnings denied, a build
  on the minimum Rust version, and `cargo package` for every crate.
- Crate metadata for crates.io (descriptions, keywords, categories, versioned
  internal dependencies) and the `LICENSE-MIT` and `LICENSE-APACHE` files the
  license field already named.
- Every public item of the `rhue` crate is documented (`missing_docs` is now
  a warning there), with runnable examples for sandboxing, modules and
  compiled chunks, and tasks.
- Examples: `hello`, `sandbox`, `modules` and `tasks`, alongside `embed`.
- `.gitattributes` keeps line endings LF on every platform.

### Changed

- The minimum supported Rust version is 1.88, not 1.85: the code uses let
  chains, which became stable in 1.88. CI now checks it.

### Performance IV: calls (milestone 23)

- Cheaper Lua calls and returns.
- Fast paths for common builtins (`type`, `setmetatable`, `rawget`, `math.*`,
  `string.len`/`byte`/`sub`, the `pairs` and `ipairs` iterators). They belong
  to the function value, so a script that shadows a builtin calls its own.
- Coroutine switches that allocate nothing and swap state in place.
- `rhue_vm::Native` has a new public field, `fast`.

### Performance III (milestone 22)

- Table templates (`DUPTABLE`): constructors with constant keys make their
  tables with the keys in place.
- `table.move`, and a `table.create` that fills in one step.
- The `arrays` benchmark. Saved chunks are format 4 (older ones still load).

### Tooling III (milestone 21)

- An interactive REPL: multi-line input, history, readable tables, `:type`.
- `rhue test`, a test runner with Jest-style `expect` matchers.

### Vectors (milestone 20)

- Luau's `vector` value, its arithmetic, the `vector` library and a `vector`
  type, with `[f32; 3]` conversions for natives.

### Embedding II (milestone 19)

- Natives that suspend the script (`Engine::spawn`, `resume`), a host-driven
  `task` library, environments with their own globals, and `serde`
  conversions behind a feature flag.

### Standard library II (milestone 18)

- `bit32`, `buffer` (a new value type), `table.freeze`/`isfrozen`/`clone`,
  and `debug.traceback`/`debug.info`.

### Editor II (milestone 17)

- Inlay hints, document and workspace symbols, semantic tokens, quick fixes,
  and navigation across modules in `rhue-lsp`.

### Types II (milestone 16)

- Fields that methods add to `self`, read-only and write-only properties,
  flow typing through loops, and exact recursive types in saved chunks.

### Performance II (milestone 15)

- Constant tables cached per prototype, cheaper upvalues, a linear-time
  checker on long functions, and comparisons with Luau and Rhai.

### Types that travel (milestone 14)

- Generic type packs and defaults, flow typing of `local x` declared without
  a value, and types saved with chunks and module exports.

### Saved chunks and incremental tooling (milestone 13)

- Serialized bytecode (loaded without parsing, gated by the verifier),
  incremental re-analysis in the language server, conditional breakpoints,
  logpoints and expression evaluation in the debugger.

### Debugging (milestone 12)

- A host debug API (hooks, breakpoints, inspecting suspended frames) and a
  Debug Adapter Protocol server; rename and signature help in the language
  server.

### Tooling (milestone 11)

- `rhue-lsp` (diagnostics, hover, definition, references, completion,
  formatting) and `rhue fmt`.

### Patterns and modules (milestone 10)

- Lua patterns, `utf8`, a sandbox-safe `os`, and `require` with
  host-provided, typed modules.

### Coroutines (milestone 9)

- Coroutines (yielding across `pcall` and metamethods, host resume),
  metamethods in the dispatch loop, typed `self` in class methods.

### Language completeness (milestone 8)

- String interpolation, metatables and typed `setmetatable` classes, tail
  calls, and a memory limit.

### Performance and the verifier (milestone 7)

- A faster interpreter (inline caches, fused comparisons, small hash parts)
  and a bytecode verifier every chunk passes before it runs.

### Type checker (milestone 6)

- Luau type syntax, `--!strict`/`--!nonstrict`, narrowing, generics, and
  typed host declarations.

### Embedding (milestone 5)

- Typed `register`, calling scripts from Rust, re-entrant natives, and
  `#[derive(UserData)]`.

### Tables and the collector (milestone 4)

- Tables, methods, generic `for`, `pcall`, a mark-and-sweep collector, and
  the `table`, `string` and `math` libraries.

### Functions (milestone 3)

- Functions, multiple returns, varargs, closures and upvalues, the standard
  library's core, and tracebacks.

### Statements (milestone 2)

- Locals, assignment, comparisons, `and`/`or`, control flow, strings,
  globals, and the resolver.

### Expressions (milestone 1)

- Arithmetic expressions compiled to bytecode and run by the VM.
