//! The property tables of `\p{…}` (design/regexp.md §5.8): `GC`, `SC`,
//! `SCX`, `BINARY` and `NAMES`, from the vendored UCD files, each decoded
//! back and compared with the files over every code point before it is
//! written.

use std::collections::{BTreeMap, HashMap};

use super::strings::STRING_PROPERTIES;
use super::ucd::{
    CODE_SPACE, Reader, directory, emoji, inversion_list, part, range, ranges_of, records, ucd,
    varint,
};
use crate::Table;

const DERIVED_GENERAL_CATEGORY: &str = include_str!("../../data/DerivedGeneralCategory.txt");
const SCRIPTS: &str = include_str!("../../data/Scripts.txt");
const SCRIPT_EXTENSIONS: &str = include_str!("../../data/ScriptExtensions.txt");
const PROPERTY_ALIASES: &str = include_str!("../../data/PropertyAliases.txt");
const PROPERTY_VALUE_ALIASES: &str = include_str!("../../data/PropertyValueAliases.txt");
const PROP_LIST: &str = include_str!("../../data/PropList.txt");
const DERIVED_CORE_PROPERTIES: &str = include_str!("../../data/DerivedCoreProperties.txt");
const DERIVED_BINARY_PROPERTIES: &str = include_str!("../../data/DerivedBinaryProperties.txt");
const DERIVED_NORMALIZATION_PROPS: &str = include_str!("../../data/DerivedNormalizationProps.txt");
const EMOJI_DATA: &str = include_str!("../../data/emoji-data.txt");

/// ECMA-262 `table-binary-unicode-properties`: every binary property with
/// its alias (`""` when it has none), in table order. The three derived
/// ones ([`DERIVED`]) carry no data; the others are `BINARY` parts `0..`
/// in this order.
const BINARY_PROPERTIES: [(&str, &str); 53] = [
    ("ASCII", ""),
    ("ASCII_Hex_Digit", "AHex"),
    ("Alphabetic", "Alpha"),
    ("Any", ""),
    ("Assigned", ""),
    ("Bidi_Control", "Bidi_C"),
    ("Bidi_Mirrored", "Bidi_M"),
    ("Case_Ignorable", "CI"),
    ("Cased", ""),
    ("Changes_When_Casefolded", "CWCF"),
    ("Changes_When_Casemapped", "CWCM"),
    ("Changes_When_Lowercased", "CWL"),
    ("Changes_When_NFKC_Casefolded", "CWKCF"),
    ("Changes_When_Titlecased", "CWT"),
    ("Changes_When_Uppercased", "CWU"),
    ("Dash", ""),
    ("Default_Ignorable_Code_Point", "DI"),
    ("Deprecated", "Dep"),
    ("Diacritic", "Dia"),
    ("Emoji", ""),
    ("Emoji_Component", "EComp"),
    ("Emoji_Modifier", "EMod"),
    ("Emoji_Modifier_Base", "EBase"),
    ("Emoji_Presentation", "EPres"),
    ("Extended_Pictographic", "ExtPict"),
    ("Extender", "Ext"),
    ("Grapheme_Base", "Gr_Base"),
    ("Grapheme_Extend", "Gr_Ext"),
    ("Hex_Digit", "Hex"),
    ("IDS_Binary_Operator", "IDSB"),
    ("IDS_Trinary_Operator", "IDST"),
    ("ID_Continue", "IDC"),
    ("ID_Start", "IDS"),
    ("Ideographic", "Ideo"),
    ("Join_Control", "Join_C"),
    ("Logical_Order_Exception", "LOE"),
    ("Lowercase", "Lower"),
    ("Math", ""),
    ("Noncharacter_Code_Point", "NChar"),
    ("Pattern_Syntax", "Pat_Syn"),
    ("Pattern_White_Space", "Pat_WS"),
    ("Quotation_Mark", "QMark"),
    ("Radical", ""),
    ("Regional_Indicator", "RI"),
    ("Sentence_Terminal", "STerm"),
    ("Soft_Dotted", "SD"),
    ("Terminal_Punctuation", "Term"),
    ("Unified_Ideograph", "UIdeo"),
    ("Uppercase", "Upper"),
    ("Variation_Selector", "VS"),
    ("White_Space", "space"),
    ("XID_Continue", "XIDC"),
    ("XID_Start", "XIDS"),
];

/// The derived binary properties, in `NAMES` id order after the data-backed
/// ones: `Any` (every code point), `ASCII` (`U+0000..U+007F`), `Assigned`
/// (`gc ≠ Cn`).
const DERIVED: [&str; 3] = ["Any", "ASCII", "Assigned"];

/// The `NAMES` namespaces, in table order.
const NAMESPACES: usize = 5;

/// ECMA-262 `table-nonbinary-unicode-properties`: the property names of
/// `\p{name=value}` and their `NAMES` ids (`0` `General_Category`, `1`
/// `Script`, `2` `Script_Extensions`).
const PROPERTY_NAMES: [(&str, u8); 6] = [
    ("General_Category", 0),
    ("gc", 0),
    ("Script", 1),
    ("sc", 1),
    ("Script_Extensions", 2),
    ("scx", 2),
];

/// A property value: its names (short first) and, for a `gc` group, its
/// member short names.
struct Value {
    names: Vec<&'static str>,
    members: Vec<&'static str>,
}

/// The values of property `prop` (`gc`, `sc`) in `PropertyValueAliases.txt`
/// order.
fn values(prop: &str) -> Result<Vec<Value>, String> {
    let text = ucd("PropertyValueAliases.txt", PROPERTY_VALUE_ALIASES)?;
    let mut values = Vec::new();
    for line in text.lines() {
        let (data, comment) = line.split_once('#').unwrap_or((line, ""));
        let fields: Vec<&str> = data.split(';').map(str::trim).collect();
        if fields.first() != Some(&prop) || fields.len() < 3 {
            continue;
        }
        let mut names: Vec<&str> = Vec::new();
        for &name in &fields[1..] {
            if !names.contains(&name) {
                names.push(name);
            }
        }
        let members = if prop == "gc" && comment.contains('|') {
            comment.split('|').map(str::trim).collect()
        } else {
            Vec::new()
        };
        values.push(Value { names, members });
    }
    if values.is_empty() {
        return Err(format!("no `{prop}` values in PropertyValueAliases.txt"));
    }
    Ok(values)
}

/// The id of every name of `values`.
fn ids(values: &[Value]) -> Result<HashMap<&'static str, u8>, String> {
    let mut ids = HashMap::new();
    for (id, value) in values.iter().enumerate() {
        let id = u8::try_from(id).map_err(|_| "more than 256 values".to_string())?;
        for &name in &value.names {
            if ids.insert(name, id).is_some_and(|old| old != id) {
                return Err(format!("value name {name:?} is ambiguous"));
            }
        }
    }
    Ok(ids)
}

/// `General_Category`: the values (leaves first, then the groups) and
/// every code point's leaf.
struct Gc {
    values: Vec<Value>,
    leaves: usize,
    of: Vec<u8>,
}

fn general_category() -> Result<Gc, String> {
    let (leaves, groups): (Vec<Value>, Vec<Value>) = values("gc")?
        .into_iter()
        .partition(|value| value.members.is_empty());
    if leaves.len() > 32 {
        return Err("more than 32 General_Category leaves".into());
    }
    let leaf_ids = ids(&leaves)?;
    let unassigned = *leaf_ids.get("Cn").ok_or("no gc=Cn")?;
    let mut of = vec![unassigned; CODE_SPACE];
    for fields in records(ucd("DerivedGeneralCategory.txt", DERIVED_GENERAL_CATEGORY)?) {
        let [cps, gc] = fields.as_slice() else {
            return Err(format!("malformed DerivedGeneralCategory line {fields:?}"));
        };
        let (start, end) = range(cps)?;
        let id = *leaf_ids
            .get(gc)
            .ok_or_else(|| format!("unknown gc {gc:?}"))?;
        of[start as usize..=end as usize].fill(id);
    }
    let count = leaves.len();
    let mut values = leaves;
    values.extend(groups);
    Ok(Gc {
        values,
        leaves: count,
        of,
    })
}

impl Gc {
    /// The leaf mask of every value.
    fn masks(&self) -> Result<Vec<u32>, String> {
        let leaf_ids = ids(&self.values[..self.leaves])?;
        self.values
            .iter()
            .enumerate()
            .map(|(id, value)| {
                if id < self.leaves {
                    return Ok(1 << id);
                }
                value.members.iter().try_fold(0, |mask, member| {
                    let leaf = leaf_ids
                        .get(member)
                        .ok_or_else(|| format!("gc group member {member:?} is not a leaf"))?;
                    Ok(mask | 1 << leaf)
                })
            })
            .collect()
    }
}

/// Append the runs `(len: varint, value: u8)…` of `of` over the code space.
fn runs(out: &mut Vec<u8>, of: &[u8]) -> Result<(), String> {
    let mut start = 0;
    while start < of.len() {
        let len = of[start..].iter().take_while(|&&v| v == of[start]).count();
        varint(out, u32::try_from(len).map_err(|e| e.to_string())?);
        out.push(of[start]);
        start += len;
    }
    Ok(())
}

/// Decode the runs of [`runs`] filling `reader`.
fn decode_runs(reader: &mut Reader<'_>) -> Result<Vec<u8>, String> {
    let mut of = Vec::with_capacity(CODE_SPACE);
    while !reader.done() {
        let len = reader.varint()? as usize;
        let value = reader.u8()?;
        of.extend(std::iter::repeat_n(value, len));
    }
    Ok(of)
}

/// `GC`: `[count: u8][mask: u32 LE × count][(len: varint, gc: u8)…]`.
fn gc_table(gc: &Gc) -> Result<Vec<u8>, String> {
    let masks = gc.masks()?;
    let mut out = vec![u8::try_from(masks.len()).map_err(|e| e.to_string())?];
    for mask in &masks {
        out.extend_from_slice(&mask.to_le_bytes());
    }
    runs(&mut out, &gc.of)?;
    let mut reader = Reader::new(&out);
    let count = usize::from(reader.u8()?);
    for &mask in &masks[..count] {
        if reader.u32()? != mask {
            return Err("GC masks disagree".into());
        }
    }
    if decode_runs(&mut reader)? != gc.of {
        return Err("GC runs disagree with DerivedGeneralCategory.txt".into());
    }
    Ok(out)
}

/// `Script`: the values and every code point's script.
struct Sc {
    values: Vec<Value>,
    ids: HashMap<&'static str, u8>,
    of: Vec<u8>,
}

fn script() -> Result<Sc, String> {
    let values = values("sc")?;
    let ids = ids(&values)?;
    let unknown = *ids.get("Zzzz").ok_or("no sc=Zzzz")?;
    let mut of = vec![unknown; CODE_SPACE];
    for fields in records(ucd("Scripts.txt", SCRIPTS)?) {
        let [cps, sc] = fields.as_slice() else {
            return Err(format!("malformed Scripts line {fields:?}"));
        };
        let (start, end) = range(cps)?;
        let id = *ids
            .get(sc)
            .ok_or_else(|| format!("unknown script {sc:?}"))?;
        of[start as usize..=end as usize].fill(id);
    }
    Ok(Sc { values, ids, of })
}

/// `SC`: `(len: varint, sc: u8)…` over the code space.
fn sc_table(sc: &Sc) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    runs(&mut out, &sc.of)?;
    if decode_runs(&mut Reader::new(&out))? != sc.of {
        return Err("SC runs disagree with Scripts.txt".into());
    }
    Ok(out)
}

/// The explicit `Script_Extensions` of `ScriptExtensions.txt`: code point →
/// sorted script ids.
fn script_extensions(sc: &Sc) -> Result<BTreeMap<u32, Vec<u8>>, String> {
    let mut scx = BTreeMap::new();
    for fields in records(ucd("ScriptExtensions.txt", SCRIPT_EXTENSIONS)?) {
        let [cps, scripts] = fields.as_slice() else {
            return Err(format!("malformed ScriptExtensions line {fields:?}"));
        };
        let mut set: Vec<u8> = scripts
            .split_whitespace()
            .map(|name| {
                sc.ids
                    .get(name)
                    .copied()
                    .ok_or_else(|| format!("unknown script {name:?}"))
            })
            .collect::<Result<_, _>>()?;
        set.sort_unstable();
        set.dedup();
        let (start, end) = range(cps)?;
        for cp in start..=end {
            if scx.insert(cp, set.clone()).is_some() {
                return Err(format!("U+{cp:04X} listed twice in ScriptExtensions.txt"));
            }
        }
    }
    Ok(scx)
}

/// `SCX`: `[sets: varint][(n: u8, sc: u8 × n) × sets][(gap: varint, len:
/// varint, set: varint)…]`. Each range (gaps as in an inversion list)
/// overrides `scx = {sc}` with a pooled set.
fn scx_table(sc: &Sc) -> Result<Vec<u8>, String> {
    let scx = script_extensions(sc)?;
    let mut pool: Vec<&Vec<u8>> = Vec::new();
    let mut spans: Vec<(u32, u32, usize)> = Vec::new();
    for (&cp, set) in &scx {
        let id = if let Some(id) = pool.iter().position(|&known| known == set) {
            id
        } else {
            pool.push(set);
            pool.len() - 1
        };
        match spans.last_mut() {
            Some((_, end, last)) if *end + 1 == cp && *last == id => *end = cp,
            _ => spans.push((cp, cp, id)),
        }
    }
    let mut out = Vec::new();
    varint(
        &mut out,
        u32::try_from(pool.len()).map_err(|e| e.to_string())?,
    );
    for set in &pool {
        out.push(u8::try_from(set.len()).map_err(|e| e.to_string())?);
        out.extend_from_slice(set);
    }
    let mut next = 0;
    for &(start, end, id) in &spans {
        varint(&mut out, start - next);
        varint(&mut out, end - start + 1);
        varint(&mut out, u32::try_from(id).map_err(|e| e.to_string())?);
        next = end + 1;
    }
    if decode_scx(&out)? != scx {
        return Err("SCX disagrees with ScriptExtensions.txt".into());
    }
    Ok(out)
}

fn decode_scx(table: &[u8]) -> Result<BTreeMap<u32, Vec<u8>>, String> {
    let mut reader = Reader::new(table);
    let mut pool = Vec::new();
    for _ in 0..reader.varint()? {
        let n = reader.u8()?;
        pool.push(
            (0..n)
                .map(|_| reader.u8())
                .collect::<Result<Vec<u8>, _>>()?,
        );
    }
    let mut scx = BTreeMap::new();
    let mut next = 0;
    while !reader.done() {
        let start = next + reader.varint()?;
        let end = start + reader.varint()? - 1;
        let set = pool.get(reader.varint()? as usize).ok_or("bad SCX set")?;
        for cp in start..=end {
            scx.insert(cp, set.clone());
        }
        next = end + 1;
    }
    Ok(scx)
}

/// The code points of every data-backed binary property, from the UCD and
/// emoji files: two-field lines only (`range ; Property`).
fn binary_sets() -> Result<HashMap<&'static str, Vec<bool>>, String> {
    let files = [
        ucd("PropList.txt", PROP_LIST)?,
        ucd("DerivedCoreProperties.txt", DERIVED_CORE_PROPERTIES)?,
        ucd("DerivedBinaryProperties.txt", DERIVED_BINARY_PROPERTIES)?,
        ucd("DerivedNormalizationProps.txt", DERIVED_NORMALIZATION_PROPS)?,
        emoji("emoji-data.txt", EMOJI_DATA)?,
    ];
    let wanted: Vec<&str> = BINARY_PROPERTIES
        .iter()
        .map(|&(name, _)| name)
        .filter(|name| !DERIVED.contains(name))
        .collect();
    let mut sets: HashMap<&str, Vec<bool>> = HashMap::new();
    for text in files {
        for fields in records(text) {
            let [cps, name] = fields.as_slice() else {
                continue;
            };
            let Some(&name) = wanted.iter().find(|&&wanted| wanted == *name) else {
                continue;
            };
            let (start, end) = range(cps)?;
            sets.entry(name).or_insert_with(|| vec![false; CODE_SPACE])
                [start as usize..=end as usize]
                .fill(true);
        }
    }
    if let Some(missing) = wanted.iter().find(|name| !sets.contains_key(*name)) {
        return Err(format!("binary property {missing} has no data"));
    }
    Ok(sets)
}

/// `BINARY`: a directory of the data-backed properties (in
/// [`BINARY_PROPERTIES`] order), each an inversion list.
fn binary_table() -> Result<Vec<u8>, String> {
    let sets = binary_sets()?;
    let mut parts = Vec::new();
    let names: Vec<&str> = BINARY_PROPERTIES
        .iter()
        .map(|&(name, _)| name)
        .filter(|name| !DERIVED.contains(name))
        .collect();
    for name in &names {
        let set = &sets[name];
        let mut bytes = Vec::new();
        inversion_list(&mut bytes, &ranges_of(|cp| set[cp as usize]));
        parts.push(bytes);
    }
    let table = directory(&parts)?;
    for (index, name) in names.iter().enumerate() {
        let decoded = Reader::new(part(&table, index)?).inversion_list()?;
        let mut set = vec![false; CODE_SPACE];
        for (start, end) in decoded {
            set[start as usize..=end as usize].fill(true);
        }
        if set != sets[name] {
            return Err(format!("BINARY {name} disagrees with the data files"));
        }
    }
    Ok(table)
}

/// Check that every binary property name and alias is a name of its
/// `PropertyAliases.txt` line (the derived ones are ECMA-262's own).
fn check_aliases() -> Result<(), String> {
    let lines: Vec<Vec<&str>> = records(ucd("PropertyAliases.txt", PROPERTY_ALIASES)?).collect();
    for &(name, alias) in &BINARY_PROPERTIES {
        if DERIVED.contains(&name) {
            continue;
        }
        let line = lines
            .iter()
            .find(|fields| fields.get(1) == Some(&name))
            .ok_or_else(|| format!("{name} is not in PropertyAliases.txt"))?;
        if !alias.is_empty() && !line.contains(&alias) {
            return Err(format!("{alias} is not an alias of {name}"));
        }
    }
    Ok(())
}

/// Append one `NAMES` namespace: `[count: u16 LE][(len: u8, name, id: u8)…]`
/// sorted by name bytes.
fn namespace(out: &mut Vec<u8>, entries: &BTreeMap<&str, u8>) -> Result<(), String> {
    let count = u16::try_from(entries.len()).map_err(|e| e.to_string())?;
    out.extend_from_slice(&count.to_le_bytes());
    for (name, &id) in entries {
        out.push(u8::try_from(name.len()).map_err(|e| e.to_string())?);
        out.extend_from_slice(name.as_bytes());
        out.push(id);
    }
    Ok(())
}

/// Insert `name → id`, rejecting a clash.
fn insert<'a>(entries: &mut BTreeMap<&'a str, u8>, name: &'a str, id: u8) -> Result<(), String> {
    match entries.insert(name, id) {
        Some(old) if old != id => Err(format!("name {name:?} is ambiguous")),
        _ => Ok(()),
    }
}

/// `NAMES`: five namespaces — property names, `gc` values, `sc` values,
/// binary properties, properties of strings.
fn names_table(gc: &Gc, sc: &Sc) -> Result<Vec<u8>, String> {
    let mut spaces: [BTreeMap<&str, u8>; NAMESPACES] = Default::default();
    for &(name, id) in &PROPERTY_NAMES {
        insert(&mut spaces[0], name, id)?;
    }
    for (space, values) in [(1, &gc.values), (2, &sc.values)] {
        for (id, value) in values.iter().enumerate() {
            let id = u8::try_from(id).map_err(|e| e.to_string())?;
            for &name in &value.names {
                insert(&mut spaces[space], name, id)?;
            }
        }
    }
    let data = BINARY_PROPERTIES
        .iter()
        .filter(|(name, _)| !DERIVED.contains(name));
    let derived = DERIVED
        .iter()
        .map(|name| BINARY_PROPERTIES.iter().find(|(known, _)| known == name));
    for (id, entry) in data.map(Some).chain(derived).enumerate() {
        let &(name, alias) = entry.ok_or("derived property missing")?;
        let id = u8::try_from(id).map_err(|e| e.to_string())?;
        insert(&mut spaces[3], name, id)?;
        if !alias.is_empty() {
            insert(&mut spaces[3], alias, id)?;
        }
    }
    for (id, &name) in STRING_PROPERTIES.iter().enumerate() {
        insert(
            &mut spaces[4],
            name,
            u8::try_from(id).map_err(|e| e.to_string())?,
        )?;
    }
    let mut out = Vec::new();
    for entries in &spaces {
        namespace(&mut out, entries)?;
    }
    Ok(out)
}

/// The property tables, in segment order.
pub(super) fn tables() -> Result<Vec<Table>, String> {
    check_aliases()?;
    let gc = general_category()?;
    let sc = script()?;
    Ok(vec![
        Table {
            name: "GC",
            doc: "`General_Category`: `[count: u8][mask: u32 LE × count]` (value id → \
                  leaf mask; leaves first), then `(len: varint, leaf: u8)` runs over \
                  `U+0000..=U+10FFFF`.",
            bytes: gc_table(&gc)?,
        },
        Table {
            name: "SC",
            doc: "`Script`: `(len: varint, sc: u8)` runs over `U+0000..=U+10FFFF`.",
            bytes: sc_table(&sc)?,
        },
        Table {
            name: "SCX",
            doc: "`Script_Extensions` overrides: `[sets: varint][(n: u8, sc: u8 × n)…]`, \
                  then `(gap: varint, len: varint, set: varint)` ranges; elsewhere \
                  `scx = {sc}`.",
            bytes: scx_table(&sc)?,
        },
        Table {
            name: "BINARY",
            doc: "The data-backed binary properties: `u32 LE` offsets (one per property, \
                  then the end), each property an inversion list `(gap: varint, len: \
                  varint)…`.",
            bytes: binary_table()?,
        },
        Table {
            name: "NAMES",
            doc: "Property names, `gc` values, `sc` values, binary properties, properties \
                  of strings: each `[count: u16 LE][(len: u8, name, id: u8)…]`, sorted.",
            bytes: names_table(&gc, &sc)?,
        },
    ])
}
