//! The one reason table of regular expression syntax issues (design/regexp.md
//! §3.6): every early error of a pattern or its flags, and every construct of
//! a later stage that the interim engine refuses, with a stable textual id
//! (used by `tests/regexp_syntax_corpus.txt`) and a static message. The Rust
//! parser ([`super::parse`]) and the guest parser take their message strings
//! from this table, so the two cannot drift.

/// Declare [`SyntaxIssue`] with its id and message per variant.
macro_rules! issues {
    ($( $(#[$doc:meta])* $variant:ident = $id:literal => $msg:literal, )*) => {
        /// Why a pattern (or its flags) is rejected.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum SyntaxIssue {
            $( $(#[$doc])* $variant, )*
        }

        impl SyntaxIssue {
            /// Every issue, in declaration order.
            pub const ALL: &'static [SyntaxIssue] = &[$(SyntaxIssue::$variant,)*];

            /// The stable textual reason id (the corpus verdict column).
            pub const fn id(self) -> &'static str {
                match self {
                    $(SyntaxIssue::$variant => $id,)*
                }
            }

            /// The static reason text.
            pub const fn message(self) -> &'static str {
                match self {
                    $(SyntaxIssue::$variant => $msg,)*
                }
            }
        }
    };
}

issues! {
    /// A flag other than `d g i m s u v y`, a repeated flag, or `u` with `v`
    /// (§4.3).
    InvalidFlags = "invalid-flags" => "Invalid flags",
    /// A `(` without its `)`.
    UnterminatedGroup = "unterminated-group" => "Unterminated group",
    /// A `)` without its `(`.
    UnmatchedParen = "unmatched-paren" => "Unmatched ')'",
    /// A `[` without its `]` (also an unterminated `\q{`).
    UnterminatedClass = "unterminated-class" => "Unterminated character class",
    /// A bare `]`, `{` or `}` outside a class, or a `{` that does not start a
    /// well-formed quantifier.
    LoneBracket = "lone-bracket" => "Lone quantifier brackets",
    /// A quantifier with no quantifiable atom before it (pattern start, after
    /// `|`, `(`, an assertion, a lookaround or another quantifier).
    NothingToRepeat = "nothing-to-repeat" => "Nothing to repeat",
    /// `{n,m}` with `n > m`.
    QuantifierOutOfOrder = "quantifier-out-of-order" => "numbers out of order in {} quantifier",
    /// A class range whose start is above its end.
    ClassRangeOutOfOrder = "class-range-out-of-order" => "Range out of order in character class",
    /// A class range with a class escape endpoint in `u` / `v` mode.
    ClassEscapeInRange = "class-escape-in-range" => "Invalid character class range",
    /// `\` at the end of the pattern.
    TrailingBackslash = "trailing-backslash" => "\\ at end of pattern",
    /// An escape the mode does not allow (identity escapes, `\c`, `\x`,
    /// `\u` outside `u` / `v`, class escapes like `\B` in a class).
    InvalidEscape = "invalid-escape" => "Invalid escape",
    /// A malformed `\u` escape in `u` / `v` mode, or `\u{…}` above U+10FFFF.
    InvalidUnicodeEscape = "invalid-unicode-escape" => "Invalid Unicode escape",
    /// `\0` followed by a decimal digit, or a decimal escape in a class.
    InvalidDecimalEscape = "invalid-decimal-escape" => "Invalid decimal escape",
    /// A decimal escape above the number of capturing groups.
    DecimalEscapeOutOfRange = "decimal-escape-out-of-range" => "Back reference to a nonexistent group",
    /// `\k` not followed by `<GroupName>`.
    InvalidNamedReference = "invalid-named-reference" => "Invalid named reference",
    /// `\k<name>` naming no group of the pattern.
    UndefinedGroupName = "undefined-group-name" => "Invalid named capture referenced",
    /// A group name that is not a `RegExpIdentifierName`.
    InvalidGroupName = "invalid-group-name" => "Invalid capture group name",
    /// Two groups of one name that might both participate.
    DuplicateGroupName = "duplicate-group-name" => "Duplicate capture group name",
    /// `(?` followed by anything but `:`, `=`, `!`, `<=`, `<!`, `<name>` or
    /// well-formed modifiers.
    InvalidGroup = "invalid-group" => "Invalid group",
    /// A modifier flag given twice in one modifiers group.
    ModifiersRepeatedFlag = "modifiers-repeated-flag" => "Repeated flag in modifiers",
    /// A modifier flag both added and removed.
    ModifiersAddAndRemove = "modifiers-add-and-remove" => "Flag both added and removed in modifiers",
    /// `(?-:…)`.
    ModifiersEmpty = "modifiers-empty" => "Modifiers group needs at least one flag",
    /// A malformed `\p{…}` / `\P{…}`, or a property name other than
    /// `General_Category`, `Script`, `Script_Extensions` and their aliases in
    /// `name=value` form.
    InvalidPropertyName = "invalid-property-name" => "Invalid property name",
    /// A property of strings outside `v` mode.
    PropertyOfStringsWithoutV = "property-of-strings-without-v" => "Properties of strings require the v flag",
    /// A negated class or `\P{…}` that may contain strings.
    NegatedMayContainStrings = "negated-may-contain-strings" => "Negated character class may contain strings",
    /// Two different set operators in one `ClassSetExpression` level, or an
    /// operand following another without its operator.
    MixedClassSetOperators = "mixed-class-set-operators" => "Mixed set operators in character class",
    /// A set operator without its operands, or a range as an intersection /
    /// subtraction operand.
    InvalidClassSetOperation = "invalid-class-set-operation" => "Invalid set operation in character class",
    /// A `ClassSetSyntaxCharacter` or `ClassSetReservedDoublePunctuator` that
    /// must be escaped in a `v`-mode class.
    InvalidClassSetCharacter = "invalid-class-set-character" => "Invalid set character in character class",

    /// The `d` flag (stage X3).
    UnsupportedHasIndices = "unsupported-flag-d" => "the d flag (hasIndices) is not supported yet",
    /// The `v` flag (stage X4).
    UnsupportedUnicodeSets = "unsupported-flag-v" => "the v flag (unicodeSets) is not supported yet",
    /// `(?<name>…)` (stage X3).
    UnsupportedNamedGroup = "unsupported-named-group" => "named capture groups are not supported yet",
    /// `\k<name>` (stage X3).
    UnsupportedNamedReference = "unsupported-named-reference" => "named backreferences are not supported yet",
    /// `(?<=…)` / `(?<!…)` (stage X3).
    UnsupportedLookbehind = "unsupported-lookbehind" => "lookbehind assertions are not supported yet",
    /// `\p{…}` / `\P{…}` (stage X4).
    UnsupportedPropertyEscape = "unsupported-property-escape" => "Unicode property escapes are not supported yet",
    /// `(?ims-ims:…)` (stage X3).
    UnsupportedModifiers = "unsupported-modifiers" => "modifiers are not supported yet",
}

impl SyntaxIssue {
    /// The issue with reason id `id`.
    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|issue| issue.id() == id)
    }

    /// Whether this is a construct of a later stage (a valid pattern the
    /// interim engine refuses), not a `SyntaxError`.
    pub const fn is_not_supported(self) -> bool {
        matches!(
            self,
            Self::UnsupportedHasIndices
                | Self::UnsupportedUnicodeSets
                | Self::UnsupportedNamedGroup
                | Self::UnsupportedNamedReference
                | Self::UnsupportedLookbehind
                | Self::UnsupportedPropertyEscape
                | Self::UnsupportedModifiers
        )
    }

    /// The full diagnostic for pattern `source` with `flags`: the
    /// `SyntaxError` message of `new RegExp(source, flags)` and the literal's
    /// compile error (§4.3, §4.4).
    pub fn render(self, source: &str, flags: &str) -> String {
        if self == Self::InvalidFlags {
            format!("Invalid flags supplied to RegExp constructor '{flags}'")
        } else if self.is_not_supported() {
            format!("regular expression /{source}/{flags}: {}", self.message())
        } else {
            format!(
                "Invalid regular expression: /{source}/{flags}: {}",
                self.message()
            )
        }
    }
}
