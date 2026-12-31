#![forbid(unsafe_code)]
//! `jsc` command-line entry point.
//!
//! A thin [`clap`] shell over [`jsc_core`] with node-like modes:
//!
//! - `jsc FILE` / `jsc -e SRC` — compile and run; only `console` output is
//!   printed.
//! - `jsc -p SRC` — compile and run, then print the completion value.
//! - `jsc build FILE -o OUT.wasm` — emit the WebAssembly module (`-o -` writes
//!   to stdout).
//!
//! A source is a Script unless its extension is `.mjs` / `.mts` or it uses
//! module syntax (`.cjs` / `.cts` are always Scripts); `--module` and
//! `--script` force the goal. `--preload FILE` evaluates scripts first, in the
//! same realm. A module's imports are relative or absolute paths.
//!
//! FILE sources ending in `.ts`, `.mts` or `.cts` are compiled as TypeScript
//! (types are stripped); `.tsx` is rejected; every other FILE and all `-e` /
//! `-p` input is JavaScript.
//!
//! Running keeps the native code of a module in wasmtime's on-disk cache
//! (`$XDG_CACHE_HOME/wasmtime`); setting `JSC_NO_CACHE` turns that off.
//!
//! Exit codes: the module's exit code (`0` success, `1` uncaught exception), `1`
//! on a trap or I/O failure, `2` compile error.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use jsc_core::emit::{CompileOptions, StackGuard};
use jsc_core::frontend::{Dialect, Goal, Program, Sources};
use jsc_core::modules::{Graph, Loader};
use jsc_core::run::Sinks;

/// Compile JavaScript/TypeScript to WebAssembly and run it, node-style.
#[derive(Parser)]
#[command(name = "jsc", version, about)]
#[command(args_conflicts_with_subcommands = true, subcommand_negates_reqs = true)]
#[command(group(
    clap::ArgGroup::new("source").required(true).args(["eval", "print", "file"])
))]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,

    /// Run an inline source string, printing only console output.
    #[arg(short, long, value_name = "SRC", allow_hyphen_values = true)]
    eval: Option<String>,

    /// Run an inline source string and print its completion value.
    #[arg(short, long, value_name = "SRC", allow_hyphen_values = true)]
    print: Option<String>,

    /// Run a JavaScript or TypeScript source file, printing only console output.
    #[arg(value_name = "FILE")]
    file: Option<String>,

    #[command(flatten)]
    source: SourceArgs,
}

/// How the source is read.
#[derive(clap::Args)]
struct SourceArgs {
    /// Treat the source as a module.
    #[arg(long, conflicts_with = "script")]
    module: bool,

    /// Treat the source as a script.
    #[arg(long)]
    script: bool,

    /// Evaluate a script file first, in the same realm (repeatable, in order).
    #[arg(long, value_name = "FILE")]
    preload: Vec<String>,
}

impl SourceArgs {
    /// The goal of the entry source, `path` being its file.
    fn goal(&self, path: Option<&str>) -> Goal {
        if self.module {
            return Goal::Module;
        }
        if self.script {
            return Goal::Script;
        }
        match path.and_then(extension) {
            Some("mjs" | "mts") => Goal::Module,
            Some("cjs" | "cts") => Goal::Script,
            _ => Goal::Detect,
        }
    }
}

#[derive(Subcommand)]
enum Command {
    /// Compile FILE to a WebAssembly module.
    Build {
        /// JavaScript or TypeScript source file to compile.
        #[arg(value_name = "FILE")]
        file: String,

        /// Output path for the module bytes; `-` writes to stdout.
        #[arg(short, long, value_name = "OUT", allow_hyphen_values = true)]
        output: String,

        #[command(flatten)]
        source: SourceArgs,
    },
}

/// A failed CLI run, carrying the process exit code it maps to.
enum Failure {
    /// Parse or lower failed (exit 2).
    Compile(anyhow::Error),
    /// Uncaught exception, runtime trap, or I/O failure (exit 1).
    Runtime(anyhow::Error),
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let result = match cli.command {
        Some(Command::Build {
            file,
            output,
            source,
        }) => build(&file, &output, &source).map(|()| 0),
        None => run(cli.eval, cli.print, cli.file, &cli.source),
    };
    match result {
        Ok(code) => ExitCode::from(code),
        Err(Failure::Compile(err)) => {
            eprintln!("{err:#}");
            ExitCode::from(2)
        }
        Err(Failure::Runtime(err)) => {
            eprintln!("{err:#}");
            ExitCode::from(1)
        }
    }
}

/// Run the `-e` / `-p` / FILE form and return the process exit code. The
/// `source` `ArgGroup` guarantees exactly one source is present.
fn run(
    eval: Option<String>,
    print: Option<String>,
    file: Option<String>,
    args: &SourceArgs,
) -> Result<u8, Failure> {
    let inline = |text| Source {
        text,
        label: "<eval>".to_owned(),
        dialect: Dialect::Js,
        goal: args.goal(None),
    };
    let (source, print_completion) = match (eval, print, file) {
        (Some(src), None, None) => (inline(src), false),
        (None, Some(src), None) => (inline(src), true),
        (None, None, Some(path)) => (Source::file(&path, args.goal(Some(&path)))?, false),
        _ => {
            return Err(Failure::Runtime(anyhow::anyhow!(
                "exactly one of --eval, --print or FILE must be provided"
            )));
        }
    };
    let options = CompileOptions {
        print_completion,
        gc_stress: 0,
        stack_guard: StackGuard::Runner,
        full_runtime: false,
    };
    let wasm = compile(&source, &args.preload, options)?;
    let outcome = if std::env::var_os("JSC_NO_CACHE").is_some() {
        jsc_core::run::run(&wasm, Sinks::Inherit, None)
    } else {
        jsc_core::run::run_cached(&wasm, Sinks::Inherit)
    }
    .map_err(Failure::Runtime)?;
    Ok(u8::try_from(outcome.code).unwrap_or(1))
}

/// `jsc build FILE -o OUT`: write the module bytes to OUT (`-` = stdout).
fn build(path: &str, output: &str, args: &SourceArgs) -> Result<(), Failure> {
    let source = Source::file(path, args.goal(Some(path)))?;
    let wasm = compile(&source, &args.preload, CompileOptions::default())?;
    let written = if output == "-" {
        let mut handle = std::io::stdout().lock();
        handle.write_all(&wasm).and_then(|()| handle.flush())
    } else {
        std::fs::write(output, &wasm)
    };
    written.map_err(|err| Failure::Runtime(anyhow::anyhow!("cannot write {output}: {err}")))
}

/// One source text and how to compile it.
struct Source {
    text: String,
    /// Its name in diagnostics: `<eval>` for inline input, the real path for a
    /// file.
    label: String,
    dialect: Dialect,
    goal: Goal,
}

impl Source {
    /// Read the file at `path`, to be parsed with `goal`.
    fn file(path: &str, goal: Goal) -> Result<Self, Failure> {
        let dialect = file_dialect(path)?;
        let text = std::fs::read_to_string(path)
            .map_err(|err| Failure::Runtime(anyhow::anyhow!("cannot read {path}: {err}")))?;
        Ok(Self {
            text,
            label: path.to_owned(),
            dialect,
            goal,
        })
    }

    fn parse(&self, sources: &mut Sources) -> anyhow::Result<Program> {
        sources.parse(&self.label, &self.text, self.dialect, self.goal)
    }
}

/// Modules read from the file system.
struct FsLoader {
    cwd: PathBuf,
}

impl Loader for FsLoader {
    fn read(&self, path: &Path) -> Result<String, String> {
        std::fs::read_to_string(path).map_err(|err| err.to_string())
    }

    fn is_file(&self, path: &Path) -> bool {
        path.is_file()
    }

    fn canonical(&self, path: &Path) -> PathBuf {
        path.canonicalize().unwrap_or_else(|_| path.to_owned())
    }

    fn label(&self, path: &Path) -> String {
        path.strip_prefix(&self.cwd)
            .unwrap_or(path)
            .display()
            .to_string()
    }
}

/// The extension of `path`, if any.
fn extension(path: &str) -> Option<&str> {
    Path::new(path).extension()?.to_str()
}

/// Pick the source dialect from FILE's extension: `.ts` / `.mts` / `.cts` are
/// TypeScript, `.tsx` is a compile error, anything else is JavaScript.
fn file_dialect(path: &str) -> Result<Dialect, Failure> {
    match extension(path) {
        Some("ts" | "mts" | "cts") => Ok(Dialect::Ts),
        Some("tsx") => Err(Failure::Compile(anyhow::anyhow!(
            "{path}: JSX/TSX is not supported"
        ))),
        _ => Ok(Dialect::Js),
    }
}

/// Parse, link, lower and emit `entry` with the modules it imports after the
/// scripts in the files `preloads`.
fn compile(
    entry: &Source,
    preloads: &[String],
    options: CompileOptions,
) -> Result<Vec<u8>, Failure> {
    let preloads: Vec<Source> = preloads
        .iter()
        .map(|path| Source::file(path, Goal::Script))
        .collect::<Result<_, _>>()?;
    let cwd = std::env::current_dir()
        .and_then(|cwd| cwd.canonicalize())
        .map_err(|err| Failure::Runtime(anyhow::anyhow!("no working directory: {err}")))?;
    // Imports of inline source are relative to the working directory.
    let path = cwd.join(&entry.label);
    let mut sources = Sources::default();
    let mut lower = || {
        let scripts = preloads
            .iter()
            .map(|preload| Ok((preload.parse(&mut sources)?, cwd.join(&preload.label))))
            .collect::<anyhow::Result<_>>()?;
        let program = entry.parse(&mut sources)?;
        anyhow::ensure!(
            !(options.print_completion && program.is_module()),
            "--print needs a script: a module has no completion value"
        );
        let graph = Graph::load(
            &mut sources,
            scripts,
            (program, path.clone()),
            &FsLoader { cwd: cwd.clone() },
        )?;
        jsc_core::codegen::lower_all(&graph)
    };
    let ir = lower();
    let ir = ir.map_err(|err| Failure::Compile(anyhow::Error::msg(sources.render(&err))))?;
    Ok(jsc_core::emit::emit(&ir, options))
}
