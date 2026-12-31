//! Integration tests: CLI invocation modes — `jsc FILE`, `-e`, `-p`,
//! `jsc build`, and the exit-code contract (0 success, 1 uncaught/runtime,
//! 2 compile error).
#![allow(clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
mod common;
use common::{jsc, jsc_raw_stdout};

/// Spawn the built `jsc` binary with `args`, returning the raw process output.
fn jsc_output(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_jsc"))
        .args(args)
        .output()
        .expect("failed to spawn jsc binary")
}

/// Write `src` to `name` under the cargo test temp dir and return its path.
fn temp_source(name: &str, src: &str) -> PathBuf {
    let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    std::fs::write(&path, src).expect("write temp source");
    path
}

/// `jsc FILE` runs the program and prints only its console output — the
/// completion value (`fib(10)` = 55) is not printed.
#[test]
fn file_run_prints_console_output_only() {
    let path = temp_source(
        "fib.js",
        "function fib(n){ if(n<2) return n; return fib(n-1)+fib(n-2) } \
         console.log(fib(10)); fib(10)",
    );
    assert_eq!(
        jsc_raw_stdout(&[path.to_str().expect("utf-8 path")]),
        "55\n"
    );
}

/// `jsc FILE` with no console output prints nothing at all.
#[test]
fn file_run_without_console_prints_nothing() {
    let path = temp_source(
        "counter.js",
        "function counter(){ let c=0; return function(){ c=c+1; return c } } \
         let n=counter(); n();n();n()",
    );
    assert_eq!(jsc_raw_stdout(&[path.to_str().expect("utf-8 path")]), "");
}

/// A `console.log`-driven program runs from a source *file*; only the
/// printed lines reach stdout (no trailing completion value).
#[test]
fn console_log_program_via_file() {
    let path = temp_source(
        "s14_log.js",
        "let a=[1,2]; a.push(3); console.log(a.length); console.log(a); \
         console.log([1,2,3].map(x=>x*2))",
    );
    assert_eq!(
        jsc_raw_stdout(&[path.to_str().expect("utf-8 path")]),
        "3\n[ 1, 2, 3 ]\n[ 2, 4, 6 ]\n"
    );
}

/// `-e` runs the source and prints only console output, never the value.
#[test]
fn eval_prints_console_output_only() {
    assert_eq!(jsc_raw_stdout(&["-e", "console.log(1); 2"]), "1\n");
    assert_eq!(jsc_raw_stdout(&["-e", "40 + 2"]), "");
}

/// `-p` prints the completion value after any console output (node -p).
#[test]
fn print_prints_completion_value() {
    assert_eq!(jsc(&["-p", "40 + 2"]), "42");
    assert_eq!(jsc(&["--print", "1 + 1"]), "2");
    assert_eq!(jsc_raw_stdout(&["-p", "console.log(1); 2"]), "1\n2\n");
}

/// A `try` statement's completion value is its block's (or, after a throw, its
/// catch clause's) value; a `finally` value is discarded, and an empty `try`
/// yields `undefined` (`UpdateEmpty`), overriding an earlier statement's value.
#[test]
fn print_try_completion_value() {
    for (src, expected) in [
        ("try { 1 } catch (e) {}", "1"),
        ("try { throw 1 } catch (e) { 2 }", "2"),
        ("try { 1 } finally { 3 }", "1"),
        ("try { throw 0 } catch (e) { 2 } finally { 3 }", "2"),
        ("1; try {} catch (e) {}", "undefined"),
        ("try { 1; 2 } catch (e) {}", "2"),
        ("try { if (true) { 5 } } catch (e) {}", "5"),
        ("try { try { 7 } finally { 8 } } catch (e) {}", "7"),
        ("try { 1; throw 0 } catch (e) {}", "undefined"),
        ("try { 1; let x = 2 } catch (e) {}", "1"),
        ("try { 4 } catch (e) {} let y = 0", "4"),
        ("try { 4 } catch (e) {} 6", "6"),
        ("try { 1; if (false) {} } catch (e) {}", "undefined"),
        (
            "try { [1, 2].map((x) => { x; return x }) } catch (e) {}",
            "[ 1, 2 ]",
        ),
    ] {
        assert_eq!(jsc(&["-p", src]), expected, "{src}");
    }
}

/// `-p` accepts a value that starts with `-`; without `allow_hyphen_values` clap
/// treats `-1 * 2` as an unknown flag and the parse fails before evaluation.
#[test]
fn print_accepts_leading_hyphen_expression() {
    assert_eq!(jsc(&["-p", "-1 * 2"]), "-2");
}

/// `-p '-0'` parses and runs without a clap error, and (N3) renders as `0`:
/// JS `String(-0)` is `"0"`.
#[test]
fn print_accepts_leading_hyphen_negative_zero() {
    assert_eq!(jsc(&["-p", "-0"]), "0");
}

/// `-e` also accepts a leading-hyphen source.
#[test]
fn eval_accepts_leading_hyphen_source() {
    assert_eq!(jsc_raw_stdout(&["-e", "-1; console.log(3)"]), "3\n");
}

/// `-e`, `-p`, and FILE are mutually exclusive.
#[test]
fn source_forms_are_mutually_exclusive() {
    let output = jsc_output(&["-e", "1", "-p", "2"]);
    assert!(!output.status.success(), "-e with -p must be rejected");
}

/// `jsc build FILE -o OUT.wasm` writes the WebAssembly module to OUT.wasm.
#[test]
fn build_writes_module_to_file() {
    let src = temp_source("build_src.js", "40 + 2");
    let out = Path::new(env!("CARGO_TARGET_TMPDIR")).join("build_out.wasm");
    let _ = std::fs::remove_file(&out);
    let output = jsc_output(&[
        "build",
        src.to_str().expect("utf-8 path"),
        "-o",
        out.to_str().expect("utf-8 path"),
    ]);
    assert_eq!(output.status.code(), Some(0), "build should succeed");
    assert!(output.stdout.is_empty(), "build -o FILE prints nothing");
    let bytes = std::fs::read(&out).expect("read built module");
    assert!(bytes.starts_with(b"\0asm"), "expected wasm magic header");
}

/// `jsc build FILE -o -` writes the module bytes to stdout.
#[test]
fn build_writes_module_to_stdout() {
    let src = temp_source("build_stdout.js", "40 + 2");
    let output = jsc_output(&["build", src.to_str().expect("utf-8 path"), "-o", "-"]);
    assert_eq!(output.status.code(), Some(0), "build should succeed");
    assert!(
        output.stdout.starts_with(b"\0asm"),
        "expected wasm magic header"
    );
}

/// `jsc build` requires `-o`.
#[test]
fn build_requires_output() {
    let src = temp_source("build_no_o.js", "1");
    let output = jsc_output(&["build", src.to_str().expect("utf-8 path")]);
    assert!(!output.status.success(), "build without -o must fail");
}

/// A successful run exits 0.
#[test]
fn success_exits_zero() {
    assert_eq!(jsc_output(&["-e", "1 + 1"]).status.code(), Some(0));
    assert_eq!(jsc_output(&["-p", "1 + 1"]).status.code(), Some(0));
}

/// A compile error exits 2 and renders the caret diagnostic on stderr.
#[test]
fn compile_error_exits_two() {
    for flag in ["-e", "-p"] {
        let output = jsc_output(&[flag, "let x = ;"]);
        assert_eq!(output.status.code(), Some(2), "{flag}: compile error");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("--> <eval>:1:"), "got: {stderr}");
        assert!(stderr.contains('^'), "got: {stderr}");
    }
}

/// A compile error in a FILE exits 2 and labels the diagnostic with the path.
#[test]
fn file_compile_error_exits_two() {
    let path = temp_source("bad.js", "let x = ;");
    let path = path.to_str().expect("utf-8 path");
    let output = jsc_output(&[path]);
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(&format!("--> {path}:1:")), "got: {stderr}");
}

/// `jsc build` on a source with a compile error exits 2.
#[test]
fn build_compile_error_exits_two() {
    let src = temp_source("build_bad.js", "let x = ;");
    let output = jsc_output(&["build", src.to_str().expect("utf-8 path"), "-o", "-"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(
        output.stdout.is_empty(),
        "no module bytes on a compile error"
    );
    assert!(String::from_utf8_lossy(&output.stderr).contains('^'));
}

/// An uncaught exception exits 1 with `Uncaught ...` on stderr.
#[test]
fn uncaught_exception_exits_one() {
    for flag in ["-e", "-p"] {
        let output = jsc_output(&[flag, "throw 1"]);
        assert_eq!(output.status.code(), Some(1), "{flag}: uncaught throw");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.starts_with("Uncaught 1"), "got: {stderr}");
        assert!(output.stdout.is_empty(), "no value printed on a throw");
    }
}

/// An unreadable FILE fails with a message on stderr.
#[test]
fn missing_file_fails() {
    let output = jsc_output(&["/nonexistent/jsc-missing.js"]);
    assert!(!output.status.success());
    assert!(!output.stderr.is_empty(), "expected an I/O error message");
}

/// `jsc FILE` with an unhandled rejection prints the console output that ran,
/// then exits 1 with `Uncaught (in promise) <value>` on stderr.
#[test]
fn file_run_unhandled_rejection_exits_one() {
    let path = temp_source(
        "unhandled.js",
        "console.log(\"before\"); Promise.reject(new Error(\"late\"));",
    );
    let output = jsc_output(&[path.to_str().expect("utf-8 path")]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(String::from_utf8_lossy(&output.stdout), "before\n");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Uncaught (in promise) Error: late"),
        "got: {stderr}"
    );
}

/// A diagnostic whose span starts inside a multi-byte character never panics:
/// U+180E (MONGOLIAN VOWEL SEPARATOR, 3 UTF-8 bytes) is not whitespace, so
/// `var a\u{180e}= 1;` is a syntax error rendered with a caret under the
/// offending character, and the CLI exits 2.
#[test]
fn syntax_error_at_multibyte_char_renders_without_panic() {
    let path = temp_source("mongolian-vowel-separator.js", "var a\u{180e}= 1;\n");
    let output = jsc_output(&[path.to_str().expect("utf-8 path")]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "stderr: {stderr}");
    assert!(!stderr.contains("panicked"), "stderr: {stderr}");
    assert!(
        stderr.contains("error: Unexpected character '\\u{180e}'"),
        "stderr: {stderr}"
    );
    assert!(
        stderr.contains("mongolian-vowel-separator.js:1:6"),
        "stderr: {stderr}"
    );
    assert!(stderr.ends_with("|      ^\n"), "stderr: {stderr:?}");
}

/// Run `console.log(1)` with its cache under `home`, returning the output.
fn run_with_cache(home: &Path, no_cache: bool) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_jsc"));
    command
        .args(["-e", "console.log(1)"])
        .env("XDG_CACHE_HOME", home)
        .env("XDG_CONFIG_HOME", home)
        .env_remove("JSC_NO_CACHE");
    if no_cache {
        command.env("JSC_NO_CACHE", "1");
    }
    command.output().expect("failed to spawn jsc binary")
}

/// An empty directory `name` under the cargo test temp dir.
fn fresh_dir(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

/// A run stores its native code, and the next run gives the same output.
#[test]
#[cfg(target_os = "linux")]
fn native_code_is_cached_between_runs() {
    let home = fresh_dir("cache-on");
    for _ in 0..2 {
        let output = run_with_cache(&home, false);
        assert_eq!(output.stdout, b"1\n");
        assert!(output.stderr.is_empty() && output.status.success());
        assert!(home.join("wasmtime").is_dir());
    }
}

/// `JSC_NO_CACHE` leaves the cache directory untouched.
#[test]
fn no_cache_writes_nothing() {
    let home = fresh_dir("cache-off");
    assert_eq!(run_with_cache(&home, true).stdout, b"1\n");
    assert_eq!(home.read_dir().expect("read temp dir").count(), 0);
}

/// A cache location that cannot be created does not fail the run.
#[test]
fn unusable_cache_directory_still_runs() {
    let file = temp_source("cache-blocked", "");
    let output = run_with_cache(&file, false);
    assert_eq!(output.stdout, b"1\n");
    assert!(output.stderr.is_empty() && output.status.success());
}

/// The goal of a source: by extension, by module syntax, by flag.
#[test]
fn goal_selection() {
    let src = "console.log(typeof this)";
    let run = |name: &str, src: &str, flags: &[&str]| {
        let path = temp_source(name, src);
        let mut args = flags.to_vec();
        args.push(path.to_str().expect("utf-8 path"));
        jsc_raw_stdout(&args)
    };
    assert_eq!(run("goal.js", src, &[]), "object\n");
    assert_eq!(run("goal.mjs", src, &[]), "undefined\n");
    assert_eq!(run("goal.mts", src, &[]), "undefined\n");
    assert_eq!(run("goal.cjs", src, &[]), "object\n");
    assert_eq!(run("goal2.mjs", src, &["--script"]), "object\n");
    assert_eq!(run("goal2.js", src, &["--module"]), "undefined\n");
    assert_eq!(
        run("goal3.js", &format!("{src}; export {{}}"), &[]),
        "undefined\n"
    );
    assert_eq!(
        jsc_raw_stdout(&["-e", "await 0; console.log(typeof this)"]),
        "undefined\n"
    );
    let forced = temp_source("goal4.js", "export {}");
    let out = jsc_output(&["--script", forced.to_str().expect("utf-8 path")]);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(
        jsc_output(&["--module", "--script", "-e", "1"])
            .status
            .code(),
        Some(2)
    );
}

/// `-p` prints a script's completion value; a module has none.
#[test]
fn print_rejects_a_module() {
    for args in [&["-p", "await 1"][..], &["--module", "-p", "1"]] {
        let out = jsc_output(args);
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("--print"),
            "{args:?}"
        );
    }
}

/// `--preload` scripts run first, in order, also in a built module; their
/// errors name their file.
#[test]
fn preload_runs_first() {
    let one = temp_source("preload1.js", "var log = ['one']");
    let two = temp_source("preload2.js", "log.push('two')");
    let bad = temp_source("preload3.js", "let a = ;");
    let entry = temp_source("preload_entry.mjs", "console.log(log.join())");
    let path = |p: &PathBuf| p.to_str().expect("utf-8 path").to_owned();
    let (one, two, bad, entry) = (path(&one), path(&two), path(&bad), path(&entry));
    assert_eq!(
        jsc_raw_stdout(&["--preload", &one, "--preload", &two, &entry]),
        "one,two\n"
    );
    let out = jsc_output(&["--preload", &bad, &entry]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("preload3.js:1:9"));
    let built = jsc_output(&["build", "--preload", &one, &entry, "-o", "-"]);
    assert!(built.status.success());
    assert!(built.stdout.starts_with(b"\0asm"));
}

/// Imports are resolved from the importing file (the working directory for
/// inline source); a `.js` specifier in TypeScript names the `.ts` file. A
/// built module needs none of them.
#[test]
fn imports_are_linked() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("imports_are_linked");
    std::fs::create_dir_all(dir.join("lib")).expect("create temp dir");
    let write = |name: &str, src: &str| {
        let path = dir.join(name);
        std::fs::write(&path, src).expect("write temp source");
        path.to_str().expect("utf-8 path").to_owned()
    };
    let main = write(
        "main.ts",
        "import { twice } from './lib/twice.js'; const n: number = twice(2); console.log(n)",
    );
    write(
        "lib/twice.ts",
        "import { two } from '../two.mjs'; export const twice = (n: number) => n * two",
    );
    write("two.mjs", "export const two = 2");
    assert_eq!(jsc_raw_stdout(&[&main]), "4\n");
    let inline = Command::new(env!("CARGO_BIN_EXE_jsc"))
        .args(["-e", "import { two } from './two.mjs'; console.log(two)"])
        .current_dir(&dir)
        .output()
        .expect("failed to spawn jsc binary");
    assert_eq!(inline.stdout, b"2\n");
    let dynamic = write(
        "dynamic.js",
        "import('./lib/twice.ts').then(({ twice }) => console.log(twice(3)));
         import('./meta.mjs').then((meta) => console.log(meta.default))",
    );
    write("meta.mjs", "export default import.meta.url");
    let url = format!(
        "file://{}",
        dir.canonicalize()
            .expect("exists")
            .join("meta.mjs")
            .display()
    );
    assert_eq!(jsc_raw_stdout(&[&dynamic]), format!("6\n{url}\n"));
    let built = jsc_output(&["build", &main, "-o", "-"]);
    assert!(built.stdout.starts_with(b"\0asm"));

    let bare = write("bare.mjs", "import 'lodash'");
    let missing = write("missing.mjs", "import { three } from './two.mjs'");
    write("bad.mjs", "let a = ;");
    let imports_bad = write("imports_bad.mjs", "import './bad.mjs'");
    for (file, expected) in [
        (&bare, "cannot resolve bare specifier 'lodash'"),
        (&missing, "missing.mjs:1:10"),
        (&imports_bad, "bad.mjs:1:9"),
    ] {
        let out = jsc_output(&[file]);
        assert_eq!(out.status.code(), Some(2), "{file}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains(expected), "{file}: {stderr}");
    }
}
