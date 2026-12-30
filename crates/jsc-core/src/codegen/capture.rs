#[allow(clippy::wildcard_imports)]
use super::*;

/// The unique id of a binding: the byte offset of its declaring identifier in
/// the source. Because a declaration identifier occupies a unique source span,
/// this identifies the binding independently of scope or traversal order, so
/// the capture-analysis pass and the lowering pass agree on which bindings are
/// captured without threading any shared counter between them.
pub(super) fn binding_id(ident: &swc_ecma_ast::BindingIdent) -> u32 {
    ident.id.span.lo.0
}

/// Compute the capture analysis: the set of captured binding ids and the
/// names of the top-level bindings referenced by top-level function declarations.
///
/// A binding is captured when it is referenced from inside a nested
/// function/arrow, i.e. the reference resolves across at least one function
/// boundary. Top-level function declarations are analyzed NESTED under the
/// `main` frame: a reference inside a declaration's body (or anything nested in
/// it) that resolves into `main`'s outermost scope records the name as a
/// **module binding**, which lowering stores in a module cell reachable from
/// every function. Top-level function NAMES are not entered as bindings, so a
/// call to a sibling top-level function is a static reference, not a capture.
/// Nested arrows and function expressions/declarations push a further scope.
/// Every lexical top-level binding of a `preload` script is a module binding:
/// the programs after it may name it. So are the bindings `shared` with other
/// modules.
pub(super) fn analyze_captures(
    top_stmts: &[&Stmt],
    fn_decls: &[&FnDecl],
    top_vars: &[(String, u32)],
    preload: bool,
    shared: &HashSet<String>,
) -> CaptureAnalysis {
    let mut resolver = CaptureResolver::default();
    // `main`'s outermost-scope bindings and their mutability, known up front so a
    // closure referencing one declared LATER in the program resolves to it.
    for stmt in top_stmts {
        match stmt {
            Stmt::Decl(Decl::Var(v)) if v.kind != VarDeclKind::Var => {
                let mut names = std::collections::HashSet::new();
                for d in &v.decls {
                    pat_names(&d.name, &mut names);
                }
                for name in names {
                    resolver
                        .top_bindings
                        .insert(name, v.kind != VarDeclKind::Const);
                }
            }
            Stmt::Decl(Decl::Using(u)) => {
                let mut names = std::collections::HashSet::new();
                for d in &u.decls {
                    pat_names(&d.name, &mut names);
                }
                for name in names {
                    resolver.top_bindings.insert(name, false);
                }
            }
            Stmt::Decl(Decl::Class(c)) => {
                resolver
                    .top_bindings
                    .insert(c.ident.sym.as_ref().to_owned(), true);
            }
            _ => {}
        }
    }
    resolver.enter_function();
    // The hoisted top-level `var`s bind before any statement (none when they
    // are global-object properties).
    for (name, id) in top_vars {
        resolver.top_bindings.insert(name.clone(), true);
        resolver.declare(name, *id);
        resolver.var_ids.insert(*id);
    }
    for stmt in top_stmts {
        resolver.stmt(stmt);
    }
    // Analyze each top-level function body NESTED under `main` (frame 0), after
    // all of `main`'s own bindings are declared (so a captured `let`/`const`
    // resolves regardless of source order, matching function-declaration
    // hoisting). A reference reaching `main` records a module binding.
    resolver.in_top_fn = true;
    for fn_decl in fn_decls {
        resolver.function(
            &fn_decl.function.params,
            fn_decl.function.body.as_ref().map(|b| &b.stmts),
        );
    }
    resolver.exit_function();
    let mut names: Vec<String> = if preload {
        resolver.top_bindings.keys().cloned().collect()
    } else {
        shared.iter().cloned().collect()
    };
    names.sort_unstable();
    for name in names {
        resolver.add_module_name(&name);
    }
    let module_mutable = resolver
        .module_names
        .iter()
        .map(|name| {
            let mutable = resolver.top_bindings.get(name).copied().unwrap_or(true);
            (name.clone(), mutable)
        })
        .collect();
    CaptureAnalysis {
        captured: resolver.captured,
        module_mutable,
        module_names: resolver.module_names,
    }
}

/// Collect every identifier a (possibly destructuring) binding pattern binds.
pub(super) fn pat_names(pat: &Pat, names: &mut impl Extend<String>) {
    match pat {
        Pat::Ident(ident) => {
            names.extend([ident.id.sym.as_ref().to_owned()]);
        }
        Pat::Array(arr) => {
            for elem in arr.elems.iter().flatten() {
                pat_names(elem, names);
            }
        }
        Pat::Object(obj) => {
            for prop in &obj.props {
                match prop {
                    ObjectPatProp::KeyValue(kv) => pat_names(&kv.value, names),
                    ObjectPatProp::Assign(assign) => {
                        names.extend([assign.key.id.sym.as_ref().to_owned()]);
                    }
                    ObjectPatProp::Rest(rest) => pat_names(&rest.arg, names),
                }
            }
        }
        Pat::Rest(rest) => pat_names(&rest.arg, names),
        Pat::Assign(assign) => pat_names(&assign.left, names),
        Pat::Expr(_) | Pat::Invalid(_) => {}
    }
}

impl CaptureResolver {
    fn enter_function(&mut self) {
        self.frames.push(vec![HashMap::new()]);
    }

    fn exit_function(&mut self) {
        self.frames.pop();
    }

    pub(super) fn push_scope(&mut self) {
        if let Some(frame) = self.frames.last_mut() {
            frame.push(HashMap::new());
        }
    }

    pub(super) fn pop_scope(&mut self) {
        if let Some(frame) = self.frames.last_mut() {
            frame.pop();
        }
    }

    pub(super) fn declare(&mut self, name: &str, id: u32) {
        if let Some(scope) = self.frames.last_mut().and_then(|f| f.last_mut()) {
            scope.insert(name.to_owned(), id);
        }
    }

    /// Analyze a function's parameters and body in the current (fresh)
    /// function frame, mirroring [`LowerCtx::declare_params`] /
    /// [`LowerCtx::bind_params`]: every parameter name is declared first (a
    /// default may reference a later parameter, in its TDZ, or a closure may
    /// capture one), then the parameter expressions are analyzed. With
    /// parameter expressions, a body `var` redeclaring a parameter is a
    /// separate binding declared on entry (see [`LowerCtx::bind_var_copies`]).
    fn params_and_body(&mut self, params: &[&Pat], body: AnalyzeBody<'_>) {
        let mut names = Vec::new();
        for pat in params {
            pat_bindings(pat, &mut names);
        }
        for (name, id) in &names {
            self.declare(name, *id);
            self.var_ids.insert(*id);
        }
        for pat in params {
            self.pat_exprs(pat);
        }
        match body {
            AnalyzeBody::Block(stmts) => {
                let copies = has_param_expressions(params);
                let fns = fn_decl_names(stmts);
                for (name, id) in hoisted_vars(stmts) {
                    let param = names.iter().any(|(p, _)| *p == name);
                    if fns.contains(name.as_str()) || (param && !copies) {
                        continue;
                    }
                    self.declare(&name, id);
                    self.var_ids.insert(id);
                }
                self.stmts(stmts);
            }
            AnalyzeBody::Expr(e) => self.expr(e),
        }
    }

    /// Analyze the expressions of a parameter pattern (its defaults).
    fn pat_exprs(&mut self, pat: &Pat) {
        match pat {
            Pat::Array(arr) => {
                for elem in arr.elems.iter().flatten() {
                    self.pat_exprs(elem);
                }
            }
            Pat::Object(obj) => {
                for prop in &obj.props {
                    match prop {
                        ObjectPatProp::KeyValue(kv) => {
                            if let PropName::Computed(key) = &kv.key {
                                self.expr(&key.expr);
                            }
                            self.pat_exprs(&kv.value);
                        }
                        ObjectPatProp::Assign(assign) => {
                            if let Some(default) = &assign.value {
                                self.expr(default);
                            }
                        }
                        ObjectPatProp::Rest(rest) => self.pat_exprs(&rest.arg),
                    }
                }
            }
            Pat::Rest(rest) => self.pat_exprs(&rest.arg),
            Pat::Assign(assign) => {
                self.pat_exprs(&assign.left);
                self.expr(&assign.right);
            }
            Pat::Ident(_) | Pat::Expr(_) | Pat::Invalid(_) => {}
        }
    }

    /// A `var` declaration of `name` assigns the binding hoisted on entry to
    /// the function or script (or an enclosing catch parameter of that name,
    /// see [`LowerCtx::var_target`]); it declares nothing.
    fn declare_var(&mut self, name: &str) {
        self.reference(name);
    }

    /// Declare every binding introduced by a (possibly destructuring) pattern,
    /// mirroring [`LowerCtx::lower_binding_pattern`] so a nested closure that
    /// references a destructured binding marks it captured. A default expression
    /// is analyzed in place (it may reference outer bindings). Holes and rest
    /// targets recurse; unsupported pattern kinds simply bind nothing (lowering
    /// rejects them with a span).
    fn declare_pat(&mut self, pat: &Pat, var: bool) {
        match pat {
            Pat::Ident(ident) => {
                self.declare_binding(ident.id.sym.as_ref(), binding_id(ident), var);
            }
            Pat::Array(arr) => {
                for elem in arr.elems.iter().flatten() {
                    self.declare_pat(elem, var);
                }
            }
            Pat::Object(obj) => {
                for prop in &obj.props {
                    match prop {
                        ObjectPatProp::KeyValue(kv) => self.declare_pat(&kv.value, var),
                        ObjectPatProp::Assign(assign) => {
                            if let Some(default) = &assign.value {
                                self.expr(default);
                            }
                            self.declare_binding(
                                assign.key.id.sym.as_ref(),
                                binding_id(&assign.key),
                                var,
                            );
                        }
                        ObjectPatProp::Rest(rest) => self.declare_pat(&rest.arg, var),
                    }
                }
            }
            Pat::Rest(rest) => self.declare_pat(&rest.arg, var),
            Pat::Assign(assign) => {
                self.expr(&assign.right);
                self.declare_pat(&assign.left, var);
            }
            _ => {}
        }
    }

    /// Declare `name` as a `var` ([`Self::declare_var`]) or a lexical binding.
    fn declare_binding(&mut self, name: &str, id: u32, var: bool) {
        if var {
            self.declare_var(name);
        } else {
            self.declare(name, id);
        }
    }

    /// Record every simple-identifier target of a destructuring assignment
    /// (`[o] = ..`, `({o} = ..)`) as referenced.
    fn mark_assign_target_pat(&mut self, pat: &AssignTargetPat) {
        match pat {
            AssignTargetPat::Array(arr) => self.mark_array_pat(arr),
            AssignTargetPat::Object(obj) => self.mark_object_pat(obj),
            AssignTargetPat::Invalid(_) => {}
        }
    }

    /// Record every simple-identifier binding within an assignment/destructuring
    /// pattern as referenced; member targets and defaults are
    /// analyzed as ordinary expressions.
    fn mark_pat(&mut self, pat: &Pat) {
        match pat {
            Pat::Ident(ident) => self.mark_assigned(&ident.id),
            Pat::Array(arr) => self.mark_array_pat(arr),
            Pat::Object(obj) => self.mark_object_pat(obj),
            Pat::Rest(rest) => self.mark_pat(&rest.arg),
            Pat::Assign(assign) => {
                self.mark_pat(&assign.left);
                self.expr(&assign.right);
            }
            Pat::Expr(expr) => match strip_parens(expr) {
                Expr::Ident(ident) => self.mark_assigned(ident),
                other => self.expr(other),
            },
            Pat::Invalid(_) => {}
        }
    }

    fn mark_assigned(&mut self, ident: &Ident) {
        self.reference(ident.sym.as_ref());
    }

    fn mark_array_pat(&mut self, arr: &ArrayPat) {
        for elem in arr.elems.iter().flatten() {
            self.mark_pat(elem);
        }
    }

    fn mark_object_pat(&mut self, obj: &ObjectPat) {
        for prop in &obj.props {
            match prop {
                ObjectPatProp::KeyValue(kv) => self.mark_pat(&kv.value),
                ObjectPatProp::Assign(assign) => {
                    self.mark_assigned(&assign.key.id);
                    if let Some(default) = &assign.value {
                        self.expr(default);
                    }
                }
                ObjectPatProp::Rest(rest) => self.mark_pat(&rest.arg),
            }
        }
    }

    /// Resolve a name reference; if it binds in an enclosing function frame,
    /// mark that binding captured. When the reference reaches the `main` frame
    /// (0) from within a top-level function declaration, the name is also
    /// recorded as a module binding. A closure nested in `main` referencing a
    /// `main` outermost-scope binding not yet declared (it appears LATER in the
    /// program) records a module binding too: the closure reaches it through the
    /// TDZ-guarded module cell.
    fn reference(&mut self, name: &str) {
        let top = self.frames.len().saturating_sub(1);
        for (fi, frame) in self.frames.iter().enumerate().rev() {
            for scope in frame.iter().rev() {
                if let Some(&id) = scope.get(name) {
                    if fi != top {
                        self.captured.insert(id);
                        if fi == 0 && self.in_top_fn {
                            self.add_module_name(name);
                        }
                    }
                    return;
                }
            }
        }
        if top > 0 && !self.in_top_fn && self.top_bindings.contains_key(name) {
            self.add_module_name(name);
        }
    }

    fn add_module_name(&mut self, name: &str) {
        if !self.module_names.iter().any(|n| n == name) {
            self.module_names.push(name.to_owned());
        }
    }

    /// Analyze a statement for scoping and references, mirroring
    /// [`LowerCtx::lower_stmt`].
    #[allow(clippy::too_many_lines)]
    fn stmt(&mut self, stmt: &Stmt) {
        match stmt {
            Stmt::Expr(e) => self.expr(&e.expr),
            Stmt::Decl(Decl::Var(v)) => {
                for d in &v.decls {
                    if let Some(init) = &d.init {
                        self.expr(init);
                    }
                    self.declare_pat(&d.name, v.kind == VarDeclKind::Var);
                }
            }
            // A `using` / `await using` binding scopes like a `const`.
            Stmt::Decl(Decl::Using(u)) => {
                for d in &u.decls {
                    if let Some(init) = &d.init {
                        self.expr(init);
                    }
                    self.declare_pat(&d.name, false);
                }
            }
            Stmt::Decl(Decl::Fn(f)) => {
                // A nested function declaration outside a hoisting statement list
                // (see `stmts`): analyze its body in a fresh frame, then bind its
                // name in the enclosing scope.
                self.function(
                    &f.function.params,
                    f.function.body.as_ref().map(|b| &b.stmts),
                );
                self.declare(f.ident.sym.as_ref(), f.ident.span.lo.0);
                self.var_ids.insert(f.ident.span.lo.0);
            }
            Stmt::Decl(Decl::Class(c)) => self.class_decl(c),
            Stmt::Block(b) => self.analyze_scoped(&b.stmts),
            Stmt::If(i) => {
                self.expr(&i.test);
                self.stmt(&i.cons);
                if let Some(alt) = &i.alt {
                    self.stmt(alt);
                }
            }
            Stmt::While(w) => {
                self.expr(&w.test);
                self.stmt(&w.body);
            }
            Stmt::DoWhile(w) => {
                self.stmt(&w.body);
                self.expr(&w.test);
            }
            Stmt::Labeled(l) => self.stmt(&l.body),
            Stmt::ForIn(f) => self.loop_head(&f.left, &f.right, &f.body),
            Stmt::For(f) => {
                self.push_scope();
                if let Some(VarDeclOrExpr::VarDecl(v)) = &f.init {
                    for d in &v.decls {
                        if let Some(init) = &d.init {
                            self.expr(init);
                        }
                        if let Pat::Ident(ident) = &d.name {
                            self.declare_binding(
                                ident.id.sym.as_ref(),
                                binding_id(ident),
                                v.kind == VarDeclKind::Var,
                            );
                        }
                    }
                } else if let Some(VarDeclOrExpr::Expr(e)) = &f.init {
                    self.expr(e);
                }
                if let Some(t) = &f.test {
                    self.expr(t);
                }
                if let Some(u) = &f.update {
                    self.expr(u);
                }
                self.stmt(&f.body);
                self.pop_scope();
            }
            Stmt::ForOf(f) => self.loop_head(&f.left, &f.right, &f.body),
            Stmt::Switch(s) => {
                self.expr(&s.discriminant);
                for case in &s.cases {
                    if let Some(t) = &case.test {
                        self.expr(t);
                    }
                    for s in &case.cons {
                        self.stmt(s);
                    }
                }
            }
            Stmt::Return(r) => {
                if let Some(e) = &r.arg {
                    self.expr(e);
                }
            }
            Stmt::Throw(t) => self.expr(&t.arg),
            Stmt::Try(t) => {
                // The guarded block is its own scope.
                self.analyze_scoped(&t.block.stmts);
                if let Some(handler) = &t.handler {
                    // The catch clause scope binds the (optional) parameter — an
                    // identifier or a destructuring pattern — before its body, so
                    // a nested closure referencing it marks it captured.
                    self.push_scope();
                    if let Some(param) = &handler.param {
                        self.declare_pat(param, false);
                    }
                    self.stmts(&handler.body.stmts);
                    self.pop_scope();
                }
                // The finally block is its own scope.
                if let Some(finalizer) = &t.finalizer {
                    self.analyze_scoped(&finalizer.stmts);
                }
            }
            _ => {}
        }
    }

    /// Analyze a class declaration: bind the class name in the enclosing
    /// scope, then analyze the class (see [`Self::class`]) with its inner name
    /// binding.
    fn class_decl(&mut self, c: &ClassDecl) {
        self.declare(c.ident.sym.as_ref(), c.ident.span.lo.0);
        self.class(&c.class, Some(c.ident.sym.as_ref()));
    }

    /// Analyze a class, mirroring [`LowerCtx::lower_class`]: a class scope
    /// binding the inner `name` (if any), the `extends` expression, then each
    /// constructor, method, field initializer and static block as a fresh
    /// function frame, so a binding referenced there from an enclosing scope
    /// (including the inner name) is captured.
    fn class(&mut self, class: &swc_ecma_ast::Class, name: Option<&str>) {
        self.push_scope();
        if let Some(name) = name {
            self.declare(name, class.span.lo.0);
        }
        if let Some(super_class) = &class.super_class {
            self.expr(super_class);
        }
        for member in &class.body {
            match member {
                ClassMember::Constructor(ctor) => {
                    let params: Vec<&Pat> = ctor
                        .params
                        .iter()
                        .filter_map(|param| match param {
                            ParamOrTsParamProp::Param(p) => Some(&p.pat),
                            ParamOrTsParamProp::TsParamProp(_) => None,
                        })
                        .collect();
                    self.enter_function();
                    let stmts = ctor.body.as_ref().map_or(&[][..], |b| &b.stmts);
                    self.params_and_body(&params, AnalyzeBody::Block(stmts));
                    self.exit_function();
                }
                ClassMember::Method(m) => {
                    self.function(
                        &m.function.params,
                        m.function.body.as_ref().map(|b| &b.stmts),
                    );
                }
                ClassMember::PrivateMethod(m) => {
                    self.function(
                        &m.function.params,
                        m.function.body.as_ref().map(|b| &b.stmts),
                    );
                }
                ClassMember::ClassProp(p) => {
                    if let Some(value) = &p.value {
                        self.enter_function();
                        self.expr(value);
                        self.exit_function();
                    }
                }
                ClassMember::PrivateProp(p) => {
                    if let Some(value) = &p.value {
                        self.enter_function();
                        self.expr(value);
                        self.exit_function();
                    }
                }
                // A static block is a lifted zero-parameter method.
                ClassMember::StaticBlock(b) => self.function(&[], Some(&b.body.stmts)),
                _ => {}
            }
        }
        self.pop_scope();
    }

    /// Analyze a `for-of` / `for-in` loop, mirroring [`LowerCtx::lower_for_of`] /
    /// [`LowerCtx::lower_for_in`]: the head opens a scope holding the loop
    /// binding, rebound each iteration, so a nested closure referencing it marks
    /// it captured.
    fn loop_head(&mut self, left: &ForHead, right: &Expr, body: &Stmt) {
        self.push_scope();
        self.expr(right);
        if let ForHead::VarDecl(v) = left
            && let [declarator] = v.decls.as_slice()
        {
            self.declare_pat(&declarator.name, v.kind == VarDeclKind::Var);
        } else if let ForHead::UsingDecl(u) = left
            && let [declarator] = u.decls.as_slice()
        {
            self.declare_pat(&declarator.name, false);
        } else if let ForHead::Pat(pat) = left {
            self.mark_pat(pat);
        }
        self.stmt(body);
        self.pop_scope();
    }

    /// Analyze `stmts` inside a fresh lexical scope (a plain block or a `try` /
    /// `finally` body), so block-scoped bindings do not leak outward.
    fn analyze_scoped(&mut self, stmts: &[Stmt]) {
        self.push_scope();
        self.stmts(stmts);
        self.pop_scope();
    }

    /// Analyze a function body or block statement list in the current scope,
    /// mirroring [`LowerCtx::lower_stmts`]: its function declarations are
    /// hoisted, so their names are bound before any statement and their bodies
    /// are analyzed last, after every binding of the list is declared (a body
    /// may capture a `let`/`const` declared later in the list, or a sibling).
    /// The list's lexical bindings are declared up front too.
    fn stmts(&mut self, stmts: &[Stmt]) {
        let fns: Vec<&FnDecl> = stmts
            .iter()
            .filter_map(|s| match s {
                Stmt::Decl(Decl::Fn(f)) => Some(f),
                _ => None,
            })
            .collect();
        for f in &fns {
            self.declare(f.ident.sym.as_ref(), f.ident.span.lo.0);
            self.var_ids.insert(f.ident.span.lo.0);
        }
        // The list's `let`/`const`/`class` bindings exist (in their TDZ) from
        // the start of the list, so a closure in an initializer or an earlier
        // statement resolves to them (see [`LowerCtx::predeclare_lexical`]).
        for (name, id, _) in lexical_bindings(stmts) {
            self.declare(&name, id);
        }
        for s in stmts {
            if !matches!(s, Stmt::Decl(Decl::Fn(_))) {
                self.stmt(s);
            }
        }
        for f in fns {
            self.function(
                &f.function.params,
                f.function.body.as_ref().map(|b| &b.stmts),
            );
        }
    }

    /// Analyze an expression's references, entering a fresh frame for arrows and
    /// function expressions.
    #[allow(clippy::too_many_lines)]
    fn expr(&mut self, expr: &Expr) {
        match expr {
            Expr::Ident(ident) => self.reference(ident.sym.as_ref()),
            Expr::Paren(p) => self.expr(&p.expr),
            Expr::Arrow(a) => {
                let body = match a.body.as_ref() {
                    ArrowFunctionBody::FunctionBody(b) => AnalyzeBody::Block(&b.stmts),
                    ArrowFunctionBody::Expr(e) => AnalyzeBody::Expr(e),
                };
                self.arrow_or_fn(&a.params, body);
            }
            Expr::Fn(f) => {
                // A function expression binds its own name in a scope around
                // its body (see `LowerCtx::lower_fn_expr`).
                let own_name = f.ident.as_ref();
                if let Some(ident) = own_name {
                    self.push_scope();
                    self.declare(ident.sym.as_ref(), ident.span.lo.0);
                }
                self.function(
                    &f.function.params,
                    f.function.body.as_ref().map(|b| &b.stmts),
                );
                if own_name.is_some() {
                    self.pop_scope();
                }
            }
            Expr::Class(c) => self.class(&c.class, c.ident.as_ref().map(|id| id.sym.as_ref())),
            Expr::SuperProp(sp) => {
                if let swc_ecma_ast::SuperProp::Computed(c) = &sp.prop {
                    self.expr(&c.expr);
                }
            }
            Expr::Assign(a) => {
                if let AssignTarget::Simple(SimpleAssignTarget::Ident(ident)) = &a.left {
                    self.reference(ident.id.sym.as_ref());
                } else if let AssignTarget::Simple(SimpleAssignTarget::Member(m)) = &a.left {
                    self.expr(&m.obj);
                    if let MemberProp::Computed(c) = &m.prop {
                        self.expr(&c.expr);
                    }
                } else if let AssignTarget::Simple(SimpleAssignTarget::SuperProp(sp)) = &a.left
                    && let swc_ecma_ast::SuperProp::Computed(c) = &sp.prop
                {
                    self.expr(&c.expr);
                } else if let AssignTarget::Pat(pat) = &a.left {
                    // A destructuring assignment (`[o] = ..`, `({o} = ..)`) rebinds
                    // its targets — record every simple-ident target as referenced.
                    self.mark_assign_target_pat(pat);
                }
                self.expr(&a.right);
            }
            Expr::Update(u) => self.expr(&u.arg),
            Expr::Bin(b) => {
                self.expr(&b.left);
                self.expr(&b.right);
            }
            Expr::Unary(u) => self.expr(&u.arg),
            Expr::Cond(c) => {
                self.expr(&c.test);
                self.expr(&c.cons);
                self.expr(&c.alt);
            }
            Expr::Call(c) => {
                if let Callee::Expr(e) = &c.callee {
                    self.expr(e);
                }
                for arg in &c.args {
                    self.expr(&arg.expr);
                }
            }
            Expr::Member(m) => {
                self.expr(&m.obj);
                if let MemberProp::Computed(c) = &m.prop {
                    self.expr(&c.expr);
                }
            }
            // `new A(args)`: reference the class binding (so a captured `A`
            // is marked) and analyze each argument.
            Expr::New(n) => {
                self.expr(&n.callee);
                if let Some(args) = &n.args {
                    for arg in args {
                        self.expr(&arg.expr);
                    }
                }
            }
            // `await e`: descend into the awaited expression so a closure
            // nested under it (e.g. `new Promise((res) => ...)`) still has its
            // captures analyzed. Without this the awaited sub-tree is invisible to
            // capture analysis and a closure's captured binding is never boxed.
            Expr::Await(a) => self.expr(&a.arg),
            Expr::Yield(y) => {
                if let Some(arg) = &y.arg {
                    self.expr(arg);
                }
            }
            Expr::Tpl(t) => {
                for e in &t.exprs {
                    self.expr(e);
                }
            }
            Expr::TaggedTpl(t) => {
                self.expr(&t.tag);
                for e in &t.tpl.exprs {
                    self.expr(e);
                }
            }
            Expr::Seq(s) => {
                for e in &s.exprs {
                    self.expr(e);
                }
            }
            Expr::OptChain(c) => self.opt_chain(c),
            Expr::Array(a) => {
                for e in a.elems.iter().flatten() {
                    self.expr(&e.expr);
                }
            }
            Expr::Object(o) => {
                for prop in &o.props {
                    if let PropOrSpread::Prop(prop) = prop {
                        // A computed key (`{[k]: v}`, `{[k]() {..}}`) is
                        // evaluated in the enclosing frame.
                        if let Prop::KeyValue(swc_ecma_ast::KeyValueProp { key, .. })
                        | Prop::Method(swc_ecma_ast::MethodProp { key, .. })
                        | Prop::Getter(swc_ecma_ast::GetterProp { key, .. })
                        | Prop::Setter(swc_ecma_ast::SetterProp { key, .. }) = prop.as_ref()
                            && let PropName::Computed(c) = key
                        {
                            self.expr(&c.expr);
                        }
                        match prop.as_ref() {
                            Prop::KeyValue(kv) => self.expr(&kv.value),
                            // Shorthand `{n}` references the outer binding `n`.
                            Prop::Shorthand(ident) => self.reference(ident.sym.as_ref()),
                            // A method body is a fresh function frame, so a
                            // binding it references from an enclosing scope is
                            // captured — mirror the arrow/function analysis.
                            Prop::Method(method) => self.function(
                                &method.function.params,
                                method.function.body.as_ref().map(|b| &b.stmts),
                            ),
                            // A getter/setter body is a function frame too.
                            Prop::Getter(getter) => self.function(
                                &getter.function.params,
                                getter.function.body.as_ref().map(|b| &b.stmts),
                            ),
                            Prop::Setter(setter) => self.function(
                                &setter.function.params,
                                setter.function.body.as_ref().map(|b| &b.stmts),
                            ),
                            Prop::Assign(_) => {}
                        }
                    }
                }
            }
            _ => {}
        }
    }

    /// Analyze an optional chain's base (`o?.p`, `o?.[k]`, `f?.(args)`).
    fn opt_chain(&mut self, chain: &OptChainExpr) {
        match chain.base.as_ref() {
            OptChainBase::Member(m) => {
                self.expr(&m.obj);
                if let MemberProp::Computed(k) = &m.prop {
                    self.expr(&k.expr);
                }
            }
            OptChainBase::Call(call) => {
                self.expr(&call.callee);
                for arg in &call.args {
                    self.expr(&arg.expr);
                }
            }
        }
    }

    /// Analyze an arrow (expression- or block-bodied) in a fresh function frame.
    fn arrow_or_fn(&mut self, params: &[Pat], body: AnalyzeBody<'_>) {
        let params: Vec<&Pat> = params.iter().collect();
        self.enter_function();
        self.params_and_body(&params, body);
        self.exit_function();
    }

    /// Analyze a `function`-keyword function (declaration or expression) in a
    /// fresh function frame.
    fn function(&mut self, params: &[swc_ecma_ast::Param], body: Option<&Vec<Stmt>>) {
        let pats: Vec<&Pat> = params.iter().map(|p| &p.pat).collect();
        self.enter_function();
        let stmts = body.map_or(&[][..], Vec::as_slice);
        self.params_and_body(&pats, AnalyzeBody::Block(stmts));
        self.exit_function();
    }
}

/// Collect the name and [`binding_id`] of every identifier a (possibly
/// destructuring) binding pattern binds, in source order.
pub(super) fn pat_bindings(pat: &Pat, out: &mut Vec<(String, u32)>) {
    match pat {
        Pat::Ident(ident) => out.push((ident.id.sym.as_ref().to_owned(), binding_id(ident))),
        Pat::Array(arr) => {
            for elem in arr.elems.iter().flatten() {
                pat_bindings(elem, out);
            }
        }
        Pat::Object(obj) => {
            for prop in &obj.props {
                match prop {
                    ObjectPatProp::KeyValue(kv) => pat_bindings(&kv.value, out),
                    ObjectPatProp::Assign(assign) => out.push((
                        assign.key.id.sym.as_ref().to_owned(),
                        binding_id(&assign.key),
                    )),
                    ObjectPatProp::Rest(rest) => pat_bindings(&rest.arg, out),
                }
            }
        }
        Pat::Rest(rest) => pat_bindings(&rest.arg, out),
        Pat::Assign(assign) => pat_bindings(&assign.left, out),
        Pat::Expr(_) | Pat::Invalid(_) => {}
    }
}

/// The lexical bindings a block or function-body statement list declares
/// directly (`let`/`const` names, destructured ones included, `using` /
/// `await using` names, immutable, and class declarations): each name with
/// its [`binding_id`] and mutability, in source order.
pub(super) fn lexical_bindings(stmts: &[Stmt]) -> Vec<(String, u32, bool)> {
    let mut out = Vec::new();
    for stmt in stmts {
        match stmt {
            Stmt::Decl(Decl::Var(v)) if v.kind != VarDeclKind::Var => {
                let mut names = Vec::new();
                for d in &v.decls {
                    pat_bindings(&d.name, &mut names);
                }
                let mutable = v.kind != VarDeclKind::Const;
                out.extend(names.into_iter().map(|(name, id)| (name, id, mutable)));
            }
            Stmt::Decl(Decl::Using(u)) => {
                let mut names = Vec::new();
                for d in &u.decls {
                    pat_bindings(&d.name, &mut names);
                }
                out.extend(names.into_iter().map(|(name, id)| (name, id, false)));
            }
            Stmt::Decl(Decl::Class(c)) => {
                out.push((c.ident.sym.as_ref().to_owned(), c.ident.span.lo.0, true));
            }
            _ => {}
        }
    }
    out
}

/// Whether a parameter list has parameter expressions (a default or a
/// computed key anywhere): only then can parameter code observe a TDZ, and a
/// body `var` redeclaring a parameter is a separate binding.
pub(super) fn has_param_expressions(params: &[&Pat]) -> bool {
    fn pat(p: &Pat) -> bool {
        match p {
            Pat::Assign(_) => true,
            Pat::Array(arr) => arr.elems.iter().flatten().any(pat),
            Pat::Object(obj) => obj.props.iter().any(|prop| match prop {
                ObjectPatProp::KeyValue(kv) => {
                    matches!(kv.key, PropName::Computed(_)) || pat(&kv.value)
                }
                ObjectPatProp::Assign(assign) => assign.value.is_some(),
                ObjectPatProp::Rest(rest) => pat(&rest.arg),
            }),
            Pat::Rest(rest) => pat(&rest.arg),
            Pat::Ident(_) | Pat::Expr(_) | Pat::Invalid(_) => false,
        }
    }
    params.iter().any(|p| pat(p))
}

/// The names a function body or script hoists into its var scope (DESIGN.md
/// §7.1): every `var` declared in `stmts`, in nested statements too but not in
/// nested functions, each name once with the [`binding_id`] of its first
/// declaration, in source order.
pub(super) fn hoisted_vars<'s>(stmts: impl IntoIterator<Item = &'s Stmt>) -> Vec<(String, u32)> {
    let mut vars = Vec::new();
    for s in stmts {
        super::early::var_names(s, &mut vars);
    }
    let mut out: Vec<(String, u32)> = Vec::new();
    for (name, span) in vars {
        if !out.iter().any(|(n, _)| *n == name) {
            out.push((name, span.lo.0));
        }
    }
    out
}

/// The names of the function declarations directly in `stmts` (var-scoped at
/// a function's top level, so a `var` of the same name reuses them).
pub(super) fn fn_decl_names(stmts: &[Stmt]) -> std::collections::HashSet<&str> {
    stmts
        .iter()
        .filter_map(|s| match s {
            Stmt::Decl(Decl::Fn(f)) => Some(f.ident.sym.as_ref()),
            _ => None,
        })
        .collect()
}

/// Strip redundant parentheses from an expression.
pub(super) fn strip_parens(expr: &Expr) -> &Expr {
    match expr {
        Expr::Paren(p) => strip_parens(&p.expr),
        other => other,
    }
}
