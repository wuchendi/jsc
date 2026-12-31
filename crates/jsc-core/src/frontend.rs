//! Compiler frontend: parse JavaScript or TypeScript source text into an swc
//! AST.
//!
//! This module wraps the [`swc_ecma_parser`] so that a `&str` of source can be
//! turned into a [`swc_ecma_ast::Program`]. TypeScript input has its types
//! stripped here, so later compiler passes only ever see plain ECMAScript.

use swc_common::{
    BytePos, FileName, GLOBALS, Globals, Mark, SourceFile, SourceMap, Span, Spanned, sync::Lrc,
};
use swc_ecma_ast::{
    ArrowExpr, AutoAccessor, AwaitExpr, ClassMethod, ClassProp, ForOfStmt, ForStmt, Function,
    GetterProp, Ident, IdentName, MetaPropExpr, MetaPropKind, MethodProp, Module, ModuleExportName,
    ModuleItem, NamedExport, PrivateMethod, PrivateName, PrivateProp, SetterProp, Str, TaggedTpl,
    Tpl, UsingDecl,
};
use swc_ecma_parser::{
    EsSyntax, Parser, StringInput, Syntax, TsSyntax,
    error::{Error, SyntaxError},
    lexer::Lexer,
};
use swc_ecma_transforms_base::resolver;
use swc_ecma_transforms_typescript::strip;
use swc_ecma_visit::{Visit, VisitWith};

use crate::error::CompileError;

pub use swc_ecma_ast::Program;

/// Source language accepted by [`parse`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dialect {
    /// ECMAScript.
    Js,
    /// TypeScript (no TSX); types are stripped before returning.
    Ts,
}

/// The goal symbol [`parse`] parses a source with (design/modules.md §2.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Goal {
    /// `Script`, unless the source uses module syntax: an import / export
    /// declaration, `import.meta` or a top-level `await`.
    Detect,
    /// `Script`.
    Script,
    /// `Module`.
    Module,
}

/// The source texts of one compilation: every span locates its file.
#[derive(Default)]
pub struct Sources {
    map: SourceMap,
    /// Each file with its name in diagnostics.
    files: Vec<(String, Lrc<SourceFile>)>,
}

impl std::fmt::Debug for Sources {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let labels = self.files.iter().map(|(label, _)| label);
        f.debug_list().entries(labels).finish()
    }
}

impl Sources {
    /// Parse `src`, named `label` in diagnostics, in `dialect` with `goal`
    /// into an swc [`Program`].
    ///
    /// The returned [`swc_ecma_ast::Program`] is swc's top-level AST node — a
    /// `Module` or a `Script` per `goal` — and is always plain ECMAScript:
    /// [`Dialect::Ts`] input is run through swc's resolver and TypeScript strip
    /// pass. Both fatal and recoverable swc parse errors reject the source as a
    /// spanned [`CompileError`] rather than panicking or silently accepting
    /// invalid input.
    ///
    /// # Errors
    ///
    /// The first syntax error of `src`.
    pub fn parse(
        &mut self,
        label: &str,
        src: &str,
        dialect: Dialect,
        goal: Goal,
    ) -> anyhow::Result<Program> {
        let fm = self
            .map
            .new_source_file(Lrc::new(FileName::Anon), src.to_string());
        self.files.push((label.to_owned(), fm.clone()));
        let src: &str = &fm.src;

        let syntax = match dialect {
            // `using` / `await using` declarations (DESIGN.md §7.10.1); the
            // TypeScript syntax always accepts them.
            Dialect::Js => Syntax::Es(EsSyntax {
                explicit_resource_management: true,
                import_attributes: true,
                ..EsSyntax::default()
            }),
            Dialect::Ts => Syntax::Typescript(TsSyntax::default()),
        };
        let mut program = match goal {
            Goal::Detect => parse_detecting(syntax, &fm),
            Goal::Script => parse_goal(syntax, &fm, false),
            Goal::Module => parse_goal(syntax, &fm, true),
        }
        // swc's error carries a source span and a message, so it takes the same
        // spanned-diagnostic path as a codegen rejection.
        .map_err(|e| CompileError::spanned(e.span(), e.kind().msg().into_owned()))?;
        check_async_methods(&program, src, fm.start_pos)?;
        check_source_text(&program, src, fm.start_pos)?;
        if dialect == Dialect::Ts {
            GLOBALS.set(&Globals::new(), || {
                let unresolved_mark = Mark::new();
                let top_level_mark = Mark::new();
                program.mutate(resolver(unresolved_mark, top_level_mark, true));
                program.mutate(strip(unresolved_mark, top_level_mark));
            });
        }
        Ok(program)
    }

    /// The compile error `err` as shown to the user: a spanned
    /// [`CompileError`] is its rendered caret block, anything else its message.
    pub fn render(&self, err: &anyhow::Error) -> String {
        let block = err.downcast_ref::<CompileError>().and_then(|error| {
            let span = error.span?;
            let (label, file) = self
                .files
                .iter()
                .rev()
                .find(|(_, file)| file.start_pos <= span.lo)?;
            let offset = |pos: BytePos| {
                usize::try_from(pos.0.saturating_sub(file.start_pos.0)).unwrap_or(usize::MAX)
            };
            Some(crate::error::render(
                &file.src,
                label,
                &error.msg,
                offset(span.lo),
                offset(span.hi),
            ))
        });
        block.unwrap_or_else(|| format!("{err:#}"))
    }
}

/// [`Sources::parse`] of a single source.
///
/// # Errors
///
/// As [`Sources::parse`].
pub fn parse(src: &str, dialect: Dialect, goal: Goal) -> anyhow::Result<Program> {
    Sources::default().parse("<source>", src, dialect, goal)
}

/// Parse `fm` as a `Module` or a `Script`. A fatal error wins (it is the most
/// relevant); otherwise swc may have collected recoverable errors (e.g.
/// strict-mode early errors), and the first one rejects the program.
fn parse_goal(syntax: Syntax, fm: &SourceFile, module: bool) -> Result<Program, Error> {
    let lexer = Lexer::new(
        syntax,
        swc_ecma_ast::EsVersion::default(),
        StringInput::from(fm),
        None,
    );
    let mut parser = Parser::new_from(lexer);
    let program = if module {
        parser.parse_module().map(Program::Module)
    } else {
        parser.parse_script().map(Program::Script)
    }?;
    match parser.take_errors().into_iter().next() {
        Some(e) => Err(e),
        None => Ok(program),
    }
}

/// Parse `fm` with [`Goal::Detect`]: as a `Script`, and when that fails on
/// module syntax, as a `Module`.
fn parse_detecting(syntax: Syntax, fm: &SourceFile) -> Result<Program, Error> {
    let error = match parse_goal(syntax, fm, false) {
        Ok(program) => return Ok(program),
        Err(error) => error,
    };
    let module = parse_goal(syntax, fm, true);
    match (&module, error.kind()) {
        (_, SyntaxError::ImportExportInScript | SyntaxError::ImportMetaInScript) => module,
        (Ok(Program::Module(m)), _) if uses_module_syntax(m) => module,
        _ => Err(error),
    }
}

/// Whether `module` uses syntax only a module has: an import / export
/// declaration, `import.meta` or a top-level `await`.
fn uses_module_syntax(module: &Module) -> bool {
    let declares = |item: &ModuleItem| matches!(item, ModuleItem::ModuleDecl(_));
    let scan = ModuleScan::of(module);
    module.body.iter().any(declares) || scan.import_meta || scan.awaits
}

/// Whether `program` is a module with a top-level `await`, `for await` or
/// `await using` (`[[HasTLA]]`).
pub(crate) fn has_top_level_await(program: &Program) -> bool {
    matches!(program, Program::Module(module) if ModuleScan::of(module).awaits)
}

/// The module-only syntax inside a module's items.
#[derive(Default)]
struct ModuleScan {
    import_meta: bool,
    /// A top-level `await`, `for await` or `await using`.
    awaits: bool,
    /// Nesting depth of functions (`await` there is not top-level).
    depth: u32,
}

impl ModuleScan {
    fn of(module: &Module) -> Self {
        let mut scan = Self::default();
        module.visit_with(&mut scan);
        scan
    }

    fn nested<T: VisitWith<Self>>(&mut self, node: &T) {
        self.depth += 1;
        node.visit_children_with(self);
        self.depth -= 1;
    }
}

impl Visit for ModuleScan {
    fn visit_meta_prop_expr(&mut self, node: &MetaPropExpr) {
        self.import_meta |= node.kind == MetaPropKind::ImportMeta;
    }
    fn visit_await_expr(&mut self, node: &AwaitExpr) {
        self.awaits |= self.depth == 0;
        node.visit_children_with(self);
    }
    fn visit_for_of_stmt(&mut self, node: &ForOfStmt) {
        self.awaits |= node.is_await && self.depth == 0;
        node.visit_children_with(self);
    }
    fn visit_using_decl(&mut self, node: &UsingDecl) {
        self.awaits |= node.is_await && self.depth == 0;
        node.visit_children_with(self);
    }
    fn visit_function(&mut self, node: &Function) {
        self.nested(node);
    }
    fn visit_arrow_expr(&mut self, node: &ArrowExpr) {
        self.nested(node);
    }
}

#[cfg(test)]
mod tests;

/// Reject an `async` method whose `async` is followed by a line terminator
/// before its name (`async [no LineTerminator here] PropertyName`), which
/// swc accepts: the `SyntaxError` points at the method name.
fn check_async_methods(program: &Program, src: &str, start: BytePos) -> anyhow::Result<()> {
    /// Collects the name span of each async method.
    struct Scan(Vec<Span>);
    impl Visit for Scan {
        fn visit_method_prop(&mut self, node: &MethodProp) {
            if node.function.is_async {
                self.0.push(node.key.span());
            }
            node.visit_children_with(self);
        }
        fn visit_class_method(&mut self, node: &ClassMethod) {
            if node.function.is_async {
                self.0.push(node.key.span());
            }
            node.visit_children_with(self);
        }
    }
    let mut scan = Scan(Vec::new());
    program.visit_with(&mut scan);
    for key in scan.0 {
        let end = usize::try_from((key.lo - start).0).unwrap_or(usize::MAX);
        if line_break_after_async(src.get(..end).unwrap_or_default()) {
            return Err(CompileError::spanned(
                key,
                "no line terminator is allowed between `async` and the method name",
            )
            .into());
        }
    }
    Ok(())
}

/// Whether the source `head` before an async method's name ends with `async`
/// followed by whitespace, comments and an optional `*` that contain a line
/// terminator.
fn line_break_after_async(head: &str) -> bool {
    let is_break = |c: char| matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}');
    let mut rest = head;
    let mut broke = false;
    loop {
        let trimmed = rest.trim_end_matches(|c: char| c.is_whitespace() || c == '*');
        broke |= rest[trimmed.len()..].contains(is_break);
        rest = trimmed;
        match rest
            .strip_suffix("*/")
            .and_then(|r| r.rfind("/*").map(|at| &r[..at]))
        {
            Some(before) => {
                broke |= rest[before.len()..].contains(is_break);
                rest = before;
            }
            None => break,
        }
    }
    broke && rest.ends_with("async")
}

/// Reject the early errors only visible in the source text, which swc's
/// lexer lets through (all code is strict):
///
/// - an identifier spelled with a `\u` escape whose name is a reserved word
///   (`var \u{62}reak`), whose first character is not an `IdentifierStart`
///   (`var \u200D`), or whose `\u{…}` escape holds a `_` (an
///   `IdentifierName` is checked for the last two only);
/// - an escape in a modifier before a member name (`g\u0065t m(){}`,
///   `st\u0061tic m(){}`) or in a meta property (`import.m\u0065ta`);
/// - in a string literal or an untagged template, a `\8` / `\9`, a `\0`
///   followed by a decimal digit, a legacy octal escape, or a `_` in a
///   `\u{…}` escape;
/// - a missing `;` after a `for` statement's condition (`for (a; b\n)`: ASI
///   never inserts a `;` in a `for` head), or after an `export { … }` whose
///   next token is on the same line.
fn check_source_text(program: &Program, src: &str, start: BytePos) -> anyhow::Result<()> {
    let mut scan = SourceScan {
        src,
        start,
        module: matches!(program, Program::Module(_)),
        error: None,
    };
    program.visit_with(&mut scan);
    scan.error.map_or(Ok(()), |e| Err(e.into()))
}

/// The visitor of [`check_source_text`].
struct SourceScan<'a> {
    src: &'a str,
    start: BytePos,
    /// Whether the program is a module (`await` is reserved).
    module: bool,
    /// The first error found.
    error: Option<CompileError>,
}

impl SourceScan<'_> {
    fn fail(&mut self, span: Span, msg: String) {
        if self.error.is_none() {
            self.error = Some(CompileError::spanned(span, msg));
        }
    }

    /// The byte offset of `pos` in the source.
    fn offset(&self, pos: BytePos) -> usize {
        usize::try_from((pos - self.start).0).unwrap_or(usize::MAX)
    }

    /// The source text from `lo` to `hi` (empty for a synthesized span).
    fn text(&self, lo: BytePos, hi: BytePos) -> &str {
        if lo < self.start {
            return "";
        }
        self.src
            .get(self.offset(lo)..self.offset(hi))
            .unwrap_or_default()
    }

    /// Check an identifier spelled at `span` naming `sym`; `reference` for an
    /// `Identifier` (a reference, binding or label), which must not be a
    /// reserved word.
    fn name(&mut self, span: Span, sym: &str, reference: bool) {
        let text = self.text(span.lo, span.hi);
        if !text.contains('\\') {
            return;
        }
        if unicode_escape_has_separator(text) {
            self.fail(span, "Invalid unicode escape".to_owned());
        } else if !sym.chars().next().is_some_and(Ident::is_valid_start) {
            self.fail(span, format!("invalid identifier start in `{text}`"));
        } else if reference && (is_reserved_word(sym) || (self.module && sym == "await")) {
            self.fail(
                span,
                format!("Unexpected escape sequence in reserved word: {sym}"),
            );
        }
    }

    /// Reject an escape in the modifiers (`get`, `set`, `static`, `async`,
    /// `accessor`) between a member's start `lo` and its name `key`.
    fn modifiers(&mut self, lo: BytePos, key: Span) {
        if lo >= key.lo {
            return;
        }
        let mut rest = self.text(lo, key.lo);
        loop {
            let mut chars = skip_trivia(rest).chars();
            match chars.next() {
                None => return,
                Some('\\') => {
                    self.fail(
                        Span::new(lo, key.lo),
                        "Unexpected escape sequence in keyword".to_owned(),
                    );
                    return;
                }
                Some(_) => rest = chars.as_str(),
            }
        }
    }
}

impl Visit for SourceScan<'_> {
    fn visit_meta_prop_expr(&mut self, node: &MetaPropExpr) {
        // The name ends the node; a comment may come before it.
        let text = self.text(node.span.lo, node.span.hi);
        let mut parts = text.rsplit(|c: char| c.is_whitespace() || matches!(c, '.' | '/'));
        if parts.next().is_some_and(|name| name.contains('\\')) {
            self.fail(
                node.span,
                "Unexpected escape sequence in keyword".to_owned(),
            );
        }
    }

    fn visit_ident(&mut self, node: &Ident) {
        self.name(node.span, &node.sym, true);
    }

    fn visit_ident_name(&mut self, node: &IdentName) {
        self.name(node.span, &node.sym, false);
    }

    fn visit_module_export_name(&mut self, node: &ModuleExportName) {
        // An exported / imported name is an `IdentifierName`
        // (`export { a as default }`).
        if let ModuleExportName::Ident(ident) = node {
            self.name(ident.span, &ident.sym, false);
        }
    }

    fn visit_named_export(&mut self, node: &NamedExport) {
        let after = self
            .src
            .get(self.offset(node.span.hi)..)
            .unwrap_or_default();
        let rest = skip_trivia(after);
        let terminated = self.text(node.span.lo, node.span.hi).ends_with(';')
            || rest.is_empty()
            || rest.starts_with(';')
            || after[..after.len() - rest.len()].contains(['\n', '\r', '\u{2028}', '\u{2029}']);
        if !terminated {
            self.fail(
                node.span,
                "expected `;` after an `export` declaration".to_owned(),
            );
        }
        node.visit_children_with(self);
    }

    fn visit_private_name(&mut self, node: &PrivateName) {
        if unicode_escape_has_separator(self.text(node.span.lo, node.span.hi)) {
            self.fail(node.span, "Invalid unicode escape".to_owned());
        }
    }

    fn visit_getter_prop(&mut self, node: &GetterProp) {
        self.modifiers(node.span.lo, node.key.span());
        node.visit_children_with(self);
    }

    fn visit_setter_prop(&mut self, node: &SetterProp) {
        self.modifiers(node.span.lo, node.key.span());
        node.visit_children_with(self);
    }

    fn visit_method_prop(&mut self, node: &MethodProp) {
        self.modifiers(node.function.span.lo, node.key.span());
        node.visit_children_with(self);
    }

    fn visit_class_method(&mut self, node: &ClassMethod) {
        self.modifiers(node.span.lo, node.key.span());
        node.visit_children_with(self);
    }

    fn visit_private_method(&mut self, node: &PrivateMethod) {
        self.modifiers(node.span.lo, node.key.span);
        node.visit_children_with(self);
    }

    fn visit_class_prop(&mut self, node: &ClassProp) {
        self.modifiers(node.span.lo, node.key.span());
        node.visit_children_with(self);
    }

    fn visit_private_prop(&mut self, node: &PrivateProp) {
        self.modifiers(node.span.lo, node.key.span);
        node.visit_children_with(self);
    }

    fn visit_auto_accessor(&mut self, node: &AutoAccessor) {
        self.modifiers(node.span.lo, node.key.span());
        node.visit_children_with(self);
    }

    fn visit_str(&mut self, node: &Str) {
        let Some(raw) = &node.raw else { return };
        match escape_error(raw) {
            Some(Escape::NonOctalDecimal) => self.fail(
                node.span,
                "`\\8` and `\\9` escapes are not allowed in strict mode".to_owned(),
            ),
            Some(Escape::LegacyOctal) => self.fail(
                node.span,
                "Legacy octal escape is not permitted in strict mode".to_owned(),
            ),
            Some(Escape::Separator) => self.fail(node.span, "Invalid unicode escape".to_owned()),
            None => {}
        }
    }

    fn visit_tpl(&mut self, node: &Tpl) {
        for quasi in &node.quasis {
            if escape_error(&quasi.raw).is_some() {
                self.fail(
                    quasi.span,
                    "invalid escape sequence in a template literal".to_owned(),
                );
            }
        }
        node.exprs.visit_with(self);
    }

    fn visit_tagged_tpl(&mut self, node: &TaggedTpl) {
        // A tagged template's invalid escapes give an `undefined` cooked
        // string, not an error.
        node.tag.visit_with(self);
        node.tpl.exprs.visit_with(self);
    }

    fn visit_for_stmt(&mut self, node: &ForStmt) {
        if let Some(test) = &node.test {
            let hi = test.span().hi;
            let after = self.src.get(self.offset(hi)..).unwrap_or_default();
            if hi >= self.start && !skip_trivia(after).starts_with(';') {
                self.fail(
                    test.span(),
                    "expected `;` after the condition of a `for` statement".to_owned(),
                );
            }
        }
        node.visit_children_with(self);
    }
}

/// The reserved words of strict code (`await` aside, reserved in modules).
fn is_reserved_word(name: &str) -> bool {
    matches!(
        name,
        "break"
            | "case"
            | "catch"
            | "class"
            | "const"
            | "continue"
            | "debugger"
            | "default"
            | "delete"
            | "do"
            | "else"
            | "enum"
            | "export"
            | "extends"
            | "false"
            | "finally"
            | "for"
            | "function"
            | "if"
            | "import"
            | "in"
            | "instanceof"
            | "new"
            | "null"
            | "return"
            | "super"
            | "switch"
            | "this"
            | "throw"
            | "true"
            | "try"
            | "typeof"
            | "var"
            | "void"
            | "while"
            | "with"
            | "yield"
            | "let"
            | "static"
            | "implements"
            | "interface"
            | "package"
            | "private"
            | "protected"
            | "public"
    )
}

/// Whether a `\u{…}` escape in `text` holds a `_` (numeric separators are
/// not part of `CodePoint`).
fn unicode_escape_has_separator(text: &str) -> bool {
    text.split("\\u{")
        .skip(1)
        .any(|rest| rest.split('}').next().is_some_and(|hex| hex.contains('_')))
}

/// An escape that strict string literals and untagged templates reject.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Escape {
    /// `\8` or `\9`.
    NonOctalDecimal,
    /// `\0` followed by a decimal digit, or `\1` .. `\7`.
    LegacyOctal,
    /// A `_` in a `\u{…}` escape.
    Separator,
}

/// The first rejected escape in the raw text of a string literal or
/// template chunk.
fn escape_error(raw: &str) -> Option<Escape> {
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            continue;
        }
        match chars.next() {
            Some('8' | '9') => return Some(Escape::NonOctalDecimal),
            Some('0') if chars.peek().is_some_and(char::is_ascii_digit) => {
                return Some(Escape::LegacyOctal);
            }
            Some('1'..='7') => return Some(Escape::LegacyOctal),
            Some('u') if chars.peek() == Some(&'{') => {
                for c in chars.by_ref() {
                    match c {
                        '}' => break,
                        '_' => return Some(Escape::Separator),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    None
}

/// `text` with its leading white space, line terminators and comments
/// removed.
fn skip_trivia(mut text: &str) -> &str {
    loop {
        let trimmed = text.trim_start_matches(|c: char| c.is_whitespace() || c == '\u{FEFF}');
        if let Some(rest) = trimmed.strip_prefix("//") {
            text = rest
                .find(['\n', '\r', '\u{2028}', '\u{2029}'])
                .map_or("", |at| &rest[at..]);
        } else if let Some(rest) = trimmed.strip_prefix("/*") {
            text = rest.find("*/").map_or("", |at| &rest[at + 2..]);
        } else {
            return trimmed;
        }
    }
}
