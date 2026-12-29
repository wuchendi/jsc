//! The global URI functions (DESIGN.md §7.9, ES2025 §19.2.6): `encodeURI`,
//! `encodeURIComponent`, `decodeURI` and `decodeURIComponent`.
//!
//! Each runs in the guest over the code units (one-byte or two-byte) of
//! `ToString(argument 0)` in two linear passes: the first validates (a
//! malformed input throws a `URIError` before anything is allocated) and
//! measures the result, the second writes it into a fresh string block (an
//! encoding is always one-byte; a decoding is two-byte only when a decoded
//! code unit is past `0xFF`).

#[allow(clippy::wildcard_imports)]
use super::*;

use super::typed_array::{m8, m32};
use crate::emit::realm::UriOp;

/// `[message, stack]` of the `URIError` of a malformed input or a lone
/// surrogate.
const MALFORMED: CalleeErrorText<'static> = ["URI malformed", "URIError: URI malformed"];

/// `[message, stack]` of a result longer than the longest string.
const STRING_LENGTH: CalleeErrorText<'static> =
    ["Invalid string length", "RangeError: Invalid string length"];

/// The static strings of this family, interned only behind its name gate
/// (DESIGN.md §6.4; `""` is always interned).
pub(super) const STRINGS: [&str; 4] = [
    MALFORMED[0],
    MALFORMED[1],
    STRING_LENGTH[0],
    STRING_LENGTH[1],
];

/// The code units every encode leaves unescaped (`uriUnescaped`).
const URI_UNESCAPED: &str =
    "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_.!~*'()";

/// `uriReserved` plus `#`: left unescaped by `encodeURI`, and kept as their
/// escape by `decodeURI`.
const URI_RESERVED_HASH: &str = ";/?:@&=+$,#";

/// The ASCII set of `chars` as a 128-bit mask (`[low 64, high 64]`).
fn ascii_mask(chars: &[&str]) -> [i64; 2] {
    let mut mask = [0u64; 2];
    for c in chars.iter().flat_map(|s| s.bytes()) {
        mask[usize::from(c >> 6)] |= 1 << (c & 63);
    }
    mask.map(u64::cast_signed)
}

/// The locals of an encode or decode (all raw i32).
#[derive(Clone, Copy)]
struct Locals {
    /// The input string's block address.
    s: u32,
    /// The input string is two-byte.
    w: u32,
    /// The input length in code units.
    len: u32,
    /// The input cursor.
    k: u32,
    /// The current code unit, then code point.
    c: u32,
    /// The result length (first pass) or the write cursor (second pass).
    n: u32,
    /// Some decoded code unit is past `0xFF` (decode).
    wide: u32,
    /// The result string's block address (second pass).
    dst: u32,
    /// A decoded octet / temp.
    b: u32,
    /// The octet count of a UTF-8 sequence.
    count: u32,
    /// The continuation octets read.
    j: u32,
    /// The index of the `%` of an escape.
    start: u32,
    /// Hex digit temps.
    hi: u32,
    lo: u32,
    /// The input is malformed.
    err: u32,
}

impl Locals {
    fn new(frame: Frame) -> Self {
        Self {
            s: frame.i32(0),
            w: frame.i32(1),
            len: frame.i32(2),
            k: frame.i32(3),
            c: frame.x32(0),
            n: frame.x32(1),
            wide: frame.y32(0),
            dst: frame.y32(1),
            b: frame.y32(2),
            count: frame.y32(3),
            j: frame.w32(0),
            start: frame.w32(1),
            hi: frame.w32(2),
            lo: frame.w32(3),
            err: frame.w32(4),
        }
    }
}

/// Emit the body of the URI function `op` into `f`.
pub(super) fn emit(
    op: UriOp,
    f: &mut FnBuilder<'_>,
    frame: Frame,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    let string = frame.y64(0);
    let l = Locals::new(frame);
    frame.arg(f, 0);
    wasm!(f; LocalSet(string));
    super::string::to_string(f, string, helpers);
    load_string(f, string, l);
    let encode = matches!(op, UriOp::EncodeUri | UriOp::EncodeUriComponent);
    let reserved = matches!(op, UriOp::EncodeUri | UriOp::DecodeUri);
    let mask = if encode {
        ascii_mask(if reserved {
            &[URI_UNESCAPED, URI_RESERVED_HASH]
        } else {
            &[URI_UNESCAPED]
        })
    } else {
        ascii_mask(if reserved { &[URI_RESERVED_HASH] } else { &[] })
    };
    // First pass: validate and measure.
    for local in [l.n, l.wide, l.err, l.dst] {
        wasm!(f; I32Const(0), LocalSet(local));
    }
    if encode {
        encode_pass(f, l, mask, false);
    } else {
        decode_pass(f, l, mask, false);
    }
    // The u32 length cannot wrap: at most nine units per input unit, and a
    // two-byte input of 2^32 / 9 units does not fit the memory cap.
    wasm!(f; LocalGet(l.err), If(BlockType::Empty));
    throw_error(f, frame, ErrorKind::UriError, MALFORMED, strings, helpers);
    wasm!(f;
        End,
        LocalGet(l.n), F64ConvertI32U, F64Const(Ieee64::from(MAX_STRING_LENGTH)), F64Gt,
        If(BlockType::Empty),
    );
    throw_error(
        f,
        frame,
        ErrorKind::RangeError,
        STRING_LENGTH,
        strings,
        helpers,
    );
    wasm!(f;
        End,
        LocalGet(l.n), I32Eqz, If(BlockType::Empty),
        I64Const(HEAP_BITS | i64::from(static_key(strings, ""))), Return,
        End,
        LocalGet(l.n), LocalGet(l.wide), Call(helpers.new_string), LocalSet(l.dst),
    );
    return_if_pending(f);
    // Second pass: write, reloading the input block from the rooted
    // `string` jsval after the allocation's safepoint.
    load_string(f, string, l);
    wasm!(f; I32Const(0), LocalSet(l.n));
    if encode {
        encode_pass(f, l, mask, true);
    } else {
        decode_pass(f, l, mask, true);
    }
    wasm!(f; LocalGet(l.dst), I64ExtendI32U, I64Const(HEAP_BITS), I64Or);
}

/// Throw an error of `kind` with `text` and return.
fn throw_error(
    function: &mut FnBuilder<'_>,
    frame: Frame,
    kind: ErrorKind,
    [message, stack]: CalleeErrorText<'_>,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    let error = IrNode::error_object(
        kind,
        Some(IrNode::Str(message.into())),
        IrNode::Str(stack.into()),
    );
    emit_throw_error(&error, function, frame.scratch(), strings, helpers);
}

/// Load the string jsval in i64 `string` into `l.s` / `l.w` / `l.len`.
fn load_string(function: &mut FnBuilder<'_>, string: u32, l: Locals) {
    wasm!(function;
        LocalGet(string), I32WrapI64, LocalTee(l.s),
        I32Load8U(m8(abi::HEADER_FLAGS_OFFSET)), I32Const(i32::from(abi::STR_FLAG_TWO_BYTE)), I32And,
        I32Const(0), I32Ne, LocalSet(l.w),
        LocalGet(l.s), I32Load(m32(abi::STR_LEN_OFFSET)), LocalSet(l.len),
    );
}

/// Push the input code unit at the index `index` pushes.
fn unit_at(function: &mut FnBuilder<'_>, l: Locals, index: impl Fn(&mut FnBuilder<'_>)) {
    let m16 = MemArg {
        offset: u64::from(abi::STR_DATA_OFFSET),
        align: 1,
        memory_index: 0,
    };
    wasm!(function; LocalGet(l.w), If(BlockType::Result(ValType::I32)));
    emit_str_base(function, l.s);
    index(function);
    wasm!(function; I32Const(1), I32Shl, I32Add, I32Load16U(m16), Else);
    emit_str_base(function, l.s);
    index(function);
    wasm!(function; I32Add, I32Load8U(m8(abi::STR_DATA_OFFSET)), End);
}

/// Push `1` when the code unit in `c` is in the ASCII set `mask`.
fn in_mask(function: &mut FnBuilder<'_>, c: u32, [low, high]: [i64; 2]) {
    // `select` yields its first operand when the condition holds: the low
    // word for a unit below 64. `i64.shr_u` takes the shift modulo 64; a
    // unit past 127 fails the range test.
    wasm!(function;
        LocalGet(c), I32Const(128), I32LtU,
        I64Const(low), I64Const(high), LocalGet(c), I32Const(64), I32LtU, Select,
        LocalGet(c), I64ExtendI32U, I64ShrU, I64Const(1), I64And, I32WrapI64,
        I32And,
    );
}

/// Second pass: store the code unit `unit` pushes at `l.n` of the result
/// (block `l.dst`, two-byte when `l.wide`); first pass: count it (and note
/// a unit past `0xFF` in `l.wide` when `track_wide`). Advance `l.n`.
fn put(
    function: &mut FnBuilder<'_>,
    l: Locals,
    write: bool,
    track_wide: bool,
    unit: impl Fn(&mut FnBuilder<'_>),
) {
    if write {
        let m16 = MemArg {
            offset: u64::from(abi::STR_DATA_OFFSET),
            align: 1,
            memory_index: 0,
        };
        unit(function);
        wasm!(function;
            LocalSet(l.b),
            LocalGet(l.wide), If(BlockType::Empty),
            LocalGet(l.dst), LocalGet(l.n), I32Const(1), I32Shl, I32Add, LocalGet(l.b),
            I32Store16(m16),
            Else,
            LocalGet(l.dst), LocalGet(l.n), I32Add, LocalGet(l.b),
            I32Store8(m8(abi::STR_DATA_OFFSET)),
            End,
        );
    } else if track_wide {
        unit(function);
        wasm!(function; I32Const(0xFF), I32GtU, LocalGet(l.wide), I32Or, LocalSet(l.wide));
    }
    wasm!(function; LocalGet(l.n), I32Const(1), I32Add, LocalSet(l.n));
}

/// Set `l.err` and branch `depth` out (to the end of the pass).
fn fail(function: &mut FnBuilder<'_>, l: Locals, depth: u32) {
    wasm!(function; I32Const(1), LocalSet(l.err), Br(depth));
}

/// Second pass: store `%XX` (uppercase hex) of the octet `octet` pushes;
/// first pass: count its three units.
fn put_escape(
    function: &mut FnBuilder<'_>,
    l: Locals,
    write: bool,
    octet: impl Fn(&mut FnBuilder<'_>),
) {
    if !write {
        wasm!(function; LocalGet(l.n), I32Const(3), I32Add, LocalSet(l.n));
        return;
    }
    octet(function);
    wasm!(function; LocalSet(l.hi));
    put(function, l, true, false, |f| wasm!(f; I32Const(0x25)));
    let digit = |f: &mut FnBuilder<'_>| {
        wasm!(f;
            LocalTee(l.lo), I32Const(0x30), I32Add,
            LocalGet(l.lo), I32Const(9), I32GtU, I32Const(0x41 - 0x3A), I32Mul, I32Add,
        );
    };
    put(function, l, true, false, |f| {
        wasm!(f; LocalGet(l.hi), I32Const(4), I32ShrU);
        digit(f);
    });
    put(function, l, true, false, |f| {
        wasm!(f; LocalGet(l.hi), I32Const(15), I32And);
        digit(f);
    });
}

/// `Encode(string, extraUnescaped)` over the loaded string, the unescaped
/// set in `mask`: the first pass sets `l.err` at a lone surrogate and
/// leaves the result length in `l.n`; the second writes the result.
fn encode_pass(function: &mut FnBuilder<'_>, l: Locals, mask: [i64; 2], write: bool) {
    wasm!(function;
        I32Const(0), LocalSet(l.k),
        Block(BlockType::Empty), Loop(BlockType::Empty),
        LocalGet(l.k), LocalGet(l.len), I32GeU, BrIf(1),
    );
    unit_at(function, l, |f| wasm!(f; LocalGet(l.k)));
    wasm!(function; LocalSet(l.c), LocalGet(l.k), I32Const(1), I32Add, LocalSet(l.k));
    in_mask(function, l.c, mask);
    wasm!(function; If(BlockType::Empty));
    put(function, l, write, false, |f| wasm!(f; LocalGet(l.c)));
    wasm!(function;
        Br(1),
        End,
        // A surrogate: a high one followed by a low one is a code point.
        LocalGet(l.c), I32Const(0xF800), I32And, I32Const(0xD800), I32Eq, If(BlockType::Empty),
    );
    if !write {
        wasm!(function;
            LocalGet(l.c), I32Const(0xDC00), I32GeU,
            LocalGet(l.k), LocalGet(l.len), I32GeU, I32Or,
            If(BlockType::Empty),
        );
        fail(function, l, 3);
        wasm!(function; End);
    }
    unit_at(function, l, |f| wasm!(f; LocalGet(l.k)));
    wasm!(function; LocalSet(l.b));
    if !write {
        wasm!(function;
            LocalGet(l.b), I32Const(0xFC00), I32And, I32Const(0xDC00), I32Ne,
            If(BlockType::Empty),
        );
        fail(function, l, 3);
        wasm!(function; End);
    }
    wasm!(function;
        LocalGet(l.k), I32Const(1), I32Add, LocalSet(l.k),
        LocalGet(l.c), I32Const(0xD800), I32Sub, I32Const(10), I32Shl,
        LocalGet(l.b), I32Const(0xDC00), I32Sub, I32Add, I32Const(0x10000), I32Add,
        LocalSet(l.c),
        End,
    );
    // The UTF-8 octets of the code point.
    let cont = |shift: i32| {
        move |f: &mut FnBuilder<'_>| {
            wasm!(f;
                LocalGet(l.c), I32Const(shift), I32ShrU, I32Const(0x3F), I32And,
                I32Const(0x80), I32Or,
            );
        }
    };
    let lead = |shift: i32, tag: i32| {
        move |f: &mut FnBuilder<'_>| {
            wasm!(f; LocalGet(l.c), I32Const(shift), I32ShrU, I32Const(tag), I32Or);
        }
    };
    wasm!(function; LocalGet(l.c), I32Const(0x80), I32LtU, If(BlockType::Empty));
    put_escape(function, l, write, |f| wasm!(f; LocalGet(l.c)));
    wasm!(function; Else, LocalGet(l.c), I32Const(0x800), I32LtU, If(BlockType::Empty));
    put_escape(function, l, write, lead(6, 0xC0));
    put_escape(function, l, write, cont(0));
    wasm!(function; Else, LocalGet(l.c), I32Const(0x10000), I32LtU, If(BlockType::Empty));
    put_escape(function, l, write, lead(12, 0xE0));
    put_escape(function, l, write, cont(6));
    put_escape(function, l, write, cont(0));
    wasm!(function; Else);
    put_escape(function, l, write, lead(18, 0xF0));
    put_escape(function, l, write, cont(12));
    put_escape(function, l, write, cont(6));
    put_escape(function, l, write, cont(0));
    wasm!(function; End, End, End, Br(0), End, End);
}

/// Set `out` to the value of the hex digit in the code unit `src` (`-1`
/// when it is not one).
fn hex_value(function: &mut FnBuilder<'_>, src: u32, out: u32) {
    wasm!(function; I32Const(-1), LocalSet(out));
    for (lo, count, add) in [
        (0x30, 10, -0x30),
        (0x61, 6, 10 - 0x61),
        (0x41, 6, 10 - 0x41),
    ] {
        wasm!(function;
            LocalGet(src), I32Const(add), I32Add,
            LocalGet(out),
            LocalGet(src), I32Const(lo), I32Sub, I32Const(count), I32LtU,
            Select, LocalSet(out),
        );
    }
}

/// Set `l.b` to the octet of the two hex digits at `l.k + 1` / `l.k + 2`
/// (in bounds), negative when either is not a hex digit.
fn hex_octet(function: &mut FnBuilder<'_>, l: Locals) {
    for (offset, out) in [(1, l.hi), (2, l.lo)] {
        unit_at(
            function,
            l,
            |f| wasm!(f; LocalGet(l.k), I32Const(offset), I32Add),
        );
        wasm!(function; LocalSet(l.b));
        hex_value(function, l.b, out);
    }
    wasm!(function;
        LocalGet(l.hi), I32Const(4), I32Shl, LocalGet(l.lo), I32Or,
        I32Const(-1), LocalGet(l.hi), LocalGet(l.lo), I32Or, I32Const(0), I32GeS, Select,
        LocalSet(l.b),
    );
}

/// `Decode(string, preserveEscapeSet)` over the loaded string, the
/// preserved set in `mask`: the first pass sets `l.err` at a malformed
/// escape or UTF-8 sequence and leaves the result length in `l.n` (and
/// `l.wide`); the second writes the result.
fn decode_pass(function: &mut FnBuilder<'_>, l: Locals, mask: [i64; 2], write: bool) {
    // Depths below count the enclosing constructs up to the outer block.
    wasm!(function;
        I32Const(0), LocalSet(l.k),
        Block(BlockType::Empty), Loop(BlockType::Empty),
        LocalGet(l.k), LocalGet(l.len), I32GeU, BrIf(1),
    );
    unit_at(function, l, |f| wasm!(f; LocalGet(l.k)));
    wasm!(function; LocalTee(l.c), I32Const(0x25), I32Ne, If(BlockType::Empty));
    put(function, l, write, true, |f| wasm!(f; LocalGet(l.c)));
    wasm!(function;
        LocalGet(l.k), I32Const(1), I32Add, LocalSet(l.k),
        Br(1),
        End,
    );
    // An escape: `%` and two hex digits.
    if !write {
        wasm!(function;
            LocalGet(l.k), I32Const(2), I32Add, LocalGet(l.len), I32GeU, If(BlockType::Empty),
        );
        fail(function, l, 2);
        wasm!(function; End);
    }
    hex_octet(function, l);
    if !write {
        wasm!(function; LocalGet(l.b), I32Const(0), I32LtS, If(BlockType::Empty));
        fail(function, l, 2);
        wasm!(function; End);
    }
    wasm!(function;
        LocalGet(l.k), LocalSet(l.start),
        LocalGet(l.k), I32Const(3), I32Add, LocalSet(l.k),
        // One octet: the ASCII unit, or the escape itself when preserved.
        LocalGet(l.b), I32Const(0x80), I32LtU, If(BlockType::Empty),
    );
    in_mask(function, l.b, mask);
    wasm!(function; If(BlockType::Empty));
    for offset in 0..3 {
        put(function, l, write, false, |f| {
            unit_at(
                f,
                l,
                |f| wasm!(f; LocalGet(l.start), I32Const(offset), I32Add),
            );
        });
    }
    wasm!(function; Else);
    put(function, l, write, false, |f| wasm!(f; LocalGet(l.b)));
    wasm!(function;
        End,
        Br(1),
        End,
        // A UTF-8 lead octet: `110xxxxx`, `1110xxxx` or `11110xxx`.
        I32Const(4), I32Const(3), LocalGet(l.b), I32Const(0xF0), I32GeU, Select,
        I32Const(2), LocalGet(l.b), I32Const(0xE0), I32GeU, Select,
        LocalSet(l.count),
    );
    if !write {
        wasm!(function;
            LocalGet(l.b), I32Const(0xC0), I32LtU, LocalGet(l.b), I32Const(0xF8), I32GeU, I32Or,
            If(BlockType::Empty),
        );
        fail(function, l, 2);
        wasm!(function; End);
    }
    wasm!(function;
        LocalGet(l.b), I32Const(0xFF), LocalGet(l.count), I32Const(1), I32Add, I32ShrU, I32And,
        LocalSet(l.c),
    );
    decode_continuations(function, l, write);
    if !write {
        // Overlong forms, surrogate code points and past U+10FFFF.
        wasm!(function;
            LocalGet(l.c),
            I32Const(0x10000), I32Const(0x800), LocalGet(l.count), I32Const(4), I32Eq, Select,
            I32Const(0x80), LocalGet(l.count), I32Const(2), I32Ne, Select,
            I32LtU,
            LocalGet(l.c), I32Const(0x10_FFFF), I32GtU, I32Or,
            LocalGet(l.c), I32Const(0xFFFF_F800_u32.cast_signed()), I32And,
            I32Const(0xD800), I32Eq, I32Or,
            If(BlockType::Empty),
        );
        fail(function, l, 2);
        wasm!(function; End);
    }
    wasm!(function; LocalGet(l.c), I32Const(0x10000), I32LtU, If(BlockType::Empty));
    put(function, l, write, true, |f| wasm!(f; LocalGet(l.c)));
    wasm!(function; Else);
    put(function, l, write, true, |f| {
        wasm!(f;
            LocalGet(l.c), I32Const(0x10000), I32Sub, I32Const(10), I32ShrU,
            I32Const(0xD800), I32Add,
        );
    });
    put(function, l, write, true, |f| {
        wasm!(f; LocalGet(l.c), I32Const(0x3FF), I32And, I32Const(0xDC00), I32Add);
    });
    wasm!(function; End, Br(0), End, End);
}

/// Read the continuation octets of the UTF-8 sequence of `l.count` octets
/// whose lead bits are in `l.c` (each a `%XX` of `10xxxxxx` at `l.k`),
/// accumulating the code point in `l.c`. Branch depths count the decode
/// pass's loop and block (two above this loop's).
fn decode_continuations(function: &mut FnBuilder<'_>, l: Locals, write: bool) {
    wasm!(function;
        I32Const(1), LocalSet(l.j),
        // The continuation octets: each `%XX` of `10xxxxxx`.
        Block(BlockType::Empty), Loop(BlockType::Empty),
        LocalGet(l.j), LocalGet(l.count), I32GeU, BrIf(1),
    );
    if !write {
        wasm!(function;
            LocalGet(l.k), I32Const(2), I32Add, LocalGet(l.len), I32GeU, If(BlockType::Empty),
        );
        fail(function, l, 4);
        wasm!(function; End);
        unit_at(function, l, |f| wasm!(f; LocalGet(l.k)));
        wasm!(function; I32Const(0x25), I32Ne, If(BlockType::Empty));
        fail(function, l, 4);
        wasm!(function; End);
    }
    hex_octet(function, l);
    if !write {
        // A negative (non-hex) `l.b` fails the `10xxxxxx` test too.
        wasm!(function;
            LocalGet(l.b), I32Const(0xC0), I32And, I32Const(0x80), I32Ne,
            If(BlockType::Empty),
        );
        fail(function, l, 4);
        wasm!(function; End);
    }
    wasm!(function;
        LocalGet(l.c), I32Const(6), I32Shl, LocalGet(l.b), I32Const(0x3F), I32And, I32Or,
        LocalSet(l.c),
        LocalGet(l.k), I32Const(3), I32Add, LocalSet(l.k),
        LocalGet(l.j), I32Const(1), I32Add, LocalSet(l.j),
        Br(0),
        End, End,
    );
}
