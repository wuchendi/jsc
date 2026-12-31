//! The module graph of a program (design/modules.md §2.2, §3.1, §7.2):
//! resolving specifiers, loading and parsing every module reachable from the
//! entry, and ordering them for evaluation.
//!
//! The file system stays outside this crate, behind [`Loader`].

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::{Component, Path, PathBuf};

use serde::de::IgnoredAny;
use swc_common::{Span, Spanned};
use swc_ecma_ast::{
    CallExpr, Callee, Expr, ImportPhase, KeyValueProp, Lit, ModuleDecl, ModuleItem, ObjectLit,
    Prop, PropName, PropOrSpread, Str, TplElement,
};
use swc_ecma_visit::{Visit, VisitWith};

use crate::error::CompileError;
use crate::frontend::{Dialect, Goal, Program, Sources, parse};

/// Where modules are read from.
pub trait Loader {
    /// The source text of the module at `path`.
    ///
    /// # Errors
    ///
    /// The reason the module cannot be read.
    fn read(&self, path: &Path) -> Result<String, String>;

    /// Whether `path` names a module.
    fn is_file(&self, path: &Path) -> bool;

    /// The identity of the module at `path`: two paths with the same one are
    /// the same module.
    fn canonical(&self, path: &Path) -> PathBuf;

    /// The name of the module at `path` in diagnostics.
    fn label(&self, path: &Path) -> String;
}

/// Modules held in memory, keyed by absolute path.
#[derive(Debug, Default)]
pub struct MapLoader(HashMap<PathBuf, String>);

impl MapLoader {
    /// The modules `files`, each a path and its source.
    pub fn new(files: impl IntoIterator<Item = (String, String)>) -> Self {
        Self(
            files
                .into_iter()
                .map(|(path, src)| (normalize(Path::new(&path)), src))
                .collect(),
        )
    }
}

impl Loader for MapLoader {
    fn read(&self, path: &Path) -> Result<String, String> {
        self.0
            .get(path)
            .cloned()
            .ok_or_else(|| "no such module".to_owned())
    }

    fn is_file(&self, path: &Path) -> bool {
        self.0.contains_key(path)
    }

    fn canonical(&self, path: &Path) -> PathBuf {
        path.to_owned()
    }

    fn label(&self, path: &Path) -> String {
        path.display().to_string()
    }
}

/// Why an `import()` rejects without evaluating a module.
#[derive(Debug, Clone)]
pub(crate) struct Rejection {
    /// The name of the error's constructor.
    pub(crate) kind: &'static str,
    pub(crate) message: String,
}

impl Rejection {
    /// The rejection for a module that `error` keeps from being linked.
    pub(crate) fn syntax(error: &anyhow::Error) -> Self {
        let message = error.to_string();
        let message = message.strip_prefix("SyntaxError: ").unwrap_or(&message);
        Self {
            kind: "SyntaxError",
            message: message.to_owned(),
        }
    }

    /// The rejection for a module that is not found, as `error` tells.
    fn missing(error: &anyhow::Error) -> Self {
        Self {
            kind: "TypeError",
            message: error.to_string(),
        }
    }
}

/// One program of a [`Graph`].
#[derive(Debug)]
pub struct Module {
    /// Its source; an empty module when it could not be loaded.
    pub(crate) program: Program,
    /// The specifiers it requests, in source order, each with the index in the
    /// graph of the module it names.
    pub(crate) requests: Vec<(String, usize)>,
    /// Whether it is a JSON module.
    pub(crate) json: bool,
    /// Whether it contains an `import()`.
    pub(crate) imports: bool,
    /// The specifiers its `import()`s may be called with, each with the index
    /// of the module it names.
    pub(crate) dynamic: Vec<(String, Result<usize, Rejection>)>,
    /// Why it could not be loaded. Only an `import()` leads to such a module.
    pub(crate) error: Option<Rejection>,
    /// Its name in messages.
    pub(crate) label: String,
    /// Its `import.meta.url`.
    pub(crate) url: String,
}

impl Module {
    /// The index of the module `specifier` names, when it is loaded.
    pub(crate) fn request(&self, specifier: &str) -> Option<usize> {
        let mut requests = self.requests.iter();
        requests.find_map(|(known, module)| (known == specifier).then_some(*module))
    }
}

/// A program and every module it loads: the scripts that run before it, then
/// the modules it requests in evaluation order and the program itself, then
/// the modules only an `import()` reaches.
#[derive(Debug)]
pub struct Graph {
    pub(crate) modules: Vec<Module>,
    /// The number of scripts that run before the entry.
    pub(crate) preloads: usize,
    /// The index of the entry.
    pub(crate) entry: usize,
}

impl Graph {
    /// The graph of `program` alone.
    pub fn single(program: Program) -> Self {
        let scan = ImportCalls::of(&program);
        Self {
            modules: vec![Module {
                program,
                requests: Vec::new(),
                json: false,
                imports: scan.found,
                dynamic: Vec::new(),
                error: None,
                label: "/main.js".to_owned(),
                url: "file:///main.js".to_owned(),
            }],
            preloads: 0,
            entry: 0,
        }
    }

    /// Load every module that `entry`, or one of the scripts `preloads` that
    /// run before it, reaches. Each program comes with the path of its file.
    /// A module only an `import()` reaches may fail to load: the `import()`
    /// rejects then.
    ///
    /// # Errors
    ///
    /// A specifier that names no module, a module that cannot be read or
    /// parsed, or an import form that is not supported, among the modules
    /// `entry` reaches through import and re-export declarations.
    pub fn load(
        sources: &mut Sources,
        preloads: Vec<(Program, PathBuf)>,
        entry: (Program, PathBuf),
        loader: &dyn Loader,
    ) -> anyhow::Result<Self> {
        let scripts = preloads.len();
        let entry_path = loader.canonical(&entry.1);
        let mut records = Vec::with_capacity(scripts + 1);
        for (program, path) in preloads.into_iter().chain([entry]) {
            records.push(Record::new(program, loader.canonical(&path))?);
        }
        let mut loading = Loading {
            sources,
            loader,
            ids: HashMap::from([(entry_path.clone(), scripts)]),
            entry: entry_path,
            records,
        };
        let mut next = scripts;
        while next < loading.records.len() {
            loading.request(next)?;
            next += 1;
        }
        let linked = next;
        next = 0;
        while next < loading.records.len() {
            if next >= linked
                && let Err(error) = loading.request(next)
            {
                let record = &mut loading.records[next];
                record.fail(Rejection::syntax(&error));
            }
            loading.request_dynamic(next);
            next += 1;
        }
        Ok(Self::ordered(loading.records, scripts, loader))
    }

    /// `records`, of which the one at `entry` follows the preload scripts, in
    /// the order `Evaluate` runs them: the depth-first post-order over the
    /// requests, a module already on the path (a cycle) being skipped.
    fn ordered(records: Vec<Record>, entry: usize, loader: &dyn Loader) -> Self {
        let mut position = vec![0; records.len()];
        let mut visited = vec![false; records.len()];
        let mut order = Vec::with_capacity(records.len());
        for root in 0..records.len() {
            if visited[root] {
                continue;
            }
            visited[root] = true;
            // The modules on the path, each with its next request.
            let mut path = vec![(root, 0)];
            while let Some((id, request)) = path.last_mut() {
                let id = *id;
                if let Some(&target) = records[id].targets.get(*request) {
                    *request += 1;
                    if !visited[target] {
                        visited[target] = true;
                        path.push((target, 0));
                    }
                } else {
                    position[id] = order.len();
                    order.push(id);
                    path.pop();
                }
            }
        }
        let mut records: Vec<Option<Record>> = records.into_iter().map(Some).collect();
        let modules = order
            .into_iter()
            .filter_map(|id| records[id].take())
            .map(|record| Module {
                requests: record
                    .requests
                    .into_iter()
                    .zip(record.targets)
                    .map(|(request, target)| (request.specifier, position[target]))
                    .collect(),
                json: is_json(&record.path),
                imports: record.calls.found,
                dynamic: record
                    .dynamic
                    .into_iter()
                    .map(|(specifier, target)| (specifier, target.map(|id| position[id])))
                    .collect(),
                error: record.error,
                label: loader.label(&record.path),
                url: file_url(&record.path),
                program: record.program,
            })
            .collect();
        Self {
            modules,
            preloads: entry,
            entry: position[entry],
        }
    }
}

/// The state of [`Graph::load`].
struct Loading<'a> {
    sources: &'a mut Sources,
    loader: &'a dyn Loader,
    /// The path of the entry, which need not be among the loader's files.
    entry: PathBuf,
    records: Vec<Record>,
    /// The index of the record of each module.
    ids: HashMap<PathBuf, usize>,
}

impl Loading<'_> {
    /// The path `specifier`, requested at `span` by the record `referrer`,
    /// names.
    fn resolve(&self, referrer: usize, specifier: &str, span: Span) -> anyhow::Result<PathBuf> {
        let is_file = |file: &Path| file == self.entry || self.loader.is_file(file);
        let referrer = &self.records[referrer].path;
        let path = resolve(specifier, span, referrer, &is_file, self.loader)?;
        Ok(self.loader.canonical(&path))
    }

    /// Load the modules the record `id` requests.
    fn request(&mut self, id: usize) -> anyhow::Result<()> {
        for request in self.records[id].requests.clone() {
            let Request {
                specifier,
                span,
                json,
            } = request;
            let path = self.resolve(id, &specifier, span)?;
            if json != is_json(&path) {
                let msg = if json {
                    format!("SyntaxError: '{specifier}' is not a JSON module")
                } else {
                    format!(
                        "SyntaxError: '{specifier}' is a JSON module; \
                         import it with {{ type: \"json\" }}"
                    )
                };
                return Err(CompileError::spanned(span, msg).into());
            }
            let target = if let Some(&known) = self.ids.get(&path) {
                known
            } else {
                let record = read_module(self.sources, &path, span, self.loader)?;
                self.add(path, record)
            };
            self.records[id].targets.push(target);
        }
        Ok(())
    }

    /// Load the modules the `import()`s of the record `id` may name.
    fn request_dynamic(&mut self, id: usize) {
        let calls = std::mem::take(&mut self.records[id].calls);
        let candidates = calls.computed.then_some(&calls.strings);
        let candidates = candidates.into_iter().flatten().map(|name| (name, false));
        let requests = calls.literals.iter().map(|name| (name, true));
        let mut dynamic: Vec<(String, Result<usize, Rejection>)> = Vec::new();
        for ((specifier, span), literal) in requests.chain(candidates) {
            if dynamic.iter().any(|(known, _)| known == specifier) {
                continue;
            }
            let target = match self.resolve(id, specifier, *span) {
                Ok(path) => Ok(self.load_dynamic(path, *span)),
                Err(error) if literal => Err(Rejection::missing(&error)),
                Err(_) => continue,
            };
            dynamic.push((specifier.clone(), target));
        }
        self.records[id].dynamic = dynamic;
        self.records[id].calls = calls;
    }

    /// The index of the module at `path`, which an `import()` at `span` may
    /// name.
    fn load_dynamic(&mut self, path: PathBuf, span: Span) -> usize {
        if let Some(&known) = self.ids.get(&path) {
            return known;
        }
        let record = read_module(self.sources, &path, span, self.loader).unwrap_or_else(|error| {
            let mut record = Record {
                program: Program::Module(swc_ecma_ast::Module::default()),
                path: path.clone(),
                requests: Vec::new(),
                targets: Vec::new(),
                calls: ImportCalls::default(),
                dynamic: Vec::new(),
                error: None,
            };
            record.fail(Rejection::syntax(&error));
            record
        });
        self.add(path, record)
    }

    fn add(&mut self, path: PathBuf, record: Record) -> usize {
        let id = self.records.len();
        self.ids.insert(path, id);
        self.records.push(record);
        id
    }
}

/// What an import or re-export declaration requests.
#[derive(Clone)]
struct Request {
    specifier: String,
    /// The position of the specifier.
    span: Span,
    /// Whether it has the attribute `type: "json"`.
    json: bool,
}

/// A module being loaded.
struct Record {
    program: Program,
    path: PathBuf,
    /// What it requests, in source order, without repeats.
    requests: Vec<Request>,
    /// The index of the record each of `requests` names.
    targets: Vec<usize>,
    calls: ImportCalls,
    /// See [`Module::dynamic`].
    dynamic: Vec<(String, Result<usize, Rejection>)>,
    /// See [`Module::error`].
    error: Option<Rejection>,
}

impl Record {
    fn new(program: Program, path: PathBuf) -> anyhow::Result<Self> {
        Ok(Self {
            requests: requested(&program)?,
            calls: ImportCalls::of(&program),
            program,
            path,
            targets: Vec::new(),
            dynamic: Vec::new(),
            error: None,
        })
    }

    /// Turn it into a module that could not be loaded.
    fn fail(&mut self, error: Rejection) {
        self.program = Program::Module(swc_ecma_ast::Module::default());
        self.requests.clear();
        self.targets.clear();
        self.calls = ImportCalls::default();
        self.error = Some(error);
    }
}

/// The `import()` calls of a program.
#[derive(Default)]
struct ImportCalls {
    /// Whether there is one.
    found: bool,
    /// Their literal specifiers.
    literals: Vec<(String, Span)>,
    /// Whether one has a computed specifier.
    computed: bool,
    /// The string literals that look like a path, which a computed specifier
    /// may evaluate to.
    strings: Vec<(String, Span)>,
}

impl ImportCalls {
    fn of(program: &Program) -> Self {
        let mut calls = Self::default();
        program.visit_with(&mut calls);
        calls
    }

    fn string(&mut self, value: String, span: Span) {
        if ["./", "../", "/"]
            .iter()
            .any(|head| value.starts_with(head))
        {
            self.strings.push((value, span));
        }
    }
}

impl Visit for ImportCalls {
    fn visit_call_expr(&mut self, call: &CallExpr) {
        if let Callee::Import(import) = &call.callee
            && import.phase == ImportPhase::Evaluation
            && let Some(specifier) = call.args.first()
        {
            self.found = true;
            match literal(&specifier.expr) {
                Some(specifier) => self.literals.push(specifier),
                None => self.computed = true,
            }
        }
        call.visit_children_with(self);
    }
    fn visit_str(&mut self, s: &Str) {
        self.string(s.value.to_string_lossy().into_owned(), s.span);
    }
    fn visit_tpl_element(&mut self, part: &TplElement) {
        if let Some(text) = &part.cooked {
            self.string(text.to_string_lossy().into_owned(), part.span);
        }
    }
}

/// The value of `expr` when it is a string or template literal.
fn literal(expr: &Expr) -> Option<(String, Span)> {
    match expr {
        Expr::Paren(paren) => literal(&paren.expr),
        Expr::Lit(Lit::Str(s)) => Some((s.value.to_string_lossy().into_owned(), s.span)),
        Expr::Tpl(template) if template.exprs.is_empty() => {
            let text = template.quasis.first()?.cooked.as_ref()?;
            Some((text.to_string_lossy().into_owned(), template.span))
        }
        _ => None,
    }
}

/// The `file:` URL of the absolute `path`.
fn file_url(path: &Path) -> String {
    let mut url = String::from("file://");
    for &byte in path.as_os_str().as_encoded_bytes() {
        match byte {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' => url.push(char::from(byte)),
            _ if b"/-_.~!$&'()*+,;=:@[]|".contains(&byte) => url.push(char::from(byte)),
            _ => _ = write!(url, "%{byte:02X}"),
        }
    }
    url
}

/// Read and parse the module at `path`, requested at `span`.
fn read_module(
    sources: &mut Sources,
    path: &Path,
    span: Span,
    loader: &dyn Loader,
) -> anyhow::Result<Record> {
    let fail = |msg: String| CompileError::spanned(span, msg);
    let dialect = match path.extension().and_then(|e| e.to_str()) {
        Some("ts" | "mts" | "cts") => Dialect::Ts,
        Some("tsx" | "jsx") => {
            return Err(fail(format!("{}: JSX/TSX is not supported", loader.label(path))).into());
        }
        _ => Dialect::Js,
    };
    let label = loader.label(path);
    let src = loader
        .read(path)
        .map_err(|e| fail(format!("cannot read {label}: {e}")))?;
    let program = if is_json(path) {
        json_program(&src)
            .map_err(|e| fail(format!("SyntaxError: {label} is not valid JSON: {e}")))?
    } else {
        sources.parse(&label, &src, dialect, Goal::Module)?
    };
    Record::new(program, path.to_owned())
}

/// Whether the file at `path` is a JSON module.
fn is_json(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension == "json")
}

/// The program of the JSON module `src` (`ParseJSONModule`), in which `JSON`
/// is the intrinsic.
fn json_program(src: &str) -> anyhow::Result<Program> {
    let src = src.strip_prefix('\u{feff}').unwrap_or(src);
    serde_json::from_str::<IgnoredAny>(src)?;
    let program = format!("export default JSON.parse({});", string_literal(src));
    parse(&program, Dialect::Js, Goal::Module)
}

/// The JavaScript string literal of `text`.
pub(crate) fn string_literal(text: &str) -> String {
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

/// What `program` requests, in source order, without repeats.
fn requested(program: &Program) -> anyhow::Result<Vec<Request>> {
    let Program::Module(module) = program else {
        return Ok(Vec::new());
    };
    let mut requests: Vec<Request> = Vec::new();
    for item in &module.body {
        let ModuleItem::ModuleDecl(decl) = item else {
            continue;
        };
        let (src, with): (&Str, Option<&ObjectLit>) = match decl {
            ModuleDecl::Import(import) => {
                let phase = match import.phase {
                    ImportPhase::Evaluation => None,
                    ImportPhase::Source => Some("source phase imports are not supported"),
                    ImportPhase::Defer => Some("`import defer` is not supported"),
                };
                if let Some(msg) = phase {
                    return Err(CompileError::spanned(import.span, msg).into());
                }
                (&import.src, import.with.as_deref())
            }
            ModuleDecl::ExportAll(export) => (&export.src, export.with.as_deref()),
            ModuleDecl::ExportNamed(export) => match &export.src {
                Some(src) => (src, export.with.as_deref()),
                None => continue,
            },
            _ => continue,
        };
        let json = with.map_or(Ok(false), attributes)?;
        let specifier = src.value.to_string_lossy().into_owned();
        let known = |r: &Request| r.specifier == specifier && r.json == json;
        if !requests.iter().any(known) {
            requests.push(Request {
                specifier,
                span: src.span,
                json,
            });
        }
    }
    Ok(requests)
}

/// Whether the attributes `with` of a declaration are `type: "json"`, the only
/// ones supported, rather than none.
fn attributes(with: &ObjectLit) -> anyhow::Result<bool> {
    let mut entries: Vec<(String, String, Span)> = Vec::new();
    for prop in &with.props {
        let entry = match prop {
            PropOrSpread::Prop(prop) => match &**prop {
                Prop::KeyValue(KeyValueProp { key, value }) => match (key, &**value) {
                    (PropName::Ident(key), Expr::Lit(Lit::Str(value))) => {
                        Some((key.sym.to_string(), value))
                    }
                    (PropName::Str(key), Expr::Lit(Lit::Str(value))) => {
                        Some((key.value.to_string_lossy().into_owned(), value))
                    }
                    _ => None,
                },
                _ => None,
            },
            PropOrSpread::Spread(_) => None,
        };
        let Some((key, value)) = entry else {
            let msg = "SyntaxError: an import attribute must be a name and a string";
            return Err(CompileError::spanned(prop.span(), msg).into());
        };
        if entries.iter().any(|(known, ..)| *known == key) {
            let msg = format!("SyntaxError: duplicate import attribute '{key}'");
            return Err(CompileError::spanned(prop.span(), msg).into());
        }
        entries.push((key, value.value.to_string_lossy().into_owned(), prop.span()));
    }
    let mut entries = entries.iter();
    if let Some((key, value, span)) = entries.find(|(k, v, _)| k != "type" || v != "json") {
        let msg = format!("SyntaxError: Import attribute '{key}: \"{value}\"' is not supported");
        return Err(CompileError::spanned(*span, msg).into());
    }
    Ok(!with.props.is_empty())
}

/// The path `specifier`, requested at `span` by the module at `referrer`,
/// names (design/modules.md §2.2): the file itself, else for a TypeScript
/// referrer the `.ts` file a `.js` name stands for, else for a name without a
/// known extension the only file with one added.
fn resolve(
    specifier: &str,
    span: Span,
    referrer: &Path,
    is_file: &dyn Fn(&Path) -> bool,
    loader: &dyn Loader,
) -> anyhow::Result<PathBuf> {
    let relative = specifier.starts_with("./")
        || specifier.starts_with("../")
        || matches!(specifier, "." | "..");
    let base = if relative || specifier.starts_with('/') {
        let directory = referrer.parent().unwrap_or(Path::new("/"));
        normalize(&directory.join(specifier))
    } else {
        return Err(CompileError::spanned(
            span,
            format!(
                "cannot resolve bare specifier '{specifier}': \
                 only relative and absolute paths are supported"
            ),
        )
        .into());
    };
    if is_file(&base) {
        return Ok(base);
    }
    let extension = |path: &Path| path.extension().and_then(|e| e.to_str()).map(str::to_owned);
    let mut candidates = Vec::new();
    if matches!(
        extension(referrer).as_deref(),
        Some("ts" | "mts" | "cts" | "tsx")
    ) {
        let source = match extension(&base).as_deref() {
            Some("js") => Some("ts"),
            Some("mjs") => Some("mts"),
            Some("cjs") => Some("cts"),
            _ => None,
        };
        candidates.extend(source.map(|source| base.with_extension(source)));
    }
    if candidates.is_empty() {
        let with = |suffix: &str| {
            let mut path = base.clone().into_os_string();
            path.push(suffix);
            PathBuf::from(path)
        };
        candidates.extend([".ts", ".mts", ".js", ".mjs", ".json"].map(with));
        candidates.extend(["index.ts", "index.js"].map(|name| base.join(name)));
    }
    let found: Vec<&PathBuf> = candidates.iter().filter(|p| is_file(p)).collect();
    let labels = |paths: &[&PathBuf]| {
        let labels: Vec<String> = paths.iter().map(|path| loader.label(path)).collect();
        labels.join(", ")
    };
    match found.as_slice() {
        [path] => Ok((*path).clone()),
        [] => {
            let tried: Vec<&PathBuf> = std::iter::once(&base).chain(&candidates).collect();
            Err(CompileError::spanned(
                span,
                format!(
                    "cannot find module '{specifier}' imported from '{}' (tried: {})",
                    loader.label(referrer),
                    labels(&tried)
                ),
            )
            .into())
        }
        several => Err(CompileError::spanned(
            span,
            format!("module '{specifier}' is ambiguous: {}", labels(several)),
        )
        .into()),
    }
}

/// `path` with its `.` and `..` components resolved lexically.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::panic)]

    use super::*;

    /// The labels of the graph of `/main.js` over `files`, in order; or the
    /// error.
    fn order(files: &[(&str, &str)]) -> Result<Vec<usize>, String> {
        load(files).map(|graph| {
            graph
                .modules
                .iter()
                .map(|module| module.requests.len())
                .collect()
        })
    }

    fn load(files: &[(&str, &str)]) -> Result<Graph, String> {
        let loader = MapLoader::new(
            files
                .iter()
                .map(|&(path, src)| (path.to_owned(), src.to_owned())),
        );
        let (path, src) = files[0];
        let mut sources = Sources::default();
        let dialect = match Path::new(path).extension() {
            Some(extension) if extension == "ts" => Dialect::Ts,
            _ => Dialect::Js,
        };
        let entry = sources
            .parse(path, src, dialect, Goal::Module)
            .expect("the entry should parse");
        let entry = (entry, PathBuf::from(path));
        Graph::load(&mut sources, Vec::new(), entry, &loader).map_err(|e| e.to_string())
    }

    #[test]
    fn orders_dependencies_first() {
        // main -> a -> c, main -> b -> c; the entry requests two modules.
        assert_eq!(
            order(&[
                ("/main.js", "import './a.js'; import './b.js'"),
                ("/a.js", "import './c.js'; import './c.js'"),
                ("/b.js", "import './c.js'"),
                ("/c.js", ""),
            ]),
            Ok(vec![0, 1, 1, 2])
        );
    }

    #[test]
    fn a_cycle_ends_at_the_entry() {
        let graph = load(&[
            ("/main.js", "import './a.js'"),
            ("/a.js", "import './main.js'; import './a.js'"),
        ])
        .expect("should load");
        assert_eq!(graph.modules[0].request("./main.js"), Some(1));
        assert_eq!(graph.modules[0].request("./a.js"), Some(0));
        assert_eq!(graph.modules[1].request("./a.js"), Some(0));
    }

    #[test]
    fn resolves_specifiers() {
        for (entry, src, target) in [
            ("/d/main.js", "import '../x.js'", "/x.js"),
            ("/d/main.js", "import '/x.js'", "/x.js"),
            ("/main.js", "import './x'", "/x.ts"),
            ("/main.js", "import './x'", "/x/index.js"),
            ("/main.ts", "import './x.js'", "/x.ts"),
            ("/main.ts", "import './x.mjs'", "/x.mts"),
        ] {
            assert_eq!(
                order(&[(entry, src), (target, "")]),
                Ok(vec![0, 1]),
                "`{src}` from {entry} should be {target}"
            );
        }
    }

    #[test]
    fn rejects_unresolvable_specifiers() {
        for (files, expected) in [
            (
                &[("/main.js", "import 'lodash'")][..],
                "cannot resolve bare specifier 'lodash'",
            ),
            (
                &[("/main.js", "import './x.js'")],
                "cannot find module './x.js' imported from '/main.js' (tried: /x.js, ",
            ),
            (
                &[("/main.js", "import './x'"), ("/x.ts", ""), ("/x.js", "")],
                "module './x' is ambiguous: /x.ts, /x.js",
            ),
            (
                // Only TypeScript may name the emitted file.
                &[("/main.js", "import './x.js'"), ("/x.ts", "")],
                "cannot find module './x.js'",
            ),
            (
                &[("/main.js", "import a from './x'"), ("/x.json", "1")],
                "'./x' is a JSON module; import it with { type: \"json\" }",
            ),
        ] {
            let err = load(files).expect_err("should not load");
            assert!(err.contains(expected), "{files:?}: {err}");
        }
    }

    #[test]
    fn dynamic_modules_follow_the_entry() {
        let graph = load(&[
            (
                "/main.js",
                "import './a.js'; import('./b.js'); import(`./no.js`)",
            ),
            ("/a.js", "const s = './c.js'; import(s + ''); './none.js'"),
            ("/b.js", "import './a.js'; import './d.js'"),
            ("/c.js", "let ="),
            ("/d.js", "import './none.js'"),
        ])
        .expect("should load");
        let labels: Vec<_> = graph.modules.iter().map(|m| m.label.as_str()).collect();
        assert_eq!(labels, ["/a.js", "/main.js", "/d.js", "/b.js", "/c.js"]);
        assert_eq!(graph.entry, 1);
        let dynamic = |id: usize| -> Vec<_> {
            let requests = graph.modules[id].dynamic.iter();
            requests
                .map(|(name, target)| (name.as_str(), target.as_ref().ok().copied()))
                .collect()
        };
        assert_eq!(dynamic(0), [("./c.js", Some(4))]);
        assert_eq!(dynamic(1), [("./b.js", Some(3)), ("./no.js", None)]);
        let failed: Vec<_> = graph.modules.iter().map(|m| m.error.is_some()).collect();
        assert_eq!(failed, [false, false, true, false, true]);
    }

    #[test]
    fn urls_are_percent_encoded() {
        assert_eq!(
            file_url(Path::new("/a b/é%#?.js")),
            "file:///a%20b/%C3%A9%25%23%3F.js"
        );
    }
}
