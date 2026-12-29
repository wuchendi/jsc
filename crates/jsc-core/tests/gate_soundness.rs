//! Integration tests: the binary-data gate (DESIGN.md §6.4) opens whenever
//! the program holds the global object, in every form it can take — an
//! escaping `globalThis` (which lowers to a global-object lookup), an alias
//! of it, a top-level `this` — so a binary-data constructor found by a
//! computed name runs instead of reaching a stubbed body. The same holds for
//! the `BigInt` gate (DESIGN.md §6.10.9): a `BigInt` found that way must not
//! take the Number-only operator code.
#![allow(clippy::expect_used, clippy::panic)]

mod common;
use common::{exec_with, gc_stress_from_env};
use jsc_core::emit::{CompileOptions, StackGuard};

fn options(full_runtime: bool) -> CompileOptions {
    CompileOptions {
        print_completion: false,
        gc_stress: gc_stress_from_env(),
        stack_guard: StackGuard::Runner,
        full_runtime,
    }
}

/// Assert `src` prints `expected` with the shaken and with the full runtime.
fn prints(src: &str, expected: &str) {
    for full_runtime in [false, true] {
        let done = exec_with(src, options(full_runtime)).expect("compiles and does not trap");
        assert_eq!(
            (done.code, done.stdout.trim(), done.stderr.as_str()),
            (0, expected, ""),
            "`{src}` with full_runtime = {full_runtime}"
        );
    }
}

#[test]
fn computed_global_typed_array() {
    prints(
        r#"let k = "Uint8" + "Array"; console.log(new globalThis[k](2).length)"#,
        "2",
    );
    prints(
        r#"let k = "Uint8" + "Array"; console.log(new globalThis[k](2))"#,
        "Uint8Array(2) [ 0, 0 ]",
    );
}

#[test]
fn computed_global_array_buffer() {
    prints(
        r#"let k = "Array" + "Buffer"; console.log(new globalThis[k](2).byteLength)"#,
        "2",
    );
}

#[test]
fn computed_global_data_view() {
    prints(
        r#"let k = "Data" + "View"; console.log(new globalThis[k](new ArrayBuffer(4)).byteLength)"#,
        "4",
    );
    prints(
        r#"let k = "Data" + "View"; let b = "Array" + "Buffer"; console.log(new globalThis[k](new globalThis[b](4)).byteLength)"#,
        "4",
    );
}

#[test]
fn global_alias_static_member() {
    prints(
        "let o = globalThis; console.log(new o.Int8Array(1).length)",
        "1",
    );
}

#[test]
fn top_level_this_computed_key() {
    prints(
        r#"let k = "Uint8" + "Array"; console.log(new this[k](2).length)"#,
        "2",
    );
    prints(
        r#"let k = "Array" + "Buffer"; console.log(new this[k](2).byteLength)"#,
        "2",
    );
    prints(
        r#"let k = "Data" + "View"; let b = "Array" + "Buffer"; console.log(new this[k](new this[b](4)).byteLength)"#,
        "4",
    );
    prints(
        r#"const f = (k) => new this[k](2); console.log(f("Uint8" + "Array").length)"#,
        "2",
    );
}

#[test]
fn global_alias_computed_key() {
    prints(
        r#"const g = globalThis; let k = "Uint8" + "Array"; console.log(new g[k](2).length)"#,
        "2",
    );
    prints(
        r#"const g = globalThis; let k = "Array" + "Buffer"; console.log(new g[k](2).byteLength)"#,
        "2",
    );
    prints(
        r#"const g = globalThis; let k = "Data" + "View"; let b = "Array" + "Buffer"; console.log(new g[k](new g[b](4)).byteLength)"#,
        "4",
    );
}

/// The computed key written inline (no `let`).
#[test]
fn inline_computed_global_key() {
    prints(
        r#"console.log(new globalThis["Uint8" + "Array"](2).length)"#,
        "2",
    );
    prints(
        r#"console.log(new globalThis["Array" + "Buffer"](2).byteLength)"#,
        "2",
    );
}

#[test]
fn computed_global_inside_a_function() {
    prints(
        r#"function f(k) { return new globalThis[k](3); } console.log(f("Uint8" + "Array").length)"#,
        "3",
    );
}

/// The inline forms exactly as written in the report (no spaces around `+`).
#[test]
fn inline_computed_global_key_unspaced() {
    prints(
        r#"console.log(new globalThis["Uint8"+"Array"](2).length)"#,
        "2",
    );
    prints(
        r#"console.log(new globalThis["Array"+"Buffer"](2).byteLength)"#,
        "2",
    );
}

#[test]
fn computed_global_bigint() {
    prints(
        r#"let k = "Big" + "Int"; let x = globalThis[k](5); console.log(x * x, x > 2)"#,
        "25n true",
    );
    prints(
        r#"const g = globalThis; const B = g["Big" + "Int"]; const y = B(7); console.log(y * y, -y, y ** 2n, y > 6, y + 1n)"#,
        "49n -7n 49n true 8n",
    );
    prints(
        r#"let k = "Big" + "Int"; let x = this[k](3); console.log(x * x)"#,
        "9n",
    );
}

/// With the `BigInt` gate closed the always-present helpers carry no `BigInt`
/// arm (DESIGN.md §6.10.9); the paths they keep still behave.
#[test]
fn gate_closed_helpers_without_bigint_arms() {
    prints(
        "const m = new Map([[1, 'a'], [-0, 'z']]); const s = new Set([NaN, 2]); \
         console.log(m.get(1), m.get(0), s.has(NaN), s.has(3))",
        "a z true false",
    );
    prints(
        "console.log(1 == '1', null == undefined, 0 == '', ({}) == '[object Object]', 2 == true)",
        "true true true true false",
    );
    prints(
        "console.log(String(1.5), String(null), String(true), String([1, 2]), typeof 'x', typeof {})",
        "1.5 null true 1,2 string object",
    );
    prints(
        "console.log(JSON.stringify({ a: [1, 'b', null], c: true }))",
        r#"{"a":[1,"b",null],"c":true}"#,
    );
    prints(
        "console.log(typeof Object(1), Object('ab').length, Object.keys({ p: 1 }).length)",
        "object 2 1",
    );
    prints(
        "try { const n = null; n.p; } catch (e) { console.log(e instanceof TypeError) }",
        "true",
    );
}

/// The disposal gate (DESIGN.md §7.10.5) opens on the global object: a
/// `SuppressedError` found by a computed name constructs.
#[test]
fn computed_global_suppressed_error() {
    prints(
        r#"let k = "Suppressed" + "Error"; const e = new globalThis[k](1, 2, "m"); console.log(e.error, e.suppressed, e.message)"#,
        "1 2 m",
    );
    prints(
        r#"let k = "async" + "Dispose"; console.log(typeof Symbol[k], String(Symbol[k]))"#,
        "symbol Symbol(Symbol.asyncDispose)",
    );
}

/// The disposal gate opens on the `SuppressedError` identifier, which lowers
/// to the constructor intrinsic rather than a global lookup: constructed by
/// name or subclassed, its body runs with the shaken and the full runtime.
#[test]
fn named_suppressed_error_opens_the_disposal_gate() {
    prints(
        r#"const e = new SuppressedError(1, 2, "m"); console.log(e.error, e.suppressed, e.message)"#,
        "1 2 m",
    );
    prints(
        r#"class E extends SuppressedError {} const e = new E(1, 2, "m"); console.log(e instanceof SuppressedError, e.error, e.message)"#,
        "true 1 m",
    );
    prints(
        r#"const S = SuppressedError; console.log(S.name, S.length, S.prototype.name, String(S(0, 0, "x")))"#,
        "SuppressedError 3 SuppressedError SuppressedError: x",
    );
}
