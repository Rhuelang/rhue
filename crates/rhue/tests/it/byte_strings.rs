//! Strings are bytes, like Luau's: `"\xff"`, `string.char(200)`,
//! `string.pack` and buffers can all make strings that aren't UTF-8, and they
//! work like any other string.

use std::rc::Rc;

use rhue::{Engine, Value, Variadic};

fn run(e: &mut Engine, src: &str) -> String {
    let vals: Vec<Value> = e
        .eval_as::<Variadic<Value>>(src)
        .unwrap_or_else(|err| panic!("{src}\n{}", err.render(false)))
        .0;
    vals.iter()
        .map(|v| v.to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

fn error(src: &str) -> String {
    match Engine::new().eval_as::<Value>(src) {
        Ok(v) => panic!("{src} returned {v}"),
        Err(err) => err.diagnostic().message.clone(),
    }
}

#[test]
fn byte_escapes_make_byte_strings() {
    let mut e = Engine::new();
    assert_eq!(
        run(
            &mut e,
            r#"local s = "\xff\0a\200" return #s, s:byte(1, -1)"#
        ),
        "4, 255, 0, 97, 200"
    );
    assert_eq!(
        run(&mut e, r#"return type("\xff"), "\xff" == string.char(255)"#),
        "string, true"
    );
    // the same bytes are the same string, however they were made
    assert_eq!(
        run(
            &mut e,
            r#"local t = {["\xC3"] = 1} return t[string.char(195)], t[("é"):sub(1, 1)]"#
        ),
        "1, 1"
    );
    // halves of a character put back together make the character
    assert_eq!(
        run(
            &mut e,
            r#"local a, b = ("é"):sub(1, 1), ("é"):sub(2, 2) return a .. b == "é", #a"#
        ),
        "true, 1"
    );
    assert_eq!(
        run(&mut e, r#"return "\xff" .. 1 .. "\xfe" == "\xff1\xfe""#),
        "true"
    );
    assert_eq!(
        run(&mut e, r#"return "a\xff" < "a\xfe", "\xff" > "z""#),
        "false, true"
    );
    // interpolation and `tostring` keep the bytes too
    assert_eq!(
        run(&mut e, "local s = '\\xff' return #`{s}{s}`, #tostring(s)"),
        "2, 1"
    );
}

#[test]
fn string_library_works_on_bytes() {
    let mut e = Engine::new();
    let cases = [
        (
            r#"return #string.char(200, 255), string.char(200):byte()"#,
            "2, 200",
        ),
        (
            r#"return ("\xff"):rep(3, "\0") == "\xff\0\xff\0\xff""#,
            "true",
        ),
        (
            r#"return ("a\xffb"):upper() == "A\xffB", ("A\xffB"):lower() == "a\xffb""#,
            "true, true",
        ),
        // valid text still goes by characters
        (
            r#"return ("héllo"):upper(), ("héllo"):reverse()"#,
            "HÉLLO, olléh",
        ),
        (r#"return ("a\xffb"):reverse() == "b\xffa""#, "true"),
        (r#"return ("a\xffb"):find("\xff", 1, true)"#, "2, 2"),
        (r#"return ("x\xffy\xffz"):gsub("\xff", "-")"#, "x-y-z, 2"),
        (
            r#"return #("\xff,\xfe"):split(",")[2], ("\xff,\xfe"):split(",")[2]:byte()"#,
            "1, 254",
        ),
        (
            r#"return table.concat({"\xff", 1, "\xfe"}, "\0") == "\xff\0" .. "1\0\xfe""#,
            "true",
        ),
        (
            r#"return string.format("%s|%c|%q", "\xff", 200, "\xfe") == "\xff|\200|\"\xfe\"""#,
            "true",
        ),
        (
            r#"return string.format("[%5s][%-3s]", "é", "\xff") == "[    é][\xff  ]""#,
            "true",
        ),
    ];
    for (src, want) in cases {
        assert_eq!(run(&mut e, src), want, "{src}");
    }
    assert_eq!(
        error("return string.char(256)"),
        "invalid argument #1 to 'char' (value out of range)"
    );
}

#[test]
fn utf8_library_spots_bad_bytes() {
    let mut e = Engine::new();
    assert_eq!(run(&mut e, r#"return utf8.len("a\xffb")"#), "nil, 2");
    assert_eq!(run(&mut e, r#"return utf8.len("héllo")"#), "5");
    assert!(error(r#"return utf8.codepoint("\xff")"#).contains("invalid UTF-8 code"));
    assert!(error(r#"for _ in utf8.codes("a\xff") do end"#).contains("invalid UTF-8 code"));
    // Luau's charpattern, one character at a time
    assert_eq!(
        run(
            &mut e,
            "local n = 0 for _ in ('héllo→'):gmatch(utf8.charpattern) do n += 1 end return n, #utf8.charpattern"
        ),
        "6, 14"
    );
}

#[test]
fn buffers_round_trip_bytes() {
    let mut e = Engine::new();
    assert_eq!(
        run(
            &mut e,
            r#"local b = buffer.fromstring("\x01\xff\x00\xfe")
buffer.writestring(b, 2, "\x80")
return buffer.tostring(b) == "\x01\xff\x80\xfe", buffer.readstring(b, 1, 2) == "\xff\x80""#
        ),
        "true, true"
    );
}

#[test]
fn pack_unpack_and_packsize() {
    let mut e = Engine::new();
    let cases = [
        (
            r#"return string.unpack("<i4", string.pack("<i4", -100))"#,
            "-100, 5",
        ),
        (r#"return string.pack(">I2", 0xABCD) == "\xAB\xCD""#, "true"),
        (r#"return string.pack("<I2", 0xABCD) == "\xCD\xAB""#, "true"),
        (r#"return string.unpack("b B", "\xff\xff")"#, "-1, 255, 3"),
        (
            r#"return string.unpack("z s1 B d", string.pack("z s1 B d", "hi", "abc", 255, 1.5))"#,
            "hi, abc, 255, 1.5, 17",
        ),
        (
            r#"return string.unpack("f d n", string.pack("f d n", 0.5, 1e300, -0.25))"#,
            "0.5, 1e+300, -0.25, 21",
        ),
        (
            r#"return string.unpack("i16", string.pack("i16", -2))"#,
            "-2, 17",
        ),
        (
            r#"return string.unpack("<l L", string.pack("<l L", -5, 2^53))"#,
            "-5, 9007199254740992, 17",
        ),
        // 4 bytes, and so is the length of an `s`
        (
            r#"return string.unpack("<j J T", string.pack("<j J T", -5, 2^32 - 1, 7))"#,
            "-5, 4294967295, 7, 13",
        ),
        (
            r#"return string.packsize("j"), string.packsize("J"), string.packsize("T"), string.packsize("l"), string.packsize("!bj")"#,
            "4, 4, 4, 8, 8",
        ),
        (
            r#"return string.pack("<s", "ab") == "\2\0\0\0ab", string.pack(">s", "ab") == "\0\0\0\2ab""#,
            "true, true",
        ),
        (r#"return string.unpack("s", "\3\0\0\0abcd")"#, "abc, 8"),
        // a start before the string is its start
        (r#"return string.unpack("b", "abc", 0)"#, "97, 2"),
        (r#"return string.unpack("b", "abc", -10)"#, "97, 2"),
        (r#"return string.unpack("", "abc", 4)"#, "4"),
        (r#"return string.unpack("c3", "abcdef", 2)"#, "bcd, 5"),
        (r#"return string.unpack("c3", "abcdef", -3)"#, "def, 7"),
        (
            r#"return #string.pack("c5", "ab"), string.pack("c5", "ab") == "ab\0\0\0""#,
            "5, true",
        ),
        (
            r#"return string.unpack("!4 i1 Xi4 i4", string.pack("!4 i1 Xi4 i4", 1, 2))"#,
            "1, 2, 9",
        ),
        (
            r#"return string.packsize("i4i8"), string.packsize("!8 i1 i8"), string.packsize("x c10 d")"#,
            "12, 16, 19",
        ),
        // a number with a fraction gets truncated, like Luau
        (
            r#"return string.unpack("i4", string.pack("i4", -3.7))"#,
            "-3, 5",
        ),
    ];
    for (src, want) in cases {
        assert_eq!(run(&mut e, src), want, "{src}");
    }
    let errors = [
        (
            "string.pack('i1', 200)",
            "invalid argument #2 to 'pack' (integer overflow)",
        ),
        (
            "string.pack('j', 2^31)",
            "invalid argument #2 to 'pack' (integer overflow)",
        ),
        (
            "string.pack('T', 2^32)",
            "invalid argument #2 to 'pack' (unsigned overflow)",
        ),
        (
            "string.pack('I1', -1)",
            "invalid argument #2 to 'pack' (unsigned overflow)",
        ),
        (
            "string.pack('c2', 'abc')",
            "invalid argument #2 to 'pack' (string longer than given size)",
        ),
        (
            "string.pack('z', 'a\\0b')",
            "invalid argument #2 to 'pack' (string contains zeros)",
        ),
        (
            "string.pack('s1', ('x'):rep(256))",
            "invalid argument #2 to 'pack' (string length does not fit in given size)",
        ),
        (
            "string.pack('q', 1)",
            "invalid argument #1 to 'pack' (invalid format option 'q')",
        ),
        (
            "string.pack('i17', 1)",
            "invalid argument #1 to 'pack' (integral size (17) out of limits [1,16])",
        ),
        (
            "string.pack('c', 'a')",
            "invalid argument #1 to 'pack' (missing size for format option 'c')",
        ),
        (
            "string.pack('!3 i4', 1)",
            "invalid argument #1 to 'pack' (format asks for alignment not power of 2)",
        ),
        (
            "string.pack('X', 1)",
            "invalid argument #1 to 'pack' (invalid next option for option 'X')",
        ),
        (
            "string.pack('c1000000000', 'a')",
            "invalid argument #1 to 'pack' (format result too large)",
        ),
        (
            "string.packsize('s')",
            "invalid argument #1 to 'packsize' (variable-length format)",
        ),
        (
            "string.unpack('i4', 'ab')",
            "invalid argument #2 to 'unpack' (data string too short)",
        ),
        (
            "string.unpack('z', 'ab')",
            "invalid argument #2 to 'unpack' (unfinished string for format 'z')",
        ),
        (
            "string.unpack('b', 'a', 3)",
            "invalid argument #3 to 'unpack' (initial position out of string)",
        ),
        (
            "string.unpack('i9', ('\\1'):rep(9))",
            "invalid argument #2 to 'unpack' (9-byte integer does not fit into Lua Integer)",
        ),
    ];
    for (src, want) in errors {
        let got = error(src);
        assert!(got.ends_with(want), "{src}: {got}");
    }
}

#[test]
fn hosts_see_bytes_as_bytes() {
    let mut e = Engine::new();
    let v: Value = e.eval_as(r#"return "a\xffb""#).unwrap();
    assert_eq!(v, Value::Bytes(Rc::from(&b"a\xffb"[..])));
    assert_eq!(v.type_name(), "string");
    // valid UTF-8 always comes out as a `String`
    let v: Value = e.eval_as(r#"return "\xC3\xA9""#).unwrap();
    assert_eq!(v, Value::String(Rc::from("é")));
    // asking for text gets an error instead of mangled text
    let err = e.eval_as::<String>(r#"return "\xff""#).unwrap_err();
    assert!(
        err.to_string()
            .contains("string expected, got a string that isn't UTF-8"),
        "{err}"
    );
    // and they go back in as they came out
    e.set_global("blob", Value::Bytes(Rc::from(&b"\x00\xff"[..])));
    assert_eq!(
        run(&mut e, "return #blob, blob:byte(2), blob == '\\0\\xff'"),
        "2, 255, true"
    );
    e.set_global("text", Value::Bytes(Rc::from(&b"hi"[..])));
    let back: Value = e.eval_as("return text").unwrap();
    assert_eq!(back, Value::String(Rc::from("hi")));
}

#[test]
fn byte_constants_survive_saving() {
    let src = "--!strict\nlocal s: string = \"\\xff\\xfe\"\nreturn #s, s:byte(1)";
    let bytes = Engine::new().compile_to_bytes("b", src).unwrap();
    let mut e = Engine::new();
    let chunk = e.load(&bytes).unwrap();
    let out: Vec<String> = e
        .run(&chunk)
        .unwrap()
        .iter()
        .map(|v| v.to_string())
        .collect();
    assert_eq!(out, ["2", "255"]);
}

#[test]
fn checker_takes_byte_literals_as_strings() {
    let mut e = Engine::new();
    e.check(
        "t.rhue",
        "--!strict\nlocal s: string = \"\\xff\"\nlocal n: number = #s",
    )
    .unwrap();
    assert!(
        e.check("t.rhue", "--!strict\nlocal n: number = \"\\xff\"")
            .is_err()
    );
    // a type singleton still has to be UTF-8
    let err = e
        .check("t.rhue", "--!strict\ntype T = \"\\xff\"")
        .unwrap_err();
    assert!(err.to_string().contains("not valid UTF-8"), "{err}");
}

/// On purpose, Luau goes by byte here. Anything that isn't UTF-8 does go by byte.
#[test]
fn string_functions_go_by_character() {
    let mut e = Engine::new();
    let src = r#"return ("é"):upper(), ("É"):lower(), ("aé"):reverse(), #("aé"):split(""),
        ("%3s|%.1s"):format("é", "éa"), #"é", ("\xe9a"):reverse() == "a\xe9", #("\xe9a"):split("")"#;
    assert_eq!(run(&mut e, src), "É, é, éa, 2,   é|é, 2, true, 2");
}
