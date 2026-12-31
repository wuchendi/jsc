//! Linking a module graph (design/modules.md §3.1, §4): where each import
//! leads, which bindings other modules see, which namespace objects exist.

use std::collections::{HashMap, HashSet, VecDeque};

use swc_common::Span;
use swc_ecma_ast::{
    CallExpr, Callee, Class, Decl, DefaultDecl, ExportSpecifier, Expr, Function, Ident,
    ImportSpecifier, MemberExpr, MemberProp, ModuleDecl, ModuleExportName, ModuleItem, OptCall,
    Pat, Program, Stmt, TaggedTpl, UnaryExpr, UnaryOp, UpdateExpr, VarDeclKind,
};
use swc_ecma_visit::{Visit, VisitMut, VisitMutWith, VisitWith};

use super::JsStr;
use super::evaluator::dynamic_targets;
use super::module::{DEFAULT_BINDING, export_name, exported_names};
use crate::error::CompileError;
use crate::modules::{Graph, Module, Rejection};

/// What an import or export name stands for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Target {
    /// The top-level binding `name` of a module.
    Binding { module: usize, name: String },
    /// The namespace object of a module.
    Namespace(usize),
}

/// What linking found out about one module.
#[derive(Default)]
pub(super) struct Links {
    /// What each local name of an import that is used stands for, also under
    /// the hidden name of each `ns.x` that [`Members`] replaced.
    pub imports: HashMap<String, Target>,
    /// Its bindings that other modules refer to (functions excepted: their
    /// objects are static).
    pub shared: HashSet<String>,
    /// The exports of its namespace object in code unit order, when some
    /// module refers to the object.
    pub namespace: Option<Vec<(JsStr, Target)>>,
    /// The position of the first module of the cycle it is on (its own when
    /// on none). A module before that one has completed by the time any code
    /// of this one runs.
    pub cycle_start: usize,
}

/// Link the modules of `graph`, whose top-level statements are `bodies`.
/// `errors` tells which of them cannot be linked: those have no body
/// afterwards. A module the entry requests is not among them: its error is
/// returned.
pub(super) fn link(
    graph: &Graph,
    bodies: &mut [Vec<Stmt>],
    errors: &mut [Option<Rejection>],
) -> anyhow::Result<Vec<Links>> {
    let modules = &graph.modules;
    let entries: Vec<Entries> = modules.iter().map(Entries::new).collect();
    let linker = Linker { entries: &entries };
    spread_errors(modules, errors);
    for (id, entries) in entries.iter().enumerate() {
        if errors[id].is_some() {
            continue;
        }
        match linker.check(entries) {
            Err(error) if id > graph.entry => errors[id] = Some(Rejection::syntax(&error)),
            checked => checked?,
        }
    }
    spread_errors(modules, errors);
    for (body, _) in bodies.iter_mut().zip(&*errors).filter(|(_, e)| e.is_some()) {
        body.clear();
    }
    let dynamic = dynamic_targets(modules, errors);
    let mut links: Vec<Links> = entries
        .iter()
        .zip(&*errors)
        .map(|(entries, error)| match error {
            Some(_) => HashMap::new(),
            None => linker.imports(entries),
        })
        .zip(cycle_starts(modules))
        .map(|(imports, cycle_start)| Links {
            imports,
            cycle_start,
            ..Links::default()
        })
        .collect();
    if modules.len() == 1 && links[0].imports.is_empty() && dynamic.is_empty() {
        return Ok(links);
    }

    let functions: Vec<Functions> = bodies.iter().map(|body| Functions::new(body)).collect();
    let mut queue: VecDeque<Target> = dynamic.into_iter().map(Target::Namespace).collect();
    for (body, links) in bodies.iter_mut().zip(&mut links) {
        if links.imports.is_empty() {
            continue;
        }
        let mut members = Members {
            linker: &linker,
            functions: &functions,
            declared: Declared::of(body),
            imports: &mut links.imports,
        };
        body.visit_mut_with(&mut members);
        let used = Used::of(body);
        links.imports.retain(|name, _| used.contains(name));
        queue.extend(links.imports.values().cloned());
    }
    while let Some(target) = queue.pop_front() {
        match target {
            Target::Binding { module, name } => {
                if !functions[module].declared.contains(&name) {
                    links[module].shared.insert(name);
                }
            }
            Target::Namespace(module) => {
                if links[module].namespace.is_none() {
                    let exports = linker.namespace(module);
                    queue.extend(exports.iter().map(|(_, target)| target.clone()));
                    links[module].namespace = Some(exports);
                }
            }
        }
    }
    Ok(links)
}

/// Give every module that requests one with an error that error.
fn spread_errors(modules: &[Module], errors: &mut [Option<Rejection>]) {
    let mut changed = true;
    while changed {
        changed = false;
        for (id, module) in modules.iter().enumerate() {
            if errors[id].is_none() {
                let mut requests = module.requests.iter();
                errors[id] = requests.find_map(|(_, request)| errors[*request].clone());
                changed |= errors[id].is_some();
            }
        }
    }
}

/// [`Links::cycle_start`] of each of `modules`.
fn cycle_starts(modules: &[Module]) -> Vec<usize> {
    // The modules each one reaches; only one on a cycle reaches itself.
    let reached: Vec<HashSet<usize>> = modules
        .iter()
        .map(|module| {
            let mut reached = HashSet::new();
            let mut pending: Vec<usize> = module.requests.iter().map(|r| r.1).collect();
            while let Some(id) = pending.pop() {
                if reached.insert(id) {
                    pending.extend(modules[id].requests.iter().map(|r| r.1));
                }
            }
            reached
        })
        .collect();
    (0..modules.len())
        .map(|id| {
            (0..id)
                .find(|&other| reached[id].contains(&other) && reached[other].contains(&id))
                .unwrap_or(id)
        })
        .collect()
}

/// What an import declaration binds a name to.
enum Import {
    /// The export of a module.
    Named(usize, JsStr),
    /// A module's namespace object.
    Namespace(usize),
}

/// An entry of a module's export list.
enum Export {
    /// Its own binding.
    Local(String),
    /// The export of another module.
    Indirect(usize, JsStr),
    /// Another module's namespace object.
    Namespace(usize),
}

/// The import and export entries of a module (`ParseModule`).
#[derive(Default)]
struct Entries {
    imports: HashMap<String, Import>,
    exports: HashMap<JsStr, Export>,
    /// The modules of its `export * from`.
    stars: Vec<usize>,
    /// The names it takes from other modules, each with the specifier.
    requests: Vec<(usize, JsStr, String, Span)>,
}

impl Entries {
    fn new(module: &Module) -> Self {
        let mut entries = Self::default();
        let Program::Module(program) = &module.program else {
            return entries;
        };
        let request = |src: &swc_ecma_ast::Str| {
            let specifier = src.value.to_string_lossy().into_owned();
            (module.request(&specifier).unwrap_or(0), specifier)
        };
        let decls = || {
            program.body.iter().filter_map(|item| match item {
                ModuleItem::ModuleDecl(decl) => Some(decl),
                ModuleItem::Stmt(_) => None,
            })
        };
        for decl in decls() {
            let ModuleDecl::Import(import) = decl else {
                continue;
            };
            let (target, from) = request(&import.src);
            for specifier in &import.specifiers {
                let (name, span) = match specifier {
                    ImportSpecifier::Namespace(ns) => {
                        entries
                            .imports
                            .insert(ns.local.sym.to_string(), Import::Namespace(target));
                        continue;
                    }
                    ImportSpecifier::Default(default) => (JsStr::from("default"), default.span),
                    ImportSpecifier::Named(named) => match &named.imported {
                        Some(name) => export_name(name),
                        None => (JsStr::from(named.local.sym.as_ref()), named.span),
                    },
                };
                entries.imports.insert(
                    specifier.local().sym.to_string(),
                    Import::Named(target, name.clone()),
                );
                entries.requests.push((target, name, from.clone(), span));
            }
        }
        for decl in decls() {
            match decl {
                ModuleDecl::ExportAll(export) => entries.stars.push(request(&export.src).0),
                ModuleDecl::ExportDefaultDecl(export) => {
                    let ident = match &export.decl {
                        DefaultDecl::Class(class) => class.ident.as_ref(),
                        DefaultDecl::Fn(function) => function.ident.as_ref(),
                        DefaultDecl::TsInterfaceDecl(_) => continue,
                    };
                    entries.export_default(ident.map_or(DEFAULT_BINDING, |i| i.sym.as_ref()));
                }
                ModuleDecl::ExportDefaultExpr(_) => entries.export_default(DEFAULT_BINDING),
                ModuleDecl::ExportDecl(_) => {
                    for (name, _) in exported_names(decl) {
                        let binding = name.to_string();
                        entries.exports.insert(name, Export::Local(binding));
                    }
                }
                ModuleDecl::ExportNamed(export) => {
                    let source = export.src.as_deref().map(request);
                    for specifier in &export.specifiers {
                        entries.export(specifier, source.as_ref());
                    }
                }
                _ => {}
            }
        }
        entries
    }

    fn export_default(&mut self, binding: &str) {
        self.exports
            .insert(JsStr::from("default"), Export::Local(binding.to_owned()));
    }

    /// Add the entry of `specifier`, of an `export { … }` with the module and
    /// specifier `source` of its `from`.
    fn export(&mut self, specifier: &ExportSpecifier, source: Option<&(usize, String)>) {
        let (named, source) = match (specifier, source) {
            (ExportSpecifier::Named(named), source) => (named, source),
            (ExportSpecifier::Namespace(ns), Some(&(target, _))) => {
                self.exports
                    .insert(export_name(&ns.name).0, Export::Namespace(target));
                return;
            }
            _ => return,
        };
        let (name, span) = export_name(&named.orig);
        let export = if let Some((target, from)) = source {
            self.requests
                .push((*target, name.clone(), from.clone(), span));
            Export::Indirect(*target, name)
        } else {
            let ModuleExportName::Ident(local) = &named.orig else {
                return;
            };
            match self.imports.get(local.sym.as_ref()) {
                Some(Import::Named(target, name)) => Export::Indirect(*target, name.clone()),
                Some(Import::Namespace(target)) => Export::Namespace(*target),
                None => Export::Local(local.sym.to_string()),
            }
        };
        let exported = named.exported.as_ref().unwrap_or(&named.orig);
        self.exports.insert(export_name(exported).0, export);
    }
}

/// The result of `ResolveExport`.
enum Resolution {
    Found(Target),
    /// No module on the way exports the name.
    Missing,
    /// The name only leads back to itself.
    Circular,
    /// Two `export * from` provide different bindings.
    Ambiguous,
}

/// `ResolveExport` and `GetExportedNames` over a graph.
#[derive(Clone, Copy)]
struct Linker<'a> {
    entries: &'a [Entries],
}

impl Linker<'_> {
    /// Check that each name `entries` takes from other modules resolves.
    fn check(self, entries: &Entries) -> anyhow::Result<()> {
        for (module, name, from, span) in &entries.requests {
            let msg = match self.resolve(*module, name) {
                Resolution::Found(_) => continue,
                Resolution::Missing => format!(
                    "The requested module '{from}' does not provide an export named '{name}'"
                ),
                Resolution::Circular => {
                    format!("Detected cycle while resolving name '{name}' in '{from}'")
                }
                Resolution::Ambiguous => format!(
                    "The requested module '{from}' contains conflicting star exports \
                     for name '{name}'"
                ),
            };
            return Err(CompileError::spanned(*span, format!("SyntaxError: {msg}")).into());
        }
        Ok(())
    }

    /// What each import of `entries` stands for.
    fn imports(self, entries: &Entries) -> HashMap<String, Target> {
        let imports = entries.imports.iter();
        imports
            .filter_map(|(local, import)| Some((local.clone(), self.import(import)?)))
            .collect()
    }

    /// What `import` stands for.
    fn import(self, import: &Import) -> Option<Target> {
        match import {
            Import::Named(module, name) => self.export(*module, name),
            Import::Namespace(module) => Some(Target::Namespace(*module)),
        }
    }

    /// What the export `name` of `module` stands for, if anything.
    fn export(self, module: usize, name: &JsStr) -> Option<Target> {
        match self.resolve(module, name) {
            Resolution::Found(target) => Some(target),
            _ => None,
        }
    }

    /// `module.ResolveExport(name)`.
    fn resolve(self, module: usize, name: &JsStr) -> Resolution {
        self.resolve_with(module, name, &mut HashSet::new())
    }

    fn resolve_with(
        self,
        module: usize,
        name: &JsStr,
        seen: &mut HashSet<(usize, JsStr)>,
    ) -> Resolution {
        if !seen.insert((module, name.clone())) {
            return Resolution::Circular;
        }
        let entries = &self.entries[module];
        match entries.exports.get(name) {
            Some(Export::Local(binding)) => {
                return Resolution::Found(Target::Binding {
                    module,
                    name: binding.clone(),
                });
            }
            Some(Export::Namespace(target)) => {
                return Resolution::Found(Target::Namespace(*target));
            }
            Some(Export::Indirect(target, name)) => return self.resolve_with(*target, name, seen),
            None => {}
        }
        if *name == *"default" {
            return Resolution::Missing;
        }
        let mut found: Option<Target> = None;
        for &star in &entries.stars {
            match self.resolve_with(star, name, seen) {
                Resolution::Found(target) => match &found {
                    Some(first) if *first != target => return Resolution::Ambiguous,
                    _ => found = Some(target),
                },
                Resolution::Ambiguous => return Resolution::Ambiguous,
                Resolution::Missing | Resolution::Circular => {}
            }
        }
        found.map_or(Resolution::Missing, Resolution::Found)
    }

    /// The exports of the namespace object of `module`, in code unit order.
    fn namespace(self, module: usize) -> Vec<(JsStr, Target)> {
        let mut names = HashSet::new();
        let mut seen = HashSet::from([module]);
        let mut pending = vec![module];
        while let Some(id) = pending.pop() {
            let entries = &self.entries[id];
            names.extend(
                entries
                    .exports
                    .keys()
                    .filter(|name| id == module || **name != *"default")
                    .cloned(),
            );
            pending.extend(entries.stars.iter().filter(|star| seen.insert(**star)));
        }
        let mut exports: Vec<(JsStr, Target)> = names
            .into_iter()
            .filter_map(|name| {
                let target = self.export(module, &name)?;
                Some((name, target))
            })
            .collect();
        exports.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        exports
    }
}

/// The functions among a module's top-level bindings.
struct Functions {
    /// The function declarations.
    declared: HashSet<String>,
    /// The bindings that always hold a function without `this`.
    receiverless: HashSet<String>,
}

impl Functions {
    fn new(body: &[Stmt]) -> Self {
        let mut functions = Self {
            declared: HashSet::new(),
            receiverless: HashSet::new(),
        };
        for stmt in body {
            match stmt {
                Stmt::Decl(Decl::Fn(decl)) => {
                    let name = decl.ident.sym.to_string();
                    if !uses_this(&decl.function) {
                        functions.receiverless.insert(name.clone());
                    }
                    functions.declared.insert(name);
                }
                Stmt::Decl(Decl::Var(var)) if var.kind == VarDeclKind::Const => {
                    for declarator in &var.decls {
                        let (Pat::Ident(ident), Some(init)) = (&declarator.name, &declarator.init)
                        else {
                            continue;
                        };
                        let receiverless = match unparen(init) {
                            Expr::Arrow(_) => true,
                            Expr::Fn(function) => !uses_this(&function.function),
                            _ => false,
                        };
                        if receiverless {
                            functions.receiverless.insert(ident.id.sym.to_string());
                        }
                    }
                }
                _ => {}
            }
        }
        functions
    }
}

fn unparen(expr: &Expr) -> &Expr {
    match expr {
        Expr::Paren(paren) => unparen(&paren.expr),
        expr => expr,
    }
}

/// Whether `function` refers to its own `this`.
fn uses_this(function: &Function) -> bool {
    struct Scan(bool);
    impl Visit for Scan {
        fn visit_expr(&mut self, expr: &Expr) {
            self.0 |= matches!(expr, Expr::This(_));
            expr.visit_children_with(self);
        }
        fn visit_function(&mut self, _: &Function) {}
        fn visit_class(&mut self, class: &Class) {
            // Only the heritage and computed keys see the outer `this`; not
            // worth telling apart.
            self.0 = true;
            class.visit_children_with(self);
        }
    }
    let mut scan = Scan(false);
    function.visit_children_with(&mut scan);
    scan.0
}

/// The names a module's code declares, at any depth.
#[derive(Default)]
struct Declared(HashSet<String>);

impl Declared {
    fn of(body: &[Stmt]) -> HashSet<String> {
        let mut scan = Self::default();
        body.visit_with(&mut scan);
        scan.0
    }

    fn add(&mut self, ident: Option<&Ident>) {
        self.0.extend(ident.map(|ident| ident.sym.to_string()));
    }
}

impl Visit for Declared {
    fn visit_binding_ident(&mut self, ident: &swc_ecma_ast::BindingIdent) {
        self.add(Some(&ident.id));
    }
    fn visit_fn_decl(&mut self, decl: &swc_ecma_ast::FnDecl) {
        self.add(Some(&decl.ident));
        decl.visit_children_with(self);
    }
    fn visit_fn_expr(&mut self, function: &swc_ecma_ast::FnExpr) {
        self.add(function.ident.as_ref());
        function.visit_children_with(self);
    }
    fn visit_class_decl(&mut self, decl: &swc_ecma_ast::ClassDecl) {
        self.add(Some(&decl.ident));
        decl.visit_children_with(self);
    }
    fn visit_class_expr(&mut self, class: &swc_ecma_ast::ClassExpr) {
        self.add(class.ident.as_ref());
        class.visit_children_with(self);
    }
}

/// The identifiers of a module's code.
struct Used(HashSet<String>);

impl Used {
    fn of(body: &[Stmt]) -> HashSet<String> {
        let mut scan = Self(HashSet::new());
        body.visit_with(&mut scan);
        scan.0
    }
}

impl Visit for Used {
    fn visit_ident(&mut self, ident: &Ident) {
        self.0.insert(ident.sym.to_string());
    }
}

/// Replaces each read of `ns.x`, where `ns` is a namespace import and `x` one
/// of its exports, by an identifier of the hidden name `"ns.x"` that stands
/// for the binding, so that a namespace object is only needed where it is
/// used as an object. The callee of `ns.f()` is only replaced when `f`
/// cannot see its `this`.
struct Members<'a> {
    linker: &'a Linker<'a>,
    functions: &'a [Functions],
    /// The names declared somewhere in the module: one of them may shadow the
    /// import, whose members are then left alone.
    declared: HashSet<String>,
    imports: &'a mut HashMap<String, Target>,
}

impl Members<'_> {
    /// The binding or namespace the member read `member` stands for.
    fn target(&self, member: &MemberExpr) -> Option<(String, Target)> {
        let Expr::Ident(object) = unparen(&member.obj) else {
            return None;
        };
        let object = object.sym.as_ref();
        let key = match &member.prop {
            MemberProp::Ident(name) => JsStr::from(name.sym.as_ref()),
            MemberProp::Computed(computed) => match unparen(&computed.expr) {
                Expr::Lit(swc_ecma_ast::Lit::Str(s)) => super::lit_str(s),
                _ => return None,
            },
            MemberProp::PrivateName(_) => return None,
        };
        if self.declared.contains(object) {
            return None;
        }
        let Some(&Target::Namespace(module)) = self.imports.get(object) else {
            return None;
        };
        // A key with a dot could name the same hidden binding as a longer path.
        if key.as_units().contains(&u16::from(b'.')) {
            return None;
        }
        let target = self.linker.export(module, &key)?;
        Some((format!("{object}.{key}"), target))
    }

    fn replace(&mut self, expr: &mut Expr, name: String, target: Target) {
        let span = swc_common::Spanned::span(expr);
        *expr = Expr::Ident(Ident::new_no_ctxt(name.as_str().into(), span));
        self.imports.insert(name, target);
    }

    /// Visit the member expressions inside `expr` but not `expr` itself.
    fn inside(&mut self, expr: &mut Expr) {
        match expr {
            Expr::Paren(paren) => self.inside(&mut paren.expr),
            expr => expr.visit_mut_children_with(self),
        }
    }

    /// Visit the callee `expr`, whose object is the call's `this`.
    fn callee(&mut self, expr: &mut Expr) {
        self.inside(expr);
        if let Expr::Member(member) = unparen(expr)
            && let Some((name, target)) = self.target(member)
            && let Target::Binding {
                module,
                name: binding,
            } = &target
            && self.functions[*module].receiverless.contains(binding)
        {
            self.replace(expr, name, target);
        }
    }
}

impl VisitMut for Members<'_> {
    fn visit_mut_expr(&mut self, expr: &mut Expr) {
        expr.visit_mut_children_with(self);
        if let Expr::Member(member) = expr
            && let Some((name, target)) = self.target(member)
        {
            self.replace(expr, name, target);
        }
    }
    fn visit_mut_call_expr(&mut self, call: &mut CallExpr) {
        if let Callee::Expr(callee) = &mut call.callee {
            self.callee(callee);
        }
        call.args.visit_mut_with(self);
    }
    fn visit_mut_opt_call(&mut self, call: &mut OptCall) {
        self.callee(&mut call.callee);
        call.args.visit_mut_with(self);
    }
    fn visit_mut_tagged_tpl(&mut self, tagged: &mut TaggedTpl) {
        self.callee(&mut tagged.tag);
        tagged.tpl.visit_mut_with(self);
    }
    fn visit_mut_unary_expr(&mut self, unary: &mut UnaryExpr) {
        if unary.op == UnaryOp::Delete {
            self.inside(&mut unary.arg);
        } else {
            unary.visit_mut_children_with(self);
        }
    }
    fn visit_mut_update_expr(&mut self, update: &mut UpdateExpr) {
        self.inside(&mut update.arg);
    }
    fn visit_mut_pat(&mut self, pat: &mut Pat) {
        // An assignment target.
        if let Pat::Expr(expr) = pat {
            self.inside(expr);
        } else {
            pat.visit_mut_children_with(self);
        }
    }
}
