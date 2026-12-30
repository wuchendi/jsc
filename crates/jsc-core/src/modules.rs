//! The static module graph of a program (design/modules.md §2.2, §3.1):
//! resolving specifiers, loading and parsing every module reachable from the
//! entry, and ordering them for evaluation.
//!
//! The file system stays outside this crate, behind [`Loader`].

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};

use swc_common::{Span, Spanned};
use swc_ecma_ast::{ImportPhase, ModuleDecl, ModuleItem, ObjectLit, Str};

use crate::error::CompileError;
use crate::frontend::{Dialect, Goal, Program, Sources};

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

/// One program of a [`Graph`].
#[derive(Debug)]
pub struct Module {
    /// Its source.
    pub(crate) program: Program,
    /// The specifiers it requests, in source order, each with the index in the
    /// graph of the module it names.
    pub(crate) requests: Vec<(String, usize)>,
}

impl Module {
    /// The index of the module `specifier` names, when it is loaded.
    pub(crate) fn request(&self, specifier: &str) -> Option<usize> {
        let mut requests = self.requests.iter();
        requests.find_map(|(known, module)| (known == specifier).then_some(*module))
    }
}

/// A program and every module it loads, in evaluation order: the entry is the
/// last one.
#[derive(Debug)]
pub struct Graph {
    pub(crate) modules: Vec<Module>,
}

impl Graph {
    /// The graph of `program` alone.
    pub fn single(program: Program) -> Self {
        Self {
            modules: vec![Module {
                program,
                requests: Vec::new(),
            }],
        }
    }

    /// Load every module `entry`, whose file is `path`, reaches through
    /// import and re-export declarations. A script reaches none.
    ///
    /// # Errors
    ///
    /// A specifier that names no module, a module that cannot be read or
    /// parsed, or an import form that is not supported.
    pub fn load(
        sources: &mut Sources,
        entry: Program,
        path: &Path,
        loader: &dyn Loader,
    ) -> anyhow::Result<Self> {
        let path = loader.canonical(path);
        // The entry need not be among the loader's files.
        let is_file = |file: &Path| file == path || loader.is_file(file);
        let mut records = vec![Record::new(entry, path.clone())?];
        let mut ids = HashMap::from([(records[0].path.clone(), 0)]);
        let mut next = 0;
        while let Some(record) = records.get(next) {
            let mut targets = Vec::with_capacity(record.specifiers.len());
            let mut added = Vec::new();
            for (specifier, span) in &record.specifiers {
                let target =
                    loader.canonical(&resolve(specifier, *span, &record.path, &is_file, loader)?);
                let known = records.len() + added.len();
                let id = *ids.entry(target.clone()).or_insert(known);
                if id == known {
                    added.push(read_module(sources, &target, *span, loader)?);
                }
                targets.push(id);
            }
            records.extend(added);
            records[next].targets = targets;
            next += 1;
        }
        Ok(Self::ordered(records))
    }

    /// `records`, whose first is the entry, in the order `Evaluate` runs them:
    /// the depth-first post-order over the requests, a module already on the
    /// path (a cycle) being skipped.
    fn ordered(records: Vec<Record>) -> Self {
        let mut position = vec![None; records.len()];
        let mut visited = vec![false; records.len()];
        let mut order = Vec::with_capacity(records.len());
        // The modules on the path, each with its next request.
        let mut path = vec![(0, 0)];
        visited[0] = true;
        while let Some((id, request)) = path.last_mut() {
            let id = *id;
            if let Some(&target) = records[id].targets.get(*request) {
                *request += 1;
                if !visited[target] {
                    visited[target] = true;
                    path.push((target, 0));
                }
            } else {
                position[id] = Some(order.len());
                order.push(id);
                path.pop();
            }
        }
        let mut records: Vec<Option<Record>> = records.into_iter().map(Some).collect();
        let modules = order
            .into_iter()
            .filter_map(|id| records[id].take())
            .map(|record| Module {
                program: record.program,
                requests: record
                    .specifiers
                    .into_iter()
                    .zip(record.targets)
                    .filter_map(|((specifier, _), target)| Some((specifier, position[target]?)))
                    .collect(),
            })
            .collect();
        Self { modules }
    }
}

/// A module being loaded.
struct Record {
    program: Program,
    path: PathBuf,
    /// The specifiers it requests, in source order, without repeats.
    specifiers: Vec<(String, Span)>,
    /// The index of the record each of `specifiers` names.
    targets: Vec<usize>,
}

impl Record {
    fn new(program: Program, path: PathBuf) -> anyhow::Result<Self> {
        Ok(Self {
            specifiers: requested(&program)?,
            program,
            path,
            targets: Vec::new(),
        })
    }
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
        Some("json") => return Err(fail("JSON modules are not supported yet".to_owned()).into()),
        _ => Dialect::Js,
    };
    let label = loader.label(path);
    let src = loader
        .read(path)
        .map_err(|e| fail(format!("cannot read {label}: {e}")))?;
    let program = sources.parse(&label, &src, dialect, Goal::Module)?;
    Record::new(program, path.to_owned())
}

/// The specifiers `program` requests, in source order, without repeats.
fn requested(program: &Program) -> anyhow::Result<Vec<(String, Span)>> {
    let Program::Module(module) = program else {
        return Ok(Vec::new());
    };
    let mut specifiers: Vec<(String, Span)> = Vec::new();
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
        if with.is_some_and(|attributes| !attributes.props.is_empty()) {
            return Err(CompileError::spanned(
                decl.span(),
                "import attributes are not supported yet",
            )
            .into());
        }
        let specifier = src.value.to_string_lossy().into_owned();
        if !specifiers.iter().any(|(known, _)| *known == specifier) {
            specifiers.push((specifier, src.span));
        }
    }
    Ok(specifiers)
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
        Graph::load(&mut sources, entry, Path::new(path), &loader).map_err(|e| e.to_string())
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
                &[("/main.js", "import a from './x.json' with { type: 'json' }")],
                "import attributes are not supported yet",
            ),
        ] {
            let err = load(files).expect_err("should not load");
            assert!(err.contains(expected), "{files:?}: {err}");
        }
    }
}
