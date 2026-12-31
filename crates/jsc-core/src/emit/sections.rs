#[allow(clippy::wildcard_imports)]
use super::*;
use registry::{Core, Group, Sig, Tail};

/// Build the module's type and function sections and resolve the [`Helpers`].
///
/// Function 0 is `main` (`() -> i64`, type 0). Every boxed user function shares the ONE
/// uniform-ABI signature `(a0..a_{K-1}, env, argc) -> i64` (type 1, `K` = [`ARG_SLOTS`],
/// all `i64`), so a single `call_indirect` type serves them all; user function
/// `i` (0-based) is wasm function `i + 1`. The runtime helpers follow, declared
/// by [`registry::declare`].
/// The WASI import signatures, in import order.
const IMPORT_SIGS: [Sig; IMPORT_FUNC_COUNT as usize] = {
    use ValType::{I32, I64};
    [
        (&[I32, I32, I32, I32], &[I32]), // fd_write(fd, iovs, iovs_len, nwritten)
        (&[I32, I64, I32], &[I32]),      // clock_time_get(id, precision, time)
        (&[I32, I32], &[I32]),           // random_get(buf, buf_len)
        (&[I32], &[]),                   // proc_exit(rval)
    ]
};

pub(super) fn build_type_and_function_sections<'a>(
    program: &'a IrProgram,
    boxed: usize,
    unwind: &'a RefCell<Unwind>,
    layout: FnLayout,
) -> (
    TypeSection,
    FunctionSection,
    Helpers<'a>,
    [u32; IMPORT_FUNC_COUNT as usize],
) {
    let mut types = TypeSection::new();
    let mut functions = FunctionSection::new();
    types.ty().function([], [ValType::I64]); // type 0: main
    functions.function(0);

    let n = boxed;
    let fn_type = declare_user_functions(program, boxed, &mut types, &mut functions);

    // Every DEFINED function index is shifted up by IMPORT_FUNC_COUNT because the
    // WASI imports occupy the lowest function indices: `main` is function
    // `IMPORT_FUNC_COUNT`, user function `i` is `i + 1 + IMPORT_FUNC_COUNT`, and
    // the helpers follow in [`registry`] order.
    let first = IMPORT_FUNC_COUNT + 1 + u32::try_from(program.functions.len()).unwrap_or(u32::MAX);
    let core = |helper: Core| first + helper as u32;
    let has_binary = program_has_binary(program);
    let helpers = Helpers {
        unwind,
        stack_guard: None,
        alloc: core(Core::Alloc),
        concat: core(Core::Concat),
        str_eq: core(Core::StrEq),
        str_cmp: core(Core::StrCmp),
        str_index: core(Core::StrIndex),
        str_hash: core(Core::StrHash),
        intern_slot: core(Core::InternSlot),
        intern_find: core(Core::InternFind),
        intern: core(Core::Intern),
        index_value: core(Core::IndexValue),
        index_string: core(Core::IndexString),
        to_key: core(Core::ToKey),
        prop_find: core(Core::PropFind),
        define: core(Core::Define),
        get: core(Core::Get),
        set: core(Core::Set),
        has: core(Core::Has),
        delete: core(Core::Delete),
        own_keys: core(Core::OwnKeys),
        for_in_keys: core(Core::ForInKeys),
        copy_data: core(Core::CopyData),
        array_push: core(Core::ArrayPush),
        array_concat: core(Core::ArrayConcat),
        json_escape: core(Core::JsonEscape),
        json_str: core(Core::JsonStr),
        same_value_zero: core(Core::SameValueZero),
        array_search: core(Core::ArraySearch),
        map_find: core(Core::MapFind),
        map_set: core(Core::MapSet),
        map_get: core(Core::MapGet),
        map_has: core(Core::MapHas),
        map_delete: core(Core::MapDelete),
        loose_eq: core(Core::LooseEq),
        str_to_array: core(Core::StrToArray),
        json_ws: core(Core::JsonWs),
        json_throw: core(Core::JsonThrow),
        json_string: core(Core::JsonString),
        json_number: core(Core::JsonNumber),
        json_value: core(Core::JsonValue),
        json_array: core(Core::JsonArray),
        json_object: core(Core::JsonObject),
        json_parse: core(Core::JsonParse),
        gen_to_array: core(Core::GenToArray),
        nullish_throw: core(Core::NullishThrow),
        prop_throw: core(Core::PropThrow),
        box_f64: core(Core::BoxF64),
        to_number: core(Core::ToNumber),
        dtoa: Group::Dtoa.base(first),
        now: Group::Tail.base(first) + Tail::Now as u32,
        new_string: Group::Ctor.base(first),
        // The settler funcref-TABLE slots sit right after the `n` user-function
        // slots (`0..n`), so slots `n` and `n + 1`.
        settle_resolve_slot: u32::try_from(n).unwrap_or(u32::MAX),
        settle_reject_slot: u32::try_from(n).unwrap_or(u32::MAX).saturating_add(1),
        fn_type,
        // A proxy trap runs user code at any property access, as a getter
        // does (DESIGN.md §6.11); a BigInt typed-array element read may run
        // out of memory, leaving a `RangeError` pending (DESIGN.md §6.3); a
        // `RegExp` reads its `source` / `flags` / flag getters off
        // `%RegExp.prototype%` (design/regexp.md §6.4).
        has_accessors: program_has_accessors(program)
            || program_has_proxies(program)
            || program_has_regexp(program)
            || (has_binary && program_has_bigint(program)),
        dirty_tracking: program_tests_dirty_bits(program),
        raw_json_gate: raw_json_gate(program),
        binary: if has_binary {
            BinaryData::Reachable
        } else {
            BinaryData::Unreachable
        },
        proxy_gate: proxy_gate(program),
        reflect_gate: reflect_gate(program),
        bigint_gate: bigint_gate(program),
        regexp_gate: regexp_gate(program),
        disposal_gate: disposal_gate(program),
        name_gates: name_gates(program),
        unicode: layout.unicode,
        fn_info: layout.info,
    };
    let import_types = registry::declare(&mut types, &mut functions, fn_type, &IMPORT_SIGS);
    let import_types = std::array::from_fn(|i| import_types.get(i).copied().unwrap_or(0));

    (types, functions, helpers, import_types)
}

/// Declare the user functions of `program`, the first `boxed` under the uniform
/// type (whose index this returns), and their types.
fn declare_user_functions(
    program: &IrProgram,
    boxed: usize,
    types: &mut TypeSection,
    functions: &mut FunctionSection,
) -> u32 {
    // The uniform function type (type 1) and its `K` argument slots:
    // every function's `params` is the K argument slots plus the
    // ABI_TRAILING_PARAMS (env, argc) slots.
    let fn_type: u32 = 1;
    let leading = ARG_SLOTS + ABI_TRAILING_PARAMS; // K args + env + argc
    types
        .ty()
        .function(vec![ValType::I64; leading as usize], [ValType::I64]);
    for _ in 0..boxed {
        functions.function(fn_type);
    }
    // A direct function takes exactly its own parameters: one type per count.
    let mut direct_types = HashMap::new();
    for function in &program.functions[boxed..] {
        let ty = *direct_types.entry(function.params).or_insert_with(|| {
            let ty = types.len();
            types
                .ty()
                .function(vec![ValType::I64; function.params as usize], [ValType::I64]);
            ty
        });
        functions.function(ty);
    }
    fn_type
}

/// Build the module's global section: the page frontier (`$__heap_ptr`,
/// index [`HEAP_PTR_GLOBAL`], starting at `heap_start`, the first 64 KiB page
/// boundary after the static region, so the allocator never overwrites it),
/// followed by the exception-unwinding globals — the
/// pending flag (`$exc_pending`, i32) and the in-flight value (`$exc_value`, i64),
/// both zero-initialized. A `throw` sets the latter two; every throwing call site
/// checks the flag to unwind. Two further zero-initialized globals — the
/// pending-completion kind (`$cf_kind`, i32) and routed return value
/// (`$cf_value`, i64) — carry a `return`/`break`/`continue` through the `finally`
/// clauses it must run.
pub(super) fn build_globals(
    heap_start: i32,
    intern: &InternTable,
    gc: gc::GcLayout,
) -> GlobalSection {
    let mut globals = GlobalSection::new();
    let mut_i32 = |init| {
        (
            GlobalType {
                val_type: ValType::I32,
                mutable: true,
                shared: false,
            },
            ConstExpr::i32_const(init),
        )
    };
    let mut_i64 = || {
        (
            GlobalType {
                val_type: ValType::I64,
                mutable: true,
                shared: false,
            },
            ConstExpr::i64_const(0),
        )
    };
    let (heap_ty, heap_init) = mut_i32(heap_start);
    globals.global(heap_ty, &heap_init);
    let (pending_ty, pending_init) = mut_i32(0);
    globals.global(pending_ty, &pending_init);
    let (exc_val_ty, exc_val_init) = mut_i64();
    globals.global(exc_val_ty, &exc_val_init);
    // The pending-completion globals: the kind ($cf_kind, i32) and the
    // routed return value ($cf_value, i64), driving a return/break/continue
    // through the `finally` clauses it must run. Internal, not exported.
    let (cf_kind_ty, cf_kind_init) = mut_i32(0);
    globals.global(cf_kind_ty, &cf_kind_init);
    let (cf_val_ty, cf_val_init) = mut_i64();
    globals.global(cf_val_ty, &cf_val_init);
    // The `this`-binding carrier ($__this, i64, index THIS_GLOBAL). Init to
    // the `undefined` bits (NOT zero) so `this` reads `undefined` before any method
    // call sets it. Internal, not exported.
    globals.global(
        GlobalType {
            val_type: ValType::I64,
            mutable: true,
            shared: false,
        },
        &ConstExpr::i64_const(UNDEFINED_BITS),
    );
    // The `JSON.parse` cursor globals (data offset, position, length; all i32),
    // zero-initialized and set at each `__json_parse` entry.
    for _ in 0..3 {
        let (ty, init) = mut_i32(0);
        globals.global(ty, &init);
    }
    // The intern-table globals (base, cap, count; all i32), initialized to the
    // compile-time table in the data segment.
    for init in [intern.base, intern.cap, intern.count] {
        let (ty, init) = mut_i32(init);
        globals.global(ty, &init);
    }
    // The `new.target` carrier ($__new_target, i64, index NEW_TARGET_GLOBAL),
    // `undefined` until a `new` sets it. Internal, not exported.
    globals.global(
        GlobalType {
            val_type: ValType::I64,
            mutable: true,
            shared: false,
        },
        &ConstExpr::i64_const(UNDEFINED_BITS),
    );
    // The spread-argument carrier ($__spread_args, i64, index
    // SPREAD_ARGS_GLOBAL), `undefined` until a spread call sets it. Internal.
    globals.global(
        GlobalType {
            val_type: ValType::I64,
            mutable: true,
            shared: false,
        },
        &ConstExpr::i64_const(UNDEFINED_BITS),
    );
    // The intrinsics dirty bits ($__intrinsics_dirty, i32, index
    // DIRTY_GLOBAL), all clear at startup and never cleared. Internal.
    let (dirty_ty, dirty_init) = mut_i32(0);
    globals.global(dirty_ty, &dirty_init);
    // The renderer's output buffer, recursion path and ref table (all i32, 0).
    for _ in OUT_BUF_GLOBAL..SP_GLOBAL {
        let (ty, init) = mut_i32(0);
        globals.global(ty, &init);
    }
    // The shadow-stack pointer ($__sp, i32, index SP_GLOBAL), empty at startup.
    let (sp_ty, sp_init) = mut_i32((abi::SHADOW_STACK_SIZE - abi::SHADOW_FP_BIAS).cast_signed());
    globals.global(sp_ty, &sp_init);
    // The `Math.random` state (i64, 0 = not seeded yet).
    for _ in RNG0_GLOBAL..JOB_HEAD_GLOBAL {
        let (ty, init) = mut_i64();
        globals.global(ty, &init);
    }
    // The promise engine: `$__job_head`, `$__job_tail`, `$__promise_seq`,
    // `$__rejected_head` (all i32, 0).
    for _ in JOB_HEAD_GLOBAL..GC_DEBT_GLOBAL {
        let (ty, init) = mut_i32(0);
        globals.global(ty, &init);
    }
    // The collector: `$__gc_debt` (the initial budget, an allocation count
    // of `0` under `gc_stress`), `$__gc_live`, `$__gc_epoch` (1), `$__gc_busy`,
    // `$__gc_free_pages`, `$__gc_large`, then the mark stack's `$__gc_stack`,
    // `$__gc_stack_top`, `$__gc_stack_end` and `$__gc_overflow` (set by each
    // collection), `$__gc_reserve` (taken by the first collection), the
    // weak list heads `$__gc_weak`, `$__gc_weak_refs`, `$__gc_weak_regs` (1,
    // the empty list's sentinel), then `$__kept_objects` and `$__fin_jobs`
    // (0, none); then `$__stack_used` and the RegExp `$__rx_fold`,
    // `$__rx_stack`, `$__rx_props`, `$__rx_strings` and `$__rx_names` (0).
    let budget = if gc.stress == 0 {
        abi::GC_MIN_BUDGET.cast_signed()
    } else {
        0
    };
    for init in [
        budget, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0,
    ] {
        let (ty, init) = mut_i32(init);
        globals.global(ty, &init);
    }
    // The module-cell pointers (i64, index `MODULE_CELL_GLOBAL_BASE + n`), set in
    // `main`'s prologue before any user code runs.
    for _ in 0..gc.module_cells {
        let (ty, init) = mut_i64();
        globals.global(ty, &init);
    }
    // `$__gc_stress_count` (i32, 0), only under a `gc_stress` interval
    // above 1 ([`gc::GcLayout::stress_count_global`]).
    if gc.stress_count_global().is_some() {
        let (ty, init) = mut_i32(0);
        globals.global(ty, &init);
    }
    globals
}

/// Build the data section: first the `passive` `RegExp` segments (indices
/// `0..`, design/regexp.md §3.8), then from the string-literal offset map one
/// active segment per literal, each a string block `[type][gc][flags][class][len:u32 LE][data]`
/// written at its compile-time offset in canonical form ([`str_data`]; `len`
/// counts code units), its `flags` already `INTERNED`, plus `TWO_BYTE` for
/// UTF-16 data and `ARRAY_INDEX` for a canonical index spelling, in ascending
/// offset order for deterministic output, then the intern table's u32 slots,
/// the function data, the realm image, and the Unicode tables. The static
/// `0n` is written only when `bigints` (DESIGN.md §6.10.9): otherwise only
/// the stubbed kernels would name it.
pub(super) fn emit_data_section(
    offsets: &StrOffsets,
    intern: &InternTable,
    functions: &[IrFunction],
    layout: FnLayout,
    bigints: bool,
    passive: [Vec<u8>; 4],
) -> DataSection {
    let mut segments: Vec<(&JsStr, i32)> = offsets.iter().collect();
    segments.sort_by_key(|(_, offset)| *offset);
    let mut data = DataSection::new();
    // The passive RegExp segments first: `memory.init` names them by index
    // (design/regexp.md §3.8).
    for bytes in passive {
        data.passive(bytes);
    }
    // The static out-of-memory line and its iovec.
    let line = abi::OOM_LINE.as_bytes();
    let mut oom = Vec::with_capacity(8 + line.len());
    oom.extend_from_slice(&abi::OOM_LINE_ADDR.to_le_bytes());
    oom.extend_from_slice(&u32::try_from(line.len()).unwrap_or(0).to_le_bytes());
    oom.extend_from_slice(line);
    data.active(0, &ConstExpr::i32_const(abi::OOM_IOVEC.cast_signed()), oom);
    data.active(
        0,
        &ConstExpr::i32_const(abi::RYU_TABLES_ADDR.cast_signed()),
        dtoa::tables(),
    );
    data.active(
        0,
        &ConstExpr::i32_const(abi::DEC_POW10.cast_signed()),
        strtod::tables(),
    );
    data.active(
        0,
        &ConstExpr::i32_const(abi::GC_CLASS_SIZES.cast_signed()),
        gc::class_sizes(),
    );
    for (text, offset) in segments {
        data.active(0, &ConstExpr::i32_const(offset), str_block(text));
    }
    // The static `0n` and the BigInt literal blocks.
    if bigints {
        data.active(
            0,
            &ConstExpr::i32_const(abi::BIGINT_ZERO.cast_signed()),
            [abi::TYPE_BIGINT],
        );
    }
    let mut bigints: Vec<(&BigIntKey, i32)> = offsets
        .bigints
        .iter()
        .map(|(key, offset)| (key, *offset))
        .collect();
    bigints.sort_by_key(|(_, offset)| *offset);
    for (key, offset) in bigints {
        data.active(0, &ConstExpr::i32_const(offset), bigint_block(key));
    }
    let table: Vec<u8> = intern
        .slots
        .iter()
        .flat_map(|slot| slot.to_le_bytes())
        .collect();
    data.active(0, &ConstExpr::i32_const(intern.base), table);
    emit_fn_data(&mut data, offsets, functions, layout);
    let first_builtin_slot = u32::try_from(functions.len() + 2).unwrap_or(u32::MAX);
    data.active(
        0,
        &ConstExpr::i32_const(layout.realm),
        realm::image(layout.realm, first_builtin_slot, offsets),
    );
    data.active(0, &ConstExpr::i32_const(layout.unicode), unicode::data());
    data
}

/// The static block of the interned string `text`: the `TYPE_STRING` type
/// byte, a zero `gc` byte, the `flags` (`INTERNED`, plus `TWO_BYTE` /
/// `ARRAY_INDEX`), a zero `class` byte, `len` in code units, then
/// [`str_data`].
pub(super) fn str_block(text: &JsStr) -> Vec<u8> {
    let data = str_data(text);
    let mut blob = Vec::with_capacity(abi::STR_DATA_OFFSET as usize + data.len());
    let mut flags = abi::STR_FLAG_INTERNED;
    if is_two_byte(text) {
        flags |= abi::STR_FLAG_TWO_BYTE;
    }
    if is_array_index(text.as_units()) {
        flags |= abi::STR_FLAG_ARRAY_INDEX;
    }
    blob.extend_from_slice(&[u8::try_from(TYPE_STRING).unwrap_or(0), 0, flags]);
    blob.resize(abi::STR_LEN_OFFSET as usize, 0);
    let len = u32::try_from(text.len()).unwrap_or(u32::MAX);
    blob.extend_from_slice(&len.to_le_bytes());
    blob.extend_from_slice(&data);
    blob
}

/// The static block of the `BigInt` literal `(neg, limbs)` (DESIGN.md
/// §6.10.1): the `TYPE_BIGINT` header with `BIGINT_FLAG_NEG` for a negative
/// value, the limb count, then the little-endian limbs.
fn bigint_block((neg, limbs): &BigIntKey) -> Vec<u8> {
    let flags = if *neg { abi::BIGINT_FLAG_NEG } else { 0 };
    let mut blob = vec![abi::TYPE_BIGINT, 0, flags, 0];
    let len = u32::try_from(limbs.len()).unwrap_or(u32::MAX);
    blob.extend_from_slice(&len.to_le_bytes());
    for limb in limbs {
        blob.extend_from_slice(&limb.to_le_bytes());
    }
    blob
}

/// Lay out the function data: the `__fn_info` table base at
/// [`abi::FN_INFO_ADDR`], one `[name key][length]` info entry per function
/// (then the two settlers' and the builtins'), and one static `TYPE_FUNCTION`
/// block per function — the single object of a top-level declaration
/// ([`IrNode::DeclFunc`]), created `LAZY` with no properties,
/// `%Function.prototype%` as its prototype, and an `undefined` environment.
fn emit_fn_data(
    data: &mut DataSection,
    offsets: &StrOffsets,
    functions: &[IrFunction],
    layout: FnLayout,
) {
    data.active(
        0,
        &ConstExpr::i32_const(abi::FN_INFO_ADDR.cast_signed()),
        layout.info.to_le_bytes(),
    );
    let mut info = Vec::with_capacity(functions.len() * abi::FN_INFO_ENTRY_SIZE as usize);
    let mut blocks = Vec::with_capacity(functions.len() * abi::FUNC_BLOCK_SIZE as usize);
    let anonymous = offsets.get("").copied().unwrap_or(HEAP_BASE);
    let function_proto = realm::intrinsic_addr_bits(layout.realm, Intrinsic::FunctionPrototype);
    for (index, func) in (0u32..).zip(functions) {
        let name = offsets
            .get_str(&func.info.name)
            .copied()
            .unwrap_or(HEAP_BASE);
        info.extend_from_slice(&name.to_le_bytes());
        info.extend_from_slice(&func.info.length.to_le_bytes());
        blocks.extend_from_slice(&[abi::TYPE_FUNCTION, 0, fn_flags(func.info.kind), 0]);
        blocks.extend_from_slice(&0u32.to_le_bytes());
        blocks.extend_from_slice(&function_proto.to_le_bytes());
        blocks.extend_from_slice(&index.to_le_bytes());
        blocks.extend_from_slice(&0u32.to_le_bytes());
        blocks.extend_from_slice(&abi::UNDEFINED.to_le_bytes());
    }
    // The two `new Promise` settlers (table slots `n`, `n + 1`): anonymous,
    // `length` 1.
    for _ in 0..2 {
        info.extend_from_slice(&anonymous.to_le_bytes());
        info.extend_from_slice(&1u32.to_le_bytes());
    }
    for builtin in Builtin::ALL {
        let name = offsets.get(builtin.name()).copied().unwrap_or(HEAP_BASE);
        info.extend_from_slice(&name.to_le_bytes());
        info.extend_from_slice(&builtin.length().to_le_bytes());
    }
    data.active(0, &ConstExpr::i32_const(layout.info), info);
    data.active(0, &ConstExpr::i32_const(layout.blocks), blocks);
}

/// The header `flags` a fresh function object of `kind` is created with:
/// `LAZY`, plus `CONSTRUCTOR` (and `CLASS_CTOR` / `SELF_ALLOC`) or
/// `GENERATOR` per its kind.
pub(super) fn fn_flags(kind: FnKind) -> u8 {
    abi::FUNC_FLAG_LAZY
        | match kind {
            FnKind::Plain => 0,
            FnKind::Generator => abi::FUNC_FLAG_GENERATOR,
            FnKind::AsyncGenerator => abi::FUNC_FLAG_GENERATOR | abi::FUNC_FLAG_ASYNC,
            FnKind::Constructor => abi::FUNC_FLAG_CONSTRUCTOR,
            FnKind::Class => abi::FUNC_FLAG_CONSTRUCTOR | abi::FUNC_FLAG_CLASS_CTOR,
            FnKind::DerivedClass => {
                abi::FUNC_FLAG_CONSTRUCTOR | abi::FUNC_FLAG_CLASS_CTOR | abi::FUNC_FLAG_SELF_ALLOC
            }
        }
}

/// Collect every distinct string literal in `program` and assign each a
/// compile-time byte offset in linear memory.
///
/// Literals are placed from [`HEAP_BASE`] in first-appearance order, each
/// occupying its canonical [`str_block`] padded up to [`BLOCK_ALIGN`] so
/// every blob base is 8-aligned. Identical literals (equal code units) are
/// deduplicated onto one offset. Returns the offset map plus the first free
/// offset after all literal data (8-aligned), where the intern table is placed.
pub(super) fn collect_strings(program: &IrProgram) -> (StrOffsets, i32) {
    // Without binary data the binary-data builtins are stubs that look up no
    // strings (DESIGN.md §4.2).
    let binary = program_has_binary(program);
    // Without the `bigints` gate (DESIGN.md §6.10.9) the `BigInt` builtins
    // and kernels are stubs and every BigInt arm of the always-present
    // helpers is left out, so no BigInt-only string is looked up.
    let bigints = program_has_bigint(program);
    // Nor, without the disposal gate (DESIGN.md §7.10.5), the disposal
    // builtins (`%SuppressedError%`'s IR body).
    let disposal = program_has_disposal(program);
    // A closed name gate's builtins are stubs that look up no strings
    // (DESIGN.md §6.4).
    let gates = name_gates(program);
    let fragments: Vec<IrNode> = Builtin::ALL
        .into_iter()
        .filter(|b| binary || !b.is_binary())
        .filter(|b| disposal || !b.is_disposal())
        .filter_map(builtins::fragment)
        .chain(builtins::fragments(binary, gates))
        .collect();
    // `"length"` is always interned: the property helpers compare a key against
    // it to resolve a string's or array's exotic `length`.
    let mut strs = Strs::default();
    strs.add(INDEX_LENGTH_KEY);
    // The realm's strings, the builtin bodies' strings, the Error instance
    // `stack` key, a function object's materialized keys and every function's
    // `name`.
    let realm_strs = realm::strings()
        .chain(builtins::strings(binary, bigints, gates))
        .chain(convert::strings())
        .chain(bigints.then(bigint::strings).into_iter().flatten())
        .chain(bigints.then(bigint::op_strings).into_iter().flatten())
        .chain(dtoa::STRINGS)
        .chain(render::STRINGS)
        .chain((program.entry == EntryKind::AsyncModule).then_some(UNSETTLED_AWAIT))
        .chain([STACK_KEY, STACK_OVERFLOW_MSG, STACK_OVERFLOW_STACK])
        .chain(FN_KEYS)
        .chain(builtins::gated_strings(
            program_has_proxies(program),
            program_has_reflect(program),
        ))
        .chain(
            program_has_regexp(program)
                .then(|| {
                    regexp::strings()
                        .chain(builtins::regexp_strings())
                        .chain([builtins::TAG_REGEXP])
                })
                .into_iter()
                .flatten(),
        )
        .chain(
            disposal
                .then(builtins::disposal_strings)
                .into_iter()
                .flatten(),
        );
    for text in realm_strs {
        strs.add(text);
    }
    for func in &program.functions {
        strs.add_units(&func.info.name);
    }
    // The namespace builtins' IR bodies.
    for fragment in &fragments {
        collect_node(fragment, &mut strs);
    }
    for stmt in &program.stmts {
        collect_stmt(stmt, &mut strs);
    }
    for func in &program.functions {
        for stmt in &func.body {
            collect_stmt(stmt, &mut strs);
        }
        // A generator state machine carries its code in segments, not `body`:
        // walk each segment's statements and its terminator value.
        if let Some(segments) = &func.machine {
            for segment in segments {
                for stmt in &segment.stmts {
                    collect_stmt(stmt, &mut strs);
                }
                match &segment.term {
                    crate::ir::GenTerm::Yield { value, .. }
                    | crate::ir::GenTerm::Branch { cond: value, .. }
                    | crate::ir::GenTerm::Return(Some(value)) => {
                        collect_node(value, &mut strs);
                    }
                    crate::ir::GenTerm::Return(None) | crate::ir::GenTerm::Jump(_) => {}
                }
            }
        }
    }

    let mut offsets = StrOffsets::default();
    let mut next = HEAP_BASE;
    for text in strs.order {
        // Each blob is the block header, the 4-byte length, then the data:
        // `len` bytes, or `2 * len` for a two-byte string, padded to 8.
        let blob_len = STR_DATA_OFFSET + i32::try_from(str_data(&text).len()).unwrap_or(i32::MAX);
        offsets.strs.insert(text, next);
        next = next
            .saturating_add(blob_len)
            .saturating_add(BLOCK_ALIGN - 1)
            & -BLOCK_ALIGN;
    }
    // The BigInt literals (DESIGN.md §6.10.1) follow, one static
    // `TYPE_BIGINT` block per distinct value; `0n` is `abi::BIGINT_ZERO`.
    for key in strs.bigints {
        let blob_len = i32::try_from(bigint_block(&key).len()).unwrap_or(i32::MAX);
        offsets.bigints.insert(key, next);
        next = next
            .saturating_add(blob_len)
            .saturating_add(BLOCK_ALIGN - 1)
            & -BLOCK_ALIGN;
    }
    (offsets, next)
}

/// The `(neg, limbs)` key of a static `BigInt` block (canonical form).
pub(crate) type BigIntKey = (bool, Box<[u32]>);

/// The compile-time offset of every static string block ([`collect_strings`]),
/// keyed on the string's code units, and of every static `BigInt` literal block
/// (the `BigIntOffsets` table of DESIGN.md §6.10.1), keyed on its value.
#[derive(Debug, Clone, Default)]
pub(crate) struct StrOffsets {
    strs: HashMap<JsStr, i32>,
    bigints: HashMap<BigIntKey, i32>,
}

impl StrOffsets {
    /// The block offset of the compiler-built string `text`.
    pub(crate) fn get(&self, text: &str) -> Option<&i32> {
        let offset = self.peek_ref(text);
        if let Some(offset) = offset {
            shake::note_string(*offset);
        }
        offset
    }

    /// The block offset of the string `text`.
    pub(crate) fn get_str(&self, text: &JsStr) -> Option<&i32> {
        let offset = self.strs.get(text.as_units());
        if let Some(offset) = offset {
            shake::note_string(*offset);
        }
        offset
    }

    fn peek_ref(&self, text: &str) -> Option<&i32> {
        let units: Vec<u16> = text.encode_utf16().collect();
        self.strs.get(units.as_slice())
    }

    /// The jsval bits of the `BigInt` literal `(neg, limbs)`: the static
    /// [`abi::BIGINT_ZERO`] for `0n`, else its literal block.
    pub(crate) fn bigint_bits(&self, neg: bool, limbs: &[u32]) -> i64 {
        let offset = if limbs.is_empty() {
            abi::BIGINT_ZERO.cast_signed()
        } else {
            self.bigints
                .get(&(neg, Box::from(limbs)))
                .copied()
                .unwrap_or(abi::BIGINT_ZERO.cast_signed())
        };
        HEAP_BITS | i64::from(offset)
    }

    /// [`Self::get`] without recording the lookup for [`shake`].
    pub(crate) fn peek(&self, text: &str) -> Option<i32> {
        self.peek_ref(text).copied()
    }

    /// The number of static strings.
    pub(crate) fn len(&self) -> usize {
        self.strs.len()
    }

    /// Every `(string, block offset)` pair, in no particular order.
    pub(crate) fn iter(&self) -> impl Iterator<Item = (&JsStr, i32)> {
        self.strs.iter().map(|(text, offset)| (text, *offset))
    }
}

impl FromIterator<(JsStr, i32)> for StrOffsets {
    fn from_iter<I: IntoIterator<Item = (JsStr, i32)>>(entries: I) -> Self {
        Self {
            strs: entries.into_iter().collect(),
            bigints: HashMap::new(),
        }
    }
}

/// The distinct strings [`collect_strings`] places, in first-appearance order.
#[derive(Debug, Default)]
pub(super) struct Strs<'a> {
    order: Vec<JsStr>,
    seen: HashSet<JsStr>,
    /// The compiler-built strings already added, to skip re-encoding them.
    seen_str: HashSet<&'a str>,
    /// The distinct nonzero `BigInt` literals, in first-appearance order.
    bigints: Vec<BigIntKey>,
}

impl<'a> Strs<'a> {
    /// Record the compiler-built string `text` unless already seen.
    fn add(&mut self, text: &'a str) {
        if self.seen_str.insert(text) {
            self.add_units(&JsStr::from(text));
        }
    }

    /// Record the nonzero `BigInt` literal `(neg, limbs)` unless already seen.
    fn add_bigint(&mut self, neg: bool, limbs: &[u32]) {
        if !limbs.is_empty() && !self.bigints.iter().any(|(n, l)| *n == neg && **l == *limbs) {
            self.bigints.push((neg, Box::from(limbs)));
        }
    }

    /// Record the string `text` unless already seen.
    fn add_units(&mut self, text: &JsStr) {
        if !self.seen.contains(text) {
            self.seen.insert(text.clone());
            self.order.push(text.clone());
        }
    }
}

/// Whether the canonical block of `text` is two-byte: some code unit is above
/// `0xFF` (else every unit fits one Latin-1 byte).
pub(super) fn is_two_byte(text: &JsStr) -> bool {
    text.as_units().iter().any(|&unit| unit > 0xFF)
}

/// A static string's block data in canonical form: UTF-16LE units when
/// [`is_two_byte`], else one Latin-1 byte per unit.
pub(super) fn str_data(text: &JsStr) -> Vec<u8> {
    let units = text.as_units();
    if is_two_byte(text) {
        units.iter().flat_map(|unit| unit.to_le_bytes()).collect()
    } else {
        units.iter().map(|&unit| unit.to_le_bytes()[0]).collect()
    }
}

/// Walk one statement, recording each distinct string literal in appearance
/// order (see [`collect_strings`]).
pub(super) fn collect_stmt<'a>(stmt: &'a IrStmt, strs: &mut Strs<'a>) {
    match stmt {
        IrStmt::Decl { init, .. } => collect_node(init, strs),
        IrStmt::Expr(node) => collect_node(node, strs),
        IrStmt::Return(value) => {
            if let Some(node) = value {
                collect_node(node, strs);
            }
        }
        IrStmt::If {
            cond,
            then_body,
            else_body,
        } => {
            collect_node(cond, strs);
            for stmt in then_body.iter().chain(else_body) {
                collect_stmt(stmt, strs);
            }
        }
        IrStmt::While {
            cond, body, update, ..
        } => {
            collect_node(cond, strs);
            for stmt in body.iter().chain(update) {
                collect_stmt(stmt, strs);
            }
        }
        IrStmt::Switch { disc, cases, .. } => {
            collect_node(disc, strs);
            for case in cases {
                if let Some(test) = &case.test {
                    collect_node(test, strs);
                }
                for stmt in &case.body {
                    collect_stmt(stmt, strs);
                }
            }
        }
        IrStmt::Labeled { body, .. } => {
            for stmt in body {
                collect_stmt(stmt, strs);
            }
        }
        IrStmt::Break(_) | IrStmt::Continue(_) => {}
        IrStmt::Try {
            body,
            catch_body,
            finally_body,
        } => {
            let clauses = catch_body.iter().chain(finally_body).flatten();
            for stmt in body.iter().chain(clauses) {
                collect_stmt(stmt, strs);
            }
        }
    }
}

/// Walk one expression node, recording each distinct string literal in
/// appearance order (see [`collect_strings`]).
#[allow(clippy::too_many_lines)]
pub(super) fn collect_node<'a>(node: &'a IrNode, strs: &mut Strs<'a>) {
    match node {
        IrNode::Str(text) => {
            strs.add_units(text);
        }
        IrNode::BigInt { neg, limbs } => strs.add_bigint(*neg, limbs),
        IrNode::Binary { lhs, rhs, .. } | IrNode::Logical { lhs, rhs, .. } => {
            collect_node(lhs, strs);
            collect_node(rhs, strs);
        }
        // The nullish guard interns its error strings and the read key.
        IrNode::NullishCheck { value, key } => {
            seed_nullish_strs(strs);
            strs.add(key);
            collect_node(value, strs);
        }
        // `__dispose_method`'s keys and fragments are interned behind the
        // disposal gate (`builtins::disposal_strings`).
        IrNode::ArrayPush { value, .. }
        | IrNode::DisposeMethod { value, .. }
        | IrNode::EnvStore { value, .. }
        | IrNode::Assign { value, .. } => {
            collect_node(value, strs);
        }
        // A direct call and a `console.log` both just collect their argument
        // literals (`console.log` has no callee expression to walk).
        IrNode::Call { args, .. }
        | IrNode::ConsoleLog { args }
        | IrNode::MathCall { args, .. }
        | IrNode::CollectionOp { args, .. } => {
            for arg in args {
                collect_node(arg, strs);
            }
        }
        // An indirect call and a `super(..)`/`super.m(..)` `ThisCall` both intern
        // their callee expression and every argument, plus the not-a-function
        // TypeError strings (thrown on a non-callable callee).
        IrNode::CallIndirect {
            callee,
            args,
            not_callable,
        }
        | IrNode::ThisCall {
            callee,
            args,
            not_callable,
            ..
        } => {
            seed_callee_error(callee_error_text(not_callable), strs);
            collect_node(callee, strs);
            for arg in args {
                collect_node(arg, strs);
            }
        }
        // `typeof` interns the seven type-string words so the strict-equality path
        // can compare a `typeof` result (a boxed immediate) against a string
        // literal by content — see `emit_typeof_to_string`.
        IrNode::TypeOf(operand) => {
            for word in crate::abi::TYPEOF_STRINGS {
                strs.add(word);
            }
            collect_node(operand, strs);
        }
        IrNode::StrLen(operand)
        | IrNode::Not(operand)
        | IrNode::Negate(operand)
        | IrNode::BitNot(operand)
        | IrNode::NumericStep { arg: operand, .. }
        | IrNode::IsHole(operand)
        | IrNode::IsObject(operand)
        | IrNode::IsArray(operand)
        | IrNode::Freeze(operand)
        | IrNode::ToObject(operand)
        | IrNode::ToPropertyKey(operand)
        | IrNode::CellNew(operand)
        | IrNode::CellGet(operand)
        | IrNode::SuperBase(operand)
        | IrNode::Throw(operand)
        // A generator `yield e` carries only its operand.
        | IrNode::Yield(operand)
        | IrNode::YieldDelegate {
            iterable: operand, ..
        }
        | IrNode::AwaitMark(operand)
        | IrNode::ObjectBuiltin { arg: operand, .. } => {
            collect_node(operand, strs);
        }
        IrNode::SetFunctionName { func, prefix, .. } => {
            for text in ["name", "", "[", "]", prefix] {
                strs.add(text);
            }
            collect_node(func, strs);
        }
        IrNode::ConvertCall { arg, radix, .. } => {
            collect_node(arg, strs);
            if let Some(radix) = radix {
                collect_node(radix, strs);
            }
        }
        IrNode::FuncValue { captures, .. } => {
            for capture in captures {
                collect_node(capture, strs);
            }
        }
        IrNode::DefineProps { obj, entries, .. } => {
            collect_node(obj, strs);
            collect_entries(entries, strs);
        }
        IrNode::CellSet { cell, value } => {
            collect_node(cell, strs);
            collect_node(value, strs);
        }
        IrNode::ClassHeritage { value, .. } => {
            seed_prop_strs(strs);
            collect_node(value, strs);
        }
        IrNode::SetProto { obj, proto } => {
            collect_node(obj, strs);
            collect_node(proto, strs);
        }
        IrNode::Namespace { table, keys } => {
            seed_strs_iter(namespace_strings(), strs);
            collect_node(table, strs);
            collect_node(keys, strs);
        }
        IrNode::Array(elems) | IrNode::Seq(elems) => {
            for elem in elems {
                collect_node(elem, strs);
            }
        }
        IrNode::Block { stmts, value } => {
            for stmt in stmts {
                collect_stmt(stmt, strs);
            }
            collect_node(value, strs);
        }
        IrNode::ArraySpread(parts) => {
            for part in parts {
                collect_spread_elem(part, strs);
            }
        }
        IrNode::CallSpread { target, args } => {
            match target {
                SpreadCallee::Indirect(callee, not_callable) => {
                    if !is_static_function(callee) {
                        seed_callee_error(callee_error_text(not_callable), strs);
                    }
                    collect_node(callee, strs);
                }
                SpreadCallee::Method {
                    callee,
                    not_callable,
                    ..
                } => {
                    seed_callee_error(callee_error_text(not_callable), strs);
                    collect_node(callee, strs);
                }
                SpreadCallee::Direct(_) => {}
            }
            collect_node(args, strs);
        }
        IrNode::MathSpread { args, .. } | IrNode::ConsoleLogSpread { args } => {
            collect_node(args, strs);
        }
        IrNode::Object { entries, proto, .. } => {
            // Each static key is an interned string (its blob must live in the
            // data segment so a literal can name it); recurse into the proto,
            // each computed key, and each value.
            if let Some(proto) = proto {
                collect_node(proto, strs);
            }
            collect_entries(entries, strs);
        }
        IrNode::ArrayHof {
            array,
            callback,
            init,
            this_arg,
            ..
        } => {
            if !is_static_function(callback) {
                seed_callee_error(EXPRESSION_NOT_A_FUNCTION, strs);
            }
            collect_node(array, strs);
            collect_node(callback, strs);
            for node in [init, this_arg].into_iter().flatten() {
                collect_node(node, strs);
            }
        }
        IrNode::MethodCall { recv, args, .. } => {
            collect_node(recv, strs);
            for arg in args {
                collect_node(arg, strs);
            }
        }
        IrNode::MethodCallUser {
            obj,
            key,
            args,
            not_callable,
            ..
        } => {
            // Seed the runtime callee-is-a-function guard's TypeError
            // strings so their data-segment blobs exist when the guard throws.
            seed_callee_error(callee_error_text(not_callable), strs);
            seed_nullish_strs(strs);
            collect_node(obj, strs);
            collect_node(key, strs);
            for arg in args {
                collect_node(arg, strs);
            }
        }
        IrNode::NamespaceGuard {
            key,
            obj,
            args,
            fast,
            slow,
            ..
        } => {
            seed_strs_ref(&[key], strs);
            seed_nullish_strs(strs);
            collect_node(obj, strs);
            for arg in args {
                collect_node(arg, strs);
            }
            collect_node(fast, strs);
            collect_node(slow, strs);
        }
        IrNode::ProtoGuard {
            recv,
            key,
            args,
            fast,
            callee,
            not_callable,
            ..
        } => {
            // The generic call reads the interned key and builds the
            // nullish-receiver or not-a-function `TypeError`.
            seed_strs_ref(&[key, &not_callable.message], strs);
            seed_nullish_strs(strs);
            collect_node(recv, strs);
            for arg in args {
                collect_node(arg, strs);
            }
            for (_, path) in fast {
                collect_node(path, strs);
            }
            if let Some(callee) = callee {
                // Every other receiver calls the early read, guarded.
                seed_callee_error(callee_error_text(not_callable), strs);
                collect_node(callee, strs);
            }
        }
        // The generic `[[Get]]` reads the interned key.
        IrNode::ProtoMethod { recv, key, .. } => {
            seed_strs_ref(&[key], strs);
            collect_node(recv, strs);
        }
        // The slow path is a `size` member read.
        IrNode::SizeRead { obj, .. } => {
            seed_strs(&["size"], strs);
            seed_nullish_strs(strs);
            collect_node(obj, strs);
        }
        // An invalid date's string forms are the interned `"Invalid Date"`
        // literal; its `toISOString()` throws a `RangeError`.
        IrNode::DateField { op, .. } => match op {
            op if op.is_date_text() => {
                strs.add(INVALID_DATE);
            }
            DateOp::ToIsoString => seed_strs(&INVALID_TIME_VALUE, strs),
            _ => {}
        },
        IrNode::Construct {
            callee,
            args,
            spread,
            not_constructor,
            new_target,
            ..
        } => {
            seed_callee_error(callee_error_text(not_constructor), strs);
            collect_node(callee, strs);
            for arg in args {
                collect_node(arg, strs);
            }
            if let Some(spread) = spread {
                collect_node(spread, strs);
            }
            if let Some(new_target) = new_target {
                collect_node(new_target, strs);
            }
        }
        IrNode::CopyDataProperties {
            target,
            source,
            exclude,
        } => {
            collect_node(target, strs);
            collect_node(source, strs);
            collect_node(exclude, strs);
        }
        IrNode::PrivateName(name) => strs.add_units(name),
        IrNode::PrivEnvLoad { env, .. } => collect_node(env, strs),
        IrNode::PrivEnvStore { env, value, .. } => {
            collect_node(env, strs);
            collect_node(value, strs);
        }
        IrNode::PrivateGet { obj, key, name } => {
            seed_prop_strs(strs);
            strs.add_units(name);
            collect_node(obj, strs);
            collect_node(key, strs);
        }
        IrNode::PrivateBrand {
            obj,
            value,
            brand,
            name,
            ..
        } => {
            seed_prop_strs(strs);
            strs.add_units(name);
            collect_node(obj, strs);
            if let Some(value) = value {
                collect_node(value, strs);
            }
            collect_node(brand, strs);
        }
        IrNode::PrivateThrow { name, .. } => {
            seed_prop_strs(strs);
            strs.add_units(name);
        }
        IrNode::PrivateIn { obj, brand, name } => {
            seed_prop_strs(strs);
            strs.add_units(name);
            collect_node(obj, strs);
            collect_node(brand, strs);
        }
        IrNode::PrivateAdd {
            obj,
            key,
            value,
            name,
            ..
        }
        | IrNode::PrivateSet {
            obj,
            key,
            value,
            name,
        } => {
            seed_prop_strs(strs);
            strs.add_units(name);
            collect_node(obj, strs);
            collect_node(key, strs);
            collect_node(value, strs);
        }
        IrNode::Index { obj, index } => {
            seed_nullish_strs(strs);
            collect_node(obj, strs);
            collect_node(index, strs);
        }
        IrNode::MakeAccessor { getter, setter } => {
            collect_node(getter, strs);
            collect_node(setter, strs);
        }
        IrNode::ObjectHas { key, obj } => {
            collect_node(key, strs);
            collect_node(obj, strs);
        }
        IrNode::InstanceOf { value, kind } => {
            collect_node(value, strs);
            match kind {
                // A static error prototype walk.
                InstanceOfKind::Proto(proto) => collect_node(proto, strs),
                // `OrdinaryHasInstance` reads `C.prototype` and may throw either
                // `TypeError`.
                InstanceOfKind::Ctor(ctor) => {
                    collect_node(ctor, strs);
                    seed_strs(&["prototype"], strs);
                    seed_callee_error(INSTANCEOF_NOT_CALLABLE, strs);
                    seed_callee_error(INSTANCEOF_NON_OBJECT_PROTOTYPE, strs);
                }
                // The builtin fast arms walk the receiver's `proto` chain for a
                // static prototype — no interned key or literal to seed.
                InstanceOfKind::Array
                | InstanceOfKind::Function
                | InstanceOfKind::Date
                | InstanceOfKind::Object => {}
            }
        }
        IrNode::ObjectDelete { obj, key } => {
            seed_nullish_strs(strs);
            seed_prop_strs(strs);
            collect_node(obj, strs);
            collect_node(key, strs);
        }
        IrNode::JsonStringify { arg } => {
            collect_node(arg, strs);
            // Seed the serializer's literal token strings (`null`/`true`/`false`
            // and the structural punctuation) so their `[len][utf8]` blocks exist
            // in the data segment for `__json_rep` / `__json_str` to splice.
            for tok in JSON_TOKEN_STRS {
                strs.add(tok);
            }
        }
        IrNode::JsonParse { arg } => {
            collect_node(arg, strs);
            // Seed the syntax-error object's static strings so `__json_throw` can
            // build its `SyntaxError` on malformed input.
            seed_strs(&JSON_PARSE_ERROR_STRS, strs);
        }
        IrNode::SuperGet { this, key, home } => {
            seed_nullish_strs(strs);
            collect_node(this, strs);
            collect_node(key, strs);
            collect_node(home, strs);
        }
        IrNode::SuperSet {
            this,
            key,
            home,
            value,
        } => {
            seed_nullish_strs(strs);
            seed_prop_strs(strs);
            collect_node(this, strs);
            collect_node(key, strs);
            collect_node(home, strs);
            collect_node(value, strs);
        }
        IrNode::IndexSet { obj, index, value } => {
            seed_nullish_strs(strs);
            seed_prop_strs(strs);
            collect_node(obj, strs);
            collect_node(index, strs);
            collect_node(value, strs);
        }
        IrNode::IndexOpSet {
            obj, index, rhs, ..
        } => {
            seed_nullish_strs(strs);
            seed_prop_strs(strs);
            collect_node(obj, strs);
            collect_node(index, strs);
            collect_node(rhs, strs);
        }
        IrNode::Ternary {
            cond,
            then_branch,
            else_branch,
        } => {
            collect_node(cond, strs);
            collect_node(then_branch, strs);
            collect_node(else_branch, strs);
        }
        // The promise primitives carry only sub-expressions to walk.
        IrNode::PromiseResolve(operand)
        | IrNode::PromiseReject(operand) => collect_node(operand, strs),
        IrNode::PromiseThen {
            promise,
            on_fulfilled,
            on_rejected,
        } => {
            collect_node(promise, strs);
            collect_node(on_fulfilled, strs);
            collect_node(on_rejected, strs);
        }
        IrNode::PromiseFinally {
            promise,
            on_finally,
        } => {
            collect_node(promise, strs);
            collect_node(on_finally, strs);
        }
        // `new Promise(executor)` carries only the executor sub-expression to walk
        // (the settler functions are runtime-emitted, no literals).
        IrNode::PromiseCtor { executor, .. } => {
            if !is_static_function(executor) {
                seed_callee_error(EXPRESSION_NOT_A_FUNCTION, strs);
            }
            collect_node(executor, strs);
        }
        // `AsyncSpawn` wraps the inner `MakeGenerator` — walk it so the
        // constructor's per-parameter argument reads are interned.
        IrNode::AsyncSpawn(make_generator) => collect_node(make_generator, strs),
        // `MakeGenerator` carries the constructor's per-parameter argument reads.
        IrNode::MakeGenerator { slots, .. } => {
            for slot in slots {
                collect_node(slot, strs);
            }
        }
        // The iterator record nodes read members (`Index`, with its nullish
        // guard) and resume a generator fast path (a running generator
        // throws); their own texts are the realm's (`builtins::strings`).
        IrNode::GetIterator { .. }
        | IrNode::OpenIterator { .. }
        | IrNode::IteratorStep(_)
        | IrNode::IteratorValue(_)
        | IrNode::IteratorClose { .. }
        | IrNode::AsyncIteratorNext(_)
        | IrNode::AsyncIteratorComplete { .. }
        | IrNode::AsyncIteratorReturn { .. }
        | IrNode::IteratorResultCheck(_) => {
            seed_nullish_strs(strs);
            seed_callee_error(GENERATOR_RUNNING, strs);
            for key in ["value", "done", "next", "return"] {
                strs.add(key);
            }
            if let IrNode::GetIterator { value, .. }
            | IrNode::OpenIterator { value, .. }
            | IrNode::AsyncIteratorComplete { result: value, .. }
            | IrNode::IteratorResultCheck(value) = node
            {
                collect_node(value, strs);
            }
        }
        // `gen.next(sent)` builds a `{ value, done }` result object, so both keys'
        // `[len][utf8]` blobs must live in the data segment; a non-generator
        // receiver throws a `TypeError`, so seed its strings too.
        IrNode::GenResume { handle, sent } => {
            for key in ["value", "done"] {
                strs.add(key);
            }
            seed_callee_error(EXPRESSION_NOT_A_FUNCTION, strs);
            seed_callee_error(GENERATOR_RUNNING, strs);
            collect_node(handle, strs);
            collect_node(sent, strs);
        }
        // The `Date` builtins carry no string literals; recurse into
        // the timestamp / receiver sub-expressions (`Date.now()` has neither).
        IrNode::DateNew { arg } => {
            if let Some(arg) = arg {
                collect_node(arg, strs);
            }
        }
        // A global reference interns its key and, unless it reads `undefined`
        // on a miss, its `ReferenceError` texts; a write may also throw the
        // `__set` errors.
        IrNode::GlobalGet {
            global,
            typeof_operand,
        } => {
            seed_strs_ref(&[&global.name], strs);
            if !typeof_operand {
                seed_strs_ref(&[&global.message, &global.stack], strs);
            }
        }
        IrNode::GlobalDeclare { name, value } => {
            seed_strs_ref(&[name], strs);
            if let Some(value) = value {
                seed_prop_strs(strs);
                collect_node(value, strs);
            }
        }
        IrNode::GlobalSet { global, value } => {
            seed_strs_ref(&[&global.name, &global.message, &global.stack], strs);
            seed_prop_strs(strs);
            collect_node(value, strs);
        }
        IrNode::RegExp { source, flags, .. } => {
            strs.add_units(source);
            strs.add_units(flags);
        }
        IrNode::ErrorProto(_)
        | IrNode::Intrinsic(_)
        | IrNode::IteratorSymbol
        | IrNode::ArrayValues
        | IrNode::Num(_)
        | IrNode::Bool(_)
        | IrNode::Null
        | IrNode::Undefined
        | IrNode::ArrayHole
        | IrNode::Local(_)
        | IrNode::EnvLoad(_)
        | IrNode::ModuleCell(_)
        | IrNode::SentValue
        | IrNode::ExcValue
        | IrNode::ThisGlobal
        | IrNode::NewTargetGlobal
        | IrNode::FunctionRealm(_)
        | IrNode::IsConstructCall(_)
        | IrNode::ArgCount(_)
        | IrNode::Hole
        | IrNode::ArrayPop { .. }
        | IrNode::SpreadArgsGlobal
        | IrNode::DeclFunc(_)
        // `new Map()` / `new Set()` and `Date.now()` carry no string literals.
        | IrNode::MapNew { .. }
        | IrNode::DateNow
        | IrNode::IncDec { .. } => {}
    }
}

/// Record each of `texts` not yet seen, in order; see [`collect_node`].
fn seed_strs(texts: &[&'static str], strs: &mut Strs<'_>) {
    seed_strs_iter(texts.iter().copied(), strs);
}

/// [`seed_strs`] over an iterator.
fn seed_strs_iter(texts: impl Iterator<Item = &'static str>, strs: &mut Strs<'_>) {
    for s in texts {
        strs.add(s);
    }
}

/// Record each of the borrowed `texts` not yet seen, in order; see
/// [`collect_node`].
fn seed_strs_ref<'a>(texts: &[&'a String], strs: &mut Strs<'a>) {
    for s in texts {
        strs.add(s);
    }
}

/// Seed the nullish-receiver guard's [`NULLISH_ERROR_STRS`] so
/// `__nullish_throw` finds their `[len][utf8]` blobs in the data segment; see
/// [`collect_node`].
fn seed_nullish_strs(strs: &mut Strs<'_>) {
    seed_strs(&NULLISH_ERROR_STRS, strs);
}

/// Seed a not-callable guard's [`CalleeErrorText`] so the `TypeError` it
/// throws finds their `[len][utf8]` blobs in the data segment; see
/// [`collect_node`].
fn seed_callee_error<'a>(text: CalleeErrorText<'a>, strs: &mut Strs<'a>) {
    for s in text {
        strs.add(s);
    }
}

/// Seed the member-store guard's [`PROP_ERROR_STRS`] so `__prop_throw` finds
/// their `[len][utf8]` blobs in the data segment; see [`collect_node`].
fn seed_prop_strs(strs: &mut Strs<'_>) {
    // The RegExp modes' fragments are interned behind the RegExp gate
    // (`builtins::regexp_strings`); `__prop_throw` never selects them in a
    // program that cannot create a `RegExp`.
    // The disposal modes' fragments likewise wait for the disposal gate
    // (`builtins::disposal_strings`).
    let keyed = PROP_KEYED_MSGS
        .iter()
        .filter(|&&(mode, _, _)| !is_regexp_prop_mode(mode) && !is_disposal_prop_mode(mode))
        .flat_map(|&(_, prefix, suffix)| [prefix, suffix]);
    for s in PROP_ERROR_STRS.into_iter().chain(keyed) {
        strs.add(s);
    }
}

/// Record the static keys of object-literal / defined-property `entries` (each
/// an interned string whose blob must live in the data segment), and the
/// literals of each computed key and value; see [`collect_node`].
fn collect_entries<'a>(entries: &'a [(PropKey, IrNode)], strs: &mut Strs<'a>) {
    for (key, value) in entries {
        match key {
            PropKey::Static(key) | PropKey::Hidden(key) | PropKey::Fixed(key) => {
                strs.add_units(key);
            }
            PropKey::Computed(key) | PropKey::HiddenComputed(key) => {
                collect_node(key, strs);
            }
        }
        collect_node(value, strs);
    }
}

/// Whether any function of `program` (or `main`) builds an accessor
/// ([`IrNode::MakeAccessor`]), can define one (it names `defineProperty` /
/// `defineProperties` / `create` / `__defineGetter__` / `__defineSetter__`),
/// or can reach the realm's accessors (the `%Function.prototype%` `caller` /
/// `arguments` poison pair, the `Map`/`Set` `size` getters, the
/// `Object.prototype.__proto__` pair, the `constructor` / `@@toStringTag`
/// pairs of `%Iterator.prototype%`, which a program reaches only through
/// `Iterator`, a prototype read or write, or `constructor`, the
/// `Symbol.prototype.description` getter, the `%ArrayBuffer.prototype%` and
/// `%DataView.prototype%` and `%TypedArray.prototype%` getters, which a
/// program reaches only through a binary-data constructor): it names them,
/// or reads or writes a member under a key computed at run time. Then `__get` / `__set` must
/// dispatch to getters and setters. (The builtins only read fixed keys:
/// `length`, indices, `prototype`, `name`, `message`; `Object.assign` writes
/// its sources' keys, which may be `__proto__`, so naming it counts. Their
/// well-known symbol reads go through `__symbol_get`, which calls a getter
/// regardless — the realm's `get [@@species]` and `%Iterator.prototype%`'s
/// `get [@@toStringTag]` are reached that way.)
/// Whether `node` makes the global object a value of the program, which can
/// then find any global by a run-time key (DESIGN.md §4.2): a top-level
/// `this` or a `globalThis` read while `globalThis` is sealed (the intrinsic
/// [`GlobalIntrinsic::Global`]), or a `globalThis` read once the global object
/// is open (`globalThis[k]`, `const g = globalThis`, a top-level `this`
/// anywhere: a global-object lookup, [`IrNode::GlobalGet`]). Strict code has
/// no other path to the global object and no read of a global by a run-time
/// name. Every compile-time gate that stubs a family whose constructor is a
/// global must open on it.
pub(super) fn holds_global(node: &IrNode) -> bool {
    match node {
        IrNode::Intrinsic(GlobalIntrinsic::Global) => true,
        IrNode::GlobalGet { global, .. } => global.name == "globalThis",
        _ => false,
    }
}

/// Whether the program creates a module namespace object (DESIGN.md §7.11).
fn program_has_namespaces(program: &IrProgram) -> bool {
    program_any(program, |n| matches!(n, IrNode::Namespace { .. }))
}

/// Whether the program can hold a proxy block (DESIGN.md §6.11): it creates a
/// module namespace object (which is one), names `Proxy` as a global, a member or property key or a string literal, or it
/// [`holds_global`] (which can find `Proxy` by a run-time key).
fn program_has_proxies(program: &IrProgram) -> bool {
    program_any(program, |n| match n {
        IrNode::Namespace { .. } => true,
        IrNode::Str(s) => s == "Proxy",
        IrNode::GlobalGet { global, .. } | IrNode::GlobalSet { global, .. }
            if global.name == "Proxy" =>
        {
            true
        }
        n => holds_global(n),
    })
}

/// Whether the program can create a `RegExp` (design/regexp.md §3.8): it has
/// a regular expression literal or [`reaches_regexp`]. When not, the
/// `RegExp` builtins are stubs, the collector and renderer carry no
/// `CLASS_REGEXP` arm and none of the engine's static strings is interned.
fn program_has_regexp(program: &IrProgram) -> bool {
    let (reflect, proxies) = (program_has_reflect(program), program_has_proxies(program));
    program_any(program, |n| {
        matches!(n, IrNode::RegExp { .. }) || reaches_regexp(n, reflect, proxies)
    })
}

/// Whether the user node `node` can make `%RegExp%` or `RegExpCreate`
/// reachable without a regular expression literal: it names `RegExp` as a
/// global, a member or property key or a string literal, names `match` /
/// `matchAll` / `search` as a member or property key or a string literal
/// (`String.prototype`'s methods `RegExpCreate` a primitive argument), it
/// [`holds_global`] (which can find `RegExp` by a run-time key), or it
/// converts a run-time member key ([`shake::dynamic_key`]) or can keep a
/// builtin that hands out a property chosen by a run-time key
/// ([`shake::runtime_key`]): exactly the conditions that leave the module
/// whole, under which a builtin such as `search` is reachable by a name no
/// body mentions (`"xa"[k]("a")`,
/// `Object.getOwnPropertyDescriptor(String.prototype, k)`).
fn reaches_regexp(node: &IrNode, reflect: bool, proxies: bool) -> bool {
    shake::dynamic_key(node)
        || shake::runtime_key(node, reflect, proxies)
        || match node {
            IrNode::Str(s) => ["RegExp", "match", "matchAll", "search"]
                .iter()
                .any(|&k| s == k),
            IrNode::GlobalGet { global, .. } | IrNode::GlobalSet { global, .. }
                if global.name == "RegExp" =>
            {
                true
            }
            n => holds_global(n),
        }
}

/// Whether the program can reach explicit resource management (DESIGN.md
/// §7.10.5): it has a `using` scope ([`IrNode::DisposeMethod`]), names
/// `SuppressedError` (the intrinsic a sealed global identifier lowers to),
/// names `SuppressedError`, `DisposableStack`, `AsyncDisposableStack`,
/// `dispose`, `asyncDispose` or `disposeAsync` as a global, a member or
/// property key or a string literal (`dispose` / `asyncDispose` cover `Symbol.dispose`, whose
/// key reaches the iterator dispose methods), [`holds_global`], or meets a
/// condition that leaves the module whole ([`shake::dynamic_key`] /
/// [`shake::runtime_key`]), as [`reaches_regexp`] does.
pub(super) fn program_has_disposal(program: &IrProgram) -> bool {
    const NAMES: [&str; 6] = [
        "SuppressedError",
        "DisposableStack",
        "AsyncDisposableStack",
        "dispose",
        "asyncDispose",
        "disposeAsync",
    ];
    let (reflect, proxies) = (program_has_reflect(program), program_has_proxies(program));
    program_any(program, |n| {
        shake::dynamic_key(n)
            || shake::runtime_key(n, reflect, proxies)
            || match n {
                IrNode::DisposeMethod { .. }
                | IrNode::Intrinsic(GlobalIntrinsic::Ctor(BuiltinCtor::Error(
                    ErrorKind::SuppressedError,
                ))) => true,
                IrNode::Str(s) => NAMES.iter().any(|&k| s == k),
                IrNode::ProtoGuard { key, .. } | IrNode::ProtoMethod { key, .. }
                    if NAMES.contains(&key.as_str()) =>
                {
                    true
                }
                IrNode::GlobalGet { global, .. } | IrNode::GlobalSet { global, .. }
                    if NAMES.contains(&global.name.as_str()) =>
                {
                    true
                }
                n => holds_global(n),
            }
    })
}

/// The open name gates of `program` (DESIGN.md §6.4): every gate when the
/// program meets a condition that leaves the module whole
/// ([`shake::dynamic_key`], [`shake::runtime_key`], [`holds_global`]), under
/// which a builtin is reachable by a name no body mentions; otherwise the
/// gates one of whose names the program mentions as a global, a member or
/// property key or a string literal.
fn name_gates(program: &IrProgram) -> realm::NameGates {
    let (reflect, proxies) = (program_has_reflect(program), program_has_proxies(program));
    let whole = program_any(program, |n| {
        shake::dynamic_key(n) || shake::runtime_key(n, reflect, proxies) || holds_global(n)
    });
    if whole {
        return realm::NameGates::ALL;
    }
    realm::NameGates::from_fn(|gate| {
        let names = gate.names();
        program_any(program, |n| match n {
            IrNode::Str(s) => names.iter().any(|&k| s == k),
            IrNode::ProtoGuard { key, .. } | IrNode::ProtoMethod { key, .. } => {
                names.contains(&key.as_str())
            }
            IrNode::GlobalGet { global, .. } | IrNode::GlobalSet { global, .. } => {
                names.contains(&global.name.as_str())
            }
            _ => false,
        })
    })
}

/// The names under which a program that holds only literals can still hand
/// the `RegExp` constructor a pattern source or flags of its choosing: the
/// constructor itself (`/a/.constructor`), and `@@split` (reached by
/// `String.prototype.split` or `Symbol.split`), whose `SpeciesConstructor`
/// defaults to `%RegExp%` and reads the `source` and `flags` of any receiver
/// (`"a".split({ __proto__: /a/, source: s, flags: "u" })`). `@@matchAll`'s
/// `matchAll` is already one of [`reaches_regexp`]'s names.
const REGEXP_SOURCE_NAMES: [&str; 2] = ["constructor", "split"];

/// Whether the engine can compile a pattern with `\p` / `\P` or the `v` flag
/// (DESIGN.md §6.4), so the property tables must ship: a regular expression
/// literal has one (`PatternInfo::uses_properties_or_v`), or a pattern that
/// is not a literal's can reach the compiler — [`reaches_regexp`], or a
/// name of [`REGEXP_SOURCE_NAMES`] (a member or property key, a string, a
/// guarded method call). Otherwise every compiled pattern is a literal's
/// source under its own flags (a literal's `RegExp` recompiled by
/// `new RegExp(re, flags)` needs the name `RegExp`): a valid source with a
/// `\p` escape has the `u` or `v` flag, so none of them reads the tables.
fn program_needs_regexp_tables(program: &IrProgram) -> bool {
    let (reflect, proxies) = (program_has_reflect(program), program_has_proxies(program));
    let source_name = |key: &str| REGEXP_SOURCE_NAMES.contains(&key);
    program_any(program, move |n| match n {
        IrNode::RegExp { source, flags, .. } => {
            let pattern: Vec<u32> = source.as_units().iter().copied().map(u32::from).collect();
            flags
                .to_rust_string()
                .and_then(|flags| crate::regexp::parse(&pattern, &flags).ok())
                .is_none_or(|info| info.uses_properties_or_v)
        }
        IrNode::Str(s) if REGEXP_SOURCE_NAMES.iter().any(|&k| s == k) => true,
        IrNode::ProtoGuard { key, .. } | IrNode::ProtoMethod { key, .. } if source_name(key) => {
            true
        }
        n => reaches_regexp(n, reflect, proxies),
    })
}

/// The [`RegExpGate`] of `program` ([`program_has_regexp`],
/// [`program_needs_regexp_tables`]).
fn regexp_gate(program: &IrProgram) -> RegExpGate {
    if !program_has_regexp(program) {
        RegExpGate::Closed
    } else if program_needs_regexp_tables(program) {
        RegExpGate::Open
    } else {
        RegExpGate::Literals
    }
}

/// The [`ProxyGate`] of `program` ([`program_has_proxies`]).
fn proxy_gate(program: &IrProgram) -> ProxyGate {
    if program_has_namespaces(program) {
        ProxyGate::Namespaces
    } else if program_has_proxies(program) {
        ProxyGate::Open
    } else {
        ProxyGate::Closed
    }
}

/// The [`ReflectGate`] of `program` ([`program_has_reflect`]).
fn reflect_gate(program: &IrProgram) -> ReflectGate {
    if program_has_reflect(program) {
        ReflectGate::Open
    } else {
        ReflectGate::Closed
    }
}

/// Whether the program can hold `%Reflect%` (DESIGN.md §6.11): it names
/// `Reflect` as a global, a member or property key or a string literal, or
/// it [`holds_global`] (which can find `Reflect` by a run-time key).
fn program_has_reflect(program: &IrProgram) -> bool {
    program_any(program, |n| match n {
        IrNode::Str(s) => s == "Reflect",
        IrNode::GlobalGet { global, .. } | IrNode::GlobalSet { global, .. }
            if global.name == "Reflect" =>
        {
            true
        }
        n => holds_global(n),
    })
}

/// Whether `__get` / `__set` need their accessor dispatch for the program's
/// own code (DESIGN.md §6.4 "Accessor gate"): it builds an accessor, reads a
/// size inline, names a gated constructor or a name in the list below (a
/// builtin whose `Get` reaches an intrinsic getter), uses a computed key, or
/// meets a condition that leaves the module whole ([`shake::dynamic_key`],
/// [`shake::runtime_key`], [`holds_global`]), under which such a builtin is
/// reachable by a name no body mentions (`s["uni" + "on"](b)`).
fn program_has_accessors(program: &IrProgram) -> bool {
    let computed = |key: &IrNode| !matches!(key, IrNode::Str(_) | IrNode::Num(_));
    let (reflect, proxies) = (program_has_reflect(program), program_has_proxies(program));
    program_any(program, |n| match n {
        _ if shake::dynamic_key(n)
            || shake::runtime_key(n, reflect, proxies)
            || holds_global(n) =>
        {
            true
        }
        IrNode::MakeAccessor { .. }
        | IrNode::SizeRead { .. }
        | IrNode::Intrinsic(GlobalIntrinsic::Ctor(
            BuiltinCtor::Iterator
            | BuiltinCtor::ArrayBuffer
            | BuiltinCtor::DataView
            | BuiltinCtor::Typed(_),
        )) => true,
        IrNode::GlobalGet { global, .. } | IrNode::GlobalSet { global, .. } => {
            global.name == "Iterator"
                || BINARY_NAMES.contains(&global.name.as_str())
                || STACK_NAMES.contains(&global.name.as_str())
        }
        IrNode::Str(s) => {
            [
            "caller",
            "arguments",
            "size",
            "defineProperty",
            "defineProperties",
            "create",
            "assign",
            "allKeyed",
            "allSettledKeyed",
            "__proto__",
            "__defineGetter__",
            "__defineSetter__",
            "Iterator",
            "constructor",
            "getPrototypeOf",
            "setPrototypeOf",
            "description",
            "disposed",
        ]
        .iter()
        .chain(&BINARY_NAMES)
        .chain(&STACK_NAMES)
        .any(|name| s == name)
            // A set method reads `size` (the `%Set.prototype%` / `%Map.prototype%`
            // getter, a user getter) off its argument (DESIGN.md §6.4). The
            // `Iterator` statics (`concat`, `zip`, `zipKeyed`) need no name:
            // they are reachable only through `%Iterator%`, which the
            // `Iterator` arms above already gate on.
            || realm::SetMethodOp::ALL.iter().any(|op| s == op.name())
        }
        IrNode::Index { index: key, .. }
        | IrNode::IndexSet { index: key, .. }
        | IrNode::IndexOpSet { index: key, .. }
        | IrNode::SuperGet { key, .. }
        | IrNode::SuperSet { key, .. }
        | IrNode::MethodCallUser { key, .. } => computed(key),
        _ => false,
    })
}

/// The globals of the disposable-stack constructors (DESIGN.md §7.10.4),
/// the only way to a stack, whose `disposed` getter lives on its prototype:
/// naming one opens the accessor gate ([`program_has_accessors`]).
const STACK_NAMES: [&str; 2] = ["DisposableStack", "AsyncDisposableStack"];

/// Whether the program can call `JSON.rawJSON`, the only maker of a raw JSON
/// object (DESIGN.md §6.4 "Raw JSON gate"): it names `rawJSON` as a member
/// or property key or a string literal, can create a proxy (whose traps can
/// list the non-enumerable `JSON.rawJSON` to a `JSON.stringify` replacer), or
/// meets a condition that leaves the module whole ([`shake::dynamic_key`],
/// [`shake::runtime_key`], [`holds_global`]) other than a `JSON.stringify`
/// itself: without a proxy, its property list and replacer only see
/// enumerable properties, which no builtin is.
fn program_has_raw_json(program: &IrProgram) -> bool {
    let (reflect, proxies) = (program_has_reflect(program), program_has_proxies(program));
    proxies
        || program_any(program, |n| match n {
            IrNode::Str(s) => {
                s == "rawJSON" || (s != "stringify" && shake::runtime_key(n, reflect, proxies))
            }
            IrNode::JsonStringify { .. } => false,
            n => {
                shake::dynamic_key(n) || shake::runtime_key(n, reflect, proxies) || holds_global(n)
            }
        })
}

/// The [`DisposalGate`] of `program` ([`program_has_disposal`]).
fn disposal_gate(program: &IrProgram) -> DisposalGate {
    if program_has_disposal(program) {
        DisposalGate::Open
    } else {
        DisposalGate::Closed
    }
}

/// The [`RawJsonGate`] of `program` ([`program_has_raw_json`]).
fn raw_json_gate(program: &IrProgram) -> RawJsonGate {
    if program_has_raw_json(program) {
        RawJsonGate::Open
    } else {
        RawJsonGate::Closed
    }
}

/// The globals of the binary-data constructors (DESIGN.md §6.4).
const BINARY_NAMES: [&str; 14] = [
    "ArrayBuffer",
    "DataView",
    "Int8Array",
    "Uint8Array",
    "Uint8ClampedArray",
    "Int16Array",
    "Uint16Array",
    "Int32Array",
    "Uint32Array",
    "Float16Array",
    "Float32Array",
    "Float64Array",
    "BigInt64Array",
    "BigUint64Array",
];

/// Whether `program` can reach binary data (DESIGN.md §6.4): it names a
/// binary-data constructor (the intrinsic, a global reference, or a string
/// such as a static `globalThis.ArrayBuffer` key), or holds the global
/// object ([`holds_global`]), which could reach one by a computed
/// name. Then the collector and the renderer carry their binary-data arms.
pub(super) fn program_has_binary(program: &IrProgram) -> bool {
    program_any(program, |n| match n {
        _ if holds_global(n) => true,
        IrNode::Intrinsic(GlobalIntrinsic::Ctor(
            BuiltinCtor::ArrayBuffer | BuiltinCtor::DataView | BuiltinCtor::Typed(_),
        )) => true,
        IrNode::GlobalGet { global, .. } | IrNode::GlobalSet { global, .. } => {
            BINARY_NAMES.contains(&global.name.as_str())
        }
        IrNode::Str(s) => BINARY_NAMES.iter().any(|name| s == name),
        _ => false,
    })
}

/// The names through which a program can obtain a `BigInt` without a
/// literal (DESIGN.md §6.10.9): the `BigInt` global, the `BigInt` typed
/// arrays and the `DataView` `BigInt` accessors, and `DataView` itself (its
/// prototype, reached by reflection, holds those accessors).
const BIGINT_NAMES: [&str; 8] = [
    "BigInt",
    "BigInt64Array",
    "BigUint64Array",
    "getBigInt64",
    "getBigUint64",
    "setBigInt64",
    "setBigUint64",
    "DataView",
];

/// The [`BigIntGate`] of `program` ([`program_has_bigint`]).
fn bigint_gate(program: &IrProgram) -> BigIntGate {
    if program_has_bigint(program) {
        BigIntGate::Open
    } else {
        BigIntGate::Closed
    }
}

/// Whether `program` can produce a `BigInt` (DESIGN.md §6.10.9): it has a
/// `BigInt` literal, names a [`BIGINT_NAMES`] source (the intrinsic, a global
/// reference, or a string such as a static member key), or it
/// [`holds_global`] (which can find `BigInt` by a run-time key). When not,
/// the numeric operators emit their Number-only code.
pub(super) fn program_has_bigint(program: &IrProgram) -> bool {
    program_any(program, |n| match n {
        IrNode::BigInt { .. }
        | IrNode::Intrinsic(GlobalIntrinsic::Ctor(BuiltinCtor::BigInt | BuiltinCtor::DataView)) => {
            true
        }
        IrNode::Intrinsic(GlobalIntrinsic::Ctor(BuiltinCtor::Typed(kind))) => kind.is_bigint(),
        IrNode::GlobalGet { global, .. } | IrNode::GlobalSet { global, .. }
            if BIGINT_NAMES.contains(&global.name.as_str()) =>
        {
            true
        }
        IrNode::Str(s) => BIGINT_NAMES.iter().any(|name| s == name),
        n => holds_global(n),
    })
}

/// Whether `program` tests a dirty bit (a [`IrNode::ProtoGuard`] — sealed
/// too when a fast path relies on a builtin `@@species`
/// ([`super::expr::species_bit`]) —, a
/// [`IrNode::NamespaceGuard`] on a watched namespace, or an iteration fast
/// path: a [`IrNode::GetIterator`], a spread source, or an `arguments`
/// object, whose guard is the iterator prototypes' bits 15..=19,
/// DESIGN.md §6.4), so
/// `__set` / `__define` / `__delete` must set the bits (DESIGN.md §6.4).
fn program_tests_dirty_bits(program: &IrProgram) -> bool {
    program_any(program, |n| match n {
        IrNode::ProtoGuard { fast, .. }
            if fast
                .iter()
                .any(|(_, path)| super::expr::species_bit(path).is_some()) =>
        {
            true
        }
        IrNode::ProtoGuard { sealed, .. }
        | IrNode::ProtoMethod { sealed, .. }
        | IrNode::SizeRead { sealed, .. }
        | IrNode::GetIterator { sealed, .. } => !sealed,
        IrNode::ArraySpread(parts) => parts
            .iter()
            .any(|part| matches!(part, SpreadElem::Spread(_))),
        IrNode::NamespaceGuard { namespace, .. } => {
            realm::Intrinsic::from(*namespace).watch_bit().is_some()
        }
        _ => false,
    })
}

/// Whether some expression of `program` (in `main`, any function body or
/// generator segment) satisfies `pred`.
pub(super) fn program_any(program: &IrProgram, pred: impl Fn(&IrNode) -> bool + Copy) -> bool {
    program.stmts.iter().any(|s| stmt_any(s, pred))
        || program.functions.iter().any(|f| function_any(f, pred))
}

/// Whether some expression of `function` satisfies `pred`.
pub(super) fn function_any(function: &IrFunction, pred: impl Fn(&IrNode) -> bool + Copy) -> bool {
    function.body.iter().any(|s| stmt_any(s, pred))
        || function.machine.iter().flatten().any(|segment| {
            segment.stmts.iter().any(|s| stmt_any(s, pred))
                || match &segment.term {
                    crate::ir::GenTerm::Yield { value, .. }
                    | crate::ir::GenTerm::Branch { cond: value, .. }
                    | crate::ir::GenTerm::Return(Some(value)) => node_any(value, pred),
                    crate::ir::GenTerm::Return(None) | crate::ir::GenTerm::Jump(_) => false,
                }
        })
}

/// Whether `node` or one of its sub-expressions satisfies `pred`.
fn node_any(node: &IrNode, pred: impl Fn(&IrNode) -> bool + Copy) -> bool {
    pred(node) || node.any_child(|child| node_any(child, pred))
}

/// Whether some expression of `stmt` satisfies `pred`.
fn stmt_any(stmt: &IrStmt, pred: impl Fn(&IrNode) -> bool + Copy) -> bool {
    stmt.any_node(|node| node_any(node, pred)) || stmt.any_stmt(|inner| stmt_any(inner, pred))
}

/// Record the string literals of one spread element (its plain-item or
/// spread-source sub-expression); see [`collect_node`].
pub(super) fn collect_spread_elem<'a>(part: &'a SpreadElem, strs: &mut Strs<'a>) {
    match part {
        SpreadElem::Item(node) | SpreadElem::Spread(node) | SpreadElem::List(node) => {
            collect_node(node, strs);
        }
    }
}
