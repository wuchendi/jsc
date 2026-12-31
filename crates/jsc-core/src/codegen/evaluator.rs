//! The program that evaluates a module graph with a top-level `await` or an
//! `import()` (DESIGN.md §7.11): it calls the module bodies, which are
//! functions then. Also what `import()` and `import.meta` compile to.

use std::collections::HashSet;
use std::fmt::Write as _;

use swc_common::DUMMY_SP;
use swc_ecma_ast::{CallExpr, Callee, Expr, Ident, ImportPhase, MetaPropKind, Stmt};
use swc_ecma_visit::{VisitMut, VisitMutWith};

use super::link::{Links, Target};
use crate::frontend::{Dialect, Goal, Program, parse};
use crate::modules::{Graph, Module, Rejection};

/// The hidden binding of a module holding its body function, which no source
/// code can name.
pub(super) const BODY_BINDING: &str = "*body*";

/// The hidden name of the evaluator's `load`, the function an `import()` calls.
const IMPORT_BINDING: &str = "*import*";

/// The hidden function returning a module's `import.meta`, and the hidden
/// variable it is kept in.
const META_BINDING: &str = "*meta*";
const META_VALUE_BINDING: &str = "*meta value*";

/// The evaluator of `graph`, in which `errors` tells which modules cannot be
/// linked, and its imports: the body functions, and the namespace objects of
/// the modules an `import()` can name. When the entry is a module, its
/// completion value is the promise of the evaluation. `awaits` tells which
/// modules have a top-level `await`.
pub(super) fn program(
    graph: &Graph,
    awaits: &[bool],
    errors: &[Option<Rejection>],
) -> anyhow::Result<(Program, Links)> {
    let modules = &graph.modules;
    let imports = modules.iter().any(|module| module.imports);
    let named = dynamic_targets(modules, errors);
    let records: Vec<usize> = (0..modules.len())
        .filter(|&id| modules[id].program.is_module() && errors[id].is_none())
        .collect();
    let mut text = String::new();
    let mut links = Links::default();
    for &module in &records {
        _ = writeln!(text, "import {{ body{module} }} from 'bodies';");
        let target = Target::Binding {
            module,
            name: BODY_BINDING.to_owned(),
        };
        links.imports.insert(format!("body{module}"), target);
        if named.contains(&module) {
            _ = writeln!(text, "import * as ns{module} from 'bodies';");
            let target = Target::Namespace(module);
            links.imports.insert(format!("ns{module}"), target);
        }
    }
    if let ([only], false) = (records.as_slice(), imports) {
        _ = write!(text, "body{only}();");
    } else {
        text.push_str(include_str!("evaluator.js"));
        for &id in &records {
            _ = write!(text, "const m{id} = record(body{id}, {}", awaits[id]);
            if named.contains(&id) {
                _ = write!(text, ", ns{id}");
            }
            text.push_str(");\n");
        }
        // Declarations, since a script's completion value is kept.
        for &id in &records {
            for (index, (_, request)) in modules[id].requests.iter().enumerate() {
                _ = writeln!(
                    text,
                    "const r{id}_{index} = append(m{id}.requests, m{request});"
                );
            }
        }
        if imports {
            text.push_str(include_str!("import.js"));
            write_find(&mut text, modules, errors);
        }
        if modules[graph.entry].program.is_module() {
            _ = write!(text, "evaluate(m{});", graph.entry);
        }
    }
    Ok((parse(&text, Dialect::Js, Goal::Module)?, links))
}

/// Write the function returning the record of the module that `import(name)`
/// in the program `referrer` names.
fn write_find(text: &mut String, modules: &[Module], errors: &[Option<Rejection>]) {
    text.push_str("function find(referrer, name) {\nlet from;\n");
    for (id, module) in modules.iter().enumerate().filter(|(_, m)| m.imports) {
        _ = writeln!(text, "if (referrer === {id}) {{");
        for (specifier, target) in &module.dynamic {
            let target = target.as_ref().map_err(Clone::clone);
            let target = target.and_then(|&id| errors[id].clone().map_or(Ok(id), Err));
            _ = write!(text, "if (name === {}) ", literal(specifier));
            _ = match target {
                Ok(target) => writeln!(text, "return m{target};"),
                Err(Rejection { kind, message }) => {
                    writeln!(text, "throw new {kind}({});", literal(&message))
                }
            };
        }
        _ = writeln!(text, "from = {};\n}}", literal(&module.label));
    }
    text.push_str(
        "throw new TypeError(`Cannot find module '${name}' imported from '${from}'`);\n}\n",
    );
}

/// The string literal of `text`.
fn literal(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        if c.is_control() || matches!(c, '"' | '\\' | '\u{2028}' | '\u{2029}') {
            _ = write!(out, "\\u{{{:x}}}", u32::from(c));
        } else {
            out.push(c);
        }
    }
    out.push('"');
    out
}

/// The modules an `import()` can name.
pub(super) fn dynamic_targets(modules: &[Module], errors: &[Option<Rejection>]) -> HashSet<usize> {
    let requests = modules.iter().flat_map(|module| &module.dynamic);
    requests
        .filter_map(|(_, target)| target.as_ref().ok().copied())
        .filter(|&id| errors[id].is_none())
        .collect()
}

/// Replace every `import()` in `body`, the statements of the program
/// `referrer`, by a call of the function `load` of the program `evaluator`,
/// and every `import.meta` by a call of a function added to `body`, whose
/// result has the given `url`.
pub(super) fn replace_hidden_calls(
    body: &mut Vec<Stmt>,
    links: &mut Links,
    referrer: usize,
    evaluator: usize,
    url: &str,
) -> anyhow::Result<()> {
    let mut calls = HiddenCalls {
        referrer,
        imports: false,
        meta: false,
    };
    body.visit_mut_with(&mut calls);
    if calls.imports {
        let target = Target::Binding {
            module: evaluator,
            name: "load".to_owned(),
        };
        links.imports.insert(IMPORT_BINDING.to_owned(), target);
    }
    if calls.meta {
        let text = format!(
            "var value; function meta() {{ return value ??= {{ __proto__: null, url: {} }}; }}",
            literal(url)
        );
        let mut added = super::module::statements(&parse(&text, Dialect::Js, Goal::Script)?);
        added.visit_mut_with(&mut MetaNames);
        body.append(&mut added);
    }
    Ok(())
}

/// The visitor of [`replace_hidden_calls`].
struct HiddenCalls {
    referrer: usize,
    /// Whether there was an `import()`.
    imports: bool,
    /// Whether there was an `import.meta`.
    meta: bool,
}

impl VisitMut for HiddenCalls {
    fn visit_mut_expr(&mut self, expr: &mut Expr) {
        expr.visit_mut_children_with(self);
        match expr {
            Expr::Call(call) => {
                if let Callee::Import(import) = &call.callee
                    && import.phase == ImportPhase::Evaluation
                {
                    self.imports = true;
                    let name = Ident::new_no_ctxt(IMPORT_BINDING.into(), import.span);
                    call.callee = Callee::Expr(Box::new(name.into()));
                    #[allow(clippy::cast_precision_loss)]
                    let referrer = Expr::from(self.referrer as f64);
                    call.args.insert(0, referrer.into());
                }
            }
            Expr::MetaProp(meta) if meta.kind == MetaPropKind::ImportMeta => {
                self.meta = true;
                let name = Ident::new_no_ctxt(META_BINDING.into(), meta.span);
                *expr = Expr::Call(CallExpr {
                    span: meta.span,
                    callee: Callee::Expr(Box::new(name.into())),
                    ..CallExpr::default()
                });
            }
            _ => {}
        }
    }
}

/// Gives the bindings behind `import.meta` names that no source code can
/// refer to, at a position that no other binding has.
struct MetaNames;

impl VisitMut for MetaNames {
    fn visit_mut_ident(&mut self, ident: &mut Ident) {
        ident.sym = match ident.sym.as_ref() {
            "value" => META_VALUE_BINDING.into(),
            _ => META_BINDING.into(),
        };
        ident.span = DUMMY_SP;
    }
}
