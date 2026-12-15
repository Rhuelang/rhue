- Fix: Nested calls don't crash the host anymore. Around 900 of them inside each other (`f(f(f(...)))`) ran the checker out of stack, in nonstrict too, and that takes the whole process down. Types nested that deep did the same.
- Fix: Types that hold the same thing more than once check quickly. Every `{ a = t, b = t }` around the last one doubled the time, so under 30 lines of `--!strict` could hang the engine. Aliases that mention each other had it too, and so did big tables of methods (2,000 took 10 seconds, now it's under one).
- Fix: Huge types get cut off with `...` in errors and hovers. One message came out at 50 MB.
- Fix: Passing tables, functions and host objects to natives doesn't allocate anymore once a few have gone through.
- Feat: Checking has a limit. A script that's still too much work gets "This code is too complex to type-check" instead of holding up the host. It goes by the script's size and not by time, so it's the same on every machine.

### Changed

- A type nested more than 200 deep is `any`.
