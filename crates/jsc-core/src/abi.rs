//! The single source of truth for the compiler's runtime ABI: the value
//! encoding, heap-block layout, static memory map and module shape (the four
//! `wasi_snapshot_preview1` imports, the `_start` and `memory` exports) that
//! [`crate::emit`] bakes into the wasm module it generates. The
//! [`crate::run`] WASI runner links the imports and calls `_start`; it reads no
//! layout.
//!
//! Every constant has exactly one definition here; the emitter keeps
//! locally-typed aliases (`i64`/`i32`) that *derive* their value from the
//! canonical constant below.
//!
//! ## Value encoding — NaN-boxing
//!
//! A jsval is a 64-bit carrier. Any value without the full [`QNAN`] mask set is
//! an ordinary IEEE-754 `f64`; with the mask set, the 3-bit tag in payload bits
//! `[50:48]` discriminates the boxed immediates and the single heap pointer:
//!
//! | tag     | meaning                                             |
//! |---------|-----------------------------------------------------|
//! | `0b000` | the number NaN (canonical NaN = [`QNAN`])            |
//! | `0b001` | boolean — value in bit 0 ([`FALSE`] / [`TRUE`])      |
//! | `0b010` | [`NULL`]                                             |
//! | `0b011` | [`UNDEFINED`]                                        |
//! | `0b100` | unused                                              |
//! | `0b101` | [`HEAP`] pointer (byte offset in the low 32 bits)    |
//! | `0b110` | unused                                              |
//! | `0b111` | unused                                              |
//!
//! Invariant: the number NaN is ALWAYS exactly the [`QNAN`] bits. Every site that
//! reboxes an `f64` as a jsval maps any NaN (sign-bit or payload-carrying, as wasm
//! arithmetic may produce) to [`QNAN`], so NaN tests may compare bits directly.
//!
//! ## Heap-block layout
//!
//! Every heap block opens with a [`HEADER_SIZE`]-byte header: a `TYPE_*` byte at
//! offset 0 (see [`TYPE_STRING`] … [`TYPE_CELL`]) followed by the reserved
//! [`HEADER_GC_OFFSET`], [`HEADER_FLAGS_OFFSET`], and [`HEADER_CLASS_OFFSET`]
//! bytes, so the per-type payload begins at [`HEADER_SIZE`].
//! Every block base is [`BLOCK_ALIGN`]-aligned: `__alloc` rounds each request up
//! and static data blobs are padded to it. The single [`HEAP`] tag boxes
//! strings, arrays, objects, and functions alike; the concrete kind is the TYPE
//! BYTE, not the NaN-box tag.

/// The quiet-NaN mask (exponent all ones + quiet bit): a value is a boxed
/// immediate (or the canonical number NaN) iff `bits & QNAN == QNAN`.
pub(crate) const QNAN: u64 = 0x7FF8_0000_0000_0000;

/// The NaN-boxed `false` jsval: [`QNAN`] plus tag `0b001`, value bit clear.
pub(crate) const FALSE: u64 = 0x7FF9_0000_0000_0000;

/// The NaN-boxed `true` jsval: [`QNAN`] plus tag `0b001`, value bit set.
pub(crate) const TRUE: u64 = 0x7FF9_0000_0000_0001;

/// The NaN-boxed `null` jsval: [`QNAN`] plus tag `0b010`.
pub(crate) const NULL: u64 = 0x7FFA_0000_0000_0000;

/// The NaN-boxed `undefined` jsval: [`QNAN`] plus tag `0b011`. Stands in for a
/// bare `return;` and a program with no expression statement.
pub(crate) const UNDEFINED: u64 = 0x7FFB_0000_0000_0000;

/// An array hole: an element slot with no element (a literal elision, a
/// `delete`d index, or a gap left by growth by index). [`UNDEFINED`] with a
/// nonzero payload, which no JS value produces, so it never escapes to JS: an
/// element read that loads it yields `undefined`. The same bit pattern marks
/// a module cell still in its TDZ.
pub(crate) const HOLE: u64 = UNDEFINED | 1;

/// The `typeof` result strings, in `typeof`-index order. A `typeof` result is a
/// real interned HEAP STRING (tag `0b100` is retired), so these are the words
/// `emit_typeof_node` interns and selects between; the decoder reads them back as
/// ordinary strings. Keeping them a single source shared by the emitter and the
/// runtime prevents the index/word tables from drifting apart.
pub(crate) const TYPEOF_STRINGS: [&str; 8] = [
    "number",
    "boolean",
    "undefined",
    "object",
    "string",
    "function",
    "symbol",
    "bigint",
];

/// The NaN-boxed heap-pointer header: [`QNAN`] plus tag `0b101` — the SINGLE tag
/// for every heap value. A heap jsval is `HEAP | (ptr as u32)`, carrying
/// the byte offset of the block's base in its low 32 bits.
pub(crate) const HEAP: u64 = 0x7FFD_0000_0000_0000;

/// The size in bytes of every heap block's leading header: the TYPE BYTE
/// at offset 0 plus the `gc`/`flags`/`class` bytes. The per-type payload begins
/// here.
pub(crate) const HEADER_SIZE: u32 = 4;

/// Header byte 1: the `gc` byte, the mark epoch (design/runtime-memory.md
/// §5.2): a block is marked iff it equals `$__gc_epoch` (`1..=255`, never
/// `0`). Every block is created with it 0, so a fresh block is unmarked.
pub(crate) const HEADER_GC_OFFSET: u32 = 1;

/// Header byte 2: the per-kind `flags` byte, `0` by default: a string's
/// [`STR_FLAG_INTERNED`] / [`STR_FLAG_ARRAY_INDEX`] / [`STR_FLAG_TWO_BYTE`], an object-family block's
/// [`OBJ_FLAG_NOT_EXTENSIBLE`] (and a raw JSON object's [`OBJ_FLAG_RAW_JSON`]), a function's [`FUNC_FLAG_LAZY`] /
/// [`FUNC_FLAG_CONSTRUCTOR`] / [`FUNC_FLAG_CLASS_CTOR`], a symbol's
/// [`SYMBOL_FLAG_REGISTERED`].
pub(crate) const HEADER_FLAGS_OFFSET: u32 = 2;

/// Header byte 3: the `TYPE_OBJECT` sub-`class` byte ([`CLASS_ORDINARY`],
/// [`CLASS_ERROR`]); `0` for every other kind.
#[cfg_attr(not(feature = "native-run"), allow(dead_code))]
pub(crate) const HEADER_CLASS_OFFSET: u32 = 3;

/// [`TYPE_OBJECT`] `class` byte: an ordinary object.
pub(crate) const CLASS_ORDINARY: u8 = 0;

/// [`TYPE_OBJECT`] `class` byte: an Error instance (`[[ErrorData]]`). Its kind
/// is its prototype (`%Error.prototype%`, `%TypeError.prototype%`,
/// `%RangeError.prototype%`, static data-segment objects); it owns a
/// non-enumerable `stack` (and `message` when one was given) and inherits
/// `name`.
pub(crate) const CLASS_ERROR: u8 = 1;

/// [`TYPE_OBJECT`] `class` byte: an (unmapped) `arguments` object. It owns
/// the indexed properties `"0".."n-1"` and a non-enumerable `length`.
pub(crate) const CLASS_ARGUMENTS: u8 = 2;

/// [`TYPE_OBJECT`] `class` byte: a Boolean wrapper object, its
/// `[[PrimitiveValue]]` (the boolean jsval) at [`WRAPPER_VALUE_OFFSET`].
pub(crate) const CLASS_BOOLEAN: u8 = 3;

/// [`TYPE_OBJECT`] `class` byte: a Number wrapper object, its
/// `[[PrimitiveValue]]` (the number jsval) at [`WRAPPER_VALUE_OFFSET`].
pub(crate) const CLASS_NUMBER: u8 = 4;

/// [`TYPE_OBJECT`] `class` byte: a String wrapper object, its
/// `[[PrimitiveValue]]` (the string jsval) at [`WRAPPER_VALUE_OFFSET`]. Its
/// `length` and in-range indices are exotic own read-only properties.
pub(crate) const CLASS_STRING: u8 = 5;

/// [`TYPE_OBJECT`] `class` byte: the global object (a static realm block).
pub(crate) const CLASS_GLOBAL: u8 = 6;

/// [`TYPE_OBJECT`] `class` byte: a Symbol wrapper object (created only by
/// `ToObject`), its `[[SymbolData]]` (the [`TYPE_SYMBOL`] jsval) at
/// [`WRAPPER_VALUE_OFFSET`].
#[cfg_attr(not(feature = "native-run"), allow(dead_code))]
pub(crate) const CLASS_SYMBOL: u8 = 7;

/// [`TYPE_OBJECT`] `class` byte: a builtin iterator object (an Array, String,
/// Map or Set iterator; DESIGN.md §5.2). Its 32-byte block
/// holds the iterated value, the next index and the iterator kind past the
/// object-family prefix; no host reads the payload.
pub(crate) const CLASS_ITERATOR: u8 = 8;

/// [`TYPE_OBJECT`] `class` byte: a `BigInt` wrapper object (created only by
/// `ToObject`), its `[[BigIntData]]` (the [`TYPE_BIGINT`] jsval) at
/// [`WRAPPER_VALUE_OFFSET`].
pub(crate) const CLASS_BIGINT: u8 = 9;

/// [`TYPE_OBJECT`] `class` byte: a `RegExp` instance (design/regexp.md §3.7),
/// a [`REGEXP_BLOCK_SIZE`]-byte block. Own table entry 0 is always
/// `lastIndex` (writable, non-enumerable, non-configurable); the payload is
/// `[[OriginalSource]]` @[`REGEXP_SOURCE_OFFSET`], `[[OriginalFlags]]`
/// @[`REGEXP_FLAGS_OFFSET`], the raw program block ref
/// @[`REGEXP_PROGRAM_OFFSET`] (`0` = `[[RegExpMatcher]]` absent) and the
/// eight flag bits @[`REGEXP_BITS_OFFSET`].
pub(crate) const CLASS_REGEXP: u8 = 10;

/// [`TYPE_OBJECT`] `class` byte: a `DisposableStack` or `AsyncDisposableStack`
/// instance (DESIGN.md §7.10.4), a [`DSTACK_BLOCK_SIZE`]-byte block: the
/// `[[DisposeCapability]]` jsval @[`DSTACK_CAP_OFFSET`] (`undefined` while
/// empty, else an internal array of dispose records) and the `u32` state
/// @[`DSTACK_STATE_OFFSET`] ([`DSTACK_DISPOSED`], [`DSTACK_ASYNC`]).
pub(crate) const CLASS_DISPOSABLE_STACK: u8 = 11;

/// Offset of a stack's `[[DisposeCapability]]` jsval.
pub(crate) const DSTACK_CAP_OFFSET: u32 = OBJ_PREFIX_SIZE;

/// Offset of a stack's `u32` state bits.
pub(crate) const DSTACK_STATE_OFFSET: u32 = OBJ_PREFIX_SIZE + 8;

/// Byte size of a stack block (the last `u32` is reserved).
pub(crate) const DSTACK_BLOCK_SIZE: u32 = OBJ_PREFIX_SIZE + 16;

/// State bit: `[[DisposableState]]` is `disposed`.
pub(crate) const DSTACK_DISPOSED: i32 = 1;

/// State bit: an `AsyncDisposableStack` (else a `DisposableStack`).
pub(crate) const DSTACK_ASYNC: i32 = 2;

/// Offset of a `RegExp` instance's `[[OriginalSource]]` string jsval.
pub(crate) const REGEXP_SOURCE_OFFSET: u32 = OBJ_PREFIX_SIZE;

/// Offset of a `RegExp` instance's `[[OriginalFlags]]` string jsval.
pub(crate) const REGEXP_FLAGS_OFFSET: u32 = OBJ_PREFIX_SIZE + 8;

/// Offset of a `RegExp` instance's `u32` program block ref (a `TYPE_RAW`
/// leaf, `0` before `RegExpInitialize`).
pub(crate) const REGEXP_PROGRAM_OFFSET: u32 = OBJ_PREFIX_SIZE + 16;

/// Offset of a `RegExp` instance's `u32` flag bits (`d=1 g=2 i=4 m=8 s=16
/// u=32 v=64 y=128`, design/regexp.md §4.3).
pub(crate) const REGEXP_BITS_OFFSET: u32 = OBJ_PREFIX_SIZE + 20;

/// Byte size of a `RegExp` instance block.
pub(crate) const REGEXP_BLOCK_SIZE: u32 = OBJ_PREFIX_SIZE + 24;

/// Offset of a wrapper object's `[[PrimitiveValue]]` jsval (an `i64`) from
/// its base, right after the object-family prefix.
pub(crate) const WRAPPER_VALUE_OFFSET: u32 = OBJ_PREFIX_SIZE;

/// Byte size of a wrapper object block.
pub(crate) const WRAPPER_BLOCK_SIZE: u32 = OBJ_PREFIX_SIZE + 8;

/// The alignment in bytes of every heap block base: `__alloc` rounds every
/// request up to a multiple of it, and static data blobs are padded to it, so
/// an `i64` slot at a block offset ≡ 0 (mod 8) is naturally aligned.
pub(crate) const BLOCK_ALIGN: u32 = 8;

/// Byte offset of the object-family prefix's `props: u32` slot (right after the
/// header): the base of the block's [`TYPE_PROPS`] own-property table, `0` = no
/// own named properties. Shared by every object-family kind.
pub(crate) const OBJ_PROPS_OFFSET: u32 = HEADER_SIZE;

/// Object-family header `flags` bit (byte [`HEADER_FLAGS_OFFSET`]): the object
/// is not extensible, so adding an own property throws a `TypeError`.
pub(crate) const OBJ_FLAG_NOT_EXTENSIBLE: u8 = 1;

/// [`TYPE_OBJECT`] header `flags` bit (byte [`HEADER_FLAGS_OFFSET`]): a raw
/// JSON object (`[[IsRawJSON]]`), made only by `JSON.rawJSON`: frozen, `proto`
/// `null`, its one own property `rawJSON` in table entry 0.
pub(crate) const OBJ_FLAG_RAW_JSON: u8 = 2;

/// Byte offset of the object-family prefix's `proto: i64` jsval slot (a heap
/// pointer or [`NULL`]), 8-byte aligned. Ordinary objects are created with
/// `%Object.prototype%`, functions with `%Function.prototype%`, generators with
/// `%GeneratorPrototype%`, and the other kinds with their realm prototype
/// (static realm-image blocks).
pub(crate) const OBJ_PROTO_OFFSET: u32 = 8;

/// The byte size of the shared object-family prefix — header, `props`, and
/// `proto` — so every kind payload begins 8-byte aligned here.
pub(crate) const OBJ_PREFIX_SIZE: u32 = 16;

/// The number `K` of positional argument slots of the uniform ABI. The
/// arguments of a call that passes more travel in `$__spread_args` (DESIGN.md
/// §4.3).
pub(crate) const ARG_SLOTS: u32 = 4;

/// The number of trailing (non-positional) parameters every user function carries
/// under the uniform ABI, appended after the [`ARG_SLOTS`] positional argument
/// slots: the closure **environment** slot, then the **argument count**.
/// The shared wasm signature is therefore `(a0..a_{K-1}, env, argc) -> i64`
/// (all `i64`), so a single `call_indirect` type still serves every function. The
/// env slot is `undefined` for a non-capturing callee; `argc` is the actual
/// source argument count passed as a number jsval, letting a trailing rest
/// parameter collect exactly `[arg_p, .., arg_{argc-1}]` rather than the
/// `undefined`-padded surplus.
pub(crate) const ABI_TRAILING_PARAMS: u32 = 2;

/// TYPE BYTE (offset 0) of a heap string block:
/// `[type=0][pad×3][len:u32][utf8]`. Maps to `typeof` "string".
pub(crate) const TYPE_STRING: u8 = 0;

/// TYPE BYTE of an array handle: the object-family prefix, then
/// `[len:u32 @16][elems:u32 @20]` ([`ARRAY_BLOCK_SIZE`] bytes). `elems` is the
/// base of the [`TYPE_ELEMS`] store holding the elements (`0` while the
/// capacity is 0). Growth replaces the store and rewrites `elems`, so the handle
/// never moves. `props` holds the named properties, and on an
/// [`ARRAY_FLAG_SPARSE`] array also the elements past the store. Maps to
/// `typeof` "object".
pub(crate) const TYPE_ARRAY: u8 = 1;

/// Byte offset (from a [`TYPE_ARRAY`] handle base) of the u32 `length`.
pub(crate) const ARRAY_LEN_OFFSET: u32 = OBJ_PREFIX_SIZE;

/// Byte offset (from a [`TYPE_ARRAY`] handle base) of the u32 base of its
/// [`TYPE_ELEMS`] store, `0` when the capacity is 0.
pub(crate) const ARRAY_ELEMS_OFFSET: u32 = OBJ_PREFIX_SIZE + 4;

/// The byte size of a [`TYPE_ARRAY`] handle.
pub(crate) const ARRAY_BLOCK_SIZE: u32 = OBJ_PREFIX_SIZE + 8;

/// [`TYPE_ARRAY`] header `flags` bit: the array is sparse. Its store keeps
/// elements `0..cap` (holes past `length`); every element at or past `cap` is
/// an array-index key in its `props` table, so `length` may exceed the store.
/// Set by a store or `length` write past the dense-growth bound; cleared again
/// (outside dictionary mode) once the store covers `length` — after
/// contiguous stores at the store's end or a `length` shrink into it.
pub(crate) const ARRAY_FLAG_SPARSE: u8 = 4;

/// [`TYPE_ARRAY`] header `flags` bit: the array is being joined (`join`,
/// `Array.prototype.toString`). Set for the duration of the guest join so a
/// cyclic element joins as the empty string; cleared on every exit.
pub(crate) const ARRAY_FLAG_JOINING: u8 = 8;

/// [`TYPE_ARRAY`] header `flags` bit: the array's `length` is non-writable
/// (`defineProperty(a, "length", {writable: false})`, `freeze`), so every
/// `length` write and every store that would grow the array throws. Only set
/// on an [`ARRAY_FLAG_DICTIONARY`] array; never cleared.
pub(crate) const ARRAY_FLAG_LENGTH_READONLY: u8 = 16;

/// [`TYPE_ARRAY`] header `flags` bit: the array is in dictionary mode — it is
/// [`ARRAY_FLAG_SPARSE`] with no store (`elems = 0`), so every element is an
/// array-index key of its `props` table carrying its own attributes. Set before
/// an element takes non-default attributes, before the array becomes
/// non-extensible, and before its `length` becomes read-only; never cleared.
/// The builtin fast paths skip such an array.
pub(crate) const ARRAY_FLAG_DICTIONARY: u8 = 32;

/// TYPE BYTE of an ordinary object block: the object-family prefix alone
/// ([`OBJ_PREFIX_SIZE`] bytes, `class` byte 0) — its own properties live in the
/// [`TYPE_PROPS`] table at `props`, its prototype in `proto`. Maps to `typeof`
/// "object".
pub(crate) const TYPE_OBJECT: u8 = 2;

/// TYPE BYTE of a first-class function value: the object-family prefix, then
/// `[func_idx:u32 @16][reserved:u32 @20][env:i64 @24]` ([`FUNC_BLOCK_SIZE`]
/// bytes). Maps to `typeof` "function".
pub(crate) const TYPE_FUNCTION: u8 = 3;

/// Byte offset (from a [`TYPE_FUNCTION`] block base) of the u32 funcref-table
/// index. The following u32 at `+20` is reserved (always 0).
pub(crate) const FUNC_INDEX_OFFSET: u32 = OBJ_PREFIX_SIZE;

/// Byte offset (from a [`TYPE_FUNCTION`] block base) of the i64 closure
/// environment jsval (`undefined` for a non-capturing function).
pub(crate) const FUNC_ENV_OFFSET: u32 = OBJ_PREFIX_SIZE + 8;

/// The byte size of a [`TYPE_FUNCTION`] block.
pub(crate) const FUNC_BLOCK_SIZE: u32 = OBJ_PREFIX_SIZE + 16;

/// [`TYPE_FUNCTION`] header `flags` bit: `length`, `name`, and (for a
/// [`FUNC_FLAG_CONSTRUCTOR`]) `prototype` are not yet defined. The first
/// property operation on the function calls `__fn_materialize`, which defines
/// them from the function's [`FN_INFO_ENTRY_SIZE`]-byte info entry and clears
/// the bit.
pub(crate) const FUNC_FLAG_LAZY: u8 = 4;

/// [`TYPE_FUNCTION`] header `flags` bit: the function is a constructor (a
/// `function` declaration/expression or a class), so materialization gives it
/// a `prototype` object.
pub(crate) const FUNC_FLAG_CONSTRUCTOR: u8 = 8;

/// [`TYPE_FUNCTION`] header `flags` bit: the function is a class constructor.
/// Its `prototype` is installed by the class definition, not materialized.
pub(crate) const FUNC_FLAG_CLASS_CTOR: u8 = 16;

/// [`TYPE_FUNCTION`] header `flags` bit: the constructor allocates its own
/// `this` (a derived class: `super(..)` constructs it), so `new` skips the
/// allocation.
pub(crate) const FUNC_FLAG_SELF_ALLOC: u8 = 32;

/// [`TYPE_FUNCTION`] header `flags` bit: a bound function exotic object
/// (`Function.prototype.bind`). Its `func_idx` is the bound-call trampoline
/// and its `env` an array `[target, boundThis, ...boundArgs]`; its own
/// `length` and `name` are defined at creation (it is never `LAZY`).
pub(crate) const FUNC_FLAG_BOUND: u8 = 64;

/// [`TYPE_FUNCTION`] header `flags` bit: a generator function (`function*`
/// or a generator method). Not a constructor; materialization gives it a
/// `prototype` object inheriting `%GeneratorPrototype%` with no
/// `constructor`.
pub(crate) const FUNC_FLAG_GENERATOR: u8 = 128;

/// [`TYPE_FUNCTION`] header `flags` bit, with [`FUNC_FLAG_GENERATOR`]: an
/// async generator function, whose `prototype` inherits
/// `%AsyncGeneratorPrototype%` instead.
pub(crate) const FUNC_FLAG_ASYNC: u8 = 2;

/// Size in bytes of the shadow-stack region `[0, SHADOW_STACK_SIZE)`. The stack
/// body is `[SHADOW_FP_BIAS, SHADOW_STACK_SIZE)`, growing down from its end
/// (`$__sp` starts at `SHADOW_STACK_SIZE - SHADOW_FP_BIAS`). See DESIGN.md §4.2.
pub(crate) const SHADOW_STACK_SIZE: u32 = 1 << 20;

/// The estimated host stack bytes ([`CALL_FRAME_BASE`] ..) that active calls
/// may use before the call-stack guard throws its `RangeError`, for a host
/// with a stack of about 1 MiB (a browser, Node).
pub(crate) const HOST_STACK_BUDGET: u32 = 800 << 10;

/// [`HOST_STACK_BUDGET`] for the `jsc` runner's own, larger stack.
pub(crate) const RUNNER_STACK_BUDGET: u32 = 8 << 20;

/// The estimated host stack bytes of a user-function call without parameters
/// and locals.
pub(crate) const CALL_FRAME_BASE: u32 = 256;

/// The estimated host stack bytes each parameter adds to a call: the slot in
/// the callee's frame, and the caller's copy and outgoing argument.
pub(crate) const CALL_FRAME_PARAM: u32 = 24;

/// The estimated host stack bytes each local adds to a call.
pub(crate) const CALL_FRAME_LOCAL: u32 = 8;

/// The estimated host stack bytes of the runtime helpers between a user
/// function and an accessor, conversion method or generator body they run.
pub(crate) const HELPER_CALL_FRAMES: u32 = 1024;

/// The estimated host stack bytes of the builtin bodies between a user
/// function and the callback they call.
pub(crate) const BUILTIN_CALL_FRAMES: u32 = 2048;

/// The shadow-stack bytes the call-stack guard keeps free below a user
/// function's own frame, for the runtime helpers it calls.
pub(crate) const SHADOW_STACK_MARGIN: u32 = 1 << 16;

/// Frame-pointer bias: slot `k` is at `$fp + SHADOW_FP_BIAS + 8k`, so addresses
/// `0..8` never hold stack data and a raw ref of `0` always reads zero.
pub(crate) const SHADOW_FP_BIAS: u32 = 8;

/// Linear-memory address of the u32 holding the base of the static function
/// info table (inside the null guard below the first static string): entry
/// `func_idx` is [`FN_INFO_ENTRY_SIZE`] bytes at `base + FN_INFO_ENTRY_SIZE *
/// func_idx`, holding the function's interned `name` key at
/// [`FN_INFO_NAME_OFFSET`] and its `length` at [`FN_INFO_LENGTH_OFFSET`]
/// (`__fn_info`). `__fn_materialize` and the guest renderer read it.
pub(crate) const FN_INFO_ADDR: u32 = SHADOW_STACK_SIZE + 4;

/// The byte size of one function info entry (see [`FN_INFO_ADDR`]).
pub(crate) const FN_INFO_ENTRY_SIZE: u32 = 8;

/// Byte offset (within a function info entry) of the u32 interned `name` key.
pub(crate) const FN_INFO_NAME_OFFSET: u32 = 0;

/// Byte offset (within a function info entry) of the u32 `length`.
pub(crate) const FN_INFO_LENGTH_OFFSET: u32 = 4;

/// TYPE BYTE of a closure **environment** block (internal):
/// `[type=4][pad×3][count:u32][cell_ptr:i64 × count]`. Never a user value.
pub(crate) const TYPE_ENV: u8 = 4;

/// TYPE BYTE of a **boxed cell** (internal): `[type=5][pad×3][value:i64]`
/// holding a captured binding so closures share mutations by reference. Never a
/// user value.
pub(crate) const TYPE_CELL: u8 = 5;

/// TYPE BYTE of a `Map` handle block: the object-family prefix, then
/// `[size:u32 @16][pad:u32][entries:i64 @24]`. `size` is the logical entry count
/// (backing `.size`); `entries` is a heap jsval pointing at a [`TYPE_ARRAY`]
/// that stores the `(key, value)` pairs flattened (key at even element slots,
/// value at the following odd slot) and grows in place like any array. Maps to
/// `typeof` "object".
pub(crate) const TYPE_MAP: u8 = 6;

/// TYPE BYTE of a `Set` handle block: identical layout to [`TYPE_MAP`]. A Set reuses the same flattened
/// `(key, value)` backing with the value slot always `undefined`, so all the
/// lookup/insert/delete machinery is shared; only the type byte (and thus the
/// render label) differs. Maps to `typeof` "object".
pub(crate) const TYPE_SET: u8 = 7;

/// Byte offset (from a [`TYPE_MAP`] / [`TYPE_SET`] block base) of the u32
/// logical entry count.
pub(crate) const MAP_SIZE_OFFSET: u32 = OBJ_PREFIX_SIZE;

/// Byte offset (from a [`TYPE_MAP`] / [`TYPE_SET`] block base) of the u32
/// `index`: a raw ref to the hash index, a [`TYPE_RAW`] block
/// `[used: u32 @8][cap: u32 @12][slot: u32 x cap @16]` whose slot holds a
/// backing key slot index plus one (`0` = empty), or `0` while the backing is
/// short enough to scan.
pub(crate) const MAP_INDEX_OFFSET: u32 = OBJ_PREFIX_SIZE + 4;

/// The backing slot count (two per entry) from which a Map / Set gets its
/// hash index.
pub(crate) const MAP_INDEX_MIN_SLOTS: u32 = 16;

/// Byte offset (from a [`TYPE_MAP`] / [`TYPE_SET`] block base) of the i64
/// `entries` backing-array jsval.
pub(crate) const MAP_ENTRIES_OFFSET: u32 = OBJ_PREFIX_SIZE + 8;

/// The byte size of a [`TYPE_MAP`] / [`TYPE_SET`] handle block.
pub(crate) const MAP_BLOCK_SIZE: u32 = OBJ_PREFIX_SIZE + 16;

/// TYPE BYTE of a `Promise` block: the object-family prefix, then
/// `[state:i32 @16][reactions:u32 @20][value:i64 @24][seq:u32 @32][rejected_next:u32 @36]`.
/// `state` is one of [`PROMISE_PENDING`] / [`PROMISE_FULFILLED`] /
/// [`PROMISE_REJECTED`]; `value` is the settled fulfillment/rejection jsval
/// (`undefined` while pending); `reactions` is a raw ref to the newest
/// reaction record (a prepend list, `0` = none); `seq` is the creation
/// sequence number; `rejected_next` links the rejected-promise list. The guest
/// promise engine (`emit/promise_engine.rs`) owns all of it. Header flags:
/// [`PROMISE_FLAG_HANDLED`], [`PROMISE_FLAG_IN_REJECTED_LIST`]. Maps to
/// `typeof` "object".
#[cfg_attr(not(feature = "native-run"), allow(dead_code))]
pub(crate) const TYPE_PROMISE: u8 = 8;

/// Byte offset (from a [`TYPE_PROMISE`] block base) of the i32 `state`.
pub(crate) const PROMISE_STATE_OFFSET: u32 = OBJ_PREFIX_SIZE;

/// Byte offset (from a [`TYPE_PROMISE`] block base) of the u32 raw ref to the
/// newest reaction record (`0` = none).
pub(crate) const PROMISE_REACTIONS_OFFSET: u32 = OBJ_PREFIX_SIZE + 4;

/// Byte offset (from a [`TYPE_PROMISE`] block base) of the i64 settled `value`.
pub(crate) const PROMISE_VALUE_OFFSET: u32 = OBJ_PREFIX_SIZE + 8;

/// Byte offset (from a [`TYPE_PROMISE`] block base) of the u32 creation
/// sequence number (from the global `$__promise_seq`).
pub(crate) const PROMISE_SEQ_OFFSET: u32 = OBJ_PREFIX_SIZE + 16;

/// Byte offset (from a [`TYPE_PROMISE`] block base) of the u32 raw link in the
/// rejected-promise list (`0` = end).
pub(crate) const PROMISE_REJECTED_NEXT_OFFSET: u32 = OBJ_PREFIX_SIZE + 20;

/// The byte size of a [`TYPE_PROMISE`] block.
pub(crate) const PROMISE_BLOCK_SIZE: u32 = OBJ_PREFIX_SIZE + 24;

/// [`TYPE_PROMISE`] header flag (byte [`HEADER_FLAGS_OFFSET`]):
/// `[[PromiseIsHandled]]` — a reaction was ever registered on the promise.
pub(crate) const PROMISE_FLAG_HANDLED: u8 = 2;

/// [`TYPE_PROMISE`] header flag: the promise is linked into the
/// rejected-promise list.
pub(crate) const PROMISE_FLAG_IN_REJECTED_LIST: u8 = 4;

/// The jsval slot count of a promise reaction / job record: a [`TYPE_ENV`]
/// block that is first a reaction on a pending promise, then a queued job.
pub(crate) const REACTION_SLOTS: u32 = 6;

/// The byte size of a reaction record (`TYPE_ENV` header, count, 6 slots).
pub(crate) const REACTION_BLOCK_SIZE: u32 = HEADER_SIZE + 4 + 8 * REACTION_SLOTS;

/// Reaction slot 0: the `on_fulfilled` callback (or the async-function
/// generator handle).
pub(crate) const REACTION_ON_FULFILLED_OFFSET: u32 = HEADER_SIZE + 4;

/// Reaction slot 1: the `on_rejected` callback (`undefined` = passthrough).
pub(crate) const REACTION_ON_REJECTED_OFFSET: u32 = HEADER_SIZE + 12;

/// Reaction slot 2: the derived promise to settle (`HEAP` jsval) or
/// `undefined`.
pub(crate) const REACTION_RESULT_OFFSET: u32 = HEADER_SIZE + 20;

/// Reaction slot 3: the `kind` small integer (bit 0 [`REACTION_KIND_THENABLE`],
/// bit 1 [`REACTION_KIND_ASYNC_RESUME`], the source state once queued at
/// [`REACTION_KIND_STATE_SHIFT`]).
pub(crate) const REACTION_KIND_OFFSET: u32 = HEADER_SIZE + 28;

/// Reaction slot 4: the settlement value, written when queued.
pub(crate) const REACTION_VALUE_OFFSET: u32 = HEADER_SIZE + 36;

/// Reaction slot 5: `next`, a `HEAP | record` jsval or `0`.
pub(crate) const REACTION_NEXT_OFFSET: u32 = HEADER_SIZE + 44;

/// Reaction `kind` bit: the record is a `PromiseResolveThenableJob` (slot 0
/// the callable `then`, slot 1 the thenable, slot 2 the promise to resolve),
/// queued directly, never a reaction on a promise.
pub(crate) const REACTION_KIND_THENABLE: i32 = 1;

/// Reaction `kind` bit: the record resumes an `async` function body (slot 0
/// its generator handle, slot 2 its result promise) once the awaited promise
/// it hangs off settles.
pub(crate) const REACTION_KIND_ASYNC_RESUME: i32 = 2;

/// The shift of the source state (bits 2-3) in a queued job's `kind`.
pub(crate) const REACTION_KIND_STATE_SHIFT: i32 = 2;

/// The jsval slot count of a resolving-function pair's shared `env`: a
/// [`TYPE_ENV`] block of the promise and its `alreadyResolved` flag.
pub(crate) const RESOLVING_SLOTS: u32 = 2;

/// The byte size of a resolving-function `env` block.
pub(crate) const RESOLVING_BLOCK_SIZE: u32 = HEADER_SIZE + 4 + 8 * RESOLVING_SLOTS;

/// Resolving-function `env` slot 0: the promise the pair settles.
pub(crate) const RESOLVING_PROMISE_OFFSET: u32 = HEADER_SIZE + 4;

/// Resolving-function `env` slot 1: `alreadyResolved` (a boolean jsval).
pub(crate) const RESOLVING_DONE_OFFSET: u32 = HEADER_SIZE + 12;

/// [`TYPE_PROMISE`] `state`: the promise is unsettled.
#[cfg_attr(not(feature = "native-run"), allow(dead_code))]
pub(crate) const PROMISE_PENDING: i32 = 0;

/// [`TYPE_PROMISE`] `state`: the promise fulfilled with its `value`.
#[cfg_attr(not(feature = "native-run"), allow(dead_code))]
pub(crate) const PROMISE_FULFILLED: i32 = 1;

/// [`TYPE_PROMISE`] `state`: the promise rejected with its `value` as the reason.
#[cfg_attr(not(feature = "native-run"), allow(dead_code))]
pub(crate) const PROMISE_REJECTED: i32 = 2;

/// TYPE BYTE of a `Generator` handle block: the object-family prefix, then
/// `[sm_idx:u32 @16][state:i32 @20][done:i32 @24][pad:u32][env:i64 @32]`. `sm_idx` is the
/// funcref-table index of the generator's **state-machine** function; `state` is
/// the resume point (`0` at creation, bumped at each `yield`); `done` is `0`
/// until the body returns/falls off, then `1`; `env` is the persistent
/// **frame** — a `TYPE_ENV` block of boxed cells holding every generator local so
/// they survive across a `yield` (the SM reaches them through the ordinary
/// closure `EnvLoad`/cell path). A `function*` compiles to TWO ordinary
/// uniform-ABI functions: the CONSTRUCTOR (the name `g` binds to) that allocates
/// this block and returns it without running the body, and the STATE MACHINE
/// (`sm_idx`) that `.next(v)` drives via `call_indirect`, resuming at `state`.
/// Maps to `typeof` "object".
#[cfg_attr(not(feature = "native-run"), allow(dead_code))]
pub(crate) const TYPE_GENERATOR: u8 = 9;

/// Byte offset (from a [`TYPE_GENERATOR`] block base) of the u32 `sm_idx`
/// funcref-table index.
pub(crate) const GEN_SM_IDX_OFFSET: u32 = OBJ_PREFIX_SIZE;

/// Byte offset (from a [`TYPE_GENERATOR`] block base) of the i32 resume `state`.
pub(crate) const GEN_STATE_OFFSET: u32 = OBJ_PREFIX_SIZE + 4;

/// Byte offset (from a [`TYPE_GENERATOR`] block base) of the i32 `done` flag.
pub(crate) const GEN_DONE_OFFSET: u32 = OBJ_PREFIX_SIZE + 8;

/// Byte offset (from a [`TYPE_GENERATOR`] block base) of the u32 `limits`
/// bits ([`GEN_RUNNING`] .. [`GEN_DELEGATED_RESULT`], the [`GEN_RESUME_MODE_MASK`]
/// field), guest-only.
pub(crate) const GEN_LIMITS_OFFSET: u32 = OBJ_PREFIX_SIZE + 12;

/// Generator `limits` field: the resumption mode of a resume entered with an
/// exception pending — [`GEN_RESUME_MODE_THROW`] (the pending value is
/// thrown at the suspended `yield`) or [`GEN_RESUME_MODE_RETURN`] (it is the
/// value of a return completion injected there). Written by `throw()` /
/// `return()` (and the async generator request serving) before the resume,
/// consumed by the resumed `yield`; a resume without a pending exception is
/// `next(v)` whatever the field holds.
pub(crate) const GEN_RESUME_MODE_MASK: u32 = 0x300;

/// The shift of the [`GEN_RESUME_MODE_MASK`] field.
pub(crate) const GEN_RESUME_MODE_SHIFT: u32 = 8;

/// [`GEN_RESUME_MODE_MASK`] value: `next(v)`.
pub(crate) const GEN_RESUME_MODE_NEXT: u32 = 0;

/// [`GEN_RESUME_MODE_MASK`] value: `throw(e)`.
pub(crate) const GEN_RESUME_MODE_THROW: u32 = 1;

/// [`GEN_RESUME_MODE_MASK`] value: `return(v)`.
pub(crate) const GEN_RESUME_MODE_RETURN: u32 = 2;

/// Generator `limits` bit: the state machine is running (set around each
/// resume), so a `next()` / `return()` / `throw()` from its own body throws.
pub(crate) const GEN_RUNNING: u32 = 4;

/// Generator `limits` bit: an async generator (`async function*`), driven
/// by `%AsyncGeneratorPrototype%` through its request queue; never a sync
/// iterable.
pub(crate) const GEN_ASYNC: u32 = 8;

/// Async generator `limits` bit: the state machine's last suspend was an
/// `await` (the driver clears it before each step), not a `yield`.
pub(crate) const GEN_AWAIT: u32 = 16;

/// Async generator `limits` bit: the body is executing or awaiting (an
/// `await` or a `return()` value), so a queued request waits.
pub(crate) const GEN_BUSY: u32 = 32;

/// Generator `limits` bit, set at construction: the body has a `yield*`, so
/// a resume may pass the delegate's result object through
/// ([`GEN_DELEGATED_RESULT`]); such a handle never takes the direct
/// state-machine iteration fast path.
pub(crate) const GEN_DELEGATES: u32 = 64;

/// Generator `limits` bit: the state machine's last suspend was a `yield*`
/// step returning the delegate's result object itself (not a value to
/// wrap), which the resumer returns as-is and clears the bit.
pub(crate) const GEN_DELEGATED_RESULT: u32 = 128;

/// Byte offset (from a [`TYPE_GENERATOR`] block base) of the i64 `env` frame
/// jsval, 8-byte aligned past the `limits` word.
pub(crate) const GEN_ENV_OFFSET: u32 = OBJ_PREFIX_SIZE + 16;

/// Byte offset (from a [`TYPE_GENERATOR`] block base) of an async
/// generator's u32 request-queue head (`0` when empty), guest-only; the
/// tail follows at `+ 4`.
pub(crate) const GEN_QUEUE_OFFSET: u32 = OBJ_PREFIX_SIZE + 24;

/// The byte size of a [`TYPE_GENERATOR`] block.
pub(crate) const GEN_BLOCK_SIZE: u32 = OBJ_PREFIX_SIZE + 32;

/// TYPE BYTE of a `Date` block: the object-family prefix, then `[ms:f64 @16]`. The
/// single f64 payload is the timestamp in milliseconds since the Unix epoch — the
/// same value `Date.now()` / `d.getTime()` yield. `new Date(ms)` stores its
/// numeric argument; `new Date()` stores the WASI clock (the guest `__now`).
/// Maps to `typeof` "object".
#[cfg_attr(not(feature = "native-run"), allow(dead_code))]
pub(crate) const TYPE_DATE: u8 = 10;

/// Byte offset (from a [`TYPE_DATE`] block base) of the f64 `ms` timestamp.
pub(crate) const DATE_MS_OFFSET: u32 = OBJ_PREFIX_SIZE;

/// The byte size of a [`TYPE_DATE`] block.
pub(crate) const DATE_BLOCK_SIZE: u32 = OBJ_PREFIX_SIZE + 8;

/// TYPE BYTE of an **accessor** block (class and object-literal getters/setters):
/// `[type=11][pad×3][pad×4][getter:i64][setter:i64]`. It holds an accessor
/// property's getter and setter FUNCTION VALUES (the `undefined` bits
/// when a half is absent). It is the value of an [`ATTR_ACCESSOR`] property
/// table entry, so `__get` invokes the getter with `this = receiver` and
/// `__set` the setter. Never a program-visible value; the guest renderer renders
/// the property as `[Getter]` / `[Setter]` / `[Getter/Setter]`.
/// The two i64 payloads land 8-byte aligned at [`ACCESSOR_GET_OFFSET`] /
/// [`ACCESSOR_SET_OFFSET`]. Maps to no `typeof` (never observed directly).
#[cfg_attr(not(feature = "native-run"), allow(dead_code))]
pub(crate) const TYPE_ACCESSOR: u8 = 11;

/// Byte offset (from a [`TYPE_ACCESSOR`] block base) of the GETTER function jsval.
/// The payload begins at [`HEADER_SIZE`]; the first i64 lands 8-byte aligned at 8.
#[cfg_attr(not(feature = "native-run"), allow(dead_code))]
pub(crate) const ACCESSOR_GET_OFFSET: u32 = HEADER_SIZE + 4;

/// Byte offset (from a [`TYPE_ACCESSOR`] block base) of the SETTER function jsval,
/// the second 8-byte-aligned i64 right after [`ACCESSOR_GET_OFFSET`].
#[cfg_attr(not(feature = "native-run"), allow(dead_code))]
pub(crate) const ACCESSOR_SET_OFFSET: u32 = HEADER_SIZE + 12;

/// The byte size of a [`TYPE_ACCESSOR`] block: the header, 4 padding bytes and
/// the two getter/setter jsvals.
pub(crate) const ACCESSOR_BLOCK_SIZE: u32 = HEADER_SIZE + 4 + 8 + 8;

/// TYPE BYTE of an own-property table (internal, never a user value), the
/// block an object-family `props` slot points at:
/// `[type=12][pad][tflags:u8][watch bit:u8][count:u32 @4][cap:u32 @8][live:u32 @12]`
/// followed by `cap` [`PROP_ENTRY_SIZE`]-byte entries
/// `[key:u32][attrs:u32][value:i64]` from [`PROPS_HEADER_SIZE`]. `key` is an
/// interned string block base (`0` = a deleted entry's tombstone), `count` the
/// slots used (tombstones included) and `live` the non-tombstone entries.
/// Insertion order is slot order; growth copies the live entries into a fresh
/// table and rewrites the owner's `props`, so the owner handle never moves.
pub(crate) const TYPE_PROPS: u8 = 12;

/// Byte offset (from a [`TYPE_PROPS`] block base) of the `tflags` byte
/// ([`PROPS_HAS_INDEX_KEYS`], [`PROPS_HAS_NON_ENUM`], [`PROPS_WATCHED`]).
pub(crate) const PROPS_TFLAGS_OFFSET: u32 = 2;

/// Byte offset (from a [`TYPE_PROPS`] block base) of the u32 `count`.
pub(crate) const PROPS_COUNT_OFFSET: u32 = 4;

/// Byte offset (from a [`TYPE_PROPS`] block base) of the u32 `cap`.
pub(crate) const PROPS_CAP_OFFSET: u32 = 8;

/// Byte offset (from a [`TYPE_PROPS`] block base) of the u32 `live`.
pub(crate) const PROPS_LIVE_OFFSET: u32 = 12;

/// The byte size of a [`TYPE_PROPS`] table header; entry `k` starts at
/// `PROPS_HEADER_SIZE + PROP_ENTRY_SIZE * k`.
pub(crate) const PROPS_HEADER_SIZE: u32 = 16;

/// The byte size of one [`TYPE_PROPS`] entry.
pub(crate) const PROP_ENTRY_SIZE: u32 = 16;

/// Byte offset (within a [`TYPE_PROPS`] entry) of the u32 interned key.
pub(crate) const PROP_KEY_OFFSET: u32 = 0;

/// Byte offset (within a [`TYPE_PROPS`] entry) of the u32 `attrs`.
pub(crate) const PROP_ATTRS_OFFSET: u32 = 4;

/// Byte offset (within a [`TYPE_PROPS`] entry) of the i64 value (a data value,
/// or a [`TYPE_ACCESSOR`] pointer when [`ATTR_ACCESSOR`] is set).
pub(crate) const PROP_VALUE_OFFSET: u32 = 8;

/// [`TYPE_PROPS`] `tflags` bit: some key is a canonical array index (its
/// string carries [`STR_FLAG_ARRAY_INDEX`]), so own-key enumeration must list
/// the integer keys first, ascending.
pub(crate) const PROPS_HAS_INDEX_KEYS: u8 = 1;

/// [`TYPE_PROPS`] `tflags` bit: some entry lacks [`ATTR_ENUMERABLE`].
pub(crate) const PROPS_HAS_NON_ENUM: u8 = 2;

/// [`TYPE_PROPS`] `tflags` bit: the table belongs to a watched intrinsic
/// (DESIGN.md §6.4); its byte [`PROPS_WATCH_BIT_OFFSET`] holds the intrinsic's
/// dirty-bit index. A rebuilt table keeps both.
pub(crate) const PROPS_WATCHED: u8 = 4;

/// [`TYPE_PROPS`] `tflags` bit: some key is a [`TYPE_SYMBOL`] block, so string
/// key enumeration must skip it and symbol enumeration has entries to list.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const PROPS_HAS_SYMBOL_KEYS: u8 = 8;

/// Byte offset (from a [`TYPE_PROPS`] block base) of a watched table's u8
/// dirty-bit index.
pub(crate) const PROPS_WATCH_BIT_OFFSET: u32 = 3;

/// TYPE BYTE of an array element store (internal, never a user value), the
/// block a [`TYPE_ARRAY`] handle's `elems` slot points at:
/// `[type=13][pad×3][cap:u32 @4]` followed by `cap` element jsvals from
/// [`ELEMS_DATA_OFFSET`] (`8 + 8 * cap` bytes). Slots at and past the owner's
/// `length` are unused.
pub(crate) const TYPE_ELEMS: u8 = 13;

/// Byte offset (from a [`TYPE_ELEMS`] block base) of the u32 `cap`.
pub(crate) const ELEMS_CAP_OFFSET: u32 = HEADER_SIZE;

/// Byte offset (from a [`TYPE_ELEMS`] block base) of element 0; element `i`
/// is the jsval at `ELEMS_DATA_OFFSET + 8 * i`.
pub(crate) const ELEMS_DATA_OFFSET: u32 = 8;

/// TYPE BYTE of a Symbol primitive: a heap block under the single [`HEAP`]
/// tag, so its jsval's low 32 bits double as a property key (a `u32` block
/// pointer, like an interned string's). `typeof` is `"symbol"`. Layout:
/// `[type=14][gc][flags][class=0][reserved:u32 = 0][description:i64]`, the
/// description (a string jsval or `undefined`) at
/// [`SYMBOL_DESCRIPTION_OFFSET`], [`SYMBOL_BLOCK_SIZE`] bytes. The flags are
/// [`SYMBOL_FLAG_REGISTERED`] and [`SYMBOL_FLAG_PRIVATE`]; bits `1` and `2`
/// stay clear so a symbol key
/// never looks like an interned string ([`STR_FLAG_INTERNED`]) or an array
/// index ([`STR_FLAG_ARRAY_INDEX`]), and the reserved word at offset 4 reads
/// as "no own properties" if a symbol is mistaken for an object-family block.
/// The description is immutable; identity is the block address. Well-known
/// symbols are static blocks in the realm image.
pub(crate) const TYPE_SYMBOL: u8 = 14;

/// TYPE BYTE of a `BigInt` primitive (DESIGN.md §6.10.1): a heap block under
/// the single [`HEAP`] tag, `[type=21][gc][flags][class=0][len:u32][limbs]`:
/// the magnitude as `len` little-endian `u32` limbs from
/// [`BIGINT_DATA_OFFSET`], the sign in [`BIGINT_FLAG_NEG`]. Every reachable
/// block is canonical (nonzero top limb; `0n` is `len = 0`, sign clear) and
/// immutable. A collector leaf. `typeof` is `"bigint"`.
pub(crate) const TYPE_BIGINT: u8 = 21;

/// [`TYPE_BIGINT`] header `flags` bit: the value is negative.
pub(crate) const BIGINT_FLAG_NEG: u8 = 1;

/// Byte offset (from a [`TYPE_BIGINT`] block base) of the u32 limb count; the
/// same offset as [`STR_LEN_OFFSET`], so `len != 0` is `ToBoolean` for both.
pub(crate) const BIGINT_LEN_OFFSET: u32 = 4;

/// Byte offset (from a [`TYPE_BIGINT`] block base) of limb 0.
pub(crate) const BIGINT_DATA_OFFSET: u32 = 8;

/// The most limbs a `BigInt` may have (2^24 bits): a larger result throws
/// `RangeError: Maximum BigInt size exceeded`.
pub(crate) const BIGINT_MAX_LIMBS: u32 = 1 << 19;

const _: () = assert!(BIGINT_LEN_OFFSET == STR_LEN_OFFSET);

/// TYPE BYTE of an internal raw buffer: `[type=19][pad×3][len:u32][data]`,
/// a collector leaf whose `len` bytes from offset `8` hold no references (the
/// grown intern table, the `Math.sumPrecise` accumulator, the console render
/// output, path and ref buffers). Never a user value.
pub(crate) const TYPE_RAW: u8 = 19;

/// TYPE BYTE of a Proxy exotic object (DESIGN.md §6.11): `[type=20][gc]
/// [flags][class][props:u32 @4][proto:i64 @8 = null][func_idx:u32 @16]
/// [reserved:u32][env:i64 @24][target:i64 @32][handler:i64 @40]`. The
/// flags are [`FUNC_FLAG_CONSTRUCTOR`] and [`FUNC_FLAG_SELF_ALLOC`] when the
/// target is a constructor; the class byte is [`PROXY_CLASS_CALLABLE`] when
/// it is callable. `props` holds private-name entries only; `target` and
/// `handler` are `null` once revoked. Not in the object family: every
/// property helper takes its proxy path first. Maps to `typeof` "object"
/// ("function" when callable).
pub(crate) const TYPE_PROXY: u8 = 20;

/// Byte offset (from a [`TYPE_PROXY`] block base) of the `[[ProxyTarget]]`
/// jsval.
pub(crate) const PROXY_TARGET_OFFSET: u32 = 32;

/// Byte offset (from a [`TYPE_PROXY`] block base) of the `[[ProxyHandler]]`
/// jsval.
pub(crate) const PROXY_HANDLER_OFFSET: u32 = 40;

/// The byte size of a [`TYPE_PROXY`] block.
pub(crate) const PROXY_BLOCK_SIZE: u32 = 48;

/// [`TYPE_PROXY`] class byte (offset [`HEADER_CLASS_OFFSET`]): the target was
/// callable at creation.
pub(crate) const PROXY_CLASS_CALLABLE: u8 = 1;

/// [`TYPE_PROXY`] class byte (offset [`HEADER_CLASS_OFFSET`]): a module
/// namespace exotic object (DESIGN.md §7.11), whose `target` is its table of
/// binding cells and whose `handler` is the array of its keys.
pub(crate) const PROXY_CLASS_NAMESPACE: u8 = 2;

// A proxy keeps a function's call fields where `call_indirect` reads them.
const _: () = assert!(FUNC_INDEX_OFFSET == 16 && FUNC_ENV_OFFSET == 24);
const _: () = assert!(PROXY_HANDLER_OFFSET + 8 == PROXY_BLOCK_SIZE);

/// TYPE BYTE of a `WeakMap` handle (design/runtime-memory.md §6.2): the
/// object-family prefix, then `[weak_next:u32 @16][entries:u32 @20]
/// [live:u32 @24][pad:u32]`. `weak_next` is collector scratch (the link of
/// the cycle's weak-collection list, `0` outside a collection); `entries` is
/// a raw ref to a [`TYPE_ELEMS`] store flagged [`ELEMS_FLAG_WEAK`] holding
/// `(key, value)` pairs at slots `2i`, `2i + 1` (`0` until the first `set`);
/// `live` counts the pairs whose key is not `HOLE`. A deleted or never used
/// pair is `(HOLE, undefined)`. Maps to `typeof` "object".
pub(crate) const TYPE_WEAKMAP: u8 = 15;

/// TYPE BYTE of a `WeakSet` handle: the [`TYPE_WEAKMAP`] layout with keys
/// only (one slot per key, `HOLE` when deleted or unused).
pub(crate) const TYPE_WEAKSET: u8 = 16;

/// Byte offset (from a [`TYPE_WEAKMAP`] / [`TYPE_WEAKSET`] block base) of the
/// u32 collector link.
pub(crate) const WEAK_NEXT_OFFSET: u32 = OBJ_PREFIX_SIZE;

/// Byte offset (from a [`TYPE_WEAKMAP`] / [`TYPE_WEAKSET`] block base) of the
/// u32 raw ref to the entry store.
pub(crate) const WEAK_ENTRIES_OFFSET: u32 = OBJ_PREFIX_SIZE + 4;

/// Byte offset (from a [`TYPE_WEAKMAP`] / [`TYPE_WEAKSET`] block base) of the
/// u32 live entry count.
pub(crate) const WEAK_LIVE_OFFSET: u32 = OBJ_PREFIX_SIZE + 8;

/// The byte size of a [`TYPE_WEAKMAP`] / [`TYPE_WEAKSET`] handle block.
pub(crate) const WEAK_BLOCK_SIZE: u32 = OBJ_PREFIX_SIZE + 16;

/// [`TYPE_ELEMS`] header `flags` bit (byte [`HEADER_FLAGS_OFFSET`]): the
/// store is the entry store of a weak collection. Tracing it visits nothing
/// (its keys are weak, its values ephemerons), so neither a mark-stack drain
/// nor an overflow rescan makes its entries strong.
pub(crate) const ELEMS_FLAG_WEAK: u8 = 1;

/// TYPE BYTE of a `WeakRef` (design/runtime-memory.md §6.3): the
/// object-family prefix, then `[weak_next:u32 @16][pad:u32][target:i64 @24]`.
/// `weak_next` is collector scratch (the link of the cycle's `WeakRef` list,
/// `0` outside a collection); `target` is the weakly held object or symbol,
/// `undefined` once the collector cleared it. Maps to `typeof` "object".
pub(crate) const TYPE_WEAKREF: u8 = 17;

/// Byte offset (from a [`TYPE_WEAKREF`] block base) of the `target` jsval.
pub(crate) const WEAKREF_TARGET_OFFSET: u32 = OBJ_PREFIX_SIZE + 8;

/// The byte size of a [`TYPE_WEAKREF`] block.
pub(crate) const WEAKREF_BLOCK_SIZE: u32 = OBJ_PREFIX_SIZE + 16;

/// TYPE BYTE of a `FinalizationRegistry` (design/runtime-memory.md §6.4):
/// the object-family prefix, then `[weak_next:u32 @16][cells:u32 @20]
/// [cleanup:i64 @24][flags:u32 @32][job_next:u32 @36]`. `weak_next` is
/// collector scratch (the cycle's registry list); `cells` is a raw ref to a
/// [`TYPE_ELEMS`] store flagged [`ELEMS_FLAG_WEAK`] of `(target, held,
/// token)` triples at slots `3i..3i + 3` (`0` until the first `register`);
/// `cleanup` is the strong callback; `flags` holds
/// [`FINREG_FLAG_JOB_QUEUED`]; `job_next` links the registry into the
/// pending cleanup-job list `$__fin_jobs` (`0` ends it). A cell whose target
/// was collected is empty (`target = HOLE`, `held` kept for the cleanup); an
/// unused or removed cell is `(undefined, undefined, undefined)`. Maps to
/// `typeof` "object".
pub(crate) const TYPE_FINREG: u8 = 18;

/// Byte offset (from a [`TYPE_FINREG`] block base) of the u32 raw ref to
/// the cell store.
pub(crate) const FINREG_CELLS_OFFSET: u32 = OBJ_PREFIX_SIZE + 4;

/// Byte offset (from a [`TYPE_FINREG`] block base) of the `cleanup` jsval.
pub(crate) const FINREG_CLEANUP_OFFSET: u32 = OBJ_PREFIX_SIZE + 8;

/// Byte offset (from a [`TYPE_FINREG`] block base) of the u32 flags.
pub(crate) const FINREG_FLAGS_OFFSET: u32 = OBJ_PREFIX_SIZE + 16;

/// Byte offset (from a [`TYPE_FINREG`] block base) of the u32 raw link in
/// the cleanup-job list.
pub(crate) const FINREG_JOB_NEXT_OFFSET: u32 = OBJ_PREFIX_SIZE + 20;

/// The byte size of a [`TYPE_FINREG`] block.
pub(crate) const FINREG_BLOCK_SIZE: u32 = OBJ_PREFIX_SIZE + 24;

/// [`TYPE_FINREG`] `flags` bit: the registry is on the `$__fin_jobs` list
/// (a cleanup job is queued).
pub(crate) const FINREG_FLAG_JOB_QUEUED: u32 = 1;

// Type byte `20` is [`TYPE_PROXY`] and `21` [`TYPE_BIGINT`]; `22` and `23` are
// spare (DESIGN.md §5.2); the binary-data kinds start at `24`.

/// TYPE BYTE of an `ArrayBuffer` (DESIGN.md §5.2): the object-family
/// prefix, then `[data:u32 @16][byte_length:u32 @20][max_byte_length:u32
/// @24][reserved:u32]`. `data` is a raw ref to the [`TYPE_RAW`] block holding
/// the bytes (its `len` is the capacity), `0` when detached or never needed;
/// a fixed-length buffer has `max_byte_length == byte_length`; a detached one
/// has all three `0` and [`AB_FLAG_DETACHED`]. Maps to `typeof` "object".
pub(crate) const TYPE_ARRAYBUFFER: u8 = 24;

/// TYPE BYTE of a typed array (DESIGN.md §5.2); `ArrayBuffer.isView` tests
/// it.
pub(crate) const TYPE_TYPEDARRAY: u8 = 25;

/// TYPE BYTE of a `DataView` (DESIGN.md §5.2); `ArrayBuffer.isView` tests
/// it.
pub(crate) const TYPE_DATAVIEW: u8 = 26;

/// Byte offset (from a [`TYPE_ARRAYBUFFER`] block base) of the u32 raw ref
/// to the byte block.
pub(crate) const AB_DATA_OFFSET: u32 = OBJ_PREFIX_SIZE;

/// Byte offset (from a [`TYPE_ARRAYBUFFER`] block base) of the u32 byte
/// length.
pub(crate) const AB_BYTE_LENGTH_OFFSET: u32 = OBJ_PREFIX_SIZE + 4;

/// Byte offset (from a [`TYPE_ARRAYBUFFER`] block base) of the u32 maximum
/// byte length.
pub(crate) const AB_MAX_BYTE_LENGTH_OFFSET: u32 = OBJ_PREFIX_SIZE + 8;

/// The byte size of a [`TYPE_ARRAYBUFFER`] block.
pub(crate) const AB_BLOCK_SIZE: u32 = OBJ_PREFIX_SIZE + 16;

/// [`TYPE_ARRAYBUFFER`] header `flags` bit (byte [`HEADER_FLAGS_OFFSET`]):
/// the buffer is resizable (never cleared, a detached resizable buffer stays
/// resizable).
pub(crate) const AB_FLAG_RESIZABLE: u8 = 2;

/// [`TYPE_ARRAYBUFFER`] header `flags` bit: the buffer is detached.
pub(crate) const AB_FLAG_DETACHED: u8 = 4;

/// The largest `ArrayBuffer` byte length (and `maxByteLength`): `2^29`, the
/// whole linear-memory cap [`MEMORY_MAX_PAGES`].
pub(crate) const BYTE_LENGTH_MAX: u32 = 1 << 29;

/// Byte offset (from a [`TYPE_TYPEDARRAY`] block base) of the u32 raw ref to
/// the viewed [`TYPE_ARRAYBUFFER`] block (never `0`).
pub(crate) const TA_BUFFER_OFFSET: u32 = OBJ_PREFIX_SIZE;

/// Byte offset (from a [`TYPE_TYPEDARRAY`] block base) of the u8 element kind
/// (DESIGN.md §6.2).
pub(crate) const TA_KIND_OFFSET: u32 = OBJ_PREFIX_SIZE + 4;

/// Byte offset (from a [`TYPE_TYPEDARRAY`] block base) of the u8 `log2` of
/// the element size.
pub(crate) const TA_SHIFT_OFFSET: u32 = OBJ_PREFIX_SIZE + 5;

/// Byte offset (from a [`TYPE_TYPEDARRAY`] block base) of the u32
/// `[[ByteOffset]]`.
pub(crate) const TA_BYTE_OFFSET_OFFSET: u32 = OBJ_PREFIX_SIZE + 8;

/// Byte offset (from a [`TYPE_TYPEDARRAY`] block base) of the u32
/// `[[ArrayLength]]` (kept `0` when length-tracking).
pub(crate) const TA_LENGTH_OFFSET: u32 = OBJ_PREFIX_SIZE + 12;

/// The byte size of a [`TYPE_TYPEDARRAY`] block.
pub(crate) const TA_BLOCK_SIZE: u32 = OBJ_PREFIX_SIZE + 16;

/// [`TYPE_TYPEDARRAY`] header `flags` bit: `[[ArrayLength]]` is `auto` (the
/// view tracks its resizable buffer's length).
pub(crate) const TA_FLAG_LENGTH_TRACKING: u8 = 2;

/// [`TYPE_TYPEDARRAY`] header `flags` bit: the buffer was resizable at
/// construction (`IsTypedArrayFixedLength` is false); never cleared.
pub(crate) const TA_FLAG_RESIZABLE_BUFFER: u8 = 4;

/// Byte offset (from a [`TYPE_DATAVIEW`] block base) of the u32 raw ref to
/// the viewed [`TYPE_ARRAYBUFFER`] block (DESIGN.md §5.2).
pub(crate) const DV_BUFFER_OFFSET: u32 = OBJ_PREFIX_SIZE;

/// Byte offset (from a [`TYPE_DATAVIEW`] block base) of the u32 byte offset
/// into the buffer.
pub(crate) const DV_BYTE_OFFSET_OFFSET: u32 = OBJ_PREFIX_SIZE + 4;

/// Byte offset (from a [`TYPE_DATAVIEW`] block base) of the u32 byte length
/// (`0`, ignored, when length-tracking).
pub(crate) const DV_BYTE_LENGTH_OFFSET: u32 = OBJ_PREFIX_SIZE + 8;

/// The byte size of a [`TYPE_DATAVIEW`] block.
pub(crate) const DV_BLOCK_SIZE: u32 = OBJ_PREFIX_SIZE + 16;

/// [`TYPE_DATAVIEW`] header `flags` bit: the view tracks its buffer's length
/// (`[[ByteLength]]` is `auto`).
pub(crate) const DV_FLAG_LENGTH_TRACKING: u8 = 2;

/// [`TYPE_DATAVIEW`] header `flags` bit: the buffer was resizable at
/// construction (never cleared).
pub(crate) const DV_FLAG_RESIZABLE_BUFFER: u8 = 4;

/// Byte offset (from a [`TYPE_SYMBOL`] block base) of the `description` jsval
/// (an `i64`: a string jsval or `undefined`).
#[cfg_attr(not(feature = "native-run"), allow(dead_code))]
pub(crate) const SYMBOL_DESCRIPTION_OFFSET: u32 = 8;

/// Byte size of a [`TYPE_SYMBOL`] block.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const SYMBOL_BLOCK_SIZE: u32 = 16;

/// [`TYPE_SYMBOL`] header `flags` bit (byte [`HEADER_FLAGS_OFFSET`]): the
/// symbol is in the `Symbol.for` registry (its description is the registry
/// key), so `Symbol.keyFor` returns the description. A registered symbol
/// cannot be held weakly (`CanBeHeldWeakly`).
pub(crate) const SYMBOL_FLAG_REGISTERED: u8 = 4;

/// [`TYPE_SYMBOL`] header `flags` bit: the symbol is a private name (`#x`,
/// DESIGN.md §7.6), never registered and never yielded by an expression. A
/// property keyed by one is invisible to every key walk, and `__define` adds
/// it to a non-extensible object.
pub(crate) const SYMBOL_FLAG_PRIVATE: u8 = 8;

/// Property `attrs` bit: a data property's value may be reassigned (ignored
/// for an accessor).
pub(crate) const ATTR_WRITABLE: u32 = 1;

/// Property `attrs` bit: the key is listed by own-key enumeration.
pub(crate) const ATTR_ENUMERABLE: u32 = 2;

/// Property `attrs` bit: the property may be deleted or redefined.
pub(crate) const ATTR_CONFIGURABLE: u32 = 4;

/// Property `attrs` bit: the value is a [`TYPE_ACCESSOR`] getter/setter pair.
pub(crate) const ATTR_ACCESSOR: u32 = 8;

/// The `attrs` of a data property created by assignment or a literal:
/// writable, enumerable, and configurable.
pub(crate) const ATTRS_DEFAULT: u32 = ATTR_WRITABLE | ATTR_ENUMERABLE | ATTR_CONFIGURABLE;

/// String header `flags` bit (byte [`HEADER_FLAGS_OFFSET`]): the block is the
/// canonical interned block for its content, so it may be used as a property
/// key by pointer.
pub(crate) const STR_FLAG_INTERNED: u8 = 1;

/// String header `flags` bit: the content is a canonical array index
/// (`"0"` or a nonzero digit followed by digits, value `< 2^32 - 1`). Set at
/// intern time.
pub(crate) const STR_FLAG_ARRAY_INDEX: u8 = 2;

/// String header `flags` bit: the data is UTF-16LE code units (`2 * len`
/// bytes); absent, it is Latin-1 bytes (`len` bytes). Canonical: set iff some
/// unit is above `0xFF`. It shares bit `4` with [`SYMBOL_FLAG_REGISTERED`],
/// which cannot collide: string paths read it only on a [`TYPE_STRING`]
/// block, and a symbol key never reaches them (unlike `1` / `2`, which key
/// paths test on any key block).
pub(crate) const STR_FLAG_TWO_BYTE: u8 = 4;

/// String header `flags` bit: the data is not in the block but in a shared
/// append buffer. The block is [`STR_BUF_BLOCK_SIZE`] bytes and holds at
/// [`STR_DATA_OFFSET`] the address the data would have a block base at (the
/// data starts [`STR_DATA_OFFSET`] bytes after it), [`STR_BUF_BIAS`] past the
/// buffer. `len` and [`STR_FLAG_TWO_BYTE`] are as for any string.
pub(crate) const STR_FLAG_BUFFERED: u8 = 16;

/// The byte size of a [`STR_FLAG_BUFFERED`] string block.
pub(crate) const STR_BUF_BLOCK_SIZE: u32 = 16;

/// Distance from an append buffer to the address its strings hold. The buffer
/// is a [`TYPE_RAW`] block: header | `used: u32` @4 | `cap: u32` @8 | pad |
/// data @16, `used` and `cap` in data bytes. A string whose data ends at
/// `used` is extended in place: no other string reads the bytes past it.
pub(crate) const STR_BUF_BIAS: u32 = 8;

/// Byte offset of an append buffer's `used` (see [`STR_BUF_BIAS`]).
pub(crate) const STR_BUF_USED_OFFSET: u32 = 4;

/// Byte offset of an append buffer's `cap` (see [`STR_BUF_BIAS`]).
pub(crate) const STR_BUF_CAP_OFFSET: u32 = 8;

/// The shortest concatenation, in code units, that goes to an append buffer.
pub(crate) const STR_BUF_MIN: u32 = 256;

/// The most spare bytes a new append buffer gets.
pub(crate) const STR_BUF_MAX_SLACK: u32 = 16 << 20;

/// Byte offset of a [`TYPE_STRING`] block's `len: u32`, the length in UTF-16
/// code units (the JS `.length`). String block = header | `len: u32` @4 |
/// data @8 (Latin-1 bytes, or UTF-16LE units with [`STR_FLAG_TWO_BYTE`];
/// elsewhere with [`STR_FLAG_BUFFERED`]).
pub(crate) const STR_LEN_OFFSET: u32 = 4;

/// Byte offset of a [`TYPE_STRING`] block's data (see [`STR_LEN_OFFSET`]).
pub(crate) const STR_DATA_OFFSET: u32 = 8;

/// The wasm global index of the `this`-binding carrier (`__this`, i64, initial
/// value `undefined`). A method call `obj.m(args)` sets it to the receiver
/// immediately before the `call_indirect`; every function/arrow prologue
/// snapshots it into a function-local `this` slot at entry; and a plain
/// (non-method) call resets it to `undefined`. It follows the
/// completion-routing globals (indices `0..=4`), so it is index `5`. Internal —
/// never exported, since the run stage never reads it.
pub(crate) const THIS_GLOBAL_INDEX: u32 = 5;

/// The import module of the four WASI preview-1 functions.
pub(crate) const WASI_MODULE: &str = "wasi_snapshot_preview1";

/// The WASI `fd_write` import.
pub(crate) const WASI_FD_WRITE_NAME: &str = "fd_write";

/// The WASI `clock_time_get` import.
pub(crate) const WASI_CLOCK_TIME_GET_NAME: &str = "clock_time_get";

/// The WASI `random_get` import.
pub(crate) const WASI_RANDOM_GET_NAME: &str = "random_get";

/// The WASI `proc_exit` import.
pub(crate) const WASI_PROC_EXIT_NAME: &str = "proc_exit";

/// The command-module entry point export.
pub(crate) const START_EXPORT_NAME: &str = "_start";

/// Address of the static WASI scratch area, 40 bytes: one iovec, `nwritten`,
/// the 8-byte clock result and the 16-byte random seed buffer.
pub(crate) const WASI_SCRATCH: u32 = SHADOW_STACK_SIZE + 8;

/// Address of the `nwritten` word of the WASI scratch area.
pub(crate) const WASI_NWRITTEN: u32 = WASI_SCRATCH + 8;

/// Address of the 8-byte `clock_time_get` result in the WASI scratch area.
pub(crate) const WASI_CLOCK: u32 = WASI_SCRATCH + 16;

/// Address of the 16-byte `random_get` seed buffer in the WASI scratch area.
pub(crate) const WASI_SEED: u32 = WASI_SCRATCH + 24;

/// Address of the static iovec of [`OOM_LINE`], right after the scratch area.
pub(crate) const OOM_IOVEC: u32 = WASI_SCRATCH + 40;

/// Address of the [`OOM_LINE`] bytes, right after its iovec.
pub(crate) const OOM_LINE_ADDR: u32 = OOM_IOVEC + 8;

/// The line `__alloc` writes to fd 2 before `proc_exit(1)` when an
/// out-of-memory finds the reserve already spent (design/runtime-memory.md
/// §5.8).
pub(crate) const OOM_LINE: &str = "Uncaught RangeError: out of memory\n";

/// Address of 8 zero bytes after the [`OOM_LINE`] bytes, read as an empty
/// one-byte [`TYPE_STRING`] block: the dummy result a string-building helper
/// returns when its variable-size allocation fails (out of memory,
/// design/runtime-memory.md §5.8) while the `RangeError` is pending.
pub(crate) const OOM_EMPTY_STR: u32 = OOM_LINE_ADDR + 40;

/// Address of the static decimal-conversion scratch, 784 bytes: the
/// `num_digits`, `decimal_point` and `truncated` words, the end index of the
/// last parsed literal, then the 768-digit buffer.
pub(crate) const DEC_SCRATCH: u32 = OOM_EMPTY_STR + 8;

/// Address of the 23 exact `f64` powers of ten (`10^0..=10^22`).
pub(crate) const DEC_POW10: u32 = DEC_SCRATCH + 784;

/// Address of the 65-entry `u16` decimal left-shift table.
pub(crate) const DEC_SHIFT_TABLE: u32 = DEC_POW10 + 184;

/// Address of the packed decimal digits of `5^1..=5^63`.
pub(crate) const DEC_POW5: u32 = DEC_SHIFT_TABLE + 130;

/// Byte length of the digits at [`DEC_POW5`].
pub(crate) const DEC_POW5_LEN: u32 = 1440;

/// Address of the 19-entry table of decimal-conversion shift steps.
pub(crate) const DEC_POWERS: u32 = DEC_POW5 + DEC_POW5_LEN;

/// Address of the static `0n` block (8 bytes: the [`TYPE_BIGINT`] type byte,
/// `len = 0`), in the alignment slack between [`DEC_POWERS`] and
/// [`NUM_SCRATCH_ADDR`]: every zero `BigInt` result, and the dummy result of a
/// `BigInt` helper that throws.
pub(crate) const BIGINT_ZERO: u32 = align_up(DEC_POWERS + 19, BLOCK_ALIGN);

const _: () = assert!(BIGINT_ZERO + 8 <= NUM_SCRATCH_ADDR);

/// The first address after the fixed static area, where the string blocks begin.
pub(crate) const STATIC_AREA_END: u32 = GC_MARK_STACK + GC_MARK_STACK_SIZE;

/// The size of a GC page: one 64 KiB wasm page. The heap starts at the first
/// page boundary after the static region (design/runtime-memory.md §5.1).
pub(crate) const GC_PAGE_SIZE: u32 = 1 << 16;

/// Rounds `x` up to a multiple of `align` (a power of two).
pub(crate) const fn align_up(x: u32, align: u32) -> u32 {
    (x + align - 1) & !(align - 1)
}

/// The byte size of the allocator's static state, from [`GC_PAGE_TABLE`] to
/// [`STATIC_AREA_END`]: the page table, the three `u32[GC_CLASS_COUNT]`
/// arrays and the mark stack.
const GC_STATIC_SIZE: u32 = GC_PAGE_TABLE_SIZE + 3 * 4 * GC_CLASS_COUNT + GC_MARK_STACK_SIZE;

/// Address of the GC page table, after the Ryu tables: one byte per wasm page
/// ([`GC_PAGE_TABLE_SIZE`] bytes), indexed by `address >> 16`. A code is `0`
/// (not heap: the shadow stack, the static region and pages above the
/// frontier), a small-page class `1..=`[`GC_CLASS_COUNT`],
/// [`GC_PAGE_LARGE_HEAD`], [`GC_PAGE_LARGE_TAIL`] or [`GC_PAGE_FREE`].
///
/// The three `u32[GC_CLASS_COUNT]` arrays are 228 bytes (≡ 4 mod 8), so the
/// area's end is rounded up to [`BLOCK_ALIGN`] and the padding sits before
/// the page table: [`GC_MARK_STACK`], [`STATIC_AREA_END`] and every static
/// block after it (the `Math` block, the string blobs) stay 8-aligned.
pub(crate) const GC_PAGE_TABLE: u32 = align_up(
    RYU_TABLES_ADDR + RYU_TABLES_SIZE + GC_STATIC_SIZE,
    BLOCK_ALIGN,
) - GC_STATIC_SIZE;

const _: () = assert!(STATIC_AREA_END - GC_PAGE_TABLE == GC_STATIC_SIZE);
const _: () = assert!(GC_MARK_STACK.is_multiple_of(BLOCK_ALIGN));
const _: () = assert!(STATIC_AREA_END.is_multiple_of(BLOCK_ALIGN));

/// The byte size of [`GC_PAGE_TABLE`]: one entry per page up to
/// [`MEMORY_MAX_PAGES`] (8 KiB).
pub(crate) const GC_PAGE_TABLE_SIZE: u32 = 8192;

/// Page-table code: the first page of a large span (its pre-header holds the
/// span's page count at [`GC_LARGE_PAGES_OFFSET`]).
pub(crate) const GC_PAGE_LARGE_HEAD: u8 = 0xFE;

/// Page-table code: a page in use that is not a small page nor a large-span
/// head: a large span's tail pages, and every page `__gc_take_pages` hands out
/// until its caller re-codes it.
pub(crate) const GC_PAGE_LARGE_TAIL: u8 = 0xFD;

/// Page-table code: a page in the free-page pool (contents stale; zeroed when
/// taken again).
pub(crate) const GC_PAGE_FREE: u8 = 0xFC;

/// The number of small size classes: `16..=256` by 16 (classes `1..=16`),
/// then `512`, `1024`, `2048` (classes `17..=19`). See [`gc_size_class`].
pub(crate) const GC_CLASS_COUNT: u32 = 19;

/// The largest small-block size; a larger request takes a large span.
pub(crate) const GC_SMALL_MAX: u32 = 2048;

/// Address of the per-class free-list heads, a static `u32[GC_CLASS_COUNT]`
/// after the page table: class `c` at `GC_FREE_HEADS + 4 * (c - 1)`, `0` =
/// empty. Each free slot links the next at [`GC_FREE_NEXT_OFFSET`].
pub(crate) const GC_FREE_HEADS: u32 = GC_PAGE_TABLE + GC_PAGE_TABLE_SIZE;

/// Address of the per-class current pages, a static `u32[GC_CLASS_COUNT]`
/// after the free-list heads: the small page class `c` bump-allocates from
/// (`0` = none yet).
pub(crate) const GC_CUR_PAGES: u32 = GC_FREE_HEADS + 4 * GC_CLASS_COUNT;

/// Address of the class size table, a static `u32[GC_CLASS_COUNT]` (data
/// segment) after the current pages: class `c`'s slot size at
/// `GC_CLASS_SIZES + 4 * (c - 1)`.
pub(crate) const GC_CLASS_SIZES: u32 = GC_CUR_PAGES + 4 * GC_CLASS_COUNT;

/// Address of the collector's static mark stack (`u32` block bases) after the
/// class size table: every collection starts on it, so marking always makes
/// progress even when no page is left; a deeper stack moves to pages from the
/// pool (design/runtime-memory.md §5.4).
pub(crate) const GC_MARK_STACK: u32 = GC_CLASS_SIZES + 4 * GC_CLASS_COUNT;

/// The byte size of [`GC_MARK_STACK`] (1024 entries).
pub(crate) const GC_MARK_STACK_SIZE: u32 = 4096;

/// The byte size of a small page's header; slots start right after it.
pub(crate) const GC_PAGE_HEADER_SIZE: u32 = 16;

/// Small-page header: the u32 class (`1..=GC_CLASS_COUNT`).
pub(crate) const GC_PAGE_CLASS_OFFSET: u32 = 0;

/// Small-page header: the u32 bump address, the first never-allocated slot
/// (slots from it to the page end are zero).
pub(crate) const GC_PAGE_BUMP_OFFSET: u32 = 4;

/// Small-page header: the u32 count of slots that survived the last sweep.
/// Offset 12 is reserved.
pub(crate) const GC_PAGE_LIVE_OFFSET: u32 = 8;

/// The byte size of a large span's pre-header; the block starts after it.
pub(crate) const GC_LARGE_HEADER_SIZE: u32 = 16;

/// Large-span pre-header: the u32 page count of the span.
pub(crate) const GC_LARGE_PAGES_OFFSET: u32 = 0;

/// Large-span pre-header: the u32 link to the next large span (`0` = end),
/// headed by `$__gc_large`.
pub(crate) const GC_LARGE_NEXT_OFFSET: u32 = 4;

/// TYPE BYTE of a free small slot: `[0xFF][0][0][0][next_free:u32 @4]`. Never
/// a user value, never traced.
pub(crate) const TYPE_FREE: u8 = 0xFF;

/// Byte offset (from a [`TYPE_FREE`] slot) of the u32 link to the next free
/// slot of the same class (`0` = end).
pub(crate) const GC_FREE_NEXT_OFFSET: u32 = 4;

/// The minimum allocation budget between collections, in bytes (4 MiB, Q13):
/// after a collection `$__gc_debt = max(GC_MIN_BUDGET, $__gc_live)`.
pub(crate) const GC_MIN_BUDGET: u32 = 4 << 20;

/// The out-of-memory reserve in pages (`GC_RESERVE` = 256 KiB,
/// design/runtime-memory.md §5.8): held out of the page pool so the first
/// out-of-memory can still hand small requests a block while its
/// `RangeError` unwinds.
pub(crate) const GC_RESERVE_PAGES: u32 = 4;

/// The small size class of a `size`-byte request (`1..=GC_CLASS_COUNT`), or
/// `0` for a large request (`size > GC_SMALL_MAX`): `size <= 256` gives
/// `(size + 15) >> 4`, else `17 + ceil_log2(size) - 9`.
pub(crate) const fn gc_size_class(size: u32) -> u32 {
    if size <= 256 {
        (size + 15) >> 4
    } else if size <= GC_SMALL_MAX {
        40 - (size - 1).leading_zeros()
    } else {
        0
    }
}

/// The slot size of small class `class` (`1..=GC_CLASS_COUNT`).
pub(crate) const fn gc_class_size(class: u32) -> u32 {
    if class <= 16 {
        class << 4
    } else {
        256 << (class - 16)
    }
}

/// Address of the static `Number` formatting scratch, right after the
/// decimal-conversion tables, 16-aligned.
pub(crate) const NUM_SCRATCH_ADDR: u32 = (DEC_POWERS + 19 + 15) & !15;

/// Size of [`NUM_SCRATCH_ADDR`].
pub(crate) const NUM_SCRATCH_SIZE: u32 = 2048;

/// Address of the static Ryu power-of-5 tables, right after the scratch.
pub(crate) const RYU_TABLES_ADDR: u32 = NUM_SCRATCH_ADDR + NUM_SCRATCH_SIZE;

/// Size of the Ryu tables (828 bytes), rounded up to keep the string blocks
/// aligned.
pub(crate) const RYU_TABLES_SIZE: u32 = 832;

/// The name under which the module exports its linear memory (the WASI
/// imports read and write guest buffers through it).
pub(crate) const MEMORY_EXPORT_NAME: &str = "memory";

/// The linear-memory cap in 64 KiB wasm pages (512 MiB), declared as the
/// module's memory `maximum`: an `__alloc` that cannot grow memory within it is
/// out of memory.
pub(crate) const MEMORY_MAX_PAGES: u64 = 8192;

#[cfg(test)]
#[path = "abi_drift_tests.rs"]
mod drift_tests;
