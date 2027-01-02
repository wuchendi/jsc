//! These tests drive emitted modules through the `run` stage, so the module is
//! gated on the `native-run` feature; without it there is no runtime to execute
//! the bytes.
#![cfg(feature = "native-run")]

use super::{CompileOptions, StackGuard, builtin_count, collect_strings, intern_table, realm};
use crate::abi;
use crate::ir::{BinOp, CalleeError, IrCase, IrFunction, IrNode, IrProgram, IrStmt, PropKey};

/// Emit `program` with the completion value printed.
fn emit(program: &IrProgram) -> Vec<u8> {
    super::emit(
        program,
        CompileOptions {
            print_completion: true,
            gc_stress: crate::emit::gc_stress_from_env(),
            stack_guard: StackGuard::Runner,
            // The layout tests below read every helper body.
            full_runtime: true,
        },
    )
}

/// Run `bytes` and return the rendered completion value.
fn completion(bytes: &[u8]) -> String {
    let done = crate::run::run_inspect(bytes).expect("module should run");
    assert_eq!(done.code, 0, "{}", done.stderr);
    done.stdout
        .strip_suffix('\n')
        .expect("completion line")
        .to_owned()
}

/// Lower, emit and run JavaScript `src`, returning its rendered completion.
fn run_js(src: &str) -> String {
    completion(&emit_js(src))
}

/// Emit `program` with its final expression thrown instead of completed, and
/// the in-flight exception global re-exported through [`probe_thrown`].
fn emit_throwing(mut program: IrProgram) -> Vec<u8> {
    let last = program.stmts.last_mut();
    assert!(
        matches!(last, Some(IrStmt::Expr(_))),
        "program must end in an expression"
    );
    if let Some(IrStmt::Expr(node)) = last {
        *node = IrNode::Throw(Box::new(std::mem::replace(node, IrNode::Num(0.0))));
    }
    probe_thrown(&emit(&program))
}

/// Test-only surgery on an emitted module: re-export its in-flight exception
/// global (`$exc_value`) as [`crate::run::THROWN_PROBE_EXPORT`] so a layout
/// test can reach the thrown heap block after `_start`. The emitter exports
/// only `_start` and `memory`; every other section is copied verbatim.
fn probe_thrown(bytes: &[u8]) -> Vec<u8> {
    use wasm_encoder::{ExportKind, ExportSection, RawSection};
    let mut module = wasm_encoder::Module::new();
    for payload in wasmparser::Parser::new(0).parse_all(bytes) {
        match payload.expect("valid payload") {
            wasmparser::Payload::ExportSection(reader) => {
                let mut exports = ExportSection::new();
                for export in reader {
                    let export = export.expect("valid export");
                    let kind = if export.kind == wasmparser::ExternalKind::Memory {
                        ExportKind::Memory
                    } else {
                        assert_eq!(export.kind, wasmparser::ExternalKind::Func);
                        ExportKind::Func
                    };
                    exports.export(export.name, kind, export.index);
                }
                exports.export(
                    crate::run::THROWN_PROBE_EXPORT,
                    ExportKind::Global,
                    super::EXC_VALUE_GLOBAL,
                );
                module.section(&exports);
            }
            payload => {
                if let Some((id, range)) = payload.as_section() {
                    let start = usize::try_from(range.start).expect("section start");
                    let end = usize::try_from(range.end).expect("section end");
                    module.section(&RawSection {
                        id,
                        data: &bytes[start..end],
                    });
                }
            }
        }
    }
    module.finish()
}

/// Lower `src`.
fn lower_js(src: &str) -> IrProgram {
    crate::codegen::lower(
        &crate::frontend::parse(
            src,
            crate::frontend::Dialect::Js,
            crate::frontend::Goal::Detect,
        )
        .expect("parse"),
    )
    .expect("lower")
}

/// Run a module built by [`emit_throwing`]: the thrown jsval bits and memory.
fn thrown(bytes: &[u8]) -> (u64, Vec<u8>) {
    let done = crate::run::run_inspect(bytes).expect("module should run");
    assert_eq!(done.code, 1, "the final expression throws");
    (done.thrown, done.memory)
}

/// The `[type, flags, class]` header bytes of the block at `base`, leaving out
/// the `gc` byte: it is the mark epoch (design/runtime-memory.md §5.2), so any
/// block that survived a collection (every block under `JSC_GC_STRESS=1`)
/// carries a non-zero epoch there.
fn header(memory: &[u8], base: usize) -> [u8; 3] {
    [memory[base], memory[base + 2], memory[base + 3]]
}

/// Wrap a single expression into a one-statement program.
fn expr_program(node: IrNode) -> IrProgram {
    IrProgram {
        entry: crate::ir::EntryKind::Script,
        locals: 0,
        stmts: vec![IrStmt::Expr(node)],
        functions: Vec::new(),
        module_cells: 0,
    }
}

fn validate(bytes: &[u8]) {
    let mut validator =
        wasmparser::Validator::new_with_features(wasmparser::WasmFeatures::default());
    validator
        .validate_all(bytes)
        .expect("emitted module should be valid wasm");
}

#[test]
fn starts_with_wasm_magic() {
    let bytes = emit(&expr_program(IrNode::Num(42.0)));
    assert_eq!(&bytes[0..4], &[0x00, 0x61, 0x73, 0x6d]);
}

#[test]
fn exports_a_memory_named_memory() {
    // Every emitted module carries a linear memory exported as
    // "memory" (index 0), through which the WASI imports read guest buffers.
    let bytes = emit(&expr_program(IrNode::Num(42.0)));
    validate(&bytes);
    let mut found = false;
    for payload in wasmparser::Parser::new(0).parse_all(&bytes) {
        if let wasmparser::Payload::ExportSection(reader) = payload.expect("valid payload") {
            for export in reader {
                let export = export.expect("valid export");
                if export.name == "memory" {
                    assert_eq!(export.kind, wasmparser::ExternalKind::Memory);
                    assert_eq!(export.index, 0);
                    found = true;
                }
            }
        }
    }
    assert!(
        found,
        "emitted module should export a memory named \"memory\""
    );
}

#[test]
fn emits_valid_module_for_non_numeric_literals() {
    for node in [
        IrNode::Bool(true),
        IrNode::Bool(false),
        IrNode::Null,
        IrNode::Undefined,
    ] {
        validate(&emit(&expr_program(node)));
    }
}

#[test]
fn compile_and_run_string_literal_end_to_end() {
    // Full JS-source pipeline: a string literal and `typeof` over one.
    let value = run_js("\"foo\"");
    assert_eq!(value, "foo");
    assert_eq!(value, "foo");

    let ty = run_js("typeof \"hi\"");
    assert_eq!(ty, "string");
    assert_eq!(ty, "string");
}

#[test]
fn string_literal_round_trips_to_a_heap_string() {
    // A string literal lowers to a heap-pointer jsval backed by a data
    // segment; running the module and decoding against its memory yields the
    // text (unquoted by the guest renderer).
    let bytes = emit(&expr_program(IrNode::Str("foo".into())));
    validate(&bytes);
    let value = completion(&bytes);
    assert_eq!(value, "foo");
    assert_eq!(value, "foo");
}

#[test]
fn compile_and_run_string_length_end_to_end() {
    // Full JS-source pipeline: `.length` yields the byte count as a number.
    let value = run_js("\"foo\".length");
    assert_eq!(value, "3");
    assert_eq!(value, "3");

    let empty = run_js("\"\".length");
    assert_eq!(empty, "0");
}

#[test]
fn str_len_reads_byte_length_header() {
    // `"foo".length` reads the u32 header (3) and reboxes it as a number.
    let node = IrNode::StrLen(Box::new(IrNode::Str("foo".into())));
    let bytes = emit(&expr_program(node));
    validate(&bytes);
    assert_eq!(completion(&bytes), "3");
}

#[test]
fn compile_and_run_string_index_end_to_end() {
    // Full JS-source pipeline: `s[i]` yields a fresh one-char string.
    let value = run_js("\"abc\"[1]");
    assert_eq!(value, "b");
    assert_eq!(value, "b");

    let head = run_js("\"hello\"[0]");
    assert_eq!(head, "h");
}

#[test]
fn string_index_result_is_a_real_string() {
    // The one-char result is itself a string: `typeof` and `.length` work.
    let ty = run_js("typeof \"abc\"[1]");
    assert_eq!(ty, "string");

    let len = run_js("\"abc\"[1].length");
    assert_eq!(len, "1");
}

#[test]
fn string_index_via_variable() {
    // Indexing a string bound to a variable resolves through the local.
    let value = run_js("let s = \"xy\"; s[1]");
    assert_eq!(value, "y");
}

#[test]
fn str_index_builds_fresh_one_char_string() {
    // `"abc"[2]` allocates a new [len:u32][utf8] blob holding the byte 'c'.
    let node = IrNode::Index {
        obj: Box::new(IrNode::Str("abc".into())),
        index: Box::new(IrNode::Num(2.0)),
    };
    let bytes = emit(&expr_program(node));
    validate(&bytes);
    assert_eq!(completion(&bytes), "c");
}

#[test]
fn array_literal_round_trips_to_a_heap_array() {
    // `[1, 2, 3]` lowers to a heap array (type byte TYPE_ARRAY); running the
    // module and decoding against its memory yields the element values.
    let node = IrNode::Array(vec![IrNode::Num(1.0), IrNode::Num(2.0), IrNode::Num(3.0)]);
    let bytes = emit(&expr_program(node));
    validate(&bytes);
    assert_eq!(completion(&bytes), "[ 1, 2, 3 ]");
}

#[test]
fn empty_array_literal_round_trips() {
    // `[]` (n = 0) allocates a 4-byte blob with a zero len header.
    let bytes = emit(&expr_program(IrNode::Array(Vec::new())));
    validate(&bytes);
    assert_eq!(completion(&bytes), "[]");
}

#[test]
fn array_element_assignment_writes_slot_and_yields_value() {
    // `let a = [10, 20]; a[1] = 5; a[0] + a[1]` => 15. The write must
    // land in the existing slot; the read-back sum confirms it.
    let program = IrProgram {
        entry: crate::ir::EntryKind::Script,
        locals: 1,
        stmts: vec![
            IrStmt::Decl {
                local: 0,
                init: IrNode::Array(vec![IrNode::Num(10.0), IrNode::Num(20.0)]),
            },
            IrStmt::Expr(IrNode::IndexSet {
                obj: Box::new(IrNode::Local(0)),
                index: Box::new(IrNode::Num(1.0)),
                value: Box::new(IrNode::Num(5.0)),
            }),
            IrStmt::Expr(IrNode::Binary {
                op: BinOp::Add,
                lhs: Box::new(IrNode::Index {
                    obj: Box::new(IrNode::Local(0)),
                    index: Box::new(IrNode::Num(0.0)),
                }),
                rhs: Box::new(IrNode::Index {
                    obj: Box::new(IrNode::Local(0)),
                    index: Box::new(IrNode::Num(1.0)),
                }),
            }),
        ],
        functions: Vec::new(),
        module_cells: 0,
    };
    let bytes = emit(&program);
    validate(&bytes);
    assert_eq!(completion(&bytes), "15");
}

#[test]
fn array_element_assignment_expression_is_the_stored_value() {
    // `a[i] = v` evaluates to `v`: writing 7 into `[0]` yields 7.
    let node = IrNode::IndexSet {
        obj: Box::new(IrNode::Array(vec![IrNode::Num(0.0)])),
        index: Box::new(IrNode::Num(0.0)),
        value: Box::new(IrNode::Num(7.0)),
    };
    let bytes = emit(&expr_program(node));
    validate(&bytes);
    assert_eq!(completion(&bytes), "7");
}

#[test]
fn object_property_assignment_static_member_updates_in_place() {
    // `o.x = 42` scans for key "x" and stores into its value slot.
    let value = run_js("let o = {x: 10}; o.x = 42; o.x");
    assert_eq!(value, "42");
}

#[test]
fn object_property_assignment_computed_member_updates_in_place() {
    // `o["a"] = 7` is the computed form of the same key-scan store.
    let value = run_js("let o = {a: 1}; o[\"a\"] = 7; o.a");
    assert_eq!(value, "7");
}

#[test]
fn object_property_assignment_expression_is_the_stored_value() {
    // `o.a = v` evaluates to `v` (JS semantics), independent of the store.
    let value = run_js("let o = {a: 0}; let x = (o.a = 9); x");
    assert_eq!(value, "9");
}

#[test]
fn object_property_assignment_missing_key_adds_property() {
    // `o.b = 5` on an object without `b` adds an own data property after `a`.
    let value = run_js("let o = {a: 1}; o.b = 5; o");
    assert_eq!(value, "{ a: 1, b: 5 }");
}

#[test]
fn object_property_assignment_via_indexset_ir_updates_slot() {
    // Direct IR: `IndexSet` on an object pointer dispatches to `__set`,
    // stores 42 into the "x" entry, and yields the stored value.
    let program = IrProgram {
        entry: crate::ir::EntryKind::Script,
        locals: 1,
        stmts: vec![
            IrStmt::Decl {
                local: 0,
                init: IrNode::Object {
                    entries: vec![(PropKey::Static("x".into()), IrNode::Num(10.0))],
                    proto: None,
                    class: crate::abi::CLASS_ORDINARY,
                    reserve: 0,
                },
            },
            IrStmt::Expr(IrNode::IndexSet {
                obj: Box::new(IrNode::Local(0)),
                index: Box::new(IrNode::Str("x".into())),
                value: Box::new(IrNode::Num(42.0)),
            }),
            IrStmt::Expr(IrNode::Index {
                obj: Box::new(IrNode::Local(0)),
                index: Box::new(IrNode::Str("x".into())),
            }),
        ],
        functions: Vec::new(),
        module_cells: 0,
    };
    let bytes = emit(&program);
    validate(&bytes);
    assert_eq!(completion(&bytes), "42");
}

#[test]
fn object_property_assignment_via_indexset_ir_missing_key_adds() {
    // Direct IR: an `IndexSet` whose key the object lacks appends it (`__set`
    // adds an own data property), so a later read finds it.
    let program = IrProgram {
        entry: crate::ir::EntryKind::Script,
        locals: 1,
        stmts: vec![
            IrStmt::Decl {
                local: 0,
                init: IrNode::Object {
                    entries: vec![(PropKey::Static("x".into()), IrNode::Num(10.0))],
                    proto: None,
                    class: crate::abi::CLASS_ORDINARY,
                    reserve: 0,
                },
            },
            IrStmt::Expr(IrNode::IndexSet {
                obj: Box::new(IrNode::Local(0)),
                index: Box::new(IrNode::Str("y".into())),
                value: Box::new(IrNode::Num(42.0)),
            }),
            IrStmt::Expr(IrNode::Index {
                obj: Box::new(IrNode::Local(0)),
                index: Box::new(IrNode::Str("y".into())),
            }),
        ],
        functions: Vec::new(),
        module_cells: 0,
    };
    let bytes = emit(&program);
    validate(&bytes);
    assert_eq!(completion(&bytes), "42");
}

#[test]
fn typeof_string_literal_reports_string() {
    // `typeof "hi"` must map the pointer tag (0b101) to index 4 ("string").
    let bytes = emit(&expr_program(IrNode::TypeOf(Box::new(IrNode::Str(
        "hi".into(),
    )))));
    validate(&bytes);
    assert_eq!(completion(&bytes), "string");
}

/// The data-segment count and the initial `$__heap_ptr` (the heap start) of
/// `bytes`.
fn data_layout(bytes: &[u8]) -> (u32, Option<i32>) {
    let mut data_segments = 0;
    let mut heap_start = None;
    for payload in wasmparser::Parser::new(0).parse_all(bytes) {
        match payload.expect("valid payload") {
            wasmparser::Payload::DataSection(reader) => {
                data_segments = reader.count();
            }
            wasmparser::Payload::GlobalSection(reader) => {
                // The page frontier is the FIRST global; the
                // exception-unwinding globals follow it and are ignored here.
                let frontier = reader
                    .into_iter()
                    .next()
                    .expect("at least the frontier global")
                    .expect("valid global");
                let mut ops = frontier.init_expr.get_operators_reader();
                if let wasmparser::Operator::I32Const { value } = ops.read().expect("init operator")
                {
                    heap_start = Some(value);
                }
            }
            _ => {}
        }
    }
    (data_segments, heap_start)
}

#[test]
fn strings_laid_out_under_the_emit_scope_match_the_module() {
    // A test harness that lays strings out outside `emit` (the regexp VM
    // driver bakes their addresses into its own `main`) must enter the
    // disposal scope `emit` enters: this program cannot reach explicit
    // resource management, so `emit` lays it out behind the closed gate,
    // where the realm strings and so every literal's address differ from
    // the full-image default. Every string is one active data segment at its
    // address.
    let program = IrProgram {
        entry: crate::ir::EntryKind::Script,
        locals: 0,
        stmts: ["a+b", "g", "xaab", "RegExp"]
            .into_iter()
            .map(|text| IrStmt::Expr(IrNode::Str(text.into())))
            .collect(),
        functions: Vec::new(),
        module_cells: 0,
    };
    assert!(!super::program_has_disposal(&program), "the gate is closed");
    let _disposal = realm::DisposalScope::of(&program);
    let (offsets, collect_strings_end) = collect_strings(&program);
    let bytes = emit(&program);
    validate(&bytes);
    let mut segments = std::collections::HashMap::new();
    for payload in wasmparser::Parser::new(0).parse_all(&bytes) {
        if let wasmparser::Payload::DataSection(reader) = payload.expect("valid payload") {
            for segment in reader {
                let segment = segment.expect("valid segment");
                if let wasmparser::DataKind::Active { offset_expr, .. } = segment.kind {
                    let mut ops = offset_expr.get_operators_reader();
                    if let wasmparser::Operator::I32Const { value } = ops.read().expect("offset") {
                        segments.insert(value, segment.data.to_vec());
                    }
                }
            }
        }
    }
    for text in ["a+b", "g", "xaab", "RegExp"] {
        let text = crate::ir::JsStr::from(text);
        let offset = *offsets.get_str(&text).expect("interned");
        assert_eq!(
            segments.get(&offset),
            Some(&super::sections::str_block(&text)),
            "{text:?} at {offset}"
        );
    }
    // `emit`'s own scope restores the enclosing (closed) one on drop, not
    // the full-image default, so a layout after `emit` returns is unchanged.
    let (again, again_end) = collect_strings(&program);
    assert_eq!(again_end, collect_strings_end);
    assert_eq!(
        again.get_str(&"RegExp".into()),
        offsets.get_str(&"RegExp".into())
    );
}

#[test]
fn string_literal_emits_data_segment_below_the_heap() {
    // The literal "foo" (11 bytes, padded to 16) is one more string blob
    // segment ahead of the function data, the realm image, and the intern
    // table; the heap still starts on a page boundary after them.
    let base = emit(&expr_program(IrNode::Num(42.0)));
    let bytes = emit(&expr_program(IrNode::Str("foo".into())));
    validate(&bytes);
    let (segments, heap_start) = data_layout(&bytes);
    let (base_segments, base_heap_start) = data_layout(&base);
    assert_eq!(segments, base_segments + 1, "one more string blob");
    let heap_start = heap_start.expect("frontier init");
    assert_eq!(heap_start % abi::GC_PAGE_SIZE.cast_signed(), 0);
    assert!(Some(heap_start) >= base_heap_start);
}

#[test]
fn no_literals_starts_heap_after_the_intern_table() {
    // With no string literals, the static strings (the always-interned
    // "length", the realm's and the builtins' strings), the `__fn_info` table
    // (the two settlers and the builtins), the realm image, the intern table,
    // the Unicode tables and the collector's static root list (the realm's
    // object-family blocks) precede the heap, which starts at the next page
    // boundary. The program cannot reach explicit resource management, so
    // the layout is measured behind the closed disposal gate, as `emit`
    // measured it.
    let program = expr_program(IrNode::Num(42.0));
    let bytes = emit(&program);
    validate(&bytes);
    let _closed = realm::DisposalScope::enter(false);
    let (offsets, strings_end) = collect_strings(&program);
    let info = abi::FN_INFO_ENTRY_SIZE.cast_signed() * (2 + builtin_count());
    let realm_base = strings_end + info;
    let intern_base = realm_base + realm::image_size();
    let cap = intern_table(&offsets, intern_base).cap;
    let roots = (intern_base + 4 * cap + crate::emit::unicode::data_size() + 3) & -4;
    let roots_len = i32::try_from(realm::static_objects(realm_base).len()).expect("count");
    let end = roots + 4 + 4 * roots_len;
    let page = abi::GC_PAGE_SIZE.cast_signed();
    assert_eq!(data_layout(&bytes).1, Some((end + page - 1) / page * page));
}

/// The size-class rule of design/runtime-memory.md §5.6: `16..=256` by 16,
/// then 512, 1024, 2048; every size maps to the smallest class holding it.
#[test]
fn gc_size_class_table() {
    let sizes: Vec<u32> = (1..=abi::GC_CLASS_COUNT).map(abi::gc_class_size).collect();
    let mut want: Vec<u32> = (1..=16).map(|c| 16 * c).collect();
    want.extend([512, 1024, 2048]);
    assert_eq!(sizes, want);
    for size in 1..=abi::GC_SMALL_MAX {
        let class = abi::gc_size_class(size);
        assert!((1..=abi::GC_CLASS_COUNT).contains(&class), "size {size}");
        assert!(abi::gc_class_size(class) >= size, "size {size} fits");
        assert!(
            class == 1 || abi::gc_class_size(class - 1) < size,
            "size {size} takes the smallest class"
        );
    }
    assert_eq!(abi::gc_size_class(abi::GC_SMALL_MAX + 1), 0, "large");
    let table = crate::emit::gc::class_sizes();
    let decoded: Vec<u32> = table
        .as_chunks::<4>()
        .0
        .iter()
        .map(|b| u32::from_le_bytes(*b))
        .collect();
    assert_eq!(decoded, want, "static class table");
}

/// The page table, the free-list heads, the current pages, the class
/// table and the static mark stack sit in the fixed static area, below every string block and the
/// heap, and every block size class keeps bases 8-aligned.
#[test]
fn gc_static_layout() {
    assert_eq!(u64::from(abi::GC_PAGE_TABLE_SIZE), abi::MEMORY_MAX_PAGES);
    assert_eq!(
        abi::GC_FREE_HEADS,
        abi::GC_PAGE_TABLE + abi::GC_PAGE_TABLE_SIZE
    );
    assert_eq!(
        abi::GC_CUR_PAGES,
        abi::GC_FREE_HEADS + 4 * abi::GC_CLASS_COUNT
    );
    assert_eq!(
        abi::GC_CLASS_SIZES,
        abi::GC_CUR_PAGES + 4 * abi::GC_CLASS_COUNT
    );
    assert_eq!(
        abi::GC_MARK_STACK,
        abi::GC_CLASS_SIZES + 4 * abi::GC_CLASS_COUNT
    );
    assert_eq!(
        abi::STATIC_AREA_END,
        abi::GC_MARK_STACK + abi::GC_MARK_STACK_SIZE
    );
    assert_eq!(abi::STATIC_AREA_END % abi::BLOCK_ALIGN, 0);
    for class in 1..=abi::GC_CLASS_COUNT {
        assert_eq!(abi::gc_class_size(class) % abi::BLOCK_ALIGN, 0);
    }
    assert_eq!(abi::GC_PAGE_HEADER_SIZE % abi::BLOCK_ALIGN, 0);
    assert_eq!(abi::GC_LARGE_HEADER_SIZE % abi::BLOCK_ALIGN, 0);
}

#[test]
fn emits_valid_module_for_typeof() {
    // `typeof` over each in-scope literal type must stay valid wasm (it uses
    // the scratch local, select, and i64 bit ops).
    for node in [
        IrNode::Num(42.0),
        IrNode::Bool(true),
        IrNode::Null,
        IrNode::Undefined,
    ] {
        validate(&emit(&expr_program(IrNode::TypeOf(Box::new(node)))));
    }
}

#[test]
fn emits_valid_module() {
    let bytes = emit(&expr_program(IrNode::Binary {
        op: BinOp::Add,
        lhs: Box::new(IrNode::Num(40.0)),
        rhs: Box::new(IrNode::Num(2.0)),
    }));
    validate(&bytes);
}

#[test]
fn emits_valid_module_with_locals() {
    // `let x = 40; x + 2` — a declaration plus a reference over one local.
    let program = IrProgram {
        entry: crate::ir::EntryKind::Script,
        locals: 1,
        stmts: vec![
            IrStmt::Decl {
                local: 0,
                init: IrNode::Num(40.0),
            },
            IrStmt::Expr(IrNode::Binary {
                op: BinOp::Add,
                lhs: Box::new(IrNode::Local(0)),
                rhs: Box::new(IrNode::Num(2.0)),
            }),
        ],
        functions: Vec::new(),
        module_cells: 0,
    };
    validate(&emit(&program));
}

#[test]
fn emits_valid_module_with_while_loop() {
    // `let i = 0; while (i < 3) { i = i + 1 } i`
    let program = IrProgram {
        entry: crate::ir::EntryKind::Script,
        locals: 1,
        stmts: vec![
            IrStmt::Decl {
                local: 0,
                init: IrNode::Num(0.0),
            },
            IrStmt::While {
                cond: IrNode::Binary {
                    op: BinOp::Lt,
                    lhs: Box::new(IrNode::Local(0)),
                    rhs: Box::new(IrNode::Num(3.0)),
                },
                body: vec![IrStmt::Expr(IrNode::Assign {
                    local: 0,
                    value: Box::new(IrNode::Binary {
                        op: BinOp::Add,
                        lhs: Box::new(IrNode::Local(0)),
                        rhs: Box::new(IrNode::Num(1.0)),
                    }),
                })],
                update: Vec::new(),
                label: None,
            },
            IrStmt::Expr(IrNode::Local(0)),
        ],
        functions: Vec::new(),
        module_cells: 0,
    };
    validate(&emit(&program));
}

#[test]
fn emits_valid_module_with_switch() {
    // `let x = 2; let r = 0;
    //  switch (x) { case 1: r = 10; break; default: r = 99; case 2: r = 42; break } r`
    // Covers a default clause sitting between cases plus a `break` inside a body.
    let assign = |local, num| {
        IrStmt::Expr(IrNode::Assign {
            local,
            value: Box::new(IrNode::Num(num)),
        })
    };
    let program = IrProgram {
        entry: crate::ir::EntryKind::Script,
        locals: 3, // x, r, and the discriminant temp
        stmts: vec![
            IrStmt::Decl {
                local: 0,
                init: IrNode::Num(2.0),
            },
            IrStmt::Decl {
                local: 1,
                init: IrNode::Num(0.0),
            },
            IrStmt::Switch {
                disc_local: 2,
                disc: IrNode::Local(0),
                cases: vec![
                    IrCase {
                        test: Some(IrNode::Num(1.0)),
                        body: vec![assign(1, 10.0), IrStmt::Break(None)],
                    },
                    IrCase {
                        test: None,
                        body: vec![assign(1, 99.0)],
                    },
                    IrCase {
                        test: Some(IrNode::Num(2.0)),
                        body: vec![assign(1, 42.0), IrStmt::Break(None)],
                    },
                ],
            },
            IrStmt::Expr(IrNode::Local(1)),
        ],
        functions: Vec::new(),
        module_cells: 0,
    };
    validate(&emit(&program));
}

#[test]
fn emits_valid_module_with_boxed_condition() {
    // `if (true) { 1 } else { 2 }` — the generalized `emit_cond` must
    // stay valid wasm when the condition is a boxed (non-number) jsval.
    let program = IrProgram {
        entry: crate::ir::EntryKind::Script,
        locals: 0,
        stmts: vec![IrStmt::If {
            cond: IrNode::Bool(true),
            then_body: vec![IrStmt::Expr(IrNode::Num(1.0))],
            else_body: vec![IrStmt::Expr(IrNode::Num(2.0))],
        }],
        functions: Vec::new(),
        module_cells: 0,
    };
    validate(&emit(&program));
}

#[test]
fn emits_valid_module_with_strict_equality() {
    // `1 === 2` and `null !== undefined` — the strict-equality path uses
    // both scratch locals, select, and mixed f64/i64 bit ops.
    for op in [BinOp::Eq, BinOp::Ne] {
        let program = expr_program(IrNode::Binary {
            op,
            lhs: Box::new(IrNode::Num(1.0)),
            rhs: Box::new(IrNode::Null),
        });
        validate(&emit(&program));
    }
}

#[test]
fn emits_valid_module_with_ternary() {
    // `true ? 42 : 0` — the ternary lowers to a typed `if`/`else`.
    let program = expr_program(IrNode::Ternary {
        cond: Box::new(IrNode::Bool(true)),
        then_branch: Box::new(IrNode::Num(42.0)),
        else_branch: Box::new(IrNode::Num(0.0)),
    });
    validate(&emit(&program));
}

#[test]
fn emits_valid_module_with_string_concatenation() {
    // `"foo" + "bar"` — the `+` dispatch uses both scratch locals, a
    // typed `if`, and a call into the appended `__concat` helper.
    let bytes = emit(&expr_program(IrNode::Binary {
        op: BinOp::Add,
        lhs: Box::new(IrNode::Str("foo".into())),
        rhs: Box::new(IrNode::Str("bar".into())),
    }));
    validate(&bytes);
    assert_eq!(completion(&bytes), "foobar");
}

#[test]
fn heap_blocks_write_the_type_byte_header() {
    // Every heap block begins with its TYPE BYTE at the base offset. Run
    // a literal, take the low 32 bits of the returned jsval as the block base,
    // and assert the byte there is the expected kind (0 string / 1 array / 2
    // object) and the `flags`/`class` bytes are zero, except a static string's
    // `flags`, which carry `INTERNED` ([`header`] skips the `gc` epoch byte).
    for (src, expected_type, flags) in [
        ("\"hi\"", 0u8, crate::abi::STR_FLAG_INTERNED),
        ("[7, 8]", 1u8, 0),
        ("let o = {a: 1}; o", 2u8, 0),
    ] {
        let bytes = emit_throwing(lower_js(src));
        validate(&bytes);
        let (bits, memory) = thrown(&bytes);
        // A heap jsval carries tag 0b101 and the block base in its low 32 bits.
        assert_eq!((bits >> 48) & 0b111, 0b101, "{src} should be a heap jsval");
        let base = (bits & 0xFFFF_FFFF) as usize;
        assert_eq!(
            header(&memory, base),
            [expected_type, flags, 0],
            "header bytes for {src}"
        );
    }
}

#[test]
fn emits_valid_module_with_function_and_call() {
    // `function add(a, b) { return a + b } add(40, 2)` under the uniform ABI
    // (env-last): locals 0 to 3 are the argument slots, then env and argc.
    let program = IrProgram {
        entry: crate::ir::EntryKind::Script,
        locals: 0,
        module_cells: 0,
        stmts: vec![IrStmt::Expr(IrNode::Call {
            func: 1,
            args: vec![IrNode::Num(40.0), IrNode::Num(2.0)],
        })],
        functions: vec![IrFunction {
            params: 6,
            arity: 2,
            locals: 6,
            body: vec![IrStmt::Return(Some(IrNode::Binary {
                op: BinOp::Add,
                lhs: Box::new(IrNode::Local(0)),
                rhs: Box::new(IrNode::Local(1)),
            }))],
            machine: None,
            info: crate::ir::FnInfo::default(),
        }],
    };
    validate(&emit(&program));
}

#[test]
fn a_named_function_gets_a_direct_entry() {
    let call = |args| IrStmt::Expr(IrNode::Call { func: 1, args });
    let function = |body| IrFunction {
        params: 6,
        arity: 2,
        locals: 6,
        body: vec![IrStmt::Return(Some(body))],
        machine: None,
        info: crate::ir::FnInfo::default(),
    };
    let program = |body, args| IrProgram {
        entry: crate::ir::EntryKind::Script,
        locals: 0,
        module_cells: 0,
        stmts: vec![call(args)],
        functions: vec![function(body)],
    };

    let (split, boxed) = super::direct::split(&program(IrNode::Local(0), vec![IrNode::Num(1.0)]));
    assert_eq!(boxed, 1);
    let params: Vec<u32> = split.functions.iter().map(|f| f.params).collect();
    assert_eq!(params, [6, 2]);
    assert_eq!(
        split.stmts,
        vec![IrStmt::Expr(IrNode::Call {
            func: 2,
            args: vec![IrNode::Num(1.0), IrNode::Undefined],
        })]
    );

    // A receiver, or more arguments than parameters, takes the boxed entry.
    for whole in [
        program(IrNode::ThisGlobal, Vec::new()),
        program(IrNode::Local(0), vec![IrNode::Undefined; 3]),
    ] {
        assert_eq!(super::direct::split(&whole), (whole, 1));
    }
}

#[test]
fn emits_valid_module_with_function_value_and_indirect_call() {
    // `function id(x){ return x } let f = id; f(42)` — a function value plus a
    // `call_indirect` through the funcref table. `id` is wasm function 1, so
    // its table index is 0. Under the uniform ABI (env-last) `x` is local 0.
    let program = IrProgram {
        entry: crate::ir::EntryKind::Script,
        locals: 1,
        module_cells: 0,
        stmts: vec![
            IrStmt::Decl {
                local: 0,
                init: IrNode::FuncValue {
                    table_index: 0,
                    captures: vec![],
                    kind: crate::ir::FnKind::Plain,
                },
            },
            IrStmt::Expr(IrNode::CallIndirect {
                callee: Box::new(IrNode::Local(0)),
                args: vec![IrNode::Num(42.0)],
                not_callable: CalleeError::not_a_function("f"),
            }),
        ],
        functions: vec![IrFunction {
            params: 6,
            arity: 2,
            locals: 6,
            body: vec![IrStmt::Return(Some(IrNode::Local(0)))],
            machine: None,
            info: crate::ir::FnInfo::default(),
        }],
    };
    let bytes = emit(&program);
    validate(&bytes);
    // The module must carry a funcref table for the indirect call.
    let mut has_table = false;
    for payload in wasmparser::Parser::new(0).parse_all(&bytes) {
        if let wasmparser::Payload::TableSection(reader) = payload.expect("valid payload") {
            assert_eq!(reader.count(), 1, "exactly one funcref table");
            has_table = true;
        }
    }
    assert!(
        has_table,
        "a function-value module must emit a table section"
    );
}

#[test]
fn emits_valid_closure_module_with_cells_and_env() {
    // A closure that captures and returns an enclosing binding: the emitted
    // module (boxed cell `CellNew`/`CellGet`, environment block, and
    // env-slot function value) must be a valid wasm module.
    let program = crate::codegen::lower(
        &crate::frontend::parse(
            "function adder(x){ return y => x + y } adder(5)(37)",
            crate::frontend::Dialect::Js,
            crate::frontend::Goal::Detect,
        )
        .expect("parse"),
    )
    .expect("lower");
    let bytes = emit(&program);
    validate(&bytes);
    // It computes the closure result end to end.
    assert_eq!(completion(&bytes), "42", "closure result should be 42");
}

/// Lower and emit JavaScript `src`.
fn emit_js(src: &str) -> Vec<u8> {
    let program = crate::codegen::lower(
        &crate::frontend::parse(
            src,
            crate::frontend::Dialect::Js,
            crate::frontend::Goal::Detect,
        )
        .expect("parse"),
    )
    .expect("lower");
    emit(&program)
}

#[test]
fn static_string_blobs_are_8_aligned() {
    // Odd-length literals are each padded to 8, so every blob base (and the
    // heap start after them) is 8-aligned.
    let program = crate::codegen::lower(
        &crate::frontend::parse(
            "let a = 'a'; let b = 'abc'; let c = 'abcdefghi'; a + b + c",
            crate::frontend::Dialect::Js,
            crate::frontend::Goal::Detect,
        )
        .expect("parse"),
    )
    .expect("lower");
    let _disposal = realm::DisposalScope::of(&program);
    let (offsets, heap_start) = super::sections::collect_strings(&program);
    assert!(offsets.len() >= 3, "three literals interned");
    for (text, offset) in offsets.iter() {
        assert_eq!(offset % 8, 0, "blob {text:?} at {offset} is not 8-aligned");
    }
    assert_eq!(
        heap_start % 8,
        0,
        "heap start {heap_start} is not 8-aligned"
    );
}

/// `STR_FLAG_BUFFERED` where a concatenation sets it: `gc_stress` builds an
/// append buffer for every one, these short strings have none otherwise.
fn concat_flag() -> u8 {
    if crate::emit::gc_stress_from_env() == 0 {
        0
    } else {
        crate::abi::STR_FLAG_BUFFERED
    }
}

#[test]
fn every_block_is_8_aligned_with_zero_header_bytes() {
    // Guest-allocated (concat, array, object, function, Map, Date, generator)
    // and builtin-allocated (String(n), string/array methods, promises) blocks
    // all start 8-aligned with header bytes 2..3 (`flags`, `class`) zero,
    // except a fresh arrow's `flags`, which is `LAZY`, and a concatenation's
    // under `gc_stress`. Byte 1 (`gc`) is the
    // mark epoch, non-zero after a collection (design/runtime-memory.md §5.2).
    for src in [
        "'x' + 1",
        "let n = 3; [1, n]",
        "let o = {a: 1, bc: 2}; o",
        "let f = (x) => x; f",
        "new Map()",
        "new Date(0)",
        "function* g() { yield 1 } g()",
        "String(12345)",
        "'abc'.toUpperCase()",
        "'abcde'.slice(1)",
        "[1, 2, 3].slice(1)",
        "'a,b'.split(',')",
        "Promise.resolve(1)",
        "new Promise((r) => r(1))",
    ] {
        // Allocate an odd-sized block first so an unrounded allocator would
        // misalign the block under test.
        let bytes = emit_throwing(lower_js(&format!("let pad = 'ab' + 'c'; {src}")));
        validate(&bytes);
        let (bits, memory) = thrown(&bytes);
        assert_eq!((bits >> 48) & 0b111, 0b101, "{src} should be a heap jsval");
        let base = (bits & 0xFFFF_FFFF) as usize;
        assert_eq!(base % 8, 0, "{src}: block base {base} is not 8-aligned");
        for (name, offset) in [
            ("flags", crate::abi::HEADER_FLAGS_OFFSET),
            ("class", crate::abi::HEADER_CLASS_OFFSET),
        ] {
            let want = if name == "flags" && memory[base] == crate::abi::TYPE_FUNCTION {
                crate::abi::FUNC_FLAG_LAZY
            } else if name == "flags" && src == "'x' + 1" {
                concat_flag()
            } else {
                0
            };
            assert_eq!(
                memory[base + offset as usize],
                want,
                "{src}: header {name} byte"
            );
        }
    }
}

#[test]
fn runtime_strings_and_promises_are_aligned_and_zeroed() {
    use crate::abi::{
        ARRAY_ELEMS_OFFSET, ELEMS_DATA_OFFSET, PROMISE_PENDING, STR_FLAG_TWO_BYTE, TYPE_PROMISE,
        TYPE_STRING, UNDEFINED,
    };
    let bytes = emit_js("let s = 'odd'; s");
    let start = usize::try_from(data_layout(&bytes).1.expect("heap start")).expect("start");
    assert_eq!(start % 8, 0, "heap start is 8-aligned");
    let base_of = |bits: u64| {
        assert_eq!((bits >> 48) & 0b111, 0b101, "a heap jsval");
        usize::try_from(bits & 0xFFFF_FFFF).expect("base")
    };
    let u32_at =
        |mem: &[u8], at: usize| u32::from_le_bytes(mem[at..at + 4].try_into().expect("u32"));
    let u64_at =
        |mem: &[u8], at: usize| u64::from_le_bytes(mem[at..at + 8].try_into().expect("u64"));

    // A runtime Latin-1 string: 3 one-byte units, flags clear.
    let (bits, mem) = thrown(&emit_throwing(lower_js(
        "let pad = 'ab' + 'c'; String(123)",
    )));
    let s = base_of(bits);
    assert_eq!(s % 8, 0);
    assert_eq!(header(&mem, s), [TYPE_STRING, 0, 0]);
    assert_eq!(u32_at(&mem, s + 4), 3);
    // A two-byte concatenation sets the flag; its 3 units take 6 data bytes.
    let (bits, mem) = thrown(&emit_throwing(lower_js(
        "let pad = 'ab' + 'c'; let w = '\\u0100\\u0101'; w + 'b'",
    )));
    let t = base_of(bits);
    assert_eq!(t % 8, 0);
    assert_eq!(
        header(&mem, t),
        [TYPE_STRING, STR_FLAG_TWO_BYTE | concat_flag(), 0]
    );
    assert_eq!(u32_at(&mem, t + 4), 3);

    // Two pending promises: the 40-byte runtime-memory.md §3.4 layout, `seq`
    // counting on in creation order.
    let (bits, mem) = thrown(&emit_throwing(lower_js(
        "let f = () => {}; [new Promise(f), new Promise(f)]",
    )));
    let store =
        usize::try_from(u32_at(&mem, base_of(bits) + ARRAY_ELEMS_OFFSET as usize)).expect("store");
    let data = store + ELEMS_DATA_OFFSET as usize;
    let (p, q) = (base_of(u64_at(&mem, data)), base_of(u64_at(&mem, data + 8)));
    for at in [p, q] {
        assert_eq!(at % 8, 0);
        assert_eq!(header(&mem, at), [TYPE_PROMISE, 0, 0]);
        assert_eq!(u32_at(&mem, at + 4), 0, "props");
        // `proto` = `%Promise.prototype%`.
        assert_eq!(
            mem[at + 14..at + 16],
            [0xFD, 0x7F],
            "proto is a heap pointer"
        );
        assert_eq!(u32_at(&mem, at + 16).cast_signed(), PROMISE_PENDING);
        assert_eq!(u32_at(&mem, at + 20), 0, "no reactions");
        assert_eq!(u64_at(&mem, at + 24), UNDEFINED);
        assert_eq!(u32_at(&mem, at + 36), 0, "rejected_next");
    }
    assert_eq!(u32_at(&mem, q + 32), u32_at(&mem, p + 32) + 1, "seq");
}

#[test]
#[allow(clippy::too_many_lines)] // one straight-line layout walk per kind
fn object_family_blocks_carry_the_prefix_and_payload_offsets() {
    use crate::abi::{
        ARRAY_ELEMS_OFFSET, ARRAY_LEN_OFFSET, DATE_MS_OFFSET, ELEMS_CAP_OFFSET, ELEMS_DATA_OFFSET,
        FUNC_ENV_OFFSET, FUNC_FLAG_CONSTRUCTOR, FUNC_FLAG_LAZY, FUNC_INDEX_OFFSET, GEN_DONE_OFFSET,
        GEN_ENV_OFFSET, GEN_STATE_OFFSET, MAP_ENTRIES_OFFSET, MAP_SIZE_OFFSET, OBJ_PROPS_OFFSET,
        OBJ_PROTO_OFFSET, PROMISE_FULFILLED, PROMISE_STATE_OFFSET, PROMISE_VALUE_OFFSET,
        TYPE_ARRAY, TYPE_DATE, TYPE_ELEMS, TYPE_FUNCTION, TYPE_GENERATOR, TYPE_MAP, TYPE_OBJECT,
        TYPE_PROMISE, TYPE_SET, UNDEFINED,
    };
    use crate::abi::{
        ELEMS_FLAG_WEAK, FINREG_CELLS_OFFSET, FINREG_CLEANUP_OFFSET, FINREG_FLAGS_OFFSET,
        FINREG_JOB_NEXT_OFFSET, HOLE, TYPE_FINREG, TYPE_SYMBOL, TYPE_WEAKMAP, TYPE_WEAKREF,
        TYPE_WEAKSET, WEAK_ENTRIES_OFFSET, WEAK_LIVE_OFFSET, WEAK_NEXT_OFFSET,
        WEAKREF_TARGET_OFFSET,
    };
    let u32_at = |mem: &[u8], at: u32| {
        let at = at as usize;
        u32::from_le_bytes(mem[at..at + 4].try_into().expect("u32"))
    };
    let u64_at = |mem: &[u8], at: u32| {
        let at = at as usize;
        u64::from_le_bytes(mem[at..at + 8].try_into().expect("u64"))
    };
    // `%Function.prototype%`: a non-lazy `TYPE_FUNCTION` block.
    let function_proto = |mem: &[u8], bits: u64| {
        assert_eq!(
            (bits >> 48) & 0b111,
            0b101,
            "function proto is a heap block"
        );
        let at = usize::try_from(bits & 0xFFFF_FFFF).expect("base");
        assert_eq!(
            header(mem, at),
            [TYPE_FUNCTION, 0, 0],
            "%Function.prototype%"
        );
    };
    let heap = |src: &str, kind: u8, flags: u8| {
        let bytes = emit_throwing(lower_js(src));
        validate(&bytes);
        let (bits, memory) = thrown(&bytes);
        assert_eq!((bits >> 48) & 0b111, 0b101, "{src} should be a heap jsval");
        let base = u32::try_from(bits & 0xFFFF_FFFF).expect("base");
        assert_eq!(base % 8, 0, "{src}: 8-aligned");
        let at = base as usize;
        assert_eq!(header(&memory, at), [kind, flags, 0], "{src}: header");
        assert_eq!(u32_at(&memory, base + OBJ_PROPS_OFFSET), 0, "{src}: props");
        let proto = u64_at(&memory, base + OBJ_PROTO_OFFSET);
        if kind == TYPE_FUNCTION {
            function_proto(&memory, proto);
        } else {
            // Arrays, Map/Set, promises and dates inherit from their realm
            // prototype, generators from %Object.prototype%: an ordinary
            // object, except %Array.prototype%, itself an array.
            assert_eq!((proto >> 48) & 0b111, 0b101, "{src}: proto is a heap block");
            let at = usize::try_from(proto & 0xFFFF_FFFF).expect("base");
            let proto_kind = if kind == TYPE_ARRAY {
                TYPE_ARRAY
            } else {
                TYPE_OBJECT
            };
            assert_eq!(memory[at], proto_kind, "{src}: proto");
        }
        (base, memory)
    };

    let (func, mem) = heap(
        "function f(x) { return x } f",
        TYPE_FUNCTION,
        FUNC_FLAG_LAZY | FUNC_FLAG_CONSTRUCTOR,
    );
    assert_eq!(u32_at(&mem, func + FUNC_INDEX_OFFSET), 0, "func_idx");
    assert_eq!(u32_at(&mem, func + FUNC_INDEX_OFFSET + 4), 0, "reserved");
    assert_eq!(u64_at(&mem, func + FUNC_ENV_OFFSET), UNDEFINED, "env slot");

    let (closure, mem) = heap(
        "let n = 1; let g = () => n; g",
        TYPE_FUNCTION,
        FUNC_FLAG_LAZY,
    );
    let env = u64_at(&mem, closure + FUNC_ENV_OFFSET);
    assert_eq!((env >> 48) & 0b111, 0b101, "closure env is a heap block");

    for (src, kind, size) in [
        (
            "let m = new Map(); m.set(1, 'a'); m.set(2, 'b'); m",
            TYPE_MAP,
            2,
        ),
        ("let s = new Set(); s.add(1); s", TYPE_SET, 1),
    ] {
        let (handle, mem) = heap(src, kind, 0);
        assert_eq!(u32_at(&mem, handle + MAP_SIZE_OFFSET), size, "{src}: size");
        let entries = u64_at(&mem, handle + MAP_ENTRIES_OFFSET);
        let arr = u32::try_from(entries & 0xFFFF_FFFF).expect("entries");
        assert_eq!(mem[arr as usize], TYPE_ARRAY, "{src}: entries backing");
        assert_eq!(
            u32_at(&mem, arr + ARRAY_LEN_OFFSET),
            2 * size,
            "{src}: pairs"
        );
    }

    // A weak collection keeps its pairs (a WeakSet: its keys) in a flagged
    // element store whose unused and deleted slots hold `HOLE` keys
    // (`undefined` values); the collector link is clear outside a cycle.
    // `_start` reports the throw after `main` returned, and its first output
    // allocates the render buffer: under `gc_stress` that collects while only
    // the thrown handle and the realm are roots. So every live key is a realm
    // intrinsic, and the pair positions are not pinned: a collection compacts
    // the store (the deleted pair's tombstone goes away).
    let (weak, mem) = heap(
        "let k = {}; let w = new WeakMap(); w.set(k, 1); w.set(Object.prototype, 2); w.delete(k); w",
        TYPE_WEAKMAP,
        0,
    );
    assert_eq!(u32_at(&mem, weak + WEAK_NEXT_OFFSET), 0, "weak_next");
    assert_eq!(u32_at(&mem, weak + WEAK_LIVE_OFFSET), 1, "live pairs");
    let store = u32_at(&mem, weak + WEAK_ENTRIES_OFFSET);
    assert_eq!(
        header(&mem, store as usize),
        [TYPE_ELEMS, ELEMS_FLAG_WEAK, 0],
        "weak store"
    );
    assert_eq!(u32_at(&mem, store + ELEMS_CAP_OFFSET), 8, "four pairs");
    let slot = |i: u32| u64_at(&mem, store + ELEMS_DATA_OFFSET + 8 * i);
    let (live, empty): (Vec<u32>, Vec<u32>) = (0..4).partition(|&i| slot(2 * i) != HOLE);
    assert_eq!(live.len(), 1, "one live pair");
    let key = slot(2 * live[0]);
    assert_eq!(mem[(key & 0xFFFF_FFFF) as usize], TYPE_OBJECT, "key");
    assert_eq!(slot(2 * live[0] + 1), 2.0_f64.to_bits(), "value");
    for i in empty {
        assert_eq!(
            [slot(2 * i), slot(2 * i + 1)],
            [HOLE, UNDEFINED],
            "empty pair {i}"
        );
    }
    let (weak, mem) = heap(
        "let w = new WeakSet(); w.add(Symbol.iterator); w",
        TYPE_WEAKSET,
        0,
    );
    assert_eq!(u32_at(&mem, weak + WEAK_LIVE_OFFSET), 1, "live keys");
    let store = u32_at(&mem, weak + WEAK_ENTRIES_OFFSET);
    assert_eq!(u32_at(&mem, store + ELEMS_CAP_OFFSET), 4, "four keys");
    let slot = |i: u32| u64_at(&mem, store + ELEMS_DATA_OFFSET + 8 * i);
    assert_eq!(mem[(slot(0) & 0xFFFF_FFFF) as usize], TYPE_SYMBOL, "key");
    assert_eq!(slot(1), HOLE, "unused key");

    // A WeakRef holds its target at @24 (kept alive by `KeepDuringJob`: the
    // drain does not run after a throw); a FinalizationRegistry its cleanup
    // at @24 and `(target, held, token)` cells in a flagged element store
    // whose unused cells are all `undefined`; no job is queued (the target is
    // a realm intrinsic, live at the report's collection) and the collector
    // links are clear outside a cycle.
    let (wr, mem) = heap("let o = { a: 1 }; new WeakRef(o)", TYPE_WEAKREF, 0);
    assert_eq!(u32_at(&mem, wr + WEAK_NEXT_OFFSET), 0, "weak_next");
    let target = u64_at(&mem, wr + WEAKREF_TARGET_OFFSET);
    assert_eq!(mem[(target & 0xFFFF_FFFF) as usize], TYPE_OBJECT, "target");
    let (fr, mem) = heap(
        "let fr = new FinalizationRegistry(function () {}); fr.register(Object.prototype, 7); fr",
        TYPE_FINREG,
        0,
    );
    assert_eq!(u32_at(&mem, fr + WEAK_NEXT_OFFSET), 0, "weak_next");
    assert_eq!(u32_at(&mem, fr + FINREG_FLAGS_OFFSET), 0, "flags");
    assert_eq!(u32_at(&mem, fr + FINREG_JOB_NEXT_OFFSET), 0, "job_next");
    let cleanup = u64_at(&mem, fr + FINREG_CLEANUP_OFFSET);
    assert_eq!(
        mem[(cleanup & 0xFFFF_FFFF) as usize],
        TYPE_FUNCTION,
        "cleanup"
    );
    let store = u32_at(&mem, fr + FINREG_CELLS_OFFSET);
    assert_eq!(
        header(&mem, store as usize),
        [TYPE_ELEMS, ELEMS_FLAG_WEAK, 0],
        "cell store"
    );
    assert_eq!(u32_at(&mem, store + ELEMS_CAP_OFFSET), 12, "four cells");
    let slot = |i: u32| u64_at(&mem, store + ELEMS_DATA_OFFSET + 8 * i);
    assert_eq!(mem[(slot(0) & 0xFFFF_FFFF) as usize], TYPE_OBJECT, "target");
    assert_eq!(
        [slot(1), slot(2)],
        [7.0_f64.to_bits(), UNDEFINED],
        "held, token"
    );
    assert_eq!([slot(3), slot(4), slot(5)], [UNDEFINED; 3], "unused cell");

    // An array literal owns a `cap = len` store; pushes grow it by doubling
    // from 4, and the handle never moves.
    let (lit, mem) = heap("[1, 2, 3]", TYPE_ARRAY, 0);
    assert_eq!(u32_at(&mem, lit + ARRAY_LEN_OFFSET), 3, "literal len");
    let store = u32_at(&mem, lit + ARRAY_ELEMS_OFFSET);
    assert_eq!(mem[store as usize], TYPE_ELEMS, "literal store");
    assert_eq!(u32_at(&mem, store + ELEMS_CAP_OFFSET), 3, "literal cap");
    assert_eq!(
        u64_at(&mem, store + ELEMS_DATA_OFFSET + 16),
        3.0_f64.to_bits()
    );
    let (grown, mem) = heap(
        "let a = []; let b = a; for (let i = 0; i < 5; i++) a.push(i); b",
        TYPE_ARRAY,
        0,
    );
    assert_eq!(u32_at(&mem, grown + ARRAY_LEN_OFFSET), 5, "grown len");
    let store = u32_at(&mem, grown + ARRAY_ELEMS_OFFSET);
    assert_eq!(u32_at(&mem, store + ELEMS_CAP_OFFSET), 8, "0 -> 4 -> 8");
    assert_eq!(
        u64_at(&mem, store + ELEMS_DATA_OFFSET + 32),
        4.0_f64.to_bits()
    );
    let (empty, mem) = heap("[]", TYPE_ARRAY, 0);
    assert_eq!(u32_at(&mem, empty + ARRAY_ELEMS_OFFSET), 0, "no store");

    let (promise, mem) = heap("Promise.resolve(7)", TYPE_PROMISE, 0);
    assert_eq!(
        u32_at(&mem, promise + PROMISE_STATE_OFFSET).cast_signed(),
        PROMISE_FULFILLED
    );
    assert_eq!(
        u64_at(&mem, promise + PROMISE_VALUE_OFFSET),
        7.0_f64.to_bits()
    );

    let (generator, mem) = heap(
        "function* gen() { yield 1 } let it = gen(); it.next(); it",
        TYPE_GENERATOR,
        0,
    );
    assert_eq!(
        u32_at(&mem, generator + GEN_STATE_OFFSET),
        1,
        "state after one yield"
    );
    assert_eq!(u32_at(&mem, generator + GEN_DONE_OFFSET), 0, "not done");
    let frame = u64_at(&mem, generator + GEN_ENV_OFFSET);
    assert_eq!((frame >> 48) & 0b111, 0b101, "frame is a heap block");

    // The payload is the TimeClip'd time value (truncated toward zero).
    let (date, mem) = heap("new Date(1234.5)", TYPE_DATE, 0);
    assert_eq!(u64_at(&mem, date + DATE_MS_OFFSET), 1234_f64.to_bits());
}

/// The number of `global.set` of the dirty-bits global in `bytes`.
fn dirty_bit_sets(bytes: &[u8]) -> usize {
    let mut sets = 0;
    for payload in wasmparser::Parser::new(0).parse_all(bytes) {
        if let wasmparser::Payload::CodeSectionEntry(body) = payload.expect("valid payload") {
            let mut ops = body.get_operators_reader().expect("operators");
            while !ops.eof() {
                if let wasmparser::Operator::GlobalSet { global_index } =
                    ops.read().expect("operator")
                    && global_index == super::DIRTY_GLOBAL
                {
                    sets += 1;
                }
            }
        }
    }
    sets
}

/// Compile `src` through the front end and codegen.
fn compile(src: &str) -> Vec<u8> {
    let program = crate::frontend::parse(
        src,
        crate::frontend::Dialect::Js,
        crate::frontend::Goal::Detect,
    )
    .expect("parse");
    emit(&crate::codegen::lower(&program).expect("lower"))
}

#[test]
fn dirty_bits_are_set_only_when_tested() {
    // Intrinsics-sealed with inline namespaces: no guard, so `__set`,
    // `__super_set`, `__set_bool`, `__define`, `__delete`, `__define_own`,
    // `__set_integrity` and `__set_proto` never touch the bits.
    assert_eq!(
        dirty_bit_sets(&compile("let a = []; a.push(Math.max(1, 2))")),
        0
    );
    // A push guard (not intrinsics-sealed) or a watched-namespace guard (an
    // escaping `Math`) makes the eight helpers set the bits (`__set_bool`
    // overwrites a receiver's own data property in place, as `__super_set`
    // does: `Reflect.set` and a trap-less proxy `[[Set]]` can reach a
    // watched intrinsic).
    assert_eq!(
        dirty_bit_sets(&compile("Object.prototype.x = 1; let a = []; a.push(1)")),
        8
    );
    assert_eq!(dirty_bit_sets(&compile("let m = Math; Math.max(1, 2)")), 8);
    // An unwatched namespace guard compares the member instead.
    assert_eq!(
        dirty_bit_sets(&compile("let o = Object; Object.keys({})")),
        0
    );
}

/// The byte FNV-1a the intern table used before strings hashed code units.
fn byte_fnv1a(bytes: &[u8]) -> u32 {
    bytes.iter().fold(0x811C_9DC5, |h: u32, &b| {
        (h ^ u32::from(b)).wrapping_mul(0x0100_0193)
    })
}

#[test]
fn fnv1a_over_ascii_units_equals_the_byte_hash() {
    for text in [
        "",
        "a",
        "length",
        "prototype",
        "constructor",
        "0",
        "4294967294",
    ] {
        let units = crate::ir::JsStr::from(text);
        assert_eq!(
            super::fnv1a(units.as_units().iter().copied()),
            byte_fnv1a(text.as_bytes()),
            "{text:?}"
        );
    }
    // Pinned values of the 32-bit FNV-1a.
    assert_eq!(super::fnv1a([]), 0x811C_9DC5);
    assert_eq!(super::fnv1a("a".encode_utf16()), 0xE40C_292C);
    // A two-byte unit is one round, not two byte rounds.
    assert_eq!(
        super::fnv1a([0x0100]),
        (0x811C_9DC5u32 ^ 0x0100).wrapping_mul(0x0100_0193)
    );
}

#[test]
fn is_array_index_runs_on_code_units() {
    let index = |text: &str| super::is_array_index(&text.encode_utf16().collect::<Vec<_>>());
    assert!(index("0"));
    assert!(index("7"));
    assert!(index("4294967294"));
    assert!(!index("4294967295"));
    assert!(!index("01"));
    assert!(!index(""));
    assert!(!index("-1"));
    assert!(!index("1.5"));
    assert!(!index("42949672940"));
    // A full-width digit is not an index.
    assert!(!index("\u{FF11}"));
    assert!(!super::is_array_index(&[0x31, 0xD800]));
}

#[test]
fn static_string_blocks_are_canonical() {
    use crate::ir::JsStr;
    let header = |block: &[u8]| {
        (
            block[0],
            block[2],
            u32::from_le_bytes([block[4], block[5], block[6], block[7]]),
        )
    };
    let interned = abi::STR_FLAG_INTERNED;
    let two_byte = abi::STR_FLAG_TWO_BYTE;
    // `é` fits Latin-1: a one-byte block holding 0xE9, len 1.
    let block = super::sections::str_block(&JsStr::from("é"));
    assert_eq!(header(&block), (abi::TYPE_STRING, interned, 1));
    assert_eq!(&block[8..], [0xE9]);
    // `Ā` (U+0100) does not: a TWO_BYTE block, len 1, one UTF-16LE unit.
    let block = super::sections::str_block(&JsStr::from("Ā"));
    assert_eq!(header(&block), (abi::TYPE_STRING, interned | two_byte, 1));
    assert_eq!(&block[8..], [0x00, 0x01]);
    // A lone surrogate: TWO_BYTE, len 1.
    let block = super::sections::str_block(&[0xD800].into_iter().collect());
    assert_eq!(header(&block), (abi::TYPE_STRING, interned | two_byte, 1));
    assert_eq!(&block[8..], [0x00, 0xD8]);
    // An astral code point is two units.
    let block = super::sections::str_block(&JsStr::from("😀"));
    assert_eq!(header(&block), (abi::TYPE_STRING, interned | two_byte, 2));
    assert_eq!(&block[8..], [0x3D, 0xD8, 0x00, 0xDE]);
    // ASCII stays byte-identical; an index spelling keeps ARRAY_INDEX.
    let block = super::sections::str_block(&JsStr::from("12"));
    assert_eq!(
        header(&block),
        (abi::TYPE_STRING, interned | abi::STR_FLAG_ARRAY_INDEX, 2)
    );
    assert_eq!(&block[8..], *b"12");
}

#[test]
fn two_byte_literals_take_twice_the_data() {
    // Five units are 10 data bytes two-byte (a 24-byte block after the 8-byte
    // header and padding), but 5 one-byte.
    let program = expr_program(IrNode::Binary {
        op: BinOp::Add,
        lhs: Box::new(IrNode::Str("ĀĀĀĀĀ".into())),
        rhs: Box::new(IrNode::Str("ééééé".into())),
    });
    let _disposal = realm::DisposalScope::of(&program);
    let (offsets, _) = collect_strings(&program);
    let wide = *offsets.get("ĀĀĀĀĀ").expect("two-byte literal placed");
    let narrow = *offsets.get("ééééé").expect("one-byte literal placed");
    assert_eq!(narrow - wide, 24, "8 + 2 * 5 bytes, padded to 8");
}

#[test]
fn builtin_bodies_validate() {
    // Every builtin body is emitted into every module, so an unbalanced
    // builtin stack makes even the smallest program invalid wasm.
    validate(&compile("console.log(1)"));
    validate(&compile(
        "const s = 'Hello, World';
        const r = [
            s.indexOf('o'), s.includes('W'), s.slice(1, 3), s.toUpperCase(), s.toLowerCase(),
            s.toLocaleUpperCase(), s.toLocaleLowerCase(), s.charAt(1), s.trim(), s.trimStart(),
            s.trimEnd(), s.repeat(2), s.startsWith('H'), s.endsWith('d'), s.padStart(20, '*'),
            s.padEnd(20, '*'), s.substring(2, 5), s.split(', '), s.at(-1), s.charCodeAt(0),
            s.codePointAt(0), s.concat('!'), s.lastIndexOf('o'), s.localeCompare('a'),
            s.normalize(), s.search('o'), s.match('o'), s.matchAll('o'), s.replace('o', '0'),
            s.replaceAll('o', '0'), s.isWellFormed(), s.toWellFormed(),
        ];
        console.log(r.length)",
    ));
    validate(&compile(
        "const it = Iterator.from([1, 2, 3]).map((x) => x * 2).filter((x) => x > 2);
        console.log(it.take(1).toArray(), Math.sumPrecise([0.1, 0.2]));
        Promise.all([Promise.resolve(1), 2]).then((v) => console.log(v));
        Promise.any([Promise.reject(1)]).catch((e) => console.log(e.errors));",
    ));
}

#[test]
fn array_buffer_bodies_validate() {
    // A program naming `ArrayBuffer` carries the binary-data collector and
    // renderer arms (DESIGN.md §6.3); every body must stay valid wasm.
    validate(&compile(
        "const b = new ArrayBuffer(8, { maxByteLength: 16 });
        b.resize(12);
        const c = b.slice(1, -1), d = b.transfer(4), e = d.transferToFixedLength();
        console.log(ArrayBuffer.isView(b), b.detached, c.byteLength, d.maxByteLength,
            e.resizable, b, c, ArrayBuffer[Symbol.species] === ArrayBuffer)",
    ));
}

#[test]
fn typed_array_bodies_validate() {
    // A program naming a typed-array constructor carries the §6.3 hooks in
    // the property helpers, the inline `ta[k]` arms, the iterator arm and
    // the collector and renderer arms; every body must stay valid wasm.
    validate(&compile(
        "const b = new ArrayBuffer(8, { maxByteLength: 16 });
        const t = new Int16Array(b), u = new Uint8Array([1, 2, 300]), f = Float32Array.of(1.5, NaN);
        const k = 1, s = '1.5';
        t[k] = 7; u[s] = 2; t[0] = u[k] + t[k];
        Object.defineProperty(u, '0', { value: 9 });
        console.log(t.length, t.byteLength, t.byteOffset, t.buffer === b, u, [...f], 0 in u,
            Object.keys(u), Object.getOwnPropertyDescriptor(u, 1), delete u.x,
            Uint8ClampedArray.from({ length: 2, 0: 300 }, (v) => v), Object.isFrozen(u),
            Object.prototype.toString.call(f), new Float64Array(t), [...u.entries()]);
        for (const i in u) console.log(i);",
    ));
}

#[test]
fn typed_array_method_bodies_validate() {
    // The `%TypedArray.prototype%` methods of stage T3b (DESIGN.md §7.9):
    // every body must stay valid wasm.
    let methods = "const t = new Int16Array([3, 1, 2]), u = new Float64Array(4);
        const cb = (v, i) => v > i;
        console.log(t.at(-1), t.copyWithin(0, 1), t.every(cb), t.fill(1, 1), t.filter(cb),
            t.find(cb), t.findIndex(cb), t.findLast(cb), t.findLastIndex(cb), t.forEach(cb),
            t.includes(2, 1), t.indexOf(2), t.join('-'), t.lastIndexOf(1, -1), t.map((v) => v * 2),
            t.reduce((a, v) => a + v), t.reduceRight((a, v) => a + v, 0), t.reverse(),
            u.set(t, 1), u.set([1, 2]), t.slice(1), t.some(cb), t.sort(), u.sort((a, b) => b - a),
            t.subarray(1, 2), t.toLocaleString(), t.toReversed(), t.toSorted(), t.with(0, 9),
            t.toString === Array.prototype.toString, String(t));";
    validate(&compile(methods));
}

#[test]
fn data_view_bodies_validate() {
    // A program naming `DataView` carries the binary-data collector and
    // renderer arms and the `DataView` helpers (DESIGN.md §6.2); every body
    // must stay valid wasm.
    validate(&compile(
        "const b = new ArrayBuffer(8, { maxByteLength: 16 });
        const v = new DataView(b, 1), w = new DataView(b, 0, 8);
        v.setInt8(0, -1); v.setUint8(1, 2); v.setInt16(0, -2, true); v.setUint16(2, 3);
        v.setInt32(0, -4); v.setUint32(1, 5, true); v.setFloat32(0, 1.5); w.setFloat64(0, NaN);
        console.log(v.getInt8(0), v.getUint8(1), v.getInt16(0, true), v.getUint16(2),
            v.getInt32(0), v.getUint32(1, true), v.getFloat32(0), w.getFloat64(0, true),
            v.buffer === b, v.byteLength, v.byteOffset, v, w, ArrayBuffer.isView(v))",
    ));
}

#[test]
fn bigint_typed_array_bodies_validate() {
    // The `BigInt` kinds (DESIGN.md §6.2, stage T5b): the element arms of
    // `__raw_load` / `__raw_store` and `TypedArraySetElement`'s `ToBigInt`,
    // the content-type checks, the methods' `BigInt` comparisons and the
    // `DataView` `BigInt` accessors; every body must stay valid wasm.
    validate(&compile(
        "const t = new BigInt64Array([1n, -2n]), u = BigUint64Array.of(3n), k = 1;
        t[k] = 5n; t[0] = t[k] + 1n; u.fill(2n ** 64n + 1n);
        const v = new DataView(new ArrayBuffer(16));
        v.setBigInt64(0, -1n); v.setBigUint64(8, 2n, true);
        console.log(t, u, t.includes(5n), t.indexOf(5n), t.lastIndexOf(6n), t.sort(), t.toSorted(),
            t.with(0, 7n), t.map((x) => x * 2n), t.filter((x) => x > 0n), t.slice(1), t.join(),
            new BigInt64Array(u), BigInt64Array.from([1n]), v.getBigInt64(0), v.getBigUint64(8, true));
        try { new BigInt64Array(new Int8Array(1)); } catch (e) { console.log(e.message); }",
    ));
}

#[test]
fn bigint_element_pending_checks_validate() {
    // Every `BigInt` element reader checks the pending flag after the
    // allocating read (DESIGN.md §6.2): the inline `ta[k]` and
    // `Object.values` / `entries` sites, `__own_keys`, `__own_desc` /
    // `__own_prop`, the iterator step, the constructor's typed-array
    // overload, the methods' element reads and cross-kind copies, and the
    // renderer's allocation-free digits; every body must stay valid wasm.
    validate(&compile(
        "const t = new BigInt64Array([1n, -2n]), u = new BigUint64Array(2), k = 0;
        u.set(t); t.set(u, 0); new BigUint64Array(t.buffer, 0, 1).set(t.subarray(1));
        const w = new BigUint64Array(t);
        console.log(t[k], t['1'], Object.values(t), Object.entries(u), Object.getOwnPropertyDescriptor(t, 0),
            Object.getOwnPropertyDescriptors(u), [...t], t.at(-1), t.reverse(), t.reduce((a, b) => a + b),
            t.toReversed(), t.find((x) => x < 0n), w, u.slice(0, 1), t.toLocaleString());
        for (const x of u) console.log(x);",
    ));
}

#[test]
fn computed_and_numeric_pattern_keys_validate() {
    // Pattern keys converted into locals, in statement and expression
    // position, a generator, a rest exclusion list, and numeric class keys.
    validate(&compile(
        "let s = Symbol(), k = 'a', v, r;
        let { [k]: a = 1, 0x10: b, [s]: c, ...rest } = { a: 1 };
        function f({ [k]: x, 1.5: y } = {}) { return x }
        f(({ [k]: v, ...r } = { a: 2 }));
        function* gen() { const { [yield 1]: z } = {}; ({ [yield 2]: v = yield 3 } = {}); return z }
        for (const { [k]: w } of [{}]) {} try { throw {} } catch ({ [k]: e }) {}
        class C { 1() {} static 2() {} get 3() { return 0 } set 3(x) {} 0x10 = 1; static 1e21 = 2 }
        const o = { get a() { return 1 }, ...rest, set a(x) {}, 1.0: 2 };
        console.log(a, b, c, rest, f({}), gen().next(), new C(), o)",
    ));
}

#[test]
fn expression_position_destructuring_validates() {
    // A statement block in expression position runs under operands already
    // pushed (a call argument, a `?:` arm, a `for` update, a generator).
    validate(&compile(
        "let a, b, o = {};
        function f(x, y) { return y }
        f(1, [a, [b = 2], ...o.r] = [1, [], 3]);
        true ? ({ a, b: { c: b } = {} } = { a: 1 }) : 0;
        for (let i = 0; i < 3; i++, [a, b] = [b, a]) {}
        const g = (x) => [a] = x;
        function* gen() { const r = [a = yield 1] = []; return f(yield 2, [b] = [r]) }
        for (a of [1]) {} for ([a, b] in { ab: 1 }) {} for (const { length } in 'x') {}
        console.log(g([1]), gen().next())",
    ));
}

#[test]
fn super_and_private_helpers_validate() {
    // The `super` property helpers and the private-name helpers share the
    // conversion-helper index range; using both checks their indices and
    // signatures agree.
    validate(&compile(
        "class A { get x() { return 1 } set x(v) {} }
        class B extends A {
          #p = 1; #m() { return super.x } get #g() { return this.#p } static #s = 2;
          run(o) {
            super.x = 2; super.x += this.#p; super['x']++;
            this.#p = super.x; this.#p ??= 3; this.#p++;
            [this.#p] = [4];
            return [this.#m(), this.#g, B.#s, #p in o].join();
          }
          static { super.y = B.#s; }
        }
        console.log(new B().run({}))",
    ));
}

/// The helpers of an empty program, for the static-graph tests below.
fn empty_program_helpers<R>(check: impl FnOnce(super::Helpers<'_>, &[u8]) -> R) -> R {
    let program = expr_program(IrNode::Num(0.0));
    let _disposal = realm::DisposalScope::of(&program);
    let (_, strings_end) = collect_strings(&program);
    let layout = super::FnLayout {
        info: strings_end,
        blocks: strings_end,
        realm: strings_end,
        unicode: strings_end,
    };
    let unwind = std::cell::RefCell::new(super::Unwind::default());
    let (split, boxed) = super::direct::split(&program);
    let (.., helpers, _) =
        super::sections::build_type_and_function_sections(&split, boxed, &unwind, layout);
    check(helpers, &emit(&program))
}

/// `__prop_find` reaches `__fn_materialize`, so it and `__private_find` are
/// safepoints; the Map probes and the renderer's pure lookups are not.
#[test]
fn leaf_set_matches_the_call_graph() {
    use super::registry::Big;
    empty_program_helpers(|helpers, _| {
        let leaves = super::roots::leaf_set(helpers);
        for helper in [helpers.prop_find, helpers.private_find(), helpers.alloc] {
            assert!(
                !leaves.is_leaf(helper),
                "function {helper} must be a safepoint"
            );
        }
        for helper in [
            helpers.str_eq,
            helpers.intern_find,
            helpers.map_find,
            helpers.map_get,
            helpers.map_has,
            helpers.map_delete,
            helpers.test_integrity(),
            helpers.heap_object(),
            helpers.str_of(),
            helpers.fn_name(),
            helpers.same_value_zero,
            helpers.map_hash(),
        ] {
            assert!(leaves.is_leaf(helper), "function {helper} must be a leaf");
        }
        // The BigInt kernels that never allocate (DESIGN.md §6.10.4).
        for helper in [
            Big::Trim,
            Big::Eq,
            Big::CmpMag,
            Big::Cmp,
            Big::CmpNum,
            Big::Hash,
            Big::ToF64,
            Big::ToI64,
        ] {
            assert!(
                leaves.is_leaf(helpers.bigint(helper)),
                "{helper:?} must be a leaf"
            );
        }
        for helper in [
            Big::New,
            Big::ToString,
            Big::FromString,
            Big::FromF64,
            Big::NumberValue,
            Big::AsN,
            Big::FromI64,
        ] {
            assert!(
                !leaves.is_leaf(helpers.bigint(helper)),
                "{helper:?} must be a safepoint"
            );
        }
    });
}

/// `__array_push` touches `$__sp` only on its sparse-or-growth path: the
/// prologue, the sparse `return`, the out-of-memory `return` after
/// `__array_reserve` (design/runtime-memory.md §5.8), and the region end, all
/// after the two fast-path tests.
#[test]
fn array_push_frame_is_shrink_wrapped() {
    use wasmparser::{Operator, Parser, Payload};
    empty_program_helpers(|helpers, bytes| {
        let wanted = (helpers.array_push - super::IMPORT_FUNC_COUNT) as usize;
        let body = Parser::new(0)
            .parse_all(bytes)
            .filter_map(|payload| match payload.expect("valid module") {
                Payload::CodeSectionEntry(body) => Some(body),
                _ => None,
            })
            .nth(wanted)
            .expect("__array_push body");
        let ops: Vec<Operator<'_>> = body
            .get_operators_reader()
            .expect("operators")
            .into_iter()
            .map(|op| op.expect("operator"))
            .collect();
        // The test is `!sparse & (elems != 0)`: `elems` is 8-aligned, so
        // AND-ing it directly with the boolean would always be 0.
        let first_if = ops
            .iter()
            .position(|op| matches!(op, Operator::If { .. }))
            .expect("the fast-path test");
        assert!(matches!(
            &ops[first_if - 5..first_if],
            [
                Operator::I32Eqz,
                Operator::LocalGet { local_index: 3 },
                Operator::I32Const { value: 0 },
                Operator::I32Ne,
                Operator::I32And,
            ]
        ));
        let (mut ifs, mut sp_writes, mut ifs_before_frame) = (0, 0, None);
        for op in &ops {
            match op {
                Operator::If { .. } => ifs += 1,
                Operator::GlobalSet { global_index } if *global_index == super::SP_GLOBAL => {
                    sp_writes += 1;
                    ifs_before_frame.get_or_insert(ifs);
                }
                _ => {}
            }
        }
        assert_eq!(sp_writes, 4);
        assert_eq!(ifs_before_frame, Some(2));
    });
}

/// Every call a declared leaf-graph helper makes is declared
/// ([`roots::helper_graph`]), so the leaf set cannot silently go stale.
#[test]
fn leaf_declarations_match_bodies() {
    use wasmparser::{Operator, Parser, Payload};
    let program = expr_program(IrNode::Num(0.0));
    let _disposal = realm::DisposalScope::of(&program);
    let (_, strings_end) = collect_strings(&program);
    let layout = super::FnLayout {
        info: strings_end,
        blocks: strings_end,
        realm: strings_end,
        unicode: strings_end,
    };
    let unwind = std::cell::RefCell::new(super::Unwind::default());
    let (split, boxed) = super::direct::split(&program);
    let (.., helpers, _) =
        super::sections::build_type_and_function_sections(&split, boxed, &unwind, layout);
    let bytes = emit(&program);
    let mut calls: Vec<Vec<u32>> = Vec::new();
    for payload in Parser::new(0).parse_all(&bytes) {
        if let Payload::CodeSectionEntry(body) = payload.expect("valid module") {
            let mut callees = Vec::new();
            for op in body.get_operators_reader().expect("operators") {
                if let Operator::Call { function_index } = op.expect("operator") {
                    callees.push(function_index);
                }
            }
            calls.push(callees);
        }
    }
    for (helper, declared) in super::roots::helper_graph(helpers) {
        let defined = (helper - super::IMPORT_FUNC_COUNT) as usize;
        let mut actual = calls[defined].clone();
        actual.sort_unstable();
        actual.dedup();
        let mut declared = declared;
        declared.sort_unstable();
        declared.dedup();
        assert_eq!(actual, declared, "declared callees of function {helper}");
    }
}

/// Every Unicode lookup and libm helper is a leaf; the two Unicode helpers
/// that build a result string are safepoints (design/runtime-memory.md §5.3).
#[test]
fn unicode_and_libm_leaves() {
    let program = expr_program(IrNode::Num(0.0));
    let _disposal = realm::DisposalScope::of(&program);
    let (_, strings_end) = collect_strings(&program);
    let layout = super::FnLayout {
        info: strings_end,
        blocks: strings_end,
        realm: strings_end,
        unicode: strings_end,
    };
    let unwind = std::cell::RefCell::new(super::Unwind::default());
    let (split, boxed) = super::direct::split(&program);
    let (.., helpers, _) =
        super::sections::build_type_and_function_sections(&split, boxed, &unwind, layout);
    let leaves = super::roots::leaf_set(helpers);
    let lookups = super::unicode::helper_graph(helpers);
    let math = super::libm::helper_graph(helpers);
    assert_eq!(math.len(), super::libm::H::Atanh as usize + 1);
    for (helper, _) in lookups.into_iter().chain(math) {
        assert!(leaves.is_leaf(helper), "function {helper} is a leaf");
    }
    for helper in [helpers.case_map(), helpers.normalize()] {
        assert!(!leaves.is_leaf(helper), "function {helper} allocates");
    }
}

/// The R2 number conversions never allocate, except the ones that build the
/// result string (design/runtime-memory.md §5.3).
#[test]
fn number_conversion_leaves() {
    let program = expr_program(IrNode::Num(0.0));
    let _disposal = realm::DisposalScope::of(&program);
    let (_, strings_end) = collect_strings(&program);
    let layout = super::FnLayout {
        info: strings_end,
        blocks: strings_end,
        realm: strings_end,
        unicode: strings_end,
    };
    let unwind = std::cell::RefCell::new(super::Unwind::default());
    let (split, boxed) = super::direct::split(&program);
    let (.., helpers, _) =
        super::sections::build_type_and_function_sections(&split, boxed, &unwind, layout);
    let leaves = super::roots::leaf_set(helpers);
    for helper in [
        helpers.umul128(),
        helpers.ryu_d2d(),
        helpers.dec_expand(),
        helpers.dec_parse(),
        helpers.string_to_number(),
        helpers.to_number_prim(),
        helpers.parse_float(),
        helpers.parse_int(),
        helpers.now,
        helpers.random(),
    ] {
        assert!(leaves.is_leaf(helper), "function {helper} is a leaf");
    }
    for helper in [
        helpers.scratch_str(),
        helpers.num_to_str(),
        helpers.num_format(),
        helpers.num_radix(),
        helpers.prim_str(),
        helpers.msg_str(),
    ] {
        assert!(!leaves.is_leaf(helper), "function {helper} allocates");
    }
}

/// The page helpers and the sweep are non-allocating leaves; the per-class
/// entry `__alloc_small` is an allocation, so a safepoint (runtime-memory.md
/// §5.3, §5.6). Every module carries the sweep, so it validates.
#[test]
fn gc_page_helpers_are_leaves() {
    let program = expr_program(IrNode::Num(0.0));
    let _disposal = realm::DisposalScope::of(&program);
    let (_, strings_end) = collect_strings(&program);
    let layout = super::FnLayout {
        info: strings_end,
        blocks: strings_end,
        realm: strings_end,
        unicode: strings_end,
    };
    let unwind = std::cell::RefCell::new(super::Unwind::default());
    let (split, boxed) = super::direct::split(&program);
    let (.., helpers, _) =
        super::sections::build_type_and_function_sections(&split, boxed, &unwind, layout);
    let leaves = super::roots::leaf_set(helpers);
    for helper in [
        helpers.gc_take_pages(),
        helpers.gc_release_pages(),
        helpers.gc_sweep(),
    ] {
        assert!(leaves.is_leaf(helper), "function {helper} is a leaf");
    }
    assert!(!leaves.is_leaf(helpers.alloc_small()));
    assert!(!leaves.is_leaf(helpers.alloc));
    validate(&emit(&program));
}

/// A `gc_stress` interval `N > 1` (runtime-memory.md §5.6): every allocation
/// collects for the first [`super::GC_STRESS_PREFIX`] collections, then every
/// `N`th. Off, every allocation and an interval are three distinct modules
/// (the interval adds `$__gc_stress_count`), and a run that crosses the
/// prefix (at least two allocations per iteration, 40 000 in all) computes what the default
/// build does.
#[test]
fn gc_stress_interval_after_prefix() {
    let src = "let keep = []; let sum = 0; \
               for (let i = 0; i < 20000; i++) { \
                 const o = { i: i, s: 'k' + i }; \
                 if (i % 100 === 0) keep.push(o); \
                 sum += o.s.length; \
               } \
               sum + keep.length + keep[199].i + keep[199].s.length";
    let program = crate::codegen::lower(
        &crate::frontend::parse(
            src,
            crate::frontend::Dialect::Js,
            crate::frontend::Goal::Detect,
        )
        .expect("parse"),
    )
    .expect("lower");
    let module = |gc_stress| {
        super::emit(
            &program,
            CompileOptions {
                print_completion: true,
                gc_stress,
                stack_guard: StackGuard::Runner,
                full_runtime: false,
            },
        )
    };
    let (off, every, interval) = (module(0), module(1), module(7));
    assert_ne!(off, every);
    assert_ne!(every, interval);
    assert_ne!(off, interval);
    validate(&interval);
    let expected = completion(&off);
    assert_eq!(expected, "128996");
    assert_eq!(completion(&interval), expected);
}

/// A predicate selecting the IR call node a test rewrites.
type NodePick<'a> = &'a dyn Fn(&IrNode) -> bool;

/// The argument list of a call node that pushes `K` positional slots.
fn call_args_mut(node: &mut IrNode) -> Option<&mut Vec<IrNode>> {
    match node {
        IrNode::Call { args, .. }
        | IrNode::CallIndirect { args, .. }
        | IrNode::MethodCallUser { args, .. }
        | IrNode::ThisCall { args, .. }
        | IrNode::Construct { args, .. } => Some(args),
        _ => None,
    }
}

/// Append `extra` to the arguments of the first one-argument call node in
/// `node` that `pick` accepts; whether one was found.
fn widen_node(node: &mut IrNode, pick: NodePick<'_>, extra: &[IrNode]) -> bool {
    if pick(node)
        && let Some(args) = call_args_mut(node)
        && args.len() == 1
    {
        args.extend_from_slice(extra);
        return true;
    }
    node.children_mut()
        .into_iter()
        .any(|child| widen_node(child, pick, extra))
}

/// [`widen_node`] over a statement list (and the bodies nested in it).
fn widen_stmts(stmts: &mut [IrStmt], pick: NodePick<'_>, extra: &[IrNode]) -> bool {
    stmts.iter_mut().any(|stmt| match stmt {
        IrStmt::Decl { init: node, .. } | IrStmt::Expr(node) | IrStmt::Return(Some(node)) => {
            widen_node(node, pick, extra)
        }
        IrStmt::If {
            cond,
            then_body,
            else_body,
        } => {
            widen_node(cond, pick, extra)
                || widen_stmts(then_body, pick, extra)
                || widen_stmts(else_body, pick, extra)
        }
        _ => false,
    })
}

/// Lower `src`, append the arguments `2` to `5` to the first one-argument call node `pick` accepts
/// — the shape of an IR fragment a builtin builds — and run it. The callee
/// gathers `...r` and completes with `r.length * 10 + r[4]`, so `55` proves
/// every argument and the real `argc` reached it instead of the surplus
/// being dropped.
fn run_widened(src: &str, pick: NodePick<'_>) -> String {
    let mut program = lower_js(src);
    let extra = [2.0, 3.0, 4.0, 5.0].map(IrNode::Num);
    let found = widen_stmts(&mut program.stmts, pick, &extra)
        || program
            .functions
            .iter_mut()
            .any(|f| widen_stmts(&mut f.body, pick, &extra));
    assert!(found, "no matching call node in {src}");
    let bytes = emit(&program);
    validate(&bytes);
    completion(&bytes)
}

/// An IR call with more arguments than `K` takes the spread call form for
/// every call node kind: direct, indirect, method, `super.m(..)` and `new`.
#[test]
fn ir_calls_past_k_pass_every_argument() {
    let body = "return r.length * 10 + r[4];";
    let cases: [(String, NodePick<'_>); 5] = [
        (format!("function f(...r) {{ {body} }} f(1)"), &|n| {
            matches!(n, IrNode::Call { .. })
        }),
        (
            format!("let g = function (...r) {{ {body} }}; g = g; g(1)"),
            &|n| matches!(n, IrNode::CallIndirect { .. }),
        ),
        (
            format!("const o = {{ m(...r) {{ {body} }} }}; o.m(1)"),
            &|n| matches!(n, IrNode::MethodCallUser { .. }),
        ),
        (
            format!(
                "class A {{ m(...r) {{ {body} }} }} \
                 class B extends A {{ m() {{ return super.m(1); }} }} new B().m()"
            ),
            &|n| matches!(n, IrNode::ThisCall { .. }),
        ),
        (
            "class C { constructor(...r) { this.v = r.length * 10 + r[4]; } } new C(1).v"
                .to_owned(),
            &|n| matches!(n, IrNode::Construct { spread: None, .. }),
        ),
    ];
    for (src, pick) in cases {
        assert_eq!(run_widened(&src, pick), "55", "{src}");
    }
}

/// Whether each defined function of the shaken module of `src` is an
/// `unreachable` stub, with the `BigInt` gate and the helper indices.
fn shaken_stubs<R>(src: &str, check: impl FnOnce(bool, super::Helpers<'_>, &[bool]) -> R) -> R {
    use wasmparser::{Operator, Parser, Payload};
    let program = lower_js(src);
    let _disposal = realm::DisposalScope::of(&program);
    let (_, strings_end) = collect_strings(&program);
    let layout = super::FnLayout {
        info: strings_end,
        blocks: strings_end,
        realm: strings_end,
        unicode: strings_end,
    };
    let unwind = std::cell::RefCell::new(super::Unwind::default());
    let (split, boxed) = super::direct::split(&program);
    let (.., helpers, _) =
        super::sections::build_type_and_function_sections(&split, boxed, &unwind, layout);
    let bytes = super::emit(
        &program,
        CompileOptions {
            print_completion: true,
            gc_stress: 0,
            stack_guard: StackGuard::Runner,
            full_runtime: false,
        },
    );
    validate(&bytes);
    let stubs: Vec<bool> = Parser::new(0)
        .parse_all(&bytes)
        .filter_map(|payload| match payload.expect("valid module") {
            Payload::CodeSectionEntry(body) => Some(body),
            _ => None,
        })
        .map(|body| {
            let ops: Vec<Operator<'_>> = body
                .get_operators_reader()
                .expect("operators")
                .into_iter()
                .collect::<Result<_, _>>()
                .expect("operator");
            matches!(ops.as_slice(), [Operator::Unreachable, Operator::End])
        })
        .collect();
    check(
        super::sections::program_has_bigint(&program),
        helpers,
        &stubs,
    )
}

/// The primitive-store arm (`ToObject(base).[[Set]]` through `__set_bool`)
/// is emitted only at a user store whose base may be a primitive: hello
/// world and a base class constructor's `this.v = v` (its `this` is the
/// allocated instance) leave `__set_bool` a stub; a store on a parameter
/// keeps it.
#[test]
fn primitive_store_arm_keeps_set_bool_only_for_user_stores() {
    let class = "class P { constructor(v) { this.v = v } }\nconsole.log(new P(1).v)";
    let class_store = "class P { constructor(v) { this.v = v } }\n\
        function f(o) { o.w = 2 }\nconst p = new P(1); f(p); console.log(p.v, p.w)";
    let cases = [
        ("console.log('hi')", true),
        (class, true),
        ("function f(o) { o.x = 1 } f({}); console.log('hi')", false),
        (class_store, false),
    ];
    for (src, stubbed) in cases {
        shaken_stubs(src, |_, helpers, stubs| {
            let index = (helpers.set_bool() - super::IMPORT_FUNC_COUNT) as usize;
            assert_eq!(stubs[index], stubbed, "`__set_bool` stubbed in `{src}`");
        });
    }
}

/// The `BigInt` kernels only the numeric operators, `ToNumeric` and
/// `Number(x)` reference (DESIGN.md §6.10.9).
const OPERATOR_KERNELS: [super::registry::Big; 5] = [
    super::registry::Big::NumericOp,
    super::registry::Big::NumericUnary,
    super::registry::Big::AddSmall,
    super::registry::Big::ToNumeric,
    super::registry::Big::NumberValue,
];

/// Every gated operator site in a program that can produce no `BigInt`.
const NUMBER_ONLY_ARITHMETIC: &str = "let a = 1, b = '2'; const o = { n: 1 }; let c = 3;
    (() => c++)(); o.n++; --o['n']; o.n **= 2; a = -a; a = ~a; a++; --a;
    a = a ** 2 - b * 3 / 4 % 5; a = (a & 1) | (a ^ 2) << 1 >> 1 >>> 0;
    class K { #p = 1; inc() { return this.#p++; } }
    function* g() { let i = 0; i++; yield i; }
    console.log(a < b, a >= 1, a + b, Number(b), typeof a, !!b, a === b, c, o.n,
        new K().inc(), [...g()]);";

/// A program that can produce no `BigInt` shakes the operator kernels out;
/// a `BigInt` literal or a dynamic global access keeps them.
#[test]
fn bigint_gate_shakes_out_the_operator_kernels() {
    shaken_stubs(NUMBER_ONLY_ARITHMETIC, |bigints, helpers, stubs| {
        assert!(!bigints, "no BigInt source");
        for kernel in OPERATOR_KERNELS {
            let index = (helpers.bigint(kernel) - super::IMPORT_FUNC_COUNT) as usize;
            assert!(stubs[index], "{kernel:?} must be shaken out");
        }
    });
    for trigger in ["1n;", "const k = 'Big' + 'Int'; globalThis[k];"] {
        let src = format!("{trigger} {NUMBER_ONLY_ARITHMETIC}");
        shaken_stubs(&src, |bigints, helpers, stubs| {
            assert!(bigints, "`{trigger}` opens the gate");
            for kernel in OPERATOR_KERNELS {
                let index = (helpers.bigint(kernel) - super::IMPORT_FUNC_COUNT) as usize;
                assert!(!stubs[index], "{kernel:?} must be kept with `{trigger}`");
            }
        });
    }
    let size = |src: &str| {
        super::emit(
            &lower_js(src),
            CompileOptions {
                print_completion: true,
                gc_stress: 0,
                stack_guard: StackGuard::Runner,
                full_runtime: false,
            },
        )
        .len()
    };
    assert!(size(NUMBER_ONLY_ARITHMETIC) < size(&format!("1n; {NUMBER_ONLY_ARITHMETIC}")));
    assert_eq!(
        completion(&compile(NUMBER_ONLY_ARITHMETIC)),
        completion(&compile(&format!("1n; {NUMBER_ONLY_ARITHMETIC}")))
    );
}

/// BigInt-only texts: the JSON, `ToNumber`, size, division and exponent
/// errors of the kernels and helper arms, and a `%BigInt.prototype%`
/// receiver error of the builtins.
const BIGINT_TEXTS: [&str; 6] = [
    "Do not know how to serialize a BigInt",
    "Cannot convert a BigInt value to a number",
    "Maximum BigInt size exceeded",
    "Division by zero",
    "Exponent must be non-negative",
    "BigInt.prototype.toString requires that 'this' be a BigInt",
];

/// Gate-closed programs exercising the always-present helpers that carry a
/// `BigInt` arm when the gate is open (DESIGN.md §6.10.9).
const GATE_CLOSED_PROGRAMS: [&str; 3] = [
    "console.log('hi')",
    "const m = new Map([[1, 'a'], [-0, 'z']]); const s = new Set([1, 2]);
     console.log(m.get(1), m.get(0), s.has(2), m, s)",
    "const o = { a: 1 }; const k = 'a';
     console.log(typeof o, o === o, 1 == '1', o == '[object Object]', String(o), JSON.stringify(o));
     try { null[k]; } catch (e) { console.log(String(e)); }",
];

/// With the `bigints` gate closed (DESIGN.md §6.10.9) the module carries no
/// `BigInt` kernel body, no `BigInt` builtin body and no `BigInt`-only string,
/// even unshaken; prepending `1n;` opens the gate and brings them back.
#[test]
fn bigint_gate_drops_kernels_builtins_and_strings() {
    use super::registry::Big;
    let kernels = [
        Big::New,
        Big::Eq,
        Big::Hash,
        Big::ToString,
        Big::ToF64,
        Big::LooseEq,
        Big::ToBigInt,
        Big::NumericOp,
    ];
    let carries = |wasm: &[u8], text: &str| wasm.windows(text.len()).any(|w| w == text.as_bytes());
    let bigint_builtins = || realm::Builtin::ALL.into_iter().filter(|b| b.is_bigint());
    assert_eq!(bigint_builtins().count(), 6);
    for src in GATE_CLOSED_PROGRAMS {
        shaken_stubs(src, |bigints, helpers, stubs| {
            assert!(!bigints, "`{src}` has no BigInt source");
            for kernel in kernels {
                let index = (helpers.bigint(kernel) - super::IMPORT_FUNC_COUNT) as usize;
                assert!(stubs[index], "{kernel:?} must be a stub in `{src}`");
            }
            for builtin in bigint_builtins() {
                let index = (helpers.builtin_index(builtin) - super::IMPORT_FUNC_COUNT) as usize;
                assert!(stubs[index], "{builtin:?} must be a stub in `{src}`");
            }
        });
        let open = format!("1n; {src}");
        shaken_stubs(&open, |bigints, helpers, stubs| {
            assert!(bigints, "`1n` opens the gate");
            let index = (helpers.bigint(Big::ToString) - super::IMPORT_FUNC_COUNT) as usize;
            assert!(!stubs[index], "the renderer keeps `__bigint_to_string`");
        });
        let closed_wasm = emit(&lower_js(src));
        let open_wasm = emit(&lower_js(&open));
        for text in BIGINT_TEXTS {
            assert!(!carries(&closed_wasm, text), "`{src}` carries `{text}`");
            assert!(carries(&open_wasm, text), "`{open}` lacks `{text}`");
        }
        assert!(closed_wasm.len() < open_wasm.len(), "`{src}`");
        assert_eq!(
            completion(&compile(src)),
            completion(&compile(&open)),
            "`{src}` and `{open}` complete alike"
        );
    }
}

/// Each `BigInt` source opens the gate (DESIGN.md §6.10.9); Number-only
/// programs, the Number typed arrays and look-alike names do not.
#[test]
fn bigint_gate_triggers() {
    let gate = |src: &str| super::sections::program_has_bigint(&lower_js(src));
    for src in [
        "1n",
        "-1n",
        "BigInt(1)",
        "BigInt.asIntN",
        "typeof BigInt64Array",
        "typeof BigUint64Array",
        "const o = {}; o['BigInt']",
        "const k = 'BigInt'",
        // An escaping `globalThis` opens the global object: these read it as
        // a `GlobalGet` (asserted below).
        "globalThis",
        "const k = 'x'; globalThis[k]",
        "const g = globalThis;",
        "const k = 'Big' + 'Int'; globalThis[k](5)",
        // Only static member reads keep `globalThis` sealed: the intrinsic.
        "globalThis.x",
        "globalThis.globalThis",
        "this",
        "function f(v) { return v.getBigInt64(0); }",
        "function f(v) { return v.getBigUint64(0); }",
        "function f(v) { v.setBigInt64(0, 0); }",
        "function f(v) { v.setBigUint64(0, 0); }",
        // A `DataView` reached by reflection reaches `getBigInt64` unnamed.
        "new DataView(new ArrayBuffer(8)).getFloat64(0)",
        "new BigInt64Array(1)",
    ] {
        assert!(gate(src), "`{src}` must open the BigInt gate");
    }
    let ir = |src: &str| format!("{:?}", lower_js(src).stmts);
    for src in ["const g = globalThis;", "const k = 'x'; globalThis[k]"] {
        assert!(
            ir(src).contains("GlobalGet { global: GlobalRef { name: \"globalThis\""),
            "`{src}` must read `globalThis` as a GlobalGet"
        );
    }
    for src in ["globalThis.x", "this"] {
        assert!(
            ir(src).contains("Intrinsic(Global)"),
            "`{src}` must read the global object as the intrinsic"
        );
    }
    for src in [
        "1 + 2",
        "let a = 1; a++; (-a) ** 2",
        "Number('1')",
        "new Float64Array(2)[0]",
        "const o = { Big: 1 }; o.Big",
        "const k = 'bigint'",
    ] {
        assert!(!gate(src), "`{src}` must keep the BigInt gate closed");
    }
}

/// Holding the global object opens the binary-data gate (DESIGN.md §6.4):
/// an escaping `globalThis` lowers to a global-object lookup, not the
/// constant address, and must count as well as a top-level `this`.
#[test]
fn binary_gate_opens_on_the_global_object() {
    let gate = |src: &str| super::sections::program_has_binary(&lower_js(src));
    for src in [
        "globalThis",
        "const k = 'x'; globalThis[k]",
        "let k = 'Uint8' + 'Array'; new globalThis[k](2)",
        "const g = globalThis; g",
        "this",
        "let k = 'x'; this[k]",
        "const f = () => this",
        "function f(k) { return globalThis[k]; }",
        "typeof Uint8Array",
    ] {
        assert!(gate(src), "`{src}` must open the binary-data gate");
    }
    for src in [
        "console.log('hi')",
        "Math.max(1, 2)",
        "function f() { return this; }",
        "const o = { a: 1 }; o.a",
    ] {
        assert!(!gate(src), "`{src}` must keep the binary-data gate closed");
    }
}
