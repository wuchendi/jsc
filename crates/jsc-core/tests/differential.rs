//! Differential builds: a build option may change how a program is compiled,
//! never what it prints. Every program of `tests/opcount` runs as the CLI
//! would build it and with the options that take other paths through the
//! emitter and the runtime.
#![allow(clippy::expect_used)]

mod common;
use common::exec_with;
use jsc_core::emit::{CompileOptions, StackGuard};

/// Collect often enough to move every program's collections, seldom enough
/// to stay fast after the prefix (`GC_STRESS_PREFIX`).
const GC_INTERVAL: u32 = 127;

#[test]
fn build_options_do_not_change_output() {
    let base = CompileOptions::default();
    let variants = [
        CompileOptions {
            stack_guard: StackGuard::Runner,
            ..base
        },
        CompileOptions {
            full_runtime: true,
            ..base
        },
        CompileOptions {
            gc_stress: GC_INTERVAL,
            ..base
        },
        CompileOptions {
            full_runtime: true,
            gc_stress: GC_INTERVAL,
            ..base
        },
    ];
    let corpus = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/opcount");
    let mut programs = 0;
    for entry in std::fs::read_dir(corpus).expect("corpus dir") {
        let path = entry.expect("dir entry").path();
        if path.extension().is_none_or(|ext| ext != "js") {
            continue;
        }
        programs += 1;
        let src = std::fs::read_to_string(&path).expect("read program");
        let run = |options| {
            let done = exec_with(&src, options).expect("compiles and does not trap");
            (done.code, done.stdout, done.stderr)
        };
        let expected = run(base);
        assert_eq!(expected.0, 0, "{}: {}", path.display(), expected.2);
        for options in variants {
            assert_eq!(run(options), expected, "{}: {options:?}", path.display());
        }
    }
    assert!(programs > 0, "no programs in {corpus}");
}
