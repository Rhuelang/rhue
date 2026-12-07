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
