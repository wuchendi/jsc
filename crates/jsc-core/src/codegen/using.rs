//! `using` / `await using` declarations (DESIGN.md §7.10.2): a statement list
//! (or a `for (using x of ..)` iteration) holding one is a **using scope**,
//! lowered to one [`IrStmt::Try`] whose `finally` disposes the resources the
//! scope added, in reverse source order, over a statically unrolled list of
//! hidden bindings (each declaration runs at most once per scope entry):
//!
//! ```text
//! try { BODY } catch (t) { err = t; has_err = true }
//! finally { DISPOSE(n) .. DISPOSE(1); if (needs && !awaited) await undefined; if (has_err) throw err }
//! ```
//!
//! (the `needs` test only in an async scope, one with an `await using`).

#[allow(clippy::wildcard_imports)]
use super::*;

use swc_ecma_ast::UsingDecl;

/// The hidden bindings of one `using` scope.
pub(super) struct UsingScope {
    /// One per declarator, in source order.
    slots: Vec<UsingSlot>,
    /// The next declarator to add (its index in `slots`).
    next: usize,
    /// The error being propagated (`err`).
    err: u32,
    /// Whether `err` holds one (`has_err`).
    has_err: u32,
    /// `needs` / `awaited` (`needsAwait` / `hasAwaited`) of an async scope.
    awaits: Option<(u32, u32)>,
}

/// The hidden bindings of one declarator.
struct UsingSlot {
    /// The resource value.
    value: u32,
    /// The dispose method (`HOLE` until added; `undefined` for an
    /// `await using` of a nullish value).
    method: u32,
    /// For an `await using`: whether `method` is the `@@dispose` fallback.
    fallback: Option<u32>,
}

/// The `await` flag of every `using` / `await using` declarator directly in
/// `stmts`, in source order (empty when `stmts` is no using scope).
pub(super) fn using_declarators(stmts: &[Stmt]) -> Vec<bool> {
    stmts
        .iter()
        .filter_map(|s| match s {
            Stmt::Decl(Decl::Using(u)) => Some(vec![u.is_await; u.decls.len()]),
            _ => None,
        })
        .flatten()
        .collect()
}

/// `local = value`.
fn assign(local: u32, value: IrNode) -> IrStmt {
    IrStmt::Expr(IrNode::Assign {
        local,
        value: Box::new(value),
    })
}

/// `try { body } catch (t) { on_throw(t) }`, `t` in the fresh local `exc`.
fn try_catch(body: Vec<IrStmt>, exc: u32, on_throw: Vec<IrStmt>) -> IrStmt {
    let mut catch_body = vec![IrStmt::Decl {
        local: exc,
        init: IrNode::ExcValue,
    }];
    catch_body.extend(on_throw);
    IrStmt::Try {
        body,
        catch_body: Some(catch_body),
        finally_body: None,
    }
}

impl LowerCtx<'_> {
    /// Lower a using scope whose declarators have the `await` flags `awaits`
    /// (source order) into `out`: `lower` lowers its body (which adds each
    /// declarator through [`Self::add_resource`]) under the hidden bindings,
    /// then the `try` with the disposal is pushed. Without declarators,
    /// `lower` runs directly into `out`.
    pub(super) fn using_scope(
        &mut self,
        awaits: &[bool],
        out: &mut Vec<IrStmt>,
        lower: impl FnOnce(&mut Self, &mut Vec<IrStmt>) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        if awaits.is_empty() {
            return lower(self, out);
        }
        let mut decl = |this: &mut Self, init: IrNode| {
            let local = this.fresh();
            out.push(IrStmt::Decl { local, init });
            local
        };
        let slots: Vec<UsingSlot> = awaits
            .iter()
            .map(|&is_await| UsingSlot {
                value: decl(self, IrNode::Undefined),
                method: decl(self, IrNode::Hole),
                fallback: is_await.then(|| decl(self, IrNode::Bool(false))),
            })
            .collect();
        let err = decl(self, IrNode::Undefined);
        let has_err = decl(self, IrNode::Bool(false));
        let awaits = awaits.contains(&true).then(|| {
            (
                decl(self, IrNode::Bool(false)),
                decl(self, IrNode::Bool(false)),
            )
        });
        self.using_scopes.push(UsingScope {
            slots,
            next: 0,
            err,
            has_err,
            awaits,
        });
        let mut body = Vec::new();
        let result = lower(self, &mut body);
        let Some(scope) = self.using_scopes.pop() else {
            return Err(anyhow!("unbalanced using scope"));
        };
        result?;
        let exc = self.fresh();
        let catch_body = vec![
            IrStmt::Decl {
                local: exc,
                init: IrNode::ExcValue,
            },
            assign(err, IrNode::Local(exc)),
            assign(has_err, IrNode::Bool(true)),
        ];
        let mut finally_body = Vec::new();
        for slot in scope.slots.iter().rev() {
            let dispose = self.dispose(&scope, slot);
            finally_body.push(IrStmt::If {
                cond: IrNode::IsHole(Box::new(IrNode::Local(slot.method))),
                then_body: Vec::new(),
                else_body: dispose,
            });
        }
        if let Some((needs, awaited)) = scope.awaits {
            finally_body.push(self.await_if_needed(needs, awaited, false));
        }
        finally_body.push(IrStmt::If {
            cond: IrNode::Local(has_err),
            then_body: vec![IrStmt::Expr(IrNode::Throw(Box::new(IrNode::Local(err))))],
            else_body: Vec::new(),
        });
        out.push(IrStmt::Try {
            body,
            catch_body: Some(catch_body),
            finally_body: Some(finally_body),
        });
        Ok(())
    }

    /// `if (needs && !awaited) { await undefined; needs = false }` (the
    /// reset only when `reset`).
    fn await_if_needed(&mut self, needs: u32, awaited: u32, reset: bool) -> IrStmt {
        let mut then_body = vec![IrStmt::Expr(self.lower_await(IrNode::Undefined))];
        if reset {
            then_body.push(assign(needs, IrNode::Bool(false)));
        }
        IrStmt::If {
            cond: IrNode::Logical {
                op: LogicalOp::And,
                lhs: Box::new(IrNode::Local(needs)),
                rhs: Box::new(IrNode::Not(Box::new(IrNode::Local(awaited)))),
            },
            then_body,
            else_body: Vec::new(),
        }
    }

    /// `RECORD(t)` of the thrown value in `exc`: `err = has_err ?
    /// SuppressedError(t, err) : t; has_err = true`.
    fn record(scope: &UsingScope, exc: u32) -> Vec<IrStmt> {
        let wrapped = IrNode::Ternary {
            cond: Box::new(IrNode::Local(scope.has_err)),
            then_branch: Box::new(IrNode::suppressed_error(
                IrNode::Local(exc),
                IrNode::Local(scope.err),
            )),
            else_branch: Box::new(IrNode::Local(exc)),
        };
        vec![
            assign(scope.err, wrapped),
            assign(scope.has_err, IrNode::Bool(true)),
        ]
    }

    /// `Call(method, value)` of a slot, no arguments.
    fn call_disposer(&mut self, slot: &UsingSlot) -> IrNode {
        let this_local = self.fresh();
        IrNode::Seq(vec![
            IrNode::Assign {
                local: this_local,
                value: Box::new(IrNode::Local(slot.value)),
            },
            IrNode::ThisCall {
                callee: Box::new(IrNode::Local(slot.method)),
                args: Vec::new(),
                this_local,
                not_callable: CalleeError::not_a_function(CalleeError::EXPRESSION),
            },
        ])
    }

    /// `DISPOSE(i)` of an added slot (DESIGN.md §7.10.2).
    fn dispose(&mut self, scope: &UsingScope, slot: &UsingSlot) -> Vec<IrStmt> {
        let exc = self.fresh();
        let call = self.call_disposer(slot);
        let Some(fallback) = slot.fallback else {
            // `using`: an async scope first settles a pending `needs`.
            let mut stmts = Vec::new();
            if let Some((needs, awaited)) = scope.awaits {
                stmts.push(self.await_if_needed(needs, awaited, true));
            }
            stmts.push(try_catch(
                vec![IrStmt::Expr(call)],
                exc,
                Self::record(scope, exc),
            ));
            return stmts;
        };
        let Some((needs, awaited)) = scope.awaits else {
            return Vec::new();
        };
        let is_undefined = IrNode::Binary {
            op: BinOp::Eq,
            lhs: Box::new(IrNode::Local(slot.method)),
            rhs: Box::new(IrNode::Undefined),
        };
        // The `@@dispose` fallback: the call's result is discarded, one
        // `await undefined` follows, then a throw is recorded.
        let threw = self.fresh();
        let mut fallback_body = vec![
            IrStmt::Decl {
                local: threw,
                init: IrNode::Bool(false),
            },
            try_catch(
                vec![IrStmt::Expr(call.clone())],
                exc,
                vec![assign(threw, IrNode::Bool(true))],
            ),
            IrStmt::Expr(self.lower_await(IrNode::Undefined)),
            assign(awaited, IrNode::Bool(true)),
        ];
        fallback_body.push(IrStmt::If {
            cond: IrNode::Local(threw),
            then_body: Self::record(scope, exc),
            else_body: Vec::new(),
        });
        // `@@asyncDispose`: its result awaited; a throw or a rejection is
        // recorded.
        let result = self.fresh();
        let async_body = vec![try_catch(
            vec![
                IrStmt::Decl {
                    local: result,
                    init: call,
                },
                assign(awaited, IrNode::Bool(true)),
                IrStmt::Expr(self.lower_await(IrNode::Local(result))),
            ],
            exc,
            Self::record(scope, exc),
        )];
        vec![IrStmt::If {
            cond: is_undefined,
            then_body: vec![assign(needs, IrNode::Bool(true))],
            else_body: vec![IrStmt::If {
                cond: IrNode::Local(fallback),
                then_body: fallback_body,
                else_body: async_body,
            }],
        }]
    }

    /// `AddDisposableResource` of the innermost scope's next declarator
    /// (DESIGN.md §7.10.2): `init` is stored into the slot's value, `bind`
    /// binds the declared name to it, then its dispose method is looked up
    /// (`await` selects the `await using` lookups). A throw leaves the method
    /// unchanged.
    pub(super) fn add_resource(
        &mut self,
        init: IrNode,
        is_await: bool,
        bind: impl FnOnce(&mut Self, IrNode, &mut Vec<IrStmt>) -> anyhow::Result<()>,
        out: &mut Vec<IrStmt>,
    ) -> anyhow::Result<()> {
        let Some(scope) = self.using_scopes.last_mut() else {
            return Err(anyhow!("`using` declaration outside a using scope"));
        };
        let Some(slot) = scope.slots.get(scope.next) else {
            return Err(anyhow!("`using` declarator past its scope's slots"));
        };
        let (value, method, fallback) = (slot.value, slot.method, slot.fallback);
        scope.next += 1;
        out.push(IrStmt::Decl { local: value, init });
        bind(self, IrNode::Local(value), out)?;
        let lookup = |lookup| IrNode::DisposeMethod {
            value: Box::new(IrNode::Local(value)),
            lookup,
        };
        let nullish = IrNode::Binary {
            op: BinOp::LooseEq,
            lhs: Box::new(IrNode::Local(value)),
            rhs: Box::new(IrNode::Null),
        };
        let add = match (is_await, fallback) {
            (true, Some(fallback)) => IrStmt::If {
                cond: nullish,
                then_body: vec![assign(method, IrNode::Undefined)],
                else_body: vec![
                    assign(method, lookup(DisposeLookup::Async)),
                    IrStmt::If {
                        cond: IrNode::Binary {
                            op: BinOp::Eq,
                            lhs: Box::new(IrNode::Local(method)),
                            rhs: Box::new(IrNode::Undefined),
                        },
                        then_body: vec![
                            assign(method, lookup(DisposeLookup::AsyncFallback)),
                            assign(fallback, IrNode::Bool(true)),
                        ],
                        else_body: Vec::new(),
                    },
                ],
            },
            _ => IrStmt::If {
                cond: nullish,
                then_body: Vec::new(),
                else_body: vec![assign(method, lookup(DisposeLookup::Sync))],
            },
        };
        out.push(add);
        Ok(())
    }

    /// Lower a `using` / `await using` declaration of a statement list
    /// (a using scope): each declarator's initializer (`NamedEvaluation` of
    /// an anonymous function), its immutable binding, then its resource.
    pub(super) fn lower_using_decl(
        &mut self,
        decl: &UsingDecl,
        out: &mut Vec<IrStmt>,
    ) -> anyhow::Result<()> {
        for declarator in &decl.decls {
            let (Some(init), Pat::Ident(ident)) = (declarator.init.as_deref(), &declarator.name)
            else {
                return Err(CompileError::spanned(
                    declarator.span(),
                    "a `using` declaration binds one identifier with an initializer",
                )
                .into());
            };
            let init = self.lower_named_expr(init, &JsStr::from(ident.id.sym.as_ref()))?;
            let name = &declarator.name;
            self.add_resource(
                init,
                decl.is_await,
                |this, value, out| this.lower_binding_pattern(name, value, false, out),
                out,
            )?;
        }
        Ok(())
    }
}
