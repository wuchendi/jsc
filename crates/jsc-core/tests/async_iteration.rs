//! Async iteration (DESIGN.md §7.8): `GetIterator(async)`,
//! the `%AsyncFromSyncIteratorPrototype%` wrapper over a sync iterator and
//! `AsyncIteratorClose`. The wrapper is only reachable through `for await`
//! (Y5-T2) and async `yield*` (Y5-T3), so these are written as such
//! programs.

mod common;

use common::{assert_output, assert_uncaught};

#[test]
fn async_from_sync_next_resolves_awaited_values() {
    assert_output(
        "async function main(){
           const out = [];
           for await (const x of [Promise.resolve(1), 2]) out.push(x);
           console.log(out.join(','));
         }
         main();",
        "1,2\n",
    );
}

#[test]
fn a_rejected_value_closes_the_sync_iterator() {
    assert_output(
        "let returns = 0;
         const it = { [Symbol.iterator]() {
           return {
             next() { return { value: Promise.reject('boom'), done: false }; },
             return() { returns++; return {}; },
           };
         } };
         async function main(){
           try { for await (const x of it) console.log('body', x); }
           catch (e) { console.log('caught', e, returns); }
         }
         main();",
        "caught boom 1\n",
    );
}

#[test]
fn a_sync_iterator_without_throw_is_closed_then_rejects() {
    assert_output(
        "let closed = 0;
         const sync = { [Symbol.iterator]() {
           return {
             next() { return { value: 1, done: false }; },
             return() { closed++; return {}; },
           };
         } };
         async function* g(){ yield* sync; }
         const it = g();
         it.next()
           .then(r => { console.log(r.value, r.done); return it.throw(new Error('x')); })
           .then(() => console.log('fulfilled'), e => console.log(e instanceof TypeError, closed));",
        "1 false\ntrue 1\n",
    );
}

#[test]
fn a_sync_iterator_without_return_completes_a_break() {
    assert_output(
        "const it = { [Symbol.iterator]() {
           let i = 0;
           return { next() { return { value: i++, done: false }; } };
         } };
         async function main(){
           for await (const x of it) { console.log(x); if (x === 1) break; }
           console.log('done');
         }
         main();",
        "0\n1\ndone\n",
    );
}

#[test]
fn symbol_async_iterator_is_preferred_over_symbol_iterator() {
    assert_output(
        "const both = {
           [Symbol.iterator]() { throw new Error('sync used'); },
           [Symbol.asyncIterator]() {
             let i = 0;
             return { next() { i++; return Promise.resolve({ value: i, done: i > 2 }); } };
           },
         };
         async function main(){
           const out = [];
           for await (const x of both) out.push(x);
           console.log(out.join(','));
         }
         main();",
        "1,2\n",
    );
}

#[test]
fn a_non_iterable_throws_a_type_error() {
    assert_output(
        "async function main(){
           for (const v of [5, {}]) {
             try { for await (const x of v) console.log(x); }
             catch (e) { console.log(e instanceof TypeError, e.message); }
           }
         }
         main();",
        "true 5 is not async iterable\ntrue object is not async iterable\n",
    );
}

// for await

#[test]
fn for_await_over_an_async_generator_yields_values_in_order() {
    assert_output(
        "async function* g(){ yield 1; yield Promise.resolve(2); yield 3; }
         async function main(){
           const out = [];
           for await (const x of g()) out.push(x);
           console.log(out.join(','));
         }
         main();",
        "1,2,3\n",
    );
}

#[test]
fn for_await_over_an_array_of_promises_awaits_each_value() {
    assert_output(
        "async function main(){
           for await (const x of [Promise.resolve('a'), 'b', new Promise(r => r('c'))]) console.log(x);
         }
         main();",
        "a\nb\nc\n",
    );
}

#[test]
fn for_await_over_a_user_async_iterator() {
    assert_output(
        "const src = { [Symbol.asyncIterator]() {
           let i = 0;
           return { next() { i++; return Promise.resolve({ value: i * 10, done: i > 3 }); } };
         } };
         async function main(){
           let sum = 0;
           for await (const x of src) sum += x;
           console.log(sum);
         }
         main();",
        "60\n",
    );
}

#[test]
fn break_awaits_return_before_the_code_after_the_loop() {
    assert_output(
        "const src = { [Symbol.asyncIterator]() {
           return {
             next() { return Promise.resolve({ value: 1, done: false }); },
             return() {
               return new Promise(r => r(1)).then(() => { console.log('return'); return {}; });
             },
           };
         } };
         async function main(){
           for await (const x of src) { console.log('body', x); break; }
           console.log('after');
         }
         main();",
        "body 1\nreturn\nafter\n",
    );
}

#[test]
fn break_rejects_when_return_yields_a_non_object() {
    assert_output(
        "const src = { [Symbol.asyncIterator]() {
           return {
             next() { return Promise.resolve({ value: 1, done: false }); },
             return() { return Promise.resolve(5); },
           };
         } };
         async function main(){
           for await (const x of src) break;
           console.log('unreachable');
         }
         main().catch(e => console.log(e instanceof TypeError));",
        "true\n",
    );
}

#[test]
fn a_body_throw_closes_and_propagates_the_original_error() {
    assert_output(
        "let returns = 0;
         const src = { [Symbol.asyncIterator]() {
           return {
             next() { return Promise.resolve({ value: 1, done: false }); },
             return() { returns++; throw new Error('from return'); },
           };
         } };
         async function main(){
           for await (const x of src) throw new Error('from body');
         }
         main().catch(e => console.log(e.message, returns));",
        "from body 1\n",
    );
}

#[test]
fn a_non_object_step_result_rejects_without_calling_return() {
    assert_output(
        "let returns = 0;
         const src = { [Symbol.asyncIterator]() {
           return {
             next() { return Promise.resolve(42); },
             return() { returns++; return {}; },
           };
         } };
         async function main(){
           for await (const x of src) console.log('body');
         }
         main().catch(e => console.log(e instanceof TypeError, returns));",
        "true 0\n",
    );
}

#[test]
fn for_await_at_the_top_level() {
    assert_output(
        "async function* g(){ yield 'x'; yield 'y'; }
         for await (const v of g()) console.log(v);
         console.log('end');",
        "x\ny\nend\n",
    );
}

#[test]
fn for_await_binds_destructuring_and_assignment_heads() {
    assert_output(
        "async function* g(){ yield [1, 2]; yield [3, 4]; }
         async function main(){
           for await (const [a, b] of g()) console.log(a + b);
           const o = {};
           let p, q;
           for await (o.x of ['m', 'n']) console.log(o.x);
           for await ([p, q] of g()) console.log(p * q);
         }
         main();",
        "3\n7\nm\nn\n2\n12\n",
    );
}

#[test]
fn continue_keeps_iterating() {
    assert_output(
        "async function main(){
           const out = [];
           for await (const x of [1, 2, 3, 4]) {
             if (x % 2) continue;
             out.push(x);
           }
           console.log(out.join(','));
         }
         main();",
        "2,4\n",
    );
}

#[test]
fn continue_outer_closes_the_inner_iterator() {
    assert_output(
        "function src(tag){ return { [Symbol.asyncIterator]() {
           let i = 0;
           return {
             next() { i++; return Promise.resolve({ value: i, done: i > 3 }); },
             return() { console.log('close', tag); return Promise.resolve({}); },
           };
         } }; }
         async function main(){
           outer: for (const k of ['a', 'b']) {
             for await (const x of src(k)) {
               console.log(k, x);
               continue outer;
             }
           }
           console.log('done');
         }
         main();",
        "a 1\nclose a\nb 1\nclose b\ndone\n",
    );
}

#[test]
fn for_await_inside_an_async_generator_that_yields() {
    assert_output(
        "async function* inner(){ yield 1; yield 2; }
         async function* outer(){
           for await (const x of inner()) yield x * 10;
           yield 'end';
         }
         async function main(){
           const out = [];
           for await (const v of outer()) out.push(v);
           console.log(out.join(','));
         }
         main();",
        "10,20,end\n",
    );
}

// Array.fromAsync

#[test]
fn from_async_over_an_async_generator() {
    assert_output(
        "async function* g(){ yield 1; yield 2; }
         Array.fromAsync(g()).then(a => console.log(Array.isArray(a), a.join(',')));",
        "true 1,2\n",
    );
}

#[test]
fn from_async_awaits_a_sync_iterable_of_promises() {
    assert_output(
        "Array.fromAsync([Promise.resolve(1), 2]).then(a => console.log(a.join(',')));",
        "1,2\n",
    );
}

/// `Array.fromAsync` reached by a computed key with no wider call (`K = 0`):
/// its reactions and the async-from-sync wrapper read the settled value
/// from the spread argument array, fulfilled and rejected alike.
#[test]
fn from_async_through_a_computed_key_without_argument_slots() {
    assert_uncaught(
        "const from = [].constructor['from' + 'Async'];
         const ok = (await from(...[[Promise.resolve(...['a']), 'b']])).join();
         let sync = 'none', like = 'none';
         try { await from(...[[Promise.reject(...['e1'])]]); } catch (e) { sync = e; }
         try { await from(...[{ length: 1, 0: Promise.reject(...['e2']) }]); } catch (e) { like = e; }
         throw ok + ' ' + sync + ' ' + like;",
        "a,b e1 e2",
    );
}

#[test]
fn from_async_awaits_array_like_elements() {
    assert_output(
        "Array.fromAsync({ length: 2, 0: Promise.resolve('a'), 1: 'b' })
           .then(a => console.log(a.join(','), a.length));",
        "a,b 2\n",
    );
}

#[test]
fn from_async_awaits_mapped_values_with_the_index() {
    assert_output(
        "Array.fromAsync([1, 2, 3], async (x, k) => x * 10 + k)
           .then(a => console.log(a.join(',')));",
        "10,21,32\n",
    );
}

#[test]
fn from_async_passes_this_arg_to_map_fn() {
    assert_output(
        "Array.fromAsync([2], function (x) { return this.m * x; }, { m: 5 })
           .then(a => console.log(a[0]));",
        "10\n",
    );
}

#[test]
fn from_async_rejects_a_non_callable_map_fn_before_reading_items() {
    assert_output(
        "let reads = 0;
         const items = { get [Symbol.iterator]() { reads++; return [][Symbol.iterator]; } };
         Array.fromAsync(items, 5)
           .then(() => console.log('fulfilled'), e => console.log(e instanceof TypeError, reads));",
        "true 0\n",
    );
}

#[test]
fn from_async_returns_a_promise_when_items_throw() {
    assert_output(
        "const items = { get [Symbol.asyncIterator]() { throw new Error('boom'); } };
         const p = Array.fromAsync(items);
         console.log(p instanceof Promise);
         p.catch(e => console.log('rejected', e.message));
         Array.fromAsync(null).catch(e => console.log(e instanceof TypeError));",
        "true\nrejected boom\ntrue\n",
    );
}

#[test]
fn from_async_closes_the_iterator_when_map_fn_throws() {
    assert_output(
        "let returns = 0;
         const items = { [Symbol.asyncIterator]() {
           return {
             next() { return Promise.resolve({ value: 1, done: false }); },
             return() { returns++; return Promise.resolve({}); },
           };
         } };
         Array.fromAsync(items, () => { throw new Error('map'); })
           .catch(e => console.log(e.message, returns));",
        "map 1\n",
    );
}

#[test]
fn from_async_length_and_name() {
    assert_output(
        "console.log(Array.fromAsync.length, Array.fromAsync.name);",
        "1 fromAsync\n",
    );
}

#[test]
fn from_async_constructs_a_subclass() {
    assert_output(
        "class A extends Array {}
         A.fromAsync([1]).then(a => console.log(a instanceof A, a[0], a.length));",
        "true 1 1\n",
    );
}

// --- %AsyncIteratorPrototype%[@@asyncDispose] (DESIGN.md §7.10.4) ---------------

#[test]
fn async_iterator_prototype_async_dispose() {
    assert_output(
        "async function* ag() {}
         const AIP = Object.getPrototypeOf(Object.getPrototypeOf(ag.prototype));
         const f = AIP[Symbol.asyncDispose];
         console.log(typeof f, f.length, f.name);
         const it = Object.create(AIP);
         let args = -1;
         it.return = async function () { args = arguments.length; return 'x'; };
         const p = it[Symbol.asyncDispose]();
         console.log(p instanceof Promise);
         p.then(v => console.log('fulfilled', v, args));",
        "function 0 [Symbol.asyncDispose]\ntrue\nfulfilled undefined 0\n",
    );
    assert_output(
        "async function* ag() {}
         const AIP = Object.getPrototypeOf(Object.getPrototypeOf(ag.prototype));
         const f = AIP[Symbol.asyncDispose];
         f.call({}).then(v => console.log('none', v));
         f.call({ return() { throw new Error('sync'); } }).catch(e => console.log('threw', e.message));
         f.call({ return() { return Promise.reject(new Error('rej')); } }).catch(e => console.log('rejected', e.message));
         f.call({ get return() { throw new Error('getter'); } }).catch(e => console.log('getter', e.message));
         f.call({ return: 1 }).catch(e => console.log(e instanceof TypeError));",
        "none undefined\nthrew sync\ngetter getter\ntrue\nrejected rej\n",
    );
}

#[test]
fn await_using_an_async_generator_returns_it() {
    assert_output(
        "const log = [];
         async function* ag() { try { yield 1; yield 2; } finally { log.push('fin'); } }
         async function main() { { await using it = ag(); log.push((await it.next()).value); } log.push('after'); }
         main().then(() => console.log(log.join()));",
        "1,fin,after\n",
    );
}
