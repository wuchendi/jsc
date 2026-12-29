//! Module validity: small programs compile to modules `wasmparser` accepts,
//! both shaken and with every runtime body emitted (`full_runtime`), so a
//! stack-typing error in any helper fails here without running the module.

mod common;
use jsc_core::emit::{CompileOptions, StackGuard};

/// Programs that keep different slices of the runtime: the trivial ones every
/// program pays for, the `BigInt` paths (literal, `typeof`, `===`, `==`, a
/// `Map` key, rendering, error messages), a dynamic key (which disables
/// shaking), binary data (whose collector and renderer arms are gated),
/// the numeric operators on `BigInts` and numbers, the `BigInt` built-ins,
/// `BigInt` keys and values through a proxy or `Reflect`, the `Number`
/// wrapper constructor over a `BigInt`, and the `BigInt` gate
/// (DESIGN.md §6.10.9): every gated operator site with the gate closed, and
/// with it opened by the global object or a name only, and the
/// always-present helpers whose `BigInt` arms the closed gate drops (`Map` /
/// `Set` keys, loose `==`, `String`, `typeof`, JSON, wrappers, own-key and
/// `for-in` guards, a nullish `TypeError`).
const PROGRAMS: [&str; 26] = [
    "1",
    "console.log(1)",
    "1n",
    "console.log(1n, -12345678901234567890n, [0n], Object(2n))",
    "typeof 1n",
    "1n === 1n",
    "1n == 1",
    "new Map([[1n, 'a']]).get(1n)",
    "try { +1n } catch (e) { console.log(e.message) }",
    "const o = { a: 1 }; const k = 'a'; console.log(o[k])",
    "console.log(new ArrayBuffer(8).byteLength)",
    "const v = new DataView(new ArrayBuffer(8)); v.setFloat64(0, 1.5); console.log(v.getFloat64(0), v)",
    "let x = 2n ** 64n; x++; console.log(x / 3n, x % 3n, -x, ~x, x << 3n, x >> 3n, x & -5n, x < 2 ** 64, x > '1')",
    "let a = 1; a = -a; a++; a--; console.log(a ** 2, a >>> 1, ~a, a % 3, a - 1, a * 2, a / 2)",
    "const o = { v: 1n }; o.v **= 3n; o.v--; globalThis.g = 1n; g++; let c = 1n; (() => c++)(); console.log(o.v, g, c)",
    "console.log(BigInt('0x1F').toString(36), BigInt.asIntN(8, 255n), BigInt.asUintN(65, -1n), Number(2n))",
    "try { new BigInt(1) } catch (e) { console.log(e.message, BigInt(1.5)) }",
    "const p = new Proxy({}, {}); p[1n] = 2n; console.log(p[1n], typeof p, delete p[1n])",
    "const o = { n: 1 }; let c = 3; (() => c++)(); o.n++; --o['n']; o.n **= 2; let a = -o.n; a = ~a; \
     a = a ** 2 - '2' * 3 / 4 % 5; a = (a & 1) | (a ^ 2) << 1 >> 1 >>> 0; \
     class K { #p = 1; inc() { return this.#p++; } } function* g() { let i = 0; i++; yield i; } \
     console.log(a < '3', a >= 1, a + 'x', typeof a, !!a, a === 1, Number('4'), c, new K().inc(), [...g()])",
    "class A { get x() { return 1; } set x(v) {} } \
     class B extends A { m() { super.x++; return --super.x; } } \
     let x = 1; x--; console.log(new B().m(), x > 0, 1 / 0, -0 === 0, typeof x)",
    "const k = 'Big' + 'Int'; const B = globalThis[k]; let x = B(5); x++; \
     console.log(-x, ~x, x ** 2n, x < 7, typeof x, !!x, x === 6n, Number(x))",
    "let k = \"Big\" + \"Int\"; let x = globalThis[k](5); console.log(x * x, x > 2)",
    "const o = { BigInt: 1 }; let a = 1; a++; console.log(-a, ~a, a ** 2, a < 3, o.BigInt)",
    "try { Reflect.get(1n, 'x') } catch (e) { console.log(e instanceof TypeError) } \
     console.log(Reflect.ownKeys(Object(2n)).length, Reflect.has({ 1: 0 }, 1n)); \
     console.log(Number(2n), new Number(3n).valueOf(), typeof new Number(1n))",
    "const m = new Map([[1, 'a'], [-0, 'b']]); const s = new Set([NaN]); \
     console.log(m.get(0), s.has(NaN), m, s, 1 == '1', null == undefined, ({}) == '[object Object]', \
     String(1.5), String(null), typeof s, `${[1, 2]}`)",
    "const o = { a: 1, b: [2] }; delete o.b; for (const k in o) console.log(k, Object.hasOwn(o, k)); \
     console.log(JSON.stringify({ x: [1, 'y', null] }), Object.keys('ab'), Object(1) instanceof Number, \
     'x'.length, (1).toFixed(1)); try { const n = null; n.p; } catch (e) { console.log(e.message) }",
];

fn validate(src: &str, full_runtime: bool, gc_stress: u32) {
    // `compile_with` fails the test on an invalid module.
    let compiled = common::compile_with(
        src,
        CompileOptions {
            print_completion: true,
            gc_stress,
            stack_guard: StackGuard::Runner,
            full_runtime,
        },
    );
    assert!(
        compiled.is_ok(),
        "`{src}` failed to compile: {:?}",
        compiled.err()
    );
}

#[test]
fn shaken_modules_validate() {
    for src in PROGRAMS {
        validate(src, false, 0);
    }
}

#[test]
fn full_runtime_modules_validate() {
    for src in PROGRAMS {
        validate(src, true, 0);
        validate(src, true, 1);
    }
}

/// Programs that keep the `Set.prototype` set methods: a dynamic key (the
/// whole module), alone and with each method called by name, each method by name, and the methods reached through a
/// computed key.
const SET_METHOD_PROGRAMS: [&str; 4] = [
    "let o = {}; let k = \"a\" + \"b\"; o[k] = 1; console.log(o.ab)",
    "let o = {}; let k = \"a\" + \"b\"; o[k] = 1; const a = new Set([1, -0]), b = new Set([0, 2]); \
     console.log(o.ab, a.union(b), a.intersection(b), a.difference(b), a.symmetricDifference(b), \
       a.isSubsetOf(b), a.isSupersetOf(b), a.isDisjointFrom(b))",
    "const a = new Set([1, 2, 3]), b = new Set([2, 3, 4]); \
     const like = { size: 1, has(v) { return v === 2; }, keys() { return [2].values(); } }; \
     console.log(a.union(b), a.intersection(b), a.difference(b), a.symmetricDifference(b), \
       a.isSubsetOf(b), a.isSupersetOf(like), a.isDisjointFrom(b), a.intersection(like))",
    "const s = new Set([1, 2]); const o = new Set([2]); \
     for (const m of ['union', 'intersection', 'difference', 'symmetricDifference', \
       'isSubsetOf', 'isSupersetOf', 'isDisjointFrom']) console.log(m, s[m](o))",
];

#[test]
fn set_method_modules_validate() {
    for src in SET_METHOD_PROGRAMS {
        validate(src, false, 0);
        validate(src, true, 0);
        validate(src, true, 1);
    }
}

/// Programs that keep `Promise.try`, `Promise.allKeyed`,
/// `Promise.allSettledKeyed` and `Error.isError`: a dynamic key (the whole
/// module) with each called by name, and each called by name alone.
const PROMISE_KEYED_PROGRAMS: [&str; 2] = [
    "let o = {}; let k = \"a\" + \"b\"; o[k] = 1; \
     Promise.try((a, b) => a + b, 1, 2).then((v) => console.log(v)); \
     Promise.try(() => { throw 1; }).catch((e) => console.log(e)); \
     Promise.allKeyed({ x: 1, y: Promise.resolve(2) }).then((r) => console.log(r.x + r.y)); \
     Promise.allSettledKeyed({ x: Promise.reject(3) }).then((r) => console.log(r.x.status)); \
     Promise.allKeyed(1).catch((e) => console.log(e instanceof TypeError)); \
     console.log(o.ab, Error.isError(new TypeError()), Error.isError({}))",
    "Promise.try(() => 1); Promise.allKeyed({ a: 1 }); Promise.allSettledKeyed({ a: 1 }); \
     console.log(Error.isError(new Error()))",
];

#[test]
fn promise_keyed_try_is_error_modules_validate() {
    for src in PROMISE_KEYED_PROGRAMS {
        validate(src, false, 0);
        validate(src, true, 0);
        validate(src, true, 1);
    }
}

/// Programs that keep `Iterator.concat` / `zip` / `zipKeyed`: a dynamic key
/// (the whole module), direct calls of all three with every mode and a
/// `return()`, and the statics reached through a computed key.
const ITERATOR_ZIP_PROGRAMS: [&str; 3] = [
    "let o = {}; let k = \"a\" + \"b\"; o[k] = 1; console.log(o.ab)",
    "const c = Iterator.concat([1], new Set([2])); console.log(c.next().value, c.return().done); \
     console.log([...Iterator.zip([[1, 2], [3]])], [...Iterator.zip([[1], [2, 3]], { mode: 'longest', padding: [0, 9] })]); \
     try { [...Iterator.zip([[1], []], { mode: 'strict' })] } catch (e) { console.log(e instanceof TypeError) } \
     const z = Iterator.zipKeyed({ a: [1, 2], b: [3] }, { mode: 'longest', padding: { b: 0 } }); \
     console.log(JSON.stringify([...z]), Iterator.zip([[1]]).return().done)",
    "for (const m of ['concat', 'zip', 'zipKeyed']) { \
       const it = m === 'zipKeyed' ? Iterator[m]({ x: [1] }) : m === 'zip' ? Iterator[m]([[1]]) : Iterator[m]([1]); \
       console.log(m, JSON.stringify(it.next())) }",
];

#[test]
fn iterator_zip_modules_validate() {
    for src in ITERATOR_ZIP_PROGRAMS {
        validate(src, false, 0);
        validate(src, true, 0);
        validate(src, true, 1);
    }
}

/// Programs that keep `Iterator.prototype.chunks` / `windows` / `includes`
/// / `join` (and the `take` / `drop` limit checks): a dynamic key (the
/// whole module, which keeps every body), each method called by name on its
/// own (both `windows` undersized modes, `includes` with and without
/// `skippedElements`, `join` with and without a separator), all of them
/// together covering every path including `return()`, and the methods
/// reached through a computed key.
const ITERATOR_CHUNKING_PROGRAMS: [&str; 8] = [
    "let o = {}; let k = \"a\"; o[k] = 1; console.log(o.a)",
    "const c = [1, 2, 3].values().chunks(2); console.log(c.next().value, c.next().value, c.return().done)",
    "console.log([...[1, 2, 3].values().windows(2)], [...[1, 2].values().windows(2, 'only-full')], \
     [...[1].values().windows(3, 'allow-partial')])",
    "console.log([1, 2].values().includes(2), [1, NaN].values().includes(NaN, 1), \
     [1].values().includes(1, Infinity))",
    "console.log([1, null, 2].values().join(), [1, 2].values().join('-'))",
    "console.log([...[1, 2, 3].values().chunks(2)], [...[1, 2, 3].values().windows(2)]); \
     console.log([...[1].values().windows(3, 'allow-partial')], [1, 2].values().chunks(1).return().done); \
     const c = [1, 2, 3].values().chunks(2); c.next(); c.next(); console.log(c.return().done); \
     try { [].values().windows(1, 'bad') } catch (e) { console.log(e instanceof TypeError) } \
     try { [].values().chunks(0) } catch (e) { console.log(e instanceof RangeError) } \
     try { [].values().take(2 ** 53) } catch (e) { console.log(e instanceof RangeError) } \
     console.log([1, NaN].values().includes(NaN, 1), [1].values().includes(1), [1].values().join('-'), [null, 2].values().join()); \
     try { [].values().includes(0, 0.5) } catch (e) { console.log(e instanceof TypeError) }",
    "for (const m of ['chunks', 'windows', 'includes', 'join']) { \
       const it = [1, 2].values(); const r = it[m](1); \
       console.log(m, typeof r === 'object' ? JSON.stringify(r.next()) : r) }",
    "const m = ['includes', 'join'][[1].length - 1]; console.log([1, 2].values()[m](2))",
];

#[test]
fn iterator_chunking_modules_validate() {
    for src in ITERATOR_CHUNKING_PROGRAMS {
        validate(src, false, 0);
        validate(src, true, 0);
        validate(src, true, 1);
    }
}

/// Programs that keep `JSON.rawJSON` / `isRawJSON` (and the raw JSON arm of
/// `__json_rep`), the `getOrInsert` / `getOrInsertComputed` methods of `Map`
/// and `WeakMap`, and `Object.groupBy` / `Map.groupBy`: a dynamic key (the
/// whole module) with each called by name, each called by name alone, and
/// `JSON.stringify` with the raw JSON gate closed.
const RAW_JSON_UPSERT_GROUP_BY_PROGRAMS: [&str; 3] = [
    "let o = {}; let k = \"a\" + \"b\"; o[k] = 1; const w = new WeakMap(); const m = new Map(); const x = {}; \
     console.log(o.ab, JSON.stringify([JSON.rawJSON('1'), { a: JSON.rawJSON(2) }, new Number(3), new String('s')]), \
       JSON.isRawJSON(JSON.rawJSON(null)), m.getOrInsert(-0, 1), m.getOrInsertComputed('k', (q) => q), \
       w.getOrInsert(x, 2), w.getOrInsertComputed({}, () => 3), Object.groupBy([1, 2, 3], (v) => v % 2), \
       Map.groupBy('abc', (c, i) => i > 0), new Set([-0]))",
    "const w = new WeakMap(); const m = new Map(); \
     console.log(JSON.stringify({ r: JSON.rawJSON('\"x\"') }, null, 2), JSON.isRawJSON({}), \
       m.getOrInsert(1, 2), m.getOrInsertComputed(2, () => 3), w.getOrInsert({}, 4), \
       w.getOrInsertComputed({}, () => 5), Object.groupBy([1], () => 'a').a, Map.groupBy([1], () => 0).size)",
    "console.log(JSON.stringify([new Number(1), new String('a'), { b: [true] }]), JSON.parse('\"a\"'))",
];

#[test]
fn raw_json_upsert_group_by_modules_validate() {
    for src in RAW_JSON_UPSERT_GROUP_BY_PROGRAMS {
        validate(src, false, 0);
        validate(src, true, 0);
        validate(src, true, 1);
    }
}

/// Programs that keep `%IteratorHelperPrototype%`'s `next` / `return` with
/// the concat / zip and chunking name gates closed (DESIGN.md §6.4), whose
/// arms are then left out, and with only one of the two open.
const HELPER_ARM_PROGRAMS: [&str; 3] = [
    "const it = [1, 2, 3].values().map((x) => x * 2).flatMap((x) => [x]).drop(1).take(1); \
     console.log(it.next().value, it.return().done, it.next().done)",
    "const it = Iterator.zip([[1, 2]]).map((x) => x[0]); console.log(it.next().value, it.return().done)",
    "const it = [1, 2, 3].values().chunks(2).filter(() => true); console.log(it.next().value, it.return().done)",
];

#[test]
fn iterator_helper_arm_modules_validate() {
    for src in HELPER_ARM_PROGRAMS {
        validate(src, false, 0);
        validate(src, true, 0);
        validate(src, true, 1);
    }
}
