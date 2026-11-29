//! Integration tests: `DisposableStack` and `AsyncDisposableStack`
//! (DESIGN.md §7.10.4): the constructors and prototypes, each member's
//! checks in spec order, the `ReferenceError` of a disposed stack, the
//! receiver `TypeError`s (a proxy and the other family included), `move`,
//! reverse-order disposal and `SuppressedError` aggregation, the
//! `disposeAsync()` state machine (its ticks and rejections), and the
//! collector over large stacks. Expected texts are Node's output, but for
//! the receiver and `GetDisposeMethod` messages, which DESIGN.md §7.10.5
//! pins.

mod common;
use common::{assert_output, assert_same_under_gc_stress, assert_uncaught};

/// `t(f)`: log the name and message of what `f` throws, or `no throw`.
const T: &str = "function t(f) { try { f(); console.log('no throw'); } \
    catch (e) { console.log(e.name, e.message); } }";

#[test]
fn constructors_and_prototypes() {
    assert_output(
        "const S = DisposableStack, A = AsyncDisposableStack;
         console.log(typeof S, S.length, S.name, A.length, A.name);
         try { S(); } catch (e) { console.log(e instanceof TypeError, e.message); }
         try { A(); } catch (e) { console.log(e instanceof TypeError, e.message); }
         const s = new S();
         console.log(Object.getPrototypeOf(s) === S.prototype, s.disposed,
           Object.prototype.toString.call(s), Object.isExtensible(s));
         console.log(S.prototype[Symbol.dispose] === S.prototype.dispose,
           A.prototype[Symbol.asyncDispose] === A.prototype.disposeAsync);
         console.log(S.prototype.dispose.name, A.prototype.disposeAsync.name,
           S.prototype.adopt.length, S.prototype.use.length, A.prototype.defer.length);
         console.log(Object.getOwnPropertyDescriptor(S.prototype, 'disposed').get.name);
         console.log(String(new A()), S.prototype.constructor === S);
         console.log(new S());",
        "function 0 DisposableStack 0 AsyncDisposableStack\n\
         true Constructor DisposableStack requires 'new'\n\
         true Constructor AsyncDisposableStack requires 'new'\n\
         true false [object DisposableStack] true\n\
         true true\n\
         dispose disposeAsync 2 1 1\n\
         get disposed\n\
         [object AsyncDisposableStack] true\n\
         DisposableStack {}\n",
    );
}

#[test]
fn use_adopt_defer_dispose_in_reverse_order() {
    assert_output(
        "const log = [];
         const s = new DisposableStack();
         const r = { [Symbol.dispose]() { log.push('use:' + (this === r) + ':' + arguments.length); } };
         console.log(s.use(r) === r, s.use(null), s.use(undefined));
         console.log(s.adopt(7, function (v) { log.push('adopt:' + v + ':' + (this === undefined)); }));
         console.log(s.defer(function (...a) { log.push('defer:' + (this === undefined) + ':' + a.length); }));
         console.log(s.disposed, s.dispose(), s.disposed, s.dispose());
         console.log(log.join());",
        "true null undefined\n\
         7\n\
         undefined\n\
         false undefined true undefined\n\
         defer:true:0,adopt:7:true,use:true:0\n",
    );
}

#[test]
fn checks_in_spec_order() {
    assert_output(
        &format!(
            "{T}
             const s = new DisposableStack();
             t(() => s.use(1));
             t(() => s.use({{}}));
             t(() => s.use({{ [Symbol.dispose]: 1 }}));
             t(() => s.adopt(1, 2));
             t(() => s.defer({{}}));
             s.dispose();
             t(() => s.use(null));
             t(() => s.adopt(1, 2));
             t(() => s.defer());
             t(() => s.move());
             t(() => s.dispose());
             const a = new AsyncDisposableStack();
             t(() => a.adopt(1, 2));
             t(() => a.use(1));
             a.disposeAsync();
             t(() => a.use(null));"
        ),
        "TypeError Disposable resource 1 is not an object\n\
         TypeError Object does not have a Symbol.dispose method\n\
         TypeError Symbol.dispose is not a function\n\
         TypeError onDispose is not a function\n\
         TypeError onDispose is not a function\n\
         ReferenceError DisposableStack already disposed\n\
         ReferenceError DisposableStack already disposed\n\
         ReferenceError DisposableStack already disposed\n\
         ReferenceError DisposableStack already disposed\n\
         no throw\n\
         TypeError onDisposeAsync is not a function\n\
         TypeError Disposable resource 1 is not an object\n\
         ReferenceError AsyncDisposableStack already disposed\n",
    );
}

#[test]
fn receiver_type_errors() {
    assert_output(
        &format!(
            "{T}
             const P = DisposableStack.prototype, Q = AsyncDisposableStack.prototype;
             t(() => P.use.call({{}}, null));
             t(() => P.dispose.call(new AsyncDisposableStack()));
             t(() => Object.getOwnPropertyDescriptor(P, 'disposed').get.call(1));
             t(() => P.move.call(new Proxy(new DisposableStack(), {{}})));
             t(() => P.defer.call(P, () => {{}}));
             t(() => Q.use.call(new DisposableStack(), null));
             t(() => Object.getOwnPropertyDescriptor(Q, 'disposed').get.call(new DisposableStack()));
             const p = Q.disposeAsync.call({{}});
             console.log(p instanceof Promise);
             p.catch(e => console.log(e.name, e.message));"
        ),
        "TypeError Method DisposableStack.prototype.use called on incompatible receiver\n\
         TypeError Method DisposableStack.prototype.dispose called on incompatible receiver\n\
         TypeError Method DisposableStack.prototype.disposed called on incompatible receiver\n\
         TypeError Method DisposableStack.prototype.move called on incompatible receiver\n\
         TypeError Method DisposableStack.prototype.defer called on incompatible receiver\n\
         TypeError Method AsyncDisposableStack.prototype.use called on incompatible receiver\n\
         TypeError Method AsyncDisposableStack.prototype.disposed called on incompatible receiver\n\
         true\n\
         TypeError Method AsyncDisposableStack.prototype.disposeAsync called on incompatible receiver\n",
    );
}

#[test]
fn move_takes_the_resources_into_a_plain_stack() {
    assert_output(
        "const log = [];
         class Sub extends DisposableStack {}
         const a = new Sub();
         console.log(a instanceof Sub, a instanceof DisposableStack);
         a.defer(() => log.push('x'));
         const b = a.move();
         console.log(a.disposed, b.disposed, b instanceof Sub,
           Object.getPrototypeOf(b) === DisposableStack.prototype);
         a.dispose(); console.log(log.length);
         b.dispose(); console.log(log.join());
         const c = new AsyncDisposableStack().move();
         console.log(Object.getPrototypeOf(c) === AsyncDisposableStack.prototype, c.disposed);",
        "true true\n\
         true false false true\n\
         0\n\
         x\n\
         true false\n",
    );
}

#[test]
fn dispose_aggregates_errors() {
    assert_output(
        "const s = new DisposableStack();
         const log = [];
         s.defer(() => { log.push(1); throw new Error('first'); });
         s.defer(() => { log.push(2); throw new Error('second'); });
         s.defer(() => { log.push(3); throw new Error('third'); });
         try { s.dispose(); } catch (e) {
           console.log(e instanceof SuppressedError, e.name, e.error.message,
             e.suppressed.name, e.suppressed.error.message, e.suppressed.suppressed.message,
             Object.hasOwn(e, 'message'));
         }
         console.log(log.join());
         const only = new Error('only');
         const t = new DisposableStack();
         t.defer(() => { throw only; });
         try { t.dispose(); } catch (e) { console.log(e === only); }",
        "true SuppressedError first SuppressedError second third false\n\
         3,2,1\n\
         true\n",
    );
}

#[test]
fn a_frozen_stack_still_works() {
    assert_output(
        "const s = Object.freeze(new DisposableStack());
         let n = 0;
         s.defer(() => n++);
         s.dispose();
         console.log(Object.isFrozen(s), n, s.disposed);",
        "true 1 true\n",
    );
}

#[test]
fn a_dynamically_reached_stack_works() {
    assert_output(
        "const S = globalThis['Disposable' + 'Stack'];
         const s = new S();
         let n = 0;
         s.defer(() => n++);
         s['dis' + 'pose']();
         console.log(n);",
        "1\n",
    );
}

#[test]
fn stacks_under_using() {
    assert_output(
        "async function main() {
           const log = [];
           { await using s = new AsyncDisposableStack(); s.defer(() => log.push('d')); log.push('body'); }
           console.log(log.join());
           { using s = new DisposableStack(); s.defer(() => log.push('e')); }
           console.log(log.join());
         }
         main();",
        "body,d\nbody,d,e\n",
    );
}

#[test]
fn dispose_async_runs_every_mode() {
    assert_output(
        "const log = [];
         const s = new AsyncDisposableStack();
         s.use({ async [Symbol.asyncDispose]() { log.push('async'); } });
         s.use({ [Symbol.dispose]() { log.push('sync'); } });
         s.adopt('v', async (v) => { log.push('adopt:' + v); });
         s.defer(() => { log.push('defer'); });
         const p = s.disposeAsync();
         log.push('after call');
         console.log(p instanceof Promise, s.disposed);
         p.then(v => { log.push('done:' + v); console.log(log.join()); });",
        "true true\ndefer,after call,adopt:v,sync,async,done:undefined\n",
    );
}

#[test]
fn dispose_async_ticks() {
    // An empty (or disposed) stack: fulfilled without an await.
    assert_output(
        "const log = [];
         new AsyncDisposableStack().disposeAsync().then(() => log.push('empty'));
         Promise.resolve().then(() => log.push('t1'));
         Promise.resolve().then(() => {}).then(() => {}).then(() => console.log(log.join()));",
        "empty,t1\n",
    );
    // `use(null)`: one `await undefined`.
    assert_output(
        "const log = [];
         const s = new AsyncDisposableStack();
         s.use(null);
         s.disposeAsync().then(() => log.push('null'));
         Promise.resolve().then(() => log.push('t1'));
         Promise.resolve().then(() => {}).then(() => {}).then(() => console.log(log.join()));",
        "t1,null\n",
    );
    // `needs` after an awaited disposal: no extra await.
    assert_output(
        "const log = [];
         const s = new AsyncDisposableStack();
         s.use(null);
         s.defer(() => { log.push('d'); });
         s.disposeAsync().then(() => log.push('done'));
         Promise.resolve().then(() => log.push('t1')).then(() => log.push('t2'));
         Promise.resolve().then(() => {}).then(() => {}).then(() => {}).then(() => console.log(log.join()));",
        "d,t1,done,t2\n",
    );
}

#[test]
fn dispose_async_rejections() {
    assert_output(
        "async function main() {
           const s = new AsyncDisposableStack();
           s.defer(() => Promise.reject(new Error('A')));
           s.defer(() => { throw new Error('B'); });
           try { await s.disposeAsync(); } catch (e) {
             console.log(e.name, e.error.message, e.suppressed.message);
           }
           const f = new AsyncDisposableStack();
           f.use({ [Symbol.dispose]() { throw new Error('F'); } });
           try { await f.disposeAsync(); } catch (e) { console.log('fallback', e.message); }
           const one = new AsyncDisposableStack();
           one.use({ [Symbol.asyncDispose]() { return Promise.reject('R'); } });
           try { await one.disposeAsync(); } catch (e) { console.log('rejected', e); }
           console.log(await one.disposeAsync());
         }
         main();",
        "SuppressedError A B\nfallback F\nrejected R\nundefined\n",
    );
}

/// The `disposed` getter lives on the stack prototypes, so naming a stack
/// constructor opens the accessor gate (DESIGN.md §6.4) even in a program
/// with no accessor, computed key or other left-whole condition.
#[test]
fn disposed_getter_without_user_accessors() {
    assert_output(
        "let s=new DisposableStack(); s.defer(()=>console.log(\"x\")); let t=s.move(); console.log(s.disposed); t.dispose()",
        "true\nx\n",
    );
    assert_output(
        "let a=new AsyncDisposableStack(); a.defer(async()=>console.log(\"ad\")); a.disposeAsync().then(()=>console.log(\"done\", a.disposed))",
        "ad\ndone true\n",
    );
}

/// `disposeAsync` reached only through computed keys (no literal
/// `AsyncDisposableStack` / `disposeAsync` anywhere): a disposer's rejected
/// promise rejects the result, with argument slots and, through spread calls
/// only, with none (`K = 0`, the reason read from the spread argument array).
#[test]
fn dispose_async_rejection_through_computed_keys() {
    assert_output(
        "const C = globalThis['AsyncDisposable' + 'Stack'], s = new C();
         s['de' + 'fer'](() => Promise.reject(new Error('boom')));
         s['dispose' + 'Async']().then(() => console.log('fulfilled'),
           (e) => console.log('rejected', e.message));",
        "rejected boom\n",
    );
    assert_uncaught(
        "const C = globalThis['AsyncDisposable' + 'Stack'], s = new C();
         s['de' + 'fer'](...[() => Promise.reject(...['boom'])]);
         let r = 'none';
         try { await s['dispose' + 'Async'](); } catch (e) { r = 'rejected ' + e; }
         throw r;",
        "rejected boom",
    );
}

// --- gc_stress (DESIGN.md §7.10.6) ----------------------------------------------

#[test]
fn a_thousand_entries_moved_then_disposed_gc_stress() {
    assert_same_under_gc_stress(
        "const s = new DisposableStack();
         let sum = 0;
         for (let i = 0; i < 1000; i++) {
           if (i % 3 === 0) s.use({ v: [i], [Symbol.dispose]() { sum += this.v[0]; } });
           else if (i % 3 === 1) s.defer(() => { sum += 1; });
           else s.adopt({ k: 'x' + i }, (o) => { sum += o.k.length; });
         }
         const m = s.move();
         m.dispose();
         console.log(sum, s.disposed, m.disposed);",
        "168462 true true\n",
    );
}

/// `disposeAsync()` over allocating async disposers and a throwing one:
/// every await and reaction boundary of the state machine allocates. The
/// disposers are created by a plain function, so each closes over its own
/// `i` (a generator or async body's loop does not copy a captured `let` per
/// iteration yet).
#[test]
fn dispose_async_allocating_disposers_gc_stress() {
    assert_same_under_gc_stress(
        "function add(s, out, i) {
           s.defer(async () => {
             const junk = [];
             for (let j = 0; j < 10; j++) junk.push({ j, s: String(j) });
             out.push('a' + i);
           });
         }
         async function main() {
           const s = new AsyncDisposableStack();
           const out = [];
           for (let i = 0; i < 20; i++) add(s, out, i);
           s.defer(() => { throw new Error('e'.repeat(4)); });
           try { await s.disposeAsync(); } catch (e) { console.log(e.message); }
           console.log(out.length, out[0], out[19]);
         }
         main();",
        "eeee\n20 a19 a0\n",
    );
}

/// `disposeAsync()` whose disposers await before allocating and reject: the
/// `Reject` step builds a `SuppressedError` chain over the error so far at
/// every reaction, with the state block, the record array and the result
/// promise reachable only from the reactions.
#[test]
fn dispose_async_rejecting_disposers_gc_stress() {
    assert_same_under_gc_stress(
        "function add(s, i) {
           s.defer(async () => {
             await null;
             const junk = [];
             for (let j = 0; j < 8; j++) junk.push([j, 'r' + j]);
             if (i % 2) throw new Error('r' + i + junk.length);
           });
         }
         async function main() {
           const s = new AsyncDisposableStack();
           for (let i = 0; i < 6; i++) add(s, i);
           s.use({ [Symbol.asyncDispose]: async () => { await null; return { big: new Array(16).fill(0) }; } });
           try { await s.disposeAsync(); } catch (e) {
             const seen = [];
             let cur = e;
             while (cur instanceof SuppressedError) { seen.push(cur.error.message); cur = cur.suppressed; }
             seen.push(cur.message);
             console.log(seen.join(), s.disposed);
           }
         }
         main();",
        "r18,r38,r58 true\n",
    );
}
