#[allow(clippy::wildcard_imports)]
use super::*;

use swc_common::{Span, Spanned};

use crate::error::CompileError;
use crate::ir::KEY_SECOND;

impl LowerCtx<'_> {
    /// The `await` of the already lowered `arg` in the current body (see
    /// `Expr::Await` in [`Self::lower_expr`]).
    pub(super) fn lower_await(&mut self, arg: IrNode) -> IrNode {
        if self.frame().machine == Some(Machine::AsyncGenerator) {
            generator::await_suspend(arg)
        } else if self.async_body {
            IrNode::Yield(Box::new(arg))
        } else {
            IrNode::Await(Box::new(arg))
        }
    }

    /// Recursively lower a single [`Expr`] into an [`IrNode`].
    ///
    /// # Errors
    ///
    /// Returns an error for any expression outside the supported numeric subset
    /// (unsupported operators, undeclared identifiers, calls, and so on).
    #[allow(clippy::too_many_lines)]
    pub(super) fn lower_expr(&mut self, expr: &Expr) -> anyhow::Result<IrNode> {
        match expr {
            Expr::Lit(Lit::Num(n)) => Ok(IrNode::Num(n.value)),
            Expr::Lit(Lit::Str(s)) => Ok(IrNode::Str(lit_str(s))),
            Expr::Lit(Lit::BigInt(b)) => Ok(bigint_literal(&b.value)),
            Expr::Lit(Lit::Regex(r)) => Ok(self.regexp_literal(r)),
            Expr::Lit(Lit::Bool(b)) => Ok(IrNode::Bool(b.value)),
            Expr::Lit(Lit::Null(_)) => Ok(IrNode::Null),
            // A declared local shadows a function of the same name and the
            // global `undefined`; a function name in value position becomes a
            // first-class function value; a bare, otherwise undeclared
            // `undefined` lowers to the `undefined` literal. A captured binding
            // reads through its boxed cell.
            Expr::Ident(ident) => self.lower_ident(ident.sym.as_ref(), ident.span),
            Expr::Paren(p) => self.lower_expr(&p.expr),
            // `a, b, c`: every operand runs left to right; the value is the
            // last one (a plain value, so `(0, o.m)()` has no receiver).
            Expr::Seq(seq) => Ok(IrNode::Seq(
                seq.exprs
                    .iter()
                    .map(|e| self.lower_expr(e))
                    .collect::<anyhow::Result<_>>()?,
            )),
            // An arrow function lifts to a top-level function value.
            Expr::Arrow(arrow) => self.lower_arrow(arrow, &JsStr::default()),
            // A function expression `function (..) { .. }` lifts the same way as
            // an arrow, e.g. a closure factory's `return function(){ .. }`.
            Expr::Fn(fn_expr) => self.lower_fn_expr(fn_expr, &JsStr::default()),
            Expr::Assign(assign) => self.lower_assign(assign),
            Expr::Update(update) => self.lower_update(update),
            Expr::Call(call) => self.lower_call(call),
            // `await p`: at the top level, drive the microtask queue until
            // `p` settles, then yield its value (or unwind its rejection). Inside
            // an `async function` body, the body is compiled as a
            // generator state machine, so `await e` becomes a `yield e` — the host
            // async engine resumes the machine with the awaited settled value.
            // In an async generator, an `await` suspend is marked so its driver
            // awaits the value instead of yielding it.
            Expr::Await(await_expr) => {
                let arg = self.lower_expr(&await_expr.arg)?;
                Ok(self.lower_await(arg))
            }
            // `yield e` / `yield`: lower the operand and wrap it. The
            // generator segmentation pass consumes every `Yield`; one that reaches
            // the backend means an unsupported yield position (rejected there).
            // `yield* e` lowers to an `IrNode::YieldDelegate` the CFG builder
            // expands (see `lower_yield_delegate`).
            // In an async generator `yield e` first awaits `e`.
            Expr::Yield(yield_expr) if yield_expr.delegate => self.lower_yield_delegate(yield_expr),
            Expr::Yield(yield_expr) => {
                let arg = match &yield_expr.arg {
                    Some(arg) => self.lower_expr(arg)?,
                    None => IrNode::Undefined,
                };
                let arg = if self.frame().machine == Some(Machine::AsyncGenerator) {
                    generator::await_suspend(arg)
                } else {
                    arg
                };
                Ok(IrNode::Yield(Box::new(arg)))
            }
            // Optional chaining `a?.b` / `a?.[i]` / `a?.()`: each `?.` link
            // short-circuits the whole chain to `undefined` when its base is
            // null/undefined (P0.4).
            Expr::OptChain(chain) => self.lower_opt_chain(chain, false),
            // `<expr>.length` reads a string's/array's byte length; `<expr>.a`
            // (any other static property) is an object read, lowered to the same
            // `Index` node as `<expr>["a"]`; `<expr>[<idx>]` (computed access)
            // indexes a string/array/object at runtime.
            // `Math.PI` / `Math.E` are constant property READS (no call), not
            // object indexing: `Math` is not a real binding, so when nothing named
            // `Math` is in scope they lower to their `f64` literal.
            Expr::Member(member)
                if math_member_name(member).is_some_and(|n| n == "PI" || n == "E")
                    && self.inline_namespace("Math") =>
            {
                match math_member_name(member) {
                    Some("PI") => Ok(IrNode::Num(std::f64::consts::PI)),
                    Some("E") => Ok(IrNode::Num(std::f64::consts::E)),
                    _ => unreachable!("guard restricts the property to PI/E"),
                }
            }
            Expr::Member(member) => match &member.prop {
                MemberProp::Ident(id) if id.sym.as_ref() == "length" => Ok(IrNode::StrLen(
                    Box::new(nullish_check(self.lower_expr(&member.obj)?, "length")),
                )),
                // `obj.size`: a guarded `Map`/`Set` header read (DESIGN.md §6.4).
                MemberProp::Ident(id) if id.sym.as_ref() == "size" => Ok(IrNode::SizeRead {
                    sealed: self.shared.globals.intrinsics_sealed(),
                    obj: Box::new(self.lower_expr(&member.obj)?),
                }),
                // `obj.a` ≡ `obj["a"]`: reuse the runtime `Index` dispatch, with
                // the property name lowered to a heap-string key.
                MemberProp::Ident(id) => Ok(IrNode::Index {
                    obj: Box::new(self.lower_expr(&member.obj)?),
                    index: Box::new(IrNode::Str(id.sym.as_ref().into())),
                }),
                MemberProp::Computed(c) => Ok(IrNode::Index {
                    obj: Box::new(self.lower_expr(&member.obj)?),
                    index: Box::new(self.lower_expr(&c.expr)?),
                }),
                MemberProp::PrivateName(p) => {
                    let obj = self.lower_expr(&member.obj)?;
                    self.lower_private_get(obj, p)
                }
            },
            // An array literal `[e0, e1, ..]` lowers to a heap array.
            Expr::Array(arr) => self.lower_array(arr),
            // An object literal `{a: e0, ..}` lowers to a heap object.
            Expr::Object(obj) => self.lower_object(obj),
            // `new Error(msg)` / `new TypeError(msg)` / `new RangeError(msg)`
            // lower to a plain heap object `{ name, message }`.
            Expr::New(new_expr) => self.lower_new(new_expr),
            Expr::Cond(cond) => Ok(IrNode::Ternary {
                cond: Box::new(self.lower_expr(&cond.test)?),
                then_branch: Box::new(self.lower_expr(&cond.cons)?),
                else_branch: Box::new(self.lower_expr(&cond.alt)?),
            }),
            // `&&`/`||`/`??` are short-circuit logical operators (swc models them
            // as `BinaryOp`s); the rest are the eager arithmetic/comparison
            // binaries.
            // Exponentiation `a ** b` lowers to the same power op as `Math.pow(a, b)`
            // (swc parses `**` right-associative, so `2 ** 3 ** 2` is already
            // `2 ** (3 ** 2)`; the AST is lowered as given).
            Expr::Bin(b) if matches!(b.op, BinaryOp::Exp) => Ok(IrNode::Binary {
                op: BinOp::Exp,
                lhs: Box::new(self.lower_expr(&b.left)?),
                rhs: Box::new(self.lower_expr(&b.right)?),
            }),
            // `key in obj`: an own-key membership test, lowered to a runtime
            // key-table scan. `left` is the property key, `right` the object.
            // `#x in obj` tests the private name (DESIGN.md §7.6).
            Expr::Bin(b) if matches!(b.op, BinaryOp::In) => match &*b.left {
                Expr::PrivateName(p) => {
                    let target = self.private_ref(p)?;
                    Ok(target.has(self.lower_expr(&b.right)?))
                }
                left => Ok(IrNode::ObjectHas {
                    key: Box::new(self.lower_expr(left)?),
                    obj: Box::new(self.lower_expr(&b.right)?),
                }),
            },
            // `x instanceof RHS` (DESIGN.md §7.6): any right-hand side expression.
            Expr::Bin(b) if matches!(b.op, BinaryOp::InstanceOf) => {
                self.lower_instanceof(&b.left, &b.right)
            }
            Expr::Bin(b) => match map_logical_op(b.op) {
                Some(op) => Ok(IrNode::Logical {
                    op,
                    lhs: Box::new(self.lower_expr(&b.left)?),
                    rhs: Box::new(self.lower_expr(&b.right)?),
                }),
                None => Ok(IrNode::Binary {
                    op: map_binary_op(b.op, b.span())?,
                    lhs: Box::new(self.lower_expr(&b.left)?),
                    rhs: Box::new(self.lower_expr(&b.right)?),
                }),
            },
            Expr::Unary(u) => match u.op {
                // Unary minus is constant-folded when the operand lowers to a
                // literal (`-5` becomes `Num(-5.0)`, `-1n` a negative BigInt
                // literal, `-0n` is `0n`); otherwise it is an
                // [`IrNode::Negate`] (`ToNumeric`, then `-0 - x` for a number,
                // the negated value for a `BigInt`).
                UnaryOp::Minus => {
                    let operand = self.lower_expr(&u.arg)?;
                    match operand {
                        IrNode::Num(v) => Ok(IrNode::Num(-v)),
                        IrNode::BigInt { neg, limbs } => Ok(IrNode::BigInt {
                            neg: !neg && !limbs.is_empty(),
                            limbs,
                        }),
                        other => Ok(IrNode::Negate(Box::new(other))),
                    }
                }
                // Unary plus is ToNumber (the same conversion as `Number(x)`),
                // a no-op on a numeric literal.
                UnaryOp::Plus => match self.lower_expr(&u.arg)? {
                    num @ IrNode::Num(_) => Ok(num),
                    other => Ok(IrNode::ConvertCall {
                        op: ConvertOp::ToNumber,
                        arg: Box::new(other),
                        radix: None,
                    }),
                },
                // `typeof operand` inspects the operand's runtime type.
                // `typeof x` of an unresolvable `x` reads `undefined` instead
                // of throwing.
                UnaryOp::TypeOf => Ok(IrNode::TypeOf(Box::new(match self.lower_expr(&u.arg)? {
                    IrNode::GlobalGet { global, .. } if matches!(*u.arg, Expr::Ident(_)) => {
                        IrNode::GlobalGet {
                            global,
                            typeof_operand: true,
                        }
                    }
                    operand => operand,
                }))),
                // `~operand`: `ToNumeric`, then `ToInt32(x) ^ -1` for a number,
                // `-x - 1n` for a `BigInt` ([`IrNode::BitNot`]).
                UnaryOp::Tilde => Ok(IrNode::BitNot(Box::new(self.lower_expr(&u.arg)?))),
                // `!operand` is logical NOT: boolean inverse of truthiness.
                UnaryOp::Bang => Ok(IrNode::Not(Box::new(self.lower_expr(&u.arg)?))),
                // `delete obj.k` / `delete obj[k]` removes an own property and
                // yields `true` (parentheses are transparent). `delete x` of an
                // identifier is an early SyntaxError in strict code; `delete
                // super.x` reads `this` and evaluates the key, then throws a
                // `ReferenceError`; `delete o?.x` yields `true` without
                // deleting when the chain short-circuits; any other
                // non-reference operand is evaluated and yields `true`.
                UnaryOp::Delete => match strip_parens(&u.arg) {
                    Expr::Ident(ident) => Err(CompileError::spanned(
                        ident.span,
                        "Delete of an unqualified identifier in strict mode.",
                    )
                    .into()),
                    Expr::SuperProp(super_prop) => {
                        if self.current_super.is_none() {
                            return Err(CompileError::spanned(
                                super_prop.span,
                                "`super` is only valid inside a class",
                            )
                            .into());
                        }
                        let this = self.super_this(super_prop.span)?;
                        let key = self.lower_super_key(super_prop)?;
                        Ok(IrNode::Seq(vec![
                            this,
                            key,
                            IrNode::Throw(Box::new(reference_error(
                                "Unsupported reference to 'super'",
                            ))),
                        ]))
                    }
                    Expr::OptChain(chain) if matches!(*chain.base, OptChainBase::Member(_)) => {
                        let chain = self.lower_opt_chain(chain, true)?;
                        Ok(IrNode::Seq(vec![chain, IrNode::Bool(true)]))
                    }
                    Expr::Member(member) => {
                        let obj = self.lower_expr(&member.obj)?;
                        let key = match &member.prop {
                            MemberProp::Ident(id) => IrNode::Str(id.sym.as_ref().into()),
                            MemberProp::Computed(c) => self.lower_expr(&c.expr)?,
                            MemberProp::PrivateName(_) => {
                                return Err(CompileError::spanned(
                                    member.span(),
                                    "private fields cannot be deleted",
                                )
                                .into());
                            }
                        };
                        Ok(IrNode::ObjectDelete {
                            obj: Box::new(obj),
                            key: Box::new(key),
                        })
                    }
                    other => Ok(IrNode::Seq(vec![
                        self.lower_expr(other)?,
                        IrNode::Bool(true),
                    ])),
                },
                // `void operand` evaluates the operand for its effects and
                // yields `undefined`; a literal operand folds away.
                UnaryOp::Void => Ok(match self.lower_expr(&u.arg)? {
                    IrNode::Num(_)
                    | IrNode::Str(_)
                    | IrNode::Bool(_)
                    | IrNode::Null
                    | IrNode::Undefined => IrNode::Undefined,
                    operand => IrNode::Seq(vec![operand, IrNode::Undefined]),
                }),
            },
            // A template literal `` `a${x}b` `` folds into left-associated `+`
            // concatenations, reusing the string-coercion path.
            Expr::Tpl(tpl) => self.lower_tpl(tpl),
            Expr::TaggedTpl(tagged) => self.lower_tagged_tpl(tagged),
            // `this` reads the current function's snapshotted `this` slot,
            // allocated on first use; outside any function (the top-level `main`
            // frame) there is no `this` binding, so it stays unsupported. Inside a
            // `static` field initializer `this` is the class itself; inside a
            // derived constructor it is in the TDZ until `super(..)`.
            Expr::This(_) => {
                if let Some((frame, id)) = self.static_init
                    && self.only_arrows_above(frame)
                {
                    return Ok(self.read_hidden(frame, id));
                }
                if let Some(fi) = self.derived_frame() {
                    return Ok(self.derived_this(fi));
                }
                if let Some(this) = self.lexical_this() {
                    return Ok(this);
                }
                if let Some(this) = self.generator_this() {
                    return Ok(this);
                }
                // Only the top-level `main` frame binds no `this`: there it is
                // the global object.
                Ok(match self.ensure_this_local() {
                    Some(local) => IrNode::Local(local),
                    None => IrNode::Intrinsic(GlobalIntrinsic::Global),
                })
            }
            Expr::SuperProp(super_prop) => {
                let read = self.lower_super_prop(super_prop)?;
                Ok(read)
            }
            // A class expression; an anonymous one has the empty name here
            // (`lower_named_expr` names it after its binding).
            Expr::Class(class_expr) => match &class_expr.ident {
                Some(id) => {
                    self.lower_class(&class_expr.class, &JsStr::from(id.sym.as_ref()), true, None)
                }
                None => self.lower_class(&class_expr.class, &JsStr::default(), false, None),
            },
            // `new.target`: the enclosing non-arrow function's snapshot; outside
            // any function it is a SyntaxError.
            Expr::MetaProp(meta) if meta.kind == swc_ecma_ast::MetaPropKind::NewTarget => {
                // An escaped spelling (`new.t\u0061rget`) is longer than the
                // 10-byte keyword form and is a SyntaxError.
                if meta.span.hi.0 - meta.span.lo.0 != 10 {
                    return Err(CompileError::spanned(
                        meta.span,
                        "keywords in `new.target` cannot contain escapes",
                    )
                    .into());
                }
                self.resolve_new_target().ok_or_else(|| {
                    CompileError::spanned(meta.span, "`new.target` is only valid inside a function")
                        .into()
                })
            }
            other => Err(CompileError::spanned(other.span(), unsupported_expr_msg(other)).into()),
        }
    }

    /// Lower a template literal into left-folded `BinOp::Add` concatenations
    /// of the quasis and each substitution's `ToString` (`String(x)`, so an
    /// object's `toString` is preferred over its `valueOf`).
    ///
    /// A template always has exactly one more quasi than expr, interleaved in
    /// source order. Seeding with the first quasi (an `IrNode::Str`, possibly
    /// empty) keeps the whole result a string even with no interpolation
    /// (`` `abc` `` => `"abc"`) and when the sole interpolation coerces a
    /// non-string (`` `${5}` `` => `"5"`).
    fn lower_tpl(&mut self, tpl: &swc_ecma_ast::Tpl) -> anyhow::Result<IrNode> {
        let cooked = |q: &swc_ecma_ast::TplElement| {
            q.cooked
                .as_ref()
                .map_or_else(JsStr::default, |c| c.to_ill_formed_utf16().collect())
        };
        let mut acc = IrNode::Str(cooked(&tpl.quasis[0]));
        for (expr, quasi) in tpl.exprs.iter().zip(tpl.quasis.iter().skip(1)) {
            // A substitution is `ToString`ed (hint string), not `+`'s
            // hint default.
            acc = IrNode::Binary {
                op: BinOp::Add,
                lhs: Box::new(acc),
                rhs: Box::new(IrNode::ConvertCall {
                    op: ConvertOp::ToString,
                    arg: Box::new(self.lower_expr(expr)?),
                    radix: None,
                }),
            };
            acc = IrNode::Binary {
                op: BinOp::Add,
                lhs: Box::new(acc),
                rhs: Box::new(IrNode::Str(cooked(quasi))),
            };
        }
        Ok(acc)
    }

    /// Lower an optional-chaining expression `a?.b` / `a?.[i]` / `a?.()` (and any
    /// non-optional continuation links such as the `.c` in `a?.b.c`, which swc
    /// wraps in the same [`OptChainExpr`] tree).
    ///
    /// The chain is flattened into its root base expression plus an ordered list
    /// of member/index/call links (base-to-outer). A `?.` link short-circuits the
    /// WHOLE remaining chain to `undefined` when its base is `null`/`undefined`:
    /// the base is evaluated once into a fresh temp, tested for nullishness, and
    /// the tail (every following link) sits in the `else` arm of a [`IrNode::Ternary`]
    /// so it is skipped on the short-circuit path. A non-optional link is applied
    /// directly to the running value with no guard.
    ///
    /// With `delete`, the last link (a member) deletes its property instead of
    /// reading it (`delete o?.a.b`), so a short-circuit skips the deletion.
    fn lower_opt_chain(&mut self, chain: &OptChainExpr, delete: bool) -> anyhow::Result<IrNode> {
        let mut links = Vec::new();
        let root = collect_chain_links(chain, &mut links);
        if delete && let Some(ChainLink::Member { prop, optional }) = links.pop() {
            links.push(ChainLink::Delete {
                prop,
                optional,
                span: chain.span,
            });
        }
        // `o.m?.(..)`: the callee `o.m` is a plain member expression; split it
        // into its base and a member link so the call binds `this = o`.
        if let (Expr::Member(member), Some(ChainLink::Call { .. })) = (root, links.first()) {
            links.insert(
                0,
                ChainLink::Member {
                    prop: &member.prop,
                    optional: false,
                },
            );
            let base = self.lower_expr(&member.obj)?;
            return self.build_chain(base, &links);
        }
        // `super.m?.(..)`: the call binds the current `this`, like `super.m(..)`.
        if let (Expr::SuperProp(super_prop), Some((ChainLink::Call { args, optional }, rest))) =
            (root, links.split_first())
        {
            let (method, this_local) = self.super_method(super_prop)?;
            let args = self.lower_call_args(args)?;
            let callee = self.fresh();
            let call = this_call(
                IrNode::Local(callee),
                args,
                this_local,
                not_a_function(None),
            );
            let tail = self.build_chain(call, rest)?;
            if *optional {
                return Ok(nullish_short_circuit(callee, method, tail));
            }
            return Ok(IrNode::Seq(vec![
                IrNode::Assign {
                    local: callee,
                    value: Box::new(method),
                },
                tail,
            ]));
        }
        let base = self.lower_expr(root)?;
        self.build_chain(base, &links)
    }

    /// Fold the flattened chain `links` onto the running `value`, threading each
    /// optional link's short-circuit through the `else` arm of a `Ternary` (see
    /// [`Self::lower_opt_chain`]).
    fn build_chain(&mut self, value: IrNode, links: &[ChainLink<'_>]) -> anyhow::Result<IrNode> {
        let Some((link, rest)) = links.split_first() else {
            return Ok(value);
        };
        let optional = match link {
            ChainLink::Member { optional, .. }
            | ChainLink::Call { optional, .. }
            | ChainLink::Delete { optional, .. } => *optional,
        };
        if optional {
            // Evaluate the base once into `temp`, then continue the tail through a
            // read of `temp` so the base's side effects run exactly once.
            let temp = self.fresh();
            let tail = self.build_link(IrNode::Local(temp), link, rest)?;
            Ok(nullish_short_circuit(temp, value, tail))
        } else {
            self.build_link(value, link, rest)
        }
    }

    /// Apply `link` to `obj` and fold the remaining `rest` of the chain. A member
    /// link directly followed by a call link is a method call binding `this =
    /// obj` (like `obj.m(..)`); an optional call `obj.m?.(..)` evaluates
    /// `obj.m` once and short-circuits the rest of the chain when it is nullish.
    fn build_link(
        &mut self,
        obj: IrNode,
        link: &ChainLink<'_>,
        rest: &[ChainLink<'_>],
    ) -> anyhow::Result<IrNode> {
        let (ChainLink::Member { prop, .. }, Some((ChainLink::Call { args, optional }, after))) =
            (link, rest.split_first())
        else {
            let applied = self.apply_link(obj, link)?;
            return self.build_chain(applied, rest);
        };
        let args = self.lower_call_args(args)?;
        if *optional {
            let this_local = self.fresh();
            let method = self.apply_link(
                IrNode::Assign {
                    local: this_local,
                    value: Box::new(obj),
                },
                link,
            )?;
            let callee = self.fresh();
            let call = this_call(
                IrNode::Local(callee),
                args,
                this_local,
                not_a_function(None),
            );
            let tail = self.build_chain(call, after)?;
            return Ok(nullish_short_circuit(callee, method, tail));
        }
        let args = match args {
            CallArgs::List(args) => args,
            CallArgs::Spread(args) => {
                let call = self.spread_method_call(obj, prop, args, not_a_function(None))?;
                return self.build_chain(call, after);
            }
        };
        let key = match prop {
            MemberProp::Ident(id) => IrNode::Str(id.sym.as_ref().into()),
            MemberProp::Computed(c) => self.lower_expr(&c.expr)?,
            MemberProp::PrivateName(p) => {
                let call = self.lower_private_call(obj, p, args, None)?;
                return self.build_chain(call, after);
            }
        };
        let obj_local = self.fresh();
        let call = IrNode::MethodCallUser {
            obj: Box::new(obj),
            key: Box::new(key),
            args,
            obj_local,
            callee_local: self.fresh(),
            not_callable: not_a_function(None),
        };
        self.build_chain(call, after)
    }

    /// Lower a call's arguments: a fixed list, or — with any spread — the
    /// runtime argument array a spread call takes.
    fn lower_call_args(&mut self, args: &[ExprOrSpread]) -> anyhow::Result<CallArgs> {
        if args.iter().any(|arg| arg.spread.is_some()) {
            return Ok(CallArgs::Spread(Box::new(self.lower_spread_args(args)?)));
        }
        let mut lowered = Vec::with_capacity(args.len());
        for arg in args {
            lowered.push(self.lower_expr(&arg.expr)?);
        }
        Ok(CallArgs::List(lowered))
    }

    /// The [`IrNode::ArraySpread`] of a spread call's argument parts, built
    /// left to right.
    fn lower_spread_args(&mut self, args: &[ExprOrSpread]) -> anyhow::Result<IrNode> {
        let mut parts = Vec::with_capacity(args.len());
        for arg in args {
            let lowered = self.lower_expr(&arg.expr)?;
            parts.push(if arg.spread.is_some() {
                SpreadElem::Spread(lowered)
            } else {
                SpreadElem::Item(lowered)
            });
        }
        Ok(IrNode::ArraySpread(parts))
    }

    /// Apply a single chain link to the running `obj` value: a member/index read
    /// reuses the same `Index`/`StrLen` lowering as an ordinary `obj.k`/`obj[i]`/
    /// `obj.length`; a call becomes an indirect call with `obj` as the callee.
    fn apply_link(&mut self, obj: IrNode, link: &ChainLink<'_>) -> anyhow::Result<IrNode> {
        match link {
            ChainLink::Member { prop, .. } => match prop {
                MemberProp::Ident(id) if id.sym.as_ref() == "length" => {
                    Ok(IrNode::StrLen(Box::new(nullish_check(obj, "length"))))
                }
                MemberProp::Ident(id) => Ok(IrNode::Index {
                    obj: Box::new(obj),
                    index: Box::new(IrNode::Str(id.sym.as_ref().into())),
                }),
                MemberProp::Computed(c) => Ok(IrNode::Index {
                    obj: Box::new(obj),
                    index: Box::new(self.lower_expr(&c.expr)?),
                }),
                MemberProp::PrivateName(p) => self.lower_private_get(obj, p),
            },
            ChainLink::Call { args, .. } => Ok(match self.lower_call_args(args)? {
                CallArgs::List(args) => self.call_indirect(obj, args, not_a_function(None)),
                CallArgs::Spread(args) => IrNode::CallSpread {
                    target: SpreadCallee::Indirect(Box::new(obj), not_a_function(None)),
                    args,
                },
            }),
            ChainLink::Delete { prop, span, .. } => {
                let key = match prop {
                    MemberProp::Ident(id) => IrNode::Str(id.sym.as_ref().into()),
                    MemberProp::Computed(c) => self.lower_expr(&c.expr)?,
                    MemberProp::PrivateName(_) => {
                        return Err(CompileError::spanned(
                            *span,
                            "private fields cannot be deleted",
                        )
                        .into());
                    }
                };
                Ok(IrNode::ObjectDelete {
                    obj: Box::new(obj),
                    key: Box::new(key),
                })
            }
        }
    }

    /// Lower a bare identifier read.
    ///
    /// A declared local shadows a function of the same name and the global
    /// pseudo-bindings; a function name in value position becomes a first-class
    /// function value; the bare `undefined`/`NaN`/`Infinity` globals lower to
    /// their canonical literals (`NaN`/`Infinity` are read-only global number
    /// bindings, sharing the computed-`0/0` value path). A captured binding
    /// reads through its boxed cell.
    pub(super) fn lower_ident(&mut self, name: &str, span: Span) -> anyhow::Result<IrNode> {
        if let Some(resolved) = self.resolve(name) {
            Ok(Self::read_of(resolved.kind))
        } else if let Some(sig) = self.decl_func(name) {
            Ok(IrNode::DeclFunc(sig.index - 1))
        } else {
            match name {
                "undefined" => Ok(IrNode::Undefined),
                "NaN" => Ok(IrNode::Num(f64::NAN)),
                "Infinity" => Ok(IrNode::Num(f64::INFINITY)),
                "arguments" => self
                    .resolve_arguments()
                    .map_err(|msg| CompileError::spanned(span, msg).into()),
                _ => Ok(self.global_read(name)),
            }
        }
    }

    /// Lower `expr` as the value of a binding or property named `name`: an
    /// anonymous function or arrow gets `name` as its `name` (`NamedEvaluation`);
    /// any other expression lowers as usual.
    /// [`Self::lower_named_expr`] under the static property key `key` (spanned
    /// `span`): only an anonymous definition takes the key as its `name`.
    pub(super) fn lower_key_named_expr(
        &mut self,
        expr: &Expr,
        key: &JsStr,
    ) -> anyhow::Result<IrNode> {
        if !is_anonymous_definition(expr) {
            return self.lower_expr(expr);
        }
        self.lower_named_expr(expr, key)
    }

    pub(super) fn lower_named_expr(&mut self, expr: &Expr, name: &JsStr) -> anyhow::Result<IrNode> {
        match expr {
            // A parenthesized (cover) definition is still anonymous.
            Expr::Paren(p) => self.lower_named_expr(&p.expr, name),
            Expr::Arrow(arrow) => self.lower_arrow(arrow, name),
            Expr::Fn(fn_expr) if fn_expr.ident.is_none() => self.lower_fn_expr(fn_expr, name),
            Expr::Class(class_expr) if class_expr.ident.is_none() => {
                self.lower_class(&class_expr.class, name, false, None)
            }
            _ => self.lower_expr(expr),
        }
    }

    /// Lower a function expression to a function value named by its own
    /// identifier, else by `name`. The identifier is bound, read-only, inside
    /// its own body (for self-reference): a cell in a scope of its own, created
    /// before the value and set to it, which the body captures.
    fn lower_fn_expr(
        &mut self,
        fn_expr: &swc_ecma_ast::FnExpr,
        name: &JsStr,
    ) -> anyhow::Result<IrNode> {
        let function = &fn_expr.function;
        let Some(ident) = &fn_expr.ident else {
            return self.lower_function_value(function, name);
        };
        let name = ident.sym.as_ref();
        let id = ident.span.lo.0;
        if !self.shared.captured.contains(&id) {
            return self.lower_function_value(function, &JsStr::from(name));
        }
        self.push_scope();
        let local = self.declare(name, false, id);
        let env_slot = self.env_slot_for_local(local);
        let fresh = env_slot.is_some_and(|slot| self.fresh_env_cell(slot));
        let value = self.lower_function_value(function, &JsStr::from(name));
        self.pop_scope();
        let value = value?;
        // In a generator frame the cell is a pre-created frame cell, or (in a
        // loop body) a fresh one created before the function captures it.
        if let Some(slot) = env_slot {
            let set = IrNode::CellSet {
                cell: Box::new(IrNode::EnvLoad(slot)),
                value: Box::new(value),
            };
            if fresh {
                return Ok(IrNode::Seq(vec![
                    self.env_binding_init(slot, IrNode::Undefined),
                    set,
                ]));
            }
            return Ok(set);
        }
        Ok(IrNode::Seq(vec![
            IrNode::Assign {
                local,
                value: Box::new(IrNode::CellNew(Box::new(IrNode::Undefined))),
            },
            IrNode::CellSet {
                cell: Box::new(IrNode::Local(local)),
                value: Box::new(value),
            },
        ]))
    }

    /// Lower `super(args)` inside a derived class constructor (DESIGN.md §7.6):
    /// `__construct_with(parent, args, new.target)` where `parent` is the
    /// class's CURRENT prototype (`GetSuperConstructor`, read before the
    /// arguments; a non-constructor throws after them) — the parent allocates
    /// `this` with `proto = new.target.prototype` (or returns its own object) —
    /// then bind the result as `this` (a `ReferenceError` when already bound)
    /// and run the class's instance fields on it. Yields `this`.
    fn lower_super_ctor_call(
        &mut self,
        call: &swc_ecma_ast::CallExpr,
        span: Span,
    ) -> anyhow::Result<IrNode> {
        let fi = self.derived_frame();
        let scope = self
            .current_super
            .filter(|scope| fi.is_some() && scope.derived);
        let (Some(fi), Some(scope)) = (fi, scope) else {
            return Err(CompileError::spanned(
                span,
                "`super(..)` is only valid inside a derived class constructor",
            )
            .into());
        };
        let new_target = self.resolve_new_target().unwrap_or(IrNode::Undefined);
        let callee = self.home_object(scope, scope.class_cell);
        let callee = IrNode::SuperBase(Box::new(callee));
        let (args, spread) = self.lower_construct_args(&call.args)?;
        let result = self.fresh();
        let construct = IrNode::Construct {
            callee: Box::new(callee),
            args,
            spread,
            callee_local: self.fresh(),
            this_local: self.fresh(),
            reserve: scope.reserve,
            not_constructor: CalleeError::not_a_constructor("Super constructor"),
            new_target: Some(Box::new(new_target)),
        };
        // The body's top-level `super(..)` statement, when no other call was
        // lowered before it, is the first to run: `this` cannot be bound yet,
        // and is definitely bound from here on.
        let top = fi == self.top();
        let supers = &mut self.frames[fi].supers;
        let top_level = top && supers.top_level == Some(call.span);
        let first = supers.lowered == 0 && top_level;
        supers.lowered += 1;
        let mut seq = vec![IrNode::Assign {
            local: result,
            value: Box::new(construct),
        }];
        if !first {
            let raw = self.derived_this_raw(fi);
            seq.push(guard(
                IrNode::IsHole(Box::new(raw)),
                reference_error("Super constructor may only be called once"),
            ));
        }
        seq.push(self.derived_bind_this(fi, IrNode::Local(result)));
        self.frames[fi].supers.this_bound |= top_level;
        if let Some(fields) = self.lower_field_inits(&IrNode::Local(result))? {
            seq.push(fields);
        }
        seq.push(IrNode::Local(result));
        Ok(IrNode::Seq(seq))
    }

    /// The object `super.x` looks `x` up on (`GetSuperBase`): the home
    /// object's prototype, read at each reference — the home object is the
    /// class's `prototype` for instance members (constructor and instance
    /// field initializers included), the class itself for static ones.
    fn super_home(&mut self, span: Span) -> anyhow::Result<IrNode> {
        let Some(scope) = self.current_super else {
            return Err(CompileError::spanned(span, "`super` is only valid inside a class").into());
        };
        let cell = if scope.is_static {
            scope.class_cell
        } else {
            scope.proto_cell
        };
        Ok(IrNode::SuperBase(Box::new(self.home_object(scope, cell))))
    }

    /// Lower an object-literal accessor half (`prefix` `"get "` / `"set "`)
    /// to its key and its function value named `prefix` + key.
    fn lower_literal_accessor(
        &mut self,
        key: &PropName,
        function: &swc_ecma_ast::Function,
        prefix: &'static str,
    ) -> anyhow::Result<(PropKey, IrNode)> {
        let key = self.lower_prop_key(key)?;
        let (key, named) = self.computed_name_key(key);
        let block = function
            .body
            .as_ref()
            .ok_or_else(|| anyhow!("{}ter requires a body", prefix.trim_end()))?;
        let param_pats: Vec<&Pat> = function.params.iter().map(|p| &p.pat).collect();
        let name = prefixed_name(prefix, &static_key_name(&key));
        let value = self.without_super(|this| {
            this.lower_lifted_function(
                &param_pats,
                BodyKind::Block(&block.stmts),
                &name,
                FnKind::Plain,
            )
        })?;
        Ok((key, self.set_computed_name(value, named, prefix)))
    }

    /// Run `lower` outside any class `super` scope: an object-literal
    /// method's `super` (unsupported) must not resolve to an enclosing
    /// class's home object.
    fn without_super<T>(&mut self, lower: impl FnOnce(&mut Self) -> T) -> T {
        let prev = self.current_super.take();
        let result = lower(self);
        self.current_super = prev;
        result
    }

    /// Read the home object held by the class's hidden cell `cell`, marking
    /// the class as needing its home cells.
    fn home_object(&mut self, scope: SuperScope, cell: u32) -> IrNode {
        if let Some(current) = self.current_super.as_mut() {
            current.used = true;
        }
        IrNode::CellGet(Box::new(self.read_hidden(scope.frame, cell)))
    }

    /// Lower the key of `super.x` / `super[k]`.
    fn lower_super_key(&mut self, super_prop: &SuperPropExpr) -> anyhow::Result<IrNode> {
        Ok(match &super_prop.prop {
            SuperProp::Ident(id) => IrNode::Str(id.sym.as_ref().into()),
            SuperProp::Computed(c) => self.lower_expr(&c.expr)?,
        })
    }

    /// The `this` a `super.x` reference reads first (the class in a static
    /// field initializer; TDZ-checked in a derived constructor; an arrow's is
    /// its enclosing function's, a generator/async method's lives in its frame
    /// cell).
    fn super_this(&mut self, span: Span) -> anyhow::Result<IrNode> {
        if let Some((frame, id)) = self.static_init
            && self.only_arrows_above(frame)
        {
            return Ok(self.read_hidden(frame, id));
        }
        if let Some(fi) = self.derived_frame() {
            return Ok(self.derived_this(fi));
        }
        if let Some(this) = self.lexical_this().or_else(|| self.generator_this()) {
            return Ok(this);
        }
        self.ensure_this_local()
            .map(IrNode::Local)
            .ok_or_else(|| CompileError::spanned(span, "`super` is not available here").into())
    }

    /// The `this`, key and home object prototype of a `super.x` / `super[k]`
    /// reference, lowered in evaluation order.
    fn super_ref(
        &mut self,
        super_prop: &SuperPropExpr,
    ) -> anyhow::Result<(IrNode, IrNode, IrNode)> {
        let this = self.super_this(super_prop.span)?;
        let key = self.lower_super_key(super_prop)?;
        let home = self.super_home(super_prop.span)?;
        Ok((this, key, home))
    }

    /// Lower a `super.x` / `super[k]` read: `[[Get]]` from the home object
    /// prototype (see [`Self::super_home`]) with the current `this` as the
    /// receiver (an [`IrNode::SuperGet`]).
    fn lower_super_prop(&mut self, super_prop: &SuperPropExpr) -> anyhow::Result<IrNode> {
        Ok(super_get(&self.super_ref(super_prop)?))
    }

    /// Lower `super.m(args)`: the method read like [`Self::lower_super_prop`],
    /// called with the CURRENT `this` (an [`IrNode::ThisCall`], or a spread
    /// method call).
    fn lower_super_method_call(
        &mut self,
        super_prop: &SuperPropExpr,
        args: CallArgs,
    ) -> anyhow::Result<IrNode> {
        let (callee, this_local) = self.super_method(super_prop)?;
        let CallArgs::List(args) = args else {
            return Ok(this_call(callee, args, this_local, not_a_function(None)));
        };
        // The method is read before the arguments run (ECMA-262 13.3.7.1).
        let (seq, callee) = self.callee_first(callee, &args);
        Ok(seq_then(
            seq,
            this_call(
                callee,
                CallArgs::List(args),
                this_local,
                not_a_function(None),
            ),
        ))
    }

    /// The method read of a `super.m` call and the local holding the `this`
    /// the call binds.
    fn super_method(&mut self, super_prop: &SuperPropExpr) -> anyhow::Result<(IrNode, u32)> {
        let derived = self.derived_frame().is_some();
        let (this, key, home) = self.super_ref(super_prop)?;
        // Snapshot `this` into a local the call binds (a plain method's own
        // `this` local already is one; a derived constructor's changes at
        // `super(..)`).
        let (prefix, this_local) = match this {
            IrNode::Local(local) if !derived => (None, local),
            this => {
                let local = self.fresh();
                let read = IrNode::Assign {
                    local,
                    value: Box::new(this),
                };
                (Some(read), local)
            }
        };
        let method = IrNode::SuperGet {
            this: Box::new(IrNode::Local(this_local)),
            key: Box::new(key),
            home: Box::new(home),
        };
        let callee = match prefix {
            Some(read) => IrNode::Seq(vec![read, method]),
            None => method,
        };
        Ok((callee, this_local))
    }

    /// Lower an assignment or update of `super.x` / `super[k]`: `[[Set]]` from
    /// the home object prototype with `this` as the receiver (an
    /// [`IrNode::SuperSet`]). `this`, the key and the home are evaluated first,
    /// in that order; a plain `=` converts the key after the right-hand side,
    /// every other form reads the current value through [`IrNode::SuperGet`]
    /// (see [`Self::super_rmw_ref`]) before the right-hand side runs. A
    /// short-circuited logical assignment skips the right-hand side and the
    /// store; a postfix update yields the old numeric value.
    fn lower_super_assign(
        &mut self,
        super_prop: &SuperPropExpr,
        write: SuperWrite<'_>,
    ) -> anyhow::Result<IrNode> {
        if let SuperWrite::Assign(AssignKind::Plain, right) = write {
            let target = self.super_ref(super_prop)?;
            let rhs = self.lower_expr(right)?;
            return Ok(super_set(&target, rhs));
        }
        let (mut stmts, target) = self.super_rmw_ref(super_prop)?;
        let read = super_get(&target);
        let value = match write {
            SuperWrite::Update { inc, prefix } => {
                let old_local = self.fresh();
                stmts.push(IrStmt::Decl {
                    local: old_local,
                    init: IrNode::ConvertCall {
                        op: ConvertOp::ToNumeric,
                        arg: Box::new(read),
                        radix: None,
                    },
                });
                let store = super_set(
                    &target,
                    IrNode::NumericStep {
                        arg: Box::new(IrNode::Local(old_local)),
                        inc,
                    },
                );
                if prefix {
                    store
                } else {
                    stmts.push(IrStmt::Expr(store));
                    IrNode::Local(old_local)
                }
            }
            SuperWrite::Assign(AssignKind::Logical(op), right) => IrNode::Logical {
                op,
                lhs: Box::new(read),
                rhs: Box::new(super_set(&target, self.lower_expr(right)?)),
            },
            SuperWrite::Assign(AssignKind::Binary(op), right) => super_set(
                &target,
                IrNode::Binary {
                    op,
                    lhs: Box::new(read),
                    rhs: Box::new(self.lower_expr(right)?),
                },
            ),
            SuperWrite::Assign(AssignKind::Pow | AssignKind::Plain, right) => super_set(
                &target,
                IrNode::Binary {
                    op: BinOp::Exp,
                    lhs: Box::new(read),
                    rhs: Box::new(self.lower_expr(right)?),
                },
            ),
        };
        Ok(IrNode::Block {
            stmts,
            value: Box::new(value),
        })
    }

    /// The `super` reference of a read-modify-write (compound, logical or
    /// update): `this`, a computed key and the super base evaluated once
    /// into temps (the store uses the base the read did), a `null` base's
    /// `TypeError` (thrown through the read), then the key converted once
    /// (`ToPropertyKey`) — the statements, and the side-effect-free
    /// `(this, key, home)` reading them.
    fn super_rmw_ref(
        &mut self,
        super_prop: &SuperPropExpr,
    ) -> anyhow::Result<(Vec<IrStmt>, (IrNode, IrNode, IrNode))> {
        let (this, key, home) = self.super_ref(super_prop)?;
        let this_local = self.fresh();
        let mut stmts = vec![IrStmt::Decl {
            local: this_local,
            init: this,
        }];
        let this = IrNode::Local(this_local);
        let (key, key_local) = if matches!(super_prop.prop, SuperProp::Computed(_)) {
            let local = self.fresh();
            stmts.push(IrStmt::Decl { local, init: key });
            (IrNode::Local(local), Some(local))
        } else {
            (key, None)
        };
        let home_local = self.fresh();
        stmts.push(IrStmt::Decl {
            local: home_local,
            init: home,
        });
        let home = IrNode::Local(home_local);
        let Some(key_local) = key_local else {
            return Ok((stmts, (this, key, home)));
        };
        let target = (this, key, home);
        stmts.push(IrStmt::Expr(nullish_base_guard(
            &target.2,
            super_get(&target),
        )));
        stmts.push(IrStmt::Expr(IrNode::Assign {
            local: key_local,
            value: Box::new(IrNode::ToPropertyKey(Box::new(IrNode::Local(key_local)))),
        }));
        Ok((stmts, target))
    }

    /// Lower a call expression `callee(args)`. A call to a bare **function name**
    /// keeps the direct-`call` optimization (`IrNode::Call`, arity-checked); a
    /// call to a **variable/parameter** holding a function value, or to any other
    /// computed callee, is an indirect call (`IrNode::CallIndirect`) whose arity
    /// is not checked (the uniform ABI pads/ignores). Spread arguments are out of
    /// scope.
    fn lower_call(&mut self, call: &swc_ecma_ast::CallExpr) -> anyhow::Result<IrNode> {
        // `super(..)` — the parent constructor call inside a derived class (E-series).
        if let Callee::Super(sup) = &call.callee {
            return self.lower_super_ctor_call(call, sup.span);
        }
        let Callee::Expr(callee_expr) = &call.callee else {
            return Err(CompileError::spanned(call.span(), "unsupported call target").into());
        };
        // Parentheses keep the Reference: `(o.m)()` calls with `this = o`
        // (only a non-reference such as `(0, o.m)` drops it).
        let mut callee_expr = callee_expr;
        while let Expr::Paren(p) = callee_expr.as_ref() {
            callee_expr = &p.expr;
        }
        // `super.m(..)` — a parent prototype method call inside a derived class.
        if let Expr::SuperProp(super_prop) = callee_expr.as_ref() {
            let args = self.lower_call_args(&call.args)?;
            return self.lower_super_method_call(super_prop, args);
        }
        // A spread argument `f(...a)` makes the call's argument count only
        // known at runtime, so it takes a dedicated lowering path.
        if call.args.iter().any(|arg| arg.spread.is_some()) {
            return self.lower_spread_call(call, callee_expr);
        }
        // Arguments lower the same way for direct and indirect calls.
        let mut args = Vec::with_capacity(call.args.len());
        for arg in &call.args {
            args.push(self.lower_expr(&arg.expr)?);
        }
        self.lower_call_with(callee_expr, args)
    }

    /// Lower a tagged template `` tag`a${x}b` `` (ECMA-262 13.3.11): a call of
    /// `tag` — with `this` bound for a member tag, as for `tag(..)` — passing
    /// the site's template object and then the substitution values, evaluated
    /// left to right after the tag.
    fn lower_tagged_tpl(&mut self, tagged: &swc_ecma_ast::TaggedTpl) -> anyhow::Result<IrNode> {
        // Parentheses keep the Reference: `(o.f)`x`` binds `this = o`.
        let mut tag = tagged.tag.as_ref();
        while let Expr::Paren(p) = tag {
            tag = &p.expr;
        }
        let mut args = Vec::with_capacity(tagged.tpl.exprs.len() + 1);
        args.push(self.template_object(&tagged.tpl));
        for expr in &tagged.tpl.exprs {
            args.push(self.lower_expr(expr)?);
        }
        if let Expr::SuperProp(super_prop) = tag {
            return self.lower_super_method_call(super_prop, CallArgs::List(args));
        }
        self.lower_call_with(tag, args)
    }

    /// A fresh module cell for one caching site (a tagged template or a
    /// regular expression literal), after the module bindings' cells.
    fn site_cell(&self) -> u32 {
        let site = self.shared.site_cells.get();
        self.shared.site_cells.set(site + 1);
        u32::try_from(self.shared.module_slots.len())
            .unwrap_or(u32::MAX)
            .saturating_add(site)
    }

    /// A regular expression literal (design/regexp.md §3.5): a fresh
    /// `RegExp` per evaluation over the program its site cell caches.
    /// `codegen/early.rs` has already rejected an invalid pattern or flags.
    fn regexp_literal(&self, regex: &swc_ecma_ast::Regex) -> IrNode {
        IrNode::RegExp {
            site: self.site_cell(),
            source: JsStr::from(regex.exp.as_ref()),
            flags: JsStr::from(regex.flags.as_ref()),
        }
    }

    /// The template object of a tagged template site (`GetTemplateObject`):
    /// a frozen array of the cooked strings (`undefined` for an invalid
    /// escape) whose non-writable, non-enumerable, non-configurable `raw` is
    /// the frozen array of the raw strings. It is built on the site's first
    /// evaluation into the site's own module cell, which holds the TDZ hole
    /// until then, so every later evaluation yields the same object.
    fn template_object(&mut self, tpl: &swc_ecma_ast::Tpl) -> IrNode {
        let slot = self.site_cell();
        let cooked = tpl
            .quasis
            .iter()
            .map(|q| {
                q.cooked.as_ref().map_or(IrNode::Undefined, |c| {
                    IrNode::Str(c.to_ill_formed_utf16().collect())
                })
            })
            .collect();
        // The TRV of a line terminator sequence normalizes CR and CRLF to LF.
        let raw = tpl
            .quasis
            .iter()
            .map(|q| {
                let text = q.raw.as_ref().replace("\r\n", "\n").replace('\r', "\n");
                IrNode::Str(JsStr::from(text.as_str()))
            })
            .collect();
        let object = IrNode::Freeze(Box::new(IrNode::DefineProps {
            obj: Box::new(IrNode::Array(cooked)),
            local: self.fresh(),
            entries: vec![(
                PropKey::Fixed("raw".into()),
                IrNode::Freeze(Box::new(IrNode::Array(raw))),
            )],
        }));
        IrNode::Ternary {
            cond: Box::new(IrNode::IsHole(Box::new(IrNode::CellGet(Box::new(
                IrNode::ModuleCell(slot),
            ))))),
            then_branch: Box::new(IrNode::CellSet {
                cell: Box::new(IrNode::ModuleCell(slot)),
                value: Box::new(object),
            }),
            else_branch: Box::new(IrNode::CellGet(Box::new(IrNode::ModuleCell(slot)))),
        }
    }

    /// Lower a call of `callee_expr` (parentheses stripped, not `super.m`)
    /// with the already lowered, spread-free `args` (see [`Self::lower_call`]).
    fn lower_call_with(&mut self, callee_expr: &Expr, args: Vec<IrNode>) -> anyhow::Result<IrNode> {
        // `N.m(..)` on an unshadowed builtin namespace (`Math`, `JSON`,
        // `console`, `Object`, `Promise`, `Date`): the inline code, guarded
        // unless `N` is inline (DESIGN.md §6.4); any other member is an
        // ordinary method call on the namespace object.
        if let Expr::Member(member) = callee_expr
            && let Some((namespace, key)) = self.namespace_member(member)
        {
            return self.lower_namespace_call(namespace, key, member, args);
        }
        // `recv.push(..)` / `recv.trim(..)` / `recv.get(..)` / `recv.then(..)`
        // / `recv.getTime()` / .. name an `%Array.prototype%`,
        // `%String.prototype%`, `%Map.prototype%`, `%Set.prototype%`,
        // `%Promise.prototype%`, `%Date.prototype%` or `%GeneratorPrototype%`
        // builtin: a generic method call with guarded fast paths (DESIGN.md
        // §6.4). A call with more arguments than `K` (never a source call,
        // whose arguments widen `K`) takes the ordinary method call, which
        // passes them all through its spread form.
        if let Expr::Member(member) = callee_expr
            && let MemberProp::Ident(id) = &member.prop
            && args.len() <= self.shared.max_arity
            && (ARRAY_METHODS.contains(&id.sym.as_ref())
                || STRING_METHODS.contains(&id.sym.as_ref())
                || receiver_method(id.sym.as_ref()))
        {
            return self.lower_builtin_method_call(id.sym.as_ref(), member, args);
        }
        // Any remaining member callee `obj.m(args)` / `obj[k](args)` is a USER
        // method call: it reads the function value at the member and binds
        // `this = obj` for the call. This must come after the builtin-method
        // checks above (which return early for the recognized names) so only
        // genuine object methods reach here.
        if let Expr::Member(member) = callee_expr {
            return self.lower_method_call_user(member, args);
        }
        let Expr::Ident(ident) = callee_expr else {
            // A computed callee (e.g. a returned function value) is always an
            // indirect call through the funcref table.
            let callee = self.lower_expr(callee_expr)?;
            return Ok(self.call_indirect(
                callee,
                args,
                not_a_function(source_name(callee_expr).as_deref()),
            ));
        };
        let name = ident.sym.as_ref();
        // A variable/parameter/captured binding holding a function value is called
        // indirectly (its callee is not statically known); a bare function name
        // keeps the direct `call` optimization.
        if let Some(resolved) = self.resolve(name) {
            Ok(self.call_indirect(
                Self::read_of(resolved.kind),
                args,
                CalleeError::not_a_function(name),
            ))
        } else if let Some(sig) = self.decl_func(name) {
            // JS arity semantics: the uniform ABI pads missing arguments with
            // `undefined` (so defaults apply), and surplus arguments are evaluated
            // for their side effects and ignored (or gathered by a rest parameter).
            Ok(IrNode::Call {
                func: sig.index,
                args,
            })
        } else if let Some(kind) = ErrorKind::from_name(name)
            && self.shared.globals.sealed(name)
        {
            // `Error(m)` without `new` constructs too (DESIGN.md §7.7).
            Ok(self.lower_error_construct(kind, args))
        } else if let Some(op) = convert_builtin_op(name)
            && self.shared.globals.sealed(name)
        {
            // A conversion built-in `String/Number/Boolean/parseInt/parseFloat`.
            // Reached only when the name is NOT a binding or a user
            // function (checked above), so a user `let String = ..` / `function
            // String(){}` shadows it, and only while sealed, so a reassigned
            // global is called instead.
            let empty = args.is_empty();
            let (seq, args) = self.fit_inline_args(Some(convert_arity(op)), args);
            Ok(seq_then(seq, convert_call(op, empty, args)))
        } else {
            // A global-object property, read (or thrown on) at run time.
            let callee = self.global_read(name);
            Ok(self.call_indirect(callee, args, CalleeError::not_a_function(name)))
        }
    }

    /// An [`IrNode::CallIndirect`] of `callee` with `args`. JS evaluates the
    /// callee before the arguments (ECMA-262 13.3.6.1) while the call pushes
    /// the arguments first, so a callee is evaluated into a temp first unless
    /// every argument is side-effect free (nothing an argument does can then
    /// observe or change the callee) or the callee is a function literal.
    fn call_indirect(
        &mut self,
        callee: IrNode,
        args: Vec<IrNode>,
        not_callable: CalleeError,
    ) -> IrNode {
        let (seq, callee) = self.callee_first(callee, &args);
        seq_then(
            seq,
            IrNode::CallIndirect {
                callee: Box::new(callee),
                args,
                not_callable,
            },
        )
    }

    /// The statements evaluating `callee` before `args` and the callee read
    /// to call (see [`Self::call_indirect`]).
    fn callee_first(&mut self, callee: IrNode, args: &[IrNode]) -> (Vec<IrNode>, IrNode) {
        if args.iter().all(pure_arg)
            || matches!(callee, IrNode::FuncValue { .. } | IrNode::DeclFunc(_))
        {
            return (Vec::new(), callee);
        }
        let local = self.fresh();
        (
            vec![IrNode::Assign {
                local,
                value: Box::new(callee),
            }],
            IrNode::Local(local),
        )
    }

    /// The `(namespace, key)` of a static member `N.key` on an unshadowed
    /// builtin namespace `N`.
    fn namespace_member<'m>(
        &mut self,
        member: &'m swc_ecma_ast::MemberExpr,
    ) -> Option<(&'m str, &'m str)> {
        let (Expr::Ident(obj), MemberProp::Ident(key)) = (member.obj.as_ref(), &member.prop) else {
            return None;
        };
        let namespace = obj.sym.as_ref();
        (globals::NAMESPACES.contains(&namespace)
            && self.resolve(namespace).is_none()
            && self.decl_func(namespace).is_none())
        .then_some((namespace, key.sym.as_ref()))
    }

    /// Lower `namespace.key(args)` (DESIGN.md §6.4). An inline namespace
    /// keeps exactly the inline code; otherwise the inline code runs behind an
    /// [`IrNode::NamespaceGuard`] over the namespace value. A member without
    /// inline code, and a `JSON` call passing a reviver / replacer / space, is
    /// an ordinary method call (of the builtin, or of whatever the member
    /// holds; an unknown member throws `N.key is not a function` at run time).
    fn lower_namespace_call(
        &mut self,
        namespace: &str,
        key: &str,
        member: &swc_ecma_ast::MemberExpr,
        args: Vec<IrNode>,
    ) -> anyhow::Result<IrNode> {
        // `Promise.resolve` / `reject` construct from `this`: only the
        // inline (never written) `Promise` keeps their `%Promise%` code.
        let inline = self.shared.globals.inline(namespace);
        if !inline_member(namespace, key)
            || (namespace == "JSON" && args.len() > 1)
            || (namespace == "Promise" && !inline)
        {
            return self.lower_method_call_user(member, args);
        }
        let arity = inline_arity(namespace, key);
        if inline {
            let (seq, args) = self.fit_inline_args(arity, args);
            let Some(fast) = inline_call(namespace, key, args) else {
                return Err(anyhow!("{namespace}.{key} has no inline code"));
            };
            return Ok(seq_then(seq, fast));
        }
        let arg_locals: Vec<u32> = args.iter().map(|_| self.fresh()).collect();
        let locals: Vec<IrNode> = arg_locals.iter().map(|&l| IrNode::Local(l)).collect();
        let mut fitted = locals.clone();
        if let Some(n) = arity {
            fitted.resize(n, IrNode::Undefined);
        }
        let (Some(fast), Some(global)) = (
            inline_call(namespace, key, fitted),
            GlobalIntrinsic::from_name(namespace),
        ) else {
            return Err(anyhow!("{namespace}.{key} has no inline code"));
        };
        let obj_local = self.fresh();
        let member_local = self.fresh();
        let slow = IrNode::ThisCall {
            callee: Box::new(IrNode::Local(member_local)),
            args: locals,
            this_local: obj_local,
            not_callable: not_a_function(member_source_name(member).as_deref()),
        };
        Ok(IrNode::NamespaceGuard {
            namespace: global,
            key: key.to_owned(),
            obj: Box::new(self.global_read(namespace)),
            obj_local,
            member_local,
            args,
            arg_locals,
            fast: Box::new(fast),
            slow: Box::new(slow),
        })
    }

    /// Fit the evaluated call arguments `args` of an inline builtin to the
    /// `arity` it reads (`None`: variadic): missing arguments are
    /// `undefined`; with extra arguments, every argument is evaluated in order
    /// first (the kept ones into temps, the extra ones for their side effects
    /// only), returned as the statements to run before the inline code.
    fn fit_inline_args(
        &mut self,
        arity: Option<usize>,
        mut args: Vec<IrNode>,
    ) -> (Vec<IrNode>, Vec<IrNode>) {
        let n = arity.unwrap_or(args.len());
        if args.len() <= n {
            args.resize(n, IrNode::Undefined);
            return (Vec::new(), args);
        }
        let mut seq = Vec::new();
        let mut kept = Vec::with_capacity(n);
        for (i, arg) in args.into_iter().enumerate() {
            let constant = matches!(
                arg,
                IrNode::Num(_)
                    | IrNode::Str(_)
                    | IrNode::Bool(_)
                    | IrNode::Null
                    | IrNode::Undefined
            );
            if i >= n {
                seq.push(arg);
            } else if constant {
                kept.push(arg);
            } else {
                let local = self.fresh();
                seq.push(IrNode::Assign {
                    local,
                    value: Box::new(arg),
                });
                kept.push(IrNode::Local(local));
            }
        }
        (seq, kept)
    }

    /// Lower a call whose argument list contains a spread `f(...a)`. The
    /// argument parts are materialized into a runtime array (an
    /// [`IrNode::ArraySpread`]); the call then spreads that array into the
    /// uniform ABI's fixed `K` positional slots plus the dynamic `argc`.
    ///
    /// An inline `Math.max`/`Math.min` folds the array and an inline
    /// `console.log` prints it; a `parseInt`/`parseFloat` conversion reads its
    /// arguments from it; every other callee (the namespace and constructor
    /// statics included) is called with the spread arguments.
    ///
    /// # Errors
    ///
    /// Returns an error if the callee or any argument expression is outside
    /// the supported subset.
    fn lower_spread_call(
        &mut self,
        call: &swc_ecma_ast::CallExpr,
        callee_expr: &Expr,
    ) -> anyhow::Result<IrNode> {
        let args = Box::new(self.lower_spread_args(&call.args)?);

        if let Expr::Member(member) = callee_expr
            && let Some((namespace, key)) = self.namespace_member(member)
            && self.shared.globals.inline(namespace)
        {
            match (namespace, key) {
                ("Math", "max") => {
                    return Ok(IrNode::MathSpread {
                        op: MathOp::Max,
                        args,
                    });
                }
                ("Math", "min") => {
                    return Ok(IrNode::MathSpread {
                        op: MathOp::Min,
                        args,
                    });
                }
                ("console", "log") => return Ok(IrNode::ConsoleLogSpread { args }),
                _ => {}
            }
        }

        let Expr::Ident(ident) = callee_expr else {
            // A member callee `obj.m(...xs)` is a method call binding `this =
            // obj`: the receiver is stored into a temp, then the method read from
            // it. Any other computed callee is an indirect spread call through the
            // funcref table.
            if let Expr::Member(member) = callee_expr {
                let obj = self.lower_expr(&member.obj)?;
                let not_callable = not_a_function(member_source_name(member).as_deref());
                return self.spread_method_call(obj, &member.prop, args, not_callable);
            }
            return Ok(IrNode::CallSpread {
                target: SpreadCallee::Indirect(
                    Box::new(self.lower_expr(callee_expr)?),
                    not_a_function(source_name(callee_expr).as_deref()),
                ),
                args,
            });
        };
        let name = ident.sym.as_ref();
        if let Some(resolved) = self.resolve(name) {
            // A binding holding a function value: an indirect spread call.
            Ok(IrNode::CallSpread {
                target: SpreadCallee::Indirect(
                    Box::new(Self::read_of(resolved.kind)),
                    CalleeError::not_a_function(name),
                ),
                args,
            })
        } else if let Some(sig) = self.decl_func(name) {
            // A known declaration: a direct spread call. The runtime argument
            // count is unchecked — the uniform ABI pads/truncates to `K` and
            // passes the real count as `argc`.
            Ok(IrNode::CallSpread {
                target: SpreadCallee::Direct(sig.index),
                args,
            })
        } else if let Some(op) = convert_builtin_op(name)
            && is_parse(op)
            && self.shared.globals.sealed(name)
        {
            Ok(self.lower_spread_parse(op, args))
        } else {
            Ok(IrNode::CallSpread {
                target: SpreadCallee::Indirect(
                    Box::new(self.global_read(name)),
                    CalleeError::not_a_function(name),
                ),
                args,
            })
        }
    }

    /// Lower a sealed spread `parseInt(...a)` / `parseFloat(...a)` call over
    /// the argument array `args`: the builtin conversion of its first
    /// elements.
    fn lower_spread_parse(&mut self, op: ConvertOp, args: Box<IrNode>) -> IrNode {
        let array = self.fresh();
        let arg = |i: f64| IrNode::Index {
            obj: Box::new(IrNode::Local(array)),
            index: Box::new(IrNode::Num(i)),
        };
        let read = [0.0, 1.0]
            .into_iter()
            .take(convert_arity(op))
            .map(arg)
            .collect();
        seq_then(
            vec![IrNode::Assign {
                local: array,
                value: args,
            }],
            convert_call(op, false, read),
        )
    }

    /// A spread method call `obj.m(...args)` / `obj[k](...args)` /
    /// `obj.#m(...args)` on the already lowered receiver `obj` (the argument
    /// array already built into `args`): JS order evaluates the receiver,
    /// then the member, then the arguments, and binds `this = obj`.
    fn spread_method_call(
        &mut self,
        obj: IrNode,
        prop: &MemberProp,
        args: Box<IrNode>,
        not_callable: CalleeError,
    ) -> anyhow::Result<IrNode> {
        let this_local = self.fresh();
        let read = match prop {
            MemberProp::Ident(id) => IrNode::Index {
                obj: Box::new(IrNode::Local(this_local)),
                index: Box::new(IrNode::Str(id.sym.as_ref().into())),
            },
            MemberProp::Computed(c) => IrNode::Index {
                obj: Box::new(IrNode::Local(this_local)),
                index: Box::new(self.lower_expr(&c.expr)?),
            },
            MemberProp::PrivateName(p) => self.lower_private_get(IrNode::Local(this_local), p)?,
        };
        let callee = IrNode::Seq(vec![
            IrNode::Assign {
                local: this_local,
                value: Box::new(obj),
            },
            read,
        ]);
        Ok(IrNode::CallSpread {
            target: SpreadCallee::Method {
                callee: Box::new(callee),
                this_local,
                not_callable,
            },
            args,
        })
    }

    /// Lower `recv.<name>(args)` for an `%Array.prototype%` or
    /// `%String.prototype%` method `name` (DESIGN.md §6.4): the receiver
    /// (nullish-guarded unless the generic call can throw that itself) and
    /// then each argument with side effects are evaluated once into temps, then an [`IrNode::ProtoGuard`] runs the
    /// inline fast path for an array receiver whose `name` is provably the
    /// builtin, and otherwise one out-of-line generic method call (routed
    /// straight to the `String.prototype` builtin for a string receiver).
    /// Side-effect-free arguments (literals, locals, function literals) are
    /// used in place by every path.
    fn lower_builtin_method_call(
        &mut self,
        name: &str,
        member: &swc_ecma_ast::MemberExpr,
        args: Vec<IrNode>,
    ) -> anyhow::Result<IrNode> {
        let recv = self.lower_expr(&member.obj)?;
        let pure = args.iter().all(pure_arg);
        let constant_key = literal_key_call(name, &args);
        // A `null`/`undefined` receiver throws on the method lookup, before
        // any argument runs: with side-effect-free arguments the generic call
        // throws it (no path before it reads the receiver as an object); a
        // constant-key `ProtoMethod` (read right after the receiver) guards it
        // itself.
        let recv = if pure || constant_key {
            recv
        } else {
            nullish_check(recv, name)
        };
        // A plain local receiver is read in place unless an argument with
        // side effects (which might reassign it) runs after it.
        let in_place = match recv {
            IrNode::Local(local) if pure => Some(local),
            _ => None,
        };
        let recv_local = in_place.unwrap_or_else(|| self.fresh());
        let mut seq = Vec::new();
        if in_place.is_none() {
            seq.push(IrNode::Assign {
                local: recv_local,
                value: Box::new(recv),
            });
        }
        let mut arg_seq = Vec::new();
        let args: Vec<IrNode> = args
            .into_iter()
            .map(|arg| {
                if pure_arg(&arg) {
                    return arg;
                }
                let local = self.fresh();
                arg_seq.push(IrNode::Assign {
                    local,
                    value: Box::new(arg),
                });
                IrNode::Local(local)
            })
            .collect();
        let recv = || Box::new(IrNode::Local(recv_local));
        let arg = |i: usize| args.get(i).cloned().map(Box::new);
        let hof = |op| IrNode::ArrayHof {
            op,
            array: recv(),
            callback: Box::new(args[0].clone()),
            init: (op == ArrayHofOp::Reduce).then(|| arg(1)).flatten(),
            this_arg: (op != ArrayHofOp::Reduce).then(|| arg(1)).flatten(),
        };
        let method = |op| IrNode::MethodCall {
            op,
            recv: recv(),
            args: args[..args.len().min(1)].to_vec(),
        };
        let array = match (name, args.len()) {
            ("push", 1) => Some(IrNode::ArrayPush {
                local: recv_local,
                value: Box::new(args[0].clone()),
            }),
            ("pop", _) => Some(IrNode::ArrayPop { local: recv_local }),
            ("map", 1..) => Some(hof(ArrayHofOp::Map)),
            ("filter", 1..) => Some(hof(ArrayHofOp::Filter)),
            ("forEach", 1..) => Some(hof(ArrayHofOp::ForEach)),
            ("reduce", 1..) => Some(hof(ArrayHofOp::Reduce)),
            ("indexOf", 0 | 1) => Some(method(MethodOp::IndexOf)),
            ("includes", 0 | 1) => Some(method(MethodOp::Includes)),
            ("join", _) => Some(method(MethodOp::Join)),
            _ => None,
        };
        let mut fast: Vec<(ProtoKind, IrNode)> = array
            .map(|path| (ProtoKind::Array, path))
            .into_iter()
            .collect();
        fast.extend(receiver_fast_paths(name, recv_local, &args));
        let sealed = self.shared.globals.intrinsics_sealed();
        // Arguments with side effects run after the method is read (JS
        // order), so the read happens before them.
        let callee = (!pure).then(|| {
            let local = self.fresh();
            let kinds = fast.iter().map(|(kind, _)| *kind).collect();
            seq.push(IrNode::Assign {
                local,
                value: Box::new(IrNode::ProtoMethod {
                    sealed,
                    recv: recv(),
                    key: name.to_owned(),
                    kinds,
                    constant_key,
                }),
            });
            Box::new(IrNode::Local(local))
        });
        seq.extend(arg_seq);
        seq.push(IrNode::ProtoGuard {
            sealed,
            recv: recv(),
            key: name.to_owned(),
            args,
            fast,
            callee,
            not_callable: method_not_a_function(&member.obj, name),
        });
        Ok(IrNode::Seq(seq))
    }

    /// `obj.#x` on the already lowered receiver `obj` (DESIGN.md §7.6).
    fn lower_private_get(&mut self, obj: IrNode, prop: &PrivateName) -> anyhow::Result<IrNode> {
        Ok(self.private_ref(prop)?.read(obj))
    }

    /// `obj.#x(args)` on the already lowered receiver `obj`: the receiver,
    /// then the private read (throwing before the arguments run), then the
    /// arguments; the call binds `this = obj`. `source` names the callee in
    /// the not-a-function `TypeError`.
    fn lower_private_call(
        &mut self,
        obj: IrNode,
        prop: &PrivateName,
        args: Vec<IrNode>,
        source: Option<&str>,
    ) -> anyhow::Result<IrNode> {
        let this_local = self.fresh();
        let callee = self.fresh();
        let read = self.lower_private_get(IrNode::Local(this_local), prop)?;
        Ok(IrNode::Seq(vec![
            IrNode::Assign {
                local: this_local,
                value: Box::new(obj),
            },
            IrNode::Assign {
                local: callee,
                value: Box::new(read),
            },
            IrNode::ThisCall {
                callee: Box::new(IrNode::Local(callee)),
                args,
                this_local,
                not_callable: not_a_function(source),
            },
        ]))
    }

    /// `obj.#x = v`, `obj.#x op= v`, `obj.#x **= v` and the logical
    /// `obj.#x ??= v` / `||=` / `&&=` (short-circuiting the store): `obj` is
    /// evaluated once, then `v` (after the read, for every compound form).
    fn lower_private_assign(
        &mut self,
        assign: &AssignExpr,
        member: &swc_ecma_ast::MemberExpr,
        prop: &PrivateName,
    ) -> anyhow::Result<IrNode> {
        let obj = self.lower_expr(&member.obj)?;
        let target = self.private_ref(prop)?;
        let rhs = self.lower_expr(&assign.right)?;
        if assign.op == AssignOp::Assign {
            return Ok(target.write(obj, rhs));
        }
        let tmp = self.fresh();
        let get = target.read(IrNode::Local(tmp));
        let set = |value: IrNode| target.write(IrNode::Local(tmp), value);
        let result = if let Some(op) = map_logical_assign_op(assign.op) {
            IrNode::Logical {
                op,
                lhs: Box::new(get),
                rhs: Box::new(set(rhs)),
            }
        } else if assign.op == AssignOp::ExpAssign {
            set(IrNode::Binary {
                op: BinOp::Exp,
                lhs: Box::new(get),
                rhs: Box::new(rhs),
            })
        } else {
            let op = map_assign_op(assign.op, assign.span())?
                .ok_or_else(|| CompileError::spanned(assign.span(), "unsupported assignment"))?;
            set(IrNode::Binary {
                op,
                lhs: Box::new(get),
                rhs: Box::new(rhs),
            })
        };
        Ok(IrNode::Seq(vec![
            IrNode::Assign {
                local: tmp,
                value: Box::new(obj),
            },
            result,
        ]))
    }

    /// `obj.#x++` / `--obj.#x` on the already lowered receiver `obj`: read,
    /// `ToNumeric`, store the step; a postfix update yields the old numeric
    /// value.
    fn lower_private_update(
        &mut self,
        update: &UpdateExpr,
        obj: IrNode,
        prop: &PrivateName,
    ) -> anyhow::Result<IrNode> {
        let target = self.private_ref(prop)?;
        let (tmp, old) = (self.fresh(), self.fresh());
        let read = IrNode::ConvertCall {
            op: ConvertOp::ToNumeric,
            arg: Box::new(target.read(IrNode::Local(tmp))),
            radix: None,
        };
        let store = target.write(
            IrNode::Local(tmp),
            IrNode::NumericStep {
                arg: Box::new(IrNode::Local(old)),
                inc: matches!(update.op, UpdateOp::PlusPlus),
            },
        );
        let mut seq = vec![
            IrNode::Assign {
                local: tmp,
                value: Box::new(obj),
            },
            IrNode::Assign {
                local: old,
                value: Box::new(read),
            },
            store,
        ];
        if !update.prefix {
            seq.push(IrNode::Local(old));
        }
        Ok(IrNode::Seq(seq))
    }

    /// Lower a user method call `obj.m(args)` / `obj[k](args)` into an
    /// [`IrNode::MethodCallUser`] binding `this = obj`. The receiver is
    /// evaluated once into a fresh temp; the callee is the function value at the
    /// member `key`; the `__this` global is set to the receiver just before the
    /// indirect call. A private-name member (`obj.#m`) is
    /// [`Self::lower_private_call`].
    fn lower_method_call_user(
        &mut self,
        member: &swc_ecma_ast::MemberExpr,
        args: Vec<IrNode>,
    ) -> anyhow::Result<IrNode> {
        let key = match &member.prop {
            MemberProp::Ident(id) => IrNode::Str(id.sym.as_ref().into()),
            MemberProp::Computed(c) => self.lower_expr(&c.expr)?,
            MemberProp::PrivateName(p) => {
                let obj = self.lower_expr(&member.obj)?;
                let name = member_source_name(member);
                return self.lower_private_call(obj, p, args, name.as_deref());
            }
        };
        let obj = self.lower_expr(&member.obj)?;
        let obj_local = self.fresh();
        Ok(IrNode::MethodCallUser {
            obj: Box::new(obj),
            key: Box::new(key),
            args,
            obj_local,
            callee_local: self.fresh(),
            not_callable: not_a_function(member_source_name(member).as_deref()),
        })
    }

    /// Lower an assignment `target op= value`. Parentheses around a simple
    /// target are transparent (`(a) = 1`, `((o.x)) += 1`); an identifier target
    /// is a binding write, a member target `obj[k]` / `obj.k` a property store,
    /// and a destructuring pattern a statement block (DESIGN.md §7.3).
    fn lower_assign(&mut self, assign: &AssignExpr) -> anyhow::Result<IrNode> {
        let simple = match &assign.left {
            // A destructuring assignment desugars to statements run in place by
            // an [`IrNode::Block`] whose value is the RHS.
            AssignTarget::Pat(pat) => {
                let mut stmts = Vec::new();
                let temp = self.lower_destructuring_assign(pat, &assign.right, &mut stmts)?;
                return Ok(IrNode::Block {
                    stmts,
                    value: Box::new(IrNode::Local(temp)),
                });
            }
            AssignTarget::Simple(simple) => simple,
        };
        let op = if matches!(assign.op, AssignOp::ExpAssign) {
            AssignKind::Pow
        } else if let Some(logical) = map_logical_assign_op(assign.op) {
            AssignKind::Logical(logical)
        } else {
            match map_assign_op(assign.op, assign.span())? {
                Some(bin) => AssignKind::Binary(bin),
                None => AssignKind::Plain,
            }
        };
        match simple_target(simple, assign.left.span())? {
            // Only an unparenthesized identifier names an anonymous function
            // assigned by `=` or a logical assignment (IsIdentifierRef).
            Target::Ident(ident) => {
                let named = matches!(simple, SimpleAssignTarget::Ident(_))
                    && matches!(op, AssignKind::Plain | AssignKind::Logical(_));
                self.lower_ident_assign(ident, op, &assign.right, named)
            }
            Target::Member(member) => match &member.prop {
                MemberProp::PrivateName(p) => self.lower_private_assign(assign, member, p),
                _ => self.lower_member_assign(member, op, &assign.right),
            },
            Target::SuperProp(super_prop) => {
                self.lower_super_assign(super_prop, SuperWrite::Assign(op, &assign.right))
            }
        }
    }

    /// Lower `x op= rhs` on the binding `ident`. `x op= e` reads the target once
    /// (a side-effect-free local/cell/global read) and combines it with `e`, so
    /// `+=` shares the `+` string/number overload; `x ??= e` / `x ||= e` /
    /// `x &&= e` reuse the short-circuit [`LogicalOp`] around the write
    /// (`x ?? (x = e)`), so neither `e` nor the write runs when it short-circuits.
    /// `named` names an anonymous function `rhs` after the binding.
    fn lower_ident_assign(
        &mut self,
        ident: &Ident,
        op: AssignKind,
        right: &Expr,
        named: bool,
    ) -> anyhow::Result<IrNode> {
        let name = ident.sym.as_ref();
        let resolved = self.resolve_target(name, ident.span())?;
        // Reassigning a `const` binding is rejected. Attach the target
        // identifier's span so the diagnostic renderer can point at it.
        if !resolved.mutable {
            return Err(CompileError::spanned(
                ident.span(),
                format!("cannot assign to constant binding: {name}"),
            )
            .into());
        }
        let rhs = if named {
            self.lower_named_expr(right, &JsStr::from(name))?
        } else {
            self.lower_expr(right)?
        };
        let read = Self::read_of(resolved.kind.clone());
        Ok(match op {
            AssignKind::Plain => Self::write_of(resolved.kind, rhs),
            AssignKind::Binary(op) => Self::write_of(
                resolved.kind,
                IrNode::Binary {
                    op,
                    lhs: Box::new(read),
                    rhs: Box::new(rhs),
                },
            ),
            AssignKind::Pow => Self::write_of(
                resolved.kind,
                IrNode::Binary {
                    op: BinOp::Exp,
                    lhs: Box::new(read),
                    rhs: Box::new(rhs),
                },
            ),
            AssignKind::Logical(op) => IrNode::Logical {
                op,
                lhs: Box::new(read),
                rhs: Box::new(Self::write_of(resolved.kind, rhs)),
            },
        })
    }

    /// Lower `obj[k] op= rhs` / `obj.k op= rhs`. The base is evaluated before
    /// the key; `obj.k` ≡ `obj["k"]` (a heap-string key; `.length` on an array
    /// is the runtime's `length` write). A `**=` or logical assignment stashes
    /// the base and the key (converted once by `ToPropertyKey`) in temps, reads
    /// the member through them (throwing the read `TypeError` on a nullish base
    /// before `rhs` runs) and stores through them, so each side effect runs
    /// once; a short-circuited logical assignment skips both `rhs` and the store
    /// (no setter call).
    fn lower_member_assign(
        &mut self,
        member: &swc_ecma_ast::MemberExpr,
        op: AssignKind,
        right: &Expr,
    ) -> anyhow::Result<IrNode> {
        let obj = self.lower_expr(&member.obj)?;
        let (index, computed) = match &member.prop {
            MemberProp::Computed(c) => (self.lower_expr(&c.expr)?, true),
            MemberProp::Ident(id) => (IrNode::Str(id.sym.as_ref().into()), false),
            MemberProp::PrivateName(_) => {
                return Err(
                    CompileError::spanned(member.span(), "unsupported assignment target").into(),
                );
            }
        };
        let rhs = self.lower_expr(right)?;
        let op = match op {
            // `obj[i] = v` reuses the runtime `IndexSet` type-byte dispatch.
            AssignKind::Plain => {
                return Ok(IrNode::IndexSet {
                    obj: Box::new(obj),
                    index: Box::new(index),
                    value: Box::new(rhs),
                });
            }
            // `obj[i] op= e`: read the current member once, apply `op`, store
            // back. Base and key are stashed in fresh temps so each side effect
            // runs exactly once.
            AssignKind::Binary(op) => {
                let obj_local = self.fresh();
                let idx_local = self.fresh();
                let new_local = self.fresh();
                return Ok(IrNode::IndexOpSet {
                    obj: Box::new(obj),
                    index: Box::new(index),
                    op,
                    rhs: Box::new(rhs),
                    obj_local,
                    idx_local,
                    new_local,
                    kind: OpSetKind::Compound,
                });
            }
            op => op,
        };
        let obj_local = self.fresh();
        let mut stmts = vec![IrStmt::Decl {
            local: obj_local,
            init: obj,
        }];
        let index = if computed {
            let idx_local = self.fresh();
            stmts.push(IrStmt::Decl {
                local: idx_local,
                init: index,
            });
            // A nullish base throws (through the read) before the key converts.
            stmts.push(IrStmt::Expr(nullish_base_guard(
                &IrNode::Local(obj_local),
                IrNode::Index {
                    obj: Box::new(IrNode::Local(obj_local)),
                    index: Box::new(IrNode::Local(idx_local)),
                },
            )));
            stmts.push(IrStmt::Expr(IrNode::Assign {
                local: idx_local,
                value: Box::new(IrNode::ToPropertyKey(Box::new(IrNode::Local(idx_local)))),
            }));
            IrNode::Local(idx_local)
        } else {
            index
        };
        let read = IrNode::Index {
            obj: Box::new(IrNode::Local(obj_local)),
            index: Box::new(index.clone()),
        };
        let store = |value: IrNode| IrNode::IndexSet {
            obj: Box::new(IrNode::Local(obj_local)),
            index: Box::new(index.clone()),
            value: Box::new(value),
        };
        let value = match op {
            AssignKind::Logical(op) => IrNode::Logical {
                op,
                lhs: Box::new(read),
                rhs: Box::new(store(rhs)),
            },
            _ => store(IrNode::Binary {
                op: BinOp::Exp,
                lhs: Box::new(read),
                rhs: Box::new(rhs),
            }),
        };
        Ok(IrNode::Block {
            stmts,
            value: Box::new(value),
        })
    }

    /// Lower an increment/decrement `++x`/`x++`/`--x`/`x--`. The target is an
    /// assignable identifier or a member `o.p` / `o[k]`; the `.prefix` flag
    /// selects the produced value (new for prefix, old for postfix). A plain local
    /// becomes an [`IrNode::IncDec`]; a captured (boxed-cell) target desugars to a
    /// read-modify-write through its cell; a member target is an
    /// [`IrNode::IndexOpSet`] (see [`Self::lower_member_update`]).
    fn lower_update(&mut self, update: &UpdateExpr) -> anyhow::Result<IrNode> {
        let ident = match expr_target(&update.arg) {
            Some(Target::Ident(ident)) => ident,
            Some(Target::Member(member)) => return self.lower_member_update(update, member),
            Some(Target::SuperProp(super_prop)) => {
                let write = SuperWrite::Update {
                    inc: matches!(update.op, UpdateOp::PlusPlus),
                    prefix: update.prefix,
                };
                return self.lower_super_assign(super_prop, write);
            }
            None => {
                let msg = if update.prefix {
                    "Invalid left-hand side expression in prefix operation"
                } else {
                    "Invalid left-hand side expression in postfix operation"
                };
                return Err(CompileError::spanned(update.arg.span(), msg).into());
            }
        };
        let name = ident.sym.as_ref();
        let resolved = self.resolve_target(name, ident.span())?;
        // `++`/`--` on a `const` binding is a reassignment, and is rejected.
        if !resolved.mutable {
            return Err(CompileError::spanned(
                ident.span(),
                format!("cannot assign to constant binding: {name}"),
            )
            .into());
        }
        let inc = matches!(update.op, UpdateOp::PlusPlus);
        match resolved.kind {
            AccessKind::Plain(local) => Ok(IrNode::IncDec {
                local,
                inc,
                prefix: update.prefix,
            }),
            // A captured cell or a global: `x = NumericStep(ToNumeric(x))`
            // (prefix yields new); postfix yields the old value as the
            // reverse step of the new one (exact for numbers and `BigInts`).
            kind @ (AccessKind::Cell(_) | AccessKind::Global(_)) => {
                let new_value = IrNode::NumericStep {
                    arg: Box::new(IrNode::ConvertCall {
                        op: ConvertOp::ToNumeric,
                        arg: Box::new(Self::read_of(kind.clone())),
                        radix: None,
                    }),
                    inc,
                };
                let store = Self::write_of(kind, new_value);
                if update.prefix {
                    Ok(store)
                } else {
                    Ok(IrNode::NumericStep {
                        arg: Box::new(store),
                        inc: !inc,
                    })
                }
            }
        }
    }

    /// Lower a member update `o.p++` / `--o[k]` to an [`IrNode::IndexOpSet`] that
    /// steps the current value converted with `ToNumeric` by `1` / `-1` (so a
    /// string member `"4"` becomes `5`, never `"41"`, and a `BigInt` stays one). The base and key are evaluated
    /// once; a postfix update yields the old numeric value. A nullish base throws
    /// the member READ `TypeError`, as in V8.
    fn lower_member_update(
        &mut self,
        update: &UpdateExpr,
        member: &swc_ecma_ast::MemberExpr,
    ) -> anyhow::Result<IrNode> {
        let obj = self.lower_expr(&member.obj)?;
        let index = match &member.prop {
            MemberProp::Computed(c) => self.lower_expr(&c.expr)?,
            MemberProp::Ident(id) => IrNode::Str(id.sym.as_ref().into()),
            MemberProp::PrivateName(p) => return self.lower_private_update(update, obj, p),
        };
        let delta = if matches!(update.op, UpdateOp::PlusPlus) {
            1.0
        } else {
            -1.0
        };
        let obj_local = self.fresh();
        let idx_local = self.fresh();
        let new_local = self.fresh();
        Ok(IrNode::IndexOpSet {
            obj: Box::new(obj),
            index: Box::new(index),
            op: BinOp::Add,
            rhs: Box::new(IrNode::Num(delta)),
            obj_local,
            idx_local,
            new_local,
            kind: if update.prefix {
                OpSetKind::PrefixUpdate
            } else {
                OpSetKind::PostfixUpdate
            },
        })
    }

    /// Lower an array literal `[e0, e1, ..]` into an [`IrNode::Array`], evaluating
    /// each element left-to-right; an elision (`[1, , 3]`) is an
    /// [`IrNode::ArrayHole`] (the parser drops a single trailing comma, so
    /// `[1,]` has one element). A literal with a spread element lowers to the
    /// runtime-built [`IrNode::ArraySpread`].
    ///
    /// # Errors
    ///
    /// Returns an error if any element expression is outside the supported subset.
    fn lower_array(&mut self, arr: &ArrayLit) -> anyhow::Result<IrNode> {
        // A spread element `[...a, b]` makes the array's length only known
        // at runtime, so it lowers to the runtime-built `ArraySpread`; a plain
        // literal keeps the fixed-size `Array` path.
        if arr
            .elems
            .iter()
            .any(|e| e.as_ref().is_some_and(|e| e.spread.is_some()))
        {
            let mut parts = Vec::with_capacity(arr.elems.len());
            for elem in &arr.elems {
                parts.push(match elem {
                    None => SpreadElem::Item(IrNode::ArrayHole),
                    Some(elem) if elem.spread.is_some() => {
                        SpreadElem::Spread(self.lower_expr(&elem.expr)?)
                    }
                    Some(elem) => SpreadElem::Item(self.lower_expr(&elem.expr)?),
                });
            }
            return Ok(IrNode::ArraySpread(parts));
        }
        let mut elems = Vec::with_capacity(arr.elems.len());
        for elem in &arr.elems {
            elems.push(match elem {
                None => IrNode::ArrayHole,
                Some(elem) => self.lower_expr(&elem.expr)?,
            });
        }
        Ok(IrNode::Array(elems))
    }

    /// Lower an object literal `{a: e0, "b": e1, [k]: e2, 1: e3, m(){..}, n, ..}`
    /// into an [`IrNode::Object`], evaluating each key and value left-to-right.
    /// Key-value entries, shorthand properties (`{n}` ≡ `{n: n}`), and
    /// method/shorthand-method properties (`{m(){..}}` ≡ `{m: function(){..}}`, a
    /// first-class function value carrying `this`) are in scope; identifier and
    /// string keys are static, computed and numeric keys are converted at run
    /// time. A getter/setter (`get x(){..}` / `set x(v){..}`) defines an
    /// accessor property; a getter and setter sharing a static key share one
    /// accessor entry. A spread `{...o}` is `CopyDataProperties` from `o` in
    /// source order: from the first spread on, the literal is built
    /// incrementally on a temp (each later entry run, spread, and
    /// `__proto__` entry applied in order).
    ///
    /// # Errors
    ///
    /// Returns an error on any unsupported property kind or key, or if a value
    /// expression is outside the supported subset.
    fn lower_object(&mut self, obj: &ObjectLit) -> anyhow::Result<IrNode> {
        let mut entries = Vec::with_capacity(obj.props.len());
        // The `__proto__: v` entry: the entry count before it and `v`.
        let mut proto = None;
        // From the first spread on: the object temp and the steps applied to it.
        let mut built: Option<(u32, Vec<IrNode>)> = None;
        for prop in &obj.props {
            let prop = match prop {
                PropOrSpread::Prop(prop) => prop,
                PropOrSpread::Spread(spread) => {
                    let source = self.lower_expr(&spread.expr)?;
                    self.push_spread_entry(source, &mut built, &mut entries, &mut proto);
                    continue;
                }
            };
            match prop.as_ref() {
                Prop::KeyValue(kv) if is_proto_key(&kv.key) => {
                    let value = self.lower_expr(&kv.value)?;
                    self.push_proto_entry(value, &mut built, &mut entries, &mut proto);
                }
                Prop::KeyValue(kv) => {
                    let key = self.lower_prop_key(&kv.key)?;
                    let entry = match key {
                        PropKey::Static(name) => {
                            let value = self.lower_key_named_expr(&kv.value, &name)?;
                            (PropKey::Static(name), value)
                        }
                        key if is_anonymous_definition(&kv.value) => {
                            let (key, named) = self.computed_name_key(key);
                            let value = match named {
                                Some(named) => self.lower_computed_named_expr(&kv.value, named)?,
                                None => self.lower_expr(&kv.value)?,
                            };
                            (key, value)
                        }
                        key => (key, self.lower_expr(&kv.value)?),
                    };
                    entries.push(entry);
                }
                // Shorthand `{n}` ≡ `{n: n}`: the value is the identifier read.
                Prop::Shorthand(ident) => {
                    let key = PropKey::Static(ident.sym.as_ref().into());
                    let value = self.lower_ident(ident.sym.as_ref(), ident.span)?;
                    entries.push((key, value));
                }
                // A method / shorthand method `{m(){..}}` lifts to a first-class
                // function value (like an arrow) that carries `this`.
                Prop::Method(method) => {
                    let key = self.lower_prop_key(&method.key)?;
                    let (key, named) = self.computed_name_key(key);
                    let name = static_key_name(&key);
                    let value =
                        self.without_super(|this| this.lower_method(&method.function, &name))?;
                    entries.push((key, self.set_computed_name(value, named, "")));
                }
                Prop::Getter(getter) => {
                    let (key, value) =
                        self.lower_literal_accessor(&getter.key, &getter.function, "get ")?;
                    push_accessor_half(&mut entries, key, value, true);
                }
                Prop::Setter(setter) => {
                    let (key, value) =
                        self.lower_literal_accessor(&setter.key, &setter.function, "set ")?;
                    push_accessor_half(&mut entries, key, value, false);
                }
                Prop::Assign(_) => {
                    return Err(
                        CompileError::spanned(prop.span(), "unsupported object property").into(),
                    );
                }
            }
        }
        Ok(self.finish_object_literal(built, entries, proto))
    }

    /// The object literal from its collected parts: the incrementally built
    /// object's steps (any pending `entries` flushed) yielding the object, else
    /// the static literal with any pending `__proto__` entry.
    fn finish_object_literal(
        &mut self,
        built: Option<(u32, Vec<IrNode>)>,
        mut entries: Vec<(PropKey, IrNode)>,
        proto: Option<(usize, IrNode)>,
    ) -> IrNode {
        if let Some((obj_local, mut steps)) = built {
            self.flush_object_entries(obj_local, &mut entries, &mut steps);
            steps.push(IrNode::Local(obj_local));
            return IrNode::Seq(steps);
        }
        let Some((at, value)) = proto else {
            return literal_object(entries);
        };
        self.with_proto_entry(entries, at, value)
    }

    /// Apply an object-literal spread `{...source}` (`CopyDataProperties`) in
    /// order to the incrementally built object.
    fn push_spread_entry(
        &mut self,
        source: IrNode,
        built: &mut Option<(u32, Vec<IrNode>)>,
        entries: &mut Vec<(PropKey, IrNode)>,
        proto: &mut Option<(usize, IrNode)>,
    ) {
        let (obj_local, steps) = self.incremental_object(built, entries, proto);
        steps.push(IrNode::CopyDataProperties {
            target: Box::new(IrNode::Local(obj_local)),
            source: Box::new(source),
            exclude: Box::new(IrNode::Array(Vec::new())),
        });
    }

    /// Record an object-literal `__proto__: value` entry: pending (`proto`,
    /// after the entries so far) while the literal is static, else a
    /// prototype set applied in order to the incrementally built object.
    fn push_proto_entry(
        &mut self,
        value: IrNode,
        built: &mut Option<(u32, Vec<IrNode>)>,
        entries: &mut Vec<(PropKey, IrNode)>,
        proto: &mut Option<(usize, IrNode)>,
    ) {
        if built.is_none() {
            *proto = Some((entries.len(), value));
            return;
        }
        let (obj_local, steps) = self.incremental_object(built, entries, proto);
        let proto_local = self.fresh();
        steps.push(IrNode::Assign {
            local: proto_local,
            value: Box::new(value),
        });
        steps.push(set_proto_if_valid(obj_local, proto_local));
    }

    /// The incrementally built object literal (see [`Self::lower_object`]):
    /// its temp and steps, with the pending `entries` flushed onto it. On the
    /// first call (`built` empty) the temp is assigned the literal so far —
    /// the drained `entries` and any pending `__proto__` entry.
    fn incremental_object<'b>(
        &mut self,
        built: &'b mut Option<(u32, Vec<IrNode>)>,
        entries: &mut Vec<(PropKey, IrNode)>,
        proto: &mut Option<(usize, IrNode)>,
    ) -> (u32, &'b mut Vec<IrNode>) {
        if let Some((obj_local, steps)) = built {
            self.flush_object_entries(*obj_local, entries, steps);
            return (*obj_local, steps);
        }
        let obj_local = self.fresh();
        let entries = std::mem::take(entries);
        let init = match proto.take() {
            Some((at, value)) => self.with_proto_entry(entries, at, value),
            None => literal_object(entries),
        };
        let assign = IrNode::Assign {
            local: obj_local,
            value: Box::new(init),
        };
        let (obj_local, steps) = built.insert((obj_local, vec![assign]));
        (*obj_local, steps)
    }

    /// Append to `steps` the definition of the pending object-literal
    /// `entries` (drained) on the object in `obj_local`, if there are any.
    fn flush_object_entries(
        &mut self,
        obj_local: u32,
        entries: &mut Vec<(PropKey, IrNode)>,
        steps: &mut Vec<IrNode>,
    ) {
        if entries.is_empty() {
            return;
        }
        steps.push(IrNode::DefineProps {
            obj: Box::new(IrNode::Local(obj_local)),
            local: self.fresh(),
            entries: std::mem::take(entries),
        });
    }

    /// A computed object-literal key whose entry is a function value named by
    /// it: the key is converted once (`ToPropertyKey`, before the value runs)
    /// into a fresh local, which the entry's [`Self::set_computed_name`]
    /// reads. Any other key is returned as is, with `None`.
    pub(super) fn computed_name_key(&mut self, key: PropKey) -> (PropKey, Option<u32>) {
        let PropKey::Computed(expr) = key else {
            return (key, None);
        };
        let local = self.fresh();
        let key = IrNode::Seq(vec![
            IrNode::Assign {
                local,
                value: Box::new(IrNode::ToPropertyKey(Box::new(expr))),
            },
            IrNode::Local(local),
        ]);
        (PropKey::Computed(key), Some(local))
    }

    /// The function `value` of an entry under the computed key converted into
    /// `key` (see [`Self::computed_name_key`]), with its `name` set at run
    /// time from that key and `prefix`; `value` itself without one.
    pub(super) fn set_computed_name(
        &mut self,
        value: IrNode,
        key: Option<u32>,
        prefix: &'static str,
    ) -> IrNode {
        let Some(key) = key else {
            return value;
        };
        IrNode::SetFunctionName {
            func: Box::new(value),
            key,
            prefix,
            local: self.fresh(),
        }
    }

    /// Lower `expr`, the value of an entry under the computed key converted
    /// into the local `key` (see [`Self::computed_name_key`]): an anonymous
    /// function, arrow, or class definition gets its `name` from the key at
    /// run time (a class before its static members are defined).
    pub(super) fn lower_computed_named_expr(
        &mut self,
        expr: &Expr,
        key: u32,
    ) -> anyhow::Result<IrNode> {
        match expr {
            Expr::Paren(p) => self.lower_computed_named_expr(&p.expr, key),
            Expr::Class(class_expr) if class_expr.ident.is_none() => {
                self.lower_class(&class_expr.class, &JsStr::default(), false, Some(key))
            }
            _ if is_anonymous_function(expr) => {
                let value = self.lower_expr(expr)?;
                Ok(self.set_computed_name(value, Some(key), ""))
            }
            _ => self.lower_expr(expr),
        }
    }

    /// The object literal `entries` with a `__proto__: value` entry after the
    /// first `at` of them: `value` sets the new object's [[Prototype]] when it
    /// is an object or `null` and defines no property (ECMA-262 B.3.1); the
    /// entries after it are defined once `value` has been evaluated.
    fn with_proto_entry(
        &mut self,
        mut entries: Vec<(PropKey, IrNode)>,
        at: usize,
        value: IrNode,
    ) -> IrNode {
        let after = entries.split_off(at);
        let (obj_local, proto_local) = (self.fresh(), self.fresh());
        let set_proto = set_proto_if_valid(obj_local, proto_local);
        let assign = |local, value| IrNode::Assign {
            local,
            value: Box::new(value),
        };
        if at == 0 {
            return IrNode::Seq(vec![
                assign(proto_local, value),
                assign(obj_local, literal_object(after)),
                set_proto,
            ]);
        }
        let mut seq = vec![
            assign(obj_local, literal_object(entries)),
            assign(proto_local, value),
            set_proto,
        ];
        if !after.is_empty() {
            seq.push(IrNode::DefineProps {
                obj: Box::new(IrNode::Local(obj_local)),
                local: self.fresh(),
                entries: after,
            });
        }
        IrNode::Seq(seq)
    }

    /// Lower an object-literal property name: an identifier or string key is
    /// static; a numeric or computed key is evaluated (in source order) and
    /// converted with `ToPropertyKey` at run time.
    fn lower_prop_key(&mut self, name: &PropName) -> anyhow::Result<PropKey> {
        match name {
            PropName::Ident(id) => Ok(PropKey::Static(id.sym.as_ref().into())),
            PropName::Str(s) => Ok(PropKey::Static(lit_str(s))),
            PropName::Num(n) => Ok(PropKey::Computed(IrNode::Num(n.value))),
            PropName::Computed(c) => Ok(PropKey::Computed(self.lower_expr(&c.expr)?)),
            PropName::BigInt(b) => Ok(PropKey::Static(b.value.to_string().as_str().into())),
        }
    }

    /// Lower a `new <Id>(args)` expression for the three built-in error
    /// constructors `Error` / `TypeError` / `RangeError`. Each lowers to
    /// the SAME IR as the plain object literal
    /// `{ name: "<Id>", message: <arg0> }`, so `.name`/`.message` are ordinary
    /// property reads, `typeof` is "object", and the value throws/propagates
    /// through the existing exception machinery with no new heap layout.
    ///
    /// The `name` is a string literal equal to the constructor identifier. The
    /// `message` is the first argument, defaulting to the empty string `""` when
    /// no argument is supplied (matching JS semantics). Only bare-identifier
    /// callees naming one of the three constructors are in scope; anything else
    /// (member callees, spread args, other constructors) is an error — general
    /// class/constructor support is out of scope.
    ///
    /// # Errors
    ///
    /// Returns an error for any callee other than the three error identifiers,
    /// for spread arguments, or if the message expression is unsupported.
    /// Lower `left instanceof right` (DESIGN.md §7.6) into an [`IrNode::InstanceOf`].
    /// See [`Self::instanceof_kind`] for the right-hand-side dispatch.
    fn lower_instanceof(&mut self, left: &Expr, right: &Expr) -> anyhow::Result<IrNode> {
        let value = self.lower_expr(left)?;
        Ok(IrNode::InstanceOf {
            value: Box::new(value),
            kind: self.instanceof_kind(right)?,
        })
    }

    /// Resolve the right-hand side of an `instanceof` to an [`InstanceOfKind`].
    /// An unshadowed, sealed `Error`-family/`Array`/`Function`/`Date`/`Object`
    /// identifier takes its builtin test; any other expression — including a
    /// binding or declaration that shadows one of those names (DF11) — is
    /// `InstanceofOperator` on its value. The builtin tests are fast paths
    /// only: the emitter runs them while the constructor's `@@hasInstance`
    /// is the intact `%Function.prototype%[@@hasInstance]` (no own
    /// `@@hasInstance` on the static chain, realm `proto`), else
    /// `InstanceofOperator` on the constructor.
    fn instanceof_kind(&mut self, right: &Expr) -> anyhow::Result<InstanceOfKind> {
        if let Expr::Ident(id) = right {
            let name = id.sym.as_ref();
            if self.resolve(name).is_none()
                && self.decl_func(name).is_none()
                && self.shared.globals.sealed(name)
            {
                if let Some(kind) = ErrorKind::from_name(name) {
                    return Ok(InstanceOfKind::Proto(Box::new(IrNode::ErrorProto(kind))));
                }
                match name {
                    "Array" => return Ok(InstanceOfKind::Array),
                    "Function" => return Ok(InstanceOfKind::Function),
                    "Date" => return Ok(InstanceOfKind::Date),
                    "Object" => return Ok(InstanceOfKind::Object),
                    _ => {}
                }
            }
        }
        Ok(InstanceOfKind::Ctor(Box::new(self.lower_expr(right)?)))
    }

    fn lower_new(&mut self, new_expr: &swc_ecma_ast::NewExpr) -> anyhow::Result<IrNode> {
        // The builtin constructors keep their dedicated paths while unshadowed
        // and sealed: a user `let Map = ..` or `function Error(){}` (DF11), or
        // a reassigned global, constructs through the general path below.
        if let Expr::Ident(callee) = new_expr.callee.as_ref()
            && self.resolve(callee.sym.as_ref()).is_none()
            && self.decl_func(callee.sym.as_ref()).is_none()
            && self.shared.globals.sealed(callee.sym.as_ref())
        {
            let name = callee.sym.as_ref();
            let args = new_expr.args.as_deref().unwrap_or(&[]);
            let spread = args.iter().any(|arg| arg.spread.is_some());
            // `new Map()` / `new Set()`: a fresh empty collection handle; an
            // iterable argument constructs through the builtin constructor.
            if matches!(name, "Map" | "Set") && args.is_empty() {
                return Ok(IrNode::MapNew { set: name == "Set" });
            }
            // `new Promise(executor)`: the executor form of the Promise constructor.
            if name == "Promise"
                && let [executor] = args
                && executor.spread.is_none()
            {
                let executor = self.lower_expr(&executor.expr)?;
                return Ok(IrNode::PromiseCtor {
                    executor: Box::new(executor),
                    p_local: self.fresh(),
                });
            }
            // `new Date()` / `new Date(ms)`.
            if name == "Date" && args.len() <= 1 && !spread {
                return self.lower_new_date(args);
            }
            if let Some(kind) = ErrorKind::from_name(name)
                && !spread
            {
                let mut lowered = Vec::with_capacity(args.len());
                for arg in args {
                    lowered.push(self.lower_expr(&arg.expr)?);
                }
                return Ok(self.lower_error_construct(kind, lowered));
            }
        }
        // Every other form (any other arity, a spread) is the builtin
        // constructor called through the general path.
        self.lower_construct(new_expr)
    }

    /// Lower `new X(args)` for any constructor expression `X` into an
    /// [`IrNode::Construct`] (DESIGN.md §7.6). Class identity is by binding: `X` is
    /// evaluated like any expression. When `X` names a recorded class, `this`'s
    /// property table is pre-sized for the fields its constructor chain assigns
    /// (capacity only; a rebound name just over-reserves).
    fn lower_construct(&mut self, new_expr: &swc_ecma_ast::NewExpr) -> anyhow::Result<IrNode> {
        let callee = self.lower_expr(&new_expr.callee)?;
        let reserve = match new_expr.callee.as_ref() {
            Expr::Ident(id) => self
                .shared
                .classes
                .borrow()
                .get(id.sym.as_ref())
                .map_or(0, |info| info.fields.len()),
            _ => 0,
        };
        let (args, spread) = self.lower_construct_args(new_expr.args.as_deref().unwrap_or(&[]))?;
        let name = source_name(&new_expr.callee);
        Ok(IrNode::Construct {
            callee: Box::new(callee),
            args,
            spread,
            callee_local: self.fresh(),
            this_local: self.fresh(),
            reserve: u32::try_from(reserve).unwrap_or(u32::MAX),
            not_constructor: CalleeError::not_a_constructor(
                name.as_deref().unwrap_or(CalleeError::EXPRESSION),
            ),
            new_target: None,
        })
    }

    /// Lower the arguments of a `new` / `super(..)` call: the argument list,
    /// or, when any argument is a spread, the argument array.
    fn lower_construct_args(
        &mut self,
        args: &[ExprOrSpread],
    ) -> anyhow::Result<(Vec<IrNode>, Option<Box<IrNode>>)> {
        let mut lowered = Vec::with_capacity(args.len());
        let mut parts = Vec::new();
        let has_spread = args.iter().any(|arg| arg.spread.is_some());
        for arg in args {
            let value = self.lower_expr(&arg.expr)?;
            if !has_spread {
                lowered.push(value);
            } else if arg.spread.is_some() {
                // A derived class's default constructor forwards its argument
                // list as is, without the iteration protocol.
                parts.push(if is_default_ctor_args(&arg.expr) {
                    SpreadElem::List(value)
                } else {
                    SpreadElem::Spread(value)
                });
            } else {
                parts.push(SpreadElem::Item(value));
            }
        }
        Ok((
            lowered,
            has_spread.then(|| Box::new(IrNode::ArraySpread(parts))),
        ))
    }

    /// Build the Error instance `<kind>(args)` / `new <kind>(args)` constructs:
    /// the first argument is the message (see [`Self::lower_error_object`]),
    /// the second the options whose `cause` the instance installs (see
    /// [`IrNode::install_error_cause`]); surplus arguments are evaluated after
    /// them, left to right, for their side effects only.
    fn lower_error_construct(&mut self, kind: ErrorKind, args: Vec<IrNode>) -> IrNode {
        let mut args = args.into_iter();
        let mut message = args.next();
        let options = args.next();
        let extra: Vec<IrNode> = args.collect();
        if options.is_none() {
            return self.lower_error_object(kind, message);
        }
        // A non-literal message or options value is evaluated into a temp
        // before the arguments after it run; a literal options value is a
        // primitive, so it installs no cause.
        let mut head = Vec::new();
        if let Some(value) = message.take_if(|message| !is_literal(message)) {
            message = Some(self.spill(&mut head, value));
        }
        let options = options
            .filter(|options| !is_literal(options))
            .map(|value| self.spill(&mut head, value));
        head.extend(extra);
        let error = self.lower_error_object(kind, message);
        let error = match options {
            Some(options) => {
                let (obj, scratch) = (self.fresh(), self.fresh());
                IrNode::install_error_cause(error, options, obj, scratch)
            }
            None => error,
        };
        if head.is_empty() {
            return error;
        }
        IrNode::Seq(head.into_iter().chain([error]).collect())
    }

    /// Append the evaluation of `value` into a fresh temp to `head`; yields
    /// the temp's read.
    fn spill(&mut self, head: &mut Vec<IrNode>, value: IrNode) -> IrNode {
        let local = self.fresh();
        head.push(IrNode::Assign {
            local,
            value: Box::new(value),
        });
        IrNode::Local(local)
    }

    /// Build the Error instance `new <kind>(message)` / `<kind>(message)`
    /// constructs (DESIGN.md §7.7): an own `message` = `ToString(message)` only when
    /// the argument is not `undefined`, and `stack` = `"<name>: <message>"`
    /// (just `<name>` for an empty or absent message — jsc keeps no runtime
    /// call frames). The argument is evaluated EXACTLY ONCE into a temp; a
    /// string literal or `undefined` resolves both at compile time.
    fn lower_error_object(&mut self, kind: ErrorKind, message: Option<IrNode>) -> IrNode {
        let name = kind.name();
        let stack_of = |text: &JsStr| {
            let prefix = if text.is_empty() {
                name.to_owned()
            } else {
                format!("{name}: ")
            };
            IrNode::Str(
                prefix
                    .encode_utf16()
                    .chain(text.as_units().iter().copied())
                    .collect(),
            )
        };
        match message {
            None | Some(IrNode::Undefined) => {
                IrNode::error_object(kind, None, IrNode::Str(name.into()))
            }
            Some(IrNode::Str(text)) => {
                let stack = stack_of(&text);
                IrNode::error_object(kind, Some(IrNode::Str(text)), stack)
            }
            Some(message) => {
                let (arg, msg) = (self.fresh(), self.fresh());
                IrNode::error_from_argument(kind, IrNode::ErrorProto(kind), message, arg, msg)
            }
        }
    }

    /// Lower `new Date()` / `new Date(value)` (at most one non-spread
    /// argument) into an [`IrNode::DateNew`]. The no-argument form seeds the
    /// payload from the host clock (`arg: None`).
    fn lower_new_date(&mut self, args: &[ExprOrSpread]) -> anyhow::Result<IrNode> {
        let arg = match args.first() {
            Some(arg) => Some(Box::new(self.lower_expr(&arg.expr)?)),
            None => None,
        };
        Ok(IrNode::DateNew { arg })
    }
}

impl PrivateRef {
    /// `%penv[slot]`.
    fn slot(&self, slot: u32) -> IrNode {
        IrNode::PrivEnvLoad {
            env: Box::new(self.env.clone()),
            slot,
        }
    }

    /// What a holder of the name carries (DESIGN.md §7.6): a field's private
    /// symbol, the instance brand (slot `1`) or, for a static method or
    /// accessor, the class value (slot `0`).
    pub(super) fn brand(&self) -> IrNode {
        self.slot(match self.kind {
            PrivateKind::Field(slot) => slot,
            PrivateKind::Method { is_static, .. } | PrivateKind::Accessor { is_static, .. } => {
                u32::from(!is_static)
            }
        })
    }

    /// The brand check of `obj` (`value` is a write's right-hand side,
    /// evaluated before it); yields `value`, else `obj`.
    fn check(&self, obj: IrNode, value: Option<IrNode>, write: bool) -> IrNode {
        IrNode::PrivateBrand {
            obj: Box::new(obj),
            value: value.map(Box::new),
            brand: Box::new(self.brand()),
            name: self.name.clone(),
            write,
        }
    }

    /// The `TypeError` `error` naming `#x`.
    fn throw(&self, error: PrivateError) -> IrNode {
        IrNode::PrivateThrow {
            error,
            name: self.name.clone(),
        }
    }

    /// `obj.#x`: a field's value; after the brand check, a method's closure
    /// (shared by every holder) or the getter called with `this = obj`.
    fn read(&self, obj: IrNode) -> IrNode {
        match self.kind {
            PrivateKind::Field(slot) => IrNode::PrivateGet {
                obj: Box::new(obj),
                key: Box::new(self.slot(slot)),
                name: self.name.clone(),
            },
            PrivateKind::Method { slot, .. } => {
                IrNode::Seq(vec![self.check(obj, None, false), self.slot(slot)])
            }
            PrivateKind::Accessor { get: Some(get), .. } => {
                let [this_local, ..] = self.temps.unwrap_or_default();
                IrNode::ThisCall {
                    callee: Box::new(IrNode::Seq(vec![
                        IrNode::Assign {
                            local: this_local,
                            value: Box::new(self.check(obj, None, false)),
                        },
                        self.slot(get),
                    ])),
                    args: Vec::new(),
                    this_local,
                    not_callable: CalleeError::not_a_function(&self.name.to_string()),
                }
            }
            PrivateKind::Accessor { get: None, .. } => IrNode::Seq(vec![
                self.check(obj, None, false),
                self.throw(PrivateError::NoGetter),
            ]),
        }
    }

    /// `obj.#x = value` (`obj`, then `value`, then the check), yielding
    /// `value`: a field's store, or the setter called with `this = obj`; a
    /// method or a getter-only accessor throws after the brand check.
    pub(super) fn write(&self, obj: IrNode, value: IrNode) -> IrNode {
        match self.kind {
            PrivateKind::Field(slot) => IrNode::PrivateSet {
                obj: Box::new(obj),
                key: Box::new(self.slot(slot)),
                value: Box::new(value),
                name: self.name.clone(),
            },
            PrivateKind::Method { .. } => IrNode::Seq(vec![
                self.check(obj, Some(value), true),
                self.throw(PrivateError::MethodNotWritable),
            ]),
            PrivateKind::Accessor { set: Some(set), .. } => {
                // The receiver is snapshotted first; the call's argument is the
                // value, brand-checked after it is evaluated.
                let [_, this_local, stored] = self.temps.unwrap_or_default();
                let checked = self.check(IrNode::Local(this_local), Some(value), true);
                IrNode::Seq(vec![
                    IrNode::Assign {
                        local: this_local,
                        value: Box::new(obj),
                    },
                    IrNode::ThisCall {
                        callee: Box::new(self.slot(set)),
                        args: vec![IrNode::Seq(vec![
                            IrNode::Assign {
                                local: stored,
                                value: Box::new(checked),
                            },
                            IrNode::Local(stored),
                        ])],
                        this_local,
                        not_callable: CalleeError::not_a_function(&self.name.to_string()),
                    },
                    IrNode::Local(stored),
                ])
            }
            PrivateKind::Accessor { set: None, .. } => IrNode::Seq(vec![
                self.check(obj, Some(value), true),
                self.throw(PrivateError::NoSetter),
            ]),
        }
    }

    /// `#x in obj`.
    fn has(&self, obj: IrNode) -> IrNode {
        IrNode::PrivateIn {
            obj: Box::new(obj),
            brand: Box::new(self.brand()),
            name: self.name.clone(),
        }
    }
}

/// One link of a flattened optional chain (see [`LowerCtx::lower_opt_chain`]),
/// borrowed from the swc AST. `optional` marks the `?.` links (the ones that
/// short-circuit); a member link carries its property, a call link its argument
/// list.
enum ChainLink<'a> {
    Member {
        prop: &'a MemberProp,
        optional: bool,
    },
    Call {
        args: &'a [ExprOrSpread],
        optional: bool,
    },
    /// The member link a `delete` of the chain removes.
    Delete {
        prop: &'a MemberProp,
        optional: bool,
        span: Span,
    },
}

/// A call's lowered arguments (see [`LowerCtx::lower_call_args`]).
enum CallArgs {
    /// No spread: one node per argument.
    List(Vec<IrNode>),
    /// With a spread: the runtime argument array (an [`IrNode::ArraySpread`]).
    Spread(Box<IrNode>),
}

/// A call of `callee` binding `this` = the value in `this_local`: an
/// [`IrNode::ThisCall`], or a spread method call.
fn this_call(callee: IrNode, args: CallArgs, this_local: u32, not_callable: CalleeError) -> IrNode {
    match args {
        CallArgs::List(args) => IrNode::ThisCall {
            callee: Box::new(callee),
            args,
            this_local,
            not_callable,
        },
        CallArgs::Spread(args) => IrNode::CallSpread {
            target: SpreadCallee::Method {
                callee: Box::new(callee),
                this_local,
                not_callable,
            },
            args,
        },
    }
}

/// Flatten an [`OptChainExpr`] into its root base expression plus the ordered
/// (base-to-outer) list of member/index/call links, recursing through nested
/// `?.` links whose base is itself an optional chain. `chain.optional` marks
/// whether *this* link is a `?.` (short-circuiting) one.
fn collect_chain_links<'a>(chain: &'a OptChainExpr, links: &mut Vec<ChainLink<'a>>) -> &'a Expr {
    let (inner, link) = match chain.base.as_ref() {
        OptChainBase::Member(m) => (
            m.obj.as_ref(),
            ChainLink::Member {
                prop: &m.prop,
                optional: chain.optional,
            },
        ),
        OptChainBase::Call(c) => (
            c.callee.as_ref(),
            ChainLink::Call {
                args: &c.args,
                optional: chain.optional,
            },
        ),
    };
    let root = match inner {
        Expr::OptChain(inner_chain) => collect_chain_links(inner_chain, links),
        other => other,
    };
    links.push(link);
    root
}

/// `value` is evaluated once into `temp`; when it is `null`/`undefined` the
/// whole expression is `undefined`, otherwise `tail` (which reads `temp`).
fn nullish_short_circuit(temp: u32, value: IrNode, tail: IrNode) -> IrNode {
    // nullish(temp) ≡ `temp === null || temp === undefined`; the value is teed
    // into `temp` while computing the first comparison.
    let is_nullish = IrNode::Logical {
        op: LogicalOp::Or,
        lhs: Box::new(IrNode::Binary {
            op: BinOp::Eq,
            lhs: Box::new(IrNode::Assign {
                local: temp,
                value: Box::new(value),
            }),
            rhs: Box::new(IrNode::Null),
        }),
        rhs: Box::new(IrNode::Binary {
            op: BinOp::Eq,
            lhs: Box::new(IrNode::Local(temp)),
            rhs: Box::new(IrNode::Undefined),
        }),
    };
    IrNode::Ternary {
        cond: Box::new(is_nullish),
        then_branch: Box::new(IrNode::Undefined),
        else_branch: Box::new(tail),
    }
}

/// The [`IrNode::SuperGet`] of the side-effect-free `super` reference
/// `(this, key, home)`.
fn super_get((this, key, home): &(IrNode, IrNode, IrNode)) -> IrNode {
    IrNode::SuperGet {
        this: Box::new(this.clone()),
        key: Box::new(key.clone()),
        home: Box::new(home.clone()),
    }
}

/// The [`IrNode::SuperSet`] of `value` through the `super` reference
/// `(this, key, home)` (see [`super_get`]).
fn super_set((this, key, home): &(IrNode, IrNode, IrNode), value: IrNode) -> IrNode {
    IrNode::SuperSet {
        this: Box::new(this.clone()),
        key: Box::new(key.clone()),
        home: Box::new(home.clone()),
        value: Box::new(value),
    }
}

/// `read` (a member read of the side-effect-free `base`, which throws the
/// nullish read `TypeError`) when `base` is `null` / `undefined`, else
/// `undefined`: the guard a reference whose key converts once runs before
/// that conversion (ECMA-262 `GetValue`: `ToObject` of the base first).
fn nullish_base_guard(base: &IrNode, read: IrNode) -> IrNode {
    let is = |value: IrNode| IrNode::Binary {
        op: BinOp::Eq,
        lhs: Box::new(base.clone()),
        rhs: Box::new(value),
    };
    IrNode::Ternary {
        cond: Box::new(IrNode::Logical {
            op: LogicalOp::Or,
            lhs: Box::new(is(IrNode::Null)),
            rhs: Box::new(is(IrNode::Undefined)),
        }),
        then_branch: Box::new(read),
        else_branch: Box::new(IrNode::Undefined),
    }
}

/// An ordinary object literal of `entries`.
/// Set the [[Prototype]] of the object in `obj_local` to the `__proto__`
/// entry value in `proto_local` when it is an object or `null` (ECMA-262
/// B.3.1); yields the object either way.
fn set_proto_if_valid(obj_local: u32, proto_local: u32) -> IrNode {
    IrNode::Ternary {
        cond: Box::new(IrNode::Logical {
            op: LogicalOp::Or,
            lhs: Box::new(IrNode::IsObject(Box::new(IrNode::Local(proto_local)))),
            rhs: Box::new(IrNode::Binary {
                op: BinOp::Eq,
                lhs: Box::new(IrNode::Local(proto_local)),
                rhs: Box::new(IrNode::Null),
            }),
        }),
        then_branch: Box::new(IrNode::SetProto {
            obj: Box::new(IrNode::Local(obj_local)),
            proto: Box::new(IrNode::Local(proto_local)),
        }),
        else_branch: Box::new(IrNode::Local(obj_local)),
    }
}

fn literal_object(entries: Vec<(PropKey, IrNode)>) -> IrNode {
    IrNode::Object {
        entries,
        proto: None,
        class: crate::abi::CLASS_ORDINARY,
        reserve: 0,
    }
}

/// Whether an object-literal `key: value` entry is a `__proto__` entry: a
/// non-computed `__proto__` / `"__proto__"` key (ECMA-262 B.3.1).
pub(super) fn is_proto_key(key: &PropName) -> bool {
    match key {
        PropName::Ident(id) => id.sym.as_ref() == "__proto__",
        PropName::Str(s) => lit_str(s) == "__proto__",
        _ => false,
    }
}

/// Whether a lowered call argument has no side effects (a literal, a local
/// read or a function literal), so it can be evaluated in place by whichever
/// path of a guarded call runs.
fn pure_arg(arg: &IrNode) -> bool {
    matches!(
        arg,
        IrNode::Num(_)
            | IrNode::Str(_)
            | IrNode::Bool(_)
            | IrNode::Null
            | IrNode::Undefined
            | IrNode::Local(_)
            | IrNode::FuncValue { .. }
            | IrNode::DeclFunc(_)
    )
}

/// Whether `recv.name(args)` is `Reflect.get(o, 'x')` or its kin: `name` is
/// one of [`KEY_SECOND`] and the key `args[1]` a literal, which names no
/// builtin for runtime shaking ([`IrNode::ProtoMethod`]'s `constant_key`).
fn literal_key_call(name: &str, args: &[IrNode]) -> bool {
    KEY_SECOND.contains(&name)
        && args.get(1).is_some_and(|key| {
            matches!(
                key,
                IrNode::Str(_)
                    | IrNode::Num(_)
                    | IrNode::Bool(_)
                    | IrNode::Null
                    | IrNode::Undefined
            )
        })
}

/// Wrap a builtin member access's receiver in an [`IrNode::NullishCheck`] so a
/// `null`/`undefined` receiver throws `Cannot read properties of .. (reading
/// '<key>')` instead of reading through a bogus pointer.
fn nullish_check(value: IrNode, key: &str) -> IrNode {
    IrNode::NullishCheck {
        value: Box::new(value),
        key: key.to_owned(),
    }
}

/// The statically-known method name of a member callee: `obj.m` and the
/// string-literal computed form `obj["m"]` both name `m`, `obj.#m` names `#m`;
/// a dynamic computed key
/// `obj[k]` is only known at runtime, so it has no static name (nor has a
/// literal with a lone surrogate, which no Rust `String` spells).
fn member_method_name(member: &swc_ecma_ast::MemberExpr) -> Option<String> {
    match &member.prop {
        MemberProp::Ident(id) => Some(id.sym.as_ref().to_owned()),
        MemberProp::Computed(c) => match c.expr.as_ref() {
            Expr::Lit(Lit::Str(s)) => lit_str(s).to_rust_string(),
            _ => None,
        },
        MemberProp::PrivateName(p) => Some(format!("#{}", p.name)),
    }
}

/// The source name a not-a-function / not-a-constructor `TypeError` gives a
/// callee: an identifier, `this`, or a member chain of them with static keys
/// (`o.m` and `o['m']` both name `o.m`); `None` for anything else.
fn source_name(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Ident(id) => Some(id.sym.as_ref().to_owned()),
        Expr::This(_) => Some("this".to_owned()),
        Expr::Paren(p) => source_name(&p.expr),
        Expr::Member(member) => member_source_name(member),
        // A primitive literal names itself: `"x".zzz is not a function`.
        Expr::Lit(
            Lit::Str(swc_ecma_ast::Str { raw: Some(raw), .. })
            | Lit::Num(swc_ecma_ast::Number { raw: Some(raw), .. }),
        ) => Some(raw.as_ref().to_owned()),
        Expr::Lit(Lit::Bool(b)) => Some(b.value.to_string()),
        Expr::Lit(Lit::Null(_)) => Some("null".to_owned()),
        _ => None,
    }
}

/// [`source_name`] of a member expression `obj.m` / `obj['m']`.
fn member_source_name(member: &swc_ecma_ast::MemberExpr) -> Option<String> {
    Some(format!(
        "{}.{}",
        source_name(&member.obj)?,
        member_method_name(member)?
    ))
}

/// `<callee> is not a function` for a call whose callee is `name` (falling
/// back to `expression` when the callee has no source name).
fn not_a_function(name: Option<&str>) -> CalleeError {
    CalleeError::not_a_function(name.unwrap_or(CalleeError::EXPRESSION))
}

/// `<obj>.<method> is not a function` for a builtin-named method call's
/// user-method fallback.
fn method_not_a_function(obj: &Expr, method: &str) -> CalleeError {
    not_a_function(
        source_name(obj)
            .map(|obj| format!("{obj}.{method}"))
            .as_deref(),
    )
}

/// The operator class of an assignment expression.
#[derive(Clone, Copy)]
enum AssignKind {
    /// `=`.
    Plain,
    /// An arithmetic, bitwise or shift compound (`+=`, `<<=`, ...).
    Binary(BinOp),
    /// `**=`.
    Pow,
    /// `&&=`, `||=`, `??=`.
    Logical(LogicalOp),
}

/// The write a `super` property reference takes ([`LowerCtx::lower_super_assign`]).
#[derive(Clone, Copy)]
enum SuperWrite<'a> {
    /// `super.x op= rhs`.
    Assign(AssignKind, &'a Expr),
    /// `++` / `--`, prefix or postfix.
    Update { inc: bool, prefix: bool },
}

/// A simple assignment / update target with its parentheses stripped.
enum Target<'a> {
    Ident(&'a Ident),
    Member(&'a swc_ecma_ast::MemberExpr),
    SuperProp(&'a SuperPropExpr),
}

/// The target `expr` denotes once parentheses are stripped, or `None` when it
/// is not a valid simple assignment target (`f()`, `1`, `a + b`, `(a, b)`,
/// `a?.b`, ...).
fn expr_target(expr: &Expr) -> Option<Target<'_>> {
    match strip_parens(expr) {
        Expr::Ident(ident) => Some(Target::Ident(ident)),
        Expr::Member(member) => Some(Target::Member(member)),
        Expr::SuperProp(super_prop) => Some(Target::SuperProp(super_prop)),
        _ => None,
    }
}

/// The target of a simple assignment, or the early `SyntaxError` for an
/// invalid one (spanned at `span`, the whole left-hand side).
fn simple_target(target: &SimpleAssignTarget, span: Span) -> anyhow::Result<Target<'_>> {
    let target = match target {
        SimpleAssignTarget::Ident(ident) => Some(Target::Ident(&ident.id)),
        SimpleAssignTarget::Member(member) => Some(Target::Member(member)),
        SimpleAssignTarget::SuperProp(super_prop) => Some(Target::SuperProp(super_prop)),
        SimpleAssignTarget::Paren(p) => expr_target(&p.expr),
        _ => None,
    };
    target.ok_or_else(|| CompileError::spanned(span, "Invalid left-hand side in assignment").into())
}

/// A plain-English description of an unsupported expression, used for the
/// user-facing diagnostic message. Never renders the raw swc AST.
fn unsupported_expr_msg(expr: &Expr) -> &'static str {
    match expr {
        Expr::This(_) => "`this` is not supported",
        _ => "this expression is not supported",
    }
}

/// The canonical [`IrNode::BigInt`] of a `BigInt` literal's value (never
/// negative: a leading `-` is a unary operator): its magnitude limbs, with
/// no high zero limb and none for `0n`.
fn bigint_literal(value: &swc_ecma_ast::BigIntValue) -> IrNode {
    let (_, mut limbs) = value.to_u32_digits();
    while limbs.last() == Some(&0) {
        limbs.pop();
    }
    IrNode::BigInt {
        neg: false,
        limbs: limbs.into_boxed_slice(),
    }
}

/// Whether `op` is `parseInt` / `parseFloat` (not global values, so never
/// reachable through the global object unless the program stores one).
fn is_parse(op: ConvertOp) -> bool {
    matches!(op, ConvertOp::ParseInt | ConvertOp::ParseFloat)
}

/// Whether `node` is a literal primitive (no side effects, no object).
fn is_literal(node: &IrNode) -> bool {
    matches!(
        node,
        IrNode::Num(_) | IrNode::Str(_) | IrNode::Bool(_) | IrNode::Null | IrNode::Undefined
    )
}

/// `seq` (evaluated for its effects) then `last`, the value.
fn seq_then(mut seq: Vec<IrNode>, last: IrNode) -> IrNode {
    if seq.is_empty() {
        return last;
    }
    seq.push(last);
    IrNode::Seq(seq)
}

/// Whether `expr` is an anonymous function definition named by the property
/// it initializes (`IsAnonymousFunctionDefinition`): an arrow or a function
/// expression without its own name, possibly parenthesized (a cover form).
fn is_anonymous_function(expr: &Expr) -> bool {
    match expr {
        Expr::Paren(p) => is_anonymous_function(&p.expr),
        Expr::Arrow(_) => true,
        Expr::Fn(f) => f.ident.is_none(),
        _ => false,
    }
}

/// Whether `expr` is an anonymous function or class definition
/// (`IsAnonymousFunctionDefinition`), named by the key it is defined under.
pub(super) fn is_anonymous_definition(expr: &Expr) -> bool {
    match expr {
        Expr::Paren(p) => is_anonymous_definition(&p.expr),
        Expr::Class(c) => c.ident.is_none(),
        _ => is_anonymous_function(expr),
    }
}

/// The compile-time name of a static property key (`""` for a computed key,
/// whose name is set at run time instead, [`IrNode::SetFunctionName`]): the
/// `name` given to a method or accessor defined under it.
fn static_key_name(key: &PropKey) -> JsStr {
    match key {
        PropKey::Static(name) | PropKey::Hidden(name) | PropKey::Fixed(name) => name.clone(),
        PropKey::Computed(_) | PropKey::HiddenComputed(_) => JsStr::default(),
    }
}

/// Append one accessor half (`getter` or setter function `value`) under `key`:
/// it completes the accessor entry of the same static key when that entry is
/// the latest definition of the key (no data member of the key, and no
/// computed member that may share it, follows it), else starts a new accessor
/// entry with the other half `undefined`, a partial descriptor applied over
/// whatever the key holds by then.
pub(super) fn push_accessor_half(
    entries: &mut Vec<(PropKey, IrNode)>,
    key: PropKey,
    value: IrNode,
    getter: bool,
) {
    let latest = entries
        .iter_mut()
        .rev()
        .find(|(k, _)| matches!(k, PropKey::Computed(_) | PropKey::HiddenComputed(_)) || *k == key);
    let existing = match latest {
        Some((k, IrNode::MakeAccessor { getter, setter }))
            if !matches!(k, PropKey::Computed(_) | PropKey::HiddenComputed(_)) =>
        {
            Some((getter, setter))
        }
        _ => None,
    };
    if let Some((get, set)) = existing {
        **if getter { get } else { set } = value;
        return;
    }
    let (get, set) = if getter {
        (value, IrNode::Undefined)
    } else {
        (IrNode::Undefined, value)
    };
    entries.push((
        key,
        IrNode::MakeAccessor {
            getter: Box::new(get),
            setter: Box::new(set),
        },
    ));
}

/// Whether `expr` is the rest binding of a derived class's default
/// constructor (`constructor(...args) { super(...args) }`), whose name cannot
/// be spelled in source.
fn is_default_ctor_args(expr: &Expr) -> bool {
    matches!(expr, Expr::Ident(ident) if ident.sym.as_ref() == super::stmt::DEFAULT_CTOR_ARGS)
}
