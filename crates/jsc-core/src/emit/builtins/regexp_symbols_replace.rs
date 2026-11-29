//! `RegExp.prototype[@@replace]` and `RegExp.prototype[@@split]`
//! (design/regexp.md §6.5; ES2025 §22.2.6.11, §22.2.6.14): generic over any
//! object `this`, every match through `RegExpExec` (`__rx_exec_generic`),
//! a replacement template through the `GetSubstitution` the String
//! `replace` / `replaceAll` share ([`super::string::emit_substitution`]).

use super::function::call_with_array;
use super::regexp::throw_keyed;
use super::string::{
    Captures, Str, Substitution, append, emit_append_units, emit_substitution, emit_substring,
    emit_to_uint, to_string,
};
#[allow(clippy::wildcard_imports)]
use super::*;
use crate::emit::realm::RegExpOp;

/// The `TypeError` of `ToObject(null)` on a match result's `groups`.
const NULLISH_TO_OBJECT: CalleeErrorText<'static> = [
    "Cannot convert undefined or null to object",
    "TypeError: Cannot convert undefined or null to object",
];

/// The `TypeError` of `SpeciesConstructor` over a non-object `constructor`.
const CTOR_NOT_OBJECT: CalleeErrorText<'static> = [
    "object.constructor is not an object",
    "TypeError: object.constructor is not an object",
];

/// The `TypeError` of `SpeciesConstructor` over a non-constructor
/// `@@species` (also the `Construct` callee text).
const SPECIES_NOT_CTOR: CalleeErrorText<'static> = [
    "object.constructor[Symbol.species] is not a constructor",
    "TypeError: object.constructor[Symbol.species] is not a constructor",
];

/// The callee name of the `@@split` `Construct`: the text of the promise
/// `SpeciesConstructor` `Construct`, whose IR fragment the static-string
/// scan always walks, so this one needs none.
const SPECIES_CALLEE: &str = "object.constructor[Symbol.species]";

/// `2^53 - 1`, the `ToLength` bound.
const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

/// Every static string the two bodies look up (interned only in a program
/// that can create a `RegExp`, with the rest of `builtins::regexp_strings`).
pub(super) fn strings() -> impl Iterator<Item = &'static str> {
    [NULLISH_TO_OBJECT, CTOR_NOT_OBJECT, SPECIES_NOT_CTOR]
        .into_iter()
        .flatten()
        .chain([
            RegExpOp::Replace.name(),
            RegExpOp::Split.name(),
            "",
            "y",
            "flags",
            "lastIndex",
            "index",
            "groups",
            "constructor",
        ])
}

/// Box the i32 block base on the stack as a heap jsval.
fn box_heap(function: &mut FnBuilder<'_>) {
    wasm!(function; I64ExtendI32U, I64Const(HEAP_BITS), I64Or);
}

/// A fresh jsval local.
fn jsval(function: &mut FnBuilder<'_>) -> u32 {
    function.local(LocalClass::Jsval)
}

/// A fresh rooted i32 block-base local.
fn base(function: &mut FnBuilder<'_>) -> u32 {
    function.local(LocalClass::Base)
}

/// A fresh raw i32 local.
fn int(function: &mut FnBuilder<'_>) -> u32 {
    function.local(LocalClass::Raw(ValType::I32))
}

/// Fresh [`Str`] views (the base rooted).
fn views(function: &mut FnBuilder<'_>) -> Str {
    Str {
        p: base(function),
        w: int(function),
        n: int(function),
    }
}

/// i64 `rx` = `this`, which must be an object, else the `TypeError` of
/// method `op`.
fn this_object(
    function: &mut FnBuilder<'_>,
    rx: u32,
    op: RegExpOp,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    wasm!(function; GlobalGet(THIS_GLOBAL), LocalSet(rx));
    emit_is_object(function, rx);
    wasm!(function; I32Eqz, If(BlockType::Empty));
    throw_keyed(
        function,
        rx,
        op.name(),
        PROP_THROW_RX_METHOD,
        strings,
        helpers,
    );
    wasm!(function; End);
}

/// i64 `out` = `Get(obj, key)` of the static string `key`; a throw returns.
fn get(
    function: &mut FnBuilder<'_>,
    obj: u32,
    key: &str,
    out: u32,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    wasm!(function;
        LocalGet(obj), I32Const(static_key(strings, key)), Call(helpers.get), LocalSet(out),
    );
    return_if_pending(function);
}

/// i64 `out` = `Get(obj, ToString(index))` of the index `index` pushes; a
/// throw returns.
fn get_index(
    function: &mut FnBuilder<'_>,
    obj: u32,
    index: impl FnOnce(&mut FnBuilder<'_>),
    out: u32,
    helpers: Helpers<'_>,
) {
    wasm!(function; LocalGet(obj));
    index(function);
    wasm!(function;
        F64ConvertI32U, I64ReinterpretF64, I32Const(0), Call(helpers.to_key),
        Call(helpers.get), LocalSet(out),
    );
    return_if_pending(function);
}

/// `Set(obj, "lastIndex", n, true)` of the number `value` pushes (an f64);
/// a throw returns.
fn set_last_index(
    function: &mut FnBuilder<'_>,
    obj: u32,
    value: impl FnOnce(&mut FnBuilder<'_>),
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    wasm!(function; LocalGet(obj), I32Const(static_key(strings, "lastIndex")));
    value(function);
    wasm!(function; I64ReinterpretF64, Call(helpers.set));
    return_if_pending(function);
}

/// f64 `out` = `ToNumber` of the jsval in i64 `v` (clobbered) truncated,
/// `NaN` and every value `<= 0` as `0`, at most what `cap` pushes (an f64):
/// `ToLength` with `cap` `2^53 - 1`, a clamped `ToIntegerOrInfinity`
/// otherwise. A throw returns.
fn to_clamped(
    function: &mut FnBuilder<'_>,
    v: u32,
    out: u32,
    cap: impl FnOnce(&mut FnBuilder<'_>),
    helpers: Helpers<'_>,
) {
    wasm!(function; LocalGet(v), Call(helpers.to_number), LocalSet(v));
    return_if_pending(function);
    wasm!(function;
        LocalGet(v), F64ReinterpretI64, F64Trunc, LocalTee(out),
        LocalGet(out), F64Eq, LocalGet(out), F64Const(Ieee64::from(0.0)), F64Gt, I32And,
        If(BlockType::Result(ValType::F64)), LocalGet(out),
    );
    cap(function);
    wasm!(function; F64Min, Else, F64Const(Ieee64::from(0.0)), End, LocalSet(out));
}

/// i32 `out` = `max(ToLength(Get(obj, "length")) - 1, 0)`, the number of
/// captures of a match result (saturated to the i32 range; `v` i64
/// scratch, `f` f64 scratch). A throw returns.
fn capture_count(
    function: &mut FnBuilder<'_>,
    obj: u32,
    [v, f, out]: [u32; 3],
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    get(function, obj, INDEX_LENGTH_KEY, v, strings, helpers);
    to_clamped(
        function,
        v,
        f,
        |f| wasm!(f; F64Const(Ieee64::from(MAX_SAFE_INTEGER))),
        helpers,
    );
    wasm!(function;
        LocalGet(f), F64Const(Ieee64::from(1.0)), F64Sub, F64Const(Ieee64::from(0.0)), F64Max,
        I32TruncSatF64U, LocalSet(out),
    );
}

/// The flags string `ToString(Get(rx, "flags"))` into the views `flags`
/// (its jsval in i64 `v`); a throw returns.
fn read_flags(
    function: &mut FnBuilder<'_>,
    rx: u32,
    v: u32,
    flags: Str,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    get(function, rx, "flags", v, strings, helpers);
    to_string(function, v, helpers);
    flags.open(function, v);
}

/// i32 `out` = whether `flags` holds a unit in `units` (`i` i32 scratch).
fn contains(function: &mut FnBuilder<'_>, flags: Str, units: &[u8], i: u32, out: u32) {
    wasm!(function;
        I32Const(0), LocalSet(out), I32Const(0), LocalSet(i),
        Block(BlockType::Empty), Loop(BlockType::Empty),
        LocalGet(i), LocalGet(flags.n), I32GeU, BrIf(1),
    );
    flags.unit_at(function, i);
    wasm!(function; LocalSet(out), I32Const(0));
    for &unit in units {
        wasm!(function; LocalGet(out), I32Const(i32::from(unit)), I32Eq, I32Or);
    }
    wasm!(function;
        LocalTee(out), BrIf(1),
        LocalGet(i), I32Const(1), I32Add, LocalSet(i),
        Br(0),
        End, End,
    );
}

/// i32 `q` = `AdvanceStringIndex(S, q, unicode)` over the views `s`: one
/// unit, two at a surrogate pair when the i32 `unicode` is set.
fn advance(function: &mut FnBuilder<'_>, s: Str, q: u32, unicode: u32) {
    wasm!(function;
        LocalGet(unicode), LocalGet(s.w), I32And,
        If(BlockType::Result(ValType::I32)),
    );
    emit_surrogate_pair_at(function, s.p, q, s.n);
    wasm!(function;
        Else, I32Const(0), End,
        I32Const(1), I32Add, LocalGet(q), I32Add, LocalSet(q),
    );
}

/// Emit the body of `RegExp.prototype[@@replace]` or `[@@split]`.
pub(super) fn emit(
    op: RegExpOp,
    function: &mut FnBuilder<'_>,
    frame: Frame,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    if op == RegExpOp::Split {
        emit_split(function, frame, strings, helpers);
    } else {
        emit_replace(function, frame, strings, helpers);
    }
}

/// The locals of [`emit_replace`].
#[derive(Clone, Copy)]
struct Replace {
    rx: u32,
    sv: u32,
    rv: u32,
    v: u32,
    results: u32,
    result: u32,
    acc: u32,
    repl: u32,
    caps: u32,
    named: u32,
    matched: u32,
    undef: u32,
    s: Str,
    m: Str,
    flags: Str,
    template: Str,
    args: u32,
    functional: u32,
    global: u32,
    unicode: u32,
    i: u32,
    n: u32,
    argn: u32,
    count: u32,
    j: u32,
    pos: u32,
    end: u32,
    next: u32,
    q: u32,
    cursor: [u32; 3],
    tmp: [u32; 3],
    index: u32,
    span: u32,
    f: u32,
}

impl Replace {
    fn declare(function: &mut FnBuilder<'_>) -> Self {
        Self {
            rx: jsval(function),
            sv: jsval(function),
            rv: jsval(function),
            v: jsval(function),
            results: jsval(function),
            result: jsval(function),
            acc: jsval(function),
            repl: jsval(function),
            caps: jsval(function),
            named: jsval(function),
            matched: jsval(function),
            undef: jsval(function),
            s: views(function),
            m: views(function),
            flags: views(function),
            template: views(function),
            args: base(function),
            functional: int(function),
            global: int(function),
            unicode: int(function),
            i: int(function),
            n: int(function),
            argn: int(function),
            count: int(function),
            j: int(function),
            pos: int(function),
            end: int(function),
            next: int(function),
            q: int(function),
            cursor: [int(function), int(function), int(function)],
            tmp: [int(function), int(function), int(function)],
            index: int(function),
            span: int(function),
            f: function.local(LocalClass::Raw(ValType::F64)),
        }
    }
}

/// `RegExp.prototype[@@replace](string, replaceValue)` (§22.2.6.11): `S =
/// ToString(string)`; a non-callable `replaceValue` is `ToString`ed; `flags
/// = ToString(Get(rx, "flags"))`; with `g` (`lastIndex` reset to `0`) every
/// `RegExpExec` result is collected (an empty match advances `lastIndex`
/// by `AdvanceStringIndex`), else the first. Each result's `length`, `0`,
/// `index`, captures and `groups` are read in that order; the replacement
/// is the callable's `ToString`ed result over `(matched, ...captures,
/// position, S[, groups])`, else `GetSubstitution`; results before the
/// previous match's end are skipped.
fn emit_replace(
    function: &mut FnBuilder<'_>,
    frame: Frame,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    let l = Replace::declare(function);
    frame.arg(function, 0);
    wasm!(function; LocalSet(l.sv));
    frame.arg(function, 1);
    wasm!(function; LocalSet(l.rv));
    this_object(function, l.rx, RegExpOp::Replace, strings, helpers);
    to_string(function, l.sv, helpers);
    l.s.open(function, l.sv);
    emit_is_function(function, l.rv, helpers);
    wasm!(function; LocalTee(l.functional), I32Eqz, If(BlockType::Empty));
    to_string(function, l.rv, helpers);
    wasm!(function; End);
    read_flags(function, l.rx, l.v, l.flags, strings, helpers);
    contains(function, l.flags, b"g", l.i, l.global);
    wasm!(function; LocalGet(l.global), If(BlockType::Empty));
    contains(function, l.flags, b"uv", l.i, l.unicode);
    set_last_index(
        function,
        l.rx,
        |f| wasm!(f; F64Const(Ieee64::from(0.0))),
        strings,
        helpers,
    );
    wasm!(function; End);
    collect_results(function, l, strings, helpers);
    push_str(function, strings, "");
    wasm!(function;
        LocalSet(l.acc),
        I32Const(0), LocalSet(l.next),
        I32Const(0), LocalSet(l.i),
        LocalGet(l.results), I32WrapI64,
        I32Load(MemArg { offset: ARRAY_LEN_OFFSET, align: 2, memory_index: 0 }),
        LocalSet(l.n),
    );
    count_loop(function, l.i, l.n, |function| {
        wasm!(function; LocalGet(l.results), I32WrapI64);
        emit_array_elems(function);
        wasm!(function;
            LocalGet(l.i), I32Const(3), I32Shl, I32Add, I64Load(elem_slot(0)), LocalSet(l.result),
        );
        read_result(function, l, strings, helpers);
        replacement(function, frame, l, strings, helpers);
        wasm!(function; LocalGet(l.pos), LocalGet(l.next), I32GeU, If(BlockType::Empty));
        emit_append_units(
            function,
            helpers,
            l.acc,
            l.s,
            |f| wasm!(f; LocalGet(l.next)),
            |f| wasm!(f; LocalGet(l.pos), LocalGet(l.next), I32Sub),
            l.tmp,
        );
        append(function, l.acc, l.repl, helpers);
        wasm!(function;
            LocalGet(l.pos), LocalGet(l.m.n), I32Add, LocalSet(l.next),
            End,
        );
    });
    wasm!(function; LocalGet(l.next), LocalGet(l.s.n), I32LtU, If(BlockType::Empty));
    emit_append_units(
        function,
        helpers,
        l.acc,
        l.s,
        |f| wasm!(f; LocalGet(l.next)),
        |f| wasm!(f; LocalGet(l.s.n), LocalGet(l.next), I32Sub),
        l.tmp,
    );
    wasm!(function; End, LocalGet(l.acc));
}

/// The `RegExpExec` results of [`emit_replace`] into the fresh array in
/// `l.results`: one without `g`; with `g` until `null`, an empty match
/// setting `lastIndex` to `AdvanceStringIndex(S, ToLength(lastIndex),
/// fullUnicode)`.
fn collect_results(
    function: &mut FnBuilder<'_>,
    l: Replace,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    wasm!(function; I32Const(0), Call(helpers.new_array()));
    box_heap(function);
    wasm!(function; LocalSet(l.results));
    return_if_pending(function);
    wasm!(function;
        Block(BlockType::Empty), Loop(BlockType::Empty),
        LocalGet(l.rx), LocalGet(l.sv), Call(helpers.rx_exec_generic()), LocalSet(l.result),
    );
    return_if_pending(function);
    wasm!(function;
        LocalGet(l.result), I64Const(NULL_BITS), I64Eq, BrIf(1),
        LocalGet(l.results), I32WrapI64, LocalGet(l.result), Call(helpers.array_push), Drop,
    );
    return_if_pending(function);
    wasm!(function; LocalGet(l.global), I32Eqz, BrIf(1));
    get_index(function, l.result, |f| wasm!(f; I32Const(0)), l.v, helpers);
    to_string(function, l.v, helpers);
    wasm!(function;
        LocalGet(l.v), I32WrapI64,
        I32Load(MemArg { offset: u64::from(abi::STR_LEN_OFFSET), align: 2, memory_index: 0 }),
        I32Eqz, If(BlockType::Empty),
    );
    get(function, l.rx, "lastIndex", l.v, strings, helpers);
    to_clamped(
        function,
        l.v,
        l.f,
        |f| wasm!(f; F64Const(Ieee64::from(MAX_SAFE_INTEGER))),
        helpers,
    );
    set_last_index(
        function,
        l.rx,
        |f| {
            wasm!(f;
                LocalGet(l.f), F64Const(Ieee64::from(1.0)), F64Add,
                LocalGet(l.unicode), LocalGet(l.s.w), I32And,
                LocalGet(l.f), F64Const(Ieee64::from(1.0)), F64Add,
                LocalGet(l.s.n), F64ConvertI32U, F64Lt, I32And,
                If(BlockType::Result(ValType::F64)),
                LocalGet(l.f), I32TruncSatF64U, LocalSet(l.q),
            );
            emit_surrogate_pair_at(f, l.s.p, l.q, l.s.n);
            wasm!(f; F64ConvertI32U, Else, F64Const(Ieee64::from(0.0)), End, F64Add);
        },
        strings,
        helpers,
    );
    wasm!(function; End, Br(0), End, End);
}

/// Read the match result in `l.result` (§22.2.6.11 step 14): `l.count` =
/// the number of captures, `l.matched` (views `l.m`) = `ToString(result[0])`,
/// `l.pos` = the clamped `ToIntegerOrInfinity(result.index)`, `l.end` = the
/// match end within `S`, `l.caps` = the captures (`ToString`ed unless
/// `undefined`), `l.named` = `result.groups`. A throw returns.
fn read_result(
    function: &mut FnBuilder<'_>,
    l: Replace,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    capture_count(function, l.result, [l.v, l.f, l.count], strings, helpers);
    get_index(
        function,
        l.result,
        |f| wasm!(f; I32Const(0)),
        l.matched,
        helpers,
    );
    to_string(function, l.matched, helpers);
    l.m.open(function, l.matched);
    get(function, l.result, "index", l.v, strings, helpers);
    to_clamped(
        function,
        l.v,
        l.f,
        |f| wasm!(f; LocalGet(l.s.n), F64ConvertI32U),
        helpers,
    );
    wasm!(function;
        LocalGet(l.f), I32TruncSatF64U, LocalTee(l.pos), LocalGet(l.m.n), I32Add, LocalSet(l.end),
        LocalGet(l.end), LocalGet(l.s.n), LocalGet(l.end), LocalGet(l.s.n), I32LtU, Select,
        LocalSet(l.end),
        LocalGet(l.count), Call(helpers.new_array()),
    );
    box_heap(function);
    wasm!(function; LocalSet(l.caps));
    return_if_pending(function);
    wasm!(function; I32Const(0), LocalSet(l.j));
    count_loop(function, l.j, l.count, |function| {
        get_index(
            function,
            l.result,
            |f| wasm!(f; LocalGet(l.j), I32Const(1), I32Add),
            l.v,
            helpers,
        );
        wasm!(function; LocalGet(l.v), I64Const(UNDEFINED_BITS), I64Ne, If(BlockType::Empty));
        to_string(function, l.v, helpers);
        wasm!(function; End, LocalGet(l.caps), I32WrapI64);
        emit_array_elems(function);
        wasm!(function;
            LocalGet(l.j), I32Const(3), I32Shl, I32Add, LocalGet(l.v), I64Store(elem_slot(0)),
        );
    });
    get(function, l.result, "groups", l.named, strings, helpers);
}

/// `l.repl` = the replacement of the result [`read_result`] read: the
/// callable `replaceValue`'s `ToString`ed result over `(matched,
/// ...captures, position, S[, namedCaptures])` with `this` `undefined`;
/// else `GetSubstitution` with `ToObject(namedCaptures)` unless
/// `undefined`. A throw returns.
fn replacement(
    function: &mut FnBuilder<'_>,
    frame: Frame,
    l: Replace,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    let store = |function: &mut FnBuilder<'_>, at: &dyn Fn(&mut FnBuilder<'_>), value: u32| {
        wasm!(function; LocalGet(l.args));
        emit_array_elems(function);
        at(function);
        wasm!(function; I32Const(3), I32Shl, I32Add, LocalGet(value), I64Store(elem_slot(0)));
    };
    wasm!(function;
        LocalGet(l.functional), If(BlockType::Empty),
        LocalGet(l.count), I32Const(3), I32Add,
        LocalGet(l.named), I64Const(UNDEFINED_BITS), I64Ne, I32Add, LocalTee(l.argn),
        Call(helpers.new_array()), LocalSet(l.args),
    );
    return_if_pending(function);
    store(function, &|f| wasm!(f; I32Const(0)), l.matched);
    wasm!(function; I32Const(0), LocalSet(l.j));
    count_loop(function, l.j, l.count, |function| {
        wasm!(function; LocalGet(l.caps), I32WrapI64);
        emit_array_elems(function);
        wasm!(function;
            LocalGet(l.j), I32Const(3), I32Shl, I32Add, I64Load(elem_slot(0)), LocalSet(l.v),
        );
        store(
            function,
            &|f| wasm!(f; LocalGet(l.j), I32Const(1), I32Add),
            l.v,
        );
    });
    wasm!(function; LocalGet(l.pos), F64ConvertI32U, I64ReinterpretF64, LocalSet(l.v));
    store(
        function,
        &|f| wasm!(f; LocalGet(l.count), I32Const(1), I32Add),
        l.v,
    );
    store(
        function,
        &|f| wasm!(f; LocalGet(l.count), I32Const(2), I32Add),
        l.sv,
    );
    wasm!(function; LocalGet(l.named), I64Const(UNDEFINED_BITS), I64Ne, If(BlockType::Empty));
    store(
        function,
        &|f| wasm!(f; LocalGet(l.count), I32Const(3), I32Add),
        l.named,
    );
    wasm!(function; End, I64Const(UNDEFINED_BITS), LocalSet(l.undef));
    call_with_array(function, l.rv, l.undef, l.args, l.argn, helpers);
    wasm!(function; LocalSet(l.repl));
    return_if_pending(function);
    to_string(function, l.repl, helpers);
    wasm!(function;
        Else,
        LocalGet(l.named), I64Const(UNDEFINED_BITS), I64Ne, If(BlockType::Empty),
        LocalGet(l.named), I64Const(NULL_BITS), I64Eq, If(BlockType::Empty),
    );
    throw_type_error(function, frame, NULLISH_TO_OBJECT, strings, helpers);
    wasm!(function;
        End,
        LocalGet(l.named), Call(helpers.to_object()), LocalSet(l.named),
        End,
    );
    push_str(function, strings, "");
    wasm!(function; LocalSet(l.repl));
    let sub = Substitution {
        acc: l.repl,
        s: l.s,
        matched: l.m.p,
        pos: l.pos,
        end: l.end,
        template: l.template,
        template_value: l.rv,
        cursor: l.cursor,
        tmp: l.tmp,
        captures: Some(Captures {
            list: l.caps,
            count: l.count,
            named: l.named,
            v: l.v,
            index: l.index,
            span: l.span,
        }),
    };
    emit_substitution(function, sub, helpers);
    wasm!(function; End);
}

/// `Construct(c, «rx, flags»)` for the constructor in i64 `c`; with fewer
/// than two positional slots the arguments go in a spread argument array.
fn construct(frame: Frame, c: u32, args: [u32; 2]) -> IrNode {
    let args: Vec<IrNode> = args.iter().map(|&a| IrNode::Local(a)).collect();
    let (args, spread) = if frame.k < 2 {
        let spread = IrNode::ArraySpread(args.into_iter().map(SpreadElem::Item).collect());
        (Vec::new(), Some(Box::new(spread)))
    } else {
        (args, None)
    };
    IrNode::Construct {
        callee: Box::new(IrNode::Local(c)),
        args,
        spread,
        callee_local: frame.z64(2),
        this_local: frame.z64(3),
        reserve: 0,
        not_constructor: CalleeError::not_a_constructor(SPECIES_CALLEE),
        new_target: None,
    }
}

/// `SpeciesConstructor(o, %RegExp%)` of the object in i64 `o` into i64
/// `c`: `C = Get(o, "constructor")`; `undefined` is the default, a
/// non-object throws, else `S = Get(C, @@species)`: `null` / `undefined` is
/// the default, a constructor is the result, anything else throws.
fn species_constructor(
    function: &mut FnBuilder<'_>,
    frame: Frame,
    o: u32,
    c: u32,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    let default = intrinsic_bits(Intrinsic::RegExp, helpers);
    get(function, o, "constructor", c, strings, helpers);
    wasm!(function; LocalGet(c), I64Const(UNDEFINED_BITS), I64Eq, If(BlockType::Empty));
    wasm!(function; I64Const(default), LocalSet(c), Else);
    emit_is_object(function, c);
    wasm!(function; I32Eqz, If(BlockType::Empty));
    throw_type_error(function, frame, CTOR_NOT_OBJECT, strings, helpers);
    wasm!(function;
        End,
        LocalGet(c), I32Const(realm::symbol_addr(WellKnown::Species, helpers)),
        Call(helpers.symbol_get()), LocalSet(c),
    );
    return_if_pending(function);
    emit_is_nullish(function, c);
    wasm!(function; If(BlockType::Empty), I64Const(default), LocalSet(c), Else);
    emit_is_constructor(function, c, helpers);
    wasm!(function; I32Eqz, If(BlockType::Empty));
    throw_type_error(function, frame, SPECIES_NOT_CTOR, strings, helpers);
    wasm!(function; End, End, End);
}

/// The locals of [`emit_split`].
#[derive(Clone, Copy)]
struct Split {
    rx: u32,
    sv: u32,
    limit: u32,
    c: u32,
    v: u32,
    splitter: u32,
    list: u32,
    z: u32,
    s: Str,
    flags: Str,
    unicode: u32,
    lim: u32,
    p: u32,
    q: u32,
    e: u32,
    len: u32,
    count: u32,
    j: u32,
    tmp: [u32; 3],
    f: u32,
}

impl Split {
    fn declare(function: &mut FnBuilder<'_>) -> Self {
        Self {
            rx: jsval(function),
            sv: jsval(function),
            limit: jsval(function),
            c: jsval(function),
            v: jsval(function),
            splitter: jsval(function),
            list: jsval(function),
            z: jsval(function),
            s: views(function),
            flags: views(function),
            unicode: int(function),
            lim: int(function),
            p: int(function),
            q: int(function),
            e: int(function),
            len: int(function),
            count: int(function),
            j: int(function),
            tmp: [int(function), int(function), int(function)],
            f: function.local(LocalClass::Raw(ValType::F64)),
        }
    }

    /// Append the jsval `value` pushes to the result array.
    fn push(
        self,
        function: &mut FnBuilder<'_>,
        value: impl FnOnce(&mut FnBuilder<'_>),
        helpers: Helpers<'_>,
    ) {
        wasm!(function; LocalGet(self.list), I32WrapI64);
        value(function);
        wasm!(function; Call(helpers.array_push), Drop);
    }

    /// Append the units `[from, to)` of `S` (both i32 locals) to the result
    /// array.
    fn push_piece(self, function: &mut FnBuilder<'_>, from: u32, to: u32, helpers: Helpers<'_>) {
        emit_substring(
            function,
            helpers.alloc,
            self.s,
            |f| wasm!(f; LocalGet(from)),
            |f| wasm!(f; LocalGet(to), LocalGet(from), I32Sub),
            self.tmp,
        );
        let piece = self.tmp[0];
        self.push(
            function,
            |f| {
                wasm!(f; LocalGet(piece));
                box_heap(f);
            },
            helpers,
        );
    }

    /// `lengthA += 1`; at `lim` the result array is returned.
    fn bump(self, function: &mut FnBuilder<'_>) {
        wasm!(function;
            LocalGet(self.len), I32Const(1), I32Add, LocalTee(self.len), LocalGet(self.lim), I32Eq,
            If(BlockType::Empty), LocalGet(self.list), Return, End,
        );
    }
}

/// `RegExp.prototype[@@split](string, limit)` (§22.2.6.14): `S =
/// ToString(string)`, `C = SpeciesConstructor(rx, %RegExp%)`, `flags =
/// ToString(Get(rx, "flags"))`, `splitter = Construct(C, «rx, flags + "y"»)`
/// (`y` only when missing; the intact `%RegExp%` takes the clone path),
/// `lim = ToUint32(limit)` (`undefined` is `2^32 - 1`); an empty `S` gives
/// `[]` when the splitter matches, else `[S]`; otherwise the sticky
/// splitter is tried at each position `q`, each match that ends past the
/// last piece cutting a piece and pushing its captures, up to `lim`.
fn emit_split(
    function: &mut FnBuilder<'_>,
    frame: Frame,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    let l = Split::declare(function);
    frame.arg(function, 0);
    wasm!(function; LocalSet(l.sv));
    frame.arg(function, 1);
    wasm!(function; LocalSet(l.limit));
    this_object(function, l.rx, RegExpOp::Split, strings, helpers);
    to_string(function, l.sv, helpers);
    l.s.open(function, l.sv);
    species_constructor(function, frame, l.rx, l.c, strings, helpers);
    read_flags(function, l.rx, l.v, l.flags, strings, helpers);
    contains(function, l.flags, b"uv", l.j, l.unicode);
    contains(function, l.flags, b"y", l.j, l.e);
    wasm!(function; LocalGet(l.e), I32Eqz, If(BlockType::Empty));
    wasm!(function;
        LocalGet(l.flags.p), I32Const(static_key(strings, "y")), Call(helpers.concat),
    );
    box_heap(function);
    wasm!(function; LocalSet(l.v), End);
    let node = construct(frame, l.c, [l.rx, l.v]);
    emit_node(&node, function, frame.scratch(), strings, helpers);
    wasm!(function; LocalSet(l.splitter));
    return_if_pending(function);
    wasm!(function; I32Const(0), Call(helpers.new_array()));
    box_heap(function);
    wasm!(function; LocalSet(l.list));
    return_if_pending(function);
    wasm!(function;
        LocalGet(l.limit), I64Const(UNDEFINED_BITS), I64Eq,
        If(BlockType::Result(ValType::I32)), I32Const(-1), Else,
        LocalGet(l.limit), Call(helpers.to_number), LocalSet(l.limit),
    );
    return_if_pending(function);
    emit_to_uint(function, l.limit, 4_294_967_296.0, l.f);
    wasm!(function;
        End, LocalTee(l.lim), I32Eqz, If(BlockType::Empty), LocalGet(l.list), Return, End,
        LocalGet(l.s.n), I32Eqz, If(BlockType::Empty),
        LocalGet(l.splitter), LocalGet(l.sv), Call(helpers.rx_exec_generic()), LocalSet(l.z),
    );
    return_if_pending(function);
    wasm!(function; LocalGet(l.z), I64Const(NULL_BITS), I64Eq, If(BlockType::Empty));
    l.push(function, |f| wasm!(f; LocalGet(l.sv)), helpers);
    wasm!(function;
        End, LocalGet(l.list), Return, End,
        I32Const(0), LocalSet(l.p), I32Const(0), LocalSet(l.q), I32Const(0), LocalSet(l.len),
        Block(BlockType::Empty), Loop(BlockType::Empty),
        LocalGet(l.q), LocalGet(l.s.n), I32GeU, BrIf(1),
    );
    split_step(function, l, strings, helpers);
    wasm!(function; Br(0), End, End);
    l.push_piece(function, l.p, l.s.n, helpers);
    wasm!(function; LocalGet(l.list));
}

/// One iteration of the `@@split` loop at position `l.q` (§22.2.6.14 step
/// 19): `Set(splitter, "lastIndex", q, true)`, `z = RegExpExec`; no match,
/// or a match ending at the last cut (`e = min(ToLength(lastIndex),
/// size)`), advances `q`; otherwise the piece `[p, q)` and the captures
/// are pushed (the array returned at `lim`), `p = e`, `q = p`.
fn split_step(function: &mut FnBuilder<'_>, l: Split, strings: &StrOffsets, helpers: Helpers<'_>) {
    set_last_index(
        function,
        l.splitter,
        |f| wasm!(f; LocalGet(l.q), F64ConvertI32U),
        strings,
        helpers,
    );
    wasm!(function;
        LocalGet(l.splitter), LocalGet(l.sv), Call(helpers.rx_exec_generic()), LocalSet(l.z),
    );
    return_if_pending(function);
    wasm!(function; LocalGet(l.z), I64Const(NULL_BITS), I64Eq, If(BlockType::Empty));
    advance(function, l.s, l.q, l.unicode);
    wasm!(function; Else);
    get(function, l.splitter, "lastIndex", l.v, strings, helpers);
    to_clamped(
        function,
        l.v,
        l.f,
        |f| wasm!(f; LocalGet(l.s.n), F64ConvertI32U),
        helpers,
    );
    wasm!(function;
        LocalGet(l.f), I32TruncSatF64U, LocalTee(l.e), LocalGet(l.p), I32Eq,
        If(BlockType::Empty),
    );
    advance(function, l.s, l.q, l.unicode);
    wasm!(function; Else);
    l.push_piece(function, l.p, l.q, helpers);
    l.bump(function);
    wasm!(function; LocalGet(l.e), LocalSet(l.p));
    capture_count(function, l.z, [l.v, l.f, l.count], strings, helpers);
    wasm!(function; I32Const(0), LocalSet(l.j));
    count_loop(function, l.j, l.count, |function| {
        get_index(
            function,
            l.z,
            |f| wasm!(f; LocalGet(l.j), I32Const(1), I32Add),
            l.v,
            helpers,
        );
        l.push(function, |f| wasm!(f; LocalGet(l.v)), helpers);
        l.bump(function);
    });
    wasm!(function; LocalGet(l.p), LocalSet(l.q), End, End);
}
