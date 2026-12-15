- Fix: Nested calls don't crash the host anymore. Around 900 of them inside each other (`f(f(f(...)))`) ran the checker out of stack, in nonstrict too, and that takes the whole process down. Types nested that deep did the same.
- Fix: Types that hold the same thing more than once check quickly. Every `{ a = t, b = t }` around the last one doubled the time, so under 30 lines of `--!strict` could hang the engine. Aliases that mention each other had it too, and so did big tables of methods (2,000 took 10 seconds, now it's under one).
- Fix: Huge types get cut off with `...` in errors and hovers. One message came out at 50 MB.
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
