//! Unit tests of the regexp parser, one group per production (design/regexp.md
//! §4); the paired literal / constructor corpus is
//! `tests/regexp_syntax_corpus.txt`.

use super::syntax::SyntaxIssue as S;
use super::{
    FLAG_D, FLAG_G, FLAG_I, FLAG_M, FLAG_S, FLAG_U, FLAG_V, FLAG_Y, PatternInfo, parse, parse_flags,
};

fn units(pattern: &str) -> Vec<u32> {
    pattern.chars().map(u32::from).collect()
}

fn run(pattern: &str, flags: &str) -> Result<PatternInfo, S> {
    parse(&units(pattern), flags)
}

#[track_caller]
fn ok(pattern: &str, flags: &str) {
    let result = run(pattern, flags);
    assert!(result.is_ok(), "/{pattern}/{flags}: {result:?}");
}

#[track_caller]
fn err(pattern: &str, flags: &str, issue: S) {
    assert_eq!(run(pattern, flags).err(), Some(issue), "/{pattern}/{flags}");
}

/// Accepted in all three modes.
#[track_caller]
fn ok_all(pattern: &str) {
    ok(pattern, "");
    ok(pattern, "u");
    ok(pattern, "v");
}

/// The same issue in all three modes.
#[track_caller]
fn err_all(pattern: &str, issue: S) {
    err(pattern, "", issue);
    err(pattern, "u", issue);
    err(pattern, "v", issue);
}

#[test]
fn flags_bits_and_validation() {
    assert_eq!(parse_flags(""), Ok(0));
    assert_eq!(
        parse_flags("dgimsuy"),
        Ok(FLAG_D | FLAG_G | FLAG_I | FLAG_M | FLAG_S | FLAG_U | FLAG_Y)
    );
    assert_eq!(parse_flags("yg"), Ok(FLAG_G | FLAG_Y));
    assert_eq!(parse_flags("v"), Ok(FLAG_V));
    for bad in ["gg", "uv", "vu", "x", "G", "\\u0067", " ", "gimsuyy", "ğ"] {
        assert_eq!(parse_flags(bad), Err(S::InvalidFlags), "{bad:?}");
    }
    err("a", "gg", S::InvalidFlags);
    err("(", "x", S::InvalidFlags);
    ok("a", "d");
    ok("(?<x>a)", "dg");
    assert_eq!(
        run("(a)", "d"),
        Ok(PatternInfo {
            flags: FLAG_D,
            captures: 1,
            uses_properties_or_v: false,
        })
    );
    err("(", "d", S::UnterminatedGroup);
    ok("a", "gimsy");
}

#[test]
fn pattern_info_counts_capturing_groups() {
    assert_eq!(
        run("(a)(?:b)((c))(?=(d))", "gi"),
        Ok(PatternInfo {
            flags: FLAG_G | FLAG_I,
            captures: 4,
            uses_properties_or_v: false,
        })
    );
    assert_eq!(run("", "").map(|info| info.captures), Ok(0));
}

#[test]
fn disjunction_and_alternative() {
    for p in ["", "a", "abc", "a|b", "|", "a|", "|a", "||", "a||b"] {
        ok_all(p);
    }
}

#[test]
fn group_forms() {
    for p in ["(a)", "(?:a)", "()", "(?:)", "(|)", "((a))", "(a)(b)"] {
        ok_all(p);
    }
    for p in ["(", "(a", "((a)", "(?:a", "(?=a", "a(b|c"] {
        err_all(p, S::UnterminatedGroup);
    }
    for p in [")", "a)", "(a))", "|)"] {
        err_all(p, S::UnmatchedParen);
    }
    for p in [
        "(?", "(?a)", "(?x:a)", "(?P<a>x)", "(?#c)", "(?>a)", "(?|a)",
    ] {
        err_all(p, S::InvalidGroup);
    }
}

#[test]
fn assertions() {
    for p in [
        "^", "$", "^a$", "\\b", "\\B", "a\\bb", "(?=a)", "(?!a)", "(?=a)b",
    ] {
        ok_all(p);
    }
    for p in ["^*", "$+", "\\b*", "\\B{2}", "(?=a)*", "(?!a)?", "(?=a){1}"] {
        err_all(p, S::NothingToRepeat);
    }
    for p in [
        "(?<=a)",
        "(?<!a)",
        "a(?<!b)c",
        "(?<=(a))\\1",
        "(?<=(?=a)b)",
        "(?=(?<!a)b)",
    ] {
        ok(p, "");
        ok(p, "u");
    }
    ok("(?<=a)", "v");
    ok("(?<=(?<x>a))", "");
    ok("(?<=(?<x>a))\\k<x>", "u");
    err("(?<=a)*", "", S::NothingToRepeat);
    err("(?<!a)+", "u", S::NothingToRepeat);
}

#[test]
fn quantifier_and_quantifier_prefix() {
    for p in [
        "a*",
        "a+",
        "a?",
        "a*?",
        "a+?",
        "a??",
        "a{1}",
        "a{1,}",
        "a{1,2}",
        "a{1,2}?",
        "a{0}",
        "a{2,2}",
        "a{001,2}",
        "a{9007199254740991}",
        "a{9007199254740991,}",
        "a{9007199254740991,9007199254740991}",
        "a{99999999999999999999}",
        "a{0,99999999999999999999}",
    ] {
        ok_all(p);
    }
    for p in [
        "a{2,1}",
        "a{10,9}",
        "a{001,0}",
        "a{9007199254740992,9007199254740991}",
        "a{99999999999999999999,1}",
    ] {
        err_all(p, S::QuantifierOutOfOrder);
    }
    for p in [
        "*", "+", "?", "{1}", "{1,}", "a**", "a+*", "a???", "a{1}{2}", "a|*", "(*)", "(?:+)",
    ] {
        err_all(p, S::NothingToRepeat);
    }
    for p in [
        "a{", "a{1", "a{1,", "a{1,2", "a{,}", "a{,1}", "a{a}", "{", "}", "a}", "{}", "a{ 1}",
        "a{-1}", "]", "a]",
    ] {
        err_all(p, S::LoneBracket);
    }
}

#[test]
fn pattern_character_modes() {
    for p in [
        ".", "a.b", "é", "😀", "😀+", "/", "-", ",", "=", "!", ":", "<>", "#", "&", "~",
    ] {
        ok_all(p);
    }
    // A lone surrogate is a character of its own in every mode.
    assert!(parse(&[0xD83D], "").is_ok());
    assert!(parse(&[0xDE00, u32::from('+')], "u").is_ok());
    // Units and code points normalize to the same characters.
    assert_eq!(
        parse(&[0xD83D, 0xDE00], "u"),
        parse(&[0x1_F600], "u"),
        "a surrogate pair combines in u mode"
    );
}

#[test]
fn character_escape() {
    for p in [
        "\\f",
        "\\n",
        "\\r",
        "\\t",
        "\\v",
        "\\cA",
        "\\cz",
        "\\0",
        "\\0a",
        "\\x41",
        "\\u0041",
        "\\uD83D\\uDE00",
        "\\uD83D",
        "\\uDE00",
    ] {
        ok_all(p);
    }
    for p in ["\\c", "\\c1", "\\c_", "\\x", "\\x4", "\\xg"] {
        err_all(p, S::InvalidEscape);
    }
    for p in ["\\00", "\\01", "\\09"] {
        err_all(p, S::InvalidDecimalEscape);
    }
}

#[test]
fn regexp_unicode_escape_sequence() {
    for p in ["\\u{41}", "\\u{10FFFF}", "\\u{0000000041}", "\\u{1F600}+"] {
        err(p, "", S::InvalidEscape);
        ok(p, "u");
    }
    for p in ["\\u", "\\u004", "\\u{}", "\\u{110000}", "\\u{41", "\\u{g}"] {
        err(p, "", S::InvalidEscape);
        err(p, "u", S::InvalidUnicodeEscape);
        err(p, "v", S::InvalidUnicodeEscape);
    }
}

#[test]
fn identity_escape() {
    for p in [
        "\\^", "\\$", "\\\\", "\\.", "\\*", "\\+", "\\?", "\\(", "\\)", "\\[", "\\]", "\\{", "\\}",
        "\\|", "\\/",
    ] {
        ok_all(p);
    }
    for p in [
        "\\-", "\\@", "\\#", "\\%", "\\&", "\\,", "\\:", "\\;", "\\<", "\\=", "\\>", "\\!", "\\'",
        "\\\"", "\\`", "\\~", "\\ ", "\\€",
    ] {
        ok(p, "");
        err(p, "u", S::InvalidEscape);
    }
    for p in [
        "\\a", "\\e", "\\g", "\\i", "\\j", "\\l", "\\m", "\\o", "\\q", "\\y", "\\z", "\\_",
    ] {
        err_all(p, S::InvalidEscape);
    }
    // `é` is a `UnicodeIDContinue`.
    err("\\é", "", S::InvalidEscape);
    err_all("\\", S::TrailingBackslash);
    err_all("a\\", S::TrailingBackslash);
}

#[test]
fn decimal_escape() {
    for p in [
        "(a)\\1",
        "\\1(a)",
        "(a)(b)\\2",
        "((((((((((a))))))))))\\10",
        "(a)\\1+",
    ] {
        ok_all(p);
    }
    for p in [
        "\\1",
        "(a)\\2",
        "(a)\\10",
        "(?:a)\\1",
        "\\8",
        "\\9",
        "\\99999999999999999999",
    ] {
        err_all(p, S::DecimalEscapeOutOfRange);
    }
}

#[test]
fn character_class_escape() {
    for p in ["\\d", "\\D", "\\s", "\\S", "\\w", "\\W", "\\d+"] {
        ok_all(p);
    }
    err("\\p{L}", "", S::InvalidEscape);
    err("\\P{L}", "", S::InvalidEscape);
    for p in [
        "\\p{L}",
        "\\P{Lu}",
        "\\p{General_Category=L}",
        "\\p{gc=Lu}",
        "\\p{Script=Latin}",
        "\\p{sc=Grek}",
        "\\p{Script_Extensions=Latin}",
        "\\p{scx=Latn}",
        "\\p{ASCII}",
        "\\p{L}+",
    ] {
        ok(p, "u");
        ok(p, "v");
    }
    for p in [
        "\\p",
        "\\p{",
        "\\p{}",
        "\\p{L",
        "\\p{=L}",
        "\\p{gc=}",
        "\\p{Block=Basic_Latin}",
        "\\p{L=Lu}",
        "\\p{gc1=L}",
        "\\p{^L}",
        "\\p{gc=L=Lu}",
        // Resolution: exact names and aliases only, no loose matching.
        "\\p{UnknownName}",
        "\\p{lu}",
        "\\p{L_}",
        "\\p{ L}",
        "\\p{Uppercase Letter}",
        "\\p{General_Category=Latin}",
        "\\p{Script=Lu}",
        "\\p{scx=Unknown_Script}",
        "\\p{sc=latin}",
        "\\p{WSpace}",
        "\\p{ascii}",
        "\\p{Alphabetic=Y}",
        "\\p{Latin}",
        "\\p{Block=Basic_Latin}",
        "\\P{Any=Yes}",
        "[\\p{InvalidProperty}]",
        "\\p{RGI_Emoji=Yes}",
    ] {
        err(p, "u", S::InvalidPropertyName);
        err(p, "v", S::InvalidPropertyName);
    }
    for p in [
        "\\p{Lu}",
        "\\p{Uppercase_Letter}",
        "\\p{LC}",
        "\\p{Cased_Letter}",
        "\\p{punct}",
        "\\p{digit}",
        "\\p{gc=Cn}",
        "\\p{Script=Zyyy}",
        "\\p{sc=Unknown}",
        "\\p{scx=Hira}",
        "\\p{Any}",
        "\\p{Assigned}",
        "\\p{White_Space}",
        "\\p{space}",
        "\\p{Extended_Pictographic}",
        "\\P{Alpha}",
        "[\\P{Lu}a-z]",
    ] {
        ok(p, "u");
        ok(p, "v");
    }
}

#[test]
fn pattern_info_records_properties_or_v() {
    let uses = |p: &str, f: &str| run(p, f).map(|info| info.uses_properties_or_v);
    for (p, f) in [
        ("a", ""),
        ("a", "u"),
        ("[a-z]\\d\\w", "giu"),
        ("\\\\p", "u"),
        ("[p]", "u"),
    ] {
        assert_eq!(uses(p, f), Ok(false), "{p:?} {f:?}");
    }
    for (p, f) in [
        ("\\p{L}", "u"),
        ("[\\P{Lu}]", "u"),
        ("a", "v"),
        ("[a--b]", "v"),
        ("\\p{RGI_Emoji}", "v"),
    ] {
        assert_eq!(uses(p, f), Ok(true), "{p:?} {f:?}");
    }
}

#[test]
fn properties_of_strings() {
    for name in [
        "Basic_Emoji",
        "Emoji_Keycap_Sequence",
        "RGI_Emoji_Modifier_Sequence",
        "RGI_Emoji_Flag_Sequence",
        "RGI_Emoji_Tag_Sequence",
        "RGI_Emoji_ZWJ_Sequence",
        "RGI_Emoji",
    ] {
        let p = format!("\\p{{{name}}}");
        err(&p, "u", S::PropertyOfStringsWithoutV);
        ok(&p, "v");
        err(&format!("\\P{{{name}}}"), "v", S::NegatedMayContainStrings);
        err(&format!("[^{p}]"), "v", S::NegatedMayContainStrings);
        err(&format!("[{p}]"), "u", S::PropertyOfStringsWithoutV);
    }
}

#[test]
fn nonempty_class_ranges_and_class_atom() {
    for p in [
        "[]",
        "[^]",
        "[a]",
        "[abc]",
        "[a-z]",
        "[^a-z]",
        "[a-a]",
        "[\\b]",
        "[\\b-c]",
        "[\\-]",
        "[\\cA]",
        "[\\0]",
        "[\\x41-\\x5A]",
        "[\\u0041-\\u005A]",
        "[a-z\\d]",
        "[😀]",
    ] {
        ok_all(p);
    }
    for p in [
        "[-]", "[a-]", "[-a]", "[--a]", "[(]", "[{}]", "[|]", "[&&]", "[!!]",
    ] {
        ok(p, "");
        ok(p, "u");
    }
    err_all("[z-a]", S::ClassRangeOutOfOrder);
    err("[a--b]", "", S::ClassRangeOutOfOrder);
    for p in ["[\\d-z]", "[a-\\d]", "[\\d-\\w]", "[\\w--\\d]"] {
        ok(p, "");
        err(p, "u", S::ClassEscapeInRange);
    }
    err("[\\p{L}-a]", "u", S::ClassEscapeInRange);
    err("[a-\\p{L}]", "u", S::ClassEscapeInRange);
    for p in ["[\\B]", "[\\c]", "[\\k]", "[\\q{a}]"] {
        err(p, "", S::InvalidEscape);
        err(p, "u", S::InvalidEscape);
    }
    for p in ["[\\00]", "[\\1]", "[\\9]"] {
        err_all(p, S::InvalidDecimalEscape);
    }
    for p in ["[", "[a", "[\\]", "[^", "[a-"] {
        err_all(p, S::UnterminatedClass);
    }
    err_all("[\\", S::TrailingBackslash);
    err("[]]", "", S::LoneBracket);
    ok("[[]", "");
    ok("[[]", "u");
    err("[[]", "v", S::UnterminatedClass);
}

#[test]
fn group_specifier_and_regexp_identifier_name() {
    for p in [
        "(?<a>x)",
        "(?<abc>x)",
        "(?<$>x)",
        "(?<_>x)",
        "(?<a1>x)",
        "(?<a$_>x)",
        "(?<π>x)",
        "(?<\\u0061>x)",
        "(?<\\u{61}>x)",
        "(?<a\\u0062>x)",
        "(?<𝒜>x)",
        "(?<\\uD835\\uDC9C>x)",
        "(?<\\u{1D49C}>x)",
        "(?<a\\u200Cb>x)",
        "(?<a\u{200D}b>x)",
        "(?<a>x)\\k<a>",
        "(?<a>x)+",
    ] {
        ok(p, "");
        ok(p, "u");
        ok(p, "v");
    }
    // A literal surrogate pair names a group in non-unicode mode too.
    let mut pair = units("(?<");
    pair.extend([0xD835, 0xDC9C]);
    pair.extend(units(">x)"));
    assert_eq!(
        parse(&pair, ""),
        Ok(PatternInfo {
            flags: 0,
            captures: 1,
            uses_properties_or_v: false,
        })
    );
    for p in [
        "(?<1>x)",
        "(?<>x)",
        "(?<a",
        "(?<a b>x)",
        "(?<a-b>x)",
        "(?<\\u0031>x)",
        "(?<\\u{110000}>x)",
        "(?<\\x61>x)",
        "(?<\\>x)",
        "(?<\u{200C}a>x)",
        "(?<\\uD835>x)",
        "(?<a\\uDC9C>x)",
    ] {
        err_all(p, S::InvalidGroupName);
    }
    err_all("(?<a>x", S::UnterminatedGroup);
}

#[test]
fn group_name_references() {
    for p in ["\\k<a>(?<a>x)", "\\k<a>|(?<a>x)", "(?<a>x)\\k<a>"] {
        ok(p, "");
        ok(p, "u");
    }
    for p in [
        "\\k",
        "\\ka",
        "\\k<",
        "\\k<a",
        "\\k<>",
        "\\k<1>",
        "(?<a>x)\\k",
    ] {
        err_all(p, S::InvalidNamedReference);
    }
    for p in ["\\k<a>", "(?<a>x)\\k<b>", "(?<a>x)\\k<A>"] {
        err_all(p, S::UndefinedGroupName);
    }
}

#[test]
fn duplicate_group_names_might_both_participate() {
    for p in [
        "(?<a>x)|(?<a>y)",
        "(?<a>x)|(?<a>y)|(?<a>z)",
        "((?<a>x)|(?<a>y))",
        "(?:(?<a>x)|(?<a>y))\\k<a>",
        "((?<a>x))|(?<a>y)",
        "(?<a>x)|(?:y|(?<a>z))",
        "(?<a>x)(?<b>y)|(?<b>z)(?<a>w)",
    ] {
        ok(p, "");
        ok(p, "u");
    }
    for p in [
        "(?<a>x)(?<a>y)",
        "(?<a>x)(?:(?<a>y))",
        "(?<a>(?<a>x))",
        "(?:(?<a>x)|y)(?<a>z)",
        "((?<a>x)|(?<b>y))(?<b>z)",
        "(?<a>x)*(?<a>y)",
        "(?<a>x)|(?<b>y)(?<a>z)(?<a>w)",
    ] {
        err_all(p, S::DuplicateGroupName);
    }
}

#[test]
fn regular_expression_modifiers() {
    for p in [
        "(?i:a)",
        "(?m:a)",
        "(?s:a)",
        "(?ims:a)",
        "(?i-m:a)",
        "(?-i:a)",
        "(?-ims:a)",
        "(?im-s:a)",
        "(?i-:a)",
        "(?i:a)+",
        "(?i:(?-i:a))",
    ] {
        ok(p, "");
        ok(p, "u");
        ok(p, "dgimsuy");
        ok(p, "v");
    }
    for p in ["(?ii:a)", "(?imi:a)", "(?-ii:a)", "(?-imsi:a)", "(?ii-:a)"] {
        err_all(p, S::ModifiersRepeatedFlag);
    }
    for p in ["(?i-i:a)", "(?ims-m:a)", "(?m-ims:a)", "(?s-s:a)"] {
        err_all(p, S::ModifiersAddAndRemove);
    }
    err_all("(?-:a)", S::ModifiersEmpty);
    for p in [
        "(?i-)",
        "(?-s)",
        "(?ms-i)",
        "(?i)",
        "(?I:a)",
        "(?d:a)",
        "(?g:a)",
        "(?u:a)",
        "(?y:a)",
        "(?-1:a)",
        "(?1-:a)",
        "(?i-1:a)",
        "(?\\u0069:a)",
        "(?i\u{365}:a)",
        "(?s\u{200D}:a)",
        "(?-I:a)",
        "(?\u{130}-:a)",
        "(?\u{17F}-:a)",
        "(?-i-m:a)",
    ] {
        err_all(p, S::InvalidGroup);
    }
}

#[test]
fn class_set_expression_operators() {
    for p in [
        "[a&&b]",
        "[a--b]",
        "[\\w&&\\d]",
        "[\\w--\\d]",
        "[[a]]",
        "[[a][b]]",
        "[[a]--[b]]",
        "[[a]&&[b]]",
        "[a&&b&&c]",
        "[a--b--c]",
        "[a&b]",
        "[a-b&c]",
        "[a[]]",
        "[[[a]]]",
        "[^[^a]]",
        "[a-z]",
        "[\\x00-\\x10]",
        "[\\u{1F600}-\\u{1F602}]",
        "[😀-😂]",
    ] {
        ok(p, "v");
    }
    for p in [
        "[a&&b--c]",
        "[ab&&c]",
        "[a&&bc]",
        "[a--b&&c]",
        "[a--bc]",
        "[a&&b[c]]",
    ] {
        err(p, "v", S::MixedClassSetOperators);
    }
    for p in [
        "[a-z&&b]",
        "[a&&b-z]",
        "[a-z--b]",
        "[&&a]",
        "[a&&]",
        "[a&&&b]",
        "[a--]",
        "[--a]",
        "[a----b]",
        "[a&&&&b]",
        "[a-\\q{b}]",
        "[a-[b]]",
        "[a-\\d]",
    ] {
        err(p, "v", S::InvalidClassSetOperation);
    }
    err("[z-a]", "v", S::ClassRangeOutOfOrder);
    err("[a-z", "v", S::UnterminatedClass);
    err("[a-", "v", S::UnterminatedClass);
    err("[[[a]]", "v", S::UnterminatedClass);
}

#[test]
fn class_set_character() {
    for p in [
        "[!!]", "[##]", "[$$]", "[%%]", "[**]", "[++]", "[,,]", "[..]", "[::]", "[;;]", "[<<]",
        "[==]", "[>>]", "[??]", "[@@]", "[a^^]", "[``]", "[~~]", "[(]", "[)]", "[{]", "[}]", "[/]",
        "[|]", "[-]", "[a-]", "[-a]", "[\\d-a]",
    ] {
        err(p, "v", S::InvalidClassSetCharacter);
    }
    for p in [
        "[\\(]", "[\\)]", "[\\{]", "[\\}]", "[\\/]", "[\\|]", "[\\-]", "[\\[]", "[\\]]", "[\\&]",
        "[\\!]", "[\\#]", "[\\%]", "[\\,]", "[\\:]", "[\\;]", "[\\<]", "[\\=]", "[\\>]", "[\\@]",
        "[\\`]", "[\\~]", "[\\$]", "[\\*]", "[\\+]", "[\\.]", "[\\?]", "[\\^]", "[\\b]", "[a!]",
        "[^^]", "[&]",
    ] {
        ok(p, "v");
    }
    for p in ["[\\q]", "[\\a]", "[\\k]", "[\\B]"] {
        err(p, "v", S::InvalidEscape);
    }
    err("[\\1]", "v", S::InvalidDecimalEscape);
    err("\\q{a}", "v", S::InvalidEscape);
}

#[test]
fn class_string_disjunction_and_may_contain_strings() {
    for p in [
        "[\\q{}]",
        "[\\q{a|bc|}]",
        "[\\q{abc}]",
        "[^\\q{a}]",
        "[^\\q{a|b}]",
        "[\\q{\\}}]",
        "[^[a]--\\q{ab}]",
        "[^\\q{ab}&&a]",
        "[^\\p{RGI_Emoji}&&a]",
        "[\\p{RGI_Emoji}--\\q{x}]",
        "\\p{RGI_Emoji}",
    ] {
        ok(p, "v");
    }
    for p in [
        "[^\\q{ab}]",
        "[^\\q{}]",
        "[^\\q{a|}]",
        "[^[\\q{ab}]]",
        "[[^\\q{ab}]]",
        "[^\\q{ab}--a]",
        "[^\\q{ab}&&\\q{cd}]",
        "[^a\\q{bc}]",
        "\\P{RGI_Emoji}",
    ] {
        err(p, "v", S::NegatedMayContainStrings);
    }
    for p in ["[\\q{a&&b}]", "[\\q{a-b}]", "[\\q{a(}]", "[\\q{a]"] {
        err(p, "v", S::InvalidClassSetCharacter);
    }
    err("[\\q{a}", "v", S::UnterminatedClass);
}

#[test]
fn deep_nesting_does_not_recurse() {
    let depth = 100_000;
    let groups = format!("{}a{}", "(".repeat(depth), ")".repeat(depth));
    ok(&groups, "");
    let open = "(?:".repeat(depth);
    err(&open, "u", S::UnterminatedGroup);
    let classes = format!("{}a{}", "[".repeat(depth), "]".repeat(depth));
    ok(&classes, "v");
    err(&"[".repeat(depth), "v", S::UnterminatedClass);
    let named = format!("{}x{}", "(?<a>".repeat(2), ")".repeat(2));
    err(&named, "", S::DuplicateGroupName);
}

#[test]
fn reason_table_is_stable() {
    let mut ids: Vec<&str> = S::ALL.iter().map(|issue| issue.id()).collect();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), S::ALL.len(), "reason ids are unique");
    for &issue in S::ALL {
        assert_eq!(S::from_id(issue.id()), Some(issue));
        assert_ne!(issue.message(), "");
        assert!(!issue.id().starts_with("unsupported-"), "{}", issue.id());
    }
    assert_eq!(S::from_id("ok"), None);
    assert_eq!(
        S::NothingToRepeat.render("*", "g"),
        "Invalid regular expression: /*/g: Nothing to repeat"
    );
    assert_eq!(
        S::InvalidFlags.render("a", "gg"),
        "Invalid flags supplied to RegExp constructor 'gg'"
    );
}
