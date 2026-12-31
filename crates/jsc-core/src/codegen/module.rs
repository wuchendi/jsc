//! Module goal bodies (design/modules.md §5, §9): the statement list a
//! module body evaluates, the module early errors swc's parser does not
//! report, and the forms not supported.

use std::collections::{HashMap, HashSet};

use swc_common::{Span, Spanned};
use swc_ecma_ast::{
    BindingIdent, ClassDecl, Decl, DefaultDecl, ExportSpecifier, Expr, FnDecl, Ident,
    ImportSpecifier, Module, ModuleDecl, ModuleExportName, ModuleItem, Pat, Program, Stmt, VarDecl,
    VarDeclKind, VarDeclarator,
};

use super::JsStr;
use super::capture::{lexical_bindings, pat_names};
use crate::error::CompileError;
use crate::modules;

/// The hidden binding of an anonymous default export, which no source code
/// can name (design/modules.md §5).
pub(super) const DEFAULT_BINDING: &str = "*default*";

/// The `name` an anonymous function or class bound to `binding` takes.
pub(super) fn binding_function_name(binding: &str) -> JsStr {
    JsStr::from(if binding == DEFAULT_BINDING {
        "default"
    } else {
        binding
    })
}

/// The statements `program` evaluates. In a module an export declaration is
/// the declaration it holds, a default export is a declaration (bound to
/// [`DEFAULT_BINDING`] when anonymous), and the other import / export items
/// are nothing.
pub(super) fn statements(program: &Program) -> Vec<Stmt> {
    match program {
        Program::Script(script) => script.body.clone(),
        Program::Module(module) => module
            .body
            .iter()
            .filter_map(|item| match item {
                ModuleItem::Stmt(stmt) => Some(stmt.clone()),
                ModuleItem::ModuleDecl(decl) => exported_declaration(decl).map(Stmt::Decl),
            })
            .collect(),
    }
}

/// The declaration an export item evaluates, if any.
pub(super) fn exported_declaration(decl: &ModuleDecl) -> Option<Decl> {
    match decl {
        ModuleDecl::ExportDecl(export) => Some(export.decl.clone()),
        ModuleDecl::ExportDefaultDecl(export) => match &export.decl {
            DefaultDecl::Class(class) => Some(Decl::Class(ClassDecl {
                ident: default_ident(class.ident.as_ref(), export.span),
                declare: false,
                class: class.class.clone(),
            })),
            DefaultDecl::Fn(function) => Some(Decl::Fn(FnDecl {
                ident: default_ident(function.ident.as_ref(), export.span),
                declare: false,
                function: function.function.clone(),
            })),
            DefaultDecl::TsInterfaceDecl(_) => None,
        },
        ModuleDecl::ExportDefaultExpr(export) => {
            Some(default_expression(&export.expr, export.span))
        }
        _ => None,
    }
}

/// The binding of a default-exported declaration: its own name, else the
/// hidden one (positioned at the `export`, which no other binding is).
fn default_ident(own: Option<&Ident>, export: Span) -> Ident {
    own.cloned()
        .unwrap_or_else(|| Ident::new_no_ctxt(DEFAULT_BINDING.into(), export))
}

/// `export default expr`: a `const` of the hidden name.
fn default_expression(expr: &Expr, export: Span) -> Decl {
    Decl::Var(Box::new(VarDecl {
        span: export,
        kind: VarDeclKind::Const,
        decls: vec![VarDeclarator {
            span: export,
            name: Pat::Ident(BindingIdent {
                id: default_ident(None, export),
                type_ann: None,
            }),
            init: Some(Box::new(expr.clone())),
            definite: false,
        }],
        ..VarDecl::default()
    }))
}

/// Reject the TypeScript-only import / export forms in `module`, and a request
/// of a module that is not loaded (a program compiled without its graph).
pub(super) fn reject_unsupported(module: &modules::Module) -> anyhow::Result<()> {
    let Program::Module(program) = &module.program else {
        return Ok(());
    };
    for item in &program.body {
        let ModuleItem::ModuleDecl(decl) = item else {
            continue;
        };
        let src = match decl {
            ModuleDecl::Import(import) => Some(&import.src),
            ModuleDecl::ExportAll(export) => Some(&export.src),
            ModuleDecl::ExportNamed(export) => export.src.as_ref(),
            _ => None,
        };
        let what = match (decl, src) {
            (_, Some(src)) => {
                let specifier = src.value.to_string_lossy();
                if module.request(&specifier).is_some() {
                    continue;
                }
                &format!("module '{specifier}' is not loaded")
            }
            (ModuleDecl::TsImportEquals(_), _) => "`import … = …` is not supported",
            (ModuleDecl::TsExportAssignment(_), _) => "`export =` is not supported",
            (ModuleDecl::TsNamespaceExport(_), _) => "`export as namespace` is not supported",
            _ => continue,
        };
        return Err(CompileError::spanned(decl.span(), what).into());
    }
    Ok(())
}

/// The local names `module`'s import declarations bind.
pub(super) fn import_names(module: &Module) -> Vec<(String, Span)> {
    module
        .body
        .iter()
        .filter_map(|item| match item {
            ModuleItem::ModuleDecl(ModuleDecl::Import(import)) => Some(&import.specifiers),
            _ => None,
        })
        .flatten()
        .map(ImportSpecifier::local)
        .map(|local| (local.sym.to_string(), local.span))
        .collect()
}

/// The early errors of `module`'s export entries, whose body is `stmts`: a
/// name exported twice, an exported string that is not well-formed Unicode,
/// and an `export { x }` of a name the module does not declare.
pub(super) fn check_exports(module: &Module, stmts: &[Stmt]) -> Option<CompileError> {
    let mut exported: HashMap<JsStr, Span> = HashMap::new();
    let mut declared: Option<HashSet<String>> = None;
    for item in &module.body {
        let ModuleItem::ModuleDecl(decl) = item else {
            continue;
        };
        for (name, span) in exported_names(decl) {
            if exported.insert(name.clone(), span).is_some() {
                return Some(CompileError::spanned(
                    span,
                    format!("duplicate export of `{name}`"),
                ));
            }
        }
        let ModuleDecl::ExportNamed(export) = decl else {
            continue;
        };
        for specifier in &export.specifiers {
            let ExportSpecifier::Named(named) = specifier else {
                continue;
            };
            for name in std::iter::once(&named.orig).chain(&named.exported) {
                if let ModuleExportName::Str(s) = name
                    && s.value.as_str().is_none()
                {
                    return Some(CompileError::spanned(
                        s.span,
                        "an export name must be well-formed Unicode",
                    ));
                }
            }
            if let (None, ModuleExportName::Ident(local)) = (&export.src, &named.orig)
                && !declared
                    .get_or_insert_with(|| declared_names(module, stmts))
                    .contains(local.sym.as_ref())
            {
                return Some(CompileError::spanned(
                    local.span,
                    format!("export `{}` is not defined in the module", local.sym),
                ));
            }
        }
    }
    None
}

/// The names `decl` exports, each with its span.
pub(super) fn exported_names(decl: &ModuleDecl) -> Vec<(JsStr, Span)> {
    match decl {
        ModuleDecl::ExportDecl(export) => {
            let mut names = Vec::new();
            match &export.decl {
                Decl::Class(class) => names.push(class.ident.sym.to_string()),
                Decl::Fn(function) => names.push(function.ident.sym.to_string()),
                Decl::Var(var) => var
                    .decls
                    .iter()
                    .for_each(|d| pat_names(&d.name, &mut names)),
                _ => {}
            }
            names
                .iter()
                .map(|name| (JsStr::from(name.as_str()), export.span))
                .collect()
        }
        ModuleDecl::ExportDefaultDecl(export) => vec![(JsStr::from("default"), export.span)],
        ModuleDecl::ExportDefaultExpr(export) => vec![(JsStr::from("default"), export.span)],
        ModuleDecl::ExportNamed(export) => export
            .specifiers
            .iter()
            .map(|specifier| match specifier {
                ExportSpecifier::Namespace(ns) => export_name(&ns.name),
                ExportSpecifier::Default(default) => (
                    JsStr::from(default.exported.sym.as_ref()),
                    default.exported.span,
                ),
                ExportSpecifier::Named(named) => {
                    export_name(named.exported.as_ref().unwrap_or(&named.orig))
                }
            })
            .collect(),
        _ => Vec::new(),
    }
}

pub(super) fn export_name(name: &ModuleExportName) -> (JsStr, Span) {
    match name {
        ModuleExportName::Ident(ident) => (JsStr::from(ident.sym.as_ref()), ident.span),
        ModuleExportName::Str(s) => (super::lit_str(s), s.span),
    }
}

/// Every name declared at the top level of `module`, whose body is `stmts`.
fn declared_names(module: &Module, stmts: &[Stmt]) -> HashSet<String> {
    let mut vars = Vec::new();
    for stmt in stmts {
        super::early::var_names(stmt, &mut vars);
        if let Stmt::Decl(Decl::Fn(f)) = stmt {
            vars.push((f.ident.sym.to_string(), f.ident.span));
        }
    }
    vars.into_iter()
        .chain(import_names(module))
        .map(|(name, _)| name)
        .chain(lexical_bindings(stmts).into_iter().map(|(name, ..)| name))
        .collect()
}
