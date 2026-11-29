//! Integration tests: `Iterator.concat` (iterator sequencing) and
//! `Iterator.zip` / `Iterator.zipKeyed` (joint iteration), DESIGN.md §7.9.

mod common;
use common::{assert_bool, assert_number, assert_same_under_gc_stress, assert_string};

// --- the statics ---------------------------------------------------------------------

#[test]
fn statics_have_their_length_name_and_descriptor() {
    assert_number("Iterator.concat.length", 0.0);
    assert_number("Iterator.zip.length", 1.0);
    assert_number("Iterator.zipKeyed.length", 1.0);
    assert_string("Iterator.concat.name", "concat");
    assert_string("Iterator.zip.name", "zip");
    assert_string("Iterator.zipKeyed.name", "zipKeyed");
    for name in ["concat", "zip", "zipKeyed"] {
        assert_bool(
            &format!(
                "const d = Object.getOwnPropertyDescriptor(Iterator, '{name}');
                 d.writable && !d.enumerable && d.configurable && typeof d.value === 'function'"
            ),
            true,
        );
        assert_bool(
            &format!(
                "try {{ new Iterator.{name}([]); false }} catch (e) {{ e instanceof TypeError }}"
            ),
            true,
        );
    }
}

#[test]
fn results_are_iterator_helpers() {
    assert_bool(
        "const helper = Object.getPrototypeOf([].values().map((x) => x));
         Object.getPrototypeOf(Iterator.concat()) === helper
           && Object.getPrototypeOf(Iterator.zip([])) === helper
           && Object.getPrototypeOf(Iterator.zipKeyed({})) === helper",
        true,
    );
    assert_bool("Iterator.zip([]) instanceof Iterator", true);
    // The shared helper `next` brand-checks its receiver.
    assert_bool(
        "const next = Object.getPrototypeOf(Iterator.concat()).next;
         try { next.call({}); false } catch (e) { e instanceof TypeError }",
        true,
    );
}

// --- Iterator.concat -------------------------------------------------------------------

#[test]
fn concat_sequences_arrays_generators_and_custom_iterables() {
    assert_string(
        "function* g() { yield 3; }
           let i = 0;
           const custom = { [Symbol.iterator]() { return { next() { i++; return { done: i > 2, value: 'c' + i }; } }; } };
           [...Iterator.concat([1, 2], g(), new Set([4]), new String('ab'), custom)].join()",
        "1,2,3,4,a,b,c1,c2",
    );
    assert_bool("Iterator.concat().next().done", true);
    assert_string(
        "[...Iterator.concat([1], [2], [3], [4], [5], [6], [7], [8])].join()",
        "1,2,3,4,5,6,7,8",
    );
}

#[test]
fn concat_validates_every_item_before_iterating() {
    assert_bool(
        "let opened = 0;
         const ok = { [Symbol.iterator]() { opened++; return [].values(); } };
         try { Iterator.concat(ok, 1); false } catch (e) { e instanceof TypeError && opened === 0 }",
        true,
    );
    assert_bool(
        "try { Iterator.concat('ab'); false } catch (e) { e instanceof TypeError }",
        true,
    );
    assert_bool(
        "try { Iterator.concat({}); false } catch (e) { e instanceof TypeError }",
        true,
    );
    assert_bool(
        "try { Iterator.concat({ [Symbol.iterator]: 1 }); false } catch (e) { e instanceof TypeError }",
        true,
    );
    // The `@@iterator` method is read once, at the call, and called lazily.
    assert_string(
        "const log = [];
         const item = { get [Symbol.iterator]() { log.push('get'); return function () { log.push('call'); return [1].values(); }; } };
         const it = Iterator.concat(item);
         log.push('created');
         it.next();
         it.next();
         log.join()",
        "get,created,call",
    );
    // An `@@iterator` call that returns a non-object throws at `next`.
    assert_bool(
        "const it = Iterator.concat({ [Symbol.iterator]() { return 1; } });
         try { it.next(); false } catch (e) { e instanceof TypeError }",
        true,
    );
}

#[test]
fn concat_yields_fresh_results_and_skips_done_values() {
    assert_bool(
        "const inner = { done: false, value: 7 };
         const it = Iterator.concat({ [Symbol.iterator]() { return { next() { return inner; } }; } });
         const r = it.next();
         r !== inner && r.value === 7 && r.done === false",
        true,
    );
    assert_number(
        "let reads = 0;
         const item = { [Symbol.iterator]() { return { next() { return { get value() { reads++; }, done: true }; } }; } };
         [...Iterator.concat(item, item, item)];
         reads",
        0.0,
    );
}

#[test]
fn concat_forwards_return_to_the_open_inner_iterator() {
    assert_string(
        "let returns = 0;
         const inner = { next() { return { done: false, value: 1 }; }, return() { returns++; return {}; } };
         const item = { [Symbol.iterator]() { return inner; } };
         const log = [];
         const a = Iterator.concat(item);
         a.return();
         log.push(returns);
         const b = Iterator.concat(item);
         b.next();
         const r = b.return();
         log.push(returns, r.done, r.value);
         b.return();
         log.push(returns, b.next().done);
         log.join()",
        "0,1,true,,1,true",
    );
    // Not forwarded once the inner iterator is exhausted.
    assert_number(
        "let returns = 0;
         const item = { [Symbol.iterator]() { let n = 0; return { next() { return { done: n++ > 0, value: 1 }; }, return() { returns++; return {}; } }; } };
         const it = Iterator.concat(item);
         it.next(); it.next(); it.return();
         returns",
        0.0,
    );
}

#[test]
fn concat_throws_propagate_and_complete_the_helper() {
    assert_string(
        "const it = Iterator.concat({ [Symbol.iterator]() { return { next() { throw new RangeError('x'); }, return() { throw new Error('no'); } }; } }, [2]);
         const log = [];
         try { it.next(); } catch (e) { log.push(e.name); }
         log.push(it.next().done);
         log.join()",
        "RangeError,true",
    );
    assert_bool(
        "let it;
         const item = { [Symbol.iterator]() { return { next() { it.next(); return { done: false }; } }; } };
         it = Iterator.concat(item);
         try { it.next(); false } catch (e) { e instanceof TypeError }",
        true,
    );
}

// --- Iterator.zip ------------------------------------------------------------------------

#[test]
fn zip_shortest_stops_at_the_first_done_and_closes_the_rest() {
    assert_string(
        "JSON.stringify([...Iterator.zip([[1, 2, 3], ['a', 'b']])])",
        r#"[[1,"a"],[2,"b"]]"#,
    );
    assert_string(
        "const log = [];
         const long = { [Symbol.iterator]() { return this; }, next() { return { done: false, value: 0 }; }, return() { log.push('closed'); return {}; } };
         const rows = [...Iterator.zip([long, [1]])];
         log.push(rows.length);
         log.join()",
        "closed,1",
    );
    assert_bool("Iterator.zip([]).next().done", true);
}

#[test]
fn zip_longest_pads_finished_iterators() {
    assert_string(
        "JSON.stringify([...Iterator.zip([[1, 2, 3], ['a']], { mode: 'longest' })])",
        r#"[[1,"a"],[2,null],[3,null]]"#,
    );
    assert_string(
        "JSON.stringify([...Iterator.zip([[1, 2, 3], ['a'], []], { mode: 'longest', padding: ['p', 'q', 'r'] })])",
        r#"[[1,"a","r"],[2,"q","r"],[3,"q","r"]]"#,
    );
    assert_string(
        "JSON.stringify([...Iterator.zip([[1, 2], [], []], { mode: 'longest', padding: ['p', 'q'] })])",
        r#"[[1,"q",null],[2,"q",null]]"#,
    );
    // The padding iterable is read once per iterator and closed when longer.
    assert_string(
        "const log = [];
         const padding = { [Symbol.iterator]() { log.push('open'); return this; },
           next() { log.push('next'); return { done: false, value: 0 }; },
           return() { log.push('return'); return {}; } };
         Iterator.zip([[], []], { mode: 'longest', padding });
         log.join()",
        "open,next,next,return",
    );
}

#[test]
fn zip_strict_requires_equal_lengths() {
    assert_string(
        "JSON.stringify([...Iterator.zip([[1, 2], [3, 4]], { mode: 'strict' })])",
        "[[1,3],[2,4]]",
    );
    // A later iterator ends first: TypeError, the earlier one closed.
    assert_string(
        "const log = [];
         const first = { [Symbol.iterator]() { return this; }, next() { return { done: false, value: 1 }; }, return() { log.push('first'); return {}; } };
         const it = Iterator.zip([first, [1]], { mode: 'strict' });
         it.next();
         try { it.next(); } catch (e) { log.push(e instanceof TypeError); }
         log.join()",
        "first,true",
    );
    // The first ends: the later ones are stepped; one with a value is a
    // TypeError and is closed.
    assert_string(
        "const log = [];
         const second = { [Symbol.iterator]() { return this; }, next() { log.push('step'); return { done: false, value: 2 }; }, return() { log.push('second'); return {}; } };
         const it = Iterator.zip([[], second], { mode: 'strict' });
         try { it.next(); } catch (e) { log.push(e instanceof TypeError); }
         log.push(it.next().done);
         log.join()",
        "step,second,true,true",
    );
}

#[test]
fn zip_validates_its_arguments_in_order() {
    assert_bool(
        "try { Iterator.zip(1); false } catch (e) { e instanceof TypeError }",
        true,
    );
    assert_bool(
        "try { Iterator.zip('ab'); false } catch (e) { e instanceof TypeError }",
        true,
    );
    for options in ["null", "1", "'x'", "true"] {
        assert_bool(
            &format!(
                "try {{ Iterator.zip([], {options}); false }} catch (e) {{ e instanceof TypeError }}"
            ),
            true,
        );
    }
    assert_bool(
        "try { Iterator.zip([], { mode: 'bad' }); false } catch (e) { e instanceof TypeError }",
        true,
    );
    assert_bool(
        "try { Iterator.zip([], { mode: new String('longest') }); false } catch (e) { e instanceof TypeError }",
        true,
    );
    assert_bool(
        "try { Iterator.zip([], { mode: 'longest', padding: 1 }); false } catch (e) { e instanceof TypeError }",
        true,
    );
    assert_bool(
        "try { Iterator.zip([], { mode: 'longest', padding: {} }); false } catch (e) { e instanceof TypeError }",
        true,
    );
    // `padding` is read only for "longest"; the options before the iterables.
    assert_string(
        "const log = [];
         const options = { get mode() { log.push('mode'); return 'strict'; }, get padding() { log.push('padding'); } };
         const iterables = { [Symbol.iterator]() { log.push('iterables'); return [].values(); } };
         Iterator.zip(iterables, options);
         log.join()",
        "mode,iterables",
    );
    // Strings are rejected as elements; String objects are iterated.
    assert_bool(
        "try { Iterator.zip(['ab']); false } catch (e) { e instanceof TypeError }",
        true,
    );
    assert_string(
        "JSON.stringify([...Iterator.zip([new String('ab'), [1, 2]])])",
        r#"[["a",1],["b",2]]"#,
    );
}

#[test]
fn zip_closes_opened_iterators_in_reverse_order_on_throw() {
    assert_string(
        "const log = [];
         const mk = (name) => ({ next() {}, return() { log.push('close ' + name); throw new Error('ignored'); } });
         const elements = [mk('first'), mk('second'), 'bad'].values();
         const iterables = { [Symbol.iterator]() { return this; },
           next() { log.push('next'); return elements.next(); },
           return() { log.push('close iterables'); throw new Error('ignored'); } };
         try { Iterator.zip(iterables); } catch (e) { log.push(e instanceof TypeError); }
         log.join()",
        "next,next,next,close second,close first,close iterables,true",
    );
    // A throw from stepping one iterator removes it and closes the others.
    assert_string(
        "const log = [];
         const mk = (name, fail) => ({ next() { if (fail) throw new RangeError(name); return { done: false, value: name }; },
           return() { log.push('close ' + name); return {}; } });
         const it = Iterator.zip([mk('a'), mk('b', true), mk('c')]);
         try { it.next(); } catch (e) { log.push(e.message); }
         log.push(it.next().done);
         log.join()",
        "close c,close a,b,true",
    );
}

#[test]
fn zip_return_closes_all_open_iterators() {
    assert_string(
        "const log = [];
         const mk = (name) => ({ next() { return { done: false, value: name }; }, return() { log.push(name); return {}; } });
         const before = Iterator.zip([mk('a'), mk('b')]);
         before.return();
         const after = Iterator.zip([mk('c'), mk('d')]);
         after.next();
         const r = after.return();
         log.push(r.done, after.return().done);
         log.join()",
        "b,a,d,c,true,true",
    );
    // The first throw of a `return` wins; every iterator is still closed.
    assert_string(
        "const log = [];
         const mk = (name) => ({ next() { return { done: false }; }, return() { log.push(name); throw new Error(name); } });
         const it = Iterator.zip([mk('a'), mk('b')]);
         try { it.return(); } catch (e) { log.push(e.message); }
         log.join()",
        "b,a,b",
    );
    assert_bool(
        "const a = Iterator.zip([[1]]); const r1 = a.next().value; const r2 = Iterator.zip([[1]]).next().value;
         r1 !== r2 && Array.isArray(r1)",
        true,
    );
}

// --- Iterator.zipKeyed -------------------------------------------------------------------

#[test]
fn zip_keyed_yields_null_prototype_objects() {
    assert_string(
        "JSON.stringify([...Iterator.zipKeyed({ a: [1, 2], b: ['x', 'y', 'z'] })])",
        r#"[{"a":1,"b":"x"},{"a":2,"b":"y"}]"#,
    );
    assert_bool(
        "const r = Iterator.zipKeyed({ a: [1] }).next().value;
         const d = Object.getOwnPropertyDescriptor(r, 'a');
         Object.getPrototypeOf(r) === null && d.writable && d.enumerable && d.configurable",
        true,
    );
    assert_bool(
        "const s = Symbol('s');
         const r = Iterator.zipKeyed({ a: [1], [s]: [2] }).next().value;
         r[s] === 2 && Object.keys(r).join() === 'a'",
        true,
    );
}

#[test]
fn zip_keyed_uses_own_enumerable_defined_keys() {
    assert_string(
        "const proto = { inherited: [9] };
         const o = Object.create(proto);
         o.a = [1];
         o.skip = undefined;
         Object.defineProperty(o, 'hidden', { value: [2], enumerable: false });
         o.b = [3];
         JSON.stringify(Iterator.zipKeyed(o).next().value)",
        r#"{"a":1,"b":3}"#,
    );
    assert_bool(
        "try { Iterator.zipKeyed({ a: 'str' }); false } catch (e) { e instanceof TypeError }",
        true,
    );
    assert_bool(
        "try { Iterator.zipKeyed(1); false } catch (e) { e instanceof TypeError }",
        true,
    );
}

#[test]
fn zip_keyed_modes_and_padding() {
    assert_string(
        "JSON.stringify([...Iterator.zipKeyed({ a: [1, 2], b: [3] }, { mode: 'longest', padding: { b: 0 } })])",
        r#"[{"a":1,"b":3},{"a":2,"b":0}]"#,
    );
    assert_string(
        "const log = [];
         const padding = { get a() { log.push('a'); return 1; }, get b() { log.push('b'); return 2; } };
         Iterator.zipKeyed({ b: [], a: [] }, { mode: 'longest', padding });
         log.join()",
        "b,a",
    );
    assert_bool(
        "try { [...Iterator.zipKeyed({ a: [1], b: [] }, { mode: 'strict' })]; false } catch (e) { e instanceof TypeError }",
        true,
    );
    assert_string(
        "const log = [];
         const mk = (name) => ({ next() { return { done: false }; }, return() { log.push(name); return {}; } });
         try { Iterator.zipKeyed({ a: mk('a'), b: mk('b'), c: 1 }); } catch (e) { log.push(e instanceof TypeError); }
         log.join()",
        "b,a,true",
    );
}

// --- under gc_stress ---------------------------------------------------------------------

#[test]
fn long_zips_survive_gc_stress() {
    assert_same_under_gc_stress(
        "function* g(n) { for (let i = 0; i < n; i++) yield { v: i }; }
         let s1 = 0;
         for (const [a, b] of Iterator.zip([g(300), g(300)])) s1 += a.v + b.v;
         let s2 = 0;
         for (const r of Iterator.zipKeyed({ x: g(200), y: g(100) }, { mode: 'longest', padding: { y: { v: 0 } } })) s2 += r.x.v + r.y.v;
         const n = [...Iterator.concat(g(100), [1, 2], g(100))].length;
         console.log(s1, s2, n);",
        "89700 24850 202\n",
    );
}

// --- the accessor gate (DESIGN.md §6.4) ----------------------------------------------

#[test]
fn statics_work_without_any_user_accessor() {
    // No getter or setter anywhere: naming `Iterator` keeps the accessor
    // dispatch of `__get`, and the bodies need nothing more.
    assert_string(
        "const a = [...Iterator.concat([1], new Set([2]))].join();
         const b = JSON.stringify([...Iterator.zip([[1, 2], [3]], { mode: 'longest', padding: [0, 9] })]);
         const c = JSON.stringify([...Iterator.zipKeyed({ x: [1], y: [2, 3] }, { mode: 'longest' })]);
         a + ' ' + b + ' ' + c",
        r#"1,2 [[1,3],[2,9]] [{"x":1,"y":2},{"y":3}]"#,
    );
}

#[test]
fn statics_run_user_and_intrinsic_getters() {
    assert_string(
        "const item = { get [Symbol.iterator]() { return function () { return [1].values(); }; } };
         const values = { get a() { return [7, 8]; } };
         const options = { get mode() { return 'longest'; } };
         const z = [...Iterator.zipKeyed(values, options)].map((r) => r.a).join();
         [...Iterator.concat(item)].join() + ' ' + z",
        "1 7,8",
    );
    // `Get(padding, key)` reaches the intrinsic `size` getter of a Map.
    assert_string(
        "JSON.stringify([...Iterator.zipKeyed({ size: [], b: [1] }, { mode: 'longest', padding: new Map([[0, 0]]) })])",
        r#"[{"size":1,"b":1}]"#,
    );
}
