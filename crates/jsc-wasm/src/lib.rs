//! WebAssembly boundary crate for `@cdlab/jsc`.
//!
//! Thin `wasm-bindgen` glue over [`jsc_core`] that exposes a single export:
//! [`compile`], which runs a source string and the in-memory modules it
//! imports through the frontend -> codegen -> emit pipeline and hands back the
//! emitted WebAssembly module bytes. It deliberately does NOT link the `run` stage (jsc-core is
//! taken with `default-features = false`, dropping `native-run`/wasmtime): the
//! emitted module is instantiated on the JS side, in the browser. Compile
//! failures are thrown as JS `Error`s whose message is the CLI's caret
//! diagnostic when a source span is known, or the bare message otherwise — no
//! panics.

use std::path::Path;

use wasm_bindgen::JsError;
use wasm_bindgen::prelude::wasm_bindgen;

use jsc_core::emit::{CompileOptions, StackGuard};
use jsc_core::frontend::{Dialect, Goal, Sources};
use jsc_core::modules::{Graph, MapLoader};

#[wasm_bindgen]
extern "C" {
    /// The options object of [`compile`].
    #[wasm_bindgen(
        typescript_type = "{ printCompletion?: boolean, filename?: string, module?: boolean, files?: string[] }"
    )]
    pub type JsCompileOptions;

    /// `options.printCompletion`.
    #[wasm_bindgen(method, getter, js_name = printCompletion)]
    fn print_completion(this: &JsCompileOptions) -> Option<bool>;

    /// `options.filename`: the absolute path of the source.
    #[wasm_bindgen(method, getter)]
    fn filename(this: &JsCompileOptions) -> Option<String>;

    /// `options.module`: whether the source is a module, else detected.
    #[wasm_bindgen(method, getter)]
    fn module(this: &JsCompileOptions) -> Option<bool>;

    /// `options.files`: the modules it can import, each an absolute path
    /// followed by its source.
    #[wasm_bindgen(method, getter)]
    fn files(this: &JsCompileOptions) -> Option<Vec<String>>;
}

/// Where a source is, how to read it and what it can import.
#[derive(Default)]
struct Input {
    filename: Option<String>,
    module: Option<bool>,
    files: Vec<String>,
}

/// Compile JavaScript `src` to the bytes of a WebAssembly module.
///
/// Any parse, link or codegen failure is surfaced as a `JsError` (a JS
/// `Error`); when the source position is known, the message is the
/// rustc/swc-style caret block the CLI prints, so the browser can show exactly
/// where compilation failed. With `printCompletion`, the module renders its
/// completion value to fd 1 after the final drain.
#[wasm_bindgen]
pub fn compile(src: &str, options: Option<JsCompileOptions>) -> Result<Vec<u8>, JsError> {
    let (input, print_completion) = options.map_or_else(Default::default, |options| {
        let input = Input {
            filename: options.filename(),
            module: options.module(),
            files: options.files().unwrap_or_default(),
        };
        (input, options.print_completion().unwrap_or(false))
    });
    let options = CompileOptions {
        print_completion,
        gc_stress: 0,
        stack_guard: StackGuard::Host,
        full_runtime: false,
    };
    compile_inner(src, input, options).map_err(|message| JsError::new(&message))
}

/// The pipeline itself: parse, link, lower, emit. An error is its rendered
/// diagnostic, in which a source without a name is `<source>`.
fn compile_inner(src: &str, input: Input, options: CompileOptions) -> Result<Vec<u8>, String> {
    let path = input.filename.as_deref().unwrap_or("/main.js");
    let extension = Path::new(path).extension().and_then(|e| e.to_str());
    let dialect = match extension {
        Some("ts" | "mts" | "cts") => Dialect::Ts,
        Some("tsx" | "jsx") => return Err(format!("{path}: JSX/TSX is not supported")),
        _ => Dialect::Js,
    };
    let goal = match (input.module, extension) {
        (Some(true), _) | (None, Some("mjs" | "mts")) => Goal::Module,
        (Some(false), _) | (None, Some("cjs" | "cts")) => Goal::Script,
        _ => Goal::Detect,
    };
    let label = input.filename.as_deref().unwrap_or("<source>");
    let mut files = input.files.into_iter();
    let loader = MapLoader::new(std::iter::from_fn(|| Some((files.next()?, files.next()?))));

    let mut sources = Sources::default();
    let mut lower = || {
        let program = sources.parse(label, src, dialect, goal)?;
        let graph = Graph::load(&mut sources, Vec::new(), (program, path.into()), &loader)?;
        jsc_core::codegen::lower_all(&graph)
    };
    let ir = lower();
    let ir = ir.map_err(|err| sources.render(&err))?;
    Ok(jsc_core::emit::emit(&ir, options))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn compiled(src: &str, filename: Option<&str>, files: &[&str]) -> Result<Vec<u8>, String> {
        let input = Input {
            filename: filename.map(str::to_owned),
            module: None,
            files: files.iter().map(|&s| s.to_owned()).collect(),
        };
        compile_inner(src, input, CompileOptions::default())
    }

    #[test]
    fn errors_name_the_file() {
        let error = compiled("let a = ;", None, &[]).err().unwrap_or_default();
        assert!(error.contains("<source>:1:9"), "{error}");
        let error = compiled(
            "import './b.js'",
            Some("/src/a.ts"),
            &["/src/b.ts", "let b: = 1"],
        );
        let error = error.err().unwrap_or_default();
        assert!(error.contains("/src/b.ts:1:"), "{error}");
        assert!(compiled("import './b.js'", None, &["/b.js", "1"]).is_ok());
    }
}
