#[allow(clippy::wildcard_imports)]
use super::*;

impl Frame {
    fn new() -> Self {
        Self {
            scopes: vec![HashMap::new()],
            next: 0,
            arity: 0,
            breakable: 0,
            loopable: 0,
            by_id: HashMap::new(),
            env_backed: false,
            cells: std::collections::HashSet::new(),
            env: Vec::new(),
            env_index: HashMap::new(),
            labels: Vec::new(),
            next_label: 0,
            allows_this: false,
            this_local: None,
            gen_this: None,
            arrow: false,
            new_target_local: None,
            ctor: FnKind::Plain,
            supers: SuperCalls::default(),
            arguments_local: None,
            spread_args_local: None,
            machine: None,
            var_ids: std::collections::HashSet::new(),
            params: Vec::new(),
            binding: None,
            lexical_tdz: std::collections::HashSet::new(),
            lexical_early: std::collections::HashSet::new(),
        }
    }
}

impl<'a> LowerCtx<'a> {
    /// Create a fresh lowering context (one initial function frame) sharing the
    /// given lowering state.
    pub(super) fn new(shared: &'a Shared<'a>) -> Self {
        Self {
            frames: vec![Frame::new()],
            shared,
            main_ctx: false,
            module_frame: None,
            current_super: None,
            class_fields: Vec::new(),
            private_scopes: Vec::new(),
            static_init: None,
            binding_var: false,
            using_scopes: Vec::new(),
        }
    }

    /// The index of the innermost (current) function frame.
    pub(super) fn top(&self) -> usize {
        self.frames.len() - 1
    }

    /// A mutable handle to the innermost function frame.
    pub(super) fn frame(&mut self) -> &mut Frame {
        let i = self.top();
        &mut self.frames[i]
    }

    /// Enter a nested function frame (an arrow or function literal).
    pub(super) fn push_frame(&mut self) {
        self.frames.push(Frame::new());
    }

    /// Leave the innermost function frame.
    pub(super) fn pop_frame(&mut self) {
        self.frames.pop();
    }

    /// Enter a new lexical scope (a `{ .. }` block or a `for` head).
    pub(super) fn push_scope(&mut self) {
        self.frame().scopes.push(HashMap::new());
    }

    /// The per-iteration copies (`CreatePerIterationEnvironment`) of the
    /// innermost scope's captured bindings, in ascending local order: an
    /// ordinary frame's boxed cell local is replaced by a fresh cell holding
    /// its current value; an `env_backed` frame's env slot of a captured
    /// binding is re-pointed at such a cell ([`IrNode::EnvStore`]).
    pub(super) fn per_iteration_copies(&self) -> Vec<IrStmt> {
        let Some(frame) = self.frames.last() else {
            return Vec::new();
        };
        let mut bindings: Vec<&Binding> = frame
            .scopes
            .last()
            .into_iter()
            .flat_map(|scope| scope.values())
            .filter(|b| {
                b.module.is_none()
                    && match b.env_slot {
                        Some(_) => self.shared.captured.contains(&b.id),
                        None => b.cell,
                    }
            })
            .collect();
        bindings.sort_unstable_by_key(|b| b.local);
        bindings
            .into_iter()
            .map(|b| match b.env_slot {
                Some(slot) => IrStmt::Expr(IrNode::EnvStore {
                    slot,
                    value: Box::new(IrNode::CellNew(Box::new(IrNode::CellGet(Box::new(
                        IrNode::EnvLoad(slot),
                    ))))),
                }),
                None => IrStmt::Expr(IrNode::Assign {
                    local: b.local,
                    value: Box::new(IrNode::CellNew(Box::new(IrNode::CellGet(Box::new(
                        IrNode::Local(b.local),
                    ))))),
                }),
            })
            .collect()
    }

    /// Whether the binding at env slot `slot` of the current (`env_backed`)
    /// frame takes a fresh cell where it is declared: a closure captures it
    /// and it is declared inside a loop body of this frame, so the frame cell
    /// pre-created by the constructor would be shared by every iteration's
    /// closures.
    pub(super) fn fresh_env_cell(&self, slot: u32) -> bool {
        let Some(frame) = self.frames.last() else {
            return false;
        };
        frame.loopable > 0
            && usize::try_from(slot)
                .ok()
                .and_then(|i| frame.env.get(i))
                .is_some_and(|id| self.shared.captured.contains(id))
    }

    /// The store giving the env-slot binding at `slot` its value `value` at
    /// its declaration: a fresh cell ([`Self::fresh_env_cell`]) or the
    /// pre-created frame cell.
    pub(super) fn env_binding_init(&self, slot: u32, value: IrNode) -> IrNode {
        if self.fresh_env_cell(slot) {
            IrNode::EnvStore {
                slot,
                value: Box::new(IrNode::CellNew(Box::new(value))),
            }
        } else {
            IrNode::CellSet {
                cell: Box::new(IrNode::EnvLoad(slot)),
                value: Box::new(value),
            }
        }
    }

    /// Leave the innermost lexical scope, discarding its name bindings.
    pub(super) fn pop_scope(&mut self) {
        self.frame().scopes.pop();
    }

    /// `break` nesting of the current frame.
    pub(super) fn breakable(&self) -> u32 {
        self.frames.last().map_or(0, |f| f.breakable)
    }

    pub(super) fn breakable_inc(&mut self) {
        self.frame().breakable += 1;
    }

    pub(super) fn breakable_dec(&mut self) {
        let frame = self.frame();
        frame.breakable = frame.breakable.saturating_sub(1);
    }

    /// `continue` nesting of the current frame (loop bodies only).
    pub(super) fn loopable(&self) -> u32 {
        self.frames.last().map_or(0, |f| f.loopable)
    }

    pub(super) fn loopable_inc(&mut self) {
        self.frame().loopable += 1;
    }

    pub(super) fn loopable_dec(&mut self) {
        let frame = self.frame();
        frame.loopable = frame.loopable.saturating_sub(1);
    }

    /// Allocate a fresh label id for a labeled statement in the current frame.
    pub(super) fn fresh_label(&mut self) -> u32 {
        let frame = self.frame();
        let id = frame.next_label;
        frame.next_label += 1;
        id
    }

    /// Register each of `names` as labeling the statement with `id` for the
    /// duration of that statement, then run `f`, then remove the labels. `is_loop`
    /// records whether the statement is an iteration statement (a `continue`
    /// target). A labeled `break`/`continue` lowered inside `f` resolves its name
    /// to `id` via [`Self::label_id`].
    pub(super) fn with_labels<T>(
        &mut self,
        names: &[&str],
        id: u32,
        is_loop: bool,
        f: impl FnOnce(&mut Self) -> T,
    ) -> T {
        let labels = &mut self.frame().labels;
        labels.extend(names.iter().map(|&name| (name.to_owned(), id, is_loop)));
        let result = f(self);
        let labels = &mut self.frame().labels;
        labels.truncate(labels.len() - names.len());
        result
    }

    /// The `(label id, is_loop)` a statement label resolves to in the current
    /// frame, or `None` when no active label has that name.
    pub(super) fn label_id(&self, name: &str) -> Option<(u32, bool)> {
        self.frames
            .last()?
            .labels
            .iter()
            .rev()
            .find(|(n, _, _)| n == name)
            .map(|&(_, id, is_loop)| (id, is_loop))
    }

    /// Allocate a fresh anonymous local in the current frame.
    pub(super) fn fresh(&mut self) -> u32 {
        let frame = self.frame();
        let idx = frame.next;
        frame.next += 1;
        idx
    }

    /// Allocate a fresh local for `name`, binding it in the innermost scope with
    /// the given mutability and [`binding_id`]. If capture analysis marked the
    /// id captured, the binding is a boxed cell (its local holds a cell pointer).
    pub(super) fn declare(&mut self, name: &str, mutable: bool, id: u32) -> u32 {
        let idx = self.fresh();
        let env_backed = self.frame().env_backed;
        // A module binding (declared in the outermost scope of `main` or a module
        // body and referenced by a top-level function) lives in its module cell,
        // not a local.
        let module = if self.module_frame == Some(self.top()) && self.frame().scopes.len() == 1 {
            self.shared.module_slots.get(name).copied()
        } else {
            None
        };
        // An `env_backed` (generator) frame boxes EVERY binding into an env cell so
        // it survives across a `yield`, and a generator constructor's frame boxes
        // every parameter binding for its body; an ordinary frame boxes only the
        // bindings capture analysis flagged.
        let cell = module.is_none()
            && (env_backed
                || self.frame().ctor == FnKind::Generator
                || self.shared.captured.contains(&id));
        // In an `env_backed` frame the cell lives at a fresh env slot (reached via
        // `EnvLoad`), not in a wasm local; the constructor pre-creates it.
        let env_slot = if env_backed && module.is_none() {
            let frame = self.frame();
            let slot = u32::try_from(frame.env.len()).unwrap_or(u32::MAX);
            frame.env.push(id);
            frame.env_index.insert(id, slot);
            Some(slot)
        } else {
            None
        };
        let frame = self.frame();
        let innermost = frame.scopes.len() - 1;
        frame.scopes[innermost].insert(
            name.to_owned(),
            Binding {
                local: idx,
                mutable,
                cell,
                id,
                module,
                env_slot,
            },
        );
        if cell {
            frame.cells.insert(idx);
            frame.by_id.insert(id, idx);
        }
        idx
    }

    /// Resolve `this` for the current frame: allocate the frame's `this`
    /// slot on first use (so a `this`-free function keeps its original local
    /// layout) and return its local index, or `None` in a non-function scope (the
    /// top-level `main` frame), where `this` has no binding. A prologue snapshot of
    /// the `__this` global into this slot is added by `build_function_body` when
    /// the slot was allocated.
    pub(super) fn ensure_this_local(&mut self) -> Option<u32> {
        if !self.frame().allows_this {
            return None;
        }
        if let Some(slot) = self.frame().this_local {
            return Some(slot);
        }
        let slot = self.fresh();
        self.frame().this_local = Some(slot);
        Some(slot)
    }

    /// Resolve `new.target` (DESIGN.md §7.6): the nearest non-arrow function's
    /// prologue snapshot, read directly in that function and captured BY VALUE
    /// (it is immutable) through each nested arrow's environment. `undefined` in
    /// a generator/async body (never constructed); `None` at top level.
    pub(super) fn resolve_new_target(&mut self) -> Option<IrNode> {
        let fi = self.frames.iter().rposition(|frame| !frame.arrow)?;
        if fi == 0 && self.main_ctx {
            return None;
        }
        if self.frames[fi].env_backed {
            return Some(IrNode::Undefined);
        }
        let local = if let Some(local) = self.frames[fi].new_target_local {
            local
        } else {
            let frame = &mut self.frames[fi];
            let local = frame.next;
            frame.next += 1;
            frame.new_target_local = Some(local);
            frame.by_id.insert(new_target_id(fi), local);
            local
        };
        if fi == self.top() {
            return Some(IrNode::Local(local));
        }
        Some(IrNode::EnvLoad(self.route_env(fi, new_target_id(fi))))
    }

    /// Allocate a hidden local in the current frame for a value captured BY
    /// VALUE into nested functions (like the `new.target` snapshot): the parent
    /// constructor and prototype of a class, or the class value itself. Returns
    /// the local and its synthetic binding id, read with [`Self::read_hidden`].
    /// The local must be assigned before any closure reading it is created.
    pub(super) fn hidden_local(&mut self) -> (u32, u32) {
        let n = self.shared.hidden_ids.get();
        self.shared.hidden_ids.set(n + 1);
        let id = 0xC000_0000 | n;
        let local = self.fresh();
        self.frame().by_id.insert(id, local);
        (local, id)
    }

    /// Read the hidden binding `id` declared in frame `frame` (see
    /// [`Self::hidden_local`]): its local there, else through the environment.
    pub(super) fn read_hidden(&mut self, frame: usize, id: u32) -> IrNode {
        if frame == self.top() {
            return self.frames[frame]
                .by_id
                .get(&id)
                .map_or(IrNode::Undefined, |&local| IrNode::Local(local));
        }
        IrNode::EnvLoad(self.route_env(frame, id))
    }

    /// Resolve the private name `#x` lexically (DESIGN.md §7.6) to a
    /// [`PrivateRef`]: the `%penv` read, what the name denotes and its `"#x"`
    /// text (an accessor also gets its receiver and value temps).
    pub(super) fn private_ref(&mut self, name: &PrivateName) -> anyhow::Result<PrivateRef> {
        let (frame, penv, kind, text) = self.private_slot(name)?;
        let env = self.read_hidden(frame, penv);
        let temps = matches!(kind, PrivateKind::Accessor { .. })
            .then(|| [self.fresh(), self.fresh(), self.fresh()]);
        Ok(PrivateRef {
            env,
            kind,
            name: text,
            temps,
        })
    }

    /// The innermost class body declaring `#x`: its frame, the hidden id of
    /// its `%penv`, what the name denotes and its `"#x"` text. A name no
    /// enclosing class body declares is a spanned error.
    pub(super) fn private_slot(
        &self,
        name: &PrivateName,
    ) -> anyhow::Result<(usize, u32, PrivateKind, JsStr)> {
        let text = JsStr::from(format!("#{}", name.name));
        let found = self.private_scopes.iter().rev().find_map(|scope| {
            scope
                .names
                .iter()
                .find(|(declared, _)| *declared == text)
                .map(|&(_, kind)| (scope.frame, scope.penv, kind))
        });
        let Some((frame, penv, kind)) = found else {
            return Err(CompileError::spanned(
                name.span,
                format!("private name {text} is not defined"),
            )
            .into());
        };
        Ok((frame, penv, kind, text))
    }

    /// Whether every frame above `frame` is an arrow (so `this` there is the
    /// one of `frame`).
    pub(super) fn only_arrows_above(&self, frame: usize) -> bool {
        self.frames[frame + 1..].iter().all(|f| f.arrow)
    }

    /// Resolve `arguments`: the nearest non-arrow function's `arguments`
    /// object, built in its prologue (allocated on first reference) and captured
    /// BY VALUE through each nested arrow's environment (the binding is never
    /// reassigned). A generator/async body reads its constructor's (the frame
    /// enclosing it), built when it is called, so it survives every suspend.
    /// `Err` with the diagnostic at top level.
    pub(super) fn resolve_arguments(&mut self) -> Result<IrNode, &'static str> {
        let fi = self
            .frames
            .iter()
            .rposition(|frame| !frame.arrow && !frame.env_backed)
            .unwrap_or(0);
        if fi == 0 && self.main_ctx {
            return Err("`arguments` is only valid inside a function");
        }
        let local = if let Some(local) = self.frames[fi].arguments_local {
            local
        } else {
            let frame = &mut self.frames[fi];
            let local = frame.next;
            frame.next += 1;
            frame.arguments_local = Some(local);
            frame.by_id.insert(arguments_id(fi), local);
            local
        };
        if fi == self.top() {
            return Ok(IrNode::Local(local));
        }
        Ok(IrNode::EnvLoad(self.route_env(fi, arguments_id(fi))))
    }

    /// The current frame's snapshot of the `__spread_args` global, allocated
    /// on first use (the prologue snapshot is added by `build_function_body`).
    pub(super) fn spread_args_local(&mut self) -> u32 {
        if let Some(local) = self.frame().spread_args_local {
            return local;
        }
        let local = self.fresh();
        self.frame().spread_args_local = Some(local);
        local
    }

    /// Whether the local `idx` in the current frame is a boxed cell.
    pub(super) fn is_cell(&self, idx: u32) -> bool {
        self.frames.last().is_some_and(|f| f.cells.contains(&idx))
    }

    /// The environment slot of the binding holding `local` in the current frame,
    /// when that frame is `env_backed` (a generator). `None` for an
    /// ordinary frame or a non-binding local.
    pub(super) fn env_slot_for_local(&self, local: u32) -> Option<u32> {
        let frame = self.frames.last()?;
        if !frame.env_backed {
            return None;
        }
        frame
            .scopes
            .iter()
            .rev()
            .find_map(|scope| scope.values().find(|b| b.local == local))
            .and_then(|b| b.env_slot)
    }

    /// The module-cell slot of the binding holding `local` in the current frame,
    /// when it is a module binding (see [`Shared::module_slots`]).
    pub(super) fn module_slot_for_local(&self, local: u32) -> Option<u32> {
        self.frames
            .last()?
            .scopes
            .iter()
            .rev()
            .find_map(|scope| scope.values().find(|b| b.local == local))
            .and_then(|b| b.module)
    }

    /// Resolve a module binding from a top-level function body, where `main`'s
    /// frame is absent, or from a closure nested in `main` lowered before the
    /// binding's declaration (a forward reference). Either may run before the
    /// declaration, so the cell pointer is guarded: while the cell still holds the
    /// TDZ hole, any read or write throws a `ReferenceError`.
    fn resolve_module(&self, name: &str) -> Option<Resolved> {
        if self.main_ctx && self.frames.len() == 1 {
            return None;
        }
        let slot = *self.shared.module_slots.get(name)?;
        let mutable = *self.shared.module_mutable.get(name)?;
        Some(Resolved {
            kind: AccessKind::Cell(tdz_guard(IrNode::ModuleCell(slot), name)),
            mutable,
        })
    }

    /// Resolve `name` to a binding imported from another module.
    fn resolve_import(&self, name: &str) -> Option<Resolved> {
        let import = self.shared.imports.get(name)?;
        let cell = IrNode::ModuleCell(import.slot);
        Some(Resolved {
            kind: AccessKind::Cell(if import.guard {
                // The hidden name of `ns.x` ends in the export's name.
                tdz_guard(cell, name.rsplit('.').next().unwrap_or(name))
            } else {
                cell
            }),
            mutable: false,
        })
    }

    /// Resolve `name` to a lexical top-level binding of an earlier preload
    /// script, unless a top-level function of this program shadows it. Its
    /// script completed, so it is initialized.
    fn resolve_earlier(&self, name: &str) -> Option<Resolved> {
        if self.shared.pristine || self.shared.funcs.contains_key(name) {
            return None;
        }
        let &(slot, mutable) = self.shared.earlier.get(name)?;
        Some(Resolved {
            kind: AccessKind::Cell(IrNode::ModuleCell(slot)),
            mutable,
        })
    }

    /// The binding a `var` declaration of `name` assigns (DESIGN.md §7.1):
    /// the one hoisted on entry to the function or script, or an enclosing
    /// catch parameter of that name (Annex B), which shadows it; a top-level
    /// `var` that is a global-object property assigns that property.
    pub(super) fn var_target(&mut self, name: &str) -> Resolved {
        self.resolve(name).unwrap_or_else(|| Resolved {
            kind: AccessKind::Global(GlobalRef::new(name)),
            mutable: true,
        })
    }

    /// Whether `name` is already a var-scoped binding (a parameter or
    /// function declaration) of the current function — for a generator body,
    /// including its constructor's parameters — so a body `var` of that name
    /// reuses it.
    pub(super) fn own_var_binding(&self, name: &str) -> bool {
        let top = self.top();
        let Some((fi, binding)) = self.find_binding(name) else {
            return false;
        };
        let own = fi == top || (fi + 1 == top && self.frames[top].env_backed);
        own && self.frames[fi].var_ids.contains(&binding.id)
    }

    /// The top-level function declaration `name` refers to by its static
    /// identity (a direct call, its static function object): always, unless
    /// declarations are global-object properties and that property may
    /// change (`name` is not `sealed`).
    pub(super) fn decl_func(&self, name: &str) -> Option<&FnSig> {
        self.shared
            .funcs
            .get(name)
            .filter(|sig| sig.imported || !self.shared.global_decls || self.sealed(name))
    }

    /// Mark the current frame `env_backed`: every binding it declares becomes an
    /// env cell reached via `EnvLoad`, and [`Self::env_layout`] returns the frame
    /// slots. Used to lower a generator body.
    pub(super) fn set_env_backed(&mut self) {
        self.frame().env_backed = true;
    }

    /// `this` in a generator/async (`env_backed`) body: the frame's `this`
    /// cell (allocated on first use), which the generator constructor seeds
    /// with its call's receiver so it survives every suspend. `None` in an
    /// ordinary frame.
    pub(super) fn generator_this(&mut self) -> Option<IrNode> {
        let frame = self.frame();
        if !frame.env_backed {
            return None;
        }
        let slot = if let Some(slot) = frame.gen_this {
            slot
        } else {
            let slot = u32::try_from(frame.env.len()).unwrap_or(u32::MAX);
            frame.env.push(u32::MAX);
            frame.gen_this = Some(slot);
            slot
        };
        Some(IrNode::CellGet(Box::new(IrNode::EnvLoad(slot))))
    }

    /// `this` outside any function: the global object in a script,
    /// `undefined` in a module.
    pub(super) fn top_level_this(&self) -> IrNode {
        if self.shared.module {
            IrNode::Undefined
        } else {
            IrNode::Intrinsic(GlobalIntrinsic::Global)
        }
    }

    /// `this` inside an arrow (DESIGN.md §7.4): the `this` of the nearest
    /// enclosing non-arrow function, never the arrow's own receiver. An
    /// ordinary function's snapshot is captured BY VALUE (it is never
    /// reassigned); a generator/async body's `this` cell is captured by
    /// reference. At top level see [`Self::top_level_this`]. `None` outside an
    /// arrow (the current frame binds its own `this`).
    pub(super) fn lexical_this(&mut self) -> Option<IrNode> {
        let top = self.top();
        let fi = self.frames.iter().rposition(|frame| !frame.arrow)?;
        if fi == top {
            return None;
        }
        if fi == 0 && self.main_ctx {
            return Some(self.top_level_this());
        }
        let id = this_id(fi);
        if self.frames[fi].env_backed {
            let frame = &mut self.frames[fi];
            let slot = if let Some(slot) = frame.gen_this {
                slot
            } else {
                let slot = u32::try_from(frame.env.len()).unwrap_or(u32::MAX);
                frame.env.push(u32::MAX);
                frame.gen_this = Some(slot);
                slot
            };
            if !frame.env_index.contains_key(&id) {
                let local = frame.next;
                frame.next += 1;
                frame.env_index.insert(id, slot);
                frame.by_id.insert(id, local);
            }
            return Some(IrNode::CellGet(Box::new(IrNode::EnvLoad(
                self.route_env(fi, id),
            ))));
        }
        let frame = &mut self.frames[fi];
        let local = if let Some(local) = frame.this_local {
            local
        } else {
            let local = frame.next;
            frame.next += 1;
            frame.this_local = Some(local);
            local
        };
        frame.by_id.insert(id, local);
        Some(IrNode::EnvLoad(self.route_env(fi, id)))
    }

    /// Find the binding a name resolves to: the frame index it lives in and its
    /// [`Binding`] (walking innermost scope/frame outward), or `None`.
    fn find_binding(&self, name: &str) -> Option<(usize, Binding)> {
        for (fi, frame) in self.frames.iter().enumerate().rev() {
            for scope in frame.scopes.iter().rev() {
                if let Some(binding) = scope.get(name) {
                    return Some((fi, *binding));
                }
            }
        }
        None
    }

    /// Ensure every frame between the declaring frame and the current frame
    /// carries an environment slot for `id` (transitive capture), returning the
    /// current frame's env slot for it.
    fn route_env(&mut self, binding_frame: usize, id: u32) -> u32 {
        let top = self.top();
        let mut slot = 0;
        for frame in &mut self.frames[binding_frame + 1..=top] {
            slot = if let Some(&existing) = frame.env_index.get(&id) {
                existing
            } else {
                let new_slot = u32::try_from(frame.env.len()).unwrap_or(u32::MAX);
                frame.env.push(id);
                frame.env_index.insert(id, new_slot);
                new_slot
            };
        }
        slot
    }

    /// Resolve a name to a [`Resolved`] access, or `None` if it is not bound in
    /// any frame nor a module binding (the caller then tries top-level functions /
    /// `undefined`).
    pub(super) fn resolve(&mut self, name: &str) -> Option<Resolved> {
        let Some((fi, binding)) = self.find_binding(name) else {
            return self
                .resolve_module(name)
                .or_else(|| self.resolve_import(name))
                .or_else(|| self.resolve_earlier(name));
        };
        // A parameter or block-scoped binding still in its TDZ (DESIGN.md
        // §7.1, §7.4): a reference from its own frame runs before the binding,
        // so it throws outright; a closure may run later, so it checks the
        // cell for the hole.
        let pending = self.frames[fi]
            .binding
            .as_ref()
            .is_some_and(|b| b.pending.contains(&binding.id))
            || self.frames[fi].lexical_tdz.contains(&binding.id);
        if pending && fi == self.top() {
            return Some(Resolved {
                kind: AccessKind::Cell(IrNode::Throw(Box::new(reference_error(&format!(
                    "Cannot access '{name}' before initialization"
                ))))),
                mutable: binding.mutable,
            });
        }
        let kind = if let Some(slot) = binding.module {
            // `main` (or an arrow/method nested in it) reads its module binding
            // directly once lowered past the declaration.
            let ptr = IrNode::ModuleCell(slot);
            AccessKind::Cell(if pending { tdz_guard(ptr, name) } else { ptr })
        } else if fi == self.top() {
            if let Some(slot) = binding.env_slot {
                // A generator local: its cell lives in this frame's own
                // environment, reached via `EnvLoad`, so it survives a `yield`.
                AccessKind::Cell(IrNode::EnvLoad(slot))
            } else if binding.cell {
                AccessKind::Cell(IrNode::Local(binding.local))
            } else {
                AccessKind::Plain(binding.local)
            }
        } else {
            // Captured from an enclosing frame: reached through this frame's env.
            if self.frames[fi].lexical_tdz.contains(&binding.id) {
                self.frames[fi].lexical_early.insert(binding.id);
            }
            let slot = self.route_env(fi, binding.id);
            let ptr = IrNode::EnvLoad(slot);
            if pending {
                AccessKind::Cell(tdz_guard(ptr, name))
            } else {
                AccessKind::Cell(ptr)
            }
        };
        Some(Resolved {
            kind,
            mutable: binding.mutable,
        })
    }

    /// Resolve `name` as an assignment target: a binding, else a property of
    /// the global object (DESIGN.md §6.4). A top-level function declaration is not
    /// assignable, and `eval`/`arguments` are not assignment targets in strict
    /// code (an early `SyntaxError`).
    pub(super) fn resolve_target(
        &mut self,
        name: &str,
        span: swc_common::Span,
    ) -> anyhow::Result<Resolved> {
        if matches!(name, "eval" | "arguments") {
            return Err(CompileError::spanned(
                span,
                format!("cannot assign to `{name}` in strict mode"),
            )
            .into());
        }
        if let Some(resolved) = self.resolve(name) {
            return Ok(resolved);
        }
        if let Some(sig) = self.decl_func(name) {
            if sig.imported {
                return Ok(Resolved {
                    kind: AccessKind::Cell(IrNode::CellNew(Box::new(IrNode::DeclFunc(
                        sig.index - 1,
                    )))),
                    mutable: false,
                });
            }
            return Err(CompileError::spanned(
                span,
                format!("cannot assign to function declaration: {name}"),
            )
            .into());
        }
        Ok(Resolved {
            kind: AccessKind::Global(GlobalRef::new(name)),
            mutable: true,
        })
    }

    /// Whether the unshadowed global `name` holds its initial value.
    pub(super) fn sealed(&self, name: &str) -> bool {
        self.shared.pristine || self.shared.globals.sealed(name)
    }

    /// The read of `name` when it resolves to no binding nor declaration: the
    /// intrinsic's constant address when `sealed(name)` holds for a known
    /// global, else a global-object lookup that throws on a miss.
    pub(super) fn global_read(&self, name: &str) -> IrNode {
        match GlobalIntrinsic::from_name(name) {
            Some(global) if self.sealed(name) => IrNode::Intrinsic(global),
            _ => Self::read_of(AccessKind::Global(GlobalRef::new(name))),
        }
    }

    /// Whether `name.m(..)` / `name.k` keep the inline namespace code: `name`
    /// is the unshadowed global, sealed and never escaping.
    pub(super) fn inline_namespace(&mut self, name: &str) -> bool {
        self.resolve(name).is_none() && self.decl_func(name).is_none() && self.inline_global(name)
    }

    /// [`Self::inline_namespace`] for a `name` that no binding shadows.
    pub(super) fn inline_global(&self, name: &str) -> bool {
        self.shared.pristine || self.shared.globals.inline(name)
    }

    /// The read expression for a resolved access.
    pub(super) fn read_of(kind: AccessKind) -> IrNode {
        match kind {
            AccessKind::Plain(local) => IrNode::Local(local),
            AccessKind::Cell(ptr) => IrNode::CellGet(Box::new(ptr)),
            AccessKind::Global(global) => IrNode::GlobalGet {
                global,
                typeof_operand: false,
            },
        }
    }

    /// The write expression for a resolved access, yielding the stored value.
    pub(super) fn write_of(kind: AccessKind, value: IrNode) -> IrNode {
        match kind {
            AccessKind::Plain(local) => IrNode::Assign {
                local,
                value: Box::new(value),
            },
            AccessKind::Cell(ptr) => IrNode::CellSet {
                cell: Box::new(ptr),
                value: Box::new(value),
            },
            AccessKind::Global(global) => IrNode::GlobalSet {
                global,
                value: Box::new(value),
            },
        }
    }

    /// The assignment of `value` to a resolved binding, yielding it. Assigning
    /// to a constant throws once `value` is evaluated.
    pub(super) fn write_to(target: Resolved, value: IrNode) -> IrNode {
        if target.mutable {
            return Self::write_of(target.kind, value);
        }
        let mut stmts = vec![IrStmt::Expr(value)];
        if matches!(target.kind, AccessKind::Cell(_)) {
            // In its TDZ the binding throws a `ReferenceError` instead.
            stmts.push(IrStmt::Expr(Self::read_of(target.kind)));
        }
        IrNode::Block {
            stmts,
            value: Box::new(IrNode::Throw(Box::new(type_error(IrNode::Str(
                "Assignment to constant variable.".into(),
            ))))),
        }
    }

    /// The source expression yielding the boxed-cell pointer for captured
    /// binding `id`, evaluated in the current (enclosing) frame while building an
    /// inner function's environment: a `Local` when this frame declares the
    /// cell, else an `EnvLoad` from this frame's own environment (routing the
    /// capture transitively out to the declaring frame). An `env_backed`
    /// (generator) frame keeps its own cells in its environment, not in locals.
    pub(super) fn capture_source(&mut self, id: u32) -> IrNode {
        let top = self.top();
        if let Some(&local) = self.frames[top].by_id.get(&id) {
            if self.frames[top].env_backed
                && let Some(&slot) = self.frames[top].env_index.get(&id)
            {
                return IrNode::EnvLoad(slot);
            }
            return IrNode::Local(local);
        }
        let declaring = (0..top).find(|&fi| self.frames[fi].by_id.contains_key(&id));
        let slot = match declaring {
            Some(df) => self.route_env(df, id),
            None => self.frames[top].env_index.get(&id).copied().unwrap_or(0),
        };
        IrNode::EnvLoad(slot)
    }
}

/// The cell pointer `ptr` of binding `name` guarded against the TDZ hole:
/// while the cell holds it, any read or write throws a `ReferenceError`.
fn tdz_guard(ptr: IrNode, name: &str) -> IrNode {
    IrNode::Ternary {
        cond: Box::new(IrNode::IsHole(Box::new(IrNode::CellGet(Box::new(
            ptr.clone(),
        ))))),
        then_branch: Box::new(IrNode::Throw(Box::new(reference_error(&format!(
            "Cannot access '{name}' before initialization"
        ))))),
        else_branch: Box::new(ptr),
    }
}

/// The synthetic binding id of the `new.target` snapshot of the function at
/// frame depth `frame`: above every source offset (a [`binding_id`]), unique
/// among the frames enclosing a capture.
fn new_target_id(frame: usize) -> u32 {
    0x8000_0000 | u32::try_from(frame).unwrap_or(0)
}

/// The synthetic binding id of the `this` of the function at frame depth
/// `frame`, distinct from every [`new_target_id`] and [`arguments_id`].
fn this_id(frame: usize) -> u32 {
    0xA000_0000 | u32::try_from(frame).unwrap_or(0)
}

/// The synthetic binding id of the `arguments` object of the function at frame
/// depth `frame`, distinct from every [`new_target_id`].
fn arguments_id(frame: usize) -> u32 {
    0xC000_0000 | u32::try_from(frame).unwrap_or(0)
}
