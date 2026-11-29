//! Integration tests: the `Promise` combinators `all` / `allSettled` / `any`
//! / `race` over the iteration protocol, `Promise.resolve` / `reject` with
//! `this` as the constructor, the keyed combinators `allKeyed` /
//! `allSettledKeyed`, `Promise.try`, and `Math.sumPrecise` (DESIGN.md §6.7).

mod common;
use common::{
    assert_bool, assert_nan, assert_number, assert_output, assert_same_under_gc_stress,
    assert_string,
};

// --- Promise.all ------------------------------------------------------------------

#[test]
fn all_over_arrays_sets_and_generators() {
    assert_output(
        "Promise.all([1, Promise.resolve(2), new Promise((r) => r(3))])
           .then((v) => console.log(v.join(',')))",
        "1,2,3\n",
    );
    assert_output(
        "Promise.all(new Set([1, Promise.resolve(2)])).then((v) => console.log(v.join(',')))",
        "1,2\n",
    );
    assert_output(
        "function* g() { yield 1; yield Promise.resolve(2); yield 3; }
         Promise.all(g()).then((v) => console.log(v.join(',')))",
        "1,2,3\n",
    );
    assert_output(
        "Promise.all([]).then((v) => console.log(Array.isArray(v) + ' ' + v.length))",
        "true 0\n",
    );
}

#[test]
fn all_keeps_index_order_whatever_the_settlement_order() {
    assert_output(
        "let r1; const p1 = new Promise((r) => { r1 = r; });
         Promise.all([p1, 2, Promise.resolve(3)]).then((v) => console.log(v.join(',')));
         Promise.resolve().then(() => r1(1));",
        "1,2,3\n",
    );
}

#[test]
fn all_rejects_with_the_first_rejection() {
    assert_output(
        "Promise.all([1, Promise.reject('e1'), Promise.reject('e2')])
           .then(() => console.log('no'), (e) => console.log(e))",
        "e1\n",
    );
}

#[test]
fn all_awaited_at_top_level() {
    assert_output(
        "const v = await Promise.all([Promise.resolve('a'), 'b']); console.log(v.join(''))",
        "ab\n",
    );
}

// --- Promise.allSettled -----------------------------------------------------------

#[test]
fn all_settled_reports_every_outcome() {
    assert_output(
        "Promise.allSettled([1, Promise.reject(2), Promise.resolve(3)])
           .then((r) => console.log(JSON.stringify(r)))",
        "[{\"status\":\"fulfilled\",\"value\":1},{\"status\":\"rejected\",\"reason\":2},{\"status\":\"fulfilled\",\"value\":3}]\n",
    );
    assert_output(
        "function* g() { yield Promise.reject('x'); }
         Promise.allSettled(g()).then((r) => console.log(r[0].status + ' ' + r[0].reason))",
        "rejected x\n",
    );
}

// --- Promise.any --------------------------------------------------------------------

#[test]
fn any_takes_the_first_fulfillment() {
    assert_output(
        "Promise.any([Promise.reject(1), Promise.resolve(2), 3]).then((v) => console.log(v))",
        "2\n",
    );
    assert_output(
        "Promise.any(new Set([Promise.reject(1), 'ok'])).then((v) => console.log(v))",
        "ok\n",
    );
}

#[test]
fn any_of_all_rejected_is_an_aggregate_error() {
    assert_output(
        "Promise.any([Promise.reject(1), Promise.reject(2)]).catch((e) =>
           console.log((e instanceof AggregateError) + ' ' + e.errors.join(',') + ' ' +
             Object.getOwnPropertyDescriptor(e, 'errors').enumerable))",
        "true 1,2 false\n",
    );
    assert_output(
        "Promise.any([]).catch((e) =>
           console.log((e instanceof AggregateError) + ' ' + e.errors.length))",
        "true 0\n",
    );
}

// --- Promise.race -------------------------------------------------------------------

#[test]
fn race_settles_with_the_first_settlement() {
    assert_output(
        "Promise.race([new Promise(() => {}), Promise.resolve(3)]).then((v) => console.log(v))",
        "3\n",
    );
    assert_output(
        "function* g() { yield Promise.reject('r'); yield new Promise(() => {}); }
         Promise.race(g()).catch((e) => console.log(e))",
        "r\n",
    );
}

// --- abrupt completions -------------------------------------------------------------

#[test]
fn a_throwing_next_rejects_without_closing() {
    assert_output(
        "let closed = false;
         const it = { [Symbol.iterator]() { return {
           next() { throw new Error('boom'); },
           return() { closed = true; return {}; },
         }; } };
         Promise.all(it).catch((e) => console.log(e.message + ' ' + closed))",
        "boom false\n",
    );
}

#[test]
fn a_throwing_resolve_call_closes_the_iterator() {
    assert_output(
        "let closed = false;
         const it = { [Symbol.iterator]() { return {
           next() { return { value: 1, done: false }; },
           return() { closed = true; return {}; },
         }; } };
         Promise.resolve = function () { throw new Error('r'); };
         Promise.all(it).catch((e) => console.log(e.message + ' ' + closed))",
        "r true\n",
    );
}

#[test]
fn a_throwing_resolve_lookup_rejects_before_iterating() {
    // `GetPromiseResolve` runs before `GetIterator`: the iterator is never
    // opened, so there is nothing to close.
    assert_output(
        "let opened = false;
         const it = { [Symbol.iterator]() { opened = true; return [][Symbol.iterator](); } };
         Object.defineProperty(Promise, 'resolve', { get() { throw new Error('g'); } });
         Promise.race(it).catch((e) => console.log(e.message + ' ' + opened))",
        "g false\n",
    );
    assert_output(
        "Promise.resolve = 1;
         Promise.all([]).catch((e) => console.log(e instanceof TypeError))",
        "true\n",
    );
}

#[test]
fn a_non_iterable_rejects() {
    assert_output(
        "Promise.all(5).catch((e) => console.log(e instanceof TypeError))",
        "true\n",
    );
}

// --- `this` as the constructor ------------------------------------------------------

#[test]
fn all_uses_this_as_the_constructor() {
    assert_bool(
        "class P extends Promise {}
         P.all([1]) instanceof P && P.race([1]) instanceof P &&
           P.allSettled([]) instanceof P && P.any([1]) instanceof P",
        true,
    );
    // A non-promise constructor with a synchronous `resolve` / `then`.
    assert_output(
        "function C(executor) {
           executor((v) => console.log('resolved ' + v.join(',')), () => {});
         }
         C.resolve = function (v) { return { then(f) { f(v * 10); } }; };
         Promise.all.call(C, [1, 2]);",
        "resolved 10,20\n",
    );
    assert_bool(
        "try { Promise.all.call({}, []); false } catch (e) { e instanceof TypeError }",
        true,
    );
    assert_bool(
        "try { Promise.any.call(1, []); false } catch (e) { e instanceof TypeError }",
        true,
    );
}

/// A callable but non-constructor `this` (a builtin function, an arrow, a
/// method) throws a `TypeError` from `NewPromiseCapability`, with and
/// without an iterable argument.
#[test]
fn a_non_constructor_function_this_throws() {
    for m in ["all", "allSettled", "race", "any", "resolve", "reject"] {
        for c in ["Math.max", "parseInt", "() => 1", "({ m() {} }).m"] {
            assert_bool(
                &format!(
                    "try {{ Promise.{m}.call({c}); false }} catch (e) {{ e instanceof TypeError }}"
                ),
                true,
            );
        }
    }
    assert_bool(
        "try { Promise.all.call(Math.max, []); false } catch (e) { e instanceof TypeError }",
        true,
    );
    assert_output(
        "Promise.all.call(Promise, [1]).then((v) => console.log(v.length, v[0]));",
        "1 1\n",
    );
}

#[test]
fn combinator_function_properties() {
    assert_string(
        "[Promise.all, Promise.allSettled, Promise.any, Promise.race]
           .map((f) => f.name + f.length).join(',')",
        "all1,allSettled1,any1,race1",
    );
}

// --- Promise.resolve / Promise.reject -------------------------------------------------

#[test]
fn resolve_and_reject_construct_from_this() {
    assert_bool("class P extends Promise {} P.resolve(1) instanceof P", true);
    assert_bool(
        "class P extends Promise {} const p = P.reject(1); p.catch(() => {}); p instanceof P",
        true,
    );
    assert_bool(
        "class P extends Promise {} const p = new P((r) => r(1)); P.resolve(p) === p",
        true,
    );
    // `p.constructor` is `P`, not `%Promise%`: a fresh promise adopts it.
    assert_bool(
        "class P extends Promise {} const p = new P((r) => r(1));
         const q = Promise.resolve(p); q !== p && !(q instanceof P)",
        true,
    );
    assert_output(
        "class P extends Promise {} Promise.resolve(new P((r) => r(7))).then((v) => console.log(v))",
        "7\n",
    );
    assert_bool(
        "const p = Promise.resolve(1); Promise.resolve(p) === p",
        true,
    );
}

#[test]
fn resolve_and_reject_reject_a_non_constructor_this() {
    assert_bool(
        "try { Promise.resolve.call(1); false } catch (e) { e instanceof TypeError }",
        true,
    );
    assert_bool(
        "try { Promise.reject.call(undefined, 1); false } catch (e) { e instanceof TypeError }",
        true,
    );
    assert_bool(
        "try { Promise.resolve.call({}, 1); false } catch (e) { e instanceof TypeError }",
        true,
    );
}

// --- one-argument programs ---------------------------------------------------------
//
// The widest call in each of these sources takes one argument (`K = 1`), so the
// executor's `reject` and a two-handler `then` overflow the positional slots.

#[test]
fn combinators_in_one_argument_programs() {
    assert_output(
        "Promise.all([1, 2]).then((v) => console.log(v.length));",
        "2\n",
    );
    assert_output("Promise.race([1]).then((v) => console.log(v));", "1\n");
    assert_output(
        "Promise.allSettled([1]).then((v) => console.log(v.length));",
        "1\n",
    );
    assert_output("Promise.any([1]).then((v) => console.log(v));", "1\n");
    assert_output("Promise.all([]).then((v) => console.log(v.length));", "0\n");
}

#[test]
fn capability_executor_gets_both_settlers_in_one_argument_programs() {
    assert_output(
        "new Promise(function () { console.log(typeof arguments[1]); });",
        "function\n",
    );
    assert_output(
        "class P extends Promise {} P.resolve(1).then((v) => console.log(v));",
        "1\n",
    );
    assert_output(
        "class P extends Promise {} P.reject(2).catch((v) => console.log(v));",
        "2\n",
    );
    assert_output(
        "class P extends Promise {} P.reject(3).finally(() => console.log(0)).catch((v) => console.log(v));",
        "0\n3\n",
    );
    assert_output(
        "class P extends Promise {} P.all([P.resolve(4)]).then((v) => console.log(v[0]));",
        "4\n",
    );
    assert_output(
        "class P extends Promise {} P.race([P.reject(5)]).catch((v) => console.log(v));",
        "5\n",
    );
}

// --- Math.sumPrecise ----------------------------------------------------------------

#[test]
fn sum_precise_is_exact() {
    assert_number("Math.sumPrecise([0.1, 0.2, 0.3])", 0.6);
    assert_number("Math.sumPrecise([1e20, 0.1, -1e20])", 0.1);
    assert_number("Math.sumPrecise([1, 1e100, 1, -1e100])", 2.0);
    // An exact tie rounds to even.
    assert_number("Math.sumPrecise([-0.1, -0.2])", -0.300_000_000_000_000_04);
    // No intermediate overflow.
    assert_number("Math.sumPrecise([1e308, 1e308, -1e308])", 1e308);
    assert_number(
        "Math.sumPrecise([Number.MAX_VALUE, Number.MAX_VALUE])",
        f64::INFINITY,
    );
    assert_number("Math.sumPrecise([5e-324, 5e-324])", 1e-323);
    assert_number("Math.sumPrecise(new Set([1, 2]))", 3.0);
    assert_number(
        "function* g() { yield 0.5; yield 0.25; } Math.sumPrecise(g())",
        0.75,
    );
}

#[test]
fn sum_precise_special_values() {
    assert_bool("Object.is(Math.sumPrecise([]), -0)", true);
    assert_bool("Object.is(Math.sumPrecise([-0, -0]), -0)", true);
    assert_bool("Object.is(Math.sumPrecise([-0, 0]), 0)", true);
    assert_bool("Object.is(Math.sumPrecise([1, -1]), 0)", true);
    assert_nan("Math.sumPrecise([Infinity, -Infinity])");
    assert_nan("Math.sumPrecise([NaN, 1])");
    assert_number("Math.sumPrecise([Infinity, 1, 1e308])", f64::INFINITY);
    assert_number("Math.sumPrecise([-Infinity, -1])", f64::NEG_INFINITY);
    assert_string(
        "Math.sumPrecise.name + Math.sumPrecise.length",
        "sumPrecise1",
    );
}

#[test]
fn sum_precise_rejects_non_numbers_and_closes() {
    assert_bool(
        "try { Math.sumPrecise([1, '2']); false } catch (e) { e instanceof TypeError }",
        true,
    );
    assert_bool(
        "let closed = false;
         const it = { [Symbol.iterator]() { let i = 0; return {
           next() { return { value: i++ ? 'x' : 1, done: false }; },
           return() { closed = true; return {}; },
         }; } };
         try { Math.sumPrecise(it); false } catch (e) { e instanceof TypeError && closed }",
        true,
    );
    assert_bool(
        "try { Math.sumPrecise(5); false } catch (e) { e instanceof TypeError }",
        true,
    );
}

// --- Promise.try --------------------------------------------------------------------

#[test]
fn try_resolves_with_the_callback_result_and_passes_the_arguments() {
    assert_output(
        "Promise.try((a, b, c, d) => [a, b, c, d].join(','), 1, 2, 3, 4)
           .then((v) => console.log(v))",
        "1,2,3,4\n",
    );
    assert_output(
        "Promise.try(function () { return arguments.length; }).then((v) => console.log(v))",
        "0\n",
    );
}

#[test]
fn try_turns_a_sync_throw_into_a_rejection() {
    assert_output(
        "const p = Promise.try(() => { throw new Error('boom'); });
         console.log(p instanceof Promise);
         p.then(() => console.log('no'), (e) => console.log(e.message));",
        "true\nboom\n",
    );
    assert_output(
        "Promise.try(42).then(() => console.log('no'), (e) => console.log(e instanceof TypeError))",
        "true\n",
    );
}

#[test]
fn try_returns_a_promise_of_the_receiver_unwrapped() {
    assert_bool(
        "const p = Promise.resolve(1); Promise.try(() => p) === p",
        true,
    );
    assert_bool(
        "class Sub extends Promise {}
         const p = Sub.try(() => 1);
         p instanceof Sub && p.constructor === Sub",
        true,
    );
    assert_bool(
        "class Sub extends Promise {}
         const p = Sub.resolve(1);
         Sub.try(() => p) === p && Promise.try(() => p) !== p",
        true,
    );
}

#[test]
fn try_requires_an_object_constructor_receiver() {
    assert_bool(
        "let ok = true;
         for (const c of [undefined, null, 1, 's', true, Symbol()]) {
           try { Promise.try.call(c, () => 1); ok = false; } catch (e) { ok = ok && e instanceof TypeError; }
         }
         try { Promise.try.call({}, () => 1); ok = false; } catch (e) { ok = ok && e instanceof TypeError; }
         ok",
        true,
    );
    assert_bool(
        "function C() { throw new RangeError('x'); }
         try { Promise.try.call(C, () => 1); false } catch (e) { e instanceof RangeError }",
        true,
    );
}

#[test]
fn try_descriptor_length_name_not_constructor() {
    assert_string(
        "const d = Object.getOwnPropertyDescriptor(Promise, 'try');
         [d.writable, d.enumerable, d.configurable, Promise.try.length, Promise.try.name].join(',')",
        "true,false,true,1,try",
    );
    assert_bool(
        "try { new Promise.try(() => 1); false } catch (e) { e instanceof TypeError }",
        true,
    );
}

// --- Promise.allKeyed / allSettledKeyed ---------------------------------------------

#[test]
fn all_keyed_resolves_a_null_prototype_object_in_key_order() {
    assert_output(
        "let r1; const p1 = new Promise((r) => { r1 = r; });
         Promise.allKeyed({ b: p1, a: 2, c: Promise.resolve(3) }).then((v) => {
           console.log(Object.getPrototypeOf(v) === null);
           console.log(Reflect.ownKeys(v).join(','));
           console.log(v.a + v.b + v.c);
           const d = Object.getOwnPropertyDescriptor(v, 'b');
           console.log([d.writable, d.enumerable, d.configurable].join(','));
         });
         Promise.resolve().then(() => r1(1));",
        "true\nb,a,c\n6\ntrue,true,true\n",
    );
    assert_output(
        "Promise.allKeyed({}).then((v) => console.log(Reflect.ownKeys(v).length))",
        "0\n",
    );
}

#[test]
fn all_keyed_includes_symbol_keys_and_skips_non_enumerable_and_inherited() {
    assert_output(
        "const s = Symbol('s');
         const o = Object.create({ inherited: 1 });
         o.x = 'x'; o[s] = Promise.resolve('sym');
         Object.defineProperty(o, 'hidden', { value: 3, enumerable: false });
         Promise.allKeyed(o).then((v) => {
           console.log(Object.keys(v).join(','));
           console.log(v[s]);
           console.log('hidden' in v, 'inherited' in v);
         });",
        "x\nsym\nfalse false\n",
    );
    assert_output(
        "function fn() {} fn.key = Promise.resolve('val');
         Promise.allKeyed(fn).then((v) => console.log(Reflect.ownKeys(v).join(',') + ' ' + v.key))",
        "key val\n",
    );
}

#[test]
fn all_keyed_rejects_with_the_first_rejection_and_for_a_non_object() {
    assert_output(
        "Promise.allKeyed({ a: 1, b: Promise.reject('e1'), c: Promise.reject('e2') })
           .then(() => console.log('no'), (e) => console.log(e))",
        "e1\n",
    );
    assert_output(
        "Promise.all([undefined, null, 1, 's'].map((v) =>
           Promise.allKeyed(v).then(() => 'no', (e) => e instanceof TypeError)))
           .then((r) => console.log(r.join(',')))",
        "true,true,true,true\n",
    );
    assert_output(
        "const o = { get a() { throw 'getter'; } };
         Promise.allKeyed(o).then(() => console.log('no'), (e) => console.log(e))",
        "getter\n",
    );
}

#[test]
fn all_keyed_reads_resolve_once_and_calls_it_per_enumerable_key() {
    assert_output(
        "const orig = Promise.resolve; let gets = 0, calls = 0;
         Object.defineProperty(Promise, 'resolve', { configurable: true, get() {
           gets++; return function (v) { calls++; return orig.call(Promise, v); };
         } });
         const o = { a: 1, b: 2 };
         Object.defineProperty(o, 'h', { value: 3, enumerable: false });
         Promise.allKeyed(o);
         console.log(gets + ' ' + calls);",
        "1 2\n",
    );
    assert_output(
        "delete Promise.resolve;
         Promise.allKeyed({ a: 1 }).then(() => console.log('no'), (e) => console.log(e instanceof TypeError))",
        "true\n",
    );
}

#[test]
fn all_settled_keyed_reports_every_outcome() {
    assert_output(
        "Promise.allSettledKeyed({ a: 1, b: Promise.reject(2), c: Promise.resolve(3) })
           .then((r) => {
             console.log(Object.getPrototypeOf(r) === null);
             console.log(JSON.stringify(r));
           })",
        "true\n{\"a\":{\"status\":\"fulfilled\",\"value\":1},\"b\":{\"status\":\"rejected\",\"reason\":2},\"c\":{\"status\":\"fulfilled\",\"value\":3}}\n",
    );
}

#[test]
fn keyed_combinators_with_a_proxy_argument() {
    assert_output(
        "const p = new Proxy({ a: 1, b: 2 }, { ownKeys() { return ['b', 'a']; } });
         Promise.allKeyed(p).then((v) => console.log(Object.keys(v).join(',')))",
        "b,a\n",
    );
    assert_output(
        "const p = new Proxy({ k: 1 }, { getOwnPropertyDescriptor() { throw 'gopd'; } });
         Promise.allKeyed(p).then(() => console.log('no'), (e) => console.log(e))",
        "gopd\n",
    );
    assert_output(
        "const p = new Proxy({}, { ownKeys() { throw 'keys'; } });
         Promise.allSettledKeyed(p).then(() => console.log('no'), (e) => console.log(e))",
        "keys\n",
    );
}

#[test]
fn keyed_descriptors_length_name() {
    assert_string(
        "['allKeyed', 'allSettledKeyed'].map((k) => {
           const d = Object.getOwnPropertyDescriptor(Promise, k);
           return [d.writable, d.enumerable, d.configurable, Promise[k].length, Promise[k].name].join(',');
         }).join(' ')",
        "true,false,true,1,allKeyed true,false,true,1,allSettledKeyed",
    );
    assert_bool(
        "try { new Promise.allKeyed({}); false } catch (e) { e instanceof TypeError }",
        true,
    );
}

#[test]
fn all_keyed_over_many_keys_under_gc_stress() {
    assert_same_under_gc_stress(
        "const o = {};
         for (let i = 0; i < 300; i++) o['k' + i] = i % 3 ? Promise.resolve(i) : i;
         Promise.allKeyed(o).then((v) => {
           let sum = 0; for (const k of Object.keys(v)) sum += v[k];
           console.log(Object.keys(v).length + ' ' + sum + ' ' + Object.keys(v)[299]);
         });
         Promise.allSettledKeyed(o).then((v) => console.log(v.k7.status + ' ' + v.k7.value));",
        "300 44850 k299\nfulfilled 7\n",
    );
}

// --- accessor dispatch: with and without a user accessor ----------------------------

#[test]
fn new_promise_statics_without_any_user_accessor() {
    assert_output(
        "Promise.try((a) => a * 2, 21).then((v) => console.log(v));
         Promise.allKeyed({ a: 1, b: Promise.resolve(2) }).then((r) => console.log(r.a + r.b));
         Promise.allSettledKeyed({ a: Promise.reject('r') }).then((r) => console.log(r.a.reason));",
        "42\n3\nr\n",
    );
}

#[test]
fn new_promise_statics_with_a_user_getter() {
    assert_output(
        "const o = { get a() { return Promise.resolve('got'); }, b: 1 };
         Promise.allKeyed(o).then((r) => console.log(r.a + r.b));
         Promise.allSettledKeyed(o).then((r) => console.log(r.a.value));
         const cb = { get f() { return () => 'try'; } };
         Promise.try(cb.f).then((v) => console.log(v));",
        "try\ngot1\ngot\n",
    );
}
