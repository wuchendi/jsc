//! Integration tests: the `Iterator` global (DESIGN.md
//! §7.9): the abstract constructor, `Iterator.prototype` (=
//! `%IteratorPrototype%`) with its `constructor` / `@@toStringTag`
//! accessors, `Iterator.from` with its `%WrapForValidIteratorPrototype%`
//! wrappers, the lazy helpers over `%IteratorHelperPrototype%` (the
//! chunking `chunks` / `windows` included), and the eager helpers
//! (`includes` / `join` included).

mod common;
use common::{
    assert_bool, assert_number, assert_same_under_gc_stress, assert_string, assert_uncaught,
};

// --- the abstract constructor ----------------------------------------------------

#[test]
fn iterator_is_abstract() {
    assert_uncaught(
        "new Iterator()",
        "TypeError: Abstract class Iterator not directly constructable",
    );
    assert_bool(
        "try { Iterator(); false } catch (e) { e instanceof TypeError }",
        true,
    );
    assert_string("typeof Iterator", "function");
    assert_number("Iterator.length", 0.0);
    assert_string("Iterator.name", "Iterator");
}

#[test]
fn a_subclass_constructs() {
    assert_bool(
        "class I extends Iterator {} const i = new I();
         i instanceof I && i instanceof Iterator && Object.getPrototypeOf(I.prototype) === Iterator.prototype",
        true,
    );
    assert_bool(
        "class I extends Iterator { constructor() { super(); this.x = 1; } } new I().x === 1",
        true,
    );
    // Instances inherit `[Symbol.iterator]() { return this }`.
    assert_bool(
        "class I extends Iterator {} new I()[Symbol.iterator]() instanceof I",
        true,
    );
}

// --- Iterator.prototype -------------------------------------------------------------

#[test]
fn iterator_prototype_is_the_shared_iterator_prototype() {
    assert_bool(
        "Iterator.prototype === Object.getPrototypeOf(Object.getPrototypeOf([].values()))",
        true,
    );
    assert_bool(
        "function* g() {}
         Object.getPrototypeOf(Object.getPrototypeOf(Object.getPrototypeOf(g()))) === Iterator.prototype",
        true,
    );
    assert_bool(
        "const d = Object.getOwnPropertyDescriptor(Iterator, 'prototype');
         !d.writable && !d.enumerable && !d.configurable",
        true,
    );
    assert_bool("[].values() instanceof Iterator", true);
}

#[test]
fn constructor_and_to_string_tag_are_accessors() {
    assert_bool(
        "const d = Object.getOwnPropertyDescriptor(Iterator.prototype, 'constructor');
         typeof d.get === 'function' && typeof d.set === 'function' && !d.enumerable && d.configurable",
        true,
    );
    assert_bool(
        "const d = Object.getOwnPropertyDescriptor(Iterator.prototype, Symbol.toStringTag);
         typeof d.get === 'function' && typeof d.set === 'function' && !d.enumerable && d.configurable",
        true,
    );
    assert_bool("Iterator.prototype.constructor === Iterator", true);
    assert_bool("[].values().constructor === Iterator", true);
    assert_string("Iterator.prototype[Symbol.toStringTag]", "Iterator");
    assert_string(
        "Object.prototype.toString.call(Iterator.prototype)",
        "[object Iterator]",
    );
    assert_string(
        "class I extends Iterator {} Object.prototype.toString.call(new I())",
        "[object Iterator]",
    );
}

#[test]
fn the_accessor_setters_ignore_the_prototype() {
    // On %Iterator.prototype% itself: TypeError.
    assert_bool(
        "try { Iterator.prototype.constructor = 1; false } catch (e) { e instanceof TypeError }",
        true,
    );
    assert_bool(
        "try { Iterator.prototype[Symbol.toStringTag] = 'x'; false }
         catch (e) { e instanceof TypeError }",
        true,
    );
    // On an inheriting object: an own data property, the prototype untouched.
    assert_bool(
        "class I extends Iterator {} const i = new I(); i.constructor = 1;
         const d = Object.getOwnPropertyDescriptor(i, 'constructor');
         d.value === 1 && d.writable && d.enumerable && d.configurable
           && Iterator.prototype.constructor === Iterator",
        true,
    );
    assert_string(
        "class I extends Iterator {} const i = new I(); i[Symbol.toStringTag] = 'Mine';
         Object.prototype.toString.call(i) + Iterator.prototype[Symbol.toStringTag]",
        "[object Mine]Iterator",
    );
    // A non-object receiver: TypeError.
    assert_bool(
        "const set = Object.getOwnPropertyDescriptor(Iterator.prototype, 'constructor').set;
         try { set.call(1, 2); false } catch (e) { e instanceof TypeError }",
        true,
    );
}

// --- Iterator.from ----------------------------------------------------------------

#[test]
fn from_an_iterable_returns_its_iterator() {
    assert_string(
        "const it = Iterator.from([1]); JSON.stringify([...it])",
        "[1]",
    );
    assert_bool("const it = [1].values(); Iterator.from(it) === it", true);
    assert_bool(
        "const it = Iterator.from([1]); it[Symbol.iterator]() === it && it instanceof Iterator",
        true,
    );
    assert_number("Iterator.from.length", 1.0);
}

#[test]
fn from_a_plain_iterator_wraps_it() {
    assert_string(
        "let n = 0;
         const src = { next() { n += 1; return { value: n, done: n > 2 }; } };
         const w = Iterator.from(src);
         JSON.stringify([w !== src, w instanceof Iterator, [...w]])",
        "[true,true,[1,2]]",
    );
    // `next` is read once, when wrapping.
    assert_number(
        "let reads = 0;
         const src = { get next() { reads += 1; return () => ({ done: true }); } };
         const w = Iterator.from(src); w.next(); w.next(); reads",
        1.0,
    );
    // The wrapper's prototype holds `next` / `return` and inherits
    // %Iterator.prototype%.
    assert_bool(
        "const w = Iterator.from({ next() { return { done: true }; } });
         const p = Object.getPrototypeOf(w);
         p !== Iterator.prototype && Object.getPrototypeOf(p) === Iterator.prototype
           && p.hasOwnProperty('next') && p.hasOwnProperty('return')",
        true,
    );
}

#[test]
fn the_wrapper_forwards_return() {
    assert_string(
        "const calls = [];
         const src = { next() { return { value: 1, done: false }; },
                       return(...a) { calls.push(a.length); return { value: 'r', done: true }; } };
         const w = Iterator.from(src);
         const r = w.return();
         JSON.stringify([r, calls])",
        "[{\"value\":\"r\",\"done\":true},[0]]",
    );
    // Without a `return`: `{ value: undefined, done: true }`.
    assert_string(
        "const w = Iterator.from({ next() { return { done: false }; } });
         JSON.stringify(w.return())",
        "{\"done\":true}",
    );
    // `break` out of a for-of over the wrapper closes the source.
    assert_number(
        "let closed = 0;
         const w = Iterator.from({ next() { return { value: 1, done: false }; },
                                   return() { closed += 1; return {}; } });
         for (const x of w) { break; }
         closed",
        1.0,
    );
    assert_bool(
        "const w = Iterator.from({ next() { return { done: true }; } });
         const next = Object.getPrototypeOf(w).next;
         try { next.call({}); false } catch (e) { e instanceof TypeError }",
        true,
    );
}

#[test]
fn from_iterates_strings_and_rejects_other_primitives() {
    assert_string("JSON.stringify([...Iterator.from('ab')])", "[\"a\",\"b\"]");
    assert_bool(
        "Object.prototype.toString.call(Iterator.from('a')) === '[object String Iterator]'",
        true,
    );
    for primitive in ["1", "true", "Symbol()", "undefined", "null"] {
        assert_bool(
            &format!(
                "try {{ Iterator.from({primitive}); false }} catch (e) {{ e instanceof TypeError }}"
            ),
            true,
        );
    }
    // A non-callable `@@iterator`, or one returning a primitive: TypeError.
    assert_bool(
        "try { Iterator.from({ [Symbol.iterator]: 1 }); false } catch (e) { e instanceof TypeError }",
        true,
    );
    assert_bool(
        "try { Iterator.from({ [Symbol.iterator]() { return 1; } }); false }
         catch (e) { e instanceof TypeError }",
        true,
    );
}

// --- lazy helpers ---------------------------------------------------------------------

/// A source iterator over `0, 1, 2, ...` (up to `n`) logging its `next` and
/// `return` calls into `log`.
const LOGGED: &str = "const log = [];
     function src(n) {
       let i = 0;
       return Object.setPrototypeOf({
         next() { log.push('next'); return i < n ? { value: i++, done: false } : { value: undefined, done: true }; },
         return() { log.push('return'); return {}; },
       }, Iterator.prototype);
     }";

#[test]
fn helpers_produce_their_values() {
    assert_string(
        "JSON.stringify([...[1, 2, 3].values().map((x, i) => x * 10 + i)])",
        "[10,21,32]",
    );
    assert_string(
        "JSON.stringify([...[1, 2, 3, 4].values().filter((x, i) => x % 2 === 0 && i > 0)])",
        "[2,4]",
    );
    assert_string("JSON.stringify([...[1, 2, 3].values().take(2)])", "[1,2]");
    assert_string("JSON.stringify([...[1, 2, 3].values().drop(1)])", "[2,3]");
    assert_string(
        "JSON.stringify([...[1, 2].values().flatMap(x => [x, x * 10])])",
        "[1,10,2,20]",
    );
    assert_string(
        "JSON.stringify([...[1, 2, 3].values().drop(1).map(x => x * 2).take(1)])",
        "[4]",
    );
    assert_string(
        "JSON.stringify([...[1].values().take(Infinity)].concat([...[1, 2].values().drop(Infinity)]))",
        "[1]",
    );
}

#[test]
fn helper_prototype_shape() {
    assert_bool(
        "const p = Object.getPrototypeOf([].values().map(x => x));
         Object.getPrototypeOf(p) === Iterator.prototype
           && typeof p.next === 'function' && typeof p.return === 'function'
           && p[Symbol.toStringTag] === 'Iterator Helper'",
        true,
    );
    assert_string(
        "Object.prototype.toString.call([].values().filter(x => x))",
        "[object Iterator Helper]",
    );
    assert_bool(
        "Iterator.prototype.map.length === 1 && Iterator.prototype.flatMap.name === 'flatMap'",
        true,
    );
    assert_bool(
        "const r = [1].values().map(x => x).next(); r.value === 1 && r.done === false",
        true,
    );
}

#[test]
fn helpers_are_lazy() {
    assert_string(
        &format!(
            "{LOGGED}
             const h = src(3).map(x => x);
             const before = log.length;
             h.next();
             before + ':' + log.join(',')"
        ),
        "0:next",
    );
    for helper in [
        "filter(x => true)",
        "take(1)",
        "drop(1)",
        "flatMap(x => [x])",
    ] {
        assert_number(&format!("{LOGGED} src(3).{helper}; log.length"), 0.0);
    }
}

#[test]
fn take_closes_the_source_at_the_limit() {
    assert_string(
        &format!(
            "{LOGGED}
             const h = src(5).take(2);
             h.next(); h.next();
             const r = h.next();
             log.join(',') + ':' + r.done + ':' + h.next().done"
        ),
        "next,next,return:true:true",
    );
}

#[test]
fn limits_are_range_checked_after_to_number() {
    assert_bool(
        "try { [].values().drop(-1); false } catch (e) { e instanceof RangeError }",
        true,
    );
    assert_bool(
        "try { [].values().take(NaN); false } catch (e) { e instanceof RangeError }",
        true,
    );
    // `ToNumber` runs first (its `valueOf` is observed), then the source is
    // closed under the RangeError.
    assert_string(
        &format!(
            "{LOGGED}
             let e;
             try {{ src(1).take({{ valueOf() {{ log.push('valueOf'); return NaN; }} }}); }}
             catch (x) {{ e = x; }}
             (e instanceof RangeError) + ':' + log.join(',')"
        ),
        "true:valueOf,return",
    );
    assert_string(
        &format!(
            "{LOGGED}
             let e;
             try {{ src(1).drop(-1); }} catch (x) {{ e = x; }}
             (e instanceof RangeError) + ':' + log.join(',')"
        ),
        "true:return",
    );
    // A fractional limit truncates; `-0.5` is `0`.
    assert_string(
        "JSON.stringify([...[1, 2, 3].values().take(1.9)].concat([...[1].values().take(-0.5)]))",
        "[1]",
    );
}

#[test]
fn a_non_callable_callback_throws_before_any_step() {
    for helper in ["map", "filter", "flatMap"] {
        assert_string(
            &format!(
                "{LOGGED}
                 let e;
                 try {{ src(2).{helper}(1); }} catch (x) {{ e = x; }}
                 (e instanceof TypeError) + ':' + log.join(',')"
            ),
            "true:return",
        );
    }
    // `this` must be an object; nothing else is read.
    assert_bool(
        "try { Iterator.prototype.map.call(1, x => x); false } catch (e) { e instanceof TypeError }",
        true,
    );
}

#[test]
fn a_throwing_callback_closes_the_source() {
    assert_string(
        &format!(
            "{LOGGED}
             const h = src(3).map(() => {{ throw 7; }});
             let e;
             try {{ h.next(); }} catch (x) {{ e = x; }}
             e + ':' + log.join(',') + ':' + h.next().done"
        ),
        "7:next,return:true",
    );
}

#[test]
fn flat_map_rejects_a_string_result() {
    assert_string(
        &format!(
            "{LOGGED}
             const h = src(2).flatMap(x => 'ab');
             let e;
             try {{ h.next(); }} catch (x) {{ e = x; }}
             (e instanceof TypeError) + ':' + log.join(',')"
        ),
        "true:next,return",
    );
    // An iterable object (a String wrapper included) is flattened.
    assert_string(
        "JSON.stringify([...[1].values().flatMap(() => new String('ab'))])",
        "[\"a\",\"b\"]",
    );
}

#[test]
fn next_while_running_throws() {
    assert_bool(
        "let h; h = [1].values().map(() => h.next());
         try { h.next(); false } catch (e) { e instanceof TypeError }",
        true,
    );
    // The helper completed under that throw.
    assert_bool(
        "let h; h = [1, 2].values().map(() => h.next());
         try { h.next(); } catch (e) {}
         h.next().done",
        true,
    );
}

#[test]
fn return_before_start_closes_the_source() {
    assert_string(
        &format!(
            "{LOGGED}
             const h = src(3).map(x => x);
             const r = h.return();
             log.join(',') + ':' + r.done + ':' + (r.value === undefined) + ':' + h.next().done + ':' + log.length"
        ),
        "return:true:true:true:1",
    );
    // After a yield `return()` closes the source too; a completed helper does
    // not close again.
    assert_string(
        &format!(
            "{LOGGED}
             const h = src(3).filter(x => true);
             h.next();
             h.return();
             h.return();
             log.join(',')"
        ),
        "next,return",
    );
    // `flatMap` closes the open inner iterator, then the source.
    assert_string(
        &format!(
            "{LOGGED}
             const inner = Object.setPrototypeOf({{
               next() {{ return {{ value: 'i', done: false }}; }},
               return() {{ log.push('inner'); return {{}}; }},
             }}, Iterator.prototype);
             const h = src(3).flatMap(() => inner);
             h.next().value + ':' + (h.return(), log.join(','))"
        ),
        "i:next,inner,return",
    );
}

#[test]
fn helper_methods_reject_other_receivers() {
    assert_bool(
        "const { next } = Object.getPrototypeOf([].values().map(x => x));
         try { next.call([].values()); false } catch (e) { e instanceof TypeError }",
        true,
    );
    assert_bool(
        "const p = Object.getPrototypeOf([].values().map(x => x));
         try { p.return.call(Iterator.from({ next() {} })); false } catch (e) { e instanceof TypeError }",
        true,
    );
}

// --- eager helpers ------------------------------------------------------------------

#[test]
fn eager_helpers_produce_their_results() {
    assert_number("[1, 2, 3].values().reduce((a, x) => a + x)", 6.0);
    assert_number("[1, 2, 3].values().reduce((a, x) => a + x, 10)", 16.0);
    assert_string(
        "JSON.stringify([5, 6].values().reduce((a, x, i) => a.concat([[x, i]]), []))",
        "[[5,0],[6,1]]",
    );
    // Without an initial value the counter starts at 1.
    assert_string(
        "JSON.stringify([5, 6, 7].values().reduce((a, x, i) => a + ',' + x + ':' + i))",
        "\"5,6:1,7:2\"",
    );
    assert_string(
        "JSON.stringify([1, 2, 3].values().map(x => x * 2).toArray())",
        "[2,4,6]",
    );
    assert_bool("Array.isArray([].values().toArray())", true);
    assert_string(
        "const out = []; const r = [1, 2].values().forEach((x, i) => out.push(x + ':' + i));
         out.join(',') + ':' + r",
        "1:0,2:1:undefined",
    );
    assert_bool("[1, 2, 3].values().some(x => x === 2)", true);
    assert_bool("[1, 2, 3].values().some(x => x === 4)", false);
    assert_bool("[1, 2, 3].values().every(x => x > 0)", true);
    assert_bool("[1, 2, 3].values().every(x => x < 2)", false);
    assert_number("[1, 2, 3].values().find((x, i) => i === 1)", 2.0);
    assert_bool("[1, 2, 3].values().find(x => x > 3) === undefined", true);
    assert_bool(
        "const p = Iterator.prototype;
         p.reduce.length === 1 && p.toArray.length === 0 && p.forEach.length === 1
           && p.some.length === 1 && p.every.length === 1 && p.find.length === 1
           && p.toArray.name === 'toArray' && !Object.getOwnPropertyDescriptor(p, 'find').enumerable",
        true,
    );
}

#[test]
fn some_every_find_close_on_an_early_result() {
    for (call, result) in [
        ("some(x => x === 1)", "true"),
        ("every(x => x === 0)", "false"),
        ("find(x => x === 1)", "1"),
    ] {
        assert_string(
            &format!(
                "{LOGGED}
                 const r = src(5).{call};
                 r + ':' + log.join(',')"
            ),
            &format!("{result}:next,next,return"),
        );
    }
    // Running to the end does not close.
    assert_string(
        &format!(
            "{LOGGED}
             const r = src(2).some(x => false);
             r + ':' + log.join(',')"
        ),
        "false:next,next,next",
    );
}

#[test]
fn a_throwing_eager_callback_closes_the_iterator() {
    for helper in ["reduce", "forEach", "some", "every", "find"] {
        assert_string(
            &format!(
                "{LOGGED}
                 let e;
                 try {{ src(3).{helper}(() => {{ throw 7; }}, 0); }} catch (x) {{ e = x; }}
                 e + ':' + log.join(',')"
            ),
            "7:next,return",
        );
    }
    // The callback's throw wins over one from `return`.
    assert_number(
        "const it = Object.setPrototypeOf({
           next() { return { value: 1, done: false }; },
           return() { throw 2; },
         }, Iterator.prototype);
         let e;
         try { it.forEach(() => { throw 1; }); } catch (x) { e = x; }
         e",
        1.0,
    );
    // A throwing `next` propagates without closing.
    assert_string(
        "const log = [];
         const it = Object.setPrototypeOf({
           next() { throw 3; },
           return() { log.push('return'); return {}; },
         }, Iterator.prototype);
         let e;
         try { it.toArray(); } catch (x) { e = x; }
         e + ':' + log.length",
        "3:0",
    );
}

#[test]
fn eager_helpers_validate_before_stepping() {
    for helper in ["reduce", "forEach", "some", "every", "find"] {
        assert_string(
            &format!(
                "{LOGGED}
                 let e;
                 try {{ src(2).{helper}(1); }} catch (x) {{ e = x; }}
                 (e instanceof TypeError) + ':' + log.join(',')"
            ),
            "true:return",
        );
    }
    assert_bool(
        "try { Iterator.prototype.toArray.call(1); false } catch (e) { e instanceof TypeError }",
        true,
    );
    // `next` is read once.
    assert_number(
        "let reads = 0, i = 0;
         const it = Object.setPrototypeOf({
           get next() { reads++; return () => ({ value: i, done: i++ > 2 }); },
         }, Iterator.prototype);
         it.toArray();
         reads",
        1.0,
    );
}

#[test]
fn reduce_of_an_empty_iterator_without_initial_value_throws() {
    assert_uncaught(
        "[].values().reduce((a, x) => a + x)",
        "TypeError: Reduce of empty iterator with no initial value",
    );
    assert_bool(
        "[].values().reduce((a, x) => a + x, undefined) === undefined",
        true,
    );
}

// --- take / drop limits -----------------------------------------------------------

#[test]
fn limits_past_max_safe_integer_are_range_errors_closing_the_source() {
    // A finite limit past `2^53 - 1` is a RangeError; `+Infinity` is not.
    for helper in ["take", "drop"] {
        assert_string(
            &format!(
                "{LOGGED}
                 let e;
                 try {{ src(1).{helper}(Number.MAX_SAFE_INTEGER + 1); }} catch (x) {{ e = x; }}
                 (e instanceof RangeError) + ':' + log.join(',')"
            ),
            "true:return",
        );
        assert_string(
            &format!(
                "JSON.stringify([...[1, 2].values().{helper}(Number.MAX_SAFE_INTEGER)]) + \
                 JSON.stringify([...[1, 2].values().{helper}(Infinity)])"
            ),
            if helper == "take" {
                "[1,2][1,2]"
            } else {
                "[][]"
            },
        );
        // `undefined` (no argument) is `NaN`: a RangeError.
        assert_bool(
            &format!(
                "try {{ [].values().{helper}(); false }} catch (e) {{ e instanceof RangeError }}"
            ),
            true,
        );
    }
    // `ToNumber(limit)` first, then the RangeError, `next` never read.
    assert_string(
        "const effects = [];
         let e;
         try {
           Iterator.prototype.take.call(
             { get next() { effects.push('get next'); return () => ({ done: true }); } },
             { valueOf() { effects.push('ToNumber'); return Number.MAX_SAFE_INTEGER + 1; } });
         } catch (x) { e = x; }
         (e instanceof RangeError) + ':' + effects.join(',')",
        "true:ToNumber",
    );
}

// --- chunks / windows -----------------------------------------------------------------

#[test]
fn chunks_yields_fresh_arrays_and_a_final_partial_one() {
    // No user accessor anywhere in these programs (the accessor gate stays
    // closed).
    assert_string(
        "JSON.stringify([...[0, 1, 2, 3, 4].values().chunks(2)])",
        "[[0,1],[2,3],[4]]",
    );
    assert_string(
        "JSON.stringify([...[0, 1, 2, 3].values().chunks(2)])",
        "[[0,1],[2,3]]",
    );
    assert_string("JSON.stringify([...[0, 1].values().chunks(5)])", "[[0,1]]");
    assert_string("JSON.stringify([...[].values().chunks(1)])", "[]");
    assert_bool(
        "const c = [...[0, 1, 2, 3].values().chunks(1)];
         c.length === 4 && c[0] !== c[1] && Array.isArray(c[3]) && c[3][0] === 3",
        true,
    );
}

#[test]
fn windows_slides_and_honours_undersized() {
    assert_string(
        "JSON.stringify([...[0, 1, 2, 3, 4].values().windows(2)])",
        "[[0,1],[1,2],[2,3],[3,4]]",
    );
    assert_string(
        "JSON.stringify([...[0, 1, 2, 3, 4].values().windows(3)])",
        "[[0,1,2],[1,2,3],[2,3,4]]",
    );
    assert_string(
        "JSON.stringify([...[0, 1].values().windows(1)])",
        "[[0],[1]]",
    );
    // Too few values: nothing under "only-full" (the default), the values
    // seen under "allow-partial"; an empty iterator yields nothing either way.
    assert_string(
        "JSON.stringify([...[0, 1, 2].values().windows(5)]) + \
         JSON.stringify([...[0, 1, 2].values().windows(5, undefined)]) + \
         JSON.stringify([...[0, 1, 2].values().windows(5, 'only-full')]) + \
         JSON.stringify([...[0, 1, 2].values().windows(5, 'allow-partial')]) + \
         JSON.stringify([...[].values().windows(2, 'allow-partial')])",
        "[][][][[0,1,2]][]",
    );
    // A full window was yielded: "allow-partial" adds no partial one.
    assert_string(
        "JSON.stringify([...[0, 1, 2].values().windows(2, 'allow-partial')])",
        "[[0,1],[1,2]]",
    );
    // The yielded arrays are fresh: mutating one does not shift the next.
    assert_string(
        "const w = [0, 1, 2, 3].values().windows(2);
         const a = w.next().value; a.length = 0; a.push(9);
         JSON.stringify([w.next().value, w.next().value, w.next().done])",
        "[[1,2],[2,3],true]",
    );
}

#[test]
fn chunking_shape() {
    assert_bool(
        "const p = Iterator.prototype;
         const d = Object.getOwnPropertyDescriptor(p, 'chunks');
         const e = Object.getOwnPropertyDescriptor(p, 'windows');
         d.writable && !d.enumerable && d.configurable && e.writable && !e.enumerable
           && p.chunks.length === 1 && p.chunks.name === 'chunks'
           && p.windows.length === 1 && p.windows.name === 'windows'
           && Object.getPrototypeOf([].values().chunks(1)) === Object.getPrototypeOf([].values().map(x => x))",
        true,
    );
    assert_bool(
        "try { new Iterator.prototype.chunks(1); false } catch (e) { e instanceof TypeError }",
        true,
    );
}

#[test]
fn chunking_validation_closes_the_source_before_next_is_read() {
    for (helper, arg, error) in [
        ("chunks", "", "TypeError"),
        ("chunks", "NaN", "TypeError"),
        ("chunks", "'1'", "TypeError"),
        ("chunks", "1.5", "TypeError"),
        ("chunks", "Infinity", "TypeError"),
        ("chunks", "-Infinity", "TypeError"),
        (
            "chunks",
            "{ valueOf() { log.push('valueOf'); return 1; } }",
            "TypeError",
        ),
        ("chunks", "0", "RangeError"),
        ("chunks", "-0", "RangeError"),
        ("chunks", "-1", "RangeError"),
        ("chunks", "2 ** 32", "RangeError"),
        ("windows", "", "TypeError"),
        ("windows", "0.5", "TypeError"),
        ("windows", "0", "RangeError"),
        ("windows", "2 ** 53", "RangeError"),
        ("windows", "0, 'bad'", "RangeError"),
        ("windows", "1, 'bad'", "TypeError"),
        ("windows", "1, null", "TypeError"),
        ("windows", "1, ''", "TypeError"),
        ("windows", "1, true", "TypeError"),
    ] {
        assert_string(
            &format!(
                "{LOGGED}
                 let e;
                 try {{ src(2).{helper}({arg}); }} catch (x) {{ e = x; }}
                 (e instanceof {error}) + ':' + log.join(',')"
            ),
            "true:return",
        );
    }
    // The boundaries are accepted; `next` is read once, nothing stepped.
    assert_number(
        &format!(
            "{LOGGED}
             src(1).chunks(1); src(1).chunks(2 ** 32 - 1); src(1).windows(2 ** 32 - 1, 'allow-partial');
             log.length"
        ),
        0.0,
    );
    // `this` is checked before the argument.
    assert_bool(
        "try { Iterator.prototype.windows.call(null, 0, 'bad'); false } catch (e) { e instanceof TypeError }",
        true,
    );
    // A throwing `return` getter is masked by the validation error.
    assert_string(
        "let gets = 0, e;
         const it = Object.setPrototypeOf({ get return() { gets++; throw 1; } }, Iterator.prototype);
         try { it.chunks(0); } catch (x) { e = x; }
         (e instanceof RangeError) + ':' + gets",
        "true:1",
    );
}

#[test]
fn chunking_return_closes_unless_the_source_finished() {
    // Before the first `next` and after a full chunk / window: closes.
    for helper in ["chunks(2)", "windows(2)"] {
        assert_string(
            &format!(
                "{LOGGED}
                 const a = src(5).{helper}; a.return();
                 const b = src(5).{helper}; b.next(); b.return();
                 log.join(',') + ':' + b.next().done"
            ),
            "return,next,next,return:true",
        );
    }
    // Suspended at the final, partial yield (the source finished): nothing
    // is closed.
    assert_string(
        &format!(
            "{LOGGED}
             const c = src(3).chunks(2); c.next();
             const last = c.next();
             c.return();
             JSON.stringify(last.value) + ':' + log.join(',')"
        ),
        "[2]:next,next,next,next",
    );
    assert_string(
        &format!(
            "{LOGGED}
             const w = src(1).windows(3, 'allow-partial');
             const last = w.next();
             w.return();
             JSON.stringify(last.value) + ':' + log.join(',') + ':' + w.next().done"
        ),
        "[0]:next,next:true",
    );
    // Exhaustion never calls `return`; a closed source ends the helper.
    assert_string(
        "function* g() { yield 0; yield 1; yield 2; yield 3; }
         const it = g(); const c = it.chunks(2);
         const first = c.next().value; it.next();
         JSON.stringify([first, c.next().value, c.next().done])",
        "[[0,1],[3],true]",
    );
    assert_bool(
        "function* g() { yield 0; yield 1; }
         const it = g(); const c = it.windows(1); it.return();
         c.next().done",
        true,
    );
}

#[test]
fn chunking_propagates_source_throws_without_closing() {
    assert_string(
        "let closed = false, e;
         const it = Object.setPrototypeOf({
           next() { throw 7; }, return() { closed = true; return {}; },
         }, Iterator.prototype);
         const c = it.windows(2);
         try { c.next(); } catch (x) { e = x; }
         e + ':' + closed + ':' + c.next().done",
        "7:false:true",
    );
    // Re-entering a running helper throws.
    assert_bool(
        "let h;
         const it = { next() { h.next(); return { done: false, value: 0 }; } };
         h = Iterator.prototype.chunks.call(it, 1);
         try { h.next(); false } catch (e) { e instanceof TypeError }",
        true,
    );
}

#[test]
fn chunks_and_windows_over_a_long_generator_survive_gc_stress() {
    assert_same_under_gc_stress(
        "function* g(n) { for (let i = 0; i < n; i++) yield { i, s: 'v' + i }; } \
         let total = 0, last; \
         for (const c of g(3001).chunks(7)) { total += c.length; last = c; } \
         let windows = 0, w; \
         for (w of g(2000).windows(5)) windows++; \
         const p = [...g(3).windows(9, 'allow-partial')]; \
         console.log(total, last.length, last[0].s, windows, w[4].s, p[0].length);",
        "3001 5 v2996 1996 v1999 3\n",
    );
}

// --- includes / join -----------------------------------------------------------------

#[test]
fn includes_compares_with_same_value_zero_past_the_skipped_values() {
    // No user accessor in these programs.
    assert_string(
        "const v = () => [4, 5, NaN, -0, 'x'].values();
         [v().includes(5), v().includes(NaN), v().includes(0), v().includes('x'), v().includes(6),
          v().includes(4, 1), v().includes(5, 1), v().includes(5, 2), v().includes(4, undefined),
          v().includes(4, -0), v().includes(4, Infinity)].join()",
        "true,true,true,true,false,false,true,false,true,true,false",
    );
    assert_bool(
        "const o = {}; [1, o].values().includes(o) && ![{}].values().includes({})",
        true,
    );
}

#[test]
fn includes_closes_on_a_match_only() {
    assert_string(
        &format!(
            "{LOGGED}
             const r = src(5).includes(1);
             const s = src(2).includes(9);
             r + ':' + s + ':' + log.join(',')"
        ),
        "true:false:next,next,return,next,next,next",
    );
}

#[test]
fn includes_validates_skipped_elements_without_coercion() {
    for (arg, error) in [
        ("NaN", "TypeError"),
        ("0.1", "TypeError"),
        ("-0.1", "TypeError"),
        ("'1'", "TypeError"),
        ("null", "TypeError"),
        ("true", "TypeError"),
        (
            "{ valueOf() { log.push('valueOf'); return 0; } }",
            "TypeError",
        ),
        ("Symbol()", "TypeError"),
        ("-1", "RangeError"),
        ("-Infinity", "RangeError"),
        ("Number.MAX_SAFE_INTEGER + 1", "RangeError"),
    ] {
        assert_string(
            &format!(
                "{LOGGED}
                 let e;
                 try {{ src(2).includes(0, {arg}); }} catch (x) {{ e = x; }}
                 (e instanceof {error}) + ':' + log.join(',')"
            ),
            "true:return",
        );
    }
    assert_bool(
        "try { Iterator.prototype.includes.call(null, 0, NaN); false } catch (e) { e instanceof TypeError }",
        true,
    );
    assert_bool(
        "const p = Iterator.prototype;
         const d = Object.getOwnPropertyDescriptor(p, 'includes');
         d.writable && !d.enumerable && d.configurable
           && p.includes.length === 1 && p.includes.name === 'includes'",
        true,
    );
}

#[test]
fn join_coerces_values_and_the_separator() {
    // No user accessor in these programs.
    assert_string(
        "[[].values().join(), ['a'].values().join(), ['a', 'b'].values().join(),
          ['a', 'b'].values().join(''), ['a', 'b'].values().join('&&'),
          ['a', null, 'b', undefined].values().join(), [1, true, {}].values().join('|'),
          ['a', 'b'].values().join(undefined), ['a', 'b'].values().join(null)].join(' / ')",
        " / a / a,b / ab / a&&b / a,,b, / 1|true|[object Object] / a,b / anullb",
    );
    assert_bool(
        "const p = Iterator.prototype;
         const d = Object.getOwnPropertyDescriptor(p, 'join');
         d.writable && !d.enumerable && d.configurable && p.join.length === 1 && p.join.name === 'join'",
        true,
    );
    assert_bool(
        "try { new ([].values().join)(); false } catch (e) { e instanceof TypeError }",
        true,
    );
}

#[test]
fn join_closes_on_coercion_throws_only() {
    // The separator is converted before `next` is read; a throw closes.
    assert_string(
        &format!(
            "{LOGGED}
             let e;
             try {{ src(2).join({{ toString() {{ log.push('sep'); throw 3; }} }}); }} catch (x) {{ e = x; }}
             e + ':' + log.join(',')"
        ),
        "3:sep,return",
    );
    assert_string(
        &format!(
            "{LOGGED}
             let e;
             const bad = {{ toString() {{ throw 4; }} }};
             const it = Object.setPrototypeOf({{
               next() {{ log.push('next'); return {{ value: bad, done: false }}; }},
               return() {{ log.push('return'); return {{}}; }},
             }}, Iterator.prototype);
             try {{ it.join(); }} catch (x) {{ e = x; }}
             e + ':' + log.join(',')"
        ),
        "4:next,return",
    );
    // A throwing `next` propagates without closing; exhaustion never closes.
    assert_string(
        "let closed = false, e;
         const it = Object.setPrototypeOf({
           next() { throw 5; }, return() { closed = true; return {}; },
         }, Iterator.prototype);
         try { it.join(); } catch (x) { e = x; }
         e + ':' + closed",
        "5:false",
    );
    assert_string(
        &format!("{LOGGED} src(2).join('-') + ':' + log.join(',')"),
        "0-1:next,next,next",
    );
    assert_bool(
        "try { Iterator.prototype.join.call(1); false } catch (e) { e instanceof TypeError }",
        true,
    );
}
