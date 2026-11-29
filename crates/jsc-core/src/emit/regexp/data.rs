//! The `RegExp` tables as passive data segments (design/regexp.md §3.8).
//!
//! Each group of tables is one passive segment with a loader that, on first
//! use, copies it into a `TYPE_RAW` block, stores the block in a
//! collector-root global and `data.drop`s the segment; `0` leaves the
//! out-of-memory `RangeError` pending. The data section is written after the
//! shake, so the segment of a shaken loader is empty; the segment count
//! never changes. Offsets below are from the block's data (`base +
//! RAW_DATA`). Varints are unsigned LEB128; an *inversion list* is
//! `(gap: varint, len: varint)…` where `gap` runs from the end (exclusive)
//! of the previous range (`0` for the first) to the range's start and `len`
//! is the range's length; a *directory* table starts with `u32 LE` offsets
//! (from the table's start), one per part and then the table's end, so
//! part `i` is `[offset[i], offset[i + 1])`. All of it is generated from
//! Unicode 17.0.0 by `tools/unicode-tables` (design §5.8).
//!
//! | segment | global | loader | content |
//! |---|---|---|---|
//! | 0 | `$__rx_fold` | `__rx_load_fold` | `FOLD`, `ID_START`, `ID_CONTINUE` ([`fold_runs`], [`id_start`], [`id_continue`]) |
//! | 1 | `$__rx_props` | `__rx_load_props` | `[gc, sc, scx, binary, end: u32 LE]` offsets, then `GC`, `SC`, `SCX`, `BINARY` |
//! | 2 | `$__rx_strings` | `__rx_load_strings` | `EMOJI_STRINGS` (a directory) |
//! | 3 | `$__rx_names` | `__rx_load_names` | `NAMES` |
//!
//! # Resolving a name (`NAMES`)
//!
//! Five namespaces back to back, each `[count: u16 LE]` then `count`
//! entries `(len: u8, name: len ASCII bytes, id: u8)` sorted by name bytes
//! (exact, case-sensitive match; a linear scan skips to the next
//! namespace):
//!
//! | # | namespace | id |
//! |---|---|---|
//! | 0 | `General_Category` / `gc`, `Script` / `sc`, `Script_Extensions` / `scx` | `0` gc, `1` sc, `2` scx |
//! | 1 | `General_Category` values and aliases | gc value id (`GC` mask index) |
//! | 2 | `Script` values and aliases (also the `scx` values) | script id (`SC` / `SCX` value) |
//! | 3 | the 53 binary properties and aliases | `0..50` `BINARY` part; `50` `Any`, `51` `ASCII`, `52` `Assigned` (derived, no data) |
//! | 4 | the 7 properties of strings (`v` only) | `0..6` `EMOJI_STRINGS` part; `6` `RGI_Emoji` (the union of parts `0..6`) |
//!
//! `\p{name=value}` looks `name` up in namespace 0 and `value` in 1 (gc)
//! or 2 (sc, scx); a lone `\p{name}` tries namespace 1, then 3, then (under
//! `v`) 4. `__rx_name` is that lookup, shared by `__rx_validate` and the
//! guest parser; the compile-time parser (`crate::regexp`) reads the same
//! table.
//!
//! # Decoding a property's ranges (segment 1)
//!
//! - `GC`: `[count: u8][mask: u32 LE × count]` gives each gc value id its
//!   leaf mask (leaves `0..`, then the groups such as `L`, `LC`); then
//!   `(len: varint, leaf: u8)` runs covering `U+0000..=U+10FFFF`. gc value
//!   `v` is the union of the runs whose `mask[v] >> leaf & 1` is set.
//! - `SC`: `(len: varint, script: u8)` runs covering the code space.
//! - `SCX`: `[sets: varint][(n: u8, script: u8 × n) × sets]` (each set
//!   sorted), then `(gap: varint, len: varint, set: varint)` ranges (gaps as
//!   in an inversion list) whose `Script_Extensions` is the pooled set;
//!   every other code point has `scx = {sc}`. So `scx = X` is the `SC` runs
//!   of `X`, minus every `SCX` range, plus the `SCX` ranges whose set holds
//!   `X`.
//! - `BINARY`: a directory, one inversion list per data-backed property.
//!   `Any` is `U+0000..=U+10FFFF`, `ASCII` `U+0000..=U+007F`, `Assigned`
//!   the complement of `gc = Cn`.
//!
//! # Iterating a property of strings (segment 2)
//!
//! `EMOJI_STRINGS` is a directory of six parts, each `[ranges: varint]`
//! then that many inversion-list pairs (its single code points), then
//! `[strings: varint]` then `(n: u8, cp: varint × n)` strings (`n ≥ 2`),
//! sorted by code points.

use wasm_encoder::{BlockType, Function, Instruction};

use super::super::regexp_data::{
    BINARY, EMOJI_STRINGS, FOLD, GC, ID_CONTINUE, ID_START, NAMES, SC, SCX,
};
use super::super::{
    Helpers, LeafSet, RAW_I32, ROOT_BASE, RX_FOLD_GLOBAL, RX_NAMES_GLOBAL, RX_PROPS_GLOBAL,
    RX_STRINGS_GLOBAL, emit_str_two_byte, helper_builder,
};
use super::{Asm, alloc_raw, m8, m16, unit};

pub(super) use crate::regexp::{
    NS_BINARY, NS_GENERAL_CATEGORY, NS_PROPERTY, NS_SCRIPT, NS_STRINGS,
};

/// The derived binary property `Any` (ids below it are `BINARY` parts).
pub(super) const BINARY_ANY: i32 = 50;
/// The derived binary property `ASCII`.
pub(super) const BINARY_ASCII: i32 = 51;
/// The derived binary property `Assigned`.
pub(super) const BINARY_ASSIGNED: i32 = 52;
/// The `EMOJI_STRINGS` parts; id `6` (`RGI_Emoji`) is their union.
pub(super) const STRING_PARTS: i32 = 6;

/// The gc value id of `Cn` (`Assigned` is its complement).
pub(super) fn gc_unassigned() -> i32 {
    crate::regexp::property_name_id(NS_GENERAL_CATEGORY, "Cn").map_or(0, i32::from)
}

/// Bytes of a fold run `(start: u24, len: u8, delta: i32, stride: u8)`.
pub(super) const FOLD_RECORD: i32 = 9;

/// Bytes of an identifier range `(start: u24, end: u24)`.
const RANGE_RECORD: i32 = 6;

/// The number of fold runs.
pub(super) fn fold_runs() -> i32 {
    i32::try_from(FOLD.len()).unwrap_or(0) / FOLD_RECORD
}

/// The offset of `ID_START` in the loaded block's data, and its range count.
pub(super) fn id_start() -> (i32, i32) {
    let offset = i32::try_from(FOLD.len()).unwrap_or(0);
    (
        offset,
        i32::try_from(ID_START.len()).unwrap_or(0) / RANGE_RECORD,
    )
}

/// The offset of `ID_CONTINUE` in the loaded block's data, and its range
/// count.
pub(super) fn id_continue() -> (i32, i32) {
    let offset = i32::try_from(FOLD.len() + ID_START.len()).unwrap_or(0);
    (
        offset,
        i32::try_from(ID_CONTINUE.len()).unwrap_or(0) / RANGE_RECORD,
    )
}

/// The tables of segment 1, in load order behind their offsets.
const PROPS: [&[u8]; 4] = [GC, SC, SCX, BINARY];

/// The passive segments, in data-section order (the index is the segment's).
#[derive(Clone, Copy)]
pub(super) enum Segment {
    /// `FOLD`, `ID_START`, `ID_CONTINUE`.
    Fold,
    /// The offsets of [`PROPS`], then [`PROPS`].
    Props,
    /// `EMOJI_STRINGS`.
    Strings,
    /// `NAMES`.
    Names,
}

impl Segment {
    /// Every segment, in data-section order.
    pub(super) const ALL: [Self; 4] = [Self::Fold, Self::Props, Self::Strings, Self::Names];

    /// The data-segment index: the passive segments come first.
    fn index(self) -> u32 {
        self as u32
    }

    /// The segment's loader.
    pub(super) fn loader(self, helpers: Helpers<'_>) -> u32 {
        match self {
            Self::Fold => helpers.rx_load_fold(),
            Self::Props => helpers.rx_load_props(),
            Self::Strings => helpers.rx_load_strings(),
            Self::Names => helpers.rx_load_names(),
        }
    }

    /// The global holding the loaded block (`0` = not loaded).
    fn global(self) -> u32 {
        match self {
            Self::Fold => RX_FOLD_GLOBAL,
            Self::Props => RX_PROPS_GLOBAL,
            Self::Strings => RX_STRINGS_GLOBAL,
            Self::Names => RX_NAMES_GLOBAL,
        }
    }

    /// The segment's bytes when its loader is kept.
    pub(super) fn bytes(self) -> Vec<u8> {
        match self {
            Self::Fold => [FOLD, ID_START, ID_CONTINUE].concat(),
            Self::Props => {
                let mut bytes = Vec::new();
                let mut offset = (PROPS.len() + 1) * 4;
                for table in PROPS {
                    bytes.extend_from_slice(&u32::try_from(offset).unwrap_or(0).to_le_bytes());
                    offset += table.len();
                }
                bytes.extend_from_slice(&u32::try_from(offset).unwrap_or(0).to_le_bytes());
                bytes.extend(PROPS.concat());
                bytes
            }
            Self::Strings => EMOJI_STRINGS.to_vec(),
            Self::Names => NAMES.to_vec(),
        }
    }
}

/// `__rx_load_<group>() -> base | 0`: `segment`'s block, loaded into its
/// global on first use; `0` (out of memory) leaves the `RangeError`
/// pending.
pub(super) fn emit_load(helpers: Helpers<'_>, leaves: &LeafSet, segment: Segment) -> Function {
    let mut a = Asm::new(helper_builder(leaves, &[], &[RAW_I32]));
    let block = 0;
    let (global, index) = (segment.global(), segment.index());
    let size = i32::try_from(segment.bytes().len()).unwrap_or(0);
    wasm!(a;
        GlobalGet(global), If(wasm_encoder::BlockType::Empty),
        GlobalGet(global), Return,
        End,
        Block(wasm_encoder::BlockType::Empty),
    );
    let oom = a.label();
    alloc_raw(&mut a, helpers, block, |a| wasm!(a; I32Const(size)), oom);
    wasm!(a;
        LocalGet(block), I32Const(super::RAW_DATA), I32Add, I32Const(0), I32Const(size),
        MemoryInit { mem: 0, data_index: index },
        DataDrop(index),
        LocalGet(block), GlobalSet(global),
        LocalGet(block), Return,
        End,
        I32Const(0),
        End,
    );
    a.finish()
}

/// `__rx_name(src, start, end, space) -> id | -1`: see
/// [`Helpers::rx_name`]. A linear scan: the namespaces before `space` are
/// skipped entry by entry.
pub(super) fn emit_name(leaves: &LeafSet) -> Function {
    let params = [ROOT_BASE, RAW_I32, RAW_I32, RAW_I32];
    let mut a = Asm::new(helper_builder(leaves, &params, &[RAW_I32; 7]));
    let (src, start, end, space) = (0, 1, 2, 3);
    let (width, at, count, len, k, ns, unit_at) = (4, 5, 6, 7, 8, 9, 10);
    emit_str_two_byte(&mut a, src);
    wasm!(a;
        LocalSet(width),
        GlobalGet(RX_NAMES_GLOBAL), I32Const(super::RAW_DATA), I32Add, LocalSet(at),
        Loop(BlockType::Empty),
    );
    let spaces = a.label();
    wasm!(a;
        LocalGet(at), I32Load16U(m16(0)), LocalSet(count),
        LocalGet(at), I32Const(2), I32Add, LocalSet(at),
        Block(BlockType::Empty), Loop(BlockType::Empty),
    );
    let (entries_done, entries) = (a.label() - 1, a.label());
    wasm!(a; LocalGet(count), I32Eqz);
    a.br_if(entries_done);
    wasm!(a;
        LocalGet(at), I32Load8U(m8(0)), LocalSet(len),
        LocalGet(ns), LocalGet(space), I32Eq,
        LocalGet(len), LocalGet(end), LocalGet(start), I32Sub, I32Eq, I32And,
        If(BlockType::Empty),
        I32Const(0), LocalSet(k),
        Block(BlockType::Empty), Loop(BlockType::Empty),
    );
    let (differ, chars) = (a.label() - 1, a.label());
    wasm!(a;
        LocalGet(k), LocalGet(len), I32GeU, If(BlockType::Empty),
        LocalGet(at), LocalGet(len), I32Add, I32Load8U(m8(1)), Return,
        End,
        LocalGet(start), LocalGet(k), I32Add, LocalSet(unit_at),
    );
    unit(&mut a, src, unit_at, width);
    wasm!(a; LocalGet(at), LocalGet(k), I32Add, I32Load8U(m8(1)), I32Ne);
    a.br_if(differ);
    wasm!(a; LocalGet(k), I32Const(1), I32Add, LocalSet(k));
    a.br(chars);
    wasm!(a;
        End, End,
        End,
        LocalGet(at), LocalGet(len), I32Add, I32Const(2), I32Add, LocalSet(at),
        LocalGet(count), I32Const(1), I32Sub, LocalSet(count),
    );
    a.br(entries);
    wasm!(a;
        End, End,
        LocalGet(ns), LocalGet(space), I32GeU, If(BlockType::Empty), I32Const(-1), Return, End,
        LocalGet(ns), I32Const(1), I32Add, LocalSet(ns),
    );
    a.br(spaces);
    wasm!(a; End, Unreachable, End);
    a.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// design §5.8 Q11: every regexp table together stays within 112 KiB.
    #[test]
    fn regexp_tables_within_budget() {
        let tables: [(&str, &[u8]); 9] = [
            ("FOLD", FOLD),
            ("ID_START", ID_START),
            ("ID_CONTINUE", ID_CONTINUE),
            ("GC", GC),
            ("SC", SC),
            ("SCX", SCX),
            ("BINARY", BINARY),
            ("NAMES", NAMES),
            ("EMOJI_STRINGS", EMOJI_STRINGS),
        ];
        let total: usize = tables.iter().map(|(_, bytes)| bytes.len()).sum();
        assert!(
            total <= 112 * 1024,
            "tables total {total} bytes: {tables:?}"
        );
        let segments: usize = Segment::ALL.iter().map(|s| s.bytes().len()).sum();
        assert_eq!(
            segments,
            total + 20,
            "segments hold the tables plus the props offsets"
        );
        assert_eq!(FOLD.len() % 9, 0, "whole fold runs");
        assert!(fold_runs() > 100, "the fold table has its runs");
    }

    /// A reader of the generated tables, as the guest compiler decodes them.
    struct Reader<'a> {
        bytes: &'a [u8],
        at: usize,
    }

    impl<'a> Reader<'a> {
        fn new(bytes: &'a [u8]) -> Self {
            Self { bytes, at: 0 }
        }
        fn done(&self) -> bool {
            self.at >= self.bytes.len()
        }
        fn u8(&mut self) -> u8 {
            self.at += 1;
            self.bytes[self.at - 1]
        }
        fn u16(&mut self) -> u16 {
            u16::from_le_bytes([self.u8(), self.u8()])
        }
        fn u32(&mut self) -> u32 {
            u32::from_le_bytes([self.u8(), self.u8(), self.u8(), self.u8()])
        }
        fn varint(&mut self) -> u32 {
            let (mut value, mut shift) = (0, 0);
            loop {
                let byte = self.u8();
                value |= u32::from(byte & 0x7F) << shift;
                if byte < 0x80 {
                    return value;
                }
                shift += 7;
            }
        }
        /// `n` inversion-list pairs, or all the rest when `None`.
        fn ranges(&mut self, n: Option<u32>) -> Vec<(u32, u32)> {
            let (mut spans, mut next) = (Vec::new(), 0);
            while n.map_or(!self.done(), |n| spans.len() < n as usize) {
                let start = next + self.varint();
                let len = self.varint();
                spans.push((start, start + len - 1));
                next = start + len;
            }
            spans
        }
    }

    /// Part `index` of a directory table.
    fn part(table: &[u8], index: usize) -> &[u8] {
        let mut r = Reader::new(&table[index * 4..]);
        let (start, end) = (r.u32() as usize, r.u32() as usize);
        &table[start..end]
    }

    /// The id of `name` in `NAMES` namespace `space`.
    fn name_id(space: usize, name: &str) -> Option<u8> {
        let mut r = Reader::new(NAMES);
        let mut found = None;
        for at in 0..5 {
            for _ in 0..r.u16() {
                let len = usize::from(r.u8());
                let bytes = &NAMES[r.at..r.at + len];
                r.at += len;
                let id = r.u8();
                if at == space && bytes == name.as_bytes() {
                    found = Some(id);
                }
            }
        }
        assert!(r.done(), "NAMES ends after five namespaces");
        found
    }

    /// The value of `cp` in a run table `(len: varint, value: u8)…`.
    fn run_value(r: &mut Reader<'_>, cp: u32) -> u8 {
        let mut start = 0;
        loop {
            let len = r.varint();
            let value = r.u8();
            if cp < start + len {
                return value;
            }
            start += len;
        }
    }

    fn general_category_has(value: &str, cp: u32) -> bool {
        let id = usize::from(name_id(1, value).expect("gc value"));
        let mut r = Reader::new(GC);
        let count = usize::from(r.u8());
        let masks: Vec<u32> = (0..count).map(|_| r.u32()).collect();
        masks[id] >> run_value(&mut r, cp) & 1 == 1
    }

    fn script_of(cp: u32) -> u8 {
        run_value(&mut Reader::new(SC), cp)
    }

    fn script_extensions_of(cp: u32) -> Vec<u8> {
        let mut r = Reader::new(SCX);
        let pool: Vec<Vec<u8>> = (0..r.varint())
            .map(|_| {
                let n = r.u8();
                (0..n).map(|_| r.u8()).collect()
            })
            .collect();
        let mut next = 0;
        while !r.done() {
            let start = next + r.varint();
            let len = r.varint();
            let set = r.varint() as usize;
            if (start..start + len).contains(&cp) {
                return pool[set].clone();
            }
            next = start + len;
        }
        vec![script_of(cp)]
    }

    fn binary_has(name: &str, cp: u32) -> bool {
        let id = usize::from(name_id(3, name).expect("binary property"));
        let spans = Reader::new(part(BINARY, id)).ranges(None);
        spans.iter().any(|&(lo, hi)| (lo..=hi).contains(&cp))
    }

    /// The single code points and strings of a stored property of strings.
    fn strings_of(name: &str) -> (Vec<(u32, u32)>, Vec<Vec<u32>>) {
        let id = usize::from(name_id(4, name).expect("property of strings"));
        let mut r = Reader::new(part(EMOJI_STRINGS, id));
        let n = r.varint();
        let singles = r.ranges(Some(n));
        let strings = (0..r.varint())
            .map(|_| {
                let n = r.u8();
                (0..n).map(|_| r.varint()).collect()
            })
            .collect();
        assert!(r.done(), "a part ends after its strings");
        (singles, strings)
    }

    #[test]
    fn regexp_tables_decode_to_unicode_data() {
        // NAMES: property names, values, aliases; exact and case-sensitive.
        assert_eq!(name_id(0, "gc"), name_id(0, "General_Category"));
        assert_eq!(name_id(0, "scx"), Some(2));
        assert_eq!(name_id(1, "Lu"), name_id(1, "Uppercase_Letter"));
        assert_eq!(name_id(1, "digit"), name_id(1, "Decimal_Number"));
        assert_eq!(name_id(2, "Greek"), name_id(2, "Grek"));
        assert_eq!(name_id(2, "Qaai"), name_id(2, "Zinh"));
        assert_eq!(name_id(3, "space"), name_id(3, "White_Space"));
        assert_eq!(name_id(3, "WSpace"), None, "not an ECMA-262 alias");
        assert_eq!(name_id(3, "Any"), Some(50));
        assert_eq!(name_id(3, "ASCII"), Some(51));
        assert_eq!(name_id(3, "Assigned"), Some(52));
        assert_eq!(name_id(4, "RGI_Emoji"), Some(6));
        assert_eq!(name_id(1, "lu"), None);
        // GC, including a group mask.
        assert!(general_category_has("Lu", 0x41));
        assert!(!general_category_has("Lu", 0x61));
        assert!(general_category_has("L", 0x61));
        assert!(general_category_has("LC", 0x1C5));
        assert!(general_category_has("Cn", 0x0378));
        assert!(general_category_has("Co", 0x10_FFFD));
        // SC and SCX.
        assert_eq!(Some(script_of(0x3B1)), name_id(2, "Greek"));
        assert_eq!(Some(script_of(0x20)), name_id(2, "Common"));
        assert_eq!(Some(script_of(0x0378)), name_id(2, "Unknown"));
        let deva = name_id(2, "Devanagari").expect("Devanagari");
        let bengali = name_id(2, "Bengali").expect("Bengali");
        let u0951 = script_extensions_of(0x951);
        assert!(
            u0951.contains(&deva) && u0951.contains(&bengali),
            "{u0951:?}"
        );
        assert_eq!(script_extensions_of(0x3B1), vec![script_of(0x3B1)]);
        // BINARY.
        assert!(binary_has("Alphabetic", 0x41));
        assert!(!binary_has("Alpha", 0x30));
        assert!(binary_has("Changes_When_NFKC_Casefolded", 0x41));
        assert!(binary_has("Bidi_M", 0x28));
        assert!(binary_has("Extended_Pictographic", 0x1F600));
        assert!(binary_has("White_Space", 0x3000));
        // EMOJI_STRINGS.
        let (singles, strings) = strings_of("Basic_Emoji");
        assert!(singles.iter().any(|&(lo, hi)| (lo..=hi).contains(&0x231A)));
        assert!(strings.contains(&vec![0xA9, 0xFE0F]));
        let (singles, strings) = strings_of("RGI_Emoji_Flag_Sequence");
        assert_eq!(singles, Vec::new());
        assert!(strings.contains(&vec![0x1F1FA, 0x1F1F8]));
        assert_eq!(strings_of("Emoji_Keycap_Sequence").1.len(), 12);
        assert_eq!(strings_of("RGI_Emoji_Tag_Sequence").1.len(), 3);
        assert!(strings.iter().all(|s| s.len() >= 2));
    }
}
