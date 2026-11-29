//! The Rust regular expression parser (design/regexp.md §3.1, §3.6, §4): the
//! full ES2025 pattern grammar of §22.2.1 with Annex B off, every early error
//! of §22.2.1.1 and the flag rules, in non-unicode, `u` and `v` modes. It
//! validates regex literals at compile time (`codegen/early.rs`); the guest
//! parser in `emit/regexp/` implements the same grammar for `new RegExp`, and
//! both take their reasons from the one table in [`syntax`].
//!
//! Each grammar production is one function named after it. `Disjunction`,
//! `Alternative`, `Term` and the group forms of `Atom` are the iterative driver
//! [`Parser::parse_pattern`], and the nested classes of `v` mode are the
//! iterative [`Parser::parse_class_set_expression`]: both keep an explicit
//! stack, so pattern nesting never recurses on the compiler's stack.
//!
//! Property names and values resolve through the generated `NAMES` table
//! (`emit/regexp_data.rs`, layout in `emit/regexp/data.rs`), the same table
//! the guest engine reads, so both parsers accept exactly the same names.

pub mod syntax;
#[cfg(test)]
mod tests;

use std::cmp::Ordering;
use std::collections::HashMap;

use swc_ecma_ast::Ident;

pub use syntax::SyntaxIssue;

/// `d` (`hasIndices`).
pub const FLAG_D: u8 = 1;
/// `g` (`global`).
pub const FLAG_G: u8 = 2;
/// `i` (`ignoreCase`).
pub const FLAG_I: u8 = 4;
/// `m` (`multiline`).
pub const FLAG_M: u8 = 8;
/// `s` (`dotAll`).
pub const FLAG_S: u8 = 16;
/// `u` (`unicode`).
pub const FLAG_U: u8 = 32;
/// `v` (`unicodeSets`).
pub const FLAG_V: u8 = 64;
/// `y` (`sticky`).
pub const FLAG_Y: u8 = 128;

/// What a valid pattern tells its compiler.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PatternInfo {
    /// The flag bits (`FLAG_*`).
    pub flags: u8,
    /// The number of capturing groups (the whole match not counted).
    pub captures: u32,
    /// Whether the pattern has a `\p` / `\P` escape or the `v` flag: only
    /// then can compiling it read the property tables (design/regexp.md
    /// §3.8; DESIGN.md §6.4).
    pub uses_properties_or_v: bool,
}

/// `NAMES` namespace: `General_Category`, `Script`, `Script_Extensions` and
/// their aliases (`0` gc, `1` sc, `2` scx).
pub(crate) const NS_PROPERTY: usize = 0;
/// `NAMES` namespace: `General_Category` values and aliases.
pub(crate) const NS_GENERAL_CATEGORY: usize = 1;
/// `NAMES` namespace: `Script` values and aliases.
pub(crate) const NS_SCRIPT: usize = 2;
/// `NAMES` namespace: the binary properties and aliases.
pub(crate) const NS_BINARY: usize = 3;
/// `NAMES` namespace: the properties of strings (`v` mode only).
pub(crate) const NS_STRINGS: usize = 4;

/// The id of `name` in namespace `space` of the generated `NAMES` table:
/// five namespaces back to back, each `[count: u16 LE]` then `count`
/// entries `(len: u8, name bytes, id: u8)` (exact, case-sensitive).
pub(crate) fn property_name_id(space: usize, name: &str) -> Option<u8> {
    let names = crate::emit::regexp_data::NAMES;
    let mut at = 0;
    for current in 0..=space {
        let count = u16::from_le_bytes([*names.get(at)?, *names.get(at + 1)?]);
        at += 2;
        for _ in 0..count {
            let len = usize::from(*names.get(at)?);
            let bytes = names.get(at + 1..at + 1 + len)?;
            let id = *names.get(at + 1 + len)?;
            if current == space && bytes == name.as_bytes() {
                return Some(id);
            }
            at += len + 2;
        }
    }
    None
}

/// Parse `flags` into flag bits (§4.3).
pub fn parse_flags(flags: &str) -> Result<u8, SyntaxIssue> {
    let mut bits = 0u8;
    for c in flags.chars() {
        let bit = match c {
            'd' => FLAG_D,
            'g' => FLAG_G,
            'i' => FLAG_I,
            'm' => FLAG_M,
            's' => FLAG_S,
            'u' => FLAG_U,
            'v' => FLAG_V,
            'y' => FLAG_Y,
            _ => return Err(SyntaxIssue::InvalidFlags),
        };
        if bits & bit != 0 {
            return Err(SyntaxIssue::InvalidFlags);
        }
        bits |= bit;
    }
    if bits & FLAG_U != 0 && bits & FLAG_V != 0 {
        return Err(SyntaxIssue::InvalidFlags);
    }
    Ok(bits)
}

/// `ParsePattern` (§22.2.3.4) of `pattern` with `flags`. `pattern` holds code
/// points or UTF-16 code units (either form, mixed): in `u` / `v` mode a lead
/// and trail surrogate combine, otherwise a code point above U+FFFF is split
/// into its two units, so the parser reads exactly the characters the spec
/// assigns to the mode.
pub fn parse(pattern: &[u32], flags: &str) -> Result<PatternInfo, SyntaxIssue> {
    let bits = parse_flags(flags)?;
    let unicode = bits & (FLAG_U | FLAG_V) != 0;
    let mut parser = Parser::new(normalize(pattern, unicode), unicode, bits & FLAG_V != 0);
    parser.parse_pattern()?;
    Ok(PatternInfo {
        flags: bits,
        captures: parser.captures,
        uses_properties_or_v: parser.properties || bits & FLAG_V != 0,
    })
}

/// The characters of `pattern` for the mode (see [`parse`]).
fn normalize(pattern: &[u32], unicode: bool) -> Vec<u32> {
    let mut out = Vec::with_capacity(pattern.len());
    let mut i = 0;
    while i < pattern.len() {
        let c = pattern[i];
        i += 1;
        if unicode {
            if is_lead(c)
                && let Some(&next) = pattern.get(i)
                && is_trail(next)
            {
                out.push(combine(c, next));
                i += 1;
            } else {
                out.push(c);
            }
        } else if c > 0xFFFF {
            let v = c - 0x1_0000;
            out.push(0xD800 + (v >> 10));
            out.push(0xDC00 + (v & 0x3FF));
        } else {
            out.push(c);
        }
    }
    out
}

const fn is_lead(c: u32) -> bool {
    matches!(c, 0xD800..=0xDBFF)
}

const fn is_trail(c: u32) -> bool {
    matches!(c, 0xDC00..=0xDFFF)
}

const fn combine(lead: u32, trail: u32) -> u32 {
    0x1_0000 + ((lead - 0xD800) << 10) + (trail - 0xDC00)
}

/// `SyntaxCharacter`.
fn is_syntax_character(c: u32) -> bool {
    char::from_u32(c).is_some_and(|c| "^$\\.*+?()[]{}|".contains(c))
}

/// `UnicodeIDContinue` (no `$`, unlike `IdentifierPartChar`).
fn is_unicode_id_continue(c: u32) -> bool {
    char::from_u32(c).is_some_and(|c| {
        if c.is_ascii() {
            c.is_ascii_alphanumeric() || c == '_'
        } else {
            Ident::is_valid_continue(c)
        }
    })
}

/// `IdentifierStartChar` of a `RegExpIdentifierName`.
fn is_identifier_start_char(c: u32) -> bool {
    char::from_u32(c).is_some_and(Ident::is_valid_start)
}

/// `IdentifierPartChar` of a `RegExpIdentifierName`.
fn is_identifier_part_char(c: u32) -> bool {
    c == 0x200C || c == 0x200D || char::from_u32(c).is_some_and(Ident::is_valid_continue)
}

/// The value of a hex digit.
fn hex_value(c: u32) -> Option<u32> {
    char::from_u32(c).and_then(|c| c.to_digit(16))
}

/// The bit of a `RegularExpressionModifier`.
fn modifier_bit(c: Option<u32>) -> Option<u8> {
    match char::from_u32(c?)? {
        'i' => Some(FLAG_I),
        'm' => Some(FLAG_M),
        's' => Some(FLAG_S),
        _ => None,
    }
}

/// A `ClassAtom` of a non-`v` class.
#[derive(Clone, Copy)]
enum ClassAtom {
    /// One character.
    Char(u32),
    /// A class escape (`\d`, `\p{…}`, …).
    Class,
}

/// A `ClassSetOperand` (or the first character of a `ClassSetRange`).
enum Operand {
    /// One `ClassSetCharacter`.
    Char(u32),
    /// A class escape or `\q{…}`; `strings` = `MayContainStrings`.
    Set { strings: bool },
    /// The `[` of a nested class, `negated` when `[^`.
    Open { negated: bool },
}

/// The operator of one `ClassSetExpression` level.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SetOp {
    /// Not known yet (at most one operand so far).
    Unknown,
    /// `ClassUnion`.
    Union,
    /// `ClassIntersection` (`&&`).
    Intersection,
    /// `ClassSubtraction` (`--`).
    Subtraction,
}

/// What a `v`-mode class level read last.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SetLast {
    /// Nothing yet.
    Start,
    /// An operand other than a range.
    Operand,
    /// A `ClassSetRange`.
    Range,
    /// `&&` or `--`: an operand must follow.
    Operator,
}

/// One open `v`-mode class (`CharacterClass` or `NestedClass`).
struct SetFrame {
    negated: bool,
    op: SetOp,
    last: SetLast,
    /// `MayContainStrings` of the operands so far.
    strings: bool,
}

impl SetFrame {
    const fn new(negated: bool) -> Self {
        Self {
            negated,
            op: SetOp::Unknown,
            last: SetLast::Start,
            strings: false,
        }
    }

    /// `&&` / `--` read.
    fn operator(&mut self, op: SetOp) -> Result<(), SyntaxIssue> {
        if matches!(self.last, SetLast::Start | SetLast::Operator) {
            return Err(SyntaxIssue::InvalidClassSetOperation);
        }
        if self.op == SetOp::Unknown {
            if self.last == SetLast::Range {
                return Err(SyntaxIssue::InvalidClassSetOperation);
            }
            self.op = op;
        } else if self.op != op {
            return Err(SyntaxIssue::MixedClassSetOperators);
        }
        self.last = SetLast::Operator;
        Ok(())
    }

    /// An operand (`range` when a `ClassSetRange`) read, with its
    /// `MayContainStrings`.
    fn operand(&mut self, range: bool, strings: bool) -> Result<(), SyntaxIssue> {
        match self.op {
            SetOp::Unknown => {
                if self.last != SetLast::Start {
                    self.op = SetOp::Union;
                }
            }
            SetOp::Union => {}
            SetOp::Intersection | SetOp::Subtraction => {
                if self.last != SetLast::Operator {
                    return Err(SyntaxIssue::MixedClassSetOperators);
                }
                if range {
                    return Err(SyntaxIssue::InvalidClassSetOperation);
                }
            }
        }
        self.strings = match (self.last, self.op) {
            (SetLast::Start, _) => strings,
            (_, SetOp::Intersection) => self.strings && strings,
            (_, SetOp::Subtraction) => self.strings,
            _ => self.strings || strings,
        };
        self.last = if range {
            SetLast::Range
        } else {
            SetLast::Operand
        };
        Ok(())
    }

    /// The level's `]` read: its `MayContainStrings`.
    fn close(&self) -> Result<bool, SyntaxIssue> {
        if self.last == SetLast::Operator {
            return Err(SyntaxIssue::InvalidClassSetOperation);
        }
        let strings = self.last != SetLast::Start && self.strings;
        if self.negated && strings {
            return Err(SyntaxIssue::NegatedMayContainStrings);
        }
        Ok(strings)
    }
}

/// One open group of the pattern driver.
struct GroupFrame {
    /// The alternative the group sits in.
    outer: usize,
    /// Whether a quantifier may follow the group.
    quantifiable: bool,
}

/// One `Alternative` of the pattern, for `MightBothParticipate`.
struct AltNode {
    /// The alternative containing this alternative's group (`None` at the
    /// top level).
    parent: Option<usize>,
    /// The `Disjunction` this alternative belongs to.
    disjunction: usize,
    /// The group nesting depth.
    depth: u32,
}

struct Parser {
    src: Vec<u32>,
    pos: usize,
    /// `[+UnicodeMode]`.
    unicode: bool,
    /// `[+UnicodeSetsMode]`.
    sets: bool,
    /// Capturing groups so far.
    captures: u32,
    /// Whether a `\p` / `\P` escape was read.
    properties: bool,
    /// The largest decimal escape (saturated).
    max_backreference: u64,
    /// The names referenced by `\k<name>`.
    references: Vec<String>,
    /// The alternatives of every named group, by name.
    names: HashMap<String, Vec<usize>>,
    alts: Vec<AltNode>,
    disjunctions: usize,
}

impl Parser {
    fn new(src: Vec<u32>, unicode: bool, sets: bool) -> Self {
        Self {
            src,
            pos: 0,
            unicode,
            sets,
            captures: 0,
            properties: false,
            max_backreference: 0,
            references: Vec::new(),
            names: HashMap::new(),
            alts: Vec::new(),
            disjunctions: 0,
        }
    }

    fn peek(&self) -> Option<u32> {
        self.src.get(self.pos).copied()
    }

    fn peek_at(&self, offset: usize) -> Option<u32> {
        self.src.get(self.pos + offset).copied()
    }

    fn is(&self, c: char) -> bool {
        self.peek() == Some(u32::from(c))
    }

    fn is_at(&self, offset: usize, c: char) -> bool {
        self.peek_at(offset) == Some(u32::from(c))
    }

    fn eat(&mut self, c: char) -> bool {
        let found = self.is(c);
        if found {
            self.pos += 1;
        }
        found
    }

    /// The next character, consumed; `issue` at the end of the pattern.
    fn bump(&mut self, issue: SyntaxIssue) -> Result<u32, SyntaxIssue> {
        let c = self.peek().ok_or(issue)?;
        self.pos += 1;
        Ok(c)
    }

    fn new_alternative(&mut self, parent: Option<usize>, disjunction: usize) -> usize {
        let depth = parent.map_or(0, |p| self.alts[p].depth + 1);
        self.alts.push(AltNode {
            parent,
            disjunction,
            depth,
        });
        self.alts.len() - 1
    }

    fn new_disjunction(&mut self) -> usize {
        self.disjunctions += 1;
        self.disjunctions
    }

    /// `Pattern` :: `Disjunction`, with `Alternative`, `Term`, `Assertion`
    /// and the group forms of `Atom` driven by an explicit group stack;
    /// then the pattern-wide early errors (decimal escapes, `\k` names).
    fn parse_pattern(&mut self) -> Result<(), SyntaxIssue> {
        let top = self.new_disjunction();
        let mut alt = self.new_alternative(None, top);
        let mut stack: Vec<GroupFrame> = Vec::new();
        // Whether the previous term is an atom a quantifier may follow.
        let mut quantifiable = false;
        while let Some(c) = self.peek() {
            let c = char::from_u32(c).unwrap_or(char::REPLACEMENT_CHARACTER);
            match c {
                '|' => {
                    self.pos += 1;
                    let node = &self.alts[alt];
                    let (parent, disjunction) = (node.parent, node.disjunction);
                    alt = self.new_alternative(parent, disjunction);
                    quantifiable = false;
                }
                '(' => {
                    self.pos += 1;
                    let group_quantifiable = self.parse_group_opening(alt)?;
                    stack.push(GroupFrame {
                        outer: alt,
                        quantifiable: group_quantifiable,
                    });
                    let disjunction = self.new_disjunction();
                    alt = self.new_alternative(Some(alt), disjunction);
                    quantifiable = false;
                }
                ')' => {
                    self.pos += 1;
                    let frame = stack.pop().ok_or(SyntaxIssue::UnmatchedParen)?;
                    alt = frame.outer;
                    quantifiable = frame.quantifiable;
                }
                '*' | '+' | '?' | '{' => {
                    if !self.parse_quantifier()? {
                        return Err(SyntaxIssue::LoneBracket);
                    }
                    if !quantifiable {
                        return Err(SyntaxIssue::NothingToRepeat);
                    }
                    quantifiable = false;
                }
                '}' | ']' => return Err(SyntaxIssue::LoneBracket),
                '^' | '$' => {
                    self.pos += 1;
                    quantifiable = false;
                }
                '\\' => {
                    self.pos += 1;
                    quantifiable = self.parse_atom_escape()?;
                }
                '[' => {
                    self.pos += 1;
                    self.parse_character_class()?;
                    quantifiable = true;
                }
                _ => {
                    // `.` or a `PatternCharacter`.
                    self.pos += 1;
                    quantifiable = true;
                }
            }
        }
        if !stack.is_empty() {
            return Err(SyntaxIssue::UnterminatedGroup);
        }
        if self.max_backreference > u64::from(self.captures) {
            return Err(SyntaxIssue::DecimalEscapeOutOfRange);
        }
        if self
            .references
            .iter()
            .any(|name| !self.names.contains_key(name))
        {
            return Err(SyntaxIssue::UndefinedGroupName);
        }
        Ok(())
    }

    /// The group forms of `Atom` and `Assertion` after `(`: `(?:`, `(?=`,
    /// `(?!`, `(?<=`, `(?<!`, `(?<name>` (`GroupSpecifier`), modifiers, or a
    /// capturing `(`. Returns whether the group is quantifiable (lookarounds
    /// are not: Annex B's `QuantifiableAssertion` is off).
    fn parse_group_opening(&mut self, alt: usize) -> Result<bool, SyntaxIssue> {
        if !self.eat('?') {
            self.captures = self.captures.saturating_add(1);
            return Ok(true);
        }
        if self.eat(':') {
            return Ok(true);
        }
        if self.eat('=') || self.eat('!') {
            return Ok(false);
        }
        if self.is('<') && (self.is_at(1, '=') || self.is_at(1, '!')) {
            self.pos += 2;
            return Ok(false);
        }
        if self.is('<') {
            self.parse_group_specifier(alt)?;
            return Ok(true);
        }
        if modifier_bit(self.peek()).is_some() || self.is('-') {
            self.parse_modifiers()?;
            return Ok(true);
        }
        Err(SyntaxIssue::InvalidGroup)
    }

    /// `GroupSpecifier` :: `?` `GroupName` (the `?` read), for a group in
    /// alternative `alt`; checks duplicate names (`MightBothParticipate`).
    fn parse_group_specifier(&mut self, alt: usize) -> Result<(), SyntaxIssue> {
        let name = self.parse_group_name(SyntaxIssue::InvalidGroupName)?;
        self.captures = self.captures.saturating_add(1);
        let earlier = self.names.entry(name).or_default();
        let clash = earlier
            .iter()
            .any(|&other| might_both_participate(&self.alts, other, alt));
        earlier.push(alt);
        if clash {
            return Err(SyntaxIssue::DuplicateGroupName);
        }
        Ok(())
    }

    /// `GroupName` :: `<` `RegExpIdentifierName` `>`; `issue` when malformed.
    fn parse_group_name(&mut self, issue: SyntaxIssue) -> Result<String, SyntaxIssue> {
        if !self.eat('<') {
            return Err(issue);
        }
        let name = self.parse_regexp_identifier_name().ok_or(issue)?;
        if !self.eat('>') {
            return Err(issue);
        }
        Ok(name)
    }

    /// `RegExpIdentifierName` (`RegExpIdentifierStart` then
    /// `RegExpIdentifierPart`s): `\u` escapes in their `[+UnicodeMode]` form
    /// and surrogate pairs, escaped or literal, in every mode.
    fn parse_regexp_identifier_name(&mut self) -> Option<String> {
        let mut name = String::new();
        loop {
            let start = self.pos;
            let Some(mut c) = self.peek() else {
                break;
            };
            self.pos += 1;
            if c == u32::from('\\') {
                if !self.eat('u') {
                    return None;
                }
                c = self.parse_regexp_unicode_escape_sequence(true)?;
            } else if is_lead(c)
                && let Some(trail) = self.peek()
                && is_trail(trail)
            {
                self.pos += 1;
                c = combine(c, trail);
            }
            let valid = if name.is_empty() {
                is_identifier_start_char(c)
            } else {
                is_identifier_part_char(c)
            };
            if !valid {
                self.pos = start;
                break;
            }
            name.push(char::from_u32(c)?);
        }
        (!name.is_empty()).then_some(name)
    }

    /// The modifiers of `(? RegularExpressionModifiers : …)` and
    /// `(? RegularExpressionModifiers - RegularExpressionModifiers : …)`,
    /// through the `:`.
    fn parse_modifiers(&mut self) -> Result<(), SyntaxIssue> {
        let mut add = 0u8;
        while let Some(bit) = modifier_bit(self.peek()) {
            if add & bit != 0 {
                return Err(SyntaxIssue::ModifiersRepeatedFlag);
            }
            add |= bit;
            self.pos += 1;
        }
        if self.eat('-') {
            let mut remove = 0u8;
            while let Some(bit) = modifier_bit(self.peek()) {
                if remove & bit != 0 {
                    return Err(SyntaxIssue::ModifiersRepeatedFlag);
                }
                if add & bit != 0 {
                    return Err(SyntaxIssue::ModifiersAddAndRemove);
                }
                remove |= bit;
                self.pos += 1;
            }
            if !self.is(':') {
                return Err(SyntaxIssue::InvalidGroup);
            }
            if add == 0 && remove == 0 {
                return Err(SyntaxIssue::ModifiersEmpty);
            }
        }
        if !self.eat(':') {
            return Err(SyntaxIssue::InvalidGroup);
        }
        Ok(())
    }

    /// `Quantifier` :: `QuantifierPrefix` `?`opt at `*`, `+`, `?` or `{`.
    /// `false` (nothing consumed) when a `{` does not start a well-formed
    /// `QuantifierPrefix`.
    fn parse_quantifier(&mut self) -> Result<bool, SyntaxIssue> {
        if self.is('{') {
            if !self.parse_braced_quantifier_prefix()? {
                return Ok(false);
            }
        } else {
            self.pos += 1;
        }
        self.eat('?');
        Ok(true)
    }

    /// The braced forms of `QuantifierPrefix`: `{n}`, `{n,}`, `{n,m}`. The
    /// bounds are compared exactly (any number of digits; the guest stores
    /// them saturated, design §3.3).
    fn parse_braced_quantifier_prefix(&mut self) -> Result<bool, SyntaxIssue> {
        let start = self.pos;
        self.pos += 1;
        let Some(min) = self.parse_decimal_digits() else {
            self.pos = start;
            return Ok(false);
        };
        let mut max = Some(min);
        if self.eat(',') {
            max = if self.is('}') {
                None
            } else if let Some(digits) = self.parse_decimal_digits() {
                Some(digits)
            } else {
                self.pos = start;
                return Ok(false);
            };
        }
        if !self.eat('}') {
            self.pos = start;
            return Ok(false);
        }
        if let Some(max) = max
            && compare_decimal(&self.src[min.0..min.1], &self.src[max.0..max.1])
                == Ordering::Greater
        {
            return Err(SyntaxIssue::QuantifierOutOfOrder);
        }
        Ok(true)
    }

    /// `DecimalDigits`: the source range of one or more digits.
    fn parse_decimal_digits(&mut self) -> Option<(usize, usize)> {
        let start = self.pos;
        while self.peek().is_some_and(is_decimal_digit) {
            self.pos += 1;
        }
        (self.pos > start).then_some((start, self.pos))
    }

    /// `\` `AtomEscape` or the `\b` / `\B` assertions (the `\` read).
    /// Returns whether the escape is a quantifiable atom.
    fn parse_atom_escape(&mut self) -> Result<bool, SyntaxIssue> {
        let c = self.peek().ok_or(SyntaxIssue::TrailingBackslash)?;
        let ch = char::from_u32(c).unwrap_or(char::REPLACEMENT_CHARACTER);
        match ch {
            'b' | 'B' => {
                self.pos += 1;
                Ok(false)
            }
            '1'..='9' => {
                self.parse_decimal_escape();
                Ok(true)
            }
            'k' => {
                self.pos += 1;
                let name = self.parse_group_name(SyntaxIssue::InvalidNamedReference)?;
                self.references.push(name);
                Ok(true)
            }
            'd' | 'D' | 's' | 'S' | 'w' | 'W' => {
                self.pos += 1;
                Ok(true)
            }
            'p' | 'P' if self.unicode => {
                self.pos += 1;
                self.parse_character_class_escape_property(ch == 'P')?;
                Ok(true)
            }
            _ => {
                self.pos += 1;
                self.parse_character_escape(c)?;
                Ok(true)
            }
        }
    }

    /// `DecimalEscape` :: `NonZeroDigit` `DecimalDigits`opt.
    fn parse_decimal_escape(&mut self) {
        let mut value = 0u64;
        while let Some(digit) = self.peek().and_then(|c| char::from_u32(c)?.to_digit(10)) {
            self.pos += 1;
            value = value.saturating_mul(10).saturating_add(u64::from(digit));
        }
        self.max_backreference = self.max_backreference.max(value);
    }

    /// `CharacterClassEscape` :: `p{…}` / `P{…}` (the `p` read): the
    /// `UnicodePropertyValueExpression`, its name and value resolved through
    /// the `NAMES` table (§22.2.2.9 tables 67-70, exact names and aliases).
    /// Returns `MayContainStrings`.
    fn parse_character_class_escape_property(
        &mut self,
        negated: bool,
    ) -> Result<bool, SyntaxIssue> {
        self.properties = true;
        let (name, value) = self.parse_unicode_property_value_expression()?;
        if let Some(value) = value {
            let space = match property_name_id(NS_PROPERTY, &name) {
                Some(0) => NS_GENERAL_CATEGORY,
                Some(_) => NS_SCRIPT,
                None => return Err(SyntaxIssue::InvalidPropertyName),
            };
            return match property_name_id(space, &value) {
                Some(_) => Ok(false),
                None => Err(SyntaxIssue::InvalidPropertyName),
            };
        }
        if property_name_id(NS_GENERAL_CATEGORY, &name).is_some()
            || property_name_id(NS_BINARY, &name).is_some()
        {
            return Ok(false);
        }
        if property_name_id(NS_STRINGS, &name).is_none() {
            return Err(SyntaxIssue::InvalidPropertyName);
        }
        if !self.sets {
            return Err(SyntaxIssue::PropertyOfStringsWithoutV);
        }
        if negated {
            return Err(SyntaxIssue::NegatedMayContainStrings);
        }
        Ok(true)
    }

    /// `{` `UnicodePropertyValueExpression` `}`: `UnicodePropertyName` `=`
    /// `UnicodePropertyValue`, or `LoneUnicodePropertyNameOrValue`.
    fn parse_unicode_property_value_expression(
        &mut self,
    ) -> Result<(String, Option<String>), SyntaxIssue> {
        if !self.eat('{') {
            return Err(SyntaxIssue::InvalidPropertyName);
        }
        let name = self.parse_property_characters();
        let value = if self.eat('=') {
            if name.contains(|c: char| c.is_ascii_digit()) {
                return Err(SyntaxIssue::InvalidPropertyName);
            }
            Some(self.parse_property_characters())
        } else {
            None
        };
        if name.is_empty() || value.as_ref().is_some_and(String::is_empty) || !self.eat('}') {
            return Err(SyntaxIssue::InvalidPropertyName);
        }
        Ok((name, value))
    }

    /// `UnicodePropertyValueCharacters` (a `UnicodePropertyName` is the same
    /// without digits, checked by the caller).
    fn parse_property_characters(&mut self) -> String {
        let mut out = String::new();
        while let Some(c) = self.peek().and_then(char::from_u32) {
            if !(c.is_ascii_alphanumeric() || c == '_') {
                break;
            }
            out.push(c);
            self.pos += 1;
        }
        out
    }

    /// `CharacterEscape` (its first character `c` read): `ControlEscape`,
    /// `c AsciiLetter`, `0`, `HexEscapeSequence`,
    /// `RegExpUnicodeEscapeSequence`, `IdentityEscape`. Returns the
    /// character value.
    fn parse_character_escape(&mut self, c: u32) -> Result<u32, SyntaxIssue> {
        let ch = char::from_u32(c).unwrap_or(char::REPLACEMENT_CHARACTER);
        match ch {
            'f' => Ok(0x0C),
            'n' => Ok(0x0A),
            'r' => Ok(0x0D),
            't' => Ok(0x09),
            'v' => Ok(0x0B),
            'c' => {
                let letter = self
                    .peek()
                    .and_then(char::from_u32)
                    .filter(char::is_ascii_alphabetic)
                    .ok_or(SyntaxIssue::InvalidEscape)?;
                self.pos += 1;
                Ok(u32::from(letter) % 32)
            }
            '0' => {
                if self.peek().is_some_and(is_decimal_digit) {
                    return Err(SyntaxIssue::InvalidDecimalEscape);
                }
                Ok(0)
            }
            'x' => {
                let value = self.parse_hex_digits(2).ok_or(SyntaxIssue::InvalidEscape)?;
                Ok(value)
            }
            'u' => self
                .parse_regexp_unicode_escape_sequence(self.unicode)
                .ok_or(if self.unicode {
                    SyntaxIssue::InvalidUnicodeEscape
                } else {
                    SyntaxIssue::InvalidEscape
                }),
            _ => self.parse_identity_escape(c),
        }
    }

    /// `IdentityEscape`: `SyntaxCharacter` or `/` in `u` / `v` mode,
    /// otherwise any character but a `UnicodeIDContinue`.
    fn parse_identity_escape(&self, c: u32) -> Result<u32, SyntaxIssue> {
        let valid = if self.unicode {
            is_syntax_character(c) || c == u32::from('/')
        } else {
            !is_unicode_id_continue(c)
        };
        if valid {
            Ok(c)
        } else {
            Err(SyntaxIssue::InvalidEscape)
        }
    }

    /// Exactly `count` hex digits.
    fn parse_hex_digits(&mut self, count: usize) -> Option<u32> {
        let mut value = 0;
        for offset in 0..count {
            value = value * 16 + hex_value(self.peek_at(offset)?)?;
        }
        self.pos += count;
        Some(value)
    }

    /// `RegExpUnicodeEscapeSequence[?UnicodeMode]` (the `u` read): `\u{…}`
    /// and a lead / trail escape pair combine only in `[+UnicodeMode]`.
    /// `None` when malformed (position unspecified).
    fn parse_regexp_unicode_escape_sequence(&mut self, unicode: bool) -> Option<u32> {
        if unicode && self.eat('{') {
            let mut value = 0u32;
            let mut digits = 0;
            while let Some(digit) = self.peek().and_then(hex_value) {
                self.pos += 1;
                digits += 1;
                value = value.saturating_mul(16).saturating_add(digit);
                if value > 0x10_FFFF {
                    return None;
                }
            }
            return (digits > 0 && self.eat('}')).then_some(value);
        }
        let value = self.parse_hex_digits(4)?;
        if unicode && is_lead(value) && self.is('\\') && self.is_at(1, 'u') {
            let save = self.pos;
            self.pos += 2;
            match self.parse_hex_digits(4) {
                Some(trail) if is_trail(trail) => return Some(combine(value, trail)),
                _ => self.pos = save,
            }
        }
        Some(value)
    }

    /// `CharacterClass` (the `[` read): `[^`opt `ClassContents` `]`.
    fn parse_character_class(&mut self) -> Result<(), SyntaxIssue> {
        let negated = self.eat('^');
        if self.sets {
            self.parse_class_set_expression(negated)?;
            return Ok(());
        }
        self.parse_nonempty_class_ranges()
    }

    /// `ClassContents[~UnicodeSetsMode]`: `NonemptyClassRanges` (or empty),
    /// through the closing `]`.
    fn parse_nonempty_class_ranges(&mut self) -> Result<(), SyntaxIssue> {
        loop {
            if self.eat(']') {
                return Ok(());
            }
            let first = self.parse_class_atom()?;
            if self.is('-') && self.peek_at(1).is_some() && !self.is_at(1, ']') {
                self.pos += 1;
                let second = self.parse_class_atom()?;
                match (first, second) {
                    (ClassAtom::Char(lo), ClassAtom::Char(hi)) => {
                        if lo > hi {
                            return Err(SyntaxIssue::ClassRangeOutOfOrder);
                        }
                    }
                    _ => {
                        if self.unicode {
                            return Err(SyntaxIssue::ClassEscapeInRange);
                        }
                    }
                }
            }
        }
    }

    /// `ClassAtom` :: `-` | `ClassAtomNoDash`.
    fn parse_class_atom(&mut self) -> Result<ClassAtom, SyntaxIssue> {
        let c = self.bump(SyntaxIssue::UnterminatedClass)?;
        if c == u32::from('\\') {
            return self.parse_class_escape();
        }
        Ok(ClassAtom::Char(c))
    }

    /// `ClassEscape` (the `\` read): `b`, `-` in `u` mode,
    /// `CharacterClassEscape`, `CharacterEscape`.
    fn parse_class_escape(&mut self) -> Result<ClassAtom, SyntaxIssue> {
        let c = self.bump(SyntaxIssue::TrailingBackslash)?;
        let ch = char::from_u32(c).unwrap_or(char::REPLACEMENT_CHARACTER);
        match ch {
            'b' => Ok(ClassAtom::Char(0x08)),
            '-' if self.unicode => Ok(ClassAtom::Char(c)),
            'd' | 'D' | 's' | 'S' | 'w' | 'W' => Ok(ClassAtom::Class),
            'p' | 'P' if self.unicode => {
                self.parse_character_class_escape_property(ch == 'P')?;
                Ok(ClassAtom::Class)
            }
            '1'..='9' => Err(SyntaxIssue::InvalidDecimalEscape),
            _ => Ok(ClassAtom::Char(self.parse_character_escape(c)?)),
        }
    }

    /// `ClassContents[+UnicodeSetsMode]` :: `ClassSetExpression` (`ClassUnion`,
    /// `ClassIntersection`, `ClassSubtraction`, with `NestedClass` levels on
    /// an explicit stack), through the closing `]`. Returns
    /// `MayContainStrings` of the class.
    fn parse_class_set_expression(&mut self, negated: bool) -> Result<bool, SyntaxIssue> {
        let mut stack = vec![SetFrame::new(negated)];
        loop {
            if self.peek().is_none() {
                return Err(SyntaxIssue::UnterminatedClass);
            }
            if self.eat(']') {
                let frame = stack.pop().ok_or(SyntaxIssue::UnterminatedClass)?;
                let strings = frame.close()?;
                match stack.last_mut() {
                    None => return Ok(strings),
                    Some(parent) => parent.operand(false, strings)?,
                }
                continue;
            }
            let frame = stack.last_mut().ok_or(SyntaxIssue::UnterminatedClass)?;
            if self.is('&') && self.is_at(1, '&') {
                frame.operator(SetOp::Intersection)?;
                self.pos += 2;
                if self.is('&') {
                    return Err(SyntaxIssue::InvalidClassSetOperation);
                }
                continue;
            }
            if self.is('-') && self.is_at(1, '-') {
                frame.operator(SetOp::Subtraction)?;
                self.pos += 2;
                continue;
            }
            match self.parse_class_set_operand()? {
                Operand::Open { negated } => stack.push(SetFrame::new(negated)),
                Operand::Set { strings } => top(&mut stack)?.operand(false, strings)?,
                Operand::Char(lo) => {
                    let range = self.parse_class_set_range(lo)?;
                    top(&mut stack)?.operand(range, false)?;
                }
            }
        }
    }

    /// `ClassSetRange` :: `ClassSetCharacter` `-` `ClassSetCharacter` after
    /// the first character `lo`; `false` (nothing consumed) when no single
    /// `-` follows.
    fn parse_class_set_range(&mut self, lo: u32) -> Result<bool, SyntaxIssue> {
        if !self.is('-') || self.is_at(1, '-') {
            return Ok(false);
        }
        self.pos += 1;
        if self.peek().is_none() {
            return Err(SyntaxIssue::UnterminatedClass);
        }
        let Operand::Char(hi) = self.parse_class_set_operand()? else {
            return Err(SyntaxIssue::InvalidClassSetOperation);
        };
        if lo > hi {
            return Err(SyntaxIssue::ClassRangeOutOfOrder);
        }
        Ok(true)
    }

    /// `ClassSetOperand` :: `NestedClass` | `ClassStringDisjunction` |
    /// `ClassSetCharacter` (a nested class only opened here).
    fn parse_class_set_operand(&mut self) -> Result<Operand, SyntaxIssue> {
        if self.eat('[') {
            let negated = self.eat('^');
            return Ok(Operand::Open { negated });
        }
        if self.is('\\') {
            let next = self.peek_at(1).and_then(char::from_u32);
            match next {
                Some('d' | 'D' | 's' | 'S' | 'w' | 'W') => {
                    self.pos += 2;
                    return Ok(Operand::Set { strings: false });
                }
                Some(p @ ('p' | 'P')) => {
                    self.pos += 2;
                    let strings = self.parse_character_class_escape_property(p == 'P')?;
                    return Ok(Operand::Set { strings });
                }
                Some('q') if self.is_at(2, '{') => {
                    self.pos += 3;
                    let strings = self.parse_class_string_disjunction()?;
                    return Ok(Operand::Set { strings });
                }
                _ => {}
            }
        }
        Ok(Operand::Char(self.parse_class_set_character()?))
    }

    /// `ClassStringDisjunction` :: `\q{` `ClassStringDisjunctionContents` `}`
    /// (the `\q{` read). Returns `MayContainStrings`: some `ClassString` is
    /// empty or longer than one character.
    fn parse_class_string_disjunction(&mut self) -> Result<bool, SyntaxIssue> {
        let mut strings = false;
        let mut length = 0u32;
        loop {
            if self.peek().is_none() {
                return Err(SyntaxIssue::UnterminatedClass);
            }
            if self.eat('}') {
                return Ok(strings || length != 1);
            }
            if self.eat('|') {
                strings |= length != 1;
                length = 0;
                continue;
            }
            self.parse_class_set_character()?;
            length += 1;
        }
    }

    /// `ClassSetCharacter`: a `SourceCharacter` but not a
    /// `ClassSetSyntaxCharacter` nor the start of a
    /// `ClassSetReservedDoublePunctuator`, or `\` `CharacterEscape[+U]`,
    /// `\` `ClassSetReservedPunctuator`, `\b`.
    fn parse_class_set_character(&mut self) -> Result<u32, SyntaxIssue> {
        let c = self.bump(SyntaxIssue::UnterminatedClass)?;
        let ch = char::from_u32(c).unwrap_or(char::REPLACEMENT_CHARACTER);
        if ch == '\\' {
            let escaped = self.bump(SyntaxIssue::TrailingBackslash)?;
            let e = char::from_u32(escaped).unwrap_or(char::REPLACEMENT_CHARACTER);
            if e == 'b' {
                return Ok(0x08);
            }
            if "&-!#%,:;<=>@`~".contains(e) {
                return Ok(escaped);
            }
            if e.is_ascii_digit() && e != '0' {
                return Err(SyntaxIssue::InvalidDecimalEscape);
            }
            return self.parse_character_escape(escaped);
        }
        if "()[]{}/-|".contains(ch) {
            return Err(SyntaxIssue::InvalidClassSetCharacter);
        }
        if "&!#$%*+,.:;<=>?@^`~".contains(ch) && self.peek() == Some(c) {
            return Err(SyntaxIssue::InvalidClassSetCharacter);
        }
        Ok(c)
    }
}

/// The innermost open `v`-mode class.
fn top(stack: &mut [SetFrame]) -> Result<&mut SetFrame, SyntaxIssue> {
    stack.last_mut().ok_or(SyntaxIssue::UnterminatedClass)
}

fn is_decimal_digit(c: u32) -> bool {
    (u32::from('0')..=u32::from('9')).contains(&c)
}

/// Compare two `DecimalDigits` by their mathematical values.
fn compare_decimal(a: &[u32], b: &[u32]) -> Ordering {
    let zero = u32::from('0');
    let a = &a[a.iter().position(|&d| d != zero).unwrap_or(a.len())..];
    let b = &b[b.iter().position(|&d| d != zero).unwrap_or(b.len())..];
    a.len().cmp(&b.len()).then_with(|| a.cmp(b))
}

/// `MightBothParticipate` of two groups in alternatives `x` and `y`: false
/// exactly when the smallest `Disjunction` containing both has them in
/// different alternatives.
fn might_both_participate(alts: &[AltNode], mut x: usize, mut y: usize) -> bool {
    while alts[x].depth > alts[y].depth {
        let Some(parent) = alts[x].parent else {
            return true;
        };
        x = parent;
    }
    while alts[y].depth > alts[x].depth {
        let Some(parent) = alts[y].parent else {
            return true;
        };
        y = parent;
    }
    while x != y {
        if alts[x].disjunction == alts[y].disjunction {
            return false;
        }
        match (alts[x].parent, alts[y].parent) {
            (Some(px), Some(py)) => {
                x = px;
                y = py;
            }
            _ => return true,
        }
    }
    true
}
