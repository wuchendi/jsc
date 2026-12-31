//! Codegen: lower a parsed swc [`Program`] into the crate's numeric [`IrProgram`].
//!
//! This stage walks the numeric-program subset of the swc AST and produces an
//! [`IrProgram`] (a sequence of [`IrStmt`] over `f64` locals). It relies
//! entirely on swc for operator precedence and associativity — no parsing
//! happens here. Supported constructs: number/boolean/`null` literals, the
//! `undefined` global, the four arithmetic
//! binary operators, parentheses, unary `+`/`-`, `let`/`const` declarations,
//! identifier references, simple assignments (`x = expr`), user-defined
//! function declarations, calls, and `return`. Anything else yields an error
//! rather than a panic.

use std::cell::{Cell, RefCell};

use std::collections::{HashMap, HashSet};

use anyhow::anyhow;

use swc_common::Spanned;

use crate::error::CompileError;
use crate::frontend::has_top_level_await;
use crate::modules::{Graph, Rejection};

use swc_ecma_ast::{
    ArrayLit, ArrayPat, ArrowExpr, ArrowFunctionBody, AssignExpr, AssignOp, AssignTarget,
    AssignTargetPat, BinaryOp, Callee, Class, ClassDecl, ClassMember, ClassMethod, ClassProp, Decl,
    Expr, ExprOrSpread, ExprStmt, FnDecl, ForHead, Ident, Lit, MemberProp, MethodKind, ObjectLit,
    ObjectPat, ObjectPatProp, OptChainBase, OptChainExpr, ParamOrTsParamProp, Pat, PrivateName,
    PrivateProp, Program, Prop, PropName, PropOrSpread, SimpleAssignTarget, Stmt, SuperProp,
    SuperPropExpr, SwitchStmt, UnaryOp, UpdateExpr, UpdateOp, VarDeclKind, VarDeclOrExpr,
};

use evaluator::BODY_BINDING;
use globals::GlobalFacts;
use link::{Links, Target};

use crate::ir::{
    ArrayHofOp, BinOp, CalleeError, ConvertOp, DateOp, DisposeLookup, EntryKind, ErrorKind, FnInfo,
    FnKind, GlobalIntrinsic, GlobalRef, InstanceOfKind, IrCase, IrFunction, IrNode, IrProgram,
    IrStmt, IterRecord, JsStr, LogicalOp, MapOp, MathOp, MethodOp, ObjectBuiltinOp, OpSetKind,
    PrivateError, PropKey, ProtoKind, SpreadCallee, SpreadElem,
};

/// A string literal's value as UTF-16 code units, losslessly: swc keeps a lone
/// surrogate in its generalized UTF-8 (WTF-8) form, which decodes back to the
/// single unit.
pub(super) fn lit_str(s: &swc_ecma_ast::Str) -> JsStr {
    s.value.to_ill_formed_utf16().collect()
}

/// `prefix` followed by `name` (the `name` of an accessor half, `"get "` /
/// `"set "` + its key), code unit for code unit.
pub(super) fn prefixed_name(prefix: &str, name: &JsStr) -> JsStr {
    prefix
        .encode_utf16()
        .chain(name.as_units().iter().copied())
        .collect()
}

/// Lower a parsed [`Program`] into an [`IrProgram`].
///
/// The program is lowered as a sequence of statements: `let`/`const`
/// declarations and expression statements. Both [`Program::Script`] and
/// [`Program::Module`] bodies are supported; one that imports needs its
/// [`Graph`] ([`lower_all`]).
///
/// # Errors
///
/// Returns an error if the program contains a statement outside the supported
/// subset, references an undeclared variable, or uses an expression construct
/// outside the supported numeric subset.
pub fn lower(program: &Program) -> anyhow::Result<IrProgram> {
    lower_all(&Graph::single(program.clone()))
}

/// [`lower`] the entry of `graph`, run after the modules it imports and the
/// preload scripts, in order and in the same realm (design/modules.md §2.5):
/// the scripts' top-level `var`s and functions are global-object properties,
/// and later programs see their lexical bindings.
///
/// # Errors
///
/// As [`lower`], for the first failing program, or a link error.
pub fn lower_all(graph: &Graph) -> anyhow::Result<IrProgram> {
    let modules = &graph.modules;
    let mut errors: Vec<Option<Rejection>> = modules.iter().map(|m| m.error.clone()).collect();
    let mut bodies: Vec<Vec<Stmt>> = modules
        .iter()
        .map(|module| module::statements(&module.program))
        .collect();
    for (id, (module, body)) in modules.iter().zip(&bodies).enumerate() {
        let checked =
            early::check(&module.program, body).and_then(|()| module::reject_unsupported(module));
        match checked {
            Err(error) if id > graph.entry => {
                errors[id].get_or_insert(Rejection::syntax(&error));
            }
            checked => checked?,
        }
    }
    let mut links = link::link(graph, &mut bodies, &mut errors)?;

    let awaits: Vec<bool> = modules
        .iter()
        .map(|module| has_top_level_await(&module.program))
        .collect();
    // With a top-level `await` or an `import()` the module bodies are
    // functions, and one more program runs them.
    let evaluator = if awaits.contains(&true) || modules.iter().any(|module| module.imports) {
        let (program, imports) = evaluator::program(graph, &awaits, &errors)?;
        bodies.push(module::statements(&program));
        links.push(imports);
        Some(program)
    } else {
        None
    };
    for (id, module) in modules.iter().enumerate() {
        let links = &mut links[id];
        evaluator::replace_hidden_calls(&mut bodies[id], links, id, modules.len(), &module.url)?;
    }

    let programs = || {
        let modules = modules.iter().map(|module| &module.program);
        modules.chain(&evaluator)
    };
    let mut globals = GlobalFacts::scan(programs());
    let units: Vec<Unit<'_>> = programs()
        .zip(&bodies)
        .zip(&links)
        .enumerate()
        .map(|(id, ((program, body), links))| {
            let form = if id == modules.len() {
                BodyForm::Evaluator
            } else if evaluator.is_none() || !program.is_module() || errors[id].is_some() {
                BodyForm::Inline
            } else if awaits[id] {
                BodyForm::AsyncFunction
            } else {
                BodyForm::Function
            };
            // The modules an `import()` reaches run after the entry.
            let preload =
                !program.is_module() && (id < graph.preloads || graph.entry + 1 < modules.len());
            let kind = if modules.get(id).is_some_and(|module| module.json) {
                UnitKind::Json
            } else if program.is_module() {
                UnitKind::Module
            } else {
                UnitKind::Script
            };
            Unit::new(body, links, form, kind, preload, &mut globals)
        })
        .collect();

    let programs: Vec<&Program> = programs().collect();
    let max_arity = max_arity(&programs, &bodies, &globals, evaluator.is_some());
    let layout = Layout::new(&units)?;
    let mut ir = IrProgram {
        entry: match (modules[graph.entry].program.is_module(), &evaluator) {
            (true, Some(_)) => EntryKind::AsyncModule,
            (true, None) => EntryKind::Module,
            (false, _) => EntryKind::Script,
        },
        locals: 0,
        stmts: Vec::new(),
        functions: Vec::new(),
        module_cells: layout.cells,
        arity: u32::try_from(max_arity).unwrap_or(u32::MAX),
    };
    let mut lifted = Vec::new();
    let mut earlier = HashMap::new();
    for (index, unit) in units.iter().enumerate() {
        if index == graph.preloads {
            layout.instantiate(&units, &mut ir);
        }
        let place = &layout.places[index];
        lower_unit(
            unit,
            place,
            max_arity,
            &globals,
            &mut earlier,
            &mut ir,
            &mut lifted,
        )?;
    }
    // The functions lifted out of every unit follow the declarations.
    ir.functions.append(&mut lifted);
    Ok(ir)
}

/// The fixed positional-argument arity `K` of the uniform ABI: the
/// widest source arity across *every* function — top-level declarations AND
/// any nested arrow function, which lift to Table-registered functions
/// sharing the same signature. Scanning the whole program up front fixes `K`
/// before any body is lowered, so a single `call_indirect` type serves them
/// all and no arrow's params can overflow the fixed argument slots.
/// A generator's — and an `async` function's or arrow's — state machine is
/// driven with two positional arguments (`sent`, the handle), so `K` must be at
/// least 2 for the second slot to exist, regardless of the widest
/// source arity.
/// `evaluated` tells whether `programs`, with the statements `bodies`, include the
/// evaluator.
fn max_arity(
    programs: &[&Program],
    bodies: &[Vec<Stmt>],
    globals: &GlobalFacts,
    evaluated: bool,
) -> usize {
    let has_state_machine = evaluated || programs.iter().any(|program| has_state_machine(program));
    // A builtin reached through its function value reads its arguments from
    // the same `K` slots, so `K` then also covers the widest call.
    bodies
        .iter()
        .flatten()
        .map(scan_stmt_arity)
        .max()
        .unwrap_or(0)
        .max(if has_state_machine { 2 } else { 0 })
        // The `%AsyncFromSyncIteratorPrototype%` builtin bodies a `for await`
        // reaches need a positional slot, also for a top-level loop in `main`.
        .max(usize::from(
            programs.iter().any(|program| has_for_await(program)),
        ))
        .max(if globals.reaches_builtins() {
            globals.call_arity()
        } else {
            0
        })
}

/// Where the top-level bindings of every unit live, fixed before any of them
/// is lowered: a module may refer to one that comes after it.
struct Layout {
    places: Vec<Place>,
    /// The module cells taken by bindings and namespace objects.
    cells: u32,
    /// The number of functions declared at the top level of all units.
    functions: u32,
}

/// The part of a [`Layout`] about one unit.
struct Place {
    analysis: CaptureAnalysis,
    /// See [`Shared::module_slots`].
    module_slots: HashMap<String, u32>,
    /// See [`Shared::funcs`].
    funcs: HashMap<String, FnSig>,
    /// The module cell of its namespace object, when one exists.
    namespace: Option<u32>,
    /// See [`Shared::imports`].
    imports: HashMap<String, ImportCell>,
    /// The number of functions declared at the top level of all units.
    declared: u32,
}

impl Layout {
    /// The layout of `units`.
    fn new(units: &[Unit<'_>]) -> anyhow::Result<Self> {
        let mut layout = Self {
            places: Vec::with_capacity(units.len()),
            cells: 0,
            functions: 0,
        };
        for unit in units {
            let place = layout.place(unit)?;
            layout.places.push(place);
        }
        for place in &mut layout.places {
            place.declared = layout.functions;
        }
        // Under the evaluator, a module on a cycle can run while a module the
        // cycle waits for is suspended or before a module that only an
        // `import()` reaches.
        let suspends = units.iter().any(|unit| unit.form == BodyForm::Evaluator);
        for (index, unit) in units.iter().enumerate() {
            for (name, target) in &unit.links.imports {
                let guard = |module: usize| suspends || module >= unit.links.cycle_start;
                let import = match target {
                    Target::Namespace(module) => {
                        let slot = layout.places[*module].namespace;
                        slot.map(|slot| ImportCell { slot, guard: false })
                    }
                    Target::Binding {
                        module,
                        name: binding,
                    } => {
                        let exporter = &layout.places[*module];
                        if let Some(sig) = exporter.funcs.get(binding).copied() {
                            let sig = FnSig {
                                imported: true,
                                ..sig
                            };
                            layout.places[index].funcs.insert(name.clone(), sig);
                            continue;
                        }
                        let mut vars = units[*module].top_vars.iter();
                        let initialized =
                            binding == BODY_BINDING || vars.any(|(var, _)| var == binding);
                        let slot = exporter.module_slots.get(binding);
                        slot.map(|&slot| ImportCell {
                            slot,
                            guard: !initialized && guard(*module),
                        })
                    }
                };
                if let Some(import) = import {
                    layout.places[index].imports.insert(name.clone(), import);
                }
            }
        }
        Ok(layout)
    }

    /// Lay out `unit` after what is laid out so far.
    fn place(&mut self, unit: &Unit<'_>) -> anyhow::Result<Place> {
        // Capture analysis: which bindings are boxed into cells, and which
        // top-level bindings are referenced from top-level functions (module
        // bindings). Runs before any body is lowered so a captured binding's
        // declaration knows to allocate its cell up front.
        let analysis = analyze_captures(
            &unit.top_stmts,
            &unit.fn_decls,
            if unit.global_decls {
                &[]
            } else {
                &unit.top_vars
            },
            unit.preload,
            &unit.links.shared,
        );

        // Register every hoisted top-level function declaration for the
        // direct-call fast path. A declaration referencing top-level bindings
        // reaches them through module cells, so it needs no closure
        // environment. Index 0 is `main`, so they are numbered from 1 upward.
        let mut funcs: HashMap<String, FnSig> = HashMap::new();
        for fn_decl in &unit.fn_decls {
            let name = fn_decl.ident.sym.as_ref().to_string();
            self.functions += 1;
            let sig = FnSig {
                index: self.functions,
                imported: false,
            };
            if funcs.insert(name.clone(), sig).is_some() {
                return Err(CompileError::spanned(
                    fn_decl.ident.span,
                    format!("duplicate function declaration: {name}"),
                )
                .into());
            }
        }
        let mut cell = || {
            let slot = self.cells;
            self.cells = slot.saturating_add(1);
            slot
        };
        let body = unit.form.is_function().then(|| BODY_BINDING.to_owned());
        let module_slots = analysis
            .module_names
            .iter()
            .cloned()
            .chain(body)
            .map(|name| (name, cell()))
            .collect();
        Ok(Place {
            analysis,
            module_slots,
            funcs,
            namespace: unit.links.namespace.as_ref().map(|_| cell()),
            imports: HashMap::new(),
            declared: 0,
        })
    }

    /// The pointer of the cell of `target`, among the modules `places`.
    fn cell(places: &[Place], target: &Target) -> IrNode {
        let slot = match target {
            Target::Namespace(module) => places[*module].namespace,
            Target::Binding { module, name } => {
                if let Some(sig) = places[*module].funcs.get(name) {
                    return IrNode::CellNew(Box::new(IrNode::DeclFunc(sig.index - 1)));
                }
                places[*module].module_slots.get(name).copied()
            }
        };
        slot.map_or(IrNode::Undefined, IrNode::ModuleCell)
    }

    /// What `InitializeEnvironment` does before any module of `units` runs:
    /// the `var`s that live in module cells hold `undefined`, and the
    /// namespace objects exist.
    fn instantiate(&self, units: &[Unit<'_>], ir: &mut IrProgram) {
        let mut set = |slot: u32, value: IrNode| {
            ir.stmts.push(IrStmt::Decl {
                local: ir.locals,
                init: IrNode::CellSet {
                    cell: Box::new(IrNode::ModuleCell(slot)),
                    value: Box::new(value),
                },
            });
            ir.locals += 1;
        };
        for (unit, place) in units
            .iter()
            .zip(&self.places)
            .filter(|(u, _)| u.kind.is_module())
        {
            for (name, _) in &unit.top_vars {
                if let Some(&slot) = place.module_slots.get(name) {
                    set(slot, IrNode::Undefined);
                }
            }
        }
        for (unit, place) in units.iter().zip(&self.places) {
            let (Some(exports), Some(slot)) = (&unit.links.namespace, place.namespace) else {
                continue;
            };
            let entries = exports
                .iter()
                .map(|(name, target)| (name.clone(), Self::cell(&self.places, target)));
            set(slot, namespace_object(entries));
        }
    }
}

/// The namespace object of the exports `entries`, each a name and the pointer
/// of its binding's cell.
fn namespace_object(entries: impl Iterator<Item = (JsStr, IrNode)>) -> IrNode {
    let (names, cells): (Vec<_>, Vec<_>) = entries.unzip();
    IrNode::Namespace {
        keys: Box::new(IrNode::Array(
            names.iter().cloned().map(IrNode::Str).collect(),
        )),
        table: Box::new(IrNode::Object {
            entries: names
                .into_iter()
                .zip(cells)
                .map(|(name, cell)| (PropKey::Static(name), cell))
                .collect(),
            proto: None,
            class: crate::abi::CLASS_ORDINARY,
            // Its `@@toStringTag`.
            reserve: 1,
        }),
    }
}

/// One program's top-level code: a preload script, or the entry.
struct Unit<'a> {
    /// The statements it evaluates.
    body: &'a [Stmt],
    /// What it shares with the other modules.
    links: &'a Links,
    /// Its top-level function declarations.
    fn_decls: Vec<&'a FnDecl>,
    /// Its other statements.
    top_stmts: Vec<&'a Stmt>,
    /// Its hoisted `var`s (DESIGN.md §7.1).
    top_vars: Vec<(String, u32)>,
    kind: UnitKind,
    /// Whether it is a preload script: later programs see its top level.
    preload: bool,
    /// See [`Shared::global_decls`].
    global_decls: bool,
    /// Where its statements go.
    form: BodyForm,
}

/// What a [`Unit`] was made from.
#[derive(Clone, Copy, PartialEq, Eq)]
enum UnitKind {
    Script,
    Module,
    /// A JSON module.
    Json,
}

impl UnitKind {
    fn is_module(self) -> bool {
        self != Self::Script
    }
}

/// Where the statements of a [`Unit`] go.
#[derive(Clone, Copy, PartialEq, Eq)]
enum BodyForm {
    /// Into `main`.
    Inline,
    /// Into a function in the module cell of [`BODY_BINDING`].
    Function,
    /// Into such a function that is async: it has a top-level `await`.
    AsyncFunction,
    /// Into `main`: they are those of [`evaluator::program`].
    Evaluator,
}

impl BodyForm {
    fn is_function(self) -> bool {
        matches!(self, Self::Function | Self::AsyncFunction)
    }
}

impl<'a> Unit<'a> {
    fn new(
        body: &'a [Stmt],
        links: &'a Links,
        form: BodyForm,
        kind: UnitKind,
        preload: bool,
        globals: &mut GlobalFacts,
    ) -> Self {
        // Collect EVERY top-level function declaration and the non-function
        // statements, so capture analysis can see the whole program before
        // deciding which of `main`'s bindings the declarations reference.
        let mut fn_decls: Vec<&FnDecl> = Vec::new();
        let mut top_stmts: Vec<&Stmt> = Vec::new();
        for stmt in body {
            if let Stmt::Decl(Decl::Fn(fn_decl)) = stmt {
                fn_decls.push(fn_decl);
            } else {
                top_stmts.push(stmt);
            }
        }

        // When the program can observe the global object (`globalThis`,
        // top-level `this`), or a `var` shares its name with a top-level
        // function, a script's `var`s and top-level functions are
        // global-object properties (DESIGN.md §6.4): every reference resolves
        // to the global object, as an unresolved name does. Otherwise, and
        // always in a module, they are ordinary `main` bindings.
        let top_vars = hoisted_vars(top_stmts.iter().copied());
        let global_decls = !kind.is_module()
            && (preload
                || globals.observes_global()
                || top_vars.iter().any(|(name, _)| {
                    fn_decls
                        .iter()
                        .any(|f| f.ident.sym.as_ref() == name.as_str())
                }));
        if global_decls {
            globals.declare_globals(top_vars.iter().map(|(name, _)| name.as_str()));
        }
        if preload {
            // Another program resolves the name to the property, never to the
            // declaration, so it must not take it for the builtin.
            globals.declare_globals(
                fn_decls
                    .iter()
                    .map(|f| f.ident.sym.as_ref())
                    .filter(|name| {
                        GlobalIntrinsic::from_name(name).is_some()
                            || convert_builtin_op(name).is_some()
                            || ErrorKind::from_name(name).is_some()
                    }),
            );
        }
        Self {
            body,
            links,
            fn_decls,
            top_stmts,
            top_vars,
            kind,
            preload,
            global_decls,
            form,
        }
    }
}

/// Lower `unit`, laid out at `place`, with the program-wide arity `max_arity`
/// and facts `globals`, appending its statements, declared functions and
/// module cells to `ir` and its other functions to `lifted`. `earlier` holds
/// the lexical top-level bindings of the preload scripts lowered so far;
/// `unit` adds its own when it is one.
#[allow(clippy::too_many_lines)]
fn lower_unit(
    unit: &Unit<'_>,
    place: &Place,
    max_arity: usize,
    globals: &GlobalFacts,
    earlier: &mut HashMap<String, (u32, bool)>,
    ir: &mut IrProgram,
    lifted: &mut Vec<IrFunction>,
) -> anyhow::Result<()> {
    let Unit {
        fn_decls,
        top_stmts,
        top_vars,
        global_decls,
        ..
    } = unit;
    let global_decls = *global_decls;

    if unit.preload {
        for (name, span) in top_level_names(unit) {
            if earlier.contains_key(&name) {
                return Err(CompileError::spanned(
                    span,
                    format!("`{name}` has already been declared by an earlier preload script"),
                )
                .into());
            }
        }
    }
    // Shared lowering state: the resolved declaration signatures, the uniform
    // arity, and the accumulator that lifted arrow functions append themselves
    // to. `arrow_base` is the wasm index of the first one lifted out of this
    // unit (after every declaration and the arrows of the units before it), so
    // an arrow at accumulator position `p` gets funcref table index
    // `arrow_base - 1 + p`.
    let funcs = &place.funcs;
    let site_base = ir.module_cells;
    let shared = Shared {
        funcs,
        arrows: RefCell::new(Vec::new()),
        arrow_base: u32::try_from(lifted.len())
            .unwrap_or(u32::MAX)
            .saturating_add(place.declared + 1),
        max_arity,
        captured: &place.analysis.captured,
        classes: RefCell::new(HashMap::new()),
        hidden_ids: Cell::new(0),
        module_slots: &place.module_slots,
        module_mutable: &place.analysis.module_mutable,
        imports: &place.imports,
        earlier,
        site_base,
        site_cells: Cell::new(0),
        completion: Cell::new(None),
        globals,
        global_decls,
        module: unit.kind.is_module(),
        pristine: unit.form == BodyForm::Evaluator || unit.kind == UnitKind::Json,
    };

    // The top-level statements join `main`'s body, lowered in a single
    // function frame (`main` has no env parameter; captured top-level bindings
    // still become boxed cells sourced from its locals), after the locals of
    // the programs before this one. They are lowered BEFORE the declaration
    // bodies so every class shape and module-binding mutability those consult
    // is already recorded.
    let mut ctx = LowerCtx::new(&shared);
    ctx.main_ctx = true;
    ctx.module_frame = Some(0);
    ctx.frame().next = ir.locals;
    let stmts = &mut ir.stmts;
    if global_decls {
        // GlobalDeclarationInstantiation: the functions' properties, then the
        // `var`s' (an existing property is kept), before any statement.
        for fn_decl in fn_decls {
            let name = fn_decl.ident.sym.as_ref();
            let index = funcs.get(name).map_or(0, |sig| sig.index - 1);
            let local = ctx.fresh();
            stmts.push(IrStmt::Decl {
                local,
                init: IrNode::GlobalDeclare {
                    name: name.to_owned(),
                    value: Some(Box::new(IrNode::DeclFunc(index))),
                },
            });
        }
        for (name, _) in top_vars {
            if !funcs.contains_key(name) {
                let local = ctx.fresh();
                stmts.push(IrStmt::Decl {
                    local,
                    init: IrNode::GlobalDeclare {
                        name: name.clone(),
                        value: None,
                    },
                });
            }
        }
    }
    if unit.form.is_function() {
        let value = ctx.lower_module_body(unit)?;
        let cell = place.module_slots.get(BODY_BINDING).copied();
        stmts.push(IrStmt::Decl {
            local: ctx.fresh(),
            init: IrNode::CellSet {
                cell: Box::new(IrNode::ModuleCell(cell.unwrap_or(0))),
                value: Box::new(value),
            },
        });
    } else if unit.kind.is_module() {
        ctx.lower_module_top(unit, stmts)?;
    } else {
        if !global_decls {
            // The hoisted `var`s bind `undefined` before any statement.
            ctx.declare_top_vars(unit, stmts);
        }
        for stmt in top_stmts {
            ctx.lower_stmt(stmt, stmts)?;
        }
    }
    ir.locals = ctx.frame().next;
    // Release the shared borrow so the arrow accumulator can be moved out.
    drop(ctx);

    // Lower each function body over its own locals, laid out for the uniform
    // ABI (`max_arity` argument slots, the env slot, then body locals).
    for fn_decl in fn_decls {
        ir.functions.push(lower_function(fn_decl, &shared)?);
    }

    // The caching sites' cells follow the module bindings' cells.
    ir.module_cells = site_base.saturating_add(shared.site_cells.get());

    lifted.extend(shared.arrows.take());

    if unit.preload {
        let bindings: Vec<_> = shared
            .module_slots
            .iter()
            .filter_map(|(name, slot)| {
                let mutable = shared.module_mutable.get(name)?;
                Some((name.clone(), (*slot, *mutable)))
            })
            .collect();
        earlier.extend(bindings);
    }
    Ok(())
}

/// Every top-level name `unit` declares, with its span.
fn top_level_names(unit: &Unit<'_>) -> Vec<(String, swc_common::Span)> {
    let mut names = early::lexical_names(unit.body.iter(), true);
    unit.body
        .iter()
        .for_each(|stmt| early::var_names(stmt, &mut names));
    names
}

/// Shared lowering state threaded through every [`LowerCtx`]: the resolved
/// top-level function signatures, the uniform ABI arity, and the accumulator of
/// arrow functions lifted to top level.
struct Shared<'a> {
    /// Top-level function signatures, keyed by name.
    funcs: &'a HashMap<String, FnSig>,
    /// Arrow functions lifted to top level. Each use-site of an arrow
    /// appends its lowered [`IrFunction`] here and emits a
    /// [`IrNode::FuncValue`] referencing its funcref table slot. Interior
    /// mutability lets the immutable-borrow lowering walk register new functions.
    arrows: RefCell<Vec<IrFunction>>,
    /// The wasm function index of the first lifted arrow (one past the last
    /// declaration). An arrow at accumulator index `p` has funcref table index
    /// `arrow_base - 1 + p`.
    arrow_base: u32,
    /// The fixed positional arity `K` of the uniform ABI, covering every
    /// declaration and arrow.
    max_arity: usize,
    /// The binding ids (see [`binding_id`]) of every binding captured by a
    /// nested function, computed by [`analyze_captures`]. A declared binding
    /// whose id is in this set is boxed into a heap cell.
    captured: &'a HashSet<u32>,
    /// Classes lowered so far, keyed by name: a pure optimisation. A class
    /// records its instance shape here as it is lowered; a later `new A(args)`
    /// reads the shape back to pre-size the fresh instance (a rebound name only
    /// mis-sizes the table). Interior mutability lets the immutable-borrow
    /// lowering walk register new classes.
    classes: RefCell<HashMap<String, ClassInfo>>,
    /// The number of hidden by-value bindings allocated so far (see
    /// [`LowerCtx::hidden_local`]).
    hidden_ids: Cell<u32>,
    /// Module-cell slot of each module binding name (see
    /// [`CaptureAnalysis::module_names`]). A `main` declaration of one of these
    /// names in its outermost scope stores into the module cell; a top-level
    /// function body reaches it through [`IrNode::ModuleCell`].
    module_slots: &'a HashMap<String, u32>,
    /// Mutability of each module binding (see [`CaptureAnalysis::module_mutable`]).
    module_mutable: &'a HashMap<String, bool>,
    /// The bindings imported from other modules, by local name.
    imports: &'a HashMap<String, ImportCell>,
    /// The lexical top-level bindings of the preload scripts before this
    /// program: each name's module-cell slot and mutability.
    earlier: &'a HashMap<String, (u32, bool)>,
    /// The module cell of the program's first caching site.
    site_base: u32,
    /// The number of caching sites lowered so far (tagged templates and
    /// regular expression literals): site `n` caches its template object or
    /// compiled program in module cell `site_base + n` (see
    /// [`LowerCtx::site_cell`]).
    site_cells: Cell<u32>,
    /// The `main` local tracking the completion value (for `-p`) of the
    /// top-level `try` statement being lowered, or `None` outside one. While set,
    /// every expression statement in `main`'s own frame stores its value here
    /// (see [`LowerCtx::completion_local`]), so a value produced inside a nested
    /// statement body reaches `main`'s result.
    completion: Cell<Option<u32>>,
    /// The program-level global facts (DESIGN.md §6.4).
    globals: &'a GlobalFacts,
    /// Whether the top-level `var`s and function declarations are
    /// global-object properties rather than `main` bindings (DESIGN.md §6.4):
    /// a `var` then always resolves to the global object, and a function
    /// declaration keeps its direct-call fast path only while `sealed`.
    global_decls: bool,
    /// Whether the program is a module: top-level `this` is `undefined`.
    module: bool,
    /// Whether global names stand for the intrinsics whatever the other
    /// programs assign to them.
    pristine: bool,
}

/// The lowered shape of a `class` declaration: the instance field names the
/// constructor assigns via `this.<field> = ..`, in first-seen order. `new A(args)`
/// sizes the instance's property table for them up front (DESIGN.md §6.4), so the
/// constructor's adds do not regrow it.
struct ClassInfo {
    /// Distinct instance field names, in first-assignment order. For a class
    /// extending a recorded class name this already includes the inherited
    /// fields (the parent's flattened list, then this class's own).
    fields: Vec<JsStr>,
}

/// A lexical-scope resolver used only by [`analyze_captures`]. It mirrors the
/// lowering pass's scoping — a stack of function frames, each a stack of block
/// scopes — but records only which bindings are referenced across a function
/// boundary (and are therefore captured). It performs no codegen.
#[derive(Default)]
struct CaptureResolver {
    /// Function frames, outermost first; each is a stack of block scopes mapping
    /// a declared name to its [`binding_id`].
    frames: Vec<Vec<HashMap<String, u32>>>,
    /// Binding ids referenced across a function boundary.
    captured: HashSet<u32>,
    /// Whether a top-level function declaration's body is being analyzed (rather
    /// than `main`'s own statements). A reference reaching the `main` frame while
    /// this is set records a module binding.
    in_top_fn: bool,
    /// Names of `main`'s outermost-scope bindings referenced from a top-level
    /// function declaration, or from a closure in `main` ahead of their
    /// declaration, in first-reference order (see
    /// [`CaptureAnalysis::module_names`]).
    module_names: Vec<String>,
    /// Every binding `main`'s outermost scope declares, mapped to its mutability
    /// (`false` for `const`). Collected before the walk so a forward reference
    /// from a closure resolves to a module binding.
    top_bindings: HashMap<String, bool>,
    /// The ids of function-scoped var bindings (parameters, `var`s, function
    /// declarations), mirroring [`Frame::var_ids`].
    var_ids: HashSet<u32>,
}

/// The result of [`analyze_captures`]: which bindings are boxed into cells, and
/// which top-level bindings live in module cells.
struct CaptureAnalysis {
    /// Binding ids captured by a nested function (boxed into cells).
    captured: HashSet<u32>,
    /// Names of `main`'s outermost-scope bindings referenced from a top-level
    /// function declaration, in first-reference order. Each is stored in a
    /// module cell (slot = position here) so the hoisted declaration — and
    /// anything it is called from — reaches it without a closure environment.
    module_names: Vec<String>,
    /// Mutability of each [`module_names`] binding, known from its top-level
    /// declaration kind (`const` is immutable), so a closure lowered before the
    /// declaration (a forward reference) still resolves it.
    ///
    /// [`module_names`]: CaptureAnalysis::module_names
    module_mutable: HashMap<String, bool>,
}

/// The body shape passed to [`CaptureResolver::arrow_or_fn`].
#[derive(Clone, Copy)]
enum AnalyzeBody<'a> {
    Block(&'a [Stmt]),
    Expr(&'a Expr),
}

/// The resolved signature of a top-level function declaration.
#[derive(Clone, Copy)]
struct FnSig {
    /// The callee's wasm function index (`>= 1`; `0` is `main`).
    index: u32,
    /// Whether it belongs to another module.
    imported: bool,
}

/// Where a binding imported from another module lives.
struct ImportCell {
    /// Its module cell.
    slot: u32,
    /// Whether it may still be in its TDZ when it is read.
    guard: bool,
}

/// The body shape of a function/arrow being lowered: an ordinary statement
/// block, or a single expression (an expression-bodied arrow, desugared to
/// `return <expr>`).
#[derive(Clone, Copy)]
enum BodyKind<'a> {
    Block(&'a [Stmt]),
    Expr(&'a Expr),
    /// The statements of a module.
    Module(&'a Unit<'a>),
}

/// A resolved name binding within a function frame: its wasm local, whether it
/// may be reassigned, whether it is a **boxed cell** (captured by a
/// nested function), and its [`binding_id`].
#[derive(Clone, Copy)]
struct Binding {
    local: u32,
    mutable: bool,
    cell: bool,
    id: u32,
    /// The module-cell slot of a module binding (see [`Shared::module_slots`]):
    /// its value lives in that cell rather than a wasm local. `None` otherwise.
    module: Option<u32>,
    /// For a binding in an `env_backed` frame (a generator local): the
    /// environment slot holding its boxed cell, reached via `EnvLoad`. `None` for
    /// every ordinary binding (whose cell, if any, lives in a wasm local).
    env_slot: Option<u32>,
}

/// How a resolved name is accessed from the current function frame.
#[derive(Clone)]
enum AccessKind {
    /// A plain wasm local, read/written directly.
    Plain(u32),
    /// A boxed cell reached through the given pointer expression (a `Local` for
    /// a cell declared in this frame, or an `EnvLoad` for a captured cell).
    Cell(IrNode),
    /// An unresolved name: a property of the global object (DESIGN.md §6.4).
    Global(GlobalRef),
}

/// A resolved name reference: how to reach it plus its mutability.
struct Resolved {
    kind: AccessKind,
    mutable: bool,
}

/// One function frame: its lexical scopes, local counter, `break` nesting, and
/// closure bookkeeping (the boxed cells it declares and the environment slots it
/// captures from enclosing frames).
struct Frame {
    /// Lexical scopes (block scopes) within this function, outermost first.
    scopes: Vec<HashMap<String, Binding>>,
    /// The next local index to hand out in this frame.
    next: u32,
    /// How many `switch`/loop bodies enclose the statement being lowered.
    breakable: u32,
    /// How many LOOP bodies enclose the statement being lowered (a subset of
    /// `breakable` that excludes `switch`). A `continue` is legal only when this
    /// is nonzero — it targets a loop, never a bare `switch`.
    loopable: u32,
    /// Binding id → local for the boxed cells declared in this frame (and its
    /// by-value `new.target` snapshot); used to source a captured binding when
    /// building an inner function's environment.
    by_id: HashMap<u32, u32>,
    /// When set, EVERY binding declared in this frame is a boxed cell reached
    /// through the frame's own environment (an `EnvLoad`), not a wasm local — the
    /// generator state-machine model. The persistent frame of cells is
    /// built once by the generator constructor and threaded in as the env
    /// parameter, so a local survives across a `yield` (a `call_indirect` return).
    env_backed: bool,
    /// Local indices that hold a boxed cell pointer rather than a plain value.
    cells: HashSet<u32>,
    /// This function's environment layout: env slot → captured binding id.
    env: Vec<u32>,
    /// Captured binding id → env slot (the inverse of `env`).
    env_index: HashMap<u32, u32>,
    /// Active statement labels enclosing the point being lowered, innermost last:
    /// each is a `(label name, label id, is_loop)` triple, where the label id is
    /// the [`IrStmt::While::label`] of a labeled loop (`is_loop`) or the
    /// [`IrStmt::Labeled::label`] of any other labeled statement. A labeled
    /// `break`/`continue` resolves its target name to a label id here. Labels do
    /// not cross a function boundary, so this is per-frame.
    labels: Vec<(String, u32, bool)>,
    /// The next label id to hand out for a labeled statement in this frame.
    next_label: u32,
    /// Whether this frame is a function scope that binds `this`. `true` for
    /// every lowered function/arrow/method body, `false` for the top-level `main`
    /// frame — so a top-level `this` is rejected.
    allows_this: bool,
    /// The wasm local this frame's function snapshots the `__this` global into at
    /// entry, allocated lazily on the first `this` read (`None` until then,
    /// and for a function that never reads `this`). An `Expr::This` in this frame
    /// reads this local.
    this_local: Option<u32>,
    /// The environment slot of an `env_backed` (generator) frame's `this` cell,
    /// seeded by the generator constructor with its call's receiver; allocated
    /// on the first `this` in the body (`None` until then).
    gen_this: Option<u32>,
    /// Whether this frame is an arrow body, which has no `new.target` of its
    /// own: it reads the enclosing function's.
    arrow: bool,
    /// The wasm local this (non-arrow) function snapshots `new.target` into at
    /// entry, allocated on the first `new.target` reference in it or in a nested
    /// arrow (`None` until then).
    new_target_local: Option<u32>,
    /// The wasm local this (non-arrow) function builds its `arguments` object
    /// into at entry, allocated on the first `arguments` reference in it or in
    /// a nested arrow (`None` until then).
    arguments_local: Option<u32>,
    /// The wasm local this function snapshots the `__spread_args` global into
    /// at entry, allocated when it gathers its arguments (a rest parameter or
    /// `arguments`) and so may read the ones beyond `K`.
    spread_args_local: Option<u32>,
    /// [`FnKind::Class`] for a base class constructor, which initializes the
    /// class's instance fields ([`LowerCtx::class_fields`]) on entry;
    /// [`FnKind::DerivedClass`] for a derived one, whose `this` starts in the
    /// TDZ and is bound by `super(..)` (which also runs the instance fields).
    /// [`FnKind::Generator`] for a generator or async function's constructor,
    /// which binds the parameters: every binding it declares is a boxed cell,
    /// so the body (a nested `env_backed` frame) shares it by reference.
    /// [`FnKind::Plain`] otherwise.
    ctor: FnKind,
    /// A derived constructor's `super(..)` bookkeeping.
    supers: SuperCalls,
    /// The kind of the generator/async body this (`env_backed`) frame lowers,
    /// `None` for every other frame.
    machine: Option<Machine>,
    /// The ids of this function's var-scoped bindings (parameters, `var`s and
    /// function declarations): a `var` redeclaring one reuses it rather than
    /// declaring a fresh binding (DESIGN.md §7.4).
    var_ids: HashSet<u32>,
    /// The parameter names and ids of this function when its list has
    /// parameter expressions, else empty (see [`LowerCtx::bind_vars`]).
    params: Vec<(String, u32)>,
    /// While this frame's parameters are being bound: the ids still in their
    /// TDZ (empty for a list without parameter expressions, which cannot
    /// observe it), and whether a destructured or rest name binds its
    /// pre-declared local (see [`LowerCtx::bind_params`]).
    binding: Option<ParamBinding>,
    /// The ids of the block-scoped bindings declared ahead of their
    /// declaration (see [`LowerCtx::predeclare_lexical`]) that are still in
    /// their TDZ.
    lexical_tdz: HashSet<u32>,
    /// The ids in `lexical_tdz` a closure has referenced while still in their
    /// TDZ: their cell must exist, holding the hole, before the declaration.
    lexical_early: HashSet<u32>,
}

/// The in-progress parameter binding of a [`Frame`].
struct ParamBinding {
    /// Whether the list has parameter expressions: a captured parameter's
    /// cell then holds the TDZ hole until its binding initializes it.
    tdz: bool,
    /// The parameter ids not yet initialized.
    pending: HashSet<u32>,
}

/// A derived constructor's `super(..)` bookkeeping (see [`Frame::ctor`]).
#[derive(Default)]
struct SuperCalls {
    /// The span of the first `super(..)` call that is a top-level statement of
    /// the body. Once it is lowered, `this` is definitely bound for everything
    /// lowered after it in this frame.
    top_level: Option<swc_common::Span>,
    /// Whether `this` is definitely bound (see `top_level`): reads skip the
    /// TDZ check.
    this_bound: bool,
    /// How many `super(..)` calls this frame has lowered.
    lowered: u32,
    /// The hidden id of a cell holding `this`, when an arrow in the body
    /// calls `super(..)` or reads `this` and so shares the constructor's
    /// `this` (every derived `this` read and write then goes through the cell).
    this_cell: Option<u32>,
}

impl Frame {
    /// Whether this frame is a derived class constructor.
    fn derived(&self) -> bool {
        self.ctor == FnKind::DerivedClass
    }
}

/// What `super` resolves to inside a class body (DESIGN.md §7.6): the class
/// frame's hidden bindings of two cells holding the home objects — the class
/// (static members; also the derived constructor's active function, whose
/// prototype `super(..)` constructs) and its `prototype` (instance members).
/// Each `super` reference reads the home object's prototype at that moment.
#[derive(Clone, Copy)]
struct SuperScope {
    /// The frame depth holding the hidden bindings.
    frame: usize,
    /// Hidden id of the cell holding the class.
    class_cell: u32,
    /// Hidden id of the cell holding the class's `prototype`.
    proto_cell: u32,
    /// Whether the class has an `extends` clause (`super(..)` is valid).
    derived: bool,
    /// Whether a member read a home cell (the class then creates and fills
    /// them).
    used: bool,
    /// Whether the member being lowered is static (its home object is the
    /// class).
    is_static: bool,
    /// Property-table capacity `super(..)` pre-reserves on `this`.
    reserve: u32,
}

/// One class body's private names (DESIGN.md §7.6): the class frame, the
/// hidden id of its `%penv` array, and each declared `"#x"` with its slot.
struct PrivateScope {
    /// The frame depth holding `%penv`.
    frame: usize,
    /// Hidden id of `%penv`.
    penv: u32,
    /// The declared names, in declaration order.
    names: Vec<(JsStr, PrivateKind)>,
}

/// What a private name denotes.
#[derive(Clone, Copy)]
enum PrivateKind {
    /// A field (instance or static): `%penv[slot]` holds its private symbol.
    Field(u32),
    /// A method: `%penv[slot]` holds its closure.
    Method {
        /// The closure's slot.
        slot: u32,
        /// A static method (brand-checked against the class, slot `0`).
        is_static: bool,
    },
    /// An accessor: two consecutive slots, the getter's then the setter's;
    /// each is `None` when that half is not declared.
    Accessor {
        /// The getter's slot.
        get: Option<u32>,
        /// The setter's slot.
        set: Option<u32>,
        /// A static accessor (brand-checked against the class, slot `0`).
        is_static: bool,
    },
}

/// A resolved private name reference `#x` (DESIGN.md §7.6), see
/// [`LowerCtx::private_ref`].
struct PrivateRef {
    /// The read of the declaring class body's `%penv`.
    env: IrNode,
    /// What the name denotes.
    kind: PrivateKind,
    /// The `"#x"` source text.
    name: JsStr,
    /// An accessor's fresh temps: the getter call's receiver, the setter
    /// call's receiver and the written value.
    temps: Option<[u32; 3]>,
}

/// An instance field of the class whose constructor is being lowered (see
/// [`LowerCtx::class_fields`]).
#[derive(Clone)]
enum ClassField {
    /// A public field; a computed name carries the class frame and the hidden
    /// id of its key, converted once at class definition time.
    Public(ClassProp, Option<(usize, u32)>),
    /// A private field: the class frame, the hidden id of `%penv` and the
    /// slot of its private symbol.
    Private(PrivateProp, usize, u32, u32),
    /// The instance brand (DESIGN.md §7.6), added before every field: the
    /// class frame, the hidden id of `%penv` and the `"#m"` the brand is
    /// named after.
    Brand(usize, u32, JsStr),
}

/// Lowering context: a stack of function frames. Each frame maps
/// declared names to their [`Binding`] over its own wasm locals; name
/// resolution walks the innermost frame's scopes outward, then continues into
/// enclosing frames. A name resolving in an enclosing frame is a **captured**
/// binding, reached through the closure environment.
///
/// Within a frame, each `{ .. }` block (and the head of a `for` loop) pushes a
/// scope, so an inner `let`/`const` shadows an outer binding of the same name
/// and does not leak out of its block. Wasm locals are never reused when a
/// scope is popped, so a shadowed binding always maps to a distinct local.
struct LowerCtx<'a> {
    /// Function frames, outermost first; the last is the one being lowered.
    frames: Vec<Frame>,
    /// Shared lowering state (function signatures, uniform arity, the
    /// lifted-function accumulator, and the captured-binding set).
    shared: &'a Shared<'a>,
    /// Whether this context lowers `main` (frame 0 is `main`'s frame) rather than
    /// a top-level function declaration body. Only `main` declares module
    /// bindings; a function body resolves them through module cells.
    main_ctx: bool,
    /// The frame of the program's top-level statements: its outermost scope
    /// declares the module bindings. `None` in a declaration body.
    module_frame: Option<usize>,
    /// What `super` resolves to while lowering a class body, or `None` outside
    /// any class. Saved and restored by [`LowerCtx::lower_class`] so a nested
    /// class does not leak its scope to an enclosing one.
    current_super: Option<SuperScope>,
    /// The instance field declarations of the class whose constructor is being
    /// lowered, public and private in source order: a base constructor
    /// defines them on entry, a derived one after each `super(..)`.
    class_fields: Vec<ClassField>,
    /// The private names of the enclosing class bodies, innermost last
    /// (DESIGN.md §7.6): `#x` resolves to the innermost one declaring it.
    private_scopes: Vec<PrivateScope>,
    /// While lowering `static` field initializers: the class frame and the
    /// hidden id of the class value, which `this` resolves to there.
    static_init: Option<(usize, u32)>,
    /// Whether a `var` declaration's pattern is being bound: it assigns the
    /// hoisted binding (see [`LowerCtx::var_target`]).
    binding_var: bool,
    /// The enclosing `using` scopes being lowered (DESIGN.md §7.10.2),
    /// innermost last: a `using` declaration takes its hidden bindings from
    /// the innermost one.
    using_scopes: Vec<using::UsingScope>,
}

mod arity;
mod capture;
mod early;
mod evaluator;
mod expr;
mod function;
mod generator;
mod globals;
mod link;
mod module;
mod op;
mod scope;
mod stmt;
mod using;

#[allow(clippy::wildcard_imports)]
use arity::*;
#[allow(clippy::wildcard_imports)]
use capture::*;
#[allow(clippy::wildcard_imports)]
use function::*;
#[allow(clippy::wildcard_imports)]
use op::*;

#[cfg(test)]
mod tests;

/// Whether the program has a `for await` loop anywhere.
fn has_for_await(program: &Program) -> bool {
    use swc_ecma_visit::{Visit, VisitWith};

    #[derive(Default)]
    struct Scan(bool);
    impl Visit for Scan {
        fn visit_for_of_stmt(&mut self, node: &swc_ecma_ast::ForOfStmt) {
            self.0 |= node.is_await;
            node.visit_children_with(self);
        }
    }
    let mut scan = Scan::default();
    program.visit_with(&mut scan);
    scan.0
}

/// Whether `program` contains any generator or async function or arrow (a
/// body compiled to a state machine).
fn has_state_machine(program: &Program) -> bool {
    use swc_ecma_visit::{Visit, VisitWith};

    /// Finds a `function*` / `async` function or arrow anywhere.
    #[derive(Default)]
    struct Scan(bool);
    impl Visit for Scan {
        fn visit_function(&mut self, node: &swc_ecma_ast::Function) {
            self.0 |= node.is_generator || node.is_async;
            node.visit_children_with(self);
        }
        fn visit_arrow_expr(&mut self, node: &ArrowExpr) {
            self.0 |= node.is_async;
            node.visit_children_with(self);
        }
    }
    let mut scan = Scan::default();
    program.visit_with(&mut scan);
    scan.0
}
