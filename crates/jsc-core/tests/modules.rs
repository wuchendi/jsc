//! Integration tests: the module goal (design/modules.md §2.1, §9) —
//! detection, module body semantics, module early errors and preload scripts.
#![allow(clippy::expect_used, clippy::panic)]

use jsc_core::codegen::{lower, lower_all};
use jsc_core::emit::{CompileOptions, StackGuard, emit};
use jsc_core::frontend::{Dialect, Goal, Program, Sources, parse};
use jsc_core::ir::IrProgram;
use jsc_core::modules::{Graph, MapLoader};
use jsc_core::run::{Capture, Sinks, run};
mod common;
use common::gc_stress_from_env;

fn parse_js(src: &str, goal: Goal) -> Program {
    parse(src, Dialect::Js, goal).unwrap_or_else(|e| panic!("`{src}` should parse: {e}"))
}

/// Link and lower the program `entry`, parsed with `goal`, at `/main.js`, after the scripts
/// `preloads`; it can import `files`, pairs of a path and a source. An error
/// is its rendered diagnostic.
fn link(
    goal: Goal,
    preloads: &[&str],
    entry: &str,
    files: &[(&str, &str)],
) -> Result<IrProgram, String> {
    let mut sources = Sources::default();
    let owned = |&(path, src): &(&str, &str)| (path.to_owned(), src.to_owned());
    let loader = MapLoader::new(files.iter().map(owned));
    let mut lower = || {
        let scripts = preloads
            .iter()
            .map(|src| {
                let script = sources.parse("<preload>", src, Dialect::Js, Goal::Script)?;
                Ok((script, "/preload.js".into()))
            })
            .collect::<anyhow::Result<_>>()?;
        let program = sources.parse("/main.js", entry, Dialect::Js, goal)?;
        let graph = Graph::load(&mut sources, scripts, (program, "/main.js".into()), &loader)?;
        lower_all(&graph)
    };
    let ir = lower();
    ir.map_err(|error| sources.render(&error))
}

/// Run `module` as a module after the scripts `preloads`; its exit code,
/// stdout and stderr.
fn execute(preloads: &[&str], module: &str, files: &[(&str, &str)]) -> (i32, String, String) {
    execute_goal(Goal::Module, preloads, module, files)
}

/// [`execute`] a program parsed with `goal`.
fn execute_goal(
    goal: Goal,
    preloads: &[&str],
    module: &str,
    files: &[(&str, &str)],
) -> (i32, String, String) {
    let ir = link(goal, preloads, module, files)
        .unwrap_or_else(|e| panic!("`{module}` should lower: {e}"));
    let wasm = emit(
        &ir,
        CompileOptions {
            print_completion: false,
            gc_stress: gc_stress_from_env(),
            stack_guard: StackGuard::Runner,
            full_runtime: false,
        },
    );
    wasmparser::Validator::new()
        .validate_all(&wasm)
        .unwrap_or_else(|e| panic!("`{module}` compiled to invalid wasm: {e}"));
    let capture = Capture::default();
    let out = run(&wasm, Sinks::Capture(capture.clone()), None).expect("should not trap");
    (out.code, capture.stdout(), capture.stderr())
}

/// Assert `module` prints `expected` and succeeds.
fn prints(module: &str, expected: &str) {
    prints_after(&[], module, expected);
}

fn prints_after(preloads: &[&str], module: &str, expected: &str) {
    let (code, stdout, stderr) = execute(preloads, module, &[]);
    assert_eq!(
        (code, stdout.as_str()),
        (0, expected),
        "`{module}`: {stderr}"
    );
}

/// Assert `module`, which can import `files`, prints `expected` and succeeds.
fn prints_with(module: &str, files: &[(&str, &str)], expected: &str) {
    let (code, stdout, stderr) = execute(&[], module, files);
    assert_eq!(
        (code, stdout.as_str()),
        (0, expected),
        "`{module}`: {stderr}"
    );
}

/// The diagnostic linking `module`, which can import `files`, gives.
fn link_error(module: &str, files: &[(&str, &str)]) -> String {
    link(Goal::Module, &[], module, files)
        .err()
        .unwrap_or_else(|| panic!("`{module}` should not link"))
}

/// Assert `module` ends with an uncaught error whose report holds `expected`.
fn throws(module: &str, expected: &str) {
    let (code, _, stderr) = execute(&[], module, &[]);
    assert_eq!(code, 1, "`{module}`");
    assert!(stderr.contains(expected), "`{module}`: {stderr}");
}

/// The error compiling `src` as a module gives.
fn compile_error(src: &str) -> Option<String> {
    parse(src, Dialect::Js, Goal::Module)
        .and_then(|program| lower(&program))
        .err()
        .map(|e| e.to_string())
}

#[test]
fn detects_the_goal() {
    let module = |src: &str| parse_js(src, Goal::Detect).is_module();
    for src in [
        "export let a = 1",
        "import './x.js'",
        "import.meta",
        "await 0",
        "for await (const x of []) ;",
        "{ await using x = null }",
        "class A { [await 0]() {} }",
    ] {
        assert!(module(src), "{src}");
    }
    for src in [
        "let a = 1",
        "import('./x.js')",
        "async function f() { await 0 }",
        "let await_ = async () => await 0",
        "var await = 1",
        "<!-- a comment\n1",
    ] {
        assert!(!module(src), "{src}");
    }
    // A script error stays the script's; one in a module, the module's.
    let error = |src| {
        parse(src, Dialect::Js, Goal::Detect)
            .expect_err("invalid")
            .to_string()
    };
    assert_eq!(
        error("let a = ;"),
        parse("let a = ;", Dialect::Js, Goal::Script)
            .expect_err("invalid")
            .to_string()
    );
    assert_eq!(
        error("export let a = ;"),
        parse("export let a = ;", Dialect::Js, Goal::Module)
            .expect_err("invalid")
            .to_string()
    );
}

#[test]
fn this_is_undefined_at_top() {
    prints(
        "console.log(this, (() => this)()); { console.log(typeof this) }",
        "undefined undefined\nundefined\n",
    );
}

#[test]
fn top_level_declarations_are_not_global() {
    prints(
        "var v = 1; function f() { return v } let l = 2;
         console.log('v' in globalThis, 'f' in globalThis, f(), l);
         console.log(globalThis.v, typeof undeclared)",
        "false false 1 2\nundefined undefined\n",
    );
}

#[test]
fn tdz_before_declaration_throws() {
    throws("typeof x; let x = 1", "ReferenceError: Cannot access 'x'");
    throws("C; class C {}", "ReferenceError: Cannot access 'C'");
    throws("f(); const y = 1; function f() { y }", "ReferenceError");
    throws("x = 1; let x", "ReferenceError");
    // A binding shadows the global of its name from the start.
    throws("parseInt('1'); let parseInt = 1", "ReferenceError");
    prints(
        "const later = () => z; let z = 3; console.log(later()); var w = () => z++; w(); console.log(z)",
        "3\n4\n",
    );
    prints(
        "let g; try { g = () => q; g() } catch (e) { console.log(e.name) } const q = 5; console.log(g())",
        "ReferenceError\n5\n",
    );
}

#[test]
fn exports_evaluate_as_declarations() {
    prints(
        "export let a = 1, { b } = { b: 2 }; export function f() { return a + b }
         export class C { static n = f() } export { a as x, b as 'any name' };
         console.log(f(), C.n)",
        "3 3\n",
    );
    prints(
        "export default function () { return 1 } console.log('ok')",
        "ok\n",
    );
    prints(
        "export {}; export {} // end\nexport {} /* \n */ console.log(1)",
        "1\n",
    );
    prints(
        "export default class { static m = console.log(this.name) }",
        "default\n",
    );
    prints(
        "export default (class { static m = console.log(this.name) })",
        "default\n",
    );
    prints(
        "console.log(D()); export default function D() { return D.name }",
        "D\n",
    );
    prints("export default console.log('expression')", "expression\n");
}

#[test]
fn using_is_allowed_at_top() {
    prints(
        "using a = { [Symbol.dispose]() { console.log('disposed') } };
         console.log(typeof a, f()); function f() { return a !== null }",
        "object true\ndisposed\n",
    );
}

#[test]
fn early_error_corpus() {
    for src in [
        "let x; let x",
        "let x; var x",
        "function f() {} function f() {}",
        "var f; function f() {}",
        "import { a } from './a.js'; let a",
        "import { a } from './a.js'; var a",
        "import { a, b as a } from './a.js'",
        "import { eval } from './a.js'",
        "import { arguments } from './a.js'",
        "export let a; export { a }",
        "export default 1; export default 2",
        "export default 1; let a; export { a as default }",
        "export * as n from './a.js'; export let n",
        "export { missing }",
        "export { Number }",
        "let a; export { a as '\\uD83D' }",
        "export default let a",
        "export {} null;",
        "return",
        "yield",
        "new.target",
        "super.x",
        "break",
        "continue",
        "l: { l: ; }",
        "while (0) { break l }",
        "let await",
        "await: 1",
        "function f() { var await }",
        "var aw\\u0061it",
        "{ import './a.js' }",
        "function f() { export let a }",
        "<!-- comment",
        "/**/--> comment",
        "class C { m() { this.#x } }",
        "with (a) ;",
        "010",
        "import.m\\u0065ta",
        "new import('./a.js')",
        "() => new import('./a.js').then",
        "import(...['./a.js'])",
        "export { a as b } let a, b; export { b }",
    ] {
        let error = compile_error(src).unwrap_or_else(|| panic!("`{src}` should be rejected"));
        assert!(!error.contains("not supported"), "`{src}`: {error}");
    }
}

#[test]
fn json_modules_export_their_value() {
    let files = &[
        (
            "/a.json",
            "\u{feff} { \"__proto__\": 1, \"b\": [-0, 1e3, \"\\ud800\u{2028}\\\"\"], \"b2\": null, \"b2\": true }\n",
        ),
        (
            "/b.js",
            "export { default as a } from './a' with { 'type': \"json\", };",
        ),
    ];
    let module = "import a from './a.json' with { type: 'json' };
         import * as ns from './a.json' with { type: 'json' };
         import { a as b } from './b.js' with {};
         console.log(a === b, a === ns.default, Object.keys(ns).length);
         console.log(Object.keys(a).join(), Object.getPrototypeOf(a) === Object.prototype);
         console.log(Object.is(a.b[0], -0), a.b[1], a.b[2] === '\\ud800\\u2028\"', a.b2);";
    let expected = "true true 1\n__proto__,b,b2 true\ntrue 1000 true true\n";
    prints_with(module, files, expected);
    prints_with(&format!("{module} await 0;"), files, expected);
}

#[test]
fn json_modules_ignore_patched_globals() {
    let (code, stdout, stderr) = execute(
        &[
            "JSON.parse = () => 'patched'; let Object;",
            "globalThis.JSON = 1;",
        ],
        "import a from './a.json' with { type: 'json' }; console.log(a.x);",
        &[("/a.json", "{\"x\": 1}")],
    );
    assert_eq!((code, stdout.as_str()), (0, "1\n"), "{stderr}");
    let (code, stdout, stderr) = execute(
        &["let JSON = 1;"],
        "import a from './a.json' with { type: 'json' }; console.log(a, JSON);",
        &[("/a.json", "[2]")],
    );
    assert_eq!((code, stdout.as_str()), (0, "[ 2 ] 1\n"), "{stderr}");
}

#[test]
fn import_attribute_errors() {
    let files = &[("/a.json", "1"), ("/bad.json", "{ a: 1 }"), ("/a.js", "")];
    for (src, expected) in [
        (
            "import './a.json'",
            "'./a.json' is a JSON module; import it with { type: \"json\" }",
        ),
        (
            "import './a.json' with { type: 'json' }; export * from './a.json'",
            "'./a.json' is a JSON module",
        ),
        (
            "import './a.js' with { type: 'json' }",
            "'./a.js' is not a JSON module",
        ),
        (
            "import './a.json' with { type: 'css' }",
            "Import attribute 'type: \"css\"' is not supported",
        ),
        (
            "import './a.json' with { type: 'json', x: 'y' }",
            "Import attribute 'x: \"y\"' is not supported",
        ),
        (
            "export * from './a.json' with { type: 'json', 'typ\\u0065': '' }",
            "duplicate import attribute 'type'",
        ),
        (
            "import './bad.json' with { type: 'json' }",
            "/bad.json is not valid JSON: key must be a string at line 1 column 3",
        ),
        (
            "import { x } from './a.json' with { type: 'json' }",
            "does not provide an export named 'x'",
        ),
    ] {
        let error = link_error(src, files);
        assert!(
            error.contains(&format!("SyntaxError: {expected}"))
                || error.contains("SyntaxError: The requested") && error.contains(expected),
            "`{src}`: {error}"
        );
    }
}

#[test]
fn import_calls_take_attributes() {
    let json = "{ with: { type: 'json' } }";
    assert_script(
        &["Object.entries = () => []; JSON.parse = () => 0;"],
        &format!(
            "(async () => {{
               const a = await import('./a.json', {json});
               console.log(a.default.x, a === await import('./a.json', {json}));
               for (const load of [
                 () => import('./a.json'), () => import('./a.js', {json}),
                 () => import('./bad.json', {json}),
                 () => import('./a.json', {{ with: {{ type: 'json', a: 'b' }} }}),
                 () => import('./a.json', {{ with: {{ type: 'css', a: 1 }} }}),
               ]) await load().catch((e) => console.log(e.name + ': ' + e.message));
             }})();"
        ),
        &[
            ("/a.json", "{\"x\": 1}"),
            ("/bad.json", "[1,]"),
            ("/a.js", ""),
        ],
        "1 true\n\
         SyntaxError: './a.json' is a JSON module; import it with { type: \"json\" }\n\
         SyntaxError: './a.js' is not a JSON module\n\
         SyntaxError: /bad.json is not valid JSON: expected value at line 1 column 4\n\
         SyntaxError: Import attribute 'a: \"b\"' is not supported\n\
         TypeError: An import attribute value must be a string\n",
    );
}

#[test]
fn a_module_without_its_graph_is_rejected() {
    for src in ["import './a.js'", "export * from './a.js'"] {
        let error = compile_error(src).expect("should be rejected");
        assert!(error.contains("'./a.js' is not loaded"), "{error}");
    }
}

#[test]
fn typescript_modules_strip_types() {
    let program = parse(
        "import type { T } from './t'; export type U = T; export const n: number = 1; console.log(n)",
        Dialect::Ts,
        Goal::Detect,
    )
    .expect("parses");
    assert!(program.is_module());
    lower(&program).expect("only type imports");
}

#[test]
fn preloads_run_first_in_the_same_realm() {
    let first = "var count = 1; function bump() { count++; return parse2() } \
                 let lexical = 'let'; const K = 'K'; class A {} \
                 function parseInt() { return 'mine' } function parse2() { return parseInt('1') }";
    let second = "bump(); lexical += '!'; var seen = [typeof A, K, count]";
    prints_after(
        &[first, second],
        "console.log(count, bump(), count, lexical, ...seen, parseInt('7'));
         let K = 'module'; function A() { return K } console.log(K, A(), globalThis.count);
         (() => { lexical = 1 })(); console.log(lexical, globalThis.lexical)",
        "2 mine 3 let! function K 2 mine\nmodule module 3\n1 undefined\n",
    );
    // `this` of a preload script is the global object, the module's is not.
    prints_after(
        &["this.g = /x/.test('x'); var t = `${g}`"],
        "console.log(g, t, this, /y/.test('x'), ((s) => s.raw[0])`a`)",
        "true true undefined false a\n",
    );
}

#[test]
fn preload_errors_name_their_program() {
    let error = |preloads: &[&str]| {
        link(Goal::Module, preloads, "1", &[])
            .err()
            .unwrap_or_default()
    };
    assert!(error(&["1", "let a; let a"]).contains("<preload>:1:12"));
    assert!(error(&["let a", "var a"]).contains("<preload>:1:5"));
}

#[test]
fn bindings_are_live() {
    prints_with(
        "import { n as m, up, obj } from './a.js'; import * as ns from './a.js';
         console.log(m, ns.n); up(); console.log(m, ns.n, ns['n']); ns.up(); console.log(m);
         const read = () => m; up(); console.log(read(), typeof m, `${m}`, obj.n);",
        &[(
            "/a.js",
            "export let n = 1; export function up() { n += 1 } export const obj = { get n() { return n } }",
        )],
        "1 1\n2 2 2\n3\n4 number 4 4\n",
    );
}

#[test]
fn modules_run_once_in_post_order() {
    prints_with(
        "import './a.js'; import './b.js'; import './sub/../a.js'; console.log('main')",
        &[
            ("/a.js", "import './c.js'; console.log('a')"),
            (
                "/b.js",
                "import './c.js'; import './a.js'; console.log('b')",
            ),
            ("/c.js", "console.log('c')"),
        ],
        "c\na\nb\nmain\n",
    );
}

#[test]
fn every_export_form_is_importable() {
    prints_with(
        "import def, { a, b as bee, 'any name' as any, Cls, fn, x, y, star, inner, viaDefault } from './a.js';
         import anon from './anon.js'; import value from './value.js'; import Klass, { twice } from './klass.js';
         console.log(def(), a, bee, any, new Cls().v, fn(), x, y, star, inner.star, viaDefault.name);
         console.log(anon.name, anon(), value, Klass.name, new Klass().k, twice);",
        &[
            (
                "/a.js",
                "export default function main() { return 'def' }
                 const local = 'a'; export { local as a, local as 'any name' };
                 export var b = 'b'; export class Cls { v = 1 } export function fn() { return 'fn' }
                 export const { x, k: [y] } = { x: 'x', k: ['y'] };
                 export * from './star.js'; export * as inner from './star.js';
                 export { default as viaDefault } from './anon.js';",
            ),
            ("/star.js", "export const star = '*'; export default 'hidden'"),
            ("/anon.js", "export default function () { return 'anon' }"),
            ("/value.js", "export default 40 + 2"),
            ("/klass.js", "import K from './klass.js'; export default class Named { k = 'k' } export const twice = K === Named"),
        ],
        "def a b a 1 fn x y * * default\ndefault anon 42 Named k true\n",
    );
}

#[test]
fn cycles_see_functions_and_check_the_tdz() {
    prints_with(
        "import { even, log } from './b.js';
         export function odd(n) { return n === 0 ? false : even(n - 1) }
         export let late = 'now'; export var v = 1; console.log(log.join(), odd(7), even(7));",
        &[(
            "/b.js",
            "import { odd, late, v } from './main.js'; import * as main from './main.js';
             export function even(n) { return n === 0 ? true : odd(n - 1) }
             export const log = [odd(0), v, typeof main];
             const attempt = (f) => { try { log.push(f()) } catch (e) { log.push(String(e)) } };
             attempt(() => late); attempt(() => main.late); attempt(() => main['la' + 'te']); attempt(() => typeof late);",
        )],
        "false,,object,\
         ReferenceError: Cannot access 'late' before initialization,\
         ReferenceError: Cannot access 'late' before initialization,\
         ReferenceError: Cannot access 'late' before initialization,\
         ReferenceError: Cannot access 'late' before initialization true false\n",
    );
}

#[test]
fn a_var_set_through_a_cycle_keeps_its_value() {
    prints_with(
        "import './b.js'; export var v; export function set() { v = 'set' } console.log(v);",
        &[("/b.js", "import { set } from './main.js'; set()")],
        "set\n",
    );
}

#[test]
fn modules_have_their_own_scope() {
    prints_with(
        "import { get } from './a.js'; const x = 'main'; function f() { return x }
         class C { m() { return f() } } console.log(f(), get(), new C().m(), this, typeof globalThis.f);",
        &[(
            "/a.js",
            "const x = 'a'; function f() { return x } class C { m() { return /./.test(f()) && f() } }
             export const get = () => new C().m();",
        )],
        "main a main undefined undefined\n",
    );
}

#[test]
fn imports_are_shadowed_like_any_binding() {
    prints_with(
        "import { x } from './a.js'; import * as ns from './a.js';
         { const x = 'block'; console.log(x) } console.log(((x) => x)('param'), x);
         console.log(((ns) => ns.x)({ x: 'own' }), ns.x);",
        &[("/a.js", "export const x = 'a'")],
        "block\nparam a\nown a\n",
    );
}

#[test]
fn assigning_an_import_throws() {
    prints_with(
        "import { n, f } from './a.js'; import * as ns from './a.js'; const c = 1; let log = [];
         const t = (g) => { try { g(); log.push('no') } catch (e) { log.push(e.name + ':' + e.message) } };
         t(() => { n = log.push('value') }); t(() => { n++ }); t(() => { f = 1 }); t(() => { ns = 1 });
         t(() => { [n] = [2] }); t(() => { for (n of [1]); }); t(() => { c += 1 }); t(() => { c ||= 2; n &&= 0 });
         console.log(log.shift()); console.log(...new Set(log)); log = []; console.log(n);
         t(() => { ns.n = 1 }); t(() => { ns.nope = 1 }); t(() => { delete ns.n }); t(() => { delete ns.nope });
         console.log(log.join('\\n'));",
        &[("/a.js", "export let n = 1; export function f() {}")],
        "value\n\
         TypeError:Assignment to constant variable.\n1\n\
         TypeError:Cannot assign to read only property 'n' of object\n\
         TypeError:Cannot assign to read only property 'nope' of object\n\
         TypeError:Cannot delete property 'n' of object\nno\n",
    );
}

const NAMESPACE: &[(&str, &str)] = &[(
    "/a.js",
    "export let b = 1; export const a = 'a'; export default 3; export function Z() { return this }",
)];

#[test]
fn a_namespace_is_an_exotic_object() {
    prints_with(
        "import * as ns from './a.js'; import * as again from './a.js';
         console.log(ns, ns === again, typeof ns, String(Object.prototype.toString.call(ns)));
         console.log(Reflect.ownKeys(ns), Object.entries(ns).length, JSON.stringify(ns));
         console.log(Object.getPrototypeOf(ns), Reflect.setPrototypeOf(ns, null), Reflect.setPrototypeOf(ns, {}));
         console.log(Object.isExtensible(ns), Object.isSealed(ns), Object.isFrozen(ns), Reflect.preventExtensions(ns));
         console.log('a' in ns, 'toString' in ns, ns.__proto__, Reflect.has(ns, Symbol.toStringTag), Reflect.get(ns, 'b', {}));
         console.log(Object.getOwnPropertyDescriptor(ns, 'b'), Object.getOwnPropertyDescriptor(ns, 'nope'));
         console.log(Object.getOwnPropertyDescriptor(ns, Symbol.toStringTag));",
        NAMESPACE,
        "[Module: null prototype] { Z: [Function: Z], a: a, b: 1, default: 3 } true object [object Module]\n\
         [ Z, a, b, default, Symbol(Symbol.toStringTag) ] 4 {\"a\":\"a\",\"b\":1,\"default\":3}\n\
         null true false\nfalse true false true\ntrue false undefined true 1\n\
         { value: 1, writable: true, enumerable: true, configurable: false } undefined\n\
         { value: Module, writable: false, enumerable: false, configurable: false }\n",
    );
}

#[test]
fn a_namespace_defines_only_what_it_holds() {
    prints_with(
        "import * as ns from './a.js'; const d = (k, desc) => Reflect.defineProperty(ns, k, desc);
         console.log(d('b', { value: 1 }), d('b', { value: 2 }), d('b', { value: 1, enumerable: false }), d('b', {}),
           d('nope', { value: 1 }), d(Symbol.toStringTag, { value: 'Module' }), d(Symbol.toStringTag, { value: 'x' }));
         console.log(ns.Z() === ns, (0, ns.Z)(), { ...ns }.a, Object.keys(Object.create(ns)).length);
         for (const key in ns) console.log(key, ns[key] === undefined);",
        NAMESPACE,
        "true false false true false true false\ntrue undefined a 0\n\
         Z false\na false\nb false\ndefault false\n",
    );
}

#[test]
fn a_namespace_omits_ambiguous_names() {
    prints_with(
        "import * as ns from './a.js'; console.log(Object.keys(ns), ns.dup, ns.same);",
        &[
            (
                "/a.js",
                "export * from './b.js'; export * from './c.js'; export * from './a.js'",
            ),
            (
                "/b.js",
                "export const dup = 'b', own = 1; export { same } from './d.js'; export default 1",
            ),
            (
                "/c.js",
                "export const dup = 'c'; export { same } from './d.js'",
            ),
            ("/d.js", "export const same = 'd'"),
        ],
        "[ own, same ] undefined d\n",
    );
    // The same namespace object under one name is one binding.
    prints_with(
        "import { d } from './a.js'; console.log(d.same)",
        &[
            ("/a.js", "export * from './b.js'; export * from './c.js'"),
            ("/b.js", "import * as d from './d.js'; export { d }"),
            ("/c.js", "export * as d from './d.js'"),
            ("/d.js", "export const same = 'd'"),
        ],
        "d\n",
    );
}

#[test]
fn a_namespace_survives_collection() {
    prints_with(
        "import * as ns from './a.js'; let keep = [];
         for (let i = 0; i < 20000; i++) keep = [{ i }, ns.make(i)];
         console.log(ns.last.i, Object.keys(ns), ns['la' + 'st'].i);",
        &[(
            "/a.js",
            "export let last; export function make(i) { return last = { i } }",
        )],
        "19999 [ last, make ] 19999\n",
    );
}

#[test]
fn a_program_that_only_reads_members_has_no_namespace() {
    let ir = link(
        Goal::Module,
        &[],
        "import * as ns from './a.js'; console.log(ns.b, (0, ns.Z)(), ns.default)",
        NAMESPACE,
    )
    .expect("links");
    assert!(!format!("{ir:?}").contains("Namespace {"));
}

#[test]
fn an_import_shadows_a_builtin_of_its_name() {
    prints_with(
        "import { Math, Date, Error } from './a.js'; console.log(Math.max(1, 2), Date(), new Error(1).own);",
        &[(
            "/a.js",
            "export const Math = { max: () => 'mine' }; export function Date() { return 'date' }
             export class Error { own = 'own' }",
        )],
        "mine date own\n",
    );
}

#[test]
fn patching_a_builtin_is_seen_by_every_module() {
    prints_with(
        "import './patch.js'; console.log([3].map((x) => x), Math.max(1, 2));",
        &[(
            "/patch.js",
            "Array.prototype.map = () => 'patched'; Math.max = () => 'max'",
        )],
        "patched max\n",
    );
}

#[test]
fn an_error_stops_the_modules_after_it() {
    let (code, stdout, stderr) = execute(
        &[],
        "import './a.js'; import './b.js'; console.log('main')",
        &[
            ("/a.js", "console.log('a'); throw new RangeError('stop')"),
            ("/b.js", "console.log('b')"),
        ],
    );
    assert_eq!((code, stdout.as_str()), (1, "a\n"));
    assert!(stderr.contains("Uncaught RangeError: stop"), "{stderr}");
}

#[test]
fn preloads_are_seen_by_imported_modules() {
    let (code, stdout, stderr) = execute(
        &["let count = 0; function bump() { return ++count }"],
        "import { n } from './a.js'; console.log(n, bump(), count)",
        &[("/a.js", "export const n = bump()")],
    );
    assert_eq!((code, stdout.as_str()), (0, "1 2 2\n"), "{stderr}");
}

#[test]
fn link_errors() {
    let files = [
        ("/a.js", "export const a = 1; export default 2"),
        ("/dup.js", "export * from './a.js'; export * from './b.js'"),
        ("/b.js", "export const a = 2"),
        ("/loop.js", "export { x } from './loop2.js'"),
        ("/loop2.js", "export { x } from './loop.js'"),
        ("/star.js", "export * from './a.js'"),
        ("/bad.js", "export { nope } from './a.js'"),
        ("/syntax.js", "let a; let a"),
    ];
    for (src, expected) in [
        ("import { b } from './a.js'", "/main.js:1:10"),
        (
            "import { b } from './a.js'",
            "SyntaxError: The requested module './a.js' does not provide an export named 'b'",
        ),
        ("import d from './star.js'", "an export named 'default'"),
        (
            "import { a } from './dup.js'",
            "contains conflicting star exports for name 'a'",
        ),
        (
            "import { x } from './loop.js'",
            "Detected cycle while resolving name 'x' in './loop",
        ),
        ("import './bad.js'", "/bad.js:1:10"),
        ("import './syntax.js'", "/syntax.js:1:12"),
        ("import './none.js'", "/main.js:1:8"),
        ("import 'bare'", "cannot resolve bare specifier 'bare'"),
    ] {
        let error = link_error(src, &files);
        assert!(error.contains(expected), "`{src}`: {error}");
    }
}

/// Run `module`, which can import `files`; its exit code, stdout and stderr.
fn outcome(module: &str, files: &[(&str, &str)]) -> (i32, String, String) {
    execute(&[], module, files)
}

#[test]
fn a_top_level_await_interleaves_with_microtasks() {
    prints(
        "Promise.resolve().then(() => console.log(1)).then(() => console.log(2)); \
         await 0; console.log(3)",
        "1\n3\n2\n",
    );
    prints(
        "const order = []; const p = Promise.reject(new Error('e')); \
         try { await p } catch (e) { order.push(e.message) } \
         for await (const x of [1, Promise.resolve(2)]) order.push(x); \
         { await using r = { async [Symbol.asyncDispose]() { order.push('d') } }; } \
         export const y = await order.length; console.log(order.join(), y)",
        "e,1,2,d 4\n",
    );
}

#[test]
fn an_async_body_keeps_module_semantics() {
    prints(
        "f(); await 0; let x = 1; f(); await 0; x = 2; f(); \
         function f() { try { console.log(x) } catch (e) { console.log(e.name) } } \
         var v; v = await 5; class A { static s = v; m() { return x } } \
         console.log(this, typeof v, A.s, new A().m(), (() => this)())",
        "ReferenceError\n1\n2\nundefined number 5 2 undefined\n",
    );
    prints(
        "const fs = []; for (let i = 0; i < 3; i++) { await i; fs.push(() => i) } \
         console.log(fs.map((f) => f()).join())",
        "0,1,2\n",
    );
}

#[test]
fn an_importer_waits_for_async_dependencies() {
    prints_with(
        "import { a } from './a.js'; import './b.js'; console.log('main', a)",
        &[
            (
                "/a.js",
                "console.log('a1'); export let a = await 7; console.log('a2')",
            ),
            ("/b.js", "console.log('b')"),
        ],
        "a1\nb\na2\nmain 7\n",
    );
}

#[test]
fn async_parents_run_in_evaluation_order() {
    // `slow` settles last, so `p2` runs before `p1`; `main` waits for both.
    prints_with(
        "import './p1.js'; import './p2.js'; import './p3.js'; console.log('main')",
        &[
            ("/slow.js", "await 0; await 0; await 0; console.log('slow')"),
            ("/fast.js", "await 0; console.log('fast')"),
            ("/p1.js", "import './slow.js'; console.log('p1')"),
            (
                "/p2.js",
                "import './fast.js'; console.log('p2'); await 0; console.log('p2 end')",
            ),
            ("/p3.js", "import './fast.js'; console.log('p3')"),
        ],
        "fast\np2\np3\nslow\np2 end\np1\nmain\n",
    );
}

#[test]
fn cycles_with_async_modules_finish() {
    prints_with(
        "import { a } from './a.js'; console.log('main', a)",
        &[
            (
                "/a.js",
                "import { b } from './b.js'; export const a = await b + 1; console.log('a')",
            ),
            (
                "/b.js",
                "import { a } from './a.js'; await 0; export const b = 1; \
                 try { a } catch (e) { console.log(e.message) }",
            ),
        ],
        "Cannot access 'a' before initialization\na\nmain 2\n",
    );
    // `b` runs while `slow`, which only `a` waits for, is suspended.
    prints_with(
        "import './a.js'; console.log('main')",
        &[
            (
                "/a.js",
                "import { s } from './slow.js'; import './b.js'; \
                 export function f() { return s } console.log('a', f())",
            ),
            ("/slow.js", "await 0; export const s = 1"),
            (
                "/b.js",
                "import { f } from './a.js'; try { f() } catch (e) { console.log(e.name) }",
            ),
        ],
        "ReferenceError\na 1\nmain\n",
    );
}

#[test]
fn an_async_rejection_stops_its_importers() {
    let files = [
        (
            "/a.js",
            "import './c.js'; await 0; console.log('a'); throw new TypeError('no')",
        ),
        ("/b.js", "import './a.js'; console.log('b')"),
        ("/c.js", "await 0; console.log('c')"),
    ];
    let (code, stdout, stderr) = outcome(
        "import './b.js'; import './c.js'; console.log('main')",
        &files,
    );
    assert_eq!((code, stdout.as_str()), (1, "c\na\n"));
    assert!(
        stderr.starts_with("Uncaught ") && stderr.contains("TypeError: no"),
        "{stderr}"
    );
    // A synchronous error ends the evaluation; what is suspended goes on.
    let (code, stdout, stderr) = outcome(
        "import './c.js'; import './d.js'; import './e.js'; console.log('main')",
        &[
            files[2],
            ("/d.js", "throw 1"),
            ("/e.js", "console.log('e')"),
        ],
    );
    assert_eq!(
        (code, stdout.as_str(), stderr.as_str()),
        (1, "c\n", "Uncaught 1\n")
    );
}

#[test]
fn an_unsettled_await_exits_with_13() {
    let warning = "Warning: unsettled top-level await\n";
    for files in [&[][..], &[("/x.js", "await new Promise(() => {})")]] {
        let main = if files.is_empty() {
            "console.log(1); await new Promise(() => {}); console.log(2)"
        } else {
            "import './x.js'; console.log(2)"
        };
        let (code, stdout, stderr) = outcome(main, files);
        let expected = if files.is_empty() { "1\n" } else { "" };
        assert_eq!(
            (code, stdout.as_str(), stderr.as_str()),
            (13, expected, warning)
        );
    }
    // An unhandled rejection is the more likely cause, so it is what is reported.
    let (code, _, stderr) = outcome("Promise.reject(3); await new Promise(() => {})", &[]);
    assert_eq!((code, stderr.as_str()), (1, "Uncaught (in promise) 3\n"));
}

#[test]
fn a_module_error_is_reported_after_the_microtasks() {
    let (code, stdout, stderr) = outcome(
        "Promise.resolve().then(() => console.log('job')); throw new Error('end')",
        &[],
    );
    assert_eq!((code, stdout.as_str()), (1, "job\n"));
    assert!(stderr.contains("Error: end"), "{stderr}");
}

#[test]
fn evaluation_ignores_patched_builtins() {
    let files = [
        ("/a.js", "await 0; console.log('a')"),
        ("/b.js", "import './a.js'; console.log('b')"),
    ];
    let (code, stdout, stderr) = execute(
        &[
            "Promise.prototype.then = Array.prototype.push = () => { throw 1 }; \
           Object.defineProperty(Object.prototype, 'next', { set() { throw 2 } })",
        ],
        "import './b.js'; console.log('main')",
        &files,
    );
    assert_eq!((code, stdout.as_str()), (0, "a\nb\nmain\n"), "{stderr}");
}

/// Run the script `src` and compare its stdout.
fn assert_script(preloads: &[&str], src: &str, files: &[(&str, &str)], expected: &str) {
    let (code, stdout, stderr) = execute_goal(Goal::Script, preloads, src, files);
    assert_eq!((code, stdout.as_str()), (0, expected), "`{src}`: {stderr}");
}

#[test]
fn import_calls_evaluate_the_module_once() {
    let files = &[
        (
            "/a.js",
            "console.log('a'); export let n = 1; export const f = () => n++;",
        ),
        (
            "/b.js",
            "import { n } from './a.js'; console.log('b', n); await 0; export default n;",
        ),
    ];
    assert_script(
        &[],
        "console.log('start');
         import('./b.js').then((b) => {
           console.log(b.default);
           return Promise.all([import('./a.js'), import(`./a.js`), import('./x/../a.js')]);
         }).then(([a, b, c]) => { a.f(); console.log(a === b, b === c, a.n); });
         console.log('end');",
        files,
        "start\nend\na\nb 1\n1\ntrue true 2\n",
    );
    // The namespace object is the one an import declaration gives.
    let (code, stdout, stderr) = execute(
        &[],
        "import * as a from './a.js'; console.log((await import('./a.js')) === a);
         import('./main.js').then((main) => console.log(main.last));
         export const last = 'last';",
        files,
    );
    assert_eq!((code, stdout.as_str()), (0, "a\ntrue\nlast\n"), "{stderr}");
}

#[test]
fn import_calls_take_ticks() {
    assert_script(
        &[],
        "let ticks = Promise.resolve();
         for (let i = 1; i < 5; i++) ticks = ticks.then(() => console.log(i));
         import('./a.js').then(() => console.log('imported'));",
        &[("/a.js", "console.log('a')")],
        "1\na\n2\n3\nimported\n4\n",
    );
}

#[test]
fn computed_specifiers_name_the_candidates() {
    assert_script(
        &["globalThis.load = (s) => import(s).catch((e) => e.message); './a.js';"],
        "const names = { a: './a.js' };
         (async () => {
           console.log((await import(names.a)).default);
           console.log((await import({ toString: () => './' + 'a.js' })).default);
           console.log(await load('./a' + '.js') === await import(names.a));
           console.log((await import(((s) => s[0])`./t.js`)).default);
           try { await import('./' + 'b.js') }
           catch (e) { console.log(e instanceof TypeError, e.message) }
           console.log(await load('./c.js'));
         })();",
        &[
            ("/a.js", "export default 'A'"),
            ("/b.js", ""),
            ("/t.js", "export default 'T'"),
        ],
        "A\nA\ntrue\nT\ntrue Cannot find module './b.js' imported from '/main.js'\n\
         Cannot find module './c.js' imported from '/preload.js'\n",
    );
}

#[test]
fn import_calls_reject() {
    let files = &[
        ("/syntax.js", "let = 1"),
        ("/early.js", "let a; let a;"),
        ("/link.js", "import { x } from './empty.js'"),
        (
            "/parent.js",
            "import './link.js'; console.log('not evaluated')",
        ),
        ("/lost.js", "import './none.js'"),
        ("/empty.js", ""),
        ("/throws.js", "console.log('once'); throw 'thrown'"),
        ("/late.js", "await 0; throw 'late'"),
        (
            "/importer.js",
            "import './late.js'; console.log('not evaluated')",
        ),
    ];
    assert_script(
        &[],
        "const name = (e) => typeof e === 'string' ? e : e.name;
         (async () => {
           for (const load of [
             () => import('./syntax.js'), () => import('./early.js'), () => import('./link.js'),
             () => import('./parent.js'), () => import('./lost.js'), () => import('./none.js'),
             () => import('bare'), () => import('./throws.js'), () => import('./throws.js'),
             () => import('./importer.js'), () => import('./late.js'),
             () => import({ toString() { throw 'string' } }), () => import(Symbol()),
             () => import('./empty.js', 1), () => import('./empty.js', { with: 1 }),
             () => import('./empty.js', { with: { a: 1 } }),
             () => import('./empty.js', { with: { a: 'b' } }),
           ]) console.log(await load().then(() => 'loaded', name));
           console.log(typeof await import('./empty.js', { with: {} }));
           console.log((await import('./link.js').catch((e) => e)).message);
         })();",
        files,
        "SyntaxError\nSyntaxError\nSyntaxError\nSyntaxError\nSyntaxError\nTypeError\n\
         TypeError\nonce\nthrown\nthrown\nlate\nlate\nstring\nTypeError\nTypeError\n\
         TypeError\nTypeError\nSyntaxError\nobject\n\
         The requested module './empty.js' does not provide an export named 'x'\n",
    );
    // An operand that throws does so before there is a promise.
    assert_script(
        &[],
        "try { import((() => { throw 1 })()) } catch (e) { console.log('sync', e) }",
        &[],
        "sync 1\n",
    );
    let (code, _, stderr) = execute_goal(Goal::Script, &[], "import('./none.js')", &[]);
    assert_eq!(code, 1);
    assert!(
        stderr.contains("Uncaught (in promise) TypeError"),
        "{stderr}"
    );
}

#[test]
fn imported_modules_see_the_script_scope() {
    assert_script(
        &["let p = 'p'; var q = 'q';"],
        "let s = 's'; var t = 't'; function u() { return 'u' }
         import('./a.js').then((a) => { s = 'S'; console.log(a.read()) });",
        &[("/a.js", "export const read = () => p + q + s + t + u();")],
        "pqStu\n",
    );
}

#[test]
fn import_calls_do_not_depend_on_patched_globals() {
    assert_script(
        &["class SyntaxError {}"],
        "const { log } = console;
         globalThis.Promise = globalThis.TypeError = undefined;
         import('./a.js').then((a) => log(a.default));
         import('./none.js').catch((e) => log(e.name));",
        &[("/a.js", "export default 'a'")],
        "TypeError\na\n",
    );
}

#[test]
fn import_meta_is_an_object_per_module() {
    let (code, stdout, stderr) = execute(
        &[],
        "import { meta, early } from './d/b c.js';
         console.log(import.meta === import.meta, import.meta === meta);
         console.log(import.meta.url, meta.url, early);
         console.log(Object.getPrototypeOf(import.meta), Object.keys(import.meta));
         import.meta.x = 1;
         console.log((() => import.meta.x)(), delete import.meta.url, 'url' in import.meta);
         export function url() { return import.meta.url }",
        &[(
            "/d/b c.js",
            "import { url } from '../main.js'; export const early = url();
             export const { meta } = { meta: import.meta };",
        )],
    );
    assert_eq!(
        (code, stdout.as_str()),
        (
            0,
            "true false\nfile:///main.js file:///d/b%20c.js file:///main.js\n\
             null [ url ]\n1 true false\n"
        ),
        "{stderr}"
    );
}
