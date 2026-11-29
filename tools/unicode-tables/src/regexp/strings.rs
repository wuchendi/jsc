//! `EMOJI_STRINGS`, the properties of strings of the `v` flag
//! (design/regexp.md §5.8, ECMA-262 `table-binary-unicode-properties-of-strings`),
//! from the vendored `emoji-sequences.txt` and `emoji-zwj-sequences.txt`,
//! decoded back and compared with the files before it is written.

use std::collections::BTreeSet;

use super::ucd::{Reader, directory, emoji, hex, inversion_list, part, range, records, varint};
use crate::Table;

const EMOJI_SEQUENCES: &str = include_str!("../../data/emoji-sequences.txt");
const EMOJI_ZWJ_SEQUENCES: &str = include_str!("../../data/emoji-zwj-sequences.txt");

/// The properties of strings, in `NAMES` id order. The first six are
/// `EMOJI_STRINGS` parts `0..6`; `RGI_Emoji` (id 6) is their union and
/// carries no data.
pub(super) const STRING_PROPERTIES: [&str; 7] = [
    "Basic_Emoji",
    "Emoji_Keycap_Sequence",
    "RGI_Emoji_Modifier_Sequence",
    "RGI_Emoji_Flag_Sequence",
    "RGI_Emoji_Tag_Sequence",
    "RGI_Emoji_ZWJ_Sequence",
    "RGI_Emoji",
];

/// The stored properties: all but `RGI_Emoji`.
const STORED: usize = 6;

/// One property of strings: its single code points and its strings (each
/// at least two code points).
#[derive(Default, PartialEq)]
struct Property {
    singles: BTreeSet<u32>,
    strings: BTreeSet<Vec<u32>>,
}

/// Every stored property, from both files.
fn properties() -> Result<Vec<Property>, String> {
    let mut properties: Vec<Property> = (0..STORED).map(|_| Property::default()).collect();
    let files = [
        emoji("emoji-sequences.txt", EMOJI_SEQUENCES)?,
        emoji("emoji-zwj-sequences.txt", EMOJI_ZWJ_SEQUENCES)?,
    ];
    for fields in files.into_iter().flat_map(records) {
        let [cps, kind, ..] = fields.as_slice() else {
            return Err(format!("malformed emoji sequence line {fields:?}"));
        };
        let index = STRING_PROPERTIES[..STORED]
            .iter()
            .position(|name| name == kind)
            .ok_or_else(|| format!("unknown emoji sequence type {kind:?}"))?;
        let property = &mut properties[index];
        if cps.contains("..") {
            let (start, end) = range(cps)?;
            property.singles.extend(start..=end);
        } else {
            let string: Vec<u32> = cps.split_whitespace().map(hex).collect::<Result<_, _>>()?;
            match string.as_slice() {
                [] => return Err(format!("empty emoji sequence {fields:?}")),
                [cp] => {
                    property.singles.insert(*cp);
                }
                _ => {
                    property.strings.insert(string);
                }
            }
        }
    }
    if let Some(empty) = properties
        .iter()
        .position(|p| p.singles.is_empty() && p.strings.is_empty())
    {
        return Err(format!("{} has no data", STRING_PROPERTIES[empty]));
    }
    Ok(properties)
}

/// One part: `[ranges: varint][(gap: varint, len: varint) × ranges]
/// [strings: varint][(n: u8, cp: varint × n) × strings]`.
fn encode(property: &Property) -> Result<Vec<u8>, String> {
    let mut spans: Vec<(u32, u32)> = Vec::new();
    for &cp in &property.singles {
        match spans.last_mut() {
            Some((_, end)) if *end + 1 == cp => *end = cp,
            _ => spans.push((cp, cp)),
        }
    }
    let mut out = Vec::new();
    varint(
        &mut out,
        u32::try_from(spans.len()).map_err(|e| e.to_string())?,
    );
    inversion_list(&mut out, &spans);
    varint(
        &mut out,
        u32::try_from(property.strings.len()).map_err(|e| e.to_string())?,
    );
    for string in &property.strings {
        out.push(u8::try_from(string.len()).map_err(|e| e.to_string())?);
        for &cp in string {
            varint(&mut out, cp);
        }
    }
    Ok(out)
}

fn decode(bytes: &[u8]) -> Result<Property, String> {
    let mut reader = Reader::new(bytes);
    let mut property = Property::default();
    let mut next = 0;
    for _ in 0..reader.varint()? {
        let start = next + reader.varint()?;
        let end = start + reader.varint()? - 1;
        property.singles.extend(start..=end);
        next = end + 1;
    }
    for _ in 0..reader.varint()? {
        let n = reader.u8()?;
        let string = (0..n).map(|_| reader.varint()).collect::<Result<_, _>>()?;
        property.strings.insert(string);
    }
    if !reader.done() {
        return Err("trailing EMOJI_STRINGS bytes".into());
    }
    Ok(property)
}

pub(super) fn tables() -> Result<Vec<Table>, String> {
    let properties = properties()?;
    let parts: Vec<Vec<u8>> = properties.iter().map(encode).collect::<Result<_, _>>()?;
    let table = directory(&parts)?;
    for (index, property) in properties.iter().enumerate() {
        if decode(part(&table, index)?)? != *property {
            return Err(format!(
                "EMOJI_STRINGS {} disagrees with the emoji files",
                STRING_PROPERTIES[index]
            ));
        }
    }
    Ok(vec![Table {
        name: "EMOJI_STRINGS",
        doc: "The properties of strings but `RGI_Emoji` (their union): `u32 LE` offsets \
              (one per property, then the end), each property `[ranges: varint]` \
              inversion-list pairs `(gap: varint, len: varint)`, then `[strings: varint]` \
              strings `(n: u8, cp: varint × n)`.",
        bytes: table,
    }])
}
