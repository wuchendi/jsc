//! Integration tests: `using` / `await using` declarations (DESIGN.md
//! §7.10): reverse-order disposal, nullish resources, the `TypeError`s of
//! `GetDisposeMethod`, the dispose method read once and called with the
//! resource as `this`, every abrupt exit, `SuppressedError` aggregation,
//! `for (using ..)` iterations, class static blocks, generators, and the
//! `await` ticks of async scopes. Expected texts are Node's output, but for
//! the `GetDisposeMethod` messages and the message-less `SuppressedError`
//! of a disposal, which DESIGN.md §7.10 pins.

mod common;
use common::{assert_output, assert_same_under_gc_stress, assert_uncaught};

/// `r(n)`: a resource logging `n` into `log` when disposed.
const R: &str = "const log = []; \
    function r(n) { return { [Symbol.dispose]() { log.push(n); } }; }";

#[test]
fn disposes_in_reverse_order() {
    assert_output(
        &format!(
            "{R} {{ using a = r('a'), b = r('b'); using c = r('c'); log.push('body'); }} \
             console.log(log.join())"
        ),
        "body,c,b,a\n",
    );
    // A function body is a scope; disposal runs after the `return` value.
    assert_output(
        &format!(
            "{R} function f() {{ using x = r('x'); return log.push('ret'); }} \
             console.log(f(), log.join())"
        ),
        "1 ret,x\n",
    );
}

#[test]
fn nullish_resources_add_nothing() {
    assert_output(
        &format!(
            "{R} {{ using a = null, b = undefined, c = r('c'); log.push('body'); }} \
             console.log(log.join())"
        ),
        "body,c\n",
    );
}

#[test]
fn get_dispose_method_type_errors() {
    assert_output(
        "function t(f) { try { f(); } catch (e) { console.log(e instanceof TypeError, e.message); } }
         t(() => { using x = 1; });
         t(() => { using x = {}; });
         t(() => { using x = { [Symbol.dispose]: 1 }; });
         t(() => { using x = 'str'; });",
        "true Disposable resource 1 is not an object\n\
         true Object does not have a Symbol.dispose method\n\
         true Symbol.dispose is not a function\n\
         true Disposable resource str is not an object\n",
    );
}

#[test]
fn the_method_is_read_once_and_called_on_the_resource() {
    assert_output(
        "let reads = 0, calls = [];
         const o = { get [Symbol.dispose]() { reads++;
           return function () { calls.push(this === o, arguments.length); }; } };
         { using x = o; reads += 10; }
         console.log(reads, calls.join())",
        "11 true,0\n",
    );
    // The result is ignored.
    assert_output(
        "const o = { [Symbol.dispose]() { return 'ignored'; } };
         function f() { using x = o; return 1; }
         console.log(f())",
        "1\n",
    );
}

#[test]
fn every_exit_disposes() {
    assert_output(
        &format!(
            "{R}
             for (let i = 0; i < 3; i++) {{ using y = r('i' + i); if (i === 0) continue; if (i === 1) break; }}
             outer: {{ using z = r('z'); break outer; }}
             l1: for (const k of [1, 2]) {{ for (const j of [1]) {{ using w = r('w' + k); continue l1; }} }}
             function g() {{ using v = r('v'); throw new Error('boom'); }}
             try {{ g(); }} catch (e) {{ log.push(e.message); }}
             console.log(log.join())"
        ),
        "i0,i1,z,w1,w2,v,boom\n",
    );
}

#[test]
fn suppressed_error_nesting() {
    let thrower = "function t(m) { return { [Symbol.dispose]() { throw new Error(m); } }; }";
    // Body throws, two disposers throw: the later-disposed wraps the earlier.
    assert_output(
        &format!(
            "{thrower}
             try {{ using a = t('A'), b = t('B'); throw new Error('body'); }}
             catch (e) {{
               console.log(e.name, e instanceof SuppressedError, e instanceof Error);
               console.log(e.error.message, e.suppressed.name);
               console.log(e.suppressed.error.message, e.suppressed.suppressed.message);
               console.log(Object.getOwnPropertyNames(e).join(), 'message' in e, e.message === '');
             }}"
        ),
        "SuppressedError true true\nA SuppressedError\nB body\nerror,suppressed,stack true true\n",
    );
    // One throwing disposer without a body throw: its error as is.
    assert_output(
        &format!(
            "{thrower} try {{ using a = t('only'); }} catch (e) {{ console.log(e.name, e.message); }}"
        ),
        "Error only\n",
    );
    // A body throw and one throwing disposer.
    assert_output(
        &format!(
            "{thrower} try {{ using a = t('D'); throw 1; }} \
             catch (e) {{ console.log(e.error.message, e.suppressed); }}"
        ),
        "D 1\n",
    );
    // An uncaught `SuppressedError` renders as `Name: message`-less error.
    assert_uncaught(
        &format!("{thrower} {{ using a = t('X'); throw new Error('Y'); }}"),
        "SuppressedError",
    );
}

#[test]
fn a_throwing_initializer_disposes_the_earlier_resources() {
    assert_output(
        &format!(
            "{R} try {{ using a = r('a'); using b = (() => {{ throw new Error('init'); }})(); \
             log.push('unreached'); }} catch (e) {{ log.push(e.message); }} \
             try {{ using c = r('c'); using d = {{}}; }} catch (e) {{ log.push(e.constructor.name); }} \
             console.log(log.join())"
        ),
        "a,init,c,TypeError\n",
    );
}

#[test]
fn for_of_disposes_each_iteration_before_the_close() {
    assert_output(
        &format!(
            "{R}
             const it = {{ [Symbol.iterator]() {{ let i = 0; return {{
               next() {{ return {{ value: r('v' + i++), done: i > 3 }}; }},
               return() {{ log.push('close'); return {{}}; }} }}; }} }};
             for (using x of it) {{ log.push('body'); if (log.length > 4) break; }}
             console.log(log.join())"
        ),
        "body,v0,body,v1,body,v2,close\n",
    );
    // A non-disposable value throws inside the iteration: the loop closes
    // the iterator.
    assert_output(
        "let closed = false;
         const it = { [Symbol.iterator]() { return {
           next() { return { value: 1, done: false }; },
           return() { closed = true; return {}; } }; } };
         try { for (using x of it) {} } catch (e) { console.log(e.message, closed); }",
        "Disposable resource 1 is not an object true\n",
    );
    // `for (await using of of xs)` declares `of`.
    assert_output(
        &format!(
            "{R} async function f() {{ for (await using of of [r(1), r(2)]) log.push('b'); }} \
             f().then(() => console.log(log.join()))"
        ),
        "b,1,b,2\n",
    );
    // `for (using of xs)` iterates into the identifier `using`.
    assert_output("let using; for (using of [7]) ; console.log(using)", "7\n");
}

#[test]
fn the_for_statement_head_is_not_supported_yet() {
    // swc 46 has no `using` in a `for (;;)` head (DESIGN.md §13).
    assert!(common::fails("for (using x = null;;) break;"));
}

#[test]
fn static_blocks_and_switch_clauses() {
    assert_output(
        &format!(
            "{R} class C {{ static {{ using x = r('s'); log.push('in'); }} }} \
             switch (1) {{ case 1: {{ using y = r('case'); log.push('c'); }} }} \
             console.log(log.join())"
        ),
        "in,s,c,case\n",
    );
}

#[test]
fn a_using_binding_is_immutable_and_named() {
    assert_output(
        "{ using f = class { static [Symbol.dispose]() {} }; console.log(f.name); }
         { using g = null; console.log(g); }",
        "f\nnull\n",
    );
    assert!(common::fails("{ using x = null; x = 1; }"));
}

#[test]
fn generators() {
    assert_output(
        &format!(
            "{R}
             function* g(n) {{ using x = r(n); yield 1; yield 2; }}
             const a = g('ret'); a.next(); console.log(JSON.stringify(a.return(5)), log.join());
             const b = g('throw'); b.next();
             try {{ b.throw(new Error('t')); }} catch (e) {{ log.push(e.message); }}
             console.log([...g('all')].join(), log.join());
             g('never').return(); console.log(log.join())"
        ),
        "{\"value\":5,\"done\":true} ret\n1,2 ret,throw,t,all\nret,throw,t,all\n",
    );
}

#[test]
fn await_using_type_errors() {
    assert_output(
        "async function t(f) { try { await f(); } catch (e) { console.log(e instanceof TypeError, e.message); } }
         (async () => {
           await t(async () => { await using x = 1; });
           await t(async () => { await using x = {}; });
           await t(async () => { await using x = { [Symbol.asyncDispose]: 1 }; });
           await t(async () => { await using x = { [Symbol.asyncDispose]: null, [Symbol.dispose]: 2 }; });
         })();",
        "true Disposable resource 1 is not an object\n\
         true Object does not have a Symbol.asyncDispose or Symbol.dispose method\n\
         true Symbol.asyncDispose is not a function\n\
         true Symbol.dispose is not a function\n",
    );
}

#[test]
fn await_using_ticks() {
    // No `await using` evaluated: no await at all.
    assert_output(
        "const log = [];
         async function f() { log.push('f'); { if (log) { log.push('early'); return; } await using x = null; } }
         f().then(() => log.push('resolved'));
         Promise.resolve().then(() => log.push('t1'));
         Promise.resolve().then(() => {}).then(() => {}).then(() => console.log(log.join()));",
        "f,early,resolved,t1\n",
    );
    // A `null` resource: one `await undefined`.
    assert_output(
        "const log = [];
         async function g() { { await using x = null; log.push('g'); } }
         g().then(() => log.push('g resolved'));
         Promise.resolve().then(() => log.push('t1'));
         Promise.resolve().then(() => {}).then(() => {}).then(() => console.log(log.join()));",
        "g,t1,g resolved\n",
    );
    // The `@@dispose` fallback: called synchronously, then one await.
    assert_output(
        "const log = [];
         async function g() { await using x = { [Symbol.dispose]() { log.push('d'); } }; log.push('g'); }
         g().then(() => log.push('g resolved'));
         Promise.resolve().then(() => log.push('t1'));
         Promise.resolve().then(() => {}).then(() => {}).then(() => console.log(log.join()));",
        "g,d,t1,g resolved\n",
    );
    // A sync `using` disposed after a pending `needs`: the await comes first.
    assert_output(
        "const log = [];
         async function h() { using s = { [Symbol.dispose]() { log.push('s'); } }; await using a = null; }
         h(); log.push('sync');
         Promise.resolve().then(() => log.push('t1'));
         Promise.resolve().then(() => {}).then(() => {}).then(() => console.log(log.join()));",
        "sync,s,t1\n",
    );
    // `needs` with `awaited`: no extra await after an awaited disposal.
    assert_output(
        "const log = [];
         async function m() { await using a = null, b = { [Symbol.asyncDispose]() { log.push('b'); } }; }
         m().then(() => log.push('m resolved'));
         Promise.resolve().then(() => log.push('t1')).then(() => log.push('t2'));
         Promise.resolve().then(() => {}).then(() => {}).then(() => {}).then(() => console.log(log.join()));",
        "b,t1,m resolved,t2\n",
    );
}

#[test]
fn await_using_rejections_and_async_generators() {
    assert_output(
        "async function main() {
           try { await using x = { [Symbol.asyncDispose]() { return Promise.reject(new Error('rej')); } }; }
           catch (e) { console.log('caught', e.message); }
           try {
             await using a = { async [Symbol.asyncDispose]() { throw new Error('A'); } };
             await using b = { [Symbol.dispose]() { throw new Error('B'); } };
           } catch (e) { console.log(e.name, e.error.message, e.suppressed.message); }
           const log = [];
           async function* ag() {
             await using x = { async [Symbol.asyncDispose]() { log.push('ad'); } };
             yield 1; yield 2;
           }
           const it = ag(); await it.next();
           const done = await it.return(9);
           console.log(log.join(), done.value, done.done);
         }
         main();",
        "caught rej\nSuppressedError A B\nad 9 true\n",
    );
}

/// The scope's completion survives the disposal `finally`: returns, loop
/// jumps and throws, also when the disposer returns a value.
#[test]
fn the_completion_survives_the_disposal() {
    assert_output(
        &format!(
            "{R}
             const v = {{ [Symbol.dispose]() {{ log.push('v'); return 'disposer'; }} }};
             function lit() {{ using x = v; return 1; }}
             function comp(n) {{ using x = v; return n * 2 + [1, 2].length; }}
             function obj() {{ using x = v; return {{ k: 'o' }}; }}
             function nested() {{ using a = r('a'); {{ using b = r('b'); return 'inner'; }} }}
             function outer() {{ using a = r('oa'); {{ using b = r('ob'); }} return 'outer'; }}
             const arrow = () => {{ using x = v; return 'arrow'; }};
             function forOf() {{ for (const i of [1, 2, 3]) {{ using x = r('f' + i); if (i === 2) return i; }} }}
             console.log(lit(), comp(3), obj().k, nested(), outer(), arrow(), forOf());
             console.log(log.join())"
        ),
        "1 8 o inner outer arrow 2\nv,v,v,b,a,ob,oa,v,f1,f2\n",
    );
    assert_output(
        &format!(
            "{R}
             const out = [];
             for (let i = 0; i < 4; i++) {{
               using x = r('i' + i);
               if (i === 1) continue;
               if (i === 3) break;
               out.push(i);
             }}
             l1: for (const k of [1, 2]) {{ for (const j of [1, 2]) {{ using w = r('w' + k + j); continue l1; }} out.push('never'); }}
             lab: {{ using z = r('z'); break lab; }}
             out.push('after');
             const err = new Error('boom');
             function t() {{ using x = r('t'); throw err; }}
             try {{ t(); }} catch (e) {{ out.push(e === err); }}
             console.log(out.join(), log.join())"
        ),
        "0,2,after,true i0,i1,i2,i3,w11,w21,z,t\n",
    );
}

/// The same in async functions (`using` and `await using`) and generators.
#[test]
fn the_completion_survives_async_and_generator_disposal() {
    assert_output(
        "const log = [];
         const s = { [Symbol.dispose]() { log.push('s'); return 'ignored'; } };
         const a = { [Symbol.asyncDispose]() { log.push('a'); return Promise.resolve('ignored'); } };
         async function f1() { using x = s; return 1; }
         async function f2() { await using x = a; return { k: 2 }; }
         async function f3() { await using x = s; using y = s; await null; return 'three'; }
         async function f4() { await using x = a; throw new Error('e4'); }
         function* g() { using x = s; yield 'y'; return 'done'; }
         async function main() {
           console.log(await f1(), (await f2()).k, await f3());
           try { await f4(); } catch (e) { console.log(e.message); }
           const it = g();
           console.log(JSON.stringify(it.next()), JSON.stringify(it.next()), log.join());
         }
         main();",
        "1 2 three\ne4\n{\"value\":\"y\",\"done\":false} {\"value\":\"done\",\"done\":true} s,a,s,s,a,s\n",
    );
}

// --- gc_stress (DESIGN.md §7.10.6) ----------------------------------------------

#[test]
fn many_resources_and_a_deep_chain_gc_stress() {
    assert_same_under_gc_stress(
        "function t(m) { return { tag: [m, m + m], [Symbol.dispose]() { throw new Error(m.repeat(3)); } }; }
         try {
           using a = t('a'), b = t('b'), c = t('c');
           using d = { [Symbol.dispose]() { const junk = []; for (let i = 0; i < 50; i++) junk.push({ i }); } };
           throw new Error('body');
         } catch (e) {
           console.log(e.error.message, e.suppressed.error.message, e.suppressed.suppressed.error.message,
             e.suppressed.suppressed.suppressed.message);
         }",
        "aaa bbb ccc body\n",
    );
}

#[test]
fn for_of_allocating_per_iteration_gc_stress() {
    assert_same_under_gc_stress(
        "let n = 0;
         function* src() { for (let i = 0; i < 20; i++) yield { s: 'x' + i, [Symbol.dispose]() { n += this.s.length; } }; }
         for (using x of src()) { const tmp = [x.s, { k: x.s }]; }
         console.log(n)",
        "50\n",
    );
}

#[test]
fn returned_object_survives_an_allocating_disposer_gc_stress() {
    assert_same_under_gc_stress(
        "const d = { [Symbol.dispose]() { const junk = []; for (let i = 0; i < 50; i++) junk.push({ i, s: 'x' + i }); return junk; } };
         function f(n) { using x = d; return { n, tag: 'r' + n }; }
         let out = '';
         for (let i = 0; i < 5; i++) { const o = f(i); out += o.tag; }
         console.log(out)",
        "r0r1r2r3r4\n",
    );
}

#[test]
fn suspended_generator_return_gc_stress() {
    assert_same_under_gc_stress(
        "const log = [];
         function* g() {
           using a = { [Symbol.dispose]() { log.push(['a', { deep: [1, 2, 3] }]); } };
           using b = { [Symbol.dispose]() { log.push(['b', 'b'.repeat(10)]); } };
           yield 1;
         }
         const it = g(); it.next(); it.return();
         console.log(log.map(e => e[0]).join(), log.length)",
        "b,a 2\n",
    );
}

#[test]
fn await_using_allocating_between_awaits_gc_stress() {
    assert_same_under_gc_stress(
        "async function main() {
           const out = [];
           {
             await using a = { async [Symbol.asyncDispose]() { out.push({ v: 'a'.repeat(5) }); } };
             await using b = { [Symbol.dispose]() { out.push({ v: 'b'.repeat(5) }); } };
             await null;
             const junk = [];
             for (let i = 0; i < 30; i++) junk.push({ i, s: String(i) });
           }
           console.log(out.map(o => o.v).join());
         }
         main();",
        "bbbbb,aaaaa\n",
    );
}

/// `__prop_throw`'s `select` chain with the disposal arms present: a
/// disposal mode picks its own fragments, and a non-disposal keyed mode in
/// the same program still picks its own (both arms of each `select`).
#[test]
fn keyed_throw_chain_picks_both_arms_with_the_gate_open() {
    assert_output(
        "function t(f) { try { f(); } catch (e) { console.log(e.message); } }
         t(() => { using x = 1; });
         t(() => { using x = {}; });
         t(() => { using x = { [Symbol.dispose]: 0 }; });
         t(() => { const o = Object.freeze({ p: 1 }); o.p = 2; });
         t(() => { delete Object.freeze({ q: 1 }).q; });",
        "Disposable resource 1 is not an object\n\
         Object does not have a Symbol.dispose method\n\
         Symbol.dispose is not a function\n\
         Cannot assign to read only property 'p' of object\n\
         Cannot delete property 'q' of object\n",
    );
}
