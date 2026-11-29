//! Integration tests: the `RegExp` object layer and the engine behind it
//! (design/regexp.md §3, §5, §6; stage X1): `RegExpBuiltinExec` and
//! `lastIndex`, backtracking, captures, backreferences, lookahead,
//! `Canonicalize` in both modes, flags `g i m s u y`, the backtrack-stack
//! limit, literal sites, the constructor and the prototype getters; stage
//! X2: the Symbol methods over `RegExpExec` (`@@replace` with the shared
//! `GetSubstitution`) and the `RegExp` String Iterator; stage X3: lookbehind
//! (backward matching), named and duplicate named groups, `groups` and
//! `$<name>`, modifiers `(?ims-ims:…)` and `hasIndices` (`indices`); stage
//! X4: `RegExp.escape`.
#![allow(clippy::expect_used)]

mod common;
use common::{
    assert_bool, assert_number, assert_output, assert_same_under_gc_stress, assert_string,
};

/// `exec`'s result: an array of the match and the captures (`undefined` when
/// unset) with `index`, `input` and `groups` in that creation order; `null`
/// without a match; `lastIndex` is an own writable, non-enumerable,
/// non-configurable data property (§5.2, §3.7).
#[test]
fn exec_result_shape() {
    assert_string(
        r#"const m = /b(c)?(d)?/.exec("abcx");
           JSON.stringify([m.length, m[0], m[1], m[2] === undefined, m.index, m.input,
             m.groups === undefined, Array.isArray(m), Object.keys(m).join(",")])"#,
        r#"[3,"bc","c",true,1,"abcx",true,true,"0,1,2,index,input,groups"]"#,
    );
    assert_bool(r#"/z/.exec("abc") === null"#, true);
    assert_string(
        r#"JSON.stringify(Object.getOwnPropertyDescriptor(/a/, "lastIndex"))"#,
        r#"{"value":0,"writable":true,"enumerable":false,"configurable":false}"#,
    );
    assert_string(
        r"JSON.stringify(Object.getOwnPropertyNames(/a/g))",
        r#"["lastIndex"]"#,
    );
}

/// `g` scans from `lastIndex` and stores the match end; a failure resets it
/// to `0`. `y` matches only at `lastIndex`. Without either, `lastIndex` is
/// ignored and left alone (§5.2).
#[test]
fn last_index_global_sticky() {
    assert_string(
        r#"const g = /a/g; const s = "baaa"; const r = [];
           r.push(g.exec(s).index, g.lastIndex);
           r.push(g.exec(s).index, g.lastIndex);
           r.push(g.exec(s).index, g.lastIndex);
           r.push(g.exec(s), g.lastIndex);
           const y = /a/y;
           r.push(y.exec(s), y.lastIndex);
           y.lastIndex = 1;
           r.push(y.exec(s)[0], y.lastIndex);
           const p = /a/; p.lastIndex = 3;
           r.push(p.exec(s).index, p.lastIndex);
           g.lastIndex = 10;
           r.push(g.test(s), g.lastIndex);
           JSON.stringify(r)"#,
        r#"[1,2,2,3,3,4,null,0,null,0,"a",2,1,3,false,0]"#,
    );
    // The reset of a failed `g` match is a strict `Set`: a non-writable
    // `lastIndex` throws.
    assert_bool(
        r#"const f = /a/g;
           Object.defineProperty(f, "lastIndex", { writable: false, value: 0 });
           try { f.exec("b"); false } catch (e) { e instanceof TypeError }"#,
        true,
    );
}

/// `lastIndex` is read with `ToLength(Get(R, "lastIndex"))` on every exec,
/// with or without `g` / `y` (its `valueOf` runs); negatives clamp to `0`,
/// fractions truncate.
#[test]
fn last_index_tolength_observable() {
    assert_string(
        r#"const log = [];
           const re = /a/g;
           re.lastIndex = { valueOf() { log.push("valueOf"); return 2; } };
           const m = re.exec("aaaa");
           log.push(m.index, re.lastIndex);
           const n = /a/;
           n.lastIndex = { valueOf() { log.push("nonglobal"); return 5; } };
           log.push(n.exec("ba").index);
           const neg = /a/g; neg.lastIndex = -5;
           log.push(neg.exec("a").index, neg.lastIndex);
           const frac = /a/g; frac.lastIndex = 1.9;
           log.push(frac.exec("aa").index);
           JSON.stringify(log)"#,
        r#"["valueOf",2,3,"nonglobal",1,0,1,1]"#,
    );
    // A throwing `valueOf` propagates out of `exec`.
    assert_string(
        r#"const re = /a/g; re.lastIndex = { valueOf() { throw new Error("li"); } };
           try { re.exec("a"); "none" } catch (e) { e.message }"#,
        "li",
    );
}

/// Alternatives are tried left to right and quantifiers backtrack, greedy
/// and lazy (the §22.2.2 examples).
#[test]
fn alternation_and_quantifier_backtracking() {
    assert_string(
        r#"JSON.stringify([
             /a|ab/.exec("abc")[0],
             /(a|ab)(c|bcd)(d*)/.exec("abcd"),
             /a[a-z]{2,4}/.exec("abcdefghi")[0],
             /a[a-z]{2,4}?/.exec("abcdefghi")[0],
             /(aa|aabaac|ba|b|c)*/.exec("aabaac"),
             /^(a+)+b/.test("aaab"),
             /x*y+$/.exec("xxyyy")[0],
           ])"#,
        r#"["a",["abcd","a","bcd",""],"abcde","abc",["aaba","ba"],true,"xxyyy"]"#,
    );
}

/// An iteration of a `min = 0` loop that consumes nothing ends the loop
/// (`RepeatMatcher` step 2.b): no infinite loop, the spec's captures.
#[test]
fn empty_check_terminates() {
    assert_string(
        r#"JSON.stringify([
             /(a*)*/.exec("b"),
             /(a*)+/.exec("b"),
             /(?:a?)*?b/.exec("aab")[0],
             /(a|)*b/.exec("aab")[0],
             /(?:)*/.exec("x")[0],
           ])"#,
        r#"[["",null],["",""],"aab","aab",""]"#,
    );
}

/// Each quantifier iteration clears the captures inside it (`RepeatMatcher`
/// step 4).
#[test]
fn captures_reset_per_iteration() {
    assert_string(
        r#"JSON.stringify([
             /(z)((a+)?(b+)?(c))*/.exec("zaacbbbcac"),
             /(?:(a)|b)*/.exec("ab"),
           ])"#,
        r#"[["zaacbbbcac","z","ac","a",null,"c"],["ab",null]]"#,
    );
}

/// A backreference to a group that has not participated (a forward
/// reference too) matches empty; under `i` the text compares canonicalized.
#[test]
fn backreference_forward_and_case_insensitive() {
    assert_string(
        r#"JSON.stringify([
             /(a)\1/.exec("aa")[0],
             /\1(a)/.exec("aa")[0],
             /(a)|\1b/.exec("b")[0],
             /(A)\1/i.exec("aA")[0],
             /(?:(a)|b)\1c/.exec("bc")[0],
             /(a)\1/i.test("aB"),
           ])"#,
        r#"["aa","a","b","aA","bc",false]"#,
    );
}

/// Lookaheads are atomic: a positive one keeps its captures but is not
/// re-entered on backtracking; a negative one leaves its captures unset
/// (the §22.2.2.4 examples).
#[test]
fn lookahead_atomic() {
    assert_string(
        r#"JSON.stringify([
             /(?=(a+))/.exec("baaabac"),
             /(?=(a+))a*b\1/.exec("baaabac"),
             /(.*?)a(?!(a+)b\2c)\2(.*)/.exec("baaabaac"),
             /a(?!b)/.exec("abac").index,
             /(?=(a+))/.exec("baaabac").index,
           ])"#,
        r#"[["","aaa"],["aba","a"],["baaabaac","ba",null,"abaac"],2,1]"#,
    );
}

/// A lookbehind body matches right to left ending at the position: its
/// sequences run in reverse, a greedy loop takes the most characters
/// leftward, a quantified group keeps its leftmost iteration, and captures
/// of a positive lookbehind keep their values; a lookahead nested in it
/// reads forward, a lookbehind nested in a lookahead backward. Under `u` a
/// surrogate pair ending at the position is one character (§5.5, §3.4).
#[test]
fn lookbehind_backward_captures() {
    assert_string(
        r#"JSON.stringify([
             /(?<=(c))def/.exec("abcdef"),
             /(?<=(\w(\w)))def/.exec("abcdef"),
             /(?<=(\w){3})def/.exec("abcdef"),
             /(?<=(\d+)(\d+))$/.exec("1053"),
             /(?<=^(\w+))def/.exec("abcdefdef"),
             /(?<=((?:b\d{2})+))c/.exec("ab12b23b34c"),
             /(?<=(bc)|(cd))./.exec("abcdef"),
             /\D(?<=([ab]+))(\w)/.exec("abcdef"),
             "abcdef".match(/(?<=b|c)\w/g),
             "abcdef".match(/(?<=ab(?=c)\wd)\w\w/),
             "abcdef".match(/(?<=a(?=([bc]{2}(?<!a{2}))d)\w{3})\w\w/),
             "faaao".match(/^faaao?(?<=^f[oa]+(?=o))/),
             "ab\ncd\nefg".match(/(?<=^)\w+(?<=$)/gm),
             "abcdef".match(/(?<=$abc)def/),
           ])"#,
        r#"[["def","c"],["def","bc","c"],["def","a"],["","1","053"],["def","abc"],["c","b12b23b34"],["d","bc",null],["ab","a","b"],["c","d"],["ef"],["ef","bc"],["faaa"],["ab","cd","efg"],null]"#,
    );
    assert_string(
        r#"JSON.stringify([
             /(?<=(.))x/u.exec("\u{1F600}x")[1].length,
             /(?<=(.))x/.exec("\u{1F600}x")[1].length,
             /(?<=\uD83D.*)x/u.test("\u{1F600}x"),
             /(?<=\uD83D.*)x/.test("\u{1F600}x"),
             /(?<=[\u{1F600}]{2})x/u.exec("a\u{1F600}\u{1F600}x").index,
             /(?<=\w+?)x/.exec("abx").index,
           ])"#,
        "[2,1,false,true,5,2]",
    );
}

/// A backreference inside a lookbehind compares backward, ending at the
/// position: it may name a group to its right (matched first) and is empty
/// for one to its left (not yet matched); under `i` each pair is compared
/// canonicalized, under `u` by code points (§5.3).
#[test]
fn backreference_inside_lookbehind() {
    assert_string(
        r#"JSON.stringify([
             "abcCd".match(/(?<=\1(\w))d/i),
             "abxxd".match(/(?<=\1([abx]))d/),
             "ababc".match(/(?<=\1(\w+))c/),
             "ababbc".match(/(?<=\1(\w+))c/),
             "ababdc".match(/(?<=\1(\w+))c/),
             "ababc".match(/(?<=(\w+)\1)c/),
             "abb".match(/(.)(?<=(\1\1))/),
             "abB".match(/(.)(?<=(\1\1))/i),
             "aabAaBa".match(/((\w)\w)(?<=\1\2\1)/i),
             "fababab".match(/(..)(?<=\1\1\1)/),
             "abab".match(/(..)(?<=\1\1\1)/),
             "foo".match(/^(f)oo(?<=^\1o+)$/i),
             /(.)(?<=\1\1)/u.exec("a\u{1F600}\u{1F600}").index,
           ])"#,
        r#"[["d","C"],["d","x"],["c","ab"],["c","b"],null,["c","abab"],["b","b","bb"],["B","B","bB"],["aB","aB","a"],["ab","ab"],null,["foo","f"],3]"#,
    );
}

/// A negative lookbehind succeeds only when its body cannot match ending at
/// the position; its captures are `undefined` afterwards, and nothing it
/// tried survives (§5.5).
#[test]
fn negative_lookbehind_clears_captures() {
    assert_string(
        r#"JSON.stringify([
             "abcdef".match(/(?<!abc)\w\w\w/),
             "abcdef".match(/(?<!abc)def/),
             "abcdef".match(/(?<!a[a-z]{2})def/),
             "abcdef".match(/(?<!(^|[ab]))\w{2}/),
             "fno".match(/^f.o(?<!foo)$/),
             "foo".match(/^f.o(?<!foo)$/),
             /(?<!(a))b|(c)/.exec("abc"),
             /(?<!x(a))b/.exec("ab"),
           ])"#,
        r#"[["abc"],null,null,["de",null],["fno"],null,["c",null,"c"],["b",null]]"#,
    );
}

/// `groups` (§22.2.7.2, design/regexp.md §5.4): a fresh null-prototype
/// object per match with one writable, enumerable, configurable data
/// property per name in first-appearance order, an unset group's value
/// `undefined`; a name spelled with `\u` escapes or a surrogate pair is the
/// decoded name; named groups are numbered with the others.
#[test]
fn named_groups_object_null_proto() {
    assert_string(
        r#"const m = /(?<year>\d{4})-(?<month>\d{2})(?<day>-\d\d)?/.exec("on 2024-05!");
           const g = m.groups;
           JSON.stringify([Object.getPrototypeOf(g) === null, Object.keys(g), g.year, g.month,
             "day" in g, g.day === undefined, m[1], m[2], m.length, m.index,
             Object.keys(m).join(",")])"#,
        r#"[true,["year","month","day"],"2024","05",true,true,"2024","05",4,3,"0,1,2,3,index,input,groups"]"#,
    );
    assert_string(
        r#"const re = /(?<a>.)/g; const x = re.exec("pq"), y = re.exec("pq");
           JSON.stringify([x.groups !== y.groups, x.groups.a, y.groups.a,
             Object.getOwnPropertyDescriptor(x.groups, "a")])"#,
        r#"[true,"p","q",{"value":"p","writable":true,"enumerable":true,"configurable":true}]"#,
    );
    assert_string(
        r#"const m = /(?<\u0061b>x)(?<\u{63}>y)(?<𝒜>z)(?<\uD835\uDC9E>w)/.exec("xyzw");
           JSON.stringify([Object.keys(m.groups), m.groups.ab, m.groups.c, m.groups["\u{1D49C}"],
             m.groups["\u{1D49E}"]])"#,
        r#"[["ab","c","𝒜","𝒞"],"x","y","z","w"]"#,
    );
    assert_string(
        r#"const m = new RegExp("(?<\\u{1D49C}>.)(?<é>.)", "u").exec("\u{1F600}e");
           JSON.stringify([Object.keys(m.groups), m.groups["𝒜"], m.groups["é"]])"#,
        r#"[["𝒜","é"],"😀","e"]"#,
    );
    assert_string(
        r#"JSON.stringify([/(a)(?<b>b)(c)/.exec("abc").groups, /(?<x>a)|b/.exec("b").groups.x,
             /(?<=(?<a>x))y/.exec("xy").groups.a, /a/.exec("a").groups])"#,
        r#"[{"b":"b"},null,"x",null]"#,
    );
    assert_same_under_gc_stress(
        r#"let s = "";
           for (let i = 0; i < 100; i++) {
             const m = /(?<key>\d+)=(?<val>\w)|(?<val>!)/.exec(i + "=v");
             s += m.groups.key + m.groups.val;
           }
           console.log(s.length)"#,
        "290\n",
    );
}

/// Duplicate named groups (ES2025): one name in alternatives that cannot
/// both participate. `groups` has the name once, where it first appears,
/// with the participating group's text (`undefined` when none does);
/// `\k<name>` compares the participating group, after a quantifier's
/// iteration reset the others.
#[test]
fn duplicate_named_groups_participating() {
    assert_string(
        r#"const re = /(?<y>\d{4})-\d\d|\d\d-(?<y>\d{4})/;
           const a = re.exec("2024-05"), b = re.exec("05-2023");
           JSON.stringify([Object.keys(a.groups), a.groups.y, b.groups.y, a.length,
             a[1], a[2] === undefined, b[1] === undefined, b[2]])"#,
        r#"[["y"],"2024","2023",3,"2024",true,true,"2023"]"#,
    );
    assert_string(
        r#"const m = /(?:(?<a>x)|(?<a>y))?z/.exec("z");
           JSON.stringify([Object.keys(m.groups), m.groups.a === undefined, "a" in m.groups])"#,
        r#"[["a"],true,true]"#,
    );
    assert_string(
        r#"const m = /(?<a>x)(?<b>y)|(?<b>z)(?<a>w)/.exec("zw");
           JSON.stringify([Object.keys(m.groups), m.groups.a, m.groups.b])"#,
        r#"[["a","b"],"w","z"]"#,
    );
    assert_bool(r#"/^(?:(?<a>x)|(?<a>y))\k<a>$/.test("yy")"#, true);
    assert_bool(r#"/^(?:(?<a>x)|(?<a>y))\k<a>$/.test("yx")"#, false);
    assert_bool(r#"/^(?:(?<a>x)|(?<a>y))\k<a>$/i.test("yY")"#, true);
    assert_string(
        r#"const m = /(?:(?:(?<a>x)|(?<a>y))\k<a>){2}/.exec("xxyy");
           JSON.stringify([m[0], m[1] === undefined, m[2], m.groups.a])"#,
        r#"["xxyy",true,"y","y"]"#,
    );
    assert_string(
        r#"const m = /(?<=(?:(?<a>b)|(?<a>c))\k<a>)d/.exec("accd");
           JSON.stringify([m.index, m.groups.a])"#,
        "[3,\"c\"]",
    );
}

/// `\k<name>` names a group anywhere in the pattern: before its group (a
/// forward reference) or outside its alternative it matches empty; it is
/// the same group as `\N`; it is canonicalized under `i`; inside a
/// lookbehind it compares backward, so there the reference to the right of
/// its group is the forward one.
#[test]
fn named_backreference_forward() {
    assert_string(
        r#"JSON.stringify([/\k<a>(?<a>x)/.exec("x"), /(?<a>.)\k<a>/.exec("abccd"),
             /(?<a>a)|b\k<a>/.exec("b"), /(?<a>a)|\k<a>/.exec("q")])"#,
        r#"[["x","x"],["cc","c"],["b",null],["",null]]"#,
    );
    assert_bool(r#"/^(?<a>b)\1\k<a>$/.test("bbb")"#, true);
    assert_bool(r#"/^(?<a>a)\k<a>$/i.test("aA")"#, true);
    assert_bool(r#"/^(?<a>a)\k<a>$/.test("aA")"#, false);
    assert_bool(r#"/^(?<\u0061>q)\k<a>\k<\u{61}>$/.test("qqq")"#, true);
    assert_bool(r#"/^(?<𝒜>.)\k<\uD835\uDC9C>$/u.test("😀😀")"#, true);
    assert_string(
        r#"JSON.stringify([/(?<=\k<a>(?<a>.))z/.exec("aaz"), /(?<=\k<a>(?<a>.))z/.exec("abz"),
             /(?<=(?<a>.)\k<a>)z/.exec("abz")])"#,
        r#"[["z","a"],null,["z","b"]]"#,
    );
    assert_string(
        r#"JSON.stringify(/(?<a>x)*\k<a>y/.exec("y"))"#,
        r#"["y",null]"#,
    );
}

/// `$<name>` in a replacement template reads `groups` (an unknown or unset
/// name is empty; without named groups `$<name>` stays literal); a
/// functional replacer gets `groups` as its last argument when the pattern
/// has named groups.
#[test]
fn named_groups_in_replace() {
    assert_string(
        r#""2024-05".replace(/(?<y>\d+)-(?<m>\d+)/, "$<m>/$<y>")"#,
        "05/2024",
    );
    assert_string(
        r#""ab".replace(/(?<x>a)(?<z>q)?/, "[$<x>|$<z>|$<nope>|$<x]")"#,
        "[a|||$<x]b",
    );
    assert_string(r#""ab".replace(/(a)/, "[$<x>]")"#, "[$<x>]b");
    assert_string(
        r#""05-2024 2023-01".replace(/(?<y>\d{4})-\d\d|\d\d-(?<y>\d{4})/g, "<$<y>>")"#,
        "<2024> <2023>",
    );
    assert_string(
        r#""x-y".replace(/(?<a>\w)-(?<b>\w)/, (...args) => {
             const g = args[args.length - 1];
             return JSON.stringify([args.length, args[1], args[2], args[3], args[4],
               Object.getPrototypeOf(g) === null, g.a, g.b]);
           })"#,
        r#"[6,"x","y",0,"x-y",true,"x","y"]"#,
    );
    assert_string(
        r#""x-y".replace(/(\w)-(\w)/, (...args) => args.length)"#,
        "5",
    );
    assert_string(r#""a1b2".replaceAll(/(?<d>\d)/g, "($<d>)")"#, "a(1)b(2)");
    assert_string(
        r#"JSON.stringify([..."a1b2".matchAll(/(?<d>\d)/g)].map((m) => m.groups.d))"#,
        r#"["1","2"]"#,
    );
}

/// Without `u`, `Canonicalize` is `toUppercase` but keeps a character that
/// would map from non-ASCII to ASCII (or to more than one unit): `ſ` and
/// the Kelvin sign match neither `s` / `S` nor `k` / `K` (§5.6).
#[test]
fn canonicalize_non_unicode_keeps_non_ascii() {
    assert_string(
        r#"JSON.stringify([
             /\u017f/i.test("s"), /\u017f/i.test("S"),
             /\u212a/i.test("k"), /\u212a/i.test("K"),
             /\u00e5/i.test("\u00c5"),
             /\u03c3/i.test("\u03a3"), /\u03c2/i.test("\u03a3"),
             /\u00df/i.test("SS"),
           ])"#,
        "[false,false,false,false,true,true,true,false]",
    );
}

/// With `u` a surrogate pair is one character for `.`, escapes and the
/// scan, which advances by code point (`AdvanceStringIndex`); without `u`
/// every unit is a character.
#[test]
fn unicode_mode_surrogate_pairs() {
    assert_string(
        r#"const s = "\ud83d\ude00x";
           JSON.stringify([
             /^.$/u.test("\ud83d\ude00"),
             /^.$/.test("\ud83d\ude00"),
             /^..$/.test("\ud83d\ude00"),
             /\ude00/.test("\ud83d\ude00"),
             /\ude00/u.test("\ud83d\ude00"),
             /\u{1F600}/u.exec(s).index,
             /x/gu.exec(s).index,
             /\ud83d/u.test("\ud83d\ude00"),
             /\ude00/gu.exec("\ud83d\ude00"),
           ])"#,
        "[true,false,true,true,false,0,2,false,null]",
    );
}

/// With `u` and `i`, `Canonicalize` is simple case folding: `ſ` folds to
/// `s`, the Kelvin sign to `k`, astral pairs fold, and `\w` / `\b` include
/// U+017F and U+212A (§5.6, §5.7).
#[test]
fn simple_case_folding_unicode() {
    assert_string(
        r#"JSON.stringify([
             /\u017f/iu.test("s"), /\u017f/iu.test("S"),
             /\u212a/iu.test("k"),
             /[a-z]/iu.test("\u212a"),
             /\w/iu.test("\u017f"), /\w/i.test("\u017f"),
             /\b/iu.test("\u017f"), /\b/i.test("\u017f"),
             /\u{10400}/iu.test("\u{10428}"),
             /\u00df/iu.test("\u1e9e"),
           ])"#,
        "[true,true,true,true,true,false,true,false,true,true]",
    );
}

/// `s` lets `.` match line terminators; `m` lets `^` / `$` match at them
/// (LF, CR, U+2028, U+2029); the getters report both flags.
#[test]
fn dotall_and_multiline() {
    assert_string(
        r#"JSON.stringify([
             /^.$/.test("\n"), /^.$/s.test("\n"),
             /^.$/.test("\u2028"), /^.$/s.test("\r"),
             /a.c/s.flags, /a.c/s.dotAll, /a/.dotAll,
             /^b/m.test("a\nb"), /^b/.test("a\nb"),
             /a$/m.test("a\nb"), /a$/.test("a\nb"),
             /^b$/m.exec("a\u2028b\u2029c").index,
             /a/m.multiline, /a/.multiline,
           ])"#,
        r#"[false,true,false,true,"s",true,false,true,false,true,false,2,true,false]"#,
    );
}

/// Quantifier bounds up to `2^53 - 1` parse and saturate: a huge maximum is
/// unbounded, a huge minimum never matches (§3.3).
#[test]
fn quantifier_bound_saturates() {
    assert_string(
        r#"JSON.stringify([
             /a{0,9007199254740991}/.exec("aaa")[0],
             /a{9007199254740991}/.test("a"),
             /a{2,}/.exec("aaaa")[0],
             /a{4294967296}/.test("aaa"),
             /a{1,4294967296}?/.exec("aaa")[0],
           ])"#,
        r#"["aaa",false,"aaaa",false,"a"]"#,
    );
}

/// Past 4 Mi backtrack entries a match throws a catchable `RangeError:
/// Maximum call stack size exceeded`, `lastIndex` untouched, and the program
/// goes on matching (§3.4, Q3).
#[test]
fn backtrack_stack_overflow_is_range_error() {
    assert_string(
        r#"const g = /(?:a|b)*c/g;
           g.lastIndex = 0;
           let r;
           try { g.exec("a".repeat(6000000)); r = "no error"; }
           catch (e) { r = (e instanceof RangeError) + " " + e.message; }
           r + " " + g.lastIndex + " " + /a/.test("a")"#,
        "true Maximum call stack size exceeded 0 true",
    );
}

/// Each evaluation of a literal is a fresh object over its site's cached
/// program (§3.5): distinct identities and `lastIndex`, the shared source,
/// `%RegExp.prototype%`; the cached program survives collection.
#[test]
fn literal_site_compiles_once() {
    assert_string(
        r"const f = () => /a/g;
           const a = f(), b = f();
           a.lastIndex = 3;
           JSON.stringify([a === b, b.lastIndex, a.source === b.source,
             Object.getPrototypeOf(a) === RegExp.prototype, a instanceof RegExp])",
        "[false,0,true,true,true]",
    );
    assert_same_under_gc_stress(
        r#"let n = 0;
           for (let i = 0; i < 200; i++) {
             const m = /b(c)/.exec("abc" + i);
             if (m[1] === "c" && m.input === "abc" + i) n++;
           }
           console.log(n)"#,
        "200\n",
    );
}

/// `RegExp(re)` returns `re` when its `constructor` is `%RegExp%`; `new
/// RegExp(re)` copies `[[OriginalSource]]` (and the flags unless given); a
/// regexp-like object (`@@match`) gives its `source` / `flags`; a subclass
/// gets its own prototype; pattern and flag errors are `SyntaxError`s (§6.2).
#[test]
fn constructor_from_regexp_and_regexp_like() {
    assert_string(
        r#"const re = /ab/gi;
           const out = [];
           out.push(RegExp(re) === re, new RegExp(re) === re);
           out.push(new RegExp(re).flags, new RegExp(re, "m").flags, new RegExp(re).source);
           out.push(RegExp(re, "y") === re);
           const like = { source: "x+", flags: "g", [Symbol.match]: true, constructor: RegExp };
           out.push(RegExp(like) === like);
           const made = new RegExp(like);
           out.push(made.source, made.flags, made.test("axx"));
           out.push(new RegExp("a", undefined).flags, new RegExp(undefined).source);
           out.push(new RegExp("/").source === "\\/");
           class Sub extends RegExp {}
           const s = new Sub("b");
           out.push(s instanceof Sub, s instanceof RegExp, s.test("abc"));
           out.push(Object.getPrototypeOf(RegExp("c")) === RegExp.prototype);
           try { new RegExp("("); } catch (e) { out.push(e.name); }
           try { new RegExp("a", "gg"); } catch (e) { out.push(e.message); }
           JSON.stringify(out)"#,
        r#"[true,false,"gi","m","ab",false,true,"x+","g",true,"","(?:)",true,true,true,true,true,"SyntaxError","Invalid flags supplied to RegExp constructor 'gg'"]"#,
    );
    assert_number("RegExp.length", 2.0);
    assert_bool(
        r#"RegExp.name === "RegExp" && RegExp[Symbol.species] === RegExp"#,
        true,
    );
}

/// On `%RegExp.prototype%` itself `source` is `"(?:)"`, `flags` is `""` and
/// every flag getter is `undefined`; any other non-`RegExp` throws a
/// `TypeError` (the generic `flags` reads any object); there is no
/// `compile` (§6.4, Q4).
#[test]
fn prototype_getters_on_prototype_object() {
    assert_string(
        r#"const P = RegExp.prototype;
           const out = [P.source, P.flags, P.global, P.ignoreCase, P.multiline, P.dotAll,
             P.unicode, P.sticky, P.hasIndices, P.unicodeSets, P.toString(),
             typeof P.exec, typeof P.compile];
           const desc = (k) => Object.getOwnPropertyDescriptor(P, k).get;
           for (const k of ["global", "source", "sticky"]) {
             try { desc(k).call({}); out.push("no"); } catch (e) { out.push(e instanceof TypeError); }
           }
           out.push(desc("flags").call({}));
           out.push(desc("flags").call({ global: 1, sticky: "y", hasIndices: 0 }));
           try { desc("flags").call(1); out.push("no"); } catch (e) { out.push(e instanceof TypeError); }
           try { P.exec.call(P, ""); out.push("no"); } catch (e) { out.push(e instanceof TypeError); }
           try { P.test.call(1, ""); out.push("no"); } catch (e) { out.push(e instanceof TypeError); }
           out.push(/a/gimsuy.flags, String(/a\/b/g), P.toString.call({ source: "x", flags: "y" }));
           JSON.stringify(out)"#,
        r#"["(?:)","",null,null,null,null,null,null,null,null,"/(?:)/","function","undefined",true,true,true,"","gy",true,true,true,"gimsuy","/a\\/b/g","/x/y"]"#,
    );
}

/// `Object.prototype.toString`: an object with `[[RegExpMatcher]]` (a
/// `RegExp` instance, a subclass instance included) has builtin tag
/// `"RegExp"`; `%RegExp.prototype%` is ordinary; a string `@@toStringTag`
/// still wins (ES2025 §20.1.3.6).
#[test]
fn object_to_string_tag() {
    assert_string(
        r#"const ts = Object.prototype.toString;
           class R extends RegExp {}
           const o = /a/;
           Object.defineProperty(o, Symbol.toStringTag, { value: "Custom" });
           JSON.stringify([ts.call(/a/), ts.call(new RegExp("b", "g")),
             ts.call(RegExp.prototype), ts.call(new R("a")), ts.call(o)])"#,
        r#"["[object RegExp]","[object RegExp]","[object Object]","[object RegExp]","[object Custom]"]"#,
    );
}

/// The `%RegExp.prototype%` accessors run on instances even in a program
/// that builds no accessor of its own: `__get` must call the realm getters
/// (`source`, `flags`, each flag getter) rather than hand out the accessor
/// pair (design/regexp.md §6.4).
#[test]
fn prototype_accessors_on_instances() {
    assert_output(
        r#"console.log(/x/gi.flags, /x/gi.global, /x/gi.ignoreCase, /x/gi.source,
             new RegExp("a|b", "y").sticky, RegExp.prototype.source, RegExp.prototype.flags)"#,
        "gi true true x true (?:) \n",
    );
    assert_output(
        r#"for (const f of ["", "g", "i", "m", "s", "u", "y", "gimsuy", "v", "dgimsvy"]) {
             const re = new RegExp("a", f);
             console.log([re.flags, re.global, re.ignoreCase, re.multiline, re.dotAll,
               re.unicode, re.sticky, re.hasIndices, re.unicodeSets].join());
           }"#,
        ",false,false,false,false,false,false,false,false\n\
         g,true,false,false,false,false,false,false,false\n\
         i,false,true,false,false,false,false,false,false\n\
         m,false,false,true,false,false,false,false,false\n\
         s,false,false,false,true,false,false,false,false\n\
         u,false,false,false,false,true,false,false,false\n\
         y,false,false,false,false,false,true,false,false\n\
         gimsuy,true,true,true,true,true,true,false,false\n\
         v,false,false,false,false,false,false,false,true\n\
         dgimsvy,true,true,true,true,false,true,true,true\n",
    );
}

/// `RegExp.prototype.toString` is its own builtin, reached by a call and by
/// `ToPrimitive` (`String(re)`, `+`, a template), and is generic over any
/// object's `source` / `flags` (§6.4).
#[test]
fn to_string_and_to_primitive() {
    assert_output(r#"console.log(/a/ + "")"#, "/a/\n");
    assert_output(
        r#"console.log(String(/x\/y/), /a/ + "", `${/a/g}`,
             RegExp.prototype.toString.call({ source: "a", flags: "b" }) === "/a/b")"#,
        "/x\\/y/ /a/ /a/g true\n",
    );
}

/// The generic `flags` getter reads the flag properties of any object in
/// the spec order `hasIndices global ignoreCase multiline dotAll unicode
/// unicodeSets sticky`, appending each truthy one's letter (§22.2.6.4);
/// a non-object receiver throws.
#[test]
fn flags_getter_generic_order() {
    assert_output(
        r#"const log = [];
           const obj = {
             get sticky() { log.push("y"); return 1; },
             get unicodeSets() { log.push("v"); return "x"; },
             get unicode() { log.push("u"); return 0; },
             get dotAll() { log.push("s"); return ""; },
             get multiline() { log.push("m"); return null; },
             get ignoreCase() { log.push("i"); return undefined; },
             get global() { log.push("g"); return true; },
             get hasIndices() { log.push("d"); return NaN; },
           };
           const get = Object.getOwnPropertyDescriptor(RegExp.prototype, "flags").get;
           console.log(get.call(obj), log.join(""));
           try { get.call(1); console.log("no"); } catch (e) { console.log(e instanceof TypeError); }"#,
        "gvy dgimsuvy\ntrue\n",
    );
}

/// `RegExp.prototype[@@replace]` with a template: `$$`, `$&`, `` $` ``,
/// `$'`, `$n` / `$nn` (the two-digit form only when it names a capture, `$0` / `$00`
/// and out-of-range references literal, an unset capture empty), `$<name>`
/// literal without `groups` and resolved through a user `exec`'s `groups`
/// object; `g` replaces every match, an empty match advancing by a code
/// point under `u`; results before the previous match's end are skipped;
/// the receiver is any object (§22.2.6.11, §22.1.3.19.1). The String path
/// keeps `$n` / `$<` literal.
#[test]
fn replace_substitutions_all_forms() {
    assert_string(
        r#"const r = [];
           r.push("abcde".replace(/c/, "[$$|$&|$`|$']"));
           r.push("abc".replace(/(b)/, "[$1$01$2$0$00]"));
           r.push("abcdefghijklm".replace(/(a)(b)(c)(d)(e)(f)(g)(h)(i)(j)(k)/, "$11|$10|$12"));
           r.push("aaa".replace(/a/g, "-$&-"));
           r.push("abc".replace(/(x)?b/, "[$1]"));
           r.push("abc".replace(/b/, "$<n>"));
           r.push("x".replace(/x/, "$"));
           r.push("abc".replace(/b/, "$'$`"));
           r.push("abc".replace(/x*/g, "-"));
           r.push("abc".replace(/z/, "-"));
           JSON.stringify(r)"#,
        r#"["ab[$|c|ab|de]de","a[bb$2$0$00]c","k|j|a2lm","-a--a--a-","a[]c","a$<n>c","$","acac","-a-b-c-","abc"]"#,
    );
    assert_string(
        r#"const re = /b/;
           re.exec = function () {
             const m = ["b"]; m.index = 1; m.groups = { n: "N", u: undefined }; return m;
           };
           "abc".replace(re, "[$<n>|$<u>|$<missing>|$<n]")"#,
        "a[N|||$<n]c",
    );
    let pair = "const s = String.fromCodePoint(0x1F600);";
    assert_number(&format!(r#"{pair} s.replace(/(?:)/gu, "-").length"#), 4.0);
    assert_number(&format!(r#"{pair} s.replace(/(?:)/g, "-").length"#), 5.0);
    assert_string(
        r#"const re = /x/g; let n = 0;
           re.exec = function () {
             n++;
             if (n === 1) { const m = ["cd"]; m.index = 2; return m; }
             if (n === 2) { const m = ["ab"]; m.index = 0; return m; }
             return null;
           };
           "abcdef".replace(re, "_")"#,
        "ab_ef",
    );
    assert_string(
        r#"const obj = { flags: "", done: false,
             exec() { if (obj.done) return null; obj.done = true; return { 0: "b", length: 1, index: 1 }; } };
           RegExp.prototype[Symbol.replace].call(obj, "abc", "<$&>")"#,
        "a<b>c",
    );
    assert_string(
        r#"const f = RegExp.prototype[Symbol.replace];
           let t; try { f.call(1, "a", "b"); t = "none"; } catch (e) { t = e instanceof TypeError; }
           JSON.stringify([typeof f, f.name, f.length, t])"#,
        r#"["function","[Symbol.replace]",2,true]"#,
    );
    assert_string(r#""a$1b".replace("$1", "[$1|$<x>|$&]")"#, "a[$1|$<x>|$1]b");
}

/// A callable replacer gets `(matched, ...captures, position, S)` (an unset
/// capture `undefined`), plus the `groups` object when the result's
/// `groups` is not `undefined` (here from a user `exec`); its result is
/// `ToString`ed; under `g` it runs once per match. The result's `length`,
/// `0`, `index`, captures and `groups` are read in that order.
#[test]
fn replace_function_receives_groups() {
    assert_string(
        r#"const log = [];
           const out = "xabcx".replace(/a(b)(z)?c/, (...a) => {
             log.push(a.length, a[0], a[1], a[2] === undefined, a[3], a[4]);
             return 7;
           });
           JSON.stringify([out, log])"#,
        r#"["x7x",[5,"abc","b",true,1,"xabcx"]]"#,
    );
    assert_string(
        r#""a1b2".replace(/\d/g, (d, p) => "<" + d + p + ">")"#,
        "a<11>b<23>",
    );
    assert_string(
        r#"const re = /./;
           re.exec = function () { const m = ["b", "c1"]; m.index = 1; m.groups = { g: 1 }; return m; };
           "abc".replace(re, (...a) => JSON.stringify(a))"#,
        r#"a["b","c1",1,"abc",{"g":1}]c"#,
    );
    assert_string(
        r#"const log = [];
           const re = /./;
           re.exec = function () {
             return new Proxy({ length: 2, 0: "b", 1: "c", index: 1, groups: undefined }, {
               get(t, k) { log.push(String(k)); return t[k]; },
             });
           };
           "abc".replace(re, "$1");
           log.join(",")"#,
        "length,0,index,1,groups",
    );
}

/// `RegExp.prototype[@@split]`: captures are spliced in, an empty match
/// splits per unit, an empty string gives `[]` when the splitter matches it
/// and `[S]` otherwise, `limit` is `ToUint32`ed after the splitter is
/// constructed and caps the result. The splitter comes from
/// `SpeciesConstructor(rx, %RegExp%)` called with `(rx, flags + "y")`; a
/// non-object `constructor` or a non-constructor `@@species` throws
/// (§22.2.6.14).
#[test]
fn split_species_and_limit() {
    assert_string(
        r#"JSON.stringify([
             "a,b,,c".split(/,/),
             "a1b22c".split(/(\d)/),
             "abc".split(/(?:)/),
             "".split(/x/),
             "".split(/(?:)/),
             "a,b,c".split(/,/, 2),
             "a,b,c".split(/,/, 0),
             "a1b2c".split(/(\d)/, 2),
             "test".split(/(?:)/, -1),
             "a-b".split(/-/g),
             "axbxc".split(/x/y),
           ])"#,
        r#"[["a","b","","c"],["a","1","b","2","","2","c"],["a","b","c"],[""],[],["a","b"],[],["a","1"],["t","e","s","t"],["a","b"],["a","b","c"]]"#,
    );
    assert_string(
        r#"const log = [];
           const re = /b/m;
           function Sp(rx, flags) { log.push(rx === re, flags); return new RegExp("b", flags); }
           re.constructor = { [Symbol.species]: Sp };
           JSON.stringify(["abcBd".split(re), log])"#,
        r#"[["a","cBd"],[true,"my"]]"#,
    );
    assert_string(
        r#"const order = [];
           const re = /,/;
           const ctor = {};
           Object.defineProperty(ctor, Symbol.species, {
             get() { order.push("species"); return undefined; },
           });
           re.constructor = ctor;
           const parts = "a,b".split(re, { valueOf() { order.push("limit"); return 1; } });
           JSON.stringify([parts, order])"#,
        r#"[["a"],["species","limit"]]"#,
    );
    assert_string(
        r#"const r = [];
           const a = /x/; a.constructor = 1;
           try { "x".split(a); r.push("none"); } catch (e) { r.push(e instanceof TypeError); }
           const b = /x/; b.constructor = { [Symbol.species]: 1 };
           try { "x".split(b); r.push("none"); } catch (e) { r.push(e instanceof TypeError); }
           const c = /x/; c.constructor = { [Symbol.species]: null };
           r.push("axb".split(c).join("|"));
           const f = RegExp.prototype[Symbol.split];
           r.push(typeof f, f.name, f.length);
           JSON.stringify(r)"#,
        r#"[true,true,"a|b","function","[Symbol.split]",2]"#,
    );
}

/// `@@match` with `g` resets `lastIndex`, collects every match's string,
/// and advances `lastIndex` past an empty match by `AdvanceStringIndex` (a
/// code point when `flags` holds `u`); `null` when nothing matches; without
/// `g` it is one `RegExpExec` (§22.2.6.8).
#[test]
fn match_global_advances_on_empty() {
    assert_string(
        r#"const re = /a*/g; re.lastIndex = 3;
           const r = [JSON.stringify(re[Symbol.match]("baab")), re.lastIndex];
           r.push(JSON.stringify(/x*/gu[Symbol.match]("\u{1F600}")));
           r.push(JSON.stringify(/x*/g[Symbol.match]("\u{1F600}")));
           r.push(/z/g[Symbol.match]("abc"));
           const one = /(b)/[Symbol.match]("abc");
           r.push(one[0], one[1], one.index);
           r.push(JSON.stringify("a1b22".match(/\d+/g)));
           JSON.stringify(r)"#,
        r#"["[\"\",\"aa\",\"\",\"\"]",0,"[\"\",\"\"]","[\"\",\"\",\"\"]",null,"b","b",1,"[\"1\",\"22\"]"]"#,
    );
    // The `flags` getter is read once, `lastIndex` set through a strict `Set`.
    assert_string(
        r#"const log = [];
           const re = /a/g;
           Object.defineProperty(re, "flags", { get() { log.push("flags"); return "g"; } });
           re[Symbol.match]("aa");
           log.join()"#,
        "flags",
    );
    assert_bool(
        r#"try { RegExp.prototype[Symbol.match].call(1, "a"); false }
           catch (e) { e instanceof TypeError }"#,
        true,
    );
}

/// `@@matchAll` builds a matcher through `SpeciesConstructor` with the
/// receiver's `flags` and copied `lastIndex`, and returns a `RegExp` String
/// Iterator: `next` yields each match (once without `g`), skips past empty
/// matches, then stays done; a foreign receiver throws (§22.2.6.9,
/// §22.2.9).
#[test]
fn match_all_iterator_protocol() {
    assert_string(
        r#"const re = /a(\d)?/g; re.lastIndex = 1;
           const it = re[Symbol.matchAll]("aa1a");
           const out = [];
           for (const m of it) out.push(m[0] + ":" + m.index + ":" + m[1]);
           out.push(JSON.stringify(it.next()), re.lastIndex);
           const once = /a/[Symbol.matchAll]("aaa");
           out.push(once.next().value.index, once.next().done);
           out.push([.../x*/g[Symbol.matchAll]("ab")].length);
           out.push(Object.prototype.toString.call(it));
           out.push(Object.getPrototypeOf(Object.getPrototypeOf(it)) ===
             Object.getPrototypeOf(Object.getPrototypeOf([][Symbol.iterator]())));
           JSON.stringify(out)"#,
        r#"["a1:1:1","a:3:undefined","{\"done\":true}",1,0,true,3,"[object RegExp String Iterator]",true]"#,
    );
    // The species constructor sees `(R, flags)`; `next` uses the matcher.
    assert_string(
        r#"const log = [];
           const re = /b/g;
           re.constructor = { [Symbol.species]: function (r, f) {
             log.push(r === re, f); return new RegExp("c", "g"); } };
           const it = re[Symbol.matchAll]("bcbc");
           log.push(it.next().value.index);
           JSON.stringify(log)"#,
        r#"[true,"g",1]"#,
    );
    assert_bool(
        r#"const it = /a/[Symbol.matchAll]("a");
           const next = it.next;
           try { next.call(Object.create(it)); false } catch (e) { e instanceof TypeError }"#,
        true,
    );
    // A throwing `exec` completes the iterator.
    assert_string(
        r#"const it = /a/g[Symbol.matchAll]("aaa");
           RegExp.prototype.exec = function () { throw new Error("boom"); };
           let msg; try { it.next(); } catch (e) { msg = e.message; }
           msg + ":" + it.next().done"#,
        "boom:true",
    );
    assert_output(
        r#"console.log(/a/g[Symbol.matchAll]("a"))"#,
        "Object [RegExp String Iterator] {}\n",
    );
}

/// `@@search` saves `lastIndex`, sets it to `0` only when it is not
/// already `SameValue` `+0`, runs `RegExpExec`, restores it only when it
/// changed, and returns the match's `index` or `-1` (§22.2.6.12).
#[test]
fn search_restores_last_index() {
    assert_string(
        r#"const re = /b/g; re.lastIndex = 2;
           const r = [re[Symbol.search]("abcb"), re.lastIndex];
           r.push(/z/[Symbol.search]("abc"));
           const y = /b/y; r.push(y[Symbol.search]("ab"), y.lastIndex);
           r.push("xyb".search(/b/));
           JSON.stringify(r)"#,
        "[1,2,-1,-1,0,2]",
    );
    assert_string(
        r#"const log = [];
           const re = { get lastIndex() { log.push("get"); return -0; },
                        set lastIndex(v) { log.push("set:" + (Object.is(v, -0) ? "-0" : v)); },
                        exec() { log.push("exec"); return { index: 7 }; } };
           const r = RegExp.prototype[Symbol.search].call(re, "s");
           log.push(r);
           log.join()"#,
        "get,set:0,exec,get,7",
    );
}

/// `@@match`, `@@search` and `test` go through `RegExpExec`: a user `exec`
/// (own or inherited) is called with the string, its result used as is.
#[test]
fn user_exec_is_called() {
    assert_string(
        r#"const log = [];
           const re = /x/;
           re.exec = function (s) { log.push("exec:" + s); return { index: 4, 0: "hit" }; };
           log.push(re.test("t"), re[Symbol.search]("s"), re[Symbol.match]("m").index);
           const g = /x/g; let n = 0;
           g.exec = function () { return n++ < 2 ? ["ab"] : null; };
           log.push(JSON.stringify(g[Symbol.match]("q")));
           const it = /x/g[Symbol.matchAll]("q");
           log.push(it.next().done);
           log.join()"#,
        r#"exec:t,exec:s,exec:m,true,4,4,["ab","ab"],true"#,
    );
}

/// A user `exec` returning something other than an object or `null` is a
/// `TypeError` from `RegExpExec`, for `test`, `@@match`, `@@search` and the
/// iterator's `next` alike.
#[test]
fn exec_returning_primitive_throws() {
    assert_string(
        r#"const out = [];
           const re = /a/g;
           re.exec = () => 1;
           for (const f of [() => re.test("a"), () => re[Symbol.match]("a"),
                            () => re[Symbol.search]("a")]) {
             try { f(); out.push("no"); } catch (e) { out.push(e instanceof TypeError); }
           }
           re.exec = () => null;
           out.push(re.test("a"), re[Symbol.match]("a"), re[Symbol.search]("a"));
           JSON.stringify(out)"#,
        "[true,true,true,false,null,-1]",
    );
    // The iterator's matcher is a fresh `RegExp`: patch the inherited `exec`.
    assert_bool(
        r#"const it = /a/g[Symbol.matchAll]("a");
           RegExp.prototype.exec = () => 1;
           try { it.next(); false } catch (e) { e instanceof TypeError }"#,
        true,
    );
}

/// `String.prototype.match` / `matchAll` / `search` with a primitive
/// argument `RegExpCreate` it and `Invoke` the Symbol method on the fresh
/// `RegExp`, so a patched `%RegExp.prototype%` method is called (`"g"` for
/// `matchAll`, `"(?:)"` for `undefined`); `replace` / `split` with a
/// `RegExp` argument go through its `@@replace` / `@@split` (§22.1.3).
#[test]
fn string_methods_dispatch_to_symbol_methods() {
    assert_string(
        r#"const log = [];
           const orig = RegExp.prototype[Symbol.search];
           RegExp.prototype[Symbol.search] = function (s) {
             log.push(this.source + ":" + s + ":" + (this instanceof RegExp)); return 7;
           };
           log.push("x".search("y"), "x".search());
           RegExp.prototype[Symbol.search] = orig;
           log.push("xy".search("y"));
           log.join()"#,
        "y:x:true,(?:):x:true,7,7,1",
    );
    assert_string(
        r#"const log = [];
           const m = RegExp.prototype[Symbol.match], all = RegExp.prototype[Symbol.matchAll];
           RegExp.prototype[Symbol.match] = function (s) { log.push("m:" + this.flags + ":" + s); return 1; };
           RegExp.prototype[Symbol.matchAll] = function (s) { log.push("a:" + this.flags + ":" + s); return 2; };
           log.push("ab".match("a.") + "ab".matchAll("b"));
           RegExp.prototype[Symbol.match] = m; RegExp.prototype[Symbol.matchAll] = all;
           log.join()"#,
        "m::ab,a:g:ab,3",
    );
    // A deleted method makes the `Invoke` throw.
    assert_bool(
        r#"delete RegExp.prototype[Symbol.search];
           try { "x".search("x"); false } catch (e) { e instanceof TypeError }"#,
        true,
    );
    assert_string(
        r#"const log = [];
           const rep = RegExp.prototype[Symbol.replace], spl = RegExp.prototype[Symbol.split];
           RegExp.prototype[Symbol.replace] = function (s, r) { log.push("r:" + this.source); return "R" + s + r; };
           RegExp.prototype[Symbol.split] = function (s, n) { log.push("s:" + this.source); return [s, n]; };
           log.push("ab".replace(/a/, "z"), "ab".replaceAll(/b/g, "z"), "ab".split(/b/, 3).join("|"));
           RegExp.prototype[Symbol.replace] = rep; RegExp.prototype[Symbol.split] = spl;
           log.push("ab".replace(/a/, "z"), "a1b".split(/\d/).join("|"));
           log.join()"#,
        "r:a,r:b,s:b,Rabz,Rabz,ab|3,zb,a|b",
    );
}

/// `match` / `matchAll` / `search` reached through run-time keys, in a
/// program that never names `RegExp` or the methods, run the real engine:
/// the dynamic key opens the `RegExp` gate (design/regexp.md §3.8).
#[test]
fn computed_key_string_methods_run_the_engine() {
    assert_string(
        r#"let m = "m" + "atch", a = m + "All", s = "sea" + "rch";
           const r = "xaya"[m]("a");
           JSON.stringify([r.index, r[0], [..."xaya"[a]("a")].map((x) => x.index),
                           "xaya"[s]("y"), "xa"[s]("a+"), "a.b"[s]("."), "ab"[m]("z")])"#,
        r#"[1,"a",[1,3],2,1,0,null]"#,
    );
}

/// With `d` the result gets `indices` after `groups`: a `[start, end]` pair
/// per capture (`undefined` when unset) with its own `groups` of pairs
/// (null-prototype, the names of `groups`) or `undefined` (§22.2.7.8).
#[test]
fn has_indices_pairs_and_groups() {
    assert_string(
        r#"const m = /a(?<Z>b)?(c)/d.exec("xxacz");
           const ind = m.indices;
           JSON.stringify([ind, Object.keys(m).join(","), Object.keys(ind).join(","),
             Array.isArray(ind), Array.isArray(ind[0]), ind.length,
             Object.getPrototypeOf(ind.groups) === null, "Z" in ind.groups,
             ind.groups.Z === undefined, Object.getOwnPropertyDescriptor(m, "indices").enumerable])"#,
        r#"[[[2,4],null,[3,4]],"0,1,2,index,input,groups,indices","0,1,2,groups",true,true,3,true,true,true,true]"#,
    );
    assert_string(
        r#"const a = /(a)/d.exec("ba"), b = /a/.exec("a");
           JSON.stringify([a.indices, "groups" in a.indices, a.indices.groups === undefined,
             "indices" in b, /(?<n>.)(?<m>.)/d.exec("xyz").indices.groups,
             /(?:(?<a>x)|(?<a>y))/d.exec("y").indices.groups.a,
             /(.)x/du.exec("\u{1F600}x").indices, /(.)x/d.exec("\u{1F600}x").indices,
             /(?<=(b))c/d.exec("abc").indices])"#,
        r#"[[[1,2],[1,2]],true,true,false,{"n":[0,1],"m":[1,2]},[0,1],[[0,3],[0,2]],[[1,3],[1,2]],[[2,3],[1,2]]]"#,
    );
    assert_string(
        r#"JSON.stringify([/a/d.hasIndices, /a/.hasIndices, /a/dgimsy.flags,
             new RegExp("a", "yd").flags, new RegExp("a", "d").hasIndices, String(/a/dg),
             "ab".match(/b/d).indices[0], [..."aXa".matchAll(/a/dg)].map((m) => m.indices[0]),
             /b/dg.exec("abb").indices[0], /(x)?/d.exec("").indices])"#,
        r#"[true,false,"dgimsy","dy",true,"/a/dg",[1,2],[[0,1],[2,3]],[1,2],[[0,0],null]]"#,
    );
}

/// `(?ims-ims:…)` sets and clears `i` (also `m`, `s`) for its group only:
/// literals, classes and backreferences inside it use the group's `i`
/// (simple case folding under `u`), outside it the pattern's.
#[test]
fn modifiers_scope_ignore_case() {
    assert_string(
        r#"JSON.stringify([/(?i:a)b/.test("Ab"), /(?i:a)b/.test("AB"), /a(?-i:b)/i.test("Ab"),
             /a(?-i:b)/i.test("AB"), /(?i:[a-c]+)/.exec("xBcA")[0], /(a)(?i:\1)/.test("aA"),
             /(a)\1/.test("aA"), /(?i:\u017f)/u.test("S"), /\u017f/u.test("S"),
             /(?i:(?-i:a)b)/.test("aB"), /(?i:(?-i:a)b)/.test("AB"), /(?<=(?i:a))b/.test("Ab"),
             new RegExp("(?i:\u00e9)").test("\u00c9"), /(?m:^b)/.test("a\nb"), /^b/.test("a\nb"),
             /(?s:.)/.test("\n"), /(?-s:.)/s.test("\n"), /(?i:\w)/u.test("\u017f"),
             "aAb".replace(/(?i:a)+/, "-"), /(?i-ms:a.)/ms.test("A\n"), String(/(?i:a)/)])"#,
        r#"[true,false,true,false,"BcA",true,false,true,false,true,false,true,true,true,false,true,false,true,"-b",false,"/(?i:a)/"]"#,
    );
}

/// The bits a modifiers group sets end with the group, and backtracking out
/// of it (or a lookaround around it) restores the enclosing bits.
#[test]
fn modifiers_restore_after_group() {
    assert_string(
        r#"JSON.stringify([/(?i:a)a/.test("AA"), /(?i:a)a/.test("Aa"),
             /(?:(?i:a)z|a)b/.test("aB"), /(?:(?i:a)z|a)b/.test("ab"),
             /(?!(?i:a)x)a/.test("A"), /(?!(?i:a)x)a/.test("a"), /(?=(?i:a))a/.test("A"),
             /(?i:a)*b/.test("aAB"), /(?i:a)*b/.test("aAb"), /x(?m:$)|y$/.test("x\ny"),
             /x(?m:$)|y$/.test("y\n"), /(?i:a)|b/.test("B"), /(?-i:a)A/i.test("aa"),
             /(?:(?i:a)|b)+c/.exec("bAbC"), /(?:(?i:a)|b)+c/.exec("bAbc")[0]])"#,
        r#"[false,true,false,true,false,true,false,false,true,true,false,false,true,null,"bAbc"]"#,
    );
}

/// `RegExp.escape(S)` (§22.2.5.1, design/regexp.md §5.12): a leading ASCII
/// letter or decimal digit is `\xHH`; `SyntaxCharacter` and `/` get a
/// backslash; the `ControlEscape` units are `\t \n \v \f \r`; the
/// other punctuators, white space and line terminators are `\xHH` /
/// `\uHHHH` (lowercase hex), lone surrogates `\uHHHH`; everything else
/// (a surrogate pair included) is copied. A non-string throws a
/// `TypeError`; `escape` is a non-enumerable `length` 1 method of
/// `%RegExp%` only.
#[test]
fn escape_only_initial_alphanumeric() {
    assert_string(
        r#"const e = RegExp.escape;
           JSON.stringify([e("a.b*c"), e("foo bar"), e("1a2"), e("_a"), e(""), e("a"),
             e("Z9z")])"#,
        r#"["\\x61\\.b\\*c","\\x66oo\\x20bar","\\x31a2","_a","","\\x61","\\x5a9z"]"#,
    );
}

#[test]
fn escape_all_rules() {
    assert_string(
        r#"const e = RegExp.escape;
           JSON.stringify([e("abc"), e("Zz"), e("9a"), e("_a"), e(".a1"), e("\\B"),
             e("^$\\.*+?()[]{}|/"), e(",-=<>#&!%:;@~'`\""), e("\t\n\v\f\r"),
             e(" \u00a0\u1680\u2000\u200a\u202f\u205f\u3000\ufeff"),
             e("\u2028\u2029"), e("\ud800x\udfff"), e("\udc00\ud800"), e("x-y")])"#,
        r#"["\\x61bc","\\x5az","\\x39a","_a","\\.a1","\\\\B","\\^\\$\\\\\\.\\*\\+\\?\\(\\)\\[\\]\\{\\}\\|\\/","\\x2c\\x2d\\x3d\\x3c\\x3e\\x23\\x26\\x21\\x25\\x3a\\x3b\\x40\\x7e\\x27\\x60\\x22","\\t\\n\\v\\f\\r","\\x20\\xa0\\u1680\\u2000\\u200a\\u202f\\u205f\\u3000\\ufeff","\\u2028\\u2029","\\ud800x\\udfff","\\udc00\\ud800","\\x78\\x2dy"]"#,
    );
    assert_string(
        r#"const e = RegExp.escape;
           JSON.stringify([e("") === "", e("\u00e9\u0100") === "\u00e9\u0100",
             e("\u200b\u0085") === "\u200b\u0085",
             e("\ud83d\ude00.") === "\ud83d\ude00\\.",
             e("a\ud83d\ude00") === "\\x61\ud83d\ude00",
             e("\ud83d\ude00a") === "\ud83d\ude00a",
             e("\ud83d\ud83d\ude00") === "\\ud83d\ud83d\ude00",
             e("\u4f60\u597d") === "\u4f60\u597d"])"#,
        "[true,true,true,true,true,true,true,true]",
    );
    assert_string(
        r#"const r = [1, null, undefined, true, 1n, Symbol(), new String("a"),
             { toString() { throw 0; } }].map((v) => {
             try { RegExp.escape(v); return "no"; } catch (err) { return err instanceof TypeError; }
           });
           try { new RegExp.escape("a"); r.push("no"); } catch (err) { r.push(err instanceof TypeError); }
           const d = Object.getOwnPropertyDescriptor(RegExp, "escape");
           r.push(RegExp.escape.length, RegExp.escape.name, d.writable, d.enumerable,
             d.configurable, "escape" in RegExp.prototype, typeof /a/.escape);
           JSON.stringify(r)"#,
        r#"[true,true,true,true,true,true,true,true,true,1,"escape",true,false,true,false,"undefined"]"#,
    );
}

/// An empty pattern under `g` matches the empty string at every index
/// `0..=length` and then stops: each empty match advances `lastIndex` by
/// `AdvanceStringIndex`, and `RegExpBuiltinExec` at `lastIndex > length`
/// returns `null` — through `RegExpCreate(undefined, "g")`, a `/(?:)/g`
/// literal and `new RegExp("", "g")`. The bare-expression forms (no call
/// with an argument, so `K = 0` and every argument of the Symbol methods
/// goes through the spread argument array) are the ones the string suite
/// evaluates.
#[test]
fn empty_pattern_global_iteration_terminates() {
    assert_number(r#"[..."ab".matchAll()].length"#, 3.0);
    assert_number(r#"[..."ab".matchAll(/(?:)/g)].length"#, 3.0);
    assert_number(r#"[..."ab".matchAll(new RegExp("", "g"))].length"#, 3.0);
    assert_number(r#"[..."".matchAll()].length"#, 1.0);
    assert_string(
        r#"JSON.stringify([..."ab".matchAll()].map((m) => m.index))"#,
        "[0,1,2]",
    );
    assert_string(r#"JSON.stringify("ab".match(/(?:)/g))"#, r#"["","",""]"#);
    assert_string(
        r#"JSON.stringify("ab".match(new RegExp("", "g")))"#,
        r#"["","",""]"#,
    );
    assert_string(r#""ab".replace(/(?:)/g, "-")"#, "-a-b-");
    assert_string(r#""ab".replace(new RegExp("", "g"), "-")"#, "-a-b-");
    assert_string(r#""ab".replaceAll(new RegExp("", "g"), "-")"#, "-a-b-");
    assert_string(r#"JSON.stringify("ab".split(/(?:)/))"#, r#"["a","b"]"#);
    assert_string(
        r#"JSON.stringify("ab".split(new RegExp("")))"#,
        r#"["a","b"]"#,
    );
    assert_number(r#""hello".search()"#, 0.0);
    assert_string(r#""hello".match()[0]"#, "");
    assert_number(
        r#"let n = 0; for (const m of "aa".matchAll("a")) n++; n"#,
        2.0,
    );
    assert_number(
        r#"const re = new RegExp("", "g"); re.lastIndex = 2; re.exec("ab").index + re.lastIndex"#,
        4.0,
    );
    assert_bool(
        r#"const re = new RegExp("", "g"); re.lastIndex = 3; re.exec("ab") === null && re.lastIndex === 0"#,
        true,
    );
    assert_same_under_gc_stress(
        r#"console.log([..."ab".matchAll()].length, "ab".match(new RegExp("", "g")).length,
           "ab".replace(new RegExp("", "g"), "-"), "ab".split(new RegExp("")).length,
           "hello".search(), JSON.stringify("hello".match()[0]))"#,
        "3 3 -a-b- 2 0 \"\"\n",
    );
}

/// The `String` and `RegExp` methods called with no argument, each in a
/// program whose argument-slot count `K` is `0` (no call passes an
/// argument) or `1`: a builtin constructor run by `new` with arguments past
/// `K` (the `@@matchAll` matcher `new C(R, flags)`, the `@@split` splitter
/// `new C(rx, flags + "y")`) reads them through the decoded construct
/// marker, so the matcher keeps `g` (else `[..."ab".matchAll()]` never
/// ended) and the splitter `y`.
#[test]
fn zero_argument_string_regexp_methods() {
    assert_number(r#"[..."ab".matchAll()].length"#, 3.0);
    assert_number(
        r#"let n = 0; for (const m of "ab".matchAll()) { n++; if (n > 5) break } n"#,
        3.0,
    );
    assert_string(
        r#"let m = "ab".match(); m.length + ":" + m[0].length + ":" + m.index"#,
        "1:0:0",
    );
    assert_number(r#""ab".search()"#, 0.0);
    assert_string(r#"let r = "a-b".split(); r.length + ":" + r[0]"#, "1:a-b");
    assert_string(r#""ab".replace()"#, "ab");
    assert_string(r#""ab".replaceAll()"#, "ab");
    assert_bool("/a/.test()", false);
    assert_bool("/n/.test()", true);
    assert_string(
        r#"let m = /u/.exec(); m[0] + ":" + m.index + ":" + m.input"#,
        "u:0:undefined",
    );
    assert_string("RegExp().source", "(?:)");
    assert_number("[.../(?:)/g[Symbol.matchAll]()].length", 10.0);
    assert_number("/n/g[Symbol.match]().length", 2.0);
    assert_number("/f/[Symbol.search]()", 4.0);
    assert_string("/a/[Symbol.replace]()", "undefined");
    assert_string("/e/[Symbol.replace]()", "undundefinedfined");
    assert_number("/a/[Symbol.split]().length", 1.0);
    assert_number("/e/[Symbol.split]().length", 3.0);
    // K = 1: the splitter's flags (with `y`) are the construct's second
    // argument.
    assert_string(r#""a,b,c".split(/,/).join("|")"#, "a|b|c");
    assert_number(r#""ab".replace(/(?:)/g).length"#, 29.0);
}
