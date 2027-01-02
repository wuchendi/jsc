//! Runtime shaking: a runtime body is emitted when the program is found to
//! reach it; the function of an unreachable one is an `unreachable` stub
//! (DESIGN.md §4.2). Function indices, types and the funcref table do not
//! depend on it.
//!
//! While a body is emitted the emitters record what it uses ([`Uses`]): the
//! static strings it looks up, the builtins and intrinsics it names by
//! address or table slot, and whether it converts a run-time value to a
//! property key. [`runtime`] keeps, to a fixpoint:
//!
//! - `main`, the user functions, the settlers and `_start`;
//! - every function a kept body calls directly;
//! - every builtin and callable intrinsic a kept body names;
//! - every builtin installed in the realm under a string key some kept body
//!   looks up, under a symbol key, as an accessor half, or nowhere (the
//!   internal ones), and every callable intrinsic so installed or on the
//!   prototype chain of a kept one.
//!
//! The builtins installed on `%RegExp%`, `%RegExp.prototype%` and
//! `%RegExpStringIteratorPrototype%` follow the holder rule
//! (design/regexp.md §3.8): their entries count (by key, symbol or
//! accessor) only once the holder itself is held — the global `RegExp` is
//! looked up, a kept body names the holder (literal lowering, `RegExpAlloc`,
//! `[@@matchAll]`'s iterator), or the program is left whole — so a program
//! that cannot create a `RegExp` keeps no engine code (DESIGN.md §6.4).
//!
//! In a program that cannot reach binary data (`Helpers::has_binary` false)
//! none of these realm rules applies to a binary-data builtin or to an entry
//! of, or naming, a binary-data constructor or prototype ([`Entry::is_binary`]):
//! nothing else can hand out such a value, so their bodies are stubbed unless a
//! kept body names them.
//!
//! A program is left whole when its own code converts a run-time value that
//! may be a string to a property key (a computed member access), or when it
//! keeps a body that reads or redefines a property chosen by a run-time key
//! ([`note_runtime_key`]), or that reads the values under the own-key list of
//! an object that may be a proxy ([`note_listed_values`]): either can reach a
//! builtin by a name no body mentions. The registry match above is by key
//! text alone, so a builtin with such a use that shares a common name (`get`,
//! `set`, `defineProperty`, ...) is kept whenever any kept body looks that
//! name up; its use counts only when the program can call it with a key of
//! its choosing ([`unnamed`]), and without a way to reach `%Reflect%` a
//! `Reflect` body is a stub that records no use at all (DESIGN.md §6.11).

use std::cell::{Cell, RefCell};
use std::collections::HashSet;

use wasm_encoder::{Encode, Function, Instruction};
use wasmparser::{BinaryReader, FunctionBody, Operator};

use super::realm::{self, Builtin, Entry, Intrinsic, Key, Value};
use super::registry::{self, Cx};
use super::roots::{classify_is_numeric, never_string};
use super::{Helpers, IMPORT_FUNC_COUNT, IrNode, ObjectBuiltinOp, PropKey, StrOffsets};
use crate::ir::KEY_SECOND;

/// What the emission of one body (or one family of bodies) used.
#[derive(Debug, Default, Clone)]
pub(super) struct Uses {
    /// Offsets of the static strings looked up.
    strings: HashSet<i32>,
    /// The subset of `strings` not looked up as the callee of a call whose
    /// key argument is a constant ([`constant_key_callee`]).
    names: HashSet<i32>,
    /// Builtins named by method block, table slot or function index.
    builtins: Vec<Builtin>,
    /// Intrinsics named by address.
    intrinsics: Vec<Intrinsic>,
    /// A run-time value that may be a string was converted to a property key.
    dynamic_key: bool,
    /// A runtime body reads or redefines a property chosen by a run-time key.
    runtime_key: bool,
}

thread_local! {
    /// The uses recorded since the last [`take`].
    static USES: RefCell<Uses> = RefCell::default();
    /// The nesting depth of [`quiet`].
    static QUIET: Cell<u32> = const { Cell::new(0) };
    /// The nesting depth of [`constant_key_callee`].
    static CALLEE: Cell<u32> = const { Cell::new(0) };
}

/// Record a lookup of the static string at `offset`.
pub(super) fn note_string(offset: i32) {
    USES.with_borrow_mut(|uses| {
        uses.strings.insert(offset);
        if CALLEE.get() == 0 {
            uses.names.insert(offset);
        }
    });
}

/// Record a reference to `builtin`.
pub(super) fn note_builtin(builtin: Builtin) {
    USES.with_borrow_mut(|uses| uses.builtins.push(builtin));
}

/// Record a reference to `intrinsic`.
pub(super) fn note_intrinsic(intrinsic: Intrinsic) {
    USES.with_borrow_mut(|uses| uses.intrinsics.push(intrinsic));
}

/// Record the conversion of the run-time value `key` to a property key,
/// unless inside [`quiet`]. Every call site is mirrored, at IR level, by
/// [`dynamic_key`]: a new site must be added there too.
pub(super) fn note_key(key: &IrNode) {
    if QUIET.get() == 0 && !constant_key(key) {
        USES.with_borrow_mut(|uses| uses.dynamic_key = true);
    }
}

/// Record that the runtime body being emitted returns, or changes the
/// attributes of, a property its caller picks by a run-time key: a
/// descriptor read, a `defineProperty`, the property list of
/// `JSON.stringify`. Every call site is mirrored, at IR level, by
/// [`runtime_key`]: a new site must be added there too.
pub(super) fn note_runtime_key() {
    USES.with_borrow_mut(|uses| uses.runtime_key = true);
}

/// Record that the body being emitted reads, with `[[Get]]`, the value under
/// each key of the own-key list of an object, and hands it to user code
/// (`Object.values` / `entries`, `Object.assign`, `CopyDataProperties`, a
/// `JSON.parse` reviver walk, `Promise.allKeyed` / `allSettledKeyed`). An ordinary object lists only its enumerable
/// keys and no builtin is enumerable, but a proxy's `ownKeys` and
/// `getOwnPropertyDescriptor` traps can list any key of its target as
/// enumerable, whose value the `[[Get]]` then forwards: a use only while the
/// program can hold a proxy (DESIGN.md §6.11). Every call site is mirrored,
/// at IR level, by [`runtime_key`]: a new site must be added there too.
pub(super) fn note_listed_values(helpers: Helpers<'_>) {
    if helpers.proxies() {
        note_runtime_key();
    }
}

/// Whether `node`, as a property key, is a constant [`note_key`] does not
/// record.
pub(super) fn constant_key(node: &IrNode) -> bool {
    matches!(node, IrNode::Str(_)) || classify_is_numeric(node) || never_string(node)
}

/// Whether the emission of the user node `node` converts a key that is not a
/// [`constant_key`] ([`note_key`]), which leaves the program whole: a
/// computed member read, write, compound assignment, method call, `super`
/// member, `in`, `delete`, object-literal or class entry, or an explicit
/// `ToPropertyKey`. Compile-time gates that must open whenever the realm can
/// be reached by a name no body mentions share it (design/regexp.md §3.8).
/// Outside emission it assumes `BigInt`s reachable, so it is never narrower
/// than the record made at emission.
pub(super) fn dynamic_key(node: &IrNode) -> bool {
    let entries = |entries: &[(PropKey, IrNode)]| {
        entries.iter().any(|(key, _)| match key {
            PropKey::Computed(key) | PropKey::HiddenComputed(key) => !constant_key(key),
            _ => false,
        })
    };
    match node {
        IrNode::Index { index: key, .. }
        | IrNode::IndexSet { index: key, .. }
        | IrNode::IndexOpSet { index: key, .. }
        | IrNode::MethodCallUser { key, .. }
        | IrNode::SuperGet { key, .. }
        | IrNode::SuperSet { key, .. }
        | IrNode::ObjectHas { key, .. }
        | IrNode::ObjectDelete { key, .. }
        | IrNode::ToPropertyKey(key) => !constant_key(key),
        IrNode::Object { entries: e, .. } | IrNode::DefineProps { entries: e, .. } => entries(e),
        _ => false,
    }
}

/// The realm keys of the builtins whose bodies call [`note_runtime_key`]
/// whatever the gates: `Object.defineProperty`, `defineProperties` and
/// `create` (both through `ObjectDefineProperties`),
/// `getOwnPropertyDescriptor(s)`, `__lookupGetter__` / `__lookupSetter__`,
/// and `JSON.stringify` (its builtin calls `__json_rep`).
const RUNTIME_KEY_NAMES: [&str; 8] = [
    "defineProperty",
    "defineProperties",
    "create",
    "getOwnPropertyDescriptor",
    "getOwnPropertyDescriptors",
    "__lookupGetter__",
    "__lookupSetter__",
    "stringify",
];

/// The realm keys of the `Reflect` functions that call [`note_runtime_key`]
/// (only while `%Reflect%` can be held: otherwise their bodies are stubs).
const REFLECT_RUNTIME_KEY_NAMES: [&str; 3] = ["defineProperty", "get", "getOwnPropertyDescriptor"];

/// The realm keys of the builtins that call [`note_listed_values`] (a use
/// only while the program can hold a proxy): `JSON.parse`, `Object.assign`,
/// `Promise.allKeyed` / `allSettledKeyed`, `Iterator.zipKeyed`.
const LISTED_VALUES_NAMES: [&str; 5] =
    ["parse", "assign", "allKeyed", "allSettledKeyed", "zipKeyed"];

/// Whether the user node `node` can keep a body that calls
/// [`note_runtime_key`] or [`note_listed_values`], which leaves the program
/// whole: it names the realm key of such a builtin (a member or property key
/// or a string; a builtin of those reachable no other way, as no runtime
/// body names one), or lowers to such code (`JSON.stringify`'s
/// `__json_rep`; with proxies, the inline `Object.values` / `entries`,
/// `CopyDataProperties`'s `__copy_data`, the inline `JSON.parse`). A guarded
/// builtin call ([`IrNode::ProtoGuard`], e.g. `Reflect.get(o, k)`, which
/// lowers so for `get`'s `Map` fast path) holds its method name as text, not
/// as an [`IrNode::Str`]: it names its key unless it is a
/// [`constant_key_call`]. `reflect` and `proxies` are the program's
/// `Reflect` and `Proxy` gates. A sound superset of the shaker's record: it
/// ignores the unkept-builtin exemption, and the constant-key-callee one
/// outside a guarded call (design/regexp.md §3.8).
pub(super) fn runtime_key(node: &IrNode, reflect: bool, proxies: bool) -> bool {
    let named = |is: &dyn Fn(&str) -> bool| {
        RUNTIME_KEY_NAMES.iter().any(|name| is(name))
            || (reflect && REFLECT_RUNTIME_KEY_NAMES.iter().any(|name| is(name)))
            || (proxies && LISTED_VALUES_NAMES.iter().any(|name| is(name)))
    };
    match node {
        IrNode::Str(s) => named(&|name| s == name),
        IrNode::ProtoGuard { key, args, .. } => {
            !constant_key_call(key.as_str(), args) && named(&|name| key == name)
        }
        IrNode::JsonStringify { .. } => true,
        IrNode::ObjectBuiltin {
            op: ObjectBuiltinOp::Values | ObjectBuiltinOp::Entries,
            ..
        }
        | IrNode::CopyDataProperties { .. }
        | IrNode::JsonParse { .. } => proxies,
        _ => false,
    }
}

/// Whether `o.method(args)` is a constant-key call: `method` is one of
/// [`KEY_SECOND`] and the key argument `args[1]` is a [`constant_key`].
pub(super) fn constant_key_call(method: &(impl PartialEq<str> + ?Sized), args: &[IrNode]) -> bool {
    KEY_SECOND.iter().any(|m| method.eq(*m)) && args.get(1).is_some_and(constant_key)
}

/// Run `emit`, the lookup of the callee `o.m` of a call `o.m(a, key, ..)`
/// that is a [`constant_key_call`] (an [`IrNode::MethodCallUser`], or the
/// [`IrNode::ProtoGuard`] / [`IrNode::ProtoMethod`] of a `get` call, which
/// lowers as a `Map.prototype.get` fast path): the strings it looks up keep
/// their realm entries but do not name them for [`unnamed`]
/// (`Reflect.get(o, 'x')` shakes like `o.x`).
pub(super) fn constant_key_callee<T>(emit: impl FnOnce() -> T) -> T {
    CALLEE.set(CALLEE.get() + 1);
    let value = emit();
    CALLEE.set(CALLEE.get() - 1);
    value
}

/// Run `emit`, whose keys are locals holding a key already recorded.
pub(super) fn quiet(emit: impl FnOnce()) {
    QUIET.set(QUIET.get() + 1);
    emit();
    QUIET.set(QUIET.get() - 1);
}

/// The uses recorded since the last call.
pub(super) fn take() -> Uses {
    USES.take()
}

/// The function indices a body calls directly.
fn callees(body: &Function) -> Vec<u32> {
    let mut bytes = Vec::new();
    body.encode(&mut bytes);
    // Skip the LEB128 size prefix.
    let prefix = bytes.iter().take_while(|byte| **byte & 0x80 != 0).count() + 1;
    let Some(code) = bytes.get(prefix..) else {
        return Vec::new();
    };
    let Ok(reader) = FunctionBody::new(BinaryReader::new(code, 0)).get_operators_reader() else {
        return Vec::new();
    };
    reader
        .into_iter()
        .filter_map(|op| match op {
            Ok(Operator::Call { function_index } | Operator::ReturnCall { function_index }) => {
                Some(function_index)
            }
            _ => None,
        })
        .collect()
}

/// The body of a function the program cannot reach.
pub(super) fn stub() -> Function {
    let mut stub = Function::new([]);
    stub.instruction(&Instruction::Unreachable);
    stub.instruction(&Instruction::End);
    stub
}

/// Of each builtin, by index: whether it is the call of an intrinsic.
fn intrinsic_calls() -> [bool; Builtin::ALL.len()] {
    let mut calls = [false; Builtin::ALL.len()];
    for builtin in realm::intrinsics().filter_map(Intrinsic::call) {
        calls[builtin.index() as usize] = true;
    }
    calls
}

/// The reachability state of [`runtime`].
struct Shaker<'a> {
    cx: &'a Cx<'a>,
    /// The emitted bodies, by slot: `main`, the user functions, the helpers.
    bodies: Vec<Option<Function>>,
    /// The [`Uses`] of each emitted body.
    uses: Vec<Uses>,
    /// The slot of the first helper.
    first_helper: usize,
    kept: Vec<bool>,
    /// Kept bodies whose calls and uses are still to be followed.
    pending: Vec<usize>,
    strings: HashSet<i32>,
    intrinsics: Vec<Intrinsic>,
}

impl Shaker<'_> {
    /// Emit the helper of `slot`, with its unit, unless it is emitted.
    fn emit(&mut self, slot: usize) {
        if self.bodies[slot].is_some() {
            return;
        }
        let (first, unit) = registry::unit(self.cx, slot - self.first_helper);
        let uses = take();
        for (slot, body) in (self.first_helper + first..).zip(unit) {
            self.bodies[slot] = Some(body);
            self.uses[slot] = uses.clone();
        }
    }

    /// Every body, the helpers not reached so far included.
    fn whole(mut self) -> Vec<Function> {
        for slot in 0..self.bodies.len() {
            self.emit(slot);
        }
        self.bodies.into_iter().flatten().collect()
    }

    /// Keep the function of index `function`.
    fn keep(&mut self, function: u32) {
        let Some(slot) = function.checked_sub(IMPORT_FUNC_COUNT) else {
            return;
        };
        let slot = slot as usize;
        if self.kept.get(slot) == Some(&false) {
            self.kept[slot] = true;
            self.pending.push(slot);
        }
    }

    fn keep_builtin(&mut self, builtin: Builtin) {
        self.keep(self.cx.helpers.builtin_index(builtin));
    }

    /// The program can hold `intrinsic`: keep its body and its prototype
    /// chain.
    fn obtain(&mut self, intrinsic: Intrinsic) {
        let mut next = Some(intrinsic);
        while let Some(intrinsic) = next {
            if self.intrinsics.contains(&intrinsic) {
                return;
            }
            self.intrinsics.push(intrinsic);
            if let Some(builtin) = intrinsic.call() {
                self.keep_builtin(builtin);
            }
            next = intrinsic.proto();
        }
    }

    fn obtain_value(&mut self, value: Value) {
        match value {
            Value::Method(builtin) => self.keep_builtin(builtin),
            Value::Intrinsic(intrinsic) => self.obtain(intrinsic),
            Value::Accessor { get, set } => {
                self.keep_builtin(get);
                if let Some(set) = set {
                    self.keep_builtin(set);
                }
            }
            Value::Str(_)
            | Value::Num(_)
            | Value::Undefined
            | Value::Bool(_)
            | Value::Symbol(_) => {}
        }
    }

    /// Follow every pending body.
    fn drain(&mut self) {
        while let Some(slot) = self.pending.pop() {
            self.emit(slot);
            for callee in self.bodies[slot].as_ref().map_or_else(Vec::new, callees) {
                self.keep(callee);
            }
            let uses = &self.uses[slot];
            self.strings.extend(&uses.strings);
            let (builtins, intrinsics) = (uses.builtins.clone(), uses.intrinsics.clone());
            for builtin in builtins {
                self.keep_builtin(builtin);
            }
            for intrinsic in intrinsics {
                self.obtain(intrinsic);
            }
        }
    }

    /// Follow every pending body and the realm entries it makes reachable, to
    /// a fixpoint.
    fn close(&mut self) {
        let Cx {
            helpers, strings, ..
        } = *self.cx;
        let entries = realm::registry();
        // Without binary data no binary realm entry or builtin is a root, nor
        // a disposal one without the disposal gate (DESIGN.md §7.10.5).
        let binary = helpers.has_binary();
        let disposal = helpers.disposal();
        let live =
            |entry: &Entry| (binary || !entry.is_binary()) && (disposal || !entry.is_disposal());
        // The holder rule's entries (design/regexp.md §3.8).
        let held = |entry: &Entry| {
            matches!(
                entry.intrinsic,
                Intrinsic::RegExp
                    | Intrinsic::RegExpPrototype
                    | Intrinsic::RegExpStringIteratorPrototype
            )
        };
        // The builtins no string key installs (the `RegExp` ones all live on a
        // holder, below).
        let mut named = intrinsic_calls();
        for entry in entries {
            if let (Key::Str(_), Value::Method(builtin)) = (entry.key, entry.value) {
                named[builtin.index() as usize] = true;
            }
        }
        for (builtin, named) in Builtin::ALL.into_iter().zip(named) {
            if !named && (binary || !builtin.is_binary()) && !builtin.is_regexp() {
                self.keep_builtin(builtin);
            }
        }
        let unconditional = |entry: &Entry| {
            matches!(entry.key, Key::Symbol(_)) || matches!(entry.value, Value::Accessor { .. })
        };
        for entry in entries {
            if live(entry) && !held(entry) && unconditional(entry) {
                self.obtain_value(entry.value);
            }
        }
        self.obtain(Intrinsic::FunctionPrototype);
        let offsets: Vec<Option<i32>> = entries
            .iter()
            .map(|entry| match entry.key {
                Key::Str(key) => strings.peek(key),
                Key::Symbol(_) => None,
            })
            .collect();
        loop {
            self.drain();
            for (entry, offset) in entries.iter().zip(&offsets) {
                if !live(entry) {
                    continue;
                }
                // A holder's entries count once the holder is held.
                if held(entry) {
                    if !self.intrinsics.contains(&entry.intrinsic) {
                        continue;
                    }
                    if unconditional(entry) {
                        self.obtain_value(entry.value);
                        continue;
                    }
                }
                if offset.is_some_and(|offset| self.strings.contains(&offset)) {
                    self.obtain_value(entry.value);
                }
            }
            if self.pending.is_empty() {
                break;
            }
        }
    }
}

/// The body slots of the builtins whose run-time-key uses do not count: a
/// builtin installed in the realm under a string key (not a callable
/// intrinsic) that no kept body references (by method block, table slot or
/// call) and whose keys the program's own code (`main` / user bodies) never
/// looks up, except as the callee of a constant-key call
/// ([`constant_key_callee`]). Such a builtin is kept only because a kept
/// runtime body looks up a property of that common name (a proxy trap name,
/// the `Map` constructor's `"set"`, a descriptor field) on an object of its
/// own; it runs only if that object is its home object handed over by the
/// program (`new Proxy(t, Reflect)`), and then with keys the runtime body
/// chose: the program's own (already recorded) keys, or the keys of an
/// own-key list, whose values reach user code only through a body that
/// records [`note_listed_values`] (DESIGN.md §4.2, §6.11).
fn unnamed(
    uses: &[Uses],
    kept: &[bool],
    first_helper: usize,
    helpers: Helpers<'_>,
    strings: &StrOffsets,
) -> Vec<usize> {
    let own = &uses[..first_helper];
    let mut referenced = intrinsic_calls();
    for (uses, _) in uses.iter().zip(kept).filter(|(_, kept)| **kept) {
        for builtin in &uses.builtins {
            referenced[builtin.index() as usize] = true;
        }
    }
    // Of each builtin: whether a string key installs it, and whether the
    // program's own code looks one of those keys up.
    let mut keyed = [false; Builtin::ALL.len()];
    let mut looked_up = [false; Builtin::ALL.len()];
    for entry in realm::registry() {
        if let (Key::Str(key), Value::Method(builtin)) = (entry.key, entry.value) {
            let index = builtin.index() as usize;
            keyed[index] = true;
            looked_up[index] |= strings
                .peek(key)
                .is_some_and(|offset| own.iter().any(|uses| uses.names.contains(&offset)));
        }
    }
    Builtin::ALL
        .into_iter()
        .filter(|builtin| {
            let index = builtin.index() as usize;
            keyed[index] && !looked_up[index] && !referenced[index]
        })
        .filter_map(|builtin| {
            helpers
                .builtin_index(builtin)
                .checked_sub(IMPORT_FUNC_COUNT)
                .map(|slot| slot as usize)
        })
        .collect()
}

/// The bodies of the module: `own` (`main`, then the user functions, each
/// with what it used), followed by the helpers in function-index order, where
/// a helper the program cannot reach is a [`stub`].
pub(super) fn runtime(cx: &Cx<'_>, own: Vec<(Function, Uses)>) -> Vec<Function> {
    let Cx {
        helpers, strings, ..
    } = *cx;
    let first_helper = own.len();
    let dynamic_key = own.iter().any(|(_, uses)| uses.dynamic_key);
    let (mut bodies, mut uses): (Vec<_>, Vec<_>) = own
        .into_iter()
        .map(|(body, uses)| (Some(body), uses))
        .unzip();
    let len = first_helper + registry::count();
    bodies.resize_with(len, || None);
    uses.resize_with(len, Uses::default);
    let mut shaker = Shaker {
        cx,
        bodies,
        uses,
        first_helper,
        kept: vec![false; len],
        pending: Vec::new(),
        strings: HashSet::new(),
        intrinsics: Vec::new(),
    };
    if cx.options.full_runtime || dynamic_key {
        return shaker.whole();
    }
    for function in 0..u32::try_from(first_helper).unwrap_or(u32::MAX) {
        shaker.keep(IMPORT_FUNC_COUNT + function);
    }
    let settlers = helpers.group(registry::Group::Settlers);
    for function in [settlers, settlers + 1, helpers.start()] {
        shaker.keep(function);
    }
    shaker.close();
    let unnamed = unnamed(&shaker.uses, &shaker.kept, first_helper, helpers, strings);
    let runtime_key = shaker
        .kept
        .iter()
        .zip(&shaker.uses)
        .enumerate()
        .any(|(slot, (kept, uses))| *kept && uses.runtime_key && !unnamed.contains(&slot));
    if runtime_key {
        return shaker.whole();
    }
    shaker
        .bodies
        .into_iter()
        .zip(shaker.kept)
        .map(|(body, kept)| body.filter(|_| kept).unwrap_or_else(stub))
        .collect()
}
