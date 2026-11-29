//! Member access / call / assignment on a `null` or `undefined` receiver throws
//! a branded `TypeError` with V8's message text; optional chaining still
//! short-circuits to `undefined`.

mod common;

use common::{assert_bool, assert_eval, assert_number, assert_str, assert_string, assert_uncaught};

#[test]
fn literal_receiver_read_throws() {
    assert_uncaught(
        "null.x",
        "TypeError: Cannot read properties of null (reading 'x')",
    );
    assert_uncaught(
        "undefined.x",
        "TypeError: Cannot read properties of undefined (reading 'x')",
    );
}

#[test]
fn variable_receiver_read_throws() {
    assert_uncaught(
        "let n = null; n.x",
        "TypeError: Cannot read properties of null (reading 'x')",
    );
}

#[test]
fn chained_read_throws() {
    assert_uncaught(
        "let x = {}; x.y.z",
        "TypeError: Cannot read properties of undefined (reading 'z')",
    );
}

#[test]
fn computed_read_uses_key_string() {
    assert_uncaught(
        "let u; u[0]",
        "TypeError: Cannot read properties of undefined (reading '0')",
    );
    assert_uncaught(
        "let n = null; let k = \"ab\"; n[k]",
        "TypeError: Cannot read properties of null (reading 'ab')",
    );
}

#[test]
fn method_call_on_nullish_throws() {
    assert_uncaught(
        "let n = null; n.f()",
        "TypeError: Cannot read properties of null (reading 'f')",
    );
    assert_uncaught(
        "null.f()",
        "TypeError: Cannot read properties of null (reading 'f')",
    );
    assert_uncaught(
        "undefined.f()",
        "TypeError: Cannot read properties of undefined (reading 'f')",
    );
    assert_uncaught(
        "let x = {}; x.y.f()",
        "TypeError: Cannot read properties of undefined (reading 'f')",
    );
}

#[test]
fn method_call_receiver_checked_before_arguments() {
    assert_str(
        "let log = \"\"; function g() { log = log + \"g\"; return 1; } \
         let n = null; try { n.f(g()) } catch (e) { log = log + \"c\" } log",
        "c",
    );
}

#[test]
fn assignment_on_nullish_throws() {
    assert_uncaught(
        "let n = null; n.x = 1",
        "TypeError: Cannot set properties of null (setting 'x')",
    );
    assert_uncaught(
        "let x = {}; x.y.z = 1",
        "TypeError: Cannot set properties of undefined (setting 'z')",
    );
}

#[test]
fn compound_assignment_on_nullish_throws() {
    assert_uncaught(
        "let x = {}; x.y.z += 1",
        "TypeError: Cannot read properties of undefined (reading 'z')",
    );
}

#[test]
fn thrown_error_is_catchable_type_error() {
    assert_bool(
        "let r = false; try { null.x } catch (e) { r = e instanceof TypeError } r",
        true,
    );
    assert_str(
        "let r = \"\"; try { let x = {}; x.y.z } catch (e) { r = e.message } r",
        "Cannot read properties of undefined (reading 'z')",
    );
    assert_str(
        "let r = \"\"; try { null.x } catch (e) { r = e.name } r",
        "TypeError",
    );
    assert_str(
        "let r = \"\"; try { let n = null; n.x = 1 } catch (e) { r = e.stack } r",
        "TypeError: Cannot set properties of null (setting 'x')",
    );
}

#[test]
fn throw_propagates_through_call_frames() {
    assert_uncaught(
        "function f(o) { return o.a; } function g() { return f(undefined); } g()",
        "TypeError: Cannot read properties of undefined (reading 'a')",
    );
    assert_str(
        "function f(o) { return o.a; } let r = \"\"; try { f(null) } catch (e) { r = e.message } r",
        "Cannot read properties of null (reading 'a')",
    );
}

#[test]
fn optional_chaining_short_circuits() {
    assert_eval("null?.x", "undefined");
    assert_eval("let x = {}; x.y?.z", "undefined");
    assert_eval("let x = {}; x.y?.z.w", "undefined");
    assert_eval("let n = null; n?.f()", "undefined");
    assert_eval("let u; u?.[0]", "undefined");
}

#[test]
fn non_nullish_receivers_unchanged() {
    assert_eval("let o = {}; o.missing", "undefined");
    assert_number("let a = [1, 2]; a[1]", 2.0);
    assert_str("let s = \"hi\"; s[0]", "h");
    assert_number("let m = new Map(); m.set(1, 2); m.size", 1.0);
    assert_number("let o = { a: 1 }; o.a += 2; o.a", 3.0);
}

#[test]
fn member_update_expressions() {
    assert_number("let o = { p: 1 }; o.p++", 1.0);
    assert_number("let o = { p: 1 }; o.p++; o.p", 2.0);
    assert_number("let o = { p: 2 }; ++o.p", 3.0);
    assert_number("let o = { p: 2 }; ++o.p; o.p", 3.0);
    assert_number("let o = { p: 5 }; o['p']--", 5.0);
    assert_number("let o = { p: 5 }; o['p']--; o.p", 4.0);
    assert_number("let o = { p: 5 }; --o.p", 4.0);
    assert_number("let a = [7, 8]; a[0]++; a[0]", 8.0);
    assert_number("let a = [7, 8]; let k = 1; a[k]--", 8.0);
    assert_number("let a = [7, 8]; let k = 1; a[k]--; a[1]", 7.0);
    assert_number("let o = { p: \"4\" }; o.p++; o.p", 5.0);
    assert_number("let o = { p: \"4\" }; o.p++", 4.0);
    assert_number(
        "let i = 0; let o = { p: 1 }; function k() { i = i + 1; return \"p\"; } o[k()]++; i",
        1.0,
    );
}

#[test]
fn member_update_on_nullish_throws_read_error() {
    assert_uncaught(
        "let x = {}; x.y.z++",
        "TypeError: Cannot read properties of undefined (reading 'z')",
    );
    assert_uncaught(
        "let n = null; --n.p",
        "TypeError: Cannot read properties of null (reading 'p')",
    );
}

#[test]
fn length_and_builtin_methods_on_nullish_throw() {
    assert_uncaught(
        "let n = null; n.length",
        "TypeError: Cannot read properties of null (reading 'length')",
    );
    assert_uncaught(
        "let x = {}; x.y.length",
        "TypeError: Cannot read properties of undefined (reading 'length')",
    );
    assert_uncaught(
        "let u; u.push(1)",
        "TypeError: Cannot read properties of undefined (reading 'push')",
    );
    assert_uncaught(
        "let n = null; n.toUpperCase()",
        "TypeError: Cannot read properties of null (reading 'toUpperCase')",
    );
    assert_uncaught(
        "let n = null; n.map((v) => v)",
        "TypeError: Cannot read properties of null (reading 'map')",
    );
    assert_uncaught(
        "let n = null; n.get(1)",
        "TypeError: Cannot read properties of null (reading 'get')",
    );
    assert_uncaught(
        "let n = null; n.getTime()",
        "TypeError: Cannot read properties of null (reading 'getTime')",
    );
    assert_bool(
        "let r = false; try { let n = null; n.length } catch (e) { r = e instanceof TypeError } r",
        true,
    );
}

#[test]
fn optional_chain_calls_take_spread_arguments() {
    assert_number(
        "function f(a, b, c) { return a + b + c } f?.(...[1, 2, 3])",
        6.0,
    );
    assert_number(
        "var o = { k: 10, m(a, b) { return this.k + a + b } }; o?.m(...[1, 2])",
        13.0,
    );
    assert_number(
        "var o = { k: 10, m(a, b) { return this.k + a + b } }; o.m?.(...[1, 2])",
        13.0,
    );
    assert_number(
        "var o = { k: 10, m(a, b) { return this.k + a + b } }; var key = \"m\"; o?.[key](...[1, 2])",
        13.0,
    );
    assert_number(
        "var o = { p: { k: 5, m(...r) { return this.k + r.length } } }; o?.p.m(...[1, 2], 3)",
        8.0,
    );
    assert_string(
        "var o = { m(...r) { return r.join(\"-\") } }; o?.m(0, ...[1, 2], 3, ...[4])",
        "0-1-2-3-4",
    );
    assert_string(
        "var f = (...r) => r.join(\"-\"); f?.(...\"ab\", \"c\")",
        "a-b-c",
    );
    assert_string(
        "class C { k = 7; #m(a, b) { return this.k + a + b } run(o) { return o?.#m(...[1, 2]) } } \
         String(new C().run(new C())) + \",\" + String(new C().run(null))",
        "10,undefined",
    );
}

#[test]
fn optional_chain_spread_calls_bind_this() {
    assert_bool("var o = { m() { return this } }; o?.m(...[]) === o", true);
    assert_bool("var o = { m() { return this } }; o.m?.(...[1]) === o", true);
    assert_bool(
        "var o = { m() { return this } }; o?.[\"m\"](...[1]) === o",
        true,
    );
    assert_bool(
        "var o = { p: { m() { return this } } }; o?.p.m(...[1]) === o.p",
        true,
    );
    assert_bool(
        "var o = { p: { m() { return this } } }; o.p?.m?.(...[1]) === o.p",
        true,
    );
}

#[test]
fn optional_chain_spread_calls_take_a_generator_source() {
    assert_number(
        "function* g() { yield 1; yield 2; yield 3 } \
         var o = { m(a, b, c) { return a * 100 + b * 10 + c } }; o?.m(...g())",
        123.0,
    );
    assert_number(
        "function* g() { yield 4; yield 5 } var f = (a, b) => a * b; f?.(...g())",
        20.0,
    );
}

#[test]
fn a_short_circuited_optional_call_does_not_iterate_its_spread() {
    let iterable = "var n = 0; \
         var it = { [Symbol.iterator]() { n++; return [1, 2][Symbol.iterator]() } };";
    assert_number(
        &format!(
            "{iterable} var u; var nul = null; var o = {{}}; \
             u?.m(...it); u?.[\"m\"](...it); u?.(...it); nul?.a.b(...it); o.m?.(...it); \
             o.p?.q.r(...it); n"
        ),
        0.0,
    );
    assert_eval(&format!("{iterable} var u; u?.m(...it)"), "undefined");
    assert_number(
        &format!("{iterable} var o = {{ m() {{}} }}; o?.m(...it); o.m?.(...it); n"),
        2.0,
    );
}

#[test]
fn an_optional_spread_call_of_a_non_callable_throws() {
    assert_bool(
        "var r = false; try { var o = { m: 1 }; o?.m(...[]) } catch (e) { r = e instanceof TypeError } r",
        true,
    );
    assert_bool(
        "var r = false; try { var o = { m: 1 }; o.m?.(...[]) } catch (e) { r = e instanceof TypeError } r",
        true,
    );
}

#[test]
fn super_method_calls_take_spread_arguments() {
    let classes = "class A { sum(...r) { return this.tag + r.length } who() { return this.tag } } \
         class B extends A { tag = \"b\"; \
           t1(...xs) { return super.sum(...xs) } \
           t2(...xs) { return super.sum?.(...xs) } \
           t3(...xs) { return super[\"sum\"](...xs) } \
           t4(...xs) { return super.none?.(...xs) } \
           t5() { return super.who?.() } }";
    assert_string(
        &format!(
            "{classes} var b = new B(); [b.t1(1, 2), b.t2(1, 2, 3), b.t3(), String(b.t4(1)), b.t5()].join()"
        ),
        "b2,b3,b0,undefined,b",
    );
    assert_number(
        &format!(
            "{classes} var n = 0; var it = {{ [Symbol.iterator]() {{ n++; return [][Symbol.iterator]() }} }}; \
             new B().t4(...[]); class D extends A {{ m() {{ return super.none?.(...it) }} }} new D().m(); n"
        ),
        0.0,
    );
    assert_string(
        "class A { sum(...r) { return this.tag + r.length } } \
         class C extends A { constructor(...xs) { super(); this.tag = \"c\"; this.r = super.sum(...xs) } } \
         new C(1, 2).r",
        "c2",
    );
    assert_string(
        "function* g() { yield 1; yield 2 } \
         class A { sum(...r) { return this.tag + r.join(\"\") } } \
         class B extends A { tag = \"g\"; m() { return super.sum(...g()) } } new B().m()",
        "g12",
    );
}
