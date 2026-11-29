//! Integration tests: the `%Set.prototype%` set methods (`union`,
//! `intersection`, `difference`, `symmetricDifference`, `isSubsetOf`,
//! `isSupersetOf`, `isDisjointFrom`; DESIGN.md §7.9): `GetSetRecord`,
//! the `has` / `keys()` branches, `-0` canonicalization, live mutation of
//! `this` and iterator closing.

mod common;
use common::{
    assert_bool, assert_output, assert_same_under_gc_stress, assert_string, assert_uncaught,
};

const NAMES: [&str; 7] = [
    "union",
    "intersection",
    "difference",
    "symmetricDifference",
    "isSubsetOf",
    "isSupersetOf",
    "isDisjointFrom",
];

// --- function values ------------------------------------------------------------

#[test]
fn set_methods_are_prototype_methods() {
    for name in NAMES {
        assert_string(&format!("typeof Set.prototype.{name}"), "function");
        assert_string(&format!("Set.prototype.{name}.name"), name);
        assert_string(&format!("String(Set.prototype.{name}.length)"), "1");
        assert_string(
            &format!(
                "const d = Object.getOwnPropertyDescriptor(Set.prototype, '{name}'); \
                 [d.writable, d.enumerable, d.configurable].join()"
            ),
            "true,false,true",
        );
        assert_bool(
            &format!(
                "let r = false; try {{ new Set.prototype.{name}(new Set()); }} \
                 catch (e) {{ r = e instanceof TypeError; }} r"
            ),
            true,
        );
    }
}

#[test]
fn set_methods_reject_non_set_receivers() {
    for name in NAMES {
        assert_uncaught(
            &format!("Set.prototype.{name}.call(new Map(), new Set())"),
            &format!("TypeError: Method Set.prototype.{name} called on incompatible receiver"),
        );
        assert_uncaught(
            &format!("Set.prototype.{name}.call({{}}, new Set())"),
            &format!("TypeError: Method Set.prototype.{name} called on incompatible receiver"),
        );
    }
}

// --- happy paths ----------------------------------------------------------------

#[test]
fn union_appends_new_values_in_order() {
    assert_string(
        "[...new Set([1, 2]).union(new Set([2, 3]))].join()",
        "1,2,3",
    );
    assert_string("[...new Set().union(new Set(['a']))].join()", "a");
    assert_string("const s = new Set([1]); [...s.union(s)].join()", "1");
    assert_string(
        "[...new Set([1]).union(new Map([[2, 'x'], [1, 'y']]))].join()",
        "1,2",
    );
}

#[test]
fn intersection_orders_by_the_walked_side() {
    // this.size <= other.size: walks `this` calling `has`.
    assert_string(
        "[...new Set([3, 2]).intersection(new Set([1, 2, 3]))].join()",
        "3,2",
    );
    // this.size > other.size: steps `other.keys()`.
    assert_string(
        "[...new Set([1, 2, 3]).intersection(new Set([3, 2]))].join()",
        "3,2",
    );
    assert_string("[...new Set([1]).intersection(new Set([2]))].join()", "");
}

#[test]
fn difference_and_symmetric_difference() {
    assert_string(
        "[...new Set([1, 2, 3]).difference(new Set([2]))].join()",
        "1,3",
    );
    assert_string(
        "[...new Set([1, 2]).difference(new Set([0, 1, 5, 9]))].join()",
        "2",
    );
    assert_string(
        "[...new Set([1, 2]).symmetricDifference(new Set([2, 3]))].join()",
        "1,3",
    );
    assert_string(
        "[...new Set([1, 2]).symmetricDifference(new Set([3, 3, 1]))].join()",
        "2,3",
    );
}

#[test]
fn predicates() {
    assert_bool("new Set([1, 2]).isSubsetOf(new Set([1, 2, 3]))", true);
    assert_bool("new Set([1, 4]).isSubsetOf(new Set([1, 2, 3]))", false);
    assert_bool("new Set([1, 2, 3]).isSubsetOf(new Set([1, 2]))", false);
    assert_bool("new Set([1, 2, 3]).isSupersetOf(new Set([1, 3]))", true);
    assert_bool("new Set([1, 2]).isSupersetOf(new Set([1, 5]))", false);
    assert_bool("new Set([1]).isSupersetOf(new Set([1, 2]))", false);
    assert_bool("new Set([1, 2]).isDisjointFrom(new Set([3, 4, 5]))", true);
    assert_bool("new Set([1, 2, 3]).isDisjointFrom(new Set([3]))", false);
    assert_bool("new Set([1, 2, 3]).isDisjointFrom(new Set([4]))", true);
}

#[test]
fn results_are_fresh_plain_sets() {
    assert_bool(
        "const s = new Set([1]); const r = s.union(new Set()); \
         r !== s && r instanceof Set && Object.getPrototypeOf(r) === Set.prototype",
        true,
    );
    assert_bool(
        "class S extends Set { static get [Symbol.species]() { throw 1; } } \
         const r = new S([1]).intersection(new Set([1])); \
         r.constructor === Set && !(r instanceof S)",
        true,
    );
    // An overridden `add` is not called.
    assert_string(
        "class S extends Set { add() { throw 1; } } \
         const s = new S(); Set.prototype.add.call(s, 1); \
         [...s.symmetricDifference(new Set([2]))].join()",
        "1,2",
    );
}

#[test]
fn plain_set_like_objects() {
    let like = "const like = { size: 2, has(v) { return v === 1 || v === 2; }, \
                keys() { return [1, 2].values(); } };";
    assert_string(
        &format!("{like} [...new Set([2, 3]).union(like)].join()"),
        "2,3,1",
    );
    assert_string(
        &format!("{like} [...new Set([2, 3]).intersection(like)].join()"),
        "2",
    );
    assert_string(
        &format!("{like} [...new Set([2, 3]).difference(like)].join()"),
        "3",
    );
    assert_bool(&format!("{like} new Set([1]).isSubsetOf(like)"), true);
    assert_bool(
        &format!("{like} new Set([1, 2, 3]).isSupersetOf(like)"),
        true,
    );
    // `size` may be Infinity; the `has` branch is taken.
    assert_string(
        "const like = { size: Infinity, has(v) { return v > 1; }, keys() { throw 1; } }; \
         [...new Set([1, 2, 3]).intersection(like)].join()",
        "2,3",
    );
    // An array is not set-like (its `size` is undefined).
    assert_uncaught(
        "new Set([1]).union([1])",
        "TypeError: The 'size' of the set-like argument is NaN",
    );
}

// --- GetSetRecord ---------------------------------------------------------------

#[test]
fn get_set_record_reads_in_order() {
    assert_string(
        "const log = []; \
         const like = { \
           get size() { log.push('size'); return { valueOf() { log.push('ToNumber'); return 1; } }; }, \
           get has() { log.push('has'); return () => false; }, \
           get keys() { log.push('keys'); return () => { log.push('call keys'); \
             return { get next() { log.push('next'); return () => ({ done: true }); } }; }; }, \
         }; \
         new Set([1, 2]).union(like); log.join()",
        "size,ToNumber,has,keys,call keys,next",
    );
}

#[test]
fn get_set_record_errors() {
    assert_uncaught(
        "new Set().union(1)",
        "TypeError: The set-like argument is not an object",
    );
    assert_uncaught(
        "new Set().isSubsetOf({ size: undefined, has() {}, keys() {} })",
        "TypeError: The 'size' of the set-like argument is NaN",
    );
    assert_uncaught(
        "new Set().difference({ size: 'x', has() {}, keys() {} })",
        "TypeError: The 'size' of the set-like argument is NaN",
    );
    assert_uncaught(
        "new Set().intersection({ size: -1, has() {}, keys() {} })",
        "RangeError: The 'size' of the set-like argument is negative",
    );
    assert_uncaught(
        "new Set().isDisjointFrom({ size: 1, has: 1, keys() {} })",
        "TypeError: The 'has' of the set-like argument is not a function",
    );
    assert_uncaught(
        "new Set().isSupersetOf({ size: 1, has() {}, keys: {} })",
        "TypeError: The 'keys' of the set-like argument is not a function",
    );
    assert_uncaught(
        "new Set().union({ size: 1, has() {}, keys() { return 1; } })",
        "TypeError: The result of 'keys' is not an object",
    );
    assert_uncaught(
        "new Set().union({ size: 1, has() {}, keys() { return { next: 1 }; } })",
        "TypeError: The 'next' of the keys iterator is not a function",
    );
    // `size` -0.5 truncates to -0: not negative.
    assert_string(
        "[...new Set([1]).union({ size: -0.5, has() {}, keys() { return [2].values(); } })].join()",
        "1,2",
    );
    // A NaN size throws before `has` is read; the coercion runs once.
    assert_string(
        "let calls = 0, hasRead = false, name = ''; \
         try { new Set().union({ size: { valueOf() { calls++; return NaN; } }, \
           get has() { hasRead = true; return () => {}; }, keys() {} }); } \
         catch (e) { name = e.constructor.name; } \
         [name, calls, hasRead].join()",
        "TypeError,1,false",
    );
    // A BigInt size is a TypeError (ToNumber).
    assert_uncaught(
        "new Set().union({ size: 0n, has() {}, keys() {} })",
        "TypeError: Cannot convert a BigInt value to a number",
    );
}

// --- -0 canonicalization --------------------------------------------------------

#[test]
fn values_from_other_are_canonicalized() {
    let like = "const like = { size: 1, has() { return false; }, \
                keys() { return [-0].values(); } };";
    assert_bool(
        &format!("{like} Object.is([...new Set().union(like)][0], 0)"),
        true,
    );
    assert_bool(
        &format!("{like} Object.is([...new Set([0, 1, 2]).intersection(like)][0], 0)"),
        true,
    );
    assert_bool(
        &format!("{like} Object.is([...new Set().symmetricDifference(like)][0], 0)"),
        true,
    );
    assert_string(
        &format!("{like} [...new Set([0, 1]).difference(like)].join()"),
        "1",
    );
}

// --- mutation during the walk ---------------------------------------------------

#[test]
fn intersection_sees_this_mutated_by_next() {
    assert_string(
        "const base = new Set(['a', 'b', 'c', 'd', 'e']); \
         function it() { let i = 0; const vs = ['x', 'b', 'b']; return { next() { \
           if (i === 0) { base.delete('b'); base.delete('c'); base.add('b'); base.add('d'); } \
           return { done: i >= vs.length, value: vs[i++] }; } }; } \
         const like = { size: 3, get has() { base.add('q'); return () => { throw 1; }; }, \
           keys() { return it(); } }; \
         const r = base.intersection(like); [...r].join() + '|' + [...base].join()",
        "b|a,d,e,q,b",
    );
}

#[test]
fn has_walk_sees_this_mutated_by_has() {
    // Values appended to `this` by `has` are visited; deleted ones are not.
    assert_string(
        "const s = new Set([1, 2, 3]); const seen = []; \
         const like = { size: 10, has(v) { seen.push(v); \
           if (v === 1) { s.delete(2); s.add(4); } return true; }, keys() { throw 1; } }; \
         const r = s.intersection(like); seen.join() + '|' + [...r].join()",
        "1,3,4|1,3,4",
    );
    assert_bool(
        "const s = new Set([1, 2]); let n = 0; \
         const like = { size: 10, has(v) { if (n++ < 3) s.add(v + 10); return v < 100; }, \
           keys() { throw 1; } }; s.isSubsetOf(like) && n === 5",
        true,
    );
    // `difference` walks its own copy: mutation of `this` does not change it.
    assert_string(
        "const s = new Set([1, 2, 3]); \
         const like = { size: 10, has(v) { s.clear(); return v === 2; }, keys() { throw 1; } }; \
         [...s.difference(like)].join() + '|' + s.size",
        "1,3|0",
    );
}

#[test]
fn symmetric_difference_with_repeated_values() {
    assert_string(
        "const like = { size: 1, has() { throw 1; }, \
           keys() { return [1, 3, 1, 3].values(); } }; \
         [...new Set([1, 2]).symmetricDifference(like)].join()",
        "2,3",
    );
}

// --- iterator closing -----------------------------------------------------------

#[test]
fn early_answers_close_the_keys_iterator() {
    let iter = "const iter = { a: [4, 5, 6], n: 0, closed: 0, \
                next() { const done = this.n >= this.a.length; const value = this.a[this.n]; \
                  this.n++; return { done, value }; }, \
                return() { this.closed++; return this; } }; \
                const like = { size: 3, has(v) { return iter.a.includes(v); }, \
                  keys() { return iter; } };";
    assert_string(
        &format!(
            "{iter} const r = new Set([4, 5, 6, 7]).isSupersetOf(like); \
             [r, iter.n, iter.closed].join()"
        ),
        "true,4,0",
    );
    assert_string(
        &format!(
            "{iter} const r = new Set([0, 1, 2, 3]).isSupersetOf(like); \
             [r, iter.n, iter.closed].join()"
        ),
        "false,1,1",
    );
    assert_string(
        &format!(
            "{iter} const r = new Set([0, 1, 2, 5]).isDisjointFrom(like); \
             [r, iter.n, iter.closed].join()"
        ),
        "false,2,1",
    );
    assert_string(
        &format!(
            "{iter} const r = new Set([0, 1, 2, 3]).isDisjointFrom(like); \
             [r, iter.n, iter.closed].join()"
        ),
        "true,4,0",
    );
    // A throwing `next` propagates without closing.
    assert_string(
        "let closed = 0, msg = ''; \
         const like = { size: 0, has() {}, keys() { return { \
           next() { throw new Error('boom'); }, return() { closed++; return {}; } }; } }; \
         try { new Set([1]).isSupersetOf(like); } catch (e) { msg = e.message; } \
         msg + closed",
        "boom0",
    );
}

// --- gc_stress ------------------------------------------------------------------

#[test]
fn large_union_and_intersection_survive_gc_stress() {
    assert_same_under_gc_stress(
        "const a = new Set(), b = new Set(); \
         for (let i = 0; i < 3000; i++) { a.add(i); b.add('k' + (i % 1500)); b.add(i * 2); } \
         const u = a.union(b); const n = a.intersection(b); \
         const d = a.difference(b); const x = a.symmetricDifference(b); \
         console.log(u.size, n.size, d.size, x.size, [...n].slice(0, 3).join(), \
           a.isSubsetOf(u), u.isSupersetOf(b), d.isDisjointFrom(b));",
        "6000 1500 1500 4500 0,2,4 true true true\n",
    );
}

// --- accessor gate --------------------------------------------------------------

/// A program that builds no accessor and never names `size` still reads the
/// argument's `%Set.prototype%` `size` getter through `GetSetRecord`: naming a
/// set method opens the accessor dispatch of `__get` (DESIGN.md §6.4).
#[test]
fn set_methods_without_user_accessors() {
    for (call, expected) in [
        ("[...a.union(b)].join()", "1,2,3,4"),
        ("[...a.intersection(b)].join()", "2,3"),
        ("[...a.difference(b)].join()", "1"),
        ("[...a.symmetricDifference(b)].join()", "1,4"),
        ("a.isSubsetOf(b)", "false"),
        ("a.isSupersetOf(b)", "false"),
        ("a.isDisjointFrom(b)", "false"),
    ] {
        assert_output(
            &format!("let a = new Set([1, 2, 3]), b = new Set([2, 3, 4]); console.log({call})"),
            &format!("{expected}\n"),
        );
    }
    // Through a computed key (the whole module).
    assert_output(
        "let a = new Set([1, 2]), b = new Set([2]); const m = 'uni' + 'on'; \
         console.log([...a[m](b)].join())",
        "1,2\n",
    );
}

/// A plain set-like object (data properties only) in a program without any
/// accessor.
#[test]
fn set_methods_with_plain_set_likes_without_accessors() {
    let like = "const like = { size: 2, has(v) { return v === 2 || v === 3; }, \
                keys() { return [2, 3].values(); } };";
    for (call, expected) in [
        ("[...a.union(like)].join()", "1,2,3"),
        ("[...a.intersection(like)].join()", "2,3"),
        ("[...a.difference(like)].join()", "1"),
        ("[...a.symmetricDifference(like)].join()", "1"),
        ("a.isSubsetOf(like)", "false"),
        ("a.isSupersetOf(like)", "true"),
        ("a.isDisjointFrom(like)", "false"),
    ] {
        assert_output(
            &format!("{like} let a = new Set([1, 2, 3]); console.log({call})"),
            &format!("{expected}\n"),
        );
    }
}

/// Set methods reached by a name no body mentions, in programs without any
/// accessor: the left-whole conditions open the accessor dispatch too.
#[test]
fn set_methods_reached_without_their_names() {
    assert_output(
        "const s = new Set([1, 2]), b = new Set([2, 3]); console.log([...s[\"uni\" + \"on\"](b)].join())",
        "1,2,3\n",
    );
    assert_output(
        "let a = new Set([1, 2, 3]), b = new Set([2, 3, 4]); let m = \"intersection\"; \
         console.log([...a[m](b)].join())",
        "2,3\n",
    );
    assert_output(
        "console.log([...new globalThis[\"Set\"]([1, 2]).union(new Set([3]))].join())",
        "1,2,3\n",
    );
    assert_output(
        "const S = globalThis[\"Se\" + \"t\"]; const a = new S([1, 2]); \
         const m = [\"is\", \"Subset\", \"Of\"].join(\"\"); console.log(a[m](new S([1, 2, 3])))",
        "true\n",
    );
}
