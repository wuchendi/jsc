//! Integration tests: first-class function values, higher-order functions, and arrows.

mod common;
use common::assert_eval;

// ---------------------------------------------------------------------------
// Combined higher-order / closure scenarios (>= 6 mixed features).
// ---------------------------------------------------------------------------

/// 1. A higher-order function that **accepts** a closure argument and applies
///    it — the closure captures an enclosing binding by reference.
#[test]
fn higher_order_accepts_capturing_closure() {
    assert_eval(
        "function applyTwice(f, x) { return f(f(x)) }
         let base = 10;
         let addBase = n => n + base;
         applyTwice(addBase, 22)",
        "42",
    );
}

/// 2. A higher-order function that **returns** a closure (returned-function
///    escapes its defining frame and still reads the captured value).
#[test]
fn higher_order_returns_closure() {
    assert_eval(
        "function adder(x) { return y => x + y }
         let add5 = adder(5);
         add5(37)",
        "42",
    );
}

/// 3. An **array of functions** dispatched through the funcref table
///    (`call_indirect`) by index.
#[test]
fn array_of_functions_called_by_index() {
    assert_eval(
        "function dbl(n) { return n * 2 }
         let ops = [dbl, n => n + 1, n => n * n];
         ops[0](3) + ops[1](10) + ops[2](5)",
        // 6 + 11 + 25
        "42",
    );
}

/// 7. Functions stored in **object properties** and called through the member
///    expression (`o.f(a, b)`) — a plain function value field, no `this`.
#[test]
fn function_value_in_object_property_called() {
    assert_eval(
        "function add(a, b) { return a + b }
         let o = { f: add, g: (a, b) => a * b };
         o.f(40, 2)",
        "42",
    );
    assert_eval(
        "let o = { g: (a, b) => a * b };
         o.g(6, 7)",
        "42",
    );
}

/// 9. `typeof` a function value is `"function"` and a function value is always
///    truthy (used to branch).
#[test]
fn function_value_typeof_and_truthiness() {
    assert_eval("typeof (x => x)", "function");
    assert_eval("function f() {} typeof f", "function");
    assert_eval("let f = () => 0; f ? 42 : 0", "42");
}

// ---------------------------------------------------------------------------
// Function, closure, and member-assignment acceptance list, end to end.
// ---------------------------------------------------------------------------

#[test]
fn functions_and_closures_end_to_end() {
    // Member-compound assignment.
    assert_eval("let a = [10, 20]; a[0] += 5; a[0]", "15");
    assert_eval("let o = { x: 1 }; o.x += 41; o.x", "42");
    // First-class function values.
    assert_eval(
        "function add(a, b) { return a + b } let f = add; f(40, 2)",
        "42",
    );
    assert_eval(
        "function apply(f, x) { return f(x) } function dbl(n) { return n * 2 } apply(dbl, 21)",
        "42",
    );
    // Arrow functions.
    assert_eval("let add = (a, b) => a + b; add(40, 2)", "42");
    assert_eval("let sq = x => x * x; sq(7)", "49");
    // Return-fn closure + mutable counter.
    assert_eval(
        "function adder(x) { return y => x + y } let a5 = adder(5); a5(37)",
        "42",
    );
    assert_eval(
        "function counter() { let c = 0; return function() { c = c + 1; return c } }
         let n = counter(); n(); n(); n()",
        "3",
    );
    assert_eval("typeof (x => x)", "function");
}

// ---------------------------------------------------------------------------
// Every function kind and expression position passes its arguments, also in a
// program with no other call.
// ---------------------------------------------------------------------------

/// An object-literal setter is the program's only function: `o.x = 5` passes
/// one argument.
#[test]
fn arguments_of_object_literal_setter_only_function() {
    assert_eval("var o = { set x(v) { this.y = v } }; o.x = 5; o.y", "5");
    assert_eval(
        "var o = { set x(v) { this.y = v }, get x() { return this.y } }; o.x = 5; o.x",
        "5",
    );
}

/// A getter body containing an arrow and its call.
#[test]
fn arguments_of_object_literal_getter_body() {
    assert_eval(
        "var o = { get x() { var f = (a) => a; return f(7) } }; o.x",
        "7",
    );
    assert_eval(
        "var o = { get x() { return { m() { var f = (a) => a; return f(7) } } } }; o.x.m()",
        "7",
    );
}

/// A class whose only function is an (instance or static) setter.
#[test]
fn arguments_of_class_setter_only_function() {
    assert_eval(
        "class C { set x(v) { this.y = v } }; var c = new C(); c.x = 5; c.y",
        "5",
    );
    assert_eval(
        "class C { static set x(v) { this.y = v } }; C.x = 5; C.y",
        "5",
    );
}

/// Class field initializers (instance and static) containing arrows.
#[test]
fn arguments_of_class_field_initializers() {
    assert_eval(
        "class C { static s = (() => { var f = (a) => a; return f(7) })() }; C.s",
        "7",
    );
    assert_eval(
        "class C { s = (() => { var f = (a) => a; return f(7) })() }; new C().s",
        "7",
    );
}

/// Setters nested in function, method, and getter bodies.
#[test]
fn arguments_of_nested_setters() {
    assert_eval(
        "function mk() { return { set x(v) { this.y = v } } }; var o = mk(); o.x = 5; o.y",
        "5",
    );
    assert_eval(
        "var o = { m() { return { set x(v) { this.y = v } } } }; var p = o.m(); p.x = 5; p.y",
        "5",
    );
}

/// Computed property names: object-literal keys and assignment targets.
#[test]
fn arguments_of_computed_keys() {
    assert_eval("var o = { [((a) => a)(\"k\")]: 1 }; o.k", "1");
    assert_eval("var o = {}; o[((a) => a)(\"k\")] = 1; o.k", "1");
}

/// Default parameter values of declarations, expressions, arrows, and
/// constructors.
#[test]
fn arguments_of_param_defaults() {
    assert_eval("function g(x = ((a, b) => b)(1, 2)) { return x }; g()", "2");
    assert_eval(
        "var g = function (x = ((a, b) => b)(1, 2)) { return x }; g()",
        "2",
    );
    assert_eval("var g = (x = ((a, b) => b)(1, 2)) => x; g()", "2");
    assert_eval(
        "class C { constructor(x = ((a, b) => b)(1, 2)) { this.x = x } }; new C().x",
        "2",
    );
}

/// Destructuring defaults in declarations and assignments.
#[test]
fn arguments_of_destructuring_defaults() {
    assert_eval("var { r = ((a) => a)(7) } = {}; r", "7");
    assert_eval("var [r = ((a) => a)(7)] = []; r", "7");
    assert_eval("var r; ({ r = ((a) => a)(7) } = {}); r", "7");
}

/// do-while, for-in, for-of (head and body), and labeled statements.
#[test]
fn arguments_of_loop_statements() {
    assert_eval(
        "var r; do { var f = (a) => a; r = f(7) } while (false); r",
        "7",
    );
    assert_eval(
        "var r; for (var k in {a:1}) { var f = (a) => a; r = f(7) }; r",
        "7",
    );
    assert_eval(
        "var r; for (var k of [1]) { var f = (a) => a; r = f(7) }; r",
        "7",
    );
    assert_eval("var r; for (var k of [((a) => a)(7)]) { r = k }; r", "7");
    assert_eval(
        "var r; l: while (true) { var f = (a) => a; r = f(7); break l }; r",
        "7",
    );
}

/// Template-literal substitutions.
#[test]
fn arguments_of_template_literal() {
    assert_eval("var r = +`${((a) => a)(7)}`; r", "7");
}

/// Optional calls pad missing arguments like plain calls.
#[test]
fn arguments_of_optional_chain() {
    assert_eval("var f = (...r) => r.length; f?.(1, 2, 3)", "3");
    assert_eval("var r = [1].map(x => x)?.[((a) => a)(0)]; r", "1");
}

/// `yield` operands are scanned.
#[test]
fn arguments_of_yield_operand() {
    assert_eval(
        "function* g() { yield ((a) => a)(7) }; g().next().value",
        "7",
    );
}

/// A named function expression binds its own name inside its body.
#[test]
fn named_function_expression_binds_its_own_name() {
    assert_eval(
        "const g = function f(n) { return n ? n + f(n - 1) : 0 }; g(4)",
        "10",
    );
    assert_eval("(function f() { return typeof f })()", "function");
    assert_eval("const g = function f() { return f === g }; g()", "true");
    // The name is not visible outside the expression.
    assert_eval("const g = function f() {}; typeof f", "undefined");
    // A parameter or a body declaration of the same name shadows it.
    assert_eval("(function f(f) { return f })(7)", "7");
    assert_eval("(function f() { var f = 3; return f })()", "3");
    // A closure inside the body still sees the function.
    assert_eval(
        "const g = function f(n) { return [n].map(x => x ? f(x - 1) + 1 : 0)[0] }; g(3)",
        "3",
    );
    // Constructing through the expression keeps the binding.
    assert_eval(
        "const C = function K() { this.same = K === C }; new C().same",
        "true",
    );
}

/// Assigning to a function expression own name throws like any constant.
#[test]
fn named_function_expression_name_is_read_only() {
    assert_eval(
        "let r; try { (function f() { f = 1 })() } catch (e) { r = String(e) } r",
        "TypeError: Assignment to constant variable.",
    );
}

// ---------------------------------------------------------------------------
// More parameters or arguments than the uniform ABI has slots (4).
// ---------------------------------------------------------------------------

/// Every kind of function reads its parameters past the slots, however it is
/// called; a missing one is `undefined`.
#[test]
fn parameters_past_the_slots() {
    let sum = "a + b + c + d + e + (f === undefined ? '-' : f)";
    for (setup, call) in [
        (
            format!("function g(a, b, c, d, e, f) {{ return {sum} }}"),
            "g",
        ),
        (format!("let g = (a, b, c, d, e, f) => {sum};"), "g"),
        (
            format!("let o = {{ m(a, b, c, d, e, f) {{ return {sum} }} }};"),
            "o.m",
        ),
        (
            format!("function h(a, b, c, d, e, f) {{ return {sum} }} let g = h.bind(null);"),
            "g",
        ),
        (
            format!(
                "class A {{ constructor(a, b, c, d, e, f) {{ this.s = {sum} }} }}
                 class B extends A {{ constructor(...xs) {{ super(...xs) }} }}
                 class C extends A {{}}
                 let g = (...xs) => {{ let s = new A(...xs).s;
                   return s === new B(...xs).s && s === new C(...xs).s ? s : 'differ' }};"
            ),
            "g",
        ),
        (
            format!(
                "function* h(a, b, c, d, e, f) {{ yield {sum} }} let g = (...xs) => h(...xs).next().value;"
            ),
            "g",
        ),
    ] {
        assert_eval(
            &format!("{setup} {call}('1','2','3','4','5','6','7')"),
            "123456",
        );
        assert_eval(&format!("{setup} {call}('1','2','3','4','5')"), "12345-");
        assert_eval(
            &format!("{setup} {call}('1','2')"),
            "12undefinedundefinedundefined-",
        );
        assert_eval(&format!("{setup} {call}(...'123456')"), "123456");
    }
}

/// Defaults, patterns, captured parameters, rest and `arguments` past the
/// slots.
#[test]
fn parameter_forms_past_the_slots() {
    assert_eval(
        "function f(a, b, c, d, e = a + 1, { x, y } = { x: 8, y: e }, [z] = [7], ...r) {
           let set = () => { e = 'set' };
           let before = [e, x, y, z, r.join('')].join();
           set();
           return before + e;
         }
         [f(1), f(1, 2, 3, 4, 5, { x: 6 }, [9], 'r', 's')].join(' | ')",
        "2,8,2,7,set | 5,6,,9,rsset",
    );
    assert_eval(
        "function f(a, b, c, d, e, g) { e = 'e'; return arguments.length + arguments[4] + arguments[6] + e + g }
         f(1, 2, 3, 4, 5, 6, 7)",
        "19e6",
    );
    assert_eval(
        "function f(a, b, c, d, e, ...r) { return '' + e + r.length + r[1] } f(1, 2, 3, 4, 5, 6, 7) + f(1, 2)",
        "527undefined0undefined",
    );
}

/// The arguments of an outer call survive the calls that evaluate them and
/// the ones its parameter defaults make.
#[test]
fn overflowing_calls_nest() {
    assert_eval(
        "function f(a, b, c, d, e, g = f(1, 1, 1, 1, 1, 1)) { return a + b + c + d + e + g }
         f(1, 2, 3, 4, f(1, 1, 1, 1, 1, 0), f(2, 2, 2, 2, 2, 2)) + f(0, 0, 0, 0, 10)",
        "43",
    );
    assert_eval(
        "let log = []; let t = x => (log.push(x), x);
         function f(a) { return a } f(t(1), t(2), t(3), t(4), t(5), t(6)); log.join('')",
        "123456",
    );
}

/// A function called by name and through its value behaves the same, whatever
/// its parameters, body and argument count.
#[test]
fn named_and_indirect_calls_agree() {
    for (declaration, name) in [
        ("function f(a, b) { return '' + a + b }", "f"),
        ("function f(a, b = a + 1) { return '' + a + b }", "f"),
        ("function f({ x } = { x: 7 }, b) { return '' + x + b }", "f"),
        (
            "function f(a, b) { a = a + 1; return (() => '' + a + b)() }",
            "f",
        ),
        (
            "function f(a, b) { return a > 0 ? f(a - 1, b) + 'r' : '' + a + b }",
            "f",
        ),
        ("function f() { return 'none' }", "f"),
        ("function f(a, ...r) { return a + ':' + r.length }", "f"),
        ("function f(a) { return a + ':' + arguments.length }", "f"),
        ("function f(a, b) { return typeof this + a + b }", "f"),
        ("function f(a, b) { return typeof new.target + a + b }", "f"),
        (
            "function* g(a, b) { yield a; yield b } function f(a, b) { return [...g(a, b)].join() }",
            "f",
        ),
        (
            "function f(a, b) { try { throw a } catch (e) { return '' + e + b } }",
            "f",
        ),
    ] {
        for args in ["", "1", "1, 2", "1, 2, 3", "1, 2, 3, 4, 5", "...[1, 2]"] {
            assert_eval(
                &format!(
                    "{declaration} let v = [{name}][0]; let o = {{ v }};
                     let bound = o.v.bind(undefined);
                     let named = {name}({args});
                     [v({args}) === named, bound({args}) === named].join()"
                ),
                "true,true",
            );
        }
    }
}

/// A function called by name keeps its own receiver, `name`, `length` and
/// constructor behavior as a value.
#[test]
fn a_named_call_leaves_the_function_value_alone() {
    assert_eval(
        "function f(a, b) { return a + b } f(1, 2);
         function P(x) { this.x = x } P.prototype.m = f;
         function Q(x) { return { x } }
         function R(x) { R.last = x } R(1);
         let p = new P(5), r = new R(6);
         [f.name, f.length, p.m(3, 4), p.x, new Q(8).x, Q(9).x, r instanceof R, R.last].join()",
        "f,2,7,5,8,9,true,6",
    );
}

/// Arguments of a named call are evaluated in order, the surplus ones too.
#[test]
fn named_call_arguments_run_in_order() {
    assert_eval(
        "let log = ''; let t = x => { log += x; return x };
         function f(a, b) { return a - b }
         [f(t(5), f(t(4), t(1))), f(t(9)), f(t(1), t(2), t(3)), log].join()",
        "2,NaN,-1,5419123",
    );
}
