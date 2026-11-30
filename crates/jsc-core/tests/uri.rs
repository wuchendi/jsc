//! Integration tests: the global URI functions `encodeURI`,
//! `encodeURIComponent`, `decodeURI` and `decodeURIComponent` (ES2025
//! §19.2.6): round trips over one-byte, BMP and astral input, the unescaped
//! and preserved sets of each function, every `URIError` class, `ToString`
//! of the argument, the property descriptors, and the allocation paths under
//! `gc_stress`.

mod common;
use common::{assert_bool, assert_same_under_gc_stress, assert_string};

/// `err(f)`: the `name` of what `f` throws (`URIError!` when it is not a
/// real `URIError` instance), or `none`; `cc(...)`: a string of code units.
const PRELUDE: &str = "function err(f) {
    try { f(); return 'none'; } catch (e) {
        return e.name === 'URIError' && !(e instanceof URIError) ? 'URIError!' : e.name;
    }
}
const cc = (...u) => String.fromCharCode(...u);
";

/// `src` after the [`PRELUDE`].
fn with_prelude(src: &str) -> String {
    format!("{PRELUDE}{src}")
}

/// UTF-8 percent-encoding of one-byte, BMP and astral characters, with
/// uppercase hex.
#[test]
fn encode_utf8_octets() {
    assert_string(
        &with_prelude(
            "[encodeURIComponent('a b&c=d/' + cc(0xE9)),
              encodeURIComponent(cc(0)), encodeURIComponent(cc(0x7F)),
              encodeURIComponent(cc(0x80)), encodeURIComponent(cc(0xFF)),
              encodeURIComponent(cc(0x7FF)), encodeURIComponent(cc(0x800)),
              encodeURIComponent(cc(0x20AC)), encodeURIComponent(cc(0xFFFF)),
              encodeURIComponent(String.fromCodePoint(0x10000)),
              encodeURIComponent(String.fromCodePoint(0x1F600)),
              encodeURIComponent(String.fromCodePoint(0x10FFFF)),
              encodeURIComponent(cc(0xD800, 0xDC00)),
              encodeURI(''), encodeURIComponent('')].join(' ')",
        ),
        "a%20b%26c%3Dd%2F%C3%A9 %00 %7F %C2%80 %C3%BF %DF%BF %E0%A0%80 %E2%82%AC %EF%BF%BF \
         %F0%90%80%80 %F0%9F%98%80 %F4%8F%BF%BF %F0%90%80%80  ",
    );
}

/// `encodeURIComponent` leaves only `uriUnescaped`; `encodeURI` also leaves
/// `uriReserved` and `#`.
#[test]
fn encode_unescaped_sets() {
    assert_string(
        "const keep = 'ABCXYZabcxyz0189-_.!~*\\'()';
         const reserved = ';/?:@&=+$,#';
         [encodeURIComponent(keep) === keep, encodeURI(keep) === keep,
          encodeURIComponent(reserved), encodeURI(reserved),
          encodeURI('http://x.y/a b?q=1&r=%#f'),
          encodeURIComponent('\"<>[]{}|^`'), encodeURI('\"<>[]{}|^`')].join(' ')",
        "true true %3B%2F%3F%3A%40%26%3D%2B%24%2C%23 ;/?:@&=+$,# \
         http://x.y/a%20b?q=1&r=%25#f %22%3C%3E%5B%5D%7B%7D%7C%5E%60 %22%3C%3E%5B%5D%7B%7D%7C%5E%60",
    );
}

/// The ASCII units outside each unescaped set, counted over 0..128.
#[test]
fn encode_ascii_partition() {
    assert_string(
        "let a = 0, b = 0;
         for (let i = 0; i < 128; i++) {
           const s = String.fromCharCode(i);
           if (encodeURIComponent(s) === s) a++;
           if (encodeURI(s) === s) b++;
         }
         a + ' ' + b",
        "71 82",
    );
}

/// Decoding UTF-8 escapes (either hex case) into one-byte, BMP and astral
/// code units; unescaped input passes through, two-byte input included.
#[test]
fn decode_utf8_octets() {
    assert_string(
        &with_prelude(
            "const units = (s) => [...Array(s.length).keys()].map((i) => s.charCodeAt(i).toString(16)).join(',');
             [decodeURIComponent('%41%20%7e'), units(decodeURIComponent('%C3%A9')),
              units(decodeURIComponent('%c2%80%DF%BF')), units(decodeURIComponent('%e2%82%ac')),
              units(decodeURIComponent('%EF%BF%BF')), units(decodeURIComponent('%F0%9F%98%80')),
              units(decodeURIComponent('%f4%8f%bf%bf')), units(decodeURIComponent(cc(0x100) + '%41')),
              units(decodeURI(cc(0x3B1) + '%C3%A9' + cc(0xD83D, 0xDE00))),
              decodeURI('') === '', decodeURIComponent('abc') === 'abc',
              decodeURIComponent('%25') + decodeURI('%25')].join(' ')",
        ),
        "A ~ e9 80,7ff 20ac ffff d83d,de00 dbff,dfff 100,41 3b1,e9,d83d,de00 true true %%",
    );
}

/// `decodeURI` keeps the escapes of `uriReserved` and `#` as written (hex
/// case included); `decodeURIComponent` decodes them.
#[test]
fn decode_preserved_set() {
    assert_string(
        "const esc = '%3B%2F%3F%3A%40%26%3D%2B%24%2C%23';
         [decodeURI(esc) === esc, decodeURIComponent(esc), decodeURI('%3b%2f%41'),
          decodeURI('%20%22%3C%3E%5B'), decodeURIComponent('%3b%2f%41')].join(' ')",
        "true ;/?:@&=+$,# %3b%2fA  \"<>[ ;/A",
    );
}

/// Encoding a lone surrogate (unpaired high, unpaired low, reversed pair)
/// throws a `URIError` from both encoders.
#[test]
fn encode_lone_surrogates_throw() {
    assert_string(
        &with_prelude(
            "[err(() => encodeURIComponent(cc(0xD800))), err(() => encodeURIComponent(cc(0xDBFF))),
              err(() => encodeURIComponent(cc(0xDC00))), err(() => encodeURIComponent(cc(0xDFFF))),
              err(() => encodeURIComponent(cc(0xD800) + 'a')),
              err(() => encodeURI('a' + cc(0xDC00, 0xD800))),
              err(() => encodeURI(cc(0xD800, 0xD800))),
              err(() => encodeURI(cc(0xD800, 0xDC00))),
              err(() => encodeURIComponent(cc(0xD7FF, 0xE000)))].join(' ')",
        ),
        "URIError URIError URIError URIError URIError URIError URIError none none",
    );
}

/// Every malformed decode throws a `URIError`: a bad or truncated escape, a
/// stray continuation octet, a lead octet of five or more, a truncated
/// sequence, a bad continuation, overlong forms, surrogate code points and
/// past U+10FFFF.
#[test]
fn decode_malformed_throws() {
    assert_string(
        &with_prelude(
            "const bad = ['%', '%4', 'a%', '%zz', '%G0', '%4g', '%' + cc(0x131) + '1',
               '%80', '%BF', '%F8%80%80%80%80', '%FF',
               '%C3', '%C3%', '%C3%A', '%C3A9', '%E2%82', '%F0%9F%98',
               '%C3%41', '%C3%C3', '%E2%82%41', '%C3%zz',
               '%C0%80', '%C1%BF', '%E0%80%80', '%E0%9F%BF', '%F0%80%80%80', '%F0%8F%BF%BF',
               '%ED%A0%80', '%ED%BF%BF', '%F4%90%80%80', '%F7%BF%BF%BF'];
             const r = [];
             for (const s of bad) {
               const a = err(() => decodeURI(s)), b = err(() => decodeURIComponent(s));
               if (a !== 'URIError' || b !== 'URIError') r.push(s + ':' + a + '/' + b);
             }
             [r.length, r.join(' '),
              err(() => decodeURIComponent('%ED%9F%BF')), err(() => decodeURIComponent('%EE%80%80')),
              err(() => decodeURIComponent('%C2%80')), err(() => decodeURIComponent('%F4%8F%BF%BF'))].join('|')",
        ),
        "0||none|none|none|none",
    );
}

/// The argument goes through `ToString`: numbers, `null`, `undefined` (also
/// a missing argument), objects via `ToPrimitive`; a Symbol throws a
/// `TypeError` and a throwing `toString` propagates.
#[test]
fn argument_to_string() {
    assert_string(
        &with_prelude(
            "[encodeURIComponent(12.5), encodeURIComponent(null), encodeURIComponent(),
              decodeURI(undefined), encodeURIComponent({ toString() { return 'a b'; } }),
              encodeURIComponent([1, 2]), decodeURIComponent({ valueOf() { return 1; }, toString() { return '%41'; } }),
              encodeURI(true), err(() => encodeURI(Symbol('x'))), err(() => decodeURIComponent(Symbol())),
              err(() => encodeURIComponent({ toString() { throw new RangeError('x'); } }))].join(' ')",
        ),
        "12.5 null undefined undefined a%20b 1%2C2 A true TypeError TypeError RangeError",
    );
}

/// The four functions are writable, configurable, non-enumerable globals
/// of `length` 1 with their names, and not constructors.
#[test]
fn descriptors_length_name() {
    assert_string(
        &with_prelude(
            "['encodeURI', 'encodeURIComponent', 'decodeURI', 'decodeURIComponent'].map((k) => {
               const d = Object.getOwnPropertyDescriptor(globalThis, k);
               const f = d.value;
               return [k, typeof f, d.writable, d.enumerable, d.configurable, f.length, f.name,
                       Object.prototype.hasOwnProperty.call(f, 'prototype'),
                       err(() => new f('a')), Object.keys(globalThis).includes(k)].join(',');
             }).join(' ')",
        ),
        "encodeURI,function,true,false,true,1,encodeURI,false,TypeError,false \
         encodeURIComponent,function,true,false,true,1,encodeURIComponent,false,TypeError,false \
         decodeURI,function,true,false,true,1,decodeURI,false,TypeError,false \
         decodeURIComponent,function,true,false,true,1,decodeURIComponent,false,TypeError,false",
    );
}

/// A `URIError` thrown by the functions is a real `URIError` instance.
#[test]
fn uri_error_identity() {
    assert_bool(
        "let ok = false;
         try { decodeURIComponent('%'); } catch (e) {
           ok = e instanceof URIError && e instanceof Error && e.constructor === URIError
             && Object.getPrototypeOf(e) === URIError.prototype && typeof e.message === 'string';
         }
         ok",
        true,
    );
}

/// Every Latin-1 unit and a stride over all code points round-trip through
/// both pairs, and the two encoders agree outside the reserved set.
#[test]
fn round_trips() {
    assert_string(
        "let latin = '';
         for (let i = 0; i < 256; i++) latin += String.fromCharCode(i);
         let bad = 0, n = 0;
         for (let cp = 0; cp <= 0x10FFFF; cp += 97) {
           if (cp >= 0xD800 && cp <= 0xDFFF) continue;
           const s = String.fromCodePoint(cp) + 'x' + String.fromCodePoint(cp);
           n++;
           if (decodeURIComponent(encodeURIComponent(s)) !== s) bad++;
           if (decodeURI(encodeURI(s)) !== s) bad++;
           if (cp >= 128 && encodeURI(s) !== encodeURIComponent(s)) bad++;
         }
         [decodeURIComponent(encodeURIComponent(latin)) === latin,
          decodeURI(encodeURI(latin)) === latin,
          encodeURIComponent(latin).length, n, bad].join(' ')",
        "true true 1010 11465 0",
    );
}

/// Long mixed-width strings encode and decode under `gc_stress`.
#[test]
fn uri_allocation_paths_survive_gc_stress() {
    assert_same_under_gc_stress(
        "const unit = 'a' + String.fromCharCode(0xE9, 0x20AC) + String.fromCodePoint(0x1F600) + ' ';
         const out = [];
         for (let i = 0; i < 8; i++) {
           const s = unit.repeat(200 + i);
           const e = encodeURIComponent(s), u = encodeURI(s);
           const ok = decodeURIComponent(e) === s && decodeURI(u) === s && e === u;
           out.push(e.length + (ok ? '' : '!'));
         }
         console.log(out.join(' '));",
        "6200 6231 6262 6293 6324 6355 6386 6417\n",
    );
}

/// `uriAlpha`, `DecimalDigit` and `uriMark` (ES2025 §19.2.6), spelled out
/// here independently of the implementation.
const SPEC_UNESCAPED: &str =
    "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789-_.!~*'()";

/// `uriReserved` and `#`.
const SPEC_RESERVED_HASH: &str = ";/?:@&=+$,#";

/// The concatenated encoding of every ASCII unit when `keep` stays
/// unescaped.
fn expected_encoding(keep: &[&str]) -> String {
    (0u8..128)
        .map(|c| {
            if keep.iter().any(|set| set.as_bytes().contains(&c)) {
                char::from(c).to_string()
            } else {
                format!("%{c:02X}")
            }
        })
        .collect()
}

/// The code units (lowercase hex, comma-joined) of the concatenated decoding
/// of `%XX` for every ASCII unit, with `upper`-case hex digits, when the
/// escapes of `preserve` stay as written.
fn expected_decoding(preserve: &str, upper: bool) -> String {
    let mut units = Vec::new();
    for c in 0u8..128 {
        if preserve.as_bytes().contains(&c) {
            let escape = if upper {
                format!("%{c:02X}")
            } else {
                format!("%{c:02x}")
            };
            units.extend(escape.bytes().map(|b| format!("{b:x}")));
        } else {
            units.push(format!("{c:x}"));
        }
    }
    units.join(",")
}

/// `f(String.fromCharCode(c))` concatenated over every ASCII unit.
fn ascii_encode_src(f: &str) -> String {
    format!("let s = ''; for (let c = 0; c < 128; c++) s += {f}(String.fromCharCode(c)); s")
}

/// The code units of `f` over the concatenated `%XX` escapes of every
/// ASCII unit (hex case `upper`).
fn ascii_decode_src(f: &str, upper: bool) -> String {
    let case = if upper { ".toUpperCase()" } else { "" };
    format!(
        "let e = ''; for (let c = 0; c < 128; c++) e += '%' + c.toString(16).padStart(2, '0'){case};
         const r = {f}(e);
         [...Array(r.length).keys()].map((i) => r.charCodeAt(i).toString(16)).join(',')"
    )
}

/// Every ASCII unit through both encoders, against the spec sets.
#[test]
fn encode_every_ascii_unit() {
    assert_string(
        &ascii_encode_src("encodeURIComponent"),
        &expected_encoding(&[SPEC_UNESCAPED]),
    );
    assert_string(
        &ascii_encode_src("encodeURI"),
        &expected_encoding(&[SPEC_UNESCAPED, SPEC_RESERVED_HASH]),
    );
}

/// The escape of every ASCII unit (either hex case) through both decoders,
/// against the spec sets.
#[test]
fn decode_every_ascii_escape() {
    for upper in [true, false] {
        assert_string(
            &ascii_decode_src("decodeURIComponent", upper),
            &expected_decoding("", upper),
        );
        assert_string(
            &ascii_decode_src("decodeURI", upper),
            &expected_decoding(SPEC_RESERVED_HASH, upper),
        );
    }
}

/// Mixed strings across the low and high mask words.
#[test]
fn mixed_reserved_and_unescaped() {
    assert_string(
        "const e = String.fromCharCode(0xE9), smile = String.fromCodePoint(0x1F600);
         [encodeURIComponent('a b&c/' + e + smile),
          encodeURI('http://x/a b?q=' + e + '#h'),
          decodeURI('%3B%20')].join('|')",
        "a%20b%26c%2F%C3%A9%F0%9F%98%80|http://x/a%20b?q=%C3%A9#h|%3B ",
    );
}
