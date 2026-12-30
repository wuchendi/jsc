//! Integration tests: the module goal (design/modules.md §2.1, §9) —
//! detection, module body semantics, module early errors and preload scripts.
#![allow(clippy::expect_used, clippy::panic)]

use jsc_core::codegen::{lower, lower_all};
use jsc_core::emit::{CompileOptions, StackGuard, emit};
use jsc_core::frontend::{Dialect, Goal, Program, parse};
use jsc_core::run::{Capture, Sinks, run};
mod common;
use common::gc_stress_from_env;

fn parse_js(src: &str, goal: Goal) -> Program {
    parse(src, Dialect::Js, goal).unwrap_or_else(|e| panic!("`{src}` should parse: {e}"))
}

/// Run `module` as a module after the scripts `preloads`; its exit code,
/// stdout and stderr.
fn execute(preloads: &[&str], module: &str) -> (i32, String, String) {
    let preloads: Vec<Program> = preloads
        .iter()
        .map(|src| parse_js(src, Goal::Script))
        .collect();
    let ir = lower_all(&preloads, &parse_js(module, Goal::Module))
        .unwrap_or_else(|e| panic!("`{module}` should lower: {}", e.error));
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
    let (code, stdout, stderr) = execute(preloads, module);
    assert_eq!(
        (code, stdout.as_str()),
        (0, expected),
        "`{module}`: {stderr}"
    );
}

/// Assert `module` ends with an uncaught error whose report holds `expected`.
fn throws(module: &str, expected: &str) {
    let (code, _, stderr) = execute(&[], module);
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
        "export { a as b } let a, b; export { b }",
    ] {
        let error = compile_error(src).unwrap_or_else(|| panic!("`{src}` should be rejected"));
        assert!(!error.contains("not supported"), "`{src}`: {error}");
    }
}

#[test]
fn later_stages_are_rejected() {
    for src in [
        "import './a.js'",
        "import a from './a.js'",
        "export * from './a.js'",
        "export { a } from './a.js'",
        "import.meta",
    ] {
        let error = compile_error(src).expect("should be rejected");
        assert!(error.contains("not supported yet"), "`{src}`: {error}");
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
    let script = |src| parse_js(src, Goal::Script);
    let entry = parse_js("1", Goal::Module);
    let error = lower_all(&[script("1"), script("let a; let a")], &entry).expect_err("invalid");
    assert_eq!(error.program, 1);
    let error = lower_all(&[script("let a"), script("var a")], &entry).expect_err("invalid");
    assert_eq!(error.program, 1);
    let error = lower_all(&[script("1")], &parse_js("import 'a'", Goal::Module));
    assert_eq!(error.expect_err("unsupported").program, 1);
}
