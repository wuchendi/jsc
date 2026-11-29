//! Integration tests: Unicode property escapes and the `v` flag
//! (design/regexp.md §5.6, §5.8, §5.9; stage X4): `\p{…}` / `\P{…}` over
//! `General_Category`, `Script`, `Script_Extensions`, the binary properties
//! and the properties of strings, resolved by exact name or alias in both
//! parsers; `v`-mode set operations, nested classes, `\q{…}`, `CLASS_STR`
//! (strings longest first) and the `v`-flag case-folding complement.
#![allow(clippy::expect_used)]

mod common;
use common::{assert_output, assert_string, compile_error};
use jsc_core::regexp::SyntaxIssue;

/// `General_Category` values by long name, short name and group (`L`,
/// `LC`, …), bare and as `gc=` / `General_Category=`, negated, in classes,
/// under `i`; an unknown name is a `SyntaxError` (constructor) and a
/// spanned compile error (literal) with the same text.
#[test]
fn property_general_category_and_aliases() {
    assert_string(
        r##"JSON.stringify([/^\p{Lu}+$/u.test("ABC\u{C0}"), /\p{Lu}/u.test("a"),
             /^\p{Uppercase_Letter}$/u.test("Z"), /^\p{gc=Lu}$/u.test("\u{3A9}"),
             /^\p{General_Category=Lowercase_Letter}$/u.test("\u{3C9}"),
             /^\p{L}+$/u.test("aZ\u{E9}\u{4E2D}"), /^\p{Letter}$/u.test("1"),
             /^\p{LC}$/u.test("\u{1C5}"), /^\p{Cased_Letter}$/u.test("\u{2B0}"),
             /^\p{Decimal_Number}+$/u.test("0\u{660}\u{1D7CE}"), /^\p{digit}$/u.test("9"),
             /^\p{P}+$/u.test("!,.\u{BF}"), /^\p{punct}$/u.test("a"),
             /^\p{Cn}$/u.test("\u{378}"), /^\p{Co}$/u.test("\u{10FFFD}"),
             /^\p{Zs}$/u.test("\u{3000}"), /^\P{L}$/u.test("1"), /^\P{L}$/u.test("a"),
             /^[\p{Lu}\p{Decimal_Number}]+$/u.test("A1B2"), /^[^\p{Lu}]$/u.test("a"),
             new RegExp("^\\p{Lu}$", "u").test("Q"), new RegExp("\\p{Lu}", "v").test("q"),
             /\p{Lu}/ui.test("a"), /\P{Lu}/ui.test("A"), /[^\p{Lu}]/ui.test("A"),
             /^\p{Lu}$/u.test("\u{1D400}"), "a1B2".replace(/\p{Decimal_Number}/gu, "#")])"##,
        r#"[true,false,true,true,true,true,false,true,false,true,true,true,false,true,true,true,true,false,true,true,true,false,true,true,false,true,"a#B#"]"#,
    );
    for (pattern, flags) in [
        (r"\p{UnknownName}", "u"),
        (r"\p{lu}", "u"),
        (r"\p{Uppercase Letter}", "v"),
        (r"\p{General_Category=Latin}", "u"),
        (r"\p{Latin}", "v"),
    ] {
        let expected = SyntaxIssue::InvalidPropertyName.render(pattern, flags);
        assert_eq!(compile_error(&format!("/{pattern}/{flags};")), expected);
        let source = pattern.replace('\\', "\\\\");
        assert_output(
            &format!(
                r#"try {{ new RegExp("{source}", "{flags}"); console.log("ok"); }}
                   catch (e) {{ console.log(e.name + ": " + e.message); }}"#
            ),
            &format!("SyntaxError: {expected}\n"),
        );
    }
}

/// `Script` / `sc` and `Script_Extensions` / `scx`: a code point without an
/// extension entry has `scx = {sc}`; one with an entry (U+0951, U+30FC)
/// leaves its `sc` and joins every script of the entry.
#[test]
fn property_script_extensions() {
    assert_string(
        r#"JSON.stringify([/^\p{Script=Greek}+$/u.test("\u{3B1}\u{3B2}\u{3B3}"),
             /^\p{sc=Grek}$/u.test("a"), /^\p{sc=Zinh}$/u.test("\u{951}"),
             /^\p{scx=Deva}$/u.test("\u{951}"), /^\p{Script_Extensions=Bengali}$/u.test("\u{951}"),
             /^\p{scx=Zinh}$/u.test("\u{951}"), /^\p{scx=Grek}$/u.test("\u{3B1}"),
             /^\P{scx=Deva}$/u.test("a"), /^\p{scx=Hira}$/u.test("\u{30FC}"),
             /^\p{scx=Kana}$/v.test("\u{30FC}"), /^\p{sc=Hira}$/u.test("\u{30FC}"),
             /^\p{sc=Common}$/u.test("\u{30FC}"), /^\p{scx=Common}$/u.test("\u{30FC}"),
             /^\p{Script=Unknown}$/u.test("\u{378}"), /^\p{sc=Latn}+$/v.test("aZ\u{C0}"),
             new RegExp("^\\p{scx=Hiragana}$", "u").test("\u{3042}")])"#,
        "[true,false,true,true,true,false,true,true,true,true,false,true,false,true,true,true]",
    );
}

/// One member per binary property of `table-binary-unicode-properties`
/// (§22.2.2.9): all 53, by long name, as literals (the compile-time
/// resolution) and through the constructor (the guest's); a few aliases.
#[test]
fn binary_property_sample() {
    const SAMPLES: [(&str, u32); 53] = [
        ("ASCII", 0x7E),
        ("ASCII_Hex_Digit", 0x66),
        ("Alphabetic", 0x61),
        ("Any", 0x10_FFFF),
        ("Assigned", 0x61),
        ("Bidi_Control", 0x200E),
        ("Bidi_Mirrored", 0x28),
        ("Case_Ignorable", 0x300),
        ("Cased", 0x61),
        ("Changes_When_Casefolded", 0x41),
        ("Changes_When_Casemapped", 0x61),
        ("Changes_When_Lowercased", 0x41),
        ("Changes_When_NFKC_Casefolded", 0x41),
        ("Changes_When_Titlecased", 0x61),
        ("Changes_When_Uppercased", 0x61),
        ("Dash", 0x2D),
        ("Default_Ignorable_Code_Point", 0x200B),
        ("Deprecated", 0x149),
        ("Diacritic", 0x5E),
        ("Emoji", 0x1F600),
        ("Emoji_Component", 0x200D),
        ("Emoji_Modifier", 0x1F3FB),
        ("Emoji_Modifier_Base", 0x261D),
        ("Emoji_Presentation", 0x1F600),
        ("Extended_Pictographic", 0xA9),
        ("Extender", 0xB7),
        ("Grapheme_Base", 0x61),
        ("Grapheme_Extend", 0x300),
        ("Hex_Digit", 0xFF10),
        ("IDS_Binary_Operator", 0x2FF0),
        ("IDS_Trinary_Operator", 0x2FF2),
        ("ID_Continue", 0x5F),
        ("ID_Start", 0x61),
        ("Ideographic", 0x4E00),
        ("Join_Control", 0x200D),
        ("Logical_Order_Exception", 0xE40),
        ("Lowercase", 0x61),
        ("Math", 0x2B),
        ("Noncharacter_Code_Point", 0xFDD0),
        ("Pattern_Syntax", 0x21),
        ("Pattern_White_Space", 0x20),
        ("Quotation_Mark", 0x22),
        ("Radical", 0x2E80),
        ("Regional_Indicator", 0x1F1E6),
        ("Sentence_Terminal", 0x3F),
        ("Soft_Dotted", 0x69),
        ("Terminal_Punctuation", 0x2C),
        ("Unified_Ideograph", 0x4E00),
        ("Uppercase", 0x41),
        ("Variation_Selector", 0xFE0F),
        ("White_Space", 0x3000),
        ("XID_Continue", 0x31),
        ("XID_Start", 0x61),
    ];
    let checks: Vec<String> = SAMPLES
        .iter()
        .map(|(name, cp)| {
            format!(
                r#"/^\p{{{name}}}$/u.test(String.fromCodePoint({cp})) && !/^\P{{{name}}}$/v.test(String.fromCodePoint({cp})) && new RegExp("^\\p{{{name}}}$", "u").test(String.fromCodePoint({cp}))"#
            )
        })
        .collect();
    assert_string(
        &format!("JSON.stringify([{}])", checks.join(",\n")),
        &format!("[{}]", ["true"; 53].join(",")),
    );
    assert_string(
        r##"JSON.stringify([/^\p{Alpha}$/u.test("1"), /^\p{ASCII}$/u.test("\u{80}"),
             /^\p{AHex}$/u.test("g"), /^\p{space}$/u.test("\t"), /^\p{Upper}$/u.test("a"),
             /^\p{Assigned}$/u.test("\u{378}"), /^\p{RI}$/u.test("\u{1F1FF}"),
             /^\p{ExtPict}$/v.test("a"), /^[\p{Emoji}--\p{ASCII}]$/v.test("#")])"##,
        "[false,false,false,true,false,false,true,false,false]",
    );
}

/// Properties of strings (`v` only): each string of a class is tried
/// before the single code points, longest first, and a shorter string
/// remains a choice on backtracking; also in a lookbehind, quantified, in a
/// union and under `i` (`\q{…}`).
#[test]
fn property_of_strings_longest_first() {
    assert_string(
        r##"const flag = "\u{1F1FA}\u{1F1F8}";
           JSON.stringify([/^\p{RGI_Emoji_Flag_Sequence}$/v.test(flag),
             /^\p{RGI_Emoji_Flag_Sequence}$/v.test("\u{1F1FA}"),
             "x\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}y".match(/\p{RGI_Emoji}/v)[0].length,
             "\u{1F44B}\u{1F3FB}".match(/\p{RGI_Emoji}/v)[0].length,
             /^\p{Emoji_Keycap_Sequence}$/v.test("#\u{FE0F}\u{20E3}"),
             /^\p{Basic_Emoji}$/v.test("\u{231A}"), /^\p{Basic_Emoji}$/v.test("\u{A9}\u{FE0F}"),
             /^[\p{RGI_Emoji_Flag_Sequence}a]+$/v.test("a" + flag + "a"),
             "abc".match(/[\q{a|ab|abc}]/v)[0], "abd".match(/[\q{a|ab|abc}]d/v)[0],
             "abc".match(/[\q{a|abc|ab}]c/v)[0], /^[\q{ABC}]$/vi.test("abc"),
             /(?<=\p{RGI_Emoji_Flag_Sequence})x/v.test(flag + "x"),
             /^\p{RGI_Emoji}+$/v.test(flag + "\u{1F600}"),
             new RegExp("^\\p{RGI_Emoji_ZWJ_Sequence}$", "v").test("\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}"),
             "\u{1F44B}\u{1F3FB}".replace(/\p{RGI_Emoji_Modifier_Sequence}/v, "-"),
             /^[\q{}a]$/v.test(""), /^[\q{ab|}]b$/v.test("b")])"##,
        r#"[true,false,8,4,true,true,true,true,"abc","abd","abc",true,true,true,true,"-",true,true]"#,
    );
}

/// `ClassSetExpression` evaluation: intersection `&&`, subtraction `--`,
/// nested classes, negated nested classes, `\q{…}` strings, property
/// operands; `v` implies unicode mode; the flag getters.
#[test]
fn v_flag_set_operations() {
    assert_string(
        r#"JSON.stringify([/^[\p{L}&&\p{ASCII}]+$/v.test("abcXYZ"), /[\p{L}&&\p{ASCII}]/v.test("\u{E9}"),
             /^[\p{ASCII}--\p{L}]+$/v.test("123!"), /[\p{ASCII}--\p{L}]/v.test("a"),
             /^[[a-z]--[aeiou]]+$/v.test("bcd"), /[[a-z]--[aeiou]]/v.test("e"),
             /^[[a-z]&&[^aeiou]]+$/v.test("xyz"), /^[\d\q{ab|cd}]+$/v.test("1ab2cd"),
             /^[[\q{ab|cd}]&&[\q{cd|ef}]]$/v.test("cd"), /^[[\q{ab|cd}]&&[\q{cd|ef}]]$/v.test("ab"),
             /^[\q{ab|cd}--\q{ab}]$/v.test("ab"), /^[\q{ab|cd}--\q{ab}]$/v.test("cd"),
             /^[[^a-c]&&[a-e]]+$/v.test("de"), /^[[^a-c]&&[a-e]]$/v.test("a"),
             /^[a[b[c]]]+$/v.test("abc"), /^[\w--\d]+$/v.test("a_B"), /[\w--\d]/v.test("1"),
             /^[^\d]$/v.test("a"),
             new RegExp("[\\p{Lu}--[A-C]]", "v").test("B"), new RegExp("[\\p{Lu}--[A-C]]", "v").test("D"),
             new RegExp("a", "v").flags, new RegExp("a", "v").unicodeSets, /a/v.unicode,
             "\u{1F600}".match(/./v)[0].length, "\u{1F600}".replace(/(?:)/gv, "-").length,
             /^[\p{Lu}&&[\p{ASCII}--[A-M]]]+$/v.test("NZ"), /[\p{Lu}&&[\p{ASCII}--[A-M]]]/v.test("B")])"#,
        r#"[true,false,true,false,true,false,true,true,true,false,false,true,true,false,true,true,false,true,false,true,"v",true,false,2,4,true,false]"#,
    );
}

/// A negated class or `\P{…}` that may contain strings is an early error
/// (§22.2.1.1) in both parsers; a negated class whose operands cannot hold
/// strings (a one-character `\q{…}`, an intersection with a character) is
/// valid; properties of strings need `v`.
#[test]
fn v_flag_negated_strings_early_error() {
    for (pattern, flags, issue) in [
        (
            r"[^\p{RGI_Emoji}]",
            "v",
            SyntaxIssue::NegatedMayContainStrings,
        ),
        (r"\P{RGI_Emoji}", "v", SyntaxIssue::NegatedMayContainStrings),
        (r"[^\q{ab}]", "v", SyntaxIssue::NegatedMayContainStrings),
        (
            r"[^[\p{Basic_Emoji}]]",
            "v",
            SyntaxIssue::NegatedMayContainStrings,
        ),
        (
            r"[a[^\q{a|bc}]]",
            "v",
            SyntaxIssue::NegatedMayContainStrings,
        ),
        (
            r"[^\p{RGI_Emoji}--a]",
            "v",
            SyntaxIssue::NegatedMayContainStrings,
        ),
        (
            r"\p{RGI_Emoji}",
            "u",
            SyntaxIssue::PropertyOfStringsWithoutV,
        ),
    ] {
        let expected = issue.render(pattern, flags);
        assert_eq!(compile_error(&format!("/{pattern}/{flags};")), expected);
        let source = pattern.replace('\\', "\\\\");
        assert_output(
            &format!(
                r#"try {{ new RegExp("{source}", "{flags}"); console.log("ok"); }}
                   catch (e) {{ console.log(e.name + ": " + e.message); }}"#
            ),
            &format!("SyntaxError: {expected}\n"),
        );
    }
    assert_string(
        r#"JSON.stringify([/[^\q{a}]/v.test("a"), /[^\q{a}]/v.test("b"),
             /^[^[\p{RGI_Emoji}]&&a]$/v.test("b"), /^[^\q{a|b}]$/v.test("c"),
             new RegExp("[^\\q{a|b}]", "v").test("c")])"#,
        "[false,true,true,true,true]",
    );
}

/// Under `v` + `i` an operand is case-folded before it is complemented
/// (`MaybeSimpleCaseFolding`, then `CharacterComplement` over the
/// characters without a folding, §22.2.2.9), unlike `u` + `i`, where the
/// complement comes first and the matcher canonicalizes both sides.
#[test]
fn v_flag_case_folding_complement() {
    assert_string(
        r#"JSON.stringify([/[^\p{Ll}]/vi.test("a"), /[^\p{Ll}]/vi.test("A"),
             /\P{Ll}/vi.test("a"), /\P{Ll}/vi.test("A"), /\P{Ll}/ui.test("a"),
             /[^\P{Ll}]/vi.test("A"), /[\p{Lu}--[a-z]]/vi.test("A"), /[\p{Lu}--[a-z]]/v.test("A"),
             /^[\w--\q{k}]$/vi.test("K"), /^[\w--\q{k}]$/vi.test("\u{212A}"), /[^\q{a}]/vi.test("A"),
             /^[\q{AB|C}]$/vi.test("ab"), /\p{Lu}/vi.test("a"), /[^[^\p{Ll}]]/vi.test("A"),
             /^[[a-z]&&\q{K}]$/vi.test("k"), /^\P{Lu}$/vi.test("\u{3C9}"),
             new RegExp("[^\\p{Ll}]", "vi").test("Z"), new RegExp("\\P{Ll}", "ui").test("Z")])"#,
        "[false,false,false,false,true,true,false,true,false,false,false,true,true,true,true,false,false,true]",
    );
}
