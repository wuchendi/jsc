//! Regular expression syntax (design/regexp.md §3.6, §4): the shared corpus
//! `regexp_syntax_corpus.txt` checked both as literals (compile-time early
//! errors, `codegen/early.rs`) and through `new RegExp(p, f)` (the guest
//! parser), the literal diagnostic's span, and the flag rules.

mod common;

use std::fmt::Write;

use jsc_core::error::CompileError;
use jsc_core::regexp::SyntaxIssue;

/// One corpus line.
struct Case {
    /// `None` for `ok`.
    verdict: Option<SyntaxIssue>,
    flags: String,
    pattern: String,
}

/// The corpus lines, or the first malformed line.
fn corpus() -> Result<Vec<Case>, String> {
    let mut cases = Vec::new();
    for line in include_str!("regexp_syntax_corpus.txt").lines() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut fields = line.splitn(3, '\t');
        let (Some(verdict), Some(flags), Some(pattern)) =
            (fields.next(), fields.next(), fields.next())
        else {
            return Err(format!("malformed corpus line {line:?}"));
        };
        let verdict = if verdict == "ok" {
            None
        } else {
            Some(
                SyntaxIssue::from_id(verdict)
                    .ok_or_else(|| format!("unknown reason id {verdict:?}"))?,
            )
        };
        cases.push(Case {
            verdict,
            flags: flags.to_owned(),
            pattern: pattern.to_owned(),
        });
    }
    Ok(cases)
}

/// Whether `/pattern/` lexes as one regular expression literal (no line
/// terminator, no `/` outside a class, not a comment opener, no trailing
/// lone `\`, no unclosed class).
fn is_literal_body(pattern: &str) -> bool {
    if pattern.is_empty() || pattern.starts_with('*') {
        return false;
    }
    let (mut escaped, mut class) = (false, false);
    for c in pattern.chars() {
        if matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}') {
            return false;
        }
        if escaped {
            escaped = false;
        } else if c == '\\' {
            escaped = true;
        } else if c == '[' {
            class = true;
        } else if c == ']' {
            class = false;
        } else if c == '/' && !class {
            return false;
        }
    }
    !escaped && !class
}

/// `s` as a JavaScript string literal.
fn js_string(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            ' '..='~' => out.push(c),
            _ => {
                let _ = write!(out, "\\u{{{:X}}}", u32::from(c));
            }
        }
    }
    out.push('"');
    out
}

/// What `new RegExp(p, f)` must print for `case`: `ok`, the `SyntaxError`
/// text, or (for a construct of a later stage) the `TypeError` prefix.
fn expected_constructor_line(case: &Case) -> String {
    match case.verdict {
        None => "ok".to_owned(),
        Some(issue) if issue.is_not_supported() => "TypeError: ".to_owned(),
        Some(issue) => format!("SyntaxError: {}", issue.render(&case.pattern, &case.flags)),
    }
}

#[test]
fn corpus_literal_and_constructor_agree() {
    let cases = corpus().expect("the corpus parses");
    assert!(cases.len() >= 600, "the corpus has {} lines", cases.len());

    // Literals: every valid one compiles (batched), every invalid one is a
    // compile error with the corpus reason.
    let mut valid = Vec::new();
    for case in cases.iter().filter(|case| is_literal_body(&case.pattern)) {
        let literal = format!("/{}/{}", case.pattern, case.flags);
        match case.verdict {
            None => valid.push(literal),
            Some(SyntaxIssue::InvalidFlags) => {
                // swc's lexer rejects unknown and repeated flags first.
                assert!(
                    common::compile(&format!("{literal};"), false).is_err(),
                    "`{literal}` must not compile"
                );
            }
            Some(issue) => {
                let text = common::compile_error(&format!("{literal};"));
                assert_eq!(
                    text,
                    issue.render(&case.pattern, &case.flags),
                    "literal `{literal}`"
                );
            }
        }
    }
    for chunk in valid.chunks(200) {
        let src = format!("[\n{}\n];", chunk.join(",\n"));
        let result = common::compile(&src, false);
        assert!(
            result.is_ok(),
            "valid literals must compile: {:?}",
            result.err()
        );
    }

    // The constructor: the same verdicts at run time, with the same text.
    let entries: Vec<String> = cases
        .iter()
        .map(|case| format!("[{}, {}]", js_string(&case.pattern), js_string(&case.flags)))
        .collect();
    let src = format!(
        "const cases = [\n{}\n];\n\
         const out = [];\n\
         for (const [p, f] of cases) {{\n\
         \x20 try {{ new RegExp(p, f); out.push(\"ok\"); }}\n\
         \x20 catch (e) {{ out.push(e.name + \": \" + e.message); }}\n\
         }}\n\
         console.log(out.join(\"\\n\"));\n",
        entries.join(",\n")
    );
    let done = common::exec(&src, false).expect("the constructor program runs");
    assert_eq!(done.code, 0, "{}", done.stderr);
    let lines: Vec<&str> = done.stdout.lines().collect();
    assert_eq!(lines.len(), cases.len(), "one result per corpus line");
    for (case, line) in cases.iter().zip(lines) {
        let expected = expected_constructor_line(case);
        let what = format!(
            "new RegExp({}, {})",
            js_string(&case.pattern),
            js_string(&case.flags)
        );
        match case.verdict {
            Some(issue) if issue.is_not_supported() => assert!(
                line.starts_with(&expected) && line.contains(issue.message()),
                "{what}: expected a TypeError naming `{}`, got `{line}`",
                issue.message()
            ),
            _ => assert_eq!(line, expected, "{what}"),
        }
    }
}

#[test]
fn literal_error_is_spanned() {
    for (literal, issue) in [
        ("/a{2,1}/g", SyntaxIssue::QuantifierOutOfOrder),
        ("/[z-a]/u", SyntaxIssue::ClassRangeOutOfOrder),
        ("/(?<=a)b/", SyntaxIssue::UnsupportedLookbehind),
    ] {
        let src = format!("let x = 1;\nlet r = {literal};\n");
        let err = common::compile(&src, false).expect_err("the literal is rejected");
        let compile_error = err
            .downcast_ref::<CompileError>()
            .expect("a spanned compile error");
        let body = &literal[1..literal.rfind('/').expect("a closing slash")];
        let flags = &literal[literal.rfind('/').expect("a closing slash") + 1..];
        assert_eq!(compile_error.to_string(), issue.render(body, flags));
        let span = compile_error.span.expect("the error carries a span");
        // swc's single source starts at `BytePos(1)`.
        let start = src.find(literal).expect("the literal is in the source");
        assert_eq!(
            (span.lo.0 as usize - 1, span.hi.0 as usize - 1),
            (start, start + literal.len()),
            "the span is the whole literal `{literal}`"
        );
        let rendered = compile_error
            .render(&src, "<eval>")
            .expect("a rendered diagnostic");
        assert!(rendered.contains("--> <eval>:2:9"), "{rendered}");
        assert!(rendered.contains(&"^".repeat(literal.len())), "{rendered}");
    }
}

#[test]
fn invalid_flags() {
    // Unknown, repeated or escaped flags: swc's lexer rejects the literal.
    for src in ["/a/gg;", "/a/x;", "/a/G;", "/a/\\u0067;", "/a/dd;"] {
        assert!(
            common::compile(src, false).is_err(),
            "`{src}` must not compile"
        );
    }
    // `u` with `v` is left to the regexp parser.
    for flags in ["uv", "vu", "guv"] {
        let text = common::compile_error(&format!("/a/{flags};"));
        assert_eq!(text, SyntaxIssue::InvalidFlags.render("a", flags));
    }
    let done = common::exec(
        "const out = [];\n\
         for (const f of [\"gg\", \"uv\", \"x\", \"G\", \"\\\\u0067\", \"dd\", \" g\"]) {\n\
         \x20 try { new RegExp(\"a\", f); out.push(\"ok\"); }\n\
         \x20 catch (e) { out.push(e.name + \": \" + e.message); }\n\
         }\n\
         console.log(out.join(\"\\n\"));\n",
        false,
    )
    .expect("the program runs");
    assert_eq!(done.code, 0, "{}", done.stderr);
    let expected: Vec<String> = ["gg", "uv", "x", "G", "\\u0067", "dd", " g"]
        .iter()
        .map(|flags| {
            format!(
                "SyntaxError: {}",
                SyntaxIssue::InvalidFlags.render("a", flags)
            )
        })
        .collect();
    assert_eq!(done.stdout.lines().collect::<Vec<_>>(), expected);
}
