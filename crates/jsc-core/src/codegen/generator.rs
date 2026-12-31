//! Lower a `function*` declaration into a generator constructor plus a state
//! machine.
//!
//! A `function*` becomes TWO ordinary uniform-ABI functions. The generator body
//! is lowered in an `env_backed` frame, so every local resolves to a boxed cell
//! reached through the frame environment (an `EnvLoad`) — the persistent frame
//! that lets a local survive across a `yield`. The lowered statement list is then
//! turned into a CONTROL-FLOW GRAPH of basic blocks ([`build_segments`]): a run of
//! straight-line statements is one block, and `if`/`while`/`for` crossing a
//! `yield` are flattened into blocks linked by `Jump`/`Branch`/`Yield`, so
//! control can suspend anywhere. The CONSTRUCTOR (an [`IrNode::MakeGenerator`])
//! builds the frame and handle without running the body; the STATE MACHINE
//! dispatches on `gen.state` over the blocks.
//!
//! `yield* inner` (delegation, an expression) is expanded by the CFG builder
//! into a loop forwarding each resumption to the delegate (see
//! [`CfgBuilder::linearize_delegate`]).
//!
//! Every `yield` has a RETURN block: `return(v)` resumes the state machine with
//! `v` pending and [`crate::abi::GEN_RESUME_MODE_RETURN`] set, and the resumed
//! `yield` enters that block, which completes with `return v` through the
//! enclosing `finally` blocks (the injected return completion of the spec).
//!
//! A `yield` (or, in an `async function`, an `await`) nested anywhere inside an
//! expression is LINEARIZED by the CFG builder ([`CfgBuilder::linearize`]): the
//! expression's sub-expressions are evaluated left-to-right, every value computed
//! before a suspend and needed after it is spilled to a fresh frame cell (raw wasm
//! locals do not survive a suspend), and `?:`/`&&`/`||`/`??` with a `yield` in a
//! lazily evaluated operand become CFG branches into a result cell, so the operand
//! only suspends when it actually runs. This covers `yield` in `if`/loop
//! conditions and `yield yield x` too.
//!
//! The hidden temporaries a `for-of`/`for-in` desugaring keeps in raw wasm locals
//! (its iterable, index, length, step result, key snapshot) are PROMOTED to frame
//! cells before the CFG is built ([`promote_raw_locals`]), so such a loop may
//! suspend in its body or iterable; so is a temporary that later statements read
//! across a suspending one (a destructuring source around a `yield` in a
//! computed key). A `switch` crossing a suspend is flattened
//! into a chain of strict-equality test blocks and one block per clause body,
//! with fall-through jumps and its own `break` target.
//!
//! A `try` crossing a suspend (or holding a `return`/`break`/`continue`) is
//! flattened too ([`CfgBuilder::lower_try`]). Every block carries an optional
//! HANDLER block: the state machine emits a block with a handler inside a wasm
//! landing pad registered as the active exception handler, so a throw anywhere in
//! it stores `gen.state = handler` and re-dispatches with the exception still
//! pending; the handler block (a `catch` entry, or a `finally`'s on-throw entry)
//! clears it on entry and reads the thrown value through `ExcValue`. A `finally`
//! keeps a COMPLETION RECORD in two frame cells (kind + value), so it survives a
//! suspend inside the `finally`: every exit from the guarded region — fall
//! through, an uncaught throw, `return`, a `break`/`continue` leaving it — records
//! its kind and jumps into the `finally` blocks, which end in a dispatch on the
//! record (continue after the `try`, re-throw to the next outer handler, or
//! resume the `return`/jump, through any outer `finally` first). A throw no
//! handler catches leaves the state machine and completes the generator.
//!
//! The parameters bind in the CONSTRUCTOR (its frame boxes every parameter
//! binding), so defaults and destructuring run when the function is called;
//! the body captures them by reference like any enclosing binding.
//!
//! Still rejected (deferred): a `yield` whose continuation would read a per-node
//! scratch local set before the suspend.
//!
//! A closure nested in the body captures the frame's env cells by reference
//! (see [`LowerCtx::capture_source`]), so it shares them with the body across
//! suspends and keeps them alive after the generator finishes.

#[allow(clippy::wildcard_imports)]
use super::*;

use std::collections::HashSet;

use crate::error::CompileError;
use crate::ir::{GenSegment, GenTerm};

impl LowerCtx<'_> {
    /// Lower a generator, async function or arrow, or async generator
    /// (`machine`) with parameters `param_pats` and body `body_kind` into its CONSTRUCTOR
    /// [`IrFunction`] in the current frame, registering the state-machine
    /// function in the arrow accumulator. Returns the constructor and its
    /// environment layout (the bindings the body captures from enclosing
    /// frames, in env-slot order), like `build_function_body`. `span` is the
    /// function's, for the CFG diagnostics.
    ///
    /// The constructor binds the parameters first (like an ordinary
    /// function's prologue, every binding a cell), so a binding error throws
    /// from the call — or, for an async function, rejects its promise. The
    /// body is lowered in a nested `env_backed` frame. The constructor then
    /// builds the generator's frame of cells ([`IrNode::MakeGenerator`]): the
    /// `this` cell holds the call's receiver, and a binding the body captures
    /// from an enclosing frame (a parameter included) SHARES that frame's
    /// cell, so the capture is by reference and outlives the creating call.
    /// An async body compiles to the SAME state machine
    /// (`await e` lowers to `yield e`; see [`LowerCtx::lower_generator_body`]),
    /// but the constructor spawns it as a promise ([`IrNode::AsyncSpawn`])
    /// rather than returning the raw generator handle. An async generator's
    /// handle carries [`crate::abi::GEN_ASYNC`]: `%AsyncGeneratorPrototype%`
    /// drives it (both `await` and `yield` suspend). None is a constructor.
    ///
    /// `callee` (a generator's or async generator's) reads the function
    /// object itself: the handle's `[[Prototype]]` is its `prototype` at call
    /// time when that is an object, else `%GeneratorPrototype%` /
    /// `%AsyncGeneratorPrototype%`.
    pub(super) fn build_generator_ctor(
        &mut self,
        param_pats: &[&Pat],
        body_kind: BodyKind<'_>,
        machine: Machine,
        span: swc_common::Span,
        callee: Option<IrNode>,
    ) -> anyhow::Result<(IrFunction, Vec<u32>)> {
        // The uniform ABI arity `K`: forced to >= 2 when generators exist (see
        // `has_state_machine`), so `(sent, gen)` fit the first two positional
        // slots. `K + 2` = the full uniform param count (`K` args + env + argc).
        let k = u32::try_from(self.shared.max_arity).unwrap_or(u32::MAX);
        let uniform_params = k + 2;

        // The parameters bind in the constructor, when the function is called:
        // every parameter binding is a cell the body shares by reference.
        self.frame().ctor = FnKind::Generator;
        let (params, mut prologue) = self.declare_params(param_pats)?;
        self.frame().next = self.frame().next.max(uniform_params);
        let boxing = prologue.len();
        self.bind_params(params, &mut prologue)?;
        let binds = prologue.len() > boxing;

        // Reserve the state machine's funcref-table slot before lowering its body
        // (mirrors `lower_lifted`).
        let sm_pos = {
            let mut arrows = self.shared.arrows.borrow_mut();
            let pos = arrows.len();
            arrows.push(IrFunction {
                params: 0,
                locals: 0,
                body: Vec::new(),
                machine: None,
                info: FnInfo::default(),
            });
            pos
        };
        let sm_table_index = self.shared.arrow_base - 1 + u32::try_from(sm_pos).unwrap_or(u32::MAX);

        // Lower the body in a fresh, `env_backed` frame: every local becomes a
        // frame cell reached via `EnvLoad`. Body temporaries (from `fresh`) start
        // ABOVE the uniform ABI slots so they cannot collide with `sent`/`gen`/env.
        // An arrow's frame reads its enclosing function's `arguments` and
        // `new.target` (both the constructor's and the body's frame are arrows).
        let arrow = self.frame().arrow;
        self.push_frame();
        self.frame().arrow = arrow;
        let body = match self.lower_generator_body(body_kind, machine, uniform_params) {
            Ok(body) => body,
            Err(e) => {
                self.pop_frame();
                return Err(e);
            }
        };
        let frame = self.frame();
        let sm_locals = frame.next;
        let this_slot = frame.gen_this;
        // Each frame slot's binding id, and whether the body declares it (an
        // own cell) or captures it from an enclosing frame (the constructor's
        // parameters included).
        let layout: Vec<(u32, bool)> = frame
            .env
            .iter()
            .map(|id| (*id, frame.by_id.contains_key(id)))
            .collect();
        self.pop_frame();
        let mut total = u32::try_from(layout.len()).unwrap_or(u32::MAX);

        // Spill cells for values live across a nested suspend extend the frame.
        let segments = build_segments(&body, span, machine, &mut total)?;
        // A `yield*` step passes the delegate's result object through.
        let delegates = segments
            .iter()
            .any(|segment| matches!(segment.term, GenTerm::Yield { raw: true, .. }));
        self.shared.arrows.borrow_mut()[sm_pos] = IrFunction {
            params: uniform_params,
            locals: sm_locals,
            body: Vec::new(),
            machine: Some(segments),
            info: FnInfo::default(),
        };

        // The constructor: bind the parameters, then `return MakeGenerator(...)`,
        // seeding the frame's cells. The `this` cell holds the receiver
        // snapshotted on entry (a default may have called out since).
        let this = this_slot.and_then(|_| self.ensure_this_local());
        let mut slots: Vec<IrNode> = layout
            .iter()
            .zip(0u32..)
            .map(|(&(id, own), slot)| {
                if Some(slot) == this_slot {
                    IrNode::CellNew(Box::new(this.map_or(IrNode::ThisGlobal, IrNode::Local)))
                } else if own {
                    IrNode::CellNew(Box::new(IrNode::Undefined))
                } else {
                    self.capture_source(id)
                }
            })
            .collect();
        while matches!(slots.last(), Some(IrNode::CellNew(v)) if matches!(**v, IrNode::Undefined)) {
            slots.pop();
        }
        let async_bit = if machine == Machine::AsyncGenerator {
            crate::abi::GEN_ASYNC
        } else {
            0
        };
        let delegate_bit = if delegates {
            crate::abi::GEN_DELEGATES
        } else {
            0
        };
        let make = IrNode::MakeGenerator {
            sm_table_index,
            slots,
            total,
            limits: async_bit | delegate_bit,
        };
        let ctor_body = self.generator_ctor_body(make, machine, callee);
        // An async function's parameter binding error rejects its promise
        // rather than throwing from the call.
        let mut body = prologue;
        if machine == Machine::Async && binds {
            let binding = body.split_off(boxing);
            body.push(IrStmt::Try {
                body: binding,
                catch_body: Some(vec![IrStmt::Return(Some(IrNode::PromiseReject(Box::new(
                    IrNode::ExcValue,
                ))))]),
                finally_body: None,
            });
        }
        body.extend(ctor_body);
        Ok(self.finish_function(body))
    }

    /// The generator constructor's body around its `make` node: an async
    /// function spawns it as a promise; a generator with a `callee` sets the
    /// handle's `[[Prototype]]` to `callee.prototype` when that is an object
    /// (`MakeGenerator` starts it at `%GeneratorPrototype%`, or
    /// `%AsyncGeneratorPrototype%` for an async generator).
    fn generator_ctor_body(
        &mut self,
        make: IrNode,
        machine: Machine,
        callee: Option<IrNode>,
    ) -> Vec<IrStmt> {
        match callee {
            _ if machine == Machine::Async => {
                vec![IrStmt::Return(Some(IrNode::AsyncSpawn(Box::new(make))))]
            }
            None => vec![IrStmt::Return(Some(make))],
            Some(callee) => {
                let proto = self.fresh();
                let handle = self.fresh();
                vec![
                    IrStmt::Decl {
                        local: proto,
                        init: IrNode::Index {
                            obj: Box::new(callee),
                            index: Box::new(IrNode::Str("prototype".into())),
                        },
                    },
                    IrStmt::Decl {
                        local: handle,
                        init: make,
                    },
                    IrStmt::If {
                        cond: IrNode::IsObject(Box::new(IrNode::Local(proto))),
                        then_body: vec![IrStmt::Expr(IrNode::SetProto {
                            obj: Box::new(IrNode::Local(handle)),
                            proto: Box::new(IrNode::Local(proto)),
                        })],
                        else_body: Vec::new(),
                    },
                    IrStmt::Return(Some(IrNode::Local(handle))),
                ]
            }
        }
    }

    /// Lower `yield* iterable` to an [`IrNode::YieldDelegate`], which the
    /// CFG builder expands into the delegation loop
    /// ([`CfgBuilder::linearize_delegate`]); its value is the delegate's
    /// return value.
    pub(super) fn lower_yield_delegate(
        &mut self,
        yield_expr: &swc_ecma_ast::YieldExpr,
    ) -> anyhow::Result<IrNode> {
        let Some(arg) = &yield_expr.arg else {
            return Err(
                CompileError::spanned(yield_expr.span, "`yield*` requires an operand").into(),
            );
        };
        let iterable = self.lower_expr(arg)?;
        Ok(IrNode::YieldDelegate {
            iterable: Box::new(iterable),
            this_local: self.fresh(),
        })
    }

    /// Lower the body of a generator into the current (already pushed,
    /// `env_backed`) frame, returning the lowered statements. Its parameters
    /// are bound by the constructor, in the enclosing frame.
    fn lower_generator_body(
        &mut self,
        body_kind: BodyKind<'_>,
        machine: Machine,
        uniform_params: u32,
    ) -> anyhow::Result<Vec<IrStmt>> {
        self.set_env_backed();
        // Body temporaries live above the uniform ABI slots (`sent`/`gen`/…/env/
        // argc), so a `fresh` temp never aliases `sent` (local 0) or the env slot.
        self.frame().next = uniform_params;

        self.frame().machine = Some(machine);

        let mut body = Vec::new();
        match body_kind {
            BodyKind::Block(stmts) => {
                self.bind_vars(stmts, &mut body)?;
                // A body holding a `using` declaration is a using scope
                // (DESIGN.md §7.10.2).
                let awaits = super::using::using_declarators(stmts);
                self.using_scope(&awaits, &mut body, |this, body| {
                    let start = body.len();
                    let lexical = this.predeclare_lexical(stmts, body);
                    for stmt in stmts {
                        this.lower_stmt(stmt, body)?;
                    }
                    this.settle_lexical(&lexical, body, start);
                    Ok(())
                })?;
            }
            BodyKind::Expr(expr) => {
                let node = self.lower_expr(expr)?;
                body.push(IrStmt::Return(Some(node)));
            }
            BodyKind::Module(unit) => self.lower_module_top(unit, &mut body)?,
        }

        Ok(body)
    }
}

/// The suspend an `await e` lowers to in an async generator body: a
/// `yield` of `e` marked as an await (see [`IrNode::AwaitMark`]).
pub(super) fn await_suspend(value: IrNode) -> IrNode {
    IrNode::Yield(Box::new(IrNode::AwaitMark(Box::new(value))))
}

/// Build the generator's control-flow graph of basic blocks. A run of
/// yield-free, control-flow-free statements is one block; `if`/`while`/`for`
/// (which desugar to [`IrStmt::If`]/[`IrStmt::While`]) crossing a `yield` are
/// flattened into blocks linked by `Jump`/`Branch`/`Yield` terminators, so
/// control can suspend anywhere. `break`/`continue`/`return` become jumps to the
/// relevant block. A `yield` nested in an expression is linearized (see
/// [`CfgBuilder::linearize`]); each spill cell it needs is a new frame slot, so
/// `total` (the frame cell count) grows accordingly. Only a few corner forms are
/// still rejected (see [`CfgBuilder::track`]).
fn build_segments(
    stmts: &[IrStmt],
    span: swc_common::Span,
    machine: Machine,
    total: &mut u32,
) -> anyhow::Result<Vec<GenSegment>> {
    let mut next_slot = *total;
    let stmts = promote_raw_locals(stmts, &mut next_slot);
    let mut cfg = CfgBuilder {
        span,
        async_generator: machine == Machine::AsyncGenerator,
        blocks: vec![PendingBlock::default()],
        cur: 0,
        loops: Vec::new(),
        handlers: Vec::new(),
        finallies: Vec::new(),
        next_slot,
        suspended: false,
        live: HashSet::new(),
    };
    cfg.lower_stmts(&stmts)?;
    *total = cfg.next_slot;
    // Fall off the end: `return undefined` (sets `done`).
    if cfg.blocks[cfg.cur].term.is_none() {
        cfg.blocks[cfg.cur].term = Some(GenTerm::Return(None));
    }
    // Finalize: an unreachable block with no terminator returns `undefined`.
    Ok(cfg
        .blocks
        .into_iter()
        .map(|b| GenSegment {
            stmts: b.stmts,
            term: b.term.unwrap_or(GenTerm::Return(None)),
            handler: b.handler,
            catches: b.catches,
        })
        .collect())
}

/// A basic block under construction: its statements, its terminator (`None`
/// until set — a still-open or an unreachable block), and its exception handler
/// (see [`GenSegment`]).
#[derive(Default)]
struct PendingBlock {
    stmts: Vec<IrStmt>,
    term: Option<GenTerm>,
    handler: Option<u32>,
    catches: bool,
}

/// One enclosing loop's (or `switch`'s) jump targets during CFG construction.
struct LoopCtx {
    /// Block a `continue` jumps to (the update block, or the head); `None` for a
    /// `switch`, which a `continue` skips to reach its enclosing loop.
    continue_block: Option<u32>,
    /// Block a `break` jumps to (the loop exit).
    break_block: u32,
    /// The loop's label id, for a labeled `break`/`continue`.
    label: Option<u32>,
    /// Whether an unlabeled `break` targets it: `false` for a labeled non-loop
    /// statement, which only a `break LABEL` exits.
    unlabeled: bool,
    /// How many `finally` clauses enclosed the loop: a jump to its targets runs
    /// every `finally` opened inside it (those above this depth) first.
    finally_depth: usize,
}

/// The `TypeError` of a `yield*` forwarding `throw()` to a delegate without
/// a `throw` method (after closing it).
const NO_THROW_METHOD: [&str; 2] = [
    "The iterator does not provide a 'throw' method",
    "TypeError: The iterator does not provide a 'throw' method",
];

/// The resumption modes of a `yield*` loop (its `mode` cell).
const MODE_NEXT: u32 = crate::abi::GEN_RESUME_MODE_NEXT;
const MODE_THROW: u32 = crate::abi::GEN_RESUME_MODE_THROW;
const MODE_RETURN: u32 = crate::abi::GEN_RESUME_MODE_RETURN;

/// The frame cells of a `yield*` loop ([`CfgBuilder::linearize_delegate`]).
struct Delegate {
    /// The delegate's protocol record.
    rec: Box<IterRecord>,
    /// The raw local binding the iterator as `this` of each call.
    this_local: u32,
    /// The value the outer generator was resumed with.
    received: u32,
    /// How the outer generator was resumed (`MODE_*`).
    mode: u32,
    /// The delegate's `throw` / `return` method being called.
    method: u32,
}

impl Delegate {
    fn mode_is(&self, mode: u32) -> IrNode {
        IrNode::Binary {
            op: BinOp::Eq,
            lhs: Box::new(slot_get(self.mode)),
            rhs: Box::new(IrNode::Num(f64::from(mode))),
        }
    }

    fn set_mode(&self, mode: u32) -> IrNode {
        slot_set(self.mode, IrNode::Num(f64::from(mode)))
    }

    /// `callee.call(iterator, received)`; `name` names it when not callable.
    fn call(&self, callee: IrNode, name: &str) -> IrNode {
        IrNode::Seq(vec![
            IrNode::Assign {
                local: self.this_local,
                value: Box::new(self.rec.iter.clone()),
            },
            IrNode::ThisCall {
                callee: Box::new(callee),
                args: vec![slot_get(self.received)],
                this_local: self.this_local,
                not_callable: CalleeError::not_a_function(name),
            },
        ])
    }
}

/// Read member `key` of frame cell `slot`.
fn member(slot: u32, key: &str) -> IrNode {
    IrNode::Index {
        obj: Box::new(slot_get(slot)),
        index: Box::new(IrNode::Str(key.into())),
    }
}

/// Throw a fresh `TypeError` with `text` (`[message, stack]`).
fn throw_type_error(text: [&str; 2]) -> IrNode {
    IrNode::Throw(Box::new(IrNode::error_object(
        ErrorKind::TypeError,
        Some(IrNode::Str(text[0].into())),
        IrNode::Str(text[1].into()),
    )))
}

/// Write `value` into an iterator record place (a frame cell read).
fn place_set(place: &IrNode, value: IrNode) -> IrNode {
    match place {
        IrNode::CellGet(cell) => IrNode::CellSet {
            cell: cell.clone(),
            value: Box::new(value),
        },
        _ => unreachable!("a `yield*` record place is a frame cell"),
    }
}

/// The completion-record kinds a `finally` dispatches on; a recorded jump to an
/// outer block uses `EXIT_BASE + i` for its `exits[i]`.
const COMPLETION_NORMAL: f64 = 0.0;
const COMPLETION_THROW: f64 = 1.0;
const COMPLETION_RETURN: f64 = 2.0;
const EXIT_BASE: usize = 3;

/// An enclosing `finally` during CFG construction: its completion record cells
/// and the block its body starts in.
struct FinallyCtx {
    /// Frame cell holding the completion kind (`COMPLETION_*` / `EXIT_BASE + i`).
    kind: u32,
    /// Frame cell holding the thrown or returned value.
    value: u32,
    /// The first block of the `finally` body.
    entry: u32,
    /// The jump targets (block, its loop's `finally_depth`) routed through this
    /// `finally`, indexed by `kind - EXIT_BASE`.
    exits: Vec<(u32, usize)>,
}

struct CfgBuilder {
    /// The generator function's span, for the diagnostics.
    span: swc_common::Span,
    /// An async generator: an injected return awaits its value first.
    async_generator: bool,
    blocks: Vec<PendingBlock>,
    /// The block currently being filled.
    cur: usize,
    loops: Vec<LoopCtx>,
    /// The enclosing exception handler blocks, innermost last; a new block takes
    /// the innermost as its handler.
    handlers: Vec<u32>,
    /// The enclosing `finally` clauses, innermost last.
    finallies: Vec<FinallyCtx>,
    /// The next free frame cell slot, for spill cells.
    next_slot: u32,
    /// Whether the statement being linearized has already suspended.
    suspended: bool,
    /// Raw wasm locals written since the statement's last suspend — the only ones
    /// a continuation may still read (see [`CfgBuilder::track`]).
    live: HashSet<u32>,
}

impl CfgBuilder {
    fn new_block(&mut self) -> u32 {
        let id = u32::try_from(self.blocks.len()).unwrap_or(u32::MAX);
        self.blocks.push(PendingBlock {
            handler: self.handlers.last().copied(),
            ..PendingBlock::default()
        });
        id
    }

    fn terminated(&self) -> bool {
        self.blocks[self.cur].term.is_some()
    }

    /// Terminate the current block with `term` (idempotent-safe: only the first
    /// terminator sticks, so a `break` before a fall-through wins).
    fn terminate(&mut self, term: GenTerm) {
        if self.blocks[self.cur].term.is_none() {
            self.blocks[self.cur].term = Some(term);
        }
    }

    fn unsupported(&self, msg: &str) -> anyhow::Error {
        CompileError::spanned(self.span, msg.to_owned()).into()
    }

    fn lower_stmts(&mut self, stmts: &[IrStmt]) -> anyhow::Result<()> {
        for stmt in stmts {
            if self.terminated() {
                break; // dead code after a jump/return/yield-return
            }
            self.lower_stmt(stmt)?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_lines)]
    fn lower_stmt(&mut self, stmt: &IrStmt) -> anyhow::Result<()> {
        // A statement with no suspend and no non-local exit is emitted verbatim
        // inside the current block (a self-contained inner loop keeps its own wasm
        // control flow).
        if is_inline(stmt) {
            self.blocks[self.cur].stmts.push(stmt.clone());
            return Ok(());
        }
        match stmt {
            // An expression statement / declaration / `return` with a suspend
            // somewhere inside: linearize it around each suspend point.
            IrStmt::Expr(node) => {
                self.begin_statement();
                let value = self.linearize(node.clone())?;
                if !matches!(value, IrNode::SentValue) {
                    self.push(IrStmt::Expr(value))?;
                }
            }
            IrStmt::Decl { local, init } => {
                self.begin_statement();
                let init = self.linearize(init.clone())?;
                self.push(IrStmt::Decl {
                    local: *local,
                    init,
                })?;
            }
            // `return e` / `return;` — end the generator (`Return` sets `done`).
            IrStmt::Return(value) => {
                self.begin_statement();
                let value = match value {
                    Some(node) => {
                        let node = self.linearize(node.clone())?;
                        self.track(&node)?;
                        Some(node)
                    }
                    None => None,
                };
                self.return_out(value)?;
            }
            // `if (cond) then else` crossing a yield — flatten to a `Branch`.
            IrStmt::If {
                cond,
                then_body,
                else_body,
            } => {
                self.begin_statement();
                let cond = self.linearize(cond.clone())?;
                self.track(&cond)?;
                let then_b = self.new_block();
                let else_b = self.new_block();
                let join = self.new_block();
                self.terminate(GenTerm::Branch {
                    cond,
                    then_block: then_b,
                    else_block: else_b,
                });
                self.cur = then_b as usize;
                self.lower_stmts(then_body)?;
                self.terminate(GenTerm::Jump(join));
                self.cur = else_b as usize;
                self.lower_stmts(else_body)?;
                self.terminate(GenTerm::Jump(join));
                self.cur = join as usize;
            }
            // `while (cond) body` (also a desugared `for`) crossing a yield.
            IrStmt::While {
                cond,
                body,
                update,
                label,
            } => {
                let head = self.new_block();
                let body_b = self.new_block();
                let exit = self.new_block();
                let cont = if update.is_empty() {
                    head
                } else {
                    self.new_block()
                };
                self.terminate(GenTerm::Jump(head));
                self.cur = head as usize;
                self.begin_statement();
                let test = self.linearize(cond.clone())?;
                self.track(&test)?;
                self.terminate(GenTerm::Branch {
                    cond: test,
                    then_block: body_b,
                    else_block: exit,
                });
                self.loops.push(LoopCtx {
                    continue_block: Some(cont),
                    break_block: exit,
                    label: *label,
                    unlabeled: true,
                    finally_depth: self.finallies.len(),
                });
                self.cur = body_b as usize;
                self.lower_stmts(body)?;
                self.terminate(GenTerm::Jump(cont));
                if !update.is_empty() {
                    self.cur = cont as usize;
                    self.lower_stmts(update)?;
                    self.terminate(GenTerm::Jump(head));
                }
                self.loops.pop();
                self.cur = exit as usize;
            }
            // `LABEL: stmt` crossing a suspend (or holding a jump): `stmt` runs
            // in the current block, and a `break LABEL` inside jumps to the exit.
            IrStmt::Labeled { label, body } => {
                let exit = self.new_block();
                self.loops.push(LoopCtx {
                    continue_block: None,
                    break_block: exit,
                    label: Some(*label),
                    unlabeled: false,
                    finally_depth: self.finallies.len(),
                });
                self.lower_stmts(body)?;
                self.terminate(GenTerm::Jump(exit));
                self.loops.pop();
                self.cur = exit as usize;
            }
            IrStmt::Break(label) => {
                let (target, depth) = self.loop_target(*label, true)?;
                self.jump_out(target, depth)?;
            }
            IrStmt::Continue(label) => {
                let (target, depth) = self.loop_target(*label, false)?;
                self.jump_out(target, depth)?;
            }
            IrStmt::Try {
                body,
                catch_body,
                finally_body,
            } => self.lower_try(body, catch_body.as_deref(), finally_body.as_deref())?,
            IrStmt::Switch { disc, cases, .. } => self.lower_switch(disc, cases)?,
        }
        Ok(())
    }

    /// Flatten a `switch` crossing a suspend (or holding a `break`/`continue`):
    /// the discriminant is evaluated once into a frame cell, then each case test
    /// runs in its own block in source order (so a suspend in a test only happens
    /// when it is reached), comparing with the same strict equality the ordinary
    /// switch emitter uses. A match enters that clause's body block; no match
    /// enters `default` at its source position, or the exit. Each body block
    /// falls through to the next; an unlabeled `break` exits the switch, while a
    /// `continue` skips it to target the enclosing loop.
    fn lower_switch(&mut self, disc: &IrNode, cases: &[IrCase]) -> anyhow::Result<()> {
        self.begin_statement();
        let disc = self.linearize(disc.clone())?;
        let disc_slot = self.fresh_slot();
        self.push(IrStmt::Expr(slot_set(disc_slot, disc)))?;
        let bodies: Vec<u32> = cases.iter().map(|_| self.new_block()).collect();
        let exit = self.new_block();
        for (case, &body) in cases.iter().zip(&bodies) {
            let Some(test) = &case.test else { continue };
            self.begin_statement();
            let test = self.linearize(test.clone())?;
            let cond = IrNode::Binary {
                op: BinOp::Eq,
                lhs: Box::new(slot_get(disc_slot)),
                rhs: Box::new(test),
            };
            self.track(&cond)?;
            let next = self.new_block();
            self.terminate(GenTerm::Branch {
                cond,
                then_block: body,
                else_block: next,
            });
            self.cur = next as usize;
        }
        let fallback = cases
            .iter()
            .position(|case| case.test.is_none())
            .map_or(exit, |d| bodies[d]);
        self.terminate(GenTerm::Jump(fallback));
        self.loops.push(LoopCtx {
            continue_block: None,
            break_block: exit,
            label: None,
            unlabeled: true,
            finally_depth: self.finallies.len(),
        });
        for (i, case) in cases.iter().enumerate() {
            self.cur = bodies[i] as usize;
            self.lower_stmts(&case.body)?;
            self.terminate(GenTerm::Jump(bodies.get(i + 1).copied().unwrap_or(exit)));
        }
        self.loops.pop();
        self.cur = exit as usize;
        Ok(())
    }

    /// Flatten a `try` crossing a suspend (or holding a `return`/`break`/
    /// `continue`). The guarded body runs in blocks whose handler is the catch
    /// entry (or, with no `catch`, the `finally`'s on-throw entry); the catch body
    /// runs under the on-throw entry. With a `finally`, every exit from the body
    /// and catch body records a completion (see [`FinallyCtx`]) and enters the
    /// `finally` blocks, which run under the OUTER handler and end in a dispatch
    /// on the record.
    fn lower_try(
        &mut self,
        body: &[IrStmt],
        catch_body: Option<&[IrStmt]>,
        finally_body: Option<&[IrStmt]>,
    ) -> anyhow::Result<()> {
        // Blocks outside the guarded region, created under the outer handler.
        let after = self.new_block();
        let finally = if finally_body.is_some() {
            let ctx = FinallyCtx {
                kind: self.fresh_slot(),
                value: self.fresh_slot(),
                entry: self.new_block(),
                exits: Vec::new(),
            };
            let on_throw = self.new_block();
            self.blocks[on_throw as usize].catches = true;
            self.finallies.push(ctx);
            self.handlers.push(on_throw);
            Some(on_throw)
        } else {
            None
        };
        let catch_entry = catch_body.map(|_| {
            let entry = self.new_block();
            self.blocks[entry as usize].catches = true;
            entry
        });

        // The guarded body.
        if let Some(entry) = catch_entry {
            self.handlers.push(entry);
        }
        let body_b = self.new_block();
        self.terminate(GenTerm::Jump(body_b));
        self.cur = body_b as usize;
        self.lower_stmts(body)?;
        self.complete_normally(after, finally.is_some())?;
        if catch_entry.is_some() {
            self.handlers.pop();
        }

        // The catch body, entered with the exception just cleared; its leading
        // statement binds the parameter from `ExcValue`.
        if let (Some(entry), Some(catch_body)) = (catch_entry, catch_body) {
            self.cur = entry as usize;
            self.lower_stmts(catch_body)?;
            self.complete_normally(after, finally.is_some())?;
        }

        let (Some(on_throw), Some(finally_body)) = (finally, finally_body) else {
            self.cur = after as usize;
            return Ok(());
        };
        self.handlers.pop();
        let Some(ctx) = self.finallies.pop() else {
            unreachable!("the `finally` context was pushed above")
        };
        // An exception escaping the body / catch body: record it, run `finally`.
        self.cur = on_throw as usize;
        self.push(IrStmt::Expr(slot_set(
            ctx.kind,
            IrNode::Num(COMPLETION_THROW),
        )))?;
        self.push(IrStmt::Expr(slot_set(ctx.value, IrNode::ExcValue)))?;
        self.terminate(GenTerm::Jump(ctx.entry));

        // The finally body, then the dispatch on the completion record (skipped
        // when the finally itself completes abruptly, superseding the record).
        self.cur = ctx.entry as usize;
        self.lower_stmts(finally_body)?;
        let kind_is = |kind: f64| IrNode::Binary {
            op: BinOp::Eq,
            lhs: Box::new(slot_get(ctx.kind)),
            rhs: Box::new(IrNode::Num(kind)),
        };
        let branch = |cfg: &mut Self, kind: f64| -> u32 {
            let taken = cfg.new_block();
            let next = cfg.new_block();
            cfg.terminate(GenTerm::Branch {
                cond: kind_is(kind),
                then_block: taken,
                else_block: next,
            });
            cfg.cur = taken as usize;
            next
        };
        if self.terminated() {
            self.cur = after as usize;
            return Ok(());
        }
        let next = branch(self, COMPLETION_NORMAL);
        self.terminate(GenTerm::Jump(after));
        self.cur = next as usize;
        let next = branch(self, COMPLETION_THROW);
        self.push(IrStmt::Expr(IrNode::Throw(Box::new(slot_get(ctx.value)))))?;
        self.terminate(GenTerm::Return(None)); // unreachable: the throw transfers
        self.cur = next as usize;
        let next = branch(self, COMPLETION_RETURN);
        self.return_out(Some(slot_get(ctx.value)))?;
        self.cur = next as usize;
        for (i, &(target, depth)) in ctx.exits.iter().enumerate() {
            let next = branch(
                self,
                f64::from(u32::try_from(EXIT_BASE + i).unwrap_or(u32::MAX)),
            );
            self.jump_out(target, depth)?;
            self.cur = next as usize;
        }
        self.terminate(GenTerm::Jump(after));
        self.cur = after as usize;
        Ok(())
    }

    /// End a guarded body / catch body that falls through: run this `try`'s
    /// own `finally` (`has_finally`, the innermost one) with a normal
    /// completion, or continue at `after`. An enclosing statement's `finally`
    /// is not entered: falling out of this `try` stays inside it.
    fn complete_normally(&mut self, after: u32, has_finally: bool) -> anyhow::Result<()> {
        if self.terminated() {
            return Ok(());
        }
        match self.finallies.last().filter(|_| has_finally) {
            Some(ctx) => {
                let (kind, entry) = (ctx.kind, ctx.entry);
                self.push(IrStmt::Expr(slot_set(kind, IrNode::Num(COMPLETION_NORMAL))))?;
                self.terminate(GenTerm::Jump(entry));
            }
            None => self.terminate(GenTerm::Jump(after)),
        }
        Ok(())
    }

    /// End the current block with a `return value`: through the innermost
    /// `finally` (recording the value) when one is open, else directly.
    fn return_out(&mut self, value: Option<IrNode>) -> anyhow::Result<()> {
        let Some(ctx) = self.finallies.last() else {
            self.terminate(GenTerm::Return(value));
            return Ok(());
        };
        let (kind, slot, entry) = (ctx.kind, ctx.value, ctx.entry);
        self.push(IrStmt::Expr(slot_set(
            slot,
            value.unwrap_or(IrNode::Undefined),
        )))?;
        self.push(IrStmt::Expr(slot_set(kind, IrNode::Num(COMPLETION_RETURN))))?;
        self.terminate(GenTerm::Jump(entry));
        Ok(())
    }

    /// End the current block with a jump to `target`, a loop/switch block opened
    /// inside `depth` `finally` clauses: through the innermost `finally` opened
    /// since (recording the target as an exit) when there is one, else directly.
    fn jump_out(&mut self, target: u32, depth: usize) -> anyhow::Result<()> {
        if self.finallies.len() <= depth {
            self.terminate(GenTerm::Jump(target));
            return Ok(());
        }
        let Some(ctx) = self.finallies.last_mut() else {
            unreachable!("more `finally` clauses are open than `depth`")
        };
        let index = if let Some(index) = ctx.exits.iter().position(|&exit| exit == (target, depth))
        {
            index
        } else {
            ctx.exits.push((target, depth));
            ctx.exits.len() - 1
        };
        let (kind, entry) = (ctx.kind, ctx.entry);
        let code = f64::from(u32::try_from(EXIT_BASE + index).unwrap_or(u32::MAX));
        self.push(IrStmt::Expr(slot_set(kind, IrNode::Num(code))))?;
        self.terminate(GenTerm::Jump(entry));
        Ok(())
    }

    /// Start linearizing a new statement: nothing has suspended yet, so every
    /// raw local is still readable.
    fn begin_statement(&mut self) {
        self.suspended = false;
        self.live.clear();
    }

    /// Append `stmt` to the current block (after [`Self::track`]ing its nodes).
    fn push(&mut self, stmt: IrStmt) -> anyhow::Result<()> {
        let mut result = Ok(());
        stmt.any_node(|node| {
            result = self.track(node);
            result.is_err()
        });
        result?;
        self.blocks[self.cur].stmts.push(stmt);
        Ok(())
    }

    /// Record the raw wasm locals `node` writes and reject a read of one that a
    /// suspend earlier in the statement has invalidated: raw locals do not
    /// survive a suspend, so a continuation may only read a local it set itself.
    fn track(&mut self, node: &IrNode) -> anyhow::Result<()> {
        match node {
            IrNode::Assign { local, .. } | IrNode::DefineProps { local, .. } => {
                self.live.insert(*local);
            }
            IrNode::ClassHeritage { parent, proto, .. } => {
                self.live.extend([*parent, *proto]);
            }
            _ => {}
        }
        let read = match node {
            IrNode::Local(local)
            | IrNode::IncDec { local, .. }
            | IrNode::ArrayPush { local, .. }
            | IrNode::ArrayPop { local, .. }
            | IrNode::CollectionOp { handle: local, .. }
            | IrNode::DateField { recv: local, .. } => Some(*local),
            _ => None,
        };
        if let Some(local) = read {
            self.check_live(local)?;
        }
        let mut result = Ok(());
        node.any_child(|child| {
            result = self.track(child);
            result.is_err()
        });
        result?;
        // A `super.m(..)` receiver snapshot is set by its callee (a child) and
        // read at the call itself, after the arguments.
        if let IrNode::ThisCall { this_local, .. }
        | IrNode::CallSpread {
            target: SpreadCallee::Method { this_local, .. },
            ..
        } = node
        {
            self.check_live(*this_local)?;
        }
        Ok(())
    }

    /// Reject reading raw local `local` after a suspend earlier in the
    /// statement that it was not re-set since (see [`Self::track`]).
    fn check_live(&self, local: u32) -> anyhow::Result<()> {
        if self.suspended && !self.live.contains(&local) {
            return Err(self.unsupported(
                "a `yield` here would lose a compiler temporary across the suspend; \
                 move the `yield` into its own statement",
            ));
        }
        Ok(())
    }

    /// Suspend with `value`: end the current block with a `Yield` and continue in
    /// the resume block, where the sent value is [`IrNode::SentValue`]. A
    /// `yield` (not an `await`) also gets its return block
    /// ([`Self::return_block`]).
    fn suspend(&mut self, value: IrNode) -> anyhow::Result<()> {
        self.track(&value)?;
        let resume = self.new_block();
        let on_return = if matches!(value, IrNode::AwaitMark(_)) {
            None
        } else {
            Some(self.return_block()?)
        };
        self.terminate(GenTerm::Yield {
            value,
            resume,
            on_return,
            on_throw: None,
            raw: false,
        });
        self.cur = resume as usize;
        self.suspended = true;
        self.live.clear();
        Ok(())
    }

    /// The block a `return(v)` resumption of the `yield` being built enters
    /// (`v` in [`IrNode::ExcValue`]): `return v` through the enclosing
    /// `finally` blocks, after awaiting `v` in an async generator. It runs
    /// under the `yield`'s handler, so a rejected await throws at the `yield`.
    fn return_block(&mut self) -> anyhow::Result<u32> {
        let block = self.new_block();
        let (cur, suspended) = (self.cur, self.suspended);
        let live = std::mem::take(&mut self.live);
        self.cur = block as usize;
        self.suspended = false;
        let value = if self.async_generator {
            self.linearize(await_suspend(IrNode::ExcValue))?
        } else {
            IrNode::ExcValue
        };
        self.return_out(Some(value))?;
        self.cur = cur;
        self.suspended = suspended;
        self.live = live;
        Ok(block)
    }

    /// Expand `yield* iterable` ([`IrNode::YieldDelegate`], DESIGN.md
    /// §7.8) into the delegation loop, returning the read of its value
    /// (the delegate's return value) in the block control ends in:
    ///
    /// ```text
    /// OpenIterator(iterable) -> rec; received = undefined; mode = next
    /// head:   r = mode == next   ? rec.next.call(iter, received)
    ///           : mode == throw  ? (m = iter.throw) == null
    ///                              ? { IteratorClose(rec); throw TypeError } : m.call(iter, received)
    ///           : (m = iter.return) == null ? return received : m.call(iter, received)
    ///         if (!IsObject(r)) throw TypeError
    ///         if (r.done) { if (mode == return) return r.value; goto exit }
    ///         received = yield r        -- r itself is the outer result; mode = how it resumed
    ///         goto head
    /// exit:   r.value
    /// ```
    ///
    /// The `yield` passes the delegate's result object through unread (spec
    /// `GeneratorYield(innerResult)`; a [`GenTerm::Yield`] with `raw`), and
    /// forwards every resumption: a `throw(e)` / `return(v)` of the
    /// outer generator enters its own block (`on_throw` / `on_return`), which
    /// records the mode and value and loops. Its `this_local` binds the
    /// iterator as `this` of each call.
    ///
    /// In an async generator (ES2025 §15.5.5, generatorKind async) the
    /// iterator opens async (a sync iterable through the async-from-sync
    /// wrapper), every call result is awaited before the check, a missing
    /// `throw` closes the delegate with an awaited `AsyncIteratorClose`, a
    /// missing `return` and a `done` return-mode result await their value
    /// before returning, and the `yield` is an `AsyncGeneratorYield` of
    /// `r.value` (not re-awaited; the outer resumer wraps it). A `return(v)`
    /// resumption awaits `v` first; a rejection forwards as a throw.
    fn linearize_delegate(&mut self, node: IrNode) -> anyhow::Result<IrNode> {
        let IrNode::YieldDelegate {
            iterable,
            this_local,
        } = node
        else {
            unreachable!("linearize_delegate takes a `YieldDelegate`")
        };
        let iterable = self.linearize(*iterable)?;
        let [iter, next, state, result, received, mode, method] =
            [(); 7].map(|()| self.fresh_slot());
        let d = Delegate {
            rec: Box::new(IterRecord {
                iter: slot_get(iter),
                next: slot_get(next),
                state: slot_get(state),
                result: slot_get(result),
            }),
            this_local,
            received,
            mode,
            method,
        };
        self.push(IrStmt::Expr(IrNode::OpenIterator {
            value: Box::new(iterable),
            rec: d.rec.clone(),
            is_async: self.async_generator,
        }))?;
        self.push(IrStmt::Expr(slot_set(received, IrNode::Undefined)))?;
        self.push(IrStmt::Expr(d.set_mode(MODE_NEXT)))?;
        let head = self.new_block();
        self.terminate(GenTerm::Jump(head));
        self.cur = head as usize;
        let check = self.new_block();
        if self.async_generator {
            // Every call result is awaited before the check.
            let awaited = self.new_block();
            self.delegate_call(&d, awaited)?;
            self.cur = awaited as usize;
            let value = self.linearize(await_suspend(slot_get(result)))?;
            self.push(IrStmt::Expr(place_set(&d.rec.result, value)))?;
            self.terminate(GenTerm::Jump(check));
        } else {
            self.delegate_call(&d, check)?;
        }

        // check: the result must be an object; `done` ends the delegation.
        self.cur = check as usize;
        self.push(IrStmt::Expr(IrNode::IteratorResultCheck(Box::new(
            slot_get(result),
        ))))?;
        let (done_b, yield_b) = (self.new_block(), self.new_block());
        self.terminate(GenTerm::Branch {
            cond: member(result, "done"),
            then_block: done_b,
            else_block: yield_b,
        });
        self.cur = done_b as usize;
        let (return_done, exit) = (self.new_block(), self.new_block());
        self.terminate(GenTerm::Branch {
            cond: d.mode_is(MODE_RETURN),
            then_block: return_done,
            else_block: exit,
        });
        self.cur = return_done as usize;
        let value = self.await_if_async(member(result, "value"))?;
        self.return_out(Some(value))?;

        // yield: every resumption records its mode and value, then loops.
        // An async generator yields `r.value`, a sync one `r` itself.
        self.cur = yield_b as usize;
        let (resume, on_throw, on_return) = (self.new_block(), self.new_block(), self.new_block());
        let (value, raw) = if self.async_generator {
            (member(result, "value"), false)
        } else {
            (slot_get(result), true)
        };
        self.terminate(GenTerm::Yield {
            value,
            resume,
            on_return: Some(on_return),
            on_throw: Some(on_throw),
            raw,
        });
        self.delegate_resumptions(&d, head, [resume, on_throw, on_return])?;

        self.cur = exit as usize;
        self.suspended = true;
        self.live.clear();
        Ok(member(result, "value"))
    }

    /// The resumption blocks of a `yield*` loop's `yield` (`resume`,
    /// `on_throw`, `on_return`): each records the mode and value in `d`, then
    /// jumps back to `head`. In an async generator `return(v)` awaits `v`
    /// first (AsyncGeneratorYield): its value forwards as a return, a
    /// rejection as a throw.
    fn delegate_resumptions(
        &mut self,
        d: &Delegate,
        head: u32,
        [resume, on_throw, on_return]: [u32; 3],
    ) -> anyhow::Result<()> {
        let mut resumptions = vec![
            (resume, MODE_NEXT, IrNode::SentValue),
            (on_throw, MODE_THROW, IrNode::ExcValue),
        ];
        if self.async_generator {
            let (fulfilled, rejected) = (self.new_block(), self.new_block());
            self.cur = on_return as usize;
            self.terminate(GenTerm::Yield {
                value: IrNode::AwaitMark(Box::new(IrNode::ExcValue)),
                resume: fulfilled,
                on_return: None,
                on_throw: Some(rejected),
                raw: false,
            });
            resumptions.push((fulfilled, MODE_RETURN, IrNode::SentValue));
            resumptions.push((rejected, MODE_THROW, IrNode::ExcValue));
        } else {
            resumptions.push((on_return, MODE_RETURN, IrNode::ExcValue));
        }
        for (block, resumed, value) in resumptions {
            self.cur = block as usize;
            self.push(IrStmt::Expr(slot_set(d.received, value)))?;
            self.push(IrStmt::Expr(d.set_mode(resumed)))?;
            self.terminate(GenTerm::Jump(head));
        }
        Ok(())
    }

    /// The head of a `yield*` loop (the current block): call the delegate's
    /// method for the resumption mode into `rec.result` and continue at
    /// `check` — `next(v)`; `throw(e)`, or with no `throw` method close the
    /// delegate and throw a `TypeError`; `return(v)`, or with no `return`
    /// method complete with `return v` (in an async generator the delegate
    /// is closed with an awaited `AsyncIteratorClose` and `v` is awaited).
    fn delegate_call(&mut self, d: &Delegate, check: u32) -> anyhow::Result<()> {
        let (call_next, abrupt) = (self.new_block(), self.new_block());
        self.terminate(GenTerm::Branch {
            cond: d.mode_is(MODE_NEXT),
            then_block: call_next,
            else_block: abrupt,
        });
        self.cur = call_next as usize;
        self.push(IrStmt::Expr(place_set(
            &d.rec.result,
            d.call(d.rec.next.clone(), "iterator.next"),
        )))?;
        self.terminate(GenTerm::Jump(check));
        self.cur = abrupt as usize;
        let (throw_b, return_b, call_method) =
            (self.new_block(), self.new_block(), self.new_block());
        self.terminate(GenTerm::Branch {
            cond: d.mode_is(MODE_THROW),
            then_block: throw_b,
            else_block: return_b,
        });
        for (block, key) in [(throw_b, "throw"), (return_b, "return")] {
            self.cur = block as usize;
            self.push(IrStmt::Expr(slot_set(
                d.method,
                IrNode::Index {
                    obj: Box::new(d.rec.iter.clone()),
                    index: Box::new(IrNode::Str(key.into())),
                },
            )))?;
            let missing = self.new_block();
            self.terminate(GenTerm::Branch {
                cond: IrNode::Binary {
                    op: BinOp::LooseEq,
                    lhs: Box::new(slot_get(d.method)),
                    rhs: Box::new(IrNode::Null),
                },
                then_block: missing,
                else_block: call_method,
            });
            self.cur = missing as usize;
            if key == "throw" {
                if self.async_generator {
                    self.async_close(d)?;
                } else {
                    self.push(IrStmt::Expr(IrNode::IteratorClose {
                        rec: d.rec.clone(),
                        throwing: false,
                    }))?;
                }
                self.push(IrStmt::Expr(throw_type_error(NO_THROW_METHOD)))?;
                self.terminate(GenTerm::Return(None)); // unreachable: the throw transfers
            } else {
                let value = self.await_if_async(slot_get(d.received))?;
                self.return_out(Some(value))?;
            }
        }
        self.cur = call_method as usize;
        self.push(IrStmt::Expr(place_set(
            &d.rec.result,
            d.call(slot_get(d.method), "iterator method"),
        )))?;
        self.terminate(GenTerm::Jump(check));
        Ok(())
    }

    /// `AsyncIteratorClose(rec, normal)` of a `yield*` delegate (the current
    /// block): call its `return` (when present), await the result and check
    /// it is an object; control continues in a new current block. The
    /// `method` cell holds the unawaited result.
    fn async_close(&mut self, d: &Delegate) -> anyhow::Result<()> {
        self.push(IrStmt::Expr(slot_set(
            d.method,
            IrNode::AsyncIteratorReturn {
                rec: d.rec.clone(),
                throwing: false,
            },
        )))?;
        let (await_b, closed) = (self.new_block(), self.new_block());
        self.terminate(GenTerm::Branch {
            cond: IrNode::IsHole(Box::new(slot_get(d.method))),
            then_block: closed,
            else_block: await_b,
        });
        self.cur = await_b as usize;
        let value = self.linearize(await_suspend(slot_get(d.method)))?;
        self.push(IrStmt::Expr(IrNode::IteratorResultCheck(Box::new(value))))?;
        self.terminate(GenTerm::Jump(closed));
        self.cur = closed as usize;
        Ok(())
    }

    /// `Await(value)` in an async generator (a suspend; a rejection throws
    /// here), else `value`.
    fn await_if_async(&mut self, value: IrNode) -> anyhow::Result<IrNode> {
        if self.async_generator {
            self.linearize(await_suspend(value))
        } else {
            Ok(value)
        }
    }

    /// A fresh frame cell slot (an env cell the constructor pre-creates), which —
    /// unlike a raw wasm local — survives a suspend.
    fn fresh_slot(&mut self) -> u32 {
        let slot = self.next_slot;
        self.next_slot += 1;
        slot
    }

    /// Evaluate `value` now into a fresh frame cell and return the read of that
    /// cell, so the value outlives a later suspend. A constant or a cell pointer
    /// is returned as is.
    fn spill(&mut self, value: IrNode) -> anyhow::Result<IrNode> {
        if matches!(
            value,
            IrNode::Num(_)
                | IrNode::Str(_)
                | IrNode::Bool(_)
                | IrNode::Null
                | IrNode::Undefined
                | IrNode::EnvLoad(_)
                | IrNode::ModuleCell(_)
        ) {
            return Ok(value);
        }
        let slot = self.fresh_slot();
        self.push(IrStmt::Expr(slot_set(slot, value)))?;
        Ok(slot_get(slot))
    }

    /// Linearize `node` into the current block: emit every suspend it contains
    /// (splitting blocks), and return the yield-free expression computing its
    /// value in the block where control ends up. Sub-expressions run
    /// left-to-right; each one evaluated before the LAST child containing a
    /// suspend is spilled to a frame cell. A lazily evaluated operand of
    /// `?:`/`&&`/`||`/`??` that contains a suspend becomes a CFG branch, so it
    /// only suspends when it runs.
    #[allow(clippy::too_many_lines)]
    fn linearize(&mut self, node: IrNode) -> anyhow::Result<IrNode> {
        if !node_contains_yield(&node) {
            return Ok(node);
        }
        match node {
            IrNode::Yield(value) => self.linearize_yield(*value),
            node @ IrNode::YieldDelegate { .. } => self.linearize_delegate(node),
            IrNode::Block { stmts, value } => self.linearize_block(&stmts, *value),
            IrNode::Ternary {
                cond,
                then_branch,
                else_branch,
            } if node_contains_yield(&then_branch) || node_contains_yield(&else_branch) => {
                self.linearize_ternary(*cond, *then_branch, *else_branch)
            }
            IrNode::Logical { op, lhs, rhs } if node_contains_yield(&rhs) => {
                self.linearize_logical(op, *lhs, *rhs)
            }
            // `obj[key] op= rhs` reads the current member value BEFORE evaluating
            // `rhs`, so with a suspend in `rhs` the read is spilled up front and the
            // update becomes a plain store.
            IrNode::IndexOpSet {
                obj,
                index,
                op,
                rhs,
                kind: OpSetKind::Compound,
                ..
            } if node_contains_yield(&rhs) => {
                let obj = self.linearize(*obj)?;
                let obj = self.spill(obj)?;
                let index = self.linearize(*index)?;
                let index = self.spill(index)?;
                let current = self.spill(IrNode::Index {
                    obj: Box::new(obj.clone()),
                    index: Box::new(index.clone()),
                })?;
                let rhs = self.linearize(*rhs)?;
                Ok(IrNode::IndexSet {
                    obj: Box::new(obj),
                    index: Box::new(index),
                    value: Box::new(IrNode::Binary {
                        op,
                        lhs: Box::new(current),
                        rhs: Box::new(rhs),
                    }),
                })
            }
            // A method call reads its method before the arguments run, so with
            // a suspend in an argument the receiver and the method are spilled
            // up front and the call binds the spilled receiver.
            IrNode::MethodCallUser {
                obj,
                key,
                args,
                obj_local,
                not_callable,
                ..
            } if args.iter().any(node_contains_yield) => {
                let obj = self.linearize(*obj)?;
                let obj = self.spill(obj)?;
                let key = self.linearize(*key)?;
                let key = self.spill(key)?;
                let callee = self.spill(IrNode::Index {
                    obj: Box::new(obj.clone()),
                    index: Box::new(key),
                })?;
                self.linearize_bound_call(obj, callee, args, obj_local, not_callable)
            }
            // `o.#m(..)` with a suspend (DESIGN.md §7.6).
            node @ IrNode::ThisCall { .. } => self.linearize_this_call(node),
            IrNode::CallSpread {
                target:
                    SpreadCallee::Method {
                        callee,
                        this_local,
                        not_callable,
                    },
                args,
            } => self.linearize_spread_method_call(*callee, *args, this_local, not_callable),
            IrNode::NamespaceGuard {
                obj,
                key,
                obj_local,
                args,
                slow,
                ..
            } if args.iter().any(node_contains_yield) => {
                let IrNode::ThisCall { not_callable, .. } = *slow else {
                    return Err(self.unsupported("unexpected namespace call shape"));
                };
                let obj = self.linearize(*obj)?;
                let obj = self.spill(obj)?;
                let callee = self.spill(IrNode::Index {
                    obj: Box::new(obj.clone()),
                    index: Box::new(IrNode::Str(key.into())),
                })?;
                self.linearize_bound_call(obj, callee, args, obj_local, not_callable)
            }
            mut node => {
                let mut children = node.children_mut();
                let last = children
                    .iter()
                    .rposition(|child| node_contains_yield(child))
                    .unwrap_or(0);
                for (i, child) in children.iter_mut().enumerate().take(last + 1) {
                    let value = self.linearize(std::mem::replace(*child, IrNode::Undefined))?;
                    **child = if i < last { self.spill(value)? } else { value };
                }
                drop(children);
                Ok(node)
            }
        }
    }

    /// Linearize `yield value`: suspend with the linearized value; the
    /// expression is the sent value.
    fn linearize_yield(&mut self, value: IrNode) -> anyhow::Result<IrNode> {
        let value = self.linearize(value)?;
        self.suspend(value)?;
        Ok(IrNode::SentValue)
    }

    /// Linearize a (non-construct) [`IrNode::ThisCall`] binding the raw
    /// `this_local` (a private method call) that contains a suspend: the
    /// callee and the receiver are spilled before the arguments run and the
    /// receiver is rebound after their suspends.
    fn linearize_this_call(&mut self, node: IrNode) -> anyhow::Result<IrNode> {
        let IrNode::ThisCall {
            callee,
            args,
            this_local,
            not_callable,
            ..
        } = node
        else {
            return Err(self.unsupported("unexpected call shape"));
        };
        let callee = self.linearize(*callee)?;
        let callee = self.spill(callee)?;
        let obj = self.spill(IrNode::Local(this_local))?;
        self.linearize_bound_call(obj, callee, args, this_local, not_callable)
    }

    /// Linearize a spread method call that contains a suspend: the receiver and
    /// the method are spilled before the arguments run, and the receiver is
    /// rebound after their suspends.
    fn linearize_spread_method_call(
        &mut self,
        callee: IrNode,
        args: IrNode,
        this_local: u32,
        not_callable: CalleeError,
    ) -> anyhow::Result<IrNode> {
        let (obj, callee) = match callee {
            // The receiver store and the member read, whose key may suspend.
            IrNode::Seq(mut nodes)
                if nodes.len() == 2
                    && matches!(&nodes[0], IrNode::Assign { local, .. } if *local == this_local) =>
            {
                let mut read = nodes.pop().unwrap_or(IrNode::Undefined);
                let Some(IrNode::Assign { value, .. }) = nodes.pop() else {
                    return Err(self.unsupported("unexpected call shape"));
                };
                let obj = self.linearize(*value)?;
                let slot = self.fresh_slot();
                self.push(IrStmt::Expr(slot_set(slot, obj)))?;
                remap_node(&mut read, &HashMap::from([(this_local, slot)]));
                (slot_get(slot), self.linearize(read)?)
            }
            callee => {
                let callee = self.linearize(callee)?;
                let callee = self.spill(callee)?;
                (self.spill(IrNode::Local(this_local))?, callee)
            }
        };
        let callee = self.spill(callee)?;
        let args = self.linearize(args)?;
        Ok(IrNode::CallSpread {
            target: SpreadCallee::Method {
                callee: Box::new(IrNode::Seq(vec![
                    IrNode::Assign {
                        local: this_local,
                        value: Box::new(obj),
                    },
                    callee,
                ])),
                this_local,
                not_callable,
            },
            args: Box::new(args),
        })
    }

    /// Linearize a statement block in expression position (a destructuring
    /// assignment) with a suspend inside: its statements lower into the CFG in
    /// place (every earlier operand is already spilled), then its value. A raw
    /// local read after it must have been set since.
    fn linearize_block(&mut self, stmts: &[IrStmt], value: IrNode) -> anyhow::Result<IrNode> {
        self.lower_stmts(stmts)?;
        self.suspended = true;
        self.live.clear();
        self.linearize(value)
    }

    /// Linearize the arguments of a call of the already spilled `callee` with
    /// `this` = the spilled `obj`, rebound through the raw `this_local` once
    /// every suspend has run.
    fn linearize_bound_call(
        &mut self,
        obj: IrNode,
        callee: IrNode,
        args: Vec<IrNode>,
        this_local: u32,
        not_callable: CalleeError,
    ) -> anyhow::Result<IrNode> {
        let last = args.iter().rposition(node_contains_yield).unwrap_or(0);
        let mut lowered = Vec::with_capacity(args.len());
        for (i, arg) in args.into_iter().enumerate() {
            let value = self.linearize(arg)?;
            lowered.push(if i < last { self.spill(value)? } else { value });
        }
        Ok(IrNode::Seq(vec![
            IrNode::Assign {
                local: this_local,
                value: Box::new(obj),
            },
            IrNode::ThisCall {
                callee: Box::new(callee),
                args: lowered,
                this_local,
                not_callable,
            },
        ]))
    }

    /// Linearize `cond ? then_branch : else_branch` with a suspend in a branch:
    /// branch on `cond` and evaluate only the taken branch into a result cell.
    fn linearize_ternary(
        &mut self,
        cond: IrNode,
        then_branch: IrNode,
        else_branch: IrNode,
    ) -> anyhow::Result<IrNode> {
        let cond = self.linearize(cond)?;
        self.track(&cond)?;
        let result = self.fresh_slot();
        let then_b = self.new_block();
        let else_b = self.new_block();
        let join = self.new_block();
        self.terminate(GenTerm::Branch {
            cond,
            then_block: then_b,
            else_block: else_b,
        });
        for (block, branch) in [(then_b, then_branch), (else_b, else_branch)] {
            self.cur = block as usize;
            let value = self.linearize(branch)?;
            self.push(IrStmt::Expr(slot_set(result, value)))?;
            self.terminate(GenTerm::Jump(join));
        }
        self.cur = join as usize;
        Ok(slot_get(result))
    }

    /// Linearize `lhs op rhs` with a suspend in `rhs`: store `lhs` into a result
    /// cell and branch to evaluate `rhs` (overwriting it) only when not
    /// short-circuited.
    fn linearize_logical(
        &mut self,
        op: LogicalOp,
        lhs: IrNode,
        rhs: IrNode,
    ) -> anyhow::Result<IrNode> {
        let lhs = self.linearize(lhs)?;
        let result = self.fresh_slot();
        self.push(IrStmt::Expr(slot_set(result, lhs)))?;
        let rhs_b = self.new_block();
        let join = self.new_block();
        // The rhs runs when `&&`'s lhs is truthy, `||`'s is falsy, or
        // `??`'s is nullish.
        let (cond, then_block, else_block) = match op {
            LogicalOp::And => (slot_get(result), rhs_b, join),
            LogicalOp::Or => (slot_get(result), join, rhs_b),
            LogicalOp::Nullish => {
                let is = |value| IrNode::Binary {
                    op: BinOp::Eq,
                    lhs: Box::new(slot_get(result)),
                    rhs: Box::new(value),
                };
                let nullish = IrNode::Logical {
                    op: LogicalOp::Or,
                    lhs: Box::new(is(IrNode::Null)),
                    rhs: Box::new(is(IrNode::Undefined)),
                };
                (nullish, rhs_b, join)
            }
        };
        self.terminate(GenTerm::Branch {
            cond,
            then_block,
            else_block,
        });
        self.cur = rhs_b as usize;
        let value = self.linearize(rhs)?;
        self.push(IrStmt::Expr(slot_set(result, value)))?;
        self.terminate(GenTerm::Jump(join));
        self.cur = join as usize;
        Ok(slot_get(result))
    }

    /// Resolve a `break`/`continue` target block: the innermost loop or `switch`
    /// for an unlabeled `break`, the innermost loop for an unlabeled `continue`,
    /// or the loop whose label matches — with that loop's `finally_depth`.
    fn loop_target(&self, label: Option<u32>, is_break: bool) -> anyhow::Result<(u32, usize)> {
        let target = match label {
            None if is_break => self
                .loops
                .iter()
                .rev()
                .find(|l| l.unlabeled)
                .map(|l| (l.break_block, l.finally_depth)),
            None => self
                .loops
                .iter()
                .rev()
                .find_map(|l| l.continue_block.map(|b| (b, l.finally_depth))),
            Some(id) => self
                .loops
                .iter()
                .rev()
                .find(|l| l.label == Some(id))
                .and_then(|l| {
                    let block = if is_break {
                        Some(l.break_block)
                    } else {
                        l.continue_block
                    };
                    block.map(|b| (b, l.finally_depth))
                }),
        };
        target
            .ok_or_else(|| self.unsupported("a `break`/`continue` target is not an enclosing loop"))
    }
}

/// Whether a statement can be emitted verbatim inside a generator block — no
/// `yield`, no `return`, and no `break`/`continue` (which would need to become a
/// CFG jump). A self-contained inner loop with its own local control flow (no
/// escaping jump) qualifies and keeps its ordinary wasm lowering.
fn is_inline(stmt: &IrStmt) -> bool {
    !stmt_contains_yield(stmt)
        && !stmt_contains_return(stmt)
        && !stmt_contains_break_or_continue(stmt)
}

/// Promote to frame cells the raw wasm locals that a CFG-lowered statement may
/// carry across a suspend. In a generator body every source variable is already
/// an env cell, so a raw local declared by a [`IrStmt::Decl`] or written by an
/// [`IrNode::Assign`] is a compiler temporary (a `for-of`/`for-in` iterable,
/// index, length, step result or key snapshot, a destructuring source). Each
/// such local referenced inside a statement that is not emitted inline, or by
/// two top-level statements around one that is not, gets a fresh frame cell (numbered from `next_slot`), and EVERY read and write of it in the
/// whole body is rewritten to that cell, so the inline statements that
/// initialize it write the cell too. Per-node scratch locals (`obj_local`, ...)
/// are never `Decl`/`Assign` targets and stay raw, as does the receiver of an
/// [`IrNode::ThisCall`] or a spread method call (`this_local`), assigned by the
/// callee's evaluation and consumed by the call.
fn promote_raw_locals(stmts: &[IrStmt], next_slot: &mut u32) -> Vec<IrStmt> {
    let mut written = HashSet::new();
    let mut crossing = HashSet::new();
    for stmt in stmts {
        collect_locals(stmt, &mut written, &mut crossing, false);
    }
    // A temporary referenced by two top-level statements with a suspending one
    // between them lives across that suspend even when every statement touching
    // it is inline (a destructuring declaration's source, read after a `yield`
    // in a computed key).
    let mut spans: HashMap<u32, (usize, usize)> = HashMap::new();
    for (i, stmt) in stmts.iter().enumerate() {
        let mut referenced = HashSet::new();
        collect_locals(stmt, &mut HashSet::new(), &mut referenced, true);
        for local in referenced {
            spans.entry(local).or_insert((i, i)).1 = i;
        }
    }
    let suspending: Vec<usize> = (0..stmts.len())
        .filter(|&i| !is_inline(&stmts[i]))
        .collect();
    crossing.extend(spans.into_iter().filter_map(|(local, (first, last))| {
        (first < last && suspending.iter().any(|&i| first < i && i < last)).then_some(local)
    }));
    let mut pinned = HashSet::new();
    for stmt in stmts {
        collect_this_call_locals(stmt, &mut pinned);
    }
    let mut promoted: Vec<u32> = written
        .intersection(&crossing)
        .filter(|local| !pinned.contains(*local))
        .copied()
        .collect();
    promoted.sort_unstable();
    let map: HashMap<u32, u32> = promoted
        .into_iter()
        .map(|local| {
            let slot = *next_slot;
            *next_slot += 1;
            (local, slot)
        })
        .collect();
    let mut stmts = stmts.to_vec();
    if !map.is_empty() {
        for stmt in &mut stmts {
            remap_stmt(stmt, &map);
        }
    }
    stmts
}

/// Record the raw locals `stmt` declares or assigns (into `written`), and every
/// raw local referenced inside a statement that is not inline (into `crossing`;
/// `in_cfg` marks that an enclosing statement already is not).
fn collect_locals(
    stmt: &IrStmt,
    written: &mut HashSet<u32>,
    crossing: &mut HashSet<u32>,
    in_cfg: bool,
) {
    let in_cfg = in_cfg || !is_inline(stmt);
    if let IrStmt::Decl { local, .. } = stmt {
        written.insert(*local);
        if in_cfg {
            crossing.insert(*local);
        }
    }
    stmt.any_node(|node| {
        collect_node_locals(node, written, crossing, in_cfg);
        false
    });
    stmt.any_stmt(|inner| {
        collect_locals(inner, written, crossing, in_cfg);
        false
    });
}

/// The expression half of [`collect_locals`].
fn collect_node_locals(
    node: &IrNode,
    written: &mut HashSet<u32>,
    crossing: &mut HashSet<u32>,
    in_cfg: bool,
) {
    // A statement block's declarations are temporaries like a statement's.
    if let IrNode::Block { stmts, value } = node {
        for stmt in stmts {
            collect_locals(stmt, written, crossing, in_cfg);
        }
        collect_node_locals(value, written, crossing, in_cfg);
        return;
    }
    if let IrNode::Assign { local, .. } = node {
        written.insert(*local);
    }
    if in_cfg
        && let IrNode::Local(local)
        | IrNode::Assign { local, .. }
        | IrNode::IncDec { local, .. }
        | IrNode::ArrayPush { local, .. }
        | IrNode::ArrayPop { local, .. }
        | IrNode::CollectionOp { handle: local, .. }
        | IrNode::DateField { recv: local, .. } = node
    {
        crossing.insert(*local);
    }
    node.any_child(|child| {
        collect_node_locals(child, written, crossing, in_cfg);
        false
    });
}

/// Record the `this_local` of every [`IrNode::ThisCall`] and spread method call
/// in `stmt` (recursively).
fn collect_this_call_locals(stmt: &IrStmt, pinned: &mut HashSet<u32>) {
    fn walk(node: &IrNode, pinned: &mut HashSet<u32>) {
        if let IrNode::ThisCall { this_local, .. }
        | IrNode::CallSpread {
            target: SpreadCallee::Method { this_local, .. },
            ..
        } = node
        {
            pinned.insert(*this_local);
        }
        node.any_child(|child| {
            walk(child, pinned);
            false
        });
    }
    stmt.any_node(|node| {
        walk(node, pinned);
        false
    });
    stmt.any_stmt(|inner| {
        collect_this_call_locals(inner, pinned);
        false
    });
}

/// Rewrite every access of a promoted local in `stmt` (recursively) to its frame
/// cell (see [`promote_raw_locals`]).
fn remap_stmt(stmt: &mut IrStmt, map: &HashMap<u32, u32>) {
    match stmt {
        IrStmt::Decl { local, init } => {
            remap_node(init, map);
            if let Some(&slot) = map.get(local) {
                let init = std::mem::replace(init, IrNode::Undefined);
                *stmt = IrStmt::Expr(slot_set(slot, init));
            }
        }
        IrStmt::Expr(node) | IrStmt::Return(Some(node)) => remap_node(node, map),
        IrStmt::Return(None) | IrStmt::Break(_) | IrStmt::Continue(_) => {}
        IrStmt::If {
            cond,
            then_body,
            else_body,
        } => {
            remap_node(cond, map);
            remap_stmts(then_body, map);
            remap_stmts(else_body, map);
        }
        IrStmt::While {
            cond, body, update, ..
        } => {
            remap_node(cond, map);
            remap_stmts(body, map);
            remap_stmts(update, map);
        }
        IrStmt::Labeled { body, .. } => remap_stmts(body, map),
        IrStmt::Switch { disc, cases, .. } => {
            remap_node(disc, map);
            for case in cases {
                if let Some(test) = &mut case.test {
                    remap_node(test, map);
                }
                remap_stmts(&mut case.body, map);
            }
        }
        IrStmt::Try {
            body,
            catch_body,
            finally_body,
        } => {
            remap_stmts(body, map);
            if let Some(catch_body) = catch_body {
                remap_stmts(catch_body, map);
            }
            if let Some(finally_body) = finally_body {
                remap_stmts(finally_body, map);
            }
        }
    }
}

fn remap_stmts(stmts: &mut [IrStmt], map: &HashMap<u32, u32>) {
    for stmt in stmts {
        remap_stmt(stmt, map);
    }
}

/// The expression half of [`remap_stmt`]: `Local` becomes a cell read, `Assign`
/// a cell write, `++`/`--` the read-modify-write a captured cell uses, and a
/// node reading its receiver from a raw local (an array push/pop, a Map/Set
/// method, a Date field) first reloads that local from the cell.
fn remap_node(node: &mut IrNode, map: &HashMap<u32, u32>) {
    if let IrNode::Block { stmts, value } = node {
        remap_stmts(stmts, map);
        remap_node(value, map);
        return;
    }
    for child in node.children_mut() {
        remap_node(child, map);
    }
    let slot = match node {
        IrNode::Local(local)
        | IrNode::Assign { local, .. }
        | IrNode::IncDec { local, .. }
        | IrNode::ArrayPush { local, .. }
        | IrNode::ArrayPop { local, .. }
        | IrNode::CollectionOp { handle: local, .. }
        | IrNode::DateField { recv: local, .. } => match map.get(local) {
            Some(&slot) => slot,
            None => return,
        },
        _ => return,
    };
    *node = match std::mem::replace(node, IrNode::Undefined) {
        IrNode::Local(_) => slot_get(slot),
        IrNode::Assign { value, .. } => slot_set(slot, *value),
        IrNode::IncDec { inc, prefix, .. } => {
            let store = slot_set(
                slot,
                IrNode::NumericStep {
                    arg: Box::new(IrNode::ConvertCall {
                        op: ConvertOp::ToNumeric,
                        arg: Box::new(slot_get(slot)),
                        radix: None,
                    }),
                    inc,
                },
            );
            if prefix {
                store
            } else {
                IrNode::NumericStep {
                    arg: Box::new(store),
                    inc: !inc,
                }
            }
        }
        // The handle never moves: reload it from the cell into its raw local
        // right before the in-place update.
        IrNode::ArrayPush { local, value } => IrNode::Seq(vec![
            IrNode::Assign {
                local,
                value: Box::new(slot_get(slot)),
            },
            IrNode::ArrayPush { local, value },
        ]),
        IrNode::ArrayPop { local } => IrNode::Seq(vec![
            IrNode::Assign {
                local,
                value: Box::new(slot_get(slot)),
            },
            IrNode::ArrayPop { local },
        ]),
        IrNode::CollectionOp { op, handle, args } => IrNode::Seq(vec![
            IrNode::Assign {
                local: handle,
                value: Box::new(slot_get(slot)),
            },
            IrNode::CollectionOp { op, handle, args },
        ]),
        IrNode::DateField { op, recv } => IrNode::Seq(vec![
            IrNode::Assign {
                local: recv,
                value: Box::new(slot_get(slot)),
            },
            IrNode::DateField { op, recv },
        ]),
        other => other,
    };
}

/// Whether a statement contains a `break`/`continue` anywhere (recursively).
fn stmt_contains_break_or_continue(stmt: &IrStmt) -> bool {
    matches!(stmt, IrStmt::Break(_) | IrStmt::Continue(_))
        || stmt.any_stmt(stmt_contains_break_or_continue)
}

/// Write `value` into frame cell `slot` (a spill cell).
fn slot_set(slot: u32, value: IrNode) -> IrNode {
    IrNode::CellSet {
        cell: Box::new(IrNode::EnvLoad(slot)),
        value: Box::new(value),
    }
}

/// Read frame cell `slot` (a spill cell).
fn slot_get(slot: u32) -> IrNode {
    IrNode::CellGet(Box::new(IrNode::EnvLoad(slot)))
}

/// Whether a statement contains a `yield` anywhere (recursively).
fn stmt_contains_yield(stmt: &IrStmt) -> bool {
    stmt.any_node(node_contains_yield) || stmt.any_stmt(stmt_contains_yield)
}

/// Whether a statement contains a `return` anywhere (recursively). A `return`
/// nested inside inline control flow in a generator is an unsupported form
/// (its `done`/state bookkeeping needs the CFG lowering).
fn stmt_contains_return(stmt: &IrStmt) -> bool {
    matches!(stmt, IrStmt::Return(_)) || stmt.any_stmt(stmt_contains_return)
}

/// Whether an expression contains a `yield` anywhere (recursively), through every
/// child position (see [`IrNode::any_child`]).
fn node_contains_yield(node: &IrNode) -> bool {
    matches!(node, IrNode::Yield(_) | IrNode::YieldDelegate { .. })
        || node.any_child(node_contains_yield)
}
