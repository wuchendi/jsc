//! Integration tests: `JSON.stringify` `toJSON` (including
//! `Date.prototype.toJSON`) and cycle detection, through every call shape
//! (inline `JSON.x`, a guarded call on an escaping `JSON`, a call through a
//! value).

mod common;
use common::{assert_output, assert_same_under_gc_stress, assert_string};

/// `src` written against `JSON` in each call shape: inline, guarded (an
/// escaping `JSON`), and through a `JSON` value.
fn shapes(src: &str) -> [String; 3] {
    [
        src.to_owned(),
        format!("typeof JSON; {src}"),
        format!("const J = JSON; {}", src.replace("JSON.", "J.")),
    ]
}

/// Wrap `body` so the script yields `"<error name>: <message>"` for the error
/// it throws (or `"none"` when it completes normally).
fn caught(body: &str) -> String {
    format!(
        "let r = 'none'; try {{ {body} }} catch (e) {{ r = (e instanceof TypeError) + ' ' + e.name + ': ' + e.message }} r"
    )
}

const CYCLE: &str = "true TypeError: Converting circular structure to JSON";

#[test]
fn to_json_is_called_with_its_key() {
    for (src, expected) in [
        ("JSON.stringify({ toJSON() { return 1 } })", "1"),
        ("JSON.stringify({ toJSON(k) { return k === '' } })", "true"),
        ("JSON.stringify({ v: 3, toJSON() { return this.v } })", "3"),
        (
            "JSON.stringify({ a: { toJSON(k) { return 'k=' + k } }, b: [{ toJSON(k) { return typeof k + k } }] })",
            "{\"a\":\"k=a\",\"b\":[\"string0\"]}",
        ),
        (
            "JSON.stringify({ a: { toJSON() {} }, b: 1, c: [{ toJSON() {} }] })",
            "{\"b\":1,\"c\":[null]}",
        ),
        ("String(JSON.stringify({ toJSON() {} }))", "undefined"),
        (
            "(() => { const a = [1]; a.toJSON = function () { return 'arr' }; return JSON.stringify(a) })()",
            "\"arr\"",
        ),
        (
            "JSON.stringify({ a: { toJSON() { return { b: { toJSON() { return [2] } } } } } })",
            "{\"a\":{\"b\":[2]}}",
        ),
        (
            "JSON.stringify({ toJSON: 5, a: 1 })",
            "{\"toJSON\":5,\"a\":1}",
        ),
        (
            "(() => { Object.prototype.toJSON = function () { return 'p' }; return JSON.stringify([1, {}]) })()",
            "\"p\"",
        ),
        (
            "JSON.stringify({ a: { toJSON() { return 5 } } }, function (k, v) { return k === 'a' ? v * 2 : v })",
            "{\"a\":10}",
        ),
        (
            "JSON.stringify([{ toJSON(k) { return k } }], function (k, v) { return k === '0' ? v + '!' : v })",
            "[\"0!\"]",
        ),
        (
            "JSON.stringify({ a: { toJSON() { return { x: 1 } } } }, null, 1)",
            "{\n \"a\": {\n  \"x\": 1\n }\n}",
        ),
    ] {
        for program in shapes(src) {
            assert_string(&program, expected);
        }
    }
    for program in shapes("JSON.stringify({ toJSON() { throw new RangeError('x') } })") {
        assert_string(
            &format!("let r = 'none'; try {{ {program} }} catch (e) {{ r = e.name }} r"),
            "RangeError",
        );
    }
}

#[test]
fn date_serializes_through_date_prototype_to_json() {
    for (src, expected) in [
        (
            "JSON.stringify({ d: new Date(0) })",
            "{\"d\":\"1970-01-01T00:00:00.000Z\"}",
        ),
        ("JSON.stringify(new Date(NaN))", "null"),
        (
            "JSON.stringify([new Date(86400000)])",
            "[\"1970-01-02T00:00:00.000Z\"]",
        ),
    ] {
        for program in shapes(src) {
            assert_string(&program, expected);
        }
    }
    for (src, expected) in [
        (
            "Date.prototype.toJSON.name + Date.prototype.toJSON.length",
            "toJSON1",
        ),
        (
            "Date.prototype.toJSON.call({ toISOString() { return 'iso' } })",
            "iso",
        ),
        (
            "String(Date.prototype.toJSON.call({ valueOf() { return Infinity }, toISOString() { return 'no' } }))",
            "null",
        ),
        (
            "(() => { const d = new Date(0); d.toISOString = function () { return 'own' }; return JSON.stringify(d) })()",
            "\"own\"",
        ),
        (
            "(() => { let r = 'none'; try { Date.prototype.toJSON.call({ toISOString: 1 }) } catch (e) { r = e.name } return r })()",
            "TypeError",
        ),
    ] {
        assert_string(src, expected);
    }
}

#[test]
fn cycles_throw_a_catchable_type_error() {
    for body in [
        "const o = {}; o.o = o; JSON.stringify(o)",
        "const o = { l: [] }; o.l.push({ x: o }); JSON.stringify(o)",
        "const a = [1]; a.push([a]); JSON.stringify(a)",
        "const o = { a: 1 }; o.self = o; JSON.stringify(o, function (k, v) { return v }, 2)",
        "const o = { a: 1 }; o.self = o; JSON.stringify(o, ['a', 'self'])",
        "const o = {}; o.o = { toJSON() { return o } }; JSON.stringify(o)",
    ] {
        for program in shapes(body) {
            assert_string(&caught(&program), CYCLE);
        }
    }
}

#[test]
fn shared_references_are_not_cycles() {
    for (src, expected) in [
        (
            "(() => { const x = { n: 1 }; return JSON.stringify({ a: x, b: x }) })()",
            "{\"a\":{\"n\":1},\"b\":{\"n\":1}}",
        ),
        (
            "(() => { const x = [1]; return JSON.stringify([x, [x], x]) })()",
            "[[1],[[1]],[1]]",
        ),
        (
            "(() => { const o = {}; o.o = o; try { JSON.stringify(o) } catch (e) {} return JSON.stringify({ a: [1] }) })()",
            "{\"a\":[1]}",
        ),
        (
            "JSON.stringify({ a: 1 }, function (k, v) { return k === 'a' ? JSON.stringify(this) : v })",
            "{\"a\":\"{\\\"a\\\":1}\"}",
        ),
        ("JSON.stringify([[[[1]]]])", "[[[[1]]]]"),
    ] {
        for program in shapes(src) {
            assert_string(&program, expected);
        }
    }
}

#[test]
fn task_repros() {
    assert_output("console.log(Math.max(...[\"3\", \"10\"]));", "10\n");
    assert_output(
        "console.log(Math.floor({ valueOf() { return 2.5; } }));",
        "2\n",
    );
    assert_output(
        "console.log(JSON.stringify({ toJSON() { return 1; } }));",
        "1\n",
    );
    assert_output(
        "console.log(JSON.stringify({ d: new Date(0) }));",
        "{\"d\":\"1970-01-01T00:00:00.000Z\"}\n",
    );
    assert_output(
        "const o = {}; o.o = o; try { JSON.stringify(o); } catch (e) { console.log(e instanceof TypeError, e.message); }",
        "true Converting circular structure to JSON\n",
    );
}

/// A replacer and a reviver receive `(key, value)` also in a program whose
/// widest call takes one argument (`K = 1`, the replacer / reviver arriving
/// through a spread call): the value travels in the published spread
/// argument array instead of being dropped.
#[test]
fn replacer_and_reviver_get_the_value_past_a_small_arity() {
    assert_output(
        "const keep = function () { return arguments.length === 2 ? arguments[1] : 'lost'; };
         const a = [{ x: 1, y: [true] }, keep];
         console.log(JSON.stringify(...a));
         const b = ['{\"a\":1,\"b\":[2]}', keep];
         console.log(JSON.stringify(JSON.parse(...b)));",
        "{\"x\":1,\"y\":[true]}\n{\"a\":1,\"b\":[2]}\n",
    );
}

/// `n(f)` runs `f` and yields `ok` or the name of the error it throws.
const NAMED: &str = "function n(f) { try { f(); return 'ok' } catch (e) { return e.name } } ";

#[test]
fn parse_rejects_raw_control_units_in_strings() {
    // Every code unit U+0000..U+001F, raw inside a string value and inside a
    // property name, is a SyntaxError; escaped it parses.
    let src = format!(
        "{NAMED} const out = []; for (let i = 0; i < 32; i++) {{ const c = String.fromCharCode(i); \
         out.push(n(() => JSON.parse('\"' + c + '\"')) + n(() => JSON.parse('{{\"' + c + '\":1}}'))) }} \
         const e = '\\\\u' + '0001'; \
         out.push(JSON.parse('\"' + e + '\"').charCodeAt(0), n(() => JSON.parse('\"a' + String.fromCharCode(31) + 'b\"')), \
           JSON.parse('\"' + String.fromCharCode(32) + '\"').length, JSON.parse('\"' + String.fromCharCode(127) + '\"').length); \
         out.join()"
    );
    let mut expected = vec!["SyntaxErrorSyntaxError"; 32].join(",");
    expected.push_str(",1,SyntaxError,1,1");
    for shape in shapes(&src) {
        assert_string(&shape, &expected);
    }
}

#[test]
fn raw_json_object_is_frozen_with_a_null_prototype() {
    for shape in shapes(
        "const r = JSON.rawJSON(1); const d = Object.getOwnPropertyDescriptor(r, 'rawJSON'); \
         [Object.getPrototypeOf(r) === null, Object.isFrozen(r), Object.isExtensible(r), \
          Object.getOwnPropertyNames(r).join(), Object.getOwnPropertySymbols(r).length, \
          typeof r.rawJSON, r.rawJSON, d.writable, d.enumerable, d.configurable, \
          JSON.rawJSON(null).rawJSON, JSON.rawJSON(true).rawJSON, JSON.rawJSON('\"foo\"').rawJSON, \
          JSON.rawJSON(1.1e1).rawJSON, JSON.rawJSON(-1.5).rawJSON].join()",
    ) {
        assert_string(
            &shape,
            "true,true,false,rawJSON,0,string,1,false,true,false,null,true,\"foo\",11,-1.5",
        );
    }
}

#[test]
fn raw_json_rejects_whitespace_empty_and_non_primitive_text() {
    for shape in shapes(&format!(
        "{NAMED} [n(() => JSON.rawJSON('')), n(() => JSON.rawJSON(' 1')), n(() => JSON.rawJSON('1 ')), \
         n(() => JSON.rawJSON(String.fromCharCode(9) + '1')), n(() => JSON.rawJSON('1' + String.fromCharCode(10))), \
         n(() => JSON.rawJSON(String.fromCharCode(13) + '1')), n(() => JSON.rawJSON('{{}}')), \
         n(() => JSON.rawJSON('[]')), n(() => JSON.rawJSON('[1]')), n(() => JSON.rawJSON('1 2')), \
         n(() => JSON.rawJSON('abc')), n(() => JSON.rawJSON('\"a')), n(() => JSON.rawJSON(undefined)), \
         n(() => JSON.rawJSON({{}})), n(() => JSON.rawJSON([])), n(() => JSON.rawJSON(Symbol('1'))), \
         n(() => JSON.rawJSON('1' + String.fromCharCode(32) + '2')), n(() => JSON.rawJSON('-0'))].join()"
    )) {
        assert_string(
            &shape,
            "SyntaxError,SyntaxError,SyntaxError,SyntaxError,SyntaxError,SyntaxError,SyntaxError,\
             SyntaxError,SyntaxError,SyntaxError,SyntaxError,SyntaxError,SyntaxError,SyntaxError,\
             SyntaxError,TypeError,SyntaxError,ok",
        );
    }
}

#[test]
fn raw_json_rejects_a_raw_control_unit_in_a_string() {
    assert_string(
        &format!("{NAMED} n(() => JSON.rawJSON('\"' + String.fromCharCode(1) + '\"'))"),
        "SyntaxError",
    );
}

#[test]
fn is_raw_json_tests_the_marker() {
    for shape in shapes(
        "[1, 1.1, null, false, true, '123'].map((v) => JSON.isRawJSON(v) + '/' + JSON.isRawJSON(JSON.rawJSON(v))).join() \
         + ',' + [undefined, Symbol('1'), [], {}, { rawJSON: '1' }, \
           Object.freeze(Object.assign(Object.create(null), { rawJSON: '1' }))].map((v) => JSON.isRawJSON(v)).join() \
         + ',' + JSON.isRawJSON()",
    ) {
        assert_string(
            &shape,
            "false/true,false/true,false/true,false/true,false/true,false/true,false,false,false,false,false,false,false",
        );
    }
}

#[test]
fn stringify_emits_raw_json_text_at_every_position() {
    for (src, expected) in [
        ("JSON.stringify(JSON.rawJSON(1.10))", "1.1"),
        ("JSON.stringify(JSON.rawJSON('1e1000'))", "1e1000"),
        ("JSON.stringify(JSON.rawJSON('\"foo\"'))", "\"foo\""),
        ("JSON.stringify({ 42: JSON.rawJSON(37) })", "{\"42\":37}"),
        (
            "JSON.stringify({ x: { x: JSON.rawJSON(1), y: JSON.rawJSON(2) } })",
            "{\"x\":{\"x\":1,\"y\":2}}",
        ),
        (
            "JSON.stringify([JSON.rawJSON('\"1\"'), JSON.rawJSON(true), JSON.rawJSON(null), JSON.rawJSON(false)])",
            "[\"1\",true,null,false]",
        ),
        (
            "JSON.stringify([{ x: JSON.rawJSON(1), y: JSON.rawJSON(1) }])",
            "[{\"x\":1,\"y\":1}]",
        ),
        (
            "JSON.stringify({ a: 1, b: 2 }, (k, v) => k === 'a' ? JSON.rawJSON('99999999999999999999') : v)",
            "{\"a\":99999999999999999999,\"b\":2}",
        ),
        (
            "JSON.stringify({ a: { toJSON() { return JSON.rawJSON('7') } } })",
            "{\"a\":7}",
        ),
        (
            "JSON.stringify({ a: JSON.rawJSON(1), b: 2 }, ['a'])",
            "{\"a\":1}",
        ),
        (
            "JSON.stringify([JSON.rawJSON(1)], null, 1).split(String.fromCharCode(10)).join('|')",
            "[| 1|]",
        ),
    ] {
        for shape in shapes(src) {
            assert_string(&shape, expected);
        }
    }
}

#[test]
fn stringify_raw_json_reached_by_a_computed_key() {
    // The raw JSON gate opens on a run-time key too.
    assert_string(
        "const k = 'raw' + 'JSON'; JSON.stringify([JSON[k](7), JSON['is' + 'RawJSON'](JSON[k](1))])",
        "[7,true]",
    );
}

#[test]
fn stringify_converts_number_and_string_wrappers_observably() {
    for (src, expected) in [
        ("JSON.stringify(new Number(8.5))", "8.5"),
        ("JSON.stringify(new String('str'))", "\"str\""),
        (
            "const r = (k, v) => { if (v === 'str') { const x = new Number(42); \
             x.toString = () => { throw new Error('no') }; x.valueOf = () => 2; return x } return v }; \
             JSON.stringify(['str'], r)",
            "[2]",
        ),
        (
            "JSON.stringify({ key: { toJSON() { const s = new String('str'); \
             s.toString = () => 'toString'; s.valueOf = () => { throw new Error('no') }; return s } } })",
            "{\"key\":\"toString\"}",
        ),
        (
            "const n = new Number(1); n.valueOf = () => 5; const s = new String('a'); s.toString = () => 'b'; \
             JSON.stringify({ n, s, l: [n, s] })",
            "{\"n\":5,\"s\":\"b\",\"l\":[5,\"b\"]}",
        ),
        (
            "let r = 'none'; try { const n = new Number(1); n.valueOf = () => { throw new RangeError('v') }; \
             JSON.stringify([n]) } catch (e) { r = e.name + ' ' + e.message } r",
            "RangeError v",
        ),
        (
            "let r = 'none'; try { const s = new String('a'); s.toString = () => { throw new RangeError('s') }; \
             JSON.stringify({ s }) } catch (e) { r = e.name + ' ' + e.message } r",
            "RangeError s",
        ),
        (
            "JSON.stringify([new Boolean(false), Object(true)])",
            "[false,true]",
        ),
    ] {
        for shape in shapes(src) {
            assert_string(&shape, expected);
        }
    }
}

#[test]
fn raw_json_under_gc_stress() {
    assert_same_under_gc_stress(
        "const a = []; for (let i = 0; i < 50; i++) a.push(JSON.rawJSON(String(i))); \
         console.log(JSON.stringify(a).length, JSON.isRawJSON(a[49]), a[49].rawJSON)",
        "141 true 49\n",
    );
}

#[test]
fn raw_json_property_values_under_gc_stress() {
    assert_same_under_gc_stress(
        "console.log(JSON.stringify({ 42: JSON.rawJSON(37) })); \
         console.log(JSON.stringify({ 7: JSON.rawJSON('1e1000'), ['k' + 1]: JSON.rawJSON(String(12)) })); \
         console.log(JSON.stringify({ x: { 0: JSON.rawJSON(1), y: [JSON.rawJSON('\"s\"'), { 9: JSON.rawJSON(2) }] } })); \
         console.log(JSON.stringify([{ 1: JSON.rawJSON(3) }, JSON.rawJSON(null)], null, 1).split(String.fromCharCode(10)).join('|')); \
         console.log(JSON.stringify({ a: 1, 5: 2 }, (k, v) => k === '5' ? JSON.rawJSON(String(55)) : v))",
        "{\"42\":37}\n\
         {\"7\":1e1000,\"k1\":12}\n\
         {\"x\":{\"0\":1,\"y\":[\"s\",{\"9\":2}]}}\n\
         [| {|  \"1\": 3| },| null|]\n\
         {\"5\":55,\"a\":1}\n",
    );
}
