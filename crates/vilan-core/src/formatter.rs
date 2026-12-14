//! The source formatter behind `vilan fmt`: it reparses a file and reprints the
//! AST in canonical style (tab indentation, normalized spacing and blank lines),
//! reattaching the comments the lexer drops as trivia.
//!
//! Safety: reprinting from the AST could, given a bug, silently change a program.
//! So `format` re-lexes its own output and checks the token stream matches the
//! input's (ignoring spans, whitespace, and comments), and then re-PARSES it, so
//! a printer bug cannot write a file that does not read back (E209); on any
//! failure it returns the source unchanged rather than risk corrupting the file.
//! [`verify_reprint`] is where both checks live and why they are two.

use std::borrow::Cow;
use std::cell::Cell;

use crate::node::{
    ANONYMOUS_TYPE_BINDER, BinaryOp, Convention, EVERY_IMPL_SUBJECT, ExportScope, Exposure,
    ExternBinding, Func, GLOB_IMPORT_LEAF, GenericArguments, GenericParameters, If, IfSpelling,
    ImplSelector, ImportBranch, ImportModifier, ImportTail, ItemLabels, Node, NodeIfBranch,
    NodeList, Pattern, StructInitializerField,
};
use crate::span::{Span, Spanned};
use crate::token::Token;

mod comment_reflow;

/// The comment markers a paragraph may be written with — the reflow module's
/// list, re-exported here because the paragraph GROUPING needs it too (a bare
/// `//` is a paragraph break).
use comment_reflow::MARKERS as MARKER_SPELLINGS;

thread_local! {
    /// How many whole-buffer parses ([`parse`]) this thread has paid so far —
    /// the formatter's unit of real work, and what made a bare scope
    /// completion cost ~20 member completions before E83 (`insert_import`
    /// re-parsed the buffer per auto-import candidate,
    /// `proposals/proposal/playground-completion.md` §9).
    static BUFFER_PARSES: Cell<u64> = const { Cell::new(0) };
}

/// The number of whole-buffer parses this thread's formatter has performed —
/// an instrumentation probe (E83), not a behavior surface. Monotonic: read a
/// snapshot before and after the work under test and assert on the
/// difference, the way the E23 leak tally is read. The pins that hold a
/// completion request to ONE buffer parse (however many auto-import
/// candidates it shapes) are what this exists for.
pub fn buffer_parse_count() -> u64 {
    BUFFER_PARSES.with(Cell::get)
}

/// Extracts `//` line comments from `source` as `(span, text)` in source order.
/// `text` keeps the leading `//` and is trimmed of trailing whitespace. String
/// literals are skipped so a `//` inside a string isn't taken for a comment.
pub fn extract_comments(source: &str) -> Vec<(Span, &str)> {
    let bytes = source.as_bytes();
    let mut comments = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'"' => {
                index += 1;
                while index < bytes.len() && bytes[index] != b'"' {
                    index += if bytes[index] == b'\\' { 2 } else { 1 };
                }
                index += 1;
            }
            b'/' if bytes.get(index + 1) == Some(&b'/') => {
                let start = index;
                while index < bytes.len() && bytes[index] != b'\n' {
                    index += 1;
                }
                let text = source[start..index].trim_end();
                comments.push((Span::new((), start..start + text.len()), text));
            }
            _ => index += 1,
        }
    }
    comments
}

/// The lexer's token stream with spans stripped — the formatter's notion of "the
/// same code", used to check a reprint didn't change anything but trivia.
fn code_tokens(source: &str) -> Option<Vec<Token<'_>>> {
    Some(
        code_tokens_spanned(source)?
            .into_iter()
            .map(|(token, _)| token)
            .collect(),
    )
}

/// [`code_tokens`] with the spans kept — the source side of the net, where a
/// decline has to say WHERE (E210). The reprint side never needs them: its
/// spans point into a text the reader cannot see.
fn code_tokens_spanned(source: &str) -> Option<Vec<Spanned<Token<'_>>>> {
    let (tokens, lex_errors) = crate::lexing::tokenize(source);
    lex_errors.is_empty().then_some(tokens)
}

/// The formatter's token-level canonicalization, used to check a reprint changed
/// nothing but trivia and the canonical orders. Order-insensitivities
/// are folded in so the safety check accepts them: insignificant trailing commas
/// (dropped), a declaration head's markers — its attributes and keywords —
/// written in any order (put into THE order, B536), the canonical ordering of a
/// top-level import run (see the
/// canonical-import-order section below), the canonical ordering of an ELEMENT
/// HEAD's items (see the canonical-element-head-order section), the canonical
/// ordering of an `on` HEAD's condition values (see the canonical-on-head-order
/// section), the canonical ordering of a `style()` builder chain's links (see the
/// canonical-style-chain-order section), and the canonical ordering of a `css`
/// block's items (see the canonical-css-block-order section). Everything else
/// must match token for token, so the net still catches every *other*
/// reordering.
///
/// The css pass runs LAST so that a `style()` chain inside a hole is already
/// canonical when a block's items are permuted around it — the block scan then
/// moves whole, already-canonical items.
fn normalize(tokens: Vec<Token<'_>>) -> Vec<Token<'_>> {
    sort_css_blocks(sort_style_chains(sort_on_heads(sort_element_heads(
        sort_import_runs(&hoist_export_all_markers(drop_redundant_import_aliases(
            canonicalize_declaration_clauses(drop_anonymous_binder_keywords(
                collapse_field_shorthands(canonicalize_marker_heads(drop_redundant_view_prefixes(
                    drop_ascribed_closure_parens(drop_trailing_commas(tokens)),
                ))),
            )),
        ))),
    ))))
}

/// Drops the parentheses around a closure type right after `as` — `x as
/// (|i32| i32)` is `x as |i32| i32` — so the safety net accepts the printer
/// parenthesizing every ascribed closure type (B571 §10, Q9 RULED). The
/// pair is found by depth from the `(` that follows `as` and opens with a
/// closure type's first token (`|`, `||`, `async`, `sync`); both streams are
/// folded alike, so a CALL of a function named `as` with a closure argument
/// (`as(|x| x)`) folds identically on both sides and still compares.
fn drop_ascribed_closure_parens(tokens: Vec<Token<'_>>) -> Vec<Token<'_>> {
    let mut dropped: Vec<bool> = vec![false; tokens.len()];
    for index in 0..tokens.len() {
        if tokens[index] != Token::Ident("as") || tokens.get(index + 1) != Some(&Token::Ctrl('(')) {
            continue;
        }
        let closure = matches!(
            tokens.get(index + 2),
            Some(Token::Op("|" | "||") | Token::Async | Token::Ident("sync"))
        );
        // `as (x: T)` is a one-slot LABELLED tuple (B569), no group: its
        // parentheses are its syntax, as a tuple's comma is.
        if matches!(tokens.get(index + 2), Some(Token::Ident(_)))
            && tokens.get(index + 3) == Some(&Token::Op(":"))
        {
            continue;
        }
        // The matching `)`, and whether the group holds a comma of its own
        // (a tuple type, `as (A, B)`, whose parentheses are its syntax) —
        // commas inside a nested group or a generic list are the inner
        // type's.
        let mut depth = 0usize;
        let mut angles = 0usize;
        let mut comma = false;
        let mut close = None;
        for (at, token) in tokens.iter().enumerate().skip(index + 1) {
            match token {
                Token::Ctrl('(') => depth += 1,
                Token::Ctrl('<') => angles += 1,
                Token::Ctrl('>') => angles = angles.saturating_sub(1),
                Token::Ctrl(',') if depth == 1 && angles == 0 => comma = true,
                Token::Ctrl(')') => {
                    depth -= 1;
                    if depth == 0 {
                        close = Some(at);
                        break;
                    }
                }
                _ => {}
            }
        }
        // A closure type's parentheses (§10's printing), or a ONE-type group
        // `as (T)` (§10: printed `as T` unless it is the `<` escape) — both
        // streams fold alike, so either spelling compares to the other.
        if let Some(close) = close
            && (closure || !comma)
        {
            dropped[index + 1] = true;
            dropped[close] = true;
        }
    }
    tokens
        .into_iter()
        .zip(dropped)
        .filter_map(|(token, drop)| (!drop).then_some(token))
        .collect()
}

/// Drops a parameter's view prefix that its type already states — `&x: &i32`
/// is `x: &i32`, `&mut x: &mut T` is `x: &mut T` — so the safety net accepts
/// the printer writing the convention once, in the type (B507: a closure
/// parameter `|&x: &i32|` declined the whole file). A prefix the type does
/// not repeat (`&x: &mut T`, where the prefix wins) is left for the printer
/// to keep, and both streams then carry it.
///
/// Recognized by SHAPE, at a parameter's head — right after a `(`, a `,` or
/// a closure's `|` — where `&` can only be a convention: `& NAME : & T` with
/// `T` not `mut`, and `& mut NAME : & mut`. An expression never puts `NAME :`
/// after a `&`. Runs over both streams.
fn drop_redundant_view_prefixes(tokens: Vec<Token<'_>>) -> Vec<Token<'_>> {
    let mut result: Vec<Token<'_>> = Vec::with_capacity(tokens.len());
    let mut index = 0;
    while index < tokens.len() {
        let at_parameter_head =
            matches!(result.last(), Some(Token::Ctrl('(' | ',') | Token::Op("|")));
        if at_parameter_head && tokens[index] == Token::Op("&") {
            let (prefix, mutable) = if tokens.get(index + 1) == Some(&Token::Mut) {
                (2, true)
            } else {
                (1, false)
            };
            let name = index + prefix;
            let redundant = matches!(tokens.get(name), Some(Token::Ident(_)))
                && tokens.get(name + 1) == Some(&Token::Op(":"))
                && tokens.get(name + 2) == Some(&Token::Op("&"))
                && (tokens.get(name + 3) == Some(&Token::Mut)) == mutable;
            if redundant {
                index = name;
                continue;
            }
        }
        result.push(tokens[index].clone());
        index += 1;
    }
    result
}

/// Puts a declaration head's marker run — its attribute groups and its
/// keywords, `export (in PATH)?` included — into THE order (B485 §6.2, B536:
/// the attributes by `parsing::attribute_rank`, then `export`,
/// `const`|`lazy`, `async`, `external`|`macro`) in BOTH streams, so the safety
/// net accepts the printer writing the head the parser read, whatever order
/// it was written in: `[internal(..)] [deprecated(..)] fun` (warned), `export
/// [must_use] fun` and `async [platform(..)] fun` (refused, and still read —
/// [`parse`] formats a source whose only errors are marker-order ones). The
/// parser reorders the same run before a production reads it
/// (`Parser::canonicalize_marker_run`), through the same scanner
/// ([`crate::parsing::marker_run_in_written_order`]).
///
/// Recognized where a statement can begin (the stream's start, or after a
/// `;`, `{` or `}`): two or more units ending at a declaration word — never
/// at a `;` or an operator, so `[a][b];`, a list indexed by a list, is
/// untouched. A stable relocation of whole units: the net still sees every
/// attribute and keyword survive.
fn canonicalize_marker_heads(tokens: Vec<Token<'_>>) -> Vec<Token<'_>> {
    let mut result: Vec<Token<'_>> = Vec::with_capacity(tokens.len());
    let mut index = 0;
    while index < tokens.len() {
        let at_statement_head = matches!(result.last(), None | Some(Token::Ctrl(';' | '{' | '}')));
        if at_statement_head
            && let Some((units, word_at)) =
                crate::parsing::marker_run_in_written_order(&tokens, index)
        {
            for unit in units {
                result.extend(tokens[unit].iter().cloned());
            }
            index = word_at;
            continue;
        }
        result.push(tokens[index].clone());
        index += 1;
    }
    result
}

/// Moves every bare `export *;` to the FRONT of the token stream, so the safety
/// net accepts the printer giving the marker its canonical place (E181) while
/// still checking that the markers a file wrote all survive the reprint.
///
/// A relocation, deliberately, rather than a deletion. Dropping the three
/// tokens from both streams would also accept a reprint that LOST the marker —
/// a module-wide export silently deleted — and the net exists precisely to
/// catch that class. Hoisting them all to one canonical position makes the two
/// streams agree about where the marker is without making them agree about
/// whether it is there: the count travels, and every other token keeps its
/// order.
///
/// The one thing it gives up is a marker crossing a `mod` boundary, since the
/// hoist does not respect block structure. That is the same concession
/// [`sort_import_runs`] makes about a run's members, and the printer's move is
/// TOP-LEVEL only, so nothing it does can reach the case.
///
/// `export *;` is the only production that lexes to this triple — the parser
/// takes the `;` in its lookahead for exactly that reason (`export * helper;`
/// is a deref, B321) — so the scan cannot mistake anything else for it.
fn hoist_export_all_markers(tokens: Vec<Token<'_>>) -> Vec<Token<'_>> {
    let mut markers = 0usize;
    let mut rest: Vec<Token<'_>> = Vec::with_capacity(tokens.len());
    let mut index = 0;
    while index < tokens.len() {
        if tokens[index] == Token::Export
            && tokens.get(index + 1) == Some(&Token::Op("*"))
            && tokens.get(index + 2) == Some(&Token::Ctrl(';'))
        {
            markers += 1;
            index += 3;
            continue;
        }
        rest.push(tokens[index].clone());
        index += 1;
    }
    if markers == 0 {
        return rest;
    }
    let mut result = Vec::with_capacity(rest.len() + markers * 3);
    for _ in 0..markers {
        result.push(Token::Export);
        result.push(Token::Op("*"));
        result.push(Token::Ctrl(';'));
    }
    result.extend(rest);
    result
}

/// Drops the `type` keyword in front of an ANONYMOUS binder — `type _` is `_`
/// (B294) — so the safety check accepts the formatter canonicalizing the one
/// into the other.
///
/// A deletion rather than a reordering, which is why it has to be folded in
/// here at all: the net is token-for-token, so the printer's canonical `_`
/// would otherwise fail to match the written `type _` and `format` would hand
/// the source back unchanged.
///
/// The reduction is exact, not a concession. `type` reaches the lexer in
/// exactly two productions, and the keyword carries no meaning in front of `_`
/// in either. In a TYPE position it routes to the binder production, which `_`
/// now reaches on its own. In a declared generic list (`fun f<type _>`) it sets
/// `GenericParameter::is_type`, and nothing past the parser reads that flag
/// except this printer — so the two spellings are one parameter there too.
///
/// Like [`drop_trailing_commas`] and [`collapse_field_shorthands`], it runs
/// over BOTH streams, so the form reduces identically on each and the net still
/// catches every other change.
fn drop_anonymous_binder_keywords(tokens: Vec<Token<'_>>) -> Vec<Token<'_>> {
    let mut result: Vec<Token<'_>> = Vec::with_capacity(tokens.len());
    let mut index = 0;
    while index < tokens.len() {
        if tokens[index] == Token::Type
            && tokens.get(index + 1) == Some(&Token::Ident(ANONYMOUS_TYPE_BINDER))
        {
            index += 1;
            continue;
        }
        result.push(tokens[index].clone());
        index += 1;
    }
    result
}

/// Drops an import alias that renames a name to ITSELF — `import a::b as b;` is
/// `import a::b;` — so the safety check accepts the formatter canonicalizing one
/// into the other (E145's formatter third).
///
/// Recognized by shape, inside an import statement only: the three-token run
/// `IDENT "as" IDENT` with both names equal, between an `import`/`use` head and
/// its `;`. `as` reaches the lexer as a plain identifier and appears in exactly
/// one production, so the statement bound is belt and braces rather than
/// necessity — but it is what makes the pass unable to touch anything else.
///
/// An alias that renames to a DIFFERENT name is untouched, at every depth: it
/// binds a name the module does not otherwise have, and dropping it would be a
/// program change, not a canonicalization.
fn drop_redundant_import_aliases(tokens: Vec<Token<'_>>) -> Vec<Token<'_>> {
    let mut result: Vec<Token<'_>> = Vec::with_capacity(tokens.len());
    let mut in_import = false;
    let mut index = 0;
    while index < tokens.len() {
        match &tokens[index] {
            Token::Import | Token::Use => in_import = true,
            Token::Ctrl(';') => in_import = false,
            _ => {}
        }
        if in_import
            && let (Some(Token::Ident(name)), Some(Token::Ident("as")), Some(Token::Ident(alias))) = (
                tokens.get(index),
                tokens.get(index + 1),
                tokens.get(index + 2),
            )
            && name == alias
        {
            result.push(tokens[index].clone());
            index += 3;
            continue;
        }
        result.push(tokens[index].clone());
        index += 1;
    }
    result
}

/// Puts a declaration's two trailing clauses into the canonical order —
/// `borrows p context c`, never `context c borrows p` — so the safety check
/// accepts the formatter moving the clause across `borrows` (E146 rule 3).
///
/// Recognized by SHAPE, since a token stream has no tree to ask: the contextual
/// keyword `context`, its clause (a bare name, or a parenthesised name list),
/// and then `borrows` and its parameter name. `borrows` appears in exactly one
/// production — a `fun` declaration's suffix — so a `context` clause followed
/// immediately by it can only be that declaration's own pair. The closure-type
/// clause a PARAMETER carries (`cb: (|| T) context c`) is followed by a `,` or
/// a `)` and is never touched.
///
/// Like [`drop_trailing_commas`] and [`collapse_field_shorthands`], this runs
/// over BOTH streams, so a form neither side produces reduces identically on
/// both and the net still catches every other reordering.
fn canonicalize_declaration_clauses(tokens: Vec<Token<'_>>) -> Vec<Token<'_>> {
    let mut result: Vec<Token<'_>> = Vec::with_capacity(tokens.len());
    let mut index = 0;
    while index < tokens.len() {
        if tokens[index] == Token::Ident("context")
            && let Some(after_clause) = context_clause_end(&tokens, index)
            && tokens.get(after_clause) == Some(&Token::Ident("borrows"))
            && matches!(tokens.get(after_clause + 1), Some(Token::Ident(_)))
        {
            result.push(Token::Ident("borrows"));
            result.push(tokens[after_clause + 1].clone());
            result.extend(tokens[index..after_clause].iter().cloned());
            index = after_clause + 2;
            continue;
        }
        result.push(tokens[index].clone());
        index += 1;
    }
    result
}

/// The index just past the `context` clause beginning at `index` (which the
/// caller has checked holds the `context` word) — `context name` or
/// `context (a, b)`. `None` if what follows is not a clause at all.
fn context_clause_end(tokens: &[Token<'_>], index: usize) -> Option<usize> {
    match tokens.get(index + 1) {
        Some(Token::Ident(_)) => Some(index + 2),
        Some(Token::Ctrl('(')) => {
            let mut at = index + 2;
            loop {
                match tokens.get(at)? {
                    Token::Ident(_) => at += 1,
                    Token::Ctrl(',') => at += 1,
                    Token::Ctrl(')') => return Some(at + 1),
                    _ => return None,
                }
            }
        }
        _ => None,
    }
}

/// Drops every comma that sits immediately before a closing `}`, `)`, `]`, or
/// `>`. Vilan treats such a trailing comma as insignificant (tuples need two or
/// more elements, so there is no `(a,)` one-tuple to confuse it with), which
/// lets the safety check accept the formatter normalizing trailing commas in or
/// out.
///
/// `>` is here for E217. A generic argument list is allow-trailing in the
/// grammar, so `DeltaSource<List<T>, SeqOp<T>,>` is a spelling an author may
/// write — and a HAND-WRAPPED `impl` header is exactly how one gets written.
/// Without this the printer's answer (one line if it fits, and a trailing comma
/// on every argument when it does not) token-drifted from the source and the
/// whole FILE declined, so a header past the width had no formatted spelling at
/// all. The comma and the `>` are adjacent in no other production: everywhere
/// else a comma is followed by another argument, and a comparison's `>` follows
/// an operand.
fn drop_trailing_commas(tokens: Vec<Token<'_>>) -> Vec<Token<'_>> {
    let mut result: Vec<Token<'_>> = Vec::with_capacity(tokens.len());
    for token in tokens {
        if matches!(
            token,
            Token::Ctrl('}') | Token::Ctrl(')') | Token::Ctrl(']') | Token::Ctrl('>')
        ) {
            while let Some(Token::Ctrl(',')) = result.last() {
                result.pop();
            }
        }
        result.push(token);
    }
    result
}

/// Collapses a struct-literal field written long — `x = x` — to the shorthand
/// `x`, so the safety check accepts the formatter canonicalizing one into the
/// other (E143). Recognized by SHAPE, since a token stream has no tree to ask:
/// the three-token run `IDENT "=" IDENT` with both names equal, opened by a `{`
/// or a `,` and closed by a `,` or a `}`.
///
/// That shape also covers a block whose tail expression is the self-assignment
/// `{ x = x }`, which the printer never collapses. Being wider than the printer
/// costs nothing and cannot hide a drift: the collapse runs over BOTH streams,
/// so a form neither side produces reduces identically on both — exactly the
/// looseness [`drop_trailing_commas`] carries for the trailing comma.
pub fn collapse_field_shorthands(tokens: Vec<Token<'_>>) -> Vec<Token<'_>> {
    let mut result: Vec<Token<'_>> = Vec::with_capacity(tokens.len());
    let mut index = 0;
    while index < tokens.len() {
        let opened = matches!(result.last(), Some(Token::Ctrl('{') | Token::Ctrl(',')));
        let long_form = match (
            tokens.get(index),
            tokens.get(index + 1),
            tokens.get(index + 2),
            tokens.get(index + 3),
        ) {
            (
                Some(Token::Ident(name)),
                Some(Token::Op("=")),
                Some(Token::Ident(read)),
                Some(Token::Ctrl(',') | Token::Ctrl('}')),
            ) => name == read,
            _ => false,
        };
        if opened && long_form {
            result.push(tokens[index].clone());
            index += 3;
            continue;
        }
        result.push(tokens[index].clone());
        index += 1;
    }
    result
}

// --- Canonical import order --------------------------------------------------
//
// `vilan fmt` canonicalizes the order of a file's top-level `import`/`use`
// statements (the pruning of unused imports is the editor's job, not the
// formatter's). The rule, defined once here and applied by both the printer
// (which reorders AST items) and `normalize` (which reorders token statements)
// through the shared [`import_sort_key`], is:
//
//   * A *run* is a maximal span of consecutive top-level import/use statements.
//     Blank lines between them do not break a run — they coalesce, and the run
//     reprints as one block. A standalone (own-line) comment *does* break a run
//     (it pins a deliberate grouping), so imports never reorder across it; a
//     trailing same-line comment travels with its own import.
//   * Within a run, statements sort by: kind (`import` before `use`; an
//     `export import`/`export use` re-export sorts as a plain import/use — the
//     `export` prefix does not change grouping), then root namespace (`std`
//     first, dependency packages alphabetically, `pkg` last), then the full
//     `::`-separated path compared case-sensitively segment by segment.
//   * A brace-set import (`import std::x::{ b, a }`) sorts its inner branch list
//     the same way (`{ a, b }`), recursively.
//   * Only *top-level* runs are touched. Block-scoped imports (inside
//     `fn`/`impl`/`mod` bodies — backlog H2) are deliberate placements and are
//     left exactly as written, order and brace sets both.
//
// `normalize` applies the same canonicalization to *both* sides of the safety
// check, so the check passes whatever order the printer emits (its job is only
// to confirm no import was dropped or corrupted and no *other* code moved),
// while the printer's own tested logic is what fixes the visible order.

/// `import` vs `use` for the canonical order — imports sort before uses. The
/// `export` re-export prefix does not participate.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum ImportKind {
    Import,
    Use,
}

/// The root-namespace rank: `std` first, then dependency packages ordered by
/// name, then `pkg` (the current package), then a bare brace-set import with no
/// leading namespace (`import { a, b }`, rare) last.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum RootRank {
    Std,
    Dependency(String),
    Pkg,
    Unrooted,
}

/// A `::`-separated import path reduced to an order-only comparable form: names
/// compare case-sensitively segment by segment, a shorter path sorts before a
/// longer one extending it (`a` before `a::b`, via `End` < `Path`), and a brace
/// set's branches are pre-sorted so the whole set compares canonically.
///
/// `SelfLeaf` is declared FIRST so a bare `self` member sorts ahead of every
/// name in its group (E146). ASCII order put it last — `Option::{ self, None,
/// Some }` reprinted as `Option::{ None, Some, self }` in 37 groups under N55's
/// reformat, std's `prelude.vl` and `web.vl` among them — and `self` first is
/// what a reader arrives with: it names the group's own namespace, so it reads
/// as the head of the list rather than one more member of it.
///
/// `SelfAlias` — `self as name`, the namespace under a name of its own — is
/// declared right after it (E256, RULED 2026-10-03, E251's ruling that
/// `self` sorts first): it is still the group's own head, renamed, so it
/// leads every member and follows only a bare `self`. Two renames of one
/// namespace order by their alias.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum BranchKey {
    SelfLeaf,
    SelfAlias(String),
    End,
    Path(String, Box<BranchKey>),
    /// An `(impl TYPE)` selector (B318 S3): its subject's rendered type text
    /// with every space removed, then its member set. Declared AFTER `Path` so
    /// a selector sorts after every NAME in a brace set
    /// (`visibility.md` §7.2 — B318's open (e), answered), and keyed on the
    /// text rather than on a resolved type because the key is shared with the
    /// token path, which has no analyzer and never will.
    ///
    /// Spaces are stripped so the two producers cannot disagree: the AST side
    /// slices the subject's source text and the token side concatenates the
    /// subject's tokens, and those differ in nothing else.
    Selector(String, Box<BranchKey>),
    Set(Vec<BranchKey>),
}

/// The full sort key for one top-level import/use statement — the single
/// definition of the canonical order, shared by the printer and `normalize` so
/// the two cannot disagree. Ordered by kind, then root namespace, then path.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct ImportSortKey {
    kind: ImportKind,
    root: RootRank,
    rest: BranchKey,
}

/// A parsed import path — `ImportBranch` without the source spans. Both the AST
/// (via [`branch_from_ast`]) and the token stream (via [`parse_token_branch`])
/// reduce to this shape, from which the shared key and the canonical token
/// re-emission are derived.
enum TokenBranch<'src> {
    /// A segment: its name, an optional `::` continuation, and an optional
    /// `as` alias (E142 — never both; the parser's tail type is what enforces
    /// that, and this shape mirrors it flattened).
    Path(&'src str, Option<Box<TokenBranch<'src>>>, Option<&'src str>),
    Set(Vec<TokenBranch<'src>>),
    /// `#<branch>` — the B318 reach marker, kept in the key so `#hidden` and
    /// `hidden` never reduce to one spelling.
    Reach(Box<TokenBranch<'src>>),
    /// An `(impl TYPE)` selector element (B318 S3): the subject's
    /// space-stripped text, the subject's own tokens, and the members its
    /// `::` tail names.
    ///
    /// The token vector is filled only by [`parse_token_branch`], which is the
    /// only producer whose branches are ever re-emitted; [`branch_from_ast`]
    /// leaves it empty, because an AST-derived branch exists to be KEYED and
    /// the key reads the text.
    Selector(String, Vec<Token<'src>>, Vec<&'src str>),
}

/// Drops the spans from an `ImportBranch`, giving the span-free [`TokenBranch`]
/// the shared key operates on.
fn branch_from_ast<'src>(branch: &ImportBranch<'src>) -> TokenBranch<'src> {
    match branch {
        ImportBranch::Path(name, _, tail) => match tail {
            ImportTail::Leaf => TokenBranch::Path(name, None, None),
            ImportTail::Continue(child) => {
                TokenBranch::Path(name, Some(Box::new(branch_from_ast(child))), None)
            }
            // An alias that renames a name to itself is no alias at all, and
            // reduces to the plain path here so the shared key cannot order the
            // two spellings apart (E145).
            ImportTail::Alias(alias, _) if alias == name => TokenBranch::Path(name, None, None),
            ImportTail::Alias(alias, _) => TokenBranch::Path(name, None, Some(alias)),
        },
        // B318: the marker is part of the key. `#hidden` and `hidden` are two
        // different statements about the author's intent, and a key that
        // collapsed them would let the safety net reduce one to the other.
        ImportBranch::Reach(_, inner) => TokenBranch::Reach(Box::new(branch_from_ast(inner))),
        ImportBranch::Set(branches) => {
            TokenBranch::Set(branches.iter().map(branch_from_ast).collect())
        }
        ImportBranch::Selector(selector) => TokenBranch::Selector(
            selector_key_text(&selector_written_text(selector)),
            Vec::new(),
            selector.members.iter().map(|(name, _)| *name).collect(),
        ),
    }
}

/// The selector's text between `(impl ` and `)`: the subject, and ` with
/// TRAIT` when the selector names its block by the trait (B455). The token
/// path keys on the same run of tokens, so the two keys agree.
fn selector_written_text<'src>(selector: &ImplSelector<'src>) -> Cow<'src, str> {
    let subject = canonical_selector_subject(selector);
    match &selector.trait_text {
        Some(trait_text) => Cow::Owned(format!("{subject} with {trait_text}")),
        None => subject,
    }
}

/// The subject a selector PRINTS: its text, except the retired whole-subject
/// `_`, which prints as `*` (A181, RULED 2026-11-03 — `(impl _)` is read as
/// `(impl *)` for one release and `vilan fmt` rewrites it). `_` inside a type
/// (`(impl List<_>)`) is a hole and prints as written.
fn canonical_selector_subject<'src>(selector: &ImplSelector<'src>) -> Cow<'src, str> {
    match selector.writes_the_retired_whole_subject() {
        true => Cow::Borrowed(EVERY_IMPL_SUBJECT),
        false => selector.subject_text.clone(),
    }
}

/// The token twin of [`canonical_selector_subject`]: a subject run whose
/// WHOLE type is `_` — alone, or before the ` with TRAIT` the run carries —
/// becomes `*`, so the safety net reduces the source and its reprint to the
/// same tokens.
fn canonical_selector_tokens(subject: &mut [Token<'_>]) {
    let whole = matches!(
        subject,
        [Token::Ident(ANONYMOUS_TYPE_BINDER)]
            | [
                Token::Ident(ANONYMOUS_TYPE_BINDER),
                Token::Ident("with"),
                ..
            ]
    );
    if whole {
        subject[0] = Token::Op(EVERY_IMPL_SUBJECT);
    }
}

/// A181: the branch a `::` continuation leads to, seen through a one-member
/// brace set holding a lone selector — `a::{ (impl T) }` IS `a::(impl T)`, the
/// one-selector spelling, exactly as `a::{ b }` is `a::b`. Only a CONTINUATION
/// collapses: a selector has no spelling at a statement's head, where there is
/// no module for it to select from (the parser refuses one there).
fn selector_continuation<'branch, 'src>(
    child: &'branch TokenBranch<'src>,
) -> &'branch TokenBranch<'src> {
    match child {
        TokenBranch::Set(branches) => match branches.as_slice() {
            [only @ TokenBranch::Selector(..)] => only,
            _ => child,
        },
        _ => child,
    }
}

/// A selector subject's ORDER key: its text with every whitespace byte removed.
/// See [`BranchKey::Selector`] for why the two producers meet here.
fn selector_key_text(text: &str) -> String {
    text.chars().filter(|c| !c.is_whitespace()).collect()
}

/// The canonical view of a branch for ordering and re-emission: a one-member
/// brace set whose member is not `self` IS its member — `a::{ b }` and `a::b`
/// spell the same import (kolt.local 005) — so the shared key and the token
/// re-emission both see through the braces. Without this, the braced source
/// and its collapsed reprint would sort a run differently (`BranchKey::Set`
/// orders after `Path`) and the safety net would refuse the reprint. A lone
/// `self` keeps its set: it only means something inside braces.
fn unwrap_singleton_set<'branch, 'src>(
    branch: &'branch TokenBranch<'src>,
) -> &'branch TokenBranch<'src> {
    let mut current = branch;
    while let TokenBranch::Set(branches) = current {
        match branches.as_slice() {
            [only @ TokenBranch::Path(name, ..)] if *name != "self" => current = only,
            // B318: a marked singleton collapses too — `{ #hidden }` and
            // `#hidden` are one import, and the printer collapses it, so the
            // safety net has to reduce both to the same tokens or every marked
            // brace set would make `vilan fmt` bail on its file.
            [only @ TokenBranch::Reach(_)] => current = only,
            _ => break,
        }
    }
    current
}

/// The order key for one import path — brace sets are sorted internally so equal
/// paths, whatever their source branch order, produce equal keys, and a
/// one-member set keys as its member ([`unwrap_singleton_set`]).
fn branch_key(branch: &TokenBranch<'_>) -> BranchKey {
    match unwrap_singleton_set(branch) {
        // A bare `self` is the group's own namespace and sorts first (E146),
        // and `self as name` right after it (E256).
        TokenBranch::Path("self", None, None) => BranchKey::SelfLeaf,
        TokenBranch::Path("self", None, Some(alias)) => BranchKey::SelfAlias((*alias).to_string()),
        // An alias keys as the segment it renames plus the alias itself, so
        // `a::b as c` and `a::b as d` are two imports the run orders stably
        // rather than two spellings of one key (E142).
        TokenBranch::Path(name, None, alias) => BranchKey::Path(
            match alias {
                Some(alias) => format!("{name} as {alias}"),
                None => (*name).to_string(),
            },
            Box::new(BranchKey::End),
        ),
        TokenBranch::Path(name, Some(child), _) => BranchKey::Path(
            (*name).to_string(),
            Box::new(branch_key(selector_continuation(child))),
        ),
        // The marker sorts with the name it marks — `#hidden` lands beside
        // `hidden` rather than in a block of its own — and still keys apart,
        // because the `#` is in the rendered name.
        TokenBranch::Reach(inner) => match branch_key(inner) {
            BranchKey::Path(name, rest) => BranchKey::Path(format!("#{name}"), rest),
            other => other,
        },
        TokenBranch::Set(branches) => {
            let mut keys: Vec<BranchKey> = branches.iter().map(branch_key).collect();
            keys.sort();
            BranchKey::Set(keys)
        }
        TokenBranch::Selector(subject, _, members) => {
            let mut keys: Vec<BranchKey> = members
                .iter()
                .map(|name| BranchKey::Path((*name).to_string(), Box::new(BranchKey::End)))
                .collect();
            keys.sort();
            BranchKey::Selector(
                subject.clone(),
                Box::new(if keys.is_empty() {
                    BranchKey::End
                } else {
                    BranchKey::Set(keys)
                }),
            )
        }
    }
}

/// The canonical sort key for an import/use of `kind` importing `branch`:
/// root-namespace rank first, then the path after the root. A one-member set
/// ranks as its member ([`unwrap_singleton_set`]), so `import { a };` and its
/// collapsed reprint `import a;` land in the same place.
fn import_sort_key(kind: ImportKind, branch: &TokenBranch<'_>) -> ImportSortKey {
    let (root, rest) = match unwrap_singleton_set(branch) {
        // A bare selector has no root namespace to rank — it only reaches here
        // through the unbraced form the parser refuses, and a refused file is
        // never reprinted.
        selector @ TokenBranch::Selector(..) => (RootRank::Unrooted, branch_key(selector)),
        TokenBranch::Path(name, child, _) => {
            let root = match *name {
                "std" => RootRank::Std,
                "pkg" => RootRank::Pkg,
                other => RootRank::Dependency(other.to_string()),
            };
            let rest = match child {
                Some(child) => branch_key(selector_continuation(child)),
                None => BranchKey::End,
            };
            (root, rest)
        }
        TokenBranch::Reach(_) | TokenBranch::Set(_) => (RootRank::Unrooted, branch_key(branch)),
    };
    ImportSortKey { kind, root, rest }
}

/// If `node` is an import-like item — `import`/`use`, or an `export import` /
/// `export use` re-export — returns its kind and imported path (the `export`
/// prefix does not change the kind). `None` for any other item, which breaks a
/// run.
fn import_kind_and_branch<'node, 'src>(
    node: &'node Node<'src>,
) -> Option<(ImportKind, &'node ImportBranch<'src>)> {
    match node {
        Node::Import(branch, ..) => Some((ImportKind::Import, branch)),
        Node::Use(branch) => Some((ImportKind::Use, branch)),
        Node::Export(_, inner, _) => import_kind_and_branch(&inner.0),
        _ => None,
    }
}

/// The canonical key of an import-like `node` (panics if it is not one — callers
/// gate on [`import_kind_and_branch`] first).
fn node_import_key(node: &Node<'_>) -> ImportSortKey {
    let (kind, branch) =
        import_kind_and_branch(node).expect("node_import_key on a non-import item");
    import_sort_key(kind, &branch_from_ast(branch))
}

/// Whether the tokens at `index` begin a top-level import/use statement —
/// `import …`, `use …`, or `export import …` / `export use …`.
fn starts_import(tokens: &[Token<'_>], index: usize) -> bool {
    match tokens.get(index) {
        Some(Token::Import | Token::Use) => true,
        Some(Token::Export) => {
            matches!(tokens.get(index + 1), Some(Token::Import | Token::Use))
        }
        _ => false,
    }
}

/// The path-segment name at `index`, mirroring the parser's `eat_name` (an
/// identifier, or the `true`/`false` literals treated as names).
fn token_name<'src>(tokens: &[Token<'src>], index: usize) -> Option<&'src str> {
    match tokens.get(index) {
        Some(&Token::Ident(name)) => Some(name),
        Some(&Token::Bool(true)) => Some("true"),
        Some(&Token::Bool(false)) => Some("false"),
        _ => None,
    }
}

/// The contextual `as <name>` alias at `*index`, advancing past it when there
/// is one (E142). Mirrors the parser's own two-token probe: `as` is an
/// ordinary identifier everywhere else, so it only reads as an alias when a
/// NAME follows it.
fn token_alias<'src>(tokens: &[Token<'src>], index: &mut usize) -> Option<&'src str> {
    if tokens.get(*index) != Some(&Token::Ident("as")) {
        return None;
    }
    let alias = token_name(tokens, *index + 1)?;
    *index += 2;
    Some(alias)
}

/// Parses the `::`-separated import path beginning at `index` (mirroring the
/// parser's `parse_namespace_path`: a name-headed path is tried before a brace
/// set), returning the branch and the index just past it, or `None` if the
/// tokens do not match the import-path grammar.
fn parse_token_branch<'src>(
    tokens: &[Token<'src>],
    index: usize,
) -> Option<(TokenBranch<'src>, usize)> {
    // B318: the reach marker wraps whatever follows it, exactly as it does in
    // the real grammar.
    if tokens.get(index) == Some(&Token::Hash) {
        // `#(impl T)` — the marker on a SELECTOR (B318 S4), which the path
        // production reads past the `#` exactly as the parser does.
        let (inner, next) = parse_token_selector(tokens, index + 1)
            .or_else(|| parse_token_branch(tokens, index + 1))?;
        return Some((TokenBranch::Reach(Box::new(inner)), next));
    }
    // A182: `m::*`, the glob leaf — a leaf spelled with the set operator.
    if tokens.get(index) == Some(&Token::Op(GLOB_IMPORT_LEAF)) {
        return Some((TokenBranch::Path(GLOB_IMPORT_LEAF, None, None), index + 1));
    }
    if let Some(name) = token_name(tokens, index) {
        let mut next = index + 1;
        let mut alias = None;
        let continuation = if tokens.get(next) == Some(&Token::Op("::")) {
            // A181: `a::(impl T)`, the one-selector set without its braces.
            let (child, after) = parse_token_selector(tokens, next + 1)
                .or_else(|| parse_token_branch(tokens, next + 1))?;
            next = after;
            Some(Box::new(child))
        } else {
            alias = token_alias(tokens, &mut next);
            None
        };
        Some((TokenBranch::Path(name, continuation, alias), next))
    } else if tokens.get(index) == Some(&Token::Ctrl('{')) {
        let mut branches = Vec::new();
        let mut next = index + 1;
        // An empty set `{}` closes immediately; otherwise each element is a
        // name-headed single path or an `(impl …)` SELECTOR (B318 S3),
        // comma-separated, allow-trailing.
        while tokens.get(next) != Some(&Token::Ctrl('}')) {
            if tokens.get(next) == Some(&Token::Hash) {
                let (inner, after) = parse_token_branch(tokens, next)?;
                branches.push(inner);
                next = after;
                match tokens.get(next) {
                    Some(Token::Ctrl(',')) => {
                        next += 1;
                        continue;
                    }
                    Some(Token::Ctrl('}')) => break,
                    _ => return None,
                }
            }
            if let Some((selector, past)) = parse_token_selector(tokens, next) {
                branches.push(selector);
                next = past;
                match tokens.get(next) {
                    Some(Token::Ctrl(',')) => next += 1,
                    Some(Token::Ctrl('}')) => break,
                    _ => return None,
                }
                continue;
            }
            let name = token_name(tokens, next)?;
            let mut after = next + 1;
            let mut alias = None;
            let continuation = if tokens.get(after) == Some(&Token::Op("::")) {
                let (child, past) = parse_token_selector(tokens, after + 1)
                    .or_else(|| parse_token_branch(tokens, after + 1))?;
                after = past;
                Some(Box::new(child))
            } else {
                alias = token_alias(tokens, &mut after);
                None
            };
            branches.push(TokenBranch::Path(name, continuation, alias));
            next = after;
            match tokens.get(next) {
                Some(Token::Ctrl(',')) => next += 1,
                Some(Token::Ctrl('}')) => break,
                _ => return None,
            }
        }
        Some((TokenBranch::Set(branches), next + 1))
    } else {
        None
    }
}

/// Parses an `(impl TYPE)` selector element beginning at `index` — the token
/// path's half of [`Parser::parse_impl_selector`] (B318 S3) — returning the
/// branch and the index past it. `None` when the tokens are not a selector,
/// which leaves the caller to read a path there instead.
///
/// The subject is taken as the balanced token run up to the selector's own `)`,
/// which is all the safety net needs: it re-emits those tokens verbatim, and it
/// keys on them with the spaces the source never had. Reading the type grammar
/// a second time here would be a second grammar to keep in step, and the net's
/// contract is that it cannot disagree with the parser — not that it
/// understands types.
fn parse_token_selector<'src>(
    tokens: &[Token<'src>],
    index: usize,
) -> Option<(TokenBranch<'src>, usize)> {
    if tokens.get(index) != Some(&Token::Ctrl('(')) || tokens.get(index + 1) != Some(&Token::Impl) {
        return None;
    }
    let mut next = index + 2;
    let mut depth = 0usize;
    let mut subject: Vec<Token<'src>> = Vec::new();
    loop {
        match tokens.get(next)? {
            Token::Ctrl(')') if depth == 0 => break,
            token => {
                match token {
                    Token::Ctrl('(' | '[' | '{') => depth += 1,
                    Token::Ctrl(')' | ']' | '}') => depth = depth.checked_sub(1)?,
                    _ => {}
                }
                subject.push(token.clone());
                next += 1;
            }
        }
    }
    if subject.is_empty() {
        return None;
    }
    next += 1;
    let mut members = Vec::new();
    if tokens.get(next) == Some(&Token::Op("::")) {
        next += 1;
        if tokens.get(next) == Some(&Token::Ctrl('{')) {
            next += 1;
            while tokens.get(next) != Some(&Token::Ctrl('}')) {
                members.push(token_name(tokens, next)?);
                next += 1;
                match tokens.get(next) {
                    Some(Token::Ctrl(',')) => next += 1,
                    Some(Token::Ctrl('}')) => break,
                    _ => return None,
                }
            }
            next += 1;
        } else {
            members.push(token_name(tokens, next)?);
            next += 1;
        }
    }
    canonical_selector_tokens(&mut subject);
    let key = selector_key_text(&subject.iter().map(Token::to_string).collect::<String>());
    Some((TokenBranch::Selector(key, subject, members), next))
}

/// Parses one import/use statement beginning at `index` into its kind, whether
/// it is an `export` re-export, its path, and the index past its `;` — or `None`
/// if the tokens do not match the import grammar (leaving the run unsorted, a
/// safe no-op). Callers gate on [`starts_import`] first.
fn parse_import_statement<'src>(
    tokens: &[Token<'src>],
    index: usize,
) -> Option<(ImportKind, bool, TokenBranch<'src>, bool, usize)> {
    let mut next = index;
    let export = tokens.get(next) == Some(&Token::Export);
    if export {
        next += 1;
    }
    let kind = match tokens.get(next) {
        Some(Token::Import) => ImportKind::Import,
        Some(Token::Use) => ImportKind::Use,
        _ => return None,
    };
    next += 1;
    let (branch, after) = parse_token_branch(tokens, next)?;
    next = after;
    // B318's trailing `only`: read here and reported back, so the canonical
    // re-emission puts it back where it was — dropping it would change what the
    // statement MEANS, which is the one thing the safety net exists to catch.
    let only = kind == ImportKind::Import && tokens.get(next) == Some(&Token::Ident("only"));
    if only {
        next += 1;
    }
    if tokens.get(next) != Some(&Token::Ctrl(';')) {
        return None;
    }
    Some((kind, export, branch, only, next + 1))
}

/// Appends the canonical token form of an import path, brace sets sorted and a
/// one-member set collapsed to its member ([`unwrap_singleton_set`], mirroring
/// `print_import_branch` — kolt.local 005): the safety net must reduce the
/// braced source and the collapsed reprint to the same canonical tokens.
fn emit_branch_tokens<'src>(branch: &TokenBranch<'src>, out: &mut Vec<Token<'src>>) {
    match unwrap_singleton_set(branch) {
        TokenBranch::Path(name, child, alias) => {
            out.push(match *name {
                GLOB_IMPORT_LEAF => Token::Op(GLOB_IMPORT_LEAF),
                name => Token::Ident(name),
            });
            if let Some(child) = child {
                out.push(Token::Op("::"));
                emit_branch_tokens(selector_continuation(child), out);
            }
            if let Some(alias) = alias {
                out.push(Token::Ident("as"));
                out.push(Token::Ident(alias));
            }
        }
        TokenBranch::Reach(inner) => {
            out.push(Token::Hash);
            emit_branch_tokens(inner, out);
        }
        TokenBranch::Selector(_, subject, members) => {
            out.push(Token::Ctrl('('));
            out.push(Token::Impl);
            out.extend(subject.iter().cloned());
            out.push(Token::Ctrl(')'));
            let mut order: Vec<&'src str> = members.clone();
            order.sort_unstable();
            // One member has a canonical unbraced spelling — `(impl T)::{ m }`
            // IS `(impl T)::m` — exactly as a one-member path set collapses
            // ([`unwrap_singleton_set`], kolt.local 005).
            match order.as_slice() {
                [] => {}
                [single] => {
                    out.push(Token::Op("::"));
                    out.push(Token::Ident(single));
                }
                many => {
                    out.push(Token::Op("::"));
                    out.push(Token::Ctrl('{'));
                    for (position, member) in many.iter().enumerate() {
                        if position > 0 {
                            out.push(Token::Ctrl(','));
                        }
                        out.push(Token::Ident(member));
                    }
                    out.push(Token::Ctrl('}'));
                }
            }
        }
        TokenBranch::Set(branches) => {
            out.push(Token::Ctrl('{'));
            let mut order: Vec<&TokenBranch<'src>> = branches.iter().collect();
            order.sort_by_cached_key(|branch| branch_key(branch));
            for (position, child) in order.iter().enumerate() {
                if position > 0 {
                    out.push(Token::Ctrl(','));
                }
                emit_branch_tokens(child, out);
            }
            out.push(Token::Ctrl('}'));
        }
    }
}

/// Reorders each contiguous run of top-level (brace-depth-zero) import/use
/// statements into the canonical order, re-emitting each in a canonical token
/// form (brace sets sorted) so that a source run and the printer's reordered
/// reprint reduce to the same token sequence. Statements inside a block
/// (`fn`/`impl`/`mod` bodies — brace depth ≥ 1) and every non-import token keep
/// their positions, so the safety net still catches every other reordering.
// `pub` (doc-hidden) only so the external corpus tripwire in
// `tests/parse_differential.rs` mirrors the net's import canonicalization through
// this ONE implementation rather than a divergent copy — the "cannot disagree"
// guarantee. Not part of the supported API.
#[doc(hidden)]
pub fn sort_import_runs<'src>(tokens: &[Token<'src>]) -> Vec<Token<'src>> {
    let mut result = Vec::with_capacity(tokens.len());
    let mut depth: i32 = 0;
    let mut index = 0;
    while index < tokens.len() {
        if depth == 0 && starts_import(tokens, index) {
            // Parse the maximal run of consecutive import statements. Each
            // statement consumes its own brace set, so depth stays 0 across it.
            let mut statements: Vec<(ImportSortKey, ImportKind, bool, bool, TokenBranch<'src>)> =
                Vec::new();
            let mut cursor = index;
            let mut parsed_cleanly = true;
            while cursor < tokens.len() && starts_import(tokens, cursor) {
                match parse_import_statement(tokens, cursor) {
                    Some((kind, export, branch, only, next)) => {
                        let key = import_sort_key(kind, &branch);
                        statements.push((key, kind, export, only, branch));
                        cursor = next;
                    }
                    None => {
                        parsed_cleanly = false;
                        break;
                    }
                }
            }
            if parsed_cleanly && !statements.is_empty() {
                statements.sort_by(|left, right| left.0.cmp(&right.0));
                for (_, kind, export, only, branch) in &statements {
                    if *export {
                        result.push(Token::Export);
                    }
                    result.push(match kind {
                        ImportKind::Import => Token::Import,
                        ImportKind::Use => Token::Use,
                    });
                    emit_branch_tokens(branch, &mut result);
                    if *only {
                        result.push(Token::Ident("only"));
                    }
                    result.push(Token::Ctrl(';'));
                }
                index = cursor;
                continue;
            }
            // A parse failure (never expected for a cleanly-parsed source) falls
            // through to the raw passthrough below — a safe no-op.
        }
        match &tokens[index] {
            Token::Ctrl('{') | Token::Ctrl('(') | Token::Ctrl('[') => depth += 1,
            Token::Ctrl('}') | Token::Ctrl(')') | Token::Ctrl(']') => depth -= 1,
            _ => {}
        }
        result.push(tokens[index].clone());
        index += 1;
    }
    result
}

// --- Canonical style-chain order ---------------------------------------------
//
// `vilan fmt` canonicalizes the order of the `.name(…)` links in a `style()`
// builder chain (kolt.local 006). The order is Tailwind CSS's category sequence
// — layout, flexbox/grid, spacing, sizing, typography, backgrounds, borders,
// effects, filters, tables, transitions/animation, transforms, interactivity,
// svg, accessibility — with every CONDITION method after every property method,
// in the axis order the selector nests them (media → relation → attribute →
// pseudo): the same shape as Tailwind's plugin putting variant groups last.
//
// Two rules keep the reorder SEMANTICS-preserving, which is not optional: a
// chain merges last-wins per property slot (`vilan/std/src/web/style.vl`).
//
//   * A method the table does not know is a BARRIER — a user `impl Style`
//     extension (kolt's `paint_primary` writes colour AND background), or one
//     of the escape hatches whose slot is an argument rather than a name
//     (`raw`, `with_length`, `with_color`, `with_border`, `rule`). Links sort
//     only within the runs BETWEEN barriers, and a barrier holds its position
//     absolutely, so no known method can cross one. That is correct with zero
//     knowledge of user code, and it degrades gracefully: an all-custom chain
//     is left exactly as written.
//   * Methods whose slots are ENTANGLED share a FAMILY and never move relative
//     to each other — the same property (`line_height` / `line_height_length`),
//     or a CSS shorthand over it (`padding` over `padding_x` over
//     `padding_left`, `size` over `width` and `height`, `border` over
//     `border_color`). `padding` then `padding_x` means something and the
//     reverse means something else (`proposal/ui-styling.md` §0bis), so the
//     sort key is the FAMILY's rank, never the method's, and the sort is
//     stable. Only genuinely independent slots ever cross.
//
// What the reorder cannot change is the emitted stylesheet. `Style::rule` emits
// its atomic rule at the call, and that rule's text — including its
// content-hashed class name — is a function of the slot key and the declaration
// alone, never of the link's position in the chain. So the emitted CSS is
// byte-identical across any permutation, and the surviving slot map is
// identical across a permutation that respects the two rules above.
// `crates/vilan-cli/tests/style_chain_order.rs` proves both over a corpus, by
// building each chain in source and in sorted order and diffing the CSS.
//
// `Style + Style` operands are deliberately out of scope: that merge's order is
// semantic, and only the links inside one `style()` builder sort.

/// Tailwind CSS's category sequence, in order — the canonical group order for a
/// style chain. Categories with no `Style` method yet are kept so that a method
/// added later lands in the right place rather than at the end.
#[doc(hidden)]
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum StyleCategory {
    Layout,
    FlexboxGrid,
    Spacing,
    Sizing,
    Typography,
    Backgrounds,
    Borders,
    Effects,
    Filters,
    Tables,
    TransitionsAnimation,
    Transforms,
    Interactivity,
    Svg,
    Accessibility,
}

/// The condition axes, in the order a selector writes them — which is both the
/// order the nesting SUGAR requires at the call site and the canonical order the
/// canonicaliser sorts a condition SET into (`token_axis` and `render_rule` in
/// `vilan/std/src/web/style.vl`, style-conditions.md §2.1).
///
/// `Guard` and `Child` were one `Relation` axis while a relation was one slot.
/// A95 splits them, because they are not the same position: an ancestor guard
/// is a PREFIX (`[data-theme="dark"] .sX`) and a child relation a SUFFIX
/// (`.sX > *`), and one set may hold both. `Element` is the pseudo-ELEMENT,
/// which CSS puts last in a compound with nothing after it.
#[doc(hidden)]
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum ConditionAxis {
    Media,
    Guard,
    Child,
    Attribute,
    Pseudo,
    Element,
}

/// One row of the canonical order table: a `Style` property method, the
/// Tailwind category it belongs to, the slot FAMILY it shares with every method
/// whose slots are entangled with its own, and the CSS properties it writes.
///
/// `properties` is not used by the sort — it is what lets
/// `crates/vilan-core/tests/style_table_sync.rs` CHECK the `family` column
/// against `style.vl`'s own shorthand table rather than trust it, instead of
/// taking the column's word for it.
#[doc(hidden)]
pub struct StyleMethod {
    pub name: &'static str,
    pub category: StyleCategory,
    pub family: &'static str,
    pub properties: &'static [&'static str],
}

/// The canonical order table. Row order IS the canonical order: rows are grouped
/// by [`StyleCategory`] in Tailwind's category sequence, and within a category
/// they follow Tailwind's own property sequence. A family's rows are contiguous,
/// and the family sorts at its FIRST row's position.
///
/// Every `fun name(self, …)` in `style.vl`'s `impl Style` appears here, in
/// [`STYLE_CONDITION_METHODS`], or in [`STYLE_BARRIER_METHODS`] — gated by
/// `crates/vilan-cli/tests/style_table_sync.rs`, so a new style method is a red
/// test rather than a silently unsorted link.
#[doc(hidden)]
#[rustfmt::skip]
pub const STYLE_PROPERTY_METHODS: &[StyleMethod] = &[
    // --- layout ---
    StyleMethod { name: "display",               category: StyleCategory::Layout,               family: "display",               properties: &["display"] },
    StyleMethod { name: "overflow",              category: StyleCategory::Layout,               family: "overflow",              properties: &["overflow"] },
    StyleMethod { name: "position",              category: StyleCategory::Layout,               family: "position",              properties: &["position"] },
    // `inset` is the four offsets' shorthand (`family_longhands`), so the five
    // sort as one unit at `inset`'s position.
    StyleMethod { name: "inset",                 category: StyleCategory::Layout,               family: "inset",                 properties: &["inset"] },
    StyleMethod { name: "top",                   category: StyleCategory::Layout,               family: "inset",                 properties: &["top"] },
    StyleMethod { name: "right",                 category: StyleCategory::Layout,               family: "inset",                 properties: &["right"] },
    StyleMethod { name: "bottom",                category: StyleCategory::Layout,               family: "inset",                 properties: &["bottom"] },
    StyleMethod { name: "left",                  category: StyleCategory::Layout,               family: "inset",                 properties: &["left"] },
    // --- flexbox & grid ---
    // `flex-direction` shares a prefix with the `flex` shorthand and is NOT
    // covered by it (`family_longhands` is deliberately not prefix-based), so
    // it is its own family and may cross `flex`.
    StyleMethod { name: "flex_direction",        category: StyleCategory::FlexboxGrid,          family: "flex-direction",        properties: &["flex-direction"] },
    StyleMethod { name: "flex",                  category: StyleCategory::FlexboxGrid,          family: "flex",                  properties: &["flex"] },
    StyleMethod { name: "flex_grow",             category: StyleCategory::FlexboxGrid,          family: "flex",                  properties: &["flex-grow"] },
    StyleMethod { name: "flex_shrink",           category: StyleCategory::FlexboxGrid,          family: "flex",                  properties: &["flex-shrink"] },
    StyleMethod { name: "grid_template_columns", category: StyleCategory::FlexboxGrid,          family: "grid-template-columns", properties: &["grid-template-columns"] },
    StyleMethod { name: "gap",                   category: StyleCategory::FlexboxGrid,          family: "gap",                   properties: &["gap"] },
    StyleMethod { name: "justify_content",       category: StyleCategory::FlexboxGrid,          family: "justify-content",       properties: &["justify-content"] },
    StyleMethod { name: "align_items",           category: StyleCategory::FlexboxGrid,          family: "align-items",           properties: &["align-items"] },
    // --- spacing ---
    StyleMethod { name: "padding",               category: StyleCategory::Spacing,              family: "padding",               properties: &["padding"] },
    StyleMethod { name: "padding_x",             category: StyleCategory::Spacing,              family: "padding",               properties: &["padding-left", "padding-right"] },
    StyleMethod { name: "padding_y",             category: StyleCategory::Spacing,              family: "padding",               properties: &["padding-top", "padding-bottom"] },
    StyleMethod { name: "padding_top",           category: StyleCategory::Spacing,              family: "padding",               properties: &["padding-top"] },
    StyleMethod { name: "padding_right",         category: StyleCategory::Spacing,              family: "padding",               properties: &["padding-right"] },
    StyleMethod { name: "padding_bottom",        category: StyleCategory::Spacing,              family: "padding",               properties: &["padding-bottom"] },
    StyleMethod { name: "padding_left",          category: StyleCategory::Spacing,              family: "padding",               properties: &["padding-left"] },
    StyleMethod { name: "margin",                category: StyleCategory::Spacing,              family: "margin",                properties: &["margin"] },
    StyleMethod { name: "margin_x",              category: StyleCategory::Spacing,              family: "margin",                properties: &["margin-left", "margin-right"] },
    StyleMethod { name: "margin_y",              category: StyleCategory::Spacing,              family: "margin",                properties: &["margin-top", "margin-bottom"] },
    StyleMethod { name: "margin_top",            category: StyleCategory::Spacing,              family: "margin",                properties: &["margin-top"] },
    StyleMethod { name: "margin_right",          category: StyleCategory::Spacing,              family: "margin",                properties: &["margin-right"] },
    StyleMethod { name: "margin_bottom",         category: StyleCategory::Spacing,              family: "margin",                properties: &["margin-bottom"] },
    StyleMethod { name: "margin_left",           category: StyleCategory::Spacing,              family: "margin",                properties: &["margin-left"] },
    // --- sizing ---
    // `size` writes the same two slots `width` and `height` write, so the three
    // are one family — Tailwind's width-before-height order survives inside it
    // only where the source already had it.
    StyleMethod { name: "width",                 category: StyleCategory::Sizing,               family: "size",                  properties: &["width"] },
    StyleMethod { name: "height",                category: StyleCategory::Sizing,               family: "size",                  properties: &["height"] },
    StyleMethod { name: "size",                  category: StyleCategory::Sizing,               family: "size",                  properties: &["width", "height"] },
    StyleMethod { name: "min_width",             category: StyleCategory::Sizing,               family: "min-width",             properties: &["min-width"] },
    StyleMethod { name: "max_width",             category: StyleCategory::Sizing,               family: "max-width",             properties: &["max-width"] },
    StyleMethod { name: "min_height",            category: StyleCategory::Sizing,               family: "min-height",            properties: &["min-height"] },
    StyleMethod { name: "max_height",            category: StyleCategory::Sizing,               family: "max-height",            properties: &["max-height"] },
    // --- typography ---
    StyleMethod { name: "font_family",           category: StyleCategory::Typography,           family: "font-family",           properties: &["font-family"] },
    StyleMethod { name: "font_size",             category: StyleCategory::Typography,           family: "font-size",             properties: &["font-size"] },
    StyleMethod { name: "font_weight",           category: StyleCategory::Typography,           family: "font-weight",           properties: &["font-weight"] },
    StyleMethod { name: "letter_spacing",        category: StyleCategory::Typography,           family: "letter-spacing",        properties: &["letter-spacing"] },
    StyleMethod { name: "line_height",           category: StyleCategory::Typography,           family: "line-height",           properties: &["line-height"] },
    StyleMethod { name: "line_height_length",    category: StyleCategory::Typography,           family: "line-height",           properties: &["line-height"] },
    StyleMethod { name: "text_align",            category: StyleCategory::Typography,           family: "text-align",            properties: &["text-align"] },
    StyleMethod { name: "color",                 category: StyleCategory::Typography,           family: "color",                 properties: &["color"] },
    StyleMethod { name: "text_decoration",       category: StyleCategory::Typography,           family: "text-decoration",       properties: &["text-decoration"] },
    StyleMethod { name: "white_space",           category: StyleCategory::Typography,           family: "white-space",           properties: &["white-space"] },
    // --- backgrounds ---
    StyleMethod { name: "background",            category: StyleCategory::Backgrounds,          family: "background-color",      properties: &["background-color"] },
    StyleMethod { name: "background_gradient",   category: StyleCategory::Backgrounds,          family: "background-image",      properties: &["background-image"] },
    StyleMethod { name: "background_image",      category: StyleCategory::Backgrounds,          family: "background-image",      properties: &["background-image"] },
    StyleMethod { name: "background_size",       category: StyleCategory::Backgrounds,          family: "background-size",       properties: &["background-size"] },
    // --- borders ---
    // `border-radius` is NOT covered by the `border` shorthand, so it is its own
    // family; `border_color` IS covered by it, so it is not.
    StyleMethod { name: "radius",                category: StyleCategory::Borders,              family: "border-radius",         properties: &["border-radius"] },
    StyleMethod { name: "border",                category: StyleCategory::Borders,              family: "border",                properties: &["border"] },
    StyleMethod { name: "border_none",           category: StyleCategory::Borders,              family: "border",                properties: &["border"] },
    StyleMethod { name: "border_top",            category: StyleCategory::Borders,              family: "border",                properties: &["border-top"] },
    StyleMethod { name: "border_right",          category: StyleCategory::Borders,              family: "border",                properties: &["border-right"] },
    StyleMethod { name: "border_bottom",         category: StyleCategory::Borders,              family: "border",                properties: &["border-bottom"] },
    StyleMethod { name: "border_left",           category: StyleCategory::Borders,              family: "border",                properties: &["border-left"] },
    StyleMethod { name: "border_color",          category: StyleCategory::Borders,              family: "border",                properties: &["border-color"] },
    // --- effects ---
    StyleMethod { name: "box_shadow",            category: StyleCategory::Effects,              family: "box-shadow",            properties: &["box-shadow"] },
    StyleMethod { name: "opacity",               category: StyleCategory::Effects,              family: "opacity",               properties: &["opacity"] },
    // --- transitions & animation ---
    StyleMethod { name: "transition",            category: StyleCategory::TransitionsAnimation, family: "transition",            properties: &["transition"] },
    // --- transforms ---
    StyleMethod { name: "transform",             category: StyleCategory::Transforms,           family: "transform",             properties: &["transform"] },
    // --- interactivity ---
    StyleMethod { name: "cursor",                category: StyleCategory::Interactivity,        family: "cursor",                properties: &["cursor"] },
    StyleMethod { name: "user_select",           category: StyleCategory::Interactivity,        family: "user-select",           properties: &["user-select"] },
];

/// The condition names, each with the axis it writes — read TWICE, and that is
/// A95 S3's whole change to it (style-conditions.md §2.6).
///
/// As the **combinator** table it ranks a `.name(…)` LINK of a `style()` chain:
/// every condition sorts after every property method, and among themselves by
/// axis. As the **value** table it ranks the condition VALUES inside an
/// `.on(<set>, …)` head, so `vilan fmt` rewrites `.on(md() + hover() +
/// attribute("x"), ..)` to `.on(md() + attribute("x") + hover(), ..)` — the same
/// order, one level down. One table for both because the free constructor and
/// the `Style` method of a name are two spellings of one condition
/// (`hover()` and `style().hover(inner)`), and a second table would be a second
/// thing to keep in step.
///
/// Two conditions on the SAME axis keep their written order, which is what lets
/// `media`'s arbitrary min-width sit among `sm`/`md`/`lg`/`xl`, and two
/// `attribute(..)`s stay as written, without the formatter having to read an
/// argument.
///
/// `element` is a VALUE with no method twin — there is no `Style::element` — and
/// it is here because the value table needs it; a chain can never carry a link
/// by that name, so the row costs the combinator reading nothing.
#[doc(hidden)]
#[rustfmt::skip]
pub const STYLE_CONDITION_METHODS: &[(&str, ConditionAxis)] = &[
    ("sm",        ConditionAxis::Media),
    ("md",        ConditionAxis::Media),
    ("lg",        ConditionAxis::Media),
    ("xl",        ConditionAxis::Media),
    ("media",     ConditionAxis::Media),
    ("within",    ConditionAxis::Guard),
    ("children",  ConditionAxis::Child),
    ("divide",    ConditionAxis::Child),
    ("attribute", ConditionAxis::Attribute),
    ("hover",     ConditionAxis::Pseudo),
    ("focus",     ConditionAxis::Pseudo),
    ("active",    ConditionAxis::Pseudo),
    ("disabled",  ConditionAxis::Pseudo),
    ("first",     ConditionAxis::Pseudo),
    ("last",      ConditionAxis::Pseudo),
    ("pseudo",    ConditionAxis::Pseudo),
    ("element",   ConditionAxis::Element),
];

/// The canonical rank of ONE condition value written in an `on` head, by the
/// constructor that opens it. `None` for a name the table does not know — a
/// `let`-bound set (`interactive`), a user's own helper — which is a BARRIER
/// exactly as an unknown chain link is: values sort only within the runs
/// between barriers, so nothing known can cross something unknown.
fn condition_value_rank(name: &str) -> Option<StyleLinkRank> {
    STYLE_CONDITION_METHODS
        .iter()
        .find(|(condition, _)| *condition == name)
        .map(|(_, axis)| StyleLinkRank::Condition(*axis))
}

/// The permutation that puts the condition values of one `on` head into the
/// canonical order, or `None` when they are already in it (so an unchanged head
/// stays on its existing code path, byte for byte) or when there is nothing to
/// sort.
///
/// The reorder cannot change what is emitted, and the reason is the model's
/// rather than a bet: a condition SET has no order. `canonical_condition` sorts
/// the tokens itself before the slot key is built, so two spellings of one set
/// already mint one class — which is exactly why the formatter can put the
/// SOURCE in the order the selector reads in.
fn condition_set_permutation(names: &[&str]) -> Option<Vec<usize>> {
    let ranks: Vec<Option<StyleLinkRank>> = names
        .iter()
        .map(|name| condition_value_rank(name))
        .collect();
    canonical_permutation(&ranks)
}

/// The breakpoint combinators' own min-widths, as `style.vl` spells them: `md`
/// is `self.media("768px", inner)`. Every row delegates to `media`, so this is
/// a NAME for a width rather than a fifth axis.
///
/// The formatter has no use for it; the language server does. `@media
/// (min-width: 768px)` in a `css` block is refused at the lexer with `.md { … }`
/// named as the fix (css-block.md §7.2 fix 2), and the quickfix that performs
/// that rewrite has to know which combinator a width belongs to. It lives here,
/// beside [`STYLE_CONDITION_METHODS`], so that
/// `crates/vilan-core/tests/style_table_sync.rs` can hold it to the method
/// bodies rather than let a second copy of std's breakpoints drift.
#[doc(hidden)]
pub const STYLE_BREAKPOINT_WIDTHS: &[(&str, &str)] = &[
    ("sm", "640px"),
    ("md", "768px"),
    ("lg", "1024px"),
    ("xl", "1280px"),
];

/// The `Style` methods that are barriers even though they ARE part of std: the
/// slot they write is an argument, not the name, so the formatter cannot know
/// it without evaluating the call. Listed rather than omitted so the
/// table-completeness gate can tell "deliberately a barrier" from "forgotten".
///
/// `add` (the `+` operator's method) and `class_list` are here for the same
/// reason a user extension is: `add` merges an arbitrary right-hand `Style`,
/// and `class_list` ends the chain. `when` (backlog A36) joins them: it merges
/// an arbitrary right-hand `Style` exactly as `add` does, and its chain
/// position is PRECEDENCE — two `when` links that set the same property resolve
/// by which one comes last — so reordering it would change what renders.
///
/// `on` (A95) is the clearest case the category has: its condition is a VALUE
/// in the argument list, so the axis the link belongs on is not in the name and
/// the formatter would have to evaluate the call to find it. Sorting the
/// condition values INSIDE an `on` head is a real job and a different one
/// (style-conditions.md §2.6, slice 3) — this row says the LINK is a barrier
/// until that lands, which is what keeps a chain around one from quietly
/// reordering against a condition nobody can see.
#[doc(hidden)]
pub const STYLE_BARRIER_METHODS: &[&str] = &[
    "rule",
    "raw",
    "with_length",
    "with_length_as",
    "with_color",
    "with_border",
    "on",
    "add",
    "when",
    "class_list",
];

/// A link's position in the canonical order. `Property` sorts before every
/// `Condition`, which is conditions-last; a property carries its FAMILY's rank
/// (the family's first row in [`STYLE_PROPERTY_METHODS`]) so that a stable sort
/// can never separate two entangled slots, and a condition carries its axis.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum StyleLinkRank {
    Property(usize),
    Condition(ConditionAxis),
}

/// The rank a slot FAMILY sorts at: the position of the family's FIRST row in
/// [`STYLE_PROPERTY_METHODS`]. Every method — and, in a `css` block, every CSS
/// property — that writes a slot entangled with the family's carries this one
/// rank, which is what makes a stable sort unable to separate two entangled
/// slots.
fn style_family_rank(family: &str) -> usize {
    STYLE_PROPERTY_METHODS
        .iter()
        .position(|row| row.family == family)
        .expect("a family is named by a row of the table it is read from")
}

/// The canonical rank of a chain link called `name`, or `None` when the name is
/// a BARRIER — an unknown method (a user `impl Style` extension) or one of
/// [`STYLE_BARRIER_METHODS`].
fn style_link_rank(name: &str) -> Option<StyleLinkRank> {
    if let Some(method) = STYLE_PROPERTY_METHODS.iter().find(|row| row.name == name) {
        return Some(StyleLinkRank::Property(style_family_rank(method.family)));
    }
    STYLE_CONDITION_METHODS
        .iter()
        .find(|(condition, _)| *condition == name)
        .map(|(_, axis)| StyleLinkRank::Condition(*axis))
}

/// The canonical permutation of a sequence of ranked links, or `None` when the
/// sequence is already canonical (so every caller can leave an unchanged
/// construct on its existing code path, byte for byte).
///
/// Each maximal run of KNOWN links between barriers (`None`) sorts on its own; a
/// barrier keeps its index. The sort is stable, so links sharing a rank — two
/// methods of one family, two conditions on one axis — keep their written order.
///
/// This is the ONE implementation of the order. Four callers reduce to it: the
/// printer permuting a chain's AST spine, the safety net permuting a chain's
/// token slice, and the same pair for a `css` block's items — so a block and the
/// chain it desugars to cannot disagree about what canonical means, and neither
/// can the printer and the net.
fn canonical_permutation(ranks: &[Option<StyleLinkRank>]) -> Option<Vec<usize>> {
    let mut order: Vec<usize> = (0..ranks.len()).collect();
    let mut run_start = 0;
    for index in 0..=ranks.len() {
        let is_barrier = index == ranks.len() || ranks[index].is_none();
        if is_barrier {
            order[run_start..index]
                .sort_by_key(|link| ranks[*link].expect("a run holds only ranked links"));
            run_start = index + 1;
        }
    }
    order
        .iter()
        .enumerate()
        .any(|(at, link)| at != *link)
        .then_some(order)
}

/// The canonical permutation of a `style()` chain's link `names`.
fn style_chain_permutation(names: &[&str]) -> Option<Vec<usize>> {
    let ranks: Vec<Option<StyleLinkRank>> =
        names.iter().map(|name| style_link_rank(name)).collect();
    canonical_permutation(&ranks)
}

/// Whether the tokens at `index` open a `style()` builder — the bare call
/// `style ( )`, not a method call `x.style()` and not a qualified `p::style()`.
/// The AST side matches the same shape (a `Call` on a bare `Accessor("style")`
/// with no arguments), which is what keeps the net and the printer in step.
fn starts_style_builder(tokens: &[Token<'_>], index: usize) -> bool {
    if !matches!(tokens.get(index), Some(Token::Ident("style"))) {
        return false;
    }
    if matches!(
        index.checked_sub(1).and_then(|before| tokens.get(before)),
        Some(Token::Ctrl('.')) | Some(Token::Op("::"))
    ) {
        return false;
    }
    matches!(tokens.get(index + 1), Some(Token::Ctrl('(')))
        && matches!(tokens.get(index + 2), Some(Token::Ctrl(')')))
}

/// One `.name(…)` link of a style chain, as it appears in the token stream: the
/// method's name, and the token range spanning the whole link (its `.`, its
/// name, and its balanced argument list).
type StyleChainLink<'src> = (&'src str, std::ops::Range<usize>);

/// The leading run of `.name(…)` links of the chain that begins at the
/// `style ( )` at `index`.
///
/// The run stops at the first postfix that is not a plain method call —
/// `.field`, `[i]`, `?`, `!`, a turbofish, a tuple index. Those glue to the link
/// before them, and past one the receiver is no longer the `Style` this table
/// describes, so nothing beyond is sorted and nothing crosses the boundary. The
/// printer stops the run at exactly the same place (`Printer::style_sorted_links`),
/// which is what keeps the net and the printer in step.
fn style_chain_links<'src>(
    tokens: &[Token<'src>],
    index: usize,
) -> Option<Vec<StyleChainLink<'src>>> {
    let mut links = Vec::new();
    let mut cursor = index + 3;
    while matches!(tokens.get(cursor), Some(Token::Ctrl('.'))) {
        // Anything but `. name (` ENDS the run rather than abandoning the
        // chain: a `.field`, a tuple index or a turbofish glues to the link
        // before it, and the links already collected still sort among
        // themselves.
        let Some(Token::Ident(name)) = tokens.get(cursor + 1) else {
            break;
        };
        if !matches!(tokens.get(cursor + 2), Some(Token::Ctrl('('))) {
            break;
        }
        let scan = balanced_end(tokens, cursor + 2)?;
        links.push((*name, cursor..scan + 1));
        cursor = scan + 1;
    }
    Some(links)
}

/// The index of the delimiter closing the one that opens at `open`, counting
/// every bracket kind together (the token stream is already known to balance —
/// it came from a file that parsed). `None` when the stream runs out first,
/// which is how a malformed slice declines rather than panicking.
fn balanced_end(tokens: &[Token<'_>], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut scan = open;
    loop {
        match tokens.get(scan)? {
            Token::Ctrl('(') | Token::Ctrl('[') | Token::Ctrl('{') => depth += 1,
            Token::Ctrl(')') | Token::Ctrl(']') | Token::Ctrl('}') => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(scan);
                }
            }
            _ => {}
        }
        scan += 1;
    }
}

/// Reorders the `.name(…)` links of every `style()` builder chain into the
/// canonical order, so that a source chain and the printer's reordered reprint
/// reduce to the same token sequence. Every other token keeps its position, so
/// the safety net still catches every other reordering.
///
/// Nested chains — a condition's inner `style()` — are reached because the scan
/// walks straight through a link's argument tokens after emitting the link.
// `pub` (doc-hidden) only so the external corpus tripwire in
// `tests/parse_differential.rs` mirrors the net's style-chain canonicalization
// through this ONE implementation rather than a divergent copy — the same
// "cannot disagree" guarantee [`sort_import_runs`] carries. Not part of the
// supported API.
#[doc(hidden)]
pub fn sort_style_chains<'src>(tokens: Vec<Token<'src>>) -> Vec<Token<'src>> {
    let mut result: Vec<Token<'src>> = Vec::with_capacity(tokens.len());
    let mut index = 0;
    while index < tokens.len() {
        // A chain the order leaves alone reports no permutation and falls
        // through to the passthrough below, token for token.
        let permuted = if starts_style_builder(&tokens, index) {
            style_chain_links(&tokens, index).and_then(|links| {
                let names: Vec<&str> = links.iter().map(|(name, _)| *name).collect();
                style_chain_permutation(&names).map(|order| (links, order))
            })
        } else {
            None
        };
        if let Some((links, order)) = permuted {
            result.extend_from_slice(&tokens[index..index + 3]);
            for link in order {
                // The link's own argument tokens are re-scanned by the
                // recursion, which is what sorts a condition's inner chain.
                let range = links[link].1.clone();
                result.extend(sort_style_chains(tokens[range].to_vec()));
            }
            index = links
                .last()
                .map(|(_, range)| range.end)
                .expect("a permutation implies at least two links");
            continue;
        }
        result.push(tokens[index].clone());
        index += 1;
    }
    result
}

// --- Canonical `on` head order ------------------------------------------------
//
// A95 S3. `Style::on(conditions, inner)` takes a condition SET, and a set has no
// order — `canonical_condition` in `vilan/std/src/web/style.vl` sorts the tokens
// itself before the slot key is built, so `md() + hover()` and `hover() + md()`
// already mint one class. That is what lets the formatter put the SOURCE in the
// order the selector reads in: the reorder cannot change the emitted stylesheet,
// because the emitted stylesheet was never a function of the written order.
//
// The order is `STYLE_CONDITION_METHODS`' own, one level down from the chain
// links it ranks (style-conditions.md §2.6). The degradation is the chain's:
// a value the table does not know — a `let`-bound set, a helper of the author's
// — is a BARRIER, so values sort only within the runs between barriers and
// nothing known crosses something unknown.

/// One `+`-separated segment of an `on` head, as the TOKEN scan sees it: the
/// constructor name that opens it (`""` when the segment does not open with a
/// path and a `(`, which makes it a barrier), and its token range.
type ConditionSegment<'src> = (&'src str, std::ops::Range<usize>);

/// The `+`-separated segments of the condition head that begins at `start` and
/// ends before `end`, in written order. `None` when the run holds fewer than
/// two segments, which is the overwhelmingly common single-condition head.
fn condition_head_segments<'src>(
    tokens: &[Token<'src>],
    start: usize,
    end: usize,
) -> Option<Vec<ConditionSegment<'src>>> {
    let mut segments = Vec::new();
    let mut segment_start = start;
    let mut depth = 0usize;
    let mut scan = start;
    while scan < end {
        match tokens[scan] {
            Token::Ctrl('(') | Token::Ctrl('[') | Token::Ctrl('{') => depth += 1,
            Token::Ctrl(')') | Token::Ctrl(']') | Token::Ctrl('}') => {
                depth = depth.checked_sub(1)?
            }
            Token::Op("+") if depth == 0 => {
                segments.push((
                    condition_segment_name(tokens, segment_start),
                    segment_start..scan,
                ));
                segment_start = scan + 1;
            }
            _ => {}
        }
        scan += 1;
    }
    segments.push((
        condition_segment_name(tokens, segment_start),
        segment_start..end,
    ));
    (segments.len() > 1).then_some(segments)
}

/// The constructor a head segment opens with — the last name of its leading
/// path, when that path is immediately called (`hover(`, `style::hover(`).
/// `""` for anything else, which [`condition_value_rank`] reads as a barrier.
fn condition_segment_name<'src>(tokens: &[Token<'src>], start: usize) -> &'src str {
    let mut scan = start;
    loop {
        let Some(Token::Ident(segment)) = tokens.get(scan) else {
            return "";
        };
        match tokens.get(scan + 1) {
            Some(Token::Op("::")) => scan += 2,
            Some(Token::Ctrl('(')) => return segment,
            _ => return "",
        }
    }
}

/// Reorders the condition values of every `.on(<set>, …)` head into the
/// canonical order, so that a source head and the printer's reordered reprint
/// reduce to the same token sequence. Every other token keeps its position, so
/// the safety net still catches every other reordering.
///
/// The head is the FIRST argument — up to the first top-level `,` — and the `css`
/// block's own `.on(<set>) { … }` head is the same shape with no comma after it,
/// so one scan covers both spellings.
// `pub` (doc-hidden) for the same reason [`sort_style_chains`] is: the external
// corpus tripwire mirrors the net's canonicalization through this ONE
// implementation. Not part of the supported API.
#[doc(hidden)]
pub fn sort_on_heads<'src>(tokens: Vec<Token<'src>>) -> Vec<Token<'src>> {
    let mut result: Vec<Token<'src>> = Vec::with_capacity(tokens.len());
    let mut index = 0;
    while index < tokens.len() {
        let permuted = on_head_span(&tokens, index).and_then(|(head_start, head_end)| {
            let segments = condition_head_segments(&tokens, head_start, head_end)?;
            let names: Vec<&str> = segments.iter().map(|(name, _)| *name).collect();
            condition_set_permutation(&names).map(|order| (segments, order))
        });
        if let Some((segments, order)) = permuted {
            // `.`, the name, `(` — everything up to the head itself.
            result.extend_from_slice(&tokens[index..segments[0].1.start]);
            for (at, segment) in order.into_iter().enumerate() {
                if at > 0 {
                    result.push(Token::Op("+"));
                }
                let range = segments[segment].1.clone();
                result.extend(sort_on_heads(tokens[range].to_vec()));
            }
            index = segments
                .last()
                .map(|(_, range)| range.end)
                .expect("a permutation implies at least two segments");
            continue;
        }
        result.push(tokens[index].clone());
        index += 1;
    }
    result
}

/// The token range of the condition head of the `. on (` that starts at
/// `index` — from just after the `(` to the first top-level `,`, or to the `)`
/// when the call takes no second argument (the `css` block's head).
fn on_head_span(tokens: &[Token<'_>], index: usize) -> Option<(usize, usize)> {
    if !matches!(tokens.get(index), Some(Token::Ctrl('.')))
        || !matches!(tokens.get(index + 1), Some(Token::Ident("on")))
        || !matches!(tokens.get(index + 2), Some(Token::Ctrl('(')))
    {
        return None;
    }
    let close = balanced_end(tokens, index + 2)?;
    let start = index + 3;
    let mut depth = 0usize;
    for (offset, token) in tokens[start..close].iter().enumerate() {
        match token {
            Token::Ctrl('(') | Token::Ctrl('[') | Token::Ctrl('{') => depth += 1,
            Token::Ctrl(')') | Token::Ctrl(']') | Token::Ctrl('}') => {
                depth = depth.checked_sub(1)?
            }
            Token::Ctrl(',') if depth == 0 => return Some((start, start + offset)),
            _ => {}
        }
    }
    Some((start, close))
}

// --- Canonical `css` block order ---------------------------------------------
//
// A headless `css { … }` block gets the SAME canonical order a `style()` chain
// gets (`proposal/css-block.md` §8; Q2 ruled 2026-08-28: the formatter sorts).
// It has to: the block lowers to that chain, so a block that formatted
// differently from the chain it desugars to would be a wart with two canonical
// spellings of one style.
//
// Neither of the chain sorter's gates fires on a block — the formatter reparses
// SOURCE and never sees the desugar, and there is no `style ( )` token run in a
// block — so the block needs its own pair of gates. What it deliberately does
// NOT get is a table of its own. The rank tables are keyed by METHOD name and a
// block writes CSS PROPERTY names, so the property rank is DERIVED from the very
// same rows: each already carries the slot family its properties belong to, held
// to `style.vl` by `crates/vilan-core/tests/style_table_sync.rs`, which also
// gates that no property is claimed by two families (or this derivation would
// not be well defined). One order function ([`canonical_permutation`]), one set
// of tables, four callers.
//
// Two differences from the chain, both in the block's favour and both earned:
//
//   * `raw` is a BARRIER in a chain because the slot it writes is an argument
//     the formatter cannot evaluate. In a block the property is a TOKEN, right
//     there in the source, so a declaration ranks by what it actually writes.
//     A property no row writes — `-webkit-mask-composite`, a custom property —
//     is a barrier, exactly as an unknown method is: nothing crosses it.
//   * The dot decides which table to read, as it decides everything else about
//     an item (§3). Undotted ranks by property, dotted by condition axis. The
//     order function never has to guess.
//
// Refused outright: reordering ANY block that contains a comment. A reordered
// body would carry its comments to the wrong item and the comment cursor only
// moves forward — the same refusal, for the same reason, that
// [`Printer::style_sorted_links`] makes for a chain. Such a block still prints
// canonically (one item per line, nested rules at +1); only the reorder is off.

/// The canonical rank of a CSS PROPERTY as written in a `css` block —
/// `flex-direction`, `padding-left`, `--brand-ink`. Read out of
/// [`STYLE_PROPERTY_METHODS`]'s `properties` column rather than a fourth
/// hand-maintained table; `None` for a property no row writes, which is a
/// BARRIER.
fn css_property_rank(property: &str) -> Option<StyleLinkRank> {
    STYLE_PROPERTY_METHODS
        .iter()
        .find(|row| row.properties.contains(&property))
        .map(|row| StyleLinkRank::Property(style_family_rank(row.family)))
}

/// The canonical rank of one `css` block item. `dotted` is the grammar's own
/// disambiguator (§3): a dotted item is a condition combinator and ranks by its
/// axis, an undotted one is a declaration and ranks by its property.
fn css_item_rank(dotted: bool, name: &str) -> Option<StyleLinkRank> {
    if dotted {
        return STYLE_CONDITION_METHODS
            .iter()
            .find(|(condition, _)| *condition == name)
            .map(|(_, axis)| StyleLinkRank::Condition(*axis));
    }
    css_property_rank(name)
}

/// One item of a `css` body as the TOKEN scan sees it, for the safety net's half
/// of the canonicalization.
struct CssTokenItem {
    rank: Option<StyleLinkRank>,
    /// The whole item: a declaration through its `;`, a nested rule through its
    /// closing `}`.
    range: std::ops::Range<usize>,
    /// A nested rule's body `{`, so the recursion reaches its items too.
    body_open: Option<usize>,
}

/// The items of the `css` body whose `{` sits at `open`, in written order, and
/// the index of the `}` that closes it.
///
/// `None` for a body that does not scan. The net then leaves the block's tokens
/// exactly as they came, which is the correct degradation: an unsorted stream on
/// both sides still compares equal.
fn css_body_items(tokens: &[Token<'_>], open: usize) -> Option<(Vec<CssTokenItem>, usize)> {
    let mut items = Vec::new();
    let mut cursor = open + 1;
    loop {
        match tokens.get(cursor)? {
            Token::Ctrl('}') => return Some((items, cursor)),
            // `.name { … }` / `.name(a, b) { … }` — a condition combinator.
            Token::Ctrl('.') => {
                let Some(Token::Ident(name)) = tokens.get(cursor + 1) else {
                    return None;
                };
                let mut scan = cursor + 2;
                if matches!(tokens.get(scan), Some(Token::Ctrl('('))) {
                    scan = balanced_end(tokens, scan)? + 1;
                }
                // A69: a `;` here is a CHAIN LINK, which ranks as a barrier —
                // an opaque method may write any property, so nothing sorts
                // across it, exactly as for an unknown declaration.
                if matches!(tokens.get(scan), Some(Token::Ctrl(';'))) {
                    items.push(CssTokenItem {
                        rank: None,
                        range: cursor..scan + 1,
                        body_open: None,
                    });
                    cursor = scan + 1;
                    continue;
                }
                if !matches!(tokens.get(scan), Some(Token::Ctrl('{'))) {
                    return None;
                }
                let body_open = scan;
                let end = balanced_end(tokens, body_open)?;
                items.push(CssTokenItem {
                    rank: css_item_rank(true, name),
                    range: cursor..end + 1,
                    body_open: Some(body_open),
                });
                cursor = end + 1;
            }
            // `property(value);` — the property is span-adjacent name and `-`
            // tokens (`flex-direction` is three, `--color-ink` is five), which
            // the parser has already proved adjacent by accepting the file, and
            // then an ordinary argument list (A101).
            _ => {
                let mut property = String::new();
                let mut scan = cursor;
                while let Some(token) = tokens.get(scan) {
                    match token {
                        Token::Op("-") => property.push('-'),
                        Token::Op(_)
                        | Token::Ctrl(_)
                        | Token::String(_)
                        | Token::MultilineString(_)
                        | Token::Number(..) => break,
                        // An identifier, or any keyword — CSS property names are
                        // not vilan's reserved words (`for`, `type`, `css`).
                        name => property.push_str(&name.to_string()),
                    }
                    scan += 1;
                }
                if property.is_empty() || !matches!(tokens.get(scan), Some(Token::Ctrl('('))) {
                    return None;
                }
                scan = balanced_end(tokens, scan)? + 1;
                if !matches!(tokens.get(scan), Some(Token::Ctrl(';'))) {
                    return None;
                }
                items.push(CssTokenItem {
                    rank: css_item_rank(false, &property),
                    range: cursor..scan + 1,
                    body_open: None,
                });
                cursor = scan + 1;
            }
        }
    }
}

/// The body at `open` with its items in canonical order — `{` and `}` included
/// — and the index just past the `}`.
fn sorted_css_body<'src>(tokens: &[Token<'src>], open: usize) -> Option<(Vec<Token<'src>>, usize)> {
    let (items, close) = css_body_items(tokens, open)?;
    let ranks: Vec<Option<StyleLinkRank>> = items.iter().map(|item| item.rank).collect();
    let order =
        canonical_permutation(&ranks).unwrap_or_else(|| (0..items.len()).collect::<Vec<usize>>());
    let mut body = vec![Token::Ctrl('{')];
    for at in order {
        let item = &items[at];
        match item.body_open {
            // A nested rule: its HEAD may hold a block of its own
            // (`.within(css_name(), …)`), and its body sorts by the same rule.
            Some(body_open) => {
                body.extend(sort_css_blocks(
                    tokens[item.range.start..body_open].to_vec(),
                ));
                let (inner, _) = sorted_css_body(tokens, body_open)?;
                body.extend(inner);
            }
            // A declaration: an argument is an ordinary expression and may
            // hold a block of its own.
            None => body.extend(sort_css_blocks(tokens[item.range.clone()].to_vec())),
        }
    }
    body.push(Token::Ctrl('}'));
    Some((body, close + 1))
}

/// Reorders the items of every `css { … }` block into the canonical order, so
/// that a source block and the printer's reordered reprint reduce to the same
/// token sequence. Every other token keeps its position, so the net still
/// catches every other reordering.
///
/// A `style()` chain inside a hole is already canonical by the time this runs —
/// [`normalize`] applies [`sort_style_chains`] to the whole stream first, and
/// that scan walks straight through a block's tokens.
// `pub` (doc-hidden) only so the external corpus tripwire in
// `tests/parse_differential.rs` mirrors the net's css-block canonicalization
// through this ONE implementation rather than a divergent copy — the same
// "cannot disagree" guarantee [`sort_style_chains`] carries. Not part of the
// supported API.
#[doc(hidden)]
pub fn sort_css_blocks<'src>(tokens: Vec<Token<'src>>) -> Vec<Token<'src>> {
    let mut result: Vec<Token<'src>> = Vec::with_capacity(tokens.len());
    let mut index = 0;
    while index < tokens.len() {
        // The block's own two-token gate, the one the parser uses: the keyword
        // and a `{`. Every other `css` is a parse error today, so nothing else
        // can reach here in a file that formatted.
        if matches!(tokens.get(index), Some(Token::Css))
            && matches!(tokens.get(index + 1), Some(Token::Ctrl('{')))
            && let Some((body, past)) = sorted_css_body(&tokens, index + 1)
        {
            result.push(Token::Css);
            result.extend(body);
            index = past;
            continue;
        }
        result.push(tokens[index].clone());
        index += 1;
    }
    result
}

// --- Organize imports (the editor action) ------------------------------------
//
// The LSP "Organize Imports" source action both *sorts* a file's top-level
// import runs — in exactly the order `vilan fmt` produces, through the same
// [`import_sort_key`], so the two can never disagree — and *prunes* the leaves
// an editor's analyzer reports as unused. Sorting is the formatter's job either
// way; the usage decision is the editor's, threaded in as the `keep` predicate.
// Pruning is deliberately NOT part of `vilan fmt` (fmt has no analyzer), so it
// lives only behind this entry point.

/// One organized top-level import run: the source span it currently occupies and
/// the canonical replacement text (empty when the whole run pruned away). The LSP
/// turns each into a `TextEdit`.
pub struct ImportRunEdit {
    pub span: Span,
    pub replacement: String,
}

/// A pruned import statement awaiting canonical rendering. Two statements
/// render from their ORIGINAL node — a re-export, which is surface rather than
/// usage and is never pruned, and E180's collision guard, whose whole answer is
/// "this statement stands exactly as it was written" — and an `import`/`use`
/// that survived whole or in part renders from a node rebuilt to carry only the
/// leaves `keep` retained.
enum PrunedStatement<'ast, 'src> {
    AsWritten(&'ast Node<'src>),
    Rebuilt(Node<'src>),
}

impl<'src> PrunedStatement<'_, 'src> {
    fn node(&self) -> &Node<'src> {
        match self {
            PrunedStatement::AsWritten(node) => node,
            PrunedStatement::Rebuilt(node) => node,
        }
    }
}

/// Prunes an import path to the leaves `keep` retains, returning the surviving
/// branch — or `None` if every leaf was dropped. `keep(name_span)` is asked of
/// each *terminal* segment (the actual imported name): a `Path` with a `::`
/// continuation survives iff its continuation does, and a brace `Set` keeps its
/// surviving branches (`{ a, b }` with `b` unused becomes `{ a }`), dying only
/// when all of them go.
fn prune_import_branch<'src>(
    branch: &ImportBranch<'src>,
    keep: &dyn Fn(Span) -> bool,
) -> Option<ImportBranch<'src>> {
    match branch {
        ImportBranch::Path(name, span, ImportTail::Leaf) => {
            keep(*span).then_some(ImportBranch::Path(name, *span, ImportTail::Leaf))
        }
        // An aliased leaf is asked about at its ALIAS span, which is the name
        // the file actually binds and therefore the one it can fail to use
        // (E142); `collect_import_leaf_spans` offers the same span, so the
        // organizer and the editor's fade go on asking one question.
        ImportBranch::Path(name, span, ImportTail::Alias(alias, alias_span)) => keep(*alias_span)
            .then_some(ImportBranch::Path(
                name,
                *span,
                ImportTail::Alias(alias, *alias_span),
            )),
        ImportBranch::Path(name, span, ImportTail::Continue(child)) => {
            prune_import_branch(child, keep).map(|pruned| {
                ImportBranch::Path(name, *span, ImportTail::Continue(Box::new(pruned)))
            })
        }
        // B318: a marked leaf prunes on the leaf's own question and keeps its
        // marker. `#` is a fact about the author's intent, not a formatting
        // decision, and stripping it would silently re-arm the §5 warning.
        ImportBranch::Reach(marker, inner) => prune_import_branch(inner, keep)
            .map(|pruned| ImportBranch::Reach(*marker, Box::new(pruned))),
        // B318 S3: a selector is a TERMINAL kind, asked about at its own
        // `(impl …)` span — the span the analyzer banked the selector's
        // resolution under, so the editor's fade and the organizer's prune go
        // on asking one question. The surviving copy drops the subject NODE: a
        // pruned branch exists to be printed, and the text is what prints.
        ImportBranch::Selector(selector) => keep(selector.span).then(|| {
            ImportBranch::Selector(Box::new(ImplSelector {
                subject: None,
                subject_text: selector.subject_text.clone(),
                trait_: None,
                trait_text: selector.trait_text.clone(),
                members: selector.members.clone(),
                span: selector.span,
            }))
        }),
        ImportBranch::Set(branches) => {
            let kept: Vec<ImportBranch<'src>> = branches
                .iter()
                .filter_map(|branch| prune_import_branch(branch, keep))
                .collect();
            (!kept.is_empty()).then_some(ImportBranch::Set(kept))
        }
    }
}

/// The MODULE an import statement reaches into: its path with the leaves
/// removed, the span of that module's own segment, and how many segments the
/// truncation left (E168).
///
/// `import pkg::a::b;` reaches into `pkg::a`; so does `import pkg::a::{ b, c };`
/// — a brace set's common prefix IS the path before it, which is why one
/// truncation answers both. A statement whose leaf is its second segment
/// (`import pkg::a;`, `import std::json;`) truncates to the ORIGIN alone, and an
/// origin is not a module whose file declares anything: the count is returned so
/// the caller can refuse that case rather than rewrite `import pkg::a;` into
/// `import pkg;`.
fn import_module_branch<'src>(
    branch: &ImportBranch<'src>,
) -> Option<(ImportBranch<'src>, Span, usize)> {
    match branch {
        // This segment IS the leaf: there is no module path below it, and the
        // parent turns itself into the terminal segment on the `None`.
        ImportBranch::Path(_, _, ImportTail::Leaf | ImportTail::Alias(..)) => None,
        ImportBranch::Path(name, span, ImportTail::Continue(child)) => {
            match import_module_branch(child) {
                Some((inner, module_span, depth)) => Some((
                    ImportBranch::Path(name, *span, ImportTail::Continue(Box::new(inner))),
                    module_span,
                    depth + 1,
                )),
                None => Some((ImportBranch::Path(name, *span, ImportTail::Leaf), *span, 1)),
            }
        }
        // A marked segment is the segment it marks, for the purpose of naming
        // the module reached into.
        ImportBranch::Reach(marker, inner) => {
            import_module_branch(inner).map(|(branch, span, depth)| {
                (ImportBranch::Reach(*marker, Box::new(branch)), span, depth)
            })
        }
        // A brace set with no path before it has no module to name; neither
        // does a bare selector.
        ImportBranch::Set(_) | ImportBranch::Selector(_) => None,
    }
}

/// What the organizer does with an `import` statement every one of whose leaves
/// pruned away (E168, re-pointed at B318's selectors).
///
/// The statement may still be the only thing carrying an `impl` the file calls
/// a method from, and the fix is the narrowest spelling that keeps it. Before
/// selectors that was the whole module; with them it is the selector, when the
/// file's uses of that module's blocks all come from ONE subject
/// (`visibility.md` §7.2) — the precise statement of what the file actually
/// needs, and the thing E168's own item said this would become.
#[derive(Clone)]
pub enum ModuleRescue {
    /// The module brings the file nothing: the statement goes.
    No,
    /// `import <module>;` — the file uses more of the module than one block.
    Module,
    /// `import <module>::{ (impl <subject>) };` — it uses exactly one block's
    /// members. The string is the subject as it should be rendered.
    Selector(String),
    /// E180: the module IS needed, but `import <module>;` would BIND the module
    /// segment's name and the file has already taken it — kolt's generated
    /// `src/lucide/lib.vl` declares `fun option()`, and the rescue
    /// `import std::option;` bound `option` over it, so the organized file
    /// stopped checking ("`option` is a module, not a value"). The organizer may
    /// never write a statement whose new name collides, and the only edit that
    /// is certainly safe on a file that builds is no edit: the statement is
    /// printed exactly as written, and — E114/E173's contract, that what fades
    /// is what the action removes — its leaves do NOT fade.
    Keep,
}

/// E168: the statement `branch` becomes when every one of its leaves pruned
/// away but `keep_module` says the module it reaches into is still needed —
/// `import pkg::a;`, rendered through the canonical printer like any other
/// surviving statement. [`RescuedImport::Dropped`] when the module is not
/// wanted, or when the truncation would leave an ORIGIN rather than a module
/// (see [`import_module_branch`]); [`RescuedImport::Verbatim`] when the rescue
/// would bind a name this file has already taken (E180).
///
/// The predicate is asked at the module SEGMENT's span, which is the span the
/// analyzer recorded the module's own reference at — so the editor answers it
/// from the same table it answers the leaf question from, and the two cannot
/// drift.
fn module_only_import_branch<'src>(
    branch: &ImportBranch<'src>,
    keep_module: &dyn Fn(Span) -> ModuleRescue,
) -> RescuedImport<'src> {
    let Some((module, module_span, depth)) = import_module_branch(branch) else {
        return RescuedImport::Dropped;
    };
    if depth < 2 {
        return RescuedImport::Dropped;
    }
    match keep_module(module_span) {
        ModuleRescue::No => RescuedImport::Dropped,
        ModuleRescue::Module => RescuedImport::Narrowed(module),
        ModuleRescue::Selector(subject) => {
            RescuedImport::Narrowed(attach_selector(module, subject))
        }
        // E180's collision guard. The caller has the statement's own node and
        // reprints that; the truncation computed above is thrown away, which is
        // the point — a `Keep` is the organizer declining to narrow anything.
        ModuleRescue::Keep => RescuedImport::Verbatim,
    }
}

/// What [`module_only_import_branch`] decided about an import statement every
/// one of whose leaves pruned away — the three-way answer [`ModuleRescue`]
/// became once E180 added an outcome that is neither a deletion nor a rewrite.
enum RescuedImport<'src> {
    /// The module brings the file nothing (or the truncation would leave an
    /// ORIGIN): the statement goes.
    Dropped,
    /// The narrower statement the rescue prints in its place.
    Narrowed(ImportBranch<'src>),
    /// The statement stands exactly as written (E180).
    Verbatim,
}

/// `<module>` rewritten as `<module>::{ (impl <subject>) }` — the module path's
/// terminal segment given a brace set holding one synthesized selector.
///
/// The selector carries no subject NODE: it exists to be printed, and the text
/// is what prints ([`ImplSelector::subject`] says so).
fn attach_selector<'src>(module: ImportBranch<'src>, subject: String) -> ImportBranch<'src> {
    match module {
        ImportBranch::Path(name, span, ImportTail::Continue(child)) => ImportBranch::Path(
            name,
            span,
            ImportTail::Continue(Box::new(attach_selector(*child, subject))),
        ),
        ImportBranch::Path(name, span, _) => ImportBranch::Path(
            name,
            span,
            ImportTail::Continue(Box::new(ImportBranch::Set(vec![ImportBranch::Selector(
                Box::new(ImplSelector {
                    subject: None,
                    subject_text: Cow::Owned(subject),
                    trait_: None,
                    trait_text: None,
                    members: Vec::new(),
                    span: Span::default(),
                }),
            )]))),
        ),
        other => other,
    }
}

// --- Canonical element-head order --------------------------------------------
//
// `vilan fmt` canonicalizes the order of the items in an element HEAD (E151) —
// the import sorter's and the style-chain sorter's third sibling, and the one
// whose commuting groups are the easiest to state and the easiest to get wrong.
//
// An element head holds three kinds of item, and the desugar
// (`crates/vilan-core/src/elements.rs`) is the whole argument about which of
// them commute:
//
//   * an UNDOTTED attribute `name(value)` lowers to `.attr("name", value)`,
//     which fills the attribute slot called `name` on the view and nothing
//     else;
//   * an `on:event(handler)` lowers to `.on("event", handler)` (or `.on_event`
//     for a one-parameter handler), which fills the handler slot called
//     `event` and nothing else;
//   * a DOTTED item splices VERBATIM as a chain link — `.class(…)`,
//     `.styled(…)`, `.bind_text(…)`, a user method — and the formatter knows
//     nothing whatever about what slots it writes.
//
// So the first two kinds commute with each other and among themselves (two
// distinct slots are independent; two items naming the SAME slot are a
// last-wins pair the STABLE sort keeps in written order), and the third does
// not commute with anything: `.styled(s)` writes `class`, `.child(…)` appends
// in order, and a user method may write whatever it likes.
//
// The rule that follows is the style sorter's barrier rule, one construct over:
// a dotted link is a BARRIER holding its position absolutely, items sort only
// within the runs BETWEEN barriers, and no link ever moves relative to another
// link. That is correct with zero knowledge of user code, and it degrades
// gracefully — a head that is all links is left exactly as written.
//
// Within a run the order is [`ELEMENT_ATTRIBUTE_ORDER`] then everything else
// alphabetically, and every `on:` handler after every attribute, alphabetically
// among themselves. The six leading names are the ones a reader looks for first:
// what the element IS (`id`, `name`, `type`), then what it POINTS AT (`for`,
// `href`, `src`).
//
// What the reorder cannot change is what the element BUILDS. Every moved item
// fills a slot named by its own first argument, so the surviving slot map is
// identical across any permutation the rules above allow; only the order the
// slots were INSERTED in differs, which HTML reads as a set exactly as CSS
// reads a class list. `crates/vilan-cli/tests/element_head_order.rs` proves it
// over a corpus, by building each element in written and in sorted order and
// diffing the emitted JS.
//
// Refused outright: a head with a comment anywhere inside it. A reordered head
// would carry its comments to the wrong item, and the comment cursor only moves
// forward — the same refusal the style sorter makes, for the same reason.
//
// One consequence is worth naming rather than leaving to be discovered: an
// attribute's VALUE is an arbitrary expression, so moving the item moves when
// that expression is EVALUATED. Values in practice are literals and signal
// reads, and a style chain's arguments are the same bargain that order shipped
// with — but a value whose side effect has an order is outside what either
// sorter promises.

/// The undotted attribute names that lead an element head, in order. Everything
/// else follows them alphabetically.
///
/// Deliberately short and deliberately not a category table: unlike a `Style`
/// method, an attribute name is open (`data-*`, `aria-*`, a web component's
/// own), so a table that tried to be exhaustive would be wrong the day someone
/// wrote an attribute it had never heard of. These six are the ones a reader
/// looks for first — what the element IS, then what it POINTS AT — and
/// alphabetical is the rule for the rest.
#[doc(hidden)]
pub const ELEMENT_ATTRIBUTE_ORDER: &[&str] = &["id", "name", "type", "for", "href", "src"];

/// One item of an element head, as the ORDER sees it: an undotted attribute by
/// name, an `on:` handler by event name, or a dotted chain link — whose name is
/// deliberately not read, because a link is a barrier whatever it is called.
#[doc(hidden)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ElementHeadKind<'src> {
    Attribute(&'src str),
    Event(&'src str),
    Link,
}

/// The canonical order of `items`, as a permutation of their indices — or
/// `None` when they are already in it, so an unchanged head stays on its
/// existing code path, byte for byte.
///
/// A [`ElementHeadKind::Link`] is a barrier: it keeps its index, and the items
/// on either side of it sort within their own run. The sort is STABLE, so two
/// items that rank equal — two attributes with the same name, two handlers on
/// the same event, the last-wins pairs — keep their written order.
#[doc(hidden)]
pub fn element_head_permutation(items: &[ElementHeadKind<'_>]) -> Option<Vec<usize>> {
    let mut order: Vec<usize> = Vec::with_capacity(items.len());
    let mut run: Vec<usize> = Vec::new();
    for (at, item) in items.iter().enumerate() {
        if matches!(item, ElementHeadKind::Link) {
            run.sort_by_key(|index| element_head_sort_key(&items[*index]));
            order.append(&mut run);
            order.push(at);
            continue;
        }
        run.push(at);
    }
    run.sort_by_key(|index| element_head_sort_key(&items[*index]));
    order.append(&mut run);
    (order != (0..items.len()).collect::<Vec<_>>()).then_some(order)
}

/// One head item's sort key within its run: attributes before handlers, the
/// six leading names before every other attribute, alphabetical inside each
/// band.
fn element_head_sort_key<'src>(item: &ElementHeadKind<'src>) -> (u8, usize, &'src str) {
    match item {
        ElementHeadKind::Attribute(name) => (
            0,
            ELEMENT_ATTRIBUTE_ORDER
                .iter()
                .position(|leading| leading == name)
                .unwrap_or(ELEMENT_ATTRIBUTE_ORDER.len()),
            name,
        ),
        ElementHeadKind::Event(name) => (1, 0, name),
        // Unreachable: a link is a barrier and never enters a run.
        ElementHeadKind::Link => (2, 0, ""),
    }
}

/// One head item as the order sees it. The one place an `ElementHeadItem` is
/// classified, shared by the printer and by [`element_heads`], so the corpus
/// proof and the formatter cannot disagree about what an item IS.
fn element_head_kind<'src>(
    item: &crate::node::ElementHeadItem<'src>,
    source: &'src str,
) -> ElementHeadKind<'src> {
    match item {
        crate::node::ElementHeadItem::Chain(_) => ElementHeadKind::Link,
        crate::node::ElementHeadItem::Event((name, _), _) => ElementHeadKind::Event(name),
        crate::node::ElementHeadItem::Attribute(name, _) => {
            ElementHeadKind::Attribute(&source[name.into_range()])
        }
    }
}

/// Reorders the head items of every element in `tokens` into the canonical
/// order — the TOKEN-level twin of the printer's own reorder, and the thing
/// that lets the safety net accept it.
///
/// `format` re-lexes its output and compares the token stream with the input's,
/// so a printer that MOVES tokens has to be matched by a pass that reduces both
/// sides to one canonical sequence — exactly what [`sort_import_runs`] and
/// [`sort_style_chains`] do for the other two orders. Everything else must
/// still match token for token, so the net keeps catching every OTHER
/// reordering.
///
/// The scan is deliberately conservative. A head it cannot read to a `>` or
/// `/>` — a turbofish on a chain link, an unbalanced group, anything the shape
/// below does not cover — is left exactly as written, which can only cost a
/// reorder (the net then refuses the reprint and the file stays unformatted),
/// never produce a wrong one. Two consequences of the token stream carrying no
/// spans are worth naming: `<` is also less-than and a generic's bracket, and a
/// hyphenated name is several tokens. The first is harmless because a head of
/// two or more items that closes with `>` is an element by the same grammar the
/// parser reads; the second is handled by joining `name - name` runs the way
/// `Parser::element_name_text` does, which is what the printer emits.
///
/// Nesting is reached by recursion into each item's own tokens (a `.child(…)`
/// link carrying an element) and by the outer scan continuing past the head
/// (the element's children).
#[doc(hidden)]
pub fn sort_element_heads<'src>(tokens: Vec<Token<'src>>) -> Vec<Token<'src>> {
    let mut result: Vec<Token<'src>> = Vec::with_capacity(tokens.len());
    let mut index = 0;
    while index < tokens.len() {
        if matches!(tokens[index], Token::Ctrl('<'))
            && let Some((head_start, items, head_end)) = element_head_item_tokens(&tokens, index)
            && items.len() >= 2
        {
            let names: Vec<&str> = items.iter().map(|item| item.name.as_str()).collect();
            let kinds: Vec<ElementHeadKind<'_>> = items
                .iter()
                .zip(&names)
                .map(|(item, name)| match item.group {
                    HEAD_GROUP_ATTRIBUTE => ElementHeadKind::Attribute(name),
                    HEAD_GROUP_EVENT => ElementHeadKind::Event(name),
                    _ => ElementHeadKind::Link,
                })
                .collect();
            let order = element_head_permutation(&kinds)
                .unwrap_or_else(|| (0..items.len()).collect::<Vec<_>>());
            result.extend(tokens[index..head_start].iter().cloned());
            for at in order {
                let range = items[at].range.clone();
                result.extend(sort_element_heads(tokens[range].to_vec()));
            }
            index = head_end;
            continue;
        }
        result.push(tokens[index].clone());
        index += 1;
    }
    result
}

const HEAD_GROUP_ATTRIBUTE: u8 = 0;
const HEAD_GROUP_EVENT: u8 = 1;
const HEAD_GROUP_LINK: u8 = 2;

/// One head item as [`sort_element_heads`] reads it: which of the three kinds
/// it is, the name the order sorts it by, and the token range that moves whole.
struct HeadItemTokens {
    group: u8,
    name: String,
    range: std::ops::Range<usize>,
}

/// Whether `token` can be part of an element or attribute NAME — the parser's
/// own `peek_at_is_name`, which is "anything but punctuation and a literal", so
/// that a keyword-spelled attribute (`type`, `for`) reads as the name it is.
fn is_element_name_token(token: &Token<'_>) -> bool {
    !matches!(
        token,
        Token::Ctrl(_)
            | Token::Op(_)
            | Token::String(_)
            | Token::MultilineString(_)
            | Token::Number(..)
    )
}

/// The name beginning at `at` — one token, or a hyphenated run joined the way
/// `Parser::element_name_text` joins it — and the index just past it.
fn element_name_tokens(tokens: &[Token<'_>], at: usize) -> Option<(String, usize)> {
    if !tokens.get(at).is_some_and(is_element_name_token) {
        return None;
    }
    let mut text = tokens[at].to_string();
    let mut index = at + 1;
    while matches!(tokens.get(index), Some(Token::Op("-")))
        && tokens.get(index + 1).is_some_and(is_element_name_token)
    {
        text.push('-');
        text.push_str(&tokens[index + 1].to_string());
        index += 2;
    }
    Some((text, index))
}

/// The index just past the group whose OPENING delimiter sits at `open`, or
/// `None` when it never closes.
fn balanced_group_end(tokens: &[Token<'_>], open: usize) -> Option<usize> {
    if !matches!(tokens.get(open), Some(Token::Ctrl('(' | '[' | '{'))) {
        return None;
    }
    let mut depth = 0usize;
    for (offset, token) in tokens[open..].iter().enumerate() {
        match token {
            Token::Ctrl('(' | '[' | '{') => depth += 1,
            Token::Ctrl(')' | ']' | '}') => {
                depth -= 1;
                if depth == 0 {
                    return Some(open + offset + 1);
                }
            }
            _ => {}
        }
    }
    None
}

/// The head items of the element whose `<` sits at `open`: where the head
/// begins (just past the tag), the items, and the index of the closing `>` or
/// of the `/` of a `/>`. `None` when the tokens are not a head this pass reads.
fn element_head_item_tokens(
    tokens: &[Token<'_>],
    open: usize,
) -> Option<(usize, Vec<HeadItemTokens>, usize)> {
    let (_, head_start) = element_name_tokens(tokens, open + 1)?;
    let mut items: Vec<HeadItemTokens> = Vec::new();
    let mut index = head_start;
    loop {
        match tokens.get(index) {
            Some(Token::Ctrl('>')) => return Some((head_start, items, index)),
            Some(Token::Op("/")) if matches!(tokens.get(index + 1), Some(Token::Ctrl('>'))) => {
                return Some((head_start, items, index));
            }
            // A dotted chain link — the barrier. Read strictly: a dot, a name,
            // a call. Anything else (a turbofish, a bare `.field`) declines the
            // whole head rather than guessing where the item ends.
            Some(Token::Ctrl('.')) => {
                if !tokens.get(index + 1).is_some_and(is_element_name_token) {
                    return None;
                }
                let after = balanced_group_end(tokens, index + 2)?;
                items.push(HeadItemTokens {
                    group: HEAD_GROUP_LINK,
                    name: String::new(),
                    range: index..after,
                });
                index = after;
            }
            Some(token) if is_element_name_token(token) => {
                // `on:event(handler)` — read before the attribute form, which
                // would otherwise take `on` as a bare boolean attribute.
                if matches!(token, Token::Ident("on"))
                    && matches!(tokens.get(index + 1), Some(Token::Op(":")))
                    && tokens.get(index + 2).is_some_and(is_element_name_token)
                {
                    let after = balanced_group_end(tokens, index + 3)?;
                    items.push(HeadItemTokens {
                        group: HEAD_GROUP_EVENT,
                        name: tokens[index + 2].to_string(),
                        range: index..after,
                    });
                    index = after;
                    continue;
                }
                let (name, past_name) = element_name_tokens(tokens, index)?;
                // A bare name is a boolean attribute; a `(` opens its value.
                let after = if matches!(tokens.get(past_name), Some(Token::Ctrl('('))) {
                    balanced_group_end(tokens, past_name)?
                } else {
                    past_name
                };
                items.push(HeadItemTokens {
                    group: HEAD_GROUP_ATTRIBUTE,
                    name,
                    range: index..after,
                });
                index = after;
            }
            _ => return None,
        }
    }
}

/// Every element head in `source`, outermost first, each as its items' kinds —
/// what `crates/vilan-cli/tests/element_head_order.rs` reads to assert a
/// tracked fixture still carries a head worth ordering and is already in the
/// canonical order. Returns an empty list when the source does not parse, which
/// the caller reads as "decide nothing".
#[doc(hidden)]
pub fn element_heads(source: &str) -> Vec<Vec<ElementHeadKind<'_>>> {
    let Some(items) = parse(source) else {
        return Vec::new();
    };
    let mut heads = Vec::new();
    for item in &items {
        collect_element_heads(item, source, &mut heads);
    }
    heads
}

fn collect_element_heads<'src>(
    node: &Spanned<Node<'src>>,
    source: &'src str,
    heads: &mut Vec<Vec<ElementHeadKind<'src>>>,
) {
    if let Node::Element(body) = &node.0 {
        heads.push(
            body.head
                .iter()
                .map(|item| element_head_kind(item, source))
                .collect(),
        );
    }
    node.0
        .for_each_child(&mut |child| collect_element_heads(child, source, heads));
}

/// The source spans of every TOP-LEVEL `import` / `use` / re-export statement.
///
/// The organize-imports usage model needs to tell a reference written by the
/// file's own CODE from one written by its import list. An import path's
/// segments resolve to the very definitions its leaves bind, so a model that
/// counts every reference alike lets an import justify its own existence and it
/// can then never be pruned — which is what kept an unused `Result::{ self }`
/// alive forever (kolt.local 004). Returns an empty list when the source does
/// not parse, which the caller reads as "decide nothing".
pub fn import_statement_spans(source: &str) -> Vec<Span> {
    let Some(items) = parse(source) else {
        return Vec::new();
    };
    items
        .iter()
        .filter(|item| import_kind_and_branch(&item.0).is_some())
        .map(|item| item.1)
        .collect()
}

/// Every top-level import LEAF's terminal-name span, in source order — the
/// spans an editor asks about when it fades the imports nobody uses (E114).
///
/// The walk is [`prune_import_branch`]'s, so the editor and the organizer are
/// asking about exactly one set of leaves: what the organizer would prune is
/// what the editor fades, and nothing else can drift between them. A RE-EXPORT
/// is excluded here for the same reason the organizer never prunes one —
/// `export import` binds a name for somebody else, so this file not using it is
/// the whole point rather than a mistake.
///
/// Empty when the source does not parse, which the caller reads as "decide
/// nothing" — the same contract [`import_statement_spans`] has.
pub fn import_leaf_name_spans(source: &str) -> Vec<Span> {
    let Some(items) = parse(source) else {
        return Vec::new();
    };
    let mut spans = Vec::new();
    for item in items.iter() {
        if matches!(item.0, Node::Export(..)) {
            continue;
        }
        let Some((_, branch)) = import_kind_and_branch(&item.0) else {
            continue;
        };
        collect_import_leaf_spans(branch, &mut spans);
    }
    spans
}

/// E255: one import leaf that binds what an EARLIER leaf of the file already
/// binds — the same path under the same name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DuplicateImport {
    /// The repeated leaf's name span (its alias's, where it has one).
    pub span: Span,
    /// The name it binds.
    pub name: String,
    /// The span of the earlier leaf it repeats.
    pub first: Span,
}

/// E255: every top-level `import` leaf that repeats an earlier one — what
/// Organize Imports' duplicate pass (E251) removes. Two leaves repeat when
/// they reach the same path and bind the same name: `import a::B;` twice,
/// `import a::{ B, B };`, `import a::B;` beside `import a::{ B, C };`, and a
/// module import beside a `self` leaf of the same module. An alias is a
/// different binding (`import a::B as D;` repeats nothing), and an `only`
/// import, a `use`, a re-export and a marked or selector branch are not
/// compared at all — the organizer leaves them as written.
pub fn duplicate_import_leaves(source: &str) -> Vec<DuplicateImport> {
    let Some(items) = parse(source) else {
        return Vec::new();
    };
    let mut seen: Vec<(Vec<&str>, &str, Span)> = Vec::new();
    let mut duplicates = Vec::new();
    for item in items.iter() {
        let Node::Import(branch, ImportModifier::None) = &item.0 else {
            continue;
        };
        let mut leaves: Vec<(Vec<&str>, &str, Span)> = Vec::new();
        if !collect_bound_leaves(branch, &mut Vec::new(), &mut leaves) {
            continue;
        }
        for (path, bound, span) in leaves {
            match seen
                .iter()
                .find(|(seen_path, seen_bound, _)| *seen_path == path && *seen_bound == bound)
            {
                Some((_, _, first)) => duplicates.push(DuplicateImport {
                    span,
                    name: bound.to_string(),
                    first: *first,
                }),
                None => seen.push((path, bound, span)),
            }
        }
    }
    duplicates
}

/// [`duplicate_import_leaves`]' walk: each leaf as (the full path it reaches,
/// the name it binds, its span) — a `self` leaf reaches its group's own path
/// and binds that path's last segment. `false` for a branch the duplicate
/// pass does not compare (a reach marker, a selector).
fn collect_bound_leaves<'src>(
    branch: &ImportBranch<'src>,
    prefix: &mut Vec<&'src str>,
    out: &mut Vec<(Vec<&'src str>, &'src str, Span)>,
) -> bool {
    match branch {
        ImportBranch::Path(name, span, tail) => {
            let (path, default_name) = if *name == "self" {
                (prefix.clone(), prefix.last().copied())
            } else {
                let mut path = prefix.clone();
                path.push(name);
                (path, Some(*name))
            };
            match tail {
                ImportTail::Continue(child) => {
                    prefix.push(name);
                    let compared = collect_bound_leaves(child, prefix, out);
                    prefix.pop();
                    compared
                }
                ImportTail::Leaf => match default_name {
                    Some(bound) => {
                        out.push((path, bound, *span));
                        true
                    }
                    None => false,
                },
                ImportTail::Alias(alias, alias_span) => {
                    out.push((path, alias, *alias_span));
                    true
                }
            }
        }
        ImportBranch::Set(branches) => branches
            .iter()
            .all(|branch| collect_bound_leaves(branch, prefix, out)),
        ImportBranch::Reach(..) | ImportBranch::Selector(_) => false,
    }
}

/// [`import_leaf_name_spans`]' recursion: a `Path` with a `::` continuation
/// defers to the continuation, a brace `Set` yields every member's leaf, and a
/// terminal `Path` IS the leaf.
fn collect_import_leaf_spans(branch: &ImportBranch<'_>, out: &mut Vec<Span>) {
    match branch {
        ImportBranch::Path(_, span, ImportTail::Leaf) => out.push(*span),
        ImportBranch::Path(_, _, ImportTail::Alias(_, alias_span)) => out.push(*alias_span),
        ImportBranch::Path(_, _, ImportTail::Continue(child)) => {
            collect_import_leaf_spans(child, out)
        }
        ImportBranch::Reach(_, inner) => collect_import_leaf_spans(inner, out),
        ImportBranch::Set(branches) => {
            for branch in branches {
                collect_import_leaf_spans(branch, out);
            }
        }
        // A selector binds no name, but it IS a terminal the organizer prunes,
        // so it is offered at its own span (`prune_import_branch`'s arm asks
        // the same one).
        ImportBranch::Selector(selector) => out.push(selector.span),
    }
}

/// Organizes a file's *top-level* import runs: sorts each into canonical order
/// (the shared [`import_sort_key`], identical to `vilan fmt`) and, per `keep`,
/// prunes unused leaves. Returns one [`ImportRunEdit`] per run whose canonical
/// form differs from the source — an already-organized run yields nothing.
/// `keep(name_span)` decides whether the import leaf whose terminal name occupies
/// `name_span` survives; pass `|_| true` for sort-only. `None` when the source
/// doesn't parse cleanly (no edit would be safe). Block-scoped imports live
/// inside item bodies, not the top-level list, so they are never considered.
///
/// `keep_module(module_span)` is the SECOND question, and it is asked only of a
/// statement `keep` emptied out (E168): an `import` brings every `impl` in the
/// module's file with it whatever leaf it names, so a statement whose leaves are
/// all unused may still be the only thing carrying a method the file calls.
/// Answering [`ModuleRescue::Module`] rewrites it to `import <module>;` instead
/// of deleting it, and [`ModuleRescue::Selector`] to the narrower
/// `import <module>::{ (impl T) };` (B318 S3) — the fade stays on the leaf,
/// which is genuinely unused, and the build stays green. Pass
/// `|_| ModuleRescue::No` to prune exactly as before.
pub fn organize_import_runs(
    source: &str,
    keep: &dyn Fn(Span) -> bool,
    keep_module: &dyn Fn(Span) -> ModuleRescue,
) -> Option<Vec<ImportRunEdit>> {
    let items = parse(source)?;
    // The organizer rewrites import STATEMENTS, never the comments around them,
    // so the comment width knob cannot reach its output.
    let mut printer = Printer::new(source, FormatOptions::default());
    Some(printer.organize_runs(&items, keep, keep_module))
}

/// One organizer entry: its sort key, its source position, the statement, and
/// the trailing comment that travels with it.
type ImportEntry<'ast, 'src> = (
    ImportSortKey,
    usize,
    PrunedStatement<'ast, 'src>,
    Option<&'src str>,
);

/// E251: Organize Imports removes DUPLICATE imports. The code action only —
/// `vilan fmt` deletes no code, and never reaches here.
///
/// - **Identical statements collapse** to the first, under the same key the
///   run is sorted by (a brace set's order is not part of an import's
///   identity) — and an `export`, a `use` and an `only` import are each their
///   own kind, never one another's duplicate.
/// - **Statements over one module merge** into one group when the module has
///   a brace group — `import a::b::C;` and `import a::b::{ C, D };` are
///   `import a::b::{ C, D };`, and so are `import a::b::D;` and `import
///   a::b::{ C }` — or when a name is reachable through two of them; a name
///   repeated in one group drops. Distinct single members with no group stay
///   the separate lines they are (`import a::b::C; import a::b::D;` is
///   canonical, as it always was). "One module"
///   is a prefix of at least two segments: `import std::json;` and `import
///   std::io;` share only the ORIGIN.
/// - **A module import beside a member import of that module** merges into the
///   `self` form: `import std::json;` and `import std::json::{ Json };` are
///   `import std::json::{ self, Json };` (the printer puts `self` first, E146);
///   `import std::json as j;` becomes `self as j`.
/// - **An alias is a different import**: `import a::B as D;` stays beside
///   `import a::B;`.
///
/// Conservative where an edit could lose something: a statement carrying a
/// trailing comment, an `only` or `use` statement, a re-export, and any branch
/// holding a reach marker, a selector or a nested path is left exactly as it
/// is (identical-statement collapse aside, which keeps the first and its
/// comment). Idempotent: a merged run has nothing left to merge.
fn merge_duplicate_imports<'ast, 'src>(
    entries: Vec<ImportEntry<'ast, 'src>>,
) -> Vec<ImportEntry<'ast, 'src>> {
    // Identical statements: the first stays; a later one's comment moves up
    // only when the first has none, and two different comments keep both.
    let mut kept: Vec<ImportEntry<'ast, 'src>> = Vec::with_capacity(entries.len());
    for entry in entries {
        let shape = statement_shape(entry.2.node());
        if let Some(first) = kept
            .iter_mut()
            .find(|first| first.0 == entry.0 && statement_shape(first.2.node()) == shape)
        {
            match (first.3, entry.3) {
                (_, None) => continue,
                (None, Some(comment)) => {
                    first.3 = Some(comment);
                    continue;
                }
                (Some(left), Some(right)) if left == right => continue,
                _ => {}
            }
        }
        kept.push(entry);
    }

    // The mergeable statements, flattened to (module prefix, leaves).
    let flat: Vec<Option<FlatImport<'src>>> = kept
        .iter()
        .map(
            |(_, _, statement, trailing)| match (statement.node(), trailing) {
                (Node::Import(branch, ImportModifier::None), None) => flatten_import(branch),
                _ => None,
            },
        )
        .collect();
    // Every module a group can form over: a braced statement's prefix, or a
    // single member's.
    let modules: Vec<&[&'src str]> = flat
        .iter()
        .flatten()
        .map(|import| import.prefix.as_slice())
        .filter(|prefix| prefix.len() >= 2)
        .collect();
    // Each mergeable entry's group: the module it imports from, or — a module
    // import of a module another statement imports from — that module, as
    // its `self`.
    // (module, member entries, their leaves, whether a module import joined
    // it as `self`)
    let mut groups: Vec<(Vec<&'src str>, Vec<usize>, Vec<FlatLeaf<'src>>, bool)> = Vec::new();
    for (index, import) in flat.iter().enumerate() {
        let Some(import) = import else {
            continue;
        };
        let (prefix, leaves, as_self) = match import.leaves.as_slice() {
            [leaf] if !import.braced => {
                let mut full = import.prefix.clone();
                full.push(leaf.name);
                if modules.contains(&full.as_slice()) {
                    (
                        full,
                        vec![FlatLeaf {
                            name: "self",
                            alias: leaf.alias,
                        }],
                        true,
                    )
                } else if leaf.alias.is_some() {
                    // An aliased member is its own import (case 4).
                    continue;
                } else {
                    (import.prefix.clone(), import.leaves.clone(), false)
                }
            }
            _ => (import.prefix.clone(), import.leaves.clone(), false),
        };
        if prefix.len() < 2 {
            continue;
        }
        match groups.iter_mut().find(|(module, ..)| *module == prefix) {
            Some((_, members, group_leaves, joined)) => {
                members.push(index);
                group_leaves.extend(leaves);
                *joined |= as_self;
            }
            None => groups.push((prefix, vec![index], leaves, as_self)),
        }
    }

    let mut merged: Vec<Option<ImportEntry<'ast, 'src>>> = kept.into_iter().map(Some).collect();
    for (prefix, members, leaves, joined_as_self) in groups {
        let mut unique: Vec<FlatLeaf<'src>> = Vec::with_capacity(leaves.len());
        for leaf in leaves {
            if !unique.contains(&leaf) {
                unique.push(leaf);
            }
        }
        // What merges: a leaf reachable twice (across the group's statements
        // or inside one brace set), a brace group the module's other lines
        // join, or a module import joining its members as `self`. Single
        // unbraced members with nothing else stay separate lines.
        let repeated = unique.len()
            < members
                .iter()
                .filter_map(|member| flat[*member].as_ref())
                .map(|import| import.leaves.len())
                .sum::<usize>();
        let braced_groups = members
            .iter()
            .filter_map(|member| flat[*member].as_ref())
            .filter(|import| import.braced)
            .count();
        if !(repeated || (braced_groups >= 1 && members.len() >= 2) || joined_as_self) {
            continue;
        }
        let position = members
            .iter()
            .filter_map(|member| merged[*member].as_ref().map(|entry| entry.1))
            .min()
            .unwrap_or(0);
        for member in &members {
            merged[*member] = None;
        }
        let node = Node::Import(build_import(&prefix, unique), ImportModifier::None);
        merged[members[0]] = Some((
            node_import_key(&node),
            position,
            PrunedStatement::Rebuilt(node),
            None,
        ));
    }
    merged.into_iter().flatten().collect()
}

/// What an import statement IS, beyond its path — E251's duplicate test keeps
/// an `export`, a `use` and an `only` import apart from a plain `import` of
/// the same path.
#[derive(PartialEq, Eq)]
enum StatementShape {
    Import,
    ImportOnly,
    Use,
    Export,
}

fn statement_shape(node: &Node<'_>) -> StatementShape {
    match node {
        Node::Import(_, ImportModifier::None) => StatementShape::Import,
        Node::Import(_, ImportModifier::Only(_)) => StatementShape::ImportOnly,
        Node::Use(_) => StatementShape::Use,
        _ => StatementShape::Export,
    }
}

/// An import statement as E251 merges it: the module path its leaves are
/// taken from, the leaves, and whether it was written with braces.
struct FlatImport<'src> {
    prefix: Vec<&'src str>,
    leaves: Vec<FlatLeaf<'src>>,
    braced: bool,
}

/// One leaf — a name (or `self`) and its alias, if any. An alias naming the
/// leaf itself is no alias (E145, which the printer drops too).
#[derive(Clone, Copy, PartialEq, Eq)]
struct FlatLeaf<'src> {
    name: &'src str,
    alias: Option<&'src str>,
}

/// `branch` as a [`FlatImport`], or `None` for a shape E251 leaves alone: a
/// reach marker, a selector, a nested path inside braces, a root-level set.
fn flatten_import<'src>(branch: &ImportBranch<'src>) -> Option<FlatImport<'src>> {
    let leaf = |name: &'src str, tail: &ImportTail<'src>| match tail {
        ImportTail::Leaf => Some(FlatLeaf { name, alias: None }),
        ImportTail::Alias(alias, _) => Some(FlatLeaf {
            name,
            alias: (*alias != name).then_some(*alias),
        }),
        ImportTail::Continue(_) => None,
    };
    let mut prefix: Vec<&'src str> = Vec::new();
    let mut current = branch;
    loop {
        match current {
            ImportBranch::Path(name, _, ImportTail::Continue(child)) => {
                prefix.push(name);
                current = child;
            }
            ImportBranch::Path(name, _, tail) => {
                return Some(FlatImport {
                    prefix,
                    leaves: vec![leaf(name, tail)?],
                    braced: false,
                });
            }
            ImportBranch::Set(branches) if !prefix.is_empty() => {
                let leaves = branches
                    .iter()
                    .map(|branch| match branch {
                        ImportBranch::Path(name, _, tail) => leaf(name, tail),
                        _ => None,
                    })
                    .collect::<Option<Vec<_>>>()?;
                return Some(FlatImport {
                    prefix,
                    leaves,
                    braced: true,
                });
            }
            _ => return None,
        }
    }
}

/// The merged statement's branch: `prefix::{ leaves }`, or `prefix::leaf` for
/// one leaf (a lone `self` is the module itself, `prefix`). Spans are empty —
/// a rebuilt statement is printed, never walked.
fn build_import<'src>(prefix: &[&'src str], leaves: Vec<FlatLeaf<'src>>) -> ImportBranch<'src> {
    let nowhere = Span::from(0..0);
    let leaf_branch = |leaf: FlatLeaf<'src>| {
        ImportBranch::Path(
            leaf.name,
            nowhere,
            match leaf.alias {
                Some(alias) => ImportTail::Alias(alias, nowhere),
                None => ImportTail::Leaf,
            },
        )
    };
    let (segments, tail) = match leaves.as_slice() {
        [
            FlatLeaf {
                name: "self",
                alias,
            },
        ] => {
            let (last, head) = prefix.split_last().expect("a module prefix");
            let tail = ImportBranch::Path(
                last,
                nowhere,
                match alias {
                    Some(alias) => ImportTail::Alias(alias, nowhere),
                    None => ImportTail::Leaf,
                },
            );
            (head, tail)
        }
        [only] => (prefix, leaf_branch(*only)),
        _ => (
            prefix,
            ImportBranch::Set(leaves.into_iter().map(leaf_branch).collect()),
        ),
    };
    segments.iter().rev().fold(tail, |child, segment| {
        ImportBranch::Path(segment, nowhere, ImportTail::Continue(Box::new(child)))
    })
}

// --- Insert an import (the add-import quickfix and auto-import completion) --
//
// E54's second formatter entry point: not reorganizing the imports that are
// already there, but growing them by one leaf. `insert_import` extends an
// existing statement that already reaches the target module when one exists
// among the file's top-level imports, and otherwise inserts a brand new,
// canonically-positioned statement — both as ONE minimal [`ImportInsertEdit`],
// never a full reprint of the run (the LSP applies this from a live buffer,
// where a surgical edit is what keeps the cursor and the rest of the file
// untouched).

/// One insertion edit adding a leaf to `source`'s imports — a `TextEdit`
/// shape, like [`ImportRunEdit`] but for growing a file's imports rather than
/// reorganizing the ones already there.
pub struct ImportInsertEdit {
    pub span: Span,
    pub replacement: String,
}

/// A parsed import path's trailing shape, past the segments leading to it —
/// what [`decompose_import_branch`] splits a branch into.
enum ImportLeafShape<'ast, 'src> {
    /// A single trailing name with its own span (`import std::json::Json`).
    Single(&'src str, Span),
    /// A brace-set of trailing names (`import std::json::{ A, B }`).
    Set(&'ast [ImportBranch<'src>]),
    /// An ALIASED leaf (`import std::json::Json as J`) — a shape the
    /// add-import quickfix declines to extend (E142).
    Aliased,
}

/// Splits a parsed import path into the segments leading to its terminal
/// leaf(ves) and the leaf shape itself: `std::json::Json` decomposes to
/// (`["std", "json"]`, `Single("Json", ..)`); `std::json::{ A, B }` to
/// (`["std", "json"]`, `Set([A, B])`); a rare root-level brace set
/// (`import { a, b }`, no leading namespace) to (`[]`, `Set([a, b])`).
fn decompose_import_branch<'ast, 'src>(
    branch: &'ast ImportBranch<'src>,
) -> (Vec<&'src str>, ImportLeafShape<'ast, 'src>) {
    match branch {
        ImportBranch::Path(name, span, ImportTail::Leaf) => {
            (Vec::new(), ImportLeafShape::Single(name, *span))
        }
        // An aliased leaf is not a name the add-import quickfix may fold into a
        // brace set — `{ Json as J, Encode }` would have to keep the alias with
        // its own member and there is no span arithmetic that does — so it
        // decomposes to a shape nothing matches.
        ImportBranch::Path(_, _, ImportTail::Alias(..)) => (Vec::new(), ImportLeafShape::Aliased),
        ImportBranch::Path(name, _, ImportTail::Continue(child)) => match child.as_ref() {
            ImportBranch::Set(branches) => (vec![*name], ImportLeafShape::Set(branches)),
            // A selector binds no name, so a statement that is only a selector
            // is not one the add-import quickfix may extend.
            ImportBranch::Selector(_) => (Vec::new(), ImportLeafShape::Aliased),
            ImportBranch::Path(..) => {
                let (mut prefix, shape) = decompose_import_branch(child);
                prefix.insert(0, name);
                (prefix, shape)
            }
            // A marked continuation is not a shape the add-import quickfix may
            // fold a new name into: the marker says something about the reach
            // that a folded-in sibling does not share.
            ImportBranch::Reach(..) => (Vec::new(), ImportLeafShape::Aliased),
        },
        // Same, for a marked statement head.
        ImportBranch::Reach(..) => (Vec::new(), ImportLeafShape::Aliased),
        ImportBranch::Set(branches) => (Vec::new(), ImportLeafShape::Set(branches)),
        ImportBranch::Selector(_) => (Vec::new(), ImportLeafShape::Aliased),
    }
}

/// The result of [`try_extend_import`]'s probe of ONE existing `import`
/// statement.
enum ExtendOutcome {
    /// This statement doesn't import from the target module at all.
    NoMatch,
    /// It does, and the leaf is already among its names — nothing to do.
    AlreadyImported,
    /// It does, and doesn't have the leaf yet: the edit that adds it.
    Edit(Span, String),
}

/// Tries to extend `branch` — one plain `import` statement's path — with
/// `leaf`, when `branch` already reaches `module_path`: a brace set gains a
/// member inserted at its alphabetically-sorted position (`{ Decode }` ->
/// `{ Decode, Encode }`), and a bare single leaf becomes a two-member set
/// (`Json` -> `{ Encode, Json }`) — both computed from the AST's own leaf
/// spans, never a reprint of the whole statement. A brace set holding a
/// non-flat member (a further `::` continuation inside the set — not a shape
/// a plain leaf list ever takes in practice) is left alone: [`insert_import`]
/// falls back to a new import line rather than guess at reordering it. So is
/// an EMPTY set (`import a::{  };` parses — the set's member list may be
/// empty — and imports nothing): it has no member span to anchor an edit on,
/// and the set itself carries none, so the new name gets its own line too.
fn try_extend_import<'src>(
    branch: &ImportBranch<'src>,
    module_path: &[&str],
    leaf: &str,
) -> ExtendOutcome {
    let (prefix, shape) = decompose_import_branch(branch);
    if prefix != module_path {
        return ExtendOutcome::NoMatch;
    }
    match shape {
        ImportLeafShape::Aliased => ExtendOutcome::NoMatch,
        ImportLeafShape::Single(name, span) => {
            if name == leaf {
                return ExtendOutcome::AlreadyImported;
            }
            let (first, second) = if name < leaf {
                (name, leaf)
            } else {
                (leaf, name)
            };
            ExtendOutcome::Edit(span, format!("{{ {first}, {second} }}"))
        }
        ImportLeafShape::Set(branches) => {
            let mut members: Vec<(&str, Span)> = Vec::with_capacity(branches.len());
            for member in branches {
                match member {
                    ImportBranch::Path(name, span, ImportTail::Leaf) => {
                        if *name == leaf {
                            return ExtendOutcome::AlreadyImported;
                        }
                        members.push((name, *span));
                    }
                    // A non-flat member: don't guess at reordering the set.
                    _ => return ExtendOutcome::NoMatch,
                }
            }
            // An empty set has no member to insert beside (E362).
            let Some((_, last)) = members.last() else {
                return ExtendOutcome::NoMatch;
            };
            match members.iter().find(|(name, _)| *name > leaf) {
                Some((_, span)) => ExtendOutcome::Edit(
                    Span {
                        start: span.start,
                        end: span.start,
                    },
                    format!("{leaf}, "),
                ),
                None => ExtendOutcome::Edit(
                    Span {
                        start: last.end,
                        end: last.end,
                    },
                    format!(", {leaf}"),
                ),
            }
        }
    }
}

/// Only a PLAIN `import` — never a `use` (a different binding form) and never
/// an `export import` (extending someone's re-export with a plain leaf would
/// silently make the new name part of the module's public surface too,
/// which is not what an add-import quickfix asked for).
fn plain_import_branch<'node, 'src>(node: &'node Node<'src>) -> Option<&'node ImportBranch<'src>> {
    match node {
        Node::Import(branch, ..) => Some(branch),
        _ => None,
    }
}

/// Builds the sort key a fresh `import <module_path>::<leaf>;` statement
/// would have, for finding where it belongs among a run's existing entries —
/// without constructing a throwaway AST node to feed [`node_import_key`].
fn fresh_import_sort_key(module_path: &[&str], leaf: &str) -> ImportSortKey {
    let mut branch = TokenBranch::Path(leaf, None, None);
    for segment in module_path.iter().rev() {
        branch = TokenBranch::Path(segment, Some(Box::new(branch)), None);
    }
    import_sort_key(ImportKind::Import, &branch)
}

/// The contiguous run of top-level import-like items starting at the FIRST
/// one found — `(start, end)` index bounds into `items` (`end` exclusive).
/// `None` when `items` has no top-level import at all. Mirrors
/// [`Printer::organize_runs`]'s own run predicate
/// ([`import_kind_and_branch`]), so "the file's first import run" means the
/// same thing here as it does to Organize Imports.
fn first_import_run(items: &[Spanned<Node<'_>>]) -> Option<(usize, usize)> {
    let start = items
        .iter()
        .position(|item| import_kind_and_branch(&item.0).is_some())?;
    let mut end = start;
    while end < items.len() && import_kind_and_branch(&items[end].0).is_some() {
        end += 1;
    }
    Some((start, end))
}

/// The byte offset just past a statement's terminating `;`, scanning forward
/// from `from` — an import node's own span ends at its path, before the `;`
/// (see [`Printer::organize_run`]'s note on the same gap).
fn statement_end(source: &str, from: usize) -> usize {
    let bytes = source.as_bytes();
    let mut index = from;
    while index < bytes.len() && bytes[index] != b';' {
        index += 1;
    }
    if index < bytes.len() {
        index += 1;
    }
    index
}

/// One clean parse of a source buffer, held so repeated [`insert_import`]
/// probes share it (E83): auto-import completion computes an edit for every
/// surviving candidate against the SAME buffer, and the parse is the
/// expensive half of each probe — a bare scope position used to pay it once
/// per candidate (`proposals/proposal/playground-completion.md` §9). Parse
/// once per request, probe once per candidate.
pub struct ParsedSource<'src> {
    source: &'src str,
    items: NodeList<'src>,
}

impl<'src> ParsedSource<'src> {
    /// Parses `source` for [`Self::insert_import`] probes — `None` when it
    /// does not parse cleanly (the formatter's usual safety rule: no edit
    /// would be safe, so no probe could answer either).
    pub fn parse(source: &'src str) -> Option<Self> {
        Some(ParsedSource {
            source,
            items: parse(source)?,
        })
    }

    /// [`insert_import`] against the already-parsed buffer: byte-identical
    /// answers, one parse however many leaves are probed.
    pub fn insert_import(&self, module_path: &[&str], leaf: &str) -> Option<ImportInsertEdit> {
        insert_import_into(self.source, &self.items, module_path, leaf)
    }
}

/// Computes the edit that adds `import <module_path>::<leaf>;` to `source` —
/// the LSP add-import quickfix's insert half, and the edit an auto-import
/// completion candidate carries (E54). Extends an existing PLAIN `import`
/// that already reaches `module_path`, when one exists anywhere among the
/// file's top-level statements (see [`try_extend_import`]); otherwise inserts
/// a new statement, in its canonically sorted position, into the file's FIRST
/// top-level import run — or, when the file has no import at all, as a new
/// first line.
///
/// `None` when `source` doesn't parse cleanly (the formatter's usual safety
/// rule: no edit would be safe) or the leaf is already imported from
/// `module_path` (nothing to do — the caller asked to add something that's
/// already there).
///
/// Parses `source` per call. A caller probing MANY leaves against one buffer
/// — auto-import completion, one probe per candidate — goes through
/// [`ParsedSource`] instead and pays the parse once (E83).
pub fn insert_import(source: &str, module_path: &[&str], leaf: &str) -> Option<ImportInsertEdit> {
    ParsedSource::parse(source)?.insert_import(module_path, leaf)
}

/// `source` with every one of `paths` imported (`std::ui::Column`), each by
/// [`insert_import`] against the text the previous one left — so two leaves
/// of one module land in one brace set, as two add-imports in a row would —
/// and a path already imported (or named twice in `paths`) left as it is. `None` when the text does not
/// parse cleanly at any step (no import edit is safe then), or a path has no
/// module (`Column` alone): the caller then writes none of its fix (B789).
pub fn insert_imports(source: &str, paths: &[&str]) -> Option<String> {
    let mut working = source.to_string();
    for path in paths {
        let (module_path, leaf) = path.rsplit_once("::")?;
        let module_path: Vec<&str> = module_path.split("::").collect();
        let edit = ParsedSource::parse(&working)?.insert_import(&module_path, leaf);
        if let Some(edit) = edit {
            working.replace_range(edit.span.into_range(), &edit.replacement);
        }
    }
    Some(working)
}

/// `edits` (each `(span, replacement)` in `source`'s coordinates, none
/// overlapping another) together with every one of `imports` — one fix that
/// writes code AND the imports it relies on (B789's `auto` rewrite) — as edits
/// in `source`'s coordinates, none overlapping. The imports land where
/// [`insert_imports`] puts them, and in a file `vilan fmt` already leaves
/// unchanged under `options` the import block is reprinted as it would print
/// it, so the fix keeps the file canonical (a brace set that grows past the
/// line, or one already laid one member per line). The import change is ONE
/// edit narrowed to the bytes it changes; when that region would overlap an
/// edit (an import written below the code it serves), the whole fix is one
/// narrowed edit instead.
///
/// `None` when an import cannot be written — the text does not parse — and
/// the caller then offers none of the fix: the code without its imports
/// would not resolve.
pub fn edits_with_imports(
    source: &str,
    edits: Vec<(Span, String)>,
    imports: &[&str],
    options: FormatOptions,
) -> Option<Vec<(Span, String)>> {
    if imports.is_empty() {
        return Some(edits);
    }
    let canonical = reprint_with(source, options).as_deref() == Ok(source);
    let kept = |text: String| match canonical {
        true => reprint_with(&text, options).unwrap_or(text),
        false => text,
    };
    let imported = kept(insert_imports(source, imports)?);
    if imported == source {
        // Every import is already there.
        return Some(edits);
    }
    let (span, replacement) = narrowed_edit(source, &imported);
    // Touching counts: two edits meeting at one offset would apply in an
    // order the client chooses.
    let overlaps = edits
        .iter()
        .any(|(edit, _)| edit.start <= span.end && span.start <= edit.end);
    if !overlaps {
        let mut all = edits;
        all.push((span, replacement));
        all.sort_by_key(|(span, _)| (span.start, span.end));
        return Some(all);
    }
    let mut written = source.to_string();
    let mut ordered = edits;
    ordered.sort_by_key(|(span, _)| std::cmp::Reverse((span.start, span.end)));
    for (span, replacement) in ordered {
        written.get(span.into_range())?;
        written.replace_range(span.into_range(), &replacement);
    }
    let whole = kept(insert_imports(&written, imports)?);
    Some(vec![narrowed_edit(source, &whole)])
}

/// The one edit that turns `before` into `after`, narrowed to the text that
/// differs: their common prefix and suffix are trimmed (on character
/// boundaries, and never overlapping), so an edit computed by rewriting the
/// whole buffer still lands as a small one, and the client keeps the caret and
/// the folds outside it.
pub fn narrowed_edit(before: &str, after: &str) -> (Span, String) {
    let mut prefix = before
        .bytes()
        .zip(after.bytes())
        .take_while(|(left, right)| left == right)
        .count();
    while !before.is_char_boundary(prefix) || !after.is_char_boundary(prefix) {
        prefix -= 1;
    }
    let room = before.len().min(after.len()) - prefix;
    let mut suffix = before
        .bytes()
        .rev()
        .zip(after.bytes().rev())
        .take(room)
        .take_while(|(left, right)| left == right)
        .count();
    while !before.is_char_boundary(before.len() - suffix)
        || !after.is_char_boundary(after.len() - suffix)
    {
        suffix -= 1;
    }
    (
        Span::from(prefix..before.len() - suffix),
        after[prefix..after.len() - suffix].to_string(),
    )
}

/// The shared body behind [`insert_import`] and [`ParsedSource::insert_import`]:
/// the probe over an already-parsed item list.
fn insert_import_into(
    source: &str,
    items: &NodeList<'_>,
    module_path: &[&str],
    leaf: &str,
) -> Option<ImportInsertEdit> {
    for item in items {
        let Some(branch) = plain_import_branch(&item.0) else {
            continue;
        };
        match try_extend_import(branch, module_path, leaf) {
            ExtendOutcome::NoMatch => continue,
            ExtendOutcome::AlreadyImported => return None,
            ExtendOutcome::Edit(span, replacement) => {
                return Some(ImportInsertEdit { span, replacement });
            }
        }
    }
    let new_line = format!("import {}::{leaf};", module_path.join("::"));
    let Some((start, end)) = first_import_run(items) else {
        // No import anywhere in the file: a new first line — below a file's
        // `mod self;`, which must stay its first statement (B415; B789).
        if let Some(head) = items
            .first()
            .filter(|item| matches!(item.0, Node::ModulePlatform(_)))
        {
            let at = statement_end(source, head.1.into_range().end);
            return Some(ImportInsertEdit {
                span: Span { start: at, end: at },
                replacement: format!("\n\n{new_line}"),
            });
        }
        return Some(ImportInsertEdit {
            span: Span { start: 0, end: 0 },
            replacement: format!("{new_line}\n"),
        });
    };
    let new_key = fresh_import_sort_key(module_path, leaf);
    let insert_before = items[start..end]
        .iter()
        .find(|item| node_import_key(&item.0) > new_key);
    match insert_before {
        Some(item) => {
            let at = item.1.into_range().start;
            Some(ImportInsertEdit {
                span: Span { start: at, end: at },
                replacement: format!("{new_line}\n"),
            })
        }
        None => {
            let last = &items[end - 1];
            let at = statement_end(source, last.1.into_range().end);
            Some(ImportInsertEdit {
                span: Span { start: at, end: at },
                replacement: format!("\n{new_line}"),
            })
        }
    }
}

/// Parses `source` into its top-level item list, or `None` if it doesn't parse
/// perfectly cleanly — the formatter reprints only sources it fully understands.
///
/// The formatter parses in GROUP-PRESERVING mode
/// ([`crate::parsing::parse_preserving_groups`]): every `(…)` is recorded as a
/// [`Node::LiftGroup`] rather than dissolving into its inner expression. A
/// reprint has to reproduce the source's token stream, and a group the tree does
/// not record is one the printer cannot put back — the safety net would then see
/// two missing tokens and silently bail the whole file. Recording them makes
/// user-written parentheses PRESERVED: the formatter reprints the group it was
/// given and never adjudicates whether it was redundant.
///
/// One refusal does not stop it: a declaration head written out of THE order
/// (`ParseErrorReason::MarkerOrder` — `export [must_use] fun`, the order
/// before B485 S3, or `async [platform(..)] fun`). The parser reads such a
/// head exactly as written in the order, so the tree is the canonical one,
/// and `vilan fmt` writing it is the migration the refusal asks for (B536).
fn parse(source: &str) -> Option<NodeList<'_>> {
    BUFFER_PARSES.with(|count| count.set(count.get() + 1));
    let (tree, errors) = crate::parsing::parse_preserving_groups(source);
    tree.filter(|_| {
        errors.iter().all(|error| {
            matches!(
                error.reason,
                crate::parsing::ParseErrorReason::MarkerOrder { .. }
                    | crate::parsing::ParseErrorReason::AttributeOrder { .. }
                    // B571 §5.1: a spaced generic list after `as` is read as
                    // the tight one, and the reprint is the fix.
                    | crate::parsing::ParseErrorReason::SpacedAscribedGenerics { .. }
                    // E291: and one after a name in expression position.
                    | crate::parsing::ParseErrorReason::SpacedGenerics { .. }
            )
        })
    })
    .map(|(items, _)| items)
}

/// Why a reprint handed back the original bytes instead of a reprint
/// (tracker N90).
///
/// A bail is not a diagnostic — it is the formatter declining to rewrite a file
/// it does not fully understand, which is the right instinct and the wrong
/// SILENCE: [`format`] hands the original back, so a caller comparing its
/// answer to the file sees "already formatted" and a printer gap becomes
/// invisible to the gate that exists to find it. `export let x = 1;` bailed
/// through a whole order that way, green under `vilan fmt --check vilan/std`,
/// and only an idempotency pin on one file caught it. So the four ways out are
/// named, and [`reprint`] says which one it took.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeclineReason {
    /// The source does not lex. Not a printer gap: there is nothing to reprint.
    DoesNotLex,
    /// The source does not parse cleanly. Not a printer gap either.
    DoesNotParse,
    /// The printer met a construct it has no rule for — one of the three
    /// `_ => self.decline(..)` fallbacks. This is the printer gap.
    NoRule,
    /// The reprint came out with a DIFFERENT token stream, so the safety net
    /// threw it away. Also a printer gap, and a worse one: the rule exists and
    /// is wrong.
    WouldChangeTheCode,
    /// The reprint carried the source's token stream — the net above was
    /// satisfied — and is still not a Vilan file: it does not lex, or it does
    /// not parse (E209). The worst printer gap of the four, because it is the
    /// one the token-stream net cannot see; see [`verify_reprint`] for why the
    /// two checks are independent.
    ReprintDoesNotParse,
    /// `[fmt] wrap_comments` re-filled a comment paragraph and the words came
    /// out different (E205). Not a printer gap in the code — the CODE is
    /// fine — but the one defect a token stream cannot see, since a comment is
    /// trivia the lexer drops: so the reflow carries its own net, and a
    /// failure declines the file rather than rewrite somebody's prose wrongly.
    ReflowChangedTheWords,
}

/// What [`reprint`] declined on: the reason, and — for a printer gap — the
/// construct in the words of the source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decline {
    pub reason: DeclineReason,
    /// The first line of the construct the printer met, trimmed, or the empty
    /// string when the decline names no construct (it did not lex or parse).
    pub construct: String,
    /// The 1-based line that construct starts on, when one is known.
    pub line: Option<usize>,
}

impl Decline {
    /// One line a tool can print after the file's name.
    pub fn sentence(&self) -> String {
        match self.reason {
            DeclineReason::DoesNotLex => "it does not lex".to_string(),
            DeclineReason::DoesNotParse => "it does not parse".to_string(),
            DeclineReason::NoRule => format!(
                "the printer has no rule for this construct yet: `{}`",
                self.construct
            ),
            DeclineReason::WouldChangeTheCode => format!(
                "reprinting it would have changed the code at this line, so the \
                 reprint was thrown away (the formatter's own safety net): `{}`",
                self.construct
            ),
            DeclineReason::ReflowChangedTheWords => format!(
                "re-filling this comment to the line width would have changed its \
                 WORDS, so nothing was rewritten (`[fmt] wrap_comments`, and the \
                 formatter's own safety net): `{}`",
                self.construct
            ),
            DeclineReason::ReprintDoesNotParse => format!(
                "reprinting it produced text that is not a Vilan file, so the \
                 reprint was thrown away (the formatter's own safety net): the \
                 printer's output reads `{}` where it stops being readable",
                self.construct
            ),
        }
    }
}

/// What the printer declined on, recorded at the site that declined.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DeclinedAt {
    /// Which of the printer's OWN two declines this is:
    /// [`DeclineReason::NoRule`] (a construct it cannot render) or
    /// [`DeclineReason::ReflowChangedTheWords`] (E205's net).
    reason: DeclineReason,
    /// The span of the construct — the node the printer had no rule for, or
    /// the first line of the comment the reflow would have rewritten.
    span: Option<Span>,
}

/// The per-package knobs `vilan fmt` reads from a manifest's `[fmt]` section.
///
/// Deliberately tiny, and deliberately not a width for CODE: the formatter has
/// ONE canonical layout for code (see [`LINE_BUDGET`]), and a code-width knob
/// would fork the shape of every file in every project. What is here is what
/// cannot be settled globally, and both of them are about PROSE — whether the
/// formatter is allowed to rewrite the author's comments, and how wide the
/// author writes them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FormatOptions {
    /// `[fmt] wrap_comments` (E205): re-fill a paragraph of `//` / `///` lines
    /// to [`comment_width`](Self::comment_width), the way the printer already
    /// lays out code.
    ///
    /// **Default OFF, for one release** (R8 at Order 39's GO, held by E215's
    /// R3 until std has run under it for one order). Rewrapping somebody's
    /// comments is the one thing the formatter does that no token comparison
    /// can check, so it earns its default by being asked for first. With the
    /// key off, `vilan fmt` is byte-for-byte what it was.
    pub wrap_comments: bool,
    /// `[fmt] comment_width` (E215's R1): the column budget one re-filled
    /// comment line is laid out to, at that comment's own indentation.
    ///
    /// **Default [`DEFAULT_COMMENT_WIDTH`], the code width** — which is what
    /// E205 shipped and what a package that says nothing keeps. It is a
    /// separate width because prose is not code: std's comments are written to
    /// ~84 columns, so re-filling them to the code width would move 6,719
    /// comment lines to a width nobody chose. Read only when
    /// [`wrap_comments`](Self::wrap_comments) is on — with the knob off no
    /// comment is re-laid-out at any width.
    pub comment_width: usize,
}

impl Default for FormatOptions {
    fn default() -> Self {
        Self {
            wrap_comments: false,
            comment_width: DEFAULT_COMMENT_WIDTH,
        }
    }
}

/// Formats `original`, returning the reprinted text — or the [`Decline`] that
/// says why there is none.
///
/// This is [`format`]'s honest half, and the one a TOOL should call: `format`
/// returns the input on every way out, which a caller cannot tell from a file
/// that was already canonical.
///
/// Canonical Vilan is LF and carries no BOM (`windows-support.md` §2), so the
/// whole reprint runs over the NORMALIZED text: a CRLF file formats to its LF
/// form exactly once and is idempotent after, the same way indentation is
/// canonicalized. Normalizing here rather than at each emission site is what
/// keeps the verbatim slices — macro arguments, an `i"…"` literal, a plain or
/// triple-quoted string's raw text — free of `\r`, and it keeps the token-stream
/// safety net comparing like with like (both sides lex from LF text). A decline
/// leaves the caller the ORIGINAL bytes to keep: a file the formatter does not
/// fully understand is not one to rewrite, not even its line endings. The line
/// a `Decline` reports is the same in both, since normalizing removes no lines.
pub fn reprint(original: &str) -> Result<String, Decline> {
    reprint_with(original, FormatOptions::default())
}

/// [`reprint`] under a package's own `[fmt]` options (E205).
///
/// The knobs are a SEPARATE entry point rather than a parameter on `reprint`,
/// so that every existing caller — the language server, the playground, the
/// tests — keeps the canonical output it had, and a tool that has read a
/// manifest opts in explicitly.
pub fn reprint_with(original: &str, options: FormatOptions) -> Result<String, Decline> {
    reprint_listing_skips(original, options).map(|(text, _)| text)
}

/// [`reprint_with`], also answering the LINES of every `// vilan-fmt: skip`
/// directive that kept a node as written (E353), in source order and 1-based,
/// so `vilan fmt --check` can list them: a skip is a workaround for a
/// formatter bug, and a listed one does not quietly outlive the bug.
pub fn reprint_listing_skips(
    original: &str,
    options: FormatOptions,
) -> Result<(String, Vec<usize>), Decline> {
    let normalized = crate::util::normalize_newlines(crate::util::strip_bom(original));
    let source: &str = &normalized;
    let Some(original_tokens) = code_tokens_spanned(source) else {
        return Err(decline(source, DeclineReason::DoesNotLex, None));
    };
    let Some(items) = parse(source) else {
        return Err(decline(source, DeclineReason::DoesNotParse, None));
    };
    let mut printer = Printer::new(source, options);
    printer.typed_tags = TypedTagCandidates::of(&items);
    let prev_end = printer.print_items(&items, 0, true);
    // Comments after the last item (trailing end-of-file comments).
    printer.flush_comments_before(source.len(), prev_end);
    printer.out.push('\n');
    if let Some(declined) = printer.declined {
        return Err(decline(source, declined.reason, declined.span));
    }
    verify_reprint(source, &original_tokens, &printer.out)?;
    // A rollback reprints what it rolled back, so one directive can be met
    // more than once; the set is what is listed.
    let mut skipped: Vec<usize> = printer
        .skipped
        .iter()
        .map(|offset| source[..*offset].matches('\n').count() + 1)
        .collect();
    skipped.sort_unstable();
    skipped.dedup();
    Ok((printer.out, skipped))
}

/// E353's directive: a line comment reading `// vilan-fmt: skip` on the line
/// immediately above a statement or an item keeps that one node's source as
/// written. Text after it, past a space, is the author's reason
/// (`// vilan-fmt: skip - E352`) and changes nothing.
const SKIP_DIRECTIVE: &str = "// vilan-fmt: skip";

/// Whether one comment's text is [`SKIP_DIRECTIVE`], alone or followed by a
/// reason after whitespace (`// vilan-fmt: skipped` is not the directive).
fn is_skip_directive(text: &str) -> bool {
    text.strip_prefix(SKIP_DIRECTIVE)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with([' ', '\t']))
}

/// The safety net over a finished reprint: the two independent checks that
/// stand between the printer and the file on disk. `Ok(())` means the reprint
/// is safe to write.
///
/// **(a) The token stream.** The reprint must carry the source's tokens, up to
/// trivia and the canonical orders [`normalize`] folds in.
///
/// **(b) The reprint must be a Vilan file** (E209). Not implied by (a), and
/// that is the whole reason it exists: three of `normalize`'s
/// canonicalizations are DELETIONS — [`drop_trailing_commas`],
/// [`drop_anonymous_binder_keywords`], [`drop_redundant_import_aliases`] — so
/// two streams that are not the same stream normalize to the same stream, by
/// design. That is how (a) accepts the printer writing a trailing comma in or
/// out, and it is also how a printer emitting `fun main() {,}` passes (a) with
/// output the parser rejects: the stray comma is dropped from both sides.
/// N108's real bug — a `const { … }` statement printed without its `;` — was
/// caught by (a) only because that particular loss happened to be visible to
/// it; the same loss inside a canonicalized shape would have shipped a file
/// that does not parse. One more whole-buffer parse per format is the price,
/// and it is paid only on (a)'s success path.
fn verify_reprint(
    source: &str,
    original_tokens: &[Spanned<Token<'_>>],
    reprinted: &str,
) -> Result<(), Decline> {
    let canonical_source = normalize(
        original_tokens
            .iter()
            .map(|(token, _)| token.clone())
            .collect(),
    );
    match code_tokens(reprinted).map(normalize) {
        Some(canonical_reprint) if canonical_reprint == canonical_source => {}
        Some(canonical_reprint) => {
            let at = diverging_span(original_tokens, &canonical_source, &canonical_reprint);
            return Err(decline_at_line(
                source,
                DeclineReason::WouldChangeTheCode,
                at,
            ));
        }
        // A reprint that does not even lex cannot be compared, and it is
        // exactly (b)'s class — so it takes (b)'s answer rather than being
        // reported as a token drift the net could not actually measure.
        None => return Err(reprint_is_not_a_vilan_file(reprinted)),
    }
    if unreadable_line_of(reprinted).is_some() {
        return Err(reprint_is_not_a_vilan_file(reprinted));
    }
    Ok(())
}

/// The position at which two streams stop agreeing — the length of their
/// common prefix, which for streams of different length is where the shorter
/// one ran out. Called only after the comparison FAILED, so the answer is
/// always a real divergence.
fn first_divergence(source: &[Token<'_>], reprint: &[Token<'_>]) -> usize {
    source
        .iter()
        .zip(reprint)
        .position(|(written, printed)| written != printed)
        .unwrap_or_else(|| source.len().min(reprint.len()))
}

/// Where in the SOURCE the reprint stopped agreeing with it — E210's answer,
/// in place of the file's first item.
///
/// The bisect runs over the two NORMALIZED streams, because those are what the
/// net compares: bisecting the raw streams would report the first of the six
/// canonical REORDERINGS the net deliberately accepts, which for a typical
/// file is its import run — and "the file's first import" is exactly the
/// wrong-place answer E210 exists to remove (it sent N108's investigation
/// thirty lines off, into the wrong grammar).
///
/// Mapping a normalized position back to a written one needs the
/// canonicalization's own alignment, and the alignment is read off rather than
/// tracked: [`normalize`] both permutes and DELETES, so a normalized index is
/// a written index only where the two streams still agree position for
/// position. Both ends are tried, and each is exact where it applies.
///
/// * The common PREFIX covers every file whose canonicalization happens after
///   the divergence — which is every already-canonical file, so the whole
///   steady state of `vilan fmt --check`, and N108's repro among them.
/// * The common SUFFIX covers the opposite and more interesting case: a file
///   whose imports (at the top) reorder and whose printer bug is further down.
///   Counting from the end walks past the canonicalization entirely.
/// * Where neither reaches — a divergence *inside* a canonicalized region —
///   the answer is the first token the canonicalization itself moved. That is
///   honest ("the reprint and the file part company at or after here") and it
///   is still a token rather than an item, so it never degrades to naming the
///   file's first declaration.
///
/// A reprint that runs LONGER than the source has no diverging source token at
/// all; it is named at the file's last one, which is where the extra output
/// begins.
fn diverging_span(
    original: &[Spanned<Token<'_>>],
    canonical_source: &[Token<'_>],
    canonical_reprint: &[Token<'_>],
) -> Option<Span> {
    let at = first_divergence(canonical_source, canonical_reprint);
    let span_of = |index: usize| original.get(index).map(|(_, span)| *span);
    if let Some(index) = exact_index(original, canonical_source, at) {
        return span_of(index);
    }
    // B671: the three alignments above each need the canonicalization to have
    // touched only ONE side of the divergence - a reordered import run above
    // it and a dropped trailing comma or a sorted marker head below it defeat
    // all of them, and the answer then was the first token the
    // canonicalization moved: the file's first import, 120 lines from the
    // `match` that lost its `;`. The canonicalizations are all local to a
    // top-level item (an import RUN is one unit), so the same alignments are
    // asked of the one item the divergence falls in, where there is at most a
    // handful of them.
    if let Some(span) = item_local_span(original, canonical_source, at) {
        return Some(span);
    }
    let aligned_prefix = canonical_source
        .iter()
        .zip(original)
        .position(|(canonical, (written, _))| canonical != written)
        .unwrap_or_else(|| canonical_source.len().min(original.len()));
    span_of(aligned_prefix).or_else(|| original.last().map(|(_, span)| *span))
}

/// The written index of canonical token `at`, when the canonicalization left
/// the file's stream alignable: by the common prefix, by the common suffix, or
/// by matching the canonical remainder as a subsequence (deletions only).
fn exact_index(
    original: &[Spanned<Token<'_>>],
    canonical_source: &[Token<'_>],
    at: usize,
) -> Option<usize> {
    // How far the canonicalized stream is still the file's own stream, from
    // each end. `position` over the zip stops at the shorter of the two, which
    // is the bound either way.
    let aligned_prefix = canonical_source
        .iter()
        .zip(original.iter().map(|(token, _)| token))
        .position(|(canonical, written)| canonical != written)
        .unwrap_or_else(|| canonical_source.len().min(original.len()));
    if at < aligned_prefix {
        return (at < original.len()).then_some(at);
    }
    let aligned_suffix = canonical_source
        .iter()
        .rev()
        .zip(original.iter().rev().map(|(token, _)| token))
        .position(|(canonical, written)| canonical != written)
        .unwrap_or_else(|| canonical_source.len().min(original.len()));
    let from_the_end = canonical_source.len() - at.min(canonical_source.len());
    if from_the_end > 0
        && from_the_end <= aligned_suffix
        && let Some(index) = original.len().checked_sub(from_the_end)
    {
        return Some(index);
    }
    // E265: the commonest canonicalizations are DELETIONS (a trailing comma,
    // a redundant alias or view prefix), and one deletion on each side of the
    // divergence defeats both alignments above - a struct's trailing comma at
    // line 25 named line 25 for a reprint that parted company at line 127.
    // Where the canonicalized stream past the aligned prefix is still a
    // SUBSEQUENCE of the file's own, the canonicalization there deleted and
    // did not move, and matching the two token by token maps the divergence
    // exactly; the whole remainder must match, which is what tells a deletion
    // from a reordering. Failing that, the same match from the END down to the
    // divergence, for a reordering that happened before it.
    deletion_aligned_index(original, canonical_source, aligned_prefix, at)
        .or_else(|| deletion_aligned_index_from_the_end(original, canonical_source, at))
}

/// The start of each top-level item of a token stream: after a `;` at depth
/// zero, and after a `}` at depth zero that nothing continues (`else`, `;`,
/// `.`, `?`, `as`). A run of consecutive imports is ONE item, because the
/// canonical import order moves tokens between its statements.
fn item_starts(tokens: &[Token<'_>]) -> Vec<usize> {
    let mut starts = vec![0];
    let mut depth: i32 = 0;
    for (index, token) in tokens.iter().enumerate() {
        match token {
            Token::Ctrl('{' | '(' | '[') => depth += 1,
            Token::Ctrl('}' | ')' | ']') => depth -= 1,
            _ => {}
        }
        let ends_an_item = depth == 0
            && match token {
                Token::Ctrl(';') => true,
                Token::Ctrl('}') => !matches!(
                    tokens.get(index + 1),
                    Some(
                        Token::Else
                            | Token::Ctrl(';' | '.' | '?')
                            | Token::Op("." | "?.")
                            | Token::Ident("as")
                    )
                ),
                _ => false,
            };
        let next = index + 1;
        if ends_an_item && next < tokens.len() {
            let last = *starts.last().expect("starts is never empty");
            if starts_import(tokens, last) && starts_import(tokens, next) {
                continue;
            }
            starts.push(next);
        }
    }
    starts
}

/// [`exact_index`] asked of the one top-level item the canonical position
/// `at` falls in. Needs the canonical stream to be the items' own canonical
/// streams end to end (a file-level move, as the `export *;` marker's hoist,
/// makes it `None`).
fn item_local_span(
    original: &[Spanned<Token<'_>>],
    canonical_source: &[Token<'_>],
    at: usize,
) -> Option<Span> {
    let tokens: Vec<Token<'_>> = original.iter().map(|(token, _)| token.clone()).collect();
    let starts = item_starts(&tokens);
    let mut canonical_start = 0;
    for (position, &start) in starts.iter().enumerate() {
        let end = starts.get(position + 1).copied().unwrap_or(tokens.len());
        let local = normalize(tokens[start..end].to_vec());
        let canonical_end = canonical_start + local.len();
        if canonical_source.get(canonical_start..canonical_end)? != local.as_slice() {
            return None;
        }
        if at < canonical_end {
            let slice = &original[start..end];
            let local_at = at - canonical_start;
            let index = match exact_index(slice, &local, local_at) {
                Some(index) => index,
                // The first token the canonicalization moved inside the item;
                // an item that canonicalizes to itself has none, and is named
                // at its head.
                None => local
                    .iter()
                    .zip(slice.iter().map(|(token, _)| token))
                    .position(|(canonical, written)| canonical != written)
                    .unwrap_or(0),
            };
            return slice.get(index).map(|(_, span)| *span);
        }
        canonical_start = canonical_end;
    }
    None
}

/// The written index of canonical token `at`, matching `canonical[from..]`
/// token by token as a subsequence of `original[from..]` (the two agree before
/// `from`). `None` unless the WHOLE remainder matches — a reordering leaves
/// tokens the match can never find, a deletion only tokens it skips.
fn deletion_aligned_index(
    original: &[Spanned<Token<'_>>],
    canonical: &[Token<'_>],
    from: usize,
    at: usize,
) -> Option<usize> {
    let mut written = from;
    let mut found = None;
    for (index, token) in canonical.iter().enumerate().skip(from) {
        let offset = original
            .get(written..)?
            .iter()
            .position(|(candidate, _)| candidate == token)?;
        written += offset;
        if index == at {
            found = Some(written);
        }
        written += 1;
    }
    found
}

/// [`deletion_aligned_index`] from the end of both streams down to `at`: the
/// written index of canonical token `at` when `canonical[at..]` matches as a
/// subsequence of the file's own tail.
fn deletion_aligned_index_from_the_end(
    original: &[Spanned<Token<'_>>],
    canonical: &[Token<'_>],
    at: usize,
) -> Option<usize> {
    if at >= canonical.len() {
        return None;
    }
    let mut written = original.len();
    for token in canonical.get(at..)?.iter().rev() {
        written = original
            .get(..written)?
            .iter()
            .rposition(|(candidate, _)| candidate == token)?;
    }
    Some(written)
}

/// The [`Decline`] for a net anchored at a TOKEN rather than at a node: the
/// reason, the SOURCE LINE that token sits on, and that line's 1-based number.
///
/// The line rather than the token, because a token's own text names nothing —
/// N108's lost terminator is a bare `;`, where the line it sits on is `};`,
/// which is the construct to go and look at.
fn decline_at_line(source: &str, reason: DeclineReason, span: Option<Span>) -> Decline {
    Decline {
        reason,
        construct: span
            .map(|span| line_text_at(source, span))
            .unwrap_or_default(),
        line: span.map(|span| line_of(source, span)),
    }
}

/// The [`DeclineReason::ReprintDoesNotParse`] decline, naming the line of the
/// PRINTER'S OWN OUTPUT where the output stops being readable.
///
/// The construct comes from the reprint, not the source, because that is where
/// the defect is — and [`Decline::line`] is deliberately `None` for it: the
/// number would be a line of a text the reader cannot see, and a tool printing
/// `file:line` would send them to the wrong place in the file they can. The
/// line's TEXT is what travels, since it is usually greppable in the source.
fn reprint_is_not_a_vilan_file(reprinted: &str) -> Decline {
    Decline {
        reason: DeclineReason::ReprintDoesNotParse,
        construct: unreadable_line_of(reprinted).unwrap_or_default(),
        line: None,
    }
}

/// The first line of `text` that the lexer or the parser refuses, trimmed —
/// `None` when `text` is a Vilan file. The formatter's own output is the only
/// caller: this is E209's check.
///
/// Lexing is asked first and separately, because [`crate::parsing`] tokenizes
/// and then parses whatever tokens it got: a source that does not lex can
/// still reach the parser with a clean-looking stream, so a parse alone would
/// wave an unlexable reprint through.
fn unreadable_line_of(text: &str) -> Option<String> {
    let (_, lex_errors) = crate::lexing::tokenize(text);
    if let Some(error) = lex_errors.first() {
        let at = Span::new((), error.position..error.position);
        return Some(line_text_at(text, at));
    }
    BUFFER_PARSES.with(|count| count.set(count.get() + 1));
    let (_, parse_errors) = crate::parsing::parse_preserving_groups(text);
    parse_errors
        .first()
        .map(|error| line_text_at(text, error.span))
}

/// Builds the [`Decline`] a reprint answers with: the reason, and the construct
/// read out of `source` at `span` when the decline names one.
fn decline(source: &str, reason: DeclineReason, span: Option<Span>) -> Decline {
    Decline {
        reason,
        construct: span
            .map(|span| first_line_at(source, span))
            .unwrap_or_default(),
        line: span.map(|span| line_of(source, span)),
    }
}

/// The 1-based line `span` starts on. Sliced through `get`, never by index: a
/// formatter that PANICS on a span is worse than one that declines, and the
/// language server runs this behind a fence it should not need.
fn line_of(source: &str, span: Span) -> usize {
    let start = span.into_range().start.min(source.len());
    source
        .get(..start)
        .unwrap_or_default()
        .bytes()
        .filter(|byte| *byte == b'\n')
        .count()
        + 1
}

/// The first line of the source at `span`, trimmed and clipped — what a tool
/// shows a reader so they can go and look at the construct themselves.
fn first_line_at(source: &str, span: Span) -> String {
    let range = span.into_range();
    let start = range.start.min(source.len());
    let end = range.end.min(source.len()).max(start);
    let text = source
        .get(start..end)
        .unwrap_or_default()
        .lines()
        .next()
        .unwrap_or_default()
        .trim();
    clip(text)
}

/// The whole source LINE `span` starts on, trimmed and clipped.
///
/// The companion to [`first_line_at`], for a decline anchored at a TOKEN
/// rather than at a node. A token's own text is usually no help to a reader —
/// N108's lost terminator is a bare `;`, and `` `;` `` names nothing — while
/// the line it sits on is `};`, which is exactly the construct to go and look
/// at. Sliced through `get` for the same reason [`line_of`] is: a formatter
/// that panics on a span is worse than one that declines.
fn line_text_at(source: &str, span: Span) -> String {
    let at = span.into_range().start.min(source.len());
    let start = source
        .get(..at)
        .unwrap_or_default()
        .rfind('\n')
        .map_or(0, |newline| newline + 1);
    let line = source
        .get(start..)
        .unwrap_or_default()
        .lines()
        .next()
        .unwrap_or_default()
        .trim();
    clip(line)
}

/// One line of a decline's construct, clipped so a tool's output stays one
/// line however wide the source's was.
fn clip(text: &str) -> String {
    const CLIP: usize = 120;
    if text.chars().count() > CLIP {
        format!("{}…", text.chars().take(CLIP).collect::<String>())
    } else {
        text.to_string()
    }
}

/// Formats `original`, returning the reprinted text. Returns the input unchanged
/// if it doesn't lex/parse, if the printer hits a construct it doesn't yet handle,
/// or if the reprint would change the code (see the safety note).
///
/// A caller that must tell "already canonical" from "declined" calls
/// [`reprint`] instead — this one cannot say which happened, by construction.
///
/// Canonical Vilan is LF and carries no BOM (`windows-support.md` §2), so the
/// whole reprint runs over the NORMALIZED text: a CRLF file formats to its LF
/// form exactly once and is idempotent after, the same way indentation is
/// canonicalized. Normalizing here rather than at each emission site is what
/// keeps the verbatim slices — macro arguments, an `i"…"` literal, a plain or
/// triple-quoted string's raw text — free of `\r`, and it keeps the token-stream
/// safety net comparing like with like (both sides lex from LF text). A bail
/// still returns the ORIGINAL bytes: a file the formatter does not fully
/// understand is not one to rewrite, not even its line endings.
pub fn format(original: &str) -> String {
    reprint(original).unwrap_or_else(|_| original.to_string())
}

/// The column budget for ONE rendered line. A line whose inline rendering is
/// *wider* than this re-renders in split form when the construct on it has one
/// (a postfix chain breaks one `.name(…)` call link per line, from one link up;
/// a list literal breaks one element per line); at exactly the budget it
/// stays inline. The budget applies to every line the printer emits — a
/// statement's own line, and recursively each continuation line a split
/// produced. Deliberately not a knob: the formatter has one canonical output,
/// and a width knob would fork every file's shape.
const LINE_BUDGET: usize = 100;

/// What [`FormatOptions::comment_width`] is when a package does not say: the
/// CODE width (E215's R1). A comment budget defaulting to anything else would
/// make E205's shipped behavior depend on a key nobody had written.
pub const DEFAULT_COMMENT_WIDTH: usize = LINE_BUDGET;

/// The columns a tab occupies when measuring a line. Vilan indents with tabs,
/// so the measurement has to agree with what an editor shows.
const TAB_COLUMNS: usize = 4;

/// The display width of printed text, counting a tab as [`TAB_COLUMNS`] columns
/// and every other character as one. (A tab only ever reaches this from inside a
/// string literal or a verbatim slice — the printer's own indentation is
/// measured from the indent level, not from the text.)
fn display_width(text: &str) -> usize {
    text.chars()
        .map(|character| if character == '\t' { TAB_COLUMNS } else { 1 })
        .sum()
}

/// The permission to break the next expression across lines, armed after a
/// rendered line was measured over [`LINE_BUDGET`]. `print_expr` *takes* it on
/// entry, so every form drops it by default and only the arms that continue the
/// measured line re-arm it explicitly — a forgotten arm can lose a split, never
/// invent one.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
enum Split {
    /// Nothing armed: print inline.
    #[default]
    Off,
    /// A STATEMENT's own line overflowed. The statement's value position may
    /// break — a postfix chain into one link per line, a list literal into one
    /// element per line — reached through the prefix and binary operand
    /// positions that keep the value on the statement's own line, and through a
    /// call's LAST argument (`proposal/argument-tail-descent.md`), which is what
    /// lets `list.push(T { … })` break the literal that is its only breakable
    /// construct.
    Statement,
    /// A line *inside* a split rendering overflowed — a chain link's line, a
    /// list element's line.
    ///
    /// The two permissions allow exactly the same thing since backlog 43 closed
    /// the argument-descent gap between them; what survives is the distinction
    /// of where each was armed, which is what the rollback sites read to decide
    /// whether they are re-printing a statement or a line inside one.
    Tail,
}

struct Printer<'src> {
    out: String,
    indent: usize,
    comments: Vec<(Span, &'src str)>,
    cursor: usize,
    source: &'src str,
    /// What the printer had no rule for, if anything — N90's replacement for a
    /// bare `bailed: bool`. The SPAN is the whole point: a tool that reports a
    /// decline has to name the construct, and a boolean names nothing.
    declined: Option<DeclinedAt>,
    /// The pending [`Split`] permission for the next expression printed.
    split: Split,
    /// True while a seam probe is rendering a chain link to see whether it spans
    /// lines ([`Printer::link_spans_lines`]). Probes do not nest.
    probing: bool,
    /// E265: set just before a binary expression that FOLLOWS an operator is
    /// printed (one unwrapped, on the left spine of a right operand), and
    /// taken by that binary's own arm first thing: its left-most operand does
    /// not begin an expression, so an `if` or a `match` there is an atom
    /// ([`Printer::print_bare_block_like`]).
    operand_follows_operator: bool,
    /// True while E155's probe is rendering a chain with its ELEMENTS treated as
    /// atomic: an element that would break only because its line is too wide
    /// stays inline, so the probe measures the chain's own width rather than the
    /// width an element's break left behind. An element that breaks
    /// STRUCTURALLY — more than one child, an element child, a comment between
    /// its items — breaks in the probe too, because that break is not a width
    /// decision and flattening it would be a lie.
    atomic_elements: bool,
    /// The package's `[fmt]` knobs (E205).
    options: FormatOptions,
    /// Where the item being printed puts its DECLARATION line, when attribute
    /// lines went above it (E219): the output offset just past that line's
    /// indentation. An attribute line is a line of its own with a budget of
    /// its own — it cannot be broken, so an over-long one is simply long — and
    /// the width rule measures the declaration from here, so a long
    /// `[deprecated("…")]` no longer splits the short signature beneath it.
    /// Set by [`Printer::end_attribute_line`], taken by
    /// [`Printer::begin_split_reprint`].
    head_start: Option<usize>,
    /// E314: true while a call's arguments print in their INLINE attempt, and
    /// while the operands of a binary chain of three or more print. A call met
    /// there never breaks its own arguments: the outer construct (the call whose
    /// inline attempt this is; the chain, which breaks at its operators) owns
    /// the first refusal, which is what keeps every layout the formatter had
    /// before argument lists could break.
    arguments_blocked: bool,
    /// E329: while a TERMINATED statement is reprinted with the split armed,
    /// the source offset where its expression ends - the expression the `;`
    /// glues to. A call that ends exactly there counts the `;` in its own
    /// width measure, so a call statement splits at the width the statement
    /// hook armed it at, as a chain does.
    terminator_end: Option<usize>,
    /// E337/E338: the columns that follow the expression ending at
    /// [`Self::terminator_end`] on its line - the statement's `;` (one), plus
    /// what a postfix applied after it prints (`!`, `?`, `.field`), or the
    /// hole's `}` (one). Meaningful only while `terminator_end` is set.
    terminator_columns: usize,
    /// E314: how many element-body holes (`{ … }`) enclose the expression being
    /// printed. A call's arguments break one per line only inside one — outside
    /// markup a call keeps its last-argument layout (the estate would move by
    /// ~1,800 lines; filed as an owner question, not taken here).
    hole_depth: usize,
    /// E314: set by a split list just before it prints a tuple element that
    /// must come apart because a sibling tuple did; taken by the tuple's arm.
    tuple_forced: bool,
    /// E314: how many element literals have fallen back to their split layout
    /// because the LINE ran out (not because they hold several children). A
    /// call's inline attempt reads the counter around each non-final argument:
    /// an element cut mid-literal there is the overflow the argument list
    /// breaks to answer, even when the first line stays inside the budget.
    width_element_splits: usize,
    /// E353: the source offset of every `// vilan-fmt: skip` directive that
    /// kept a node as written - met again by a rollback's reprint, so the
    /// caller deduplicates.
    skipped: Vec<usize>,
    /// native-ui.md §12: the tags this file might lower as TYPED elements,
    /// whose heads keep their written order ([`TypedTagCandidates`]).
    typed_tags: TypedTagCandidates<'src>,
}

/// native-ui.md §12: the tag names in one file that may resolve to an
/// `[element]` function — whose element is then a typed method chain, where
/// the order of the head's items is the order of the calls and is the
/// author's, not the canonical HTML one. The formatter reads one file and
/// resolves no names, so the set is the CONSERVATIVE over-approximation a
/// file can state: every function it declares `[element]` and every name an
/// `import` or `use` binds (a leaf, or its alias), and every name at all when
/// a glob import may bind any. A web tag left in written order because it
/// shares one of those names costs a reorder, never a wrong program.
#[derive(Default)]
struct TypedTagCandidates<'src> {
    names: std::collections::HashSet<&'src str>,
    every_name: bool,
}

impl<'src> TypedTagCandidates<'src> {
    fn of(items: &NodeList<'src>) -> Self {
        let mut candidates = TypedTagCandidates::default();
        for item in items {
            candidates.collect(item);
        }
        candidates
    }

    fn collect(&mut self, node: &Spanned<Node<'src>>) {
        match &node.0 {
            Node::Func(function) if function.element => {
                self.names.insert(function.name.0);
            }
            Node::Import(branch, _) | Node::Use(branch) => {
                let mut entries = Vec::new();
                crate::analyzer::flatten_namespace_branch(branch, Vec::new(), &mut entries);
                for (_, name, _, alias) in entries {
                    if name == crate::node::GLOB_IMPORT_LEAF {
                        self.every_name = true;
                    }
                    self.names
                        .insert(alias.map(|(alias, _)| alias).unwrap_or(name));
                }
            }
            _ => {}
        }
        node.0.for_each_child(&mut |child| self.collect(child));
    }

    fn may_be_typed(&self, tag: &str) -> bool {
        self.every_name || self.names.contains(tag)
    }
}

/// `[resource]`, on a line of its own above the declaration like every other
/// attribute (B485 Q10, RULED): until B413 it was a keyword in the
/// declaration line's slot, and it printed there — `[resource] export struct
/// H` — which needed one attribute AFTER the keywords' line start, an
/// exception to the one order. A field's or a variant's attributes are not
/// declarations' and stay inline (the 2026-10-02 amendment).
const RESOURCE_ATTRIBUTE: &str = "[resource]";

/// `(in PATH)` after an `export` — printed verbatim, `::`-joined, with no
/// space before the `(` (`export(in pkg) fun f()`). Empty when the marker
/// carries no narrowing.
fn export_scope_text(scope: Option<&ExportScope<'_>>) -> String {
    let Some(scope) = scope else {
        return String::new();
    };
    let path: Vec<&str> = scope.path.iter().map(|(segment, _)| *segment).collect();
    format!("(in {})", path.join("::"))
}

impl<'src> Printer<'src> {
    /// A printer over `source` under `options`, at column zero with nothing
    /// declined and no split armed — the state every entry point starts from,
    /// in one place so a new field cannot be initialized two ways.
    fn new(source: &'src str, options: FormatOptions) -> Self {
        Printer {
            out: String::new(),
            indent: 0,
            comments: extract_comments(source),
            cursor: 0,
            source,
            declined: None,
            split: Split::Off,
            probing: false,
            operand_follows_operator: false,
            atomic_elements: false,
            options,
            head_start: None,
            arguments_blocked: false,
            terminator_end: None,
            terminator_columns: 0,
            hole_depth: 0,
            tuple_forced: false,
            width_element_splits: 0,
            skipped: Vec::new(),
            typed_tags: TypedTagCandidates::default(),
        }
    }

    /// Records that the printer has no rule for the construct at `span`, which
    /// makes [`reprint`] hand the original bytes back with a [`Decline`] naming
    /// it (N90). The FIRST decline is kept: it is the one nearest the gap, and
    /// a later one is usually the same construct met again on the way out.
    fn decline(&mut self, span: Option<Span>) {
        self.decline_with(DeclineReason::NoRule, span);
    }

    /// [`Self::decline`] for a reason other than a missing rule — E205's
    /// words-in-order net. The FIRST decline is kept, whichever it is.
    fn decline_with(&mut self, reason: DeclineReason, span: Option<Span>) {
        if self.declined.is_none() {
            self.declined = Some(DeclinedAt { reason, span });
        }
    }

    /// Whether the source between `from` and `to` contains a blank line (a run of
    /// only-whitespace with two or more newlines), used to preserve paragraph gaps.
    fn has_blank_between(&self, from: usize, to: usize) -> bool {
        from < to
            && self
                .source
                .get(from..to)
                .is_some_and(|gap| gap.bytes().filter(|byte| *byte == b'\n').count() >= 2)
    }

    /// Whether a standalone (own-line) comment sits between source offsets
    /// `after` and `before` — a comment preceded within the gap by a newline,
    /// i.e. not a trailing same-line comment of whatever ends at `after`. Such a
    /// comment pins an import run: the run breaks there, so imports never
    /// reorder across it.
    fn standalone_comment_between(&self, after: usize, before: usize) -> bool {
        self.comments.iter().any(|(span, _)| {
            let start = span.into_range().start;
            after <= start
                && start < before
                && self
                    .source
                    .get(after..start)
                    .is_some_and(|gap| gap.contains('\n'))
        })
    }

    /// Starts a fresh line at the current indentation (no leading newline at the
    /// very start of the output).
    fn line(&mut self) {
        if !self.out.is_empty() {
            self.out.push('\n');
            for _ in 0..self.indent {
                self.out.push('\t');
            }
        }
    }

    /// Emits a blank line (used to preserve a paragraph gap before the next
    /// item).
    ///
    /// IDEMPOTENT: a gap already opened is not opened again. E181's forced gap
    /// below the `export *;` marker is asked for before the next item's
    /// comments are flushed, and the source may have written a gap there too —
    /// two asks must still be one blank line, exactly as two blank lines in the
    /// source collapse to one.
    fn blank_line(&mut self) {
        if !self.out.is_empty() && !self.out.ends_with('\n') {
            self.out.push('\n');
        }
    }

    /// Emits the standalone comments that appear before `pos`, each on its own
    /// line, preserving a blank line before a comment that the source had one
    /// before. Returns the source offset just past the last comment emitted (or
    /// `start_from` if none), so the caller can judge the gap before the item.
    ///
    /// This is the ONE place a standalone comment is written, which is what
    /// makes E205's reflow a local change: with `[fmt] wrap_comments` off the
    /// loop is exactly what it always was, and with it on the run is taken a
    /// PARAGRAPH at a time instead of a line at a time.
    fn flush_comments_before(&mut self, pos: usize, start_from: usize) -> usize {
        let mut at = start_from;
        while self.cursor < self.comments.len() {
            let (span, text) = self.comments[self.cursor];
            let range = span.into_range();
            if range.start >= pos {
                break;
            }
            if self.has_blank_between(at, range.start) {
                self.blank_line();
            }
            if !self.options.wrap_comments {
                self.line();
                self.out.push_str(text);
                at = range.end;
                self.cursor += 1;
                continue;
            }
            at = self.flush_comment_paragraph(pos);
        }
        at
    }

    /// Emits the paragraph beginning at the comment cursor, re-filled to the
    /// line width when E205's rules allow it, and advances the cursor past it.
    /// Returns the source offset just past the paragraph's last line.
    ///
    /// A paragraph is at least one line, so this always makes progress.
    fn flush_comment_paragraph(&mut self, pos: usize) -> usize {
        let length = self.comment_paragraph_length(pos);
        let paragraph = &self.comments[self.cursor..self.cursor + length];
        let first = paragraph[0].0;
        let end = paragraph[length - 1].0.into_range().end;
        let lines: Vec<&'src str> = paragraph.iter().map(|(_, text)| *text).collect();
        self.emit_comment_paragraph(&lines, Some(first));
        self.cursor += length;
        end
    }

    /// Emits one paragraph of comment lines, each on its own line, re-filled
    /// to the width when `[fmt] wrap_comments` is on and E205's rules allow
    /// it. `at` is the span a decline would name.
    ///
    /// Shared by the two places a standalone comment reaches the output: the
    /// comment stream, and E181's comments riding with an `export *;` marker.
    fn emit_comment_paragraph(&mut self, lines: &[&'src str], at: Option<Span>) {
        // The budget is the COMMENT width's, at the indentation this paragraph
        // is being printed at — not the one it was written at, since the
        // printer may have re-indented the block around it. It is the comment
        // width and not [`LINE_BUDGET`] because prose has its own measure
        // (E215): a package writing 84-column comments beside 100-column code
        // says so once, and every paragraph in it is laid out to that.
        let budget = self
            .options
            .comment_width
            .saturating_sub(self.indent * TAB_COLUMNS);
        let filled = match self.options.wrap_comments {
            true => comment_reflow::reflow(lines, budget),
            false => comment_reflow::Reflow::AsWritten,
        };
        if let comment_reflow::Reflow::Filled(filled) = filled {
            for line in filled {
                self.line();
                self.out.push_str(&line);
            }
            return;
        }
        // The net caught a bug in the filler. The reprint still prints what
        // was WRITTEN — so the output stays a faithful reprint and the token
        // net has nothing to report — and the decline is what stops
        // `vilan fmt` writing the file at all (N90's exit 2).
        if filled == comment_reflow::Reflow::WordsChanged {
            self.decline_with(DeclineReason::ReflowChangedTheWords, at);
        }
        for line in lines {
            self.line();
            self.out.push_str(line);
        }
    }

    /// How many comments from the cursor form ONE paragraph: consecutive lines
    /// before `pos`, separated by nothing but a single newline and whitespace,
    /// and none of them an empty `//`.
    ///
    /// The three ways a paragraph ends are the three a reader sees: a blank
    /// line, a blank `//` line (a paragraph break written INSIDE a comment
    /// block, which is why it is a boundary here and never a line to re-fill),
    /// and anything at all between the two lines that is not whitespace — code
    /// the printer has yet to reach.
    fn comment_paragraph_length(&self, pos: usize) -> usize {
        let is_blank_marker = |text: &str| {
            MARKER_SPELLINGS
                .iter()
                .any(|marker| text.trim_end() == *marker)
        };
        if is_blank_marker(self.comments[self.cursor].1) {
            return 1;
        }
        let mut length = 1;
        while let Some((span, text)) = self.comments.get(self.cursor + length) {
            let range = span.into_range();
            let previous_end = self.comments[self.cursor + length - 1].0.into_range().end;
            let gap = self.source.get(previous_end..range.start).unwrap_or("x");
            let contiguous = gap.chars().all(char::is_whitespace)
                && gap.bytes().filter(|byte| *byte == b'\n').count() == 1;
            if range.start >= pos || !contiguous || is_blank_marker(text) {
                break;
            }
            length += 1;
        }
        length
    }

    /// Emits a trailing (same-line) comment if the next pending comment starts on
    /// the same source line as `after` — i.e. it sat at the end of the item just
    /// printed (`foo(); // note`) rather than on its own line. Spacing collapses to
    /// a single space.
    fn flush_trailing_comment(&mut self, after: usize) {
        if let Some(text) = self.take_trailing_comment(after) {
            self.out.push(' ');
            self.out.push_str(text);
        }
    }

    /// E353: the offset of the `// vilan-fmt: skip` comment that governs the
    /// node starting at `node_start`, if one does. It must be on the line
    /// IMMEDIATELY above the node's first line and alone on it, and the node
    /// must open its own line: a blank line or another comment between the
    /// two, or code before the directive on its line, makes it an ordinary
    /// comment the formatter leaves where it is.
    fn skip_directive_above(&self, node_start: usize) -> Option<usize> {
        let before = &self.source[..node_start];
        let newline = before.rfind('\n')?;
        if !before[newline + 1..]
            .bytes()
            .all(|byte| byte == b' ' || byte == b'\t')
        {
            return None;
        }
        let previous_start = before[..newline].rfind('\n').map_or(0, |at| at + 1);
        let line = &before[previous_start..newline];
        let text = line.trim();
        if !is_skip_directive(text) {
            return None;
        }
        // A real comment, not the inside of a string literal ending there.
        let comment_start = previous_start + (line.len() - line.trim_start().len());
        self.comments
            .binary_search_by_key(&comment_start, |(span, _)| span.into_range().start)
            .ok()
            .map(|_| comment_start)
    }

    /// E353: prints the node at `start..end` exactly as written - the first
    /// line at the indentation the printer is at, every later line byte for
    /// byte, its own indentation included (rustfmt's `#[rustfmt::skip]` keeps
    /// them the same way) - with the `;` written right after it (an import's
    /// own included, which its span leaves out), or the one the printer owes
    /// a terminated statement when none was written. The comments inside are
    /// part of the text, so the cursor moves past them. Returns the source
    /// offset the node's text ends at.
    fn print_skipped_node(
        &mut self,
        directive: usize,
        start: usize,
        end: usize,
        terminated: bool,
    ) -> usize {
        let semicolon = self.written_terminator_after(end);
        let stop = semicolon.unwrap_or(end);
        self.out.push_str(&self.source[start..stop]);
        if terminated && semicolon.is_none() {
            self.out.push(';');
        }
        while self
            .comments
            .get(self.cursor)
            .is_some_and(|(span, _)| span.into_range().start < stop)
        {
            self.cursor += 1;
        }
        self.skipped.push(directive);
        stop
    }

    /// Consumes and returns the next pending comment when it is a trailing
    /// same-line comment of whatever ends at `after` (`import x; // note`), so a
    /// caller reordering the items it belongs to can re-emit it in the new
    /// place. Returns `None` (consuming nothing) otherwise.
    ///
    /// E325: a comment with a brace between `after` and itself trails the
    /// CONSTRUCT that brace belongs to, not the node ending at `after` - in
    /// `if c { 1 } else { 2 } // note` the `1` is a block's tail whose `}` and
    /// the `else` branch both come before the comment, so it stays pending for
    /// the construct's own end (after the closing `}`) instead of moving onto
    /// the first arm.
    fn take_trailing_comment(&mut self, after: usize) -> Option<&'src str> {
        if let Some((span, text)) = self.comments.get(self.cursor).copied() {
            let start = span.into_range().start;
            if start >= after
                && self
                    .source
                    .get(after..start)
                    .is_some_and(|gap| !gap.contains(['\n', '{', '}']))
            {
                self.cursor += 1;
                return Some(text);
            }
        }
        None
    }

    /// Prints a list of items (top level or a block body), interleaving standalone
    /// comments and preserved blank lines. Returns the source offset past the last
    /// item, for any trailing comments. When `top_level`, a run of import/use
    /// statements prints in the canonical order (see the canonical-import-order
    /// section); block-scoped imports are left as written.
    fn print_items(
        &mut self,
        items: &[Spanned<Node<'src>>],
        start_from: usize,
        top_level: bool,
    ) -> usize {
        // A statement list is a fresh layout context: a split armed OUTSIDE it
        // never reaches a statement inside it. Every statement here earns its
        // own permission from its own measured line, which is the only thing
        // that permission was ever about.
        //
        // Without this, a declaration's own measurement leaks into its body. An
        // over-budget `fun` signature is the first line of the function's
        // rendering, so the statement rule arms a split on it; the signature has
        // no layout to spend it on (argument lists are never wrapped), so the
        // permission travelled into the body and broke the first statement
        // there — `let age = now().since(t).describe();` at 54 columns split
        // three ways because the `fun` above it was 108.
        self.split = Split::Off;
        // E181: the bare `export *;` marker has a canonical PLACE — the slot
        // just below the file's leading import run — and the printer puts it
        // there rather than printing it where it was written. Everything else
        // about a marker is unchanged: a second one is an ordinary item printed
        // in source order (the analyzer's business, and the formatter never
        // hides a diagnosis), and `export import`, `export item` and
        // `export(in …) item` are DECLARATIONS that stay exactly where they are.
        let marker = top_level
            .then(|| {
                items
                    .iter()
                    .position(|item| matches!(item.0, Node::ExportAll))
            })
            .flatten();
        let slot = marker.map(|at| self.export_all_marker_slot(items, at));
        // Taken out of the comment stream BEFORE anything prints, so a comment
        // written above the marker travels with it instead of being flushed
        // where the marker used to be.
        let marker_comments = match marker {
            Some(at) => self.take_marker_comments(items, at),
            None => Vec::new(),
        };
        let mut prev_end = start_from;
        let mut index = 0;
        // E181: the paragraph gap BELOW the marker, owed by whatever follows it
        // whatever the source wrote between them.
        let mut force_blank = false;
        while index < items.len() {
            if slot == Some(index) {
                let at = marker.expect("a slot exists only when a marker does");
                prev_end =
                    self.print_export_all_marker(items, at, index, prev_end, &marker_comments);
                force_blank = true;
            }
            if marker == Some(index) {
                index += 1;
                continue;
            }
            if top_level && import_kind_and_branch(&items[index].0).is_some() {
                let run_end = self.import_run_end(items, index);
                prev_end = self.print_import_run(&items[index..run_end], prev_end, force_blank);
                force_blank = false;
                index = run_end;
                continue;
            }
            let item = &items[index];
            let range = item.1.into_range();
            // E181's gap goes above the next item's COMMENTS, not between them
            // and the item they document.
            if force_blank {
                self.blank_line();
                force_blank = false;
            }
            let after_comments = self.flush_comments_before(range.start, prev_end);
            if self.has_blank_between(after_comments, range.start) {
                self.blank_line();
            }
            self.line();
            // Print the statement inline, then re-print it with the chain split
            // armed if that rendering overflowed the line budget. The terminator
            // is part of what is measured (and glues to the last link in the
            // split form); a trailing same-line comment is not — it is not the
            // statement's code, and letting comment text drive the layout would
            // make the shape depend on prose.
            let statement_start = self.out.len();
            let comment_cursor = self.cursor;
            // B671: a block-bearing statement keeps the `;` it was written with.
            let written_terminator = crate::parsing::is_block_like(&item.0)
                .then(|| self.written_terminator_after(range.end))
                .flatten();
            let terminated = Self::needs_semicolon(&item.0) || written_terminator.is_some();
            let statement_end = written_terminator.unwrap_or(range.end);
            // E353: a node under `// vilan-fmt: skip` is printed as written,
            // and the width rule never sees it.
            if let Some(directive) = self.skip_directive_above(range.start) {
                let end = self.print_skipped_node(directive, range.start, range.end, terminated);
                self.flush_trailing_comment(end);
                prev_end = end;
                index += 1;
                continue;
            }
            // E219: this statement's declaration line is its own; the item
            // that ENCLOSES it (a function whose body this is) keeps its own
            // until its own width rule reads it.
            let enclosing_head = self.head_start.take();
            self.print_item(item);
            if terminated {
                self.out.push(';');
            }
            if self.begin_split_reprint(statement_start, comment_cursor) {
                // E337: an UNTERMINATED statement (a block's tail written as a
                // `let`) still ends where its value ends, with no `;` after it
                // (zero columns) - a `!` / `?` / `.field` that ends it is
                // followed by columns of its own all the same.
                let enclosing_terminator = self.terminator_end.replace(range.end);
                let enclosing_columns =
                    std::mem::replace(&mut self.terminator_columns, usize::from(terminated));
                self.print_item(item);
                self.terminator_end = enclosing_terminator;
                self.terminator_columns = enclosing_columns;
                self.split = Split::Off;
                if terminated {
                    self.out.push(';');
                }
            }
            self.head_start = enclosing_head;
            self.flush_trailing_comment(statement_end);
            prev_end = statement_end;
            index += 1;
        }
        if slot == Some(items.len()) {
            let at = marker.expect("a slot exists only when a marker does");
            prev_end =
                self.print_export_all_marker(items, at, items.len(), prev_end, &marker_comments);
        }
        prev_end
    }

    /// E181: where the bare `export *;` marker at `marker` PRINTS — an index
    /// into `items`, read as "just before this item" (`items.len()` = last).
    ///
    /// The slot is the one below the file's LEADING import run: module comment,
    /// the imports, the marker, then the items. B318 S1 introduced the marker
    /// and left it wherever it was written — before the imports, mid-file, glued
    /// to the next item — because the printer walks statements in source order
    /// and only sorts imports WITHIN their run; S6's estate sweep is about to
    /// write hundreds of them, so the rule lands first and the sweep's output is
    /// already canonical.
    ///
    /// The block is measured with the marker LIFTED OUT, which is what makes a
    /// marker written above the imports find the same slot as one written below
    /// them: the imports are the file's leading block either way, and the marker
    /// was never part of it. A file with no leading import at all puts the
    /// marker before its first item — after the module comment, which is
    /// [`Self::print_export_all_marker`]'s half of the answer.
    ///
    /// **The BLOCK, not the sort RUN.** [`Self::import_run_end`] stops at a
    /// standalone comment, because imports may not reorder across one; the
    /// marker's slot is not a sorting question and must not inherit that break.
    /// kolt's `views.vl` is the exhibit: a `// FIXME:` line sits between its
    /// first import and its second, so the sort run is ONE statement long and a
    /// marker written correctly below all thirty of them was moved up into the
    /// middle of the list — further from the canonical shape than where it
    /// started. The block is every leading import, comments and blank lines and
    /// all.
    fn export_all_marker_slot(&self, items: &[Spanned<Node<'src>>], marker: usize) -> usize {
        // A file's `[platform(..)] mod self;` is its FIRST statement by rule
        // (B415) — the import run and the marker below it both come after it.
        // Slot 0 here put `export *;` above it, and the reprint no longer
        // parsed (layout-46's find: every fenced module with an `export *;`).
        let first = usize::from(matches!(
            items.first().map(|item| &item.0),
            Some(Node::ModulePlatform(_))
        ));
        let mut slot = first;
        let mut index = first;
        while index < items.len() {
            if index == marker {
                index += 1;
                continue;
            }
            if import_kind_and_branch(&items[index].0).is_none() {
                break;
            }
            index += 1;
            slot = index;
        }
        slot
    }

    /// Prints the marker at its slot, with a paragraph gap above it and its own
    /// comments (already taken out of the stream by
    /// [`Self::take_marker_comments`]) riding along. Returns the source offset
    /// the caller should go on measuring gaps from.
    ///
    /// Two shapes. Below an import run there is nothing left to flush — the run
    /// took its own comments and whatever follows belongs to the next item — so
    /// the marker prints straight away. With no run above it the marker is the
    /// file's first STATEMENT, and the module comment has to come out ahead of
    /// it while a doc comment written against the first item must not: the split
    /// between the two is the last blank line before that item, and
    /// [`Self::module_comment_end`] finds it.
    fn print_export_all_marker(
        &mut self,
        items: &[Spanned<Node<'src>>],
        marker: usize,
        slot: usize,
        prev_end: usize,
        comments: &[Spanned<&'src str>],
    ) -> usize {
        let mut prev_end = prev_end;
        // No leading import at all: the marker is the file's first statement,
        // so nothing has printed yet and the module comment is still pending.
        if slot == 0 {
            let until = self.module_comment_end(items, marker);
            prev_end = self.flush_comments_before(until, prev_end);
        }
        self.blank_line();
        // E181's comments travel with the marker, and they are a paragraph
        // like any other: the same reflow rules reach them, so a long module
        // comment above `export *;` is not a hole in the knob.
        let lines: Vec<&'src str> = comments.iter().map(|(text, _)| *text).collect();
        let first = comments.first().map(|(_, span)| *span);
        self.emit_comment_paragraph(&lines, first);
        self.line();
        self.out.push_str("export *;");
        prev_end
    }

    /// The offset [`Self::print_export_all_marker`] flushes comments up to when
    /// the marker leads the file: past the module comment, and short of any
    /// comment block written directly against the first item.
    ///
    /// A file's leading comments are one block or two. `// The WEB prelude — …`
    /// followed by a blank line is the MODULE's comment and the marker goes
    /// below it; `/// what this function does` with no blank line between it and
    /// the `fun` is that item's, and a marker inserted between them would take
    /// a doc comment off its declaration. The blank line is the whole
    /// distinction, and it is the one the language's own files already draw.
    fn module_comment_end(&self, items: &[Spanned<Node<'src>>], marker: usize) -> usize {
        let Some(first) = items
            .iter()
            .enumerate()
            .find(|(index, _)| *index != marker)
            .map(|(_, item)| item.1.into_range().start)
        else {
            // A file whose only statement is the marker: every comment in it
            // precedes the marker.
            return self.source.len();
        };
        let pending: Vec<Span> = self.comments[self.cursor..]
            .iter()
            .map(|(span, _)| *span)
            .filter(|span| span.into_range().start < first)
            .collect();
        let mut attached = pending.len();
        let mut next_start = first;
        while attached > 0 {
            let range = pending[attached - 1].into_range();
            if self.has_blank_between(range.end, next_start) {
                break;
            }
            next_start = range.start;
            attached -= 1;
        }
        pending
            .get(attached)
            .map(|span| span.into_range().start)
            .unwrap_or(first)
    }

    /// E181: the comments written directly above the `export *;` marker, taken
    /// OUT of the printer's comment stream so they travel to the marker's slot
    /// instead of being flushed at the place the marker used to occupy.
    ///
    /// Directly above means: standalone (on its own line, not a trailing
    /// comment of the item before), below the previous item, and reachable from
    /// the marker with no blank line in between — the same attachment rule the
    /// rest of the printer uses for a comment and the item under it.
    fn take_marker_comments(
        &mut self,
        items: &[Spanned<Node<'src>>],
        marker: usize,
    ) -> Vec<Spanned<&'src str>> {
        let marker_start = items[marker].1.into_range().start;
        let floor = match marker {
            0 => 0,
            _ => items[marker - 1].1.into_range().end,
        };
        let candidates: Vec<usize> = (0..self.comments.len())
            .filter(|index| {
                let range = self.comments[*index].0.into_range();
                floor <= range.start && range.end <= marker_start
            })
            .collect();
        let mut attached = candidates.len();
        let mut next_start = marker_start;
        while attached > 0 {
            let range = self.comments[candidates[attached - 1]].0.into_range();
            if self.has_blank_between(range.end, next_start) {
                break;
            }
            let above = match attached {
                1 => floor,
                _ => self.comments[candidates[attached - 2]].0.into_range().end,
            };
            // A comment sharing a line with whatever precedes it is that
            // statement's trailing comment and stays with it.
            let standalone = above == 0
                || self
                    .source
                    .get(above..range.start)
                    .is_some_and(|gap| gap.contains('\n'));
            if !standalone {
                break;
            }
            next_start = range.start;
            attached -= 1;
        }
        let taken = &candidates[attached..];
        let texts: Vec<Spanned<&'src str>> = taken
            .iter()
            .map(|index| {
                let (span, text) = self.comments[*index];
                (text, span)
            })
            .collect();
        for index in taken.iter().rev() {
            self.comments.remove(*index);
        }
        texts
    }

    /// The exclusive end of the import run starting at `start`: the longest span
    /// of consecutive import-like items that no standalone comment breaks (a
    /// blank line does not break it — the block coalesces).
    fn import_run_end(&self, items: &[Spanned<Node<'src>>], start: usize) -> usize {
        let mut end = start + 1;
        while end < items.len() {
            if import_kind_and_branch(&items[end].0).is_none() {
                break;
            }
            let previous_end = items[end - 1].1.into_range().end;
            let this_start = items[end].1.into_range().start;
            if self.standalone_comment_between(previous_end, this_start) {
                break;
            }
            end += 1;
        }
        end
    }

    /// Prints a run of top-level import-like items in canonical order (see
    /// [`import_sort_key`]): reordered by kind/root/path, brace sets sorted,
    /// blank lines coalesced into one block. Each item's trailing same-line
    /// comment travels with it. Returns the source offset past the run.
    fn print_import_run(
        &mut self,
        run: &[Spanned<Node<'src>>],
        prev_end: usize,
        force_blank: bool,
    ) -> usize {
        let first_start = run[0].1.into_range().start;
        if force_blank {
            self.blank_line();
        }
        let after_comments = self.flush_comments_before(first_start, prev_end);
        if self.has_blank_between(after_comments, first_start) {
            self.blank_line();
        }
        // Attach each item's trailing comment (in source order, as the cursor
        // reaches it) before reordering. A run has no standalone comments within
        // it (they break it), so every comment here is one item's trailing one.
        let mut entries: Vec<(ImportSortKey, usize, Option<&'src str>)> =
            Vec::with_capacity(run.len());
        for (position, item) in run.iter().enumerate() {
            let end = item.1.into_range().end;
            let key = node_import_key(&item.0);
            let trailing = self.take_trailing_comment(end);
            entries.push((key, position, trailing));
        }
        // A stable canonical sort — duplicate imports keep their source order.
        entries.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));
        for (_, position, trailing) in &entries {
            self.line();
            self.print_import_statement(&run[*position].0);
            if let Some(text) = trailing {
                self.out.push(' ');
                self.out.push_str(text);
            }
        }
        run.last().unwrap().1.into_range().end
    }

    /// Organizes the top-level import runs among `items` (sort + `keep`-prune),
    /// returning one edit per run that changes. Non-import items — and everything
    /// inside a block body — are untouched: only the top-level list is walked, and
    /// block-scoped imports never appear in it.
    fn organize_runs(
        &mut self,
        items: &[Spanned<Node<'src>>],
        keep: &dyn Fn(Span) -> bool,
        keep_module: &dyn Fn(Span) -> ModuleRescue,
    ) -> Vec<ImportRunEdit> {
        let mut edits = Vec::new();
        let mut index = 0;
        while index < items.len() {
            if import_kind_and_branch(&items[index].0).is_some() {
                let run_end = self.import_run_end(items, index);
                if let Some(edit) = self.organize_run(&items[index..run_end], keep, keep_module) {
                    edits.push(edit);
                }
                index = run_end;
            } else {
                index += 1;
            }
        }
        edits
    }

    /// Organizes one import run (sort + prune) into a single replacement edit, or
    /// `None` when the run is already canonical. See [`organize_import_runs`].
    fn organize_run(
        &mut self,
        run: &[Spanned<Node<'src>>],
        keep: &dyn Fn(Span) -> bool,
        keep_module: &dyn Fn(Span) -> ModuleRescue,
    ) -> Option<ImportRunEdit> {
        let run_start = run[0].1.into_range().start;
        // Reach this run's own trailing comments; a standalone comment before the
        // run stays put (it is outside the replaced span, and it broke the run).
        self.skip_comments_before(run_start);

        // Source-order pass: prune each statement and claim its trailing comment,
        // which travels with it exactly as the printer's reorder does.
        let mut entries: Vec<(
            ImportSortKey,
            usize,
            PrunedStatement<'_, 'src>,
            Option<&'src str>,
        )> = Vec::with_capacity(run.len());
        for (position, item) in run.iter().enumerate() {
            let end = item.1.into_range().end;
            let statement = match &item.0 {
                // A re-export is surface, not usage — never pruned.
                Node::Export(..) => Some(PrunedStatement::AsWritten(&item.0)),
                // E168: an `import` emptied of its leaves is offered to
                // `keep_module` before it is dropped — the module it reaches
                // into may be the only thing bringing an `impl` the file calls
                // a method from. A `use` is not rewritten: it binds a name out
                // of a namespace into this scope, and a namespace with no name
                // taken out of it binds nothing at all.
                Node::Import(branch, modifier) => match prune_import_branch(branch, keep) {
                    Some(pruned) => Some(PrunedStatement::Rebuilt(Node::Import(pruned, *modifier))),
                    None => match module_only_import_branch(branch, keep_module) {
                        RescuedImport::Dropped => None,
                        RescuedImport::Narrowed(pruned) => {
                            Some(PrunedStatement::Rebuilt(Node::Import(pruned, *modifier)))
                        }
                        // E180: the original node, so the run reprints the
                        // statement the file already has.
                        RescuedImport::Verbatim => Some(PrunedStatement::AsWritten(&item.0)),
                    },
                },
                Node::Use(branch) => prune_import_branch(branch, keep)
                    .map(|pruned| PrunedStatement::Rebuilt(Node::Use(pruned))),
                _ => None,
            };
            let trailing = self.take_trailing_comment(end);
            if let Some(statement) = statement {
                let key = node_import_key(statement.node());
                entries.push((key, position, statement, trailing));
            }
            // A statement pruned to nothing drops its trailing comment with it.
        }

        // The replaced span covers the whole run. An import node's span ends at
        // its path, so reach past the terminating `;` and then past the last
        // statement's trailing comment (the canonical text re-emits both).
        let last_terminator = self.statement_terminator_end(run.last().unwrap().1.into_range().end);
        let source_end = self
            .trailing_comment_end(last_terminator)
            .unwrap_or(last_terminator);

        // Every statement pruned away: delete the run, taking one line break so no
        // blank line is left behind.
        if entries.is_empty() {
            let mut deletion_end = source_end;
            // The whole line break, `\r\n` included — a CRLF buffer would
            // otherwise keep the stray `\r` as an empty line (windows-support.md
            // §2). The organizer edits the buffer as written, so unlike `format`
            // it meets both endings head-on instead of normalizing its input.
            let bytes = self.source.as_bytes();
            match bytes.get(deletion_end) {
                Some(b'\n') => deletion_end += 1,
                Some(b'\r') if bytes.get(deletion_end + 1) == Some(&b'\n') => deletion_end += 2,
                _ => {}
            }
            // E186: the run's own line ending is enough only when the run was
            // PART of a paragraph. When the run WAS the paragraph — a blank
            // line (or the start of the file) above it, a blank line below —
            // the separator below it belonged to the run and is left behind by
            // the line above, so the two blanks collapse into one and the file
            // keeps two where it had one. kolt's generated `lucide/lib.vl` is
            // the exhibit: its two prelude-redundant imports are a paragraph of
            // their own between the header comment and `export *;`, and
            // organizing it printed two blank lines above the `export`.
            //
            // Asked as "was this a paragraph", not "is there a blank below",
            // because the blank below is the paragraph SEPARATOR only if the
            // run began one. A run under a header comment (`// header` then
            // `import a;`) is the comment's own paragraph continuing, and its
            // blank below separates that whole paragraph from the next — so it
            // stays, and the comment keeps its spacing.
            if self.line_above_is_blank(run_start) {
                deletion_end = self.blank_line_end(deletion_end).unwrap_or(deletion_end);
            }
            return Some(ImportRunEdit {
                span: Span::from(run_start..deletion_end),
                replacement: String::new(),
            });
        }

        // E251: duplicates go — identical statements collapse, a name repeated
        // in one group drops, statements over one module merge into one group
        // (a module import becoming its `self`).
        let mut entries = merge_duplicate_imports(entries);

        // Canonical order — a stable sort, so equal keys keep their source order.
        entries.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));

        // Render through the printer's own import printing, so an organized run is
        // byte-for-byte what `vilan fmt` would produce for it (minus pruned
        // leaves). `self.out` doubles as the scratch buffer for one statement.
        let mut replacement = String::new();
        for (position, (_, _, statement, trailing)) in entries.iter().enumerate() {
            if position > 0 {
                replacement.push('\n');
            }
            self.out.clear();
            self.print_import_statement(statement.node());
            replacement.push_str(&self.out);
            if let Some(text) = trailing {
                replacement.push(' ');
                replacement.push_str(text);
            }
        }

        // An already-organized run offers no edit. The comparison ignores the
        // line ENDING: the canonical text is `\n`-joined while the buffer may be
        // CRLF, and Organize Imports is not a line-ending converter (that is
        // `fmt`'s job). Comparing raw would offer the action forever on a CRLF
        // buffer — and rewrite the run to LF on every format-on-save.
        let current = self
            .source
            .get(run_start..source_end)
            .map(crate::util::normalize_newlines);
        if current.as_deref() == Some(replacement.as_str()) {
            return None;
        }
        Some(ImportRunEdit {
            span: Span::from(run_start..source_end),
            replacement,
        })
    }

    /// Whether the line ABOVE the one holding `pos` is blank, or `pos` is on the
    /// file's first line (E186). Together with a blank line below, that is what
    /// makes a run a whole PARAGRAPH rather than the tail of one.
    fn line_above_is_blank(&self, pos: usize) -> bool {
        let before = &self.source[..pos];
        let Some(line_start) = before.rfind('\n') else {
            // Nothing above at all: the run opens the file, and a paragraph
            // separator below it is the run's own.
            return true;
        };
        match before[..line_start].rfind('\n') {
            Some(previous) => before[previous + 1..line_start].trim().is_empty(),
            // One line above, and it is the file's first.
            None => before[..line_start].trim().is_empty(),
        }
    }

    /// The offset past the BLANK line beginning at `pos` (its own line ending
    /// included, `\r\n` and all), or `None` when the line there is not blank —
    /// E186's paragraph separator.
    fn blank_line_end(&self, pos: usize) -> Option<usize> {
        let rest = self.source.get(pos..)?;
        let end = rest.find('\n').map(|at| at + 1).unwrap_or(rest.len());
        rest[..end].trim().is_empty().then_some(pos + end)
    }

    /// Advances the comment cursor past every comment starting before `pos`,
    /// emitting nothing (unlike `flush_comments_before`) — the organizer uses it
    /// to reach a run's trailing comments while leaving earlier standalone
    /// comments in place.
    fn skip_comments_before(&mut self, pos: usize) {
        while let Some((span, _)) = self.comments.get(self.cursor) {
            if span.into_range().start >= pos {
                break;
            }
            self.cursor += 1;
        }
    }

    /// The offset just past the `;` that terminates an import statement whose
    /// path ends at `path_end` (the import node's span stops at its path; the
    /// `;`, possibly after whitespace, is a separate token). Falls back to
    /// `path_end` if no `;` is found — a cleanly parsed import always has one.
    fn statement_terminator_end(&self, path_end: usize) -> usize {
        let bytes = self.source.as_bytes();
        let mut index = path_end;
        while index < bytes.len() && bytes[index] != b';' {
            if !bytes[index].is_ascii_whitespace() {
                return path_end;
            }
            index += 1;
        }
        if bytes.get(index) == Some(&b';') {
            index + 1
        } else {
            path_end
        }
    }

    /// B671: the offset just past the `;` written right after a block-bearing
    /// statement (`match found { .. };`) that ends at `end`, if there is one.
    /// The parser reads the `;` off such a statement and leaves no trace of it
    /// in the tree, but it is not insignificant: with it the form is a
    /// statement whose value is thrown away (the arms need not be `()`),
    /// without it the form must unify to `()`. The reprint keeps it as written.
    fn written_terminator_after(&self, end: usize) -> Option<usize> {
        let rest = self.source.get(end..)?;
        let trimmed = rest.trim_start();
        trimmed
            .starts_with(';')
            .then(|| end + (rest.len() - trimmed.len()) + 1)
    }

    /// The end offset of the trailing same-line comment of an item ending at
    /// `after` (a comment starting at/after `after` with no intervening newline),
    /// or `None` — so the organizer's replaced span covers a comment it re-emits.
    fn trailing_comment_end(&self, after: usize) -> Option<usize> {
        self.comments.iter().find_map(|(span, _)| {
            let range = span.into_range();
            (range.start >= after
                && self
                    .source
                    .get(after..range.start)
                    .is_some_and(|gap| !gap.contains('\n')))
            .then_some(range.end)
        })
    }

    /// Prints one top-level import-like item with its brace sets sorted —
    /// `import`/`use`, or an `export import`/`export use` re-export.
    /// (Block-scoped imports print through `print_item` without sorting.)
    fn print_import_like(&mut self, node: &Node<'src>) {
        match node {
            Node::Use(branch) => {
                self.out.push_str("use ");
                self.print_import_branch(branch, true);
                self.out.push(';');
            }
            Node::Import(branch, modifier) => {
                self.out.push_str("import ");
                self.print_import_branch(branch, true);
                if matches!(modifier, ImportModifier::Only(_)) {
                    self.out.push_str(" only");
                }
                self.out.push(';');
            }
            Node::Export(scope, inner, labels) => {
                // B485 §6.2 (RULED): the re-export's label, then the marker.
                self.print_import_labels(labels);
                self.out.push_str("export");
                self.print_export_scope(scope.as_deref());
                self.out.push(' ');
                self.print_import_like(&inner.0);
            }
            _ => {}
        }
    }

    /// An exported declaration in the ONE order B485 ruled (§6.2): its
    /// attributes, then the keywords — `export` first among them — then the
    /// declaration word. `[platform("node")]` ⏎ `export async fun f()`, and
    /// not `export [platform("node")]` ⏎ `async fun f()`, which split the
    /// signature across lines. The parser reads both (B445).
    ///
    /// The item prints its own attribute lines, each ended by
    /// [`Printer::end_attribute_line`], which marks where the declaration
    /// line begins; the marker is placed THERE once the item is printed, so
    /// every item kind — and a derive, a service or a macro attribute
    /// wrapping one — takes it at its signature without an arm of its own.
    /// `[resource]` is an attribute line like the rest (B485 Q10). An item
    /// with no attribute takes the marker at its start, as it always did. The
    /// declaration line's width rule measures from the same offset, so it
    /// reads the line with the marker on it.
    fn print_exported_item(
        &mut self,
        scope: Option<&ExportScope<'src>>,
        exported: &Spanned<Node<'src>>,
    ) {
        let marker = format!("export{} ", export_scope_text(scope));
        let _ = self.print_item_under_keyword(&marker, |printer| printer.print_item(exported));
    }

    /// Prints a declaration with a marker KEYWORD on its signature line, after
    /// every attribute line the declaration prints above it — B485 §6.2's one
    /// order, for `export` ([`Printer::print_exported_item`]) and for the two
    /// keywords that wrap a declaration node of their own, `const` (B487) and
    /// `macro`. `print` prints the declaration; the keyword (with its trailing
    /// space) is placed at the declaration line it marked, or at the start
    /// when it printed no attribute. The declaration line stays marked at the
    /// keyword, so an enclosing `export` lands ahead of it: `[deprecated(..)]`
    /// ⏎ `export const fun f()`.
    fn print_item_under_keyword(&mut self, keyword: &str, print: impl FnOnce(&mut Self)) -> usize {
        let start = self.out.len();
        let enclosing_head = self.head_start.take();
        print(self);
        let declaration = match self.head_start {
            Some(head) if head >= start => head,
            _ => {
                self.head_start = enclosing_head;
                start
            }
        };
        self.out.insert_str(declaration, keyword);
        declaration
    }

    /// `(in PATH)` after an `export` — see [`export_scope_text`].
    fn print_export_scope(&mut self, scope: Option<&ExportScope<'src>>) {
        self.out.push_str(&export_scope_text(scope));
    }

    /// Whether `node`, printed as a statement, takes a terminating `;`. Expression
    /// statements (`let`, assignments, calls, a `macro name(..)` invocation, …) do;
    /// control-flow forms (`if`/`for`/`match`/block), declarations (including a
    /// `macro fun`, a `macro { .. }` block, and a `[name] item` macro attribute),
    /// and `use`/`import` (which already emit their own `;`) do not.
    ///
    /// `export` ASKS THE ITEM UNDER IT (B318 S6). The marker is a statement
    /// WRAPPER, not a statement kind: `export fun f()` takes no `;` because a
    /// function does not, and `export let x = 1;` takes one for the same reason
    /// a bare `let` does. Excluding every `Export` printed `export let x = 1`
    /// without its terminator, which does not re-parse — so the printer's
    /// verification bailed and the whole FILE came back unformatted, silently
    /// (a bail is not a diagnostic, and `vilan fmt --check` reads a bailed file
    /// as already-formatted). S6's curation is what made it reachable: five of
    /// std's module-level `let`s carry the marker.
    fn needs_semicolon(node: &Node<'src>) -> bool {
        if let Node::Export(_, inner, _) = node {
            return Self::needs_semicolon(&inner.0);
        }
        // `const` asks the DECLARATION under it for the same reason (N89, G24):
        // `const fun f()` takes no `;` and `const let x = 1;` takes one. Without
        // this the printer wrote `const fun f() { .. };`, which does not
        // re-parse — so the verification bailed and the whole FILE came back
        // unformatted, exactly as `export let` did before B318 S6, and just as
        // silently.
        //
        // ONLY the declaration forms, though (N108). `Node::Const` is two
        // grammars under one variant: `parse_const_declaration`'s `const let` /
        // `const fun`, which the statement funnel reads ahead of everything, and
        // `parse_expression`'s weak-precedence `const` PREFIX, which wraps any
        // expression at all. Forwarding for the prefix asks the wrong question —
        // `const { .. }` is an expression statement whose expression happens to
        // be block-shaped, and an expression statement takes its terminator
        // however it is shaped — so the printer wrote a `const { .. }` block
        // with no `;` after it. That does not re-parse either (kolt's
        // `client.vl` has one at module level, and the whole file came back
        // unformatted for it), and the two forwarding cases are exactly `Let`
        // and `Func`: the funnel's declaration fork runs first, so no other
        // inner node can have come from `const let` or `const fun`.
        if let Node::Const(inner) = node {
            return match &inner.0 {
                Node::Let(..) | Node::Func(..) => Self::needs_semicolon(&inner.0),
                _ => true,
            };
        }
        if let Node::If(NodeIfBranch::If(if_)) = node
            && matches!(if_.spelling, IfSpelling::Then { .. })
        {
            // B459: a `then` form ends at an expression, not at a `}`.
            return true;
        }
        !matches!(
            node,
            Node::If(_)
                | Node::For(_, _)
                | Node::ForIn(_, _, _)
                | Node::Match(_, _)
                | Node::Block(_)
                | Node::Func(_)
                | Node::Struct(..)
                | Node::Enum(..)
                | Node::Impl(..)
                | Node::Trait(..)
                | Node::Module(_, _)
                | Node::Derive(_, _)
                | Node::Service(_, _)
                | Node::Use(_)
                | Node::Import(..)
                | Node::MacroFun(_)
                | Node::MacroBlock(_)
                | Node::MacroAttribute(_, _, _, _)
        )
    }

    /// Prints one top-level / block item. Declines anything not yet
    /// handled, so `format` falls back to the original source.
    fn print_item(&mut self, item: &Spanned<Node<'src>>) {
        match &item.0 {
            // `[[resource] ⏎ ][external ]struct Name[<…>][;|{ fields }]` —
            // canonical order is `[resource] external struct` (destruction.md
            // §3; B413's attribute, on its own line since B485 Q10).
            Node::Struct(name, generics, external, resource, body, labels) => {
                self.print_item_labels(labels);
                if *resource {
                    self.out.push_str(RESOURCE_ATTRIBUTE);
                    self.end_attribute_line();
                }
                if *external {
                    self.out.push_str("external ");
                }
                self.out.push_str("struct ");
                self.out.push_str(name.0);
                self.print_generic_parameters(generics.as_deref());
                match body {
                    None => self.out.push(';'),
                    Some(fields) if fields.0.is_empty() => self.out.push_str(" {}"),
                    Some(fields) => {
                        self.out.push_str(" {");
                        self.indent += 1;
                        let mut prev_end = fields.1.into_range().start + 1;
                        for ((field_name, field_type, exposed, internal, reactivity), span) in
                            &fields.0
                        {
                            let range = span.into_range();
                            let after_comments = self.flush_comments_before(range.start, prev_end);
                            if self.has_blank_between(after_comments, range.start) {
                                self.blank_line();
                            }
                            self.line();
                            // E213's label leads the field, as it leads a
                            // function — and it is PRINTED, or `vilan fmt`
                            // would drop an attribute the author wrote (the
                            // token net would catch it and decline the file,
                            // which is a worse way to find out).
                            if let Some(reason) = internal {
                                self.out.push_str("[internal(\"");
                                self.out.push_str(reason);
                                self.out.push_str("\")] ");
                            }
                            // A142 S7's store knobs, on whichever side of
                            // `[expose]` the author wrote them.
                            if reactivity.is_written() && !reactivity.after_expose {
                                self.print_reactivity(*reactivity);
                            }
                            match exposed {
                                Exposure::None => {}
                                Exposure::Whole => self.out.push_str("[expose] "),
                                Exposure::Keyed(None) => {
                                    self.out.push_str("[expose(keyed)] ");
                                }
                                // The key type is reprinted exactly as written
                                // — it is source text, and normalizing it here
                                // would be the formatter deciding a type's
                                // spelling from a string it never parsed.
                                Exposure::Keyed(Some((key, _))) => {
                                    self.out.push_str("[expose(keyed = ");
                                    self.out.push_str(key);
                                    self.out.push_str(")] ");
                                }
                            }
                            if reactivity.is_written() && reactivity.after_expose {
                                self.print_reactivity(*reactivity);
                            }
                            self.out.push_str(field_name.0);
                            if let Some(field_type) = field_type {
                                self.out.push_str(": ");
                                self.print_type(&field_type.0);
                            }
                            self.out.push(',');
                            self.flush_trailing_comment(range.end);
                            prev_end = range.end;
                        }
                        self.flush_comments_before(fields.1.into_range().end, prev_end);
                        self.indent -= 1;
                        self.line();
                        self.out.push('}');
                    }
                }
            }
            // `[[resource] ⏎ ]enum Name[<…>] { Variant[(payload)][ = backing value], … }`.
            Node::Enum(name, generics, resource, variants, labels) => {
                self.print_item_labels(labels);
                if *resource {
                    self.out.push_str(RESOURCE_ATTRIBUTE);
                    self.end_attribute_line();
                }
                self.out.push_str("enum ");
                self.out.push_str(name.0);
                self.print_generic_parameters(generics.as_deref());
                if variants.0.is_empty() {
                    self.out.push_str(" {}");
                } else {
                    self.out.push_str(" {");
                    self.indent += 1;
                    let mut prev_end = variants.1.into_range().start + 1;
                    for ((variant_name, payload, backing, internal), span) in &variants.0 {
                        let range = span.into_range();
                        let after_comments = self.flush_comments_before(range.start, prev_end);
                        if self.has_blank_between(after_comments, range.start) {
                            self.blank_line();
                        }
                        self.line();
                        // E221: a variant's label leads it on its line, as a
                        // field's does.
                        if let Some(reason) = internal {
                            self.out.push_str("[internal(\"");
                            self.out.push_str(reason);
                            self.out.push_str("\")] ");
                        }
                        self.out.push_str(variant_name);
                        if !payload.is_empty() {
                            self.out.push('(');
                            for (index, (payload_type, _)) in payload.iter().enumerate() {
                                if index > 0 {
                                    self.out.push_str(", ");
                                }
                                self.print_type(payload_type);
                            }
                            self.out.push(')');
                        }
                        // `Display` reprints the literal exactly as written —
                        // quotes and all for a string backing.
                        if let Some(backing) = backing {
                            self.out.push_str(" = ");
                            self.out.push_str(&backing.to_string());
                        }
                        self.out.push(',');
                        self.flush_trailing_comment(range.end);
                        prev_end = range.end;
                    }
                    self.flush_comments_before(variants.1.into_range().end, prev_end);
                    self.indent -= 1;
                    self.line();
                    self.out.push('}');
                }
            }
            // A block-scoped `use`/`import` (inside a `fn`/`impl`/`mod` body):
            // printed as written, brace set unsorted — a deliberate placement.
            // Top-level import runs print through `print_import_run` instead.
            Node::Use(branch) => {
                self.out.push_str("use ");
                self.print_import_branch(branch, false);
                self.out.push(';');
            }
            Node::Import(branch, modifier) => {
                self.out.push_str("import ");
                self.print_import_branch(branch, false);
                if matches!(modifier, ImportModifier::Only(_)) {
                    self.out.push_str(" only");
                }
                self.out.push(';');
            }
            Node::Func(func) => self.print_func(func),
            // `impl Subject[ with A + B] { items }`.
            //
            // E217: the header is a DECLARATION line and takes the declaration
            // width rule. Over the budget it breaks the generic-argument list
            // at its TAIL — the last trait of a `with` clause, else the
            // subject — one argument per line with a trailing comma, exactly
            // the shape `fun`'s parameter list takes. Before this the header
            // had no split form at all, so a hand-wrapped one reprinted to a
            // different token stream and the file declined.
            Node::Impl(subject, traits, body, labels) => {
                let split = std::mem::take(&mut self.split);
                self.print_item_labels(labels);
                self.out.push_str("impl ");
                if traits.is_empty() {
                    self.print_type_splitting_the_tail(&subject.0, split);
                } else {
                    self.print_type(&subject.0);
                    self.print_with_clause_splitting_the_tail(traits, split);
                }
                self.out.push(' ');
                self.print_braced_items(body);
            }
            // `trait Name[ with A + B] { items }`.
            Node::Trait(name, generics, supertraits, body, labels) => {
                self.print_item_labels(labels);
                if labels.as_ref().is_some_and(|labels| labels.resource) {
                    self.out.push_str(RESOURCE_ATTRIBUTE);
                    self.end_attribute_line();
                }
                self.out.push_str("trait ");
                self.out.push_str(name.0);
                self.print_generic_parameters(generics.as_deref());
                self.print_with_clause(supertraits);
                self.out.push(' ');
                self.print_braced_items(body);
            }
            // `[derive(A, B)]` sits on its own line above the item it annotates.
            Node::Derive(names, derived) => {
                self.out.push_str("[derive(");
                let names: Vec<&str> = names.iter().map(|(name, _)| *name).collect();
                self.out.push_str(&names.join(", "));
                self.out.push_str(")]");
                self.end_attribute_line();
                self.print_item(derived);
            }
            // `[service]` / `[service(Client, client = H)]` / `[client_service]`
            // likewise sit above their struct, in the order they are written
            // (`[service]` first, `[client_service]` under it for a peer).
            Node::Service(attribute, item) => {
                if attribute.server_side {
                    self.out.push_str("[service");
                    let arguments: Vec<String> = attribute
                        .client_name
                        .map(str::to_string)
                        .into_iter()
                        // A120 S5's marker, after the client's name (the
                        // positional argument leads or is absent) and before
                        // the one named argument.
                        .chain(attribute.http.then(|| "http".to_string()))
                        .chain(
                            attribute
                                .handler_name
                                .map(|handler| format!("client = {handler}")),
                        )
                        .collect();
                    if !arguments.is_empty() {
                        self.out.push('(');
                        self.out.push_str(&arguments.join(", "));
                        self.out.push(')');
                    }
                    self.out.push(']');
                    self.end_attribute_line();
                }
                if attribute.client_side {
                    self.out.push_str("[client_service]");
                    self.end_attribute_line();
                }
                self.print_item(item);
            }
            Node::Export(scope, exported, labels) => {
                self.print_import_labels(labels);
                self.print_exported_item(scope.as_deref(), exported);
            }
            // G24's `const fun` — a DECLARATION under a marker, printed the way
            // `export` above prints one (N89). The expression printer's own
            // `const` arm handles `const <expr>` and `const let`, and it prints
            // its inner node as an OPERAND: a `fun` declaration is not one, so
            // it fell to that printer's `_ => self.bailed = true` and the whole
            // FILE came back unformatted while `--check` called it clean. No
            // estate file writes the form, which is why nothing noticed —
            // `formatter_never_silently_bails` asserts the bail set over the
            // tree, and the tree had no exhibit.
            //
            // B487: a `const` declaration carries the label prefix, which the
            // keyword follows as `export` does — `[deprecated(..)]` ⏎ `const
            // fun f()` — so the declaration prints its own attribute lines and
            // the keyword goes on its signature. A labelled `const let` takes
            // this arm too; an unlabelled one stays the expression printer's.
            Node::Const(inner)
                if matches!(inner.0, Node::Func(_))
                    || matches!(inner.0, Node::Let(.., Some(_))) =>
            {
                let _ =
                    self.print_item_under_keyword("const ", |printer| printer.print_item(inner));
            }
            // `export *;` — the module-wide marker. It carries no inner item, so
            // `needs_semicolon` leaves it out of its exclusion list and the
            // statement printer supplies the `;`.
            Node::ExportAll => self.out.push_str("export *"),
            // B415: `[platform(..)] mod self` — the host of the file's own
            // attributes (F27 R1's platform), on one line; its `;` is the
            // statement loop's.
            Node::ModulePlatform(patterns) => {
                if !patterns.is_empty() {
                    self.print_platform_attribute(patterns);
                    self.out.push(' ');
                }
                self.out.push_str("mod self");
            }
            // `mod name { items }`.
            Node::Module(name, body) => {
                self.out.push_str("mod ");
                self.out.push_str(name);
                self.out.push(' ');
                self.print_braced_items(body);
            }
            // `macro fun name(..) { .. }` — a macro definition. The `macro`
            // keyword then the ordinary function form.
            // Its attributes, if any, print above it with the keyword on the
            // signature line, as `export`'s do.
            // An async macro is written `async macro fun` (B524: Q8's table,
            // `async` before `external`|`macro`), so the keyword goes in
            // after the `async` the function printed.
            Node::MacroFun(func) => {
                let at =
                    self.print_item_under_keyword("macro ", |printer| printer.print_func(func));
                if func.is_async && self.out[at..].starts_with("macro async ") {
                    self.out
                        .replace_range(at..at + "macro async ".len(), "async macro ");
                }
            }
            // `[name(args)?] <item>` — a user macro attribute, on its own line
            // above the struct/enum/function it annotates (like `[derive(..)]`).
            // The optional arguments are SYNTAX — reprinted verbatim from source.
            Node::MacroAttribute(name, _name_span, argument_spans, annotated) => {
                self.out.push('[');
                self.out.push_str(name);
                if !argument_spans.is_empty() {
                    self.out.push('(');
                    self.print_argument_spans(argument_spans);
                    self.out.push(')');
                }
                self.out.push(']');
                self.end_attribute_line();
                self.print_item(annotated);
            }
            // Anything else is an expression appearing as a statement.
            _ => self.print_expr(item),
        }
    }

    /// Prints an import/use path: `a::b::{ c, d }`. When `sort`, a brace set's
    /// branches print in canonical order (`{ c, d }`) — used for top-level
    /// imports; block-scoped imports pass `false` to print them as written.
    /// Prints one import/use statement, re-printing it in split form when its
    /// own line overflows the budget. Both import paths go through here — `fmt`'s
    /// output and Organize Imports — because [`Self::organize_run`] depends on
    /// producing byte-for-byte what `fmt` would; if only one of them split, the
    /// editor action and the formatter would rewrite each other forever.
    ///
    /// The caller has already emitted this line's indentation, so the rollback
    /// keeps it and reprints only the statement.
    fn print_import_statement(&mut self, node: &Node<'src>) {
        let statement_start = self.out.len();
        self.print_import_like(node);
        if self.over_line_budget(statement_start) {
            self.out.truncate(statement_start);
            self.split = Split::Statement;
            self.print_import_like(node);
        }
    }

    fn print_import_branch(&mut self, branch: &ImportBranch<'src>, sort: bool) {
        // Take the pending split here, as `print_expr` does. A path FORWARDS it
        // to the child it leads to — `std::rpc::{…}` breaks at the set, not at
        // the `::` — and the set is what consumes it.
        let split = std::mem::take(&mut self.split);
        match branch {
            // B318: `#` is KEPT as written, on both the fmt and the organize
            // paths. It is a fact about the author's intent rather than a
            // formatting decision, and stripping it would silently re-arm the
            // plain-reach warning.
            ImportBranch::Reach(_, inner) => {
                self.out.push('#');
                self.split = split;
                self.print_import_branch(inner, sort);
            }
            ImportBranch::Path(name, _, tail) => {
                self.out.push_str(name);
                match tail {
                    ImportTail::Leaf => {}
                    ImportTail::Continue(child) => {
                        self.out.push_str("::");
                        self.split = split;
                        self.print_import_branch(self.lone_selector_of(child), sort);
                    }
                    // `import a::b as b;` renames `b` to `b` — it binds
                    // exactly what the plain import binds, so the plain import
                    // is the canonical spelling and the alias is dropped
                    // (E145). `as c` binds a name the module does not otherwise
                    // have and is a program, not a spelling: untouched.
                    ImportTail::Alias(alias, _) if alias == name => {}
                    ImportTail::Alias(alias, _) => {
                        self.out.push_str(" as ");
                        self.out.push_str(alias);
                    }
                }
            }
            // B318 S3. The subject reprints VERBATIM: the selector's type is
            // the one place `vilan fmt` does not canonicalize spacing, because
            // the token safety net keys on the same text and re-lexing a
            // canonical print here would be a second type renderer to hold in
            // step with the first.
            ImportBranch::Selector(selector) => {
                self.out.push_str("(impl ");
                self.out.push_str(&canonical_selector_subject(selector));
                if let Some(trait_text) = &selector.trait_text {
                    self.out.push_str(" with ");
                    self.out.push_str(trait_text);
                }
                self.out.push(')');
                let mut members: Vec<&'src str> =
                    selector.members.iter().map(|(name, _)| *name).collect();
                if sort {
                    members.sort_unstable();
                }
                match members.as_slice() {
                    [] => {}
                    // One member collapses to the unbraced spelling, exactly as
                    // a one-member path set does (kolt.local 005).
                    [single] => {
                        self.out.push_str("::");
                        self.out.push_str(single);
                    }
                    many => {
                        self.out.push_str("::{ ");
                        self.out.push_str(&many.join(", "));
                        self.out.push_str(" }");
                    }
                }
            }
            ImportBranch::Set(branches) => {
                let mut order: Vec<&ImportBranch<'src>> = branches.iter().collect();
                if sort {
                    order.sort_by_cached_key(|branch| branch_key(&branch_from_ast(branch)));
                }
                let member_spans: Vec<Span> = order
                    .iter()
                    .filter_map(|child| Self::branch_span(child))
                    .collect();
                let inside_comment = self
                    .import_set_extent(&member_spans)
                    .is_some_and(|extent| self.comment_outside_elements(extent, &member_spans));
                // A one-member set has a canonical unbraced spelling — `a::{ b }`
                // IS `a::b` — so the braces collapse (kolt.local 005), recursively
                // (`a::{ b::{ c } }` reaches `a::b::c`). Two exceptions keep the
                // braces: `self`, which re-binds the namespace it sits in and only
                // means that inside braces (`Option::{ self }` publishes
                // `Option`), and a comment inside them, which is anchored to the
                // set's split form. `emit_branch_tokens` mirrors this collapse so
                // the safety net reduces both spellings to the same tokens.
                // A lone selector collapses one level up, where the `::` that
                // leads to it is printed ([`Self::lone_selector_of`]): it has an
                // unbraced spelling only after a module path (A181), so a set
                // reaching here still holding one is a statement's head, which
                // keeps its braces.
                if let [only] = order.as_slice()
                    && !inside_comment
                    && !matches!(only, ImportBranch::Path("self", ..))
                    && !matches!(only, ImportBranch::Selector(_))
                {
                    self.split = split;
                    self.print_import_branch(only, sort);
                    return;
                }
                if !order.is_empty() && (split != Split::Off || inside_comment) {
                    let open = self
                        .import_set_extent(&member_spans)
                        .map_or(0, |extent| extent.into_range().start);
                    self.print_split_import_set(&order, sort, open);
                } else {
                    self.out.push_str("{ ");
                    for (index, child) in order.iter().enumerate() {
                        if index > 0 {
                            self.out.push_str(", ");
                        }
                        self.print_import_branch(child, sort);
                    }
                    self.out.push_str(" }");
                }
            }
        }
    }

    /// A181: what a `::` continuation prints — the selector itself when the
    /// continuation is a one-member set holding a lone selector (`a::{ (impl
    /// T) }` IS `a::(impl T)`, the one-selector spelling, as `a::{ b }` is
    /// `a::b`), else the continuation as it is. A comment inside the braces
    /// keeps them, as it does for any one-member set: it is anchored to the
    /// split form. [`selector_continuation`] is the token side's twin.
    fn lone_selector_of<'branch>(
        &self,
        child: &'branch ImportBranch<'src>,
    ) -> &'branch ImportBranch<'src> {
        let ImportBranch::Set(branches) = child else {
            return child;
        };
        let [only @ ImportBranch::Selector(selector)] = branches.as_slice() else {
            return child;
        };
        let inside_comment = self
            .import_set_extent(&[selector.span])
            .is_some_and(|extent| self.comment_outside_elements(extent, &[selector.span]));
        match inside_comment {
            true => child,
            false => only,
        }
    }

    /// The source extent of a brace set, from its `{` to its last member's end.
    /// An `ImportBranch::Set` carries no span of its own, so it is recovered from
    /// the source: the `{` that opens it is the last one before the first member
    /// and after the statement boundary — the search stops at the previous `;` so
    /// a `{` inside an earlier comment cannot be mistaken for it.
    fn import_set_extent(&self, members: &[Span]) -> Option<Span> {
        let first = members.first()?.into_range().start;
        let last = members.last()?.into_range().end;
        let statement_start = self.source[..first].rfind(';').map_or(0, |at| at + 1);
        let open = self.source[statement_start..first].rfind('{')? + statement_start;
        Some(Span::from(open..last))
    }

    /// The source span of an import branch's head name, when it has one — the
    /// anchor a comment written before that member attaches to.
    fn branch_span(branch: &ImportBranch<'src>) -> Option<Span> {
        match branch {
            ImportBranch::Path(_, span, _) => Some(*span),
            // The marker is the head of what it marks, so a comment before a
            // marked member anchors on the `#`.
            ImportBranch::Reach(marker, _) => Some(*marker),
            // A selector's head is its `(`, and its whole element span is what
            // a comment before it attaches to.
            ImportBranch::Selector(selector) => Some(selector.span),
            ImportBranch::Set(_) => None,
        }
    }

    /// Prints a brace set in split form: one member per line, one indentation
    /// level in, with a trailing comma after every one, and `}` back at the
    /// opening line's indent where the `;` glues. The list literal's rule, on
    /// the one brace list that is not an expression — and the token-level import
    /// grammar allows the trailing comma, so a split run still sorts and
    /// organizes.
    ///
    /// Each member's line is measured in turn, so a nested set that is itself
    /// too wide breaks one level further in. No comment cursor rides along:
    /// comments inside an import run are attached by the run, never here.
    fn print_split_import_set(&mut self, order: &[&ImportBranch<'src>], sort: bool, open: usize) {
        self.out.push('{');
        self.indent += 1;
        let mut prev_end = open;
        for child in order {
            let member_start = self.out.len();
            if let Some(span) = Self::branch_span(child) {
                self.flush_element_comments(span.into_range().start, prev_end);
                prev_end = span.into_range().end;
            }
            self.line();
            let line_start = self.out.len();
            self.print_import_branch(child, sort);
            self.out.push(',');
            if self.over_line_budget(line_start) {
                self.out.truncate(member_start);
                self.line();
                self.split = Split::Tail;
                self.print_import_branch(child, sort);
                self.out.push(',');
            }
        }
        self.indent -= 1;
        self.line();
        self.out.push('}');
    }

    /// Prints a type expression: `i32`, `List<T>`, `HashMap<str, i32>`, `&mut T`.
    /// Bails (falling `format` back to the source) on any type form not yet handled.
    fn print_type(&mut self, node: &Node<'src>) {
        match node {
            Node::Accessor(name) => self.out.push_str(name),
            // `const N` — an impl subject's length binder (array-lengths.md §4).
            Node::LengthBinder((name, _)) => {
                self.out.push_str("const ");
                self.out.push_str(name);
            }
            // A length given as a generic argument (`zeros<4>()`, array-lengths.md
            // §4) — the one value a type position holds.
            Node::Number(whole, None, suffix) => {
                self.out.push_str(whole);
                if let Some(suffix) = suffix {
                    self.out.push_str(suffix);
                }
            }
            Node::AccessorWithGenerics(name, arguments) => {
                self.out.push_str(name);
                self.print_type_arguments(arguments);
            }
            // `style::Style`, `std::reactive::SignalCell<i32>` — a nominal type
            // reached through the modules that declare it (B172). The spine is
            // `StaticAccessor`s, the arguments (if any) sit on the last segment.
            Node::StaticAccessor(namespace, name, arguments) => {
                self.print_type(&namespace.0);
                self.out.push_str("::");
                self.out.push_str(name);
                if let Some(arguments) = arguments {
                    self.print_type_arguments(arguments);
                }
            }
            Node::Reference(mutable, inner) => {
                self.out.push('&');
                if *mutable {
                    self.out.push_str("mut ");
                }
                self.print_type(&inner.0);
            }
            // `auto T` / `auto` (B570): one space after the marker.
            Node::AutoType(written) => {
                self.out.push_str("auto");
                if let Some(written) = written.as_deref() {
                    self.out.push(' ');
                    self.print_type(&written.0);
                }
            }
            // `async |A| B` / `sync |A| B` — closure-type contract markers.
            Node::AsyncType(inner) => {
                self.out.push_str("async ");
                self.print_type(&inner.0);
            }
            Node::SyncType(inner) => {
                self.out.push_str("sync ");
                self.print_type(&inner.0);
            }
            // `dyn Source<i32>` — a trait object type. One space, exactly as
            // the source must have written it; the keyword is never elided,
            // because eliding it would change the type.
            Node::DynType(inner) => {
                self.out.push_str("dyn ");
                self.print_type(&inner.0);
            }
            // `|A, B| Ret` (or `||` for no parameters) — a closure type.
            Node::ClosureType(parameters, return_type) => {
                if parameters.0.is_empty() {
                    self.out.push_str("||");
                } else {
                    self.out.push('|');
                    for (index, (name, parameter_type)) in parameters.0.iter().enumerate() {
                        if index > 0 {
                            self.out.push_str(", ");
                        }
                        if let Some(name) = name {
                            self.out.push_str(name);
                            self.out.push_str(": ");
                        }
                        self.print_type(&parameter_type.0);
                    }
                    self.out.push('|');
                }
                if let Some(return_type) = return_type {
                    self.out.push(' ');
                    self.print_type(&return_type.0);
                }
            }
            // `type T[: A + B]` — a generic binder inside an impl subject pattern.
            // The ANONYMOUS binder canonicalises to the bare wildcard (B294):
            // `type _` and `_` are the same node, and `_` is the spelling the
            // parameter actually has — the one `Some(_)` and `let _` already
            // read as. A NAMED binder keeps its keyword; there the keyword is
            // the only thing saying "this introduces a name" in a position that
            // otherwise reads a type.
            Node::TypeBinder((name, _name_span), bounds, tuple_bound) => {
                if *name != ANONYMOUS_TYPE_BINDER {
                    self.out.push_str("type ");
                }
                self.out.push_str(name);
                self.print_bounds(bounds);
                // A122: the tuple-family bound, printed as a generic
                // parameter's is.
                if let Some(tuple_bound) = tuple_bound {
                    self.print_tuple_bound(tuple_bound);
                }
            }
            // B569: `x: f64` — a labelled slot of a tuple type, one space after
            // the `:` as a field's.
            Node::Labelled((label, _), inner) => {
                self.out.push_str(label);
                self.out.push_str(": ");
                self.print_type(&inner.0);
            }
            // `(A, B)` — a tuple type.
            Node::Tuple(elements) => {
                self.out.push('(');
                for (index, (element, _)) in elements.iter().enumerate() {
                    if index > 0 {
                        self.out.push_str(", ");
                    }
                    self.print_type(element);
                }
                self.out.push(')');
            }
            // `[T; n]` — a fixed-length array type (proposal/fixed-arrays.md): the
            // element type and a length. Nests as `[[T; m]; n]`. The length is a
            // number, a length parameter's name, or an impl subject's length
            // binder — `_` or `const N` (array-lengths.md §4), which parse as a
            // `TypeBinder` and print with the keyword the length position spells.
            Node::ArrayType(element, length) => {
                self.out.push('[');
                self.print_type(&element.0);
                self.out.push_str("; ");
                match &length.0 {
                    Node::Number(..) => self.print_expr(length),
                    _ => self.print_type(&length.0),
                }
                self.out.push(']');
            }
            // `(|| void) context turn_scope` / `T context (a, b)` — a type with the
            // ambient contexts its value demands (`proposal/ambient-owner.md`). One
            // name may be written bare or parenthesized and both reprint as
            // written: the parser records only the names, so the source decides.
            Node::TypeWithContexts(inner, contexts) => {
                self.print_type(&inner.0);
                self.out.push_str(" context ");
                let parenthesized = contexts.len() > 1
                    || contexts.first().is_some_and(|(_, span)| {
                        self.source
                            .get(inner.1.into_range().end..span.into_range().start)
                            .is_some_and(|between| between.contains('('))
                    });
                if parenthesized {
                    self.out.push('(');
                }
                for (index, (name, _)) in contexts.iter().enumerate() {
                    if index > 0 {
                        self.out.push_str(", ");
                    }
                    self.out.push_str(name);
                }
                if parenthesized {
                    self.out.push(')');
                }
            }
            // `(U in T: SignalCell<U>)` — a mapped tuple type: `template` applied to
            // each element of the tuple `source`, with `binder` naming the element
            // type. The parentheses are the form's own, not a group around it.
            Node::MappedType {
                binder,
                source,
                template,
                ..
            } => {
                self.out.push('(');
                self.out.push_str(binder);
                self.out.push_str(" in ");
                self.print_type(&source.0);
                self.out.push_str(": ");
                self.print_type(&template.0);
                self.out.push(')');
            }
            // No span to offer: `print_type` takes a bare node, and every
            // caller that has one is a type POSITION rather than the construct
            // a reader would go and look at. The file is still named.
            _ => self.decline(None),
        }
    }

    /// [`Self::print_type`] with a [`Split`] carried to the type's TAIL generic
    /// argument list — the one an over-wide `impl` header breaks (E217).
    ///
    /// Only the forms an `impl` subject or a trait bound can take are walked,
    /// and only through their tail: a nominal type's own argument list, and a
    /// binder's LAST bound (`impl type S: Base + DeltaSource<…>`). Every other
    /// type form has no list of its own to break and prints as it always did.
    ///
    /// The split is threaded rather than read from `self.split` so that
    /// [`Self::print_type`] — reached from parameter types, return types and a
    /// dozen other positions — keeps exactly the output it has.
    fn print_type_splitting_the_tail(&mut self, node: &Node<'src>, split: Split) {
        if split == Split::Off {
            self.print_type(node);
            return;
        }
        match node {
            Node::AccessorWithGenerics(name, arguments) if !arguments.0.is_empty() => {
                self.out.push_str(name);
                self.print_split_type_arguments(arguments);
            }
            Node::StaticAccessor(namespace, name, Some(arguments)) if !arguments.0.is_empty() => {
                self.print_type(&namespace.0);
                self.out.push_str("::");
                self.out.push_str(name);
                self.print_split_type_arguments(arguments);
            }
            Node::TypeBinder((name, _name_span), bounds, None) if !bounds.is_empty() => {
                if *name != ANONYMOUS_TYPE_BINDER {
                    self.out.push_str("type ");
                }
                self.out.push_str(name);
                self.out.push_str(": ");
                self.print_bounds_splitting_the_tail(bounds, split);
            }
            // An empty list never breaks — `<⏎>` buys a line and no clarity —
            // and a form with no argument list has nothing to break, so the
            // header simply stays long. The same answer the empty parameter
            // list gives.
            _ => self.print_type(node),
        }
    }

    /// The bounds of a binder, with `split` carried to the LAST one — the only
    /// one whose argument list ends the header's line.
    fn print_bounds_splitting_the_tail(&mut self, bounds: &[Spanned<Node<'src>>], split: Split) {
        for (index, (bound, _)) in bounds.iter().enumerate() {
            if index > 0 {
                self.out.push_str(" + ");
            }
            if index + 1 == bounds.len() {
                self.print_type_splitting_the_tail(bound, split);
            } else {
                self.print_type(bound);
            }
        }
    }

    /// The split form of a generic argument list: `<` closes the header's line,
    /// every argument takes its own line one level in with a trailing comma —
    /// the last included, so adding an argument is a one-line diff — and `>`
    /// returns to the header's indent. `fun`'s parameter list, exactly.
    ///
    /// No line is re-measured here: a generic argument is a type, and a type
    /// has no layout of its own, so an argument too wide for its line has
    /// nowhere to break and simply stays wide.
    fn print_split_type_arguments(&mut self, arguments: &GenericArguments<'src>) {
        self.out.push('<');
        self.indent += 1;
        for (argument, _) in &arguments.0 {
            self.line();
            self.print_type(argument);
            self.out.push(',');
        }
        self.indent -= 1;
        self.line();
        self.out.push('>');
    }

    /// Prints a `<A, B>` generic-argument list on a nominal type.
    fn print_type_arguments(&mut self, arguments: &GenericArguments<'src>) {
        self.out.push('<');
        for (index, (argument, _)) in arguments.0.iter().enumerate() {
            if index > 0 {
                self.out.push_str(", ");
            }
            self.print_type(argument);
        }
        self.out.push('>');
    }

    /// Prints a `: A + B` trait-bound list, or nothing when `bounds` is empty.
    fn print_bounds(&mut self, bounds: &[Spanned<Node<'src>>]) {
        if bounds.is_empty() {
            return;
        }
        self.out.push_str(": ");
        for (index, (bound, _)) in bounds.iter().enumerate() {
            if index > 0 {
                self.out.push_str(" + ");
            }
            self.print_type(bound);
        }
    }

    /// [`Self::print_with_clause`] with a [`Split`] carried to the clause's LAST
    /// trait — the one whose argument list ends an `impl` header's line (E217).
    fn print_with_clause_splitting_the_tail(
        &mut self,
        traits: &[Spanned<Node<'src>>],
        split: Split,
    ) {
        if traits.is_empty() {
            return;
        }
        self.out.push_str(" with ");
        self.print_bounds_splitting_the_tail(traits, split);
    }

    /// Prints a `with A + B` clause (the traits of an `impl`/`trait`), or nothing
    /// when there are none.
    fn print_with_clause(&mut self, traits: &[Spanned<Node<'src>>]) {
        if traits.is_empty() {
            return;
        }
        self.out.push_str(" with ");
        for (index, (trait_, _)) in traits.iter().enumerate() {
            if index > 0 {
                self.out.push_str(" + ");
            }
            self.print_type(trait_);
        }
    }

    /// Prints the `<T, U: Bound = Default>` parameter list of a generic item, or
    /// nothing when there are none.
    fn print_generic_parameters(&mut self, parameters: Option<&GenericParameters<'src>>) {
        let Some((parameters, _)) = parameters else {
            return;
        };
        self.out.push('<');
        for (index, parameter) in parameters.iter().enumerate() {
            if index > 0 {
                self.out.push_str(", ");
            }
            if parameter.is_type {
                self.out.push_str("type ");
            }
            if parameter.is_const {
                self.out.push_str("const ");
            }
            self.out.push_str(parameter.name);
            self.print_bounds(&parameter.bounds);
            // `T: (2..)` / `(..10)` / `(..: Display)` — a tuple-arity bound, which
            // REPLACES the trait-bound list rather than joining it, so exactly one
            // of the two prints. Omitted endpoints stay omitted: `(2..)` is not
            // `(2..0)`. This was dropped entirely, which cost `reactive.vl` its
            // `combine<T: (2..)>` and, through the safety net, its whole file.
            if let Some(tuple_bound) = &parameter.tuple_bound {
                self.print_tuple_bound(tuple_bound);
            }
            if let Some(default) = &parameter.default {
                self.out.push_str(" = ");
                self.print_type(&default.0);
            }
        }
        self.out.push('>');
    }

    /// Prints a `{ items }` block of declarations (an `impl`/`trait`/`mod` body),
    /// each item on its own line, preserving interior comments and blank lines.
    fn print_braced_items(&mut self, body: &Spanned<NodeList<'src>>) {
        let range = body.1.into_range();
        if body.0.is_empty() && !self.has_comment_in(range.start, range.end) {
            self.out.push_str("{}");
            return;
        }
        self.out.push('{');
        self.indent += 1;
        let prev_end = self.print_items(&body.0, range.start + 1, false);
        self.flush_comments_before(range.end, prev_end);
        self.indent -= 1;
        self.line();
        self.out.push('}');
    }

    /// Prints a function declaration: its
    /// `[deprecated]`/`[internal]`/`[extern]`/`[must_use]`/`[rpc]` attributes
    /// (if any) each on their own line, then
    /// `[async ][external ]fun name[<…>](…)[: T][ borrows p]` followed by the
    /// body block, or a `;` for a signature with no body.
    ///
    /// The attribute prefix is ORDERED (`grammar.md` §"Structs and enums", the
    /// `function` production), and `[deprecated("use …")]` leads it — so it is
    /// printed first. The steer is the lexer's raw string text, re-emitted
    /// between quotes exactly as `[extern(..)]`'s symbols are.
    /// The labels an item carries about itself (E221), each on its own line
    /// above it — the shape `print_func` gives a function's. PRINTED, never
    /// skipped: an attribute with no printer arm makes the token net decline
    /// every file carrying one.
    /// A field's `[reactive(..)]` (A142 S7), arguments in their one order —
    /// `coarse` first — and a trailing space before what follows on the line.
    fn print_reactivity(&mut self, reactivity: crate::node::Reactivity<'src>) {
        self.out.push_str("[reactive(");
        if reactivity.coarse {
            self.out.push_str("coarse");
        }
        if let Some(name) = reactivity.name {
            if reactivity.coarse {
                self.out.push_str(", ");
            }
            self.out.push_str("name = \"");
            self.out.push_str(name);
            self.out.push('"');
        }
        self.out.push_str(")] ");
    }

    fn print_item_labels(&mut self, labels: &ItemLabels<'src>) {
        let Some(labels) = labels else {
            return;
        };
        // B382: the ordered prefix a function's is — `[deprecated]` leads.
        if let Some(steer) = labels.deprecated {
            self.out.push_str("[deprecated(\"");
            self.out.push_str(steer);
            self.out.push_str("\")]");
            self.end_attribute_line();
        }
        if let Some(reason) = labels.internal {
            self.out.push_str("[internal(\"");
            self.out.push_str(reason);
            self.out.push_str("\")]");
            self.end_attribute_line();
        }
        // E227: the hint's argument is a type, printed as every type is.
        for hint in &labels.hint {
            self.out.push_str("[hint(");
            self.print_type(&hint.0.0);
            self.out.push_str(")]");
            self.end_attribute_line();
        }
        if !labels.platform.is_empty() {
            self.print_platform_attribute(&labels.platform);
            self.end_attribute_line();
        }
    }

    /// B382: a re-export's `[deprecated("…")]` (carried by the `export`), on
    /// the statement's own line — a re-export is one line, and the attribute is
    /// about the NAME it publishes.
    fn print_import_labels(&mut self, labels: &ItemLabels<'src>) {
        if let Some(steer) = labels.as_ref().and_then(|labels| labels.deprecated) {
            self.out.push_str("[deprecated(\"");
            self.out.push_str(steer);
            self.out.push_str("\")] ");
        }
    }

    /// `: (lo..hi: element)` — a tuple-arity bound, on a generic parameter or
    /// (A122) an impl subject's binder. Omitted endpoints stay omitted:
    /// `(2..)` is not `(2..0)`.
    fn print_tuple_bound(&mut self, tuple_bound: &crate::node::TupleBound<'src>) {
        self.out.push_str(": (");
        if let Some(lo) = tuple_bound.lo {
            self.out.push_str(&lo.to_string());
        }
        self.out.push_str("..");
        if let Some(hi) = tuple_bound.hi {
            self.out.push_str(&hi.to_string());
        }
        if let Some(element) = &tuple_bound.element {
            self.out.push_str(": ");
            self.print_type(&element.0);
        }
        self.out.push(')');
    }

    /// `[platform("a", "b")]`, the patterns as written — a function's fence, an
    /// item's label and a file's platform (F27 R1) all print through here.
    fn print_platform_attribute(&mut self, patterns: &[Spanned<&'src str>]) {
        let patterns = patterns
            .iter()
            .map(|(pattern, _)| format!("\"{pattern}\""))
            .collect::<Vec<_>>()
            .join(", ");
        self.out.push_str(&format!("[platform({patterns})]"));
    }

    fn print_func(&mut self, func: &Func<'src>) {
        if let Some(steer) = func.deprecated {
            self.out.push_str("[deprecated(\"");
            self.out.push_str(steer);
            self.out.push_str("\")]");
            self.end_attribute_line();
        }
        if let Some(reason) = func.internal {
            self.out.push_str("[internal(\"");
            self.out.push_str(reason);
            self.out.push_str("\")]");
            self.end_attribute_line();
        }
        if let Some(binding) = &func.extern_binding {
            self.print_extern_attribute(binding, func.extern_retains);
            self.end_attribute_line();
        }
        if func.must_use {
            self.out.push_str("[must_use]");
            self.end_attribute_line();
        }
        if func.track_caller {
            self.out.push_str("[track_caller]");
            self.end_attribute_line();
        }
        if func.rpc {
            self.out.push_str("[rpc]");
            self.end_attribute_line();
        }
        if func.trait_only {
            self.out.push_str("[trait_only]");
            self.end_attribute_line();
        }
        if !func.platform_fence.is_empty() {
            self.print_platform_attribute(&func.platform_fence);
            self.end_attribute_line();
        }
        if func.element {
            self.out.push_str("[element]");
            self.end_attribute_line();
        }
        if func.field_syntax {
            self.out.push_str("[field_syntax]");
            self.end_attribute_line();
        }
        if func.is_async {
            self.out.push_str("async ");
        }
        if func.external {
            self.out.push_str("external ");
        }
        self.out.push_str("fun ");
        self.out.push_str(func.name.0);
        self.print_generic_parameters(func.generic_parameters.as_ref());
        self.print_parameters(&func.parameters);
        if let Some(return_type) = &func.return_type {
            self.out.push_str(": ");
            self.print_type(&return_type.0);
        }
        // B242's clause has ONE canonical position: last, after `borrows`
        // (E146 rule 3). The grammar admits two — the type grammar's own
        // `context` suffix (§3.9) puts it right after the return type and the
        // declaration peels it back off, and the declaration's own clause puts
        // it after `borrows` — and until this rule the printer reprinted
        // whichever was written, because `format` bails on a token REORDERING
        // and a canonical position would have left every such file untouched.
        // `canonicalize_declaration_clauses` folds that one reordering into the
        // safety net, the way the import order and the style-chain order are
        // folded in, so the printer can have an answer.
        if let Some(borrows) = func.borrows {
            self.out.push_str(" borrows ");
            self.out.push_str(borrows);
        }
        self.print_context_clause(func);
        match &func.body {
            Some(body) => {
                self.out.push(' ');
                self.print_block(body);
            }
            None => self.out.push(';'),
        }
    }

    /// Prints a `[extern(..)]` host-binding attribute in its canonical form.
    fn print_extern_attribute(&mut self, binding: &ExternBinding<'src>, retains: bool) {
        self.out.push_str("[extern(");
        match binding {
            ExternBinding::Function {
                module: None,
                symbol,
            } => {
                self.out.push('"');
                self.out.push_str(symbol);
                self.out.push('"');
            }
            ExternBinding::Function {
                module: Some(module),
                symbol,
            } => {
                self.out.push('"');
                self.out.push_str(module);
                self.out.push_str("\", \"");
                self.out.push_str(symbol);
                self.out.push('"');
            }
            // B654's host expression: reprinted VERBATIM, as a triple-quoted
            // literal always is (its whitespace is the layout rule's).
            ExternBinding::Code { text } => {
                self.out.push_str("\"\"\"");
                self.out.push_str(text);
                self.out.push_str("\"\"\"");
            }
            ExternBinding::Method { symbol: None } => self.out.push_str("method"),
            ExternBinding::Method {
                symbol: Some(symbol),
            } => {
                self.out.push_str("method, \"");
                self.out.push_str(symbol);
                self.out.push('"');
            }
            ExternBinding::New { module, symbol } => {
                self.out.push_str("new, ");
                if let Some(module) = module {
                    self.out.push('"');
                    self.out.push_str(module);
                    self.out.push_str("\", ");
                }
                self.out.push('"');
                self.out.push_str(symbol);
                self.out.push('"');
            }
            ExternBinding::Get { symbol } => {
                self.out.push_str("get, \"");
                self.out.push_str(symbol);
                self.out.push('"');
            }
            ExternBinding::Set { symbol } => {
                self.out.push_str("set, \"");
                self.out.push_str(symbol);
                self.out.push('"');
            }
        }
        // The retention flag reprints LAST, whatever position it was written in
        // — one canonical form for the round trip.
        if retains {
            self.out.push_str(", retains");
        }
        self.out.push_str(")]");
    }

    /// Prints a `(name: T, &mut self, …)` parameter list. The `&`/`&mut`/`own`
    /// convention prefix is reprinted only when it came from a prefix rather than
    /// the parameter's reference type (which already carries it).
    /// Prints a `fun`'s parameter list, breaking it one parameter per line when
    /// the signature's own line is over the budget (`proposal/signature-layout.md`).
    /// Reached only from [`Self::print_func`] — a closure's parameters go through
    /// [`Self::print_closure_parameters`] and are never broken, being an
    /// expression's own punctuation.
    ///
    /// What follows the `)` — the return type, a `borrows` clause, the body's
    /// `{` or a bodyless `;` — glues to the closing line, exactly as it does
    /// inline; none of it is a list entry.
    fn print_parameters(&mut self, parameters: &Spanned<Vec<crate::node::Parameter<'src>>>) {
        let (parameters, list_span) = (&parameters.0, parameters.1);
        let split = std::mem::take(&mut self.split);
        let parameter_spans: Vec<Span> =
            parameters.iter().map(|parameter| parameter.span).collect();
        if !parameters.is_empty()
            && (split != Split::Off || self.comment_outside_elements(list_span, &parameter_spans))
        {
            self.print_split_parameters(parameters, list_span.into_range().start);
            return;
        }
        self.out.push('(');
        self.print_parameters_inner(parameters);
        self.out.push(')');
    }

    /// ` context name` / ` context (a, b)` — a declaration's B242 clause, or
    /// nothing when it carries none.
    fn print_context_clause(&mut self, func: &crate::node::Func<'src>) {
        let Some((names, _)) = &func.contexts else {
            return;
        };
        self.out.push_str(" context ");
        if let [(single, _)] = names.as_slice() {
            self.out.push_str(single);
            return;
        }
        self.out.push('(');
        for (index, (name, _)) in names.iter().enumerate() {
            if index > 0 {
                self.out.push_str(", ");
            }
            self.out.push_str(name);
        }
        self.out.push(')');
    }

    /// The split form: `(` closes the signature's line, every parameter takes its
    /// own line one level in with a trailing comma — the last included, so adding
    /// a parameter is a one-line diff — and `)` returns to the declaration's
    /// indent.
    ///
    /// No line is re-measured here. A parameter is `name: Type` and a type has no
    /// layout of its own, so a parameter too wide for its line has nowhere to
    /// break and simply stays wide — unlike a list element or a struct field,
    /// either of which may be a chain.
    fn print_split_parameters(&mut self, parameters: &[crate::node::Parameter<'src>], open: usize) {
        self.out.push('(');
        self.indent += 1;
        let mut prev_end = open;
        for parameter in parameters {
            self.flush_element_comments(parameter.span.into_range().start, prev_end);
            prev_end = parameter.span.into_range().end;
            self.line();
            self.print_parameters_inner(std::slice::from_ref(parameter));
            self.out.push(',');
        }
        self.indent -= 1;
        self.line();
        self.out.push(')');
    }

    /// Prints the comma-separated parameters themselves, without the surrounding
    /// delimiters (shared by function `(…)` and closure `|…|` lists).
    fn print_parameters_inner(&mut self, parameters: &[crate::node::Parameter<'src>]) {
        for (index, parameter) in parameters.iter().enumerate() {
            let (binder, parameter_type) = (&parameter.pattern, &parameter.declared_type);
            if index > 0 {
                self.out.push_str(", ");
            }
            // `lazy` is the outermost prefix: it says what the CALL SITE does
            // with the argument, ahead of how the callee receives it
            // (lazy.md §1). Exclusive with every prefix below it by the
            // grammar, so writing it here cannot double up.
            if parameter.lazy {
                self.out.push_str("lazy ");
            }
            // `mut` (binder mutability) and the conventions are exclusive by
            // the grammar, so at most one prefix prints.
            if parameter.mutable {
                self.out.push_str("mut ");
            }
            // A view prefix the TYPE already says is dropped (`&x: &i32` is
            // `x: &i32`, the convention inferred from the type, §6.3) — and
            // the net folds the same drop ([`drop_redundant_view_prefixes`]).
            // One the type does NOT say is kept: the prefix wins over the
            // type, so dropping `&` from `&x: &mut i32` would change the
            // convention (B507).
            let type_view = match parameter_type.as_deref().map(|spanned| &spanned.0) {
                Some(Node::Reference(mutable, _)) => Some(*mutable),
                _ => None,
            };
            match parameter.convention {
                Convention::Own => self.out.push_str("own "),
                Convention::Ref if type_view != Some(false) => self.out.push('&'),
                Convention::RefMut if type_view != Some(true) => self.out.push_str("&mut "),
                _ => {}
            }
            // `...items` — the spread marker binds to the binder, after any
            // prefix (variadic-generics.md §S). Refused alongside a convention,
            // so only `mut` can precede it.
            if parameter.spread {
                self.out.push_str("...");
            }
            self.print_binder(binder);
            if let Some(parameter_type) = parameter_type {
                self.out.push_str(": ");
                self.print_type(&parameter_type.0);
            }
        }
    }

    /// Prints a braced statement block `{ … }` — the body of a function, loop,
    /// `if`, or a block expression. An empty block (no statements, no tail, no
    /// interior comment) stays inline as `{}`.
    fn print_block(&mut self, block: &Spanned<(NodeList<'src>, Box<Spanned<Node<'src>>>)>) {
        let range = block.1.into_range();
        let (statements, tail) = &block.0;
        let empty = statements.is_empty() && matches!(tail.0, Node::Void);
        if empty && !self.has_comment_in(range.start, range.end) {
            self.out.push_str("{}");
            return;
        }
        self.out.push('{');
        self.indent += 1;
        let mut prev_end = self.print_items(statements, range.start + 1, false);
        if !matches!(tail.0, Node::Void) {
            let tail_range = tail.1.into_range();
            let after_comments = self.flush_comments_before(tail_range.start, prev_end);
            if self.has_blank_between(after_comments, tail_range.start) {
                self.blank_line();
            }
            self.line();
            // E353: the tail is a statement position, so the directive reaches
            // it as it reaches the statements above it.
            if let Some(directive) = self.skip_directive_above(tail_range.start) {
                let end =
                    self.print_skipped_node(directive, tail_range.start, tail_range.end, false);
                self.flush_trailing_comment(end);
                prev_end = end;
            } else {
                // A block's tail expression is a statement position too (it is the
                // block's value), so it takes the same width rule.
                let statement_start = self.out.len();
                let comment_cursor = self.cursor;
                let enclosing_head = self.head_start.take();
                self.print_expr(tail);
                if self.begin_split_reprint(statement_start, comment_cursor) {
                    // E337: the tail has no terminator, but a postfix that ends it
                    // is followed by columns the call under it must count.
                    let enclosing = (self.terminator_end, self.terminator_columns);
                    self.terminator_end = Some(tail_range.end);
                    self.terminator_columns = 0;
                    self.print_expr(tail);
                    (self.terminator_end, self.terminator_columns) = enclosing;
                    self.split = Split::Off;
                }
                self.head_start = enclosing_head;
                self.flush_trailing_comment(tail_range.end);
                prev_end = tail_range.end;
            }
        }
        self.flush_comments_before(range.end, prev_end);
        self.indent -= 1;
        self.line();
        self.out.push('}');
    }

    /// Whether the next non-trivia character at or after `from` in the source is a
    /// comma — used to preserve a match arm's optional separator comma (which the
    /// AST drops) so either corpus style round-trips.
    fn source_has_comma_at(&self, from: usize) -> bool {
        let bytes = self.source.as_bytes();
        let mut index = from;
        while index < bytes.len() {
            match bytes[index] {
                b' ' | b'\t' | b'\n' | b'\r' => index += 1,
                b'/' if bytes.get(index + 1) == Some(&b'/') => {
                    while index < bytes.len() && bytes[index] != b'\n' {
                        index += 1;
                    }
                }
                b',' => return true,
                _ => return false,
            }
        }
        false
    }

    /// Whether any extracted comment falls within `[from, to)` — used to decide
    /// whether an otherwise-empty block must expand to carry its comments.
    fn has_comment_in(&self, from: usize, to: usize) -> bool {
        self.comments.iter().any(|(span, _)| {
            let range = span.into_range();
            range.start >= from && range.start < to
        })
    }

    /// The binding precedence of a binary operator (higher binds tighter), used to
    /// decide where operands need parentheses.
    fn binary_precedence(operator: BinaryOp) -> u8 {
        match operator {
            BinaryOp::Or => 0,
            BinaryOp::And => 1,
            BinaryOp::Eq
            | BinaryOp::NotEq
            | BinaryOp::Lt
            | BinaryOp::Gt
            | BinaryOp::LtEq
            | BinaryOp::GtEq => 3,
            // Vilan's source order (Rust-style): bitwise binds tighter than
            // comparison, looser than arithmetic. (JS's differs; the
            // transformer's own table handles emission.)
            BinaryOp::BitOr => 4,
            BinaryOp::BitXor => 5,
            BinaryOp::BitAnd => 6,
            BinaryOp::Shl | BinaryOp::Shr | BinaryOp::UShr => 7,
            BinaryOp::Add | BinaryOp::Sub => 8,
            BinaryOp::Mul | BinaryOp::Div | BinaryOp::Rem => 9,
        }
    }

    /// The precedence of an expression as an operand — `100` for atoms/postfix
    /// (never need wrapping), `0` for statement-like forms (always wrapped as an
    /// operand). Mirrors the parser's expression layering.
    fn expression_precedence(node: &Node<'src>) -> u8 {
        match node {
            Node::Binary(operator, _, _) => Self::binary_precedence(*operator),
            Node::Is(_, _) => 2,
            Node::Unary(_, _)
            | Node::Reference(_, _)
            | Node::Dereference(_)
            | Node::Await(_)
            | Node::Async(_) => 10,
            Node::Assign(_, _, _)
            | Node::Let(..)
            | Node::Closure(_)
            | Node::If(_)
            | Node::For(_, _)
            | Node::ForIn(_, _, _)
            | Node::Match(_, _)
            | Node::Jump(_)
            | Node::FuncReturn(_)
            | Node::Const(_) => 0,
            _ => 100,
        }
    }

    /// Prints `expr` as an operand, wrapping it in parentheses when its precedence
    /// is below `minimum` (so the reprint reparses to the same tree). An
    /// interpolated string is reprinted verbatim and never wrapped — it already
    /// carries its own parentheses in the expanded token stream.
    fn print_operand(&mut self, expr: &Spanned<Node<'src>>, minimum: u8) {
        if self.interpolated_source(expr).is_some() {
            self.print_expr(expr);
        } else if Self::expression_precedence(&expr.0) < minimum {
            self.out.push('(');
            self.print_expr(expr);
            self.out.push(')');
        } else {
            self.print_expr(expr);
        }
    }

    /// Prints the subject of a `.member` or `[index]` postfix. A `Lift` (an
    /// `a?.b` chain) greedily absorbs any following `.member` / `[index]` / call
    /// into its continuation, so as a postfix subject it must be parenthesized —
    /// `(a?.b).c`, not `a?.b.c` (which reparses with `.c` pulled inside the
    /// lift). Every other subject follows the ordinary operand rule (min 100): an
    /// atom / call / member / index needs no parens; a binary / `is` / prefix
    /// form gets its source parens back through precedence.
    fn print_postfix_subject(&mut self, subject: &Spanned<Node<'src>>) {
        if matches!(subject.0, Node::Lift(_, _)) {
            self.out.push('(');
            self.print_expr(subject);
            self.out.push(')');
        } else {
            self.print_operand(subject, 100);
        }
    }

    // --- Width-aware layout: chain and list splitting ------------------------
    //
    // The formatter's only width-driven decision, applied RECURSIVELY. A line is
    // printed inline first; if that rendering overflows [`LINE_BUDGET`] the
    // output rolls back and the same code re-prints with a [`Split`] permission
    // armed, which breaks the construct on that line — a postfix chain into one
    // `.name(…)` link per line, a list literal into one element per line.
    // Measuring the real rendering — rather than predicting its width — is what
    // keeps the rule honest: the two forms are the same print, and the choice
    // between them is purely the measured width.
    //
    // The recursion is the same measurement one level in. A split chain gives
    // each link its own continuation line, so each link's line is measured the
    // same way; over budget, the link rolls back and reprints with
    // [`Split::Tail`], which descends through the call's LAST argument until it
    // reaches something breakable — the builder idiom's nested tree
    // (`.child(<tree>)`) or its list (`footer_column("title", [<elements>])`).
    // A split list measures each element's line the same way. Any depth.
    //
    // A binary's operands are both entry points, and the LEFT wins: it prints
    // first, and if it broke, the operator and the right operand take a fresh
    // continuation line. The right operand is then measured on whatever line it
    // landed on — the statement's own when the left stayed inline
    // (`const (art_blob + style()` ⏎ `.raw(…)`), the continuation line when the
    // left broke — and rolls back into a split of its own if that line is over.
    //
    // A rendering that spans lines is measured by its FIRST line, because that
    // is the line the decision is about. A statement carrying a block-bodied
    // closure, a `match` or a block renders as `…prefix… || {` and then more
    // lines; the prefix is a line like any other and breaks like one, while the
    // construct's own body lines are its business and are measured where they
    // are printed. (This used to refuse to measure such a rendering at all,
    // which exempted the whole statement from the budget: a `std::web::ui` tree
    // ending in `.when(cond, || { … })` stayed inline at any width — one
    // hand-split example collapsed to 707 columns.)
    //
    // What still does not break: an EARLIER argument that is the over-budget
    // cause (R5 — last-argument layout is the universal builder convention;
    // breaking an earlier one needs argument-list layout design) and a `?.`
    // lift chain (it has no postfix spine).

    /// Whether the line printed from output offset `start` — which must be the
    /// first byte after that line's indentation — overflows the line budget.
    ///
    /// A rendering that spans several lines is judged by its first line: the
    /// measured width and the line it describes stay the same thing, which is
    /// the property that keeps the rule honest, and a construct that opens a
    /// line and continues below no longer immunizes everything printed before
    /// it on that line.
    fn over_line_budget(&self, start: usize) -> bool {
        let rendered = &self.out[start..];
        let first_line = rendered.split('\n').next().unwrap_or(rendered);
        self.indent * TAB_COLUMNS + display_width(first_line) > LINE_BUDGET
    }

    /// Whether the line the printer is on right now — everything emitted since
    /// the last newline, that line's own indentation included — overflows the
    /// budget. [`Self::over_line_budget`] is given the offset just past a line's
    /// indentation and adds the *current* level back; this one reads the
    /// indentation from the text instead, so it also measures a line the printer
    /// opened at another level (a binary's continuation line). Used only where a
    /// split is already armed, which is what guarantees the line is a single
    /// line: an arming site never measures a rendering that spans lines.
    fn current_line_over_budget(&self) -> bool {
        let line_start = self.out.rfind('\n').map_or(0, |newline| newline + 1);
        display_width(&self.out[line_start..]) > LINE_BUDGET
    }

    /// E329: the columns that still follow `expr` on the line it ends - the
    /// statement's `;` (one) when `expr` is the very expression the terminated
    /// statement being reprinted ends with (the printer pushes the `;` after
    /// it), plus the postfix an enclosing `!` / `?` / `.field` prints after it
    /// (E337) or the `}` of the hole it stands in (E338); else none.
    fn terminator_after(&self, expr: &Spanned<Node<'src>>) -> usize {
        if self.terminator_end == Some(expr.1.into_range().end) {
            self.terminator_columns
        } else {
            0
        }
    }

    /// E337: enters the subject of a postfix (`!`, `?`, `.field`) that ends the
    /// expression the `;` (or a hole's `}`) follows. A call subject gets the
    /// split permission the postfix was handed - the postfix is the value, and
    /// the call is as much of the line as it is in `let v = f(a, b, c);` - and
    /// the call's own measure counts the `suffix` columns the postfix prints
    /// after it, along with the terminator. Returns what to put back with
    /// [`Self::leave_postfix_subject`]; `None` when nothing was entered.
    fn enter_postfix_subject(
        &mut self,
        postfix: &Spanned<Node<'src>>,
        subject: &Spanned<Node<'src>>,
        split: Split,
        suffix: usize,
    ) -> Option<(Option<usize>, usize)> {
        let ends_the_value = self.terminator_end == Some(postfix.1.into_range().end);
        if split == Split::Off || !ends_the_value || !Self::postfixes_over_a_call(subject) {
            return None;
        }
        let saved = (self.terminator_end, self.terminator_columns);
        self.terminator_end = Some(subject.1.into_range().end);
        self.terminator_columns += suffix;
        self.split = split;
        Some(saved)
    }

    /// Whether `node` is a call, or `!` / `?` / `.field` applied to something
    /// that is (`f(..)!.field`): the shapes the width rule's permission is
    /// handed down through (E337).
    fn postfixes_over_a_call(node: &Spanned<Node<'src>>) -> bool {
        match &node.0 {
            Node::Call(..) => true,
            Node::TryAssert(inner) | Node::Lifted(inner) => Self::postfixes_over_a_call(inner),
            Node::MemberAccessor(inner, member) => {
                matches!(member.0, Node::Accessor(_)) && Self::postfixes_over_a_call(inner)
            }
            _ => false,
        }
    }

    fn leave_postfix_subject(&mut self, saved: Option<(Option<usize>, usize)>) {
        if let Some((end, columns)) = saved {
            self.terminator_end = end;
            self.terminator_columns = columns;
        }
    }

    /// Whether the FIRST line of a rendering that starts at output offset
    /// `start` overflows the budget — where `start` may be anywhere on its line,
    /// not just past the indentation.
    ///
    /// [`Self::over_line_budget`] adds the current indent level back and so
    /// needs its offset to be the first byte after the indentation;
    /// [`Self::current_line_over_budget`] reads the indentation from the text
    /// but measures the LAST line. A rendering probed mid-line that may span
    /// lines needs both halves: the text's own indentation, and the first line,
    /// which is the line the decision is about.
    fn first_line_over_budget(&self, start: usize) -> bool {
        self.first_line_over_budget_by(start, 0)
    }

    /// [`Self::first_line_over_budget`] with `extra` columns still to come on
    /// that line - the statement's `;`, which the printer pushes after the
    /// expression it terminates (E329).
    fn first_line_over_budget_by(&self, start: usize, extra: usize) -> bool {
        let line_start = self.out[..start]
            .rfind('\n')
            .map_or(0, |newline| newline + 1);
        let rendered = &self.out[line_start..];
        let first_line = rendered.split('\n').next().unwrap_or(rendered);
        display_width(first_line) + extra > LINE_BUDGET
    }

    /// Ends an ATTRIBUTE line (`[derive(..)]`, `[deprecated(..)]`, a fence…)
    /// and marks the line after it as the declaration's (E219).
    fn end_attribute_line(&mut self) {
        self.line();
        self.head_start = Some(self.out.len());
    }

    /// Rolls the output and the comment cursor back to the start of the
    /// statement just printed inline and arms the statement-level split, so the
    /// caller can print the same statement again in split form. Returns `false`
    /// — changing nothing — when the statement fits the budget.
    ///
    /// E219: the line measured is the DECLARATION's — the first one after any
    /// attribute lines the item printed above it — not the statement's first.
    /// The attribute lines are theirs alone and nothing breaks them.
    fn begin_split_reprint(&mut self, statement_start: usize, comment_cursor: usize) -> bool {
        let measured = match self.head_start.take() {
            Some(head) if head >= statement_start => head,
            _ => statement_start,
        };
        if !self.over_line_budget(measured) {
            return false;
        }
        self.out.truncate(statement_start);
        self.cursor = comment_cursor;
        self.split = Split::Statement;
        true
    }

    /// The postfix spine of `expr`: its innermost subject, then every postfix
    /// applied to it in application order (innermost first). A `Call` is *not*
    /// a spine step — `style()` is a chain's subject, not a link — and neither
    /// is a `?.` lift chain, which absorbs what follows it.
    fn postfix_spine<'ast>(
        expr: &'ast Spanned<Node<'src>>,
    ) -> (&'ast Spanned<Node<'src>>, Vec<&'ast Spanned<Node<'src>>>) {
        let mut spine = Vec::new();
        let mut subject = expr;
        while let Node::MemberAccessor(inner, _)
        | Node::Index(inner, _)
        | Node::TryAssert(inner)
        | Node::Lifted(inner)
        | Node::Ascribe(inner, _) = &subject.0
        {
            spine.push(subject);
            subject = inner;
        }
        spine.reverse();
        (subject, spine)
    }

    /// ` as T` — an ascription's word and type (B571, type-ascription.md §10):
    /// one space each side, the type canonical (generic lists tight), and a
    /// closure type parenthesized, `as (|i32| i32)`, so a reader never has to
    /// find where a greedy return type ends.
    fn print_ascription(&mut self, type_: &Spanned<Node<'src>>) {
        self.out.push_str(" as ");
        // `as (T)` is the ESCAPE where a `<` follows (`n as (usize) < limit`,
        // §5.1) and kept there; with nothing after it the parentheses are
        // redundant and the canonical form is `as T` (§10). A labelled slot,
        // `as (x: T)`, is a one-slot tuple (B569) and keeps them.
        if let Node::Tuple(elements) = &type_.0
            && let [only] = elements.as_slice()
            && !matches!(only.0, Node::Labelled(..))
            && !self.source[type_.1.end..].trim_start().starts_with('<')
        {
            self.print_ascribed_type(only);
            return;
        }
        self.print_ascribed_type(type_);
    }

    /// [`Self::print_ascription`]'s type, a closure type parenthesized.
    fn print_ascribed_type(&mut self, type_: &Spanned<Node<'src>>) {
        let closure = match &type_.0 {
            Node::ClosureType(..) | Node::AsyncType(_) | Node::SyncType(_) => true,
            Node::TypeWithContexts(inner, _) => matches!(inner.0, Node::ClosureType(..)),
            _ => false,
        };
        if closure {
            self.out.push('(');
            self.print_type(&type_.0);
            self.out.push(')');
        } else {
            self.print_type(&type_.0);
        }
    }

    /// How many ascriptions `expr`'s postfix spine carries — a chain with one
    /// on more than one stage breaks one stage per line, each ascription at
    /// the end of its stage's line (B571 §10).
    fn chain_ascriptions(expr: &Spanned<Node<'src>>) -> usize {
        let (_, spine) = Self::postfix_spine(expr);
        spine
            .iter()
            .filter(|node| matches!(node.0, Node::Ascribe(..)))
            .count()
    }

    /// Whether a ONE-link chain may break on width at all: its single link's
    /// LAST argument is a closure (E137). Whether it actually DOES is measured
    /// at the door in [`Self::print_expr`] — this only says the shape is a
    /// candidate.
    ///
    /// "One link is not a chain — breaking it would buy a line and no clarity"
    /// is still the rule everywhere else, and it is right: `subject.long_name(1)`
    /// gains nothing from a line that holds only the subject, and
    /// `list.push(Task { … })` / `registry.register([ … ])` already break their
    /// argument where it stands, through the argument-tail descent.
    ///
    /// A CLOSURE argument is the shape the rule was blind to. Its body is an
    /// expression that can break in turn, but a body that is itself a chain can
    /// only break usefully once it has an indentation level to break into — and
    /// when the link IS the whole chain, the only thing that can give it one is
    /// the link taking a line of its own. Left inline, `combine(x).map(|…|
    /// a.b().c())` stayed one 220-column line at any width, because the width
    /// rule had no site to hang the layout on.
    fn breaks_as_a_single_link(expr: &Spanned<Node<'src>>) -> bool {
        let (_, spine) = Self::postfix_spine(expr);
        spine
            .iter()
            .rfind(|step| Self::is_call_link(&step.0))
            .and_then(|step| match &step.0 {
                Node::MemberAccessor(_, member) => Some(member),
                _ => None,
            })
            .and_then(|member| match &member.0 {
                Node::Call(_, _, arguments) => arguments.0.last(),
                _ => None,
            })
            .is_some_and(|argument| matches!(argument.0, Node::Closure(_)))
    }

    /// Whether a chain's subject, printed inline where the printer stands, runs
    /// the line out or has an element literal cut mid-literal inside it (E314).
    /// A probe: the output, the comment cursor and the counters come back as
    /// they were.
    fn subject_needs_split(&mut self, subject: &Spanned<Node<'src>>) -> bool {
        let start = self.out.len();
        let cursor = self.cursor;
        let declined = self.declined.clone();
        let splits_before = self.width_element_splits;
        let split = self.split;
        self.print_postfix_subject(subject);
        let needs = self.first_line_over_budget(start) || self.width_element_splits > splits_before;
        self.out.truncate(start);
        self.cursor = cursor;
        self.declined = declined;
        self.width_element_splits = splits_before;
        self.split = split;
        needs
    }

    /// Whether the chain's subject is a call that takes arguments (E314): the
    /// shape whose first line can be run out by the SUBJECT's arguments, which
    /// no link of its own can relieve.
    fn has_call_subject(expr: &Spanned<Node<'src>>) -> bool {
        let (subject, _) = Self::postfix_spine(expr);
        matches!(&subject.0, Node::Call(_, _, arguments) if !arguments.0.is_empty())
    }

    /// Whether the chain's subject is a struct or list literal (E354): a
    /// receiver that breaks one field or element per line where it stands,
    /// with the chain's postfixes after its closing bracket.
    fn has_literal_subject(expr: &Spanned<Node<'src>>) -> bool {
        let (subject, spine) = Self::postfix_spine(expr);
        !spine.is_empty()
            && match &subject.0 {
                Node::StructInitializer(_, _, _, fields, _) => !fields.0.is_empty(),
                Node::List(elements) => !elements.is_empty(),
                _ => false,
            }
    }

    /// Whether a spine step is a `.name(…)` call link — the unit the split form
    /// gives its own line. Every other postfix (`.field`, `[i]`, `?`, `!`) glues
    /// to the segment printed before it.
    fn is_call_link(node: &Node<'src>) -> bool {
        matches!(node, Node::MemberAccessor(_, member) if matches!(member.0, Node::Call(_, _, _)))
    }

    /// The method name of a `.name(…)` call link, when the link is a plain
    /// method call — no turbofish, and a bare name rather than a computed or
    /// qualified callee. `None` for every other spine step.
    fn call_link_name(step: &Spanned<Node<'src>>) -> Option<&'src str> {
        let Node::MemberAccessor(_, member) = &step.0 else {
            return None;
        };
        let Node::Call(callee, generic_arguments, _) = &member.0 else {
            return None;
        };
        if generic_arguments.is_some() {
            return None;
        }
        match callee.0 {
            Node::Accessor(name) => Some(name),
            _ => None,
        }
    }

    /// Whether `node` is the `style()` builder that opens a sortable chain — the
    /// bare, argument-less call, which is what the token-level
    /// [`starts_style_builder`] recognizes too.
    fn is_style_builder(node: &Node<'src>) -> bool {
        matches!(
            node,
            Node::Call(callee, None, arguments)
                if matches!(callee.0, Node::Accessor("style")) && arguments.0.is_empty()
        )
    }

    /// `expr`'s chain links in the canonical order (see the
    /// canonical-style-chain-order section), or `None` when the chain is not a
    /// sortable `style()` builder or is already canonical — so an unchanged
    /// chain stays on its existing code path, byte for byte.
    ///
    /// Only the LEADING run of `.name(…)` call links sorts. The run stops at the
    /// first postfix that is not a plain method call — `.field`, `[i]`, `?`,
    /// `!`, a turbofish — because those glue to the link before them and past
    /// one the receiver is no longer the `Style` this table describes. The rest
    /// of the spine is returned untouched, in place. The token-level
    /// [`style_chain_links`] stops the run at exactly the same place.
    ///
    /// Refused outright: a chain with a comment anywhere inside it. A reordered
    /// chain would carry its comments to the wrong link, and the comment cursor
    /// only moves forward.
    fn style_sorted_links<'ast>(
        &self,
        expr: &'ast Spanned<Node<'src>>,
    ) -> Option<Vec<&'ast Spanned<Node<'src>>>> {
        let (subject, spine) = Self::postfix_spine(expr);
        if !Self::is_style_builder(&subject.0) {
            return None;
        }
        let names: Vec<&str> = spine
            .iter()
            .map_while(|step| Self::call_link_name(step))
            .collect();
        let span = expr.1.into_range();
        if self.has_comment_in(span.start, span.end) {
            return None;
        }
        let order = style_chain_permutation(&names)?;
        let mut links: Vec<&'ast Spanned<Node<'src>>> =
            order.into_iter().map(|link| spine[link]).collect();
        links.extend(&spine[names.len()..]);
        Some(links)
    }

    /// The condition VALUES of an `on` head in the canonical order, or `None`
    /// when the head is not a sortable `+` run of condition constructors or is
    /// already canonical — so an unchanged head stays on its existing code
    /// path, byte for byte (A95 S3, style-conditions.md §2.6).
    ///
    /// Refused outright, like a chain: a head with a comment anywhere inside it.
    /// A reordered head would carry its comments to the wrong value, and the
    /// comment cursor only moves forward.
    fn sorted_condition_values<'ast>(
        &self,
        head: &'ast Spanned<Node<'src>>,
    ) -> Option<Vec<&'ast Spanned<Node<'src>>>> {
        let values = Self::condition_sum_operands(head);
        if values.len() < 2 {
            return None;
        }
        let span = head.1.into_range();
        if self.has_comment_in(span.start, span.end) {
            return None;
        }
        let names: Vec<&str> = values
            .iter()
            .map(|value| Self::condition_value_name(value).unwrap_or(""))
            .collect();
        let order = condition_set_permutation(&names)?;
        Some(order.into_iter().map(|value| values[value]).collect())
    }

    /// The operands of a left-nested `+` sum, in written order. A node that is
    /// not a sum is a sum of one, which is what makes the single-condition head
    /// fall out of the same walk.
    fn condition_sum_operands<'ast>(
        expr: &'ast Spanned<Node<'src>>,
    ) -> Vec<&'ast Spanned<Node<'src>>> {
        match &expr.0 {
            Node::Binary(BinaryOp::Add, left, right) => {
                let mut operands = Self::condition_sum_operands(left);
                operands.push(right);
                operands
            }
            _ => vec![expr],
        }
    }

    /// The constructor one condition value opens with — the bare call at the
    /// head of its postfix spine, so `active().not()` and
    /// `attribute("x").eq("v").not()` both answer with the name that decides
    /// the axis. `None` for anything else, which ranks as a barrier.
    fn condition_value_name(expr: &Spanned<Node<'src>>) -> Option<&'src str> {
        let (subject, _) = Self::postfix_spine(expr);
        match &subject.0 {
            Node::Call(callee, None, _) => match &callee.0 {
                Node::Accessor(name) => Some(name),
                Node::StaticAccessor(_, member, None) => Some(member),
                _ => None,
            },
            _ => None,
        }
    }

    /// How many `.name(…)` call links `expr`'s postfix spine carries — the unit
    /// the split form gives its own line, and the number the split doors are
    /// graded on.
    ///
    /// The WIDTH door opens from ONE link up (E137). It used to require two —
    /// "one link is not a chain, and breaking it would buy a line and no
    /// clarity" — which was true of the case that rule was written for and
    /// false of the case that motivated it: `combine(x).map(|…| <150 columns>)`
    /// is one link, and the exemption held the whole statement inline at any
    /// width, because the only place its layout could hang off was that link's
    /// argument. The SEAM and COMMENT doors keep the two-link threshold: both
    /// are about what sits BETWEEN links, so one link has nothing for them to
    /// be about.
    fn chain_call_links(expr: &Spanned<Node<'src>>) -> usize {
        let (_, spine) = Self::postfix_spine(expr);
        spine
            .iter()
            .filter(|node| Self::is_call_link(&node.0))
            .count()
    }

    /// Prints a postfix chain in split form: the subject stays on the line the
    /// chain started on, and every `.name(…)` link starts a fresh line one
    /// indentation level in, carrying whatever non-call postfixes follow it
    /// (`a.b(x).c` keeps `.c` on `.b(x)`'s line). The statement's terminator is
    /// the caller's, so it glues to the last link. Only ever called for a chain
    /// a split door accepted, so the spine holds at least ONE call link — two
    /// through the seam and comment doors, one through the width door (E137).
    /// Prints a `style()` chain INLINE from an already-ordered link list — the
    /// rendering the recursive `MemberAccessor` arm of [`Self::print_expr`]
    /// produces, with the links taken from `links` instead of from the spine's
    /// own nesting. Only the LAST link carries the caller's split permission,
    /// exactly as only the outermost member does in the recursive form, so the
    /// argument-tail descent reaches the same place.
    fn print_inline_chain(
        &mut self,
        expr: &Spanned<Node<'src>>,
        links: &[&Spanned<Node<'src>>],
        split: Split,
    ) {
        let (subject, _) = Self::postfix_spine(expr);
        self.print_postfix_subject(subject);
        for (at, step) in links.iter().enumerate() {
            self.split = if at + 1 == links.len() {
                split
            } else {
                Split::Off
            };
            self.print_postfix_suffix(step);
        }
        self.split = Split::Off;
    }

    fn print_split_chain(&mut self, expr: &Spanned<Node<'src>>) {
        let (subject, mut spine) = Self::postfix_spine(expr);
        // A `style()` builder's links print in the canonical order, not the
        // written one (kolt.local 006).
        if let Some(sorted) = self.style_sorted_links(expr) {
            spine = sorted;
        }
        // The subject prints exactly as the innermost postfix would print it
        // inline — a `.member`/`[index]` subject through the lift-wrapping rule,
        // a `?`/`!` subject through the plain operand rule.
        match &spine[0].0 {
            // E314: a call subject whose own line runs out breaks its arguments
            // one per line; the links then follow on lines of their own. A
            // struct or list literal subject breaks one field or element per
            // line the same way (E354).
            Node::MemberAccessor(_, _) | Node::Index(_, _)
                if Self::has_call_subject(expr) || Self::has_literal_subject(expr) =>
            {
                if self.subject_needs_split(subject) {
                    self.split = Split::Tail;
                }
                self.print_postfix_subject(subject);
            }
            Node::MemberAccessor(_, _) | Node::Index(_, _) => self.print_postfix_subject(subject),
            // A block-like form ascribed after its brace (B571 Q4) prints bare.
            Node::Ascribe(..) if crate::parsing::is_block_like(&subject.0) => {
                self.print_expr(subject);
            }
            _ => self.print_operand(subject, 100),
        }
        for step in spine {
            if Self::is_call_link(&step.0) {
                self.print_split_link(step);
            } else {
                self.print_postfix_suffix(step);
            }
        }
    }

    /// Prints one `.name(…)` link of a split chain on its own continuation line,
    /// then measures THAT line and — if it overflows the budget — rolls the link
    /// back and reprints it with [`Split::Tail`] armed, so the call's last
    /// argument breaks one indentation level further in. The indent is raised
    /// for the whole link, which is what puts a nested split's own lines one
    /// level past this one.
    ///
    /// What is measured is the link's own rendering: whatever glues AFTER it —
    /// the statement's terminator, the closing paren of an enclosing call or
    /// group, an enclosing list's comma — belongs to a construct that has not
    /// printed yet and is the caller's, exactly as at statement level.
    fn print_split_link(&mut self, step: &Spanned<Node<'src>>) {
        let link_start = self.out.len();
        let comment_cursor = self.cursor;
        self.indent += 1;
        // A comment written before this link attaches ABOVE it, at link indent
        // (`proposal/split-comment-attachment.md` rule B) — the split form is
        // what finally gives it a line of its own.
        let member_start = match &step.0 {
            Node::MemberAccessor(inner, member) => {
                let after_subject = inner.1.into_range().end;
                self.flush_element_comments(member.1.into_range().start, after_subject);
                member.1.into_range().start
            }
            _ => step.1.into_range().start,
        };
        let _ = member_start;
        self.line();
        let line_start = self.out.len();
        self.print_postfix_suffix(step);
        if self.over_line_budget(line_start) {
            self.out.truncate(link_start);
            self.cursor = comment_cursor;
            self.indent -= 1;
            self.print_split_link_retry(step);
            return;
        }
        self.indent -= 1;
    }

    /// The over-budget reprint of one link: same attachment, then the link with
    /// [`Split::Tail`] armed so its last argument breaks one level further in.
    fn print_split_link_retry(&mut self, step: &Spanned<Node<'src>>) {
        self.indent += 1;
        if let Node::MemberAccessor(inner, member) = &step.0 {
            let after_subject = inner.1.into_range().end;
            self.flush_element_comments(member.1.into_range().start, after_subject);
        }
        self.line();
        self.split = Split::Tail;
        self.print_postfix_suffix(step);
        self.indent -= 1;
    }

    /// Prints a list literal in split form: `[` closes the line that opened it,
    /// every element takes its own line one indentation level in with a trailing
    /// comma — the last one included, so adding an element is a one-line diff and
    /// the shape matches what the `std::web::ui` idiom is already hand-written as —
    /// and `]` returns to the opening line's indent, where the caller's closing
    /// parens and terminator glue after it.
    ///
    /// Each element's line is measured in turn: over budget, the element rolls
    /// back and reprints with [`Split::Tail`] armed, so an element that is itself
    /// a chain breaks with its links one level past the element. The measured
    /// line includes the element's comma — unlike a link's terminator, the comma
    /// is printed by the list itself, onto the element's own line.
    /// Prints an element expression canonically (element-syntax S3). Inline —
    /// `<h2>"Todos"</h2>` — when the children are at most one non-element
    /// child and the rendering stays on its line within budget; otherwise the
    /// children take one line each at +1, `</tag>` back at the element's
    /// indent. A head too wide for the tag line breaks one item per line with
    /// `>` / `/>` at the element's indent (the signature-layout shape).
    /// Self-closing tags space before the slash: `<div />`, never `<div/>`.
    /// The source spans a split element lays out one per line — the tag, each
    /// head item, each child. The gaps between them are where a markup comment
    /// sits (`proposal/split-comment-attachment.md`, extended to elements).
    fn element_item_spans(body: &crate::node::ElementBody<'src>) -> Vec<Span> {
        let mut spans = vec![body.head_anchor()];
        for item in &body.head {
            spans.push(match item {
                crate::node::ElementHeadItem::Chain(link) => link.1,
                crate::node::ElementHeadItem::Event((_, name_span), handler) => {
                    (name_span.start..handler.1.end).into()
                }
                crate::node::ElementHeadItem::Attribute(name, value) => {
                    let end = value.as_ref().map(|value| value.1.end).unwrap_or(name.end);
                    (name.start..end).into()
                }
            });
        }
        for child in &body.children {
            spans.push(child.node().1);
        }
        spans
    }

    /// A `css { … }` block, printed canonically (proposal/css-block.md §8, §11
    /// S3 — this arm replaced S2's verbatim source-slice passthrough).
    ///
    /// One item per line, a nested rule's own items one level further in, and
    /// the items in the canonical order the chain sorter uses — derived from the
    /// same tables, through the same order function (see the canonical-css-block
    /// -order section). Blank lines between items are trivia and do not survive:
    /// a sorted body's paragraph gaps would land between items that no longer
    /// belong together, and one canonical shape is the formatter's whole design.
    ///
    /// Whether the file formats at all still rides on this arm existing. There
    /// are three `_ => self.decline(..)` fallbacks, the bail set is asserted
    /// EMPTY by `parse_differential::formatter_never_silently_bails`, and a bail
    /// returns the whole FILE unformatted while `--check` calls it clean.
    fn print_css(&mut self, body: &crate::node::CssBody<'src>) {
        self.out.push_str("css");
        self.print_css_body(body, true);
    }

    /// The items of `body` in the order they print: canonical, or — for a block
    /// holding a comment — exactly as written.
    ///
    /// Refused OUTRIGHT: reordering a body with a comment anywhere inside it,
    /// nested rules included. A permuted body would carry its comments to the
    /// wrong item, because the comment cursor only ever moves forward; this is
    /// the same refusal [`Self::style_sorted_links`] makes for a chain, for the
    /// same reason. Such a block still prints canonically — only the reorder is
    /// off, which is also why the token net needs no comment knowledge: it sorts
    /// both sides and they meet.
    fn css_ordered_items<'ast>(
        &self,
        body: &'ast crate::node::CssBody<'src>,
    ) -> Vec<&'ast crate::node::CssItem<'src>> {
        let items: Vec<&'ast crate::node::CssItem<'src>> = body.items.iter().collect();
        let braces = body.braces.into_range();
        if self.has_comment_in(braces.start, braces.end) {
            return items;
        }
        let ranks: Vec<Option<StyleLinkRank>> = items
            .iter()
            .map(|item| match item {
                crate::node::CssItem::Declaration(declaration) => {
                    css_item_rank(false, &self.source[declaration.property.into_range()])
                }
                crate::node::CssItem::Nested(nested) => css_item_rank(true, nested.name.0),
                // A69: a chain link is an opaque method — it may write any
                // property at all (kolt's `.ghost()` writes `pointer-events`
                // and a `within` rule in one call) — so it is a BARRIER, the
                // same verdict an unknown property gets, and nothing sorts
                // across it. Its position is what it means.
                crate::node::CssItem::Link(_) => None,
            })
            .collect();
        match canonical_permutation(&ranks) {
            Some(order) => order.into_iter().map(|at| items[at]).collect(),
            None => items,
        }
    }

    /// A block's or a nested rule's `{ … }`.
    ///
    /// The outer block collapses onto its line when it earns it — one
    /// declaration, no comment, and the rendering stays within the budget, which
    /// is the shape `let active = const css { padding: {space(6)}; };` wants. A
    /// NESTED rule never collapses (`inline_allowed` is false for one): a rule
    /// whose declarations share its line is not CSS, and one shape per construct
    /// beats a shape that depends on how much a rule happens to declare.
    fn print_css_body(&mut self, body: &crate::node::CssBody<'src>, inline_allowed: bool) {
        let items = self.css_ordered_items(body);
        let braces = body.braces.into_range();
        let holds_comment = self.has_comment_in(braces.start, braces.end);
        if items.is_empty() && !holds_comment {
            self.out.push_str(" {}");
            return;
        }
        // More than one item reads as CSS one per line, and a nested rule has a
        // body of its own that never belongs on someone else's line — the same
        // two forcings a split element makes for its children.
        let must_split = !inline_allowed
            || items.len() > 1
            || items
                .iter()
                .any(|item| matches!(item, crate::node::CssItem::Nested(_)))
            || holds_comment;
        if !must_split {
            let start = self.out.len();
            let comment_cursor = self.cursor;
            self.print_css_inline(&items);
            if !self.out[start..].contains('\n') && !self.current_line_over_budget() {
                return;
            }
            self.out.truncate(start);
            self.cursor = comment_cursor;
        }
        self.print_css_split(&items, braces);
    }

    fn print_css_inline(&mut self, items: &[&crate::node::CssItem<'src>]) {
        self.out.push_str(" {");
        for item in items {
            self.out.push(' ');
            self.print_css_item(item);
        }
        self.out.push_str(" }");
    }

    /// One item per line at +1, `}` back at the block's own indent. A comment
    /// attaches to the item it precedes, found through the item's own span —
    /// which is what the parser carried per item from the first commit.
    fn print_css_split(
        &mut self,
        items: &[&crate::node::CssItem<'src>],
        braces: std::ops::Range<usize>,
    ) {
        self.out.push_str(" {");
        self.indent += 1;
        let mut prev_end = braces.start;
        for item in items {
            let span = item.span().into_range();
            self.flush_element_comments(span.start, prev_end);
            self.line();
            self.print_css_item(item);
            prev_end = span.end;
        }
        // A comment after the last item still belongs inside the braces.
        self.flush_element_comments(braces.end, prev_end);
        self.indent -= 1;
        self.line();
        self.out.push('}');
    }

    fn print_css_item(&mut self, item: &crate::node::CssItem<'src>) {
        match item {
            crate::node::CssItem::Declaration(declaration) => {
                self.print_css_declaration(declaration)
            }
            crate::node::CssItem::Nested(nested) => self.print_css_nested(nested),
            crate::node::CssItem::Link(link) => self.print_css_link(link),
        }
    }

    /// `.name(a, b);` — a chain link (A69). The arguments are ordinary vilan
    /// expressions and print as any call's do. The PARENS are reproduced as
    /// written, not normalized: `.ghost;` and `.ghost();` are the same call
    /// and the formatter may never invent or delete a token, so each reprints
    /// as itself.
    fn print_css_link(&mut self, link: &crate::node::CssLink<'src>) {
        self.out.push('.');
        self.out.push_str(link.name.0);
        if link.parenthesized {
            self.out.push('(');
            self.print_expression_list(&link.arguments);
            self.out.push(')');
        }
        self.out.push(';');
    }

    /// `property(value);` — a declaration, which is a CALL (A101). The property
    /// is a source slice (it spans several tokens carrying no joined text) and
    /// the arguments are ordinary vilan expressions, so they print as any
    /// call's do: the value pass this printer used to carry — text runs
    /// verbatim, holes canonicalized — is gone with the value grammar, and
    /// `width( pct( 100 ) )` prints `width(pct(100))` for the ordinary reason.
    fn print_css_declaration(&mut self, declaration: &crate::node::CssDeclaration<'src>) {
        self.out
            .push_str(&self.source[declaration.property.into_range()]);
        self.out.push('(');
        self.print_expression_list(&declaration.arguments);
        self.out.push_str(");");
    }

    /// `.name { … }` / `.name(a, b) { … }`. The head's arguments are ordinary
    /// vilan expressions, so they print as any call's do.
    fn print_css_nested(&mut self, nested: &crate::node::CssNested<'src>) {
        self.out.push('.');
        self.out.push_str(nested.name.0);
        if !nested.arguments.is_empty() {
            self.out.push('(');
            self.print_expression_list(&nested.arguments);
            self.out.push(')');
        }
        self.print_css_body(&nested.body, false);
    }

    /// A closure whose body is an ELEMENT that splits (E118): the element takes
    /// a line of its own, one level in from the statement, and its children and
    /// closing tag hang off THAT line. Returns whether this arm printed the
    /// body — `false` leaves the caller to print it inline as before.
    ///
    /// The exhibit is `overlays.attach(submenu, || <div .styled(s)>` with its
    /// children and `</div>` below. Left inline, the split element inherits the
    /// STATEMENT's indent for its children and its close, while its opening tag
    /// starts wherever `|| ` happened to end — three anchors that answer to
    /// nothing in common, and the wider the head the further apart they drift.
    /// Breaking after `|| ` collapses them to one: the open tag, the close tag
    /// and the children are all measured from a single column, which is exactly
    /// how a BLOCK body already reads (`print_block` puts its statements one
    /// level past the line the `{` opened and its `}` back on it).
    ///
    /// Width decides, as everywhere else. The element is printed inline first,
    /// and only a rendering that actually broke is rolled back and re-printed —
    /// so `|t| <li>{t}</li>` keeps its line, and the pins that hold an
    /// expression-bodied closure argument inline keep holding.
    fn print_closure_element_body(&mut self, body: &Spanned<Node<'src>>) -> bool {
        if !matches!(body.0, Node::Element(_)) {
            return false;
        }
        let inline_start = self.out.len();
        let comment_cursor = self.cursor;
        self.out.push(' ');
        self.print_expr(body);
        if !self.out[inline_start..].contains('\n') {
            return true;
        }
        self.out.truncate(inline_start);
        self.cursor = comment_cursor;
        self.indent += 1;
        self.line();
        self.print_expr(body);
        self.indent -= 1;
        true
    }

    /// The order `body`'s head items print in: the canonical element-head order
    /// (E151 — see the canonical-element-head-order section), or the written
    /// order where that section refuses to reorder.
    ///
    /// Computed ONCE per element and handed to both renderings, so the inline
    /// attempt and the split reprint cannot lay the head out in two different
    /// orders.
    ///
    /// Two refusals. A head of fewer than two items has nothing to order. And a
    /// head with a COMMENT anywhere inside it is left as written: a reordered
    /// head would carry its comments to the wrong item, and the comment cursor
    /// only ever moves forward — the style sorter's own refusal, for the same
    /// reason.
    ///
    /// A third (native-ui.md §12): a tag that may name an `[element]`
    /// function is left as written. A typed element's head items are method
    /// calls in the order written, and that order is the author's to keep.
    /// The token-level twin needs no such rule: it canonicalizes BOTH streams
    /// it compares, so a head the printer kept compares equal to itself.
    fn element_head_order(&self, body: &crate::node::ElementBody<'src>) -> Vec<usize> {
        let written = || (0..body.head.len()).collect::<Vec<usize>>();
        if body.head.len() < 2 {
            return written();
        }
        if self.typed_tags.may_be_typed(self.element_tag_text(body)) {
            return written();
        }
        let spans = Self::element_item_spans(body);
        let head_end = spans[body.head.len()].into_range().end;
        if self.has_comment_in(body.head_anchor().into_range().end, head_end) {
            return written();
        }
        let kinds: Vec<ElementHeadKind<'src>> = body
            .head
            .iter()
            .map(|item| element_head_kind(item, self.source))
            .collect();
        element_head_permutation(&kinds).unwrap_or_else(written)
    }

    /// The tag's source text — the empty string for a FRAGMENT (A46), whose
    /// head is nameless, so `<` + this + `>` prints `<>` and `</` + this + `>`
    /// prints `</>` with no arm of its own in either rendering.
    fn element_tag_text(&self, body: &crate::node::ElementBody<'src>) -> &'src str {
        match body.tag {
            Some(tag) => &self.source[tag.into_range()],
            None => "",
        }
    }

    fn print_element(&mut self, body: &crate::node::ElementBody<'src>) {
        // A comment between the element's items forces the split — collapsed,
        // there is no line to keep it on — and the split loops below attach it
        // to the item it precedes, like every other splittable construct.
        let must_split = body.children.len() > 1
            || body
                .children
                .first()
                .is_some_and(|child| matches!(child.node().0, Node::Element(_)))
            || self.comment_between_elements(&Self::element_item_spans(body));
        let order = self.element_head_order(body);
        if !must_split {
            let element_start = self.out.len();
            let comment_cursor = self.cursor;
            self.print_element_inline(body, &order);
            if !self.out[element_start..].contains('\n')
                && (self.atomic_elements || !self.current_line_over_budget())
            {
                return;
            }
            self.out.truncate(element_start);
            self.cursor = comment_cursor;
            self.width_element_splits += 1;
        }
        self.print_element_split(body, &order);
    }

    fn print_element_inline(&mut self, body: &crate::node::ElementBody<'src>, order: &[usize]) {
        self.out.push('<');
        self.out.push_str(self.element_tag_text(body));
        for &at in order {
            self.out.push(' ');
            self.print_element_head_item(&body.head[at]);
        }
        if body.self_closing {
            self.out.push_str(" />");
            return;
        }
        self.out.push('>');
        for (index, child) in body.children.iter().enumerate() {
            if index > 0 {
                self.out.push(' ');
            }
            self.print_element_child(child);
        }
        self.out.push_str("</");
        self.out.push_str(self.element_tag_text(body));
        self.out.push('>');
    }

    fn print_element_split(&mut self, body: &crate::node::ElementBody<'src>, order: &[usize]) {
        // Head-item source spans, for comment attachment between items.
        let head_spans: Vec<Span> = {
            let all = Self::element_item_spans(body);
            all[..1 + body.head.len()].to_vec()
        };
        // A comment between head items forces the item-per-line head — inline,
        // it has no line of its own.
        let comment_in_head = self.comment_between_elements(&head_spans);
        // The head: on the tag line while it fits; one item per line otherwise,
        // measured by rendering it and looking, like every width decision.
        let head_start = self.out.len();
        let comment_cursor = self.cursor;
        self.out.push('<');
        self.out.push_str(self.element_tag_text(body));
        for &at in order {
            self.out.push(' ');
            self.print_element_head_item(&body.head[at]);
        }
        let head_wide = self.out[head_start..].contains('\n') || self.current_line_over_budget();
        let split_head = (head_wide || comment_in_head) && !body.head.is_empty();
        if split_head {
            self.out.truncate(head_start);
            self.cursor = comment_cursor;
            self.out.push('<');
            self.out.push_str(self.element_tag_text(body));
            self.indent += 1;
            // The comment flushes below run over the head items in the order
            // they PRINT. That is safe precisely because a head that reorders
            // carries no comment inside it (`element_head_order` refuses one),
            // so every flush here is a no-op unless the order is the written
            // one — in which case the spans ascend as they always did.
            let mut prev_end = body.head_anchor().end;
            for (item, item_span) in order.iter().map(|&at| (&body.head[at], head_spans[1 + at])) {
                let item_start = self.out.len();
                let item_cursor = self.cursor;
                self.flush_element_comments(item_span.start, prev_end);
                self.line();
                let line_start = self.out.len();
                self.print_element_head_item(item);
                if self.over_line_budget(line_start) {
                    self.out.truncate(item_start);
                    self.cursor = item_cursor;
                    self.flush_element_comments(item_span.start, prev_end);
                    self.line();
                    self.split = Split::Tail;
                    self.print_element_head_item(item);
                }
                prev_end = item_span.end;
            }
            self.indent -= 1;
            self.line();
        }
        if body.self_closing {
            if split_head {
                self.out.push_str("/>");
            } else {
                self.out.push_str(" />");
            }
            return;
        }
        self.out.push('>');
        self.indent += 1;
        let mut prev_end = head_spans.last().map(|span| span.end).unwrap_or(0);
        for child in &body.children {
            let child_span = child.node().1;
            let child_start = self.out.len();
            let child_cursor = self.cursor;
            self.flush_element_comments(child_span.start, prev_end);
            self.line();
            let line_start = self.out.len();
            let splits_before = self.width_element_splits;
            self.print_element_child(child);
            // E314: a hole whose expression cut an element mid-literal asks for
            // the permission too, though the first line it left stayed inside
            // the budget.
            let cut_inside_hole = matches!(child, crate::node::ElementChild::Hole(_))
                && self.width_element_splits > splits_before;
            if self.over_line_budget(line_start) || cut_inside_hole {
                self.out.truncate(child_start);
                self.cursor = child_cursor;
                self.flush_element_comments(child_span.start, prev_end);
                self.line();
                self.split = Split::Tail;
                self.print_element_child(child);
            }
            prev_end = child_span.end;
        }
        self.indent -= 1;
        self.line();
        self.out.push_str("</");
        self.out.push_str(self.element_tag_text(body));
        self.out.push('>');
    }

    fn print_element_head_item(&mut self, item: &crate::node::ElementHeadItem<'src>) {
        match item {
            crate::node::ElementHeadItem::Chain(link) => {
                self.out.push('.');
                self.print_expr(link);
            }
            crate::node::ElementHeadItem::Event((name, _), handler) => {
                self.out.push_str("on:");
                self.out.push_str(name);
                self.out.push('(');
                self.print_expr(handler);
                self.out.push(')');
            }
            crate::node::ElementHeadItem::Attribute(name, value) => {
                self.out.push_str(&self.source[name.into_range()]);
                if let Some(value) = value {
                    self.out.push('(');
                    self.print_expr(value);
                    self.out.push(')');
                }
            }
        }
    }

    fn print_element_child(&mut self, child: &crate::node::ElementChild<'src>) {
        match child {
            crate::node::ElementChild::Hole(inner) => {
                self.out.push('{');
                // A hole is a formatting context of its own: an enclosing call's
                // inline attempt does not forbid the calls inside it from
                // breaking their arguments.
                let blocked = std::mem::replace(&mut self.arguments_blocked, false);
                self.hole_depth += 1;
                // E338: the hole's expression ends where its `}` begins - one
                // column the call in it counts, as a `;` is for a statement.
                let enclosing = (self.terminator_end, self.terminator_columns);
                self.terminator_end = Some(inner.1.into_range().end);
                self.terminator_columns = 1;
                self.print_expr(inner);
                (self.terminator_end, self.terminator_columns) = enclosing;
                self.hole_depth -= 1;
                self.arguments_blocked = blocked;
                self.out.push('}');
            }
            crate::node::ElementChild::Bare(inner) => self.print_expr(inner),
        }
    }

    fn print_split_list(&mut self, elements: &[Spanned<Node<'src>>], open: usize) {
        self.print_split_elements(elements, open, ('[', ']'));
    }

    /// The split layout [`Self::print_split_list`] describes, over any bracket
    /// pair — a tuple (E314) breaks the same way a list does.
    fn print_split_elements(
        &mut self,
        elements: &[Spanned<Node<'src>>],
        open: usize,
        brackets: (char, char),
    ) {
        // E314: SIBLING tuples are laid out alike — when one of them has to
        // come apart, every one does (a tuple is never cut open while its
        // sibling stays whole), so the list is printed again with them forced.
        let start = self.out.len();
        let comment_cursor = self.cursor;
        let mut broke_a_tuple = false;
        self.print_split_elements_once(elements, open, brackets, false, &mut broke_a_tuple);
        let tuples = elements
            .iter()
            .filter(|element| matches!(element.0, Node::Tuple(_)))
            .count();
        if broke_a_tuple && tuples > 1 {
            self.out.truncate(start);
            self.cursor = comment_cursor;
            self.print_split_elements_once(elements, open, brackets, true, &mut broke_a_tuple);
        }
    }

    fn print_split_elements_once(
        &mut self,
        elements: &[Spanned<Node<'src>>],
        open: usize,
        (opening, closing): (char, char),
        tuples_forced: bool,
        broke_a_tuple: &mut bool,
    ) {
        // A tuple expression takes no trailing comma (the grammar has none);
        // a list does.
        let comma_after = |at: usize| opening == '[' || at + 1 < elements.len();
        self.out.push(opening);
        self.indent += 1;
        let mut prev_end = open;
        for (at, element) in elements.iter().enumerate() {
            let element_start = self.out.len();
            let comment_cursor = self.cursor;
            let is_tuple = matches!(element.0, Node::Tuple(_));
            self.flush_element_comments(element.1.into_range().start, prev_end);
            prev_end = element.1.into_range().end;
            self.line();
            let line_start = self.out.len();
            self.tuple_forced = tuples_forced && is_tuple;
            self.print_expr(element);
            if comma_after(at) {
                self.out.push(',');
            }
            if self.over_line_budget(line_start) {
                self.out.truncate(element_start);
                self.cursor = comment_cursor;
                self.flush_element_comments(element.1.into_range().start, prev_end);
                self.line();
                self.split = Split::Tail;
                self.tuple_forced = tuples_forced && is_tuple;
                self.print_expr(element);
                if comma_after(at) {
                    self.out.push(',');
                }
                if is_tuple && self.out[element_start..].contains('\n') {
                    // Only a tuple that actually came apart counts.
                    *broke_a_tuple |= self.tuple_came_apart(&self.out[element_start..]);
                }
            }
        }
        self.indent -= 1;
        self.line();
        self.out.push(closing);
    }

    /// Whether a rendered tuple element (with its comma) was printed in split
    /// form: its second line is an element line, not the closing paren of
    /// something else — the text starts `(` and ends `),`.
    fn tuple_came_apart(&self, rendered: &str) -> bool {
        let trimmed = rendered.trim_start_matches(['\n', '\t']);
        trimmed.starts_with("(\n") && trimmed.ends_with("),")
    }

    /// Prints a struct literal in split form: `{` closes the line that opened
    /// it, every field takes its own line one indentation level in with a
    /// trailing comma — the last one included, for the same reason a split list
    /// carries one — and `}` returns to the opening line's indent, where the
    /// caller's closing parens and terminator glue after it.
    ///
    /// A struct literal is a braced field list, so it breaks on exactly the rule
    /// [`Self::print_split_list`] applies to a bracketed element list: each
    /// field's line is measured in turn, and over budget the field rolls back
    /// and reprints with [`Split::Tail`] armed, so a field whose value is itself
    /// a chain or a list breaks with its own lines one level past the field. The
    /// measured line includes the field's comma — the literal prints it, onto
    /// the field's own line.
    fn print_split_struct(
        &mut self,
        fields: &[Spanned<StructInitializerField<'src>>],
        open: usize,
    ) {
        self.out.push_str(" {");
        self.indent += 1;
        let mut prev_end = open;
        for (field @ (field_name, value), span) in fields {
            let field_start = self.out.len();
            let comment_cursor = self.cursor;
            // Up to the field's VALUE, not to the field: a comment written
            // between the name and the value (`name = // why ⏎ value`) sits
            // INSIDE the field span, and flushing only to the span's start
            // would leave it for whatever flushes next — which is how it ended
            // up below the whole statement, orphaned from the field it
            // explains (E146 rule 4). Above the field is where it stays.
            let anchor = Self::field_comment_anchor(field, *span);
            self.flush_element_comments(anchor, prev_end);
            prev_end = span.into_range().end;
            self.line();
            let line_start = self.out.len();
            self.print_struct_field(field_name, value);
            self.out.push(',');
            if self.over_line_budget(line_start) {
                self.out.truncate(field_start);
                self.cursor = comment_cursor;
                self.flush_element_comments(anchor, prev_end);
                self.line();
                self.split = Split::Tail;
                self.print_struct_field(field_name, value);
                self.out.push(',');
            }
        }
        self.indent -= 1;
        self.line();
        self.out.push('}');
    }

    /// Prints one `name = value` field of a struct literal, in either form. Takes
    /// the pending split the way `print_expr` does, so a shorthand field — which
    /// has no value position to hand it to — drops it rather than leaking an
    /// armed split onto whatever prints next.
    ///
    /// E143: `A { x = x }` and `A { x }` are ONE construct written two ways —
    /// the analyzer synthesizes the same local read for the shorthand that the
    /// long form spells out — and the formatter picks the shorthand as the
    /// canonical spelling, the way it picks one import order and one style-chain
    /// order. The collapse is a REPRINT of an equal field, not a rewrite of the
    /// program: the tokens the safety net compares are normalized through
    /// [`collapse_field_shorthands`] so both spellings reduce to the same
    /// stream.
    ///
    /// A comment written between the name and the value (`x = // why⏎ x`) is
    /// NOT a reason to keep the long form. The printer has no inline slot for
    /// one there, and suppressing the collapse for it would make the reprint
    /// non-idempotent: the first pass would keep `x = x` and move the comment,
    /// and the second, with the comment now outside the field, would collapse
    /// anyway. Where the comment GOES is E146 rule 4's answer — onto its own
    /// line above the field, in the literal's split form, rather than out
    /// below the whole statement.
    fn print_struct_field(&mut self, field_name: &str, value: &Option<Spanned<Node<'src>>>) {
        let split = std::mem::take(&mut self.split);
        self.out.push_str(field_name);
        let Some(value) = value else {
            return;
        };
        if matches!(value.0, Node::Accessor(read) if read == field_name) {
            return;
        }
        self.out.push_str(" = ");
        self.split = split;
        self.print_expr(value);
    }

    /// The offset a split literal flushes a field's leading comments up to: the
    /// field's VALUE when it has one, and otherwise the field itself.
    ///
    /// A comment between the name and the value is inside the field's own span,
    /// so a flush bounded by that span's start would step over it. Bounded by
    /// the value instead, it is emitted on its own line above the field — which
    /// is where it belongs and, on the next pass, where it already is.
    fn field_comment_anchor(field: &StructInitializerField<'src>, span: Span) -> usize {
        let (_, value) = field;
        value.as_ref().map_or_else(
            || span.into_range().start,
            |value| value.1.into_range().start,
        )
    }

    /// Whether a standalone comment sits between one of `fields`' names and its
    /// value — the trigger for forcing a struct literal into its split form
    /// (E146 rule 4). Inline there is no line to hold such a comment, so it
    /// fell out below the whole statement.
    fn comment_inside_a_field(&self, fields: &[Spanned<StructInitializerField<'src>>]) -> bool {
        fields.iter().any(|(field, span)| {
            let anchor = Self::field_comment_anchor(field, *span);
            self.has_comment_in(span.into_range().start, anchor)
        })
    }

    /// Whether a standalone comment sits in one of the GAPS between the source
    /// spans in `elements` — the trigger for forcing a construct into its split
    /// form (`proposal/split-comment-attachment.md` rule A). A collapsed
    /// construct has no line to hold such a comment, so it would be flushed
    /// below the whole statement, orphaned from what it explains.
    ///
    /// The gaps, not the construct's whole span: a comment inside an element —
    /// a closure body a chain link carries, say — belongs to that body and
    /// already prints where it was written.
    fn comment_between_elements(&self, elements: &[Span]) -> bool {
        elements
            .windows(2)
            .any(|pair| self.has_comment_in(pair[0].into_range().end, pair[1].into_range().start))
    }

    /// Whether a standalone comment sits inside `construct` but outside every one
    /// of its `elements` — before the first, between two, or after the last.
    ///
    /// This is [`Self::comment_between_elements`] generalized to constructs whose
    /// elements do not begin at the construct's own start: `Name { // note` puts
    /// the comment before the first FIELD, which no between-elements gap covers.
    /// A chain needs no such boundary because its subject is its first element.
    fn comment_outside_elements(&self, construct: Span, elements: &[Span]) -> bool {
        let outer = construct.into_range();
        self.comments.iter().any(|(span, _)| {
            let at = span.into_range().start;
            at >= outer.start
                && at < outer.end
                && !elements
                    .iter()
                    .any(|element| element.into_range().contains(&at))
        })
    }

    /// Emits the standalone comments preceding `element_start` on their own
    /// lines at the current (element) indentation, then returns the offset the
    /// caller should treat as the previous end. The split printers call this
    /// before each element, which is what attaches a comment to the element it
    /// precedes instead of letting it fall out below the statement.
    fn flush_element_comments(&mut self, element_start: usize, prev_end: usize) -> usize {
        self.flush_comments_before(element_start, prev_end)
    }

    /// The source spans a split chain lays out one per line: its subject, then
    /// each `.name(…)` call link. The gaps between them are where a mid-chain
    /// comment sits.
    fn chain_element_spans(expr: &Spanned<Node<'src>>) -> Vec<Span> {
        let (subject, spine) = Self::postfix_spine(expr);
        let mut spans = vec![subject.1];
        for step in spine {
            if let Node::MemberAccessor(_, member) = &step.0
                && matches!(member.0, Node::Call(_, _, _))
            {
                spans.push(member.1);
            }
        }
        spans
    }

    /// Whether `expr`'s chain must break because a comment sits between two of
    /// its links (`proposal/split-comment-attachment.md` rule A). Collapsed,
    /// there is no line to keep that comment on and it falls out below the
    /// statement.
    fn chain_has_comment_between_links(&self, expr: &Spanned<Node<'src>>) -> bool {
        self.comment_between_elements(&Self::chain_element_spans(expr))
    }

    /// Whether `expr`'s chain must break regardless of width
    /// (`proposal/chain-seam-split.md`): a call link that is NOT the chain's last
    /// renders across lines, so its closing `})` lands on a line that then
    /// continues with more chain — the seam.
    ///
    /// The last link is excluded because it has no seam: when the chain ends at
    /// its spanning link, the `})` closes the statement and nothing follows it,
    /// which is the ordinary trailing-closure idiom and is already readable.
    fn chain_has_spanning_seam(&mut self, expr: &Spanned<Node<'src>>) -> bool {
        // A probe already in progress renders its subtree once, with no further
        // seam checks inside it. This bounds the cost and changes no answer: a
        // nested chain only seam-splits when a body already spans lines, which
        // the probe sees whether or not that inner split happens.
        if self.probing {
            return false;
        }
        let (_, spine) = Self::postfix_spine(expr);
        let last_call = spine.iter().rposition(|step| Self::is_call_link(&step.0));
        for (index, step) in spine.iter().enumerate() {
            if !Self::is_call_link(&step.0) || Some(index) == last_call {
                continue;
            }
            if self.link_spans_lines(step) {
                return true;
            }
        }
        false
    }

    /// Whether `expr`'s chain must break because it does not FIT — measured with
    /// its element arguments treated as atomic (E155).
    ///
    /// The width rule judges a rendering by its first line, which is honest
    /// everywhere except here: an element argument that breaks takes the rest of
    /// the chain off the first line WITH it, so the line the rule measures is
    /// short and the chain is left inline. On kolt's generated `src/lucide`
    /// that turned a hand-broken four-link `.child` ladder into one 130-column
    /// line whose THIRD `.child` then broke inside its `<path …/>` — the chain
    /// rejoined and the element torn open, which is the wrong half to break.
    ///
    /// An element is atomic to this rule, so the probe renders the chain with
    /// every width-driven element break suppressed and asks the ordinary
    /// question of the ordinary line. Over budget means the chain breaks at its
    /// LINKS first; each link is then measured on its own line, and an element
    /// still too wide for one breaks there — one level further in, under a link
    /// that fits, which is where a break reads.
    ///
    /// Only chains that carry an element argument are probed: nothing else can
    /// have its measurement moved by an element, and the probe is a whole
    /// rendering.
    fn chain_overflows_with_atomic_elements(&mut self, expr: &Spanned<Node<'src>>) -> bool {
        if self.probing {
            return false;
        }
        let (_, spine) = Self::postfix_spine(expr);
        if !spine
            .iter()
            .any(|step| Self::link_carries_an_element(&step.0))
        {
            return false;
        }
        let start = self.out.len();
        let cursor = self.cursor;
        let declined = self.declined.clone();
        let split = self.split;
        let indent = self.indent;
        self.probing = true;
        self.atomic_elements = true;
        self.split = Split::Off;
        self.print_expr(expr);
        self.probing = false;
        self.atomic_elements = false;
        let over = self.first_line_over_budget(start);
        self.out.truncate(start);
        self.cursor = cursor;
        self.declined = declined;
        self.split = split;
        self.indent = indent;
        over
    }

    /// Whether a spine step is a call link one of whose arguments is an ELEMENT
    /// — the shape [`Self::chain_overflows_with_atomic_elements`] is about.
    fn link_carries_an_element(step: &Node<'src>) -> bool {
        let Node::MemberAccessor(_, member) = step else {
            return false;
        };
        let Node::Call(_, _, arguments) = &member.0 else {
            return false;
        };
        arguments
            .0
            .iter()
            .any(|argument| matches!(argument.0, Node::Element(_)))
    }

    /// Renders one chain link and reports whether it spans lines, then takes the
    /// rendering back out. Measured rather than predicted from the AST, for the
    /// reason the width rule measures: only the printer knows what the printer
    /// will do. Everything the render touched — output, comment cursor, bail
    /// flag, pending split — is restored, so a probe leaves no trace.
    fn link_spans_lines(&mut self, step: &Spanned<Node<'src>>) -> bool {
        let start = self.out.len();
        let cursor = self.cursor;
        let declined = self.declined.clone();
        let split = self.split;
        self.probing = true;
        self.print_postfix_suffix(step);
        self.probing = false;
        let spans = self.out[start..].contains('\n');
        self.out.truncate(start);
        self.cursor = cursor;
        self.declined = declined;
        self.split = split;
        spans
    }

    /// Whether `expr` renders across lines. Measured by rendering it and looking,
    /// with the probe discipline [`Self::link_spans_lines`] uses: everything the
    /// render touched is restored, and probes do not nest.
    fn expr_spans_lines(&mut self, expr: &Spanned<Node<'src>>) -> bool {
        if self.probing {
            return false;
        }
        let start = self.out.len();
        let cursor = self.cursor;
        let declined = self.declined.clone();
        let split = self.split;
        self.probing = true;
        self.print_expr(expr);
        self.probing = false;
        let spans = self.out[start..].contains('\n');
        self.out.truncate(start);
        self.cursor = cursor;
        self.declined = declined;
        self.split = split;
        spans
    }

    /// Whether a list literal must break because one of its elements renders
    /// across lines (`proposal/composite-spanning-split.md`).
    ///
    /// ANY element, where a chain needs a NON-FINAL link: a composite's closing
    /// delimiter always follows its last element — and usually an enclosing `)`
    /// and `;` after that — so there is no position in which a spanning element
    /// leaves a clean line. `{ id, notify = || { … } }` closes on `} });`.
    fn any_element_spans_lines(&mut self, elements: &[Spanned<Node<'src>>]) -> bool {
        elements
            .iter()
            .any(|element| self.expr_spans_lines(element))
    }

    /// The same, over a struct literal's field values.
    fn any_field_spans_lines(&mut self, fields: &[Spanned<StructInitializerField<'src>>]) -> bool {
        fields.iter().any(|((_, value), _)| {
            value
                .as_ref()
                .is_some_and(|value| self.expr_spans_lines(value))
        })
    }

    /// Prints just the postfix a spine step applies — its subject is already
    /// printed. Mirrors the four postfix arms of `print_expr`.
    fn print_postfix_suffix(&mut self, step: &Spanned<Node<'src>>) {
        match &step.0 {
            Node::MemberAccessor(_, member) => {
                if !matches!(member.0, Node::KeyVariant(..)) {
                    self.out.push('.');
                }
                self.print_expr(member);
            }
            Node::Index(_, index) => {
                self.out.push('[');
                self.print_expr(index);
                self.out.push(']');
            }
            Node::TryAssert(_) => self.out.push('!'),
            Node::Lifted(_) => self.out.push('?'),
            Node::Ascribe(_, type_) => self.print_ascription(type_),
            // `postfix_spine` yields only the five forms above.
            _ => self.decline(Some(step.1)),
        }
    }

    /// Prints `expr` as an operand (see [`Self::print_operand`]), handing an
    /// armed split down to it only when the operand needs no parentheses of its
    /// own — splitting inside parentheses would strand the closing paren on a
    /// continuation line. This is the single way the split reaches past a
    /// statement's prefix (`let x = const …`, `ret …`, `await …`) and into the
    /// left operand of a binary.
    /// The operands of a binary chain, flattened at ONE precedence level:
    /// `expr`'s left spine is walked while it keeps binding at `precedence`,
    /// and each step contributes the operator that joins it to what came
    /// before. The first entry carries no operator — it is the chain's head.
    ///
    /// One level, because the root of a binary tree is its LOWEST-precedence
    /// operator (that is what "binds loosest" means), and the lowest-precedence
    /// operator is where a reader expects the break. `a || b && c` flattens to
    /// `a` and `|| b && c`, never to three lines: the `&&` binds tighter and
    /// belongs on one of them. Operators of the SAME precedence flatten
    /// together (`a + b - c` is three lines), since a tier is one chain however
    /// many spellings it mixes.
    fn flatten_binary_chain<'ast>(
        expr: &'ast Spanned<Node<'src>>,
        precedence: u8,
        out: &mut Vec<(Option<BinaryOp>, &'ast Spanned<Node<'src>>)>,
    ) {
        if let Node::Binary(operator, left, right) = &expr.0
            && Self::binary_precedence(*operator) == precedence
        {
            Self::flatten_binary_chain(left, precedence, out);
            out.push((Some(*operator), right));
            return;
        }
        out.push((None, expr));
    }

    /// Prints a binary chain one operand per line, OPERATOR-LEADING and one
    /// indentation level in — rustfmt's shape, and the shape the hand-wrapped
    /// conditions in this tree were already written in before N55's reformat
    /// joined them (E147):
    ///
    /// ```text
    /// if text.contains(" ")
    ///     || text.contains("\"")
    ///     || text.contains("(")
    /// {
    /// ```
    ///
    /// The operator leads its line because that is what makes the chain
    /// scannable: every continuation line answers "and how does this join?"
    /// before it says anything else, and the operands line up under each other.
    ///
    /// Each operand's line is then measured in turn, exactly as a split list's
    /// element is: over budget, the operand rolls back and reprints with
    /// [`Split::Tail`] armed, so an operand that is itself a chain breaks with
    /// its own lines one level past this one.
    ///
    /// The operand minimums are the inline form's: `precedence` for the head
    /// (a left operand may re-bind at the same level) and `precedence + 1` for
    /// every operand after it, so the reprint reparses to the same tree —
    /// `a - (b - c)` keeps its parentheses.
    fn print_split_binary_chain(
        &mut self,
        operands: &[(Option<BinaryOp>, &Spanned<Node<'src>>)],
        precedence: u8,
        follows: bool,
    ) {
        // E321: a chain of three or more breaks at its operators and no more -
        // an operand that still runs its line out is left long rather than
        // breaking its own arguments.
        let blocked = std::mem::replace(&mut self.arguments_blocked, true);
        self.indent += 1;
        for (index, (operator, operand)) in operands.iter().enumerate() {
            if let Some(operator) = operator {
                self.line();
                self.out.push_str(binary_operator_symbol(*operator));
                self.out.push(' ');
            }
            let minimum = if index == 0 {
                precedence
            } else {
                precedence + 1
            };
            // E265: every operand after an operator follows it; the head
            // follows one only where the whole chain does.
            let follows_here = index > 0 || follows;
            if follows_here && self.print_bare_block_like(operand) {
                continue;
            }
            let spine_follows = follows_here
                && matches!(operand.0, Node::Binary(..))
                && Self::expression_precedence(&operand.0) >= minimum;
            let operand_start = self.out.len();
            let comment_cursor = self.cursor;
            self.operand_follows_operator = spine_follows;
            self.print_operand(operand, minimum);
            self.operand_follows_operator = false;
            if self.current_line_over_budget() {
                self.out.truncate(operand_start);
                self.cursor = comment_cursor;
                self.operand_follows_operator = spine_follows;
                self.print_split_operand(operand, minimum, Split::Tail);
                self.operand_follows_operator = false;
            }
        }
        self.indent -= 1;
        self.arguments_blocked = blocked;
    }

    /// Whether a member chain's last link is a CALL (`a.b()`, `a.b.c()`), so
    /// a call written after it applies to its result without parentheses.
    fn member_chain_ends_in_a_call(node: &Node<'src>) -> bool {
        match node {
            Node::MemberAccessor(_, member) => match &member.0 {
                Node::Call(..) => true,
                inner @ Node::MemberAccessor(..) => Self::member_chain_ends_in_a_call(inner),
                _ => false,
            },
            _ => false,
        }
    }

    /// A prefix operator's operand (`-`, `!`, `&`, `*`, `await`). An `if` or a
    /// `match` there is an ATOM to the parser — it ends at its own closing
    /// brace — so it prints bare, as written: `*if c { &a } else { &b }`.
    /// The operand rule would wrap it (both rank 0, the statement-like
    /// forms), and the added parentheses are token drift the net declines
    /// the whole file for (F81's fixture). A written group still reprints
    /// as one; everything else keeps the operand rule.
    fn print_prefix_operand(&mut self, operand: &Spanned<Node<'src>>, split: Split) {
        if matches!(operand.0, Node::If(_) | Node::Match(_, _)) {
            self.split = Split::Off;
            self.print_expr(operand);
        } else {
            self.print_split_operand(operand, 10, split);
        }
    }

    /// E265: an `if` or a `match` that FOLLOWS a binary operator — the right
    /// operand, or the left-most leaf of a right operand (`10 - if c { 1 }
    /// else { 0 } * 3`) — is an ATOM to the parser, exactly as after a prefix
    /// operator ([`Self::print_prefix_operand`]): it binds like any primary
    /// (`10 - match x { .. } - 2` is `(10 - m) - 2`). Only where it BEGINS an
    /// expression (a statement, a `let`'s value, an argument, an element, the
    /// inside of a group) is it complete at its closing brace, and there the
    /// operand rule's parentheses stay. So it prints bare, as written, and
    /// answers whether it did; the operand rule wrapped it (both rank 0), and
    /// the added parentheses were token drift the net declined the whole file
    /// for.
    fn print_bare_block_like(&mut self, operand: &Spanned<Node<'src>>) -> bool {
        if !matches!(operand.0, Node::If(_) | Node::Match(_, _)) {
            return false;
        }
        self.split = Split::Off;
        self.print_expr(operand);
        true
    }

    fn print_split_operand(&mut self, expr: &Spanned<Node<'src>>, minimum: u8, split: Split) {
        self.split = if Self::expression_precedence(&expr.0) >= minimum {
            split
        } else {
            Split::Off
        };
        self.print_operand(expr, minimum);
    }

    /// Prints the RIGHT operand of a binary expression, and — when the line it
    /// landed on then overflows the budget — rolls it back and reprints it with
    /// the split armed, so a breakable chain to the right of an operator breaks
    /// exactly as one to the left already does (`const (art_blob + style()` ⏎
    /// `.raw("left", "30%")` ⏎ …).
    ///
    /// This is the statement rule applied one operand in: print inline, measure
    /// the real line, reprint with the flag — never a prediction of what would
    /// fit, and never an AST test for what could break, so a reprint that finds
    /// nothing to split reproduces the inline bytes exactly. The left operand
    /// keeps winning when both could break, because it prints first and a left
    /// that broke puts this operand on a fresh continuation line, which is then
    /// measured on its own.
    ///
    /// What is measured is the line through this operand: whatever glues after
    /// it — the statement's terminator, the closing paren of an enclosing group
    /// — belongs to a construct that has not printed yet and is the caller's,
    /// exactly as for a chain link.
    fn print_split_right(&mut self, right: &Spanned<Node<'src>>, minimum: u8, split: Split) {
        if self.print_bare_block_like(right) {
            return;
        }
        // A binary right operand printed without parentheses follows this
        // operator, and so does its own left-most leaf.
        let follows =
            matches!(right.0, Node::Binary(..)) && Self::expression_precedence(&right.0) >= minimum;
        if split == Split::Off {
            self.operand_follows_operator = follows;
            self.print_operand(right, minimum);
            self.operand_follows_operator = false;
            return;
        }
        let right_start = self.out.len();
        let comment_cursor = self.cursor;
        self.operand_follows_operator = follows;
        self.print_operand(right, minimum);
        self.operand_follows_operator = false;
        if self.current_line_over_budget() {
            self.out.truncate(right_start);
            self.cursor = comment_cursor;
            self.operand_follows_operator = follows;
            self.print_split_operand(right, minimum, split);
            self.operand_follows_operator = false;
        }
    }

    /// A binary's LEFT operand: under the operand rule, except where the binary
    /// itself follows an operator ([`Self::operand_follows_operator`]) — then
    /// its left operand does too, so an `if`/`match` there prints bare and an
    /// unwrapped binary there passes the fact on down the spine.
    fn print_left_operand(
        &mut self,
        left: &Spanned<Node<'src>>,
        minimum: u8,
        split: Split,
        follows: bool,
    ) {
        if follows && self.print_bare_block_like(left) {
            return;
        }
        self.operand_follows_operator = follows
            && matches!(left.0, Node::Binary(..))
            && Self::expression_precedence(&left.0) >= minimum;
        self.print_split_operand(left, minimum, split);
        self.operand_follows_operator = false;
    }

    /// Prints a comma-separated list of macro arguments, each reprinted VERBATIM
    /// from its source span. A macro's arguments are syntax (the parser keeps only
    /// their spans, not a tree), so — like an interpolated string — they are
    /// recovered from the source text rather than rebuilt. Whitespace inside an
    /// argument is preserved; the separator is normalized to `, `.
    fn print_argument_spans(&mut self, argument_spans: &[Span]) {
        for (index, span) in argument_spans.iter().enumerate() {
            if index > 0 {
                self.out.push_str(", ");
            }
            let range = span.into_range();
            self.out.push_str(&self.source[range]);
        }
    }

    /// Prints a comma-separated expression list (list/tuple elements) inline.
    fn print_expression_list(&mut self, elements: &[Spanned<Node<'src>>]) {
        for (index, element) in elements.iter().enumerate() {
            if index > 0 {
                self.out.push_str(", ");
            }
            self.print_expr(element);
        }
    }

    /// Prints a call's arguments inline, handing an armed [`Split::Tail`] to the
    /// LAST argument and only that one. A call's layout hangs off its final
    /// argument — that is the universal builder/DSL convention (`.child(<tree>)`,
    /// `footer_column("title", [<elements>])`), and it is what lets the descent
    /// walk `.child(footer_column(t, [..]))` down to the list. An earlier
    /// argument that is the over-budget cause keeps the pre-recursion behavior:
    /// the line stays long, because breaking there needs argument-list layout.
    /// A [`Split::Statement`] arming stops here too — a chain nested in an
    /// argument of a statement that is not itself a chain stays inline.
    /// `head`, when present, replaces the FIRST argument with its own operands
    /// printed as a `+` sum — the canonical order of an `on` head's condition
    /// values (A95 S3). Every other argument prints exactly as it always did.
    fn print_call_arguments(
        &mut self,
        arguments: &[Spanned<Node<'src>>],
        split: Split,
        head: Option<&[&Spanned<Node<'src>>]>,
    ) -> (Vec<usize>, Option<usize>) {
        let mut starts = Vec::with_capacity(arguments.len());
        let mut cut = None;
        for (index, argument) in arguments.iter().enumerate() {
            if index > 0 {
                self.out.push_str(", ");
            }
            starts.push(self.out.len());
            let splits_before = self.width_element_splits;
            // Either permission descends through the LAST argument
            // (`proposal/argument-tail-descent.md`). Only the last: R5 stands,
            // so an earlier argument that is the over-budget cause still leaves
            // a long line.
            if split != Split::Off && index + 1 == arguments.len() {
                self.split = Split::Tail;
            }
            self.print_call_argument(index, argument, head);
            // An element literal cut mid-literal inside an argument that is not
            // the descent's own (the last, under a permission).
            let descends = split != Split::Off && index + 1 == arguments.len();
            if cut.is_none() && !descends && self.width_element_splits > splits_before {
                cut = Some(index);
            }
        }
        (starts, cut)
    }

    /// One call argument. An `on` head's first argument prints its condition
    /// values in the canonical order (A95 S3), in the inline and the split
    /// layout alike.
    fn print_call_argument(
        &mut self,
        index: usize,
        argument: &Spanned<Node<'src>>,
        head: Option<&[&Spanned<Node<'src>>]>,
    ) {
        match head {
            Some(values) if index == 0 => {
                let precedence = Self::binary_precedence(BinaryOp::Add);
                for (at, value) in values.iter().enumerate() {
                    if at > 0 {
                        self.out.push_str(" + ");
                    }
                    self.print_operand(value, precedence + 1);
                }
            }
            _ => self.print_expr(argument),
        }
    }

    /// The output offset where the FIRST line of the rendering containing `from`
    /// passes [`LINE_BUDGET`], or `usize::MAX` when it never does. Names the
    /// construct that ran the line out (E314).
    fn budget_crossing(&self, from: usize) -> usize {
        let line_start = self.out[..from]
            .rfind('\n')
            .map_or(0, |newline| newline + 1);
        let mut width = 0;
        for (at, character) in self.out[line_start..].char_indices() {
            if character == '\n' {
                break;
            }
            width += if character == '\t' { TAB_COLUMNS } else { 1 };
            if width > LINE_BUDGET {
                return line_start + at;
            }
        }
        usize::MAX
    }

    /// Whether the line holding the output offset `at` is already over the
    /// budget up to `at` - the text before an argument list's first argument.
    fn opening_line_over_budget(&self, at: usize) -> bool {
        let line_start = self.out[..at].rfind('\n').map_or(0, |newline| newline + 1);
        display_width(&self.out[line_start..at]) > LINE_BUDGET
    }

    /// Whether the first argument line of a split argument list that began at
    /// output offset `from` is over budget.
    fn split_arguments_overflow(&self, from: usize) -> bool {
        self.out[from..]
            .split('\n')
            .nth(1)
            .is_some_and(|line| display_width(line) > LINE_BUDGET)
    }

    /// A call's arguments in split form (E314): `(` closes the line that opened
    /// the call, every argument takes its own line one level in with a trailing
    /// comma, and `)` returns to the call's indent. Each argument's line is
    /// measured in turn, and over budget the argument rolls back and reprints
    /// with [`Split::Tail`] armed, exactly as a split list's elements do.
    /// `cause` is the argument that ran the inline line out: it breaks whether
    /// or not its own line fits, so the construct that overflowed is the one
    /// that opens up (a list literal breaks one element per line).
    fn print_split_call_arguments(
        &mut self,
        arguments: &Spanned<Vec<Spanned<Node<'src>>>>,
        cause: Option<usize>,
        head: Option<&[&Spanned<Node<'src>>]>,
    ) {
        let blocked = std::mem::replace(&mut self.arguments_blocked, false);
        self.indent += 1;
        let mut prev_end = arguments.1.into_range().start;
        for (index, argument) in arguments.0.iter().enumerate() {
            let argument_start = self.out.len();
            let comment_cursor = self.cursor;
            self.flush_element_comments(argument.1.into_range().start, prev_end);
            self.line();
            let line_start = self.out.len();
            if cause == Some(index) {
                self.split = Split::Tail;
            }
            self.print_call_argument(index, argument, head);
            self.out.push(',');
            if cause != Some(index) && self.over_line_budget(line_start) {
                self.out.truncate(argument_start);
                self.cursor = comment_cursor;
                self.flush_element_comments(argument.1.into_range().start, prev_end);
                self.line();
                self.split = Split::Tail;
                self.print_call_argument(index, argument, head);
                self.out.push(',');
            }
            prev_end = argument.1.into_range().end;
        }
        self.indent -= 1;
        self.line();
        self.arguments_blocked = blocked;
    }

    /// If `expr`'s source span is an `i"..."` interpolated string — which the
    /// lexer rewrites into a parenthesized `("" + parts..)` concatenation before
    /// parsing, with every produced token sharing the literal's span — return the
    /// literal's original source text. Reprinting that verbatim is exact;
    /// rebuilding it from the expanded AST would have to re-derive the lexer's
    /// brace/quote escaping.
    fn interpolated_source(&self, expr: &Spanned<Node<'src>>) -> Option<&'src str> {
        let range = expr.1.into_range();
        if self.source.get(range.start..range.start + 2) != Some("i\"") {
            return None;
        }
        // A concatenation's span ends at the last token IT consumed — which, when
        // the literal ends with a hole, is the hole's `}` and not the literal's
        // closing delimiter (the wrapper `)` belongs to the group the parser
        // dissolves). So the span's end may fall SHORT, and the real close has to
        // be recovered from the source.
        //
        // Only ever EXTEND, never shorten. This function is consulted for every
        // expression node, and a node whose span merely STARTS at an i-string is
        // not necessarily the literal: `i"…" + "t"`, `i"…".len()` and every other
        // left-headed compound share that start. Shortening one to the literal
        // drops the rest of the expression's tokens, the safety net sees a token
        // stream that no longer matches, and `format` returns the whole FILE's
        // original bytes — a silent whole-file bail that `--check` calls clean.
        // Taking the larger end keeps the property the single-quoted arms always
        // had: the slice is the whole expression's source, uncanonicalized but
        // token-complete.
        let end = if self.source.get(range.start..range.start + 4) == Some("i\"\"\"") {
            // The triple-quoted body is raw and runs to the first `"""` (backlog
            // H7 — the same scan the lexer makes).
            let body_start = range.start + 4;
            let close = body_start + self.source.get(body_start..)?.find("\"\"\"")? + 3;
            close.max(range.end)
        } else if self.source.as_bytes().get(range.end) == Some(&b'"') {
            // The single-quoted form is short by exactly its closing quote.
            range.end + 1
        } else {
            range.end
        };
        self.source.get(range.start..end)
    }

    /// Prints any expression. Declines forms not yet handled.
    fn print_expr(&mut self, expr: &Spanned<Node<'src>>) {
        // Take the pending split permission here, so that every form *drops* it
        // by default and only the arms below re-arm it explicitly (via
        // `print_split_operand` for the operand that continues the measured
        // line, `print_call_arguments` for the tail descent). Forgetting one of
        // those can only lose a split, never produce one where the width rule
        // says there should be none.
        let split = std::mem::take(&mut self.split);
        if let Some(interpolated) = self.interpolated_source(expr) {
            self.out.push_str(interpolated);
            return;
        }
        // Two doors into the split form: the width rule armed a split, or the
        // chain carries a `})` seam (`proposal/chain-seam-split.md`).
        let call_links = Self::chain_call_links(expr);
        if call_links >= 2
            && (split != Split::Off
                || self.chain_has_comment_between_links(expr)
                || self.chain_has_spanning_seam(expr)
                || self.chain_overflows_with_atomic_elements(expr))
        {
            self.print_split_chain(expr);
            return;
        }
        // A third door (B571 §10): ascriptions on more than one stage put each
        // stage on its own line, the ascription closing it.
        if call_links >= 1 && Self::chain_ascriptions(expr) >= 2 {
            self.print_split_chain(expr);
            return;
        }
        // A `style()` builder chain that the canonical order PERMUTES cannot go
        // through the recursive `MemberAccessor` arm below, which prints the
        // spine in its written order. It gets the same inline rendering, link by
        // link, off the sorted spine. A chain the order leaves alone falls
        // through untouched, so nothing else in the formatter moves.
        if let Some(links) = self.style_sorted_links(expr) {
            self.print_inline_chain(expr, &links, split);
            return;
        }
        // The width door for a ONE-link chain (E137). Measured, not predicted,
        // like every other width decision: the inline form is printed first —
        // with the permission handed to the link, so the argument-tail descent
        // still reaches whatever is inside it — and only if the FIRST line is
        // still over budget does the link roll back onto a line of its own.
        //
        // That order is what keeps `raw.map(|entry| Entry { … })` reading the
        // way it should. The struct literal breaks where it is, under a `raw.map(`
        // that fits; splitting the chain first would put `raw` alone on a line
        // and buy nothing. `combine(x).map(|…| a.b().c())` measures the other
        // way — 105 columns with the closure broken — and takes the link's own
        // line, which is what finally gives the closure body somewhere to indent
        // into.
        if split != Split::Off
            && call_links == 1
            && (Self::breaks_as_a_single_link(expr)
                || (!self.arguments_blocked && Self::has_call_subject(expr)))
        {
            let (subject, spine) = Self::postfix_spine(expr);
            let start = self.out.len();
            let comment_cursor = self.cursor;
            // E314: a call subject that is itself cut (over the budget, or an
            // element in its arguments broken mid-literal) takes the split
            // chain at once — its arguments break, the link follows below.
            let subject_cut = Self::has_call_subject(expr) && self.subject_needs_split(subject);
            if !subject_cut {
                // The link's own arguments do not break inside this attempt:
                // the chain's split is the first refusal (E314).
                let blocked = std::mem::replace(&mut self.arguments_blocked, true);
                self.print_inline_chain(expr, &spine, split);
                self.arguments_blocked = blocked;
                if !self.first_line_over_budget(start) {
                    return;
                }
                self.out.truncate(start);
                self.cursor = comment_cursor;
            }
            self.print_split_chain(expr);
            return;
        }
        // E354: a chain whose RECEIVER is a struct or list literal —
        // `Body { .. }.size()`, `[a, b].len()`. The recursive arm below prints
        // the receiver with the permission dropped, so the literal stayed one
        // line at any width. Measured like the rest: the inline form first,
        // and only if its first line is still over budget does the receiver
        // break as it breaks standing alone, one field (or element) per line,
        // with the postfixes glued after its closing brace. A chain the doors
        // above split (two links, or one whose last argument is a closure)
        // never reaches here.
        if split != Split::Off && Self::has_literal_subject(expr) {
            let (subject, spine) = Self::postfix_spine(expr);
            let start = self.out.len();
            let comment_cursor = self.cursor;
            self.print_inline_chain(expr, &spine, split);
            if !self.first_line_over_budget(start) {
                return;
            }
            self.out.truncate(start);
            self.cursor = comment_cursor;
            self.split = Split::Tail;
            self.print_postfix_subject(subject);
            for (at, step) in spine.iter().enumerate() {
                self.split = if at + 1 == spine.len() {
                    split
                } else {
                    Split::Off
                };
                self.print_postfix_suffix(step);
            }
            self.split = Split::Off;
            return;
        }
        match &expr.0 {
            // B711 S3a: a key's variant step, the member of its access —
            // `::Rect.0` (the access prints no dot before it).
            Node::KeyVariant((name, _), position) => {
                self.out.push_str("::");
                self.out.push_str(name);
                if let Some((digits, _)) = position {
                    self.out.push('.');
                    self.out.push_str(digits);
                }
            }
            Node::Number(whole, fraction, suffix) => {
                self.out.push_str(whole);
                if let Some(fraction) = fraction {
                    self.out.push('.');
                    self.out.push_str(fraction);
                }
                if let Some(suffix) = suffix {
                    self.out.push_str(suffix);
                }
            }
            Node::String(text) => {
                self.out.push('"');
                self.out.push_str(text);
                self.out.push('"');
            }
            // A triple-quoted string reprints VERBATIM: its inner whitespace is
            // semantic (the closing delimiter's indentation is the trim prefix),
            // so the formatter must never re-indent it.
            Node::MultilineString(text) => {
                self.out.push_str("\"\"\"");
                self.out.push_str(text);
                self.out.push_str("\"\"\"");
            }
            Node::Bool(value) => self.out.push_str(if *value { "true" } else { "false" }),
            Node::Null => self.out.push_str("null"),
            // `void` written as a value prints as `void`. The parser also
            // SYNTHESIZES a `Void` for a block that ends without a tail
            // expression, and that one is not text — it prints as nothing. The
            // two are told apart by span: a synthesized tail is zero-width at the
            // block's end, a written `void` covers its four characters. Printing
            // both as nothing dropped the argument from `Verdict::Bad(void)`,
            // which the safety net then caught as token drift — silently
            // returning `option.vl` unformatted, forever.
            Node::Void => {
                if !expr.1.into_range().is_empty() {
                    self.out.push_str("void");
                }
            }
            Node::Accessor(name) => self.out.push_str(name),
            // A171: `[i32; 3]` heading a `::` path — the one place an
            // expression holds an array TYPE — prints as the type it is.
            Node::ArrayType(..) => self.print_type(&expr.0),
            Node::AccessorWithGenerics(name, arguments) => {
                self.out.push_str(name);
                self.out.push('<');
                for (index, (argument, _)) in arguments.0.iter().enumerate() {
                    if index > 0 {
                        self.out.push_str(", ");
                    }
                    self.print_type(argument);
                }
                self.out.push('>');
            }
            Node::MemberAccessor(subject, member) => {
                // E337: `f(a, b, c).field;` - the field is the postfix, one
                // dot and its name after the call.
                let entered = match &member.0 {
                    Node::Accessor(name) => {
                        self.enter_postfix_subject(expr, subject, split, 1 + display_width(name))
                    }
                    _ => None,
                };
                self.print_postfix_subject(subject);
                self.leave_postfix_subject(entered);
                if !matches!(member.0, Node::KeyVariant(..)) {
                    self.out.push('.');
                }
                // The callee of `list.push(…)` IS the member, so a permission
                // dropped here never reaches the call's arguments — which made
                // a method call's tail unreachable from statement level however
                // far `print_call_arguments` was widened.
                self.split = split;
                self.print_expr(member);
            }
            // An expression path never carries generic arguments on its member
            // (they belong to the call that follows), so there are none to print
            // here; the type printer below has the arm that does.
            Node::StaticAccessor(subject, member, _) => {
                self.print_operand(subject, 100);
                self.out.push_str("::");
                self.out.push_str(member);
            }
            Node::Index(subject, index) => {
                self.print_postfix_subject(subject);
                self.out.push('[');
                self.print_expr(index);
                self.out.push(']');
            }
            Node::Call(callee, generic_arguments, arguments) => {
                let call_start = self.out.len();
                // A call binds tighter than `.`, so `a.b(c)` parses as
                // `a.(b(c))`. To call the *result* of a member access the
                // callee must be parenthesized — `(a.b)(c)` — or it reparses wrong.
                // A `?.` lift chain likewise absorbs a following call into its
                // continuation, so a `Lift` callee needs its own parens: `(a?.b)()`.
                //
                // An INDEX is not one of them (E252): `adders[2](30)` and
                // `h.fs[0](30)` parse as a call OF the index — the postfix
                // chain reads `[..]` and then `(..)` on its result — so the
                // index prints as written. The parens it used to gain made the
                // net decline the file. A grouped callee the author wrote,
                // `(h.fs[0])(30)`, is a `LiftGroup` and prints its own.
                //
                // A member chain that already ENDS in a call is the exception:
                // `kept.read()(2)` calls the result of `kept.read()`, which is
                // what the postfix chain reads anyway, so it prints as written
                // rather than as `(kept.read())(2)`, which the net declined.
                if matches!(callee.0, Node::MemberAccessor(_, _) | Node::Lift(_, _))
                    && !Self::member_chain_ends_in_a_call(&callee.0)
                {
                    self.out.push('(');
                    self.print_expr(callee);
                    self.out.push(')');
                } else {
                    self.print_operand(callee, 100);
                }
                if let Some((generic_arguments, _)) = generic_arguments {
                    self.out.push('<');
                    for (index, (argument, _)) in generic_arguments.iter().enumerate() {
                        if index > 0 {
                            self.out.push_str(", ");
                        }
                        self.print_type(argument);
                    }
                    self.out.push('>');
                }
                // An `on` head's condition values print in the canonical order,
                // not the written one (A95 S3) — the same rule a `style()`
                // chain's links follow, one level down.
                let head = matches!(callee.0, Node::Accessor("on"))
                    .then(|| arguments.0.first())
                    .flatten()
                    .and_then(|first| self.sorted_condition_values(first));
                self.out.push('(');
                let arguments_start = self.out.len();
                let arguments_cursor = self.cursor;
                let blocked = std::mem::replace(&mut self.arguments_blocked, true);
                let (starts, cut) = self.print_call_arguments(&arguments.0, split, head.as_deref());
                self.arguments_blocked = blocked;
                self.out.push(')');
                // E314: the last argument carries the inline descent, so an
                // EARLIER argument that runs the line out used to leave the line
                // long. When the first line is still over budget after the
                // descent, the arguments take a line each instead.
                if split != Split::Off
                    && !blocked
                    && !arguments.0.is_empty()
                    && (cut.is_some()
                        || self.first_line_over_budget_by(call_start, self.terminator_after(expr)))
                {
                    let crossing = self.budget_crossing(call_start);
                    let cause = cut.or_else(|| starts.iter().rposition(|start| *start <= crossing));
                    let inline_text = self.out[arguments_start..].to_string();
                    let inline_cursor = self.cursor;
                    self.out.truncate(arguments_start);
                    self.cursor = arguments_cursor;
                    self.print_split_call_arguments(arguments, cause, head.as_deref());
                    // A lone argument that is still too wide on a line of its
                    // own gained nothing from the split (`pt("<a paragraph>")`):
                    // the inline rendering stands.
                    //
                    // Nor does a call whose OPENING line - everything up to the
                    // `(` - already runs the line out (a closure's parameters, a
                    // long `let` head): the arguments break for nothing.
                    if (arguments.0.len() == 1 && self.split_arguments_overflow(arguments_start))
                        || self.opening_line_over_budget(arguments_start)
                    {
                        self.out.truncate(arguments_start);
                        self.out.push_str(&inline_text);
                        self.cursor = inline_cursor;
                    } else {
                        self.out.push(')');
                    }
                }
            }
            Node::Binary(operator, left, right) => {
                let follows = std::mem::take(&mut self.operand_follows_operator);
                let precedence = Self::binary_precedence(*operator);
                let chain_start = self.out.len();
                let chain_cursor = self.cursor;
                let left_start = self.out.len();
                // E314: a chain of three or more operands breaks at its own
                // operators before any call among them breaks its arguments.
                let blocked = self.arguments_blocked;
                if split != Split::Off && !blocked {
                    let mut operands = Vec::new();
                    Self::flatten_binary_chain(expr, precedence, &mut operands);
                    self.arguments_blocked = operands.len() >= 3;
                }
                self.print_left_operand(left, precedence, split, follows);
                // A split that broke the left operand across lines continues
                // here: the operator and the right operand take their own line
                // at the links' indentation (`…margin(space(0))` ⏎ `+ reveal`).
                // The split is the only thing that can have introduced a break —
                // a line whose inline rendering already spanned lines never
                // splits. The indent stays raised for the right operand, so a
                // break of its OWN lands one level past that continuation line.
                let continued = split != Split::Off && self.out[left_start..].contains('\n');
                if continued {
                    self.indent += 1;
                    self.line();
                } else {
                    self.out.push(' ');
                }
                self.out.push_str(binary_operator_symbol(*operator));
                self.out.push(' ');
                self.print_split_right(right, precedence + 1, split);
                self.arguments_blocked = blocked;
                if continued {
                    self.indent -= 1;
                }
                // E147: the chain itself is the last thing that can break. The
                // operand splits above got first refusal — a chain or a literal
                // to one side of the operator breaks where it stands, and that
                // is usually the better layout — and only when the line is
                // STILL over budget does the chain break at its own operator.
                //
                // Two operators is the threshold, E137's rule one construct
                // over: one link is not a chain, and neither is one operator.
                // `base + s.aa("<90 columns>")` has nowhere useful to go —
                // breaking it buys a line and leaves the operand just as wide —
                // while `a || b || c` is a list of conditions and reads as one.
                if split != Split::Off && !self.probing && self.first_line_over_budget(chain_start)
                {
                    let mut operands = Vec::new();
                    Self::flatten_binary_chain(expr, precedence, &mut operands);
                    if operands.len() >= 3 {
                        self.out.truncate(chain_start);
                        self.cursor = chain_cursor;
                        self.print_split_binary_chain(&operands, precedence, follows);
                    }
                }
            }
            // A prefix operator (`-x`, `!x`, `&x`, `*x`, `await x`) binds tighter
            // than every binary operator (the parser recurses on the unary chain
            // for the operand), so a binary operand must be parenthesized to
            // reparse the same way — `-(2 + 3)`, not `-2 + 3`. Operand minimum 10
            // (the prefix tier in `expression_precedence`) wraps every binary
            // (precedence 0–9) while leaving a nested prefix (`- -x`) and atoms
            // unwrapped.
            Node::Unary(operator, operand) => {
                self.out.push(*operator);
                self.print_prefix_operand(operand, split);
            }
            Node::TryAssert(subject) => {
                let entered = self.enter_postfix_subject(expr, subject, split, 1);
                self.print_operand(subject, 100);
                self.leave_postfix_subject(entered);
                self.out.push('!');
            }
            // `value as T` (B571): a chain-tier postfix. A block-like value
            // (`match .. { .. } as T`, Q4) prints bare — the ascription after
            // its brace is the form's own continuation, on the brace's line.
            Node::Ascribe(value, type_) => {
                if crate::parsing::is_block_like(&value.0) {
                    self.print_expr(value);
                } else {
                    self.print_operand(value, 100);
                }
                self.print_ascription(type_);
            }
            Node::Lift(subject, continuation) => {
                // `a?.b.c`: the subject, `?`, then the continuation — whose
                // innermost `LiftBinder` prints nothing, so its leading
                // `.member` renders right after the `?`.
                self.print_operand(subject, 100);
                self.out.push('?');
                self.print_expr(continuation);
            }
            Node::LiftBinder => {}
            // A bare-`?` expression-lifting mark — the formatter parses raw
            // trees (the region rewrite runs only at the analyzer's entry),
            // so the mark prints back exactly as written.
            Node::Lifted(subject) => {
                let entered = self.enter_postfix_subject(expr, subject, split, 1);
                self.print_operand(subject, 100);
                self.leave_postfix_subject(entered);
                self.out.push('?');
            }
            // A recorded paren group — the parentheses were written, so they
            // reprint as written. (The formatter parses in group-preserving
            // mode, so this covers every `(…)`, not only the region-delimiting
            // ones the compiler's parse records.) An armed split is handed to
            // the interior: the group is the source's own, so the chain inside
            // it breaks and the closing paren glues after the last line —
            // unlike a paren the PRINTER adds, which `print_split_operand`
            // refuses to split inside.
            Node::LiftGroup(inner) => {
                self.out.push('(');
                self.split = split;
                self.print_expr(inner);
                self.out.push(')');
            }
            // Rewrite output — never present in the formatter's raw parse.
            Node::LiftRegion(..) | Node::LiftHole(_) => {
                unreachable!("lift regions exist only after the analyzer-entry rewrite")
            }
            Node::Reference(mutable, operand) => {
                self.out.push('&');
                if *mutable {
                    self.out.push_str("mut ");
                }
                self.print_prefix_operand(operand, split);
            }
            Node::Dereference(operand) => {
                self.out.push('*');
                self.print_prefix_operand(operand, split);
            }
            // `..e` — a tuple-value spread (variadic-generics.md §T). The operand
            // is printed WITHOUT the operand rule's parentheses: `..` takes the
            // whole following expression in the parser, so a wrap would be token
            // drift, not a faithful reprint. The split is handed down so a long
            // spread operand still breaks.
            Node::Spread(operand) => {
                self.out.push_str("..");
                self.split = split;
                self.print_expr(operand);
            }
            Node::Await(operand) => {
                self.out.push_str("await ");
                self.print_prefix_operand(operand, split);
            }
            Node::Async(operand) => {
                self.out.push_str("async ");
                self.print_split_operand(operand, 0, split);
            }
            // Weak precedence: `const` captures everything to its right, so
            // the inner expression never needs wrapping; as an OPERAND the
            // whole `const ..` is parenthesized (precedence 0 above).
            Node::Const(inner) => {
                self.out.push_str("const ");
                self.print_split_operand(inner, 0, split);
            }
            Node::Let(name, declared_type, value, mutable, lazy, labels) => {
                // E221: a module binding's labels, each on its own line above
                // it, as a function's are.
                self.print_item_labels(labels);
                // `lazy` precedes the binder word, as it does on a parameter
                // (lazy.md §2). It is a keyword with no node of its own beyond
                // the flag, so dropping it here would silently turn a deferred
                // initializer into a load-time one.
                if *lazy {
                    self.out.push_str("lazy ");
                }
                self.out.push_str(if *mutable { "mut " } else { "let " });
                self.out.push_str(name.0);
                if let Some(declared_type) = declared_type {
                    self.out.push_str(": ");
                    self.print_type(&declared_type.0);
                }
                if let Some(value) = value {
                    self.out.push_str(" = ");
                    self.print_split_operand(value, 0, split);
                }
            }
            // `let (a, b) = …` / `mut [x, y] = …` — a destructuring binding. As
            // `Let`, but the bound name is an irrefutable tuple/array binder
            // (a name, or a nesting of them) printed by `print_binder`.
            Node::LetDestructure(pattern, declared_type, value, mutable) => {
                self.out.push_str(if *mutable { "mut " } else { "let " });
                self.print_binder(&pattern.0);
                if let Some(declared_type) = declared_type {
                    self.out.push_str(": ");
                    self.print_type(&declared_type.0);
                }
                if let Some(value) = value {
                    self.out.push_str(" = ");
                    self.print_split_operand(value, 0, split);
                }
            }
            Node::Assign(target, operator, value) => {
                self.print_expr(target);
                self.out.push(' ');
                if let Some(operator) = operator {
                    self.out.push_str(binary_operator_symbol(*operator));
                }
                self.out.push_str("= ");
                self.print_split_operand(value, 0, split);
            }
            Node::If(NodeIfBranch::If(if_)) if matches!(if_.spelling, IfSpelling::Then { .. }) => {
                self.print_then_form(if_, split)
            }
            Node::If(branch) => self.print_if_branch(branch, split),
            Node::Match(subject, legs) => {
                self.out.push_str("match ");
                // The SUBJECT continues the measured line — `match <subject> {`
                // is one line, and the subject is the only thing on it with a
                // layout of its own — so it takes the split permission, exactly
                // as an `if` condition does (E147, extended by E150 rule B).
                // Without this an over-budget `match` had nowhere to break.
                self.split = split;
                self.print_expr(subject);
                self.out.push_str(" {");
                self.indent += 1;
                let mut prev_end = legs.1.into_range().start + 1;
                for leg in &legs.0 {
                    let (patterns, _, body) = leg;
                    let start = patterns
                        .first()
                        .map(|(_, span)| span.into_range().start)
                        .unwrap_or(prev_end);
                    let after_comments = self.flush_comments_before(start, prev_end);
                    if self.has_blank_between(after_comments, start) {
                        self.blank_line();
                    }
                    self.line();
                    // The arm separator comma is optional and not kept in the AST
                    // (the corpus mixes `=> { .. },` and `=> { .. }`), so preserve
                    // whatever the source had to round-trip either style faithfully.
                    let body_end = body.1.into_range().end;
                    let comma = self.source_has_comma_at(body_end);
                    let leg_start = self.out.len();
                    let leg_cursor = self.cursor;
                    self.print_match_leg(leg, Split::Off);
                    if comma {
                        self.out.push(',');
                    }
                    // A leg's line is a measured line, exactly as a split list's
                    // element is: over budget, the leg rolls back and reprints
                    // with the split armed, so its BODY has somewhere to break.
                    // The patterns and the guard are not layout sites — the
                    // permission reaches the body and nothing else.
                    if self.over_line_budget(leg_start) {
                        self.out.truncate(leg_start);
                        self.cursor = leg_cursor;
                        self.print_match_leg(leg, Split::Tail);
                        if comma {
                            self.out.push(',');
                        }
                    }
                    self.flush_trailing_comment(body_end);
                    prev_end = body_end;
                }
                self.flush_comments_before(legs.1.into_range().end, prev_end);
                self.indent -= 1;
                self.line();
                self.out.push('}');
            }
            Node::For(condition, body) => {
                self.out.push_str("for");
                if let Some(condition) = condition {
                    self.out.push(' ');
                    // `for <condition> {` — vilan's `while` — is one measured
                    // line whose only layout site is the condition, so the
                    // condition takes the split permission the `if` condition
                    // takes (E147, extended by E150 rule B). A bare `for {` has
                    // no condition and nothing to hand it to.
                    self.split = split;
                    self.print_expr(condition);
                }
                self.out.push(' ');
                self.print_block(body);
            }
            Node::ForIn(binder, iterable, body) => {
                self.out.push_str("for ");
                // The binder is `let`'s (B368), so it prints through the same
                // `print_binder` a destructuring `let` uses: a name, or a
                // tuple/array of them.
                self.print_binder(&binder.0);
                self.out.push_str(" in ");
                // `for <binder> in <iterable> {` is one measured line, and the
                // ITERABLE is the only thing on it with a layout of its own —
                // the binder is a name or a flat binder — so it takes the split
                // permission the
                // `for` condition and the `match` subject take (E147, E150
                // rule B, E154). E150 rule B reached the two block-bearing
                // heads it was written for and left the third sibling alone,
                // so an over-budget iterable had nowhere to break at all.
                self.split = split;
                self.print_expr(iterable);
                self.out.push(' ');
                self.print_block(body);
            }
            Node::FuncReturn(value) => {
                self.out.push_str("ret");
                if let Some(value) = value {
                    self.out.push(' ');
                    self.print_split_operand(value, 0, split);
                }
            }
            Node::Jump(target) => {
                self.out.push_str("jump ");
                self.out.push_str(target);
            }
            Node::Block(block) => self.print_block(block),
            // `macro { .. }` — an anonymous immediately-expanded macro. Legal in
            // both item and expression position; the body is a statement block.
            Node::MacroBlock(body) => {
                self.out.push_str("macro ");
                self.print_block(body);
            }
            // `macro name(args)` — a macro invocation (item or expression
            // position). The arguments are SYNTAX — reprinted verbatim from their
            // source spans, never rebuilt from a parsed tree (only spans are kept).
            Node::MacroInvocation(name, _name_span, argument_spans) => {
                self.out.push_str("macro ");
                self.out.push_str(name);
                self.out.push('(');
                self.print_argument_spans(argument_spans);
                self.out.push(')');
            }
            Node::StructInitializer(namespace, name, generic_arguments, fields, _) => {
                // The path as written (B190) — the namespace spine, then the
                // name. The printer BAILS on a form it does not know, falling
                // the whole file back to its source silently, so a qualified
                // literal without this would have stopped being formatted.
                for segment in namespace {
                    self.out.push_str(segment);
                    self.out.push_str("::");
                }
                self.out.push_str(name.0);
                if let Some((generic_arguments, _)) = generic_arguments.as_deref() {
                    self.out.push('<');
                    for (index, (argument, _)) in generic_arguments.iter().enumerate() {
                        if index > 0 {
                            self.out.push_str(", ");
                        }
                        self.print_type(argument);
                    }
                    self.out.push('>');
                }
                // A struct literal whose line overflowed the budget breaks one
                // field per line (see [`Self::print_split_struct`]); one that
                // fits stays inline, WITHOUT a trailing comma, exactly as
                // before. An empty literal never breaks — `{⏎}` buys a line and
                // nothing else.
                let field_spans: Vec<Span> = fields.0.iter().map(|field| field.1).collect();
                if fields.0.is_empty() {
                    self.out.push_str(" {}");
                } else if split != Split::Off
                    || self.comment_outside_elements(fields.1, &field_spans)
                    || self.comment_inside_a_field(&fields.0)
                    || self.any_field_spans_lines(&fields.0)
                {
                    self.print_split_struct(&fields.0, fields.1.into_range().start);
                } else {
                    self.out.push_str(" { ");
                    for (index, ((field_name, value), _)) in fields.0.iter().enumerate() {
                        if index > 0 {
                            self.out.push_str(", ");
                        }
                        self.print_struct_field(field_name, value);
                    }
                    self.out.push_str(" }");
                }
            }
            // A list literal whose line overflowed the budget breaks one element
            // per line (see [`Self::print_split_list`]); one that fits stays
            // inline, WITHOUT a trailing comma, exactly as before. An empty list
            // never breaks — `[⏎]` buys a line and nothing else.
            Node::List(elements) => {
                let element_spans: Vec<Span> = elements.iter().map(|element| element.1).collect();
                if !elements.is_empty()
                    && (split != Split::Off
                        || self.comment_outside_elements(expr.1, &element_spans)
                        || self.any_element_spans_lines(elements))
                {
                    self.print_split_list(elements, expr.1.into_range().start);
                } else {
                    self.out.push('[');
                    self.print_expression_list(elements);
                    self.out.push(']');
                }
            }
            // `[value; n]` — a fixed-length array repeat literal (proposal/
            // fixed-arrays.md): the value copied into each of `n` slots. `; ` is
            // the canonical spelling of the length separator.
            Node::Repeat(value, length) => {
                self.out.push('[');
                self.print_expr(value);
                self.out.push_str("; ");
                self.print_expr(length);
                self.out.push(']');
            }
            Node::Tuple(elements) => {
                let forced = std::mem::take(&mut self.tuple_forced) && elements.len() >= 2;
                let start = self.out.len();
                let comment_cursor = self.cursor;
                self.out.push('(');
                self.print_expression_list(elements);
                self.out.push(')');
                // E314: a tuple slot that runs the line out takes the tuple
                // apart, one element per line, so an element literal inside it
                // splits whole at its own line rather than mid-line.
                if forced
                    || (split != Split::Off
                        && elements.len() >= 2
                        && !self.probing
                        && self.first_line_over_budget(start))
                {
                    self.out.truncate(start);
                    self.cursor = comment_cursor;
                    self.print_split_elements(elements, expr.1.into_range().start, ('(', ')'));
                }
            }
            // B569: `x = 5` — a labelled tuple entry, spaced as a struct
            // literal's field.
            Node::Labelled((label, _), value) => {
                self.out.push_str(label);
                self.out.push_str(" = ");
                self.print_expr(value);
            }
            Node::Closure(closure) => {
                self.print_closure_parameters(&closure.parameters.0);
                if let Some(return_type) = &closure.return_type {
                    self.out.push_str(": ");
                    self.print_type(&return_type.0);
                }
                if !self.print_closure_element_body(&closure.return_value) {
                    self.out.push(' ');
                    // A closure body continues the line the closure opened, so
                    // it takes the same split permission every other
                    // line-continuing position takes (E137). Without this the
                    // body of `.map(|t| a.b(x).c(y))` was exempt from the
                    // budget: the split arrived at the closure and stopped
                    // there, and the two-link chain inside it never broke.
                    self.split = split;
                    self.print_expr(&closure.return_value);
                }
            }
            Node::Is(subject, pattern) => {
                self.print_operand(subject, 3);
                self.out.push_str(" is ");
                self.print_match_pattern(pattern);
            }
            // `(source in sources => source.get())` — a tuple comprehension:
            // `body` evaluated for each element of the tuple `source`, with
            // `binder` naming the element. Like its type-level counterpart
            // `MappedType`, the parentheses are the form's own.
            Node::TupleComprehension { bindings, body } => {
                self.out.push('(');
                for (index, binding) in bindings.iter().enumerate() {
                    if index > 0 {
                        self.out.push_str(", ");
                    }
                    self.out.push_str(binding.binder);
                    self.out.push_str(" in ");
                    self.print_expr(&binding.source);
                }
                self.out.push_str(" => ");
                self.print_expr(body);
                self.out.push(')');
            }
            Node::Element(body) => self.print_element(body),
            Node::Css(body) => self.print_css(body),
            _ => self.decline(Some(expr.1)),
        }
    }

    /// Prints the closure parameter list `|a, b|` (or `||`) for a closure value.
    /// Closures share the function parameter syntax, but with `|` delimiters and a
    /// single-token `||` for the empty list.
    fn print_closure_parameters(&mut self, parameters: &[crate::node::Parameter<'src>]) {
        if parameters.is_empty() {
            self.out.push_str("||");
            return;
        }
        self.out.push('|');
        self.print_parameters_inner(parameters);
        self.out.push('|');
    }

    /// Prints an `if`/`else if`/`else` chain.
    /// Prints an `if`/`else` chain, choosing ONCE for the whole chain between
    /// the block form (every arm on its own lines) and the inline arm form
    /// `if c { a } else { b }` (E146 rule 2).
    ///
    /// An `if` that begins its own line is a STATEMENT or a block's tail: it
    /// owns those lines, and its arms take the block form, which is what the
    /// tree has always been written in. An `if` reached mid-line is an operand
    /// of something larger — a closure body inside a builder ladder, a match
    /// leg's `=> `, the right of a `let` — and there expanding an arm whose
    /// body is a single expression buys nothing and costs the ladder its shape:
    /// `.bind_text(pending().map(|busy| if busy { "..." } else { "" }))` became
    /// five lines mid-ladder under N55's reformat, and the enclosing chain then
    /// measured a first line that fit and never broke, which is the layout that
    /// should have happened instead.
    ///
    /// The `split` permission is the escape hatch: armed, the arms expand as
    /// before, so an `if` too wide for its line still has somewhere to go. The
    /// decision is made once at the head of the chain and threaded down, so an
    /// `else if` never disagrees with the `if` it hangs off.
    /// A `then`/`else` form (B459), reprinted in the spelling it was written
    /// in: `c then a else b`, the statement forms `c then S`, `c else S` and
    /// `c then S else S` (the statement's `;` is the statement printer's).
    ///
    /// The line-break rule (B459 Q5): on one line when it fits; over budget,
    /// the form breaks BEFORE each `then` and `else`, one level in — the
    /// operator-leading shape a split binary chain takes, so every
    /// continuation line says how it joins before it says anything else. An
    /// `else`-chain flattens onto the same level (`else b` ⏎ `then y` ⏎ `else
    /// z`), which reparses to the same right-nested chain.
    fn print_then_form(&mut self, if_: &If<'src>, split: Split) {
        let start = self.out.len();
        let cursor = self.cursor;
        self.print_then_form_parts(if_, false);
        if split != Split::Off && !self.probing && self.first_line_over_budget(start) {
            self.out.truncate(start);
            self.cursor = cursor;
            self.indent += 1;
            self.print_then_form_parts(if_, true);
            self.indent -= 1;
        }
    }

    fn print_then_form_parts(&mut self, if_: &If<'src>, broken: bool) {
        let IfSpelling::Then { then_word, .. } = if_.spelling else {
            unreachable!("only a `then` form reaches here");
        };
        self.print_operand(&if_.condition, 0);
        if then_word.is_some() {
            self.then_form_joint(broken, "then ");
            self.print_then_form_arm(Self::then_form_branch(&if_.then.0), broken);
        }
        if let Some((branch, _)) = &if_.else_ {
            self.then_form_joint(broken, "else ");
            match branch {
                NodeIfBranch::Else(block) => {
                    let body = Self::then_form_branch(&block.0);
                    match &body.0 {
                        Node::If(NodeIfBranch::If(inner))
                            if broken
                                && matches!(
                                    inner.spelling,
                                    IfSpelling::Then {
                                        then_word: Some(_),
                                        ..
                                    }
                                ) =>
                        {
                            self.print_then_form_parts(inner, true)
                        }
                        _ => self.print_then_form_arm(body, broken),
                    }
                }
                // The parser never chains a `then` form through an `if`
                // branch; printed as the chain it would be, all the same.
                NodeIfBranch::If(_) => self.print_if_chain(branch, false, Split::Off),
            }
        }
    }

    /// One `then`/`else` arm. Inline (`c then a else b` on one line) the arm is
    /// part of the line the form was measured on and takes no permission of
    /// its own. In the BROKEN form every arm opens a line of its own (`then …`
    /// or `else …`, one level in), and that line is measured like a statement's
    /// (E352): printed inline first, and over budget - the `;` that follows the
    /// last arm counted, as the statement hook counts it (E329) - printed again
    /// with the split armed, so a chain there breaks one link per line, a list
    /// literal one element per line and a call its arguments, exactly as they
    /// do as a statement's value. Before this the arm was printed with the
    /// permission dropped, and a chain under `else` stayed one line at any
    /// width.
    fn print_then_form_arm(&mut self, arm: &Spanned<Node<'src>>, broken: bool) {
        if !broken || self.probing {
            self.print_expr(arm);
            return;
        }
        let start = self.out.len();
        let cursor = self.cursor;
        self.print_expr(arm);
        if self.first_line_over_budget_by(start, self.terminator_after(arm)) {
            self.out.truncate(start);
            self.cursor = cursor;
            self.split = Split::Tail;
            self.print_expr(arm);
        }
    }

    /// The joint before a `then`/`else`: a space, or a fresh line one level in.
    fn then_form_joint(&mut self, broken: bool, word: &str) {
        if broken {
            self.line();
        } else {
            self.out.push(' ');
        }
        self.out.push_str(word);
    }

    /// A `then` form's branch: the expression reading's tail, or the statement
    /// reading's one statement (its tail left `Void`).
    fn then_form_branch<'body>(
        body: &'body (NodeList<'src>, Box<Spanned<Node<'src>>>),
    ) -> &'body Spanned<Node<'src>> {
        match (&body.1.0, body.0.first()) {
            (Node::Void, Some(statement)) => statement,
            _ => &body.1,
        }
    }

    fn print_if_branch(&mut self, branch: &NodeIfBranch<'src>, split: Split) {
        let inline =
            split == Split::Off && !self.at_line_start() && self.arms_are_expressions(branch);
        self.print_if_chain(branch, inline, split);
    }

    fn print_if_chain(&mut self, branch: &NodeIfBranch<'src>, inline: bool, split: Split) {
        match branch {
            NodeIfBranch::If(if_) => {
                self.out.push_str("if ");
                // The condition CONTINUES the measured line — `if <cond> {` is
                // one line, and the condition is the only thing on it with a
                // layout of its own — so it takes the split permission, the way
                // a binary's operand and a call's last argument do. Without
                // this an over-budget `if` had nowhere to break at all (E147).
                self.split = split;
                self.print_expr(&if_.condition);
                self.out.push(' ');
                self.print_arm_body(&if_.then, inline);
                if let Some((else_branch, _)) = &if_.else_ {
                    self.out.push_str(" else ");
                    match else_branch {
                        NodeIfBranch::If(_) => self.print_if_chain(else_branch, inline, split),
                        NodeIfBranch::Else(block) => self.print_arm_body(block, inline),
                    }
                }
            }
            NodeIfBranch::Else(block) => self.print_arm_body(block, inline),
        }
    }

    /// Whether everything emitted since the last newline is indentation — i.e.
    /// the printer is at the head of a line it has not written anything onto.
    fn at_line_start(&self) -> bool {
        let line_start = self.out.rfind('\n').map_or(0, |newline| newline + 1);
        self.out[line_start..].bytes().all(|byte| byte == b'\t')
    }

    /// Whether EVERY arm of an `if`/`else` chain is a single expression the
    /// inline form can hold ([`Self::arm_is_an_expression`]). One arm that is
    /// legitimately a block keeps the whole chain in the block form: an `if`
    /// with one inline arm and one expanded one reads worse than either.
    fn arms_are_expressions(&mut self, branch: &NodeIfBranch<'src>) -> bool {
        match branch {
            NodeIfBranch::If(if_) => {
                self.arm_is_an_expression(&if_.then)
                    && match &if_.else_ {
                        None => true,
                        Some((else_branch, _)) => self.arms_are_expressions(else_branch),
                    }
            }
            NodeIfBranch::Else(block) => self.arm_is_an_expression(block),
        }
    }

    /// Whether one arm's block is an expression wearing braces: no statements,
    /// a tail that is not `Void`, no comment anywhere inside it (a comment has
    /// no slot on the inline line and would be relocated), and a tail that
    /// renders on ONE line — a tail that is itself a `match` or an element tree
    /// brings its own lines, and `{ match … ⏎ … ⏎ }` is not an inline arm.
    ///
    /// Shared with a `match` leg body written `{ expr }` (E150 rule A), so the
    /// two constructs judge "an expression wearing braces" by one definition.
    fn arm_is_an_expression(
        &mut self,
        block: &Spanned<(NodeList<'src>, Box<Spanned<Node<'src>>>)>,
    ) -> bool {
        let range = block.1.into_range();
        let (statements, tail) = &block.0;
        statements.is_empty()
            && !matches!(tail.0, Node::Void)
            && !self.has_comment_in(range.start, range.end)
            && !self.expr_spans_lines(tail)
    }

    /// One arm, in whichever form the chain chose — or one `match` leg body
    /// written `{ expr }` (E150 rule A), which reaches the same two forms.
    fn print_arm_body(
        &mut self,
        block: &Spanned<(NodeList<'src>, Box<Spanned<Node<'src>>>)>,
        inline: bool,
    ) {
        if !inline {
            self.print_block(block);
            return;
        }
        // No statements and no comments, by construction — so nothing here has
        // to flush a comment or advance the cursor; the tail IS the arm.
        let (_, tail) = &block.0;
        self.out.push_str("{ ");
        self.print_expr(tail);
        self.out.push_str(" }");
    }

    /// Prints one `match` leg: `pattern[, pattern][ if guard] => body`.
    ///
    /// `split` is handed to the BODY and to nothing else: a pattern and a guard
    /// have no layout of their own, so a leg whose line is over budget can only
    /// break in its body.
    ///
    /// A body WRITTEN `=> { expr }` stays an expression on the leg's line
    /// (E150 rule A) — E146 rule 2's shape one construct over. A leg's `=> ` is
    /// a mid-line position by construction, exactly the position that keeps an
    /// `if`'s arms inline, and the same argument applies: a body that is one
    /// expression wearing braces buys nothing by expanding, and the three lines
    /// it spends come off whatever the leg sits inside. The braces themselves
    /// stay — dropping them would drift the token stream the safety net
    /// compares — so this is a layout choice and not a rewrite.
    ///
    /// The escape hatches are E146 rule 2's, unchanged: an armed `split` (the
    /// leg's line measured over budget and rolled back) takes the block form,
    /// and so does a body that is legitimately a block —
    /// [`Self::arm_is_an_expression`] is the one judge of that, shared with the
    /// `if` arms so the two constructs cannot disagree.
    fn print_match_leg(&mut self, leg: &crate::node::MatchLeg<'src>, split: Split) {
        let (patterns, guard, body) = leg;
        for (index, pattern) in patterns.iter().enumerate() {
            if index > 0 {
                self.out.push_str(", ");
            }
            self.print_match_pattern(pattern);
        }
        if let Some(guard) = guard {
            self.out.push_str(" if ");
            self.print_expr(guard);
        }
        self.out.push_str(" => ");
        if split == Split::Off
            && let Node::Block(block) = &body.0
            && self.arm_is_an_expression(block)
        {
            self.print_arm_body(block, true);
            return;
        }
        self.split = split;
        self.print_expr(body);
    }

    /// Prints a binder in `let`/parameter position: a bare name (no `let `
    /// keyword), a tuple `(a, b)`, or a fixed-array `[a, b]` binder — each of
    /// which may nest binders. Distinct from a match pattern (`print_pattern`),
    /// where a binding reads `let x` / `mut x`.
    fn print_binder(&mut self, binder: &Pattern<'src>) {
        match binder {
            Pattern::Binding(name, _, _) => self.out.push_str(name),
            Pattern::Tuple(elements) => {
                self.out.push('(');
                for (index, (element, _)) in elements.iter().enumerate() {
                    if index > 0 {
                        self.out.push_str(", ");
                    }
                    self.print_binder(element);
                }
                self.out.push(')');
            }
            Pattern::Array(elements) => {
                self.out.push('[');
                for (index, (element, _)) in elements.iter().enumerate() {
                    if index > 0 {
                        self.out.push_str(", ");
                    }
                    self.print_binder(element);
                }
                self.out.push(']');
            }
            // B569 S3: a by-name element, `y = top`.
            Pattern::Labelled((label, _), inner) => {
                self.out.push_str(label);
                self.out.push_str(" = ");
                self.print_binder(&inner.0);
            }
            // A binder is only ever a name, a tuple, or an array of binders;
            // other pattern shapes can't reach here from the parser.
            other => self.print_pattern(other),
        }
    }

    /// Prints a match pattern, consulting the source to keep a binding tuple's
    /// spelling. `let (a, b)` (the keyword factored out, before the tuple) and
    /// `(let a, let b)` (a tuple of per-element binders) parse to the *same*
    /// `Tuple` of `Binding`s, and both appear in the corpus (`let (a, b)` in
    /// `destructuring.vl`; `Some((let x, let y))` in `option.vl`). Neither is
    /// canonically preferable, so the printer reproduces whichever the source
    /// used — decided by the tuple span's first byte: `l`/`m` (the `let`/`mut`
    /// keyword) is the factored form, `(` the per-element form. Every other
    /// pattern prints identically regardless of span.
    fn print_match_pattern(&mut self, pattern: &Spanned<Pattern<'src>>) {
        if let Pattern::Tuple(_) = &pattern.0 {
            let start = pattern.1.into_range().start;
            match self.source.as_bytes().get(start) {
                Some(b'l') => {
                    self.out.push_str("let ");
                    self.print_binder(&pattern.0);
                    return;
                }
                Some(b'm') => {
                    self.out.push_str("mut ");
                    self.print_binder(&pattern.0);
                    return;
                }
                _ => {}
            }
        }
        self.print_pattern(&pattern.0);
    }

    fn print_pattern(&mut self, pattern: &Pattern<'src>) {
        match pattern {
            Pattern::Wildcard => self.out.push('_'),
            Pattern::Binding(name, mutable, _) => {
                self.out.push_str(if *mutable { "mut " } else { "let " });
                self.out.push_str(name);
            }
            Pattern::Variant(path, payload) => {
                for (index, segment) in path.iter().enumerate() {
                    if index > 0 {
                        self.out.push_str("::");
                    }
                    self.out.push_str(segment);
                }
                if let Some(payload) = payload {
                    self.out.push('(');
                    for (index, sub_pattern) in payload.iter().enumerate() {
                        if index > 0 {
                            self.out.push_str(", ");
                        }
                        self.print_match_pattern(sub_pattern);
                    }
                    self.out.push(')');
                }
            }
            Pattern::Tuple(elements) => {
                self.out.push('(');
                for (index, element) in elements.iter().enumerate() {
                    if index > 0 {
                        self.out.push_str(", ");
                    }
                    self.print_match_pattern(element);
                }
                self.out.push(')');
            }
            Pattern::Array(elements) => {
                self.out.push('[');
                for (index, element) in elements.iter().enumerate() {
                    if index > 0 {
                        self.out.push_str(", ");
                    }
                    self.print_match_pattern(element);
                }
                self.out.push(']');
            }
            Pattern::Literal(literal) => self.print_expr(literal),
            // B569 S3: a by-name element, `x = let v`.
            Pattern::Labelled((label, _), inner) => {
                self.out.push_str(label);
                self.out.push_str(" = ");
                self.print_match_pattern(inner);
            }
        }
    }
}

/// The source spelling of a binary operator.
fn binary_operator_symbol(operator: BinaryOp) -> &'static str {
    match operator {
        BinaryOp::Add => "+",
        BinaryOp::Sub => "-",
        BinaryOp::Mul => "*",
        BinaryOp::Div => "/",
        BinaryOp::Rem => "%",
        BinaryOp::Shl => "<<",
        BinaryOp::Shr => ">>",
        // JS-only (the transformer's unsigned right shift); never in a parsed
        // source tree, but total for safety.
        BinaryOp::UShr => ">>",
        BinaryOp::BitAnd => "&",
        BinaryOp::BitXor => "^",
        BinaryOp::BitOr => "|",
        BinaryOp::Eq => "==",
        BinaryOp::NotEq => "!=",
        BinaryOp::Lt => "<",
        BinaryOp::Gt => ">",
        BinaryOp::LtEq => "<=",
        BinaryOp::GtEq => ">=",
        BinaryOp::And => "&&",
        BinaryOp::Or => "||",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_comments_skipping_strings() {
        let source = "let url = \"http://x\"; // a note\n// lead\nfun f() {}\n";
        let comments: Vec<&str> = extract_comments(source)
            .into_iter()
            .map(|(_, text)| text)
            .collect();
        assert_eq!(comments, vec!["// a note", "// lead"]);
    }

    #[test]
    fn comment_spans_are_forward_and_trimmed() {
        let source = "fun f() {} // trailing  \n";
        let (span, text) = extract_comments(source)[0];
        assert_eq!(text, "// trailing");
        let range = span.into_range();
        assert!(range.start <= range.end);
        assert_eq!(&source[range.start..range.end], "// trailing");
    }
}

#[cfg(test)]
mod reformats {
    use super::format;

    fn assert_formats(source: &str, expected: &str) {
        // N141: `format` hands the source back when the reprint is DECLINED, so
        // an identity expectation (`expected == source`) cannot tell a decline
        // from a clean reprint. The reprint must succeed first.
        if let Err(decline) = super::reprint(source) {
            panic!("the reprint was declined ({decline:?}) for {source:?}");
        }
        assert_eq!(format(source), expected);
        // The output must be a fixed point — formatting it again is a no-op.
        assert_eq!(format(expected), expected, "output is not idempotent");
    }

    /// B711 S3a: a key's variant step prints as written — `::` against its
    /// field, the position against its variant — and spacing around the `::`
    /// is normalized.
    #[test]
    fn a_key_variant_step_prints_against_its_field() {
        let source = "fun main() {\n\tlet k = Doc.shape::Rect.0;\n\tlet n = Doc.owner::Some.name;\n\tprint(Doc.depth::Some::Some.get(&d));\n}\n";
        assert_formats(source, source);
        assert_formats(
            "fun main() {\n\tlet k = Doc.shape :: Rect.0;\n}\n",
            "fun main() {\n\tlet k = Doc.shape::Rect.0;\n}\n",
        );
    }

    /// B711 S3b: a key's value steps print as subscripts do, against their
    /// step, and a variant step after one prints against its bracket.
    #[test]
    fn a_key_value_step_prints_against_its_step() {
        let source = "fun main() {\n\tlet a = Doc.tags[i];\n\tlet b = Doc.scores[\"ada\"];\n\
                      \tlet c = Doc.rows[i].note::Some;\n\tlet d = Doc.matrix[i][j];\n\
                      \tlet e = Doc.maybe_tags::Some[0];\n\tlet f = Doc.notes[i]::Some.name;\n}\n";
        assert_formats(source, source);
        assert_formats(
            "fun main() {\n\tlet k = Doc.rows[ i ] :: Some;\n}\n",
            "fun main() {\n\tlet k = Doc.rows[i]::Some;\n}\n",
        );
    }

    /// B711 S3c: a partial step on a handle's field-syntax chain prints as
    /// the key literal's does — a variant step against its member, a value
    /// step against it, and the members after — on a value receiver.
    #[test]
    fn a_partial_step_on_a_handle_prints_against_its_member() {
        let source = "fun main() {\n\tlet a = app.owner::Some.name;\n\tlet b = app.shape::Rect.1;\n\
                      \tlet c = app.depth::Some::Some.get();\n\tlet d = app.scores[\"ada\"].patch(1);\n\
                      \tlet e = app.owner::Some.nick::Some;\n}\n";
        assert_formats(source, source);
        assert_formats(
            "fun main() {\n\tlet k = app.owner :: Some.name;\n}\n",
            "fun main() {\n\tlet k = app.owner::Some.name;\n}\n",
        );
    }

    /// N141: an identity expectation over a source the formatter DECLINES is
    /// a failure, not a pass — `format` hands the declined source back
    /// unchanged, which is exactly what an identity pin expects.
    #[test]
    #[should_panic(expected = "the reprint was declined")]
    fn an_identity_pin_over_a_declined_source_fails() {
        let source = "fun main() {\n\tlet x = (;\n}\n";
        assert_formats(source, source);
    }

    // B571 §10: `as` with one space each side, the type canonical, a closure
    // type parenthesized, a spaced generic list after `as` written tight, a
    // block-like form ascribed after its brace, and a single ascription on
    // the ordinary chain rule.
    #[test]
    fn b571_an_ascription_prints_canonically() {
        assert_formats(
            "fun main() {\n\tlet a = 5  as   f64;\n\tlet xs = [] as List <i32>;\n\tlet m = x as HashMap< str ,List <i32> >;\n}\n",
            "fun main() {\n\tlet a = 5 as f64;\n\tlet xs = [] as List<i32>;\n\tlet m = x as HashMap<str, List<i32>>;\n}\n",
        );
        assert_formats(
            "fun main() {\n\tlet f = measure as |str| i32;\n\tlet g = f as async || i32;\n}\n",
            "fun main() {\n\tlet f = measure as (|str| i32);\n\tlet g = f as (async || i32);\n}\n",
        );
        let kept = concat!(
            "fun main() {\n",
            "\tlet f = measure as (|str| i32);\n",
            "\tlet n = count as (usize) < limit;\n",
            "\tlet picked = match flag {\n\t\ttrue => 1,\n\t\tfalse => 2,\n\t} as f64;\n",
            "\tlet one = words.map(f) as List<usize>;\n",
            "\tlet total = a + b as f64;\n",
            "\tlet value = (await promise) as i32;\n",
            "\tlet as = 5;\n",
            "}\n",
        );
        assert_formats(kept, kept);
    }

    /// B570: `auto` prints canonically — one space after the marker — and the
    /// formatter never fills or rewrites one (that is `check --fix`'s).
    #[test]
    fn b570_an_auto_annotation_prints_canonically_and_is_never_filled() {
        assert_formats(
            "fun f():  auto   i32 {\n\t5\n}\n\nfun g(): auto {\n\t5\n}\n\nmut xs: auto  List< str > = [];\n",
            "fun f(): auto i32 {\n\t5\n}\n\nfun g(): auto {\n\t5\n}\n\nmut xs: auto List<str> = [];\n",
        );
        let kept = "fun h(): auto i32 context settings {\n\t5\n}\n";
        assert_formats(kept, kept);
    }

    /// B571 §10: a redundant `as (T)` prints as `as T`; the escape before a
    /// `<` keeps its parentheses, and so does a tuple type — a one-slot
    /// labelled one included (B569).
    #[test]
    fn b571_a_redundant_parenthesized_ascription_prints_bare() {
        assert_formats(
            "fun main() {\n\tlet n = count as (usize);\n\tlet m = count as ( List<i32> ).len();\n}\n",
            "fun main() {\n\tlet n = count as usize;\n\tlet m = count as List<i32>.len();\n}\n",
        );
        let kept = "fun main() {\n\tlet a = n as (usize) < limit;\n\tlet b = pair as (i32, str);\n\tlet d = f as (|i32| i32);\n\tlet e = point as (x: i32);\n}\n";
        assert_formats(kept, kept);
    }

    /// B571 §10: ascriptions on more than one stage put each stage on its own
    /// line, the ascription closing it — the owner's layout — whatever the
    /// width; written on one line, the chain is broken into it.
    #[test]
    fn b571_a_chain_ascribed_on_several_stages_breaks_one_stage_per_line() {
        let broken = concat!(
            "fun main() {\n",
            "\tlet y = a() as A\n",
            "\t\t.b() as B\n",
            "\t\t.c() as C;\n",
            "}\n",
        );
        assert_formats(broken, broken);
        assert_formats(
            "fun main() {\n\tlet y = a() as A.b() as B.c() as C;\n}\n",
            broken,
        );
        assert_formats(
            "fun main() {\n\tlet n = words as List<str>.len() as usize;\n}\n",
            "fun main() {\n\tlet n = words as List<str>\n\t\t.len() as usize;\n}\n",
        );
    }

    // B414: the six demoted keywords reprint as NAMES where they are names and
    // as keywords where they are keywords — one file, both readings, and the
    // declaration clause canonicalization (`borrows` before `context`) still
    // reads a `borrows` that is an identifier token now.
    #[test]
    fn b414_contextual_keywords_reprint_in_both_readings() {
        let source = concat!(
            "struct Point {\n\twith: i32,\n\town: i32,\n}\n\n",
            "impl Point with Show {\n\tfun with(self, own: i32): i32 {\n\t\tself.with + own\n\t}\n}\n\n",
            "fun first(xs: &List<i32>): &i32 borrows xs context settings {\n\t&xs[0]\n}\n\n",
            "fun take(own list: List<i32>, lazy fallback: i32, shape: dyn Show): i32 {\n\tfallback\n}\n\n",
            "lazy let config: i32 = 1;\n\n",
            "fun main() {\n\tlet lazy = 1;\n\tlet jump = lazy;\n\tlet dyn = |own: i32| own;\n",
            "\tfor x in xs {\n\t\tjump break;\n\t}\n}\n",
        );
        assert_formats(source, source);
        assert_formats(
            "fun own(with: i32): i32 context lazy borrows with {\n\twith\n}\n",
            "fun own(with: i32): i32 borrows with context lazy {\n\twith\n}\n",
        );
    }

    // B242: a DECLARED `context` clause CLOSES the signature — it is the last
    // thing on it, after `borrows` (E146 rule 3). The grammar admits two
    // positions (the type grammar's own suffix takes it right after the return
    // type; the declaration's own clause takes it after `borrows`) and the
    // printer used to reprint whichever was written, because `format` bails on
    // a token reordering. `normalize` folds that ONE reordering in now, so
    // there is a canonical answer.
    #[test]
    fn a_declared_context_clause_closes_the_signature() {
        assert_formats(
            "fun render(x: i32): i32 context settings {\n\tx\n}\n",
            "fun render(x: i32): i32 context settings {\n\tx\n}\n",
        );
        assert_formats(
            "fun render(x: i32) context (a, b) {\n\tx;\n}\n",
            "fun render(x: i32) context (a, b) {\n\tx;\n}\n",
        );
        // With `borrows` on the signature, BOTH written orders reprint as the
        // one canonical order: `borrows` first, the clause last.
        assert_formats(
            "fun slot(x: i32): i32 context turn borrows x {\n\tx\n}\n",
            "fun slot(x: i32): i32 borrows x context turn {\n\tx\n}\n",
        );
        assert_formats(
            "fun slot(x: i32) borrows x context turn {\n\tx;\n}\n",
            "fun slot(x: i32) borrows x context turn {\n\tx;\n}\n",
        );
    }

    // B459: the `then`/`else` forms reprint in the spelling they were written
    // in — the expression form, the three statement forms (each taking the
    // statement's `;`), a chain, a closure body — and are a fixed point.
    #[test]
    fn b459_then_forms_reprint_as_written() {
        let source = concat!(
            "fun sign(n: i32): str {\n\tn < 0 then \"negative\" else n == 0 then \"zero\" else \"positive\"\n}\n\n",
            "fun main() {\n",
            "\tlet label = ready then \"on\" else \"off\";\n",
            "\tready then go() else count += 1;\n",
            "\tready then go();\n",
            "\tready else ret;\n",
            "\tlet pick = |x: bool| x then 1 else 2;\n",
            "\tprint(1 + (ready then 10 else 20));\n",
            "}\n",
        );
        assert_formats(source, source);
        // Not a bail handing the source back: the reprint itself succeeds.
        assert_eq!(super::reprint(source).as_deref(), Ok(source));
    }

    // B459 Q5, the line-break rule: over budget, the form breaks BEFORE each
    // `then` and `else`, one level in, and an `else`-chain flattens onto that
    // level.
    #[test]
    fn b459_a_long_then_form_breaks_before_then_and_else() {
        assert_formats(
            concat!(
                "fun long(flag: bool): str {\n",
                "\tflag then \"a rather long first branch string here\" else \"and a rather long second branch as well\"\n",
                "}\n",
            ),
            concat!(
                "fun long(flag: bool): str {\n",
                "\tflag\n",
                "\t\tthen \"a rather long first branch string here\"\n",
                "\t\telse \"and a rather long second branch as well\"\n",
                "}\n",
            ),
        );
        assert_formats(
            concat!(
                "fun main() {\n",
                "\tlet label = count < 0 then \"a negative number, long\" else count == 0 then \"zero, also long\" else \"positive\";\n",
                "}\n",
            ),
            concat!(
                "fun main() {\n",
                "\tlet label = count < 0\n",
                "\t\tthen \"a negative number, long\"\n",
                "\t\telse count == 0\n",
                "\t\tthen \"zero, also long\"\n",
                "\t\telse \"positive\";\n",
                "}\n",
            ),
        );
    }

    // E233: the same one order for a VIEW return type. `&i32 context c
    // borrows xs` used to reprint as written: the `&` production took the
    // clause onto `i32`, so there was no declaration clause for the printer to
    // put last.
    #[test]
    fn e233_a_view_return_types_clause_normalizes_after_borrows() {
        let canonical =
            "fun first(xs: &List<i32>): &i32 borrows xs context settings {\n\t&xs[0]\n}\n";
        assert_formats(
            "fun first(xs: &List<i32>): &i32 context settings borrows xs {\n\t&xs[0]\n}\n",
            canonical,
        );
        assert_formats(canonical, canonical);
        assert_formats(
            "fun first(xs: &mut List<i32>): &mut i32 context (a, b) borrows xs {\n\t&mut xs[0]\n}\n",
            "fun first(xs: &mut List<i32>): &mut i32 borrows xs context (a, b) {\n\t&mut xs[0]\n}\n",
        );
    }

    // B445 + B485 §6.2 (RULED): the formatter prints the ruled order —
    // attributes, then the keywords with `export` first, then the declaration
    // word — so the signature is one line. The run written on the other side
    // of `export` is refused since B485 S3 and still read as the order, so
    // `vilan fmt` writes it in the order too: the migration the refusal asks
    // for (B536). Every item kind a label leads, a run of several,
    // a scoped marker, a re-export's label, a comment above the statement, a
    // run split across the marker, `[resource]` on its own line (Q10), an
    // unattributed export (unchanged), and a rotated statement after an
    // untouched one.
    #[test]
    fn b485_an_exported_declarations_attributes_print_ahead_of_export() {
        let canonical = "[platform(\"browser\")]\nexport impl P with Show {\n\tfun show(self): str {\n\t\t\"p\"\n\t}\n}\n";
        let body = " impl P with Show {\n\tfun show(self): str {\n\t\t\"p\"\n\t}\n}\n";
        assert_formats(&format!("[platform(\"browser\")] export{body}"), canonical);
        assert_formats(&format!("export [platform(\"browser\")]{body}"), canonical);
        for (written, expected) in [
            (
                "export(in pkg) [deprecated(\"use g()\")] [must_use] async fun f(): i32 { 1 }\n",
                "[deprecated(\"use g()\")]\n[must_use]\nexport(in pkg) async fun f(): i32 {\n\t1\n}\n",
            ),
            (
                "[deprecated(\"use g()\")] [must_use] export(in pkg) async fun f(): i32 { 1 }\n",
                "[deprecated(\"use g()\")]\n[must_use]\nexport(in pkg) async fun f(): i32 {\n\t1\n}\n",
            ),
            (
                "export [derive(Debug)] struct S { x: i32 }\n",
                "[derive(Debug)]\nexport struct S {\n\tx: i32,\n}\n",
            ),
            (
                "// the cache\nexport [internal(\"why\")] let x = 1;\n",
                "// the cache\n[internal(\"why\")]\nexport let x = 1;\n",
            ),
            (
                "export [deprecated(\"use a::c\")] import a::b;\n",
                "[deprecated(\"use a::c\")] export import a::b;\n",
            ),
            (
                "[deprecated(\"use g()\")] export [platform(\"node\")] fun f(): i32 { 1 }\n",
                "[deprecated(\"use g()\")]\n[platform(\"node\")]\nexport fun f(): i32 {\n\t1\n}\n",
            ),
            (
                "export [resource] struct Handle { id: i32 }\n",
                "[resource]\nexport struct Handle {\n\tid: i32,\n}\n",
            ),
            (
                "export [hint(Show)] [resource] external struct Handle;\n",
                "[hint(Show)]\n[resource]\nexport external struct Handle;\n",
            ),
            (
                "export fun a() {}\n\n[must_use] export fun b(): i32 { 1 }\n",
                "export fun a() {}\n\n[must_use]\nexport fun b(): i32 {\n\t1\n}\n",
            ),
        ] {
            assert_formats(written, expected);
        }
    }

    // B485 Q7 (RULED): attributes are written in ANY order, and `vilan fmt`
    // prints them in the one canonical order (`parsing::attribute_rank`) — on
    // a function, a struct (with `[derive]` and `[resource]`), a labelled
    // `let`, a trait, under `export` on either side, and in a trait body.
    // The net sorts both streams the same way, so none of these declines.
    // E252: a call through an indexed closure prints as written — the
    // postfix chain reads `[..]` and then the call on its result — where the
    // printer wrapped the index in parens and the net declined the whole file
    // (native-46's `print(adders[2](30));`). A member chain ahead of the index,
    // a chained index, a call of the call, and the author's own groups.
    #[test]
    fn e252_a_call_through_an_indexed_closure_prints_as_written() {
        for source in [
            "fun main() {\n\tprint(adders[2](30));\n}\n",
            "fun main() {\n\tlet a = adders[0](30);\n}\n",
            "fun main() {\n\th.fs[0](30);\n}\n",
            "fun main() {\n\ta[0][1](2);\n}\n",
            "fun main() {\n\th.fs[0](30)(1);\n}\n",
            "fun main() {\n\t(h.fs[0])(30);\n}\n",
            "fun main() {\n\t(h.fs)[0](30);\n}\n",
            "fun main() {\n\t(a.b)(c);\n}\n",
        ] {
            // `reprint`, not `format`: a decline hands the source back, which
            // an identity expectation cannot tell from a reprint.
            assert_eq!(
                crate::formatter::reprint(source).as_deref(),
                Ok(source),
                "{source}"
            );
        }
    }

    // B524 (decided by B485 Q8's table): an async macro is written `async
    // macro fun` — `async` before `external`|`macro` — with its attributes
    // above; `macro async fun`, the one order the production read before,
    // is refused and still read, so `vilan fmt` writes it in the order.
    // Idempotent; a plain macro and a plain async function are untouched.
    #[test]
    fn b524_an_async_macro_prints_async_macro_fun() {
        let canonical = "async macro fun m() {}\n";
        assert_formats(canonical, canonical);
        assert_formats("macro async fun m() {}\n", canonical);
        assert_formats(
            "macro [deprecated(\"d\")] async fun m() {}\n",
            "[deprecated(\"d\")]\nasync macro fun m() {}\n",
        );
        assert_formats(
            "[deprecated(\"d\")]\nasync macro fun m() {}\n",
            "[deprecated(\"d\")]\nasync macro fun m() {}\n",
        );
        assert_formats("macro fun m() {}\n", "macro fun m() {}\n");
        assert_formats("async fun f() {}\n", "async fun f() {}\n");
    }

    #[test]
    fn b485_an_attribute_run_in_any_order_prints_in_the_canonical_one() {
        for (written, expected) in [
            (
                "[platform(\"node\")] [must_use] [internal(\"r\")] [deprecated(\"d\")] fun f(): i32 { 1 }\n",
                "[deprecated(\"d\")]\n[internal(\"r\")]\n[must_use]\n[platform(\"node\")]\nfun f(): i32 {\n\t1\n}\n",
            ),
            (
                "[resource] [internal(\"r\")] [derive(PartialEq)] struct S { a: i32 }\n",
                "[derive(PartialEq)]\n[internal(\"r\")]\n[resource]\nstruct S {\n\ta: i32,\n}\n",
            ),
            (
                "[internal(\"r\")] [deprecated(\"d\")] lazy let x = 1;\n",
                "[deprecated(\"d\")]\n[internal(\"r\")]\nlazy let x = 1;\n",
            ),
            (
                "[resource] [platform(\"node\")] export trait T {\n\tfun t(self): i32;\n}\n",
                "[platform(\"node\")]\n[resource]\nexport trait T {\n\tfun t(self): i32;\n}\n",
            ),
            (
                "export [must_use] [deprecated(\"d\")] async fun f(): i32 { 1 }\n",
                "[deprecated(\"d\")]\n[must_use]\nexport async fun f(): i32 {\n\t1\n}\n",
            ),
            (
                "trait T {\n\t[must_use] [deprecated(\"d\")] fun t(self): i32;\n}\n",
                "trait T {\n\t[deprecated(\"d\")]\n\t[must_use]\n\tfun t(self): i32;\n}\n",
            ),
        ] {
            assert_formats(written, expected);
        }
    }

    // Two shapes next's fixtures write and the printer could not reprint, so
    // `vilan fmt` declined both files (`ci-local.sh vilan-fmt` red): a prefix
    // operator over an `if`/`match` (F81's `*if c { &a } else { &b }`) and a
    // call on a member chain that ends in a call (`kept.read()(2)`). Each
    // prints as written; a written group and a chain that does NOT end in a
    // call keep their parentheses.
    #[test]
    fn a_prefix_over_a_block_form_and_a_call_after_a_call_reprint_as_written() {
        let source = concat!(
            "fun main() {\n",
            "\tmut picked = *if c { &a } else { &b };\n",
            "\tlet negated = -if c { 1 } else { 2 } * 3;\n",
            "\tlet flipped = !match n {\n\t\t0 => true,\n\t\t_ => false,\n\t};\n",
            "\tlet grouped = *(if c { &a } else { &b });\n",
            "\tkept.read()(2);\n",
            "\tpair.inner.read()(\"a\", 2);\n",
            "\t(holder.callback)(3);\n",
            "}\n",
        );
        let reprinted = super::reprint(source)
            .unwrap_or_else(|declined| panic!("the formatter declined: {}", declined.sentence()));
        assert_eq!(reprinted, source);
    }

    // B507: a parameter's view prefix the type repeats reprints in the type
    // alone, in a closure and in a function; one the type contradicts (the
    // prefix wins, §6.3) is kept, so the convention survives the reprint.
    #[test]
    fn b507_a_view_prefix_the_type_repeats_reprints_in_the_type() {
        assert_formats(
            "fun f(&x: &i32, &mut y: &mut i32): i32 {\n\t*x\n}\n\nfun main() {\n\tlet g = |&a: &i32, b: i32| *a + b;\n\tlet h = |&mut c: &mut i32| *c;\n}\n",
            "fun f(x: &i32, y: &mut i32): i32 {\n\t*x\n}\n\nfun main() {\n\tlet g = |a: &i32, b: i32| *a + b;\n\tlet h = |c: &mut i32| *c;\n}\n",
        );
        // The prefix the type does not say stays: dropping it would change
        // the convention.
        let kept = "fun f(&x: &mut i32, &mut y: &i32) {}\n";
        // Through `reprint`, so a decline (which hands the input back) reds.
        let reprinted = super::reprint(kept)
            .unwrap_or_else(|declined| panic!("the formatter declined: {}", declined.sentence()));
        assert_eq!(reprinted, kept);
    }

    // E146 rule 3, in full: both written orders in, ONE order out, for a
    // declaration with a return type and for one without, for a single-name
    // clause and for a list, and for a bodyless declaration (a trait
    // requirement or an `external` intrinsic) as well as one with a body.
    #[test]
    fn the_context_clause_normalizes_after_borrows() {
        let canonical = "fun slot(x: i32): i32 borrows x context (turn, log) {\n\tx\n}\n";
        assert_formats(
            "fun slot(x: i32): i32 context (turn, log) borrows x {\n\tx\n}\n",
            canonical,
        );
        assert_formats(canonical, canonical);
        let bodyless = "fun slot(x: i32): i32 borrows x context turn;\n";
        assert_formats("fun slot(x: i32): i32 context turn borrows x;\n", bodyless);
        assert_formats(bodyless, bodyless);
        // No `borrows`: the clause is already last, and stays exactly where the
        // return type leaves it.
        assert_formats(
            "fun render(x: i32): i32 context settings;\n",
            "fun render(x: i32): i32 context settings;\n",
        );
    }

    // The clause a PARAMETER's closure type carries (`transport.md` §3.9) is a
    // different clause on a different production, and is untouched — including
    // beside a declaration clause that IS reordered.
    #[test]
    fn a_closure_types_context_clause_is_untouched() {
        assert_formats(
            "fun run(cb: (|| i32) context turn): i32 {\n\tcb()\n}\n",
            "fun run(cb: (|| i32) context turn): i32 {\n\tcb()\n}\n",
        );
        // The parameter's clause stays inside the parameter list; only the
        // declaration's own pair reorders around it.
        assert_formats(
            "fun run(cb: (|| i32) context turn, x: i32): i32 context log borrows x {\n\tcb()\n}\n",
            "fun run(cb: (|| i32) context turn, x: i32): i32 borrows x context log {\n\tcb()\n}\n",
        );
    }

    // The extern retention flag (`lifetimes.md` §6.4) round-trips. It is
    // recognized in TRAILING position only — the one place a flag can sit
    // without displacing a form word — so the printer reprints it exactly where
    // it was written and the round trip is byte-exact for every binding shape
    // it composes with.
    #[test]
    fn the_extern_retention_flag_round_trips_last() {
        assert_formats(
            "[extern(\"queueMicrotask\", retains)]\nexternal fun queue(callback: || void);\n",
            "[extern(\"queueMicrotask\", retains)]\nexternal fun queue(callback: || void);\n",
        );
        assert_formats(
            "[extern(method, \"addEventListener\", retains)]\nexternal fun on(self, event: str, handler: || void): void;\n",
            "[extern(method, \"addEventListener\", retains)]\nexternal fun on(self, event: str, handler: || void): void;\n",
        );
        // An unmarked extern is untouched.
        assert_formats(
            "[extern(\"queueMicrotask\")]\nexternal fun queue(callback: || void);\n",
            "[extern(\"queueMicrotask\")]\nexternal fun queue(callback: || void);\n",
        );
        // The shape `std::web::dom`'s listen surface is declared in (`router.md`
        // §5.2): a MARKED registration and an UNMARKED removal, adjacent, on
        // the same host object. The audit rule draws its line between these two
        // lines — `addEventListener` stores the closure, `removeEventListener`
        // keeps nothing — so a printer that normalized the flag onto both (or
        // off both) would erase the distinction in the one place it is written.
        let listen_pair = "impl Window {\n\
             \t[extern(method, \"addEventListener\", retains)]\n\
             \texternal fun on_event(self, event: str, handler: |Event| void): void;\n\n\
             \t[extern(method, \"removeEventListener\")]\n\
             \texternal fun off_event(self, event: str, handler: |Event| void): void;\n\
             }\n";
        assert_formats(listen_pair, listen_pair);
    }

    // `async`/`sync` closure-type markers round-trip (they used to BAIL,
    // leaving marker-bearing files unformattable).
    #[test]
    fn closure_type_markers_round_trip() {
        let source =
            "fun take(f: async || i32, g: sync |i32| bool) {\n\tlet h: async || void = f;\n}\n";
        assert_formats(source, source);
    }

    #[test]
    fn struct_fields_onto_their_own_lines() {
        assert_formats(
            "struct Point{x:i32,y:i32}\n",
            "struct Point {\n\tx: i32,\n\ty: i32,\n}\n",
        );
    }

    #[test]
    fn a_struct_literal_operand_reformats() {
        // §H.1: a struct literal as an operator operand round-trips through
        // the formatter (parse → print → parse must hold).
        assert_formats(
            "fun f(p: Point): bool {\n\tPoint{x=1}==p\n}\n",
            "fun f(p: Point): bool {\n\tPoint { x = 1 } == p\n}\n",
        );
    }

    #[test]
    fn generic_and_reference_field_types() {
        assert_formats(
            "struct Boxed { item :  List<i32> , next : &mut Node }\n",
            "struct Boxed {\n\titem: List<i32>,\n\tnext: &mut Node,\n}\n",
        );
    }

    #[test]
    fn empty_struct_body_stays_inline() {
        assert_formats("struct Unit{\n}\n", "struct Unit {}\n");
    }

    #[test]
    fn enum_variants_onto_their_own_lines() {
        assert_formats("enum E{A,B}\n", "enum E {\n\tA,\n\tB,\n}\n");
    }

    #[test]
    fn generic_enum_with_payloads() {
        assert_formats(
            "enum Option<T>{Some(T),None}\n",
            "enum Option<T> {\n\tSome(T),\n\tNone,\n}\n",
        );
    }

    // C4 S1 (destruction.md §3): the `resource` declaration modifier prints back
    // in canonical position — `resource` before `struct`/`enum`, `resource
    // external struct` for the leaf host case — and re-formats to a fixed point.
    #[test]
    fn resource_struct_modifier_round_trips() {
        assert_formats(
            "[resource] struct S{x:i32}\n",
            "[resource]\nstruct S {\n\tx: i32,\n}\n",
        );
    }

    #[test]
    fn resource_external_struct_keeps_canonical_order() {
        assert_formats(
            "[resource] external struct Database;\n",
            "[resource]\nexternal struct Database;\n",
        );
    }

    #[test]
    fn resource_trait_modifier_round_trips() {
        // B470: `[resource]` closes a trait's label prefix, as on a struct.
        assert_formats(
            "[resource] trait Flow<T>{fun start(own self);}\n",
            "[resource]\ntrait Flow<T> {\n\tfun start(own self);\n}\n",
        );
        assert_formats(
            "[deprecated(\"use Flow\")] [resource] trait Old{}\n",
            "[deprecated(\"use Flow\")]\n[resource]\ntrait Old {}\n",
        );
    }

    #[test]
    fn resource_enum_modifier_round_trips() {
        assert_formats(
            "[resource] enum E{A,B}\n",
            "[resource]\nenum E {\n\tA,\n\tB,\n}\n",
        );
    }

    #[test]
    fn function_signature_and_body() {
        assert_formats(
            "fun add(a:i32,b:i32):i32{a+b}\n",
            "fun add(a: i32, b: i32): i32 {\n\ta + b\n}\n",
        );
    }

    #[test]
    fn statements_take_semicolons_tail_does_not() {
        assert_formats(
            "fun f(){let x=1;print(x);x}\n",
            "fun f() {\n\tlet x = 1;\n\tprint(x);\n\tx\n}\n",
        );
    }

    #[test]
    fn precedence_parentheses_are_minimal() {
        assert_formats("fun f(){(a+b)*c}\n", "fun f() {\n\t(a + b) * c\n}\n");
        assert_formats("fun f(){a+b*c}\n", "fun f() {\n\ta + b * c\n}\n");
    }

    #[test]
    fn call_through_a_member_keeps_its_parentheses() {
        // `(self.fn)()` calls a field-closure; `self.fn()` is a method call.
        assert_formats(
            "fun f(self){(self.fn)()}\n",
            "fun f(self) {\n\t(self.fn)()\n}\n",
        );
    }

    #[test]
    fn trailing_comment_stays_on_its_line() {
        assert_formats(
            "fun f(){print(1);    // note\n}\n",
            "fun f() {\n\tprint(1); // note\n}\n",
        );
    }

    #[test]
    fn interpolated_string_is_reprinted_verbatim() {
        // The lexer expands `i"..."` to `("" + ..)` before parsing; the printer
        // recovers the original literal from the source rather than the AST.
        assert_formats(
            "fun f(self){print(i\"hi {self.name}!\")}\n",
            "fun f(self) {\n\tprint(i\"hi {self.name}!\")\n}\n",
        );
    }

    #[test]
    fn interpolated_string_with_escaped_braces() {
        assert_formats(
            "fun f(){let x=i\"a \\{b\\} c\";x}\n",
            "fun f() {\n\tlet x = i\"a \\{b\\} c\";\n\tx\n}\n",
        );
    }

    #[test]
    fn an_interpolated_string_whose_hole_holds_an_escaped_quote_round_trips() {
        // B278. The literal is recovered from SOURCE, so the escaped spelling the
        // author wrote is the spelling that comes back — the formatter neither
        // unescapes it to `"k"` nor bails on it.
        assert_formats(
            "fun f(){print(i\"{g(\\\"k\\\")}\")}\n",
            "fun f() {\n\tprint(i\"{g(\\\"k\\\")}\")\n}\n",
        );
    }

    #[test]
    fn interpolated_triple_quoted_string_is_reprinted_verbatim() {
        // H7. The inner whitespace is semantic (the closing delimiter's
        // indentation is the trim prefix), so the literal reprints verbatim like
        // its plain twin — while the code around it still canonicalizes.
        assert_formats(
            "fun f(self){let x=i\"\"\"\n\t\thi {self.name}\n\t\t\"\"\";x}\n",
            "fun f(self) {\n\tlet x = i\"\"\"\n\t\thi {self.name}\n\t\t\"\"\";\n\tx\n}\n",
        );
    }

    #[test]
    fn an_interpolated_triple_quoted_string_ending_in_a_hole_keeps_its_closing_delimiter() {
        // THE span case: a concatenation's span ends at the last token it
        // consumed, so a literal ending with a hole reports a span stopping at
        // the hole's `}`. Recovering the slice from that span alone truncates the
        // literal — the reprint then fails to lex and the formatter bails.
        assert_formats(
            "fun f(){let x=i\"\"\"\n\t\tvalue: {n}\n\t\t\"\"\";x}\n",
            "fun f() {\n\tlet x = i\"\"\"\n\t\tvalue: {n}\n\t\t\"\"\";\n\tx\n}\n",
        );
    }

    #[test]
    fn an_interpolated_triple_quoted_string_leading_a_compound_is_not_a_bail() {
        // THE truncation case (the slice-6 review's block): `interpolated_source`
        // is consulted for every expression node, and a COMPOUND whose span
        // merely starts at the literal — a concatenation, a method call — is not
        // the literal. Recovering "the first `\"\"\"` after the start" as the
        // slice's end truncated the compound to the literal alone, the safety
        // net saw dropped tokens, and the WHOLE FILE silently kept its original
        // bytes with `--check` reporting clean. The recovered end may only ever
        // EXTEND the span (the ends-in-a-hole case), never shorten it.
        assert_formats(
            "fun f(){let x=i\"\"\"\n\t\thi\n\t\t\"\"\" + \"t\";x}\n",
            "fun f() {\n\tlet x = i\"\"\"\n\t\thi\n\t\t\"\"\" + \"t\";\n\tx\n}\n",
        );
        assert_formats(
            "fun f(){let x=i\"\"\"\n\t\thi\n\t\t\"\"\".len();x}\n",
            "fun f() {\n\tlet x = i\"\"\"\n\t\thi\n\t\t\"\"\".len();\n\tx\n}\n",
        );
    }

    #[test]
    fn an_interpolated_string_in_trailing_position_still_formats() {
        // Controls for the truncation case: trailing position never had the
        // problem (the compound's start is not the literal's), and the
        // single-quoted form's arm never shortened. Both must stay formatting.
        assert_formats(
            "fun f(){let x=\"x\" + i\"\"\"\n\t\thi\n\t\t\"\"\";x}\n",
            "fun f() {\n\tlet x = \"x\" + i\"\"\"\n\t\thi\n\t\t\"\"\";\n\tx\n}\n",
        );
        assert_formats(
            "fun f(){let x=i\"a{n}\" + \"t\";x}\n",
            "fun f() {\n\tlet x = i\"a{n}\" + \"t\";\n\tx\n}\n",
        );
    }

    #[test]
    fn impl_with_match_and_closure() {
        // `fn: |T| U` keeps the space after `:` — `:|` would lex as one operator.
        // The last arm has no source comma, so the faithful output keeps none.
        assert_formats(
            "impl Option<type T> { fun map<U>(self, fn: |T| U): Option<U> { match self { Some(let x)=>Some(fn(x)), None=>None } } }\n",
            "impl Option<type T> {\n\tfun map<U>(self, fn: |T| U): Option<U> {\n\t\tmatch self {\n\t\t\tSome(let x) => Some(fn(x)),\n\t\t\tNone => None\n\t\t}\n\t}\n}\n",
        );
    }

    /// B294: the ANONYMOUS binder has one canonical spelling, and it is the
    /// wildcard. `type _` prints as `_`; a NAMED binder keeps its keyword; and
    /// the canonical form is a fixed point (`assert_formats` re-formats its own
    /// output). The keyword is dropped by the PRINTER, and the reprint safety
    /// net is token-for-token — so `drop_anonymous_binder_keywords` folding the
    /// two spellings together is what lets this land at all: without it,
    /// `format` bails and hands the source straight back.
    #[test]
    fn an_anonymous_type_binder_canonicalises_to_the_wildcard() {
        assert_formats(
            "impl Source<Option<type _: Source<type U>>> {\n\tfun depth(self): i32 {\n\t\t2\n\t}\n}\n",
            "impl Source<Option<_: Source<type U>>> {\n\tfun depth(self): i32 {\n\t\t2\n\t}\n}\n",
        );
        assert_formats(
            "impl Pair<type _, type _> {\n\tfun blend(self): i32 {\n\t\t0\n\t}\n}\n",
            "impl Pair<_, _> {\n\tfun blend(self): i32 {\n\t\t0\n\t}\n}\n",
        );
        // A named binder is untouched: there the keyword is the only thing
        // saying the position introduces a name.
        assert_formats(
            "impl Option<type T> {\n\tfun held(self): i32 {\n\t\t0\n\t}\n}\n",
            "impl Option<type T> {\n\tfun held(self): i32 {\n\t\t0\n\t}\n}\n",
        );
    }

    /// A module-qualified TYPE path (B172) reprints as written, in every
    /// position the type printer is reached from. The printer BAILS on a form
    /// it does not know — falling the whole file back to its source, silently —
    /// so a new type form without an arm here is a file that stops being
    /// formatted rather than a failure anyone sees.
    #[test]
    fn a_module_qualified_type_path_round_trips() {
        let source = "import std::reactive;\nimport std::web::style;\n\n\
             struct Card {\n\
             \tstyle: style::Style,\n\
             \thits: reactive::SignalCell<i32>,\n\
             \tdeep: List<std::web::style::Style>,\n\
             }\n\n\
             impl style::Style {\n\
             \tfun tag(&self): str {\n\
             \t\t\"s\"\n\
             \t}\n\
             }\n\n\
             fun render(card: &Card, shape: (style::Style, i32)): style::Style {\n\
             \tlet held: style::Style = card.style;\n\
             \tshape.0\n\
             }\n";
        assert_formats(source, source);
    }

    /// A module-qualified struct LITERAL (B190) reprints as written. Same
    /// hazard as the type path above, and pinned for the same reason: the
    /// printer BAILS on a form it does not know, which turns a missing arm
    /// into a file that quietly stops being formatted rather than a failure
    /// anyone sees.
    #[test]
    fn a_module_qualified_struct_literal_round_trips() {
        let source = "mod shapes {\n\
             \tmod deep {\n\
             \t\tstruct Ring {\n\
             \t\t\tr: i32,\n\
             \t\t}\n\
             \t}\n\n\
             \tstruct Dot {\n\
             \t\tx: i32,\n\
             \t}\n\
             }\n\n\
             fun main() {\n\
             \tlet d = shapes::Dot { x = 1 };\n\
             \tlet r = shapes::deep::Ring { r = 2 };\n\
             \tprint(i\"{d.x}{r.r}\");\n\
             }\n";
        assert_formats(source, source);
    }
}

/// E265: an `if` or a `match` that FOLLOWS a binary operator is an atom to
/// the parser, so the reprint writes it bare as the source did — the operand
/// rule's parentheses were token drift, and the net declined the whole file.
/// Where one BEGINS an expression it is complete at its brace, and the
/// source's parentheses stay.
#[cfg(test)]
mod block_like_operands {
    use super::{DeclineReason, code_tokens_spanned, reprint, verify_reprint};

    fn assert_reprints(source: &str, expected: &str) {
        let printed = reprint(source).unwrap_or_else(|decline| {
            panic!("the reprint was declined ({decline:?}) for {source:?}")
        });
        assert_eq!(printed, expected, "{source:?}");
        assert_eq!(
            reprint(expected).as_deref(),
            Ok(expected),
            "output is not idempotent"
        );
    }

    fn body(lines: &str) -> String {
        format!("fun main() {{\n{lines}}}\n")
    }

    #[test]
    fn a_match_or_an_if_after_an_operator_prints_bare() {
        // The find's own two shapes: an assignment and a `let`.
        assert_reprints(
            &body("\tout = out + match x { 1 => \"a\", _ => \"b\" };\n"),
            &body("\tout = out + match x {\n\t\t1 => \"a\",\n\t\t_ => \"b\"\n\t};\n"),
        );
        let let_form =
            body("\tlet q = \"q\" + match x {\n\t\t1 => \"a\",\n\t\t_ => \"b\",\n\t};\n");
        assert_reprints(&let_form, &let_form);
        // Left-associative past it: `(10 - m) - 2`.
        assert_reprints(
            &body("\tlet s = 10 - match x { _ => 1 } - 2;\n"),
            &body("\tlet s = 10 - match x {\n\t\t_ => 1\n\t} - 2;\n"),
        );
        // The LEFT-most leaf of a tighter right operand follows the operator
        // too: `10 - (if .. * 3)`.
        let spine = body("\tlet r = 10 - if c { 1 } else { 0 } * 3;\n");
        assert_reprints(&spine, &spine);
        let comparison = body("\tlet ok = a == if c { 1 } else { 2 } && b;\n");
        assert_reprints(&comparison, &comparison);
    }

    #[test]
    fn one_that_begins_an_expression_keeps_its_parentheses() {
        for source in [
            body("\tlet u = (if c { 1 } else { 2 }) + 1;\n"),
            body("\tlet v = 2 * ((if c { 1 } else { 2 }) + 1);\n"),
            body("\tlet t = (1 + if c { 1 } else { 2 }) * 2;\n"),
            body("\tprint((if c { 1 } else { 2 }) + 1);\n"),
        ] {
            assert_reprints(&source, &source);
        }
    }

    /// The net's line: a reprint that parts company with the source FAR from
    /// a canonicalized deletion (a struct's trailing comma above it, another
    /// below) names the line it parted at, not the deletion's.
    #[test]
    fn a_decline_names_the_line_it_parted_at_across_deletions() {
        let source = concat!(
            "struct S {\n",
            "\ta: i32,\n",
            "\tb: i32,\n",
            "}\n",
            "\n",
            "fun main() {\n",
            "\tlet x = 1;\n",
            "\tlet y = 2;\n",
            "}\n",
            "\n",
            "struct T {\n",
            "\tc: i32,\n",
            "}\n",
        );
        let reprinted = source.replace("let y = 2;", "let y = 3;");
        let tokens = code_tokens_spanned(source).expect("it lexes");
        let decline = verify_reprint(source, &tokens, &reprinted).expect_err("a drift");
        assert_eq!(decline.reason, DeclineReason::WouldChangeTheCode);
        assert_eq!(decline.line, Some(8), "{decline:?}");
        assert_eq!(decline.construct, "let y = 2;");
    }
}

#[cfg(test)]
mod idempotency {
    use super::format;

    /// The real invariant: formatting is a fixed point. `format(x)` may tidy `x`,
    /// but formatting the result again must change nothing.
    fn assert_fixed_point(name: &str, source: &str) {
        // A BAILING file satisfies the fixed-point property trivially — `format`
        // hands back its input, so `once == twice` whatever the printer can or
        // cannot render. Two of the fixtures below were in exactly that state
        // (`option.vl`, `reactive.vl`), which made their pins prove nothing;
        // `reactive_vl` is here precisely to catch a dropped `[must_use]`
        // tripping the safety net into a silent no-op, and it was tripped.
        //
        // So assert non-bail first — and since N90 that is a question with an
        // answer rather than an inference: `reprint` says which way out it
        // took, and names the construct when the printer had no rule for one.
        // (The old detector appended blank lines and compared, which was sound
        // and could not say WHAT it met.)
        let once = super::reprint(source).unwrap_or_else(|declined| {
            panic!("formatter DECLINED {name}: {}", declined.sentence())
        });
        let twice = format(&once);
        assert_eq!(once, twice, "formatting {name} is not a fixed point");
    }

    macro_rules! fixed_point_tests {
        ($($name:ident => $path:literal),* $(,)?) => {
            $(
                #[test]
                fn $name() {
                    assert_fixed_point($path, include_str!(concat!("../../../vilan/std/src/", $path)));
                }
            )*
        };
    }

    // A spread of std modules exercising functions, impls, traits, generics,
    // enums with payloads, matches, closures, and `[extern]` bindings —
    // `reactive.vl` also exercises `[must_use]` (which the formatter once
    // dropped, tripping its safety check into a silent no-op).
    //
    // The last three are std's MACRO-DECLARING modules (tracker N91): `hash.vl`
    // (1 `export macro fun`), `json.vl` (6) and `rpc.vl` (8) — fifteen after
    // the curation, and every one of them through the `Node::MacroFun` arm and
    // the `export` wrapper above it. The item was filed against a printer that
    // bailed on all three; this is the pin the item asked for, and with
    // `assert_fixed_point` reading `reprint` it can no longer pass by bailing.
    fixed_point_tests! {
        null_vl => "js/null.vl",
        boolean_vl => "boolean.vl",
        option_vl => "option.vl",
        result_vl => "result.vl",
        list_vl => "list.vl",
        string_vl => "string.vl",
        hash_set_vl => "hash_set.vl",
        iterator_vl => "iterator.vl",
        arena_vl => "arena.vl",
        shared_vl => "shared.vl",
        display_vl => "display.vl",
        reactive_vl => "reactive.vl",
        hash_vl => "hash.vl",
        json_vl => "json.vl",
        rpc_vl => "rpc.vl",
    }

    /// The bitwise/shift operators and hex literals print back exactly —
    /// well-formatted source containing them is a fixed point (`<<`/`>>` must
    /// re-lex as adjacent control tokens, `0xFF` keeps its spelling).
    #[test]
    fn bitwise_operators_and_hex_are_a_fixed_point() {
        let source = "fun main() {\n\tlet mask = 0xFFu32;\n\tlet mixed = 1 << 2 & 3 ^ 4 | 5;\n\tlet shifted = mask >> 4;\n\tlet big = 0xDEADn;\n}\n";
        assert_fixed_point("bitwise", source);
    }

    /// Attributes must be *retained*, not just idempotent — a formatter that
    /// deterministically deleted an attribute would still be a fixed point, so
    /// the retention is asserted directly. (Dropping one used to trip the
    /// safety check, silently leaving the whole file unformatted.)
    #[test]
    fn attributes_round_trip() {
        // B318 retired `[doc(hidden)]`, so it is no longer one of the
        // attributes the formatter round-trips — it is a refusal, and a refused
        // file bails here by design.
        let source = "trait Source {\n\t[must_use]\n\t[platform(\"@process\", \"browser\")]\n\tfun sub(self): i32;\n\
                      \t[trait_only]\n\tfun tag(self): str;\n\
                      \tfun internal(self): i32;\n}\n\
                      [service(Client)]\n\
                      struct Sess {\n\t[expose] status: SignalCell<str>,\n\thidden: i32,\n}\n\
                      impl Sess {\n\t[rpc]\n\tfun login(self, name: str): bool {\n\t\ttrue\n\t}\n}\n";
        let formatted = format(source);
        assert!(
            formatted.contains("[service(Client)]"),
            "service attribute lost:\n{formatted}"
        );
        assert!(
            formatted.contains("[must_use]")
                && formatted.contains("[platform(\"@process\", \"browser\")]"),
            "attributes lost:\n{formatted}"
        );
        assert!(
            formatted.contains("[expose] status"),
            "expose attribute lost:\n{formatted}"
        );
        assert!(
            formatted.contains("[rpc]"),
            "rpc attribute lost:\n{formatted}"
        );
        assert!(
            formatted.contains("[trait_only]"),
            "trait_only attribute lost:\n{formatted}"
        );
        assert_fixed_point("attributes", source);
    }

    /// `[deprecated("use …")]` had no printer arm at all, so `vilan fmt`
    /// SILENTLY BAILED on any file carrying one — the whole file handed back
    /// unchanged, and `--check` calling that clean. Nothing in std or the corpus
    /// declared one until A95 S5 deprecated the `Option<str>` styling sugar,
    /// which is what surfaced it (`tests/parse_differential.rs`'s
    /// `formatter_never_silently_bails`, on `style.vl`).
    ///
    /// The attribute prefix is ORDERED and this one LEADS it, on a free function
    /// and on an impl member alike.
    #[test]
    fn a_deprecated_attribute_survives_the_reprint() {
        let source = "[deprecated(\"use two()\")]\nfun one(): i32 {\n\t1\n}\n\
                      struct S {\n\tn: i32,\n}\n\
                      impl S {\n\t[deprecated(\"use fresh()\")]\n\t[must_use]\n\
                      \tfun stale(self): i32 {\n\t\tself.n\n\t}\n}\n";
        let formatted = format(source);
        assert!(
            formatted.matches("[deprecated(").count() == 2,
            "deprecated attribute lost:\n{formatted}"
        );
        assert!(
            formatted.contains("[deprecated(\"use fresh()\")]\n\t[must_use]"),
            "the ordered prefix puts `deprecated` first:\n{formatted}"
        );
        assert_fixed_point("deprecated", source);
    }

    /// E213's `[internal("reason")]`, on both positions it takes. A printer
    /// arm is not optional for an attribute: the token net compares the
    /// reprint's stream with the source's, so an attribute that is not printed
    /// is a DECLINED file, and `vilan fmt` would refuse every file std's own
    /// `Region` lives in.
    #[test]
    fn an_internal_attribute_survives_the_reprint_on_a_function_and_a_field() {
        let source = "struct Region {\n\t[internal(\"the end marker\")] anchor: str,\n\
                      \tlabel: str,\n}\n\
                      [internal(\"row bookkeeping\")]\nfun cut_row() {}\n\
                      impl Region {\n\t[internal(\"row bookkeeping\")]\n\t[must_use]\n\
                      \tfun hold_rows(self): str {\n\t\tself.label\n\t}\n}\n";
        let formatted = format(source);
        assert!(
            formatted.matches("[internal(").count() == 3,
            "internal attribute lost:\n{formatted}"
        );
        assert!(
            formatted.contains("[internal(\"the end marker\")] anchor: str,"),
            "a field's label rides on its line, as `[expose]` does:\n{formatted}"
        );
        assert!(
            formatted.contains("[internal(\"row bookkeeping\")]\n\t[must_use]"),
            "and a function's leads the ordered prefix:\n{formatted}"
        );
        assert_fixed_point("internal", source);
    }

    /// A142 S7's `[reactive(..)]` is PRINTED, on the field's line and on the
    /// side of `[expose]` it was written — or the token net would decline every
    /// file holding a store type.
    #[test]
    fn a_reactive_attribute_survives_the_reprint() {
        let source = "struct S {\n\t[reactive(coarse)] a: i32,\n\t[reactive(name = \"verb\")] get: str,\n\
                      \t[reactive(coarse, name = \"all\")] [expose] b: C,\n\tc: i32,\n}\n";
        let formatted = format(source);
        assert_eq!(formatted, source, "the reprint is the source");
        assert_fixed_point("reactive", source);
        // The other order around `[expose]` reprints as written.
        let swapped = "struct S {\n\t[expose] [reactive(coarse)] b: C,\n}\n";
        assert_eq!(format(swapped), swapped);
    }

    /// E219: the ITEM's repro. An attribute line has a width of its own and
    /// nothing breaks it; the signature under it is measured on its own line,
    /// so a 110-column steer no longer puts one parameter per line.
    #[test]
    fn a_long_attribute_line_leaves_the_short_signature_below_it_alone() {
        let source = concat!(
            "[deprecated(\"use two() instead, which takes the same arguments and returns the same sum, and is what every caller wants\")]\n",
            "fun one(a: i32, b: i32): i32 {\n\tlet c = a;\n\tc + b\n}\n",
        );
        assert_eq!(format(source), source, "the repro reprints unchanged");
        assert_fixed_point("e219_repro", source);
    }

    /// Every attribute-carrying position takes the rule: a method in an impl,
    /// a labelled struct, a derive line, a user macro attribute, and a label
    /// stacked on another.
    #[test]
    fn every_attribute_line_has_its_own_budget() {
        let long = "an internal reason long enough on its own to run past the hundred-column budget of a line";
        let source = format!(
            concat!(
                "[internal(\"{long}\")]\n",
                "struct Pair<type T> {{\n\tleft: T,\n\tright: T,\n}}\n\n",
                "impl Pair<type T> {{\n",
                "\t[deprecated(\"{long}\")]\n",
                "\t[must_use]\n",
                "\tfun swap(self, extra: i32): i32 {{\n\t\textra\n\t}}\n",
                "}}\n\n",
                "[derive(Clone, PartialEq, Hashable, Json, Wire, Debug, Display, Default, Ord, PartialOrd, Eq)]\n",
                "struct Key {{\n\tid: i32,\n}}\n",
            ),
            long = long
        );
        assert_eq!(format(&source), source);
        assert_fixed_point("e219_positions", &source);
    }

    /// The control: the rule still applies to the DECLARATION. A signature
    /// that is itself over the budget splits under a short attribute and under
    /// a long one alike — the attribute line changes nothing either way.
    #[test]
    fn an_over_budget_signature_still_splits_under_any_attribute() {
        let long_signature = "fun combine(first_argument: i32, second_argument: i32, third_argument: i32, fourth_argument: i32): i32 {\n\t0\n}\n";
        for attribute in [
            "[must_use]\n",
            "[deprecated(\"use two() instead, which takes the same arguments and returns the same sum, and is what every caller wants\")]\n",
        ] {
            let formatted = format(&format!("{attribute}{long_signature}"));
            assert!(
                formatted.contains("fun combine(\n\tfirst_argument: i32,\n"),
                "{formatted}"
            );
        }
    }

    #[test]
    fn a_deprecated_steer_survives_the_reprint_on_a_type_and_a_re_export() {
        // B382: a type's steer on its own line, leading the prefix; a
        // re-export's on the statement's own line, ahead of its `export`
        // (B485 §6.2).
        let source = concat!(
            "[deprecated(\"use pkg::inner::DeltaCursor\")] export import pkg::inner::DeltaCursor as KeyedCursor;\n\n",
            "[deprecated(\"use Next\")]\n",
            "[internal(\"old plumbing\")]\n",
            "struct Previous {}\n\n",
            "[deprecated(\"use Shape\")]\n",
            "trait Shaped {\n\tfun area(self): i32;\n}\n",
        );
        assert_eq!(format(source), source);
        assert_fixed_point("deprecated_b382", source);
    }

    #[test]
    fn a_platform_declaration_survives_the_reprint_at_every_f27_position() {
        // F27 R1: the file's own line, an impl's label and a nominal's.
        let source = concat!(
            "[platform(\"browser\")] mod self;\n\n",
            "import std::web::ui::Region;\n\n",
            "[platform(\"browser\")]\n",
            "struct Slot {}\n\n",
            "[platform(\"browser\", \"@process\")]\n",
            "impl Slot {\n\tfun f(self) {}\n}\n",
        );
        assert_eq!(format(source), source);
        assert_fixed_point("platform_f27", source);
        // B415: a host with no attribute on it reprints as itself.
        let bare = "mod self;\n\nfun f() {}\n";
        assert_eq!(format(bare), bare);
    }

    #[test]
    fn a_tuple_bounded_impl_binder_survives_the_reprint() {
        // A122: the binder's tuple bound prints as a generic parameter's does.
        let source = concat!(
            "impl type T: (2..) with Tuple {\n\tfun f(self) {}\n}\n\n",
            "impl _: (2..4: Display) with Show {\n\tfun g(self) {}\n}\n",
        );
        assert_eq!(format(source), source);
        assert_fixed_point("a122_binder", source);
    }

    #[test]
    fn an_internal_label_survives_the_reprint_on_every_e221_position() {
        // E221: a struct, an enum and its variant, a trait, a module binding —
        // each printed where it was written, or the token net declines the
        // file for an attribute the printer dropped.
        let source = concat!(
            "[internal(\"a struct\")]\n",
            "struct Region {\n\tlabel: str,\n}\n\n",
            "[internal(\"an enum\")]\n",
            "enum Side {\n\tLeft,\n\t[internal(\"a variant\")] Auto,\n}\n\n",
            "[internal(\"a trait\")]\n",
            "trait Seam {\n\tfun seam(self): i32;\n}\n\n",
            "[internal(\"a binding\")]\n",
            "let cache = 3;\n\n",
            "[internal(\"exported\")]\n",
            "export struct Marker {}\n\n",
            "[derive(Clone)]\n",
            "[internal(\"derived\")]\n",
            "struct Point {\n\tx: i32,\n}\n",
        );
        let formatted = format(source);
        assert_eq!(
            formatted, source,
            "the canonical spelling reprints byte-identically"
        );
        assert_fixed_point("internal_e221", source);
    }

    #[test]
    fn a_hint_label_survives_the_reprint_in_its_place_in_the_prefix() {
        // E227: the argument is a TYPE, printed as types are, between
        // `[internal]` and `[platform]` — the prefix's order.
        let source = concat!(
            "[hint(Source<U>)]\n",
            "export struct Map<S, T, U> {\n\tup: S,\n}\n\n",
            "[internal(\"a node\")]\n",
            "[hint(Iterator<(usize, T)>)]\n",
            "[resource]\n",
            "struct Enumerated<I, T> {\n\tupstream: I,\n}\n\n",
            "[hint(Source<Option<T>>)]\n",
            "enum Maybe<T> {\n\tSome(T),\n\tNone,\n}\n",
        );
        let formatted = format(source);
        assert_eq!(
            formatted, source,
            "the canonical spelling reprints byte-identically"
        );
        assert_fixed_point("hint_e227", source);
    }
}

#[cfg(test)]
mod bailing_constructs {
    //! Backlog E13 — the constructs that used to make `vilan fmt` silently
    //! no-op: each hit a `_ => bailed` printer fallback or tripped the
    //! re-lex-and-compare safety net, so the formatter returned the file
    //! unchanged (indistinguishable from an already-canonical file). Each now
    //! round-trips. Per construct, `assert_construct` proves the whole contract
    //! loudly: the output re-lexes to the SAME token stream as the input (the
    //! net's own criterion), the formatter did NOT silently bail (a
    //! token-preserving perturbation canonicalizes identically), the output is
    //! the canonical spelling, formatting is idempotent, and the canonical form
    //! round-trips unchanged.
    use super::{format, normalize};
    use crate::lexing::tokenize;
    use crate::token::Token;

    /// The formatter's notion of "the same code": the lexer's tokens with spans
    /// stripped and insignificant trailing commas normalized away.
    pub(super) fn code_tokens(text: &str) -> Vec<Token<'_>> {
        let (tokens, errors) = tokenize(text);
        assert!(
            errors.is_empty(),
            "did not lex cleanly: {text:?} ({errors:?})"
        );
        normalize(tokens.into_iter().map(|(token, _)| token).collect())
    }

    /// The whole formatter contract for one source, asserted loudly. Shared with
    /// the chain-splitting pins: a split rendering has to satisfy exactly the
    /// same contract as any other reprint.
    pub(super) fn assert_construct(source: &str, expected: &str) {
        let formatted = format(source);
        // (a) The output carries the SAME tokens as the source — the safety
        // net's criterion, asserted here rather than trusted silently.
        assert_eq!(
            code_tokens(&formatted),
            code_tokens(source),
            "output token-drifted from the input on {source:?}"
        );
        // Not a silent bail: a bail returns the input verbatim, so appending
        // blank lines (pure trivia) would survive instead of canonicalizing.
        assert_eq!(
            format(&format!("{source}\n\n")),
            formatted,
            "formatter silently bailed on {source:?}"
        );
        // (b) The canonical spelling.
        assert_eq!(
            formatted, expected,
            "unexpected canonical form for {source:?}"
        );
        // (c) Idempotent, and (d) the canonical form round-trips unchanged.
        assert_eq!(format(&formatted), formatted, "not idempotent: {source:?}");
        assert_eq!(
            format(expected),
            expected,
            "canonical form did not round-trip: {expected:?}"
        );
    }

    // --- `css` blocks: the canonical printer (css-block.md §8, §11 S3) -------
    // S2 shipped a verbatim source-slice passthrough so the bail set could stay
    // EMPTY — a bail returns the whole FILE unformatted while `--check` calls it
    // clean, so a grammar slice with no printer arm silently stops formatting
    // every file holding a block. S3 replaces it with the real printer: one item
    // per line, nested rules at +1, and the block's items in the SAME canonical
    // order the chain sorter gives the chain it desugars to.
    //
    // Every form below is pinned through `assert_construct`, which asserts the
    // whole contract at once: the output re-lexes to the same tokens as the
    // input (module the canonical orders `normalize` folds in), the formatter did
    // not silently bail, the output is the canonical spelling, formatting is
    // idempotent, and the canonical form round-trips unchanged. The bail set
    // itself stays asserted empty over the whole corpus by
    // `parse_differential::formatter_never_silently_bails` — that gate is the
    // real one.

    #[test]
    fn a_css_block_prints_one_declaration_per_line() {
        // A hole is an ordinary vilan expression and canonicalizes as one; the
        // value text around it is CSS and does not.
        assert_construct(
            "fun f() {\n\tcss {\n\t\tdisplay(\"flex\");\n\t\tgap(space( 4 ));\n\t}\n}\n",
            "fun f() {\n\tcss {\n\t\tdisplay(\"flex\");\n\t\tgap(space(4));\n\t}\n}\n",
        );
    }

    #[test]
    fn a_one_declaration_block_collapses_onto_its_line() {
        // The `let active = const css { padding: {space(6)}; };` shape (§2):
        // one declaration, no comment, and it fits — so it stays on the line.
        assert_construct(
            "fun f(){let a=css{color(\"red\");};a}\n",
            "fun f() {\n\tlet a = css { color(\"red\"); };\n\ta\n}\n",
        );
    }

    #[test]
    fn an_empty_block_prints_as_a_pair_of_braces() {
        assert_construct("fun f() {\n\tcss {\n\t}\n}\n", "fun f() {\n\tcss {}\n}\n");
    }

    #[test]
    fn a_nested_rule_always_takes_its_own_lines() {
        // A rule whose declarations share its line is not CSS, so a nested body
        // never collapses — not even the one-declaration one the OUTER block
        // would have collapsed. The head's arguments print as any call's do.
        assert_construct(
            "fun f() {\n\tcss { .within(\"data-theme\",\"dark\") { color(\"red\"); } }\n}\n",
            "fun f() {\n\tcss {\n\t\t.within(\"data-theme\", \"dark\") {\n\t\t\tcolor(\"red\");\n\t\t}\n\t}\n}\n",
        );
    }

    #[test]
    fn a_chain_link_prints_as_a_call_and_holds_its_place() {
        // A69. A link is an opaque method — it may write any property at all —
        // so it is a BARRIER: nothing sorts across it, exactly as for an
        // unknown declaration. `display` stays after `.ghost();` here, though
        // the canonical order would put it first.
        assert_construct(
            "fun f() {\n\tcss {\n\t\tpadding(space(4));\n\t\t.ghost();\n\t\tdisplay(\"flex\");\n\t}\n}\n",
            "fun f() {\n\tcss {\n\t\tpadding(space(4));\n\t\t.ghost();\n\t\tdisplay(\"flex\");\n\t}\n}\n",
        );
    }

    #[test]
    fn a_bare_link_member_keeps_its_spelling() {
        // A bare member and an empty argument list are the same call on a
        // `Style` and lower alike, but the formatter reproduces what was
        // written: normalizing either way would invent or delete a token,
        // which is the one thing it may never do.
        assert_construct(
            "fun f(){css{.ghost;}}\n",
            "fun f() {\n\tcss { .ghost; }\n}\n",
        );
        assert_construct(
            "fun f(){css{.ghost();}}\n",
            "fun f() {\n\tcss { .ghost(); }\n}\n",
        );
    }

    #[test]
    fn a_link_with_arguments_prints_them_as_a_call_does() {
        assert_construct(
            "fun f() {\n\tcss {\n\t\t.inset( 1,2 );\n\t}\n}\n",
            "fun f() {\n\tcss { .inset(1, 2); }\n}\n",
        );
    }

    #[test]
    fn a101_a_declaration_prints_as_a_call_and_its_arguments_as_expressions() {
        // The value pass is gone with the value grammar: a declaration's
        // arguments are ordinary vilan expressions and print as any call's do,
        // so `pct( 100 )` canonicalizes where a value's text never could, and a
        // multi-argument value keeps its commas and one space.
        assert_construct(
            "fun f(){css{width(pct( 100 ));margin(px(4),px(8));}}\n",
            "fun f() {\n\tcss {\n\t\tmargin(px(4), px(8));\n\t\twidth(pct(100));\n\t}\n}\n",
        );
        // A custom property is a call head (R12), and a string value keeps its
        // own bytes — the double spaces inside a `url()` are the string's, and
        // a formatter that respaced them would change what reaches the sheet.
        assert_construct(
            "fun f(){css{--brand-ink(gray(900));background-image(\"url(\\\"a  b\\\")\");}}\n",
            "fun f() {\n\tcss {\n\t\t--brand-ink(gray(900));\n\t\tbackground-image(\"url(\\\"a  b\\\")\");\n\t}\n}\n",
        );
    }

    #[test]
    fn a_block_sorts_into_the_canonical_order() {
        // Properties in Tailwind's category sequence, then conditions in the
        // axis order the selector nests them — the chain's order, reached
        // through the chain's own tables: `padding` (spacing) after `display`
        // (layout), `.md` (media) before `.hover` (pseudo), every condition
        // after every declaration.
        assert_construct(
            "fun f() {\n\tcss {\n\t\t.hover {\n\t\t\tcolor(\"blue\");\n\t\t}\n\t\tpadding(space(4));\n\t\t.md {\n\t\t\tpadding(space(6));\n\t\t}\n\t\tdisplay(\"flex\");\n\t}\n}\n",
            "fun f() {\n\tcss {\n\t\tdisplay(\"flex\");\n\t\tpadding(space(4));\n\t\t.md {\n\t\t\tpadding(space(6));\n\t\t}\n\t\t.hover {\n\t\t\tcolor(\"blue\");\n\t\t}\n\t}\n}\n",
        );
    }

    #[test]
    fn an_unknown_property_is_a_barrier_nothing_crosses() {
        // `raw`'s escape hatch reaches the block whole, so a property no row
        // writes — a vendor property, a custom property — cannot be ranked and
        // holds its index absolutely, exactly as an unknown METHOD does in a
        // chain. `padding` may not cross it to reach `display`.
        assert_construct(
            "fun f() {\n\tcss {\n\t\tpadding(space(4));\n\t\t--brand-ink(\"red\");\n\t\tdisplay(\"flex\");\n\t}\n}\n",
            "fun f() {\n\tcss {\n\t\tpadding(space(4));\n\t\t--brand-ink(\"red\");\n\t\tdisplay(\"flex\");\n\t}\n}\n",
        );
    }

    #[test]
    fn entangled_properties_keep_their_written_order() {
        // The rule that makes the reorder SAFE. `padding` and `padding-left`
        // are one family, so they share a rank and a stable sort can never swap
        // them — `padding-left` then `padding` means something the reverse does
        // not. `display` still crosses both, because its slot is independent.
        //
        // The LONGHAND is written first on purpose. Rank a property by its own
        // row's index rather than by its FAMILY's — the plausible mistake, since
        // `padding-left` is first written by the `padding_x` row — and the two
        // swap, which is exactly the miscompile the family rule exists to
        // prevent. Written the other way round this pin would pass either way.
        assert_construct(
            "fun f() {\n\tcss {\n\t\tpadding-left(space(6));\n\t\tpadding(space(4));\n\t\tdisplay(\"flex\");\n\t}\n}\n",
            "fun f() {\n\tcss {\n\t\tdisplay(\"flex\");\n\t\tpadding-left(space(6));\n\t\tpadding(space(4));\n\t}\n}\n",
        );
    }

    #[test]
    fn a_nested_rules_own_items_sort_too() {
        assert_construct(
            "fun f() {\n\tcss {\n\t\t.hover {\n\t\t\tpadding(space(4));\n\t\t\tdisplay(\"flex\");\n\t\t}\n\t}\n}\n",
            "fun f() {\n\tcss {\n\t\t.hover {\n\t\t\tdisplay(\"flex\");\n\t\t\tpadding(space(4));\n\t\t}\n\t}\n}\n",
        );
    }

    #[test]
    fn a_block_holding_a_comment_is_never_reordered() {
        // Refused outright. A permuted body would carry its comments to the
        // wrong item — the comment cursor only moves forward — so a block with
        // a comment anywhere inside it prints canonically in WRITTEN order.
        // `padding` would otherwise sort after `display`.
        let source = "fun f() {\n\tcss {\n\t\t// a note\n\t\tpadding(space(4));\n\t\tdisplay(\"flex\");\n\t}\n}\n";
        assert_construct(source, source);
        assert_eq!(format(source).matches("// a note").count(), 1);
        // Anti-vacuity, built the way
        // `a_declarations_chain_is_never_reordered_by_the_style_chain_sort` was:
        // the SAME body without the comment must reorder, or this pin would pass
        // on a body that was canonical all along.
        let commentless = source.replace("\t\t// a note\n", "");
        assert_eq!(
            format(&commentless),
            "fun f() {\n\tcss {\n\t\tdisplay(\"flex\");\n\t\tpadding(space(4));\n\t}\n}\n",
            "the fixture must be out of canonical order, or the refusal proves nothing"
        );
    }

    #[test]
    fn a_comment_in_a_nested_rule_pins_the_whole_block() {
        // The refusal is by the block's own braces, so a comment buried in a
        // nested rule pins the outer body too: reordering around it would move
        // the rule the comment is inside away from the comment above it.
        let source = "fun f() {\n\tcss {\n\t\t.hover {\n\t\t\t// a note\n\t\t\tcolor(\"red\");\n\t\t}\n\t\tdisplay(\"flex\");\n\t}\n}\n";
        assert_construct(source, source);
    }

    #[test]
    fn a_comment_attaches_to_the_item_it_precedes() {
        // Attachment is by ITEM SPAN, the anchor the parser carried from the
        // first commit — so a comment written above the second declaration
        // prints above the second declaration, not below the statement.
        assert_construct(
            "fun f() {\n\tcss {\n\t\tdisplay(\"flex\");\n\t\t// about the padding\n\t\tpadding(space(4));\n\t}\n}\n",
            "fun f() {\n\tcss {\n\t\tdisplay(\"flex\");\n\t\t// about the padding\n\t\tpadding(space(4));\n\t}\n}\n",
        );
    }

    #[test]
    fn a_comment_after_the_last_item_stays_inside_the_braces() {
        assert_construct(
            "fun f() {\n\tcss {\n\t\tdisplay(\"flex\");\n\t\t// trailing\n\t}\n}\n",
            "fun f() {\n\tcss {\n\t\tdisplay(\"flex\");\n\t\t// trailing\n\t}\n}\n",
        );
    }

    #[test]
    fn a_blank_line_between_declarations_does_not_survive() {
        // Paragraph gaps are trivia here. A sorted body's gaps would land
        // between items that no longer belong together, so the block has one
        // shape: item, item, item.
        assert_construct(
            "fun f() {\n\tcss {\n\t\tdisplay(\"flex\");\n\n\t\tpadding(space(4));\n\t}\n}\n",
            "fun f() {\n\tcss {\n\t\tdisplay(\"flex\");\n\t\tpadding(space(4));\n\t}\n}\n",
        );
    }

    #[test]
    fn a_css_block_mixes_with_a_style_chain_in_one_file() {
        // Two spellings, one canonical order — which is the whole reason the
        // block sorts (§8). The chain sorter's gates still do not fire on a
        // block (the formatter reparses SOURCE and there is no `style ( )` token
        // run in one); the block has its own pair, reading the same tables.
        assert_construct(
            "fun f() {\n\tlet a = style().padding(x).display(y);\n\tlet b = css {\n\t\tpadding(\"x\");\n\t\tdisplay(\"y\");\n\t};\n\tb\n}\n",
            "fun f() {\n\tlet a = style().display(y).padding(x);\n\tlet b = css {\n\t\tdisplay(\"y\");\n\t\tpadding(\"x\");\n\t};\n\tb\n}\n",
        );
    }

    #[test]
    fn a_block_inside_an_element_head_prints_canonically() {
        // The two sugars compose: a block in a head item is still a block.
        assert_construct(
            "fun f() {\n\t<div .styled(const css{color(\"red\");}) />\n}\n",
            "fun f() {\n\t<div .styled(const css { color(\"red\"); }) />\n}\n",
        );
    }

    // --- Prefix-operator precedence (unary-minus.vl) -------------------------

    // A prefix operator binds tighter than every binary operator, so a
    // parenthesized binary operand keeps its parens — dropping them reparses
    // `-2 + 3`. (This tripped the net; the operand minimum was too low.)
    #[test]
    fn unary_minus_over_a_parenthesized_binary_keeps_parens() {
        assert_construct("fun f() {\n\t-(2 + 3)\n}\n", "fun f() {\n\t-(2 + 3)\n}\n");
    }

    // `- -x` and `--x` lex identically (vilan has no `--` operator); a nested
    // prefix (precedence 10) never wraps, so double negation collapses.
    #[test]
    fn double_negation_collapses() {
        assert_construct("fun f() {\n\t- -x\n}\n", "fun f() {\n\t--x\n}\n");
    }

    // A binary subtraction of a negated operand needs no parens — the right
    // operand is a prefix form, which binds tighter than `-`.
    #[test]
    fn binary_subtract_of_a_negative() {
        assert_construct("fun f() {\n\t3 - -2\n}\n", "fun f() {\n\t3 - -2\n}\n");
    }

    #[test]
    fn plain_prefix_operands_round_trip() {
        assert_construct("fun f() {\n\t-x\n}\n", "fun f() {\n\t-x\n}\n");
        assert_construct("fun f() {\n\t!ok\n}\n", "fun f() {\n\t!ok\n}\n");
    }

    // The same precedence rule applies to every prefix operator, not just `-`.
    #[test]
    fn reference_of_a_parenthesized_binary_keeps_parens() {
        assert_construct("fun f() {\n\t&(a + b)\n}\n", "fun f() {\n\t&(a + b)\n}\n");
    }

    // --- Lift-chain postfix subjects (lift-chain.vl) -------------------------

    // A `?.` chain absorbs a following `.member` into its continuation, so a
    // member access on the *result* of a lift must parenthesize it —
    // `(a?.b).c`, not `a?.b.c` (which pulls `.c` inside the lift).
    #[test]
    fn member_access_on_a_lift_result_wraps_the_lift() {
        assert_construct("fun f() {\n\t(x?.y).z\n}\n", "fun f() {\n\t(x?.y).z\n}\n");
    }

    // Likewise a call on a lift result: `(a?.b)()`.
    #[test]
    fn call_on_a_lift_result_wraps_the_lift() {
        assert_construct("fun f() {\n\t(x?.y)()\n}\n", "fun f() {\n\t(x?.y)()\n}\n");
    }

    // Without parens the postfixes belong inside the lift, so none are added:
    // `.z` is absorbed, `!` (assert-or-return) is not, and both chain flat.
    #[test]
    fn absorbed_and_unabsorbed_lift_postfixes_need_no_parens() {
        assert_construct("fun f() {\n\tx?.y.z\n}\n", "fun f() {\n\tx?.y.z\n}\n");
        assert_construct("fun f() {\n\tx?.y!\n}\n", "fun f() {\n\tx?.y!\n}\n");
        assert_construct("fun f() {\n\tx?.y!.z\n}\n", "fun f() {\n\tx?.y!.z\n}\n");
    }

    // --- Tuple / array destructuring bindings (destructuring.vl, math.vl,
    //     reactive-owner.vl, fixed-arrays.vl) --------------------------------

    #[test]
    fn let_tuple_destructure() {
        assert_construct(
            "fun f() {\n\tlet (a,b)=pair;\n}\n",
            "fun f() {\n\tlet (a, b) = pair;\n}\n",
        );
    }

    #[test]
    fn nested_let_tuple_destructure() {
        assert_construct(
            "fun f() {\n\tlet (n, (m, label)) = x;\n}\n",
            "fun f() {\n\tlet (n, (m, label)) = x;\n}\n",
        );
    }

    #[test]
    fn let_and_mut_array_destructure() {
        assert_construct(
            "fun f() {\n\tlet [a, b] = arr;\n}\n",
            "fun f() {\n\tlet [a, b] = arr;\n}\n",
        );
        assert_construct(
            "fun f() {\n\tmut [r0, r1] = right;\n}\n",
            "fun f() {\n\tmut [r0, r1] = right;\n}\n",
        );
    }

    #[test]
    fn typed_tuple_destructure() {
        assert_construct(
            "fun f() {\n\tlet (a, b): (i32, str) = x;\n}\n",
            "fun f() {\n\tlet (a, b): (i32, str) = x;\n}\n",
        );
    }

    // A match tuple binding has two source spellings that parse identically:
    // `let (a, b)` (keyword factored out) and `(let a, let b)` (per-element).
    // Both are in the corpus, so the printer reproduces whichever was written —
    // this round-trip fails if the printer canonicalizes to one form.
    #[test]
    fn match_tuple_binding_keeps_its_source_spelling() {
        let canonical = "fun f() {\n\tmatch z {\n\t\tlet (a, b) => 0,\n\t\tSome(let (c, d)) => 1,\n\t\tSome((let e, let g)) => 2,\n\t}\n}\n";
        assert_construct(canonical, canonical);
    }

    // --- Fixed-array literals and types (fixed-arrays.vl) --------------------

    #[test]
    fn array_repeat_literal() {
        assert_construct(
            "fun f() {\n\tlet z = [0;4];\n}\n",
            "fun f() {\n\tlet z = [0; 4];\n}\n",
        );
    }

    // An aggregate repeat — a struct literal value copied into each slot.
    #[test]
    fn aggregate_array_repeat_literal() {
        assert_construct(
            "fun f() {\n\tmut cells = [Cell { n = 7 }; 3];\n}\n",
            "fun f() {\n\tmut cells = [Cell { n = 7 }; 3];\n}\n",
        );
    }

    #[test]
    fn fixed_array_type_in_a_signature() {
        assert_construct(
            "fun total(values:[i32;3]):i32 { 0 }\n",
            "fun total(values: [i32; 3]): i32 {\n\t0\n}\n",
        );
    }

    // Nested fixed-array type: `[[i32; 2]; 3]`.
    #[test]
    fn nested_fixed_array_type() {
        assert_construct(
            "fun grid(): [[i32; 2]; 3] {\n\tg\n}\n",
            "fun grid(): [[i32; 2]; 3] {\n\tg\n}\n",
        );
    }

    // --- Sized / hex / suffixed numerics (numeric-types.vl, math.vl) ---------

    // The number printer round-trips a width suffix, a float suffix, a hex
    // literal, and a `BigInt` suffix (all already handled — pinned as an edge).
    #[test]
    fn suffixed_hex_and_float_numerics() {
        let canonical = "fun f() {\n\tlet a = 0xFFu8;\n\tlet b = 2.25f32;\n\tlet c = 7n;\n\tlet d = 9007199254740992i53;\n}\n";
        assert_construct(canonical, canonical);
    }

    // --- Macro forms (macro-block.vl, macro-derive.vl, macro-invoke.vl) ------

    #[test]
    fn macro_fun_definition() {
        assert_construct(
            "macro fun make(): Source { source(\"\") }\n",
            "macro fun make(): Source {\n\tsource(\"\")\n}\n",
        );
    }

    // The EXPORTED spelling (tracker N91). Fifteen of std's macros carry it
    // after S6's curation — `hash.vl`'s one, `json.vl`'s six, `rpc.vl`'s eight —
    // and the wrapper is its own node: `export`'s arm prints the marker and
    // recurses, and `needs_semicolon` has to look THROUGH it to find the
    // `MacroFun` that takes none. `export let x = 1;` is the same rule seen
    // from the other side, and getting it wrong there printed a statement with
    // no terminator, which did not re-parse, which bailed the whole file
    // silently.
    #[test]
    fn exported_macro_fun_definition() {
        assert_construct(
            "export macro fun make(): Source { source(\"\") }\n",
            "export macro fun make(): Source {\n\tsource(\"\")\n}\n",
        );
    }

    // A macro declared with an `Item` parameter, which is the derive shape all
    // fifteen of std's exported macros are written in.
    #[test]
    fn exported_macro_fun_taking_an_item() {
        let canonical = "export macro fun Marker(item: Item): Source {\n\tsource(\"\")\n}\n";
        assert_construct(canonical, canonical);
    }

    // A `macro { .. }` block in item position: its body is a statement block and
    // it takes no `;` (like an item declaration). A body with several statements
    // (a "family" of items stamped at expansion) reprints on its own lines.
    #[test]
    fn macro_block_in_item_position() {
        assert_construct(
            "macro {\n\tmut generated = \"\";\n\tsource(generated)\n}\n",
            "macro {\n\tmut generated = \"\";\n\tsource(generated)\n}\n",
        );
    }

    // A `macro { .. }` block in expression position is the `let`'s value, so the
    // terminating `;` belongs to the `let`.
    #[test]
    fn macro_block_in_expression_position() {
        assert_construct(
            "fun f() {\n\tlet folded = macro {\n\t\tsource(i\"1\")\n\t};\n}\n",
            "fun f() {\n\tlet folded = macro {\n\t\tsource(i\"1\")\n\t};\n}\n",
        );
    }

    // A `macro name(args)` invocation in item position takes a `;`; its
    // arguments are syntax, reprinted verbatim from source.
    #[test]
    fn macro_invocation_in_item_position() {
        assert_construct(
            "macro constants(zero, one, two);\n",
            "macro constants(zero, one, two);\n",
        );
    }

    // In expression position the invocation splices in place; a closure argument
    // is reprinted verbatim (spans only are kept, so it is never rebuilt).
    #[test]
    fn macro_invocation_in_expression_position() {
        assert_construct(
            "fun f() {\n\tprint(macro unroll(4, |i: i32| accumulate(i)))\n}\n",
            "fun f() {\n\tprint(macro unroll(4, |i: i32| accumulate(i)))\n}\n",
        );
    }

    // A user macro attribute sits on its own line above the item it annotates —
    // with no arguments (`[derive_display]`) and with verbatim ones (`[grow(a, b)]`).
    #[test]
    fn macro_attribute_without_and_with_arguments() {
        assert_construct(
            "[derive_display]\nstruct Point {\n\tx: i32,\n}\n",
            "[derive_display]\nstruct Point {\n\tx: i32,\n}\n",
        );
        assert_construct(
            "[grow(a, b)]\nstruct Grid {\n\tn: i32,\n}\n",
            "[grow(a, b)]\nstruct Grid {\n\tn: i32,\n}\n",
        );
    }

    // A `[derive(A, B)]` built-in derive on a struct (already handled — pinned
    // as an E13 edge alongside the user-macro attribute above).
    #[test]
    fn derive_attributed_struct() {
        assert_construct(
            "[derive(Json, Debug)]\nstruct Packet {\n\tkind: u8,\n}\n",
            "[derive(Json, Debug)]\nstruct Packet {\n\tkind: u8,\n}\n",
        );
    }

    // --- Backlog 47: the std bail set ---------------------------------------
    //
    // Five std files bailed for four missing printer arms and one dropped node,
    // unnoticed because the zero-bail gate watched the CORPUS ALONE — these
    // constructs appear in the standard library and nowhere in `vilan/test`.
    // The gate now watches std, the examples and the templates too
    // (`parse_differential::formattable_files`), and each construct is pinned
    // here per shape rather than only in aggregate.

    /// `(|| void) context turn_scope` — a type carrying the ambient contexts its
    /// value demands. One context may be written bare or parenthesized, and both
    /// reprint as WRITTEN: the parser keeps only the names, so the source decides
    /// (and rewriting `context (a)` to `context a` would be token drift, which is
    /// a bail — the failure mode this whole item is about).
    #[test]
    fn type_with_contexts() {
        assert_construct(
            "fun ctx(body: (|| void) context turn_scope): i32 {\n\t0\n}\n",
            "fun ctx(body: (|| void) context turn_scope): i32 {\n\t0\n}\n",
        );
        assert_construct(
            "fun ctx(body: (|| void) context (a, b)): i32 {\n\t0\n}\n",
            "fun ctx(body: (|| void) context (a, b)): i32 {\n\t0\n}\n",
        );
        assert_construct(
            "fun ctx(body: (|| void) context (a)): i32 {\n\t0\n}\n",
            "fun ctx(body: (|| void) context (a)): i32 {\n\t0\n}\n",
        );
    }

    /// `(U in T: SignalCell<U>)` — a mapped tuple type, and its expression-level
    /// counterpart `(source in sources => source.get())`. The parentheses belong
    /// to each form (the parser consumes them), so the printer emits them.
    #[test]
    fn mapped_type_and_tuple_comprehension() {
        assert_construct(
            "fun combine<T: (2..)>(sources: (U in T: SignalCell<U>)): SignalCell<T> {\n\
             \tlet snapshot = || (source in sources => source.get());\n\
             \tSignal::new(snapshot())\n\
             }\n",
            "fun combine<T: (2..)>(sources: (U in T: SignalCell<U>)): SignalCell<T> {\n\
             \tlet snapshot = || (source in sources => source.get());\n\
             \tSignal::new(snapshot())\n\
             }\n",
        );
    }

    /// B183's zip form keeps every binding, in order, comma-separated.
    #[test]
    fn zipped_tuple_comprehension() {
        assert_construct(
            "fun pairs<T: (2..)>(a: (U in T: Option<U>), b: T): (U in T: bool) {\n\
             \t(x in a,   y in b => x.is_some())\n\
             }\n",
            "fun pairs<T: (2..)>(a: (U in T: Option<U>), b: T): (U in T: bool) {\n\
             \t(x in a, y in b => x.is_some())\n\
             }\n",
        );
    }

    /// `T: (2..)` / `(..10)` / `(..: Display)` / `(2..4: Display)` — a tuple-arity
    /// bound, which REPLACES the trait-bound list. It was dropped outright, so
    /// `combine<T: (2..)>` reprinted as `combine<T>` and the drift bailed
    /// `reactive.vl` entirely. An omitted endpoint stays omitted.
    #[test]
    fn tuple_arity_bounds() {
        assert_construct(
            "fun bounds<A: (..10), B: (..: Display), C: (2..4: Display)>() {\n\tbody()\n}\n",
            "fun bounds<A: (..10), B: (..: Display), C: (2..4: Display)>() {\n\tbody()\n}\n",
        );
    }

    /// `...items: T` — a spread parameter (variadic-generics.md §S). The marker
    /// is three `.` control tokens with no node of its own, so a dropped one is
    /// silent token drift; `mut` may precede it, and the pack type is mandatory
    /// so it always reprints too.
    #[test]
    fn spread_parameters() {
        assert_construct(
            "fun log<T: (..: Display)>(...items: T): i32 {\n\t0\n}\n",
            "fun log<T: (..: Display)>(...items: T): i32 {\n\t0\n}\n",
        );
        assert_construct(
            "fun tail<T: (2..)>(sep: str, mut ...rest: T): i32 {\n\t0\n}\n",
            "fun tail<T: (2..)>(sep: str, mut ...rest: T): i32 {\n\t0\n}\n",
        );
        assert_construct(
            "fun gather<T: (2..)>(...sources: (U in T: SignalCell<U>)): SignalCell<T> {\n\
             \tSignal::new(sources)\n\
             }\n",
            "fun gather<T: (2..)>(...sources: (U in T: SignalCell<U>)): SignalCell<T> {\n\
             \tSignal::new(sources)\n\
             }\n",
        );
    }

    /// `lazy message: str` — a lazy parameter (lazy.md §1). It is a keyword with
    /// no node of its own beyond the flag, so a dropped one is silent token
    /// drift that would change the program's meaning (an argument that ran at
    /// the call instead of inside the callee). Pinned in all three homes it is
    /// legal in, and beside an eager parameter so the prefix is not printed for
    /// the wrong one.
    #[test]
    fn lazy_parameters() {
        assert_construct(
            "fun expect_positive(value: i32, lazy complaint: str): i32 {\n\tvalue\n}\n",
            "fun expect_positive(value: i32, lazy complaint: str): i32 {\n\tvalue\n}\n",
        );
        assert_construct(
            "trait Complainer {\n\tfun complain(self, lazy message: str): str;\n}\n",
            "trait Complainer {\n\tfun complain(self, lazy message: str): str;\n}\n",
        );
        assert_construct(
            "impl Thing {\n\tfun say(self, lazy message: str): str {\n\t\tmessage\n\t}\n}\n",
            "impl Thing {\n\tfun say(self, lazy message: str): str {\n\t\tmessage\n\t}\n}\n",
        );
    }

    /// `lazy let name: T = init;` — a lazy MODULE binding (lazy.md §2). Same
    /// token-drift risk as the parameter above, with a larger consequence: a
    /// dropped `lazy` moves the initializer from first use back to module load.
    #[test]
    fn lazy_module_bindings() {
        assert_construct(
            "lazy let database: Database = Database::open(\"kolt.db\");\n",
            "lazy let database: Database = Database::open(\"kolt.db\");\n",
        );
        assert_construct("lazy let count = 1;\n", "lazy let count = 1;\n");
        // The eager neighbour is untouched.
        assert_construct("let count = 1;\n", "let count = 1;\n");
    }

    /// `void` written as a VALUE prints as `void`; the `Void` the parser
    /// synthesizes for a block with no tail expression is not text and prints as
    /// nothing. Printing both as nothing dropped the argument from
    /// `Verdict::Bad(void)` — token drift, and `option.vl` never formatted again.
    #[test]
    fn written_void_survives_and_a_synthesized_tail_stays_silent() {
        assert_construct(
            "fun voided(): Verdict<i32, void> {\n\tVerdict::Bad(void)\n}\n",
            "fun voided(): Verdict<i32, void> {\n\tVerdict::Bad(void)\n}\n",
        );
        assert_construct("fun empty_tail() {\n}\n", "fun empty_tail() {}\n");
    }
}

#[cfg(test)]
mod const_declaration_printing {
    //! G24's `const let` / `const fun`, and the `export` marker over them
    //! (N89) — this module's family, found the way E13's constructs were: by
    //! writing the form and watching the file come back unchanged.
    //!
    //! `const fun` reached the EXPRESSION printer's `const` arm, which prints
    //! its inner node as an operand — and a `fun` declaration is not one, so it
    //! fell to that printer's `_ => bailed` and the whole file returned
    //! unformatted while `--check` called it clean. The `;` was wrong under it:
    //! `needs_semicolon` asked the node under `export` and not the one under
    //! `const`, so the printer wrote `const fun f() { .. };`, which does not
    //! re-parse. Nothing caught either, because no file in the estate writes
    //! the form and `formatter_never_silently_bails` asserts the bail set over
    //! the tree.

    use super::bailing_constructs::assert_construct;

    #[test]
    fn a_const_declaration_prints_and_the_export_marker_rides_it() {
        assert_construct(
            "const fun answer():i32 {\n  42\n}\n",
            "const fun answer(): i32 {\n\t42\n}\n",
        );
        assert_construct(
            "export const fun answer():i32 {\n  42\n}\n",
            "export const fun answer(): i32 {\n\t42\n}\n",
        );
        // The `const let` half already printed — through the expression
        // printer, whose `let` arm IS an operand — and is pinned beside it so
        // the pair cannot drift apart.
        assert_construct(
            "const let    value: i32 = 1;\n",
            "const let value: i32 = 1;\n",
        );
        assert_construct(
            "export const let    value: i32 = 1;\n",
            "export const let value: i32 = 1;\n",
        );
    }

    /// B487: a `const` declaration carries the label prefix, and prints it as
    /// every declaration does (B485 §6.2) — each attribute on its own line,
    /// the keywords on the signature, `export` ahead of `const`. Written in
    /// either order around `export`.
    #[test]
    fn a_const_declarations_labels_print_above_its_keywords() {
        for (written, expected) in [
            (
                "[deprecated(\"use g\")] [must_use] const fun f(): i32 { 1 }\n",
                "[deprecated(\"use g\")]\n[must_use]\nconst fun f(): i32 {\n\t1\n}\n",
            ),
            (
                "export [internal(\"why\")] const fun f(): i32 { 1 }\n",
                "[internal(\"why\")]\nexport const fun f(): i32 {\n\t1\n}\n",
            ),
            (
                "[internal(\"why\")] const let x = 1;\n",
                "[internal(\"why\")]\nconst let x = 1;\n",
            ),
            (
                "[deprecated(\"use y\")] export const let y: i32 = 1;\n",
                "[deprecated(\"use y\")]\nexport const let y: i32 = 1;\n",
            ),
        ] {
            assert_construct(written, expected);
        }
    }

    /// N108: the other half of `Node::Const` — the weak-precedence EXPRESSION
    /// prefix, whose statement form takes its `;` like any other expression
    /// statement.
    ///
    /// `needs_semicolon` forwarded through `Const` unconditionally, so a
    /// `const { .. }` statement asked `Node::Block`'s question and got "no
    /// terminator". It does not re-parse: a module-level `const { .. }` with no
    /// `;` is a parse error, and so is a non-tail one inside a block. The
    /// printer's own safety net caught it, which is why the failure looked like
    /// an unrelated DECLINE naming the file's first item rather than a wrong
    /// reprint — kolt's `client.vl` carries such a block (its asset bundle plus
    /// the preflight styles) and the whole file was undeformattable on that
    /// account, which is how the bug was found.
    #[test]
    fn a_const_expression_statement_keeps_its_terminator() {
        // Module level, the kolt shape: a `const` block of build-time calls.
        assert_construct(
            "const {\n  bundle(\"static/robots.txt\");\n};\n",
            "const {\n\tbundle(\"static/robots.txt\");\n};\n",
        );
        // Inside a block, NOT the tail — the position where the missing `;`
        // stops the file parsing rather than quietly changing its meaning.
        assert_construct(
            "fun f() {\n  const { 1 };\n  let value = 2;\n}\n",
            "fun f() {\n\tconst {\n\t\t1\n\t};\n\tlet value = 2;\n}\n",
        );
        // The block-bearing expressions under the prefix answer the same way:
        // `const` makes them operands, and an operand statement is terminated.
        assert_construct(
            "fun f() {\n  const if true { 1 } else { 2 };\n  let value = 2;\n}\n",
            "fun f() {\n\tconst if true { 1 } else { 2 };\n\tlet value = 2;\n}\n",
        );
        assert_construct(
            "fun f() {\n  const match 1 { _ => 1, };\n  let value = 2;\n}\n",
            "fun f() {\n\tconst match 1 {\n\t\t_ => 1,\n\t};\n\tlet value = 2;\n}\n",
        );
        // And a non-block `const` operand, which was already terminated — it is
        // in the pin so the two halves of the variant cannot drift apart.
        assert_construct(
            "fun f() {\n  const 1 + 2;\n}\n",
            "fun f() {\n\tconst 1 + 2;\n}\n",
        );
    }
}

#[cfg(test)]
mod paren_groups {
    //! **User-written parentheses are preserved.** A `(…)` group the user wrote
    //! reprints as a group — the formatter does not adjudicate whether it was
    //! redundant, because a redundant group is usually deliberate clarity
    //! (`const (chain + reveal)`).
    //!
    //! Until the formatter's parse recorded groups, every one of these shapes
    //! bailed the WHOLE FILE: the parser dissolved `(expr)` to its inner
    //! expression, the printer put back only the parentheses precedence
    //! demanded, and the re-lex safety net — seeing an output two tokens short —
    //! returned the file's original bytes (which `fmt --check` then called
    //! clean). The formatter now parses in group-preserving mode
    //! (`parsing::parse_preserving_groups`), so the group is a node and reprints
    //! as written.
    //!
    //! Each pin runs the full formatter contract through `assert_construct`:
    //! same tokens out, no silent bail, canonical, idempotent, round-tripping.
    use super::bailing_constructs::assert_construct;
    use super::format;

    // --- The shapes that used to bail ---------------------------------------

    /// `let b = (1 + 2);` — a redundant group around a binary in a `let` value.
    #[test]
    fn a_redundant_group_in_a_let_value() {
        assert_construct(
            "fun f() {\n\tlet b = (1 + 2);\n}\n",
            "fun f() {\n\tlet b = (1 + 2);\n}\n",
        );
    }

    /// `let b = (x);` — a group around a BARE NAME. The atom case is the one
    /// precedence can never reconstruct (an atom is precedence 100, so no
    /// operand minimum ever wraps it), which is why it bailed.
    #[test]
    fn a_redundant_group_around_a_bare_name() {
        assert_construct(
            "fun f() {\n\tlet b = (x);\n}\n",
            "fun f() {\n\tlet b = (x);\n}\n",
        );
    }

    /// `(300).as_u8()` — the same atom case in method-subject position, the
    /// shape that kept `numeric-types.vl` in the corpus bail ledger through
    /// E13. The corpus sites were canonicalized away then; the shape is legal
    /// vilan and now formats.
    #[test]
    fn a_redundant_group_around_a_number_literal_subject() {
        assert_construct(
            "fun f() {\n\tlet b = (300).as_u8();\n}\n",
            "fun f() {\n\tlet b = (300).as_u8();\n}\n",
        );
    }

    /// `ret (1 + 2);` — the group survives an early return.
    #[test]
    fn a_redundant_group_in_a_return() {
        assert_construct(
            "fun f() {\n\tret (1 + 2);\n}\n",
            "fun f() {\n\tret (1 + 2);\n}\n",
        );
    }

    /// `f((1 + 2))` — a group as a call argument, where the call's own
    /// parentheses sit right beside the group's.
    #[test]
    fn a_redundant_group_as_a_call_argument() {
        assert_construct(
            "fun f() {\n\tg((1 + 2))\n}\n",
            "fun f() {\n\tg((1 + 2))\n}\n",
        );
    }

    /// `const (a.b(1) + c)` — the website's shape. `const` captures everything
    /// to its right, so the group is pure clarity; it is kept.
    #[test]
    fn a_redundant_group_after_const() {
        assert_construct(
            "fun f() {\n\tlet b = const (a.b(1) + c);\n}\n",
            "fun f() {\n\tlet b = const (a.b(1) + c);\n}\n",
        );
    }

    /// Nested redundant groups are preserved as written — one node per pair of
    /// parentheses, so `((x))` neither collapses to `(x)` nor to `x`.
    #[test]
    fn nested_redundant_groups_are_preserved_as_written() {
        assert_construct(
            "fun f() {\n\tlet b = ((x));\n}\n",
            "fun f() {\n\tlet b = ((x));\n}\n",
        );
        assert_construct(
            "fun f() {\n\tlet b = (((1 + 2)));\n}\n",
            "fun f() {\n\tlet b = (((1 + 2)));\n}\n",
        );
    }

    // --- Parentheses the printer would have added anyway ---------------------

    /// A group precedence REQUIRES is printed exactly once. The printer's own
    /// wrapping (`print_operand`'s minimum) sees a recorded group as an atom
    /// (precedence 100) and so never wraps it a second time — no `((a + b))`.
    #[test]
    fn a_precedence_required_group_is_not_doubled() {
        for (source, expected) in [
            // A binary operand of a tighter binary.
            ("(a + b) * c", "(a + b) * c"),
            // A binary operand of a prefix operator.
            ("-(2 + 3)", "-(2 + 3)"),
            ("&(a + b)", "&(a + b)"),
            // A member/index result being CALLED — `(self.fn)()` is a
            // field-closure call, `self.fn()` a method call.
            ("(self.fn)()", "(self.fn)()"),
            // A `?.` chain as a postfix subject: without the parens the chain
            // absorbs the `.z`.
            ("(x?.y).z", "(x?.y).z"),
        ] {
            assert_construct(
                &format!("fun f(self) {{\n\t{source}\n}}\n"),
                &format!("fun f(self) {{\n\t{expected}\n}}\n"),
            );
        }
    }

    /// The printer still ADDS the parentheses a reparse needs when the source
    /// did not write them — group preservation adds parentheses, it never
    /// removes the reconstruction. (`a + b` written without parens under a
    /// tighter operator can only arise from a source that had them, so the
    /// contrast pinned here is the unparenthesized form staying bare.)
    #[test]
    fn minimal_parentheses_are_still_minimal_without_a_group() {
        assert_construct("fun f() {\n\ta + b * c\n}\n", "fun f() {\n\ta + b * c\n}\n");
        assert_construct("fun f() {\n\tx.y.z\n}\n", "fun f() {\n\tx.y.z\n}\n");
    }

    // --- Idempotency over a paren-heavy fixture ------------------------------

    /// A file whose every statement carries parentheses of some kind — kept,
    /// required, nested, synthetic (`i"…"` expands to a parenthesized
    /// concatenation), and split across lines — is a fixed point, and its
    /// messy spelling canonicalizes to it.
    #[test]
    fn a_paren_heavy_file_is_a_fixed_point() {
        let canonical = "let plain = (1 + 2);\n\
                         let bare = (x);\n\
                         let nested = ((x));\n\
                         let required = (a + b) * c;\n\
                         let prefixed = -(2 + 3);\n\
                         let called = (registry.handler)(1);\n\
                         let text = (i\"hi {name}!\");\n\
                         \n\
                         fun f() {\n\
                         \tg((1 + 2));\n\
                         \tlet wide = const (style()\n\
                         \t\t.display(Display::Flex)\n\
                         \t\t.flex_direction(FlexDirection::Column)\n\
                         \t\t.gap(space(4))\n\
                         \t\t+ reveal);\n\
                         \tret (1 + 2);\n\
                         }\n";
        assert_eq!(
            format(canonical),
            canonical,
            "the paren-heavy fixture is not a fixed point"
        );
        let messy = "let plain=(1+2);\n\
                     let bare=(x);\n\
                     let nested=((x));\n\
                     let required=(a+b)*c;\n\
                     let prefixed= -(2+3);\n\
                     let called=(registry.handler)(1);\n\
                     let text=(i\"hi {name}!\");\n\
                     \n\
                     fun f(){\n\
                     g((1+2));\n\
                     let wide=const (style().display(Display::Flex)\
                     .flex_direction(FlexDirection::Column).gap(space(4))+reveal);\n\
                     ret (1+2);\n\
                     }\n";
        assert_eq!(
            format(messy),
            canonical,
            "the messy spelling did not canonicalize"
        );
    }
}

#[cfg(test)]
mod chain_splitting {
    //! The formatter's width-aware decision at STATEMENT level: a statement
    //! whose inline rendering is wider than [`LINE_BUDGET`] columns (a tab
    //! counting as [`TAB_COLUMNS`]) and whose expression carries a postfix chain
    //! of two or more `.name(…)` call links re-renders with the subject on the
    //! statement's line and every link on its own, one indentation level in.
    //! Everything else about the reprint is unchanged, so each pin runs the full
    //! formatter contract (same tokens out, no silent bail, canonical,
    //! idempotent). The same rule applied to the lines a split PRODUCES — a
    //! link's own line, a list element's — is pinned in
    //! [`super::nested_layout`].
    use super::bailing_constructs::assert_construct;
    use super::{LINE_BUDGET, display_width, format};

    /// The width the formatter measures for one rendered line.
    pub(super) fn columns(line: &str) -> usize {
        display_width(line)
    }

    /// Asserts a fixture line really is over the budget, so that a pin about a
    /// statement *not* splitting proves a rule rather than a short line.
    pub(super) fn assert_over_budget(line: &str) {
        assert!(
            columns(line) > LINE_BUDGET,
            "fixture is only {} columns, so it proves nothing about the budget: {line:?}",
            columns(line)
        );
    }

    // --- The shape (S1/S2) ---------------------------------------------------

    /// The motivating line, from the website's `page.vl`: a style-builder chain
    /// the formatter used to collapse onto one 101-column line.
    #[test]
    fn an_over_width_chain_splits_one_link_per_line() {
        let source = "let stack = const style().display(Display::Flex)\
                      .flex_direction(FlexDirection::Column).gap(space(4));\n";
        assert_over_budget(source.trim_end());
        assert_construct(
            source,
            "let stack = const style()\n\
             \t.display(Display::Flex)\n\
             \t.flex_direction(FlexDirection::Column)\n\
             \t.gap(space(4));\n",
        );
    }

    /// E155, on kolt's generated `src/lucide/lib.vl`: an ELEMENT argument is
    /// atomic to this rule.
    ///
    /// The width rule judges a statement by its FIRST line, which is honest
    /// everywhere except here. The four-link `.child` ladder below is 129
    /// columns inline; the formatter rejoined it, the third `.child`'s
    /// `<path …/>` then broke because the line it landed on was too wide, and
    /// the break took the rest of the chain off the first line WITH it — so the
    /// line the rule measured was 92 columns, under the budget, and the chain
    /// stayed collapsed with an element torn open inside it. The chain is
    /// measured with its elements atomic now, breaks at its links, and each
    /// link then fits on a line of its own.
    ///
    /// The file is generated and kolt excludes it from its own fmt gate, which
    /// is the only reason this was survivable rather than noticed.
    #[test]
    fn an_element_argument_is_atomic_to_the_chain_break_rule() {
        let source = "fun a_arrow_down(): View {\n\t\
                      lucide_frame().child(<path d(\"m14 12 4 4 4-4\") />)\
                      .child(<path d(\"M18 16V7\") />)\
                      .child(<path d(\"m2 16 4.039-9.69a.5.5 0 0 1 .923 0L11 16\") />)\
                      .child(<path d(\"M3.304 13h6.392\") />)\n}\n";
        assert_over_budget(source.lines().nth(1).expect("the chain's line"));
        assert_construct(
            source,
            "fun a_arrow_down(): View {\n\
             \tlucide_frame()\n\
             \t\t.child(<path d(\"m14 12 4 4 4-4\") />)\n\
             \t\t.child(<path d(\"M18 16V7\") />)\n\
             \t\t.child(<path d(\"m2 16 4.039-9.69a.5.5 0 0 1 .923 0L11 16\") />)\n\
             \t\t.child(<path d(\"M3.304 13h6.392\") />)\n\
             }\n",
        );
    }

    /// The other side of the same rule, and what keeps its blast radius to the
    /// shape it was written for: a chain whose element argument fits is left
    /// alone. The measurement is the chain's OWN width with the element inline,
    /// so an element that never needed to break cannot make a short chain split.
    #[test]
    fn a_chain_whose_element_argument_fits_stays_inline() {
        let source = "fun icon(): View {\n\tview().child(<path d(\"M1 1\") />).child(<path d(\"M2 2\") />)\n}\n";
        assert_construct(source, source);
    }

    /// And an element that breaks STRUCTURALLY — more than one child, which is
    /// not a width decision at all — does not drag its chain apart with it. The
    /// probe breaks it too, so the measured first line is short and the rule
    /// answers exactly as it did before E155.
    #[test]
    fn a_structurally_split_element_does_not_break_its_chain() {
        let source = "fun panel(): View {\n\tview().class(\"p\").child(<div>\n\t\t<span>\"a\"</span>\n\t\t<span>\"b\"</span>\n\t</div>)\n}\n";
        let formatted = format(source);
        assert!(
            formatted.contains("view().class(\"p\").child(<div>"),
            "the chain should stay inline around a structurally split element:\n{formatted:?}"
        );
    }

    /// The boundary, arithmetically: `let padded = s.aa("…").bb(2);` is 28
    /// columns of code around the padding string (13 for `let padded = `, 6 for
    /// `s.aa("`, 9 for `").bb(2);`), so 72 padding characters make exactly the
    /// 100-column budget and 73 make 101. At the budget the statement stays
    /// inline; one column over, it splits.
    #[test]
    fn exactly_the_budget_stays_inline_and_one_column_over_splits() {
        let at_budget = format!("let padded = s.aa(\"{}\").bb(2);\n", "P".repeat(72));
        let over_budget = format!("let padded = s.aa(\"{}\").bb(2);\n", "P".repeat(73));
        assert_eq!(columns(at_budget.trim_end()), LINE_BUDGET);
        assert_eq!(columns(over_budget.trim_end()), LINE_BUDGET + 1);
        assert_construct(&at_budget, &at_budget);
        assert_construct(
            &over_budget,
            &format!("let padded = s\n\t.aa(\"{}\")\n\t.bb(2);\n", "P".repeat(73)),
        );
    }

    /// The width is the statement's own line, so its leading indentation counts
    /// (a tab as four columns) and the links land one level past *that* — the
    /// same chain splits inside a block that would have fit at the top level.
    #[test]
    fn indentation_counts_toward_the_budget_and_the_links_indent_past_it() {
        // 97 columns at the top level, 101 inside one block (one tab = four).
        let statement = format!("let padded = s.aa(\"{}\").bb(2);", "P".repeat(69));
        assert_eq!(columns(&statement), LINE_BUDGET - 3);
        assert_construct(
            &format!("fun main() {{\n\t{statement}\n}}\n"),
            &format!(
                "fun main() {{\n\tlet padded = s\n\t\t.aa(\"{}\")\n\t\t.bb(2);\n}}\n",
                "P".repeat(69)
            ),
        );
    }

    /// A block's tail expression is a statement position too — this is the shape
    /// `std::process::rpc_server`'s `serve_rpc` (since retired, E71) reflowed
    /// into.
    #[test]
    fn a_block_tail_expression_splits() {
        let tail = "Server::builder().port(port).on_request(|request| handle(protocol, request))\
                    .on_start(on_ready).build().start()";
        assert_over_budget(&format!("\t{tail}"));
        assert_construct(
            &format!("fun serve(port: i32) {{\n\t{tail}\n}}\n"),
            "fun serve(port: i32) {\n\
             \tServer::builder()\n\
             \t\t.port(port)\n\
             \t\t.on_request(|request| handle(protocol, request))\n\
             \t\t.on_start(on_ready)\n\
             \t\t.build()\n\
             \t\t.start()\n\
             }\n",
        );
    }

    /// Every statement-value position reaches the chain through its prefix — an
    /// assignment's right-hand side, a `ret` value, an `await` operand — not
    /// just a `let` initializer. Each fixture is one column over the budget
    /// (`\ttotal = s.aa("…").bb(2);` is 27 columns around the padding, `\tret
    /// s.aa("…").bb(2)` is 22, `\tlet awaited = await s.aa("…").bb(2);` is 39).
    #[test]
    fn an_assignment_a_return_and_an_await_all_split() {
        let assignment = format!(
            "fun main() {{\n\ttotal = s.aa(\"{}\").bb(2);\n}}\n",
            "P".repeat(74)
        );
        let returned = format!(
            "fun give(): i32 {{\n\tret s.aa(\"{}\").bb(2)\n}}\n",
            "P".repeat(79)
        );
        let awaited = format!(
            "fun main() {{\n\tlet awaited = await s.aa(\"{}\").bb(2);\n}}\n",
            "P".repeat(62)
        );
        assert_construct(
            &assignment,
            &format!(
                "fun main() {{\n\ttotal = s\n\t\t.aa(\"{}\")\n\t\t.bb(2);\n}}\n",
                "P".repeat(74)
            ),
        );
        assert_construct(
            &returned,
            &format!(
                "fun give(): i32 {{\n\tret s\n\t\t.aa(\"{}\")\n\t\t.bb(2)\n}}\n",
                "P".repeat(79)
            ),
        );
        assert_construct(
            &awaited,
            &format!(
                "fun main() {{\n\tlet awaited = await s\n\t\t.aa(\"{}\")\n\t\t.bb(2);\n}}\n",
                "P".repeat(62)
            ),
        );
    }

    // --- What does *not* split ------------------------------------------------

    /// The collapse is preserved: a chain the author split by hand that fits the
    /// budget still comes back as one line. The choice is purely width-driven.
    #[test]
    fn an_under_width_hand_split_chain_collapses() {
        assert_construct(
            "fun main() {\n\tlet short = one()\n\t\t.two(2)\n\t\t.three(3);\n}\n",
            "fun main() {\n\tlet short = one().two(2).three(3);\n}\n",
        );
    }

    /// A chain that is a call's LAST argument breaks there
    /// (`proposal/argument-tail-descent.md`): the statement is not itself a
    /// chain, so its only breakable construct is the one inside the argument,
    /// and the permission now reaches it. The links indent one level past the
    /// statement and the enclosing `))` glues after the last of them.
    ///
    /// This pin asserted the opposite until backlog 43 — that was
    /// `Split::Statement`'s v1 scope, and the line simply stayed long.
    #[test]
    fn a_chain_nested_in_an_argument_splits_at_the_tail() {
        let source = "let nested = outer(subject.first(1).second(2).third(3).fourth(4)\
                      .fifth(5).sixth(666666666666666666));\n";
        assert_over_budget(source.trim_end());
        assert_construct(
            source,
            "let nested = outer(subject\n\
             \t.first(1)\n\
             \t.second(2)\n\
             \t.third(3)\n\
             \t.fourth(4)\n\
             \t.fifth(5)\n\
             \t.sixth(666666666666666666));\n",
        );
    }

    /// One `.name(…)` link is not a chain - the link keeps its line - and a
    /// long call that is not a chain at all breaks its ARGUMENTS, one per line
    /// (E321).
    #[test]
    fn a_single_link_and_a_plain_long_call_break_their_arguments() {
        let single_link = "let value = subject\
                           .only_one_link_here_but_a_very_long_one_indeed_truly_yes_it_is_here\
                           (1234567890123);\n";
        let plain_call = "let value = plain_function_call_with_no_chain_at_all(argument_one, \
                          argument_two, argument_three_xyzz);\n";
        assert_over_budget(single_link.trim_end());
        assert_over_budget(plain_call.trim_end());
        assert_construct(
            single_link,
            "let value = subject.only_one_link_here_but_a_very_long_one_indeed_truly_yes_it_is_here(\n\
             \t1234567890123,\n\
             );\n",
        );
        assert_construct(
            plain_call,
            "let value = plain_function_call_with_no_chain_at_all(\n\
             \targument_one,\n\
             \targument_two,\n\
             \targument_three_xyzz,\n\
             );\n",
        );
    }

    /// E137, the motivating line — from kolt's theme picker, 220 columns and
    /// stable at 220 before this. ONE `.map(…)` link, so the width door was shut
    /// and the whole statement was exempt from the budget at any width.
    ///
    /// The link takes a line of its own, and that is what gives the closure body
    /// an indentation level to break its own two-link chain into. Every line of
    /// the result is inside the budget.
    #[test]
    fn a_single_link_carrying_a_closure_chain_breaks_one_call_per_line() {
        let source = "fun pick() {\n\
                      \tlet selected_theme = combine((filtered_themes, selected_index))\
                      .map(|(themes, selected_index)| themes.find(|theme| theme == \
                      initial_theme).or_else(|| themes.get(selected_index.clamp(0, \
                      themes.len()))));\n\
                      }\n";
        assert_over_budget(source.lines().nth(1).unwrap());
        assert_construct(
            source,
            "fun pick() {\n\
             \tlet selected_theme = combine((filtered_themes, selected_index))\n\
             \t\t.map(|(themes, selected_index)| themes\n\
             \t\t\t.find(|theme| theme == initial_theme)\n\
             \t\t\t.or_else(|| themes.get(selected_index.clamp(0, themes.len()))));\n\
             }\n",
        );
    }

    /// The other side of the same door: a one-link chain that FITS is left
    /// alone, closure argument or not. The door is a width rule, and nothing
    /// about carrying a closure makes a line that fits worth breaking.
    #[test]
    fn a_short_single_link_chain_with_a_closure_stays_inline() {
        let source = "let picked = combine((a, b)).map(|(x, y)| x.find(|t| t == y));\n";
        assert!(columns(source.trim_end()) <= LINE_BUDGET);
        assert_construct(source, source);
    }

    /// And the narrowing that keeps the door honest: the one-link split is
    /// MEASURED, not assumed. `raw.map(|entry| Entry { … })` is 156 columns and
    /// breaks — but at the struct literal, where the descent already reaches,
    /// under a `raw.map(` that fits. Splitting the chain first would put `raw`
    /// alone on a line and buy nothing. (`vilan/std/src/fs.vl`.)
    #[test]
    fn a_single_link_whose_argument_breaks_in_place_keeps_the_link_inline() {
        let source = "fun scan() {\n\
                      \traw.map(|entry| Entry { name = entry.name(), is_directory = \
                      entry.is_directory(), is_file = entry.is_file(), is_symlink = \
                      entry.is_symlink() })\n\
                      }\n";
        assert_over_budget(source.lines().nth(1).unwrap());
        assert_construct(
            source,
            "fun scan() {\n\
             \traw.map(|entry| Entry {\n\
             \t\tname = entry.name(),\n\
             \t\tis_directory = entry.is_directory(),\n\
             \t\tis_file = entry.is_file(),\n\
             \t\tis_symlink = entry.is_symlink(),\n\
             \t})\n\
             }\n",
        );
    }

    /// WIDTH does not split a statement that spans lines: the budget is read from
    /// the opening line (backlog 44), and here that line fits. The spanning link
    /// is the chain's LAST, so the seam rule (`proposal/chain-seam-split.md`) has
    /// nothing to say about it either — which is what makes this a pin about
    /// width rather than about the trailing closure.
    ///
    /// This fixture used to end `}).on("beta", …)`, which is a seam, and the
    /// pin asserted it stayed inline. That expectation moved with backlog 48;
    /// the seam form is pinned in [`super::chain_seam_layout`].
    #[test]
    fn a_spanning_last_link_is_not_split_by_width() {
        let source = "fun main() {\n\
                      \tlet built = registry.first(argument).on(\"beta\", |event| {\n\
                      \t\thandle(event);\n\
                      \t});\n\
                      }\n";
        assert_construct(source, source);
    }

    /// A `?.` lift chain absorbs everything that follows it into one node, so it
    /// has no postfix spine to break: it stays inline (a v1 gap, recorded here so
    /// the behavior is a decision rather than an accident).
    #[test]
    fn a_lift_chain_stays_inline() {
        let source = "let lifted = alpha?.beta(1).gamma(2)\
                      .delta(\"ZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZ\");\n";
        assert_over_budget(source.trim_end());
        assert_construct(source, source);
    }

    // --- Glue and continuations (S3/S4) --------------------------------------

    /// A non-call postfix — a plain member, an index, a `!` — glues to the
    /// segment printed before it rather than taking a line of its own.
    #[test]
    fn non_call_postfixes_glue_to_the_preceding_segment() {
        let member = format!(
            "let glued = alpha.beta(1).gamma.delta(\"{}\");\n",
            "G".repeat(60)
        );
        let indexed = format!(
            "let glued = alpha.beta(1)[0].gamma(2).delta(\"{}\");\n",
            "G".repeat(53)
        );
        let asserted = format!(
            "let glued = alpha.beta(1)!.gamma(2)!.delta(\"{}\");\n",
            "G".repeat(54)
        );
        assert_over_budget(member.trim_end());
        assert_over_budget(indexed.trim_end());
        assert_over_budget(asserted.trim_end());
        assert_construct(
            &member,
            &format!(
                "let glued = alpha\n\t.beta(1).gamma\n\t.delta(\"{}\");\n",
                "G".repeat(60)
            ),
        );
        assert_construct(
            &indexed,
            &format!(
                "let glued = alpha\n\t.beta(1)[0]\n\t.gamma(2)\n\t.delta(\"{}\");\n",
                "G".repeat(53)
            ),
        );
        assert_construct(
            &asserted,
            &format!(
                "let glued = alpha\n\t.beta(1)!\n\t.gamma(2)!\n\t.delta(\"{}\");\n",
                "G".repeat(54)
            ),
        );
    }

    /// The website's `heading` shape: the chain is the left operand of a `+`, so
    /// the operator and its right operand continue on their own line at the
    /// links' indentation, with the terminator glued after.
    #[test]
    fn a_chain_operand_of_a_binary_puts_the_continuation_on_its_own_line() {
        let source = "let heading = const style().raw(\"font-family\", display_face)\
                      .font_size(Length::px(32.0)).raw(\"line-height\", \"48px\")\
                      .font_weight(600).margin(space(0)) + reveal;\n";
        assert_over_budget(source.trim_end());
        assert_construct(
            source,
            "let heading = const style()\n\
             \t.raw(\"font-family\", display_face)\n\
             \t.font_size(Length::px(32.0))\n\
             \t.raw(\"line-height\", \"48px\")\n\
             \t.margin(space(0))\n\
             \t.font_weight(600)\n\
             \t+ reveal;\n",
        );
    }

    /// The same statement as the website actually writes it, with the redundant
    /// parentheses `const (…)` around the sum. The group is the source's own, so
    /// the split happens INSIDE it and the closing paren glues after the
    /// continuation — the parentheses are preserved, not adjudicated.
    #[test]
    fn a_parenthesized_chain_operand_keeps_its_parentheses() {
        assert_construct(
            "let heading = const (style().raw(\"font-family\", display_face)\
             .font_size(Length::px(32.0)).raw(\"line-height\", \"48px\")\
             .font_weight(600).margin(space(0)) + reveal);\n",
            "let heading = const (style()\n\
             \t.raw(\"font-family\", display_face)\n\
             \t.font_size(Length::px(32.0))\n\
             \t.raw(\"line-height\", \"48px\")\n\
             \t.margin(space(0))\n\
             \t.font_weight(600)\n\
             \t+ reveal);\n",
        );
    }

    // --- Comments and idempotency (S6/S7) ------------------------------------

    /// A comment written between two links attaches to the link it precedes
    /// (`proposal/split-comment-attachment.md`). It also FORCES the split form:
    /// collapsed, the chain has no line to keep the comment on, which is how it
    /// used to end up orphaned below the whole statement. Both fixtures are
    /// therefore fixed points — what the author wrote is what comes back.
    #[test]
    fn a_mid_chain_comment_attaches_to_its_link() {
        let short = "fun main() {\n\tlet short = one()\n\t\t// a note\n\t\t.two(2)\n\
                     \t\t.three(3);\n\tdone()\n}\n";
        assert_construct(short, short);
        let long = format!(
            "fun main() {{\n\tlet padded = s\n\t\t// a note\n\t\t.aa(\"{}\")\n\t\t.bb(2);\n\
             \tdone()\n}}\n",
            "P".repeat(69)
        );
        assert_construct(&long, &long);
    }

    /// Formatting is a fixed point over a file that mixes both forms: the split
    /// chains stay split, the inline ones stay inline, and nothing drifts on a
    /// second pass.
    #[test]
    fn a_file_mixing_split_and_inline_chains_is_a_fixed_point() {
        let source = "let stack = const style().display(Display::Flex)\
                      .flex_direction(FlexDirection::Column).gap(space(4));\n\
                      \n\
                      let small = style().gap(space(4));\n\
                      \n\
                      fun main() {\n\
                      \tlet nested = outer(subject.first(1).second(2).third(3).fourth(4)\
                      .fifth(5).sixth(666666666666666666));\n\
                      \tregistry.on(\"alpha\", handle_alpha).on(\"beta\", handle_beta)\
                      .on(\"gamma\", handle_gamma).build_this()\n\
                      }\n";
        let once = format(source);
        assert_eq!(format(&once), once, "formatting is not a fixed point");
        assert!(
            once.contains("let stack = const style()\n\t.display(Display::Flex)\n"),
            "the wide chain did not split:\n{once}"
        );
        assert!(
            once.contains("let small = style().gap(space(4));\n"),
            "the narrow chain did not stay inline:\n{once}"
        );
        assert!(
            once.contains("\tlet nested = outer(subject\n\t\t.first(1)\n"),
            "the chain nested in an argument did not split at the tail:\n{once}"
        );
        assert!(
            once.contains("\tregistry\n\t\t.on(\"alpha\", handle_alpha)\n"),
            "the wide tail chain did not split:\n{once}"
        );
    }
}

#[cfg(test)]
mod nested_layout {
    //! The budget is per-LINE and applies RECURSIVELY. A split chain gives each
    //! `.name(…)` link its own continuation line, so each link's line is
    //! measured the same way a statement's is; over budget, the link's call
    //! breaks its LAST argument one indentation level deeper — a nested chain
    //! into links, a list literal into elements — and the descent walks through
    //! nested calls until it reaches something breakable. A list element's line
    //! is measured the same way, so an element that is itself a chain splits
    //! too. Entry is width only, at every level: what fits stays inline.
    //!
    //! Each pin runs the whole formatter contract through `assert_construct`
    //! (same tokens out — nothing dropped, comments included — no silent bail,
    //! canonical form reached in ONE pass, idempotent).
    use super::bailing_constructs::assert_construct;
    use super::chain_splitting::{assert_over_budget, columns};
    use super::{LINE_BUDGET, format};

    // --- R1: a link's own line is measured, and its argument splits ----------

    /// The motivating shape, from the website's `art.vl` `diagram()`: a
    /// hand-nested `std::web::ui` view tree flattened onto one line. The statement's
    /// chain splits, then each `.child(…)` link whose OWN line overflows splits
    /// its argument tree one level deeper — its subject staying on the link's
    /// line after `.child(`, its links one level in, and the enclosing call's
    /// `)` gluing after the argument's last line. The subtrees that fit stay
    /// inline (R2), which is what keeps the shape readable rather than maximal.
    #[test]
    fn an_over_budget_link_splits_its_argument_tree() {
        assert_construct(
            "fun diagram(): View {\n\
             \tview(\"div\").styled(art_stage).child(grain()).child(view(\"div\")\
             .styled(dg_source).child(view(\"p\").styled(art_tab).text(\"notes.vl - one source\"))\
             .child(view(\"div\").styled(art_code).child(ln([kw(\"let\"), t(\" notes\")]))))\n\
             }\n",
            "fun diagram(): View {\n\
             \tview(\"div\")\n\
             \t\t.styled(art_stage)\n\
             \t\t.child(grain())\n\
             \t\t.child(view(\"div\")\n\
             \t\t\t.styled(dg_source)\n\
             \t\t\t.child(view(\"p\").styled(art_tab).text(\"notes.vl - one source\"))\n\
             \t\t\t.child(view(\"div\").styled(art_code)\
             .child(ln([kw(\"let\"), t(\" notes\")]))))\n\
             }\n",
        );
    }

    /// The boundary one level in, arithmetically. A link's line is its
    /// indentation (one tab = four columns) plus the link's own rendering:
    /// `.wrap(inner.aa("…").bb(2))` is 25 columns around the padding, so 71
    /// padding characters make exactly the budget and 72 make 101. What the
    /// enclosing statement glues AFTER the last link — here the `;` — is the
    /// statement's, not the link's, and is deliberately not measured.
    #[test]
    fn a_link_line_at_the_budget_stays_inline_and_one_column_over_splits() {
        let statement = |padding: &str| {
            format!("let built = subject.wrap(inner.aa(\"{padding}\").bb(2)).tail(3);\n")
        };
        let at_budget = "P".repeat(71);
        let over_budget = "P".repeat(72);
        assert_eq!(
            columns(&format!("\t.wrap(inner.aa(\"{at_budget}\").bb(2))")),
            LINE_BUDGET
        );
        assert_eq!(
            columns(&format!("\t.wrap(inner.aa(\"{over_budget}\").bb(2))")),
            LINE_BUDGET + 1
        );
        assert_construct(
            &statement(&at_budget),
            &format!(
                "let built = subject\n\t.wrap(inner.aa(\"{at_budget}\").bb(2))\n\t.tail(3);\n"
            ),
        );
        assert_construct(
            &statement(&over_budget),
            &format!(
                "let built = subject\n\
                 \t.wrap(inner\n\
                 \t\t.aa(\"{over_budget}\")\n\
                 \t\t.bb(2))\n\
                 \t.tail(3);\n"
            ),
        );
    }

    // --- R2: entry is width only, in both directions -------------------------

    /// A hand-nested tree that fits collapses whole — the nested links come back
    /// onto the statement's line exactly as the statement's own do. Nothing
    /// about a view builder makes it split; only its width does.
    #[test]
    fn a_hand_nested_tree_that_fits_collapses() {
        assert_construct(
            "fun small(): View {\n\
             \tview(\"div\")\n\
             \t\t.styled(art_stage)\n\
             \t\t.child(view(\"p\")\n\
             \t\t\t.styled(art_tab)\n\
             \t\t\t.text(\"short\"))\n\
             }\n",
            "fun small(): View {\n\
             \tview(\"div\").styled(art_stage).child(view(\"p\").styled(art_tab).text(\"short\"))\n\
             }\n",
        );
    }

    // --- R3: list literals -----------------------------------------------------

    /// A list literal on an over-budget line breaks one element per line, one
    /// indentation level past the line that opened the `[`, with a trailing
    /// comma after EVERY element (the last included, so adding one is a one-line
    /// diff) and `]` back at the opening line's indent, where the statement's
    /// terminator glues after it.
    #[test]
    fn an_over_budget_list_literal_splits_one_element_per_line() {
        let source = "let wide = [alpha_element_one, beta_element_two, gamma_element_three, \
                      delta_element_four, epsilon_five];\n";
        assert_over_budget(source.trim_end());
        assert_construct(
            source,
            "let wide = [\n\
             \talpha_element_one,\n\
             \tbeta_element_two,\n\
             \tgamma_element_three,\n\
             \tdelta_element_four,\n\
             \tepsilon_five,\n\
             ];\n",
        );
    }

    /// The other direction, and the trailing comma's whole rule: a list that
    /// fits stays inline WITHOUT one — a hand-written trailing comma in a
    /// fitting list is dropped, so the comma marks a split list and nothing
    /// else.
    #[test]
    fn a_list_that_fits_stays_inline_without_a_trailing_comma() {
        assert_construct(
            "let fits = [alpha, beta, gamma];\n",
            "let fits = [alpha, beta, gamma];\n",
        );
        assert_construct(
            "let fits = [alpha, beta, gamma,];\n",
            "let fits = [alpha, beta, gamma];\n",
        );
    }

    /// An EMPTY list is never broken: `[⏎]` buys a line and no clarity. Here the
    /// over-budget cause is an earlier argument, so the armed tail reaches the
    /// empty list and declines.
    #[test]
    fn an_empty_list_at_an_over_budget_tail_stays_inline() {
        let padding = "P".repeat(81);
        assert_construct(
            &format!("let built = subject.wrap(\"{padding}\", []).tail(3);\n"),
            &format!("let built = subject\n\t.wrap(\"{padding}\", [])\n\t.tail(3);\n"),
        );
    }

    // --- R4: mixed nesting composes ------------------------------------------

    /// The website's footer shape — three constructs deep: the statement's chain
    /// splits, the `.child(…)` link's line overflows, the descent walks through
    /// `footer_column("title", …)` to its LAST argument, and that list breaks one
    /// element per line. The closing `]))` glues at the opening line's indent.
    #[test]
    fn a_links_tail_descends_through_a_call_into_a_list() {
        assert_construct(
            "fun footer(): View {\n\
             \tview(\"div\").styled(footer_grid).child(footer_column(\"Community\", \
             [view(\"a\").styled(footer_link).text(\"Issues\"), \
             view(\"a\").styled(footer_link).text(\"Discussions\")]))\n\
             }\n",
            "fun footer(): View {\n\
             \tview(\"div\")\n\
             \t\t.styled(footer_grid)\n\
             \t\t.child(footer_column(\"Community\", [\n\
             \t\t\tview(\"a\").styled(footer_link).text(\"Issues\"),\n\
             \t\t\tview(\"a\").styled(footer_link).text(\"Discussions\"),\n\
             \t\t]))\n\
             }\n",
        );
    }

    /// Four deep, and the composition closing back on itself: a list ELEMENT
    /// whose own line overflows is a chain, so it splits as one, its links one
    /// level past the element's indent. The element that fits stays inline
    /// beside it.
    #[test]
    fn an_over_budget_list_element_splits_as_a_chain() {
        assert_construct(
            "fun deep(): View {\n\
             \troot().styled(base).child(column(\"Community\", [alpha().styled(link)\
             .attr(\"href\", \"/a/rather/longer/path/that/pushes/over\").text(\"Issues\"), \
             beta().text(\"Short\")]))\n\
             }\n",
            "fun deep(): View {\n\
             \troot()\n\
             \t\t.styled(base)\n\
             \t\t.child(column(\"Community\", [\n\
             \t\t\talpha()\n\
             \t\t\t\t.styled(link)\n\
             \t\t\t\t.attr(\"href\", \"/a/rather/longer/path/that/pushes/over\")\n\
             \t\t\t\t.text(\"Issues\"),\n\
             \t\t\tbeta().text(\"Short\"),\n\
             \t\t]))\n\
             }\n",
        );
    }

    // --- R5: one argument recurses, siblings stay inline ----------------------

    /// E321 (this was R5's recorded limitation): when an EARLIER argument is
    /// the over-budget cause the link's arguments take a line each, the chain
    /// having split at its own link first.
    #[test]
    fn an_earlier_argument_breaks_the_link_arguments_one_per_line() {
        let padding = "P".repeat(72);
        let split_line = format!("\t.wrap(inner.aa(\"{padding}\").bb(2), tail)");
        assert_over_budget(&split_line);
        assert_construct(
            &format!("let built = subject.wrap(inner.aa(\"{padding}\").bb(2), tail).other(3);\n"),
            &format!(
                "let built = subject\n\t.wrap(\n\t\tinner\n\t\t\t.aa(\"{padding}\")\n\t\t\t.bb(2),\n\t\ttail,\n\t)\n\t.other(3);\n"
            ),
        );
    }

    // --- R6: closures keep today's printing ----------------------------------

    /// A closure argument is an argument like any other (E321): an
    /// expression-bodied `|x| ...` that runs its link out takes a line of its
    /// own inside the link's argument list.
    #[test]
    fn an_expression_bodied_closure_argument_takes_a_line_of_its_own() {
        let padding = "P".repeat(56);
        let link = format!("\t.wrap(|event| handle_the_event(event, \"{padding}\"))");
        assert_over_budget(&link);
        assert_construct(
            &format!(
                "let built = subject.wrap(|event| handle_the_event(event, \"{padding}\"))\
                 .tail(3);\n"
            ),
            &format!(
                "let built = subject\n\t.wrap(\n\t\t|event| handle_the_event(event, \"{padding}\"),\n\t)\n\t.tail(3);\n"
            ),
        );
    }

    /// A closure with a BLOCK body already has line structure, and its
    /// statements go through the same statement hook every block's do: the chain
    /// inside splits against its own indentation. (The enclosing chain does not
    /// split — its inline rendering spans lines — which is why the pin proves
    /// the inner rule rather than the outer one.)
    #[test]
    fn a_chain_inside_a_closure_block_body_splits_at_its_own_indentation() {
        let padding = "P".repeat(69);
        assert_construct(
            &format!(
                "fun main() {{\n\
                 \thandler.on(\"click\", || {{\n\
                 \t\tlet padded = s.aa(\"{padding}\").bb(2);\n\
                 \t}});\n\
                 }}\n"
            ),
            &format!(
                "fun main() {{\n\
                 \thandler.on(\"click\", || {{\n\
                 \t\tlet padded = s\n\
                 \t\t\t.aa(\"{padding}\")\n\
                 \t\t\t.bb(2);\n\
                 \t}});\n\
                 }}\n"
            ),
        );
    }

    // --- R7/R8: comments survive, and the shape is a one-pass fixed point ------

    /// The comment attaches where it was written, which is one level IN: it sits
    /// between the nested chain's links, so that chain is the one forced to
    /// split. The outer chain's own line fits and its only spanning link is its
    /// last, so it stays inline — the rule reaches exactly the construct the
    /// comment is inside of, and no further.
    #[test]
    fn a_comment_inside_a_nested_chain_attaches_there() {
        assert_construct(
            "fun noted(): View {\n\
             \troot().styled(base).child(view(\"div\").styled(inner_style)\n\
             \t\t// a note between the nested links\n\
             \t\t.child(leaf_one()).child(leaf_two_with_a_longer_name()).child(leaf_three_here()))\n\
             }\n",
            "fun noted(): View {\n\
             \troot().styled(base).child(view(\"div\")\n\
             \t\t.styled(inner_style)\n\
             \t\t// a note between the nested links\n\
             \t\t.child(leaf_one())\n\
             \t\t.child(leaf_two_with_a_longer_name())\n\
             \t\t.child(leaf_three_here()))\n\
             }\n",
        );
    }

    /// A hand-FLATTENED deep tree reaches its canonical nested form in ONE pass
    /// — the recursion happens inside the statement's single split reprint, not
    /// by re-running the formatter — and that form is a fixed point. (Every pin
    /// above asserts both through `assert_construct`; this one says it out loud
    /// over a fixture that exercises chain, call-tail and list nesting at once.)
    #[test]
    fn a_flattened_deep_tree_reaches_its_nested_form_in_one_pass() {
        let flattened = "fun deep(): View {\n\
                         \troot().styled(base).child(column(\"Community\", \
                         [alpha().styled(link).attr(\"href\", \
                         \"/a/rather/longer/path/that/pushes/over\").text(\"Issues\"), \
                         beta().text(\"Short\")])).child(view(\"p\").styled(art_caption)\
                         .text(\"one definition, both sides, and the compiler keeps them honest\"))\n\
                         }\n";
        let once = format(flattened);
        assert_eq!(format(&once), once, "formatting is not a fixed point");
        assert!(
            once.contains(
                "\t\t.child(column(\"Community\", [\n\t\t\talpha()\n\t\t\t\t.styled(link)"
            ),
            "one pass did not reach the nested form:\n{once}"
        );
        assert!(
            once.contains("\t\t\tbeta().text(\"Short\"),\n\t\t]))\n"),
            "the fitting element did not stay inline, or the list did not close:\n{once}"
        );
        assert!(
            once.contains("\t\t.child(view(\"p\")\n\t\t\t.styled(art_caption)\n"),
            "the sibling link did not split:\n{once}"
        );
    }
}

#[cfg(test)]
mod struct_literal_layout {
    //! A struct literal is a braced field list, so it breaks on exactly the rule
    //! a bracketed element list breaks on (see [`super::nested_layout`]): over
    //! the budget it renders one `field = value,` per line, one indentation
    //! level in, with a trailing comma after every field — the last included, so
    //! adding a field is a one-line diff — and `}` back at the opening line's
    //! indent. What fits stays inline WITHOUT a trailing comma, so the comma
    //! marks a split literal and nothing else.
    //!
    //! Before this, struct literals were the one composite the width rule did
    //! not reach: a hand-wrapped literal was COLLAPSED onto a single line of
    //! whatever width it came to, with no way to break it again (Kolt's
    //! `KoltStore { … }` came out at 357 columns), because the printer joined
    //! its fields with `", "` unconditionally.
    //!
    //! Each pin runs the whole formatter contract through `assert_construct`
    //! (same tokens out, no silent bail, canonical in ONE pass, idempotent).
    use super::bailing_constructs::assert_construct;
    use super::chain_splitting::{assert_over_budget, columns};
    use super::{LINE_BUDGET, format};

    // --- The shape -----------------------------------------------------------

    /// The motivating line, from Kolt's server: a struct literal the formatter
    /// used to collapse onto one 357-column line.
    #[test]
    fn an_over_budget_struct_literal_splits_one_field_per_line() {
        let source = "let store = KoltStore { workspaces = all_workspaces, tasks = open_tasks, \
                      register_hook = Shared::new(register), login_hook = Shared::new(login), \
                      create_hook = Shared::new(create) };\n";
        assert_over_budget(source.trim_end());
        assert_construct(
            source,
            "let store = KoltStore {\n\
             \tworkspaces = all_workspaces,\n\
             \ttasks = open_tasks,\n\
             \tregister_hook = Shared::new(register),\n\
             \tlogin_hook = Shared::new(login),\n\
             \tcreate_hook = Shared::new(create),\n\
             };\n",
        );
    }

    /// The other direction, and the trailing comma's whole rule — the same one
    /// a list literal follows: a literal that fits stays inline WITHOUT one, and
    /// a hand-written trailing comma in a fitting literal is dropped.
    #[test]
    fn a_struct_literal_that_fits_stays_inline_without_a_trailing_comma() {
        assert_construct(
            "let fits = Point { x = 1, y = 2 };\n",
            "let fits = Point { x = 1, y = 2 };\n",
        );
        assert_construct(
            "let fits = Point { x = 1, y = 2, };\n",
            "let fits = Point { x = 1, y = 2 };\n",
        );
    }

    /// The boundary, arithmetically: `let padded = P { aa = "…" };` is 27
    /// columns of code around the padding string, so 73 padding characters make
    /// exactly the 100-column budget and 74 make 101. At the budget the literal
    /// stays inline; one column over, it splits.
    #[test]
    fn exactly_the_budget_stays_inline_and_one_column_over_splits() {
        let at_budget = format!("let padded = P {{ aa = \"{}\" }};\n", "P".repeat(73));
        let over_budget = format!("let padded = P {{ aa = \"{}\" }};\n", "P".repeat(74));
        assert_eq!(columns(at_budget.trim_end()), LINE_BUDGET);
        assert_eq!(columns(over_budget.trim_end()), LINE_BUDGET + 1);
        assert_construct(&at_budget, &at_budget);
        assert_construct(
            &over_budget,
            &format!("let padded = P {{\n\taa = \"{}\",\n}};\n", "P".repeat(74)),
        );
    }

    /// The width is the statement's own line, so its leading indentation counts
    /// (a tab as four columns): the same literal stays inline at the top level
    /// and splits inside a block that pushes it over.
    #[test]
    fn indentation_counts_toward_the_budget() {
        let padding = "P".repeat(70);
        let statement = format!("let padded = P {{ aa = \"{padding}\" }};");
        // 97 columns at the top level, 101 inside one block (one tab = four).
        assert_eq!(columns(&statement), LINE_BUDGET - 3);
        assert_construct(&format!("{statement}\n"), &format!("{statement}\n"));
        assert_construct(
            &format!("fun demo() {{\n\t{statement}\n}}\n"),
            &format!(
                "fun demo() {{\n\
                 \tlet padded = P {{\n\
                 \t\taa = \"{padding}\",\n\
                 \t}};\n\
                 }}\n"
            ),
        );
    }

    /// An EMPTY literal is never broken: `{⏎}` buys a line and no clarity. The
    /// link's arguments (E321) take a line each, and the empty literal stays
    /// `Empty {}` on its line.
    #[test]
    fn an_empty_struct_literal_at_an_over_budget_tail_stays_inline() {
        let padding = "P".repeat(81);
        let split_line = format!("\t.wrap(\"{padding}\", Empty {{}})");
        assert_over_budget(&split_line);
        assert_construct(
            &format!("let built = subject.wrap(\"{padding}\", Empty {{}}).tail(3);\n"),
            &format!(
                "let built = subject\n\t.wrap(\n\t\t\"{padding}\",\n\t\tEmpty {{}},\n\t)\n\t.tail(3);\n"
            ),
        );
    }

    /// Shorthand fields (no `= value`) and generic arguments ride the split
    /// unchanged: the arguments stay on the opening line with the name, where
    /// they belong, and a shorthand field takes a line like any other.
    #[test]
    fn shorthand_fields_and_generic_arguments_ride_the_split() {
        let source = "let generic = Wrapper<Task> { alpha, beta_field_name, gamma = compute(a), \
                      delta = other(b), epsilon = third(c) };\n";
        assert_over_budget(source.trim_end());
        assert_construct(
            source,
            "let generic = Wrapper<Task> {\n\
             \talpha,\n\
             \tbeta_field_name,\n\
             \tgamma = compute(a),\n\
             \tdelta = other(b),\n\
             \tepsilon = third(c),\n\
             };\n",
        );
    }

    // --- The recursion: a field's line is measured like any other ------------

    /// A field whose own line overflows splits in turn, so a struct literal
    /// nested in a field breaks one level past it — and the field that fits
    /// stays inline beside it.
    #[test]
    fn an_over_budget_field_splits_a_nested_struct_literal() {
        assert_construct(
            "fun demo() {\n\
             \tlet deep = Outer { name = \"a\", inner = Inner { alpha = one_value_here, \
             beta = two_value_here, gamma = three_value, delta = four_value, epsilon = five }, \
             tail = 1 };\n\
             }\n",
            "fun demo() {\n\
             \tlet deep = Outer {\n\
             \t\tname = \"a\",\n\
             \t\tinner = Inner {\n\
             \t\t\talpha = one_value_here,\n\
             \t\t\tbeta = two_value_here,\n\
             \t\t\tgamma = three_value,\n\
             \t\t\tdelta = four_value,\n\
             \t\t\tepsilon = five,\n\
             \t\t},\n\
             \t\ttail = 1,\n\
             \t};\n\
             }\n",
        );
    }

    /// The composition the other way: a field whose value is a postfix chain
    /// splits as one, its links one level past the field.
    #[test]
    fn an_over_budget_field_splits_as_a_chain() {
        assert_construct(
            "fun demo() {\n\
             \tlet chained = Holder { label = \"x\", built = subject.first_link(argument_one)\
             .second_link(argument_two).third_link(three_arg).fourth(f) };\n\
             }\n",
            "fun demo() {\n\
             \tlet chained = Holder {\n\
             \t\tlabel = \"x\",\n\
             \t\tbuilt = subject\n\
             \t\t\t.first_link(argument_one)\n\
             \t\t\t.second_link(argument_two)\n\
             \t\t\t.third_link(three_arg)\n\
             \t\t\t.fourth(f),\n\
             \t};\n\
             }\n",
        );
    }

    /// And into a list: the field's comma glues after the `]`, exactly as the
    /// statement's `;` glues after a split list's.
    #[test]
    fn an_over_budget_field_splits_a_list() {
        assert_construct(
            "fun demo() {\n\
             \tlet listed = Holder { label = \"x\", items = [alpha_element_one, \
             beta_element_two, gamma_element_three, delta_element_four, epsilon] };\n\
             }\n",
            "fun demo() {\n\
             \tlet listed = Holder {\n\
             \t\tlabel = \"x\",\n\
             \t\titems = [\n\
             \t\t\talpha_element_one,\n\
             \t\t\tbeta_element_two,\n\
             \t\t\tgamma_element_three,\n\
             \t\t\tdelta_element_four,\n\
             \t\t\tepsilon,\n\
             \t\t],\n\
             \t};\n\
             }\n",
        );
    }

    /// The descent reaches a literal the same way it reaches a list: a chain
    /// link whose line overflows breaks its LAST argument, and a struct literal
    /// sitting there is now something breakable. The `})` closes at the link's
    /// indent.
    #[test]
    fn a_links_tail_descends_into_a_struct_literal() {
        assert_construct(
            "fun tail(): View {\n\
             \tview(\"div\").styled(shell).child(Card { title = \"A rather long title here\", \
             body = \"and a body\", footer = \"plus a footer\" })\n\
             }\n",
            "fun tail(): View {\n\
             \tview(\"div\")\n\
             \t\t.styled(shell)\n\
             \t\t.child(Card {\n\
             \t\t\ttitle = \"A rather long title here\",\n\
             \t\t\tbody = \"and a body\",\n\
             \t\t\tfooter = \"plus a footer\",\n\
             \t\t})\n\
             }\n",
        );
    }

    // --- Stability -----------------------------------------------------------

    /// Backlog 41, now shipped for the literal too: a comment between fields
    /// attaches to the field it precedes and forces the split, so the literal
    /// keeps the shape its author gave it. This fixture fits the budget, which
    /// is the point — before, it collapsed and the comment fell out below.
    #[test]
    fn a_comment_between_fields_attaches_to_its_field() {
        let source = "fun demo() {\n\
                      \tlet store = KoltStore {\n\
                      \t\t// the authoritative lists\n\
                      \t\tworkspaces = all_workspaces,\n\
                      \t\ttasks = open_tasks,\n\
                      \t\tregister_hook = Shared::new(register),\n\
                      \t};\n\
                      }\n";
        assert_construct(source, source);
    }

    /// A file carrying both forms is a fixed point in one pass: the split
    /// literal stays split, the fitting one stays inline and uncommaed, and
    /// neither drifts on a second run.
    #[test]
    fn a_file_mixing_split_and_inline_struct_literals_is_a_fixed_point() {
        let canonical = "let fits = Point { x = 1, y = 2 };\n\
                         let store = KoltStore {\n\
                         \tworkspaces = all_workspaces,\n\
                         \ttasks = open_tasks,\n\
                         \tregister_hook = Shared::new(register),\n\
                         \tlogin_hook = Shared::new(login),\n\
                         \tcreate_hook = Shared::new(create),\n\
                         };\n";
        assert_construct(canonical, canonical);
        assert_eq!(format(canonical), canonical);
    }
}

#[cfg(test)]
mod struct_field_shorthand {
    //! E143: `A { x = x }` and `A { x }` are one construct written two ways —
    //! the analyzer synthesizes the same local read for the shorthand that the
    //! long form spells out — and the formatter picks ONE, the way it picks one
    //! import order and one style-chain order. The shorthand is the pick: it is
    //! the spelling the language added the syntax for.
    //!
    //! There is no opt-out, and the census is why. Over the estate at the old
    //! formatter's fixed point the rule reprints 91 fields across 23 of 228
    //! `.vl` files, every one of them mechanical; a knob would fork every file's
    //! shape for a spelling nobody has a reason to prefer, which is the same
    //! ground `LINE_BUDGET` is not a knob on.
    use super::bailing_constructs::assert_construct;

    #[test]
    fn a_field_written_long_collapses_to_the_shorthand() {
        assert_construct(
            "let point = Point { x = x, y = y };\n",
            "let point = Point { x, y };\n",
        );
    }

    #[test]
    fn a_field_whose_value_is_a_different_name_keeps_its_long_form() {
        // The control: only a value that is the FIELD'S OWN name collapses. A
        // rule keyed on "the value is a bare name" would eat this one.
        assert_construct(
            "let point = Point { x = origin, y = y };\n",
            "let point = Point { x = origin, y };\n",
        );
    }

    #[test]
    fn a_field_whose_value_is_not_a_bare_name_keeps_its_long_form() {
        assert_construct(
            "let point = Point { x = x.offset(), y = -y, z = z };\n",
            "let point = Point { x = x.offset(), y = -y, z };\n",
        );
    }

    #[test]
    fn a_field_already_written_short_is_unchanged() {
        assert_construct(
            "let point = Point { x, y };\n",
            "let point = Point { x, y };\n",
        );
    }

    #[test]
    fn the_collapse_reaches_the_split_form_too() {
        // The split printer and the inline printer share one field printer, so
        // a literal broken one field per line collapses exactly as an inline one
        // does — and the collapse does not un-split a literal that is still over
        // budget without it.
        let source = "let store = Store { workspaces = workspaces, tasks = tasks, \
                      register_hook = Shared::new(register), login_hook = Shared::new(login), \
                      create_hook = Shared::new(create) };\n";
        assert_construct(
            source,
            "let store = Store {\n\
             \tworkspaces,\n\
             \ttasks,\n\
             \tregister_hook = Shared::new(register),\n\
             \tlogin_hook = Shared::new(login),\n\
             \tcreate_hook = Shared::new(create),\n\
             };\n",
        );
    }

    #[test]
    fn a_comment_inside_a_collapsing_field_is_kept_and_the_reprint_is_idempotent() {
        // A comment written between the name and the value has no inline slot
        // in either spelling. It must still survive, and the reprint must
        // settle in one pass: suppressing the collapse for it would collapse on
        // the SECOND pass instead, with the comment then outside the field.
        // Since E146 rule 4 it forces the literal's split form and lands on its
        // own line ABOVE the field it explains, rather than below the whole
        // statement — so the field collapses AND the comment stays put.
        let source = "fun demo() {\n\
                      \tlet point = Point {\n\
                      \t\tx = // deliberately the same name\n\
                      \t\t\tx,\n\
                      \t\ty = y,\n\
                      \t};\n\
                      }\n";
        let formatted = super::format(source);
        assert!(
            formatted.contains("deliberately the same name"),
            "the comment was dropped:\n{formatted}"
        );
        assert!(
            formatted.contains("\t\t// deliberately the same name\n\t\tx,\n\t\ty,\n"),
            "the comment left its field, or the fields did not collapse:\n{formatted}"
        );
        assert_eq!(
            super::format(&formatted),
            formatted,
            "not idempotent:\n{formatted}"
        );
    }
}

#[cfg(test)]
mod spanning_renderings {
    //! A rendering that spans lines is measured by its FIRST line, because that
    //! is the line the split decision is about. The body lines of a block-bodied
    //! closure, a `match` or a block are printed — and measured — where they
    //! are; they say nothing about the line that opened them.
    //!
    //! This used to be the opposite: a rendering containing any newline was
    //! refused a measurement, which exempted the ENTIRE statement from the
    //! budget. One block-bodied closure at the tail of a `std::web::ui` tree kept the
    //! whole chain inline at any width — `examples/reactive-ui/todos.vl`, hand
    //! split by its author, reformatted into a single 707-column line, and the
    //! formatter had no way back out of it.
    //!
    //! Each pin runs the whole formatter contract through `assert_construct`.
    use super::LINE_BUDGET;
    use super::bailing_constructs::assert_construct;
    use super::chain_splitting::{assert_over_budget, columns};

    /// The motivating shape, reduced from `todos.vl`: a chain whose last link
    /// takes a block-bodied closure. The chain splits like any other, the link
    /// opens its line with `|| {`, and the closure's body indents one level past
    /// the link — the body was never the problem.
    #[test]
    fn a_chain_ending_in_a_block_closure_splits() {
        assert_construct(
            "fun demo(): View {\n\
             \tview(\"section\").class(\"todos\").child(view(\"h2\").text(\"Todos\"))\
             .when(items.map(|list| count_done(list) > 0), || {\n\
             \t\tview(\"p\").class(\"summary\")\n\
             \t})\n\
             }\n",
            "fun demo(): View {\n\
             \tview(\"section\")\n\
             \t\t.class(\"todos\")\n\
             \t\t.child(view(\"h2\").text(\"Todos\"))\n\
             \t\t.when(items.map(|list| count_done(list) > 0), || {\n\
             \t\t\tview(\"p\").class(\"summary\")\n\
             \t\t})\n\
             }\n",
        );
    }

    /// The boundary, with the spanning construct in place: the measured line is
    /// the opening one, `\tsubject.first("…").second(|| {`, which is 33 columns
    /// around the padding at one tab of indent. 67 padding characters make
    /// exactly the budget and stay inline; 68 make 101 and split.
    #[test]
    fn the_opening_line_is_what_is_measured_at_the_boundary() {
        let at_budget = format!(
            "fun demo() {{\n\tsubject.first(\"{}\").second(|| {{\n\t\tbody()\n\t}})\n}}\n",
            "P".repeat(67)
        );
        let over_budget = format!(
            "fun demo() {{\n\tsubject.first(\"{}\").second(|| {{\n\t\tbody()\n\t}})\n}}\n",
            "P".repeat(68)
        );
        // The opening line, indentation included — `columns` already counts the
        // leading tab as its four.
        assert_eq!(columns(at_budget.lines().nth(1).unwrap()), LINE_BUDGET);
        assert_eq!(
            columns(over_budget.lines().nth(1).unwrap()),
            LINE_BUDGET + 1
        );
        assert_construct(&at_budget, &at_budget);
        assert_construct(
            &over_budget,
            &format!(
                "fun demo() {{\n\
                 \tsubject\n\
                 \t\t.first(\"{}\")\n\
                 \t\t.second(|| {{\n\
                 \t\t\tbody()\n\
                 \t\t}})\n\
                 }}\n",
                "P".repeat(68)
            ),
        );
    }

    /// A declaration's own measurement stops at its body. Measuring first lines
    /// made `fun` signatures measurable for the first time — this one is 108
    /// columns — and the permission used to travel past the signature into the
    /// body and break the first statement it found there.
    ///
    /// The signature now SPENDS that permission on its own parameter list
    /// (`proposal/signature-layout.md`), which is what it was always measuring;
    /// what this pin is about is the line below it. `let age = …` is 54 columns
    /// and stays whole either way — under the wide signature, where the split
    /// stops at the `)`, and under a short one, where nothing was armed at all.
    #[test]
    fn an_over_budget_declaration_does_not_arm_its_body() {
        let wide_signature = "fun task_row(client: KoltClient<SocketTransport>, workspace_id: i32, \
                              task: Task, token: SignalCell<str>): View {\n\
                              \tlet age = now().since(task.created_at).describe();\n\
                              \tview(\"li\").styled(row)\n\
                              }\n";
        assert_over_budget(wide_signature.lines().next().unwrap());
        assert_construct(
            wide_signature,
            "fun task_row(\n\
             \tclient: KoltClient<SocketTransport>,\n\
             \tworkspace_id: i32,\n\
             \ttask: Task,\n\
             \ttoken: SignalCell<str>,\n\
             ): View {\n\
             \tlet age = now().since(task.created_at).describe();\n\
             \tview(\"li\").styled(row)\n\
             }\n",
        );

        let narrow_signature = "fun short(a: i32): View {\n\
                                \tlet age = now().since(task.created_at).describe();\n\
                                \tview(\"li\").styled(row)\n\
                                }\n";
        assert_construct(narrow_signature, narrow_signature);
    }

    /// The other half of "first line only": a statement whose opening line fits
    /// does NOT split, however wide the lines below it are. `match` opens with
    /// `let verdict = match outcome {` and is left alone; so is a closure whose
    /// body carries a 104-column line, because that line is the body's own and
    /// has nothing breakable on it anyway.
    #[test]
    fn a_statement_whose_opening_line_fits_is_left_alone() {
        let matched = "fun demo(): i32 {\n\
                       \tlet verdict = match outcome {\n\
                       \t\tSome(let value) => value,\n\
                       \t\tNone => 0,\n\
                       \t};\n\
                       \tverdict\n\
                       }\n";
        assert_construct(matched, matched);

        let long_body = "fun demo() {\n\
                         \tlet handler = || {\n\
                         \t\tlet a_rather_long_line_inside_the_body = compute(alpha, beta, gamma, \
                         delta, epsilon, zeta, eta);\n\
                         \t\ta_rather_long_line_inside_the_body\n\
                         \t};\n\
                         }\n";
        // E321: the body's own line carries a call, so its arguments break.
        assert_construct(
            long_body,
            "fun demo() {\n\
             \tlet handler = || {\n\
             \t\tlet a_rather_long_line_inside_the_body = compute(\n\
             \t\t\talpha,\n\
             \t\t\tbeta,\n\
             \t\t\tgamma,\n\
             \t\t\tdelta,\n\
             \t\t\tepsilon,\n\
             \t\t\tzeta,\n\
             \t\t\teta,\n\
             \t\t);\n\
             \t\ta_rather_long_line_inside_the_body\n\
             \t};\n\
             }\n",
        );
    }
}

#[cfg(test)]
mod import_set_layout {
    //! An import's brace set is a list with braces, and over the budget it
    //! breaks like one: one name per line, one indentation level in, trailing
    //! comma on every one, `}` back at the opening line's indent where the `;`
    //! glues. A set that fits stays inline WITHOUT a trailing comma. The
    //! canonical sort happens first, so a split run is the sorted run.
    //!
    //! The trailing comma is safe on both sides of the toolchain: the language
    //! grammar accepts it, and so does the TOKEN-level import parser behind
    //! Organize Imports (`parse_token_branch`, "comma-separated,
    //! allow-trailing"), which is what lets a split run still sort.
    //!
    //! Both printers go through `print_import_statement`, because
    //! `organize_run` promises byte-for-byte agreement with `fmt` — if only one
    //! split, the editor action and the formatter would rewrite each other on
    //! every save.
    use super::bailing_constructs::assert_construct;
    use super::chain_splitting::{assert_over_budget, columns};
    use super::organize::{organize, organize_rescuing};
    use super::{LINE_BUDGET, format};

    /// The motivating line, from `std/src/rpc.vl`: an import at 184 columns.
    #[test]
    fn an_over_budget_import_splits_one_name_per_line() {
        let source = "import std::rpc::{ Dispatcher, LocalTransport, RemoteSource, RpcError, \
                      RpcOutcome, Transport, arg, call, decode_failed };\n";
        assert_over_budget(source.trim_end());
        assert_construct(
            source,
            "import std::rpc::{\n\
             \tDispatcher,\n\
             \tLocalTransport,\n\
             \tRemoteSource,\n\
             \tRpcError,\n\
             \tRpcOutcome,\n\
             \tTransport,\n\
             \targ,\n\
             \tcall,\n\
             \tdecode_failed,\n\
             };\n",
        );
    }

    /// The other direction, and the trailing comma's rule — the same one the
    /// list and struct literals follow.
    #[test]
    fn an_import_that_fits_stays_inline_without_a_trailing_comma() {
        assert_construct(
            "import std::option::Option::{ Some, self, None };\n",
            "import std::option::Option::{ self, None, Some };\n",
        );
        assert_construct(
            "import std::x::{ alpha, beta, };\n",
            "import std::x::{ alpha, beta };\n",
        );
    }

    /// A one-member set has a canonical unbraced spelling (kolt.local 005):
    /// `a::{ b }` IS `a::b`, so the braces collapse — and recursively, so a
    /// chain of one-member sets reaches the plain path.
    #[test]
    fn a_one_member_set_collapses_to_the_unbraced_spelling() {
        assert_construct("import std::json::Json;\n", "import std::json::Json;\n");
        assert_construct("import std::json::{ Json };\n", "import std::json::Json;\n");
        // A trailing comma changes nothing: it is trivia, not a second member.
        assert_construct(
            "import std::json::{ Json, };\n",
            "import std::json::Json;\n",
        );
        // Recursion, both shapes: a one-member set around a multi-member set
        // collapses to the inner set, and a chain of one-member sets collapses
        // all the way down to the plain path.
        assert_construct(
            "import std::{ json::{ Decode, Encode } };\n",
            "import std::json::{ Decode, Encode };\n",
        );
        assert_construct(
            "import std::{ json::{ Json } };\n",
            "import std::json::Json;\n",
        );
        // `use` shares the canonical form.
        assert_construct(
            "use pkg::shapes::{ Circle };\n",
            "use pkg::shapes::Circle;\n",
        );
        // The run-order interaction `unwrap_singleton_set` exists for: the
        // braced spelling must RANK where its collapsed form does
        // (`BranchKey::Set` orders after `Path`), or the reprint orders the
        // run differently than the net's canonicalization of the source and
        // the whole file silently bails — the corpus's async-promise-all.vl
        // shape, caught by exactly that bail.
        assert_construct(
            "import std::{ io::print };\nimport std::task::Task;\n",
            "import std::io::print;\nimport std::task::Task;\n",
        );
    }

    /// The exception: `self` re-binds the namespace it sits in and only means
    /// that inside braces (`Option::{ self }` publishes `Option`) — there is no
    /// unbraced spelling to collapse to, so a lone `self` keeps its braces.
    #[test]
    fn a_lone_self_keeps_its_braces() {
        assert_construct(
            "import std::option::Option::{ self };\n",
            "import std::option::Option::{ self };\n",
        );
        assert_construct(
            "import std::option::Option::{ self, };\n",
            "import std::option::Option::{ self };\n",
        );
    }

    /// The organize path rides the same printer, so pruning a set down to one
    /// member renders the unbraced spelling too — Organize Imports can never
    /// regenerate the braced form `fmt` collapses.
    #[test]
    fn organize_prunes_a_set_down_to_the_unbraced_spelling() {
        assert_eq!(
            organize("import std::rpc::{ Dispatcher, call };\n", &["call"]),
            "import std::rpc::Dispatcher;\n"
        );
        assert_eq!(
            organize("import std::json::{ Json };\n", &[]),
            format("import std::json::{ Json };\n")
        );
    }

    /// The boundary: `import p::{ …, X };` is 18 columns around the padded name,
    /// so an 82-character name makes exactly the budget and 83 makes 101.
    #[test]
    fn exactly_the_budget_stays_inline_and_one_column_over_splits() {
        let at_budget = format!("import p::{{ {}, X }};\n", "A".repeat(82));
        let over_budget = format!("import p::{{ {}, X }};\n", "A".repeat(83));
        assert_eq!(columns(at_budget.trim_end()), LINE_BUDGET);
        assert_eq!(columns(over_budget.trim_end()), LINE_BUDGET + 1);
        assert_construct(&at_budget, &at_budget);
        assert_construct(
            &over_budget,
            &format!("import p::{{\n\t{},\n\tX,\n}};\n", "A".repeat(83)),
        );
    }

    /// The recursion, one brace level in: the outer set breaks, and a nested set
    /// whose own line still overflows breaks past it — while a nested set that
    /// fits stays inline on its member line.
    #[test]
    fn a_nested_set_breaks_only_when_its_own_line_overflows() {
        assert_construct(
            "import std::outer::{ alpha, beta::{ gamma_name_here, delta_name_here, \
             epsilon_name_here, zeta_name_here }, omega };\n",
            "import std::outer::{\n\
             \talpha,\n\
             \tbeta::{ delta_name_here, epsilon_name_here, gamma_name_here, zeta_name_here },\n\
             \tomega,\n\
             };\n",
        );
        assert_construct(
            "import std::outer::{ alpha, beta::{ gamma_name_here, delta_name_here, \
             epsilon_name_here, zeta_name_here, eta_name_here, theta_name_here }, omega };\n",
            "import std::outer::{\n\
             \talpha,\n\
             \tbeta::{\n\
             \t\tdelta_name_here,\n\
             \t\tepsilon_name_here,\n\
             \t\teta_name_here,\n\
             \t\tgamma_name_here,\n\
             \t\ttheta_name_here,\n\
             \t\tzeta_name_here,\n\
             \t},\n\
             \tomega,\n\
             };\n",
        );
    }

    /// The agreement `organize_run` depends on: Organize Imports renders a split
    /// run identically to `fmt`, so the action and the formatter agree instead of
    /// undoing each other. Pruning a leaf that brings the set back under the
    /// budget collapses it to the inline form, which is the same rule read
    /// backwards.
    #[test]
    fn organize_imports_renders_a_split_run_the_way_fmt_does() {
        let source = "import std::rpc::{ Dispatcher, LocalTransport, RemoteSource, RpcError, \
                      RpcOutcome, Transport, arg, call, decode_failed };\n";
        assert_eq!(organize(source, &[]), format(source));
        assert_eq!(
            organize(source, &[]),
            "import std::rpc::{\n\
             \tDispatcher,\n\
             \tLocalTransport,\n\
             \tRemoteSource,\n\
             \tRpcError,\n\
             \tRpcOutcome,\n\
             \tTransport,\n\
             \targ,\n\
             \tcall,\n\
             \tdecode_failed,\n\
             };\n"
        );
        // Pruning six leaves puts the set back under the budget: inline again.
        assert_eq!(
            organize(
                source,
                &[
                    "LocalTransport",
                    "RemoteSource",
                    "RpcOutcome",
                    "Transport",
                    "arg",
                    "decode_failed"
                ]
            ),
            "import std::rpc::{ Dispatcher, RpcError, call };\n"
        );
        // E168's rewrite rides the same printer: the module-only statement the
        // rescue produces is what `fmt` would print for a hand-written
        // `import std::rpc;`, and it sorts into the run at the place `fmt` puts
        // it — before the deeper path, because `BranchKey` orders by segment.
        // An action that rendered it any other way would be undone by the next
        // format-on-save.
        let run = "import std::rpc::{ Dispatcher, call };\nimport std::task::Task;\n";
        let rewritten = organize_rescuing(run, &["Dispatcher", "call"], &["rpc"]);
        assert_eq!(rewritten, "import std::rpc;\nimport std::task::Task;\n");
        assert_eq!(
            rewritten,
            format(&rewritten),
            "fmt leaves the rewrite alone"
        );
    }
}

#[cfg(test)]
mod composite_spanning_layout {
    //! `proposal/composite-spanning-split.md` — backlog 49, and backlog 47's
    //! recorded residue. A list or struct literal whose ELEMENT renders across
    //! lines splits regardless of width, because its closing delimiter always
    //! follows that element: `{ id, notify = || { … } }` inside a call closes on
    //! `} });`, three closings of three different things on one line.
    //!
    //! ANY element, where the chain rule needs a NON-FINAL link. The two differ
    //! because the constructs differ: a chain that ENDS at its spanning link
    //! leaves a clean line and is the trailing-closure idiom, and a composite has
    //! no equivalent position. Both halves of that asymmetry are pinned here.
    use super::bailing_constructs::assert_construct;

    /// The motivating shape, from `std/reactive.vl` — every line inside the
    /// budget, and its author had written it split before the formatter
    /// collapsed it.
    #[test]
    fn a_struct_literal_holding_a_spanning_field_breaks() {
        assert_construct(
            "fun demo() {\n\
             \tpush(Subscriber { id, notify = || {\n\
             \t\tobserver(get());\n\
             \t} });\n\
             }\n",
            "fun demo() {\n\
             \tpush(Subscriber {\n\
             \t\tid,\n\
             \t\tnotify = || {\n\
             \t\t\tobserver(get());\n\
             \t\t},\n\
             \t});\n\
             }\n",
        );
    }

    /// A list literal, same rule.
    #[test]
    fn a_list_holding_a_spanning_element_breaks() {
        assert_construct(
            "fun demo() {\n\
             \thandle([alpha, || {\n\
             \t\twork();\n\
             \t}]);\n\
             }\n",
            "fun demo() {\n\
             \thandle([\n\
             \t\talpha,\n\
             \t\t|| {\n\
             \t\t\twork();\n\
             \t\t},\n\
             \t]);\n\
             }\n",
        );
    }

    /// The asymmetry, stated as a pin rather than left to the prose: the
    /// spanning field above is the literal's LAST, and it still breaks, while a
    /// chain whose spanning link is its last is left alone. Both fixtures here
    /// are within the budget, so only these rules can be acting.
    #[test]
    fn a_chains_last_link_is_still_exempt_where_a_composites_last_element_is_not() {
        let trailing_closure = "fun demo() {\n\
                                \tchain.write().push(|| {\n\
                                \t\titem.dispose();\n\
                                \t});\n\
                                }\n";
        assert_construct(trailing_closure, trailing_closure);
    }

    /// Composites whose elements all fit are untouched — the collapse rules are
    /// unchanged for code that has nothing spanning in it.
    #[test]
    fn a_composite_whose_elements_all_fit_stays_inline() {
        let source = "fun demo() {\n\
                      \tlet plain = Point { x = 1, y = 2 };\n\
                      \tlet list = [alpha, beta];\n\
                      }\n";
        assert_construct(source, source);
    }
}

#[cfg(test)]
mod argument_tail_descent {
    //! `proposal/argument-tail-descent.md` — backlog 43. A statement's split
    //! descends through a call's LAST argument, the way a link's already did, so
    //! a statement whose only breakable construct sits in an argument can reach
    //! it. `list.push(T { … })` is the shape: one call link, so the statement is
    //! not a chain and has nothing to break at its own level.
    //!
    //! Only the last argument. R5 stands — layout hangs off a call's final
    //! argument, so an earlier one that is the over-budget cause still leaves a
    //! long line, and that is pinned here beside the new behavior.
    use super::bailing_constructs::assert_construct;
    use super::chain_splitting::assert_over_budget;

    /// The motivating shape, from Kolt's `load_tasks` and `examples/walkthrough`'s
    /// `load_notes` — the same function, wherever a row is read into a record.
    /// 152 columns, and stable at 152 before this.
    #[test]
    fn a_struct_literal_in_a_call_argument_breaks() {
        let source = "fun demo() {\n\
                      \tlist.push(Task { id = row.integer(\"id\"), workspace_id = \
                      row.integer(\"workspace_id\"), name = row.text(\"name\") });\n\
                      }\n";
        assert_over_budget(source.lines().nth(1).unwrap());
        assert_construct(
            source,
            "fun demo() {\n\
             \tlist.push(Task {\n\
             \t\tid = row.integer(\"id\"),\n\
             \t\tworkspace_id = row.integer(\"workspace_id\"),\n\
             \t\tname = row.text(\"name\"),\n\
             \t});\n\
             }\n",
        );
    }

    /// The descent has to survive the `.` of a method call: the callee of
    /// `list.push(…)` IS the member, so a permission dropped at the member
    /// access never reaches the arguments. Pinned separately from the shape
    /// above because widening only the argument printer left this a no-op.
    #[test]
    fn the_descent_reaches_through_a_method_call() {
        let source = "fun demo() {\n\
                      \tregistry.register([alpha_element_one, beta_element_two, \
                      gamma_element_three, delta_element_four, epsilon_five]);\n\
                      }\n";
        assert_over_budget(source.lines().nth(1).unwrap());
        assert_construct(
            source,
            "fun demo() {\n\
             \tregistry.register([\n\
             \t\talpha_element_one,\n\
             \t\tbeta_element_two,\n\
             \t\tgamma_element_three,\n\
             \t\tdelta_element_four,\n\
             \t\tepsilon_five,\n\
             \t]);\n\
             }\n",
        );
    }

    /// E321: an EARLIER argument that is the over-budget cause no longer leaves
    /// a long line: the arguments take a line each, and the argument that ran
    /// the line out splits as a chain at its own indentation.
    #[test]
    fn an_earlier_argument_that_runs_the_line_out_breaks_the_arguments() {
        let padding = "P".repeat(72);
        let source = format!("let built = wrap(inner.aa(\"{padding}\").bb(2), tail);\n");
        assert_over_budget(source.trim_end());
        assert_construct(
            &source,
            &format!(
                "let built = wrap(\n\tinner\n\t\t.aa(\"{padding}\")\n\t\t.bb(2),\n\ttail,\n);\n"
            ),
        );
    }
}

#[cfg(test)]
mod split_comment_attachment {
    //! `proposal/split-comment-attachment.md` — backlog 41. A comment written
    //! inside a splittable construct attaches to the element it precedes, at that
    //! element's indent, and FORCES the construct into its split form: collapsed,
    //! there is no line to keep the comment on, which is how such comments used
    //! to end up flushed below the whole statement, orphaned from what they
    //! explain.
    //!
    //! One mechanism, all five split forms — chains, list literals, struct
    //! literals, import brace sets and parameter lists — because the item asked
    //! for the fix to be written against the split construct generally rather
    //! than the chain specifically.
    //!
    //! The trigger is the GAPS between elements, never an element's own interior:
    //! a comment inside a closure body a link carries belongs to that body and
    //! already prints where it was written.
    use super::bailing_constructs::assert_construct;

    // --- E146 rule 4: the gap INSIDE a field ---------------------------------
    //
    // The one interior the rule above did not reach. A comment between a
    // field's name and its value sits inside the field's own span, so it forced
    // no split and no flush claimed it — it fell out below the whole statement,
    // exactly the orphaning backlog 41 closed everywhere else. The field's
    // VALUE, not the field, is the boundary a split literal flushes up to now.

    /// The comment stays with the field it explains, on its own line above it,
    /// and the literal splits to make room. The fixture fits the budget, so
    /// only the comment can be splitting it.
    #[test]
    fn a_comment_between_a_field_name_and_its_value_stays_with_the_field() {
        assert_construct(
            "fun demo() {\n\
             \tlet t = Task { id = 1, name = // the row's label, not the display name\n\
             \t\t\"x\", flag = true };\n\
             }\n",
            "fun demo() {\n\
             \tlet t = Task {\n\
             \t\tid = 1,\n\
             \t\t// the row's label, not the display name\n\
             \t\tname = \"x\",\n\
             \t\tflag = true,\n\
             \t};\n\
             }\n",
        );
    }

    /// The FIRST field's gap too — nothing before it in the literal but the
    /// `{`, so the flush has to reach the value from the opening brace.
    #[test]
    fn a_comment_inside_the_first_field_attaches_to_it() {
        assert_construct(
            "fun demo() {\n\
             \tlet t = Task { id = // always the row id\n\
             \t\t1, flag = true };\n\
             }\n",
            "fun demo() {\n\
             \tlet t = Task {\n\
             \t\t// always the row id\n\
             \t\tid = 1,\n\
             \t\tflag = true,\n\
             \t};\n\
             }\n",
        );
    }

    /// And the canonical form is where it settles: one pass, then nothing —
    /// `assert_construct` asserts the idempotence the fmt gate depends on, and
    /// the second pass sees a comment that is now BETWEEN fields, which rule A
    /// splits on for its own reason. The two rules have to agree, and this is
    /// where that is checked.
    #[test]
    fn the_moved_comment_is_a_fixed_point() {
        let canonical = "fun demo() {\n\
                         \tlet t = Task {\n\
                         \t\tid = 1,\n\
                         \t\t// the row's label, not the display name\n\
                         \t\tname = \"x\",\n\
                         \t};\n\
                         }\n";
        assert_construct(canonical, canonical);
    }

    /// A comment before the FIRST element, which no between-elements gap covers —
    /// the case that needs the construct's own opening boundary. Fixture fits the
    /// budget, so only the comment can be splitting it.
    #[test]
    fn a_comment_before_the_first_element_attaches_to_it() {
        let source = "fun demo() {\n\
                      \tlet store = Store {\n\
                      \t\t// the authoritative lists\n\
                      \t\tworkspaces = all_workspaces,\n\
                      \t\ttasks = open_tasks,\n\
                      \t};\n\
                      }\n";
        assert_construct(source, source);
    }

    /// A list literal's element comment, same rule.
    #[test]
    fn a_list_element_comment_attaches_to_its_element() {
        let source = "fun demo() {\n\
                      \tlet items = [\n\
                      \t\t// the first one matters\n\
                      \t\talpha,\n\
                      \t\tbeta,\n\
                      \t];\n\
                      }\n";
        assert_construct(source, source);
    }

    /// An import brace set. The set carries no span of its own, so its extent is
    /// recovered from the source (`import_set_extent`); the canonical SORT still
    /// applies, and the comment stays attached to the member it precedes — here
    /// the one that sorts first, so the fixture is already canonical.
    #[test]
    fn an_import_set_comment_attaches_to_its_member() {
        let source = "import std::rpc::{\n\
                      \t// the transport we actually use\n\
                      \tRpcError,\n\
                      \tSocketTransport,\n\
                      };\n";
        assert_construct(source, source);
    }

    /// A `fun` parameter list — the width rule's declaration site takes comment
    /// attachment too, on a signature well inside the budget.
    #[test]
    fn a_parameter_comment_attaches_to_its_parameter() {
        let source = "fun demo(\n\
                      \t// the live client\n\
                      \tclient: Client,\n\
                      \ttoken: SignalCell<str>,\n\
                      ) {\n\
                      \twork()\n\
                      }\n";
        assert_construct(source, source);
    }

    /// The precision of the rule: a comment INSIDE an element — a closure body a
    /// link carries — is not between elements, belongs to that body, and forces
    /// nothing. All three constructs here stay inline.
    #[test]
    fn a_comment_inside_an_element_does_not_force_the_split() {
        let source = "fun main() {\n\
                      \tlet a = one().two(|| {\n\
                      \t\t// inside the closure body\n\
                      \t\twork();\n\
                      \t});\n\
                      \tlet b = Point { x = 1, y = 2 };\n\
                      \tlet c = [alpha, beta];\n\
                      }\n";
        assert_construct(source, source);
    }

    /// Comment-free code is untouched by any of this: the collapse rules still
    /// apply, so a hand-split construct that fits still comes back inline.
    #[test]
    fn comment_free_constructs_still_collapse() {
        assert_construct(
            "fun main() {\n\tlet short = one()\n\t\t.two(2)\n\t\t.three(3);\n}\n",
            "fun main() {\n\tlet short = one().two(2).three(3);\n}\n",
        );
        assert_construct(
            "fun main() {\n\tlet p = Point {\n\t\tx = 1,\n\t\ty = 2,\n\t};\n}\n",
            "fun main() {\n\tlet p = Point { x = 1, y = 2 };\n}\n",
        );
    }
}

#[cfg(test)]
mod chain_seam_layout {
    //! `proposal/chain-seam-split.md` — the width rule's second door. A chain
    //! splits regardless of width when a call link that is NOT its last renders
    //! across lines, because that link's closing `})` lands on a line which then
    //! continues with more chain: the end of one argument, the start of the next
    //! link, and the start of ITS argument, all on one line.
    //!
    //! The last link is excluded deliberately — a chain that ENDS at its
    //! spanning link has no seam, and that is the ordinary trailing-closure
    //! idiom. Counting it too would have touched 8 files and 170 lines across
    //! std and the examples instead of 5 and 121, every std case being a
    //! trailing closure that should stay put.
    //!
    //! Each pin runs the whole formatter contract through `assert_construct`.
    use super::LINE_BUDGET;
    use super::bailing_constructs::assert_construct;
    use super::chain_splitting::columns;

    /// The motivating shape, from `examples/fullstack`: every line inside the
    /// budget, and unreadable anyway.
    #[test]
    fn a_seam_splits_a_chain_that_fits() {
        let source = "fun main() {\n\
                      \tlet server = Server::builder().port(3000).on_request(|request| {\n\
                      \t\troute(request);\n\
                      \t}).on_start(|server| {\n\
                      \t\tprint(server.url());\n\
                      \t}).build();\n\
                      }\n";
        for line in source.lines() {
            assert!(
                columns(line) <= LINE_BUDGET,
                "fixture must be within the budget, so the pin is about the seam \
                 and not about width: {line:?}"
            );
        }
        assert_construct(
            source,
            "fun main() {\n\
             \tlet server = Server::builder()\n\
             \t\t.port(3000)\n\
             \t\t.on_request(|request| {\n\
             \t\t\troute(request);\n\
             \t\t})\n\
             \t\t.on_start(|server| {\n\
             \t\t\tprint(server.url());\n\
             \t\t})\n\
             \t\t.build();\n\
             }\n",
        );
    }

    /// The exclusion, and the whole reason the rule says "not the last": the
    /// trailing-closure idiom stays exactly as written. `std`'s `Owner::take` is
    /// this shape, and breaking it buys two lines and no clarity.
    #[test]
    fn a_spanning_last_link_is_left_alone() {
        let source = "fun take<T: Disposable>(self, item: T): T {\n\
                      \tself.cleanups.write().push(|| {\n\
                      \t\titem.dispose();\n\
                      \t});\n\
                      \titem\n\
                      }\n";
        assert_construct(source, source);
    }

    /// One call link is not a chain, so there is no shape to show and nothing to
    /// break — the seam rule inherits the split form's own entry condition.
    #[test]
    fn a_single_link_is_not_a_chain() {
        let source = "fun main() {\n\
                      \tregistry.on(\"alpha\", |event| {\n\
                      \t\thandle(event);\n\
                      \t});\n\
                      }\n";
        assert_construct(source, source);
    }

    /// A triple-quoted string spans lines because of its CONTENTS, not its
    /// structure. An earlier draft of this rule triggered on "the statement's
    /// rendering spans lines" and broke this at the `+`; restricting it to chain
    /// links is what excludes it.
    #[test]
    fn a_multiline_string_is_not_a_seam() {
        let source = "fun main() {\n\
                      \tlet line = \"\"\"\n\
                      \t\tkey: value\n\
                      \t\t\"\"\" + \"!\";\n\
                      \tprint(line);\n\
                      }\n";
        assert_construct(source, source);
    }

    /// The rule composes with width rather than replacing it. The statement's
    /// OPENING line is 41 columns, so width cannot arm the split and the seam is
    /// the only thing that can — and once split, the `.wrap(…)` link's own line
    /// is over the budget, so it recurses into its last argument exactly as a
    /// width-split link does. Both doors, one statement.
    #[test]
    fn a_seam_split_link_still_recurses_on_width() {
        let padding = "P".repeat(70);
        let source = format!(
            "fun main() {{\n\
             \tlet built = subject.on(\"x\", |event| {{\n\
             \t\thandle(event);\n\
             \t}}).wrap(\"{padding}\", inner.aa(1).bb(2));\n\
             }}\n"
        );
        // The measured line — the first — fits, so this pin cannot pass by width.
        assert_eq!(columns(source.lines().nth(1).unwrap()), 41);
        assert_construct(
            &source,
            &format!(
                "fun main() {{\n\
                 \tlet built = subject\n\
                 \t\t.on(\"x\", |event| {{\n\
                 \t\t\thandle(event);\n\
                 \t\t}})\n\
                 \t\t.wrap(\"{padding}\", inner\n\
                 \t\t\t.aa(1)\n\
                 \t\t\t.bb(2));\n\
                 }}\n"
            ),
        );
    }
}

#[cfg(test)]
mod signature_layout {
    //! `proposal/signature-layout.md` — the width rule's first DECLARATION site.
    //! A `fun` signature over the budget breaks its parameter list one parameter
    //! per line, one level in, trailing comma on every one, `)` back at the
    //! declaration's indent with the return type, `borrows` clause and the body's
    //! `{` (or a bodyless `;`) glued after it. The list rule, on the one
    //! bracketed list that is not an expression.
    //!
    //! Two things deliberately do NOT break: a closure's parameters, which are an
    //! expression's own punctuation, and a call's ARGUMENT list, which stays
    //! last-argument-driven (R5 / backlog 43). The proposal states that asymmetry
    //! and why it is intended rather than an oversight.
    //!
    //! Each pin runs the whole formatter contract through `assert_construct`.
    use super::LINE_BUDGET;
    use super::bailing_constructs::assert_construct;
    use super::chain_splitting::{assert_over_budget, columns};

    /// The motivating signature — `serve_connected` as it stood in
    /// `std/src/process/rpc/server.vl` (since retired, E71): 172 columns of
    /// closure-typed parameters, wide by construction.
    #[test]
    fn an_over_budget_signature_splits_one_parameter_per_line() {
        let source = "fun serve_connected(port: i32, protocol: RpcProtocol, \
                      on_connect: |i32, DuplexEnd| void, on_disconnect: |i32| void, \
                      fallback: |Request| Response, on_ready: |Server| void) {\n\
                      \tbody()\n\
                      }\n";
        assert_over_budget(source.lines().next().unwrap());
        assert_construct(
            source,
            "fun serve_connected(\n\
             \tport: i32,\n\
             \tprotocol: RpcProtocol,\n\
             \ton_connect: |i32, DuplexEnd| void,\n\
             \ton_disconnect: |i32| void,\n\
             \tfallback: |Request| Response,\n\
             \ton_ready: |Server| void,\n\
             ) {\n\
             \tbody()\n\
             }\n",
        );
    }

    /// A signature that fits stays inline WITHOUT a trailing comma, and a
    /// hand-written one is dropped — the comma marks a split list here too.
    #[test]
    fn a_signature_that_fits_stays_inline_without_a_trailing_comma() {
        assert_construct(
            "fun f(a: i32, b: i32) {\n\tbody()\n}\n",
            "fun f(a: i32, b: i32) {\n\tbody()\n}\n",
        );
        assert_construct(
            "fun f(a: i32, b: i32,) {\n\tbody()\n}\n",
            "fun f(a: i32, b: i32) {\n\tbody()\n}\n",
        );
    }

    /// The boundary: `fun f(…: i32) {` is 14 columns around the parameter name,
    /// so an 86-character name makes exactly the budget and 87 makes 101.
    #[test]
    fn exactly_the_budget_stays_inline_and_one_column_over_splits() {
        let at_budget = format!("fun f({}: i32) {{\n\tbody()\n}}\n", "a".repeat(86));
        let over_budget = format!("fun f({}: i32) {{\n\tbody()\n}}\n", "a".repeat(87));
        assert_eq!(columns(at_budget.lines().next().unwrap()), LINE_BUDGET);
        assert_eq!(
            columns(over_budget.lines().next().unwrap()),
            LINE_BUDGET + 1
        );
        assert_construct(&at_budget, &at_budget);
        assert_construct(
            &over_budget,
            &format!("fun f(\n\t{}: i32,\n) {{\n\tbody()\n}}\n", "a".repeat(87)),
        );
    }

    /// What follows the `)` rides the closing line, whatever it is: a return
    /// type, or a bodyless declaration's `;`. Neither is a list entry.
    #[test]
    fn the_return_type_and_a_bodyless_semicolon_ride_the_closing_line() {
        assert_construct(
            "fun with_ret(alpha_parameter: i32, beta_parameter: str, gamma_parameter: bool, \
             delta_parameter: i32, eps: i32): Result<List<i32>, RpcError> {\n\tbuild()\n}\n",
            "fun with_ret(\n\
             \talpha_parameter: i32,\n\
             \tbeta_parameter: str,\n\
             \tgamma_parameter: bool,\n\
             \tdelta_parameter: i32,\n\
             \teps: i32,\n\
             ): Result<List<i32>, RpcError> {\n\
             \tbuild()\n\
             }\n",
        );
        assert_construct(
            "external fun pbkdf2_sync(password: str, salt: str, iterations: i32, \
             key_length: i32, digest: str, extra: str): HashBuffer;\n",
            "external fun pbkdf2_sync(\n\
             \tpassword: str,\n\
             \tsalt: str,\n\
             \titerations: i32,\n\
             \tkey_length: i32,\n\
             \tdigest: str,\n\
             \textra: str,\n\
             ): HashBuffer;\n",
        );
    }

    /// An EMPTY parameter list never breaks — `(⏎)` buys a line and no clarity —
    /// so a signature pushed over by its NAME simply stays long. Same rule the
    /// empty list and the empty struct literal follow.
    #[test]
    fn an_empty_parameter_list_never_breaks() {
        let source = "fun a_function_whose_name_alone_runs_well_past_the_hundred_column_budget\
                      _without_any_parameters(): i32 {\n\tbody()\n}\n";
        assert_over_budget(source.lines().next().unwrap());
        assert_construct(source, source);
    }

    /// A CLOSURE's parameters are untouched: they are an expression's own
    /// punctuation, printed through `print_closure_parameters`, and only
    /// `print_parameters` — reached solely from a `fun` declaration — splits.
    #[test]
    fn closure_parameters_do_not_break() {
        let source = "fun demo() {\n\
                      \tlet handler = |alpha_parameter: i32, beta_parameter: str, \
                      gamma_parameter: bool, delta: i32| compute(alpha_parameter);\n\
                      }\n";
        assert_over_budget(source.lines().nth(1).unwrap());
        assert_construct(source, source);
    }
}

#[cfg(test)]
mod impl_header_layout {
    //! E217 — the `impl` header is a declaration line and takes the
    //! declaration width rule.
    //!
    //! It had no split form at all, so a header past the budget had no
    //! formatted spelling: written on one line it stayed over, and written
    //! HAND-WRAPPED (the shape a reader reaches for) the reprint's single line
    //! carried different tokens from the source's trailing comma and the whole
    //! FILE declined — `vilan fmt` left every other construct in it unformatted
    //! too.
    //!
    //! The rule is `fun`'s: one argument per line, trailing comma on every one,
    //! `>` back at the header's indent — applied to the TAIL argument list,
    //! which is the last trait of a `with` clause, else the subject's own.

    use super::LINE_BUDGET;
    use super::bailing_constructs::{assert_construct, code_tokens};
    use super::chain_splitting::{assert_over_budget, columns};
    use super::reprint;

    /// The item's own fixture: collections-39 hand-wrapped this header and
    /// `vilan fmt` declined the file.
    const HAND_WRAPPED: &str = concat!(
        "impl type S: DeltaSource<\n\tList<T>,\n\tSeqOp<T>,\n> {\n",
        "\tfun get(): i32 {\n\t\t1\n\t}\n}\n"
    );

    /// Its canonical spelling: the header FITS, so it is one line.
    const ONE_LINE: &str = concat!(
        "impl type S: DeltaSource<List<T>, SeqOp<T>> {\n",
        "\tfun get(): i32 {\n\t\t1\n\t}\n}\n"
    );

    /// The same header with names long enough to run past the budget.
    const OVER_BUDGET: &str = concat!(
        "impl type S: DeltaSource<List<ReconciledRowOfAnExtremelyLongName>, ",
        "SeqOp<ReconciledRowOfAnExtremelyLongName>> {\n\tfun get(): i32 {\n\t\t1\n\t}\n}\n"
    );

    /// And its canonical spelling: one argument per line, trailing comma on
    /// every one, `>` back at the header's own indent.
    const SPLIT: &str = concat!(
        "impl type S: DeltaSource<\n",
        "\tList<ReconciledRowOfAnExtremelyLongName>,\n",
        "\tSeqOp<ReconciledRowOfAnExtremelyLongName>,\n",
        "> {\n\tfun get(): i32 {\n\t\t1\n\t}\n}\n"
    );

    #[test]
    fn a_hand_wrapped_header_that_fits_is_printed_on_one_line() {
        assert!(
            columns(ONE_LINE.lines().next().expect("the header")) <= LINE_BUDGET,
            "the fixture's canonical header must fit"
        );
        // Not a decline: the honest half says so, ahead of the byte claim.
        assert_eq!(reprint(HAND_WRAPPED).as_deref(), Ok(ONE_LINE));
        assert_construct(HAND_WRAPPED, ONE_LINE);
    }

    #[test]
    fn an_over_budget_header_breaks_one_argument_per_line() {
        assert_over_budget(OVER_BUDGET.lines().next().expect("the header"));
        assert_construct(OVER_BUDGET, SPLIT);
    }

    #[test]
    fn the_split_header_is_canonical_and_round_trips_unchanged() {
        assert_eq!(reprint(SPLIT).as_deref(), Ok(SPLIT));
    }

    #[test]
    fn a_with_clause_breaks_at_its_last_trait() {
        // The tail of the header is the clause's last trait, so that is the
        // list that breaks — the subject's own arguments stay inline, exactly
        // as a call's earlier arguments do.
        let source = concat!(
            "export impl KeyedCell<type K: Hashable, type T: Keyed<K>> ",
            "with DeltaSource<List<TableRowOfAVeryLongName>, SeqOp<TableRowOfAVeryLongName>> {\n",
            "\tfun get(): i32 {\n\t\t1\n\t}\n}\n"
        );
        assert_over_budget(source.lines().next().expect("the header"));
        assert_construct(
            source,
            concat!(
                "export impl KeyedCell<type K: Hashable, type T: Keyed<K>> with DeltaSource<\n",
                "\tList<TableRowOfAVeryLongName>,\n",
                "\tSeqOp<TableRowOfAVeryLongName>,\n",
                "> {\n\tfun get(): i32 {\n\t\t1\n\t}\n}\n"
            ),
        );
    }

    #[test]
    fn a_header_with_no_argument_list_to_break_stays_long() {
        // The empty-parameter-list answer: there is nothing to break, so the
        // line simply stays wide rather than growing a `<⏎>` that buys nothing.
        let source = concat!(
            "impl AnImplementationSubjectWhoseBareNameAloneRunsWellPastTheHundredColumn",
            "BudgetWithNoGenericsAtAll {\n\tfun get(): i32 {\n\t\t1\n\t}\n}\n"
        );
        assert_over_budget(source.lines().next().expect("the header"));
        assert_construct(source, source);
    }

    #[test]
    fn the_net_forgives_the_trailing_comma_and_nothing_more() {
        // The net's new latitude is one comma before a `>`: the printer's own
        // split form carries one and the source may too. Dropping an ARGUMENT
        // still drifts, so the forgiveness cannot hide a printer bug.
        assert_eq!(
            code_tokens("impl type S: DeltaSource<List<T>, SeqOp<T>,> {}\n"),
            code_tokens("impl type S: DeltaSource<List<T>, SeqOp<T>> {}\n"),
            "the net must forgive a trailing comma before `>`"
        );
        assert_ne!(
            code_tokens("impl type S: DeltaSource<List<T>, SeqOp<T>> {}\n"),
            code_tokens("impl type S: DeltaSource<List<T>> {}\n"),
            "the net went blind to a lost generic argument"
        );
    }
}

#[cfg(test)]
mod element_layout {
    use super::bailing_constructs::assert_construct;
    use super::chain_splitting::assert_over_budget;

    #[test]
    fn a_self_closing_element_spaces_before_the_slash() {
        assert_construct(
            "fun demo(): View {\n\t<div/>\n}\n",
            "fun demo(): View {\n\t<div />\n}\n",
        );
    }

    /// A46: the fragment's nameless head needs no rule of its own — the tag
    /// text is empty, so `<` + it + `>` is `<>` and `</` + it + `>` is `</>`,
    /// and every layout decision above (inline while one child fits, one child
    /// per line otherwise) is the element's unchanged.
    #[test]
    fn a_fragment_with_one_hole_child_stays_inline() {
        assert_construct(
            "fun demo(): List<View> {\n\t<>{ row }</>\n}\n",
            "fun demo(): List<View> {\n\t<>{row}</>\n}\n",
        );
    }

    #[test]
    fn a_fragment_with_several_children_splits_one_per_line() {
        assert_construct(
            "fun demo(): List<View> {\n\t<><i>\"a\"</i><b>\"b\"</b></>\n}\n",
            "fun demo(): List<View> {\n\t<>\n\t\t<i>\"a\"</i>\n\t\t<b>\"b\"</b>\n\t</>\n}\n",
        );
    }

    #[test]
    fn an_empty_fragment_prints_as_the_bare_pair() {
        assert_construct(
            "fun demo(): List<View> {\n\t<></>\n}\n",
            "fun demo(): List<View> {\n\t<></>\n}\n",
        );
    }

    #[test]
    fn a_fragment_nested_in_an_element_splits_with_it() {
        assert_construct(
            "fun demo(): View {\n\t<ul>{head}<>{rows}</></ul>\n}\n",
            "fun demo(): View {\n\t<ul>\n\t\t{head}\n\t\t<>{rows}</>\n\t</ul>\n}\n",
        );
    }

    #[test]
    fn a_single_string_child_stays_inline() {
        assert_construct(
            "fun demo(): View {\n\t<h2>\"Todos\"</h2>\n}\n",
            "fun demo(): View {\n\t<h2>\"Todos\"</h2>\n}\n",
        );
    }

    #[test]
    fn a_single_hole_child_stays_inline_and_keeps_its_braces() {
        // `{\"x\"}` and `\"x\"` differ in tokens, so the braces are structural
        // (ElementChild::Hole), never inferred from the text.
        assert_construct(
            "fun demo(): View {\n\t<li class(\"item\")>{ label }</li>\n}\n",
            "fun demo(): View {\n\t<li class(\"item\")>{label}</li>\n}\n",
        );
    }

    #[test]
    fn an_element_child_splits_one_per_line() {
        assert_construct(
            "fun demo(): View {\n\t<div><span/></div>\n}\n",
            "fun demo(): View {\n\t<div>\n\t\t<span />\n\t</div>\n}\n",
        );
    }

    #[test]
    fn mixed_content_splits_one_child_per_line() {
        assert_construct(
            "fun demo(): View {\n\t<p .styled(lead)>\"Take \" <code>\"vilan upgrade\"</code> \".\"</p>\n}\n",
            "fun demo(): View {\n\t<p .styled(lead)>\n\t\t\"Take \"\n\t\t<code>\"vilan upgrade\"</code>\n\t\t\".\"\n\t</p>\n}\n",
        );
    }

    #[test]
    fn an_over_budget_head_splits_one_item_per_line() {
        let source = "fun demo(): View {\n\t<input placeholder(\"What needs doing?\") disabled aria-label(\"A long label here to push the head far past the hundred column budget\") />\n}\n";
        assert_over_budget(source.lines().nth(1).unwrap());
        // The items come out in the canonical element-head order (E151) —
        // none of these three is a leading name, so they are alphabetical.
        // What this pin is about is the LAYOUT: one item per line, `/>` back
        // at the element's own indent.
        assert_construct(
            source,
            "fun demo(): View {\n\t<input\n\t\taria-label(\"A long label here to push the head far past the hundred column budget\")\n\t\tdisabled\n\t\tplaceholder(\"What needs doing?\")\n\t/>\n}\n",
        );
    }

    #[test]
    fn an_open_empty_element_keeps_its_form() {
        // `<div></div>` and `<div />` differ in TOKENS — the re-lex net forbids
        // converting one to the other; each form round-trips as written.
        assert_construct(
            "fun demo(): View {\n\t<div></div>\n}\n",
            "fun demo(): View {\n\t<div></div>\n}\n",
        );
    }

    #[test]
    fn a_comment_inside_an_element_attaches_to_the_child_it_precedes() {
        // `proposal/split-comment-attachment.md`, extended to markup: the
        // comment stays on its own line above the child it explains.
        assert_construct(
            "fun demo(): View {\n\t<div>\n\t\t// a note\n\t\t<span/>\n\t</div>\n}\n",
            "fun demo(): View {\n\t<div>\n\t\t// a note\n\t\t<span />\n\t</div>\n}\n",
        );
    }

    #[test]
    fn a_comment_keeps_an_inlineable_element_split() {
        // Collapsed, `<h2>"Todos"</h2>` has no line for the comment — the
        // comment forces the split and rides above the child.
        assert_construct(
            "fun demo(): View {\n\t<h2>\n\t\t// heading note\n\t\t\"Todos\"\n\t</h2>\n}\n",
            "fun demo(): View {\n\t<h2>\n\t\t// heading note\n\t\t\"Todos\"\n\t</h2>\n}\n",
        );
    }

    #[test]
    fn a_comment_between_head_items_splits_the_head() {
        assert_construct(
            "fun demo(): View {\n\t<input placeholder(\"x\")\n\t\t// boolean\n\t\tdisabled />\n}\n",
            "fun demo(): View {\n\t<input\n\t\tplaceholder(\"x\")\n\t\t// boolean\n\t\tdisabled\n\t/>\n}\n",
        );
    }

    #[test]
    fn a_comment_after_the_last_child_relocates_below() {
        // List parity: attachment covers the gaps BETWEEN items; a trailing
        // comment has no following item and falls out below the statement.
        assert_construct(
            "fun demo(): View {\n\t<div>\n\t\t<span/>\n\t\t// trailing\n\t</div>\n}\n",
            "fun demo(): View {\n\t<div>\n\t\t<span />\n\t</div>\n\t// trailing\n}\n",
        );
    }

    #[test]
    fn an_element_subject_chain_glues_links_after_the_closing_tag() {
        // A multi-line element as a chain subject keeps its own layout; links
        // within budget continue on the closing tag's line.
        assert_construct(
            "fun demo(): View {\n\t<div><span/></div>.show(f).hide(g)\n}\n",
            "fun demo(): View {\n\t<div>\n\t\t<span />\n\t</div>.show(f).hide(g)\n}\n",
        );
    }

    #[test]
    fn a_chain_link_holding_an_inline_element_stays_inline() {
        // The keyed-run shape as it is written today: `each` is the free slot
        // value and `child` places it at the parent's end (A99 retired the
        // `bind_each` METHOD this pin used to spell).
        assert_construct(
            "fun demo(): View {\n\t<ul .child(each(items, |t| t.id, |t| <li>{t}</li>)) />\n}\n",
            "fun demo(): View {\n\t<ul .child(each(items, |t| t.id, |t| <li>{t}</li>)) />\n}\n",
        );
    }

    // --- E118: a closure-argument element that SPLITS ------------------------

    /// The owner's exhibit, verbatim. Inline, the element's three anchors
    /// disagree: the open tag starts after `|| `, the children indent from the
    /// STATEMENT, and the close tag sits at the statement's column. Breaking
    /// after `|| ` puts all three on one column — the block body's rule.
    #[test]
    fn a_closure_argument_element_breaks_after_the_bar() {
        assert_construct(
            "fun demo() {\n\toverlays.attach(submenu, || <div .styled(example_padded_style)>\n\
             \t\t<button>\"Sub item\"</button>\n\t</div>);\n}\n",
            "fun demo() {\n\toverlays.attach(submenu, ||\n\
             \t\t<div .styled(example_padded_style)>\n\
             \t\t\t<button>\"Sub item\"</button>\n\t\t</div>);\n}\n",
        );
    }

    /// One child, and it is an element — the shape that forces a split without
    /// any help from the line budget.
    #[test]
    fn a_one_child_closure_argument_element_breaks_after_the_bar() {
        assert_construct(
            "fun demo() {\n\tattach(|| <div><span>\"x\"</span></div>);\n}\n",
            "fun demo() {\n\tattach(||\n\t\t<div>\n\t\t\t<span>\"x\"</span>\n\
             \t\t</div>);\n}\n",
        );
    }

    /// Nested elements under one closure argument: every level indents from the
    /// level above it, and each closing tag lands on its own opening tag's
    /// column — the property the inline form could not have, since only the
    /// outermost close had a column of its own.
    #[test]
    fn nested_children_indent_from_their_own_open_tag() {
        assert_construct(
            "fun demo() {\n\tattach(|| <div .styled(s)><section><span>\"x\"</span>\
             </section></div>);\n}\n",
            "fun demo() {\n\tattach(||\n\t\t<div .styled(s)>\n\t\t\t<section>\n\
             \t\t\t\t<span>\"x\"</span>\n\t\t\t</section>\n\t\t</div>);\n}\n",
        );
    }

    /// A closure argument nested INSIDE an element head — the keyed-run shape
    /// the inline pin above uses, with a body that splits. The rule applies at
    /// that depth too, measured from the head-item line the closure sits on.
    #[test]
    fn a_closure_argument_element_inside_an_element_head_breaks_too() {
        assert_construct(
            "fun demo(): View {\n\t<ul .child(each(items, |t| t.id, |t| \
             <li><b>{t}</b></li>)) />\n}\n",
            "fun demo(): View {\n\t<ul\n\t\t.child(each(items, |t| t.id, |t|\n\
             \t\t\t<li>\n\t\t\t\t<b>{t}</b>\n\t\t\t</li>))\n\t/>\n}\n",
        );
    }
}

#[cfg(test)]
mod binary_operand_layout {
    //! Both operands of a binary are layout sites, and the LEFT wins. The left
    //! prints first; if it broke, the operator and the right operand take a
    //! fresh continuation line. The right operand is then measured on whatever
    //! line it landed on — the statement's own when the left stayed inline
    //! (`const (art_blob + style()` ⏎ `.raw(…)`, the website's dominant shape),
    //! that continuation line when the left broke — and rolls back into a split
    //! of its own when that line is over budget, its links one level past the
    //! line it is on.
    //!
    //! The left-operand rule itself is v1's and is pinned in
    //! [`super::chain_splitting`]:
    //! `a_chain_operand_of_a_binary_puts_the_continuation_on_its_own_line` (the
    //! bare form) and `a_parenthesized_chain_operand_keeps_its_parentheses` (the
    //! recorded-group form). Neither changes here.
    //!
    //! Entry is width only, in both directions, at either arming. Each pin runs
    //! the whole formatter contract through `assert_construct` (same tokens out,
    //! no silent bail, canonical form in one pass, idempotent).
    use super::bailing_constructs::assert_construct;
    use super::chain_splitting::{assert_over_budget, columns};
    use super::{LINE_BUDGET, format};

    // --- B1: the right operand is the breakable chain ------------------------

    /// The motivating line, from the website's `art.vl` — 19 of that module's
    /// 21 over-long lines are this shape. Everything through the operator and
    /// the chain's subject stays on the statement's line, the links break one
    /// level in, and the group's `)` and the terminator glue after the last one.
    #[test]
    fn a_chain_as_the_right_operand_splits_after_the_operator() {
        let source = "let dg_blob_top = const (art_blob + style().raw(\"left\", \"30%\")\
                      .raw(\"top\", \"-14%\").raw(\"width\", \"42%\").raw(\"height\", \"55%\")\
                      .raw(\"background\", \"radial-gradient(closest-side, \
                      rgba(178, 48, 86, 0.5), transparent)\"));\n";
        assert_over_budget(source.trim_end());
        assert_construct(
            source,
            "let dg_blob_top = const (art_blob + style()\n\
             \t.raw(\"left\", \"30%\")\n\
             \t.raw(\"top\", \"-14%\")\n\
             \t.raw(\"width\", \"42%\")\n\
             \t.raw(\"height\", \"55%\")\n\
             \t.raw(\"background\", \"radial-gradient(closest-side, \
             rgba(178, 48, 86, 0.5), transparent)\"));\n",
        );
    }

    /// A right operand that is not a *chain* is not a layout site for the
    /// operator: one call link buys no line. Its argument list is (E321): a
    /// lone argument that fits a line of its own takes one.
    #[test]
    fn a_single_link_right_operand_breaks_only_its_arguments() {
        let padding = "P".repeat(90);
        let statement = format!("let one = base + s.aa(\"{padding}\");\n");
        assert_over_budget(statement.trim_end());
        assert_construct(
            &statement,
            &format!("let one = base + s.aa(\n\t\"{padding}\",\n);\n"),
        );
    }

    // --- B3: width only, both directions -------------------------------------

    /// The collapse direction: the same shape under the budget joins back onto
    /// one line, so a hand-split narrow chain is not preserved by accident.
    #[test]
    fn a_right_operand_chain_that_fits_collapses() {
        let collapsed = "let small = const (art_blob + style().raw(\"left\", \"30%\")\
                         .raw(\"top\", \"-14%\"));\n";
        assert!(columns(collapsed.trim_end()) <= LINE_BUDGET);
        assert_construct(
            "let small = const (art_blob + style()\n\
             \t.raw(\"left\", \"30%\")\n\
             \t.raw(\"top\", \"-14%\"));\n",
            collapsed,
        );
    }

    /// The boundary at this position, arithmetically. What is measured is the
    /// line *through the right operand*: `let v = base + s.aa("…").bb(2)` is 29
    /// columns around the padding, so 71 padding characters make exactly the
    /// budget and 72 make 101. The `;` the statement glues after the operand is
    /// the statement's, not the operand's, and is deliberately not measured
    /// (the same rule a chain link's line follows) — which is why the 101-column
    /// statement here arms a split and then declines it, leaving its line as
    /// written.
    #[test]
    fn a_right_operand_at_the_budget_stays_inline_and_one_column_over_splits() {
        let statement = |padding: &str| format!("let v = base + s.aa(\"{padding}\").bb(2);\n");
        let at_budget = "P".repeat(71);
        let over_budget = "P".repeat(72);
        assert_eq!(
            columns(&format!("let v = base + s.aa(\"{at_budget}\").bb(2)")),
            LINE_BUDGET
        );
        assert_eq!(
            columns(&format!("let v = base + s.aa(\"{over_budget}\").bb(2)")),
            LINE_BUDGET + 1
        );
        // Both statements are over the budget as statements, so the split is
        // armed in both: the difference is the operand's own measurement.
        assert_over_budget(statement(&at_budget).trim_end());
        assert_construct(&statement(&at_budget), &statement(&at_budget));
        assert_construct(
            &statement(&over_budget),
            &format!("let v = base + s\n\t.aa(\"{over_budget}\")\n\t.bb(2);\n"),
        );
    }

    // --- B2: the left operand still wins -------------------------------------

    /// With a breakable chain on both sides the LEFT splits, and the right
    /// prints on the continuation line exactly as v1 printed `+ reveal` — the
    /// right operand's own rule only asks whether *that* line is over budget,
    /// and here it is not.
    #[test]
    fn a_left_operand_chain_wins_and_a_fitting_right_stays_inline() {
        let source = "let both = const (style().raw(\"font-family\", display_face)\
                      .font_size(Length::px(32.0)).margin(space(0)) + style().color(ink)\
                      .gap(space(4)));\n";
        assert_over_budget(source.trim_end());
        assert!(columns("\t+ style().gap(space(4)).color(ink));") <= LINE_BUDGET);
        assert_construct(
            source,
            "let both = const (style()\n\
             \t.raw(\"font-family\", display_face)\n\
             \t.margin(space(0))\n\
             \t.font_size(Length::px(32.0))\n\
             \t+ style().gap(space(4)).color(ink));\n",
        );
    }

    /// …and when that continuation line is itself over budget, the right chain
    /// splits from there — its links one level past the continuation, which is
    /// the same measured-line rule a chain link's own line follows. This is
    /// `std::json`'s `struct_json_impls` shape, the one std statement the rule
    /// reached.
    #[test]
    fn an_over_budget_continuation_line_splits_the_right_chain_one_level_past_it() {
        assert_over_budget(
            "\t\t+ impl_of(target.name).implements(\"FromJson\").method(from_json)\
             .method(from_json_value).render()",
        );
        assert_construct(
            "fun impls(): str {\n\
             \timpl_of(target.name).implements(\"Json\").method(to_json).render() \
             + impl_of(target.name).implements(\"FromJson\").method(from_json)\
             .method(from_json_value).render()\n\
             }\n",
            "fun impls(): str {\n\
             \timpl_of(target.name)\n\
             \t\t.implements(\"Json\")\n\
             \t\t.method(to_json)\n\
             \t\t.render()\n\
             \t\t+ impl_of(target.name)\n\
             \t\t\t.implements(\"FromJson\")\n\
             \t\t\t.method(from_json)\n\
             \t\t\t.method(from_json_value)\n\
             \t\t\t.render()\n\
             }\n",
        );
    }

    // --- Both armings: a measured line inside a split reaches it too ---------

    /// The rule is the per-line one, so it fires wherever a line is measured —
    /// not only on a statement's own. Here the statement's chain splits, one
    /// link's line is still over the budget, and the descent through that
    /// call's last argument finds a sum whose right operand is the chain: it
    /// breaks one level past the link, with the call's `)` glued after.
    #[test]
    fn a_link_line_reaches_the_right_operand_of_its_argument() {
        let source = "let built = subject.first(1).wrap(base_value + style().raw(\"left\", \"30%\")\
                      .raw(\"top\", \"-14%\").raw(\"width\", \"42%\").raw(\"height\", \"55%\"))\
                      .tail(3);\n";
        assert_over_budget(
            "\t.wrap(base_value + style().raw(\"left\", \"30%\").raw(\"top\", \"-14%\")\
             .raw(\"width\", \"42%\").raw(\"height\", \"55%\"))",
        );
        assert_construct(
            source,
            "let built = subject\n\
             \t.first(1)\n\
             \t.wrap(base_value + style()\n\
             \t\t.raw(\"left\", \"30%\")\n\
             \t\t.raw(\"top\", \"-14%\")\n\
             \t\t.raw(\"width\", \"42%\")\n\
             \t\t.raw(\"height\", \"55%\"))\n\
             \t.tail(3);\n",
        );
    }

    /// The other measured line inside a split: a list element's. An element
    /// that is a sum with a breakable right operand splits the same way, its
    /// links one level past the element and the list's comma glued after the
    /// last of them.
    #[test]
    fn a_list_element_reaches_the_right_operand_of_its_sum() {
        let source = "let listed = subject.first(1).wrap(panel([short_one(), base_value \
                      + style().raw(\"left\", \"30%\").raw(\"top\", \"-14%\").raw(\"width\", \"42%\")\
                      .raw(\"height\", \"55%\")])).tail(3);\n";
        assert_over_budget(
            "\t\tbase_value + style().raw(\"left\", \"30%\").raw(\"top\", \"-14%\")\
             .raw(\"width\", \"42%\").raw(\"height\", \"55%\"),",
        );
        assert_construct(
            source,
            "let listed = subject\n\
             \t.first(1)\n\
             \t.wrap(panel([\n\
             \t\tshort_one(),\n\
             \t\tbase_value + style()\n\
             \t\t\t.raw(\"left\", \"30%\")\n\
             \t\t\t.raw(\"top\", \"-14%\")\n\
             \t\t\t.raw(\"width\", \"42%\")\n\
             \t\t\t.raw(\"height\", \"55%\"),\n\
             \t]))\n\
             \t.tail(3);\n",
        );
    }

    // --- B4: a chained binary ------------------------------------------------

    /// `a + b + c` parses left-nested, so the rule fires at the OUTERMOST binary
    /// — the one whose right operand is the breakable chain. The inner sum is
    /// the left operand there, it has nothing to break, and its own right
    /// operand's line (`let chained = base + mid`) fits: everything through the
    /// last operator stays on the statement's line and the chain breaks after it.
    #[test]
    fn a_chained_binary_splits_at_the_outermost_right_operand() {
        let source = "let chained = base + mid + style().raw(\"left\", \"30%\")\
                      .raw(\"top\", \"-14%\").raw(\"width\", \"42%\").raw(\"height\", \"55%\");\n";
        assert_over_budget(source.trim_end());
        assert_construct(
            source,
            "let chained = base + mid + style()\n\
             \t.raw(\"left\", \"30%\")\n\
             \t.raw(\"top\", \"-14%\")\n\
             \t.raw(\"width\", \"42%\")\n\
             \t.raw(\"height\", \"55%\");\n",
        );
    }

    // --- The shape as a whole is a fixed point -------------------------------

    /// A file mixing the right-operand shape with v1's left-operand one is a
    /// fixed point: each keeps its own layout and neither drifts into the
    /// other's on a second pass.
    #[test]
    fn a_file_mixing_a_right_split_and_a_left_split_is_a_fixed_point() {
        let source = "let heading = const style().raw(\"font-family\", display_face)\
                      .font_size(Length::px(32.0)).raw(\"line-height\", \"48px\")\
                      .font_weight(600).margin(space(0)) + reveal;\n\
                      \n\
                      let dg_blob_top = const (art_blob + style().raw(\"left\", \"30%\")\
                      .raw(\"top\", \"-14%\").raw(\"width\", \"42%\").raw(\"height\", \"55%\")\
                      .raw(\"background\", \"radial-gradient(closest-side, \
                      rgba(178, 48, 86, 0.5), transparent)\"));\n\
                      \n\
                      let small = const (art_blob + style().raw(\"left\", \"30%\")\
                      .raw(\"top\", \"-14%\"));\n";
        let once = format(source);
        assert_eq!(format(&once), once, "formatting is not a fixed point");
        assert!(
            once.contains("let heading = const style()\n\t.raw(\"font-family\", display_face)"),
            "the left-operand chain did not split:\n{once}"
        );
        assert!(
            once.contains("\t.font_weight(600)\n\t+ reveal;\n"),
            "the left-operand continuation moved:\n{once}"
        );
        assert!(
            once.contains("let dg_blob_top = const (art_blob + style()\n\t.raw(\"left\", \"30%\")"),
            "the right-operand chain did not split:\n{once}"
        );
        assert!(
            once.contains(
                "let small = const (art_blob + style().raw(\"left\", \"30%\")\
                 .raw(\"top\", \"-14%\"));\n"
            ),
            "the narrow sum did not stay inline:\n{once}"
        );
    }
}

#[cfg(test)]
mod import_sorting {
    //! `vilan fmt` reorders a file's top-level `import`/`use` statements into the
    //! canonical order (see the canonical-import-order section): kind (`import`
    //! before `use`), then root namespace (`std`, dependencies, `pkg`), then the
    //! full path, with brace sets sorted internally. Runs coalesce across blank
    //! lines and break at standalone comments; a trailing comment travels with
    //! its import; block-scoped imports are left as written.
    use super::{format, normalize};
    use crate::lexing::tokenize;
    use crate::token::Token;

    /// The reprint carries the canonical order, is idempotent, and did not
    /// silently bail (a bail returns the input verbatim, so appended blank
    /// lines — pure trivia — would survive instead of canonicalizing).
    fn assert_sorts(source: &str, expected: &str) {
        assert_eq!(format(source), expected, "unexpected canonical order");
        assert_eq!(format(expected), expected, "not idempotent");
        assert_eq!(
            format(&format!("{source}\n\n")),
            expected,
            "silently bailed on {source:?}"
        );
    }

    /// The lexer's tokens with spans stripped — a raw stream to feed `normalize`
    /// directly (unlike the reprint path, this does not sort anything itself).
    fn raw_tokens(text: &str) -> Vec<Token<'_>> {
        let (tokens, errors) = tokenize(text);
        assert!(errors.is_empty(), "did not lex cleanly: {text:?}");
        tokens.into_iter().map(|(token, _)| token).collect()
    }

    // A run mixing every root and both kinds sorts to canonical order: imports
    // before uses, then `std` < dependency (`acme`) < `pkg`, then path.
    #[test]
    fn shuffled_std_dependency_pkg_run_sorts_canonically() {
        assert_sorts(
            "import pkg::z::thing;\nimport std::io::print;\nimport acme::widget;\n\
             use std::option::Option;\nimport std::alpha;\nuse acme::helper;\n",
            "import std::alpha;\nimport std::io::print;\nimport acme::widget;\n\
             import pkg::z::thing;\nuse std::option::Option;\nuse acme::helper;\n",
        );
    }

    // A brace set's inner branch list sorts alphabetically (case-sensitive), the
    // path is otherwise unchanged.
    #[test]
    fn branch_set_inner_list_sorts() {
        assert_sorts(
            "import std::x::{ delta, beta, alpha };\n",
            "import std::x::{ alpha, beta, delta };\n",
        );
        // Case-sensitive: capitalized names sort before lowercase (ASCII).
        assert_sorts(
            "import std::x::{ beta, Alpha, Delta };\n",
            "import std::x::{ Alpha, Delta, beta };\n",
        );
    }

    // E146 rule 1: a bare `self` is the group's OWN namespace, not one more
    // member of it, so it heads the group rather than landing wherever ASCII
    // puts a lowercase four-letter word. Before this rule the sort was plain
    // ASCII and `Option::{ self, Some, None }` reprinted as
    // `{ None, Some, self }` — the shape N55's reformat wrote into 37 groups,
    // `std/src/prelude.vl` and `web.vl` among them.
    #[test]
    fn self_sorts_first_in_its_group() {
        assert_sorts(
            "import std::option::Option::{ Some, None, self };\n",
            "import std::option::Option::{ self, None, Some };\n",
        );
        assert_sorts(
            "import std::result::Result::{ Err, Ok, self };\n",
            "import std::result::Result::{ self, Err, Ok };\n",
        );
        // Already-first is a fixed point, and the net accepts the reordering:
        // both spellings of the same group reduce to the same tokens.
        assert_sorts(
            "import std::option::Option::{ self, None, Some };\n",
            "import std::option::Option::{ self, None, Some };\n",
        );
        assert_eq!(
            normalize(raw_tokens(
                "import std::option::Option::{ Some, None, self };\n"
            )),
            normalize(raw_tokens(
                "import std::option::Option::{ self, None, Some };\n"
            )),
            "the net must see the two orders of one group as one",
        );
    }

    // E256 (RULED 2026-10-03): `self as name` is the group's own namespace
    // under a name, so it heads the group as a bare `self` does — after a bare
    // `self`, ahead of every member, two renames by their alias. It sorted
    // among the names by its text before (E142's key), so E251's merged
    // `{ Json, JsonValue, self as j }` put the namespace last.
    #[test]
    fn e256_an_aliased_self_heads_the_group_after_a_bare_self() {
        assert_sorts(
            "import std::option::Option::{ Some, self as Maybe, None };\n",
            "import std::option::Option::{ self as Maybe, None, Some };\n",
        );
        assert_sorts(
            "import std::json::{ Json, JsonValue, self as j };\n",
            "import std::json::{ self as j, Json, JsonValue };\n",
        );
        // A group carrying BOTH: the bare `self` first, then the rename.
        assert_sorts(
            "import std::option::Option::{ Some, self as Maybe, None, self };\n",
            "import std::option::Option::{ self, self as Maybe, None, Some };\n",
        );
        // Two renames order by their alias; already-first is a fixed point.
        assert_sorts(
            "import std::option::Option::{ None, self as b, self as a };\n",
            "import std::option::Option::{ self as a, self as b, None };\n",
        );
        assert_sorts(
            "import std::option::Option::{ self as Maybe, None, Some };\n",
            "import std::option::Option::{ self as Maybe, None, Some };\n",
        );
        // Organize Imports writes the same order: one key serves both.
        assert_eq!(
            super::organize::organize("import std::json::{ Json, JsonValue, self as j };\n", &[]),
            "import std::json::{ self as j, Json, JsonValue };\n"
        );
        // The net reads the two orders of one group as one.
        assert_eq!(
            normalize(raw_tokens(
                "import std::option::Option::{ Some, self as Maybe, None };\n"
            )),
            normalize(raw_tokens(
                "import std::option::Option::{ self as Maybe, None, Some };\n"
            )),
        );
    }

    // B318 S3. A selector sorts AFTER every name in a brace set, by its
    // subject's rendered type text (`visibility.md` §7.2, B318's open (e)) —
    // the shared `BranchKey::Selector` variant, so `vilan fmt` and Organize
    // Imports order it identically and the token safety net agrees with both.
    #[test]
    fn a_selector_sorts_after_every_name_in_a_set() {
        assert_sorts(
            "import pkg::a::{ (impl Thing), Zeta, Thing };\n",
            "import pkg::a::{ Thing, Zeta, (impl Thing) };\n",
        );
        // Two selectors order by their type text, not by source order.
        assert_sorts(
            "import pkg::a::{ (impl Zebra), (impl Alpha) };\n",
            "import pkg::a::{ (impl Alpha), (impl Zebra) };\n",
        );
    }

    // A181: a one-member set holding a selector collapses to the BARE form —
    // `a::{ (impl T) }` IS `a::(impl T)`, the one-selector spelling, exactly as
    // a one-member set holding a NAME collapses (kolt.local 005) — so braces
    // appear only with two or more members. The bare form is canonical already
    // and reprints as written; nested under a set member it collapses too; a
    // reach-marked selector does as it did; a comment inside the braces keeps
    // them (it is anchored to the split form).
    #[test]
    fn a_one_member_set_holding_a_selector_takes_the_bare_form() {
        assert_sorts(
            "import pkg::a::{ (impl Style) };\n",
            "import pkg::a::(impl Style);\n",
        );
        assert_sorts(
            "import pkg::a::(impl Style);\n",
            "import pkg::a::(impl Style);\n",
        );
        assert_sorts("import pkg::a::{ Style };\n", "import pkg::a::Style;\n");
        assert_sorts(
            "import pkg::{ a::{ (impl Style) }, b };\n",
            "import pkg::{ a::(impl Style), b };\n",
        );
        assert_sorts(
            "import pkg::a::{ #(impl Style) };\n",
            "import pkg::a::#(impl Style);\n",
        );
        assert_sorts(
            "import pkg::a::{ (impl Style), (impl Theme) };\n",
            "import pkg::a::{ (impl Style), (impl Theme) };\n",
        );
    }

    // A182 (Q8): the glob re-export reprints as written and sorts with its
    // path; the safety net reads its `*` as the leaf it is.
    #[test]
    fn a_glob_reexport_round_trips_and_sorts() {
        assert_sorts(
            "export import std::web::prelude::*;\n",
            "export import std::web::prelude::*;\n",
        );
        assert_sorts(
            "export import pkg::a::(impl Thing);\nexport import std::web::prelude::*;\n",
            "export import std::web::prelude::*;\nexport import pkg::a::(impl Thing);\n",
        );
    }

    // A181: the bare form with a member tail, and with the absolute subject the
    // quick fix writes (E359), parses and prints as written (`assert_sorts`
    // holds the reprint idempotent and un-bailed), and the two spellings of one
    // import sort to one place.
    #[test]
    fn the_bare_selector_form_round_trips_and_is_idempotent() {
        for source in [
            "import pkg::a::(impl Style)::ghost;\n",
            "import pkg::a::(impl Style)::{ ghost, solid };\n",
            "import pkg::app_overlay::(impl pkg::lib::overlay::Overlay);\n",
            "import pkg::a::(impl (pkg::d::T, std::e::U));\n",
            "import pkg::a::(impl *);\n",
            "import pkg::a::(impl Box with One);\n",
        ] {
            assert_sorts(source, source);
        }
        assert_sorts(
            "import pkg::b::Thing;\nimport pkg::a::{ (impl Style)::{ ghost } };\n",
            "import pkg::a::(impl Style)::ghost;\nimport pkg::b::Thing;\n",
        );
    }

    // A selector's METHOD set sorts like any other, and a lone member takes the
    // unbraced spelling the same way `a::{ b }` does.
    #[test]
    fn selector_members_sort_and_a_lone_member_unbraces() {
        assert_sorts(
            "import pkg::a::{ (impl List<i32>)::{ last, first } };\n",
            "import pkg::a::(impl List<i32>)::{ first, last };\n",
        );
        assert_sorts(
            "import pkg::a::{ (impl List<i32>)::{ first } };\n",
            "import pkg::a::(impl List<i32>)::first;\n",
        );
    }

    // B318 §2.4: `only` is part of what the statement MEANS, so the reprint
    // carries it — and the token safety net, which reads the word on its own
    // path, agrees rather than bailing.
    #[test]
    fn only_survives_the_reprint_and_sorts_by_its_path() {
        assert_sorts(
            "import pkg::z::y only;\nimport std::a;\n",
            "import std::a;\nimport pkg::z::y only;\n",
        );
    }

    // The placeholder round-trips in every position B318 gives it: an argument
    // (`List<_>`), a nested one, an independent pair — and the whole-module
    // selector is `(impl *)` (A181, RULED 2026-11-03), which round-trips too.
    #[test]
    fn the_selector_placeholder_round_trips() {
        for source in [
            "import pkg::a::{ Thing, (impl *) };\n",
            "import pkg::a::(impl List<_>);\n",
            "import pkg::a::(impl List<Option<_>>);\n",
            "import pkg::a::(impl Map<_, _>);\n",
            "import pkg::a::(impl * with Display);\n",
        ] {
            assert_sorts(source, source);
        }
    }

    // A181: `(impl _)` WHOLE is the retired spelling of `(impl *)` and fmt
    // rewrites it — alone, with a `with` trait, beside names, bare or marked.
    // `_` INSIDE a type is a hole and stays (`(impl List<_>)`).
    #[test]
    fn the_retired_whole_selector_is_rewritten_to_the_star() {
        for (source, expected) in [
            (
                "import pkg::a::{ (impl _) };\n",
                "import pkg::a::(impl *);\n",
            ),
            (
                "import std::display::{ Display, (impl _) };\n",
                "import std::display::{ Display, (impl *) };\n",
            ),
            (
                "import pkg::a::{ (impl _ with Display) };\n",
                "import pkg::a::(impl * with Display);\n",
            ),
            (
                "import pkg::b::{ #(impl _) };\n",
                "import pkg::b::#(impl *);\n",
            ),
            (
                "import pkg::a::{ (impl List<_>) };\n",
                "import pkg::a::(impl List<_>);\n",
            ),
        ] {
            assert_sorts(source, expected);
        }
        // The safety net reads the two spellings as one import.
        assert_eq!(
            normalize(raw_tokens("import pkg::a::{ (impl _) };\n")),
            normalize(raw_tokens("import pkg::a::(impl *);\n")),
        );
    }

    // B455: `with TRAIT` names the block by its trait and round-trips with a
    // tail and beside a plain selector; two selectors over one subject order
    // by their whole text.
    #[test]
    fn a_selector_naming_its_trait_round_trips_and_sorts() {
        for source in [
            "import pkg::a::(impl Box with One);\n",
            "import pkg::a::(impl Box with One)::describe;\n",
            "import pkg::a::(impl Box<_> with Feed<i32>);\n",
        ] {
            assert_sorts(source, source);
        }
        assert_sorts(
            "import pkg::a::{ (impl Box with Two), (impl Box with One) };\n",
            "import pkg::a::{ (impl Box with One), (impl Box with Two) };\n",
        );
    }

    // A `use` always sorts after every `import`, whatever the paths — the kind
    // is the primary key.
    #[test]
    fn use_sorts_after_import() {
        assert_sorts(
            "use std::a;\nimport std::z;\n",
            "import std::z;\nuse std::a;\n",
        );
    }

    // The `export` re-export prefix does not change grouping: an `export import`
    // sorts as a plain import (by root and path), keeping its prefix. A
    // `std`-rooted plain import still precedes `pkg` re-exports.
    #[test]
    fn export_reexports_sort_by_the_same_key() {
        assert_sorts(
            "export import pkg::string::str;\nexport import pkg::io::print;\n\
             import std::option::Option;\nexport import pkg::number::{ u32, BigInt, i8 };\n",
            "import std::option::Option;\nexport import pkg::io::print;\n\
             export import pkg::number::{ BigInt, i8, u32 };\nexport import pkg::string::str;\n",
        );
    }

    // A block-scoped import (inside a `fn` body — backlog H2) is a deliberate
    // placement: neither its run order nor its brace set is touched, even when
    // both are non-canonical. Byte-identical output, and the net did not trip.
    #[test]
    fn block_scoped_imports_are_untouched() {
        let source = "fun f() {\n\tuse zeta::last;\n\timport std::b::{ y, x };\n\
                      \timport std::a;\n\tb::go();\n}\n";
        assert_eq!(
            format(source),
            source,
            "block-scoped imports were reordered"
        );
    }

    // A standalone (own-line) comment pins the run: imports do not reorder
    // across it, so the two sides sort independently and the comment stays put.
    // A blank line, by contrast, coalesces (the run reprints as one block).
    #[test]
    fn standalone_comment_pins_the_run_blank_line_coalesces() {
        assert_sorts(
            "import std::b;\n\nimport std::c;\n// pin\nimport std::z;\nimport std::m;\n",
            "import std::b;\nimport std::c;\n// pin\nimport std::m;\nimport std::z;\n",
        );
    }

    // A trailing same-line comment travels with its import to the new position.
    #[test]
    fn trailing_comment_travels_with_its_import() {
        assert_sorts(
            "import std::c; // the c note\nimport std::a;\n",
            "import std::a;\nimport std::c; // the c note\n",
        );
    }

    // Formatting an already-canonical run changes nothing (no spurious churn) —
    // the property the whole corpus fallout depends on.
    #[test]
    fn already_canonical_run_is_a_fixed_point() {
        let canonical = "import std::a;\nimport std::b;\nuse dep::x;\n\nfun main() {}\n";
        assert_eq!(format(canonical), canonical);
    }

    // The safety net forgives import-run order (and brace-set order) — on BOTH
    // sides — so the printer's reorder passes. This is what makes the reprint
    // land instead of bailing.
    #[test]
    fn normalize_forgives_import_run_and_branch_order() {
        assert_eq!(
            normalize(raw_tokens("import std::b;\nimport std::a;\n")),
            normalize(raw_tokens("import std::a;\nimport std::b;\n")),
            "normalize must canonicalize top-level import-run order"
        );
        assert_eq!(
            normalize(raw_tokens("import std::x::{ b, a };\n")),
            normalize(raw_tokens("import std::x::{ a, b };\n")),
            "normalize must canonicalize brace-set order"
        );
    }

    // ...but nothing else. Swapping two top-level functions stays a detectable
    // difference — the net did not go order-insensitive beyond import runs, so
    // it still catches a genuine reprint reordering bug.
    #[test]
    fn net_still_catches_a_non_import_reordering() {
        assert_ne!(
            normalize(raw_tokens("fun a() {}\nfun b() {}\n")),
            normalize(raw_tokens("fun b() {}\nfun a() {}\n")),
            "the net went order-insensitive beyond import runs"
        );
    }

    // A block-scoped import run (brace depth ≥ 1) is likewise NOT forgiven by
    // the net: the two orders stay distinct, so the net still polices the
    // placements the printer deliberately never reorders.
    #[test]
    fn net_does_not_forgive_block_scoped_import_order() {
        assert_ne!(
            normalize(raw_tokens("fun f() {\nuse b::y;\nuse a::x;\n}\n")),
            normalize(raw_tokens("fun f() {\nuse a::x;\nuse b::y;\n}\n")),
            "normalize must not reorder block-scoped imports"
        );
    }

    // --- E142: `as` aliases ride the sort ------------------------------------

    // An alias is part of the statement the run orders, and part of the member
    // a brace set orders: both survive the reprint verbatim, in the position
    // the path (not the alias) puts them in.
    #[test]
    fn an_aliased_import_sorts_by_its_path_and_keeps_its_alias() {
        assert_sorts(
            "import pkg::z::thing as t;\nimport std::io::print as say;\n\
             import std::json::Json as Doc;\n",
            "import std::io::print as say;\nimport std::json::Json as Doc;\n\
             import pkg::z::thing as t;\n",
        );
    }

    #[test]
    fn an_aliased_brace_member_sorts_and_keeps_its_alias() {
        assert_sorts(
            "import std::option::Option::{ Some, self as Maybe, None };\n",
            "import std::option::Option::{ self as Maybe, None, Some };\n",
        );
    }

    // A one-member set still collapses to its unbraced spelling with the alias
    // attached — `a::{ b as c }` IS `a::b as c` — and the net reduces both to
    // the same tokens, which is what lets the reprint through.
    #[test]
    fn a_one_member_aliased_set_collapses_and_the_net_agrees() {
        assert_sorts(
            "import std::json::{ Json as Doc };\n",
            "import std::json::Json as Doc;\n",
        );
        assert_eq!(
            normalize(raw_tokens("import std::json::{ Json as Doc };\n")),
            normalize(raw_tokens("import std::json::Json as Doc;\n")),
            "the net must see the braced and collapsed spellings as one",
        );
    }

    // --- E145: a redundant alias collapses -----------------------------------

    // `import a::b as b;` binds exactly what `import a::b;` binds — the alias
    // renames a name to itself — so the plain import is the canonical spelling
    // and the `as` is dropped. The net reduces both to the same tokens, which
    // is what lets the reprint through.
    #[test]
    fn a_redundant_alias_collapses() {
        assert_sorts(
            "import std::json::Json as Json;\n",
            "import std::json::Json;\n",
        );
        assert_sorts("use pkg::app::state as state;\n", "use pkg::app::state;\n");
        // Inside a brace set, and beside a member that keeps its own alias.
        assert_sorts(
            "import std::json::{ Json as Json, Value as V };\n",
            "import std::json::{ Json, Value as V };\n",
        );
        assert_eq!(
            normalize(raw_tokens("import std::json::Json as Json;\n")),
            normalize(raw_tokens("import std::json::Json;\n")),
            "the net must see the aliased and plain spellings as one",
        );
    }

    // An alias that renames to a DIFFERENT name binds a name the module does
    // not otherwise have. It is a program, not a spelling, and is untouched —
    // including one that differs only in case.
    #[test]
    fn a_real_alias_is_untouched() {
        assert_sorts(
            "import std::json::Json as Doc;\n",
            "import std::json::Json as Doc;\n",
        );
        assert_sorts(
            "import std::json::Json as json;\n",
            "import std::json::Json as json;\n",
        );
        assert_ne!(
            normalize(raw_tokens("import std::json::Json as Doc;\n")),
            normalize(raw_tokens("import std::json::Json;\n")),
            "a real alias is part of what the net compares",
        );
    }

    // A BLOCK-SCOPED import is left as written in every other respect (its
    // brace set is not even sorted — a deliberate placement), but a redundant
    // alias is not a placement, and the net's pass reaches every depth, so the
    // collapse holds there too rather than falling the whole file back.
    #[test]
    fn a_redundant_alias_collapses_inside_a_block() {
        assert_sorts(
            "fun demo() {\n\timport std::json::Json as Json;\n\tJson::parse(\"1\");\n}\n",
            "fun demo() {\n\timport std::json::Json;\n\tJson::parse(\"1\");\n}\n",
        );
        assert_sorts(
            "fun demo() {\n\timport std::json::Json as Doc;\n\tDoc::parse(\"1\");\n}\n",
            "fun demo() {\n\timport std::json::Json as Doc;\n\tDoc::parse(\"1\");\n}\n",
        );
    }

    // The net is not blind to the alias itself: two imports differing only by
    // the name they bind are different programs and must stay distinct.
    #[test]
    fn net_does_not_forgive_a_changed_alias() {
        assert_ne!(
            normalize(raw_tokens("import a::b as c;\n")),
            normalize(raw_tokens("import a::b as d;\n")),
            "an alias is part of what the net compares"
        );
        assert_ne!(
            normalize(raw_tokens("import a::b as c;\n")),
            normalize(raw_tokens("import a::b;\n")),
            "dropping an alias is a token drift, not a canonicalization"
        );
    }
}

#[cfg(test)]
mod export_marker_placement {
    //! E181: the bare `export *;` marker has a canonical PLACE — the slot just
    //! below the file's leading import run, with a paragraph gap on both sides
    //! — and `vilan fmt` puts it there. B318 S1 introduced the marker and the
    //! printer left it wherever it was written (before the imports, mid-file,
    //! glued to the next item — all four placements survived a reprint
    //! unchanged on 9b22ec36), because statements print in source order and
    //! only imports sort within their run. S6's estate sweep is about to write
    //! hundreds of markers, so the rule lands first.
    use super::{format, normalize};
    use crate::lexing::tokenize;
    use crate::token::Token;

    /// The reprint puts the marker in its slot, is idempotent, and did not
    /// silently bail — a bail returns the input verbatim, so the appended blank
    /// lines would survive instead of being canonicalized away.
    fn assert_places(source: &str, expected: &str) {
        assert_eq!(format(source), expected, "the marker is not in its slot");
        assert_eq!(format(expected), expected, "not idempotent");
        assert_eq!(
            format(&format!("{source}\n\n")),
            expected,
            "silently bailed on {source:?}"
        );
    }

    fn raw_tokens(text: &str) -> Vec<Token<'_>> {
        let (tokens, errors) = tokenize(text);
        assert!(errors.is_empty(), "did not lex cleanly: {text:?}");
        tokens.into_iter().map(|(token, _)| token).collect()
    }

    // Written ABOVE the imports — the shape the six benchmark modules carry —
    // the marker moves below them. The imports are the file's leading run
    // either way: the slot is measured with the marker lifted out.
    #[test]
    fn a_marker_above_the_imports_moves_below_them() {
        assert_places(
            "export *;\n\nimport std::io::print;\nimport pkg::a;\n\nfun main() {}\n",
            "import std::io::print;\nimport pkg::a;\n\nexport *;\n\nfun main() {}\n",
        );
    }

    // Written MID-FILE, the marker comes back up to the slot — and the comment
    // written directly above it travels with it, because that comment is about
    // the marker and about nothing the marker left behind.
    #[test]
    fn a_marker_written_mid_file_comes_back_up_with_its_comment() {
        assert_places(
            "import std::io::print;\n\nfun main() {}\n\n// every item is surface\nexport *;\n",
            "import std::io::print;\n\n// every item is surface\nexport *;\n\nfun main() {}\n",
        );
    }

    // GLUED to the statements on either side, the marker earns its paragraph
    // gaps: the slot is a place AND a shape, and a marker already at the right
    // index is still printed with the gaps.
    #[test]
    fn a_glued_marker_earns_its_paragraph_gaps() {
        assert_places(
            "import std::io::print;\nexport *;\nfun main() {}\n",
            "import std::io::print;\n\nexport *;\n\nfun main() {}\n",
        );
    }

    // A file's `[platform(..)] mod self;` is its first statement (B415), so
    // the marker's slot is below it — and below the import run after it. The
    // slot used to count from 0, put `export *;` ABOVE `mod self;`, and the
    // reprint no longer parsed: every fenced module carrying the marker was
    // declined (layout-46's find, on std's F28 move).
    #[test]
    fn a_file_platform_declaration_stays_first_above_the_marker() {
        assert_places(
            "[platform(\"browser\")] mod self;\n\nexport *;\n\nfun f() {}\n",
            "[platform(\"browser\")] mod self;\n\nexport *;\n\nfun f() {}\n",
        );
        assert_places(
            "[platform(\"browser\")] mod self;\n\nexport *;\n\nimport std::io::print;\n\nfun f() {}\n",
            "[platform(\"browser\")] mod self;\n\nimport std::io::print;\n\nexport *;\n\nfun f() {}\n",
        );
        assert_places(
            "// what this module is\n\n[platform(\"@process\")] mod self;\n\nfun f() {}\n\nexport *;\n",
            "// what this module is\n\n[platform(\"@process\")] mod self;\n\nexport *;\n\nfun f() {}\n",
        );
    }

    // With no imports the marker leads the file — after the MODULE comment,
    // which is the block a blank line separates from the first item, and above
    // a doc comment written against that item, which is not.
    #[test]
    fn with_no_imports_the_marker_follows_the_module_comment() {
        assert_places(
            "// what this module is\n\n/// what main does\nfun main() {}\n\nexport *;\n",
            "// what this module is\n\nexport *;\n\n/// what main does\nfun main() {}\n",
        );
    }

    // The block is not the sort RUN. `import_run_end` stops at a standalone
    // comment (imports may not reorder across one), and inheriting that break
    // here moved a correctly-placed marker UP into the middle of the import
    // list — kolt's `views.vl`, whose second import carries a `// FIXME:` line
    // above it and whose marker sits correctly below all thirty. Measured on
    // the copy: `vilan fmt --check` flagged exactly that one file, and this is
    // the pin that keeps it flagging nothing.
    #[test]
    fn a_comment_inside_the_import_block_does_not_end_it() {
        let source = "import std::io::print;\n\
                      // why the next one is here\n\
                      import pkg::a;\n\n\
                      export *;\n\n\
                      fun main() {}\n";
        assert_eq!(format(source), source, "the marker is already in its slot");
        // And a marker written ABOVE that same block still lands below all of
        // it, not between the comment and the import under it.
        assert_places(
            "export *;\nimport std::io::print;\n\
             // why the next one is here\n\
             import pkg::a;\n\nfun main() {}\n",
            "import std::io::print;\n\
             // why the next one is here\n\
             import pkg::a;\n\nexport *;\n\nfun main() {}\n",
        );
    }

    // A file already in the canonical shape reprints byte-identically.
    #[test]
    fn a_file_already_in_the_shape_is_unchanged() {
        let source = "// the module\n\nimport std::io::print;\n\nexport *;\n\nfun main() {}\n";
        assert_eq!(format(source), source);
    }

    // A file whose only statement is the marker has nowhere to move it to.
    #[test]
    fn a_file_that_is_only_the_marker_is_unchanged() {
        assert_eq!(format("export *;\n"), "export *;\n");
    }

    // A SECOND marker is the analyzer's business — the formatter never hides a
    // diagnosis by tidying the evidence — so it is left exactly where it was
    // written and only the first one moves.
    #[test]
    fn a_duplicate_marker_is_left_where_it_was_written() {
        assert_places(
            "import std::io::print;\nfun a() {}\nexport *;\nfun b() {}\nexport *;\n",
            "import std::io::print;\n\nexport *;\n\nfun a() {}\n\nfun b() {}\nexport *;\n",
        );
    }

    // Only the BARE marker moves. `export import` is a re-export and sorts
    // inside the import run like any other statement; `export item` and
    // `export(in PATH) item` are declarations and hold their place.
    #[test]
    fn the_export_declarations_stay_where_they_are() {
        assert_places(
            "export import std::io::print;\nexport fun surface() {}\n\n\
             export(in pkg) fun narrowed() {}\n\nfun local() {}\n\nexport *;\n",
            "export import std::io::print;\n\nexport *;\n\nexport fun surface() {}\n\n\
             export(in pkg) fun narrowed() {}\n\nfun local() {}\n",
        );
    }

    // The safety net accepts the move (the marker is hoisted to one canonical
    // token position on both streams) and still refuses a marker being LOST or
    // gained — which is the whole reason the normalization relocates the tokens
    // rather than dropping them.
    #[test]
    fn the_net_forgives_the_move_and_not_a_lost_marker() {
        assert_eq!(
            normalize(raw_tokens("export *;\nimport a::b;\n")),
            normalize(raw_tokens("import a::b;\n\nexport *;\n")),
            "the relocation is what the net is being asked to forgive"
        );
        assert_ne!(
            normalize(raw_tokens("import a::b;\n\nexport *;\n")),
            normalize(raw_tokens("import a::b;\n")),
            "a dropped marker is a token drift, not a canonicalization"
        );
        assert_ne!(
            normalize(raw_tokens("import a::b;\n\nexport *;\n")),
            normalize(raw_tokens("import a::b;\n\nexport *;\nexport *;\n")),
            "the marker COUNT still travels"
        );
    }
}

#[cfg(test)]
mod organize {
    //! `organize_import_runs` backs the LSP "Organize Imports" action: it sorts
    //! top-level import runs into the same canonical order `vilan fmt` produces
    //! and prunes the leaves an analyzer reports unused. Here the analyzer's role
    //! is faked by a name list — `keep` rejects any leaf whose terminal name is
    //! in `dead` — so these pin the sort/prune/edit mechanics in isolation; the
    //! LSP pins cover the real (usage-driven, macro-aware) predicate.
    use super::organize_import_runs;
    use crate::span::Span;

    /// Applies the organizer's edits to `source`, treating every leaf named in
    /// `dead` as unused. Edits apply back-to-front so earlier offsets stay valid.
    pub(super) fn organize(source: &str, dead: &[&str]) -> String {
        organize_rescuing(source, dead, &[])
    }

    /// [`organize`] with E168's second predicate wired: a statement every one of
    /// whose leaves is dead, and whose MODULE segment is named in `rescued`, is
    /// rewritten to `import <module>;` instead of being deleted.
    pub(super) fn organize_rescuing(source: &str, dead: &[&str], rescued: &[&str]) -> String {
        let keep = |span: Span| !dead.contains(&&source[span.into_range()]);
        let keep_module = |span: Span| match rescued.contains(&&source[span.into_range()]) {
            true => super::ModuleRescue::Module,
            false => super::ModuleRescue::No,
        };
        let mut edits =
            organize_import_runs(source, &keep, &keep_module).expect("source parses cleanly");
        edits.sort_by_key(|edit| std::cmp::Reverse(edit.span.into_range().start));
        let mut result = source.to_string();
        for edit in edits {
            result.replace_range(edit.span.into_range(), &edit.replacement);
        }
        result
    }

    /// [`organize`] with E168's rescue answering B318's SELECTOR form: a
    /// statement every one of whose leaves is dead, and whose MODULE segment is
    /// named in `selected`, is rewritten to
    /// `import <module>::{ (impl <subject>) };`.
    pub(super) fn organize_selecting(
        source: &str,
        dead: &[&str],
        selected: &[(&str, &str)],
    ) -> String {
        let keep = |span: Span| !dead.contains(&&source[span.into_range()]);
        let keep_module = |span: Span| match selected
            .iter()
            .find(|(module, _)| *module == &source[span.into_range()])
        {
            Some((_, subject)) => super::ModuleRescue::Selector((*subject).to_string()),
            None => super::ModuleRescue::No,
        };
        let mut edits =
            organize_import_runs(source, &keep, &keep_module).expect("source parses cleanly");
        edits.sort_by_key(|edit| std::cmp::Reverse(edit.span.into_range().start));
        let mut result = source.to_string();
        for edit in edits {
            result.replace_range(edit.span.into_range(), &edit.replacement);
        }
        result
    }

    /// The organizer offers no edit at all (already organized / nothing to prune).
    fn assert_no_edit(source: &str, dead: &[&str]) {
        let keep = |span: Span| !dead.contains(&&source[span.into_range()]);
        let edits = organize_import_runs(source, &keep, &|_| super::ModuleRescue::No)
            .expect("source parses cleanly");
        assert!(
            edits.is_empty(),
            "expected no edit, got {} edit(s)",
            edits.len()
        );
    }

    // E168: a statement whose every leaf is dead but whose MODULE is still
    // wanted is REWRITTEN, not deleted — `import pkg::a::b;` becomes
    // `import pkg::a;`, rendered through the canonical printer and sorted into
    // place like any other surviving statement. The `impl`s in `a.vl` travel
    // with any import that reaches the module, so deleting the statement is what
    // broke the build; the leaf `b` is unused either way.
    #[test]
    fn an_emptied_statement_whose_module_is_wanted_is_rewritten() {
        assert_eq!(
            organize_rescuing("import pkg::a::b;\n", &["b"], &["a"]),
            "import pkg::a;\n",
        );
    }

    // B318 S3 re-points E168's rewrite: when everything the file gets from the
    // module is one subject's `impl` blocks, the rescue is the SELECTOR — the
    // precise statement of what the file actually needs — and not the whole
    // module. `visibility.md` §7.2, and E168's own item ("re-pointed at B318's
    // selectors later").
    #[test]
    fn an_emptied_statement_rescued_by_one_subject_becomes_a_selector() {
        assert_eq!(
            organize_selecting("import pkg::a::b;\n", &["b"], &[("a", "Style")]),
            "import pkg::a::(impl Style);\n",
        );
        // A brace set's common prefix is the path before it, so a set whose
        // members all died rewrites the same way.
        assert_eq!(
            organize_selecting("import pkg::a::{ b, c };\n", &["b", "c"], &[("a", "Style")]),
            "import pkg::a::(impl Style);\n",
        );
    }

    // A selector is a TERMINAL the organizer prunes: `keep` is asked at its own
    // `(impl …)` span, so a selector whose implementation the file does not use
    // goes, and one it does use stays — beside a name in the same set, which
    // prunes on its own answer.
    #[test]
    fn an_unused_selector_prunes_and_a_used_one_survives() {
        assert_eq!(
            organize(
                "import pkg::a::{ Thing, (impl Thing) };\n",
                &["(impl Thing)"],
            ),
            "import pkg::a::Thing;\n",
        );
        assert_eq!(
            organize("import pkg::a::{ Thing, (impl Thing) };\n", &["Thing"]),
            "import pkg::a::(impl Thing);\n",
        );
        // Every element dead: the statement goes, and the module rescue is a
        // second question it was not offered here.
        assert_eq!(
            organize(
                "import pkg::a::{ Thing, (impl Thing) };\n",
                &["Thing", "(impl Thing)"],
            ),
            "",
        );
    }

    // fmt/organize agreement, extended to the new elements: what the organizer
    // renders for a run carrying a selector and an `only` is byte-for-byte what
    // `vilan fmt` renders for it, which is the property `organize_run` depends
    // on and the one `formatter.rs:1414` says must never break.
    #[test]
    fn organize_and_fmt_agree_on_selectors_and_only() {
        let source =
            "import pkg::z::y only;\nimport pkg::a::{ (impl Zebra), Thing, (impl Alpha) };\n";
        assert_eq!(
            super::organize::organize(source, &[]),
            super::format(source)
        );
        assert_eq!(
            super::organize::organize(source, &[]),
            "import pkg::a::{ Thing, (impl Alpha), (impl Zebra) };\nimport pkg::z::y only;\n",
        );
    }

    // The rewrite fires only when NOTHING survives: a brace set with a live
    // member prunes to that member, exactly as before, and never widens back to
    // the module.
    #[test]
    fn a_partly_live_brace_set_prunes_rather_than_widening_to_the_module() {
        assert_eq!(
            organize_rescuing("import pkg::a::{ b, c };\n", &["b"], &["a"]),
            "import pkg::a::c;\n",
        );
    }

    // A module nobody wants still deletes — the rescue is a second question,
    // not a second chance.
    #[test]
    fn an_emptied_statement_whose_module_is_unwanted_is_deleted() {
        assert_eq!(organize_rescuing("import pkg::a::b;\n", &["b"], &[]), "");
    }

    // The truncation refuses to leave an ORIGIN: `import pkg::a;` reaches into
    // `pkg`, which is not a module whose file declares anything, so a dead leaf
    // there deletes rather than becoming `import pkg;`.
    #[test]
    fn an_emptied_statement_one_segment_deep_is_never_rewritten_to_its_origin() {
        assert_eq!(organize_rescuing("import pkg::a;\n", &["a"], &["pkg"]), "");
    }

    // A brace set's common prefix IS the path before it, so a set whose members
    // all died rewrites to that prefix.
    #[test]
    fn an_emptied_brace_set_rewrites_to_its_common_prefix() {
        assert_eq!(
            organize_rescuing("import pkg::a::{ b, c };\n", &["b", "c"], &["a"]),
            "import pkg::a;\n",
        );
    }

    // A `use` is NOT rewritten. It binds a name out of a namespace into this
    // scope; a namespace with no name taken out of it binds nothing, so there
    // is no module-only spelling to fall back to.
    #[test]
    fn an_emptied_use_is_deleted_rather_than_widened() {
        assert_eq!(organize_rescuing("use pkg::a::b;\n", &["b"], &["a"]), "");
    }

    // Sort-only (nothing dead): a shuffled run reorders exactly as `vilan fmt`.
    #[test]
    fn sort_only_reorders_a_run() {
        assert_eq!(
            organize("import std::z;\nimport std::a;\n", &[]),
            "import std::a;\nimport std::z;\n",
        );
    }

    // A whole import with no live leaf is dropped; the survivor stays.
    #[test]
    fn a_dead_import_is_pruned() {
        assert_eq!(
            organize("import std::used;\nimport std::dead;\n", &["dead"]),
            "import std::used;\n",
        );
    }

    // A dead brace-set branch shrinks the set — down to the unbraced spelling
    // when one member remains (`{ alpha, beta }` → `alpha`, kolt.local 005); the
    // whole import survives because a live branch remains.
    #[test]
    fn a_dead_branch_shrinks_its_set() {
        assert_eq!(
            organize("import std::x::{ alpha, beta };\n", &["beta"]),
            "import std::x::alpha;\n",
        );
        // The middle of three goes, leaving the two live ones in canonical order.
        assert_eq!(
            organize("import std::x::{ a, b, c };\n", &["b"]),
            "import std::x::{ a, c };\n",
        );
    }

    // A whole import prunes only when EVERY branch is dead.
    #[test]
    fn an_import_dies_only_when_all_branches_do() {
        assert_eq!(
            organize("import std::x::{ a, b };\nfun main() {}\n", &["a", "b"]),
            "fun main() {}\n",
        );
    }

    // A re-export is surface, not usage — never pruned, even when its name is
    // reported unused. (It still participates in sorting.)
    #[test]
    fn a_reexport_is_never_pruned() {
        assert_no_edit("export import std::api;\n", &["api"]);
        // And a dead plain import next to a same-named re-export: the re-export
        // stays, the plain import goes.
        assert_eq!(
            organize(
                "export import std::api;\nimport std::dead;\n",
                &["api", "dead"],
            ),
            "export import std::api;\n",
        );
    }

    // A trailing same-line comment travels with its surviving import when the run
    // is reordered.
    #[test]
    fn a_trailing_comment_travels_when_sorting() {
        assert_eq!(
            organize("import std::z; // note z\nimport std::a;\n", &[]),
            "import std::a;\nimport std::z; // note z\n",
        );
    }

    // An already-canonical run with nothing dead offers no edit (the no-op the
    // action relies on to stay quiet).
    #[test]
    fn already_organized_offers_no_edit() {
        assert_no_edit(
            "import std::a;\nimport std::b;\nuse dep::x;\n\nfun main() {}\n",
            &[],
        );
    }

    // Block-scoped imports live in a block body, never the top-level list, so the
    // organizer leaves them entirely alone — order AND unused leaves both.
    #[test]
    fn block_scoped_imports_are_left_alone() {
        assert_no_edit(
            "fun f() {\n\tuse zeta::last;\n\tuse alpha::first;\n\tfirst();\n}\n",
            &["last"],
        );
    }

    // A whole run pruned away is deleted, taking its line break so no blank line
    // is left behind.
    #[test]
    fn a_fully_dead_run_is_deleted() {
        assert_eq!(
            organize("import std::dead;\nfun main() {}\n", &["dead"]),
            "fun main() {}\n",
        );
    }

    // E186: a run that WAS a whole paragraph takes its separator with it.
    //
    // kolt's generated `lucide/lib.vl` is the exhibit: a header comment, a
    // blank, two prelude-redundant imports, a blank, `export *;`. Deleting the
    // run and one line ending left the blank BELOW it standing beside the blank
    // above, so organizing printed two blank lines before the `export`. A
    // generated file is exactly where that matters — `vilan fmt` is kept off it
    // by `[package] generated`, so nothing repairs it afterwards.
    #[test]
    fn a_fully_dead_paragraph_takes_its_separator_with_it() {
        assert_eq!(
            organize(
                "// header\n\nimport std::dead;\n\nexport *;\n\nfun main() {}\n",
                &["dead"],
            ),
            "// header\n\nexport *;\n\nfun main() {}\n",
        );
    }

    // …and at the START of the file, where "the line above" is no line at all:
    // the run opens the file, so the blank below it is its own separator and a
    // deleted run must not leave the file starting on a blank line.
    #[test]
    fn a_fully_dead_opening_paragraph_leaves_no_leading_blank() {
        assert_eq!(
            organize("import std::dead;\n\nfun main() {}\n", &["dead"]),
            "fun main() {}\n",
        );
    }

    // The boundary the rule turns on: a run that was the TAIL of a paragraph
    // keeps the separator, because that blank separates the paragraph it
    // belonged to from the next one — not the run from anything.
    #[test]
    fn a_fully_dead_run_under_a_comment_keeps_the_paragraph_separator() {
        assert_eq!(
            organize("// header\nimport std::dead;\n\nfun main() {}\n", &["dead"]),
            "// header\n\nfun main() {}\n",
        );
    }

    // A run with no blank under it is unchanged by E186 — there is no separator
    // to take, and the line below must not be eaten.
    #[test]
    fn a_fully_dead_paragraph_with_no_blank_below_eats_nothing_extra() {
        assert_eq!(
            organize("// header\n\nimport std::dead;\nfun main() {}\n", &["dead"]),
            "// header\n\nfun main() {}\n",
        );
    }

    // CRLF: the separator is a whole `\r\n` too, or a stray CR stands as an
    // empty line exactly as it did before the line-break fix below.
    #[test]
    fn a_fully_dead_crlf_paragraph_takes_its_whole_separator() {
        let organized = organize(
            &crlf("// header\n\nimport std::dead;\n\nfun main() {}\n"),
            &["dead"],
        );
        assert_eq!(organized, crlf("// header\n\nfun main() {}\n"));
    }

    // Sort and prune compose: the run reorders and the dead leaf disappears in one
    // edit — and the surviving one-member set renders unbraced.
    #[test]
    fn sort_and_prune_compose() {
        assert_eq!(
            organize(
                "import std::z;\nimport std::a::{ keep, drop };\n",
                &["drop"],
            ),
            "import std::a::keep;\nimport std::z;\n",
        );
    }

    // --- CRLF buffers (windows-support.md §2) --------------------------------
    //
    // The organizer works on the buffer AS WRITTEN — its edits are spans into the
    // client's text, so unlike `format` it must never normalize its input. That
    // makes the two byte-level line-break checks its own responsibility.

    /// The CRLF twin of a buffer.
    fn crlf(source: &str) -> String {
        source.replace('\n', "\r\n")
    }

    // The permanent-dirty case: an already-organized CRLF run must offer NO edit.
    // Comparing the canonical (`\n`-joined) text against the raw slice never
    // matched, so the action was offered forever — and `codeActionsOnSave`
    // rewrote the run to LF on every single save.
    #[test]
    fn an_already_organized_crlf_run_offers_no_edit() {
        assert_no_edit(
            &crlf("import std::a;\nimport std::z;\n\nfun main() {}\n"),
            &[],
        );
    }

    // A CRLF run that really is out of order still reorders — the EOL-insensitive
    // comparison must not swallow a genuine edit.
    #[test]
    fn an_unsorted_crlf_run_still_reorders() {
        assert_eq!(
            organize(&crlf("import std::z;\nimport std::a;\n"), &[]),
            "import std::a;\nimport std::z;\r\n",
        );
    }

    // Deleting a fully-dead run takes the whole `\r\n`, not just the `\n` —
    // otherwise a stray `\r` is left behind as an empty line.
    #[test]
    fn a_fully_dead_crlf_run_is_deleted_with_its_whole_line_break() {
        let organized = organize(&crlf("import std::dead;\nfun main() {}\n"), &["dead"]);
        assert_eq!(organized, "fun main() {}\r\n");
        assert!(
            !organized.starts_with('\r'),
            "a stray CR is left behind: {organized:?}"
        );
    }
}

#[cfg(test)]
mod insert {
    //! `insert_import` backs the LSP's add-import quickfix and its auto-import
    //! completion edit (E54): given a module path and a leaf name, the edit
    //! that adds `import <path>::<leaf>;` to the file — extending an existing
    //! import that already reaches the module, or inserting a new, sorted
    //! line when none does.
    use super::{ParsedSource, buffer_parse_count, insert_import};

    /// Applies `insert_import`'s edit to `source`, or `None` when it offers
    /// none (the leaf is already imported).
    fn apply(source: &str, module_path: &[&str], leaf: &str) -> Option<String> {
        let edit = insert_import(source, module_path, leaf)?;
        let mut result = source.to_string();
        result.replace_range(edit.span.into_range(), &edit.replacement);
        Some(result)
    }

    // E181: a NEW leading import goes ABOVE the `export *;` marker, never
    // below it — the marker's slot is the line under the import run, so an
    // import inserted under it would be the one statement the next `vilan fmt`
    // had to step over. The file whose only header line is the marker is the
    // shape that says so: there is no run to insert into, and the fresh
    // statement takes the first line.
    #[test]
    fn a_fresh_import_lands_above_the_export_marker() {
        assert_eq!(
            apply("export *;\n\nfun main() {}\n", &["std", "json"], "Json").as_deref(),
            Some("import std::json::Json;\nexport *;\n\nfun main() {}\n"),
        );
        // And with a run already there, the new statement sorts into the run,
        // which is itself above the marker.
        assert_eq!(
            apply(
                "import std::io::print;\n\nexport *;\n\nfun main() {}\n",
                &["std", "json"],
                "Json",
            )
            .as_deref(),
            Some("import std::io::print;\nimport std::json::Json;\n\nexport *;\n\nfun main() {}\n"),
        );
    }

    // E83: auto-import completion probes MANY leaves against ONE buffer, so
    // `insert_import` gained a parsed-input twin. The twin must answer
    // byte-identically to the string entry across the edit shapes — extend a
    // set, extend the surface import, a fresh sorted statement, already
    // imported — while paying the whole-buffer parse once, not once per
    // probe (the string entry pays it per call, which is the cost §9 measured).
    #[test]
    fn a_parsed_source_answers_every_probe_identically_from_one_parse() {
        let source =
            "import std::json::{ Alpha, Zeta };\nimport std::io::print;\n\nfun main() {}\n";
        let probes: [(&[&str], &str); 4] = [
            (&["std", "json"], "Mid"),   // inserts into the brace set
            (&["std"], "read"),          // extends the surface import
            (&["std", "math"], "sqrt"),  // a fresh, sorted statement
            (&["std", "json"], "Alpha"), // already imported: no edit
        ];
        let parses_before = buffer_parse_count();
        let parsed = ParsedSource::parse(source).expect("the fixture parses cleanly");
        for (module_path, leaf) in probes {
            let from_parsed = parsed.insert_import(module_path, leaf);
            let from_string = insert_import(source, module_path, leaf);
            assert_eq!(
                from_parsed
                    .as_ref()
                    .map(|edit| (edit.span.into_range(), &edit.replacement)),
                from_string
                    .as_ref()
                    .map(|edit| (edit.span.into_range(), &edit.replacement)),
                "the parsed and string entries must answer identically for {module_path:?}::{leaf}"
            );
        }
        // One parse for `ParsedSource::parse`, one per string-entry call —
        // the parsed entry's probes never re-parse.
        assert_eq!(
            buffer_parse_count() - parses_before,
            1 + probes.len() as u64
        );
    }

    // The parsed entry keeps the string entry's safety rule: a buffer that
    // does not parse cleanly yields no handle at all, so no probe can offer
    // an edit into text the formatter does not understand.
    #[test]
    fn a_source_that_does_not_parse_cleanly_yields_no_parsed_source() {
        assert!(ParsedSource::parse("import std::json::{\n").is_none());
    }

    // --- Brace-set extension ---------------------------------------------------

    // E362: `import a::{  };` parses — a set's member list may be empty — and
    // such a set has no member span to insert beside. The probe used to
    // assert the opposite and panicked the whole analysis of a file holding
    // one (the language server computes this edit for every name it can offer
    // an import for). An empty set is left alone, like any set the probe
    // cannot extend from leaf spans alone: the new name gets its own line.
    #[test]
    fn an_empty_set_is_left_alone_and_the_leaf_gets_its_own_line() {
        // However the empty braces are spelled, the set is kept byte for byte
        // and the new statement sorts in above it.
        for empty in ["{  }", "{}", "{ }", "{\n}"] {
            let source = format!("import std::json::{empty};\n\nfun main() {{}}\n");
            assert_eq!(
                apply(&source, &["std", "json"], "Json"),
                Some(format!("import std::json::Json;\n{source}")),
                "the empty set spelled {empty:?}"
            );
        }
        // In the middle of a run, the new statement takes its sorted slot.
        assert_eq!(
            apply(
                "import std::io::print;\nimport std::json::{  };\nimport std::math::sqrt;\n",
                &["std", "json"],
                "Json",
            )
            .as_deref(),
            Some(concat!(
                "import std::io::print;\n",
                "import std::json::Json;\n",
                "import std::json::{  };\n",
                "import std::math::sqrt;\n",
            )),
        );
        // A root-level empty set reaches the empty module path, which is the
        // prefix of nothing a caller asks for; it is stepped over the same way.
        assert_eq!(
            apply("import {};\n", &["std", "json"], "Json").as_deref(),
            Some("import std::json::Json;\nimport {};\n"),
        );
        // An empty set NESTED in a set is a non-flat member of the outer one,
        // which was already left alone.
        assert_eq!(
            apply("import std::{ json::{}, io };\n", &["std"], "math").as_deref(),
            Some("import std::math;\nimport std::{ json::{}, io };\n"),
        );
    }

    // E362: the parsed entry is the one auto-import completion drives, once
    // per candidate; it answers an empty set the same way.
    #[test]
    fn a_parsed_source_steps_over_an_empty_set_too() {
        let source = "import std::json::{  };\n\nfun main() {}\n";
        let parsed = ParsedSource::parse(source).expect("an empty set parses cleanly");
        let edit = parsed
            .insert_import(&["std", "json"], "Json")
            .expect("an edit");
        assert_eq!(edit.span.into_range(), 0..0);
        assert_eq!(edit.replacement, "import std::json::Json;\n");
    }

    // A new leaf lands at its alphabetically-sorted position inside an
    // existing brace set — in the middle...
    #[test]
    fn a_new_leaf_inserts_into_the_middle_of_an_existing_set() {
        assert_eq!(
            apply(
                "import std::json::{ Alpha, Zeta };\n",
                &["std", "json"],
                "Mid"
            )
            .unwrap(),
            "import std::json::{ Alpha, Mid, Zeta };\n",
        );
    }

    // ...and at the end, when it sorts after every existing member.
    #[test]
    fn a_new_leaf_appends_to_the_end_of_an_existing_set() {
        assert_eq!(
            apply(
                "import std::json::{ Alpha, Mid };\n",
                &["std", "json"],
                "Zeta"
            )
            .unwrap(),
            "import std::json::{ Alpha, Mid, Zeta };\n",
        );
    }

    // A bare single leaf (no braces yet) becomes a two-member set, sorted —
    // from both directions.
    #[test]
    fn a_bare_leaf_becomes_a_sorted_two_member_set() {
        assert_eq!(
            apply("import std::json::Json;\n", &["std", "json"], "Apple").unwrap(),
            "import std::json::{ Apple, Json };\n",
        );
        assert_eq!(
            apply("import std::json::Json;\n", &["std", "json"], "Zebra").unwrap(),
            "import std::json::{ Json, Zebra };\n",
        );
    }

    // The one-segment (package-surface) form extends the same way — the
    // module path is just `["std"]`, not `["std", <module>]`. Spelled with a
    // stand-in surface: std's own package root publishes nothing since the
    // alias sweep (prelude.md §10.2), and this assertion is textual.
    #[test]
    fn a_surface_level_bare_leaf_becomes_a_set() {
        assert_eq!(
            apply("import shapes::alpha;\n", &["shapes"], "beta").unwrap(),
            "import shapes::{ alpha, beta };\n",
        );
    }

    // Extension finds a matching import ANYWHERE in the file, not only the
    // first one — and skips a RE-EXPORT of the same module entirely (adding a
    // plain leaf to someone's `export import` would silently publish it too),
    // reaching past it to the plain import that follows.
    #[test]
    fn extension_skips_a_reexport_and_reaches_the_plain_import_after_it() {
        assert_eq!(
            apply(
                "export import std::json::{ Decode };\nimport std::json::Json;\n",
                &["std", "json"],
                "Encode",
            )
            .unwrap(),
            "export import std::json::{ Decode };\nimport std::json::{ Encode, Json };\n",
        );
    }

    // Already imported (bare or in a set): no edit — there's nothing to add.
    #[test]
    fn an_already_imported_bare_leaf_yields_no_edit() {
        assert!(apply("import std::json::Json;\n", &["std", "json"], "Json").is_none());
    }

    #[test]
    fn an_already_imported_set_member_yields_no_edit() {
        assert!(
            apply(
                "import std::json::{ Alpha, Json };\n",
                &["std", "json"],
                "Json",
            )
            .is_none()
        );
    }

    // --- New sorted import line -------------------------------------------------

    // No existing import reaches the module: a new statement lands at its
    // sorted position inside the file's existing run — in the middle... (each
    // existing import is from a DIFFERENT module, `["std", "alpha"]` /
    // `["std", "zeta"]`, so neither is a candidate to extend — this is purely
    // the new-line path.)
    #[test]
    fn a_new_import_line_inserts_into_the_middle_of_the_run() {
        assert_eq!(
            apply(
                "import std::alpha::A;\nimport std::zeta::Z;\n",
                &["std", "middle"],
                "M",
            )
            .unwrap(),
            "import std::alpha::A;\nimport std::middle::M;\nimport std::zeta::Z;\n",
        );
    }

    // ...and appended after the run, when it sorts last.
    #[test]
    fn a_new_import_line_appends_after_the_run() {
        assert_eq!(
            apply(
                "import std::alpha::A;\nimport std::middle::M;\n",
                &["std", "zeta"],
                "Z",
            )
            .unwrap(),
            "import std::alpha::A;\nimport std::middle::M;\nimport std::zeta::Z;\n",
        );
    }

    // No import anywhere in the file: the new line becomes the file's first.
    #[test]
    fn a_new_import_becomes_the_files_first_line_when_there_is_no_run() {
        assert_eq!(
            apply("fun main() {}\n", &["std", "json"], "Json").unwrap(),
            "import std::json::Json;\nfun main() {}\n",
        );
    }

    // A `use` statement reaching the same names is not a `import` and is
    // never extended — a fresh `import` line is inserted instead, sorted
    // alongside it (kind sorts before `use` — `import_sort_key`).
    #[test]
    fn a_use_statement_is_never_extended() {
        assert_eq!(
            apply("use std::json::{ Decode };\n", &["std", "json"], "Json").unwrap(),
            "import std::json::Json;\nuse std::json::{ Decode };\n",
        );
    }

    /// `edits` applied to `source`, from the last to the first.
    fn applied(source: &str, mut edits: Vec<(crate::span::Span, String)>) -> String {
        edits.sort_by_key(|(span, _)| std::cmp::Reverse(span.start));
        let mut result = source.to_string();
        for (span, replacement) in edits {
            result.replace_range(span.into_range(), &replacement);
        }
        result
    }

    // B789, `mod self;` is a file's first statement (B415): a file whose only
    // header is it takes its first import BELOW it, a paragraph apart, where
    // `vilan fmt` keeps an import run. At offset 0 the file stopped parsing.
    #[test]
    fn a_first_import_lands_below_mod_self() {
        assert_eq!(
            apply("mod self;\n\nfun main() {}\n", &["std", "json"], "Json").as_deref(),
            Some("mod self;\n\nimport std::json::Json;\n\nfun main() {}\n"),
        );
        assert_eq!(
            apply(
                "[platform(\"browser\")] mod self;\n\nfun main() {}\n",
                &["std", "json"],
                "Json"
            )
            .as_deref(),
            Some("[platform(\"browser\")] mod self;\n\nimport std::json::Json;\n\nfun main() {}\n"),
        );
    }

    // B789: the code edits and the import edit stay separate while they are
    // apart — two edits, the import one narrowed to the import block — and
    // a path named twice, or already imported, is imported once.
    #[test]
    fn edits_with_imports_keeps_the_import_edit_apart_from_the_code() {
        let source = "import std::json::Decode;\n\nfun f(): auto {\n\t1\n}\n";
        let at = source.find("auto").unwrap();
        let edits = super::edits_with_imports(
            source,
            vec![(crate::span::Span::from(at..at + 4), "auto Json".to_string())],
            &["std::json::Json", "std::json::Json", "std::json::Decode"],
            super::FormatOptions::default(),
        )
        .expect("the file parses");
        assert_eq!(edits.len(), 2, "{edits:?}");
        assert_eq!(
            applied(source, edits),
            "import std::json::{ Decode, Json };\n\nfun f(): auto Json {\n\t1\n}\n"
        );
    }

    // B789: when the import changes reach across a code edit — an import
    // extended BELOW the code it serves, and a fresh line above — the whole
    // fix is one narrowed edit, so no two edits overlap.
    #[test]
    fn edits_with_imports_folds_into_one_edit_when_they_would_overlap() {
        let source =
            "import std::io::print;\n\nfun f(): auto {\n\t1\n}\n\nimport std::json::Decode;\n";
        let at = source.find("auto").unwrap();
        let edits = super::edits_with_imports(
            source,
            vec![(crate::span::Span::from(at..at + 4), "auto X".to_string())],
            &["std::iterator::ListIterator", "std::json::Json"],
            super::FormatOptions::default(),
        )
        .expect("the file parses");
        assert_eq!(edits.len(), 1, "{edits:?}");
        assert_eq!(
            applied(source, edits),
            "import std::io::print;\nimport std::iterator::ListIterator;\n\nfun f(): auto X {\n\t1\n}\n\n\
             import std::json::{ Decode, Json };\n"
        );
    }

    // B789: a text that does not parse takes no import, so the fix is
    // declined whole rather than written without it.
    #[test]
    fn edits_with_imports_declines_a_text_that_does_not_parse() {
        assert!(
            super::edits_with_imports(
                "fun f( {\n",
                vec![],
                &["std::json::Json"],
                super::FormatOptions::default(),
            )
            .is_none()
        );
    }
}

/// Canonical Vilan is LF with no BOM (windows-support.md §2 (b)): `vilan fmt`
/// converting a CRLF file is a correct reformat, not a bug — one canonical form,
/// exactly as with indentation. These pin that the conversion happens once, is
/// idempotent after, and does NOT trip the token-stream safety net (which would
/// silently leave the file untouched).
#[cfg(test)]
mod newlines {
    use super::format;

    /// The LF twin of `source`, i.e. what a CRLF file must format to.
    fn crlf(source: &str) -> String {
        source.replace('\n', "\r\n")
    }

    #[test]
    fn a_crlf_file_formats_to_its_lf_form_exactly_once() {
        let canonical = "fun main() {\n\tlet x = 1;\n}\n";
        let formatted = format(&crlf(canonical));
        assert_eq!(formatted, canonical);
        // Idempotent after: the second pass is a no-op, so a file converges
        // rather than oscillating between two "canonical" forms.
        assert_eq!(format(&formatted), canonical);
    }

    #[test]
    fn a_crlf_multi_line_string_does_not_bail_the_safety_net() {
        // The net compares the input's token stream against the reprint's. A
        // multi-line string's token carries its RAW body, so without normalizing
        // the input the two sides would disagree on `\r\n` vs `\n` and the
        // formatter would bail — leaving CRLF on disk forever. (The literal is
        // triple-quoted: a `"…"` no longer spans lines at all.)
        let canonical = "fun main() {\n\tlet text = \"\"\"\n\talpha\n\tbeta\n\t\"\"\";\n}\n";
        assert_eq!(format(&crlf(canonical)), canonical);
    }

    #[test]
    fn a_crlf_interpolated_string_reprints_without_carriage_returns() {
        // An i-string is recovered VERBATIM from source, so its slice is the
        // path a `\r` would ride into formatted output.
        let canonical = "fun main() {\n\tlet who = \"w\";\n\tlet t = i\"\"\"\n\thi {who}\n\tbye\n\t\"\"\";\n}\n";
        let formatted = format(&crlf(canonical));
        assert!(!formatted.contains('\r'), "{formatted:?}");
        assert_eq!(formatted, canonical);
    }

    #[test]
    fn a_line_break_in_a_single_quoted_string_bails_the_formatter() {
        // A now-illegal literal must never reach the printer: the reprint would
        // silently ADD the closing quote the author left off, rewriting the
        // program. `code_tokens` declines on any lexer error, so `format` takes
        // the ordinary bail path and returns the input's bytes untouched —
        // including its line endings, which is why the CRLF twin is checked too.
        for source in [
            "fun main() {\n\tlet text = \"alpha\nbeta\";\n}\n",
            "fun main() {\n\tlet text = i\"alpha\nbeta\";\n}\n",
        ] {
            assert_eq!(format(source), source, "{source:?}");
            let windows = crlf(source);
            assert_eq!(format(&windows), windows, "{source:?}");
        }
    }

    #[test]
    fn crlf_macro_arguments_reprint_without_carriage_returns() {
        // Macro arguments are syntax, reprinted verbatim from their spans — the
        // other verbatim path into the output.
        let canonical = "fun main() {\n\tmacro unroll(2, |i: i32| i\n\t\t+ 1);\n}\n";
        let formatted = format(&crlf(canonical));
        assert!(!formatted.contains('\r'), "{formatted:?}");
        // …and the CRLF file formats to exactly what its LF twin formats to,
        // which is also what proves the net did not silently bail.
        assert_eq!(formatted, format(canonical));
    }

    #[test]
    fn a_crlf_triple_quoted_string_reprints_without_carriage_returns() {
        // A triple-quoted body reprints verbatim (its whitespace is semantic),
        // so it is a third verbatim path; its VALUE already strips CR.
        let canonical = "fun main() {\n\tlet t = \"\"\"\n\ta\n\tb\n\t\"\"\";\n}\n";
        let formatted = format(&crlf(canonical));
        assert!(!formatted.contains('\r'), "{formatted:?}");
        assert_eq!(formatted, canonical);
    }

    #[test]
    fn a_crlf_interpolated_triple_quoted_string_reprints_without_carriage_returns() {
        // H7's literal joins the two verbatim paths above: it is recovered from
        // source like an i-string AND carries semantic inner whitespace like a
        // triple-quoted one.
        let canonical =
            "fun main() {\n\tlet w = \"w\";\n\tlet t = i\"\"\"\n\ta {w}\n\tb\n\t\"\"\";\n}\n";
        let formatted = format(&crlf(canonical));
        assert!(!formatted.contains('\r'), "{formatted:?}");
        assert_eq!(formatted, canonical);
    }

    #[test]
    fn a_leading_byte_order_mark_is_dropped_by_a_successful_format() {
        let canonical = "fun main() {}\n";
        assert_eq!(format(&format!("\u{feff}{canonical}")), canonical);
    }

    #[test]
    fn a_file_the_formatter_bails_on_keeps_its_original_bytes() {
        // A bail returns the input untouched — a file we do not fully
        // understand is not one to rewrite, not even its line endings.
        let broken = crlf("fun main( {\n");
        assert_eq!(format(&broken), broken);
    }
}

#[cfg(test)]
mod style_chain_order {
    //! kolt.local 006 — `vilan fmt` sorts the `.name(…)` links of a `style()`
    //! builder chain into Tailwind CSS's category order, with the condition
    //! combinators last in the axis order the selector nests them.
    //!
    //! The order is a ruling; the two rules that keep it SAFE are the design.
    //! A chain merges last-wins per property slot, so (a) a method the table
    //! does not know is a BARRIER that nothing crosses, and (b) methods whose
    //! slots are entangled share a FAMILY and never move relative to each
    //! other. Everything below either pins the ruling or pins one of those two
    //! rules. `crates/vilan-core/tests/style_table_sync.rs` holds the table to
    //! `vilan/std/src/web/style.vl`; `crates/vilan-cli/tests/style_chain_order.rs`
    //! proves the reorder leaves the emitted CSS byte-identical.
    use super::bailing_constructs::assert_construct;
    use super::{
        STYLE_BARRIER_METHODS, STYLE_CONDITION_METHODS, STYLE_PROPERTY_METHODS, css_item_rank,
        format, style_chain_permutation, style_link_rank,
    };

    // --- The ruling: Tailwind's category order -------------------------------

    /// One representative method per Tailwind category with a `Style` member,
    /// written in exactly reverse category order, sorts into the sequence
    /// itself: layout, flexbox/grid, spacing, sizing, typography, backgrounds,
    /// borders, effects, transitions/animation, transforms, interactivity.
    #[test]
    fn the_canonical_order_is_tailwinds_category_sequence() {
        assert_construct(
            "let s = const style().user_select(UserSelect::None).transform(\"scale(2)\")\
             .transition(\"all 1s\").opacity(0.5).border_none().background_size(\"cover\")\
             .white_space(WhiteSpace::Nowrap).max_height(space(1)).margin(space(1))\
             .gap(space(1)).display(Display::Flex);\n",
            "let s = const style()\n\
             \t.display(Display::Flex)\n\
             \t.gap(space(1))\n\
             \t.margin(space(1))\n\
             \t.max_height(space(1))\n\
             \t.white_space(WhiteSpace::Nowrap)\n\
             \t.background_size(\"cover\")\n\
             \t.border_none()\n\
             \t.opacity(0.5)\n\
             \t.transition(\"all 1s\")\n\
             \t.transform(\"scale(2)\")\n\
             \t.user_select(UserSelect::None);\n",
        );
    }

    /// Inside one category the order is Tailwind's own property sequence —
    /// `border-radius` before `border-width`, `background-color` before
    /// `background-image`.
    #[test]
    fn within_a_category_the_order_is_tailwinds_property_sequence() {
        assert_construct(
            "let s = const style().border_none().radius(space(1));\n",
            "let s = const style().radius(space(1)).border_none();\n",
        );
        assert_construct(
            "let s = const style().background_image(\"url(t.png)\").background(ink());\n",
            "let s = const style().background(ink()).background_image(\"url(t.png)\");\n",
        );
    }

    // --- Conditions last, in axis order --------------------------------------

    /// Every condition combinator sorts after every property method, however
    /// early it was written.
    #[test]
    fn conditions_sort_after_every_property_method() {
        assert_construct(
            "let s = const style().hover(style().color(ink())).padding(space(2));\n",
            "let s = const style().padding(space(2)).hover(style().color(ink()));\n",
        );
    }

    /// Among themselves the conditions follow the axis order the selector nests
    /// them in — media, the relation, attribute, pseudo — which is the order
    /// the combinators already require when they are NESTED (`style.vl`'s
    /// `render_rule`). Written here in exactly the reverse.
    #[test]
    fn conditions_sort_in_the_axis_order_the_selector_nests() {
        // The sorted chain is over the 100-column budget, so the canonical
        // form is also the split form — one link per line.
        assert_construct(
            "let s = const style().hover(a).attribute(\"data-open\", \"true\", b).within(\"data-theme\", \"dark\", c).md(d);\n",
            "let s = const style()\n\t.md(d)\n\t.within(\"data-theme\", \"dark\", c)\n\t.attribute(\"data-open\", \"true\", b)\n\t.hover(a);\n",
        );
    }

    /// The two CHILD relations share one axis, so `children` and `divide` keep
    /// their written order and never cross each other.
    ///
    /// The ancestor GUARD is a different axis from A95 S2 on, and sorts ahead of
    /// them — a guard is a PREFIX (`[data-theme="dark"] .sX`) and a child
    /// relation a SUFFIX (`.sX > *`), so the order the selector writes them in is
    /// the order the links take. It is safe for the rule every condition link
    /// follows: the two write different slots, so neither can override the
    /// other, and `crates/vilan-cli/tests/style_chain_order.rs` proves the
    /// emitted CSS is identical across the permutation.
    #[test]
    fn child_relations_keep_their_written_order_and_the_guard_leads_them() {
        assert_construct(
            "let s = const style().children(a).divide(b);\n",
            "let s = const style().children(a).divide(b);\n",
        );
        assert_construct(
            "let s = const style().divide(a).within(\"data-theme\", \"dark\", b);\n",
            "let s = const style().within(\"data-theme\", \"dark\", b).divide(a);\n",
        );
    }

    /// Two conditions on the SAME axis keep their written order, which is what
    /// lets `media`'s arbitrary min-width sit among `sm`/`md`/`lg`/`xl` without
    /// the formatter having to read its argument.
    #[test]
    fn two_conditions_on_one_axis_keep_their_written_order() {
        for chain in [
            "let s = const style().lg(a).sm(b);\n",
            "let s = const style().media(\"50rem\", a).sm(b);\n",
            "let s = const style().focus(a).hover(b);\n",
        ] {
            assert_construct(chain, chain);
        }
    }

    // --- The barrier rule ----------------------------------------------------

    /// The load-bearing rule. A user `impl Style` extension can write ANY slots
    /// — kolt's `paint_primary` writes colour AND background — and the
    /// formatter cannot know which, so moving a known method across it could
    /// silently change the rendered style. An unknown method therefore holds
    /// its position absolutely and nothing crosses it.
    #[test]
    fn an_unknown_method_is_a_barrier_nothing_crosses() {
        assert_construct(
            "let s = const style().color(ink()).paint_primary().padding(space(2));\n",
            "let s = const style().color(ink()).paint_primary().padding(space(2));\n",
        );
    }

    /// The barrier cuts the chain into runs, and each run sorts on its own —
    /// so the sort still does its work on both sides of a custom method.
    #[test]
    fn each_run_between_barriers_sorts_on_its_own() {
        assert_construct(
            "let s = const style().color(a).display(b).ghost().opacity(0.5).gap(c);\n",
            "let s = const style().display(b).color(a).ghost().gap(c).opacity(0.5);\n",
        );
    }

    /// Degrades gracefully: a chain of nothing but custom methods is left
    /// exactly as written.
    #[test]
    fn an_all_custom_chain_is_left_alone() {
        let chain = "let s = const style().paint_ink2().script_label().ghost();\n";
        assert_construct(chain, chain);
    }

    /// The std escape hatches are barriers for the same reason a user extension
    /// is: the slot they write is an ARGUMENT, not the method name, so the
    /// formatter cannot know it without evaluating the call. `border_none()` IS
    /// `raw("border", "none")`, and both live instances of the hazard the family
    /// rules fixed had `raw` on one side.
    #[test]
    fn an_escape_hatch_whose_slot_is_an_argument_is_a_barrier() {
        for hatch in [
            "raw(\"left\", \"30%\")",
            "with_length(\"gap\", space(1))",
            "with_color(\"color\", ink())",
        ] {
            let chain = format!("let s = const style().color(a).{hatch}.padding(b);\n");
            assert_construct(&chain, &chain);
        }
    }

    // --- The family rule -----------------------------------------------------

    /// `padding` then `padding_x` means something and the reverse means
    /// something else (`proposal/ui-styling.md` §0bis), so the two never swap —
    /// in EITHER written order, which is what proves the pin is about
    /// preservation and not about one lucky direction.
    #[test]
    fn a_shorthand_and_its_longhand_keep_their_written_order() {
        for chain in [
            "let s = const style().padding(a).padding_x(b);\n",
            "let s = const style().padding_x(b).padding(a);\n",
            "let s = const style().margin_left(a).margin(b);\n",
            "let s = const style().top(a).inset(b);\n",
        ] {
            assert_construct(chain, chain);
        }
    }

    /// `size` writes the same two slots `width` and `height` write, so the three
    /// are one family however they are spelled.
    #[test]
    fn size_never_crosses_width_or_height() {
        for chain in [
            "let s = const style().size(a).width(b);\n",
            "let s = const style().height(a).size(b);\n",
            "let s = const style().height(a).width(b);\n",
        ] {
            assert_construct(chain, chain);
        }
    }

    /// `border-color` is one of the `border` shorthand's longhands, so
    /// `border_color` is in the `border` family — even though Tailwind's own
    /// sequence would put border-width ahead of border-color.
    #[test]
    fn border_color_never_crosses_the_border_shorthand() {
        let chain = "let s = const style().border_color(a).border(w, c);\n";
        assert_construct(chain, chain);
    }

    /// Two methods on the SAME property are trivially one family.
    #[test]
    fn two_methods_on_one_property_keep_their_written_order() {
        for chain in [
            "let s = const style().line_height_length(a).line_height(1.5);\n",
            "let s = const style().background_image(a).background_gradient(g);\n",
            "let s = const style().border_none().border(w, c);\n",
        ] {
            assert_construct(chain, chain);
        }
    }

    /// The family rule is a floor, not a ceiling: independent slots inside one
    /// family's category still sort. `border-radius` is deliberately NOT one of
    /// the `border` shorthand's longhands (`family_longhands` is not
    /// prefix-based), so `radius` is its own family and does cross `border`.
    #[test]
    fn independent_slots_still_sort_past_a_family() {
        assert_construct(
            "let s = const style().border(w, c).radius(r);\n",
            "let s = const style().radius(r).border(w, c);\n",
        );
        // `flex-direction` shares a prefix with the `flex` shorthand and is not
        // covered by it either.
        assert_construct(
            "let s = const style().flex(\"1\").flex_direction(FlexDirection::Row);\n",
            "let s = const style().flex_direction(FlexDirection::Row).flex(\"1\");\n",
        );
    }

    // --- Reach, and what the sort refuses ------------------------------------

    /// A condition's inner `style()` is a chain of its own and sorts too.
    #[test]
    fn a_nested_chain_inside_a_condition_sorts() {
        assert_construct(
            "let s = const style().hover(style().color(a).display(b));\n",
            "let s = const style().hover(style().display(b).color(a));\n",
        );
    }

    /// Only a `style()` BUILDER sorts. A chain on any other subject is somebody
    /// else's API, whose method names mean nothing to this table.
    #[test]
    fn a_chain_on_another_subject_is_left_alone() {
        for chain in [
            "let s = theme().color(a).display(b);\n",
            "let s = base.color(a).display(b);\n",
        ] {
            assert_construct(chain, chain);
        }
    }

    /// A postfix that is not a `.name(…)` call link ENDS the sortable run: the
    /// links before it still sort among themselves, and nothing crosses it —
    /// past one the receiver is no longer the `Style` this table describes.
    #[test]
    fn a_non_call_postfix_ends_the_run() {
        assert_construct(
            "let s = const style().color(a).display(b).rules;\n",
            "let s = const style().display(b).color(a).rules;\n",
        );
        assert_construct(
            "let s = style().color(a).display(b)!;\n",
            "let s = style().display(b).color(a)!;\n",
        );
        // Nothing crosses it: `display` is stranded past the `.rules` boundary
        // on a receiver this table knows nothing about, so it stays put.
        let stranded = "let s = const style().color(a).rules.display(b);\n";
        assert_construct(stranded, stranded);
    }

    /// A comment between two links would be carried to the wrong link by a
    /// reorder — the comment cursor only moves forward — so a chain with a
    /// comment anywhere inside it is left as written.
    #[test]
    fn a_chain_carrying_a_comment_is_left_alone() {
        assert_construct(
            "let s = const style()\n\t.color(a)\n\t// the box\n\t.display(b);\n",
            "let s = const style()\n\t.color(a)\n\t// the box\n\t.display(b);\n",
        );
    }

    /// `Style + Style` operands never reorder — that merge's order is semantic
    /// (`style.vl`'s `add` replays the right side over the left). Only the links
    /// INSIDE one builder sort.
    #[test]
    fn merge_operands_never_reorder() {
        assert_construct(
            "let s = const (style().color(a).display(b) + base);\n",
            "let s = const (style().display(b).color(a) + base);\n",
        );
    }

    // --- One order, two spellings (css-block.md §8, S3) ----------------------

    /// The block does not get a table. It gets the SAME rows, read by the CSS
    /// property they write instead of by the method name that writes it — so a
    /// declaration and the typed method it could have been spelled as rank
    /// identically, for every row in the table.
    ///
    /// This is what makes `css { padding: x; display: y; }` and
    /// `style().padding(x).display(y)` format into the same order. If the two
    /// ever disagree, one canonical style would have two canonical spellings.
    #[test]
    fn a_declaration_ranks_exactly_where_its_typed_method_does() {
        for method in STYLE_PROPERTY_METHODS {
            let by_method = style_link_rank(method.name);
            assert!(
                by_method.is_some(),
                "{} is in the property table but does not rank",
                method.name
            );
            for property in method.properties {
                assert_eq!(
                    css_item_rank(false, property),
                    by_method,
                    "the block ranks `{property}` somewhere other than where the chain ranks \
                     `{}`, so the two spellings would format differently",
                    method.name
                );
            }
        }
    }

    /// A dotted item reads the condition table, and reads it whole.
    #[test]
    fn a_nested_rule_ranks_exactly_where_its_combinator_does() {
        for (condition, _) in STYLE_CONDITION_METHODS {
            assert_eq!(
                css_item_rank(true, condition),
                style_link_rank(condition),
                "the block ranks `.{condition}` somewhere other than where the chain ranks it"
            );
        }
    }

    /// The dot is the disambiguator on this side too. A condition NAME in
    /// property position is not a property, and a property name in dotted
    /// position is not a condition — both are barriers, so neither can be
    /// mistaken for the other and reordered across something it depends on.
    #[test]
    fn the_dot_decides_which_table_an_item_reads() {
        assert_eq!(css_item_rank(false, "hover"), None);
        assert_eq!(css_item_rank(true, "padding"), None);
        // …and a property no row writes is a barrier, which is `raw`'s escape
        // hatch surviving into the block whole.
        assert_eq!(css_item_rank(false, "-webkit-mask-composite"), None);
        assert_eq!(css_item_rank(false, "--brand-ink"), None);
    }

    /// A `Style` method's name is not a CSS property, and the block must not
    /// accidentally rank one as if it were: `flex_direction` is spelled
    /// `flex-direction` in CSS, and only the hyphenated form ranks.
    #[test]
    fn a_method_name_is_not_a_css_property() {
        assert_eq!(css_item_rank(false, "flex_direction"), None);
        assert!(css_item_rank(false, "flex-direction").is_some());
    }

    // --- Idempotence ---------------------------------------------------------

    /// Formatting twice equals formatting once. `assert_construct` checks this
    /// per fixture; this pin checks it on the shape most likely to break it —
    /// a long chain that both SORTS and SPLITS, where the second pass re-reads
    /// an already-permuted spine.
    #[test]
    fn sorting_is_idempotent() {
        let source = "let s = const style().hover(style().color(a)).user_select(UserSelect::None)\
                      .paint_primary().opacity(0.5).padding_x(space(2)).padding(space(1))\
                      .md(style().display(Display::Flex)).radius(space(1)).gap(space(4));\n";
        let once = format(source);
        assert_eq!(format(&once), once, "not idempotent: {source:?}");
        assert_ne!(once, source, "fixture did not reorder, so it pins nothing");
    }

    // --- The permutation itself ----------------------------------------------

    /// An already-canonical chain reports NO permutation, so it stays on the
    /// formatter's existing code path byte for byte and this feature cannot
    /// perturb a chain it has nothing to say about.
    #[test]
    fn a_canonical_chain_reports_no_permutation() {
        assert_eq!(
            style_chain_permutation(&["display", "padding", "color", "hover"]),
            None
        );
        assert_eq!(style_chain_permutation(&["ghost", "paint_primary"]), None);
        assert_eq!(style_chain_permutation(&[]), None);
    }

    // --- The table's own shape -----------------------------------------------

    /// Row order IS the canonical order, so the table must be grouped by
    /// category in Tailwind's sequence — otherwise a family's rank could put it
    /// in the wrong category's band.
    #[test]
    fn the_table_is_grouped_by_category_in_tailwind_order() {
        let mut seen = Vec::new();
        for method in STYLE_PROPERTY_METHODS {
            if seen.last() != Some(&method.category) {
                assert!(
                    !seen.contains(&method.category),
                    "category {:?} is not contiguous — {} reopens it",
                    method.category,
                    method.name
                );
                assert!(
                    seen.last().is_none_or(|last| *last < method.category),
                    "category {:?} sorts before {:?} but is written after it",
                    method.category,
                    seen.last()
                );
                seen.push(method.category);
            }
        }
    }

    /// A family must be contiguous and live in ONE category: its rank is its
    /// first row's index, so a family straddling a category boundary would drag
    /// the later rows backwards out of their band.
    #[test]
    fn every_family_is_contiguous_and_lives_in_one_category() {
        let mut seen: Vec<&str> = Vec::new();
        for (at, method) in STYLE_PROPERTY_METHODS.iter().enumerate() {
            if at > 0 && STYLE_PROPERTY_METHODS[at - 1].family == method.family {
                assert_eq!(
                    STYLE_PROPERTY_METHODS[at - 1].category,
                    method.category,
                    "family {:?} straddles two categories",
                    method.family
                );
                continue;
            }
            assert!(
                !seen.contains(&method.family),
                "family {:?} is not contiguous — {} reopens it",
                method.family,
                method.name
            );
            seen.push(method.family);
        }
    }

    /// One row per method, and no name claimed by two of the three tables — a
    /// duplicate would make the rank silently depend on which row `find` reached
    /// first.
    #[test]
    fn every_method_name_is_claimed_exactly_once() {
        let mut names: Vec<&str> = STYLE_PROPERTY_METHODS.iter().map(|row| row.name).collect();
        names.extend(STYLE_CONDITION_METHODS.iter().map(|(name, _)| *name));
        names.extend(STYLE_BARRIER_METHODS);
        let mut sorted = names.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(
            sorted.len(),
            names.len(),
            "a style method name is claimed by more than one row"
        );
    }

    /// Every row names at least one CSS property — the column the family
    /// partition is checked against in
    /// `crates/vilan-core/tests/style_table_sync.rs`.
    #[test]
    fn every_property_row_names_its_slots() {
        for method in STYLE_PROPERTY_METHODS {
            assert!(
                !method.properties.is_empty(),
                "{} names no property",
                method.name
            );
        }
    }
}

#[cfg(test)]
mod on_head_order {
    //! A95 S3 — `vilan fmt` sorts the condition VALUES inside an `.on(<set>, …)`
    //! head into the canonical order, which is `STYLE_CONDITION_METHODS`' own
    //! order read one level down from the chain links it ranks
    //! (style-conditions.md §2.6).
    //!
    //! The reorder is safe for a reason the model gives rather than a bet a test
    //! has to make: a condition SET has no order. `canonical_condition` in
    //! `vilan/std/src/web/style.vl` sorts the tokens before the slot key is built,
    //! so `md() + hover()` and `hover() + md()` already mint one class, and the
    //! formatter is putting the SOURCE in the order the selector reads in.
    //! `crates/vilan-core/tests/style_table_sync.rs` gate 6 holds the axis
    //! column to the token each constructor actually builds.
    use super::bailing_constructs::assert_construct;

    #[test]
    fn the_condition_values_sort_into_the_canonical_slot_order() {
        // Written in exactly reverse slot order: the pseudo-element, a
        // pseudo-class, an attribute, a child relation, an ancestor guard and a
        // breakpoint. Out comes the order a selector is written in.
        assert_construct(
            "let s = const style().on(element(\"x\") + hover() + attribute(\"a\") + children() \
             + within(attribute(\"t\")) + md(), inner);\n",
            "let s = const style().on(\n\
             \tmd() + within(attribute(\"t\")) + children() + attribute(\"a\") + hover() \
             + element(\"x\"),\n\
             \tinner,\n\
             );\n",
        );
    }

    #[test]
    fn two_values_on_one_axis_keep_their_written_order() {
        // The sort is STABLE, which is what lets two `attribute(..)`s and a
        // negated pseudo-class stay exactly as the author wrote them — the
        // formatter never reads an argument to rank a value.
        assert_construct(
            "let s = const style().on(hover() + active().not(), inner);\n",
            "let s = const style().on(hover() + active().not(), inner);\n",
        );
        assert_construct(
            "let s = const style().on(attribute(\"b\") + attribute(\"a\"), inner);\n",
            "let s = const style().on(attribute(\"b\") + attribute(\"a\"), inner);\n",
        );
    }

    #[test]
    fn a_value_the_table_does_not_know_is_a_barrier() {
        // A `let`-bound set, or a helper of the author's: values sort only
        // within the runs BETWEEN barriers, so nothing known crosses it. The
        // degradation is the chain's, for the same reason — the formatter
        // cannot know what an unknown name contributes.
        assert_construct(
            "let s = const style().on(hover() + interactive + md(), inner);\n",
            "let s = const style().on(hover() + interactive + md(), inner);\n",
        );
    }

    #[test]
    fn a_single_condition_head_is_left_exactly_as_written() {
        assert_construct(
            "let s = const style().on(hover(), inner);\n",
            "let s = const style().on(hover(), inner);\n",
        );
    }

    #[test]
    fn a_sum_that_is_not_an_on_head_never_sorts() {
        // `Style + Style` is a MERGE and its order is semantic — right wins.
        // Only the first argument of `on` is a condition set.
        assert_construct(
            "let s = const hover_style + base_style;\n",
            "let s = const hover_style + base_style;\n",
        );
        assert_construct(
            "let s = const style().when(flag, md() + hover());\n",
            "let s = const style().when(flag, md() + hover());\n",
        );
    }

    #[test]
    fn a_comment_inside_the_head_refuses_the_reorder() {
        // A reordered head would carry its comments to the wrong value, and the
        // comment cursor only moves forward — the refusal a chain makes, for
        // the same reason.
        let source =
            "let s = const style().on(\n\thover() // the state\n\t\t+ md(),\n\tinner,\n);\n";
        let formatted = super::format(source);
        assert!(
            formatted.contains("hover()") && formatted.find("hover()") < formatted.find("md()"),
            "the head must keep its written order beside a comment: {formatted}"
        );
    }
}

#[cfg(test)]
mod if_arm_layout {
    //! E146 rule 2 — an `if` reached MID-LINE keeps arms that are single
    //! expressions on that line: `if busy { "..." } else { "" }`.
    //!
    //! Before this rule every arm expanded, whatever it held and wherever the
    //! `if` sat, so N55's reformat turned a one-line closure body inside a
    //! `.bind_text(…)` into five lines in the middle of a builder ladder — and
    //! the enclosing chain, measuring a first line that now fit, never broke.
    //! The arm was the wrong thing to spend the lines on: the CHAIN was.
    //!
    //! An `if` that begins its own line is a statement or a block's tail and is
    //! untouched, which is what keeps the rule off every ordinary `if` in the
    //! tree.
    use super::bailing_constructs::assert_construct;
    use super::chain_splitting::assert_over_budget;

    /// The item's own shape, from `crates/vilan-cli/tests/split/app.vl`. Before:
    /// the arm expanded to five lines mid-ladder and `view("p")…` stayed one
    /// link. After: the arm stays an expression and the ladder breaks, which is
    /// the layout the budget was asking for all along.
    #[test]
    fn an_expression_arm_stays_one_mid_builder_ladder() {
        let line = "\t\t.child(view(\"p\").class(\"pending\")\
                    .bind_text(pending().map(|busy| if busy { \"...\" } else { \"\" })))";
        assert_over_budget(line);
        assert_construct(
            "fun app(): Element {\n\
             \tview(\"main\")\n\
             \t\t.child(link(\"Home\", Route::Home))\n\
             \t\t.child(view(\"p\").class(\"pending\")\
             .bind_text(pending().map(|busy| if busy { \"...\" } else { \"\" })))\n\
             }\n",
            "fun app(): Element {\n\
             \tview(\"main\")\n\
             \t\t.child(link(\"Home\", Route::Home))\n\
             \t\t.child(view(\"p\")\n\
             \t\t\t.class(\"pending\")\n\
             \t\t\t.bind_text(pending().map(|busy| if busy { \"...\" } else { \"\" })))\n\
             }\n",
        );
    }

    /// A `match` leg's `=> ` puts its body mid-line too, so an `if` there keeps
    /// its arms — the second shape N55's reformat expanded, in the same file.
    #[test]
    fn an_if_in_a_match_leg_keeps_its_arms() {
        assert_construct(
            "fun label(reason: Option<str>): str {\n\
             \tmatch reason {\n\
             \t\tSome(let text) => if text.len() > 0 {\n\
             \t\t\t\"!\"\n\
             \t\t} else {\n\
             \t\t\t\"?\"\n\
             \t\t},\n\
             \t\tNone => \"\",\n\
             \t}\n\
             }\n",
            "fun label(reason: Option<str>): str {\n\
             \tmatch reason {\n\
             \t\tSome(let text) => if text.len() > 0 { \"!\" } else { \"?\" },\n\
             \t\tNone => \"\",\n\
             \t}\n\
             }\n",
        );
    }

    /// The right of a `let` is mid-line as well.
    #[test]
    fn an_if_in_value_position_keeps_its_arms() {
        assert_construct(
            "fun classify(n: i32): str {\n\
             \tlet label = if n > 0 {\n\
             \t\t\"positive\"\n\
             \t} else {\n\
             \t\t\"other\"\n\
             \t};\n\
             \tlabel\n\
             }\n",
            "fun classify(n: i32): str {\n\
             \tlet label = if n > 0 { \"positive\" } else { \"other\" };\n\
             \tlabel\n\
             }\n",
        );
    }

    /// A body that is legitimately a block STAYS one: an arm holding a
    /// statement is not an expression wearing braces, and one arm that must
    /// expand expands the whole chain — an `if` with one inline arm and one
    /// block arm reads worse than either form on its own.
    #[test]
    fn a_body_that_is_a_block_stays_a_block() {
        // A statement in one arm keeps BOTH arms in the block form.
        assert_construct(
            "fun classify(n: i32): str {\n\
             \tlet label = if n > 0 {\n\
             \t\tlog(\"positive\");\n\
             \t\t\"positive\"\n\
             \t} else {\n\
             \t\t\"other\"\n\
             \t};\n\
             \tlabel\n\
             }\n",
            "fun classify(n: i32): str {\n\
             \tlet label = if n > 0 {\n\
             \t\tlog(\"positive\");\n\
             \t\t\"positive\"\n\
             \t} else {\n\
             \t\t\"other\"\n\
             \t};\n\
             \tlabel\n\
             }\n",
        );
        // A comment inside an arm has no slot on the inline line, so the block
        // form is what keeps it where it was written.
        assert_construct(
            "fun classify(n: i32): str {\n\
             \tlet label = if n > 0 {\n\
             \t\t// the only interesting case\n\
             \t\t\"positive\"\n\
             \t} else {\n\
             \t\t\"other\"\n\
             \t};\n\
             \tlabel\n\
             }\n",
            "fun classify(n: i32): str {\n\
             \tlet label = if n > 0 {\n\
             \t\t// the only interesting case\n\
             \t\t\"positive\"\n\
             \t} else {\n\
             \t\t\"other\"\n\
             \t};\n\
             \tlabel\n\
             }\n",
        );
    }

    /// An `if` that BEGINS its own line owns those lines — a statement, or a
    /// block's tail expression — and is untouched by the rule.
    #[test]
    fn an_if_at_the_head_of_a_line_keeps_the_block_form() {
        assert_construct(
            "fun classify(n: i32): str {\n\
             \tif n > 0 {\n\
             \t\t\"positive\"\n\
             \t} else {\n\
             \t\t\"other\"\n\
             \t}\n\
             }\n",
            "fun classify(n: i32): str {\n\
             \tif n > 0 {\n\
             \t\t\"positive\"\n\
             \t} else {\n\
             \t\t\"other\"\n\
             \t}\n\
             }\n",
        );
    }

    /// The width rule still applies. A `match` leg's line is a measured line
    /// like a split list's element, so a leg whose inline `if` puts it over the
    /// budget rolls back and reprints with the split armed — and the arms
    /// expand, because an armed split is what the inline form yields to. Found
    /// in `vilan/std/src/rpc.vl`, where the inline arm made a 175-column leg.
    #[test]
    fn a_leg_over_the_budget_expands_its_arms_again() {
        let inline = "\t\tDialFailure::Refused(let status) => if status == \"401\" || status == \"403\" { RpcError::Unauthorized } else { RpcError::Transport(i\"refused by the server ({status})\") },";
        assert_over_budget(inline);
        assert_construct(
            "fun classify(status: str): RpcError {\n\
             \tmatch dial(status) {\n\
             \t\tDialFailure::Refused(let status) => if status == \"401\" || status == \"403\" { RpcError::Unauthorized } else { RpcError::Transport(i\"refused by the server ({status})\") },\n\
             \t\tDialFailure::Other => RpcError::Transport(\"other\"),\n\
             \t}\n\
             }\n",
            "fun classify(status: str): RpcError {\n\
             \tmatch dial(status) {\n\
             \t\tDialFailure::Refused(let status) => if status == \"401\" || status == \"403\" {\n\
             \t\t\tRpcError::Unauthorized\n\
             \t\t} else {\n\
             \t\t\tRpcError::Transport(i\"refused by the server ({status})\")\n\
             \t\t},\n\
             \t\tDialFailure::Other => RpcError::Transport(\"other\"),\n\
             \t}\n\
             }\n",
        );
    }

    /// An arm whose own rendering spans lines is not an inline arm: the tail
    /// brings its own lines, and `{ match … ⏎ … ⏎ }` is not one expression on
    /// one line.
    #[test]
    fn an_arm_whose_tail_spans_lines_expands() {
        assert_construct(
            "fun pick(n: i32, k: i32): str {\n\
             \tlet label = if n > 0 {\n\
             \t\tmatch k {\n\
             \t\t\t0 => \"zero\",\n\
             \t\t\t_ => \"more\",\n\
             \t\t}\n\
             \t} else {\n\
             \t\t\"other\"\n\
             \t};\n\
             \tlabel\n\
             }\n",
            "fun pick(n: i32, k: i32): str {\n\
             \tlet label = if n > 0 {\n\
             \t\tmatch k {\n\
             \t\t\t0 => \"zero\",\n\
             \t\t\t_ => \"more\",\n\
             \t\t}\n\
             \t} else {\n\
             \t\t\"other\"\n\
             \t};\n\
             \tlabel\n\
             }\n",
        );
    }
}

#[cfg(test)]
mod element_head_layout {
    //! E151 — the element-head ATTRIBUTE sorter, the import and style-chain
    //! sorters' third sibling.
    //!
    //! Undotted attributes lead, in [`ELEMENT_ATTRIBUTE_ORDER`] and then
    //! alphabetically; `on:` handlers follow them alphabetically; a DOTTED
    //! chain link is a barrier that keeps its position absolutely, so nothing
    //! ever crosses one and no link ever moves relative to another link. The
    //! desugar is the whole argument: an attribute and a handler each lower to
    //! a call that fills the slot named by its own first argument, and a dotted
    //! link splices verbatim and may write anything at all.
    //!
    //! The commutation is proved rather than argued, over a corpus, in
    //! `crates/vilan-cli/tests/element_head_order.rs` — which builds and RUNS
    //! each element both ways and compares the document it renders.
    use super::bailing_constructs::assert_construct;
    use super::{ELEMENT_ATTRIBUTE_ORDER, ElementHeadKind, element_head_permutation, format};

    /// The canonical order, in one head: the six leading names in their own
    /// order, then everything else alphabetically. Written backwards on
    /// purpose, with a keyword-spelled name (`for`, `type`) and hyphenated ones
    /// among them.
    #[test]
    fn undotted_attributes_take_the_canonical_order() {
        assert_construct(
            "fun demo(): View {\n\
             \t<label for(\"f\") aria-y(\"2\") src(\"s\") name(\"n\") href(\"h\") \
             type(\"t\") id(\"i\")>\"l\"</label>\n\
             }\n",
            "fun demo(): View {\n\
             \t<label id(\"i\") name(\"n\") type(\"t\") for(\"f\") href(\"h\") src(\"s\") \
             aria-y(\"2\")>\"l\"</label>\n\
             }\n",
        );
        // A hyphenated name is several TOKENS, and both the printer and the
        // token twin have to read it as one name.
        assert_construct(
            "fun demo(): View {\n\
             \t<i data-x(\"1\") aria-y(\"2\") id(\"i\")>\"h\"</i>\n\
             }\n",
            "fun demo(): View {\n\
             \t<i id(\"i\") aria-y(\"2\") data-x(\"1\")>\"h\"</i>\n\
             }\n",
        );
    }

    /// Handlers sort AFTER every attribute, and alphabetically among
    /// themselves. A bare boolean attribute is an attribute like any other.
    #[test]
    fn handlers_follow_the_attributes_alphabetically() {
        assert_construct(
            "fun demo(): View {\n\
             \t<a on:click(|| go()) href(\"/x\") class(\"nav\") disabled id(\"home\") \
             on:blur(|| leave())>\"go\"</a>\n\
             }\n",
            "fun demo(): View {\n\
             \t<a id(\"home\") href(\"/x\") class(\"nav\") disabled on:blur(|| leave()) \
             on:click(|| go())>\"go\"</a>\n\
             }\n",
        );
    }

    /// A DOTTED link is a barrier. The attributes on either side of it sort
    /// within their own run and never cross it — which is not a nicety: a link
    /// may write the very slot an attribute beside it writes, and the formatter
    /// knows nothing about what any link writes.
    #[test]
    fn a_dotted_link_is_a_barrier() {
        assert_construct(
            "fun demo(): View {\n\
             \t<div title(\"t\") .styled(shell) src(\"s\") id(\"i\") .child(inner()) \
             name(\"n\")>\"x\"</div>\n\
             }\n",
            "fun demo(): View {\n\
             \t<div title(\"t\") .styled(shell) id(\"i\") src(\"s\") .child(inner()) \
             name(\"n\")>\"x\"</div>\n\
             }\n",
        );
        // The shape the barrier rule exists for: the attribute and the link
        // write one slot, and the one written LAST wins. Both spellings are
        // left exactly as written.
        let after = "fun demo(): View {\n\t<div .class(\"a\") class(\"b\")>\"x\"</div>\n}\n";
        let before = "fun demo(): View {\n\t<div class(\"b\") .class(\"a\")>\"x\"</div>\n}\n";
        assert_construct(after, after);
        assert_construct(before, before);
    }

    /// A head that is ALL links is left exactly as written — the degradation
    /// the barrier rule buys, with zero knowledge of user code.
    #[test]
    fn a_head_of_only_links_is_untouched() {
        let source = "fun demo(): View {\n\
                      \t<div .child(second()) .styled(shell) .child(first())>\"x\"</div>\n\
                      }\n";
        assert_construct(source, source);
    }

    /// Two items that rank EQUAL keep their written order, because the sort is
    /// stable — which is the whole of the last-wins story: `class("first")`
    /// then `class("second")` renders `second`, and the reverse renders
    /// `first`.
    #[test]
    fn a_last_wins_pair_keeps_its_written_order() {
        let source = "fun demo(): View {\n\
                      \t<div class(\"first\") class(\"second\") id(\"i\")>\"x\"</div>\n\
                      }\n";
        assert_construct(
            source,
            "fun demo(): View {\n\
             \t<div id(\"i\") class(\"first\") class(\"second\")>\"x\"</div>\n\
             }\n",
        );
        // Two handlers on one event, likewise.
        assert_construct(
            "fun demo(): View {\n\
             \t<a on:click(|| second()) on:blur(|| leave()) on:click(|| first())>\"g\"</a>\n\
             }\n",
            "fun demo(): View {\n\
             \t<a on:blur(|| leave()) on:click(|| second()) on:click(|| first())>\"g\"</a>\n\
             }\n",
        );
    }

    /// A head with a COMMENT anywhere inside it is left as written: a reordered
    /// head would carry its comments to the wrong item, and the comment cursor
    /// only moves forward. The style sorter's refusal, for the same reason.
    #[test]
    fn a_comment_in_the_head_refuses_the_reorder() {
        let source = "fun demo(): View {\n\
                      \t<div\n\
                      \t\t// the interesting one\n\
                      \t\ttitle(\"t\")\n\
                      \t\tid(\"i\")\n\
                      \t>\n\
                      \t\t\"x\"\n\
                      \t</div>\n\
                      }\n";
        assert_construct(source, source);
    }

    /// A nested element's head sorts too — reached by the printer's own
    /// recursion, and by the token twin's.
    #[test]
    fn a_nested_elements_head_sorts() {
        assert_construct(
            "fun demo(): View {\n\
             \t<div .child(<span type(\"a\") id(\"b\")>\"x\"</span>)>\"y\"</div>\n\
             }\n",
            "fun demo(): View {\n\
             \t<div .child(<span id(\"b\") type(\"a\")>\"x\"</span>)>\"y\"</div>\n\
             }\n",
        );
    }

    /// The order function itself, at the unit: a barrier holds its INDEX, and
    /// the runs on either side sort independently.
    #[test]
    fn the_permutation_sorts_only_within_the_runs() {
        let head = [
            ElementHeadKind::Attribute("title"),
            ElementHeadKind::Link,
            ElementHeadKind::Attribute("src"),
            ElementHeadKind::Attribute("id"),
            ElementHeadKind::Event("click"),
            ElementHeadKind::Link,
            ElementHeadKind::Attribute("name"),
        ];
        assert_eq!(
            element_head_permutation(&head),
            Some(vec![0, 1, 3, 2, 4, 5, 6])
        );
        // A head already in the order answers `None`, so an unchanged head
        // stays on its existing code path.
        let canonical: Vec<ElementHeadKind<'_>> = head
            .iter()
            .enumerate()
            .map(|(at, _)| head[[0, 1, 3, 2, 4, 5, 6][at]])
            .collect();
        assert_eq!(element_head_permutation(&canonical), None);
    }

    /// The leading names are the ones the order names, in the order it names
    /// them — a table this short is worth pinning against a typo.
    #[test]
    fn the_leading_names_are_the_six_the_order_names() {
        assert_eq!(
            ELEMENT_ATTRIBUTE_ORDER,
            &["id", "name", "type", "for", "href", "src"]
        );
    }

    /// Formatting twice is formatting once, for every shape above — the fmt
    /// gate is a `--check`. Asserted from the UNFORMATTED side.
    #[test]
    fn every_head_shape_is_a_fixed_point() {
        for (source, reflows) in [
            (
                "fun a(): View {\n\t<input type(\"checkbox\") disabled aria-label(\"Done\") \
                 name(\"n\") id(\"i\") />\n}\n",
                true,
            ),
            (
                "fun b(): View {\n\t<input id(\"i\") name(\"n\") type(\"checkbox\") \
                 aria-label(\"Done\") disabled />\n}\n",
                false,
            ),
            (
                "fun c(): View {\n\t<div .class(\"a\") class(\"b\")>\"x\"</div>\n}\n",
                false,
            ),
            (
                "fun d(): View {\n\t<a on:click(|| go()) href(\"/x\") \
                 on:blur(|| leave())>\"go\"</a>\n}\n",
                true,
            ),
        ] {
            let once = format(source);
            assert_eq!(
                once != source,
                reflows,
                "fixture did not reflow as expected: {once}"
            );
            assert_eq!(format(&once), once, "not a fixed point: {once}");
        }
    }
}

#[cfg(test)]
mod typed_element_head_layout {
    //! native-ui.md §12: a TYPED element's head items are method calls in the
    //! order written, so the E151 sorter leaves them alone. The formatter
    //! resolves no names; it keeps the written order for every tag that MAY
    //! name an `[element]` function — one the file declares so, a name an
    //! import binds, or any name under a glob import — and sorts the rest.
    use super::bailing_constructs::assert_construct;
    use super::format;

    const BUILDER: &str = "struct Row {}\n\nimpl Row {\n\tfun zeta(self): Row {\n\t\tself\n\t}\n\tfun alpha(self): Row {\n\t\tself\n\t}\n}\n\n";

    #[test]
    fn a_tag_the_file_declares_an_element_keeps_its_written_order() {
        let source = format!(
            "{BUILDER}[element]\nfun row(): Row {{\n\tRow {{}}\n}}\n\nfun main() {{\n\tlet built = <row zeta alpha(1) />;\n}}\n"
        );
        assert_construct(&source, &source);
    }

    #[test]
    fn a_web_tag_beside_a_typed_one_is_still_sorted() {
        let source = format!(
            "{BUILDER}[element]\nfun row(): Row {{\n\tRow {{}}\n}}\n\nfun main() {{\n\tlet built = <row zeta alpha />;\n\tlet page = <div zeta alpha />;\n}}\n"
        );
        let expected = source.replace("<div zeta alpha />", "<div alpha zeta />");
        assert_construct(&source, &expected);
    }

    #[test]
    fn a_tag_an_import_binds_keeps_its_written_order() {
        for (import, tag) in [
            ("import pkg::ui::row;", "row"),
            ("import pkg::ui::row as line;", "line"),
            ("use ui::row;", "row"),
        ] {
            let source =
                format!("{import}\n\nfun main() {{\n\tlet built = <{tag} zeta alpha />;\n}}\n");
            assert_eq!(format(&source), source, "{import}");
        }
    }

    #[test]
    fn a_glob_import_keeps_every_heads_written_order() {
        let source =
            "export import pkg::ui::*;\n\nfun main() {\n\tlet page = <div zeta alpha />;\n}\n";
        assert_eq!(format(source), source);
    }

    #[test]
    fn a_function_without_the_marker_does_not_keep_its_tags_order() {
        let source =
            "fun div(): i32 {\n\t1\n}\n\nfun main() {\n\tlet page = <div zeta alpha />;\n}\n";
        assert_eq!(
            format(source),
            source.replace("<div zeta alpha />", "<div alpha zeta />")
        );
    }

    #[test]
    fn the_element_attribute_prints_on_its_own_line_in_the_class_band() {
        assert_construct(
            "[deprecated(\"x\")] [element] fun row(): i32 { 1 }\n",
            "[deprecated(\"x\")]\n[element]\nfun row(): i32 {\n\t1\n}\n",
        );
    }

    /// B711 S2a: `[field_syntax]` is a method's class attribute, printed on a
    /// line of its own after the checks band, as `[element]` is.
    #[test]
    fn the_field_syntax_attribute_prints_on_its_own_line_in_the_class_band() {
        assert_construct(
            "struct H {}\nimpl H {\n\t[field_syntax] [must_use] fun at<U>(self, key: Key<H, U>): i32 { 1 }\n}\n",
            "struct H {}\nimpl H {\n\t[must_use]\n\t[field_syntax]\n\tfun at<U>(self, key: Key<H, U>): i32 {\n\t\t1\n\t}\n}\n",
        );
    }
}

#[cfg(test)]
mod loop_and_match_head_layout {
    //! E150 rule B — a `for` (vilan's `while`) CONDITION, a `for … in`
    //! ITERABLE (E154) and a `match` SUBJECT take the split permission an `if`
    //! condition took at E147.
    //!
    //! E147 gave the `if` condition the permission on one argument: `if <cond> {`
    //! is one measured line and the condition is the only thing on it with a
    //! layout of its own, so without the permission an over-budget `if` had
    //! nowhere to break at all. `for <cond> {`, `for <name> in <iterable> {` and
    //! `match <subject> {` are the same sentence with a different keyword — one
    //! measured line, one layout site, the binder being a name and no layout
    //! site at all — and they were left out only because E147 was written for
    //! `if`. E150 rule B then reached two of the three and left the iterable,
    //! which is what E154 finishes.
    //!
    //! There is no over-budget instance of either in the tree, so these pins
    //! WRITE one: the rule is a rule about the shape, not a rescue of a line
    //! that happens to exist today.
    //!
    //! The permission reaches the head and stops there. A loop's body is a
    //! statement list, which is a fresh layout context (`print_items` clears
    //! the permission on entry); a `match`'s legs are printed with `Split::Off`
    //! and earn their own permission from their own measured lines.
    use super::bailing_constructs::assert_construct;
    use super::chain_splitting::{assert_over_budget, columns};
    use super::{LINE_BUDGET, format};

    /// The `while` shape. Before rule B this line stayed at 129 columns however
    /// many operators it held; now it breaks at the lowest-precedence operator,
    /// operator-leading, one level in — E147's rendering, reached from a second
    /// keyword.
    #[test]
    fn a_loop_condition_over_the_budget_breaks() {
        let joined = "\tfor text.contains(\" \") || text.contains(\"\\\"\") \
                      || text.contains(\"(\") || text.contains(\".\") \
                      || text.contains(\"+\") || text.contains(\"-\") {";
        assert_over_budget(joined);
        assert_construct(
            "fun scan(text: str): i32 {\n\
             \tmut n = 0;\n\
             \tfor text.contains(\" \") || text.contains(\"\\\"\") || text.contains(\"(\") \
             || text.contains(\".\") || text.contains(\"+\") || text.contains(\"-\") {\n\
             \t\tn += 1;\n\
             \t}\n\
             \tn\n\
             }\n",
            "fun scan(text: str): i32 {\n\
             \tmut n = 0;\n\
             \tfor text.contains(\" \")\n\
             \t\t|| text.contains(\"\\\"\")\n\
             \t\t|| text.contains(\"(\")\n\
             \t\t|| text.contains(\".\")\n\
             \t\t|| text.contains(\"+\")\n\
             \t\t|| text.contains(\"-\") {\n\
             \t\tn += 1;\n\
             \t}\n\
             \tn\n\
             }\n",
        );
    }

    /// The `match` shape, and with it the boundary: the permission reaches the
    /// SUBJECT and nothing else. The legs here are braced bodies E150 rule A
    /// keeps inline, and they stay inline while the head above them breaks —
    /// each leg earns its own permission from its own measured line.
    #[test]
    fn a_match_subject_over_the_budget_breaks_and_the_legs_do_not() {
        let joined = "\tmatch name.contains(\"(\") || name.contains(\"[\") \
                      || name.contains(\"|\") || name.contains(\"&\") \
                      || name.contains(\",\") || name.contains(\" \") {";
        assert_over_budget(joined);
        assert_construct(
            "fun classify(name: str): str {\n\
             \tmatch name.contains(\"(\") || name.contains(\"[\") || name.contains(\"|\") \
             || name.contains(\"&\") || name.contains(\",\") || name.contains(\" \") {\n\
             \t\ttrue => { \"opaque\" },\n\
             \t\tfalse => { \"plain\" },\n\
             \t}\n\
             }\n",
            "fun classify(name: str): str {\n\
             \tmatch name.contains(\"(\")\n\
             \t\t|| name.contains(\"[\")\n\
             \t\t|| name.contains(\"|\")\n\
             \t\t|| name.contains(\"&\")\n\
             \t\t|| name.contains(\",\")\n\
             \t\t|| name.contains(\" \") {\n\
             \t\ttrue => { \"opaque\" },\n\
             \t\tfalse => { \"plain\" },\n\
             \t}\n\
             }\n",
        );
    }

    /// The entry is width and nothing else, in both directions: a head that
    /// fits stays on its line, and a hand-broken head that fits joins back.
    #[test]
    fn a_head_that_fits_stays_on_its_line() {
        let source = "fun demo(a: bool, b: bool, c: bool): str {\n\
                      \tfor a || b || c {\n\
                      \t\tlog(\"x\");\n\
                      \t}\n\
                      \tmatch a || b || c {\n\
                      \t\ttrue => \"y\",\n\
                      \t\tfalse => \"n\",\n\
                      \t}\n\
                      }\n";
        assert!(columns("\tfor a || b || c {") <= LINE_BUDGET);
        assert!(columns("\tmatch a || b || c {") <= LINE_BUDGET);
        assert_construct(source, source);
        assert_construct(
            "fun demo(a: bool, b: bool, c: bool): str {\n\
             \tfor a\n\
             \t\t|| b\n\
             \t\t|| c {\n\
             \t\tlog(\"x\");\n\
             \t}\n\
             \tmatch a\n\
             \t\t|| b\n\
             \t\t|| c {\n\
             \t\ttrue => \"y\",\n\
             \t\tfalse => \"n\",\n\
             \t}\n\
             }\n",
            source,
        );
    }

    /// E154 — the third sibling: `for <name> in <iterable> {`. The iterable is
    /// the only layout site on the line (the binder is a name), and before this
    /// the line stayed over budget however many operators the iterable held.
    #[test]
    fn a_for_in_iterable_over_the_budget_breaks() {
        let joined = "\tfor word in first.words() + second.words() + third.words() \
                      + fourth.words() + fifth.words() + sixth.words() {";
        assert_over_budget(joined);
        assert_construct(
            "fun count(first: str, second: str, third: str, fourth: str, fifth: str, \
             sixth: str): i32 {\n\
             \tmut n = 0;\n\
             \tfor word in first.words() + second.words() + third.words() + fourth.words() \
             + fifth.words() + sixth.words() {\n\
             \t\tn += 1;\n\
             \t}\n\
             \tn\n\
             }\n",
            "fun count(first: str, second: str, third: str, fourth: str, fifth: str, \
             sixth: str): i32 {\n\
             \tmut n = 0;\n\
             \tfor word in first.words()\n\
             \t\t+ second.words()\n\
             \t\t+ third.words()\n\
             \t\t+ fourth.words()\n\
             \t\t+ fifth.words()\n\
             \t\t+ sixth.words() {\n\
             \t\tn += 1;\n\
             \t}\n\
             \tn\n\
             }\n",
        );
    }

    /// The entry is width, in both directions, for the iterable too: one that
    /// fits stays on its line, and a hand-broken one that fits joins back.
    #[test]
    fn a_for_in_head_that_fits_stays_on_its_line() {
        let source = "fun demo(a: List<i32>, b: List<i32>) {\n\
                      \tfor x in a + b {\n\
                      \t\tlog(\"x\");\n\
                      \t}\n\
                      }\n";
        assert!(columns("\tfor x in a + b {") <= LINE_BUDGET);
        assert_construct(source, source);
        assert_construct(
            "fun demo(a: List<i32>, b: List<i32>) {\n\
             \tfor x in a\n\
             \t\t+ b {\n\
             \t\tlog(\"x\");\n\
             \t}\n\
             }\n",
            source,
        );
    }

    /// B368 — a binder pattern in the header reprints as written, through the
    /// same `print_binder` a destructuring `let` uses. (The header's LAYOUT is
    /// unchanged: the binder is still not a split site, the iterable is.)
    #[test]
    fn a_for_in_binder_pattern_reprints_as_written() {
        let source = "fun demo(pairs: List<(i32, str)>) {\n\
                      \tfor (number, label) in pairs {\n\
                      \t\tlog(label);\n\
                      \t}\n\
                      \tfor ((left, right), label) in pairs {\n\
                      \t\tlog(label);\n\
                      \t}\n\
                      \tfor [left, right] in pairs {\n\
                      \t\tlog(\"x\");\n\
                      \t}\n\
                      }\n";
        assert_construct(source, source);
    }

    /// A bare `for {` — the unconditional loop — has no condition to hand the
    /// permission to, and the arm that would hand it over is not reached.
    #[test]
    fn a_bare_loop_has_no_condition_to_break() {
        let source = "fun spin() {\n\
                      \tfor {\n\
                      \t\tlog(\"x\");\n\
                      \t}\n\
                      }\n";
        assert_construct(source, source);
    }

    /// Formatting twice is formatting once, for every shape above — the fmt
    /// gate is a `--check`. Asserted from the UNFORMATTED side, which is where
    /// a two-pass rule would show.
    #[test]
    fn every_head_shape_is_a_fixed_point() {
        for (source, reflows) in [
            (
                "fun a(t: str): i32 {\n\tmut n = 0;\n\tfor t.contains(\" \") \
                 || t.contains(\"q\") || t.contains(\"(\") || t.contains(\".\") \
                 || t.contains(\"+\") || t.contains(\"-\") {\n\t\tn += 1;\n\t}\n\tn\n}\n",
                true,
            ),
            (
                "fun b(n: str): str {\n\tmatch n.contains(\"(\") || n.contains(\"[\") \
                 || n.contains(\"|\") || n.contains(\"&\") || n.contains(\",\") \
                 || n.contains(\" \") {\n\t\ttrue => \"y\",\n\t\tfalse => \"n\",\n\t}\n}\n",
                true,
            ),
            (
                "fun c(a: bool, b: bool, c: bool) {\n\tfor a || b || c {\n\t\tlog(\"x\");\n\t}\n}\n",
                false,
            ),
            ("fun d() {\n\tfor {\n\t\tlog(\"x\");\n\t}\n}\n", false),
            (
                "fun e(first: str, second: str, third: str, fourth: str, fifth: str, sixth: str) {\n\tmut n = 0;\n\tfor w in first.words() + second.words() + third.words() + fourth.words() + fifth.words() + sixth.words() {\n\t\tn += 1;\n\t}\n}\n",
                true,
            ),
            (
                "fun f(a: List<i32>, b: List<i32>) {\n\tfor x in a + b {\n\t\tlog(\"x\");\n\t}\n}\n",
                false,
            ),
        ] {
            let once = format(source);
            assert_eq!(
                once != source,
                reflows,
                "fixture did not reflow as expected: {once}"
            );
            assert_eq!(format(&once), once, "not a fixed point: {once}");
        }
    }
}

#[cfg(test)]
mod match_leg_layout {
    //! E150 rule A — a `match` leg body WRITTEN `=> { expr }` stays an
    //! expression on the leg's line: E146 rule 2's shape one construct over.
    //!
    //! A leg's `=> ` is a mid-line position by construction — there is no
    //! reading of it where the body owns the lines below — so the argument that
    //! keeps an `if`'s arms inline mid-line applies to a leg body without
    //! qualification, and E146 rule 2 left the gap only because it was written
    //! for `if`. Before this rule every braced leg body expanded to three lines
    //! whatever it held, which is what N55's reformat did to the tree.
    //!
    //! The braces stay: dropping them would drift the token stream the
    //! formatter's safety net compares, and the rule is a layout choice, not a
    //! rewrite. `{ expr }` and a bare `expr` are two spellings the formatter
    //! keeps apart, each canonical on one line.
    use super::bailing_constructs::assert_construct;
    use super::chain_splitting::assert_over_budget;
    use super::format;

    /// The item's own shape. Before: three lines per leg, whatever the body
    /// held. After: the leg is one line, the braces intact.
    #[test]
    fn a_braced_leg_body_stays_an_expression() {
        assert_construct(
            "fun label(n: i32): str {\n\
             \tmatch n {\n\
             \t\t0 => {\n\
             \t\t\t\"zero\"\n\
             \t\t},\n\
             \t\t_ => {\n\
             \t\t\t\"more\"\n\
             \t\t},\n\
             \t}\n\
             }\n",
            "fun label(n: i32): str {\n\
             \tmatch n {\n\
             \t\t0 => { \"zero\" },\n\
             \t\t_ => { \"more\" },\n\
             \t}\n\
             }\n",
        );
    }

    /// The braces are not dropped: the unbraced spelling is its own canonical
    /// form, and the two round-trip to themselves rather than to each other —
    /// which is what keeps the reprint token-identical to the source.
    #[test]
    fn the_braces_are_kept_not_dropped() {
        let braced = "fun label(n: i32): str {\n\
                      \tmatch n {\n\
                      \t\t0 => { \"zero\" },\n\
                      \t\t_ => { \"more\" },\n\
                      \t}\n\
                      }\n";
        let bare = "fun label(n: i32): str {\n\
                    \tmatch n {\n\
                    \t\t0 => \"zero\",\n\
                    \t\t_ => \"more\",\n\
                    \t}\n\
                    }\n";
        assert_construct(braced, braced);
        assert_construct(bare, bare);
        assert_ne!(format(braced), format(bare));
    }

    /// The point of the rule, in the shape it costs the most: a leg body inside
    /// a builder ladder. Expanded, the three lines land in the middle of the
    /// chain and the chain's own first line measures short enough never to
    /// break — the same inversion E146 rule 2 was written for.
    #[test]
    fn a_braced_leg_body_keeps_a_ladder_its_shape() {
        assert_construct(
            "fun view_for(route: Route): Element {\n\
             \tview(\"main\").child(match route {\n\
             \t\tRoute::Home => {\n\
             \t\t\thome()\n\
             \t\t},\n\
             \t\tRoute::About => {\n\
             \t\t\tabout()\n\
             \t\t},\n\
             \t})\n\
             }\n",
            "fun view_for(route: Route): Element {\n\
             \tview(\"main\").child(match route {\n\
             \t\tRoute::Home => { home() },\n\
             \t\tRoute::About => { about() },\n\
             \t})\n\
             }\n",
        );
    }

    /// A body that is legitimately a block STAYS one, by the same three tests
    /// an `if` arm answers — a statement, a comment with no slot on the inline
    /// line, and a `Void` tail (a leg written for its effect).
    #[test]
    fn a_body_that_is_a_block_stays_a_block() {
        // A statement: not an expression wearing braces.
        assert_construct(
            "fun label(n: i32): str {\n\
             \tmatch n {\n\
             \t\t0 => {\n\
             \t\t\tlog(\"zero\");\n\
             \t\t\t\"zero\"\n\
             \t\t},\n\
             \t\t_ => { \"more\" },\n\
             \t}\n\
             }\n",
            "fun label(n: i32): str {\n\
             \tmatch n {\n\
             \t\t0 => {\n\
             \t\t\tlog(\"zero\");\n\
             \t\t\t\"zero\"\n\
             \t\t},\n\
             \t\t_ => { \"more\" },\n\
             \t}\n\
             }\n",
        );
        // A comment inside the body has no slot on the inline line, so the
        // block form is what keeps it where it was written.
        assert_construct(
            "fun label(n: i32): str {\n\
             \tmatch n {\n\
             \t\t0 => {\n\
             \t\t\t// the only interesting case\n\
             \t\t\t\"zero\"\n\
             \t\t},\n\
             \t\t_ => { \"more\" },\n\
             \t}\n\
             }\n",
            "fun label(n: i32): str {\n\
             \tmatch n {\n\
             \t\t0 => {\n\
             \t\t\t// the only interesting case\n\
             \t\t\t\"zero\"\n\
             \t\t},\n\
             \t\t_ => { \"more\" },\n\
             \t}\n\
             }\n",
        );
        // A `Void` tail — a leg written for its effect — is not an expression
        // either, so the statement keeps its own line.
        assert_construct(
            "fun note(n: i32) {\n\
             \tmatch n {\n\
             \t\t0 => {\n\
             \t\t\tlog(\"zero\");\n\
             \t\t},\n\
             \t\t_ => {\n\
             \t\t\tlog(\"more\");\n\
             \t\t},\n\
             \t}\n\
             }\n",
            "fun note(n: i32) {\n\
             \tmatch n {\n\
             \t\t0 => {\n\
             \t\t\tlog(\"zero\");\n\
             \t\t},\n\
             \t\t_ => {\n\
             \t\t\tlog(\"more\");\n\
             \t\t},\n\
             \t}\n\
             }\n",
        );
    }

    /// A body whose own rendering spans lines is not an inline body: the tail
    /// brings its own lines, and `{ match … ⏎ … ⏎ }` is not one expression on
    /// one line.
    #[test]
    fn a_body_whose_tail_spans_lines_expands() {
        let source = "fun pick(n: i32, k: i32): str {\n\
                      \tmatch n {\n\
                      \t\t0 => {\n\
                      \t\t\tmatch k {\n\
                      \t\t\t\t0 => \"zero\",\n\
                      \t\t\t\t_ => \"more\",\n\
                      \t\t\t}\n\
                      \t\t},\n\
                      \t\t_ => { \"other\" },\n\
                      \t}\n\
                      }\n";
        assert_construct(source, source);
    }

    /// The width rule still decides. A leg's line is a measured line, so a leg
    /// whose inline body puts it over the budget rolls back and reprints with
    /// the split armed — and an armed split is exactly what the inline form
    /// yields to, so the body expands again.
    #[test]
    fn a_leg_over_the_budget_expands_its_body_again() {
        let inline = "\t\tDialFailure::Refused(let status) => { RpcError::Transport(i\"the server refused the connection ({status})\") },";
        assert_over_budget(inline);
        assert_construct(
            "fun classify(status: str): RpcError {\n\
             \tmatch dial(status) {\n\
             \t\tDialFailure::Refused(let status) => {\n\
             \t\t\tRpcError::Transport(i\"the server refused the connection ({status})\")\n\
             \t\t},\n\
             \t\tDialFailure::Other => { RpcError::Transport(\"other\") },\n\
             \t}\n\
             }\n",
            "fun classify(status: str): RpcError {\n\
             \tmatch dial(status) {\n\
             \t\tDialFailure::Refused(let status) => {\n\
             \t\t\tRpcError::Transport(i\"the server refused the connection ({status})\")\n\
             \t\t},\n\
             \t\tDialFailure::Other => { RpcError::Transport(\"other\") },\n\
             \t}\n\
             }\n",
        );
    }

    /// Formatting twice is formatting once, for every shape above — the fmt
    /// gate is a `--check`, so a two-pass rule is a red gate on a tree nobody
    /// edited. Asserted from the UNFORMATTED side, which is where it would show.
    #[test]
    fn every_leg_shape_is_a_fixed_point() {
        for (source, reflows) in [
            (
                "fun a(n: i32): str {\n\tmatch n {\n\t\t0 => {\n\t\t\t\"zero\"\n\t\t},\n\
                 \t\t_ => {\n\t\t\t\"more\"\n\t\t},\n\t}\n}\n",
                true,
            ),
            (
                "fun b(n: i32): str {\n\tmatch n {\n\t\t0 => { \"zero\" },\n\
                 \t\t_ => { \"more\" },\n\t}\n}\n",
                false,
            ),
            (
                "fun c(n: i32): str {\n\tmatch n {\n\t\t0 => {\n\t\t\tlog(\"zero\");\n\
                 \t\t\t\"zero\"\n\t\t},\n\t\t_ => { \"more\" },\n\t}\n}\n",
                false,
            ),
            (
                "fun d(status: str): RpcError {\n\tmatch dial(status) {\n\
                 \t\tDialFailure::Refused(let status) => { RpcError::Transport(\
                 i\"the server refused the connection ({status})\") },\n\
                 \t\tDialFailure::Other => { RpcError::Transport(\"other\") },\n\t}\n}\n",
                true,
            ),
        ] {
            let once = format(source);
            assert_eq!(
                once != source,
                reflows,
                "fixture did not reflow as expected: {once}"
            );
            assert_eq!(format(&once), once, "not a fixed point: {once}");
        }
    }
}

#[cfg(test)]
mod binary_chain_layout {
    //! E147 — a binary-operator chain over the budget breaks one operand per
    //! line, at the LOWEST-precedence operator, operator-leading, one
    //! indentation level in.
    //!
    //! Before this rule a chain had no break rule at all, so the formatter
    //! JOINED hand-wrapped conditions without a width bound: `macro_std`'s
    //! three-line `text.contains(" ") || …` came out of N55's reformat as one
    //! line of 182 characters, and four lines that reformat ADDED exceed 100 in
    //! a tree whose own reflow target is 100.
    //!
    //! The lowest-precedence operator is the root of the tree — that is what
    //! "binds loosest" means — so `a || b && c` is two lines and not three: the
    //! `&&` binds tighter and belongs on one of them.
    //!
    //! Two operators is the threshold, E137's rule one construct over. One link
    //! is not a chain; neither is one operator.
    use super::bailing_constructs::assert_construct;
    use super::chain_splitting::{assert_over_budget, columns};
    use super::{LINE_BUDGET, format};

    /// `vilan/macro_std/src/meta.vl`'s condition, the line the item names: 182
    /// columns joined onto one line by the reformat, and hand-wrapped over three
    /// before it.
    #[test]
    fn the_meta_vl_condition_breaks_one_operand_per_line() {
        let joined = "\t\t\t\tif text.contains(\" \") || text.contains(\"\\\"\") \
                      || text.contains(\"(\") || text.contains(\".\") \
                      || text.contains(\"+\") || text.contains(\"-\") \
                      || text.contains(\"|\") || text.contains(\":\") {";
        assert_over_budget(joined);
        assert_construct(
            "fun classify(text: str): Option<str> {\n\
             \tif text.contains(\" \") || text.contains(\"\\\"\") || text.contains(\"(\") \
             || text.contains(\".\") || text.contains(\"+\") || text.contains(\"-\") \
             || text.contains(\"|\") || text.contains(\":\") {\n\
             \t\tret None;\n\
             \t}\n\
             \tSome(text)\n\
             }\n",
            "fun classify(text: str): Option<str> {\n\
             \tif text.contains(\" \")\n\
             \t\t|| text.contains(\"\\\"\")\n\
             \t\t|| text.contains(\"(\")\n\
             \t\t|| text.contains(\".\")\n\
             \t\t|| text.contains(\"+\")\n\
             \t\t|| text.contains(\"-\")\n\
             \t\t|| text.contains(\"|\")\n\
             \t\t|| text.contains(\":\") {\n\
             \t\tret None;\n\
             \t}\n\
             \tSome(text)\n\
             }\n",
        );
    }

    /// The same file's other over-budget line, in the other position a chain
    /// reaches the width rule from: a block's TAIL expression.
    #[test]
    fn a_chain_in_tail_position_breaks_too() {
        let joined = "\tname.contains(\"(\") || name.contains(\"[\") || name.contains(\"|\") \
                      || name.contains(\"&\") || name.contains(\",\") || name.contains(\" \") \
                      || name.contains(\"*\")";
        assert_over_budget(joined);
        assert_construct(
            "fun opaque_type_text(name: str): bool {\n\
             \tname.contains(\"(\") || name.contains(\"[\") || name.contains(\"|\") \
             || name.contains(\"&\") || name.contains(\",\") || name.contains(\" \") \
             || name.contains(\"*\")\n\
             }\n",
            "fun opaque_type_text(name: str): bool {\n\
             \tname.contains(\"(\")\n\
             \t\t|| name.contains(\"[\")\n\
             \t\t|| name.contains(\"|\")\n\
             \t\t|| name.contains(\"&\")\n\
             \t\t|| name.contains(\",\")\n\
             \t\t|| name.contains(\" \")\n\
             \t\t|| name.contains(\"*\")\n\
             }\n",
        );
    }

    /// A short chain stays inline — the entry is width and nothing else.
    #[test]
    fn a_short_chain_stays_inline() {
        let source = "fun demo(a: bool, b: bool, c: bool): bool {\n\ta || b || c\n}\n";
        assert!(columns("\ta || b || c") <= LINE_BUDGET);
        assert_construct(source, source);
        // And the collapse direction: a hand-broken chain that fits joins back.
        assert_construct(
            "fun demo(a: bool, b: bool, c: bool): bool {\n\ta\n\t\t|| b\n\t\t|| c\n}\n",
            source,
        );
    }

    /// The break is at the LOWEST-precedence operator, so a tighter operator
    /// inside an operand stays on that operand's line.
    #[test]
    fn the_break_is_at_the_lowest_precedence_operator() {
        assert_construct(
            "fun demo(name: str): bool {\n\
             \tname.contains(\"(\") || name.contains(\"[\") && name.contains(\"|\") \
             || name.contains(\"&\") || name.contains(\",\") || name.contains(\" \") \
             || name.contains(\"*\")\n\
             }\n",
            "fun demo(name: str): bool {\n\
             \tname.contains(\"(\")\n\
             \t\t|| name.contains(\"[\") && name.contains(\"|\")\n\
             \t\t|| name.contains(\"&\")\n\
             \t\t|| name.contains(\",\")\n\
             \t\t|| name.contains(\" \")\n\
             \t\t|| name.contains(\"*\")\n\
             }\n",
        );
    }

    /// Operators of the SAME precedence are ONE chain however many spellings
    /// they mix, and an operand that had parentheses keeps them — the reprint
    /// reparses to the same tree, which is what the safety net checks.
    #[test]
    fn one_precedence_tier_is_one_chain_and_parentheses_survive() {
        let joined = "\tlet nested = x + 1000000000 - (y - 2000000000) + 3000000000 - z \
                      + 4000000000 - y + 5000000000 + z + 60000000;";
        assert_over_budget(joined);
        assert_construct(
            "fun demo(x: i32, y: i32, z: i32) {\n\
             \tlet nested = x + 1000000000 - (y - 2000000000) + 3000000000 - z \
             + 4000000000 - y + 5000000000 + z + 60000000;\n\
             }\n",
            "fun demo(x: i32, y: i32, z: i32) {\n\
             \tlet nested = x\n\
             \t\t+ 1000000000\n\
             \t\t- (y - 2000000000)\n\
             \t\t+ 3000000000\n\
             \t\t- z\n\
             \t\t+ 4000000000\n\
             \t\t- y\n\
             \t\t+ 5000000000\n\
             \t\t+ z\n\
             \t\t+ 60000000;\n\
             }\n",
        );
    }

    /// Formatting twice is formatting once, for every shape above — the fmt
    /// gate is a `--check` and depends on exactly this. `assert_construct`
    /// asserts it per pin; this asserts it over the whole set at once, from the
    /// UNFORMATTED side, which is where a two-pass rule would show.
    #[test]
    fn every_chain_shape_is_a_fixed_point() {
        for (source, reflows) in [
            (
                "fun a(n: str): bool {\n\tn.contains(\"(\") || n.contains(\"[\") \
                 || n.contains(\"|\") || n.contains(\"&\") || n.contains(\",\") \
                 || n.contains(\" \") || n.contains(\"*\")\n}\n",
                true,
            ),
            (
                "fun b(a: bool, b: bool, c: bool): bool {\n\ta || b || c\n}\n",
                false,
            ),
            (
                "fun c(x: i32, y: i32, z: i32) {\n\tlet n = x + 1000000000 \
                 - (y - 2000000000) + 3000000000 - z + 4000000000 - y + 5000000000 \
                 + z + 60000000;\n}\n",
                true,
            ),
            (
                "fun d(t: str): bool {\n\tif t.contains(\" \") || t.contains(\"\\\"\") \
                 || t.contains(\"(\") || t.contains(\".\") || t.contains(\"+\") \
                 || t.contains(\"-\") || t.contains(\"|\") || t.contains(\":\") \
                 {\n\t\ttrue\n\t} else {\n\t\tfalse\n\t}\n}\n",
                true,
            ),
        ] {
            let once = format(source);
            assert_eq!(
                once != source,
                reflows,
                "fixture did not reflow as expected: {once}"
            );
            assert_eq!(format(&once), once, "not a fixed point: {once}");
        }
    }
}

#[cfg(test)]
mod declines {
    //! N90: `vilan fmt --check` could not tell "clean" from "BAILED".
    //!
    //! [`format`] answers the ORIGINAL bytes on every way out — a source that
    //! does not lex, one that does not parse, a construct the printer has no
    //! rule for, a reprint the safety net threw away — so a caller comparing
    //! its answer to the file on disk sees "already formatted" in all four
    //! cases. That is how `export let x = 1;` went a whole order unformatted
    //! with `vilan fmt --check vilan/std` green over it, and how
    //! `[deprecated(..)]` did the same until an idempotency pin on one file
    //! caught it: a printer gap was invisible to the gate whose whole job is to
    //! find one.
    //!
    //! [`reprint`] is the honest half, and these pin what it says.

    use super::{
        Decline, DeclineReason, DeclinedAt, FormatOptions, Printer, decline, first_line_at, format,
        line_of, reprint,
    };
    use crate::node::Node;

    #[test]
    fn a_clean_file_reprints_and_a_reprint_is_not_a_decline() {
        let source = "fun main() {\n\tlet x = 1;\n}\n";
        assert_eq!(reprint(source), Ok(source.to_string()));
    }

    #[test]
    fn a_source_that_does_not_parse_declines_where_format_stayed_silent() {
        let source = "fun main() {\n\tlet x = ;\n}\n";
        // The silence the item is about: `format` hands back exactly what it
        // was given, which a caller reads as "already formatted".
        assert_eq!(format(source), source);
        let declined = reprint(source).expect_err("a source that does not parse declines");
        assert_eq!(declined.reason, DeclineReason::DoesNotParse);
        assert_eq!(declined.sentence(), "it does not parse");
    }

    #[test]
    fn a_source_that_does_not_lex_declines_too() {
        // An unterminated string: the lexer, not the parser, is what refuses.
        let source = "fun main() {\n\tlet x = \"open;\n}\n";
        assert_eq!(format(source), source);
        let declined = reprint(source).expect_err("a source that does not lex declines");
        assert_eq!(declined.reason, DeclineReason::DoesNotLex);
        assert_eq!(declined.sentence(), "it does not lex");
    }

    #[test]
    fn a_printer_gap_is_recorded_with_the_span_of_what_it_met() {
        // The bail set is EMPTY today (`parse_differential::
        // formatter_never_silently_bails` holds it there), so the gap is
        // PLANTED rather than found: `Node::Error` is a variant no printer arm
        // handles and no clean parse produces. What is under test is not which
        // construct is missing — it is that the printer RECORDS one, with the
        // span a tool needs to name it. A bare `bailed: bool` could not.
        let source = "fun main() {\n\tlet x = 1;\n}\n";
        let mut printer = Printer::new(source, FormatOptions::default());
        // The span of `let x = 1;` on line 2, so the recorded construct is one
        // a reader can go and look at.
        let start = source.find("let x").expect("the fixture's second line");
        let span = (start..start + "let x = 1;".len()).into();
        printer.print_expr(&(Node::Error, span));
        assert_eq!(
            printer.declined,
            Some(DeclinedAt {
                reason: DeclineReason::NoRule,
                span: Some(span)
            })
        );

        let declined = decline(source, DeclineReason::NoRule, Some(span));
        assert_eq!(
            declined,
            Decline {
                reason: DeclineReason::NoRule,
                construct: "let x = 1;".to_string(),
                line: Some(2),
            }
        );
        assert_eq!(
            declined.sentence(),
            "the printer has no rule for this construct yet: `let x = 1;`"
        );
    }

    #[test]
    fn a_probe_leaves_no_decline_behind() {
        // The seam probes render and take the rendering back out, and the bail
        // flag went with it. It still does, now that the flag carries a span:
        // a probe that met a gap must not make the whole file decline.
        let source = "fun main() {\n\tlet x = 1;\n}\n";
        let mut printer = Printer::new(source, FormatOptions::default());
        let start = source.find("let x").expect("the fixture's second line");
        let span = (start..start + "let x = 1;".len()).into();
        assert!(!printer.expr_spans_lines(&(Node::Error, span)));
        assert_eq!(printer.declined, None, "a probe leaves no trace");
    }

    #[test]
    fn the_construct_a_decline_names_is_one_line_of_the_source() {
        let source = "fun one() {\n}\n\nfun two() {\n}\n";
        let span = (0..source.len()).into();
        // The first line, trimmed — not the whole item, which would print a
        // screenful into a tool's output.
        assert_eq!(first_line_at(source, span), "fun one() {");
        let second = source.find("fun two").expect("the second item");
        assert_eq!(line_of(source, (second..source.len()).into()), 4);
    }
}

#[cfg(test)]
mod reprint_safety_net {
    //! E209: the token-stream net is not the whole contract.
    //!
    //! [`verify_reprint`]'s check (a) compares two NORMALIZED streams, and
    //! three of [`normalize`]'s canonicalizations are deletions — that is what
    //! lets the printer write a trailing comma in or out. The same latitude
    //! lets a printer bug through: `fun main() {,}` normalizes to
    //! `fun main() {}`, satisfies (a), and does not parse. N108 shipped a
    //! `const { … }` statement with no `;` and was caught only because that
    //! loss happened to be visible to (a).
    //!
    //! So the printer reads its own output back. These pins plant the bug (a)
    //! cannot see and hold the decline it now produces.

    use super::{
        Decline, DeclineReason, code_tokens, code_tokens_spanned, normalize, reprint,
        verify_reprint,
    };

    /// The planted printer bug: what the printer WOULD have written, handed to
    /// the safety net in place of its own output. The bug is planted rather
    /// than found because the printer has no such gap today — and a pin that
    /// waits for one to appear pins nothing.
    pub(super) fn net(source: &str, planted: &str) -> Result<(), Decline> {
        let tokens = code_tokens_spanned(source).expect("the fixture lexes");
        verify_reprint(source, &tokens, planted)
    }

    #[test]
    fn a_planted_stray_comma_slips_the_token_net_and_is_caught_by_the_re_read() {
        let source = "fun main() {}\n";
        let planted = "fun main() {,}\n";
        // NON-VACUITY, asserted rather than assumed: check (a) — the only
        // check there was — accepts this output. `drop_trailing_commas` takes
        // the stray comma out of the reprint's stream, so the two streams are
        // the same stream and the net has nothing to report.
        assert_eq!(
            normalize(code_tokens(planted).expect("the planted output lexes")),
            normalize(code_tokens(source).expect("the fixture lexes")),
            "the plant must pass the token net, or it pins nothing"
        );
        let declined = net(source, planted).expect_err("the re-read must decline");
        assert_eq!(declined.reason, DeclineReason::ReprintDoesNotParse);
        assert_eq!(declined.construct, "fun main() {,}");
        // The line is withheld: it would be a line of a text the reader cannot
        // see, and `file:1` would send them to the wrong place in the file
        // they can.
        assert_eq!(declined.line, None);
        assert_eq!(
            declined.sentence(),
            "reprinting it produced text that is not a Vilan file, so the reprint \
             was thrown away (the formatter's own safety net): the printer's output \
             reads `fun main() {,}` where it stops being readable"
        );
    }

    #[test]
    fn the_construct_a_reprint_decline_names_is_the_output_line_that_stopped_parsing() {
        // The defect is on the THIRD line of the plant, and that is the line
        // the decline names — not the file's first item, and not the whole
        // output.
        let source = "fun main() {\n\tlet x = 1;\n\tlet y = [x];\n}\n";
        let planted = "fun main() {\n\tlet x = 1;\n\tlet y = [x,,];\n}\n";
        let declined = net(source, planted).expect_err("the re-read must decline");
        assert_eq!(declined.reason, DeclineReason::ReprintDoesNotParse);
        assert_eq!(declined.construct, "let y = [x,,];");
    }

    #[test]
    fn a_planted_output_that_does_not_lex_takes_the_same_reason() {
        // An unterminated string: the LEXER refuses, so there is no stream to
        // compare at all. That is E209's class too — the printer wrote
        // something that is not a Vilan file — and it must not be reported as
        // a token drift the net never actually measured.
        let source = "fun main() {\n\tlet x = \"ok\";\n}\n";
        let planted = "fun main() {\n\tlet x = \"ok;\n}\n";
        let declined = net(source, planted).expect_err("an unlexable output declines");
        assert_eq!(declined.reason, DeclineReason::ReprintDoesNotParse);
        assert_eq!(declined.construct, "let x = \"ok;");
    }

    #[test]
    fn a_token_drift_keeps_its_own_reason() {
        // The pre-existing net still answers first: a plant that CHANGES the
        // token stream is `WouldChangeTheCode`, not the new reason, however
        // badly it parses.
        let source = "fun main() {\n\tlet x = 1;\n}\n";
        let planted = "fun main() {\n\tlet x = 2;\n}\n";
        let declined = net(source, planted).expect_err("a token drift declines");
        assert_eq!(declined.reason, DeclineReason::WouldChangeTheCode);
    }

    #[test]
    fn the_printers_real_output_passes_both_checks() {
        // The check that matters for every other file in the tree: the real
        // printer's real output is a Vilan file, so nothing declines here and
        // the second parse costs correctness nothing.
        let source = "import std::io::print;\n\nfun main() {\n\tprint(\"hi\");\n}\n";
        assert_eq!(reprint(source), Ok(source.to_string()));
        let formatted = reprint("fun  main( ) {\n let x=1;\n}\n").expect("reprints");
        assert_eq!(formatted, "fun main() {\n\tlet x = 1;\n}\n");
    }
}

#[cfg(test)]
mod divergence_location {
    //! E210: the net's decline named the WRONG construct.
    //!
    //! `WouldChangeTheCode` had no span — it compares two whole token streams —
    //! so it reported the file's FIRST ITEM. On kolt's `client.vl` that was
    //! line 7, an ordinary `import`, thirty lines and one whole grammar away
    //! from the `const { … };` whose terminator the printer had lost; the
    //! investigation it sent off was N108's.
    //!
    //! The two streams are bisected instead, and the decline names the line
    //! the reprint stops agreeing with the file on.

    use super::super::formatter::reprint_safety_net::net;
    use super::{DeclineReason, code_tokens, code_tokens_spanned, diverging_span, normalize};

    /// N108's repro, and the output the printer produced before the fix: the
    /// `const { … }` expression statement printed with no terminator.
    const N108_SOURCE: &str = "const {\n\tlet _unused = 1;\n};\n\nfun main() {}\n";
    const N108_PRINTED: &str = "const {\n\tlet _unused = 1;\n}\n\nfun main() {}\n";

    #[test]
    fn n108s_lost_terminator_is_named_at_the_line_that_lost_it() {
        let declined = net(N108_SOURCE, N108_PRINTED).expect_err("the loss is a token drift");
        assert_eq!(declined.reason, DeclineReason::WouldChangeTheCode);
        // The `};` on line 3 — the construct, not the bare `;` the diverging
        // token is, and not the `const {` on line 1 that opens the file's
        // first item.
        assert_eq!(declined.construct, "};");
        assert_eq!(declined.line, Some(3));
        assert_eq!(
            declined.sentence(),
            "reprinting it would have changed the code at this line, so the reprint \
             was thrown away (the formatter's own safety net): `};`"
        );
    }

    #[test]
    fn the_first_item_is_no_longer_the_answer() {
        // The regression guard for what E210 removed. A file whose first item
        // is an import — kolt's shape — with the loss far below it: the old
        // net reported the import's line, which is what sent the reader into
        // the wrong grammar.
        let source = "import std::io::print;\n\nfun main() {\n\tprint(\"hi\");\n}\n\nconst {\n\tlet _unused = 1;\n};\n";
        let printed = "import std::io::print;\n\nfun main() {\n\tprint(\"hi\");\n}\n\nconst {\n\tlet _unused = 1;\n}\n";
        let declined = net(source, printed).expect_err("the loss is a token drift");
        assert_eq!(declined.line, Some(9));
        assert_eq!(declined.construct, "};");
    }

    #[test]
    fn a_divergence_below_an_accepted_reordering_is_located_past_it() {
        // The case the RAW streams cannot answer. The net deliberately accepts
        // the printer sorting a top-level import run, so the raw streams part
        // company at line 1 — legitimately. The bug is on line 7, and counting
        // from the END of the stream walks past the reordering to reach it.
        let source = "import std::json;\nimport std::io::print;\n\nfun main() {\n\tprint(\"hi\");\n}\n\nconst {\n\tlet _unused = 1;\n};\n";
        let printed = "import std::io::print;\nimport std::json;\n\nfun main() {\n\tprint(\"hi\");\n}\n\nconst {\n\tlet _unused = 1;\n}\n";
        // The reordering really is one the net accepts on its own: the same
        // reprint with the terminator kept verifies clean.
        let sorted_only = "import std::io::print;\nimport std::json;\n\nfun main() {\n\tprint(\"hi\");\n}\n\nconst {\n\tlet _unused = 1;\n};\n";
        assert_eq!(
            net(source, sorted_only),
            Ok(()),
            "the import reordering alone must pass the net, or this pin measures the wrong thing"
        );
        let declined = net(source, printed).expect_err("the loss is a token drift");
        assert_eq!(declined.line, Some(10));
        assert_eq!(declined.construct, "};");
    }

    #[test]
    fn a_reprint_with_an_extra_token_is_named_at_the_files_last_line() {
        // Nothing in the source diverges — the reprint simply runs on past its
        // end — so the answer is where the extra output begins.
        let source = "fun main() {}\n";
        let printed = "fun main() {}\nfun extra() {}\n";
        let declined = net(source, printed).expect_err("an extra item is a token drift");
        assert_eq!(declined.reason, DeclineReason::WouldChangeTheCode);
        assert_eq!(declined.construct, "fun main() {}");
        assert_eq!(declined.line, Some(1));
    }

    #[test]
    fn a_reordering_above_and_canonicalizations_below_do_not_defeat_the_location() {
        // B671: kolt's task table - an import run the printer sorts at the top,
        // the lost `;` at line 12, and below it a dropped trailing comma and a
        // declaration head's markers swapped into THE order. The prefix, the
        // suffix and the deletion alignments each need the canonicalization to
        // be on one side only, so none applied, and the fallback named the
        // first token the canonicalization moved: line 1, the import.
        let source = "import std::io::print;\nimport std::hash_map::HashMap;\n\n\
                      fun note(held: HashMap<i32, str>, id: i32, found: Option<str>) {\n\
                      \tmatch found {\n\
                      \t\tSome(let text) => held.insert(id, text),\n\
                      \t\tNone => held.remove(id),\n\
                      \t}; \n\
                      }\n\n\
                      [resource]\n[internal(\"x\")]\nstruct Foo {\n\ta: i32,\n}\n";
        let printed = "import std::hash_map::HashMap;\nimport std::io::print;\n\n\
                       fun note(held: HashMap<i32, str>, id: i32, found: Option<str>) {\n\
                       \tmatch found {\n\
                       \t\tSome(let text) => held.insert(id, text),\n\
                       \t\tNone => held.remove(id)\n\
                       \t}\n\
                       }\n\n\
                       [internal(\"x\")]\n[resource]\nstruct Foo {\n\ta: i32\n}\n";
        let declined = net(source, printed).expect_err("the loss is a token drift");
        assert_eq!(declined.construct, "};");
        assert_eq!(declined.line, Some(8));
    }

    #[test]
    fn a_divergence_with_nothing_to_align_is_named_inside_its_own_item() {
        // The fallback no longer reaches for the file's first moved token: a
        // divergence inside an item that canonicalizes on both sides of it is
        // named at that item's first moved token, never at an earlier item.
        let source = "import std::io::print;\nimport std::hash_map::HashMap;\n\n\
                      fun other(a: i32,): i32 {\n\ta\n}\n\n\
                      [resource]\n[internal(\"x\")]\nstruct Foo {\n\ta: i32,\n\tb: i32,\n}\n";
        let printed = "import std::hash_map::HashMap;\nimport std::io::print;\n\n\
                       fun other(a: i32): i32 {\n\ta\n}\n\n\
                       [internal(\"x\")]\n[resource]\nstruct Foo {\n\ta: i32\n}\n";
        let declined = net(source, printed).expect_err("a lost field is a token drift");
        assert!(
            declined.line.is_some_and(|line| line >= 8),
            "the struct's lines, not the imports or `other`: {declined:?}"
        );
    }

    #[test]
    fn the_bisect_is_over_the_normalized_streams() {
        // Directly: an insignificant trailing comma the file wrote and the
        // reprint dropped is NOT a divergence, so the bisect must not see one
        // there. The streams differ only at the `2`.
        let source = "fun main() {\n\tlet x = [1,];\n\tlet y = 2;\n}\n";
        let printed = "fun main() {\n\tlet x = [1];\n\tlet y = 3;\n}\n";
        let written = code_tokens_spanned(source).expect("the fixture lexes");
        let canonical_source = normalize(written.iter().map(|(token, _)| token.clone()).collect());
        let canonical_reprint = normalize(code_tokens(printed).expect("the planted output lexes"));
        let span = diverging_span(&written, &canonical_source, &canonical_reprint)
            .expect("a divergence has a span");
        assert_eq!(&source[span.into_range()], "2");
    }
}

#[cfg(test)]
mod comment_wrapping {
    //! E205 end to end: `[fmt] wrap_comments` through [`reprint_with`].
    //!
    //! The unit rules live beside the filler in
    //! [`super::comment_reflow`]; what these pin is the printer's half — that
    //! the knob reaches the output, that the paragraph GROUPING is the one a
    //! reader sees, and above all that every kind of comment on the
    //! never-reflow list comes out BYTE-IDENTICAL with the knob on.
    //!
    //! Every fixture asserts its own canonicality first (`reprint` answers the
    //! source unchanged), so "byte-identical under the knob" cannot be
    //! satisfied by a fixture that was going to be rewritten anyway.

    use super::{
        Decline, DeclineReason, FormatOptions, LINE_BUDGET, decline, reprint, reprint_with,
    };

    /// The knob on.
    const ON: FormatOptions = FormatOptions {
        wrap_comments: true,
        comment_width: super::DEFAULT_COMMENT_WIDTH,
    };

    /// Formats `source` with the knob on, asserting first that the fixture is
    /// already canonical — so a byte-identity claim is about the REFLOW and
    /// not about the rest of the printer.
    fn wrapped(source: &str) -> String {
        assert_eq!(
            reprint(source).as_deref(),
            Ok(source),
            "the fixture must be canonical already"
        );
        reprint_with(source, ON).expect("the fixture reprints")
    }

    /// The whole never-reflow list, each entry a canonical file whose comment
    /// must survive the knob byte for byte.
    fn survives_byte_identical(source: &str) {
        assert_eq!(wrapped(source), source);
        // And idempotent: a second pass over the answer changes nothing.
        assert_eq!(reprint_with(source, ON).as_deref(), Ok(source));
    }

    #[test]
    fn with_the_key_off_the_formatter_is_byte_for_byte_what_it_was() {
        // The first thing to pin, and the promise the default rests on: with
        // `wrap_comments` unset, a comment far past the budget is left exactly
        // where its author left it, and the answer is `reprint`'s own.
        let source = "// this comment runs a very long way past the hundred-column budget the printer lays code out to, and it stays exactly as written\nfun main() {}\n";
        assert_eq!(reprint(source).as_deref(), Ok(source));
        assert_eq!(
            reprint_with(source, FormatOptions::default()),
            reprint(source)
        );
    }

    #[test]
    fn a_prose_paragraph_is_filled_and_the_fill_is_idempotent() {
        let source = "// the formatter has laid code out to a width since the day it existed and left every comment exactly as typed\n// which is\n// the asymmetry this closes\nfun main() {}\n";
        let once = wrapped(source);
        assert_eq!(
            once,
            "// the formatter has laid code out to a width since the day it existed and left every comment\n// exactly as typed which is the asymmetry this closes\nfun main() {}\n"
        );
        assert_eq!(
            reprint_with(&once, ON).as_deref(),
            Ok(once.as_str()),
            "the fill must be idempotent"
        );
    }

    #[test]
    fn a_doc_comment_paragraph_is_filled_at_its_own_marker() {
        let source = "/// what this function does, said at enough length that it runs past the budget the printer lays code out to, and then some\nfun main() {}\n";
        let filled = wrapped(source);
        assert!(
            filled
                .lines()
                .filter(|line| line.starts_with("///"))
                .count()
                == 2,
            "{filled}"
        );
        assert!(filled.lines().all(|line| line.chars().count() <= 100));
    }

    #[test]
    fn a_comment_inside_a_block_fills_to_the_narrower_budget() {
        // One tab of indentation is four columns off the budget, and the fill
        // has to measure the line it is actually printing.
        let source = "fun main() {\n\t// a comment inside a block has four fewer columns to work with than one at the top level, and the fill has to know that\n\tlet x = 1;\n}\n";
        let filled = wrapped(source);
        assert!(
            filled.lines().all(|line| line.chars().count()
                + 3 * line.chars().take_while(|c| *c == '\t').count()
                <= 100),
            "{filled}"
        );
    }

    #[test]
    fn a_narrower_comment_width_is_the_one_the_fill_uses() {
        // E215's R1, and the whole point of the key: the SAME paragraph, the
        // same knob, two widths — and the answers differ. The default is the
        // code width, so `AT_84` is what a package that writes prose narrower
        // than its code gets, and nothing else moves with it.
        const AT_84: FormatOptions = FormatOptions {
            wrap_comments: true,
            comment_width: 84,
        };
        let source = concat!(
            "// the formatter has laid code out to a width since the day it existed and ",
            "left every comment exactly as typed\n",
            "// which is the asymmetry this closes\nfun main() {}\n"
        );
        let at_default = reprint_with(source, ON).expect("the fixture reprints");
        let at_84 = reprint_with(source, AT_84).expect("the fixture reprints");
        assert_ne!(
            at_84, at_default,
            "a width other than the code width must reach the output"
        );
        assert_eq!(
            at_84,
            concat!(
                "// the formatter has laid code out to a width since the day it existed and left\n",
                "// every comment exactly as typed which is the asymmetry this closes\n",
                "fun main() {}\n"
            )
        );
        assert!(
            at_84
                .lines()
                .filter(|line| line.starts_with("//"))
                .all(|line| line.chars().count() <= 84),
            "{at_84}"
        );
        // Wider than 84 somewhere, or the two widths would be the same claim.
        assert!(
            at_default
                .lines()
                .filter(|line| line.starts_with("//"))
                .any(|line| line.chars().count() > 84),
            "{at_default}"
        );
        assert_eq!(
            reprint_with(&at_84, AT_84).as_deref(),
            Ok(at_84.as_str()),
            "the fill at a declared width must be idempotent"
        );
    }

    #[test]
    fn the_declared_width_is_measured_at_the_comment_s_own_indentation() {
        // The indentation comes off the COMMENT width, not off the code
        // width — otherwise a nested paragraph in an 84-column package would
        // be filled to 96.
        const AT_84: FormatOptions = FormatOptions {
            wrap_comments: true,
            comment_width: 84,
        };
        let source = concat!(
            "fun main() {\n\t// a comment inside a block has four fewer columns to work ",
            "with than one at the top level, and the fill has to know that\n\tlet x = 1;\n}\n"
        );
        let filled = reprint_with(source, AT_84).expect("the fixture reprints");
        assert!(
            filled
                .lines()
                .filter(|line| line.trim_start().starts_with("//"))
                .all(|line| line.chars().count()
                    + 3 * line.chars().take_while(|c| *c == '\t').count()
                    <= 84),
            "{filled}"
        );
        assert_ne!(
            filled,
            reprint_with(source, ON).expect("the fixture reprints"),
            "the nested paragraph must move with the declared width too"
        );
    }

    #[test]
    fn the_default_width_is_the_code_width_and_the_knob_still_gates_it() {
        // R1's default, pinned as an identity rather than as a number that
        // happens to match: the options a package with no `comment_width` gets
        // fill exactly as E205 shipped. And the width alone changes nothing —
        // `wrap_comments` is still the gate.
        assert_eq!(
            FormatOptions::default().comment_width,
            LINE_BUDGET,
            "the default comment width is the code width"
        );
        let source = concat!(
            "// this comment runs a very long way past the eighty-four-column width std ",
            "writes its prose to, and stays exactly as written\nfun main() {}\n"
        );
        let narrow_but_off = FormatOptions {
            wrap_comments: false,
            comment_width: 84,
        };
        assert_eq!(reprint_with(source, narrow_but_off).as_deref(), Ok(source));
    }

    #[test]
    fn a_fence_survives_byte_identical() {
        survives_byte_identical(
            "// an example, and the fence is verbatim by definition:\n// ```\n// let x = 1;\n// ```\nfun main() {}\n",
        );
    }

    #[test]
    fn a_list_survives_byte_identical() {
        // Each item is a line; joining two of them would make one item.
        survives_byte_identical(
            "// the three reasons, and not one of them may be joined to the next:\n// - the first, which is long enough on its own to tempt a filler into it\n// - the second\n// - the third\nfun main() {}\n",
        );
    }

    #[test]
    fn an_ordered_list_and_a_hanging_indent_survive_byte_identical() {
        survives_byte_identical(
            "// 1. the first item, written long enough that a filler would want to pull the\n//    continuation up into it\n// 2. the second\nfun main() {}\n",
        );
    }

    #[test]
    fn a_table_survives_byte_identical() {
        survives_byte_identical(
            "// | name | what it does |\n// | ---- | ------------ |\n// | fmt | lays the code out to a width, and now the comments too when asked |\nfun main() {}\n",
        );
    }

    #[test]
    fn a_heading_survives_byte_identical() {
        survives_byte_identical(
            "// # The section this file is about\n// and the prose under it, which is long enough that a filler would pull the heading into it given the chance\nfun main() {}\n",
        );
    }

    #[test]
    fn a_block_quote_survives_byte_identical() {
        survives_byte_identical(
            "// > the owner's words, quoted, and the line breaks in a quotation belong to whoever wrote it\n// > and not to this formatter\nfun main() {}\n",
        );
    }

    #[test]
    fn an_aligned_column_run_survives_byte_identical() {
        // Two or more interior spaces is the rule that catches aligned
        // columns, hand-laid tables and ASCII drawings in one.
        survives_byte_identical(
            "// node     the default host, and the one every example is written against\n// deno     the second\n// browser  the third\nfun main() {}\n",
        );
    }

    #[test]
    fn a_toolchain_directive_survives_byte_identical() {
        // A directive is READ by a tool, so its line structure is a contract.
        survives_byte_identical(
            "// witness: the emitted bytes that carry this program's claim, at enough length to be past the budget\nfun main() {}\n",
        );
        survives_byte_identical(
            "// witness-absent: the bytes this program's claim says are not in the golden at all, which is a long sentence\nfun main() {}\n",
        );
        survives_byte_identical(
            "// GENERATED(mime-table): from crates/vilan-core/tests/mime-table.tsv, itself derived from the mime-db registry\nfun main() {}\n",
        );
    }

    #[test]
    fn commented_out_code_survives_byte_identical() {
        survives_byte_identical(
            "// let total = rows.iter().filter(|row| row.enabled).map(|row| row.weight).sum();\n// print(total);\nfun main() {}\n",
        );
        survives_byte_identical("// match value {\n// \tSome(let x) => x,\n// }\nfun main() {}\n");
    }

    #[test]
    fn a_trailing_comment_is_never_reflowed() {
        // A different emission path entirely — a trailing comment rides on the
        // statement's own line — and the knob must not reach it.
        survives_byte_identical(
            "fun main() {\n\tlet x = 1; // what this binding is for, said at enough length to run well past the budget the printer keeps\n}\n",
        );
    }

    #[test]
    fn a_license_header_survives_byte_identical() {
        survives_byte_identical(
            "// Copyright (c) 2026 the vilan authors. All rights reserved, and a legal notice's line breaks are the licence's\n// SPDX-License-Identifier: MIT OR Apache-2.0\nfun main() {}\n",
        );
    }

    #[test]
    fn a_blank_comment_line_breaks_the_paragraph_and_survives() {
        // A bare `//` is a paragraph break written INSIDE a comment block: it
        // is never a line to re-fill, and the halves fill independently.
        let source = "// the first paragraph, which is long enough that the filler will take it and re-lay it across two lines of its own\n//\n// the second\nfun main() {}\n";
        let filled = wrapped(source);
        assert!(filled.contains("\n//\n"), "the break survives: {filled}");
        assert!(filled.contains("// the second\n"), "{filled}");
        assert_eq!(
            reprint_with(&filled, ON).as_deref(),
            Ok(filled.as_str()),
            "idempotent"
        );
    }

    #[test]
    fn a_long_url_and_a_long_code_span_are_never_broken() {
        let source = "// the reference is https://example.com/a/path/long/enough/that/it/alone/exceeds/the/whole/budget/on/its/own and the rest follows\nfun main() {}\n";
        let filled = wrapped(source);
        assert!(
            filled.contains(
                "https://example.com/a/path/long/enough/that/it/alone/exceeds/the/whole/budget/on/its/own"
            ),
            "{filled}"
        );
        let span = "// the name is `a code span written long enough that the whole of it will not fit inside one line's budget` and then some more words\nfun main() {}\n";
        let filled = wrapped(span);
        assert!(
            filled.contains(
                "`a code span written long enough that the whole of it will not fit inside one line's budget`"
            ),
            "{filled}"
        );
    }

    #[test]
    fn the_comments_riding_with_an_export_marker_are_filled_too() {
        // E181 takes these out of the comment stream so they travel to the
        // marker's slot; they are a paragraph like any other and the knob must
        // not have a hole there.
        let source = "// the module comment for this file, written long enough that the filler has something to do with it here\nexport *;\n\nfun main() {}\n";
        let filled = wrapped(source);
        assert!(
            filled.lines().filter(|line| line.starts_with("//")).count() == 2,
            "{filled}"
        );
        assert_eq!(
            reprint_with(&filled, ON).as_deref(),
            Ok(filled.as_str()),
            "idempotent"
        );
    }

    #[test]
    fn the_words_in_order_net_declines_by_name() {
        // The net's own decline, shaped as N90's pins shape one: the filler
        // cannot be made to fail from a source (the words-in-order property
        // holds by construction — `comment_reflow::safety_net` plants a broken
        // filler to prove the net catches one), so what is pinned here is what
        // a tool is told when it does.
        let source = "// the comment this would have rewritten\nfun main() {}\n";
        let span = (0..source.find('\n').expect("the first line")).into();
        let declined = decline(source, DeclineReason::ReflowChangedTheWords, Some(span));
        assert_eq!(
            declined,
            Decline {
                reason: DeclineReason::ReflowChangedTheWords,
                construct: "// the comment this would have rewritten".to_string(),
                line: Some(1),
            }
        );
        assert_eq!(
            declined.sentence(),
            "re-filling this comment to the line width would have changed its WORDS, \
             so nothing was rewritten (`[fmt] wrap_comments`, and the formatter's own \
             safety net): `// the comment this would have rewritten`"
        );
    }
}

#[cfg(test)]
mod hole_call_layout {
    //! E314: a long CALL inside an element-body hole. The arguments take a
    //! line each with a trailing comma and the `)` at the hole's indent; a list
    //! literal's tuples come apart together, never one cut open while its
    //! sibling stays whole; an element literal is never cut mid-literal because
    //! the line ran out; the chain link after a call that broke goes on its own
    //! line one level under the hole's indent, the `css { .. }` operand keeping
    //! its block layout. (E321 later lifted the hole-only gate; the same layout
    //! now runs everywhere - see `argument_layout`.)
    use super::bailing_constructs::assert_construct;
    use super::chain_splitting::assert_over_budget;
    use super::format;

    /// The kolt `prefs.vl` shape (rules 1-5): arguments one per line, the list
    /// one tuple per line with each element literal whole, `)` at the hole's
    /// indent, the `.styled(..)` link on its own line one level under it.
    #[test]
    fn a_long_call_in_a_hole_breaks_one_argument_per_line() {
        assert_construct(
            "fun demo(): View {\n\
             \t<div>\n\
             \t\t<div .styled(css { .ghost(); })>\"Sidebar visibility\"</div>\n\
             \t\t{select_component(\"sidebar_collapsed\", ListCell::of([(<span>\"Shown\"</span>, false), (<span>\"Hidden\"</span>, true)]), get_prefs().sidebar_collapsed.commit_signal()).styled(const button_style(Theme::primary_a()) + css {\n\
             \t\t\tappearance(\"none\");\n\
             \t\t\twidth(size(32));\n\
             \t\t\t.paint_ink1();\n\
             \t\t})}\n\
             \t</div>\n\
             }\n",
            "fun demo(): View {\n\
             \t<div>\n\
             \t\t<div .styled(css { .ghost(); })>\"Sidebar visibility\"</div>\n\
             \t\t{select_component(\n\
             \t\t\t\"sidebar_collapsed\",\n\
             \t\t\tListCell::of([\n\
             \t\t\t\t(<span>\"Shown\"</span>, false),\n\
             \t\t\t\t(<span>\"Hidden\"</span>, true),\n\
             \t\t\t]),\n\
             \t\t\tget_prefs().sidebar_collapsed.commit_signal(),\n\
             \t\t)\n\
             \t\t\t.styled(const button_style(Theme::primary_a()) + css {\n\
             \t\t\t\tappearance(\"none\");\n\
             \t\t\t\twidth(size(32));\n\
             \t\t\t\t.paint_ink1();\n\
             \t\t\t})}\n\
             \t</div>\n\
             }\n",
        );
    }

    /// A call in a hole that fits the line stays inline.
    #[test]
    fn a_hole_call_that_fits_the_line_stays_inline() {
        assert_construct(
            "fun demo(): View {\n\
             \t<div>\n\
             \t\t{select_component(\"sidebar\", ListCell::of([(<span>\"Shown\"</span>, false)]), sig())}\n\
             \t\t{pick(\"a\", [(<b>\"x\"</b>, 1), (<b>\"y\"</b>, 2)]).styled(button)}\n\
             \t</div>\n\
             }\n",
            "fun demo(): View {\n\
             \t<div>\n\
             \t\t{select_component(\"sidebar\", ListCell::of([(<span>\"Shown\"</span>, false)]), sig())}\n\
             \t\t{pick(\"a\", [(<b>\"x\"</b>, 1), (<b>\"y\"</b>, 2)]).styled(button)}\n\
             \t</div>\n\
             }\n",
        );
    }

    /// When only the chain link pushes the line over, the link takes its own line
    /// and the call keeps its arguments inline.
    #[test]
    fn a_link_that_only_just_overflows_takes_its_own_line_and_no_argument_breaks() {
        assert_construct(
            "fun demo(): View {\n\
             \t<div>\n\
             \t\t{select_component(\"sidebar\", ListCell::of([(<span>\"Shown\"</span>, false)]), sig()).styled(button)}\n\
             \t\t{pick(\"a\", [(<b>\"x\"</b>, 1), (<b>\"y\"</b>, 2)])}\n\
             \t</div>\n\
             }\n",
            "fun demo(): View {\n\
             \t<div>\n\
             \t\t{select_component(\"sidebar\", ListCell::of([(<span>\"Shown\"</span>, false)]), sig())\n\
             \t\t\t.styled(button)}\n\
             \t\t{pick(\"a\", [(<b>\"x\"</b>, 1), (<b>\"y\"</b>, 2)])}\n\
             \t</div>\n\
             }\n",
        );
    }

    /// Not a chain: the call alone breaks its arguments.
    #[test]
    fn a_plain_long_call_in_a_hole_breaks_without_a_chain() {
        assert_construct(
            "fun demo(): View {\n\
             \t<div>\n\
             \t\t{install_row(\"macOS / Linux\", \"curl -fsSL https://github.com/vilan-lang/vilan/releases/latest/download/install.sh | sh\", copy)}\n\
             \t</div>\n\
             }\n",
            "fun demo(): View {\n\
             \t<div>\n\
             \t\t{install_row(\n\
             \t\t\t\"macOS / Linux\",\n\
             \t\t\t\"curl -fsSL https://github.com/vilan-lang/vilan/releases/latest/download/install.sh | sh\",\n\
             \t\t\tcopy,\n\
             \t\t)}\n\
             \t</div>\n\
             }\n",
        );
    }

    /// Siblings alike: when one tuple has to come apart, its sibling does too.
    #[test]
    fn sibling_tuples_come_apart_together() {
        assert_construct(
            "fun demo(): View {\n\
             \t<div>\n\
             \t\t{pick(\"a\", ListCell::of([(<span>\"Shown\"</span>, false), (<span>\"Hidden with a label that is quite a bit longer than its sibling,\"</span>, true)]), more())}\n\
             \t</div>\n\
             }\n",
            "fun demo(): View {\n\
             \t<div>\n\
             \t\t{pick(\n\
             \t\t\t\"a\",\n\
             \t\t\tListCell::of([\n\
             \t\t\t\t(\n\
             \t\t\t\t\t<span>\"Shown\"</span>,\n\
             \t\t\t\t\tfalse\n\
             \t\t\t\t),\n\
             \t\t\t\t(\n\
             \t\t\t\t\t<span>\"Hidden with a label that is quite a bit longer than its sibling,\"</span>,\n\
             \t\t\t\t\ttrue\n\
             \t\t\t\t),\n\
             \t\t\t]),\n\
             \t\t\tmore(),\n\
             \t\t)}\n\
             \t</div>\n\
             }\n",
        );
    }

    /// A comment among the arguments attaches above the argument it precedes.
    #[test]
    fn a_comment_between_arguments_attaches_to_the_next_argument() {
        assert_construct(
            "fun demo(): View {\n\
             \t<div>\n\
             \t\t{select_component(\"sidebar_collapsed_with_a_long_name\", ListCell::of([(<span>\"Shown\"</span>, false), (<span>\"Hidden\"</span>, true)]), // note\n\
             \t\tget_prefs().sidebar_collapsed.commit_signal())}\n\
             \t</div>\n\
             }\n",
            "fun demo(): View {\n\
             \t<div>\n\
             \t\t{select_component(\n\
             \t\t\t\"sidebar_collapsed_with_a_long_name\",\n\
             \t\t\tListCell::of([\n\
             \t\t\t\t(<span>\"Shown\"</span>, false),\n\
             \t\t\t\t(<span>\"Hidden\"</span>, true),\n\
             \t\t\t]),\n\
             \t\t\t// note\n\
             \t\t\tget_prefs().sidebar_collapsed.commit_signal(),\n\
             \t\t)}\n\
             \t</div>\n\
             }\n",
        );
    }

    /// A lone argument that is still too wide on a line of its own gains nothing
    /// from the split: the call stays as written.
    #[test]
    fn a_lone_wide_argument_does_not_split() {
        let source = "fun demo(): View {\n\t<div>\n\t\t{pt(\"A single long string argument that cannot fit on any line whatsoever, it is just far far far too wide for the budget\")}\n\t</div>\n}\n";
        assert_over_budget(source.lines().nth(2).unwrap().trim());
        assert_construct(source, source);
    }

    /// Outside markup the same call lays out the same way (E321): the
    /// argument-per-line layout is not the hole's alone.
    #[test]
    fn the_same_call_outside_markup_breaks_the_same_way() {
        let source = "fun demo() {\n\tlet picked = select_component(\"sidebar_collapsed\", ListCell::of([(1, false), (2, true), (3, true)]), get_prefs().sidebar_collapsed.commit_signal());\n}\n";
        assert_over_budget(source.lines().nth(1).unwrap().trim());
        assert_construct(
            source,
            "fun demo() {\n\
             \tlet picked = select_component(\n\
             \t\t\"sidebar_collapsed\",\n\
             \t\tListCell::of([\n\
             \t\t\t(1, false),\n\
             \t\t\t(2, true),\n\
             \t\t\t(3, true),\n\
             \t\t]),\n\
             \t\tget_prefs().sidebar_collapsed.commit_signal(),\n\
             \t);\n\
             }\n",
        );
    }

    /// No element literal is cut with its open tag on one line and its text on
    /// the next because the LINE ran out, and formatting the result again changes
    /// nothing.
    #[test]
    fn no_element_is_cut_mid_literal_and_the_layout_is_a_fixed_point() {
        let once = format(
            "fun demo(): View {\n\
             \t<div>\n\
             \t\t<div .styled(css { .ghost(); })>\"Sidebar visibility\"</div>\n\
             \t\t{select_component(\"sidebar_collapsed\", ListCell::of([(<span>\"Shown\"</span>, false), (<span>\"Hidden\"</span>, true)]), get_prefs().sidebar_collapsed.commit_signal()).styled(const button_style(Theme::primary_a()) + css {\n\
             \t\t\tappearance(\"none\");\n\
             \t\t\twidth(size(32));\n\
             \t\t\t.paint_ink1();\n\
             \t\t})}\n\
             \t</div>\n\
             }\n",
        );
        assert!(!once.contains("<span>\n"), "{once}");
        assert_eq!(format(&once), once);
    }
}

#[cfg(test)]
mod argument_layout {
    //! E321: the argument-per-line layout everywhere, not only in an element
    //! hole (E314 shipped it hole-only). A call whose first line runs out
    //! breaks its arguments one per line with a trailing comma and the `)` at
    //! the call's indent; a tuple slot that runs the line out comes apart. Two
    //! refusals keep every older layout: a call met inside another call's
    //! INLINE attempt never breaks (the outer call owns the first refusal), and
    //! the operands of a binary chain of three or more never break their own
    //! arguments (the chain breaks at its operators first). Every case runs the
    //! whole contract through `assert_construct`: the token round trip,
    //! idempotence and the canonical form's own round trip.
    use super::bailing_constructs::assert_construct;

    #[test]
    fn a_plain_long_call_breaks_one_argument_per_line() {
        assert_construct(
            r####"fun demo() {
	for command in state_group(next_command_id, "text-selection", const search_dict::expand("UI: Toggle full text selection"), const search_dict::expand("UI: Enable full text selection"), prefs.text_selection_enabled) {
		commands.push(command);
	}
}
"####,
            r####"fun demo() {
	for command in state_group(
		next_command_id,
		"text-selection",
		const search_dict::expand("UI: Toggle full text selection"),
		const search_dict::expand("UI: Enable full text selection"),
		prefs.text_selection_enabled,
	) {
		commands.push(command);
	}
}
"####,
        );
    }

    #[test]
    fn a_call_nested_in_a_closure_argument_breaks_outside_in() {
        assert_construct(
            r####"fun demo() {
	let g: RemoteStoreSome<Global> = mint_store(client, || call_reading(local, codec, "global", [], |reply: Deserializer| read_store_reply<Global>(reply, false)));
}
"####,
            r####"fun demo() {
	let g: RemoteStoreSome<Global> = mint_store(
		client,
		|| call_reading(
			local,
			codec,
			"global",
			[],
			|reply: Deserializer| read_store_reply<Global>(reply, false),
		),
	);
}
"####,
        );
    }

    #[test]
    fn a_call_subject_breaks_its_arguments_and_the_link_follows_on_its_own_line() {
        assert_construct(
            r####"fun demo() {
	let modal = overlay::Overlay::modal(overlay::Pin::Center, overlay::Pin::Center).extent(overlay::Extent::Fill(size(256)), overlay::Extent::Fill(size(128)));
}
"####,
            r####"fun demo() {
	let modal = overlay::Overlay::modal(overlay::Pin::Center, overlay::Pin::Center)
		.extent(overlay::Extent::Fill(size(256)), overlay::Extent::Fill(size(128)));
}
"####,
        );
    }

    #[test]
    fn a_struct_literal_argument_breaks_whole_when_it_runs_the_line_out() {
        assert_construct(
            r####"fun modal(x: Pin, y: Pin): Overlay {
	Overlay::custom(Anchor::Container, AxisSpec { role = AxisRole::Pinned(x), strategy = Strategy::Slide }, AxisSpec { role = AxisRole::Pinned(y), strategy = Strategy::Slide }, default_panel_style)
}
"####,
            r####"fun modal(x: Pin, y: Pin): Overlay {
	Overlay::custom(
		Anchor::Container,
		AxisSpec {
			role = AxisRole::Pinned(x),
			strategy = Strategy::Slide,
		},
		AxisSpec { role = AxisRole::Pinned(y), strategy = Strategy::Slide },
		default_panel_style,
	)
}
"####,
        );
    }

    #[test]
    fn a_closure_argument_takes_a_line_of_its_own() {
        assert_construct(
            r####"fun demo() {
	let title = draft(seed_title, |value: str| commit_outcome(client.retitle_note(token.get(), note_id, value), note_id));
}
"####,
            r####"fun demo() {
	let title = draft(
		seed_title,
		|value: str| commit_outcome(client.retitle_note(token.get(), note_id, value), note_id),
	);
}
"####,
        );
    }

    #[test]
    fn a_lone_over_wide_argument_is_left_alone() {
        assert_construct(
            r####"fun demo() {
	print(i"nothing: {maybe.just().patch(3)} {maybe.is_nothing().get()} just={maybe.is_just().get()} and some more text to pass the budget");
}
"####,
            r####"fun demo() {
	print(i"nothing: {maybe.just().patch(3)} {maybe.is_nothing().get()} just={maybe.is_just().get()} and some more text to pass the budget");
}
"####,
        );
    }

    #[test]
    fn a_lone_argument_that_fits_on_its_own_line_takes_it() {
        assert_construct(
            r####"fun demo() {
	print(i"element: {points.read()[1].x} {tuples.read()[0].1} {grid.read()[0][1]} {names.read()[1]}");
}
"####,
            r####"fun demo() {
	print(
		i"element: {points.read()[1].x} {tuples.read()[0].1} {grid.read()[0][1]} {names.read()[1]}",
	);
}
"####,
        );
    }

    #[test]
    fn a_tuple_slot_that_runs_the_line_out_comes_apart() {
        assert_construct(
            r####"fun demo() {
	let outs = build(|| {
		(values, entries, tens, signed, odd, followed, counted, summed, odd_values, followed_count, followed_sum, extras)
	});
}
"####,
            r####"fun demo() {
	let outs = build(|| {
		(
			values,
			entries,
			tens,
			signed,
			odd,
			followed,
			counted,
			summed,
			odd_values,
			followed_count,
			followed_sum,
			extras
		)
	});
}
"####,
        );
    }

    #[test]
    fn the_operands_of_a_chain_of_three_never_break_their_own_arguments() {
        assert_construct(
            r####"fun demo() {
	for hash in other.table.keys() {
		if (fed || !changed) && !self.table.contains_key(hash) && store_keyed(node, hash).is_none() && more_condition_here(hash) {
			changed = true;
		}
	}
	first == 47
		&& n >= 2
		&& ((inner.code_at(1) >= 97 && inner.code_at(1) <= 122) || (inner.code_at(1) >= 65 && inner.code_at(1) <= 90))
}
"####,
            r####"fun demo() {
	for hash in other.table.keys() {
		if (fed || !changed)
			&& !self.table.contains_key(hash)
			&& store_keyed(node, hash).is_none()
			&& more_condition_here(hash) {
			changed = true;
		}
	}
	first == 47
		&& n >= 2
		&& ((inner.code_at(1) >= 97 && inner.code_at(1) <= 122) || (inner.code_at(1) >= 65 && inner.code_at(1) <= 90))
}
"####,
        );
    }

    #[test]
    fn a_call_met_in_another_calls_inline_attempt_never_breaks() {
        assert_construct(
            r####"fun demo() {
	let view = <div .styled(sidebar_style) .style_var("width", prefs.sidebar_width.signal.derive(|width| style::Length::px(width).css_text()))>"x"</div>;
	element.style_var("width", prefs.sidebar_width.signal.derive(|width| style::Length::px(width).css_text()), other_argument_xx);
}
"####,
            r####"fun demo() {
	let view = <div
		.styled(sidebar_style)
		.style_var("width", prefs.sidebar_width.signal
			.derive(|width| style::Length::px(width).css_text()))
	>
		"x"
	</div>;
	element.style_var(
		"width",
		prefs.sidebar_width.signal.derive(|width| style::Length::px(width).css_text()),
		other_argument_xx,
	);
}
"####,
        );
    }

    #[test]
    fn the_arguments_of_a_hand_wrapped_call_collapse_when_they_fit() {
        assert_construct(
            r####"fun demo() {
	let short = add(
		1,
		2,
	);
}
"####,
            r####"fun demo() {
	let short = add(1, 2);
}
"####,
        );
    }
}

#[cfg(test)]
mod call_statement_terminator {
    //! E329: a call statement is measured WITH its `;`. The statement hook arms
    //! the split at 101 columns (the whole statement), but the Call arm's own
    //! measure saw the call alone - 100 columns - and kept the arguments inline,
    //! leaving a 101-column line that a chain statement of the same width
    //! splits. The call that ends exactly where the terminated statement's
    //! expression ends counts the `;` as one more column. Every case runs
    //! through `assert_construct`: token round trip, idempotence, the canonical
    //! form's own round trip.
    //!
    //! E337 carries the count through a `!` / `?` / `.field` that ends the
    //! statement (`let v = f(a, b, c)!;`: the postfix and the `;` both follow
    //! the call), and E338 gives a call that ends an element hole the hole's
    //! `}` the same way.
    use super::bailing_constructs::assert_construct;

    const CALLEE: &str = "plain_function_call_with_no_chain_at_all";

    /// A one-tab statement `{lead}CALLEE(argument_one, argument_two, aaa..)`
    /// whose line is `columns` wide before any terminator (a tab is four
    /// columns): `(inline form, split form)`, both ending in `terminator`.
    fn statement(lead: &str, columns: usize, terminator: &str) -> (String, String) {
        let fixed = 4 + lead.len() + CALLEE.len() + "(argument_one, argument_two, )".len();
        let last = "a".repeat(columns - fixed);
        (
            format!(
                "fun demo() {{\n\t{lead}{CALLEE}(argument_one, argument_two, {last}){terminator}\n}}\n"
            ),
            format!(
                "fun demo() {{\n\t{lead}{CALLEE}(\n\t\targument_one,\n\t\targument_two,\n\t\t{last},\n\t){terminator}\n}}\n"
            ),
        )
    }

    /// The repro: 100 columns before the `;` is 101 with it.
    #[test]
    fn a_call_statement_at_the_budget_before_its_semicolon_splits() {
        let (inline, split) = statement("let value = ", 100, ";");
        assert_construct(&inline, &split);
    }

    #[test]
    fn a_call_statement_one_column_under_the_budget_with_its_semicolon_stays_inline() {
        let (inline, _) = statement("let value = ", 99, ";");
        assert_construct(&inline, &inline);
    }

    /// Without a `;` (a block's tail) the 100-column line fits as it did.
    #[test]
    fn the_same_call_without_a_semicolon_stays_inline_at_the_budget() {
        let (inline, _) = statement("let value = ", 100, "");
        assert_construct(&inline, &inline);
    }

    #[test]
    fn the_same_call_without_a_semicolon_splits_one_column_past_the_budget() {
        let (inline, split) = statement("let value = ", 101, "");
        assert_construct(&inline, &split);
    }

    /// The other terminated shapes the hook arms: a bare call statement, an
    /// assignment, a prefix operator in front of the call.
    #[test]
    fn the_other_terminated_statement_shapes_split_at_the_same_width() {
        for lead in ["", "value = ", "let value = !", "let value = &"] {
            let (inline, split) = statement(lead, 100, ";");
            assert_construct(&inline, &split);
            let (inline, _) = statement(lead, 99, ";");
            assert_construct(&inline, &inline);
        }
    }

    /// E338: a call inside an element hole ends where the hole's `}` begins, so
    /// the 101-column hole line splits like the 101-column terminated call
    /// (E329) - the hole's `}` is the column the statement's `;` is.
    fn hole(columns: usize, postfix: &str) -> (String, String) {
        let fixed = 8
            + 1
            + "plain_call_with_no_chain(argument_one, argument_two, )".len()
            + postfix.len()
            + 1;
        let last = "a".repeat(columns - fixed);
        (
            format!(
                "fun demo(): View {{\n\t<div>\n\t\t{{plain_call_with_no_chain(argument_one, argument_two, {last}){postfix}}}\n\t</div>\n}}\n"
            ),
            format!(
                "fun demo(): View {{\n\t<div>\n\t\t{{plain_call_with_no_chain(\n\t\t\targument_one,\n\t\t\targument_two,\n\t\t\t{last},\n\t\t){postfix}}}\n\t</div>\n}}\n"
            ),
        )
    }

    #[test]
    fn a_hole_line_at_the_budget_stays_inline() {
        let (at_the_budget, _) = hole(100, "");
        assert_construct(&at_the_budget, &at_the_budget);
    }

    #[test]
    fn a_hole_line_one_column_over_splits() {
        let (over, split) = hole(101, "");
        assert_construct(&over, &split);
    }

    #[test]
    fn a_hole_line_two_columns_over_splits() {
        let (past, split) = hole(102, "");
        assert_construct(&past, &split);
    }

    /// E338 with E337: the hole's expression is `f(..)!`, and the `!` and the
    /// `}` are both columns after the call.
    #[test]
    fn a_hole_call_with_a_postfix_counts_the_postfix_and_the_brace() {
        let (at_the_budget, _) = hole(100, "!");
        assert_construct(&at_the_budget, &at_the_budget);
        let (over, split) = hole(101, "!");
        assert_construct(&over, &split);
    }

    /// E337: the call is the subject of a `!` / `?` / `.field` that ends the
    /// terminated statement. The postfix and the `;` are both columns after
    /// the call, so the statement splits at the width `let v = f(..);` does:
    /// the line, `!;` included, is 100 columns at the budget and 101 over it.
    fn postfixed(terminator: &str, line: usize) -> (String, String) {
        statement("let value = ", line - terminator.len(), terminator)
    }

    #[test]
    fn a_call_with_a_postfix_at_the_budget_stays_inline() {
        for terminator in ["!;", "?;", ".field;"] {
            let (inline, _) = postfixed(terminator, 100);
            assert_construct(&inline, &inline);
        }
    }

    #[test]
    fn a_call_with_a_postfix_one_column_over_splits_its_arguments() {
        for terminator in ["!;", "?;", ".field;"] {
            let (inline, split) = postfixed(terminator, 101);
            assert_construct(&inline, &split);
        }
    }

    #[test]
    fn the_postfix_without_a_semicolon_counts_only_itself() {
        // A block's tail: no `;`, so the line is 100 with the `!` at the budget.
        let (inline, _) = statement("let value = ", 99, "!");
        assert_construct(&inline, &inline);
        let (inline, split) = statement("let value = ", 100, "!");
        assert_construct(&inline, &split);
    }

    #[test]
    fn the_other_terminated_shapes_follow_the_same_width() {
        for lead in ["", "value = "] {
            let (inline, split) = statement(lead, 99, "!;");
            assert_construct(&inline, &split);
            let (inline, _) = statement(lead, 98, "!;");
            assert_construct(&inline, &inline);
        }
    }

    #[test]
    fn stacked_postfixes_count_all_of_them() {
        // `f(..)!.field;` - the `!` and `.field;` both follow the call.
        let (inline, split) = statement("let value = ", 101 - "!.field;".len(), "!.field;");
        assert_construct(&inline, &split);
        let (inline, _) = statement("let value = ", 100 - "!.field;".len(), "!.field;");
        assert_construct(&inline, &inline);
    }

    /// E339 stays as ruled: a binary's right operand keeps "the `;` is the
    /// statement's" (`binary_operand_layout::a_right_operand_at_the_budget_...`).
    /// The `!` is the operand's own, so it counts - `1 + f(..)!;` splits at the
    /// width `1 + f(..)` does once the `!` is added, and the `;` still is not.
    #[test]
    fn a_right_operand_with_a_postfix_counts_the_postfix_but_not_the_semicolon() {
        let (at_101, _) = statement("let value = 1 + ", 101 - 2, "!;");
        assert_construct(&at_101, &at_101);
        let (over, split) = statement("let value = 1 + ", 102 - 2, "!;");
        assert_construct(&over, &split);
        // The bare call is the reference: 101 columns with its `;` stays.
        let (bare, _) = statement("let value = 1 + ", 100, ";");
        assert_construct(&bare, &bare);
    }

    #[test]
    fn a_postfix_whose_subject_is_not_a_call_is_unchanged() {
        let source = format!(
            "fun demo() {{\n\tlet value = {}.field!;\n}}\n",
            "a".repeat(100)
        );
        assert_construct(&source, &source);
    }
}

#[cfg(test)]
mod then_form_arm_layout {
    //! E352: an arm of a BROKEN `then … else` form opens a line of its own
    //! (`then …` / `else …`, one level in), and that line is measured like a
    //! statement's: a chain there breaks one link per line, a list literal one
    //! element per line and a call its arguments, at the width they break at
    //! as a statement's value - the `;` after the last arm counted (E329).
    //! The arm used to print with the permission dropped, so kolt's
    //! `facts.private then … else db.prepare(..).all(..).map(..)` came out on
    //! one 170-column line at any width. Every case runs through
    //! `assert_construct`: token round trip, idempotence, the canonical form's
    //! own round trip.
    use super::bailing_constructs::assert_construct;

    /// The item's repro, as written by hand: already canonical.
    const REPRO: &str = concat!(
        "fun main() {\n",
        "\tlet private = true;\n",
        "\tlet readers = private\n",
        "\t\tthen [Row { name = \"only the members\" }]\n",
        "\t\telse rows_of(\"SELECT account_id FROM membership WHERE organization_id = ?\")\n",
        "\t\t\t.filter(|row| row.name.len() > 0)\n",
        "\t\t\t.map(|row| Row { name = row.name.to_uppercase() });\n",
        "\tprint(readers.len());\n",
        "}\n",
    );

    #[test]
    fn the_repro_keeps_its_else_chain_one_link_per_line() {
        assert_construct(REPRO, REPRO);
    }

    /// The 0.53.0 output - the `else` arm joined onto one 161-column line -
    /// breaks back into the written shape.
    #[test]
    fn the_joined_else_chain_breaks_one_link_per_line() {
        let joined = concat!(
            "fun main() {\n",
            "\tlet private = true;\n",
            "\tlet readers = private\n",
            "\t\tthen [Row { name = \"only the members\" }]\n",
            "\t\telse rows_of(\"SELECT account_id FROM membership WHERE organization_id = ?\")",
            ".filter(|row| row.name.len() > 0).map(|row| Row { name = row.name.to_uppercase() });\n",
            "\tprint(readers.len());\n",
            "}\n",
        );
        assert_construct(joined, REPRO);
    }

    #[test]
    fn a_then_arm_chain_breaks_one_link_per_line() {
        let source = concat!(
            "fun main() {\n",
            "\tlet a = private then rows_of(\"SELECT account_id FROM membership WHERE organization_id = ?\")",
            ".filter(|row| row.name.len() > 0).map(|row| row.name) else [];\n",
            "}\n",
        );
        let expected = concat!(
            "fun main() {\n",
            "\tlet a = private\n",
            "\t\tthen rows_of(\"SELECT account_id FROM membership WHERE organization_id = ?\")\n",
            "\t\t\t.filter(|row| row.name.len() > 0)\n",
            "\t\t\t.map(|row| row.name)\n",
            "\t\telse [];\n",
            "}\n",
        );
        assert_construct(source, expected);
    }

    #[test]
    fn an_else_arm_list_literal_breaks_one_element_per_line() {
        let source = concat!(
            "fun main() {\n",
            "\tlet b = private then [] else [first_element_of_the_list, second_element_of_the_list, ",
            "third_element_of_the_list, fourth];\n",
            "}\n",
        );
        let expected = concat!(
            "fun main() {\n",
            "\tlet b = private\n",
            "\t\tthen []\n",
            "\t\telse [\n",
            "\t\t\tfirst_element_of_the_list,\n",
            "\t\t\tsecond_element_of_the_list,\n",
            "\t\t\tthird_element_of_the_list,\n",
            "\t\t\tfourth,\n",
            "\t\t];\n",
            "}\n",
        );
        assert_construct(source, expected);
    }

    /// `\t\telse CALLEE(argument_one, argument_two, aaa..);` whose line is
    /// `columns` wide, the `;` included: `(inline form, split form)`.
    fn call_arm(columns: usize) -> (String, String) {
        const CALLEE: &str = "plain_function_call_with_no_chain";
        let fixed = 8 + "else ".len() + CALLEE.len() + "(argument_one, argument_two, );".len();
        let last = "a".repeat(columns - fixed);
        let head = "fun main() {\n\tlet value = flag\n\t\tthen []\n";
        (
            format!("{head}\t\telse {CALLEE}(argument_one, argument_two, {last});\n}}\n"),
            format!(
                "{head}\t\telse {CALLEE}(\n\t\t\targument_one,\n\t\t\targument_two,\n\t\t\t{last},\n\t\t);\n}}\n"
            ),
        )
    }

    #[test]
    fn an_else_arm_call_at_the_budget_with_its_semicolon_stays_inline() {
        let (inline, _) = call_arm(100);
        assert_construct(&inline, &inline);
    }

    #[test]
    fn an_else_arm_call_one_column_over_with_its_semicolon_breaks_its_arguments() {
        let (inline, split) = call_arm(101);
        assert_construct(&inline, &split);
    }

    /// A block's tail has no `;`: the arm's own line is all that is measured.
    #[test]
    fn a_tail_then_form_breaks_its_else_chain_too() {
        let source = concat!(
            "fun tail(): List<str> {\n",
            "\tprivate then [] else rows_of(\"SELECT account_id FROM membership WHERE organization_id = ?\")",
            ".filter(|row| row.name.len() > 0).map(|row| row.name)\n",
            "}\n",
        );
        let expected = concat!(
            "fun tail(): List<str> {\n",
            "\tprivate\n",
            "\t\tthen []\n",
            "\t\telse rows_of(\"SELECT account_id FROM membership WHERE organization_id = ?\")\n",
            "\t\t\t.filter(|row| row.name.len() > 0)\n",
            "\t\t\t.map(|row| row.name)\n",
            "}\n",
        );
        assert_construct(source, expected);
    }

    /// Short arms: a form that fits stays on one line, and a broken form's
    /// short arms - here a short chain under `else` - stay on theirs.
    #[test]
    fn short_arms_stay_on_one_line() {
        let fits = "fun main() {\n\tlet e = private then rows.first() else rows.filter(|r| r).last();\n}\n";
        assert_construct(fits, fits);
        let broken = concat!(
            "fun main() {\n",
            "\tlet readers = private_and_a_rather_long_condition_name_that_fills_the_line_up\n",
            "\t\tthen rows.first()\n",
            "\t\telse rows.filter(|r| r).last();\n",
            "}\n",
        );
        assert_construct(broken, broken);
    }
}

#[cfg(test)]
mod skip_directive {
    //! E353: `// vilan-fmt: skip` on the line immediately above a statement or
    //! an item keeps that ONE node as written - its first line at the
    //! printer's indentation, every later line byte for byte - and leaves the
    //! directive where it is. Anything between the two (a blank line, another
    //! comment), or code before the directive on its line, makes it an
    //! ordinary comment. Every case runs through `assert_construct`: token
    //! round trip, idempotence, the canonical form's own round trip.
    use super::bailing_constructs::assert_construct;
    use super::{FormatOptions, reprint_listing_skips, reprint_with};

    fn skipped_lines(source: &str) -> Vec<usize> {
        reprint_listing_skips(source, FormatOptions::default())
            .expect("the reprint succeeds")
            .1
    }

    #[test]
    fn a_skipped_statement_keeps_its_layout_while_its_neighbours_are_formatted() {
        let source = concat!(
            "fun   main() {\n",
            "\tlet   a = 1;\n",
            "\t// vilan-fmt: skip\n",
            "\tlet   b =   [1,2,\n",
            "\t\t3];\n",
            "\tlet c   = 2;\n",
            "}\n",
        );
        let expected = concat!(
            "fun main() {\n",
            "\tlet a = 1;\n",
            "\t// vilan-fmt: skip\n",
            "\tlet   b =   [1,2,\n",
            "\t\t3];\n",
            "\tlet c = 2;\n",
            "}\n",
        );
        assert_construct(source, expected);
        assert_eq!(skipped_lines(source), vec![3]);
    }

    /// Module level, and inside an `impl` and a `mod`: an item is a node too.
    /// The item's attribute is part of it, and only the next item is kept.
    #[test]
    fn a_skipped_item_keeps_its_layout_at_every_item_level() {
        let source = concat!(
            "// vilan-fmt: skip\n",
            "fun   kept() {  1  }\n",
            "\n",
            "fun   formatted() {  1  }\n",
            "\n",
            "// vilan-fmt: skip\n",
            "[derive(Debug)]\n",
            "struct   S { a: i32 }\n",
            "\n",
            "impl   S {\n",
            "\t// vilan-fmt: skip\n",
            "\tfun  method(self) {  self.go( ) }\n",
            "\tfun  other(self) {  self.go( ) }\n",
            "}\n",
            "\n",
            "mod   inner {\n",
            "\t// vilan-fmt: skip\n",
            "\tfun  f() {   }\n",
            "}\n",
        );
        let expected = concat!(
            "// vilan-fmt: skip\n",
            "fun   kept() {  1  }\n",
            "\n",
            "fun formatted() {\n",
            "\t1\n",
            "}\n",
            "\n",
            "// vilan-fmt: skip\n",
            "[derive(Debug)]\n",
            "struct   S { a: i32 }\n",
            "\n",
            "impl S {\n",
            "\t// vilan-fmt: skip\n",
            "\tfun  method(self) {  self.go( ) }\n",
            "\tfun other(self) {\n",
            "\t\tself.go()\n",
            "\t}\n",
            "}\n",
            "\n",
            "mod inner {\n",
            "\t// vilan-fmt: skip\n",
            "\tfun  f() {   }\n",
            "}\n",
        );
        assert_construct(source, expected);
        assert_eq!(skipped_lines(source), vec![1, 6, 11, 17]);
    }

    #[test]
    fn a_skipped_trait_member_keeps_its_layout() {
        let source = concat!(
            "trait   Shape {\n",
            "\t// vilan-fmt: skip\n",
            "\tfun  area(self):   f64;\n",
            "\tfun  name(self):   str;\n",
            "}\n",
        );
        let expected = concat!(
            "trait Shape {\n",
            "\t// vilan-fmt: skip\n",
            "\tfun  area(self):   f64;\n",
            "\tfun name(self): str;\n",
            "}\n",
        );
        assert_construct(source, expected);
    }

    /// E352's shape, joined onto one 161-column line: the width rule breaks
    /// it one link per line, and under the directive it stays as written. A
    /// layout the formatter would change, whichever way E352 went.
    #[test]
    fn a_node_the_width_rule_would_break_stays_on_its_one_line() {
        let source = concat!(
            "fun main() {\n",
            "\t// vilan-fmt: skip\n",
            "\tlet readers = private then [Row { name = \"only the members\" }] else rows_of(\"SELECT account_id FROM membership WHERE organization_id = ?\")",
            ".filter(|row| row.name.len() > 0).map(|row| Row { name = row.name.to_uppercase() });\n",
            "}\n",
        );
        assert_construct(source, source);
        let without = source.replace("\t// vilan-fmt: skip\n", "");
        assert_ne!(super::format(&without), without, "the control reflows");
    }

    /// The first line takes the printer's indentation; the lines after it keep
    /// the indentation they were written with, as rustfmt's skip does.
    #[test]
    fn the_first_line_is_reindented_and_the_rest_are_kept() {
        let source = concat!(
            "fun main() {\n",
            "        // vilan-fmt: skip\n",
            "        let   b =   [1,\n",
            "                  2];\n",
            "}\n",
        );
        let expected = concat!(
            "fun main() {\n",
            "\t// vilan-fmt: skip\n",
            "\tlet   b =   [1,\n",
            "                  2];\n",
            "}\n",
        );
        assert_construct(source, expected);
    }

    /// A block's tail is a statement position; a trailing comment and the
    /// comments inside the node ride with it.
    #[test]
    fn a_tail_and_the_comments_inside_and_after_a_skipped_node_are_kept() {
        let source = concat!(
            "fun total(a: i32): i32 {\n",
            "\tlet   b = a;\n",
            "\t// vilan-fmt: skip\n",
            "\ta  +   // the first\n",
            "\t\t  b // the second\n",
            "}\n",
        );
        let expected = concat!(
            "fun total(a: i32): i32 {\n",
            "\tlet b = a;\n",
            "\t// vilan-fmt: skip\n",
            "\ta  +   // the first\n",
            "\t\t  b // the second\n",
            "}\n",
        );
        assert_construct(source, expected);
        assert_eq!(skipped_lines(source), vec![3]);
    }

    /// The directive must be on the line IMMEDIATELY above the node. A blank
    /// line, another comment, or code before it on its own line makes it an
    /// ordinary comment: it stays where it is, and the node is formatted.
    #[test]
    fn a_directive_not_immediately_above_its_node_is_an_ordinary_comment() {
        let source = concat!(
            "fun main() {\n",
            "\t// vilan-fmt: skip\n",
            "\n",
            "\tlet   a = 1;\n",
            "\t// vilan-fmt: skip\n",
            "\t// a note between\n",
            "\tlet   b = 2;\n",
            "\tlet c = 3; // vilan-fmt: skip\n",
            "\tlet   d = 4;\n",
            "}\n",
        );
        let expected = concat!(
            "fun main() {\n",
            "\t// vilan-fmt: skip\n",
            "\n",
            "\tlet a = 1;\n",
            "\t// vilan-fmt: skip\n",
            "\t// a note between\n",
            "\tlet b = 2;\n",
            "\tlet c = 3; // vilan-fmt: skip\n",
            "\tlet d = 4;\n",
            "}\n",
        );
        assert_construct(source, expected);
        assert_eq!(skipped_lines(source), Vec::<usize>::new());
    }

    /// Text after the directive, past a space, is the author's reason; a word
    /// that merely starts with `skip` is not the directive.
    #[test]
    fn a_reason_after_the_directive_is_allowed_and_a_longer_word_is_not_it() {
        let source = concat!(
            "fun main() {\n",
            "\t// vilan-fmt: skip - E352, until 0.54\n",
            "\tlet   a = 1;\n",
            "\t// vilan-fmt: skipped\n",
            "\tlet   b = 2;\n",
            "}\n",
        );
        let expected = concat!(
            "fun main() {\n",
            "\t// vilan-fmt: skip - E352, until 0.54\n",
            "\tlet   a = 1;\n",
            "\t// vilan-fmt: skipped\n",
            "\tlet b = 2;\n",
            "}\n",
        );
        assert_construct(source, expected);
        assert_eq!(skipped_lines(source), vec![2]);
    }

    /// A top-level import takes part in the file's canonical import layout, so
    /// it is always formatted; the directive above one is an ordinary comment
    /// (and, like any comment there, ends the sorted run). A
    /// block-scoped import is printed where it stands and is skipped like any
    /// other statement - its `;`, which its span leaves out, included.
    #[test]
    fn a_top_level_import_is_formatted_and_a_block_import_is_skipped() {
        let source = concat!(
            "import std::io::print;\n",
            "// vilan-fmt: skip\n",
            "import   std::hash_map::{HashSet,   HashMap};\n",
            "\n",
            "fun main() {\n",
            "\t// vilan-fmt: skip\n",
            "\timport   std::hash_map::{HashSet,   HashMap};\n",
            "}\n",
        );
        let expected = concat!(
            "import std::io::print;\n",
            "// vilan-fmt: skip\n",
            "import std::hash_map::{ HashMap, HashSet };\n",
            "\n",
            "fun main() {\n",
            "\t// vilan-fmt: skip\n",
            "\timport   std::hash_map::{HashSet,   HashMap};\n",
            "}\n",
        );
        assert_construct(source, expected);
        assert_eq!(skipped_lines(source), vec![6]);
    }

    /// `[fmt] wrap_comments` never re-fills the directive into the paragraph
    /// above it, which would stop it being a directive.
    #[test]
    fn wrapping_comments_never_joins_the_directive_into_its_paragraph() {
        let source = concat!(
            "fun main() {\n",
            "\t// A short note\n",
            "\t// vilan-fmt: skip\n",
            "\tlet   a = 1;\n",
            "}\n",
        );
        let options = FormatOptions {
            wrap_comments: true,
            comment_width: 80,
        };
        assert_eq!(reprint_with(source, options).as_deref(), Ok(source));
    }
}

#[cfg(test)]
mod block_statement_terminator {
    //! B671: a block-bearing statement - `match`, `if`, `for`, a bare block -
    //! followed by a written `;` is a statement whose value is thrown away
    //! (kolt's task table keeps a map in step with `insert`/`remove` arms whose
    //! values are `()` on one and an `Option` on the other). The parser reads
    //! the `;` and leaves no trace of it in the tree, so the printer dropped
    //! it, the token net saw the loss and threw the whole file's reprint away:
    //! the file stayed unformatted. The `;` is read off the source and kept.
    use super::bailing_constructs::assert_construct;
    use super::{format, reprint};

    /// kolt's shape, as written by hand.
    const TASK_TABLE: &str = "import std::hash_map::HashMap;\n\n\
        fun note(held: HashMap<i32, str>, id: i32, found: Option<str>) {\n\
        \tmatch found {\n\
        \t\tSome(let text) => held.insert(id, text),\n\
        \t\tNone => held.remove(id),\n\
        \t};\n\
        }\n";

    #[test]
    fn the_repro_is_already_canonical_and_survives_the_reprint() {
        // `reprint` is the honest half: it answers the decline `format` hides.
        assert_eq!(reprint(TASK_TABLE), Ok(TASK_TABLE.to_string()));
        assert_construct(TASK_TABLE, TASK_TABLE);
    }

    #[test]
    fn a_match_statement_with_valued_arms_keeps_its_semicolon() {
        assert_construct(
            "fun f(c: bool) {\n\tmatch c { true => 1, false => 2, };\n\tg();\n}\n",
            "fun f(c: bool) {\n\tmatch c {\n\t\ttrue => 1,\n\t\tfalse => 2,\n\t};\n\tg();\n}\n",
        );
    }

    #[test]
    fn the_other_block_bearing_forms_keep_theirs_too() {
        assert_construct(
            "fun f(c: bool) {\n\tif c { 1 } else { 2 };\n\tg();\n}\n",
            "fun f(c: bool) {\n\tif c {\n\t\t1\n\t} else {\n\t\t2\n\t};\n\tg();\n}\n",
        );
        assert_construct(
            "fun f(xs: List<i32>) {\n\tfor x in xs { g(x); };\n}\n",
            "fun f(xs: List<i32>) {\n\tfor x in xs {\n\t\tg(x);\n\t};\n}\n",
        );
        assert_construct(
            "fun f() {\n\t{ g(); };\n}\n",
            "fun f() {\n\t{\n\t\tg();\n\t};\n}\n",
        );
    }

    #[test]
    fn a_block_form_without_one_does_not_gain_one() {
        assert_construct(
            "fun f(c: bool) {\n\tmatch c { true => g(), false => h() }\n\tg();\n}\n",
            "fun f(c: bool) {\n\tmatch c {\n\t\ttrue => g(),\n\t\tfalse => h()\n\t}\n\tg();\n}\n",
        );
    }

    #[test]
    fn a_trailing_comment_stays_on_the_terminated_line() {
        assert_construct(
            "fun f(c: bool) {\n\tmatch c { true => 1, false => 2 }; // both arms\n\tg();\n}\n",
            "fun f(c: bool) {\n\tmatch c {\n\t\ttrue => 1,\n\t\tfalse => 2\n\t}; // both arms\n\tg();\n}\n",
        );
    }

    #[test]
    fn a_semicolon_on_a_line_of_its_own_joins_the_brace_and_adds_no_blank_line() {
        assert_construct(
            "fun f(c: bool) {\n\tmatch c {\n\t\ttrue => 1,\n\t\tfalse => 2,\n\t}\n\t;\n\tg();\n}\n",
            "fun f(c: bool) {\n\tmatch c {\n\t\ttrue => 1,\n\t\tfalse => 2,\n\t};\n\tg();\n}\n",
        );
    }

    #[test]
    fn nested_in_an_arm_and_a_block_tail_position() {
        assert_construct(
            "fun f(c: bool, d: bool) {\n\tmatch c {\n\t\ttrue => {\n\t\t\tmatch d { true => 1, false => 2 };\n\t\t},\n\t\tfalse => {},\n\t}\n}\n",
            "fun f(c: bool, d: bool) {\n\tmatch c {\n\t\ttrue => {\n\t\t\tmatch d {\n\t\t\t\ttrue => 1,\n\t\t\t\tfalse => 2\n\t\t\t};\n\t\t},\n\t\tfalse => {},\n\t}\n}\n",
        );
    }

    #[test]
    fn the_unformatted_form_formats_once_and_stays() {
        let messy = "fun f(c: bool){match c{true=>1,false=>2,};}\n";
        let once = format(messy);
        assert_ne!(once, messy, "the formatter did not decline the file");
        assert_eq!(format(&once), once, "twice is once");
        assert!(once.contains("};"), "{once}");
    }
}

#[cfg(test)]
mod trailing_comment_anchor {
    //! E325: a trailing comment written after a one-line `if c { 1 } else { 2 }`
    //! annotated the whole construct, but the formatter, breaking the `if` over
    //! lines, handed it to the first arm's tail (`1 // note`): the tail's
    //! trailing-comment flush took any same-line comment, whatever code stood
    //! between the tail and the comment. A comment with a brace between itself
    //! and the node stays pending for the construct's own end - after the
    //! closing `}`. Every case runs through `assert_construct`.
    use super::bailing_constructs::assert_construct;

    #[test]
    fn a_comment_after_a_one_line_if_statement_lands_after_the_closing_brace() {
        assert_construct(
            r####"fun demo(c: bool) {
	if c { foo() } else { bar() } // the tail
}
"####,
            r####"fun demo(c: bool) {
	if c {
		foo()
	} else {
		bar()
	} // the tail
}
"####,
        );
    }

    #[test]
    fn a_comment_after_a_block_tail_if_lands_after_the_closing_brace() {
        assert_construct(
            r####"fun pick(c: bool): i32 {
	if c { 1 } else { 2 } // the tail
}
"####,
            r####"fun pick(c: bool): i32 {
	if c {
		1
	} else {
		2
	} // the tail
}
"####,
        );
    }

    #[test]
    fn a_comment_after_an_else_if_chain_lands_after_the_closing_brace() {
        assert_construct(
            r####"fun demo(c: bool, d: bool) {
	if c { foo() } else if d { bar() } else { baz() } // chain
}
"####,
            r####"fun demo(c: bool, d: bool) {
	if c {
		foo()
	} else if d {
		bar()
	} else {
		baz()
	} // chain
}
"####,
        );
    }

    /// A comment that already sits on the then-branch stays there, and a second
    /// one after the construct stays after it.
    #[test]
    fn a_comment_already_on_the_then_branch_stays() {
        assert_construct(
            r####"fun pick(c: bool): i32 {
	if c {
		1 // then
	} else {
		2
	} // after
}
"####,
            r####"fun pick(c: bool): i32 {
	if c {
		1 // then
	} else {
		2
	} // after
}
"####,
        );
    }

    #[test]
    fn a_comment_in_the_else_branch_stays_on_its_tail() {
        assert_construct(
            r####"fun pick(c: bool): i32 {
	if c {
		1
	} else {
		2 // else
	}
}
"####,
            r####"fun pick(c: bool): i32 {
	if c {
		1
	} else {
		2 // else
	}
}
"####,
        );
    }

    /// An `if` that fits inline on a `let` keeps the comment after the `;`.
    #[test]
    fn an_inline_if_keeps_its_comment_after_the_semicolon() {
        assert_construct(
            r####"fun demo(c: bool) {
	let v = if c { 1 } else { 2 }; // the tail
}
"####,
            r####"fun demo(c: bool) {
	let v = if c { 1 } else { 2 }; // the tail
}
"####,
        );
    }

    #[test]
    fn a_match_arm_comment_is_unchanged() {
        assert_construct(
            r####"fun demo(c: bool) {
	let y = match c {
		true => 1, // arm
		false => 2
	};
}
"####,
            r####"fun demo(c: bool) {
	let y = match c {
		true => 1, // arm
		false => 2
	};
}
"####,
        );
    }

    /// The same anchor on a function body written on one line.
    #[test]
    fn a_comment_after_a_one_line_function_lands_after_its_closing_brace() {
        assert_construct(
            "fun one(): i32 { 7 } // one-line fn\n",
            "fun one(): i32 {\n\t7\n} // one-line fn\n",
        );
    }
}

#[cfg(test)]
mod return_value_layout {
    //! E347: a call that is the value of a `ret` (`ret f(a, b, c);`) breaks its
    //! arguments one per line at the width a `let v = f(..);` does - 100
    //! columns with the `;` stays, 101 breaks - because `ret` hands its value
    //! the split permission the statement hook armed, with the `;` counted
    //! (E329). The item's repro spelled it `return`, which is not vilan (the
    //! parser refuses it with the `ret` steer, and `vilan fmt` DECLINES the
    //! file, exit 2), so it was left as written; these pin the `ret` shapes.
    use super::bailing_constructs::assert_construct;

    /// A function whose body is `statement`.
    fn body(statement: &str) -> String {
        format!(
            "fun f(argument_one: i32, argument_two: i32, argument_three: i32): i32 {{\n{statement}}}\n"
        )
    }

    /// The call, its last argument a name of `length` characters: `ret` and
    /// the call are `9 + 68 + length` columns at the body's depth (a tab is
    /// four), with the `;` one more.
    fn call(length: usize) -> String {
        format!(
            "plain_function_call_with_no_chain_at_all(argument_one, argument_two, {})",
            last(length)
        )
    }

    fn last(length: usize) -> String {
        format!("argument_{}", "x".repeat(length - "argument_".len()))
    }

    /// The width of the widest line of `source`, a tab four columns.
    fn widest(source: &str) -> usize {
        source
            .lines()
            .map(|line| line.replace('\t', "    ").chars().count())
            .max()
            .unwrap_or(0)
    }

    #[test]
    fn a_returned_call_at_100_columns_with_its_semicolon_stays() {
        let source = body(&format!("\tret {};\n", call(21)));
        assert_eq!(widest(&source), 100);
        assert_construct(&source, &source);
    }

    #[test]
    fn a_returned_call_at_101_columns_with_its_semicolon_breaks() {
        let source = body(&format!("\tret {};\n", call(22)));
        assert_eq!(widest(&source), 101);
        let expected = body(&format!(
            "\tret plain_function_call_with_no_chain_at_all(\n\t\targument_one,\n\t\targument_two,\n\t\t{},\n\t);\n",
            last(22)
        ));
        assert_construct(&source, &expected);
    }

    #[test]
    fn a_returned_call_inside_an_if_breaks_at_its_own_depth() {
        let source = body(&format!(
            "\tif argument_one > 0 {{\n\t\tret {};\n\t}}\n\t0\n",
            call(18)
        ));
        assert_eq!(widest(&source), 101);
        let expected = body(&format!(
            "\tif argument_one > 0 {{\n\t\tret plain_function_call_with_no_chain_at_all(\n\t\t\targument_one,\n\t\t\targument_two,\n\t\t\t{},\n\t\t);\n\t}}\n\t0\n",
            last(18)
        ));
        assert_construct(&source, &expected);
    }

    #[test]
    fn a_returned_call_in_a_closure_body_breaks() {
        let source = body(&format!(
            "\tlet later = || {{\n\t\tret {};\n\t}};\n\tlater()\n",
            call(18)
        ));
        assert_eq!(widest(&source), 101);
        let expected = body(&format!(
            "\tlet later = || {{\n\t\tret plain_function_call_with_no_chain_at_all(\n\t\t\targument_one,\n\t\t\targument_two,\n\t\t\t{},\n\t\t);\n\t}};\n\tlater()\n",
            last(18)
        ));
        assert_construct(&source, &expected);
    }

    #[test]
    fn an_unterminated_returned_call_counts_no_semicolon() {
        // A block's tail `ret` written without its `;`: 100 columns stays...
        let kept = body(&format!("\tret {}\n", call(22)));
        assert_eq!(widest(&kept), 100);
        assert_construct(&kept, &kept);
        // ...and 101 breaks.
        let source = body(&format!("\tret {}\n", call(23)));
        assert_eq!(widest(&source), 101);
        let expected = body(&format!(
            "\tret plain_function_call_with_no_chain_at_all(\n\t\targument_one,\n\t\targument_two,\n\t\t{},\n\t)\n",
            last(23)
        ));
        assert_construct(&source, &expected);
    }
}

#[cfg(test)]
mod literal_receiver_layout {
    //! E354: a chain whose RECEIVER is a struct or list literal —
    //! `Body { .. }.size()` — was printed with the receiver's split permission
    //! dropped, so the literal stayed on one line at any width (kolt's
    //! 161-column `body = MessageBody { .. }.to_json(),`). Over budget, the
    //! receiver now breaks as it breaks standing alone, one field or element
    //! per line, with the postfixes after its closing bracket; as a statement's
    //! value, inside another literal's field and as a `then`/`else` arm. Every
    //! case runs through `assert_construct`: token round trip, the canonical
    //! form, idempotence (`fmt(fmt(x)) == fmt(x)`), the canonical form's own
    //! round trip.
    use super::bailing_constructs::assert_construct;

    /// The item's repro, its 110-column statement inline.
    const REPRO: &str = concat!(
        "fun main() {\n",
        "\tlet shown = \"a block of code, long enough to push the line past the budget\";\n",
        "\tlet blocks = Body { version = 1, blocks = [Inner { kind = \"code\", content = ",
        "shown.to_uppercase() }] }.size();\n",
        "\tprint(blocks);\n",
        "}\n",
    );

    #[test]
    fn the_repro_breaks_its_receiver_one_field_per_line() {
        let expected = concat!(
            "fun main() {\n",
            "\tlet shown = \"a block of code, long enough to push the line past the budget\";\n",
            "\tlet blocks = Body {\n",
            "\t\tversion = 1,\n",
            "\t\tblocks = [Inner { kind = \"code\", content = shown.to_uppercase() }],\n",
            "\t}.size();\n",
            "\tprint(blocks);\n",
            "}\n",
        );
        assert_construct(REPRO, expected);
    }

    #[test]
    fn a_receiver_under_the_budget_stays_inline() {
        let source = "fun main() {\n\tlet short = Body { version = 1, blocks = [] }.size();\n}\n";
        assert_construct(source, source);
    }

    #[test]
    fn a_receiver_in_another_literals_field_breaks_inside_it() {
        // kolt's `file_page.vl` shape.
        let source = concat!(
            "fun main() {\n",
            "\tlet message = Message { id = 1, body = MessageBody { version = body_version, ",
            "blocks = [BodyBlock { kind = \"code\", content = shown }] }.to_json() };\n",
            "}\n",
        );
        let expected = concat!(
            "fun main() {\n",
            "\tlet message = Message {\n",
            "\t\tid = 1,\n",
            "\t\tbody = MessageBody {\n",
            "\t\t\tversion = body_version,\n",
            "\t\t\tblocks = [BodyBlock { kind = \"code\", content = shown }],\n",
            "\t\t}.to_json(),\n",
            "\t};\n",
            "}\n",
        );
        assert_construct(source, expected);
    }

    #[test]
    fn a_receiver_as_a_then_arm_breaks_on_the_arms_line() {
        let source = concat!(
            "fun main() {\n",
            "\tlet chosen = flag then Body { version = 1, blocks = [Inner { kind = \"code\", ",
            "content = shown.to_uppercase() }] }.size() else 0;\n",
            "}\n",
        );
        let expected = concat!(
            "fun main() {\n",
            "\tlet chosen = flag\n",
            "\t\tthen Body {\n",
            "\t\t\tversion = 1,\n",
            "\t\t\tblocks = [Inner { kind = \"code\", content = shown.to_uppercase() }],\n",
            "\t\t}.size()\n",
            "\t\telse 0;\n",
            "}\n",
        );
        assert_construct(source, expected);
    }

    #[test]
    fn a_list_receiver_breaks_one_element_per_line() {
        let source = concat!(
            "fun main() {\n",
            "\tlet counted = [\"a block of code, long enough\", \"to push the line past the budget\", ",
            "\"of one hundred columns\"].len();\n",
            "}\n",
        );
        let expected = concat!(
            "fun main() {\n",
            "\tlet counted = [\n",
            "\t\t\"a block of code, long enough\",\n",
            "\t\t\"to push the line past the budget\",\n",
            "\t\t\"of one hundred columns\",\n",
            "\t].len();\n",
            "}\n",
        );
        assert_construct(source, expected);
    }

    /// Two links: the chain splits one link per line, as it did, and the
    /// receiver that still runs its own line out breaks first — the shape a
    /// call receiver takes (E314).
    #[test]
    fn a_two_link_chain_breaks_its_receiver_then_its_links() {
        let source = concat!(
            "fun main() {\n",
            "\tlet two = Body { version = 1, blocks = [Inner { kind = \"code\", content = ",
            "shown.to_uppercase() }] }.to_text().len();\n",
            "}\n",
        );
        let expected = concat!(
            "fun main() {\n",
            "\tlet two = Body {\n",
            "\t\tversion = 1,\n",
            "\t\tblocks = [Inner { kind = \"code\", content = shown.to_uppercase() }],\n",
            "\t}\n",
            "\t\t.to_text()\n",
            "\t\t.len();\n",
            "}\n",
        );
        assert_construct(source, expected);
    }

    /// A chain whose receiver is a CALL is the one-link door's (E314),
    /// unchanged.
    #[test]
    fn a_chain_whose_receiver_is_a_call_is_unchanged() {
        let source = concat!(
            "fun main() {\n",
            "\tlet called = make(1, \"a block of code, long enough to push the line past the budget, ",
            "the call's own\").size();\n",
            "}\n",
        );
        let expected = concat!(
            "fun main() {\n",
            "\tlet called = make(\n",
            "\t\t1,\n",
            "\t\t\"a block of code, long enough to push the line past the budget, the call's own\",\n",
            "\t)\n",
            "\t\t.size();\n",
            "}\n",
        );
        assert_construct(source, expected);
    }
}
