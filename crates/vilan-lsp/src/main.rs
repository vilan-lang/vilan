//! The Vilan language server: a thin tower-lsp front-end over `vilan-core`.
//! Analyzes each open document on change and answers diagnostics, hover,
//! go-to-definition, find-references, and rename — across files into `std`.

#[cfg(test)]
mod book_sync;
mod dead_items;
mod document;
mod hover_blocks;
mod keystroke;
mod line_index;
mod manifest_completion;
mod memory;
mod publish;
mod references;
mod schedule;
mod session_trace;
mod uri;
mod world;

#[cfg(test)]
mod closure_mode_tests;
#[cfg(test)]
mod entry_world_tests;
#[cfg(test)]
mod foreign_spelling_tests;
#[cfg(test)]
mod import_position_tests;
#[cfg(test)]
mod marker_order_tests;
#[cfg(test)]
mod member_admission_tests;
#[cfg(test)]
mod moved_std_path_tests;
#[cfg(test)]
mod named_tuple_tests;
#[cfg(test)]
mod organize_duplicate_tests;
#[cfg(test)]
mod sticky_span_tests;
#[cfg(test)]
mod trait_import_tests;
#[cfg(test)]
mod universal_member_tests;
#[cfg(test)]
mod written_autofocus_tests;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use dashmap::DashMap;
use tower_lsp::jsonrpc::{Error as JsonRpcError, ErrorCode};
use tower_lsp::lsp_types::*;
use tower_lsp::{Client, LanguageServer, LspService, Server, jsonrpc::Result};
use vilan_core::Span;
use vilan_core::analyzer::SourceId;

use crate::document::{
    Document, RETAINED_PROGRAMS, Symbol, SymbolKind as VilanSymbolKind, hash_text,
};
use crate::line_index::LineIndex;
use crate::publish::PublishState;
use crate::schedule::Schedule;
use vilan_core::cancel::CancelToken;
use vilan_ide::{Completion, CompletionFunctionCall, CompletionKind as VilanCompletionKind};

/// How long to wait after the last edit before re-analyzing, so a burst of
/// keystrokes collapses to a single analysis instead of one per character.
const DEBOUNCE_MS: u64 = 150;

/// E124: how long the editor must be at rest before the package clock
/// recomputes a union (`proposal/dead-code-paint.md` §2.4).
///
/// Well above `DEBOUNCE_MS` on purpose: the union costs one full analysis per
/// declared entry, and it must never run inside the debounce window, where the
/// document's own analysis is the thing the user is waiting for. Four windows
/// is the settle a person's typing pause clears and a burst does not.
const UNION_IDLE_MS: u64 = 600;

/// The client's feature settings (VS Code `contributes.configuration`), received
/// as `initializationOptions` at startup and refreshed live by
/// `workspace/didChangeConfiguration`. Defaults preserve today's behavior: every
/// provider on, full function-call completion. (`organizeImports.onSave` is a
/// client-only concern — `editor.codeActionsOnSave` — so the server never reads
/// it.)
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Config {
    inlay_hints_enabled: bool,
    /// E227: `vilan.inlayHints.abbreviate` — show a `[hint]`ed type by the
    /// trait it is used as (`: ~Source<i32>`). On by default; read per
    /// request, so it switches live.
    inlay_hints_abbreviate: bool,
    /// E302: `vilan.inlayHints.chains` — `"every"` (the default) or
    /// `"changes"`. Read per request, so it switches live.
    inlay_hints_chains: keystroke::ChainHints,
    semantic_tokens_enabled: bool,
    completion_function_call: CompletionFunctionCall,
    /// E222: the client pairs a generic `<` ITSELF — it asked
    /// [`OPENS_A_GENERIC_LIST`] before placing a `>`, and it types over that
    /// `>` when the author reaches it — so `onTypeFormatting` must not place
    /// a second one. Declared by the VS Code extension as
    /// `autoClosing.generics` while its `type` override is installed; a
    /// client that never sends it keeps today's `onTypeFormatting` answer,
    /// which is the whole of the pairing an LSP client that cannot move the
    /// caret gets.
    client_closes_generics: bool,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            inlay_hints_enabled: true,
            inlay_hints_abbreviate: true,
            inlay_hints_chains: keystroke::ChainHints::Every,
            semantic_tokens_enabled: true,
            completion_function_call: CompletionFunctionCall::Full,
            client_closes_generics: false,
        }
    }
}

impl Config {
    /// Parses the settings object the client sends. Accepts either the bare
    /// `vilan` config (as `initializationOptions`) or a `{ "vilan": { … } }`
    /// wrapper (as `didChangeConfiguration`'s `settings`). Every field falls back
    /// to its default when absent or the wrong type, so a partial or malformed
    /// payload never silently flips a provider off.
    fn from_settings(settings: &serde_json::Value) -> Self {
        let root = settings.get("vilan").unwrap_or(settings);
        let mut config = Config::default();
        if let Some(enabled) = root
            .pointer("/inlayHints/enabled")
            .and_then(|v| v.as_bool())
        {
            config.inlay_hints_enabled = enabled;
        }
        if let Some(abbreviate) = root
            .pointer("/inlayHints/abbreviate")
            .and_then(|v| v.as_bool())
        {
            config.inlay_hints_abbreviate = abbreviate;
        }
        match root.pointer("/inlayHints/chains").and_then(|v| v.as_str()) {
            Some("changes") => config.inlay_hints_chains = keystroke::ChainHints::Changes,
            Some("every") => config.inlay_hints_chains = keystroke::ChainHints::Every,
            _ => {}
        }
        if let Some(enabled) = root
            .pointer("/semanticTokens/enabled")
            .and_then(|v| v.as_bool())
        {
            config.semantic_tokens_enabled = enabled;
        }
        if let Some(mode) = root
            .pointer("/completion/functionCall")
            .and_then(|v| v.as_str())
        {
            config.completion_function_call = match mode {
                "none" => CompletionFunctionCall::None,
                "parensOnly" => CompletionFunctionCall::ParensOnly,
                // `full` and any unrecognized value keep the default.
                _ => CompletionFunctionCall::Full,
            };
        }
        if let Some(closes) = root
            .pointer("/autoClosing/generics")
            .and_then(|v| v.as_bool())
        {
            config.client_closes_generics = closes;
        }
        config
    }
}

/// Convert a manifest completion candidate to an LSP `CompletionItem` (F5 S5).
/// The item carries an explicit `TextEdit` rather than a bare insertion: a
/// manifest value owns its quotes, so what gets replaced is decided by the
/// schema side (`manifest_completion::completions`), never by the client's idea
/// of where a word starts.
fn to_manifest_item(
    completion: manifest_completion::ManifestCompletion,
    line_index: &LineIndex,
) -> CompletionItem {
    let range = line_index.range(&Span::from(completion.replace));
    CompletionItem {
        label: completion.label,
        kind: Some(if completion.is_key {
            CompletionItemKind::PROPERTY
        } else {
            CompletionItemKind::VALUE
        }),
        documentation: completion.documentation.map(Documentation::String),
        text_edit: Some(CompletionTextEdit::Edit(TextEdit {
            range,
            new_text: completion.insert,
        })),
        ..Default::default()
    }
}

/// Convert a Vilan completion candidate to an LSP `CompletionItem`, applying the
/// `vilan.completion.functionCall` setting and the client's snippet capability
/// to shape a function/method insertion (WO-3). The popup always carries the
/// candidate's signature/type `detail` and `///` documentation.
fn to_completion_item(
    completion: Completion,
    mode: CompletionFunctionCall,
    snippet_support: bool,
    line_index: &LineIndex,
) -> CompletionItem {
    let kind = match completion.kind {
        // The LSP kind set has no macro entry; functions render closest.
        VilanCompletionKind::Macro => CompletionItemKind::FUNCTION,
        VilanCompletionKind::Function => CompletionItemKind::FUNCTION,
        VilanCompletionKind::Method => CompletionItemKind::METHOD,
        VilanCompletionKind::Field => CompletionItemKind::FIELD,
        VilanCompletionKind::Struct => CompletionItemKind::STRUCT,
        VilanCompletionKind::Enum => CompletionItemKind::ENUM,
        VilanCompletionKind::EnumVariant => CompletionItemKind::ENUM_MEMBER,
        VilanCompletionKind::Trait => CompletionItemKind::INTERFACE,
        VilanCompletionKind::Variable => CompletionItemKind::VARIABLE,
        VilanCompletionKind::Module => CompletionItemKind::MODULE,
        VilanCompletionKind::Keyword => CompletionItemKind::KEYWORD,
        VilanCompletionKind::Snippet => CompletionItemKind::SNIPPET,
    };
    let mut item = CompletionItem {
        label: completion.label.clone(),
        kind: Some(kind),
        detail: completion.detail,
        documentation: completion.documentation.map(Documentation::String),
        ..Default::default()
    };
    // A call-shaped insertion applies only to a callable in a call position
    // (`call_parameters` is `Some`) and only when the setting asks for it. `none`
    // keeps today's bare-name insertion. With parameters, a signature-help popup
    // is triggered so the user sees what to fill.
    if let Some(parameters) = completion.call_parameters {
        let call = call_insertion(&completion.label, &parameters, mode, snippet_support);
        if let Some((insert_text, format)) = call {
            item.insert_text = Some(insert_text);
            item.insert_text_format = Some(format);
            if !parameters.is_empty() {
                item.command = Some(Command {
                    title: "Trigger Parameter Hints".to_string(),
                    command: "editor.action.triggerParameterHints".to_string(),
                    arguments: None,
                });
            }
        }
    }
    // A construct snippet (E14) inserts its tab-stopped body when the client can
    // expand snippets, else the bare keyword (a `${1:…}` body would land as
    // literal text). Its `sort_text` starts with `~` so it sorts after every
    // entity and keyword (whose labels start with alphanumerics, all below `~`) —
    // the snippet is offered alongside the names in scope without burying them.
    if let Some(snippet) = completion.snippet {
        let (insert_text, format) = if snippet_support {
            (snippet.body, InsertTextFormat::SNIPPET)
        } else {
            (snippet.fallback.clone(), InsertTextFormat::PLAIN_TEXT)
        };
        item.insert_text = Some(insert_text);
        item.insert_text_format = Some(format);
        item.sort_text = Some(format!("~{}", snippet.fallback));
    }
    // A plain insertion (E160): a struct-initializer field writes `name = `,
    // or the bare `name` where the shorthand applies. No `sort_text` — the
    // fields are the only candidates at that position, so the label order is
    // the right one.
    if let Some(plain) = completion.insert {
        item.insert_text = Some(plain.text);
        item.insert_text_format = Some(if plain.is_snippet {
            InsertTextFormat::SNIPPET
        } else {
            InsertTextFormat::PLAIN_TEXT
        });
    }
    // An auto-import candidate (E54c): LABEL it with the module it comes
    // from (overriding any signature/type `detail` — the point here is
    // making the import visible, not the candidate's shape) and carry the
    // edit that adds it, so accepting the completion adds the import in the
    // same keystroke. Ranked below every in-scope candidate (which sorts by
    // its bare label, `sort_text: None` falling back to it per the LSP spec)
    // and above a construct snippet (`~`-prefixed, above): `|` (0x7C) sits
    // between every label's leading alphanumeric and `~` (0x7E) in ASCII.
    //
    // WITHIN that `|` band, `origin_tier` (E59) buckets before the label:
    // a single digit right after `|` sorts every candidate of a lower tier
    // (the user's own `pkg`) strictly before every candidate of a higher one
    // (`std`'s always-loaded surface), regardless of what the labels
    // themselves are — a plain per-label sort could never do this, since
    // `std`'s capitalized prelude names (`Add`, `BitAnd`, …) sort ahead of
    // an ordinary lowercase identifier in bare string order. The same tier
    // also drives which candidates survive `AUTO_IMPORT_COMPLETION_CAP`'s
    // truncation (`Document::auto_import_completions`) — one field, read in
    // both places, so the server's own candidate order and the client's
    // displayed order can't drift apart.
    if let Some(auto_import) = completion.needs_import {
        item.detail = Some(auto_import.module_path.join("::"));
        item.additional_text_edits = Some(vec![TextEdit {
            range: line_index.range(&auto_import.edit_span),
            new_text: auto_import.edit_replacement,
        }]);
        item.sort_text = Some(format!("|{}{}", auto_import.origin_tier, item.label));
    }
    // E213: an internal candidate survived the engine's prefix rule, so it is
    // shown — LAST, and saying why it is one. `~~` sorts after every label
    // (alphanumeric) and after a construct snippet's single `~`, which is the
    // ordering the ruling asks for: present, and never in front of a name the
    // author should be reaching for. The reason REPLACES the signature in
    // `detail` for the reason an auto-import candidate's module does: what
    // matters about this candidate is not its shape.
    if let Some(reason) = completion.internal {
        item.detail = Some(format!("internal — {reason}"));
        item.sort_text = Some(format!("~~{}", item.label));
    }
    // B620: a head method that does not hand the element back survived the
    // same prefix rule; it is shown last, saying where it belongs.
    if let Some(reason) = completion.admission {
        item.detail = Some(reason);
        item.sort_text = Some(format!("~~{}", item.label));
    }
    // E211: state the prefix this candidate replaces, and the text to filter it
    // by. E194 fixed the hyphenated case from the CLIENT's side, in VS Code's
    // `wordPattern`; every other LSP client has its own word rules and no such
    // file, so `stroke-width` was filtered out of its own list there. A
    // `textEdit` settles it for all of them at once: a client given an explicit
    // range filters against the text in THAT range rather than against its own
    // notion of a word, and accepting the candidate replaces the prefix instead
    // of doubling it.
    //
    // The edit carries whatever insertion the passes above settled on
    // (`insert_text`), because `textEdit` WINS over `insertText` per the spec —
    // leaving the two to disagree would silently drop a call shape or a
    // snippet body. `insert_text` stays set for a client that reads it instead.
    if let Some(span) = completion.replace_span {
        let new_text = item
            .insert_text
            .clone()
            .unwrap_or_else(|| completion.label.clone());
        item.text_edit = Some(CompletionTextEdit::Edit(TextEdit {
            range: line_index.range(&span),
            new_text,
        }));
    }
    item.filter_text = completion.filter_text;
    item
}

/// The insert text (and its format) for a call-shaped completion, or `None` when
/// the setting is `none` — leaving the bare label. The rule itself is
/// `vilan_ide::call_insertion`, shared with the playground (K9); this maps its
/// snippet flag to the wire's `InsertTextFormat`.
fn call_insertion(
    label: &str,
    parameters: &[String],
    mode: CompletionFunctionCall,
    snippet_support: bool,
) -> Option<(String, InsertTextFormat)> {
    let insertion = vilan_ide::call_insertion(label, parameters, mode, snippet_support)?;
    let format = if insertion.is_snippet {
        InsertTextFormat::SNIPPET
    } else {
        InsertTextFormat::PLAIN_TEXT
    };
    Some((insertion.text, format))
}

/// Delta-encode classified spans (E2) into the LSP semantic-token wire form:
/// five integers per token — line delta, character delta, length, type,
/// modifiers — each relative to the token before it.
///
/// `index` must be the ANALYZED snapshot's line index: the spans are program
/// spans, so that is the text they index (S1). Positions AND `length` are in
/// UTF-16 code units, which is the unit the protocol specifies and the one the
/// line index already produces; the byte width this used to send overshot on
/// every line carrying an accent or an emoji, dragging a token's highlight over
/// its neighbours.
fn encode_semantic_tokens(
    tokens: &[(Span, crate::document::TokenKind, u32)],
    index: &LineIndex,
) -> Vec<SemanticToken> {
    let mut data: Vec<SemanticToken> = Vec::with_capacity(tokens.len());
    let mut previous_line = 0u32;
    let mut previous_start = 0u32;
    for (span, kind, modifiers) in tokens {
        let range = index.range(span);
        // A token spanning lines has no wire form at all (one line delta, one
        // width). The classifier only ever produces name-sized spans, so this
        // is unreachable — dropped rather than encoded at a bogus width, and
        // never a panic. Saturating deltas below are the same totality: the
        // tokens are sorted (pinned in `document.rs`), and a language server
        // must not abort if that ever stops being true.
        if range.end.line != range.start.line {
            continue;
        }
        let line = range.start.line;
        let start = range.start.character;
        let delta_line = line.saturating_sub(previous_line);
        let delta_start = if delta_line == 0 {
            start.saturating_sub(previous_start)
        } else {
            start
        };
        data.push(SemanticToken {
            delta_line,
            delta_start,
            length: range.end.character.saturating_sub(start),
            token_type: *kind as u32,
            token_modifiers_bitset: *modifiers,
        });
        previous_line = line;
        previous_start = start;
    }
    data
}

/// The delta between two encoded token streams, as ONE minimal edit: trim
/// the common prefix and suffix (in whole tokens), replace the middle. The
/// wire counts RAW INTEGERS, five per token (`SemanticTokensEdit.start` /
/// `delete_count` index the flat data array the tokens serialize into), so
/// the token counts convert at the edge. Identical streams are zero edits —
/// the cheapest possible answer to an unchanged refresh (backlog B39b).
fn token_delta(previous: &[SemanticToken], current: &[SemanticToken]) -> Vec<SemanticTokensEdit> {
    let prefix = previous
        .iter()
        .zip(current.iter())
        .take_while(|(a, b)| a == b)
        .count();
    let suffix = previous[prefix..]
        .iter()
        .rev()
        .zip(current[prefix..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    if prefix == previous.len() && previous.len() == current.len() {
        return Vec::new();
    }
    vec![SemanticTokensEdit {
        start: (prefix * 5) as u32,
        delete_count: ((previous.len() - prefix - suffix) * 5) as u32,
        data: Some(current[prefix..current.len() - suffix].to_vec()),
    }]
}

/// A fresh `result_id` for a semantic-token response — process-unique is all
/// the protocol asks (a client echoes it verbatim on the next delta request).
fn fresh_result_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed).to_string()
}

/// Convert a Vilan outline node to an LSP `DocumentSymbol`.
#[allow(deprecated)]
/// One outline entry on the wire, its spans carried from the analyzed text
/// onto the live one (E279). `None` when an edit took the declaration's
/// extent away; a name an edit is mid-way through keeps the entry, its
/// selection collapsed to the declaration's start.
fn to_lsp_symbol(
    symbol: Symbol,
    document: &Document,
    trail: &keystroke::EditTrail<'_>,
) -> Option<DocumentSymbol> {
    let range = document.live_range_through(trail, &symbol.full)?;
    let selection_range = document
        .live_range_through(trail, &symbol.selection)
        .unwrap_or(Range::new(range.start, range.start));
    let kind = match symbol.kind {
        VilanSymbolKind::Function => SymbolKind::FUNCTION,
        VilanSymbolKind::Struct => SymbolKind::STRUCT,
        VilanSymbolKind::Field => SymbolKind::FIELD,
        VilanSymbolKind::Enum => SymbolKind::ENUM,
        VilanSymbolKind::Trait => SymbolKind::INTERFACE,
    };
    let children = symbol
        .children
        .into_iter()
        .filter_map(|child| to_lsp_symbol(child, document, trail))
        .collect::<Vec<_>>();
    Some(DocumentSymbol {
        name: symbol.name,
        detail: None,
        kind,
        tags: None,
        deprecated: None,
        range,
        selection_range,
        children: if children.is_empty() {
            None
        } else {
            Some(children)
        },
    })
}

/// E279: every open document's edit trail, index-aligned with `open` — built
/// once per request, so a find-references answering hundreds of spans pays
/// for each document's trail once.
fn edit_trails<'a>(
    open: &'a [dashmap::mapref::multiple::RefMulti<'_, Url, Document>],
) -> Vec<keystroke::EditTrail<'a>> {
    open.iter()
        .map(|entry| entry.value().edit_trail())
        .collect()
}

/// An open `vilan.toml`: its text and a line index, which is everything
/// manifest completion needs (no analysis, no diagnostics of its own — the
/// manifest's diagnostics come from the packages that read it, see
/// `document::ManifestProblem`).
struct ManifestDocument {
    text: String,
    line_index: LineIndex,
}

impl ManifestDocument {
    fn new(text: String) -> ManifestDocument {
        ManifestDocument {
            line_index: LineIndex::new(&text),
            text,
        }
    }
}

/// The refusal a program-space *mutating* request answers while the live buffer
/// has advanced past the analyzed snapshot (S3): its edits would be computed
/// against one text and applied to another. Two spellings, chosen by how the
/// client surfaces them:
///
/// - [`still_analyzing`] — `-32803`, the protocol's `RequestFailed`, spelled
///   through `ServerError` because that one really is absent from tower-lsp
///   0.20's `ErrorCode`. For requests the user invoked EXPLICITLY (rename):
///   `vscode-languageclient` rethrows it without a toast (`rename.js` passes
///   `showNotification: false`) and the rename widget shows this message
///   inline — the user learns why nothing happened.
/// - [`content_modified`] — the named `ContentModified` variant, the code LSP
///   defines for "the content changed under this request". For requests that
///   fire AUTOMATICALLY (code actions: menu population, `organizeImports.onSave`,
///   `codeActionsOnSave`): the client swallows it silently and uses the default
///   empty answer (`handleFailedRequest`), so a save mid-typing is a clean
///   no-op. Any other code on this path raises an error toast — with
///   `showNotification` defaulted true, "Request textDocument/codeAction
///   failed." would pop on every save inside the debounce window.
fn still_analyzing() -> JsonRpcError {
    JsonRpcError {
        code: ErrorCode::ServerError(-32803),
        message: "still analyzing this file; retry in a moment".into(),
        data: None,
    }
}

/// See [`still_analyzing`]: the silent spelling, for refusals of automatic
/// requests. The message rides along for wire logs; clients don't show it.
fn content_modified() -> JsonRpcError {
    JsonRpcError {
        code: ErrorCode::ContentModified,
        message: "still analyzing this file; retry in a moment".into(),
        data: None,
    }
}

/// A rename that cannot produce a COMPLETE edit set refuses, carrying the
/// reason (kolt.local 002). The same `-32803` `RequestFailed` spelling rename's
/// other refusals use, so the client surfaces the message inline on the rename
/// widget rather than as a toast — the user is standing at the symbol, and the
/// reason is about that symbol.
fn rename_refused(refusal: &crate::document::RenameRefusal) -> JsonRpcError {
    JsonRpcError {
        code: ErrorCode::ServerError(-32803),
        message: refusal.message().into(),
        data: None,
    }
}

/// The refusal a PANICKED edit-producing handler answers with (B40). Rename
/// and formatting return edits; their empty answer reads as "nothing to do",
/// which a failure is not — so they refuse, in the inline no-toast spelling
/// `still_analyzing` documents.
fn handler_panicked() -> JsonRpcError {
    JsonRpcError {
        code: ErrorCode::ServerError(-32803),
        message: "the request failed inside the language server; this is a vilan-lsp bug".into(),
        data: None,
    }
}

/// The human part of a panic payload (`panic!` carries a `&str` or `String`;
/// anything else renders opaquely).
fn panic_message(payload: &(dyn std::any::Any + Send)) -> &str {
    payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("<non-string panic payload>")
}

/// Whether `uri` names a `vilan.toml`. The extension registers manifests with
/// the server by PATH (any language id), so this is the routing question every
/// document notification asks first.
fn is_manifest(uri: &Url) -> bool {
    uri.path()
        .rsplit('/')
        .next()
        .is_some_and(|name| name == "vilan.toml")
}

/// Whether `uri` names a vilan source file — asked of watched-file events
/// (E127), which arrive for whatever the client's watcher glob matched and are
/// not routed by `documentSelector` the way requests are.
///
/// On the URI path rather than through `to_file_path`, exactly as
/// [`is_manifest`] is: an event can name a file that no longer exists (a
/// delete) or one that never will (a directory the watcher reported), and
/// neither has to resolve for the extension to be readable.
fn is_vilan_source(uri: &Url) -> bool {
    uri.path()
        .rsplit('/')
        .next()
        .is_some_and(|name| name.ends_with(".vl") && name.len() > 3)
}

struct Backend {
    client: Client,
    documents: Arc<DashMap<Url, Document>>,
    /// What `semanticTokens/full` (or a delta response) last SENT per
    /// document, keyed by its `result_id` — the delta path's baseline
    /// (backlog B39b). Evicted on close; a stale or unknown id simply
    /// answers full again.
    semantic_token_cache: Arc<DashMap<Url, (String, Vec<SemanticToken>)>>,
    /// Open `vilan.toml` buffers (F5 S5). A manifest is TOML, not vilan: it is
    /// kept HERE rather than in `documents` so nothing ever hands it to
    /// `Document::analyze`, which would publish a wall of lexer errors on a
    /// perfectly good manifest. Completion is all it feeds.
    manifests: Arc<DashMap<Url, ManifestDocument>>,
    /// M26: what analysis each open document owes, and how to stop the ones it
    /// no longer does — the edit generation a debounced pause compares itself
    /// against, plus the cancellation token of every analysis in flight for
    /// that document. `did_open` registers a generation here like an edit does
    /// (E123 routed it through the same scheduling, but it registered nothing),
    /// so an edit right after an open supersedes the open's analysis instead of
    /// racing it.
    schedule: Arc<Schedule>,
    /// M26: how many analyses this session started, landed and cancelled — the
    /// session trace's second line, and what the cancellation pins read.
    analyses: Arc<session_trace::AnalysisTally>,
    /// The publish planner (backlog E6): every open document's last
    /// diagnostic groups, merged per target URI so shared dependencies show
    /// the union of their importers' views, and stale targets get explicit
    /// empties. Locked only around synchronous planning, never across an
    /// await.
    ///
    /// Every lock of this mutex — and of [`Backend::config`] below — RECOVERS
    /// from poisoning with `PoisonError::into_inner` (backlog E97, the tree's
    /// one posture). This server is the exact architecture the posture is for:
    /// `fenced` CATCHES a per-request panic so one bad request answers its
    /// fallback instead of locking the user out, and a propagated poison would
    /// undo that by wedging every later request on a mutex the caught panic left
    /// behind. This is the one shared structure here that a panic could leave
    /// *stale* rather than merely absent, which is why `plan_publish` drops the
    /// re-planning owner's entry before it computes the new one — see there.
    publish_state: Arc<std::sync::Mutex<PublishState>>,
    /// Line indices for files that are on disk and not buffered — `std`, and
    /// the workspace files a cross-file definition or reference reaches — so a
    /// query does not re-read and re-index one on every lookup. Each entry
    /// carries the [`FileStamp`] it was built from and is only served while the
    /// file still matches it (E112).
    line_indices: Arc<DashMap<PathBuf, (FileStamp, Arc<LineIndex>)>>,
    /// The client's feature settings, seeded from `initializationOptions` and
    /// updated live by `workspace/didChangeConfiguration`. Read per request
    /// (`inlay_hint`, `semantic_tokens_full`, …) so a toggle takes effect without
    /// re-registering capabilities. Poison-recovering like `publish_state`
    /// (E97); every write is a whole-value assignment, so a recovered guard
    /// reads either the old `Config` or the new one, never a mixture.
    config: Arc<std::sync::RwLock<Config>>,
    /// Whether the client can render snippet completions (`$1`/`${1:name}`
    /// tab-stops). Captured from `ClientCapabilities` at `initialize` (fixed for
    /// the session); when absent, call-shaped completions degrade to plain text
    /// (WO-3).
    snippet_support: Arc<AtomicBool>,
    /// The WORLD revision (E117): bumped by every notification that changes what
    /// an analysis would read — an open, an edit, a close, a save. An analysis
    /// is stamped with the value it started from
    /// ([`Document::stamp_analysis`]), which orders two results that finish out
    /// of order even when neither document's own text moved: a dependent's
    /// buffer is unchanged by an edit in the module it imports, so text equality
    /// cannot separate "read the module mid-edit" from "read it restored", and
    /// the loser used to publish last. That is the ghost diagnostic.
    revision: Arc<AtomicU64>,
    /// Serializes a publish's PLAN with its SEND (E117). The planner is a
    /// synchronous mutex, so plan order is well defined; without this gate the
    /// `publish_diagnostics` awaits of two publishes could still interleave and
    /// deliver the older plan last, which is the same ghost by a different
    /// route. Held across the sends and nothing else — the analyses themselves
    /// stay fully concurrent.
    publish_gate: Arc<tokio::sync::Mutex<()>>,
    /// E124's package clock, keyed by the directory of the package's
    /// `vilan.toml`: the last completed union of the pruner's reachability
    /// across the package's entries, the edit revision each package is at, and
    /// the token that stops a union an edit has already invalidated.
    ///
    /// Per PACKAGE, which is what makes it new machinery: every other cache in
    /// `Backend` is per-URI or per-path, and this one deliberately is not — the
    /// question "does any entry reach this item" has no per-file answer.
    ///
    /// The three move together. An edit bumps `package_revision`, cancels
    /// `union_tokens`' entry and REMOVES `package_unions`, which is the
    /// withdrawal and needs no analysis; the clock re-inserts a union only if
    /// the revision it started from is still current, which is the restoration
    /// and rides an idle timer well above the debounce.
    package_unions: Arc<DashMap<PathBuf, Arc<dead_items::PackageReach>>>,
    package_revision: Arc<DashMap<PathBuf, u64>>,
    union_tokens: Arc<DashMap<PathBuf, Vec<CancelToken>>>,
    /// M104: the union leg each declared entry's last landed WORLD analysis
    /// answers, keyed by the entry's canonical path and read off that analysis
    /// on its own thread — so the clock can take a current one instead of
    /// analyzing the entry again. Since entry-world analysis an entry's world
    /// is analyzed whenever any document it serves is edited, open or not.
    /// See [`LandedEntryLeg`].
    entry_legs: Arc<DashMap<PathBuf, LandedEntryLeg>>,
    /// M104: the worlds of entries the editor does NOT have open, keyed by the
    /// entry's canonical path — kept while a document they serve is open, so
    /// their diagnostics can be republished and, at the last close, retired.
    /// An open entry's world is its own document.
    worlds: Arc<DashMap<PathBuf, WorldEntry>>,
    /// M104's hybrid: the entry worlds a LONE document's cross-file requests
    /// read, keyed by the entry's canonical path — built on demand by the first
    /// Find References or rename (`Backend::reference_world`), kept until an
    /// edit stales them (`did_change` drops them), and evicted once no lone
    /// document belongs to them. Never published: the lone document's own
    /// analysis owns its diagnostics.
    reference_worlds: Arc<DashMap<PathBuf, ReferenceWorld>>,
    /// M63: the documents the editor has most recently worked IN, newest
    /// first, at most [`RETAINED_PROGRAMS`] of them — and therefore the
    /// documents that keep their `Program`. Every other open document holds
    /// its editor tables and re-analyzes when it is focused again.
    ///
    /// A `Vec` under a plain mutex rather than a map: it is two entries, the
    /// operation on it is "move this one to the front", and the order IS the
    /// state. Poison-recovering like every other synchronous lock here (E97).
    focus: Arc<std::sync::Mutex<Vec<Url>>>,
    /// M110 S1: the document the user last TYPED into, canonical — the hot
    /// seed a world analysis hands the analyzer (`Workspace::hot_seeds`), whose
    /// reverse import closure is the part of the entry's world re-walked per
    /// keystroke while the rest is served from the stored prefix.
    edited: Arc<std::sync::Mutex<Option<PathBuf>>>,
    /// E197: the formatting decline each document was last TOLD about, by
    /// cause. `window/showMessage` is a toast and format-on-save fires on every
    /// save, so a file the printer cannot render would raise one per save
    /// otherwise — which is how a useful message becomes noise the user turns
    /// off. One per file per cause: the same decline stays quiet, a DIFFERENT
    /// one speaks (the author moved the construct, or fixed one gap and met
    /// another), and a format that succeeds clears the entry so the next
    /// decline is heard again. Evicted on close like every other per-URI table
    /// here.
    formatting_declines: Arc<DashMap<Url, String>>,
}

/// What a cached read of a file is only valid for: the file's length and its
/// modification time, as one comparable value (E112).
///
/// This is the whole invalidation rule for [`Backend::line_indices`]. It is
/// deliberately not a content hash — the point of the cache is to avoid reading
/// the file, and a `metadata` call is orders of magnitude cheaper than a read
/// plus an index build, so the cache keeps the win it exists for and stops
/// answering for text that is gone.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct FileStamp {
    length: u64,
    modified: Option<std::time::SystemTime>,
}

/// The current stamp of the file at `path`, or `None` when it cannot be
/// stat-ed — which is the "do not cache this" answer: an entry with no stamp
/// could never be invalidated, which is the bug.
fn file_stamp(path: &Path) -> Option<FileStamp> {
    let metadata = std::fs::metadata(path).ok()?;
    Some(FileStamp {
        length: metadata.len(),
        modified: metadata.modified().ok(),
    })
}

/// Locate the `std` package directory: `$VILAN_STD` (a vilan checkout's `vilan/std`
/// is reached ONLY this way - or the editor's `vilan.stdPath` - never by walking the
/// document's ancestors, N168), else the server's own embedded std. `resolve_std`
/// reads its `[library]` manifest (or falls back to the layer convention if the path
/// is a bare source root).
///
/// The `start` is kept for the signature's callers: a document no longer chooses its
/// toolchain. The ancestor walk for `vilan/std` ran an INSTALLED server against the
/// nearest checkout's (possibly edited) std - a v0.47.0 probe written under a worktree
/// compiled against the worktree's std - and made every std edit during a running
/// suite change what each later-spawned compile read.
fn discover_std_dir(_start: &Path) -> PathBuf {
    if let Some(path) = std::env::var_os("VILAN_STD") {
        return PathBuf::from(path);
    }
    // Materialize the server's own embedded std (real files, so definitions into
    // std keep resolving); the CLI does the same, so both tools see the identical
    // std from any directory. On a materialization failure (no writable home OR
    // temp dir) the path is left nonexistent and imports diagnose it.
    vilan_embedded::materialize()
        .unwrap_or_else(|_| PathBuf::from("<the embedded std could not be materialized>"))
}

#[cfg(test)]
mod std_discovery_tests {
    use super::discover_std_dir;

    /// N168: a checkout above the document is NOT the server's std. The ancestor walk for
    /// `vilan/std` used to take the nearest one, so an installed server opened on a worktree's
    /// file served that worktree's (possibly edited) std; `$VILAN_STD` / `vilan.stdPath` is the
    /// explicit way now. The stand-in checkout carries an empty std; the answer must still be
    /// the materialized embedded one.
    #[test]
    fn a_checkout_above_the_document_is_not_the_servers_std() {
        let root = std::env::temp_dir().join(format!("vilan-lsp-n168-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let std = root.join("vilan").join("std");
        std::fs::create_dir_all(std.join("src")).unwrap();
        std::fs::write(std.join("vilan.toml"), "[library]\nname = \"std\"\n").unwrap();
        let document = root.join("target").join("probe").join("main.vl");
        let discovered = discover_std_dir(&document);
        let _ = std::fs::remove_dir_all(&root);
        assert_ne!(discovered, std, "the nearest checkout's std was taken");
        assert!(
            discovered.join("src/lib.vl").is_file(),
            "expected the materialized embedded std, got {discovered:?}"
        );
    }

    #[test]
    fn a_document_outside_any_checkout_falls_back_to_the_embedded_std() {
        // A kolt-shaped path: no ancestor contains `vilan/std`. The fallback
        // must be the server's own materialized std — a real, complete package
        // directory that resolves from anywhere — not a compile-time path into
        // the machine the server happened to be built on.
        //
        // Built from the temp dir rather than written as a `/tmp/...` literal so
        // the "no ancestor is a checkout" premise holds on Windows too, where a
        // unix-absolute literal is a RELATIVE path and its ancestors are the
        // current directory's — i.e. this very checkout (windows-support.md §4).
        // The directories are never created, so nothing on the walk exists.
        let outside = std::env::temp_dir()
            .join("definitely")
            .join("not")
            .join("a")
            .join("checkout")
            .join("main.vl");
        assert!(!outside.exists(), "the fixture path must not exist");
        let discovered = discover_std_dir(&outside);
        assert!(
            discovered.is_absolute()
                && discovered.join("vilan.toml").is_file()
                && discovered.join("src/lib.vl").is_file(),
            "expected the materialized embedded std, got {discovered:?}"
        );
    }
}

#[cfg(test)]
mod config_tests {
    use super::{CompletionFunctionCall, Config};
    use serde_json::json;

    // Defaults preserve today's behavior: every provider on, full completion.
    /// E302: `vilan.inlayHints.chains` reads `"every"` (the default) or
    /// `"changes"`.
    #[test]
    fn config_parses_inlay_hints_chains() {
        use crate::keystroke::ChainHints;
        assert_eq!(Config::default().inlay_hints_chains, ChainHints::Every);
        assert_eq!(
            Config::from_settings(&json!({ "inlayHints": { "chains": "changes" } }))
                .inlay_hints_chains,
            ChainHints::Changes
        );
        assert_eq!(
            Config::from_settings(&json!({ "vilan": { "inlayHints": { "chains": "every" } } }))
                .inlay_hints_chains,
            ChainHints::Every
        );
        // An unknown spelling keeps the default rather than flipping anything.
        assert_eq!(
            Config::from_settings(&json!({ "inlayHints": { "chains": "some" } }))
                .inlay_hints_chains,
            ChainHints::Every
        );
    }

    /// E227 (Q4): `vilan.inlayHints.abbreviate` is on unless a client says
    /// otherwise, in either payload shape, and a wrong-typed value keeps the
    /// default rather than flipping it.
    #[test]
    fn config_parses_inlay_hints_abbreviate() {
        assert!(Config::default().inlay_hints_abbreviate);
        assert!(
            !Config::from_settings(&json!({ "inlayHints": { "abbreviate": false } }))
                .inlay_hints_abbreviate
        );
        let wrapped = Config::from_settings(&json!({
            "vilan": { "inlayHints": { "abbreviate": false, "enabled": true } },
        }));
        assert!(!wrapped.inlay_hints_abbreviate && wrapped.inlay_hints_enabled);
        assert!(
            Config::from_settings(&json!({ "inlayHints": { "abbreviate": "no" } }))
                .inlay_hints_abbreviate
        );
    }

    #[test]
    fn defaults_preserve_todays_behavior() {
        let config = Config::default();
        assert!(config.inlay_hints_enabled);
        assert!(config.semantic_tokens_enabled);
        assert_eq!(
            config.completion_function_call,
            CompletionFunctionCall::Full
        );
    }

    // `initializationOptions` sends the bare `vilan` config object.
    #[test]
    fn parses_the_bare_vilan_object() {
        let config = Config::from_settings(&json!({
            "inlayHints": { "enabled": false },
            "semanticTokens": { "enabled": false },
            "completion": { "functionCall": "parensOnly" },
        }));
        assert!(!config.inlay_hints_enabled);
        assert!(!config.semantic_tokens_enabled);
        assert_eq!(
            config.completion_function_call,
            CompletionFunctionCall::ParensOnly
        );
    }

    // `didChangeConfiguration` wraps it as `{ "vilan": { … } }`; unspecified
    // fields keep their defaults.
    #[test]
    fn parses_the_wrapped_settings_and_keeps_unset_defaults() {
        let config = Config::from_settings(&json!({
            "vilan": {
                "inlayHints": { "enabled": false },
                "completion": { "functionCall": "none" },
            },
        }));
        assert!(!config.inlay_hints_enabled);
        assert!(config.semantic_tokens_enabled);
        assert_eq!(
            config.completion_function_call,
            CompletionFunctionCall::None
        );
    }

    // E222: the declaration is the client's, and only a client that makes it
    // stands `onTypeFormatting` down — absent, it is off.
    #[test]
    fn the_client_declares_that_it_closes_generics() {
        assert!(!Config::default().client_closes_generics);
        assert!(
            Config::from_settings(&json!({ "autoClosing": { "generics": true } }))
                .client_closes_generics
        );
        assert!(
            Config::from_settings(&json!({ "vilan": { "autoClosing": { "generics": true } } }))
                .client_closes_generics
        );
        assert!(
            !Config::from_settings(&json!({ "autoClosing": { "generics": "yes" } }))
                .client_closes_generics
        );
    }

    // A partial, empty, or malformed payload never silently flips a provider off:
    // wrong types and unknown enum values fall back to the default.
    #[test]
    fn a_malformed_payload_keeps_defaults() {
        assert_eq!(Config::from_settings(&json!({})), Config::default());
        let config = Config::from_settings(&json!({
            "inlayHints": { "enabled": "yes" },
            "completion": { "functionCall": 3 },
        }));
        assert!(config.inlay_hints_enabled);
        assert_eq!(
            config.completion_function_call,
            CompletionFunctionCall::Full
        );
        let config = Config::from_settings(&json!({ "completion": { "functionCall": "wat" } }));
        assert_eq!(
            config.completion_function_call,
            CompletionFunctionCall::Full
        );
    }
}

#[cfg(test)]
mod manifest_routing_tests {
    use super::{ManifestDocument, is_manifest, to_manifest_item};
    use crate::manifest_completion;
    use tower_lsp::lsp_types::{CompletionItemKind, CompletionTextEdit, Url};

    // The routing question every notification asks. A manifest must never reach
    // `Document::analyze` (TOML through the vilan lexer is a wall of nonsense),
    // and a vilan file must never reach the manifest handler.
    #[test]
    fn only_a_file_named_vilan_toml_routes_to_the_manifest_handler() {
        let manifest = |path: &str| is_manifest(&Url::parse(path).expect("a url"));
        assert!(manifest("file:///work/app/vilan.toml"));
        assert!(manifest("file:///vilan.toml"));
        assert!(!manifest("file:///work/app/src/main.vl"));
        assert!(!manifest("file:///work/app/vilan.toml.bak"));
        assert!(!manifest("file:///work/app/Cargo.toml"));
        // A directory that merely CONTAINS the name is not the manifest.
        assert!(!manifest("file:///work/vilan.toml/notes.txt"));
    }

    // The completion an editor actually receives: an explicit text edit whose
    // range is the value token (quotes included), so applying it leaves valid
    // TOML rather than `""node"`.
    #[test]
    fn a_value_completion_arrives_as_a_text_edit_over_the_value_token() {
        let text = "[package]\nname = \"app\"\ntarget = \"\"\n";
        let offset = text.find("\"\"\n").expect("the empty value") + 1;
        let manifest = ManifestDocument::new(text.to_string());
        let item = manifest_completion::completions(&manifest.text, offset)
            .into_iter()
            .find(|item| item.label == "browser")
            .expect("`browser` is offered for a target");
        let converted = to_manifest_item(item, &manifest.line_index);
        assert_eq!(converted.kind, Some(CompletionItemKind::VALUE));
        let Some(CompletionTextEdit::Edit(edit)) = converted.text_edit else {
            panic!("a manifest completion carries its own edit");
        };
        assert_eq!(edit.new_text, "\"browser\"");
        // Line 2 (`target = …`), over both quotes.
        assert_eq!(edit.range.start.line, 2);
        assert_eq!(edit.range.start.character, 9);
        assert_eq!(edit.range.end.line, 2);
        assert_eq!(edit.range.end.character, 11);
    }

    #[test]
    fn a_key_completion_arrives_as_a_property() {
        let text = "[build]\npres\n";
        let offset = text.find("\npres").expect("the partial key") + 5;
        let manifest = ManifestDocument::new(text.to_string());
        let item = manifest_completion::completions(&manifest.text, offset)
            .into_iter()
            .find(|item| item.label == "preset")
            .expect("`preset` is offered in `[build]`");
        let converted = to_manifest_item(item, &manifest.line_index);
        assert_eq!(converted.kind, Some(CompletionItemKind::PROPERTY));
        let Some(CompletionTextEdit::Edit(edit)) = converted.text_edit else {
            panic!("a manifest completion carries its own edit");
        };
        assert_eq!(edit.new_text, "preset");
        assert_eq!(edit.range.start.character, 0);
        assert_eq!(edit.range.end.character, 4);
    }
}

#[cfg(test)]
mod completion_item_tests {
    use super::{CompletionFunctionCall, to_completion_item};
    use crate::line_index::LineIndex;
    use tower_lsp::lsp_types::{
        CompletionItemKind, CompletionTextEdit, Documentation, InsertTextFormat,
    };
    use vilan_ide::{AutoImport, Completion, CompletionKind, SnippetInsertion};

    /// An empty-buffer index — every fixture below whose `needs_import` is
    /// `None` never consults it, so its content doesn't matter.
    fn blank_index() -> LineIndex {
        LineIndex::new("")
    }

    /// A function candidate as `Document` would hand it over: a full signature,
    /// a doc, and `call_parameters` naming the arguments (`None` = a bare name).
    fn function(call_parameters: Option<Vec<&str>>) -> Completion {
        Completion {
            label: "connect".to_string(),
            kind: CompletionKind::Function,
            detail: Some("fun connect(host: str, port: i32): Socket".to_string()),
            documentation: Some("Opens a connection.".to_string()),
            call_parameters: call_parameters
                .map(|names| names.into_iter().map(str::to_string).collect()),
            snippet: None,
            insert: None,
            filter_text: None,
            replace_span: None,
            internal: None,
            admission: None,
            needs_import: None,
        }
    }

    // WO-3 `full`: each parameter becomes a named tab-stop, the cursor lands
    // after the call, and the signature-help popup is triggered.
    #[test]
    fn full_mode_inserts_named_parameter_placeholders() {
        let item = to_completion_item(
            function(Some(vec!["host", "port"])),
            CompletionFunctionCall::Full,
            true,
            &blank_index(),
        );
        assert_eq!(
            item.insert_text.as_deref(),
            Some("connect(${1:host}, ${2:port})$0")
        );
        assert_eq!(item.insert_text_format, Some(InsertTextFormat::SNIPPET));
        assert_eq!(
            item.command
                .as_ref()
                .map(|command| command.command.as_str()),
            Some("editor.action.triggerParameterHints"),
            "parameters present ⇒ trigger the hints popup"
        );
    }

    // WO-3 `parensOnly`: the parentheses are inserted with the cursor between
    // them, no named placeholders.
    #[test]
    fn parens_only_mode_positions_cursor_inside_parens() {
        let item = to_completion_item(
            function(Some(vec!["host", "port"])),
            CompletionFunctionCall::ParensOnly,
            true,
            &blank_index(),
        );
        assert_eq!(item.insert_text.as_deref(), Some("connect($0)"));
        assert_eq!(item.insert_text_format, Some(InsertTextFormat::SNIPPET));
        assert!(item.command.is_some(), "parameters present ⇒ trigger hints");
    }

    // WO-3 `none`: today's behavior — a bare name (no `insert_text`, so the
    // client inserts the label), and no hints command.
    #[test]
    fn none_mode_leaves_a_bare_name() {
        let item = to_completion_item(
            function(Some(vec!["host"])),
            CompletionFunctionCall::None,
            true,
            &blank_index(),
        );
        assert!(item.insert_text.is_none(), "the bare label is inserted");
        assert!(item.insert_text_format.is_none());
        assert!(item.command.is_none());
    }

    // WO-3: a zero-parameter callable inserts `name()$0` in BOTH call modes —
    // and, having no parameters, triggers no hints popup.
    #[test]
    fn zero_parameter_call_inserts_empty_parens_and_no_hints() {
        for mode in [
            CompletionFunctionCall::Full,
            CompletionFunctionCall::ParensOnly,
        ] {
            let item = to_completion_item(function(Some(vec![])), mode, true, &blank_index());
            assert_eq!(item.insert_text.as_deref(), Some("connect()$0"), "{mode:?}");
            assert_eq!(item.insert_text_format, Some(InsertTextFormat::SNIPPET));
            assert!(item.command.is_none(), "no parameters ⇒ no hints: {mode:?}");
        }
    }

    // WO-3: without client snippet support, a call-shaped insertion degrades to
    // plain `name()` (a snippet's tab-stops would otherwise show as literals).
    #[test]
    fn without_snippet_support_degrades_to_plain_parens() {
        let item = to_completion_item(
            function(Some(vec!["host", "port"])),
            CompletionFunctionCall::Full,
            false,
            &blank_index(),
        );
        assert_eq!(item.insert_text.as_deref(), Some("connect()"));
        assert_eq!(item.insert_text_format, Some(InsertTextFormat::PLAIN_TEXT));
    }

    // WO-3: a candidate with `call_parameters == None` (a non-callable, or one
    // the escape hatches suppressed) stays a bare name even in `full` mode.
    #[test]
    fn non_callable_stays_bare_in_full_mode() {
        let mut candidate = function(None);
        candidate.kind = CompletionKind::Struct;
        let item = to_completion_item(
            candidate,
            CompletionFunctionCall::Full,
            true,
            &blank_index(),
        );
        assert!(item.insert_text.is_none());
        assert!(item.command.is_none());
    }

    // WO-3: the popup always carries the signature `detail` and the `///`
    // documentation, independent of the insertion mode.
    #[test]
    fn detail_and_documentation_reach_the_item() {
        let item = to_completion_item(
            function(Some(vec!["host"])),
            CompletionFunctionCall::Full,
            true,
            &blank_index(),
        );
        assert_eq!(
            item.detail.as_deref(),
            Some("fun connect(host: str, port: i32): Socket")
        );
        assert!(
            matches!(item.documentation, Some(Documentation::String(doc)) if doc == "Opens a connection."),
            "the doc paragraph is attached"
        );
    }

    /// A construct-snippet candidate as `Document` hands it over (E14): the
    /// distinguishing label, a `Snippet` kind, and the tab-stopped body with its
    /// bare-keyword fallback.
    fn construct_snippet() -> Completion {
        Completion {
            label: "for … in { }".to_string(),
            kind: CompletionKind::Snippet,
            detail: Some("iterate over a collection".to_string()),
            documentation: None,
            call_parameters: None,
            snippet: Some(SnippetInsertion {
                body: "for ${1:item} in ${2:items} {\n\t$0\n}".to_string(),
                fallback: "for".to_string(),
            }),
            insert: None,
            filter_text: None,
            replace_span: None,
            internal: None,
            admission: None,
            needs_import: None,
        }
    }

    /// An auto-import candidate as `Document::auto_import_completions` hands
    /// it over (E54c): labeled with its module and carrying the edit that
    /// adds it. `tier` mirrors [`crate::document::AutoImport::origin_tier`]
    /// (E59) — `2` is `std`'s.
    fn auto_import_candidate(label: &str, module_path: &[&str], tier: u8) -> Completion {
        Completion {
            label: label.to_string(),
            kind: CompletionKind::Struct,
            detail: None,
            documentation: None,
            call_parameters: None,
            snippet: None,
            insert: None,
            filter_text: None,
            replace_span: None,
            internal: None,
            admission: None,
            needs_import: Some(AutoImport {
                module_path: module_path.iter().map(|part| part.to_string()).collect(),
                edit_span: vilan_core::Span { start: 0, end: 0 },
                edit_replacement: format!("import {}::{label};\n", module_path.join("::")),
                origin_tier: tier,
            }),
        }
    }

    // --- E211: the prefix a candidate replaces, and what to filter by -------

    /// A `LineIndex` over one line of text, for the range conversions below.
    fn index_over(text: &str) -> LineIndex {
        LineIndex::new(text)
    }

    // A candidate carrying a replace span becomes a `textEdit` over exactly
    // that range, and the edit's text is the INSERTION the other passes
    // settled on — `textEdit` wins over `insertText` per the spec, so the two
    // disagreeing would silently drop a call shape.
    #[test]
    fn e211_a_replace_span_becomes_a_text_edit_carrying_the_insertion() {
        let text = "\t\t<svg stroke-w";
        let mut candidate = function(Some(vec!["host"]));
        candidate.label = "stroke-width".to_string();
        candidate.filter_text = Some("stroke-width".to_string());
        candidate.replace_span = Some(vilan_core::Span {
            start: text.find("stroke-w").expect("the prefix"),
            end: text.len(),
        });
        let item = to_completion_item(
            candidate,
            CompletionFunctionCall::Full,
            true,
            &index_over(text),
        );
        let CompletionTextEdit::Edit(edit) = item.text_edit.expect("a text edit") else {
            panic!("a plain edit, not an insert/replace pair");
        };
        assert_eq!(edit.range.start.character, 7, "the `s` of `stroke-w`");
        assert_eq!(edit.range.end.character, text.chars().count() as u32);
        assert_eq!(
            edit.new_text, "stroke-width(${1:host})$0",
            "the edit carries the call shape, not the bare label"
        );
        assert_eq!(item.filter_text.as_deref(), Some("stroke-width"));
        assert_eq!(
            item.insert_text.as_deref(),
            Some("stroke-width(${1:host})$0"),
            "and `insert_text` stays, for a client that reads it instead"
        );
    }

    // No span, no edit — which is what the keystroke path's candidates carry,
    // and today's behavior for every client.
    #[test]
    fn e211_a_candidate_without_a_span_sends_no_text_edit() {
        let item = to_completion_item(
            function(None),
            CompletionFunctionCall::None,
            true,
            &blank_index(),
        );
        assert!(item.text_edit.is_none());
        assert!(item.filter_text.is_none());
    }

    // E14: a snippet-capable client gets the SNIPPET-iconed item with the
    // tab-stopped body inserted as a snippet, sorted after the entities (a `~`
    // prefix), and no parameter-hints command.
    #[test]
    fn construct_snippet_renders_as_a_snippet_item() {
        let item = to_completion_item(
            construct_snippet(),
            CompletionFunctionCall::Full,
            true,
            &blank_index(),
        );
        assert_eq!(item.kind, Some(CompletionItemKind::SNIPPET));
        assert_eq!(
            item.insert_text.as_deref(),
            Some("for ${1:item} in ${2:items} {\n\t$0\n}")
        );
        assert_eq!(item.insert_text_format, Some(InsertTextFormat::SNIPPET));
        assert!(
            item.sort_text
                .as_deref()
                .is_some_and(|s| s.starts_with('~')),
            "snippets sort after entities and keywords: {:?}",
            item.sort_text
        );
        assert!(
            item.command.is_none(),
            "a construct snippet triggers no hints"
        );
    }

    // E14: without client snippet support the body would surface as literal
    // `${1:…}` text, so the item degrades to inserting the bare keyword as plain
    // text — still iconed as a snippet.
    #[test]
    fn construct_snippet_without_snippet_support_falls_back_to_bare_keyword() {
        let item = to_completion_item(
            construct_snippet(),
            CompletionFunctionCall::Full,
            false,
            &blank_index(),
        );
        assert_eq!(
            item.insert_text.as_deref(),
            Some("for"),
            "the bare keyword, never a literal snippet body"
        );
        assert_eq!(item.insert_text_format, Some(InsertTextFormat::PLAIN_TEXT));
        assert_eq!(item.kind, Some(CompletionItemKind::SNIPPET));
    }

    // E14: the `vilan.completion.functionCall` setting shapes CALLS, not
    // construct snippets — a snippet renders identically under every mode.
    #[test]
    fn construct_snippet_ignores_the_function_call_mode() {
        for mode in [
            CompletionFunctionCall::None,
            CompletionFunctionCall::ParensOnly,
            CompletionFunctionCall::Full,
        ] {
            let item = to_completion_item(construct_snippet(), mode, true, &blank_index());
            assert_eq!(
                item.insert_text.as_deref(),
                Some("for ${1:item} in ${2:items} {\n\t$0\n}"),
                "{mode:?}"
            );
            assert_eq!(
                item.insert_text_format,
                Some(InsertTextFormat::SNIPPET),
                "{mode:?}"
            );
        }
    }

    // E54c: an auto-import candidate is labeled with its module, carries the
    // additional text edit that adds the import, and ranks below a plain
    // in-scope candidate (no `sort_text`, so the client falls back to its
    // label) — but above a construct snippet (`~`-prefixed).
    #[test]
    fn auto_import_candidate_is_labeled_and_carries_its_edit() {
        let index = LineIndex::new("fun main() {}\n");
        let item = to_completion_item(
            auto_import_candidate("Json", &["std", "json"], 2),
            CompletionFunctionCall::Full,
            true,
            &index,
        );
        assert_eq!(item.detail.as_deref(), Some("std::json"));
        let edits = item
            .additional_text_edits
            .expect("an auto-import candidate carries its edit");
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].new_text, "import std::json::Json;\n");
        assert_eq!(edits[0].range.start, edits[0].range.end, "a pure insertion");
        let sort_text = item.sort_text.expect("ranked below in-scope candidates");
        assert!(
            sort_text.starts_with('|'),
            "expected a `|`-prefixed sort_text, got {sort_text:?}"
        );
        // `|` (0x7C) sorts after any bare label (which has no `sort_text` and
        // so compares by its own alphanumeric-leading label) and before a
        // snippet's `~`-prefixed one (0x7E).
        assert!(
            sort_text.as_str() < "~",
            "{sort_text:?} must sort before snippets"
        );
        assert!(
            "connect" < sort_text.as_str(),
            "{sort_text:?} must sort after a bare in-scope label"
        );
    }

    // E59: `origin_tier` sorts BEFORE the label — a lower-tier candidate
    // (`pkg`, tier 0) ranks ahead of a higher-tier one (`std`, tier 2) even
    // when its label loses alphabetically. Plant-proof: swap the two tiers'
    // digits (or drop the digit and fall back to the old `|{label}` form)
    // and `"Apple"` (std) sorts first — this assertion goes red.
    #[test]
    fn origin_tier_outranks_the_label_within_the_auto_import_band() {
        let index = LineIndex::new("fun main() {}\n");
        let pkg_item = to_completion_item(
            auto_import_candidate("zebra", &["pkg", "helper"], 0),
            CompletionFunctionCall::Full,
            true,
            &index,
        );
        let std_item = to_completion_item(
            auto_import_candidate("Apple", &["std", "prelude"], 2),
            CompletionFunctionCall::Full,
            true,
            &index,
        );
        let pkg_sort_text = pkg_item.sort_text.expect("pkg candidate carries sort_text");
        let std_sort_text = std_item.sort_text.expect("std candidate carries sort_text");
        assert!(
            pkg_sort_text < std_sort_text,
            "pkg's `zebra` ({pkg_sort_text:?}) must outrank std's `Apple` \
             ({std_sort_text:?}) despite losing alphabetically"
        );
    }
}

#[cfg(test)]
mod code_action_tests {
    use super::organize_imports_requested;
    use tower_lsp::lsp_types::CodeActionKind;

    // Organize Imports is offered when unfiltered (the Source Action menu), for
    // its exact kind, and for the ancestor `source` kind (what
    // `codeActionsOnSave` requests).
    #[test]
    fn organize_is_offered_for_matching_and_ancestor_kinds() {
        assert!(organize_imports_requested(&None));
        assert!(organize_imports_requested(&Some(vec![
            CodeActionKind::SOURCE_ORGANIZE_IMPORTS
        ])));
        assert!(organize_imports_requested(&Some(vec![
            CodeActionKind::SOURCE
        ])));
    }

    // It is NOT offered for unrelated kinds, a sibling `source.*` kind, or an
    // empty filter.
    #[test]
    fn organize_is_not_offered_for_unrelated_kinds() {
        assert!(!organize_imports_requested(&Some(vec![
            CodeActionKind::QUICKFIX
        ])));
        assert!(!organize_imports_requested(&Some(vec![
            CodeActionKind::SOURCE_FIX_ALL
        ])));
        assert!(!organize_imports_requested(&Some(vec![])));
    }

    // E381: which requests are a save's and not the caret's. The lightbulb
    // names no kind, or `quickfix`/`refactor`; a save hook names `source`
    // kinds and nothing else.
    #[test]
    fn only_a_request_naming_source_kinds_alone_is_a_saves() {
        use super::asks_only_for_source_actions as a_saves;
        assert!(a_saves(&Some(vec![
            CodeActionKind::SOURCE_ORGANIZE_IMPORTS
        ])));
        assert!(a_saves(&Some(vec![
            CodeActionKind::SOURCE_ORGANIZE_IMPORTS,
            CodeActionKind::new("source.fixAll.vilan.auto"),
        ])));
        assert!(a_saves(&Some(vec![CodeActionKind::SOURCE])));
        assert!(!a_saves(&None));
        assert!(!a_saves(&Some(vec![])));
        assert!(!a_saves(&Some(vec![CodeActionKind::QUICKFIX])));
        assert!(!a_saves(&Some(vec![
            CodeActionKind::SOURCE_ORGANIZE_IMPORTS,
            CodeActionKind::QUICKFIX,
        ])));
        // A kind that merely STARTS with the word is not under it.
        assert!(!a_saves(&Some(vec![CodeActionKind::new("sourcery")])));
    }
}

#[cfg(test)]
mod semantic_token_encoding_tests {
    use super::{encode_semantic_tokens, token_delta};
    use crate::document::TokenKind;
    use crate::line_index::LineIndex;
    use vilan_core::Span;

    /// One classified span, as `Document::semantic_tokens` hands them over.
    fn token(range: std::ops::Range<usize>) -> (Span, TokenKind, u32) {
        (Span::from(range), TokenKind::Variable, 0)
    }

    // S6 / skew pin 5: positions AND deltas are UTF-16 code units. The line
    // here carries a 3-byte em-dash and a 4-byte astral emoji before the second
    // identifier, so the byte distance between the two tokens (24) and the
    // UTF-16 distance (20) disagree — a delta in bytes would drop the second
    // token four columns to the right of the word it highlights.
    #[test]
    fn token_deltas_are_utf16_units_not_byte_distances() {
        let text = "let title = \"— 😀\"; let value = 2;\n";
        let index = LineIndex::new(text);
        let title = text.find("title").expect("the first identifier");
        let value = text.find("value").expect("the second identifier");
        assert_eq!(value - title, 24, "the byte distance");
        let data = encode_semantic_tokens(
            &[
                token(title..title + "title".len()),
                token(value..value + "value".len()),
            ],
            &index,
        );
        assert_eq!((data[0].delta_line, data[0].delta_start), (0, 4));
        assert_eq!(
            (data[1].delta_line, data[1].delta_start),
            (0, 20),
            "…is 20 UTF-16 units: the em-dash counts 1 and the emoji 2",
        );
    }

    // S6, the `length` half. The classifier only ever hands over identifier
    // spans and identifiers are ASCII (`lexing.rs::is_identifier_start`), so
    // bytes and UTF-16 units agree for every token it can produce TODAY: this
    // pin is the guard for the day one of them covers text that isn't (a
    // string-interpolation hole, a comment, a wider identifier alphabet). A
    // byte length stretches the highlight over whatever follows the token.
    #[test]
    fn a_token_length_counts_utf16_units_not_bytes() {
        let text = "// — 😀\n";
        let index = LineIndex::new(text);
        let span = Span::from(3..text.find('\n').expect("a line end"));
        assert_eq!(span.into_range().len(), 8, "`— 😀` is eight bytes");
        let data = encode_semantic_tokens(&[(span, TokenKind::Variable, 0)], &index);
        assert_eq!(
            (data[0].delta_start, data[0].length),
            (3, 4),
            "…and four UTF-16 units (1 + 1 + 2)",
        );
    }

    // Pin 6: the delta rules themselves — a same-line token is relative to the
    // previous token's start, a token on a later line restarts from the line's
    // own column 0 (absolute), and the type/modifier bits ride through.
    #[test]
    fn deltas_are_relative_within_a_line_and_absolute_across_lines() {
        let text = "alpha beta\ngamma\n";
        let index = LineIndex::new(text);
        let data = encode_semantic_tokens(
            &[
                (Span::from(0..5), TokenKind::Variable, 0),
                (Span::from(6..10), TokenKind::Function, 1),
                (Span::from(11..16), TokenKind::Struct, 0),
            ],
            &index,
        );
        let shape: Vec<(u32, u32, u32, u32, u32)> = data
            .iter()
            .map(|item| {
                (
                    item.delta_line,
                    item.delta_start,
                    item.length,
                    item.token_type,
                    item.token_modifiers_bitset,
                )
            })
            .collect();
        assert_eq!(
            shape,
            vec![
                (0, 0, 5, TokenKind::Variable as u32, 0),
                (0, 6, 4, TokenKind::Function as u32, 1),
                // Absolute, not `0 - 6`.
                (1, 0, 5, TokenKind::Struct as u32, 0),
            ],
        );
    }

    // A span that straddles a line boundary has no wire form (the encoding
    // carries one line delta and one width). It is dropped rather than sent at
    // a bogus width — and never panics, which is what an underflowing delta
    // would have done. Reachable only through a stale-index conversion, which
    // S1 now prevents; the guard stays because a language server must not abort.
    #[test]
    fn a_cross_line_span_is_dropped_and_its_neighbours_still_encode() {
        let text = "alpha\nbeta\n";
        let index = LineIndex::new(text);
        let data = encode_semantic_tokens(
            &[
                (Span::from(0..5), TokenKind::Variable, 0),
                // `alpha\nb` — straddles the newline.
                (Span::from(0..7), TokenKind::Variable, 0),
                (Span::from(6..10), TokenKind::Variable, 0),
            ],
            &index,
        );
        assert_eq!(data.len(), 2, "the straddling span is dropped");
        assert_eq!((data[1].delta_line, data[1].delta_start), (1, 0));
    }

    // --- B39b: the delta between two encoded streams ---
    //
    // One minimal edit, flat-integer units (five per token). Each case pins
    // a distinct shape: unchanged, middle replacement, append, truncation,
    // and both directions of empty.

    fn stream(widths: &[u32]) -> Vec<tower_lsp::lsp_types::SemanticToken> {
        widths
            .iter()
            .map(|width| tower_lsp::lsp_types::SemanticToken {
                delta_line: 1,
                delta_start: 0,
                length: *width,
                token_type: 0,
                token_modifiers_bitset: 0,
            })
            .collect()
    }

    #[test]
    fn an_unchanged_stream_deltas_to_zero_edits() {
        let tokens = stream(&[3, 4, 5]);
        assert!(token_delta(&tokens, &tokens).is_empty());
    }

    #[test]
    fn a_middle_change_replaces_only_the_middle() {
        let previous = stream(&[3, 4, 5]);
        let current = stream(&[3, 9, 5]);
        let edits = token_delta(&previous, &current);
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].start, 5, "one common token = five flat integers");
        assert_eq!(edits[0].delete_count, 5, "one replaced token");
        assert_eq!(edits[0].data.as_ref().unwrap(), &stream(&[9]));
    }

    #[test]
    fn an_append_deletes_nothing() {
        let previous = stream(&[3, 4]);
        let current = stream(&[3, 4, 5]);
        let edits = token_delta(&previous, &current);
        assert_eq!(edits.len(), 1);
        assert_eq!((edits[0].start, edits[0].delete_count), (10, 0));
        assert_eq!(edits[0].data.as_ref().unwrap(), &stream(&[5]));
    }

    #[test]
    fn a_truncation_inserts_nothing() {
        let previous = stream(&[3, 4, 5]);
        let current = stream(&[3]);
        let edits = token_delta(&previous, &current);
        assert_eq!(edits.len(), 1);
        assert_eq!((edits[0].start, edits[0].delete_count), (5, 10));
        assert_eq!(edits[0].data.as_ref().unwrap().len(), 0);
    }

    #[test]
    fn empty_streams_delta_in_both_directions() {
        let some = stream(&[3, 4]);
        let growing = token_delta(&[], &some);
        assert_eq!((growing[0].start, growing[0].delete_count), (0, 0));
        assert_eq!(growing[0].data.as_ref().unwrap(), &some);
        let shrinking = token_delta(&some, &[]);
        assert_eq!((shrinking[0].start, shrinking[0].delete_count), (0, 10));
        assert_eq!(shrinking[0].data.as_ref().unwrap().len(), 0);
    }
}

#[cfg(test)]
mod sweep_tests {
    use super::{PauseAction, Refresh, pause_action, refresh_plan};

    // S5: a sweep that landed at least one analysis asks for BOTH providers,
    // once — the analyzed snapshot moved underneath answers the client is
    // already showing.
    #[test]
    fn a_landed_sweep_plans_one_refresh_pair() {
        assert_eq!(
            refresh_plan(true),
            &[Refresh::SemanticTokens, Refresh::InlayHints],
        );
    }

    // …and a sweep that landed nothing plans nothing: the answers out there
    // were computed against a snapshot that is still current, so a refresh
    // would only make the client re-ask for identical data.
    #[test]
    fn a_sweep_that_landed_nothing_plans_no_refresh() {
        assert!(refresh_plan(false).is_empty());
    }

    // The two ways a pause lands nothing. A newer edit supersedes this one (its
    // own pause will do the work), and a buffer byte-identical to the analyzed
    // text has nothing to analyze — notably the case where the user typed and
    // then undid it, which is also why staleness is text equality rather than a
    // flag (`Document::is_stale`).
    #[test]
    fn a_superseded_or_unchanged_pause_neither_analyzes_nor_refreshes() {
        assert_eq!(
            pause_action(Some(7), 6, Some(1), 2),
            PauseAction::Superseded,
        );
        assert_eq!(pause_action(None, 6, Some(1), 2), PauseAction::Superseded);
        assert_eq!(pause_action(Some(6), 6, Some(9), 9), PauseAction::Unchanged);
        assert_eq!(pause_action(Some(6), 6, Some(1), 2), PauseAction::Analyze);
        // A document with no analysis yet. `did_open` makes exactly one (E123)
        // and schedules its analysis in the same breath, so it reports the hash
        // of the text being analyzed rather than `None`; the skip must not
        // swallow the work if that ever changes.
        assert_eq!(pause_action(Some(6), 6, None, 2), PauseAction::Analyze);
    }
}

/// Everything one scheduled analysis touches, cloned out of the [`Backend`] so
/// a spawned task can own it. Cheap — six `Arc`s and a `Client` handle — and it
/// replaces the five-to-seven separate clones every scheduling site used to
/// make by hand, which is what kept [`analyze_and_publish`]'s parameter list
/// growing with each item that gave the analysis path one more thing to reach.
#[derive(Clone)]
struct AnalysisContext {
    documents: Arc<DashMap<Url, Document>>,
    client: Client,
    publish_state: Arc<std::sync::Mutex<PublishState>>,
    publish_gate: Arc<tokio::sync::Mutex<()>>,
    revision: Arc<AtomicU64>,
    schedule: Arc<Schedule>,
    analyses: Arc<session_trace::AnalysisTally>,
    /// E124's package clock — the three maps `Backend` holds, carried here so
    /// the clock can be started from a spawned task once the analysis that
    /// resolved the file's package has landed. Read at publish time; the
    /// debounced analysis itself neither computes a union nor waits for one.
    package_unions: Arc<DashMap<PathBuf, Arc<dead_items::PackageReach>>>,
    package_revision: Arc<DashMap<PathBuf, u64>>,
    union_tokens: Arc<DashMap<PathBuf, Vec<CancelToken>>>,
    /// M104: [`Backend`]'s entry legs — written where an entry's analysis
    /// lands, read where the clock builds a union.
    entry_legs: Arc<DashMap<PathBuf, LandedEntryLeg>>,
    /// M104: [`Backend`]'s kept worlds.
    worlds: Arc<DashMap<PathBuf, WorldEntry>>,
    /// M104's hybrid: [`Backend`]'s reference worlds, evicted where a
    /// document stops being lone.
    reference_worlds: Arc<DashMap<PathBuf, ReferenceWorld>>,
    /// M63's retained set, so the seam where an analysis LANDS can apply the
    /// retention rule: the dependency sweep re-analyzes background documents,
    /// and a program that lands on one of them has to go straight back.
    focus: Arc<std::sync::Mutex<Vec<Url>>>,
    /// M110 S1: [`Backend`]'s last-edited document — the hot seed.
    edited: Arc<std::sync::Mutex<Option<PathBuf>>>,
}

/// What one scheduled analysis did (M26).
///
/// The three are not a ranking of the same axis. `Landed` and `Dropped` are
/// E117's outcomes — the analysis ran to the end, and `land` either adopted it
/// or found the world had moved past it. `Cancelled` is M26's: the analysis
/// stopped at a checkpoint because a newer generation of its document had
/// arrived, and there is no result at all.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum AnalysisOutcome {
    /// Adopted as the document's analyzed snapshot, and published.
    Landed,
    /// Ran to the end and was dropped by [`land`] — superseded, or the
    /// document closed under it.
    Dropped,
    /// Stopped part-way: a newer generation of this document arrived while it
    /// ran. Nothing landed and nothing published.
    Cancelled,
}

impl AnalysisOutcome {
    /// Whether the analyzed snapshot moved — what the client's token and hint
    /// refresh (S5) keys off.
    fn landed(self) -> bool {
        matches!(self, AnalysisOutcome::Landed)
    }
}

/// The package a URI belongs to, for E124's clock: the document's own resolved
/// manifest directory, or — for a `vilan.toml`, which is no document at all —
/// its own directory.
///
/// `None` when there is no package to speak of: a `[library]` (no entries, so
/// no union and no gray), a workspace root, a file with no project, and a file
/// whose first analysis has not landed yet. All four get no top-level gray, so
/// there is nothing to withdraw and nothing to restore.
fn package_of(documents: &DashMap<Url, Document>, uri: &Url) -> Option<PathBuf> {
    let path = uri.to_file_path().ok()?;
    if is_manifest(uri) {
        return path.parent().map(vilan_core::util::canonical_path);
    }
    documents
        .get(uri)
        .and_then(|document| document.manifest_dir().map(Path::to_path_buf))
}

/// M104: the union leg an entry's last LANDED world analysis answers
/// ([`dead_items::entry_reach_of`]), with what it was computed against.
struct LandedEntryLeg {
    /// The world revision the analysis started from (its E117 stamp).
    revision: u64,
    /// The hash of the entry text it analyzed (`hash_text`).
    text_hash: u64,
    /// The std directory it analyzed against.
    std_dir: PathBuf,
    /// What computes the leg.
    leg: LegState,
}

/// M104 (M101's share): an entry's union leg, walked when the CLOCK asks for
/// it rather than when the analysis lands.
///
/// Since entry-world analysis an entry's world is analyzed on every keystroke
/// in any file it serves, and the leg's reachability walk
/// (`dead_items::reached_item_keys`, ~0.28 G instructions on kolt's client) was
/// paid on each of them — though only the last analysis of a burst can still
/// be current when the clock runs, 600 ms into a pause. The landing keeps a
/// handle on the program instead, and the clock walks it once.
struct LegState {
    /// A handle on the analysis's program.
    program: document::AnalyzedProgram,
    /// Whether the analysis was clean — a diagnostic anywhere refuses the
    /// leg, exactly as its own analysis's leg would.
    clean: bool,
}

/// The URI the client opened the file at `path` under, if it is open.
///
/// The documents map is keyed by the CLIENT's spelling of a file, and the
/// package clock knows an entry only by the path the manifest declares — two
/// spellings that agree on Linux and need not on Windows: a temp root's 8.3
/// short name (`RUNNER~1`) against its canonical long one, or VS Code's
/// `file:///c%3A/…` against `Url::from_file_path`'s `file:///C:/…`. Rebuilding
/// a URI from the manifest's path and looking it up therefore missed every
/// open entry there. Both sides are compared canonical instead, as
/// [`Backend::location_for_path`] does: an analyzed document answers with its
/// analysis's canonical entry path, one with no analysis yet with its URI's
/// path canonicalized.
fn open_document_uri(documents: &DashMap<Url, Document>, path: &Path) -> Option<Url> {
    let path = vilan_core::util::canonical_path(path);
    documents.iter().find_map(|document| {
        let matches = match document.entry_path() {
            Some(entry_path) => entry_path == path,
            None => document
                .key()
                .to_file_path()
                .is_ok_and(|own| vilan_core::util::canonical_path(own) == path),
        };
        matches.then(|| document.key().clone())
    })
}

/// The leg the clock may take for `entry` (a canonical path) instead of
/// analyzing it (M104), or `None` when it must analyze.
///
/// Taken only when the entry's landed world analysis is of the world as it
/// stands NOW: no notification has moved the world since it started — the
/// E117 revision it was stamped with is still the current one, so every buffer
/// and file it read is what the leg's own analysis would read — and, when the
/// entry is open, its buffer is the text that analysis read. Then the leg's
/// analysis would be the same `analyze_cancellable` over the same text, std
/// and path, and its answer is already in hand. Anything else analyzes, as
/// before.
fn reusable_leg(
    documents: &DashMap<Url, Document>,
    entry_legs: &DashMap<PathBuf, LandedEntryLeg>,
    entry: &Path,
    entry_uri: Option<&Url>,
    current_revision: u64,
    std_dir: &Path,
) -> Option<LegState> {
    let landed = entry_legs.get(entry)?;
    let buffer_current = match entry_uri {
        Some(uri) => {
            let document = documents.get(uri)?;
            document.text_hash == landed.text_hash && hash_text(&document.text) == landed.text_hash
        }
        None => true,
    };
    let current = landed.revision == current_revision
        && buffer_current
        // Canonical both sides: the analysis found its std from the CLIENT's
        // spelling of the entry and the clock from the manifest directory's
        // canonical one, and on Windows those two walks can spell one checkout
        // two ways (`open_document_uri`'s reason).
        && vilan_core::util::canonical_path(&landed.std_dir)
            == vilan_core::util::canonical_path(std_dir);
    current.then(|| landed.leg.handle())
}

impl LegState {
    /// Another handle on the same leg, sharing the program.
    fn handle(&self) -> LegState {
        LegState {
            program: self.program.share(),
            clean: self.clean,
        }
    }

    /// The leg — `None` is an answer too: the entry refuses the union (a
    /// diagnostic, no program, no `main`). Called off the async runtime: the
    /// walk is a whole program's reachability.
    fn resolve(self) -> Option<dead_items::EntryReach> {
        document::on_analysis_stack(|| {
            dead_items::entry_reach_of_program(self.program.as_ref(), self.clean)
        })
    }
}

/// E124's package clock: recompute the union after the editor has been at
/// rest, off every request path.
///
/// The trigger is the settle, not the keystroke. `UNION_IDLE_MS` sits well
/// above `DEBOUNCE_MS` so the union never runs inside the debounce window,
/// and the revision check at the top of the task is what collapses a burst:
/// each edit bumped the package's revision, so every task but the last
/// one's returns having done nothing.
///
/// The work is one full analysis per declared entry — 0.4–1.2 s each on
/// kolt, cold — and it happens in `spawn_blocking`, like every other
/// analysis the server runs. M21's `BASE_CACHE` cannot amortize it: the
/// cache revalidates by content, and the edit that invalidates an entry's
/// world is exactly an edit to a module that entry loads
/// (`dead-code-paint.md` §2.3). The walk over the finished programs is the
/// cheap part — 8.2 ms for kolt's three entries.
fn schedule_package_union(context: &AnalysisContext, uri: &Url) {
    let Some(manifest_dir) = package_of(&context.documents, uri) else {
        return;
    };
    let started_at = context
        .package_revision
        .get(&manifest_dir)
        .map(|revision| *revision.value())
        .unwrap_or(0);
    let documents = Arc::clone(&context.documents);
    let package_unions = Arc::clone(&context.package_unions);
    let package_revision = Arc::clone(&context.package_revision);
    let union_tokens = Arc::clone(&context.union_tokens);
    let entry_legs = Arc::clone(&context.entry_legs);
    let revision = Arc::clone(&context.revision);
    let analyses = Arc::clone(&context.analyses);
    let schedule = Arc::clone(&context.schedule);
    let client = context.client.clone();
    let publish_state = Arc::clone(&context.publish_state);
    let publish_gate = Arc::clone(&context.publish_gate);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(UNION_IDLE_MS)).await;
        let current = |dir: &Path| {
            package_revision
                .get(dir)
                .map(|revision| *revision.value())
                .unwrap_or(0)
        };
        // A newer edit arrived during the idle window; its own task is
        // behind it, and this one would compute a union for a world that
        // is already gone.
        if current(&manifest_dir) != started_at {
            return;
        }
        if package_unions.contains_key(&manifest_dir) {
            return;
        }
        let Some(entries) = dead_items::entry_paths(&manifest_dir) else {
            return;
        };
        // The entries' texts as the editor has them, sampled synchronously
        // (no map guard may cross an await): a buffered entry is what the
        // user is looking at, and a union taken off the stale disk copy
        // would gray on a world nobody can see.
        //
        // Each entry is resolved to the URI its open buffer is keyed under
        // (`open_document_uri`) — never rebuilt from the manifest's path, which
        // on Windows spells the same file differently from the client.
        let open_entries: HashMap<PathBuf, Url> = entries
            .iter()
            .filter_map(|(_, path)| {
                Some((
                    vilan_core::util::canonical_path(path),
                    open_document_uri(&documents, path)?,
                ))
            })
            .collect();
        let buffers: HashMap<PathBuf, String> = open_entries
            .iter()
            .filter_map(|(path, uri)| {
                let document = documents.get(uri)?;
                Some((path.clone(), document.text.clone()))
            })
            .collect();
        let std_dir = discover_std_dir(&manifest_dir);
        let walked = manifest_dir.clone();
        // E140: one task per entry, not one task over every entry. A package's
        // union costs a full analysis per leg — kolt's three are 9.2 s, 1.6 s
        // and 1.3 s in a debug build — and the serial loop paid them end to
        // end AND gave them one token between them, so an edit to `client.vl`
        // could only stop the union by stopping all of it.
        //
        // Each leg registers with M26's scheduler under its OWN entry's
        // document when that entry is open, so the token it runs under is the
        // one a `did_change` to that entry already cancels — the same
        // instrument, the same checkpoints, no second mechanism. An entry with
        // no open buffer gets a plain token. Both are recorded on the package
        // so the withdrawal above can stop every leg at once.
        let mut legs = Vec::with_capacity(entries.len());
        let mut tokens = Vec::with_capacity(entries.len());
        let world = revision.load(Ordering::SeqCst);
        for (_, entry) in &entries {
            let canonical_entry = vilan_core::util::canonical_path(entry);
            let entry_uri = open_entries.get(&canonical_entry).cloned();
            // M104: an open entry whose landed analysis is of this very world
            // already answered its leg — the dependency sweep has typically
            // just re-landed it — so the clock takes that answer rather than
            // paying a second full analysis of the same entry.
            if let Some(reused) = reusable_leg(
                &documents,
                &entry_legs,
                &canonical_entry,
                entry_uri.as_ref(),
                world,
                &std_dir,
            ) {
                analyses.record_union_leg_reused();
                // Taken, not copied: the handle keeps a whole program alive,
                // and the next edit lands a fresh one anyway (M63's rule —
                // no program outlives the reason it is held).
                entry_legs.remove(&canonical_entry);
                legs.push(tokio::task::spawn_blocking(move || reused.resolve()));
                continue;
            }
            let started = entry_uri.as_ref().and_then(|uri| {
                let generation = schedule.generation(uri)?;
                Some((uri.clone(), schedule.start(uri, generation)))
            });
            let token = match &started {
                Some((_, started)) => started.token.clone(),
                None => CancelToken::new(),
            };
            tokens.push(token.clone());
            let entry = entry.clone();
            let std_dir = std_dir.clone();
            let text = buffers
                .get(&canonical_entry)
                .cloned()
                .or_else(|| std::fs::read_to_string(&entry).ok());
            let schedule_for_leg = Arc::clone(&schedule);
            let analyses_for_leg = Arc::clone(&analyses);
            legs.push(tokio::spawn(async move {
                let text = text?;
                analyses_for_leg.record_union_leg_analyzed();
                let leg = tokio::task::spawn_blocking(move || {
                    dead_items::analyze_entry(&entry, &std_dir, &token, &text)
                })
                .await
                .ok()
                .flatten();
                if let Some((uri, started)) = started {
                    schedule_for_leg.finish(&uri, &started);
                }
                leg
            }));
        }
        union_tokens.insert(manifest_dir.clone(), tokens);
        let mut computed = Vec::with_capacity(legs.len());
        for leg in legs {
            computed.push(leg.await.ok().flatten());
        }
        union_tokens.remove(&walked);
        let Some(reach) = dead_items::union_of(computed, started_at) else {
            return;
        };
        // The world may have moved while the entries were analyzed. A union
        // is only ever installed for the revision it was computed against —
        // the restoration half of determination 8, and the reason the union
        // carries that revision rather than the caller remembering it.
        if current(&walked) != reach.revision {
            return;
        }
        package_unions.insert(walked.clone(), Arc::new(reach));
        // Repaint every open document of this package: the union just
        // landed, and their last publish was taken without it.
        let owners: Vec<Url> = documents
            .iter()
            .filter(|document| document.manifest_dir() == Some(walked.as_path()))
            .map(|document| document.key().clone())
            .collect();
        for owner in owners {
            publish_document(
                &documents,
                &client,
                &publish_state,
                &publish_gate,
                &package_unions,
                &owner,
            )
            .await;
        }
    });
}

/// What one world analysis did (M104): the outcome, and every open document
/// it landed on — the dependency sweep skips those, since the one analysis
/// already answered them.
/// What a world analysis already answered (M104), handed to the dependency
/// sweep so it does not answer it again: the open documents it landed on, and
/// the world itself.
#[derive(Default)]
struct Answered {
    documents: Vec<Url>,
    worlds: Vec<PathBuf>,
}

impl WorldOutcome {
    fn answered(&self) -> Answered {
        Answered {
            documents: self.landed.clone(),
            worlds: self.root.iter().cloned().collect(),
        }
    }
}

struct WorldOutcome {
    outcome: AnalysisOutcome,
    landed: Vec<Url>,
    /// The world's entry, canonical, when the analysis got far enough to know.
    root: Option<PathBuf>,
}

/// M104: one entry's world, analyzed on the analysis thread — the entry's own
/// document, and a view for every open document the world serves.
struct WorldAnalysis {
    /// The world's entry, canonical — the file the analysis was rooted at.
    root_path: PathBuf,
    root: Document,
    views: Vec<(Url, Document)>,
    /// The union leg read off the analysis when its root is a declared entry
    /// of its package (E124's clock reuses it), else `None`.
    entry_leg: Option<LegState>,
}

/// M104: analyze the world `trigger_path` belongs to and serve every open
/// document of it — the analysis thread's half of [`analyze_and_publish`].
///
/// The world is the trigger's PRIMARY entry's ([`world::RootResolver`]), or
/// the trigger's own when it is its own entry. One analysis of that entry,
/// then one [`Document::view_of`] per open file the world loaded whose primary
/// entry it is — so with `model.vl`, `client.vl`, `channel.vl` and `views.vl`
/// open, a keystroke in any of them is ONE analysis of the client world, where
/// it used to be one per open document.
///
/// `None` when the analysis was cancelled: nothing it computed may land.
fn analyze_world(
    trigger_path: &Path,
    trigger_text: Option<String>,
    std_dir: &Path,
    open: &[(Url, PathBuf)],
    edited: Option<PathBuf>,
    cancel: &CancelToken,
) -> Option<WorldAnalysis> {
    let trigger_text = trigger_text.or_else(|| world::current_text(trigger_path))?;
    let trigger_canonical = vilan_core::util::canonical_path(trigger_path);
    let resolver = world::RootResolver::for_file(trigger_path);
    let roots = resolver
        .as_ref()
        .map(|resolver| resolver.roots(trigger_path, &trigger_text))
        .unwrap_or_default();
    // Every open document with the world it belongs to, read once: the reach
    // walks are memoized on the resolver, so a pass over the whole package is
    // one walk per entry.
    let open_worlds: Vec<OpenMember> = resolver
        .as_ref()
        .map(|resolver| {
            open.iter()
                .filter_map(|(uri, path)| {
                    let text = world::current_text(path)?;
                    let roots = resolver.roots(path, &text);
                    Some(OpenMember {
                        uri: uri.clone(),
                        path: path.clone(),
                        canonical: vilan_core::util::canonical_path(path),
                        text,
                        roots,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    // The open documents a world `entry` would serve: the entry itself and
    // every file whose primary world it is.
    let members = |entry: &Path| -> usize {
        open_worlds
            .iter()
            .filter(|member| {
                member.canonical == entry || member.roots.primary.as_deref() == Some(entry)
            })
            .count()
    };
    // M104's hybrid (the owner's ruling): a file that is the ONLY open
    // document of its entry's world keeps its own analysis, as on v0.43.0 —
    // the cheap one, for keystroke diagnostics — and remembers the world it
    // belongs to, which cross-file requests read (`Backend::reference_world`).
    // A second open document of the world is what makes the world serve them.
    //
    // M159 (door (a), the owner's ruling): the lone analysis is SEEDED with
    // the document's own path. The file is its own analysis's entry, so the
    // seed names no hot module (in file mode the entry walks after the stored
    // world already) and the world is the one it always was — but the seam
    // is then a seeded one: M110 S3's post-pass record (the context rewrite's
    // replayed graph, S3b's async cold seed), the S2b label rows and M148's
    // hover rows are filed by this analysis and read by the next keystroke's,
    // as they are on the world-mode path. Unseeded, the editor's COMMON row —
    // one open document — never read any of them.
    if let Some(entry) = roots.primary.as_ref()
        && members(entry) < 2
    {
        let mut own = Document::analyze_cancellable_editing(
            &trigger_text,
            std_dir,
            trigger_path,
            vec![trigger_canonical.clone()],
            cancel,
        )?;
        own.set_lone_world(entry.clone());
        return (!cancel.is_cancelled()).then_some(WorldAnalysis {
            root_path: trigger_canonical,
            root: own,
            views: Vec::new(),
            entry_leg: None,
        });
    }
    let (root_path, root_text) = match roots
        .primary
        .as_ref()
        .and_then(|entry| Some((entry.clone(), world::current_text(entry)?)))
    {
        Some(world) => world,
        // Its own world — or an entry whose text cannot be read, where the
        // file's own analysis is the honest fallback.
        None => (trigger_path.to_path_buf(), trigger_text),
    };
    // M110 S1: the document being typed into is the hot seed. The analyzer
    // takes its reverse import closure inside this world, stores the world
    // WITHOUT it, and re-walks only that part on the next keystroke; a seed that
    // is the entry itself, or no module of this world, changes nothing.
    let hot_seeds: Vec<PathBuf> = edited.into_iter().collect();
    let root =
        Document::analyze_cancellable_editing(&root_text, std_dir, &root_path, hot_seeds, cancel)?;
    let root_path = vilan_core::util::canonical_path(&root_path);
    let entry_leg = root
        .manifest_dir()
        .filter(|manifest_dir| dead_items::is_declared_entry(manifest_dir, &root_path))
        .map(|_| LegState {
            program: root.program.share(),
            clean: root.diagnostics.is_empty(),
        });
    // A world serves views only while it has two open documents or more: a
    // lone module of a world analyzed for another reason (a kept further
    // world, the sweep over a closed entry) keeps its own analysis.
    let serves = members(&root_path) >= 2;
    // The views, on an analysis-sized stack: each captures its keystroke
    // answers, which parses the module's text, and a parse recurses with the
    // nesting it reads.
    let views = document::on_analysis_stack(|| {
        let mut views = Vec::new();
        if !serves {
            return views;
        }
        for member in &open_worlds {
            if cancel.is_cancelled() {
                break;
            }
            if member.canonical == root_path
                || member.roots.primary.as_deref() != Some(root_path.as_path())
                || !root.loads(&member.canonical)
            {
                continue;
            }
            if let Some(view) = Document::view_of(
                &root,
                &root_path,
                &member.path,
                &member.text,
                member.roots.further.clone(),
            ) {
                views.push((member.uri.clone(), view));
            }
        }
        views
    });
    (!cancel.is_cancelled()).then_some(WorldAnalysis {
        root_path,
        root,
        views,
        entry_leg,
    })
}

/// One open document as [`analyze_world`] reads it: where it is, what its
/// buffer says, and which worlds it belongs to.
struct OpenMember {
    uri: Url,
    path: PathBuf,
    canonical: PathBuf,
    text: String,
    roots: world::WorldRoots,
}

/// The URI a world's diagnostics are published under: the entry's own open
/// document's when the editor has it open (its spelling is the client's), else
/// the one minted from its path.
fn world_owner(documents: &DashMap<Url, Document>, root_path: &Path) -> Option<Url> {
    open_document_uri(documents, root_path).or_else(|| Url::from_file_path(root_path).ok())
}

/// The schedule an analysis of `uri`'s world runs under (M104): the world's
/// entry's — its open document when there is one, else its path — for a
/// document served from a world, so a keystroke in any of a world's documents
/// supersedes an analysis of that world started from another of them; the
/// document's own for every other.
fn analysis_key(documents: &DashMap<Url, Document>, uri: &Url) -> Url {
    let root = documents
        .get(uri)
        .and_then(|document| document.world_root().map(Path::to_path_buf));
    match root {
        Some(root) => world_owner(documents, &root).unwrap_or_else(|| uri.clone()),
        None => uri.clone(),
    }
}

/// The buffer an analysis keyed at `key` starts from: the open document's live
/// text, or `None` for a world whose entry is not open (the analysis thread
/// reads it through the overlay or from disk).
fn key_text(documents: &DashMap<Url, Document>, key: &Url) -> Option<String> {
    documents.get(key).map(|document| document.text.clone())
}

/// Analyze the world the document (or entry) at `uri` belongs to, land it on
/// every open document it serves, and publish (grouped per file — backlog
/// E1). The analysis is CPU-bound, so it runs on a blocking thread to keep the
/// async runtime responsive.
///
/// `uri` is the schedule key ([`analysis_key`]) and `generation` that key's
/// edit generation, from [`Schedule::supersede`]. The scheduler hands back the
/// cancellation token the analysis runs under and cancels it the moment a
/// newer generation arrives, so a superseded analysis stops at its next
/// checkpoint instead of finishing a whole program's work for a result [`land`]
/// would drop (M26, `proposal/editor-latency.md` §4.2). If the generation is
/// ALREADY stale when the analysis is registered, the token comes back
/// cancelled and the analysis stops almost immediately — the race between
/// scheduling and superseding is closed inside the scheduler, not here.
async fn analyze_and_publish(
    context: &AnalysisContext,
    uri: Url,
    text: Option<String>,
    generation: u64,
) -> AnalysisOutcome {
    analyze_world_and_publish(context, uri, text, generation)
        .await
        .outcome
}

/// [`analyze_and_publish`], answering which documents it landed on.
async fn analyze_world_and_publish(
    context: &AnalysisContext,
    uri: Url,
    text: Option<String>,
    generation: u64,
) -> WorldOutcome {
    let dropped = WorldOutcome {
        outcome: AnalysisOutcome::Dropped,
        landed: Vec::new(),
        root: None,
    };
    let path = uri.to_file_path().unwrap_or_default();
    let std_dir = discover_std_dir(&path);
    let started = context.schedule.start(&uri, generation);
    context.analyses.record_started();
    // E117: the world this analysis is about to read, sampled BEFORE it starts.
    // A later notification bumps the counter, so a result stamped lower is by
    // construction a view of an older world — whatever its own text says.
    let started_at = context.revision.load(Ordering::SeqCst);
    let token = started.token.clone();
    let leg_std_dir = std_dir.clone();
    // The open documents a world may serve, sampled now: no map guard crosses
    // the await below.
    let open: Vec<(Url, PathBuf)> = context
        .documents
        .iter()
        .filter_map(|document| {
            let path = document.key().to_file_path().ok()?;
            Some((document.key().clone(), path))
        })
        .collect();
    let edited = context
        .edited
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let analysis = tokio::task::spawn_blocking(move || {
        analyze_world(&path, text, &std_dir, &open, edited, &token)
    })
    .await;
    // The registration goes whatever the outcome: a joined task is an analysis
    // that is over, and leaving its ticket behind would make the next
    // supersede cancel a token nobody holds.
    context.schedule.finish(&uri, &started);
    let Ok(analysis) = analysis else {
        context.analyses.record_dropped();
        return dropped;
    };
    let Some(analysis) = analysis else {
        // Cancelled: there is no result. The truncated one was destroyed on the
        // analysis thread, so nothing here can land or publish it even by
        // mistake.
        context.analyses.record_cancelled();
        return WorldOutcome {
            outcome: AnalysisOutcome::Cancelled,
            landed: Vec::new(),
            root: None,
        };
    };
    land_world(context, analysis, started_at, leg_std_dir).await
}

/// M104: land a world's analysis on every open document it serves and
/// publish it — or, when the world is already a view of the past, land it
/// NOWHERE.
///
/// **All or nothing.** The overlay is live, so the analysis read each open
/// buffer at whatever it said when the loader reached it. If any buffer the
/// world READ has moved since, the analysis describes a world that no longer
/// exists — and the edit that moved it has scheduled the analysis that will
/// describe the new one. Landing the rest would put that stale world's
/// diagnostics on documents whose own text never changed (a dependent shows
/// the error its import no longer has), which is the acceptance's "no document
/// ever shows diagnostics from a stale world". So one moved buffer drops the
/// whole world: nothing lands, nothing publishes.
async fn land_world(
    context: &AnalysisContext,
    analysis: WorldAnalysis,
    started_at: u64,
    leg_std_dir: PathBuf,
) -> WorldOutcome {
    let WorldAnalysis {
        root_path,
        mut root,
        mut views,
        entry_leg,
    } = analysis;
    root.stamp_analysis(started_at);
    for (_, view) in &mut views {
        view.stamp_analysis(started_at);
    }
    // M27: read before `land` takes the analysis — the editor tables it built
    // are a per-keystroke cost the session trace had no column for.
    let index_time = root.index_time
        + views
            .iter()
            .map(|(_, view)| view.index_time)
            .sum::<Duration>();
    let root_text_hash = root.text_hash;
    let root_uri = open_document_uri(&context.documents, &root_path);
    let current = context.documents.iter().all(|document| {
        let Ok(path) = document.key().to_file_path() else {
            return true;
        };
        root.read_matches(&vilan_core::util::canonical_path(&path), &document.text)
    });
    if !current {
        context.analyses.record_dropped();
        return WorldOutcome {
            outcome: AnalysisOutcome::Dropped,
            landed: Vec::new(),
            root: Some(root_path),
        };
    }
    let mut landed: Vec<Url> = Vec::new();
    // The kept world of an entry the editor has since OPENED: its open
    // document is the world now, and the kept one's diagnostics come off.
    let superseded_owner = root_uri.as_ref().and_then(|root_uri| {
        let (_, kept) = context.worlds.remove(&root_path)?;
        (kept.owner != *root_uri).then_some(kept.owner)
    });
    match &root_uri {
        Some(root_uri) => {
            if land(&context.documents, root_uri, root) {
                landed.push(root_uri.clone());
            }
        }
        None => {
            // The entry is not open: its world is kept here, for as long as a
            // document it serves stays open, so its diagnostics can be
            // republished and retired.
            if let Some(owner) = world_owner(&context.documents, &root_path) {
                let stale = context
                    .worlds
                    .get(&root_path)
                    .is_some_and(|world| world.document.analysis_revision() > started_at);
                if !stale {
                    context.worlds.insert(
                        root_path.clone(),
                        WorldEntry {
                            owner,
                            document: root,
                        },
                    );
                }
            }
        }
    }
    for (uri, view) in views {
        if land(&context.documents, &uri, view) {
            landed.push(uri);
        }
    }
    // E254: the world just landed may be the further world a twin-carrying
    // view's legs come from — or the primary world, whose fresh views carry
    // none yet. Before the publish and the retention pass below, while the
    // world still holds its program.
    attach_twin_legs(&context.documents, &context.worlds);
    if landed.is_empty() && root_uri.is_some() {
        context.analyses.record_dropped();
        return WorldOutcome {
            outcome: AnalysisOutcome::Dropped,
            landed,
            root: Some(root_path),
        };
    }
    if let Some(leg) = entry_leg {
        context.entry_legs.insert(
            root_path.clone(),
            LandedEntryLeg {
                revision: started_at,
                text_hash: root_text_hash,
                std_dir: leg_std_dir,
                leg,
            },
        );
    }
    context.analyses.record_landed();
    context.analyses.record_index(index_time);
    // The landed snapshots were built over the edited dependency, so these
    // documents' keystroke-path answers are current again (§2.1.2's case 4).
    for uri in &landed {
        context.schedule.clear_dependency_moved(uri);
    }
    // The world's diagnostics, under its entry; then each document's own
    // paint.
    if root_uri.is_none() {
        publish_closed_world(context, &root_path).await;
    }
    if let Some(owner) = superseded_owner {
        let _sending = context.publish_gate.lock().await;
        let actions = context
            .publish_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .plan_close(&owner);
        context.schedule.close(&owner);
        for (target, group) in actions {
            context
                .client
                .publish_diagnostics(target, group, None)
                .await;
        }
    }
    for uri in &landed {
        publish_document(
            &context.documents,
            &context.client,
            &context.publish_state,
            &context.publish_gate,
            &context.package_unions,
            uri,
        )
        .await;
    }
    // A document that moved INTO this world may have left another behind.
    retire_dead_worlds(context).await;
    // And a document that is no longer lone needs no reference world.
    evict_reference_worlds(&context.documents, &context.reference_worlds);
    // M63, and the seam that makes the policy hold: this analysis has been
    // adopted and published, so its editor tables are current — and if a
    // document it landed on is not one of the focused few, the program it
    // brought goes straight back. Published FIRST, so the groups the planner
    // reads are the program's own and the capture is taken from them.
    // M68: the reading the trim is conditional on, taken ahead of the release.
    let before_release = memory::heap_in_use_bytes();
    if enforce_program_retention(&context.focus, &context.documents, &context.worlds) {
        memory::trim_if_released(before_release);
    }
    WorldOutcome {
        outcome: AnalysisOutcome::Landed,
        landed,
        root: Some(root_path),
    }
}

/// E254: give every open VIEW of a file carrying platform-fenced twins
/// (`Document::wants_twin_legs`) a leg from each further world that admits a
/// twin its own world fenced out — the further entry's open document, or the
/// world kept for it while the entry is closed. The seam is
/// `analyze_world`'s, unchanged: the primary world serves the file as a view
/// (`world::RootResolver::roots` routes a twin file to it now), each further
/// world is the analysis the dependency sweep already runs for E113's
/// diagnostics, and this reads both after they land. A leg is built only from
/// a world that read the view's analyzed text and still holds its program
/// (`Document::twin_leg_from`); every other leaves the twin unanswered until
/// that world lands again.
fn attach_twin_legs(documents: &DashMap<Url, Document>, worlds: &DashMap<PathBuf, WorldEntry>) {
    let wanting: Vec<(Url, PathBuf, String, Vec<PathBuf>)> = documents
        .iter()
        .filter(|document| document.wants_twin_legs())
        .filter_map(|document| {
            Some((
                document.key().clone(),
                document.entry_path()?.to_path_buf(),
                document.analyzed_text().to_string(),
                document.further_worlds().to_vec(),
            ))
        })
        .collect();
    for (uri, path, text, further) in wanting {
        let mut legs = Vec::new();
        for root in &further {
            let leg = match worlds.get(root) {
                Some(world) => Document::twin_leg_from(&world.document, root, &path, &text),
                None => documents
                    .iter()
                    .find(|document| {
                        document.world_root().is_none()
                            && document.entry_path() == Some(root.as_path())
                    })
                    .and_then(|entry| Document::twin_leg_from(&entry, root, &path, &text)),
            };
            legs.extend(leg);
        }
        if let Some(mut document) = documents.get_mut(&uri)
            && document.analyzed_text() == text
        {
            document.install_twin_legs(legs);
        }
    }
}

/// E301: an inlay hint's label as PARTS — the `: ` (or ` as `) prefix, the
/// type's head name, which resolves to its definition, and the rest — or the
/// plain string where there is no name to click (an abbreviation's
/// `~Source<..>`, a primitive written with punctuation first).
fn inlay_hint_label(label: &str, abbreviated: bool) -> InlayHintLabel {
    let prefix_length = if label.starts_with(": ") {
        2
    } else if label.starts_with(" as ") {
        4
    } else {
        0
    };
    let (prefix, rest) = label.split_at(prefix_length);
    let head_length = rest
        .find(|character: char| !(character.is_alphanumeric() || character == '_'))
        .unwrap_or(rest.len());
    if abbreviated || prefix_length == 0 || head_length == 0 {
        return InlayHintLabel::String(label.to_string());
    }
    let (head, tail) = rest.split_at(head_length);
    let part = |value: &str| InlayHintLabelPart {
        value: value.to_string(),
        tooltip: None,
        location: None,
        command: None,
    };
    let mut parts = vec![part(prefix), part(head)];
    if !tail.is_empty() {
        parts.push(part(tail));
    }
    InlayHintLabel::LabelParts(parts)
}

/// M104: serve the open document at `uri` (whose buffer reads `text`) from a
/// world another open document already HOLDS, instead of analyzing that
/// world's entry again — opening `model.vl` beside the client's open files
/// costs its own editor tables, not a second client analysis.
///
/// Only when the held world is CURRENT: it read every open buffer as the
/// editor holds it now ([`Document::read_matches`], the landing's own rule),
/// this one included — the world read this file from disk before it was
/// opened, so a buffer that differs from the disk is a world to redo. Answers
/// whether it served; `false` sends the caller down the analysis path.
async fn serve_from_held_world(context: &AnalysisContext, uri: &Url, text: &str) -> bool {
    let documents = Arc::clone(&context.documents);
    let opened = uri.clone();
    let text = text.to_string();
    let view = tokio::task::spawn_blocking(move || {
        let path = opened.to_file_path().ok()?;
        let roots = world::RootResolver::for_file(&path)?.roots(&path, &text);
        let primary = roots.primary?;
        // A holder: the entry's own open document, or any document served
        // from its world — each holds the one shared analysis. Found, then
        // let go: no guard is held across another pass over the map.
        let holder_key = documents
            .iter()
            .find(|document| {
                document.key() != &opened
                    && document.holds_program()
                    && match document.world_root() {
                        Some(root) => root == primary,
                        None => document.entry_path() == Some(primary.as_path()),
                    }
            })
            .map(|document| document.key().clone())?;
        let open: Vec<(PathBuf, String)> = documents
            .iter()
            .filter_map(|document| {
                let path = document.key().to_file_path().ok()?;
                let live = if document.key() == &opened {
                    text.clone()
                } else {
                    document.text.clone()
                };
                Some((vilan_core::util::canonical_path(&path), live))
            })
            .collect();
        let holder = documents.get(&holder_key)?;
        if !open
            .iter()
            .all(|(path, live)| holder.read_matches(path, live))
        {
            return None;
        }
        let holder_document: &Document = &holder;
        document::on_analysis_stack(|| {
            Document::view_of(holder_document, &primary, &path, &text, roots.further)
        })
    })
    .await
    .ok()
    .flatten();
    let Some(view) = view else {
        return false;
    };
    let index_time = view.index_time;
    if !land(&context.documents, uri, view) {
        return false;
    }
    context.analyses.record_index(index_time);
    publish_document(
        &context.documents,
        &context.client,
        &context.publish_state,
        &context.publish_gate,
        &context.package_unions,
        uri,
    )
    .await;
    let before_release = memory::heap_in_use_bytes();
    if enforce_program_retention(&context.focus, &context.documents, &context.worlds) {
        memory::trim_if_released(before_release);
    }
    true
}

/// M104's hybrid: one entry's world as a lone document's cross-file requests
/// read it, with the world revision it was analyzed at — current while no
/// notification has moved the world since.
struct ReferenceWorld {
    revision: u64,
    document: Document,
}

/// Drop every reference world no lone document belongs to any more, off the
/// runtime (a world's program is a large reclaim).
fn evict_reference_worlds(
    documents: &DashMap<Url, Document>,
    reference_worlds: &DashMap<PathBuf, ReferenceWorld>,
) {
    let wanted: std::collections::HashSet<PathBuf> = documents
        .iter()
        .filter_map(|document| document.lone_world().map(Path::to_path_buf))
        .collect();
    let gone: Vec<ReferenceWorld> = reference_worlds
        .iter()
        .map(|world| world.key().clone())
        .filter(|entry| !wanted.contains(entry))
        .collect::<Vec<_>>()
        .into_iter()
        .filter_map(|entry| reference_worlds.remove(&entry).map(|(_, world)| world))
        .collect();
    drop_off_runtime(gone);
}

/// Drop `value` on a blocking thread when a runtime is running, here
/// otherwise.
fn drop_off_runtime<T: Send + 'static>(value: Vec<T>) {
    if value.is_empty() {
        return;
    }
    if tokio::runtime::Handle::try_current().is_ok() {
        tokio::task::spawn_blocking(move || drop(value));
    } else {
        drop(value);
    }
}

/// M104: an analysis of an entry the editor does not have open, kept so the
/// world's diagnostics can be republished and, when the last document it
/// serves closes, retired.
struct WorldEntry {
    /// The URI the world's diagnostics are published under — minted from the
    /// entry's path, since no client spelling exists for a closed file.
    owner: Url,
    /// The entry's analysis. Released (M63) once published: the program lives
    /// on in the views that share it, and dies with the last of them.
    document: Document,
}

/// Publish a world whose entry is not open (M104): its diagnostics on every
/// file it attributes one to, and no paint — nobody is looking at the entry.
async fn publish_closed_world(context: &AnalysisContext, root_path: &Path) {
    let _sending = context.publish_gate.lock().await;
    let actions = {
        let Some(world) = context.worlds.get(root_path) else {
            return;
        };
        context
            .publish_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .plan_publish_unpainted(&world.owner, &world.document)
    };
    for (target, group) in actions {
        context
            .client
            .publish_diagnostics(target, group, None)
            .await;
    }
}

/// E280: whether the open document at `uri` needs a further world (the other
/// platform's entry, for a module both reach) that no kept world and no open
/// entry document holds - the worlds [`reanalyze_dependents`]'s sweep would
/// create, and the only ones an open that analyzed nothing owes.
fn lacks_a_further_world(context: &AnalysisContext, uri: &Url) -> bool {
    let Some(document) = context.documents.get(uri) else {
        return false;
    };
    document.further_worlds().iter().any(|root| {
        !context.worlds.contains_key(root) && open_document_uri(&context.documents, root).is_none()
    })
}

/// E280: the open document and kept world [`reanalyze_dependents`] is to leave
/// ALONE - all of them. Handed as the sweep's `already` answered set, it
/// narrows the sweep to the worlds that should exist and do not: an open
/// changed no file's content, so nothing already analyzed is stale.
fn everything_but_missing_worlds(context: &AnalysisContext) -> Answered {
    let mut worlds: Vec<PathBuf> = context
        .worlds
        .iter()
        .map(|world| world.key().clone())
        .collect();
    let mut documents = Vec::new();
    for document in context.documents.iter() {
        documents.push(document.key().clone());
        worlds.extend(document.world_root().map(Path::to_path_buf));
    }
    Answered { documents, worlds }
}

/// M104: the worlds still in use — each open document's own (when it is
/// served from one) and the further worlds that report its diagnostics under
/// another platform.
fn live_worlds(documents: &DashMap<Url, Document>) -> std::collections::HashSet<PathBuf> {
    let mut live = std::collections::HashSet::new();
    for document in documents.iter() {
        if let Some(root) = document.world_root() {
            live.insert(root.to_path_buf());
        }
        live.extend(document.further_worlds().iter().cloned());
    }
    live
}

/// M104: retire every kept world no open document is served from any more —
/// its diagnostics come off every file it published to, its schedule goes, and
/// its analysis is dropped. A world lives exactly as long as a document it
/// serves is open.
async fn retire_dead_worlds(context: &AnalysisContext) {
    let live = live_worlds(&context.documents);
    let dead: Vec<PathBuf> = context
        .worlds
        .iter()
        .map(|world| world.key().clone())
        .filter(|root| !live.contains(root))
        .collect();
    for root in dead {
        let Some((_, world)) = context.worlds.remove(&root) else {
            continue;
        };
        context.entry_legs.remove(&root);
        context.schedule.close(&world.owner);
        let _sending = context.publish_gate.lock().await;
        let actions = context
            .publish_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .plan_close(&world.owner);
        for (target, group) in actions {
            context
                .client
                .publish_diagnostics(target, group, None)
                .await;
        }
    }
}

/// M63: hold a `Program` only for the [`RETAINED_PROGRAMS`] most recently
/// focused documents; every other open document drops to its editor tables.
/// Answers whether anything was released, which is M64's cue to trim.
///
/// A sweep of the open documents rather than a list of evictions, for one
/// reason: it is the POLICY stated directly, and a policy stated directly
/// cannot drift from its bookkeeping. Releasing a document that already
/// released is free (`Document::release_analysis` answers `false` at once),
/// and the map is one entry per open file — a dozen probes, on a path that
/// runs when focus moves or an analysis lands, never per keystroke and never
/// per request.
///
/// Called at exactly two seams, which between them cover every way a program
/// can come into existence: [`Backend::focus`], where the retained SET moves,
/// and [`analyze_and_publish`], where an analysis lands — the dependency sweep
/// re-analyzes background documents on every save, and without the second seam
/// each of those would silently take its program back.
///
/// Takes no document guard of its own beyond the one it releases through, so
/// no caller may hold one: `iter_mut` walks the map's shards, and a guard held
/// across it would deadlock the shard it belongs to.
fn enforce_program_retention(
    focus: &std::sync::Mutex<Vec<Url>>,
    documents: &DashMap<Url, Document>,
    worlds: &DashMap<PathBuf, WorldEntry>,
) -> bool {
    let retained = focus
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    // M67: the same set, told to the analyzer's base cache — the worlds these
    // documents' analyses are served from are the ones its byte budget may not
    // evict. Here rather than beside each caller because the set is this
    // function's subject: one policy, one place, and a declaration that cannot
    // drift from the releases it is stated against.
    declare_live_entries(&retained, documents);
    let mut released = false;
    for mut document in documents.iter_mut() {
        if retained.contains(document.key()) {
            continue;
        }
        released |= document.value_mut().release_analysis();
    }
    // M104: a kept world of an entry nobody has open is never focused, so it
    // always goes back — its program lives on in the views that share it (a
    // focused module's handle is what keeps the world it reads alive), and
    // dies with the last of them.
    for mut world in worlds.iter_mut() {
        released |= world.value_mut().document.release_analysis();
    }
    released
}

/// M67: tell the base cache which documents are LIVE, so its byte budget never
/// evicts a world one of them is analyzed from — and (E294) which entries are
/// the session's, so the budget is sized by their worlds.
///
/// The retained set, rendered as entry paths. A URI with no file path (an
/// untitled buffer) contributes none: it is not an entry the analyzer can key
/// a world by, and dropping it silently is right — the declaration is an
/// exemption, and an exemption nothing can match is simply not one.
fn declare_live_entries(retained: &[Url], documents: &DashMap<Url, Document>) {
    // M104: a document served from a world is analyzed from its ENTRY's
    // world, so that entry is the one the cache may not evict.
    let entries: Vec<std::path::PathBuf> = retained
        .iter()
        .filter_map(|uri| {
            documents
                .get(uri)
                .and_then(|document| document.world_root().map(Path::to_path_buf))
                .or_else(|| uri.to_file_path().ok())
        })
        .collect();
    vilan_core::analyzer::set_base_cache_live_entries(&entries);
    // E294: and the session's entries — every declared entry of every package
    // a document is open in, the worlds the dead-code clock analyzes at each
    // pause (`schedule_package_union`) whether or not their entry is open.
    // The base cache sizes its budget by them instead of letting the pause's
    // legs evict each other. Read from the manifests here, at the same seam,
    // so the set follows the open documents: a package whose last document
    // closed stops sizing the budget when its close re-declares.
    let mut packages: Vec<PathBuf> = Vec::new();
    for document in documents.iter() {
        if let Some(dir) = document.manifest_dir()
            && !packages.iter().any(|known| known == dir)
        {
            packages.push(dir.to_path_buf());
        }
    }
    let session: Vec<PathBuf> = packages
        .iter()
        .filter_map(|dir| dead_items::entry_paths(dir))
        .flatten()
        .map(|(_, path)| path)
        .collect();
    vilan_core::analyzer::set_base_cache_session_entries(&session);
}

/// Land a completed analysis on the open document at `uri`
/// (`Document::adopt_analysis`). Returns whether it landed.
///
/// A result is dropped, not landed, in two cases:
///
/// - **The document is gone.** It was closed while the analysis ran; inserting
///   the result would resurrect a closed buffer — its diagnostics would
///   reappear with no document behind them and nothing left to clear them.
///   Only `did_open` ever puts a document INTO the map, so a missing entry can
///   only mean "closed".
/// - **The buffer moved on.** The analysis is of a text that is no longer the
///   live one. Two analyses of one document can be in flight at once (the
///   debounce generation is checked only before an analysis *starts*), and
///   they can finish in either order — adopting an older result on top of a
///   newer one would regress the analyzed snapshot and leave the document
///   stuck stale, with nothing scheduled to heal it until the next keystroke.
///   Dropping is always safe here: a live text this analysis doesn't match
///   implies a later `did_change` whose own debounced task (or an
///   already-landed fresher analysis) covers the buffer.
///
/// - **The world moved on** (E117). The analysis read an older world than the
///   one already adopted here: some file it loaded has been edited since it
///   started. Text equality cannot see this — it is the DEPENDENT's case, where
///   this document's own buffer never moved and both of its in-flight analyses
///   match it — so the [`Backend::revision`] stamp decides. Without it, the
///   analysis that read a module mid-edit could land (and publish) after the
///   one that read it restored, and the editor kept the error from a state the
///   user had already undone. Older strictly: an equal stamp is a second look
///   at the same world and lands normally.
///
/// So the analyzed snapshot only ever advances to *the* live text, never
/// sideways to a different stale one. `adopt_analysis` keeps its own
/// keep-the-live-side guard all the same — two independent layers: this one
/// never regresses the snapshot, that one never loses typed text.
///
/// Synchronous by construction: the map guard is taken and dropped here, never
/// held across the caller's `await`.
fn land(documents: &DashMap<Url, Document>, uri: &Url, analysis: Document) -> bool {
    let Some(mut document) = documents.get_mut(uri) else {
        return false;
    };
    if document.text != analysis.text {
        return false;
    }
    if analysis.analysis_revision() < document.analysis_revision() {
        return false;
    }
    document.adopt_analysis(analysis);
    true
}

/// Publish the stored document's diagnostics: the planner computes every
/// `(target, merged diagnostics)` action synchronously (the entry's own to
/// `uri`, each imported file's to *that file's* URI, stale targets cleared,
/// shared targets merged across owners — see `publish.rs`), and this sends
/// them.
async fn publish_document(
    documents: &DashMap<Url, Document>,
    client: &Client,
    publish_state: &std::sync::Mutex<PublishState>,
    publish_gate: &tokio::sync::Mutex<()>,
    package_unions: &DashMap<PathBuf, Arc<dead_items::PackageReach>>,
    uri: &Url,
) {
    // E117: plan and send as one step. The plan is already ordered (the planner
    // is a mutex, and it drops a superseded owner's plan outright); the gate is
    // what stops two publishes' `publish_diagnostics` awaits from interleaving
    // and delivering the older plan last.
    let _sending = publish_gate.lock().await;
    // Plan before the first await (neither the map guard nor the planner
    // lock may be held across one).
    let actions = {
        let Some(mut document) = documents.get_mut(uri) else {
            return;
        };
        // E124: the union this document's top-level gray is served from, taken
        // fresh at every publish. The map IS the state — an edit removed the
        // entry, so this hands over `None` and the grays are withdrawn without
        // anything having to remember to clear them; the clock re-inserts, and
        // the next publish paints again. Nothing is stored across an analysis.
        let reach = document.manifest_dir().and_then(|dir| {
            package_unions
                .get(dir)
                .map(|entry| Arc::clone(entry.value()))
        });
        document.set_package_reach(reach);
        publish_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .plan_publish(uri, &document)
    };
    for (target, group) in actions {
        client.publish_diagnostics(target, group, None).await;
    }
}

/// Re-analyze the open documents that DEPEND on the changed file: an edit (or
/// save) of one file changes what its dependents see, so their diagnostics
/// must be recomputed — the stale-diagnostics half of backlog E1, now gated
/// on the real dependency edge (backlog B39a): a document whose last analysis
/// never loaded the changed file cannot see the edit, and re-analyzing every
/// open file anyway was the request path's largest fixed cost per typing
/// pause. Dependents' buffers didn't change, so this bypasses the
/// unchanged-text short-circuit deliberately. Conservative arms stay
/// conservative: a document with no program is swept (no recorded set), and
/// a changed URL that is not a file path sweeps everyone — both are the old
/// behavior, kept exactly where its reason still holds. Returns whether any
/// of them landed an analysis.
///
/// `recolored` widens the sweep to a whole package (E116): every open document
/// whose package root is at or under that path is swept, dependency edge or
/// not. The edge is the right gate for DIAGNOSTICS — a file that never loaded
/// the edited one cannot see the edit — and the wrong one for platform COLOR,
/// which is decided by which entry REACHES a file. That relation points the
/// other way: writing `import pkg::a` in the entry re-colors `a.vl`, and
/// `a.vl` depends on nothing, so the edge swept it never and the process
/// fallback stuck until the server restarted.
///
/// A saved MANIFEST arrives here the same way, and had the same hole from the
/// other end: `vilan.toml` is in no program's `canonical_sources`, so once the
/// sweep was gated on the edge (B39a) a manifest save re-analyzed nothing at
/// all — a target change, a new entry, a fixed dependency all sat there until
/// a restart. It passes its own directory, which every package root beneath it
/// is under.
async fn reanalyze_dependents(
    context: &AnalysisContext,
    changed: &Url,
    recolored: Option<&Path>,
    already: Answered,
) -> bool {
    let changed_path = changed.to_file_path().ok();
    let reaches = |document: &Document| {
        if let Some(recolored) = recolored
            && document
                .package_root()
                .is_some_and(|root| root.starts_with(recolored))
        {
            return true;
        }
        match &changed_path {
            Some(path) => document.depends_on(path),
            None => true,
        }
    };
    // M104: the documents the edit's own world analysis already landed on are
    // answered — the one analysis served every open document of that world —
    // and so is every other document a world in this sweep lands on.
    let mut answered: std::collections::HashSet<Url> = already.documents.into_iter().collect();
    let mut answered_worlds: std::collections::HashSet<PathBuf> =
        already.worlds.into_iter().collect();
    // The URIs only — each dependent's text is read inside the loop, AFTER its
    // supersede. Capturing the texts here instead would let an edit that lands
    // mid-sweep be starved: the sweep would supersede that dependent (skipping
    // the pause the edit scheduled) and then analyze the text as it was before
    // the edit, which `land` drops for a text mismatch — leaving the newest
    // buffer with nothing scheduled to analyze it. Reading late makes the sweep
    // answer the live buffer; the residual race (an edit landing between the
    // supersede and the read) is closed on the other side, by `Schedule::start`
    // refusing a generation that is no longer current, which hands the buffer
    // back to the edit's own pause.
    let dependents: Vec<Url> = context
        .documents
        .iter()
        .filter(|entry| entry.key() != changed && !answered.contains(entry.key()))
        .filter(|entry| reaches(entry.value()))
        .map(|entry| entry.key().clone())
        .collect();
    // M104: the kept worlds of entries nobody has open — a module's further
    // world (the node leg of a module both entries reach) whose analysis read
    // the edited file — and every further world a document needs that does not
    // exist yet (a shared module just opened).
    let live = live_worlds(&context.documents);
    let mut closed_worlds: Vec<PathBuf> = context
        .worlds
        .iter()
        .filter(|world| !answered_worlds.contains(world.key()))
        .filter(|world| reaches(&world.document))
        .map(|world| world.key().clone())
        .collect();
    for root in &live {
        if !context.worlds.contains_key(root)
            && open_document_uri(&context.documents, root).is_none()
            && !closed_worlds.contains(root)
        {
            closed_worlds.push(root.clone());
        }
    }
    // M26, the DEPENDENCY seam (`editor-latency.md` §2.1.2 case 4). Each
    // dependent's own buffer is untouched, so its anchor against its landed
    // snapshot is the identity and the keystroke path would go on serving
    // answers computed over the module as it was BEFORE the edit. Mark them all
    // now — before the first re-analysis, so the window opens the moment the
    // edit lands rather than when the sweep reaches that file — and each clears
    // its own mark when its analysis lands. Inside the window the verdict is
    // `Stale`: whole-file syntax-only tokens, hints still served (Q1/Q4).
    for uri in &dependents {
        context.schedule.mark_dependency_moved(uri);
    }
    // §4.2: the sweep used to await one FULL analysis per dependent with no
    // supersession check between them, so on a shared module an edit landing
    // mid-sweep cost an entire analysis per remaining dependent. The world this
    // sweep answers is the one it started in; if the counter has moved, a newer
    // edit has landed and is bringing its own sweep, so this one stops. The
    // dependents it did not reach keep their `dependency_moved` mark until that
    // sweep re-lands them, which is exactly the state they are in.
    let swept_at = context.revision.load(Ordering::SeqCst);
    let mut landed = false;
    // Each dependent is answered through its WORLD (M104): one analysis per
    // world, and a dependent a world in this sweep already landed on is
    // skipped. Then the kept worlds nobody's own analysis reached.
    let mut keys: Vec<(Option<Url>, Url)> = dependents
        .into_iter()
        .map(|uri| {
            let key = analysis_key(&context.documents, &uri);
            (Some(uri), key)
        })
        .collect();
    keys.extend(
        closed_worlds
            .iter()
            .filter_map(|root| Some((None, world_owner(&context.documents, root)?))),
    );
    for (dependent, key) in keys {
        if context.revision.load(Ordering::SeqCst) != swept_at {
            break;
        }
        if dependent.as_ref().is_some_and(|uri| answered.contains(uri)) {
            continue;
        }
        let key_root = key
            .to_file_path()
            .ok()
            .map(vilan_core::util::canonical_path);
        if !key_root
            .as_ref()
            .is_some_and(|root| answered_worlds.contains(root))
        {
            // Supersede rather than merely schedule: an analysis of this world
            // already in flight read the edited module in its pre-edit state,
            // and the one about to start replaces it. One cancel and one
            // re-schedule per world — the sweep itself runs once per landed
            // edit. The text is read after, and synchronously, so what this
            // analyzes is the buffer as it stands now (see the collection
            // above).
            let generation = context.schedule.supersede(&key);
            let text = key_text(&context.documents, &key);
            let outcome = analyze_world_and_publish(context, key.clone(), text, generation).await;
            landed |= outcome.outcome.landed();
            answered.extend(outcome.landed);
            answered_worlds.extend(outcome.root);
            answered_worlds.extend(key_root);
        }
        // M104: a dependent its world did NOT serve has left it — an import
        // moved, and the entry that reached it reaches it no more. It is
        // analyzed on its own key, which resolves its world afresh: another
        // entry's, or its own.
        if let Some(uri) = dependent
            && !answered.contains(&uri)
            && key != uri
            && context.documents.contains_key(&uri)
        {
            let generation = context.schedule.supersede(&uri);
            let text = key_text(&context.documents, &uri);
            let outcome = analyze_world_and_publish(context, uri.clone(), text, generation).await;
            landed |= outcome.outcome.landed();
            answered.extend(outcome.landed);
            answered_worlds.extend(outcome.root);
            answered.insert(uri);
        }
    }
    landed
}

/// How far the open document at `uri` reaches through its own package, and
/// which package that is (E116) — the two facts [`recolored_package`] compares
/// across a re-analysis. A closed or never-opened document reaches nothing.
///
/// Read synchronously; the guard is taken and dropped here, never held across
/// the caller's await.
fn package_reach(documents: &DashMap<Url, Document>, uri: &Url) -> Option<(u64, PathBuf)> {
    let document = documents.get(uri)?;
    let root = document.package_root()?;
    Some((document.package_graph_fingerprint(), root.to_path_buf()))
}

/// The package whose platform coloring a re-analysis invalidated, if any
/// (E116): its root when the set of package modules the edited file reaches
/// MOVED, `None` when the import graph is where it was.
///
/// The `pkg::` graph is what `platform_color::file_platforms` walks to decide
/// which entry reaches — and therefore colors — each file, so a change in it
/// can re-color files this one neither imports nor is imported by. Nothing
/// else in the file can: a body edit, a rename, a new `std` import all leave
/// the reach identical and skip the sweep.
///
/// Separated from its effects so the decision is testable without a server.
fn recolored_package(
    before: Option<(u64, PathBuf)>,
    after: Option<(u64, PathBuf)>,
) -> Option<PathBuf> {
    let (after_reach, root) = after?;
    match before {
        // The same package, reaching the same modules: nothing to re-color.
        Some((before_reach, before_root)) if before_reach == after_reach && before_root == root => {
            None
        }
        _ => Some(root),
    }
}

/// One thing the server asks the client to re-request after a sweep of
/// analyses lands.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Refresh {
    SemanticTokens,
    InlayHints,
}

/// What a completed sweep owes the client, as data — the publish planner's
/// pattern (backlog E6): the decision is computed here and unit-tested, and
/// [`send_refreshes`] merely transmits it.
///
/// A sweep that landed at least one analysis has moved the analyzed snapshot
/// underneath answers the client is already showing, so both providers are
/// asked for once — per sweep, not per document. A sweep that landed nothing
/// (superseded, closed, or the buffer was byte-identical to what we last
/// analyzed) owes nothing: the answers out there were computed against a
/// snapshot that is still current.
fn refresh_plan(landed: bool) -> &'static [Refresh] {
    if landed {
        &[Refresh::SemanticTokens, Refresh::InlayHints]
    } else {
        &[]
    }
}

/// Send a [`refresh_plan`]. Errors are ignored: a client that doesn't support
/// refresh answers with one, and that is a no-op, not a failure.
async fn send_refreshes(client: &Client, plan: &[Refresh]) {
    for refresh in plan {
        let _ = match refresh {
            Refresh::SemanticTokens => client.semantic_tokens_refresh().await,
            Refresh::InlayHints => client.inlay_hint_refresh().await,
        };
    }
}

/// What a debounced pause does when it wakes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum PauseAction {
    /// A newer edit (or a close) arrived while we slept — that one will run.
    Superseded,
    /// The buffer is byte-for-byte what we last analyzed. Nothing to analyze,
    /// and nothing to refresh: every answer already out there is still right.
    Unchanged,
    /// Re-analyze and sweep the dependents.
    Analyze,
}

/// The pause decision, separated from its effects so both skips are testable.
fn pause_action(
    pending_generation: Option<u64>,
    this_generation: u64,
    analyzed_hash: Option<u64>,
    buffer_hash: u64,
) -> PauseAction {
    if pending_generation != Some(this_generation) {
        PauseAction::Superseded
    } else if analyzed_hash == Some(buffer_hash) {
        PauseAction::Unchanged
    } else {
        PauseAction::Analyze
    }
}

impl Backend {
    /// Runs a request handler's synchronous body under a panic fence (B40).
    /// A panic in a handler used to unwind through the async runtime and
    /// abort the whole server — exit 101, and after five crashes in three
    /// minutes the client stops restarting it, so one bad request locked the
    /// user out of every LSP feature. Here it degrades to `fallback`, loudly:
    /// the default panic hook has already put the payload and location on
    /// stderr (the extension's output channel), and an ERROR log names the
    /// handler. Every query handler's body is `.await`-free — pure work over
    /// a snapshot guard — which is what lets one synchronous seam cover them
    /// all (a DashMap guard just drops on unwind; the two `std::sync` locks
    /// are poison-tolerant so a caught panic cannot convert into a
    /// panic-on-every-later-request loop).
    fn fenced<R>(&self, request: &'static str, fallback: R, work: impl FnOnce() -> R) -> R {
        let started = std::time::Instant::now();
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            #[cfg(test)]
            panic_fence_tests::maybe_inject(request);
            work()
        }));
        // E106: the fence is the ONE synchronous seam every request already
        // passes through, which makes it the place to time them all without
        // touching a handler. A panicked request is timed too — the time it
        // burned before unwinding is time the user waited.
        self.trace_request(request, started.elapsed().as_millis());
        match caught {
            Ok(answer) => answer,
            Err(payload) => {
                let text = format!(
                    "the {request} handler panicked: {}; answered with its fallback (this is a vilan-lsp bug; details on stderr)",
                    panic_message(payload.as_ref())
                );
                eprintln!("vilan-lsp: {text}");
                let client = self.client.clone();
                tokio::spawn(async move {
                    client.log_message(MessageType::ERROR, text).await;
                });
                fallback
            }
        }
    }

    /// E222: [`OPENS_A_GENERIC_LIST`] — the rule `onTypeFormatting` applies,
    /// asked as a question so the client can place the `>` and type over it
    /// (which an edit cannot do). LIVE coordinates, for `on_type_formatting`'s
    /// reason: the position is the one the client just typed into.
    ///
    /// Fenced like every other request, and `false` is the fallback: an answer
    /// the client cannot get must leave the `<` alone, since a wrong `>` is
    /// worse than a missing one.
    async fn opens_a_generic_list(&self, params: TextDocumentPositionParams) -> Result<bool> {
        self.fenced("opensAGenericList", Ok(false), || {
            let Some(document) = self.documents.get(&params.text_document.uri) else {
                return Ok(false);
            };
            let offset = document.line_index.offset(params.position);
            Ok(document.opens_a_generic_list(offset))
        })
    }

    /// F27 R1/R6: [`ANALYSIS_PLATFORM`] — the status line's one question.
    async fn analysis_platform(
        &self,
        params: TextDocumentIdentifier,
    ) -> Result<Option<serde_json::Value>> {
        self.fenced("analysisPlatform", Ok(None), || {
            let Some(document) = self.documents.get(&params.uri) else {
                return Ok(None);
            };
            // E247: and, for the status bar's menu, the entry whose world the
            // file is analyzed in (M104; `null` for a file that is its own
            // entry) and the analysis's size in counts.
            Ok(document.analysis_status().map(|status| {
                serde_json::json!({
                    "platform": status.platform,
                    "kind": status.kind,
                    "reason": status.reason,
                    "world": document.world_root().map(|root| root.display().to_string()),
                    "work": {
                        "files": status.files,
                        "entities": status.entities,
                        "impls": status.impls,
                    },
                })
            }))
        })
    }

    /// The session summary as this server would write it now: the request
    /// profile, the retained-state cardinalities, the analysis counts and
    /// E166's memory reading.
    ///
    /// Its own method since E174, because it has two callers and they must not
    /// be able to produce two different pages: the 500-request tick below, and
    /// [`Backend::execute_command`] when the user asks for it.
    fn session_summary(&self) -> String {
        session_trace::summary(
            session_trace::StateSizes {
                documents: self.documents.len(),
                // M63: of those documents, how many still hold a program —
                // the retention rule's own number, on the page beside the
                // memory it is there to bound.
                programs: self
                    .documents
                    .iter()
                    .filter(|document| document.value().holds_program())
                    .count(),
                semantic_token_cache: self.semantic_token_cache.len(),
                manifests: self.manifests.len(),
                pending: self.schedule.len(),
                line_indices: self.line_indices.len(),
            },
            // E179: the analyzer's base cache, which is not one of the maps
            // above — it is process-global and outlives every document — and
            // was the one large retained thing this page did not name.
            session_trace::BaseCacheSizes::sample(),
            self.analyses.counts(),
            // E166: the numbers E106 and M63 were found with, on the page
            // the owner reads when a session starts feeling slow.
            memory::Memory::sample(),
        )
    }

    /// What one `workspace/executeCommand` puts on the client's channel
    /// (E174) — the handler minus the send, so the payload is pinnable without
    /// a live client socket.
    ///
    /// A command the server does not declare is a client bug rather than a
    /// user error: it is NAMED at warning level and answered, instead of
    /// raising a protocol error the editor would show as a failed action.
    fn execute_command_log(&self, command: &str) -> (MessageType, String) {
        if command == LOG_SESSION_SUMMARY {
            (MessageType::INFO, self.session_summary())
        } else {
            (
                MessageType::WARNING,
                format!(
                    "workspace/executeCommand: this server declares only `{LOG_SESSION_SUMMARY}`, \
                     and was sent `{command}`"
                ),
            )
        }
    }

    /// E106: fold one request's duration into the session tally, and put the
    /// trace's own verdict on the client's output channel.
    ///
    /// Nothing is logged for an ordinary request, so a healthy session is
    /// silent; a slow one is named with its duration, and every
    /// [`session_trace::SUMMARY_EVERY_REQUESTS`] requests the whole profile goes
    /// out together with the server's retained-state cardinalities. Those counts
    /// are the growth evidence: one that climbs while `documents` does not is a
    /// leak with a name, which is what the item asks for before any reclaim is
    /// designed.
    ///
    /// The send is spawned like the panic fence's, and guarded on a runtime
    /// actually being present — the tally itself is pure and must stay usable
    /// from a plain synchronous caller.
    fn trace_request(&self, request: &'static str, elapsed_ms: u128) {
        let text = match session_trace::record(request, elapsed_ms) {
            session_trace::TraceEvent::Quiet => return,
            session_trace::TraceEvent::Slow(line) => line,
            session_trace::TraceEvent::Summarize => self.session_summary(),
        };
        if tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        let client = self.client.clone();
        tokio::spawn(async move {
            client.log_message(MessageType::INFO, text).await;
        });
    }

    /// M63: record that the editor is working in `uri`, apply the retention
    /// rule, and re-analyze this document if it had been released.
    ///
    /// **What counts as focus.** LSP has no "the user switched tabs"
    /// notification, so focus is read off the traffic — but not off all of it.
    /// The requests an editor sends for every VISIBLE document, and re-sends on
    /// every refresh — semantic tokens, inlay hints, the outline, folding — are
    /// exactly the ones a released document answers from its tables, and
    /// letting them move the retained set would make three visible editors
    /// evict each other in a burst that nobody asked for. What moves it is the
    /// traffic that follows the CARET: the notifications (`didOpen`,
    /// `didChange`) and the requests that need the program under a cursor
    /// (hover, completion, definition, references, rename, code actions). Those
    /// arrive for the document the user is actually in.
    ///
    /// **The re-analysis.** A released document is re-analyzed at the front
    /// door rather than lazily at the first query that misses, so that the
    /// second after a tab switch has the program back (M58's warm path,
    /// sub-second on kolt's `client.vl`). It runs under the document's CURRENT
    /// generation, not a superseded one: this is not an edit, and cancelling a
    /// debounced analysis that is already computing the same answer would be a
    /// step backwards. One at a time — [`Schedule::is_analyzing`] is what stops
    /// the five requests an editor sends on a tab switch from starting five
    /// analyses of one file.
    fn focus(&self, uri: &Url) {
        let moved = {
            let mut focus = self
                .focus
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if focus.first() == Some(uri) {
                false
            } else {
                focus.retain(|held| held != uri);
                focus.insert(0, uri.clone());
                focus.truncate(RETAINED_PROGRAMS);
                true
            }
        };
        // Only when the retained SET moved. Focus is asked on every caret
        // request, and the common case is the same document twice — where
        // nothing fell out of the set, so nothing can need releasing, and a
        // sweep would take a write lock on every shard of the document map for
        // an answer of "no". A document that takes a program BACK while the set
        // stands still is covered at the other seam, where its analysis lands.
        if moved {
            // M64: a release hands a whole analysis back to the allocator at
            // once — the one moment glibc has something to give the OS. M68:
            // and only when that is more than a page's worth, read either side
            // of the release.
            let before_release = memory::heap_in_use_bytes();
            if enforce_program_retention(&self.focus, &self.documents, &self.worlds) {
                memory::trim_if_released(before_release);
            }
        }
        self.reanalyze_if_released(uri);
    }

    /// M63's other half: schedule the re-analysis a refocused document needs.
    ///
    /// Only for a RELEASED document — one that HAD an analysis and gave it back
    /// — never for a document that simply has not analyzed yet, whose own open
    /// or edit already scheduled one.
    fn reanalyze_if_released(&self, uri: &Url) {
        if !self
            .documents
            .get(uri)
            .is_some_and(|document| document.is_released())
        {
            return;
        }
        // M104: a document served from a world re-analyzes that WORLD — under
        // its entry's schedule, so the documents of one world refocused
        // together start one analysis, not one each.
        let key = analysis_key(&self.documents, uri);
        if self.schedule.is_analyzing(&key) {
            return;
        }
        let generation = match self.schedule.generation(&key) {
            Some(generation) => generation,
            // A world whose entry is not open has no schedule until something
            // analyzes it; this is that something.
            None if key != *uri => self.schedule.supersede(&key),
            None => return,
        };
        let text = key_text(&self.documents, &key);
        // The tally and the fence are usable from a plain synchronous caller;
        // spawning is not. A test that drives a handler off-runtime keeps the
        // released tables and answers from them, which is the degraded state
        // this path exists to leave.
        if tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        let context = self.analysis_context();
        let refocused = uri.clone();
        let live = self
            .documents
            .get(uri)
            .map(|document| document.text.clone());
        tokio::spawn(async move {
            // M104: a released document of a world another document still
            // holds takes its tables back from that world — no analysis.
            if let Some(live) = live
                && serve_from_held_world(&context, &refocused, &live).await
            {
                send_refreshes(&context.client, refresh_plan(true)).await;
                return;
            }
            let landed = analyze_and_publish(&context, key, text, generation)
                .await
                .landed();
            // The analyzed snapshot moved under whatever the client asked for
            // while this document was released — its tokens and hints were
            // served from the capture, and the capture is new now (S5).
            send_refreshes(&context.client, refresh_plan(landed)).await;
        });
    }

    /// M104's hybrid, its CONDITION: a lone document's cross-file answer —
    /// Find References, rename — must hold every use across its entry, files
    /// that are not open included, never only what its own analysis loaded.
    /// So it reads the entry's world: the one in hand when it is current
    /// (no notification has moved the world since it was analyzed), else one
    /// analyzed now, off the runtime, and kept for the next request until an
    /// edit stales it. Answers the entry's key into
    /// [`Backend::reference_worlds`], or `None` for a document that is not
    /// lone (a world serves it, or it is its own world) — its own program
    /// already holds the entry's every use, or there is no entry to ask.
    ///
    /// A world the editor moved under while it was analyzed is not kept and
    /// not used: it is analyzed again, a bounded number of times.
    async fn reference_world(&self, uri: &Url) -> Option<PathBuf> {
        let entry = self
            .documents
            .get(uri)
            .and_then(|document| document.lone_world().map(Path::to_path_buf))?;
        for _ in 0..3 {
            let started = self.revision.load(Ordering::SeqCst);
            if self
                .reference_worlds
                .get(&entry)
                .is_some_and(|world| world.revision == started)
            {
                return Some(entry);
            }
            let path = entry.clone();
            let document = tokio::task::spawn_blocking(move || {
                let text = world::current_text(&path)?;
                let std_dir = discover_std_dir(&path);
                Document::analyze_cancellable(&text, &std_dir, &path, &CancelToken::new())
            })
            .await
            .ok()
            .flatten()?;
            if self.revision.load(Ordering::SeqCst) != started {
                drop_off_runtime(vec![document]);
                continue;
            }
            if let Some(stale) = self.reference_worlds.insert(
                entry.clone(),
                ReferenceWorld {
                    revision: started,
                    document,
                },
            ) {
                drop_off_runtime(vec![stale]);
            }
            return Some(entry);
        }
        None
    }

    /// The shared state one scheduled analysis needs, cloned out of `self` so a
    /// spawned task owns it.
    fn analysis_context(&self) -> AnalysisContext {
        AnalysisContext {
            documents: Arc::clone(&self.documents),
            client: self.client.clone(),
            publish_state: Arc::clone(&self.publish_state),
            publish_gate: Arc::clone(&self.publish_gate),
            revision: Arc::clone(&self.revision),
            schedule: Arc::clone(&self.schedule),
            analyses: Arc::clone(&self.analyses),
            package_unions: Arc::clone(&self.package_unions),
            package_revision: Arc::clone(&self.package_revision),
            union_tokens: Arc::clone(&self.union_tokens),
            entry_legs: Arc::clone(&self.entry_legs),
            worlds: Arc::clone(&self.worlds),
            reference_worlds: Arc::clone(&self.reference_worlds),
            focus: Arc::clone(&self.focus),
            edited: Arc::clone(&self.edited),
        }
    }

    /// E124's withdrawal: a change anywhere in a package takes that package's
    /// top-level grays off the screen at once, before any analysis runs.
    ///
    /// This is determination 8, and it is asymmetric on purpose. The two
    /// staleness errors are not equally bad: a stale gray on an item the user
    /// has just started calling from another file says "dead" about live code,
    /// and the user's response to a gray is to DELETE — that is the worst
    /// outcome paint has. A missing gray on an item that has just become unused
    /// is merely late, and nothing follows from lateness. So a top-level gray
    /// may be arbitrarily stale toward FEWER grays and must never be served
    /// stale toward more.
    ///
    /// Withdrawal is instant and needs no analysis, which is what makes the
    /// rule affordable: drop the union and every consumer of it goes quiet in
    /// the same breath. Restoration is slow and rides the clock below. The
    /// consequence, stated plainly rather than discovered later: **during an
    /// editing burst a package's top-level gray is off**, and it returns when
    /// the editor settles. That is correct for a paint whose value is "you may
    /// delete this" — it is acted on at rest, not mid-keystroke — and it is the
    /// opposite of E114's locals and unreachable paint, which are file-local,
    /// cheap, and stay on throughout.
    ///
    /// **The cone, not the whole package** (E140). The first cut withdrew a
    /// package's entire paint on a keystroke anywhere in it, on the reasoning
    /// that the union is cached per package so the package is the granularity
    /// the withdrawal has to speak in. It is safe — withdrawal only ever
    /// removes grays — and in a package of any size it means the grays are off
    /// essentially all the time, because some file in the package is always
    /// being typed in. The relation that decides it was already computable: a
    /// union is a walk over the closure of its entries, so an edit can only
    /// change a term of it if the edited file is IN that closure. The union
    /// carries the closure it read (`PackageReach::sources`, the inverted
    /// `depends_on` relation materialized where the answer was already in
    /// hand), and an edit to a file outside it — an orphan module, a file no
    /// entry reaches under any platform, a sibling package's file that
    /// resolved to this manifest — leaves the paint standing.
    ///
    /// The narrowing is only ever applied against a union that EXISTS. While
    /// one is in flight there is no closure to test, so the old package-wide
    /// behavior stands for that window: the revision bumps and the legs are
    /// cancelled. That is the conservative direction and it costs one idle
    /// cycle, not a wrong gray.
    fn withdraw_package_grays_for(&self, uri: &Url) {
        let Some(manifest_dir) = package_of(&self.documents, uri) else {
            return;
        };
        if let Ok(path) = uri.to_file_path()
            && let Some(union) = self.package_unions.get(&manifest_dir)
            && !union.depends_on(&path)
        {
            return;
        }
        self.withdraw_package_grays(&manifest_dir);
    }

    /// [`withdraw_package_grays_for`](Backend::withdraw_package_grays_for) with
    /// the package already resolved, and unconditionally — the cone test is the
    /// caller's, because a caller that has no single edited file (a manifest
    /// save, a recolor) has no cone to test against.
    fn withdraw_package_grays(&self, manifest_dir: &Path) {
        let key = manifest_dir.to_path_buf();
        *self.package_revision.entry(key.clone()).or_insert(0) += 1;
        self.package_unions.remove(&key);
        // A union already walking is a union for a world that has moved. It
        // costs a full analysis per entry, so stopping it is worth the tokens —
        // one per leg since E140 fanned them out.
        if let Some(tokens) = self.union_tokens.get(&key) {
            for token in tokens.value() {
                token.cancel();
            }
        }
    }

    /// The root a watched-file event sweeps (E127) — the `recolored` argument
    /// [`reanalyze_dependents`] widens its sweep by: every open document whose
    /// package root is at or under this path re-analyzes, dependency edge or
    /// not.
    ///
    /// The edge is the wrong gate here for the same reason it is wrong for a
    /// platform recolor, and one reason of its own: a file that has just been
    /// CREATED is in nobody's `canonical_sources`, so there is no edge to find
    /// it by, and yet every open document in its package can see it — a
    /// `pkg::` import path completes from the module listing, which is a
    /// `read_dir` the next analysis performs.
    ///
    /// A manifest stands for its own directory, exactly as a manifest SAVE
    /// does. A `.vl` file stands for the package root of the open document
    /// that contains it, deepest first, so a nested package sweeps itself
    /// rather than its parent. `None` when no open document's package contains
    /// the path — a file changing somewhere no open buffer belongs to, where
    /// the dependency edge alone is exactly the right gate.
    fn watched_sweep_root(&self, uri: &Url) -> Option<PathBuf> {
        let path = uri.to_file_path().ok()?;
        if is_manifest(uri) {
            return path.parent().map(vilan_core::util::canonical_path);
        }
        // The arriving file may not exist yet (a create event, or a delete
        // that already happened), so resolve it through its deepest EXISTING
        // ancestor — `canonical_path` alone would fall back to a lexical
        // normalization and keep the URI's spelling (short on Windows) while
        // the root below is canonical.
        let path = vilan_core::util::canonical_path_of_unwritten(&path);
        self.documents
            .iter()
            // Both sides canonical: on Windows a document's root can carry the
            // short spelling of a directory (`RUNNER~1`) while the arriving
            // path is canonical, and `starts_with` compares components.
            .filter_map(|entry| {
                entry
                    .value()
                    .package_root()
                    .map(vilan_core::util::canonical_path)
            })
            .filter(|root| path.starts_with(root))
            .max_by_key(|root| root.as_os_str().len())
    }

    /// Schedule a debounced re-analysis. A burst of edits collapses to a single
    /// analysis once typing pauses, and an edit that leaves the buffer unchanged
    /// is skipped entirely.
    fn on_change(&self, uri: Url, text: String) {
        // M104: the analysis an edit owes is its WORLD's — keyed by the world's
        // entry for a document served from one, so a keystroke in any of a
        // world's open documents supersedes the analysis another of them
        // started: one analysis per world per burst.
        let key = analysis_key(&self.documents, &uri);
        // M26: superseding does two things now — it advances the generation the
        // pause below compares itself against, and it CANCELS whatever analysis
        // of this document is already in flight. Before, an analysis started by
        // the previous keystroke ran to the end on its 128 MiB thread and was
        // dropped at `land`; a burst paid one whole analysis per debounce
        // window for answers nobody would see.
        let generation = self.schedule.supersede(&key);
        let context = self.analysis_context();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(DEBOUNCE_MS)).await;
            // Read both facts synchronously (no map guard may cross an await),
            // then decide.
            let current_generation = context.schedule.generation(&key);
            let analyzed_hash = context
                .documents
                .get(&uri)
                .map(|document| document.text_hash);
            match pause_action(
                current_generation,
                generation,
                analyzed_hash,
                hash_text(&text),
            ) {
                PauseAction::Superseded | PauseAction::Unchanged => return,
                PauseAction::Analyze => {}
            }
            let reach_before = package_reach(&context.documents, &uri);
            let key_text = if key == uri {
                Some(text)
            } else {
                key_text(&context.documents, &key)
            };
            let world = analyze_world_and_publish(&context, key, key_text, generation).await;
            let outcome = world.outcome;
            if outcome == AnalysisOutcome::Cancelled {
                // A newer edit stopped this analysis, and it is bringing its own
                // sweep behind its own debounce. Sweeping now would re-analyze
                // every dependent against a module whose analysis never landed
                // — work the newer sweep would immediately supersede — and the
                // refresh below has nothing to announce either.
                return;
            }
            let landed = outcome.landed();
            // The edit may change what other open files see (they import this
            // one, or a file it re-exports) — bring their diagnostics up to date.
            let recolored =
                recolored_package(reach_before, package_reach(&context.documents, &uri));
            let dependents_landed =
                reanalyze_dependents(&context, &uri, recolored.as_deref(), world.answered()).await;
            // The analyzed snapshot moved under the client's highlighting and
            // hints; ask for them again (S5). Every guard is long dropped here.
            send_refreshes(&context.client, refresh_plan(landed || dependents_landed)).await;
            // E124: the edit withdrew this package's top-level grays before the
            // debounce; this is the other half — the idle timer that brings
            // them back, if the editor stays at rest long enough for it.
            schedule_package_union(&context, &uri);
        });
    }

    /// The line index for a file another source's span points into, cached by
    /// path so a cross-file query doesn't re-read and re-index on every lookup.
    ///
    /// A path with a buffer registered is indexed fresh every time and never
    /// stored: its text is one keystroke old, so a stored index would misplace
    /// every range it converts from the next edit onward.
    ///
    /// Every other entry is validated against the file's [`FileStamp`] (E112).
    /// The cache used to have no invalidation at all, documented as safe
    /// because it was written for `std`, "whose files genuinely do not change".
    /// That was never a property of the KEY — it is a property of std, and the
    /// map holds whatever a cross-file query asks for. A workspace file is
    /// exempt from the cache only while it is buffered, so CLOSING a document
    /// makes it cacheable; a file cached before it was ever opened kept its
    /// pre-edit index across the whole open/edit/save/close cycle, and every
    /// later reference into it converted through the wrong line breaks. So the
    /// invariant is made true instead of assumed: a hit must match the file's
    /// current length and modification time, and anything else re-reads. That
    /// also covers what no did-close hook could — a change made outside the
    /// editor entirely, a `git checkout` or a generator's rewrite.
    fn line_index_for(&self, path: &Path) -> Option<Arc<LineIndex>> {
        let buffered = vilan_core::analyzer::document_overlay_contains(path);
        let stamp = if buffered { None } else { file_stamp(path) };
        if let Some(stamp) = stamp
            && let Some(cached) = self.line_indices.get(path)
            && cached.value().0 == stamp
        {
            return Some(Arc::clone(&cached.value().1));
        }
        // A disk read is BOM-stripped, matching the analyzer's read of the same
        // file (windows-support.md §2); a buffer comes back verbatim. Either
        // way this index and the spans it converts index the same text the
        // analyzer saw, which is the whole point.
        let text = vilan_core::util::read_source(path).ok()?;
        let line_index = Arc::new(LineIndex::new(&text));
        // Stamped with what was read BEFORE the read, so a file that changed
        // during it looks stale on the next lookup and is read again — the
        // conservative direction, and the only one that cannot answer wrong.
        if let Some(stamp) = stamp {
            self.line_indices
                .insert(path.to_path_buf(), (stamp, Arc::clone(&line_index)));
        }
        Some(line_index)
    }

    /// Convert a `(source, span)` from analysis into an LSP `Location`. The entry
    /// file uses the open document's line index; a `std` file uses its cached one.
    fn location_for(
        &self,
        document: &Document,
        doc_uri: &Url,
        source: SourceId,
        span: Span,
    ) -> Option<Location> {
        // The document's OWN source — `SourceId(0)` for an entry, the module's
        // own source when it is served from its entry's world (M104).
        if source == document.focus() {
            return Some(Location {
                uri: doc_uri.clone(),
                // A program span indexes the ANALYZED text (S1); E279 carries
                // it through the edits since, onto the buffer on screen.
                range: document.live_range_of(&span)?,
            });
        }
        let program = document.program.as_ref()?;
        let path = program.source_path(source)?;
        let line_index = self.line_index_for(path)?;
        let uri = Url::from_file_path(path).ok()?;
        Some(Location {
            uri,
            range: line_index.range(&span),
        })
    }

    /// Convert a cross-program `(canonical path, span)` — the coordinates the
    /// document layer's cross-document union answers in (kolt.local 034) —
    /// into an LSP `Location`.
    ///
    /// A path that is an open document's ENTRY converts through that
    /// document's analyzed text, carried through its edits since onto the
    /// buffer on screen (E279), and answers with the URI the client opened it
    /// under: the span came from an analysis of exactly that text (S1). Any
    /// other file converts through the session line-index cache, exactly as
    /// [`Backend::location_for`] always has for a non-entry source.
    ///
    /// `trails` is index-aligned with `open` — each document's edit trail,
    /// built once per request ([`edit_trails`]).
    fn location_for_path(
        &self,
        open: &[dashmap::mapref::multiple::RefMulti<'_, Url, Document>],
        trails: &[keystroke::EditTrail<'_>],
        path: &Path,
        span: Span,
    ) -> Option<Location> {
        for (entry, trail) in open.iter().zip(trails) {
            if entry.value().entry_path() == Some(path) {
                return Some(Location {
                    uri: entry.key().clone(),
                    range: entry.value().live_range_through(trail, &span)?,
                });
            }
        }
        let line_index = self.line_index_for(path)?;
        let uri = Url::from_file_path(path).ok()?;
        Some(Location {
            uri,
            range: line_index.range(&span),
        })
    }
}

/// What the server advertises at `initialize` — every provider it answers
/// for, and by omission every one it does not. A pure value, so the book's
/// editor page can be held to it (`book_sync.rs`): the page's "what it gives
/// you" and "what it does not have" are claims about exactly this struct.
/// E174: the one `workspace/executeCommand` this server declares — put the
/// session summary on the client's channel NOW.
///
/// E166 put RSS, the heap split and `programs=` on that summary, and the only
/// way to see them was to wait for the 500-request tick: `Vilan: Show Language
/// Server Status` printed the CLIENT's tally and opened the channel the
/// server's summary would eventually arrive on. The numbers exist to be read
/// when a session starts feeling slow, which is the moment the user asks — not
/// five hundred requests later.
///
/// The extension sends this name from `editors/vscode/src/extension.ts`; the
/// two spellings are gated against each other in `book_sync`.
pub const LOG_SESSION_SUMMARY: &str = "vilan.logSessionSummary";

/// E222: the server's first CUSTOM request — "does the `<` just before this
/// position open a generic list?" — answered by
/// [`Document::opens_a_generic_list`], the rule `onTypeFormatting` already
/// applies (E202).
///
/// It exists because an edit is the only thing `onTypeFormatting` can answer
/// with, and an edit cannot move the caret: VS Code types over a closing
/// character only when it auto-inserted that character itself, so the `>` the
/// server placed was doubled whenever the author typed their own
/// (`List<i32>>`). A client that can move the caret — the VS Code extension's
/// `type` override — asks this instead, places the `>` itself, and swallows
/// the next `>` typed onto it; it says so in `initializationOptions`
/// (`autoClosing.generics`), and `onTypeFormatting` then stands down for `<`.
///
/// Params are `TextDocumentPositionParams` in LIVE coordinates — the
/// position just past the `<` the client has already typed, which is what
/// `onTypeFormatting` receives too. The answer is a bare `bool`.
///
/// The extension spells this name in `editors/vscode/src/extension.ts`; the
/// two spellings are gated against each other in `book_sync`.
pub const OPENS_A_GENERIC_LIST: &str = "vilan/opensAGenericList";

/// F27 R1/R6: "which platform is this file analyzed under, and why?" — what
/// the editor's status line shows (`analyzed as: browser — declared`) so the
/// answer is visible before any error is. Params are a
/// `TextDocumentIdentifier`; the answer is `{ platform, kind, reason }` from
/// the document's last analysis, or `null` before there is one.
///
/// The extension spells this name in `editors/vscode/src/extension.ts`; the
/// two spellings are gated against each other in `book_sync`.
pub const ANALYSIS_PLATFORM: &str = "vilan/analysisPlatform";

/// E229: the toolchain version this server was built at — the one version the
/// CLI, the server, the embedded std and the VS Code extension share
/// (releases.md §4, `scripts/bump-version.sh`). The server says it twice: in
/// the `initialize` result's `serverInfo.version`, which the extension compares
/// with its own at start and names the gap when they differ (an extension a
/// release behind its server lacks what the server's notes promise, silently —
/// the owner ran 0.40.0 against 0.41.1), and as `vilan-lsp --version`, for a
/// human or a script asking the binary directly.
///
/// E231: `<version> (<short-sha>)`, the shape `vilan --version` prints and
/// from the same stamp (`crates/vilan-cli/build_stamp.rs`, read by both build
/// scripts). The crate version alone cannot tell a sealed-tip server from a
/// stale extension of the same version between releases; the commit can, and
/// the extension compares it when its own packaging embedded one.
pub const SERVER_VERSION: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    " (",
    env!("VILAN_BUILD_SHA"),
    ")"
);

/// `vilan-lsp --version`'s line: `vilan-lsp <version> (<sha>)`.
fn version_line() -> String {
    format!("vilan-lsp {SERVER_VERSION}")
}

fn server_capabilities() -> ServerCapabilities {
    ServerCapabilities {
        text_document_sync: Some(TextDocumentSyncCapability::Options(
            TextDocumentSyncOptions {
                open_close: Some(true),
                // B39c: the client sends ranged edits, not the
                // whole buffer per keystroke.
                change: Some(TextDocumentSyncKind::INCREMENTAL),
                save: Some(TextDocumentSyncSaveOptions::Supported(true)),
                ..Default::default()
            },
        )),
        hover_provider: Some(HoverProviderCapability::Simple(true)),
        // Element syntax S5: editing one tag name renames its pair.
        linked_editing_range_provider: Some(LinkedEditingRangeServerCapabilities::Simple(true)),
        definition_provider: Some(OneOf::Left(true)),
        references_provider: Some(OneOf::Left(true)),
        rename_provider: Some(OneOf::Right(RenameOptions {
            prepare_provider: Some(true),
            work_done_progress_options: Default::default(),
        })),
        document_symbol_provider: Some(OneOf::Left(true)),
        document_formatting_provider: Some(OneOf::Left(true)),
        // E202 (R9): the `>` that closes a `<` opened in TYPE position. `<` is
        // also the comparison operator, and a static `autoClosingPairs` entry
        // cannot tell the two apart — its only filter is
        // `notIn: [string, comment]` — so the decision is the server's, where
        // the names have meanings. Whole-document formatting is still the only
        // thing `formatting` does; this shares nothing with it but the LSP
        // family name.
        document_on_type_formatting_provider: Some(DocumentOnTypeFormattingOptions {
            first_trigger_character: "<".to_string(),
            more_trigger_character: None,
        }),
        completion_provider: Some(CompletionOptions {
            // `.` and `:` (the second `:` of `::`) re-trigger completion so
            // member/path candidates appear without a manual invoke.
            trigger_characters: Some(vec![".".to_string(), ":".to_string()]),
            ..Default::default()
        }),
        // E301: the tooltip and the type name's location resolve lazily.
        inlay_hint_provider: Some(OneOf::Right(InlayHintServerCapabilities::Options(
            InlayHintOptions {
                resolve_provider: Some(true),
                work_done_progress_options: Default::default(),
            },
        ))),
        // E2: precision highlighting from the analyzed program. The
        // legend is index-aligned with `document::TokenKind`.
        semantic_tokens_provider: Some(SemanticTokensServerCapabilities::SemanticTokensOptions(
            SemanticTokensOptions {
                legend: SemanticTokensLegend {
                    token_types: crate::document::TOKEN_TYPES
                        .iter()
                        .map(|name| SemanticTokenType::new(name))
                        .collect(),
                    token_modifiers: crate::document::TOKEN_MODIFIERS
                        .iter()
                        .map(|name| SemanticTokenModifier::new(name))
                        .collect(),
                },
                full: Some(SemanticTokensFullOptions::Delta { delta: Some(true) }),
                range: Some(true),
                ..Default::default()
            },
        )),
        // WO-2: the "Organize Imports" source action (sort + prune).
        // E54: QUICKFIX (add-import, and E58's field-name rename) and
        // the "add all missing imports" source action.
        // css-block S5: REFACTOR_REWRITE, the server's first — the
        // block/chain conversion is not diagnostic-driven, so it needs a kind
        // of its own for the editor to ask for it.
        code_action_provider: Some(CodeActionProviderCapability::Options(CodeActionOptions {
            code_action_kinds: Some(vec![
                CodeActionKind::SOURCE_ORGANIZE_IMPORTS,
                CodeActionKind::QUICKFIX,
                CodeActionKind::REFACTOR_REWRITE,
                fix_all_imports_kind(),
                fix_all_auto_kind(),
            ]),
            ..Default::default()
        })),
        // E174: the session summary, on demand.
        execute_command_provider: Some(ExecuteCommandOptions {
            commands: vec![LOG_SESSION_SUMMARY.to_string()],
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// Whether the formatting handler must decline `path` whole: a file under a
/// declared `generated` root is a product, and the editor holds to that as
/// firmly as the terminal does (`build-hooks.md` §12.4). This is the path the
/// rule most has to reach — format-on-save fires on a file the developer
/// merely opened to read, so the fmt↔hook loop §12.1 describes would
/// otherwise run without anyone having typed a command. Same predicate as
/// `vilan fmt`'s — one rule, one implementation, or the editor's answer
/// drifts from the terminal's.
fn formatting_declined(path: &std::path::Path) -> bool {
    vilan_core::manifest::generated_root_covering(path).is_some()
}

/// E197: the `window/showMessage` a formatting decline earns — or `None`
/// because this document has already been told about this exact cause.
///
/// The silence N90 closed for the terminal was still whole in the editor.
/// `formatter::format` answers the original bytes on every way out, so the
/// handler's `formatted == source` test read "the printer cannot render this
/// file" and "this file is already canonical" as the same thing and returned no
/// edit for both: format-on-save on a declining file did nothing, said nothing,
/// and looked exactly like success.
///
/// The sentence is [`vilan_core::formatter::Decline::sentence`] — the CLI's own
/// (`report_decline`), so the two tools name the same construct in the same
/// words and neither can drift — under a lead-in that says what did not happen,
/// because a toast arrives with no command line above it to explain itself.
///
/// `seen` is the per-document cause record. The KEY is the sentence, not the
/// reason: the reason is one of four, while the sentence carries the construct,
/// so moving on to a second unprintable construct in the same file speaks
/// again.
fn formatting_decline_notice(
    seen: &DashMap<Url, String>,
    uri: &Url,
    decline: &vilan_core::formatter::Decline,
) -> Option<String> {
    let sentence = decline.sentence();
    if seen.get(uri).is_some_and(|last| *last == sentence) {
        return None;
    }
    seen.insert(uri.clone(), sentence.clone());
    let name = uri
        .to_file_path()
        .ok()
        .and_then(|path| {
            path.file_name()
                .map(|name| name.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| uri.to_string());
    let where_ = match decline.line {
        Some(line) => format!("{name}:{line}"),
        None => name,
    };
    Some(format!("vilan fmt left {where_} unchanged — {sentence}"))
}

#[cfg(test)]
mod formatting_gate_tests {
    use super::formatting_declined;

    // The editor half of the generated-root exclusion (build-hooks.md §12.4):
    // format-on-save reaches a file by its exact path and nothing else, so the
    // handler's gate is the terminal's predicate behind this one seam. Pinned
    // against a real manifest on disk, the way the CLI pins do for
    // `vilan fmt` — decline the product, format the source beside it.
    #[test]
    fn the_generated_root_declines_the_product_and_not_its_neighbour() {
        let dir = std::env::temp_dir().join(format!(
            "vilan_lsp_genroot_{}_{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let generated = dir.join("src/icons");
        std::fs::create_dir_all(&generated).unwrap();
        std::fs::write(
            dir.join("vilan.toml"),
            "[package]\nname = \"gated\"\ngenerated = \"src/icons\"\n",
        )
        .unwrap();
        let product = generated.join("lib.vl");
        let source = dir.join("src/main.vl");
        std::fs::write(&product, "fun generated(): i32 { 41 }\n").unwrap();
        std::fs::write(&source, "fun main() {}\n").unwrap();
        assert!(
            formatting_declined(&product),
            "a product under the declared root is declined whole"
        );
        assert!(
            !formatting_declined(&source),
            "an ordinary source beside the root still formats"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // G17, the editor half. A `generated` root declared through a symlink is
    // the case format-on-save most has to get right: the CLI can at least be
    // re-run, while this handler fires on a file the developer merely opened.
    // The predicate used to climb the file's CANONICAL path only, so a link out
    // of the package left the manifest unfindable and the handler formatted the
    // product — §12.1's loop, started by nobody typing a command.
    //
    // `cfg(unix)`: creating a symlink needs a privilege Windows does not grant
    // by default (audit run 7 owns the Windows half). The FIX is platform-neutral.
    #[cfg(unix)]
    #[test]
    fn a_generated_root_declared_through_a_symlink_is_declined_too() {
        let dir = std::env::temp_dir().join(format!(
            "vilan_lsp_genlink_{}_{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let package = dir.join("package");
        let outside = dir.join("outside/icons");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::create_dir_all(package.join("src")).unwrap();
        std::fs::write(
            package.join("vilan.toml"),
            "[package]\nname = \"gated\"\ngenerated = \"src/icons\"\n",
        )
        .unwrap();
        std::os::unix::fs::symlink("../../outside/icons", package.join("src/icons")).unwrap();
        let product = package.join("src/icons/lib.vl");
        let source = package.join("src/main.vl");
        std::fs::write(&product, "fun generated(): i32 { 41 }\n").unwrap();
        std::fs::write(&source, "fun main() {}\n").unwrap();
        assert!(
            formatting_declined(&product),
            "a product behind a symlinked root is declined whole"
        );
        assert!(
            !formatting_declined(&source),
            "and the hand-written module beside it still formats"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod formatting_decline_notice_tests {
    //! E197: format-on-save SAYS it declined — once per file per cause.
    //!
    //! The handler itself cannot be unit-tested without a `Client` to toast
    //! into, so the decision is a pure function of the cause record and the
    //! decline, and this is the pin on it. What the handler adds around it is
    //! one `show_message` and the `remove` on a successful reprint, both of
    //! which are one line at the site.
    use super::formatting_decline_notice;
    use dashmap::DashMap;
    use tower_lsp::lsp_types::Url;
    use vilan_core::formatter::{Decline, DeclineReason};

    fn uri(name: &str) -> Url {
        Url::parse(&format!("file:///tmp/{name}")).expect("a file url")
    }

    fn gap(construct: &str, line: usize) -> Decline {
        Decline {
            reason: DeclineReason::NoRule,
            construct: construct.to_string(),
            line: Some(line),
        }
    }

    /// The first decline speaks, and it names the file, the line and the
    /// construct — "this file did not format" sends a reader into a long module
    /// looking for what, which is the lesson `report_decline` already learned.
    #[test]
    fn the_first_decline_names_the_file_the_line_and_the_construct() {
        let seen = DashMap::new();
        let notice = formatting_decline_notice(&seen, &uri("client.vl"), &gap("const {", 7))
            .expect("the first decline is reported");
        assert!(notice.contains("client.vl:7"), "{notice}");
        assert!(notice.contains("const {"), "{notice}");
        assert!(
            notice.contains("vilan fmt left"),
            "the lead-in says what did NOT happen: {notice}"
        );
    }

    /// Format-on-save fires on every save. The same cause must go quiet, or the
    /// message is a toast per save and the user turns it off.
    #[test]
    fn the_same_cause_is_reported_once_and_a_different_one_speaks_again() {
        let seen = DashMap::new();
        let file = uri("client.vl");
        assert!(formatting_decline_notice(&seen, &file, &gap("const {", 7)).is_some());
        assert!(
            formatting_decline_notice(&seen, &file, &gap("const {", 7)).is_none(),
            "the second save on the same cause is silent"
        );
        // A DIFFERENT construct is a different fact about the file — the author
        // fixed one gap and met another, or moved this one.
        assert!(
            formatting_decline_notice(&seen, &file, &gap("css {", 40)).is_some(),
            "a new cause speaks"
        );
        assert!(formatting_decline_notice(&seen, &file, &gap("css {", 40)).is_none());
        // And back to the first: the record holds ONE cause, so returning to it
        // is news again. Cheap, and it cannot go silent forever on a file the
        // author is editing back and forth.
        assert!(formatting_decline_notice(&seen, &file, &gap("const {", 7)).is_some());
    }

    /// Per FILE, not per session: two declining documents each get their word.
    #[test]
    fn two_documents_are_reported_independently() {
        let seen = DashMap::new();
        let decline = gap("const {", 7);
        assert!(formatting_decline_notice(&seen, &uri("a.vl"), &decline).is_some());
        assert!(formatting_decline_notice(&seen, &uri("b.vl"), &decline).is_some());
        assert!(formatting_decline_notice(&seen, &uri("a.vl"), &decline).is_none());
    }

    /// The two reasons that carry no construct still produce a readable
    /// sentence, and the line-less one does not print a bare `:`.
    #[test]
    fn a_source_that_does_not_lex_or_parse_reports_without_a_line() {
        let seen = DashMap::new();
        for reason in [DeclineReason::DoesNotLex, DeclineReason::DoesNotParse] {
            let decline = Decline {
                reason,
                construct: String::new(),
                line: None,
            };
            let notice =
                formatting_decline_notice(&seen, &uri(&format!("{reason:?}.vl")), &decline)
                    .expect("reported");
            assert!(!notice.contains(".vl:"), "no empty line suffix: {notice}");
            assert!(notice.ends_with(&decline.sentence()), "{notice}");
        }
    }

    /// A clean reprint CLEARS the record (the handler's `remove`), so a decline
    /// that comes back is heard. Pinned here over the same map the handler
    /// holds, since that is the whole of the interaction.
    #[test]
    fn a_successful_format_lets_the_next_decline_speak() {
        let seen = DashMap::new();
        let file = uri("client.vl");
        let decline = gap("const {", 7);
        assert!(formatting_decline_notice(&seen, &file, &decline).is_some());
        assert!(formatting_decline_notice(&seen, &file, &decline).is_none());
        seen.remove(&file);
        assert!(
            formatting_decline_notice(&seen, &file, &decline).is_some(),
            "after a format that stood, the same decline is news again"
        );
    }
}

#[tower_lsp::async_trait]
impl LanguageServer for Backend {
    async fn initialize(&self, params: InitializeParams) -> Result<InitializeResult> {
        self.fenced("initialize", Err(JsonRpcError::internal_error()), || {
            // Seed the feature settings from the client's `initializationOptions`
            // (the extension sends the `vilan` config object); later changes arrive
            // via `did_change_configuration`.
            if let Some(options) = &params.initialization_options {
                *self
                    .config
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                    Config::from_settings(options);
            }
            // Snippet completions (tab-stop placeholders) need the client to opt in
            // via `completionItem.snippetSupport`; without it, a call-shaped
            // completion degrades to plain text. This is fixed for the session.
            let snippet_support = params
                .capabilities
                .text_document
                .as_ref()
                .and_then(|text_document| text_document.completion.as_ref())
                .and_then(|completion| completion.completion_item.as_ref())
                .and_then(|completion_item| completion_item.snippet_support)
                .unwrap_or(false);
            self.snippet_support
                .store(snippet_support, Ordering::Relaxed);
            Ok(InitializeResult {
                capabilities: server_capabilities(),
                server_info: Some(ServerInfo {
                    name: "vilan-lsp".to_string(),
                    version: Some(SERVER_VERSION.to_string()),
                }),
            })
        })
    }

    async fn initialized(&self, _: InitializedParams) {
        self.client
            .log_message(MessageType::INFO, "vilan-lsp initialized")
            .await;
    }

    async fn did_change_configuration(&self, params: DidChangeConfigurationParams) {
        // Our client pushes `{ "vilan": { … } }` on a relevant change; re-parse
        // and replace (providers read the config per request, so a toggle is live
        // without re-registration). Ignore a payload without the `vilan` section
        // — the language client also emits a bare `{ settings: null }` on any
        // config change, which must NOT reset our settings to their defaults.
        if params.settings.get("vilan").is_some() {
            let config = Config::from_settings(&params.settings);
            let abbreviate_moved = {
                let mut current = self
                    .config
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let moved = current.inlay_hints_abbreviate != config.inlay_hints_abbreviate
                    || current.inlay_hints_chains != config.inlay_hints_chains;
                *current = config;
                moved
            };
            // E227 (Q4): `vilan.inlayHints.abbreviate` switches the hints
            // already on screen at once. Both labels are in every landed
            // capture, so nothing re-analyzes — the client is only asked to
            // re-request.
            if abbreviate_moved {
                send_refreshes(&self.client, &[Refresh::InlayHints]).await;
            }
        }
    }

    async fn shutdown(&self) -> Result<()> {
        Ok(())
    }

    /// E174: `workspace/executeCommand`, the server's first. One command, and
    /// it exists so the session summary can be READ when the user wants it
    /// rather than when the 500-request tick comes round — see
    /// [`LOG_SESSION_SUMMARY`]. The extension's `Vilan: Show Language Server
    /// Status` sends it, so one palette entry now prints both tallies onto the
    /// one output channel: the client's, then the server's.
    ///
    /// Answers `null`: the payload is the LOG LINE, not a return value. Fenced
    /// and timed like every other handler — building the summary walks four
    /// maps and takes a memory reading, which is exactly the kind of work the
    /// trace exists to notice.
    async fn execute_command(
        &self,
        params: ExecuteCommandParams,
    ) -> Result<Option<serde_json::Value>> {
        let (level, text) = self.fenced(
            "execute_command",
            (MessageType::INFO, String::new()),
            || self.execute_command_log(&params.command),
        );
        if !text.is_empty() {
            self.client.log_message(level, text).await;
        }
        Ok(None)
    }

    async fn did_open(&self, params: DidOpenTextDocumentParams) {
        // Insert the document before the first `.await`, so a query that
        // arrives right after open still finds it — and so `land`'s "a missing
        // entry can only mean closed" stays true — then SCHEDULE the first
        // analysis the way an edit's is scheduled.
        //
        // E123: this used to call `Document::analyze` right here, on the async
        // handler. That call joins a 128 MiB analysis thread, so opening
        // kolt's `views.vl` parked a tokio worker for the whole 1.1 s first
        // analysis and every other request on that worker waited behind it
        // (`proposal/editor-latency.md` §1.6; the session trace's "slow
        // request: didOpen took 1112 ms"). The work is unchanged and the
        // stamping is E117's; only its thread is different — `spawn_blocking`,
        // like every other analysis in this file.
        let uri = params.text_document.uri;
        // The synchronous prefix fences (B40) and hands back the text to
        // analyze, or nothing when there is no analysis to schedule. A panicked
        // open publishes nothing — the map entry it failed to make is what
        // "open" means everywhere else.
        let opened = self.fenced("didOpen", None, || {
            // A manifest is not a vilan source file: it feeds completion and
            // nothing else. It is deliberately NOT registered as a document
            // overlay either — project resolution reads `vilan.toml` from disk, so
            // an unsaved manifest edit takes effect on save (which re-analyzes
            // every open document through `did_save`).
            if is_manifest(&uri) {
                self.manifests.insert(
                    uri.clone(),
                    ManifestDocument::new(params.text_document.text),
                );
                return None;
            }
            let path = uri.to_file_path().unwrap_or_default();
            // Register the buffer so OTHER documents' analyses load this one's
            // live content instead of the file on disk (backlog E6).
            vilan_core::analyzer::set_document_overlay(
                &path,
                Some(params.text_document.text.clone()),
            );
            // The overlay just changed what every analysis reads (E117). The
            // analysis scheduled below samples the counter AFTER this bump, so
            // it is stamped with the world it actually reads.
            self.revision.fetch_add(1, Ordering::SeqCst);
            // The ONLY place a document enters the map. Every later analysis lands
            // by merge onto what is here (`land`), which is what lets a result
            // arriving after `did_close` be dropped instead of resurrecting the
            // file: a missing entry can only mean "closed", never "not opened yet".
            // It holds the buffer and no analysis yet — the state the debounce
            // window has always had between an edit and the analysis that
            // answers it, and every query handler already reads it.
            self.documents.insert(
                uri.clone(),
                Document::unanalyzed(&params.text_document.text),
            );
            // M63: an open IS a focus — the editor opened this file because the
            // user is about to be in it — and it is registered before the
            // analysis below is scheduled, so the result is kept rather than
            // released the moment it lands.
            self.focus(&uri);
            // M26: register the open's generation, exactly as an edit registers
            // its own. E123 routed the open through the same SCHEDULING but it
            // registered nothing, so an edit arriving before the open's
            // analysis finished did not supersede it — the two ran to
            // completion side by side and E117's stamp decided which landed
            // last. Now the edit cancels the open, like any other supersession.
            Some((params.text_document.text, self.schedule.supersede(&uri)))
        });
        let Some((text, generation)) = opened else {
            return;
        };
        // Spawned, not awaited: `did_change` returns the instant it has
        // scheduled its analysis, and an open must too — the notification
        // handler is on the same runtime every request is served from.
        let context = self.analysis_context();
        tokio::spawn(async move {
            // M104: a file of a world another open document already holds is
            // served from that world — no analysis — when the world read every
            // open buffer as it stands, this one included.
            if serve_from_held_world(&context, &uri, &text).await {
                // E280: served is not swept. The held world is one platform's;
                // a module both platforms reach has FURTHER worlds (the node
                // entry's, when the browser entry's serves it), and none of
                // them was analyzed by an open that analyzed nothing. Open in
                // the other order, the analysis path below runs this sweep.
                if lacks_a_further_world(&context, &uri) {
                    reanalyze_dependents(
                        &context,
                        &uri,
                        None,
                        everything_but_missing_worlds(&context),
                    )
                    .await;
                }
                schedule_package_union(&context, &uri);
                send_refreshes(&context.client, refresh_plan(true)).await;
                return;
            }
            // The shared path: `spawn_blocking`, stamped with the world it
            // read, under the scheduler's cancellation token, landed only if it
            // is still the newest view of the live text (E117), then published.
            let world =
                analyze_world_and_publish(&context, uri.clone(), Some(text), generation).await;
            let landed = world.outcome.landed();
            // M104: a module both platforms reach needs its further world — the
            // node entry's, when the browser entry's serves it — analyzed too,
            // and the sweep is what finds a world that should exist and does
            // not. Nothing else is swept: an open changes no file's content.
            if world.landed.iter().any(|landed| {
                context
                    .documents
                    .get(landed)
                    .is_some_and(|document| !document.further_worlds().is_empty())
            }) {
                reanalyze_dependents(&context, &uri, None, world.answered()).await;
            }
            // E124: the open's analysis is what RESOLVED this file's package,
            // so the clock can only be started after it (before it, the
            // document carries no manifest directory to key on).
            schedule_package_union(&context, &uri);
            // The analyzed snapshot moved under whatever the client asked for
            // in the meantime — it opened the file and immediately asked for
            // tokens and hints over a document that had none. Ask it to ask
            // again (S5); this is what makes the empty first answer transient.
            send_refreshes(&context.client, refresh_plan(landed)).await;
        });
    }

    async fn did_change(&self, params: DidChangeTextDocumentParams) {
        // E242: the diagnostics this edit carried along, republished at once —
        // no analysis — so a squiggle stays on its code until the next one.
        let followed = self.fenced("did_change", None, || {
            if params.content_changes.is_empty() {
                return None;
            }
            let uri = params.text_document.uri;
            if is_manifest(&uri) {
                // Manifests fold the same ordered-events contract over their
                // own stored text; they keep no edit log (nothing maps).
                let mut text = self
                    .manifests
                    .get(&uri)
                    .map(|manifest| manifest.text.clone())
                    .unwrap_or_default();
                for change in &params.content_changes {
                    match change.range {
                        None => text = change.text.clone(),
                        Some(range) => {
                            let index = LineIndex::new(&text);
                            let start = index.offset(range.start);
                            let end = index.offset(range.end).max(start);
                            text.replace_range(start..end, &change.text);
                        }
                    }
                }
                // E124: a manifest edit can change the entry set itself, so
                // the package's union is withdrawn like any other change in it.
                self.withdraw_package_grays_for(&uri);
                self.manifests.insert(uri, ManifestDocument::new(text));
                return None;
            }
            // M63: typing in a file is the strongest focus signal there is.
            // Before the edit, so the analysis this change schedules lands on a
            // document the retention rule keeps.
            self.focus(&uri);
            // Apply the edits to the open document immediately — in order,
            // each against the text as already edited (the incremental-sync
            // contract) — so a completion request arriving before the
            // debounced re-analysis still sees the just-typed character.
            // A document the protocol never opened has no base to splice
            // into; ranged events for it are dropped by the same guard.
            let mut follows_diagnostics = false;
            let text = {
                let mut document = self.documents.get_mut(&uri)?;
                let mut publish_state = self
                    .publish_state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                for change in &params.content_changes {
                    let before = Arc::clone(&document.line_index);
                    document.apply_change(change.range, &change.text);
                    // E242: each published diagnostic on this file follows the
                    // edit — a whole-text replacement has no image to follow.
                    if let Some(range) = change.range {
                        let start = before.offset(range.start);
                        let end = before.offset(range.end).max(start);
                        let edit = document::EditDelta {
                            start,
                            old_len: end - start,
                            new_len: change.text.len(),
                        };
                        follows_diagnostics |=
                            publish_state.follow_edit(&uri, &before, edit, &document.line_index);
                    }
                }
                document.text.clone()
            };
            // The overlay updates immediately (pre-debounce), so any analysis
            // that runs meanwhile — a dependent's, this one's — sees the edit.
            if let Ok(path) = uri.to_file_path() {
                vilan_core::analyzer::set_document_overlay(&path, Some(text.clone()));
                // M110 S1: this document is the one being typed into, so it is
                // the hot seed of the next analysis of its world.
                *self
                    .edited
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                    Some(vilan_core::util::canonical_path(&path));
            }
            // The world every analysis reads has moved (E117) — bump BEFORE the
            // debounced task samples it, so an analysis already in flight is
            // stamped with the world it actually read and this edit's own
            // analysis is stamped strictly higher.
            self.revision.fetch_add(1, Ordering::SeqCst);
            // E124: the package's top-level grays come off NOW, before the
            // debounce, before any analysis — the withdrawal is the half of the
            // staleness rule that must not wait for anything.
            self.withdraw_package_grays_for(&uri);
            // M104's hybrid: an edit stales every reference world (a lone
            // document's cross-file answers are rebuilt on the next request),
            // and a stale world is only memory.
            let stale: Vec<ReferenceWorld> = self
                .reference_worlds
                .iter()
                .map(|world| world.key().clone())
                .collect::<Vec<_>>()
                .into_iter()
                .filter_map(|entry| self.reference_worlds.remove(&entry).map(|(_, world)| world))
                .collect();
            drop_off_runtime(stale);
            self.on_change(uri.clone(), text);
            follows_diagnostics.then_some(uri)
        });
        if let Some(uri) = followed {
            // Planned UNDER the publish gate, from the state as it is then: an
            // analysis that landed meanwhile already replaced the groups, and
            // repainting those is right, where sending a list planned before
            // the gate could arrive after the fresh one and undo it.
            let _sending = self.publish_gate.lock().await;
            let (target, diagnostics) = self
                .publish_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .republish(&uri);
            self.client
                .publish_diagnostics(target, diagnostics, None)
                .await;
        }
    }

    async fn did_save(&self, params: DidSaveTextDocumentParams) {
        // A save changes what OTHER documents' analyses read from disk (module
        // loading is disk-backed), so re-analyze every open document.
        let saved = params.text_document.uri;
        // A save changes what a disk read answers, so it moves the world too
        // (E117) — a manifest save especially, which re-colors every open file.
        self.revision.fetch_add(1, Ordering::SeqCst);
        // E116: a saved `vilan.toml` is the coloring input itself — its target,
        // its entries, its `default-entry` all decide what every file under it
        // analyzes as — and it is in no program's `canonical_sources`, so the
        // dependency edge alone finds nothing to sweep. Its own directory
        // stands for the packages beneath it.
        let saved_manifest_directory = is_manifest(&saved)
            .then(|| saved.to_file_path().ok())
            .flatten()
            .and_then(|path| path.parent().map(vilan_core::util::canonical_path));
        let reach_before = package_reach(&self.documents, &saved);
        // `.map` consumes the map guard inside the closure, so nothing is held
        // across the awaits below (which take the same key for writing).
        let context = self.analysis_context();
        let mut landed = false;
        let mut already = Answered::default();
        if self.documents.contains_key(&saved) {
            // A save is a supersession like any other: whatever analysis of
            // this document's world is in flight read the pre-save world.
            let key = analysis_key(&self.documents, &saved);
            let generation = self.schedule.supersede(&key);
            let text = key_text(&self.documents, &key);
            let world = analyze_world_and_publish(&context, key, text, generation).await;
            already = world.answered();
            let outcome = world.outcome;
            if outcome == AnalysisOutcome::Cancelled {
                // An edit landed on top of the save and stopped its analysis;
                // that edit's own pause sweeps the dependents. (A manifest save
                // reaches neither this branch nor this `if` — it has no open
                // document of its own — and still sweeps below, which is the
                // whole point of its directory standing in for the edge.)
                return;
            }
            landed = outcome.landed();
        }
        let recolored = saved_manifest_directory
            .or_else(|| recolored_package(reach_before, package_reach(&self.documents, &saved)));
        landed |= reanalyze_dependents(&context, &saved, recolored.as_deref(), already).await;
        // Same sweep rule as a typing pause (S5).
        send_refreshes(&self.client, refresh_plan(landed)).await;
        // E124: a save is the clock's other trigger, and the cleanest one — the
        // package's content on disk is now what the union will read, and the
        // editor is by definition at rest.
        schedule_package_union(&context, &saved);
    }

    /// E127: files that change on DISK, outside every open buffer.
    ///
    /// The VS Code client registers `synchronize.fileEvents` and has been
    /// sending `workspace/didChangeWatchedFiles` all along; the server
    /// registered no handler, so `tower-lsp`'s default discarded them. A
    /// package file created, deleted or renamed by something that is not the
    /// editor — a generator, a `git checkout`, a `mv` in a terminal — was
    /// therefore invisible until something else happened to re-analyze,
    /// because the module listing behind the `pkg::` import steer and the
    /// library contract are read from DISK inside the analyzer
    /// (`modules_in_root`) and are only ever as fresh as the analysis that read
    /// them. The listing is captured per analysis rather than cached
    /// process-globally (M25), which is what keeps this a staleness of TIMING
    /// rather than of content: nothing here has to be invalidated, something
    /// has to be re-run.
    ///
    /// So this does for a file with no buffer exactly what a save does for one
    /// that has: drop the by-path caches for it, move the world revision (E117
    /// — a disk read answers differently now), and sweep the open documents the
    /// change can reach. The sweep is wider than the dependency edge on
    /// purpose, for the same reason a manifest save's is: a file that did not
    /// exist a moment ago is in no program's `canonical_sources`, so the edge
    /// finds nothing to sweep, and a CREATED file is the case this item is
    /// about.
    ///
    /// An event on a file the editor has OPEN is ignored: the buffer is the
    /// truth there (the analyzer reads it through the overlay), `did_change`
    /// and `did_save` already own that path, and acting on the disk copy would
    /// schedule an analysis against text the user has typed past.
    async fn did_change_watched_files(&self, params: DidChangeWatchedFilesParams) {
        // A rename arrives as a delete plus a create, and a save-by-tool can
        // arrive as several events for one path; each path is worth one sweep.
        let mut changed: Vec<Url> = params
            .changes
            .into_iter()
            .map(|event| event.uri)
            .filter(|uri| is_manifest(uri) || is_vilan_source(uri))
            .filter(|uri| !self.documents.contains_key(uri) && !self.manifests.contains_key(uri))
            .collect();
        changed.sort();
        changed.dedup();
        if changed.is_empty() {
            return;
        }
        // The world moved: every disk read the analyzer does may answer
        // differently now (E117's ordering stamp).
        self.revision.fetch_add(1, Ordering::SeqCst);
        let context = self.analysis_context();
        let mut landed = false;
        for uri in changed {
            if let Ok(path) = uri.to_file_path() {
                // The line-index cache is stamped by length and mtime, so it
                // heals itself for a rewrite — but a DELETED file leaves an
                // entry with nothing left to disagree with its stamp. Dropping
                // it is correct for every event kind and costs one map probe.
                self.line_indices.remove(&path);
            }
            let root = self.watched_sweep_root(&uri);
            landed |=
                reanalyze_dependents(&context, &uri, root.as_deref(), Answered::default()).await;
        }
        // Same sweep rule as a typing pause and a save (S5).
        send_refreshes(&self.client, refresh_plan(landed)).await;
    }

    async fn did_close(&self, params: DidCloseTextDocumentParams) {
        let uri = params.text_document.uri;
        // A closed manifest publishes nothing and clears nothing: the
        // diagnostic ON it belongs to the packages that read it, which are
        // still open (see `document::ManifestProblem`). Falling through would
        // reach the unconditional clear below and wipe a live diagnostic.
        if is_manifest(&uri) {
            self.manifests.remove(&uri);
            return;
        }
        // Disk truth returns for other documents' analyses.
        if let Ok(path) = uri.to_file_path() {
            vilan_core::analyzer::set_document_overlay(&path, None);
        }
        // Dropping the overlay changes what every other analysis reads (E117).
        self.revision.fetch_add(1, Ordering::SeqCst);
        let closed = self.documents.remove(&uri).map(|(_, document)| document);
        // M104's hybrid: the world this document belonged to — the one it was
        // served from, or its own when it was that world's entry.
        let closed_world: Option<PathBuf> = closed.as_ref().and_then(|document| {
            document.world_root().map(Path::to_path_buf).or_else(|| {
                uri.to_file_path()
                    .ok()
                    .map(vilan_core::util::canonical_path)
            })
        });
        self.semantic_token_cache.remove(&uri);
        // E197: and the formatting-decline record, so re-opening the file hears
        // its decline once more rather than inheriting a silence from a session
        // the user has forgotten.
        self.formatting_declines.remove(&uri);
        // M63: give the retained slot back. A closed document holds nothing,
        // and leaving its URI in the focus list would spend one of the two
        // slots on a file that is gone — the next document to be focused would
        // evict a live one instead of it.
        let retained = {
            let mut focus = self
                .focus
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            focus.retain(|held| held != &uri);
            focus.clone()
        };
        // M67: and the base cache's exemption goes with it. A closed
        // document's world must become evictable in the same breath its slot
        // is given back, or a session of opening and closing files would pin a
        // world per file it ever focused — the one growth the budget exists to
        // stop.
        declare_live_entries(&retained, &self.documents);
        // Drop the edit generation so any in-flight debounced analysis bails,
        // and CANCEL whatever is already past its pause (M26): a closed
        // document's analysis is dropped by `land` in any case, so finishing it
        // is a whole program's work for a result with nowhere to go.
        self.schedule.close(&uri);
        // Clear this document's diagnostics AND the ones it published onto
        // other files — each target republishes as the remaining owners'
        // merged view (empty where this was the only contributor). Under the
        // same plan-with-send gate every other publish takes (E117), so a
        // concurrent analysis's sends cannot land in the middle of the clear.
        //
        // M104: an ENTRY that closes while documents its world serves are still
        // open keeps its world — its analysis moves to the kept worlds, still
        // published under this URI, minus the paint nobody is looking at.
        let entry_path = uri
            .to_file_path()
            .ok()
            .map(vilan_core::util::canonical_path);
        let keeps_world = entry_path
            .as_ref()
            .is_some_and(|path| live_worlds(&self.documents).contains(path));
        let _sending = self.publish_gate.lock().await;
        let actions = match (keeps_world, closed, entry_path) {
            (true, Some(document), Some(entry_path)) => {
                let actions = self
                    .publish_state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .plan_publish_unpainted(&uri, &document);
                self.worlds.insert(
                    entry_path,
                    WorldEntry {
                        owner: uri.clone(),
                        document,
                    },
                );
                actions
            }
            (_, _, entry_path) => {
                // The entry's world goes with it: no handle on its program may
                // outlive the last document that reads it (M63).
                if let Some(entry_path) = entry_path {
                    self.entry_legs.remove(&entry_path);
                }
                self.publish_state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .plan_close(&uri)
            }
        };
        for (target, group) in actions {
            self.client.publish_diagnostics(target, group, None).await;
        }
        // A document that never analyzed (open failed) still clears — unless
        // a world that stays alive goes on reporting this file (M104: the
        // module closed, the entry's world did not).
        let still_reported = self
            .publish_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .has_contributions(&uri);
        if !still_reported {
            self.client.publish_diagnostics(uri, Vec::new(), None).await;
        }
        drop(_sending);
        // M104's hybrid: a world left with ONE open document no longer serves
        // it — that document goes back to its own analysis (the world it then
        // stops reading retires when that analysis lands).
        if let Some(world) = closed_world {
            let left: Vec<Url> = self
                .documents
                .iter()
                .filter(|document| document.world_root() == Some(world.as_path()))
                .map(|document| document.key().clone())
                .collect();
            let entry_open = open_document_uri(&self.documents, &world).is_some();
            if left.len() + usize::from(entry_open) < 2 {
                let context = self.analysis_context();
                for lone in left {
                    let generation = self.schedule.supersede(&lone);
                    let text = key_text(&self.documents, &lone);
                    let context = context.clone();
                    tokio::spawn(async move {
                        let landed = analyze_and_publish(&context, lone, text, generation)
                            .await
                            .landed();
                        send_refreshes(&context.client, refresh_plan(landed)).await;
                    });
                }
            }
        }
        // M104: and a world no open document is served from any more retires.
        retire_dead_worlds(&self.analysis_context()).await;
        evict_reference_worlds(&self.documents, &self.reference_worlds);
        // M64: the close above dropped this document's whole analysis — its
        // program, its entry text and tree, its editor tables — and glibc does
        // not hand that back to the OS on its own: closing kolt's eighteen
        // files returned 418 MB to the allocator's free list and 62 MB to the
        // system, so resident size ratcheted up across a session of opening and
        // closing files and never came down. This is the ask. Linux/glibc only,
        // a no-op everywhere else, and it is here rather than on a timer
        // because a close is exactly the moment there is something to give.
        memory::trim();
    }

    async fn inlay_hint(&self, params: InlayHintParams) -> Result<Option<Vec<InlayHint>>> {
        self.fenced("inlay_hint", Ok(None), || {
            // `vilan.inlayHints.enabled` gates the provider server-side.
            if !self
                .config
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .inlay_hints_enabled
            {
                return Ok(None);
            }
            let (abbreviate, chains) = {
                let config = self
                    .config
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                (config.inlay_hints_abbreviate, config.inlay_hints_chains)
            };
            let uri = params.text_document.uri;
            let Some(document) = self.documents.get(&uri) else {
                return Ok(None);
            };
            let range = params.range;
            let hints = keystroke::chain_hints(
                document
                    // E232 (door 2): the landed hints, each following the edits
                    // since its analysis — the edited line's included, so the line
                    // no longer jumps the moment typing starts (E121 withheld them
                    // there). The offsets are already live-space, so one index
                    // answers both the hint's position and the viewport compare.
                    //
                    // E227: a `[hint]`ed type shows by the trait it is used as
                    // (`: ~Source<i32>`), with the full type as its tooltip. The
                    // abbreviated hint carries no `text_edits`, ever: an editor that
                    // inserts a hint on double-click must never write `~Source<..>`
                    // into a file — it does not lex.
                    .keystroke_hints_served(self.schedule.dependency_moved(&uri), abbreviate),
                // E302: `"changes"` keeps a chain's stage only where its type moves.
                chains,
            )
            .into_iter()
            .filter_map(|hint| {
                let position = document.line_index.position(hint.offset);
                let visible = position >= range.start && position <= range.end;
                // E301: the tooltip and the type name's target are
                // resolved when the hint is hovered (`inlayHint/resolve`),
                // off this keystroke path; what the resolve needs rides in
                // `data`.
                let data = serde_json::json!({
                    "uri": uri.as_str(),
                    "line": position.line,
                    "character": position.character,
                    "label": hint.label,
                    "full": hint.full,
                });
                visible.then_some(InlayHint {
                    position,
                    label: inlay_hint_label(&hint.label, hint.full.is_some()),
                    kind: Some(InlayHintKind::TYPE),
                    text_edits: None,
                    // E227: an abbreviation's full type, until resolved.
                    tooltip: hint.full.map(|full| {
                        // `: T` for a binding, ` as T` for a stage (E278).
                        let full = full.trim_start_matches(": ").trim_start_matches(" as ");
                        InlayHintTooltip::String(full.to_string())
                    }),
                    padding_left: Some(false),
                    padding_right: Some(false),
                    data: Some(data),
                })
            })
            .collect::<Vec<_>>();
            Ok(Some(hints))
        })
    }

    /// E301: a hovered inlay hint's tooltip — what the binding's NAME would
    /// hover, as markdown with a fenced block — and its type name's
    /// definition, from the document's landed analysis.
    async fn inlay_hint_resolve(&self, mut hint: InlayHint) -> Result<InlayHint> {
        let unresolved = hint.clone();
        self.fenced("inlay_hint_resolve", Ok(unresolved), || {
            let Some(data) = hint.data.as_ref() else {
                return Ok(hint);
            };
            let field = |name: &str| data.get(name);
            let (Some(uri), Some(line), Some(character), Some(label)) = (
                field("uri")
                    .and_then(|value| value.as_str())
                    .and_then(|uri| Url::parse(uri).ok()),
                field("line").and_then(serde_json::Value::as_u64),
                field("character").and_then(serde_json::Value::as_u64),
                field("label").and_then(|value| value.as_str()),
            ) else {
                return Ok(hint);
            };
            let full = field("full").and_then(|value| value.as_str());
            let Some(document) = self.documents.get(&uri) else {
                return Ok(hint);
            };
            let position = Position::new(line as u32, character as u32);
            let Some(offset) = document.request_offset(position) else {
                return Ok(hint);
            };
            let (markdown, target) = document.inlay_hint_detail(offset, label, full);
            let tooltip = InlayHintTooltip::MarkupContent(MarkupContent {
                kind: MarkupKind::Markdown,
                value: markdown,
            });
            let location =
                target.and_then(|(source, span)| self.location_for(&document, &uri, source, span));
            if let InlayHintLabel::LabelParts(parts) = &mut hint.label {
                for part in parts.iter_mut() {
                    part.tooltip = Some(InlayHintLabelPartTooltip::MarkupContent(MarkupContent {
                        kind: MarkupKind::Markdown,
                        value: match &tooltip {
                            InlayHintTooltip::MarkupContent(content) => content.value.clone(),
                            InlayHintTooltip::String(text) => text.clone(),
                        },
                    }));
                }
                if let Some(head) = parts.get_mut(1) {
                    head.location = location;
                }
            }
            hint.tooltip = Some(tooltip);
            Ok(hint)
        })
    }

    async fn semantic_tokens_full(
        &self,
        params: SemanticTokensParams,
    ) -> Result<Option<SemanticTokensResult>> {
        self.fenced("semantic_tokens_full", Ok(None), || {
            // `vilan.semanticTokens.enabled` gates the provider server-side; when off,
            // the editor falls back to its TextMate grammar.
            if !self
                .config
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .semantic_tokens_enabled
            {
                return Ok(None);
            }
            let uri = params.text_document.uri;
            let Some(document) = self.documents.get(&uri) else {
                return Ok(None);
            };
            // E121's keystroke path: the LANDED stream re-mapped through the
            // two-sided anchor plus the edit window painted from syntax, in
            // LIVE coordinates — so the encode goes through the LIVE index, not
            // the analyzed one. That index switch IS the change: an answer that
            // describes the buffer on screen has to be positioned against it.
            let data = encode_semantic_tokens(
                &document.keystroke_tokens(self.schedule.dependency_moved(&uri)),
                &document.line_index,
            );
            drop(document);
            let id = fresh_result_id();
            self.semantic_token_cache
                .insert(uri, (id.clone(), data.clone()));
            Ok(Some(SemanticTokensResult::Tokens(SemanticTokens {
                result_id: Some(id),
                data,
            })))
        })
    }

    async fn semantic_tokens_full_delta(
        &self,
        params: SemanticTokensDeltaParams,
    ) -> Result<Option<SemanticTokensFullDeltaResult>> {
        self.fenced("semantic_tokens_full_delta", Ok(None), || {
            if !self
                .config
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .semantic_tokens_enabled
            {
                return Ok(None);
            }
            let uri = params.text_document.uri;
            let Some(document) = self.documents.get(&uri) else {
                return Ok(None);
            };
            // The same stream `semantic_tokens_full` answers with (E121), or
            // the delta chain would compare two different pictures.
            let data = encode_semantic_tokens(
                &document.keystroke_tokens(self.schedule.dependency_moved(&uri)),
                &document.line_index,
            );
            drop(document);
            let id = fresh_result_id();
            // Swap the baseline for the new stream in one motion; the OLD
            // entry decides whether a delta is even possible.
            let previous = self
                .semantic_token_cache
                .insert(uri, (id.clone(), data.clone()));
            match previous {
                // The client's baseline is the one we remember: answer the
                // difference — zero edits when nothing moved.
                Some((previous_id, previous_data)) if previous_id == params.previous_result_id => {
                    Ok(Some(SemanticTokensFullDeltaResult::TokensDelta(
                        SemanticTokensDelta {
                            result_id: Some(id),
                            edits: token_delta(&previous_data, &data),
                        },
                    )))
                }
                // An unknown baseline (restart, eviction, a response the
                // client never saw): a full stream re-synchronizes.
                _ => Ok(Some(SemanticTokensFullDeltaResult::Tokens(
                    SemanticTokens {
                        result_id: Some(id),
                        data,
                    },
                ))),
            }
        })
    }

    async fn semantic_tokens_range(
        &self,
        params: SemanticTokensRangeParams,
    ) -> Result<Option<SemanticTokensRangeResult>> {
        self.fenced("semantic_tokens_range", Ok(None), || {
            if !self
                .config
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .semantic_tokens_enabled
            {
                return Ok(None);
            }
            let uri = params.text_document.uri;
            let Some(document) = self.documents.get(&uri) else {
                return Ok(None);
            };
            // SLICE the captured stream to the requested lines, then encode:
            // the first kept token's delta is from the document start, which is
            // exactly the encoding a range response specifies. Line granularity
            // is what editors ask with (a viewport), and a token never spans
            // lines (the encoder drops any that would).
            //
            // E122: this used to compute the WHOLE file's stream and filter it
            // — a whole-file walk of the program, plus a raw re-parse, plus one
            // line lookup per token in the file — so twenty visible lines cost
            // what the whole file cost (12.2 ms on kolt's `views.vl`,
            // `proposal/editor-latency.md` §1.6). E121 moved `full` and the
            // delta onto the captured stream but left THIS request on the walk,
            // and the gate below measured it at 0.851× the whole file for a
            // twenty-line window. The slice reads E121's own capture
            // (`LandedSnapshot::tokens`) through the line index built beside it
            // when the analysis landed — one capture, not a second memo of the
            // same tokens.
            //
            // E125: LIVE coordinates, through the same two-sided anchor `full`
            // answers through — because it is answering the same picture, and
            // a viewport that disagreed with the full stream about where a
            // token is is exactly the drift the keystroke path exists to
            // remove. Slicing the capture in the ANALYZED snapshot's
            // coordinates, which is what this did, left every token below an
            // unlanded edit at the line it occupied before the edit until the
            // next analysis landed — on the request an editor sends most.
            let tokens = document.keystroke_tokens_in_lines(
                params.range.start.line,
                params.range.end.line,
                false,
            );
            let data = encode_semantic_tokens(&tokens, &document.line_index);
            Ok(Some(SemanticTokensRangeResult::Tokens(SemanticTokens {
                result_id: None,
                data,
            })))
        })
    }

    /// E202 (R9): the `>` that closes a `<` the author opened in TYPE position.
    ///
    /// LIVE coordinates, in and out, for `linked_editing_range`'s reason: the
    /// client sends the position it has just typed into and applies the edit to
    /// the buffer it has now, so naming a position in the ANALYZED snapshot
    /// would insert into whatever code had moved into those offsets during the
    /// debounce. The decision itself reads the retained program (which names
    /// are types), and that is a question about the last landing rather than
    /// about the current keystroke.
    async fn on_type_formatting(
        &self,
        params: DocumentOnTypeFormattingParams,
    ) -> Result<Option<Vec<TextEdit>>> {
        self.fenced("onTypeFormatting", Ok(None), || {
            // E222: a client that pairs `<` itself has said so, and a second
            // `>` from here would be exactly the character it swallows once.
            if params.ch == "<"
                && self
                    .config
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .client_closes_generics
            {
                return Ok(None);
            }
            let uri = params.text_document_position.text_document.uri;
            let position = params.text_document_position.position;
            let Some(document) = self.documents.get(&uri) else {
                return Ok(None);
            };
            let offset = document.line_index.offset(position);
            let edits: Vec<TextEdit> = document
                .on_type_edits(offset, &params.ch)
                .into_iter()
                .map(|(span, new_text)| TextEdit {
                    range: document.line_index.range(&span),
                    new_text,
                })
                .collect();
            Ok((!edits.is_empty()).then_some(edits))
        })
    }

    async fn linked_editing_range(
        &self,
        params: LinkedEditingRangeParams,
    ) -> Result<Option<LinkedEditingRanges>> {
        self.fenced("linkedEditingRange", Ok(None), || {
            let uri = params.text_document_position_params.text_document.uri;
            let position = params.text_document_position_params.position;
            let Some(document) = self.documents.get(&uri) else {
                return Ok(None);
            };
            // LIVE coordinates, in and out (E132). `linked_tag_ranges` is a
            // raw parse of the live buffer — no program data touches this
            // answer — and the ranges it returns are handed straight back to
            // the client as the pair it MIRRORS KEYSTROKES BETWEEN. Converting
            // through the analyzed index (which is what this did, on the
            // "program-space lookup, like hover" reading) named the tag's
            // position in a text the user had already typed past: during the
            // debounce the client happily mirrored into whatever live code had
            // moved into those offsets. Hover's convention does not transfer,
            // because hover only shows.
            let offset = document.line_index.offset(position);
            Ok(document
                .linked_tag_ranges(offset)
                .map(|(open, close)| LinkedEditingRanges {
                    ranges: vec![
                        document.line_index.range(&open),
                        document.line_index.range(&close),
                    ],
                    word_pattern: None,
                }))
        })
    }

    async fn hover(&self, params: HoverParams) -> Result<Option<Hover>> {
        self.fenced("hover", Ok(None), || {
            let uri = params.text_document_position_params.text_document.uri;
            let position = params.text_document_position_params.position;
            // M63: hover is a caret request and needs the program — focus this
            // document, which re-analyzes it if it had been released.
            self.focus(&uri);
            let Some(document) = self.documents.get(&uri) else {
                return Ok(None);
            };
            // Program-space lookup: the live position carried back through
            // the edits since the analysis, so it names the character the
            // analysis saw under the caret (S1, E279). Inside text typed since,
            // the analysis saw nothing to hover.
            let Some(offset) = document.request_offset(position) else {
                return Ok(None);
            };
            // F27 R3: inside a twin this leg fenced out, the leg that admits
            // it answers.
            Ok(document.answering(offset).hover(offset).map(|label| Hover {
                contents: HoverContents::Scalar(MarkedString::String(label)),
                range: None,
            }))
        })
    }

    async fn completion(&self, params: CompletionParams) -> Result<Option<CompletionResponse>> {
        self.fenced("completion", Ok(None), || {
            let uri = params.text_document_position.text_document.uri;
            let position = params.text_document_position.position;
            if is_manifest(&uri) {
                let Some(manifest) = self.manifests.get(&uri) else {
                    return Ok(None);
                };
                let offset = manifest.line_index.offset(position);
                let items = manifest_completion::completions(&manifest.text, offset)
                    .into_iter()
                    .map(|item| to_manifest_item(item, &manifest.line_index))
                    .collect();
                return Ok(Some(CompletionResponse::Array(items)));
            }
            // M63: a caret request, and one the program answers — focus it.
            self.focus(&uri);
            let Some(document) = self.documents.get(&uri) else {
                return Ok(None);
            };
            // Deliberately the LIVE index, unlike every sibling handler below:
            // completion's trigger scan (`.`/`?.`/`::`, the partial identifier)
            // reads the buffer the user is mid-keystroke in. `Document::completion`
            // converts to the ANALYZED offset internally wherever it touches
            // `program` data (scope/entity lookups) — see its doc comment (E52).
            let offset = document.line_index.offset(position);
            let mode = self
                .config
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .completion_function_call;
            let snippet_support = self.snippet_support.load(Ordering::Relaxed);
            // E121 §2.1.4. The keystroke path's index answers FIRST, because it
            // is the only source that knows what the live buffer declares: a
            // `fun` typed one keystroke ago is in the index and cannot be in
            // the landed analysis. The landed engine's candidates then fill in
            // everything resolution alone can supply — members, keywords,
            // snippets, auto-imports — and a label the index already offered is
            // dropped rather than repeated. Retiring the engine's own
            // whole-program sweeps behind the index (`auto_import_completions`,
            // `modules_in_root`'s per-request `read_dir`) is the next tranche;
            // this is the seam it happens at.
            // F27 R3: inside a twin this leg fenced out, the leg that admits
            // it completes — its live text follows this document's.
            let answering = match document.request_offset(position) {
                Some(analyzed) => document.answering(analyzed),
                None => &document,
            };
            let items = answering
                .keystroke_completion(offset, self.schedule.dependency_moved(&uri))
                .into_iter()
                .map(|completion| {
                    to_completion_item(completion, mode, snippet_support, &document.line_index)
                })
                .collect();
            Ok(Some(CompletionResponse::Array(items)))
        })
    }

    async fn goto_definition(
        &self,
        params: GotoDefinitionParams,
    ) -> Result<Option<GotoDefinitionResponse>> {
        self.fenced("goto_definition", Ok(None), || {
            let uri = params.text_document_position_params.text_document.uri;
            let position = params.text_document_position_params.position;
            // M63: a caret request, and one the program answers — focus it.
            self.focus(&uri);
            let Some(document) = self.documents.get(&uri) else {
                return Ok(None);
            };
            let Some(offset) = document.request_offset(position) else {
                return Ok(None);
            };
            // F27 R3 (§8.4 item 4): every leg's answer, the answering leg's
            // first — a call to a twin names the twin each platform compiles.
            // One location (every file without twins) stays a scalar.
            let mut locations: Vec<Location> = document
                .definitions(offset)
                .into_iter()
                .filter_map(|(analysis, source, span)| {
                    self.location_for(analysis, &uri, source, span)
                })
                .collect();
            Ok(match locations.len() {
                0 => None,
                1 => locations.pop().map(GotoDefinitionResponse::Scalar),
                _ => Some(GotoDefinitionResponse::Array(locations)),
            })
        })
    }

    async fn references(&self, params: ReferenceParams) -> Result<Option<Vec<Location>>> {
        // M104's hybrid: a lone document reads its entry's world too.
        let world = self
            .reference_world(&params.text_document_position.text_document.uri)
            .await;
        self.fenced("references", Ok(None), || {
            let uri = params.text_document_position.text_document.uri;
            let position = params.text_document_position.position;
            // M63: a caret request, and one the program answers — focus it.
            self.focus(&uri);
            // Every open document at once (kolt.local 034): the union below
            // re-resolves the definition in each neighbor's program, which is
            // what lets a query IN the defining file see the files that import
            // it. One iteration pass collects every guard up front —
            // re-entering the map while holding any of them could deadlock a
            // shard against a concurrent writer.
            let open: Vec<_> = self.documents.iter().collect();
            let Some(origin) = open.iter().find(|entry| *entry.key() == uri) else {
                return Ok(None);
            };
            let Some(offset) = origin.value().request_offset(position) else {
                return Ok(None);
            };
            let entry_world = world
                .as_ref()
                .and_then(|entry| self.reference_worlds.get(entry));
            let neighbors = open
                .iter()
                .filter(|entry| *entry.key() != uri)
                .map(|entry| entry.value())
                .chain(entry_world.as_ref().map(|world| &world.document));
            let trails = edit_trails(&open);
            let locations = origin
                .value()
                .references_across(offset, neighbors)
                .into_iter()
                .filter_map(|(path, span)| self.location_for_path(&open, &trails, &path, span))
                .collect();
            Ok(Some(locations))
        })
    }

    async fn rename(&self, params: RenameParams) -> Result<Option<WorkspaceEdit>> {
        // M104's hybrid: a lone document renames across its entry's world.
        let world = self
            .reference_world(&params.text_document_position.text_document.uri)
            .await;
        self.fenced("rename", Err(handler_panicked()), || {
            let uri = params.text_document_position.text_document.uri;
            let position = params.text_document_position.position;
            let new_name = params.new_name;
            // M63: a caret request, and one the program answers — focus it.
            self.focus(&uri);
            // The same one-pass guard collection the references handler uses
            // (kolt.local 034): rename reads the same cross-document union, so
            // a rename issued at a definition rewrites the files that import it.
            let open: Vec<_> = self.documents.iter().collect();
            let Some(origin) = open.iter().find(|entry| *entry.key() == uri) else {
                return Ok(None);
            };
            let document = origin.value();
            // S3: a rename is edits computed from program data. Applying them to a
            // buffer that has moved on corrupts it, so refuse while the snapshots
            // diverge instead of guessing. At human timescales this is invisible —
            // a rename happens at rest, after the debounce has landed. (A STALE
            // NEIGHBOR refuses inside `rename_edits_across`, for the same reason.)
            if document.is_stale() {
                return Err(still_analyzing());
            }
            let offset = document.analyzed_offset(position);
            // Rename is a thin layer over the reference index: the same spans
            // find-references answers with, checked for the extra things a rename
            // needs (a spellable name, files this project may edit, nothing known
            // to be missing) and refused with a reason when any fails.
            let entry_world = world
                .as_ref()
                .and_then(|entry| self.reference_worlds.get(entry));
            let neighbors = open
                .iter()
                .filter(|entry| *entry.key() != uri)
                .map(|entry| entry.value())
                .chain(entry_world.as_ref().map(|world| &world.document));
            let edits = match document.rename_edits_across(offset, &new_name, neighbors) {
                Ok(edits) => edits,
                Err(crate::document::RenameRefusal::NotAnIdentifier) => return Ok(None),
                Err(refusal) => return Err(rename_refused(&refusal)),
            };
            let mut changes: HashMap<Url, Vec<TextEdit>> = HashMap::new();
            // Each edit carries its OWN text (E143). It is `new_name` for every
            // site that is a plain identifier — which is all of them but one —
            // and the struct-init shorthand's expansion (`A { new = x }`) where
            // the one identifier had to become two.
            let trails = edit_trails(&open);
            for (path, span, new_text) in edits {
                // An occurrence that cannot be turned into a location would be a
                // reference this rename silently skips — the partial edit set the
                // rule forbids — so refuse rather than drop it.
                let Some(location) = self.location_for_path(&open, &trails, &path, span) else {
                    return Err(rename_refused(
                        &crate::document::RenameRefusal::Incomplete {
                            what: "this symbol".to_string(),
                            missing: 1,
                        },
                    ));
                };
                changes.entry(location.uri).or_default().push(TextEdit {
                    range: location.range,
                    new_text,
                });
            }
            Ok(Some(WorkspaceEdit {
                changes: Some(changes),
                ..Default::default()
            }))
        })
    }

    /// Whether the cursor is on something renameable, and the range the editor
    /// should pre-fill. Answering this lets the client refuse *before* the user
    /// types a new name, instead of after.
    async fn prepare_rename(
        &self,
        params: TextDocumentPositionParams,
    ) -> Result<Option<PrepareRenameResponse>> {
        let world = self.reference_world(&params.text_document.uri).await;
        self.fenced("prepare_rename", Ok(None), || {
            let uri = params.text_document.uri;
            // M63: a caret request, and one the program answers — focus it.
            self.focus(&uri);
            let open: Vec<_> = self.documents.iter().collect();
            let Some(origin) = open.iter().find(|entry| *entry.key() == uri) else {
                return Ok(None);
            };
            let document = origin.value();
            if document.is_stale() {
                return Err(still_analyzing());
            }
            let offset = document.analyzed_offset(params.position);
            // `rename_edits_across` with a name known to be valid: the answer
            // is whether a rename COULD proceed, decided by exactly the checks
            // the rename itself will run — neighbors included — so the two
            // cannot disagree.
            let entry_world = world
                .as_ref()
                .and_then(|entry| self.reference_worlds.get(entry));
            let neighbors = open
                .iter()
                .filter(|entry| *entry.key() != uri)
                .map(|entry| entry.value())
                .chain(entry_world.as_ref().map(|world| &world.document));
            match document.rename_edits_across(offset, "placeholder", neighbors) {
                Ok(_) => {}
                Err(crate::document::RenameRefusal::NotAnIdentifier) => return Ok(None),
                Err(refusal) => return Err(rename_refused(&refusal)),
            }
            let Some(occurrence) = document
                .reference_index()
                .at(document.focus(), offset)
                .map(|occurrence| occurrence.span)
            else {
                return Ok(None);
            };
            Ok(Some(PrepareRenameResponse::Range(
                document.analyzed_range(&occurrence),
            )))
        })
    }

    async fn document_symbol(
        &self,
        params: DocumentSymbolParams,
    ) -> Result<Option<DocumentSymbolResponse>> {
        self.fenced("document_symbol", Ok(None), || {
            let uri = params.text_document.uri;
            let Some(document) = self.documents.get(&uri) else {
                return Ok(None);
            };
            // E279: the outline's spans are the analysis's; each follows the
            // edits since onto the buffer on screen, and one whose code an
            // edit took away is left out until the analysis lands.
            let trail = document.edit_trail();
            let symbols = document
                .document_symbols()
                .into_iter()
                .filter_map(|symbol| to_lsp_symbol(symbol, &document, &trail))
                .collect::<Vec<_>>();
            Ok(Some(DocumentSymbolResponse::Nested(symbols)))
        })
    }

    /// E197: `reprint`, not `format`. A decline is a `window/showMessage`
    /// (once per file per cause, [`formatting_decline_notice`]) instead of the
    /// silent no-edit that read as success — the answer to the REQUEST is
    /// unchanged, since there is genuinely nothing to edit.
    ///
    /// The toast is sent after `fenced` returns rather than from inside it: the
    /// fence's closure is synchronous (that is what makes it a `catch_unwind`
    /// seam), so the notice travels out beside the answer and is awaited here.
    async fn formatting(&self, params: DocumentFormattingParams) -> Result<Option<Vec<TextEdit>>> {
        let (answer, notice) = self.fenced("formatting", (Err(handler_panicked()), None), || {
            let uri = params.text_document.uri.clone();
            let path = uri.to_file_path().ok();
            if let Some(path) = path.as_deref()
                && formatting_declined(path)
            {
                // Not a printer gap: a product under a declared `generated`
                // root is deliberately not formatted, and saying so on every
                // save would toast a file the developer only opened to read.
                return (Ok(None), None);
            }
            let Some(document) = self.documents.get(&uri) else {
                return (Ok(None), None);
            };
            let source = document.line_index.text();
            // E216: the package's own `[fmt]` knobs, from the same climb
            // `vilan fmt` walks (E205) — without this, format-on-save was the
            // one formatter in the toolchain that did not honour the key, so
            // an opted-in package's comments wrapped from the command line and
            // not from the editor. A buffer with no file path (an untitled
            // document) keeps the defaults, which is what it had.
            let options = match path.as_deref() {
                Some(path) => {
                    // E215 + E216 met at the merge: one walk answers both
                    // `[fmt]` keys, so format-on-save fills at the package's
                    // own width and not only when it opted in.
                    let opinions = vilan_core::manifest::fmt_opinions_covering(path);
                    vilan_core::formatter::FormatOptions {
                        wrap_comments: opinions.wrap_comments.unwrap_or(false),
                        comment_width: opinions
                            .comment_width
                            .unwrap_or(vilan_core::formatter::DEFAULT_COMMENT_WIDTH),
                    }
                }
                None => vilan_core::formatter::FormatOptions::default(),
            };
            let formatted = match vilan_core::formatter::reprint_with(source, options) {
                Ok(formatted) => formatted,
                Err(decline) => {
                    let notice =
                        formatting_decline_notice(&self.formatting_declines, &uri, &decline);
                    return (Ok(None), notice);
                }
            };
            // A reprint that equals the source is an already-canonical file —
            // now distinguishable from a decline, which is the whole item. It
            // also clears the cause record, so a decline that comes BACK (the
            // construct re-typed) is heard again.
            self.formatting_declines.remove(&uri);
            if formatted == source {
                return (Ok(None), None);
            }
            // Replace the whole document in one edit, from the start to the end
            // position the line index reports for the final byte.
            let end = document.line_index.position(source.len());
            (
                Ok(Some(vec![TextEdit {
                    range: Range::new(Position::new(0, 0), end),
                    new_text: formatted,
                }])),
                None,
            )
        });
        if let Some(notice) = notice {
            self.client.show_message(MessageType::WARNING, notice).await;
        }
        answer
    }

    async fn code_action(&self, params: CodeActionParams) -> Result<Option<CodeActionResponse>> {
        self.fenced("code_action", Ok(None), || {
            let wants_organize = organize_imports_requested(&params.context.only);
            let wants_quickfix =
                action_kind_requested(&params.context.only, &CodeActionKind::QUICKFIX);
            let wants_fix_all_imports =
                action_kind_requested(&params.context.only, &fix_all_imports_kind());
            let wants_refactor =
                action_kind_requested(&params.context.only, &CodeActionKind::REFACTOR_REWRITE);
            let wants_auto = action_kind_requested(&params.context.only, &fix_all_auto_kind());
            // Skip the work entirely when the client asked for a kind none of
            // these five answer.
            if !wants_organize
                && !wants_quickfix
                && !wants_fix_all_imports
                && !wants_refactor
                && !wants_auto
            {
                return Ok(None);
            }
            let uri = params.text_document.uri;
            // M63: a caret request, and one the program answers — focus it.
            // E381: unless it is the save hook's, which names a `source` kind
            // and nothing else. A save follows no caret: Save All asks this of
            // every dirty file in one burst, and focusing each one threw the
            // user's working pair out of the retained set and started a
            // re-analysis per file saved. A released document answers these
            // kinds from what it captured at its release.
            if !asks_only_for_source_actions(&params.context.only) {
                self.focus(&uri);
            }
            let Some(document) = self.documents.get(&uri) else {
                return Ok(None);
            };
            // S3, quickfix home (E54/E58): Organize Imports rewrites the whole
            // import list from `program` data (its prune half), so it is
            // refused while the snapshots diverge rather than handing back a
            // half-informed edit set — the SILENT spelling: code actions fire
            // automatically (menu population, the on-save hooks), so this
            // refusal must not toast. E279: every other action is answered —
            // the quick fixes from the analyzed text, each carried onto the
            // live buffer where no edit since touched it, and the refactors
            // from the live text they always read.
            let stale = document.is_stale();
            if stale
                && wants_organize
                && !wants_quickfix
                && !wants_fix_all_imports
                && !wants_refactor
            {
                return Err(content_modified());
            }
            let mut actions: Vec<CodeActionOrCommand> = Vec::new();
            if wants_organize && !stale {
                let edits = document.organize_import_edits();
                // No edits = already organized (or nothing to do): offer no
                // action, so `codeActionsOnSave` is a clean no-op.
                if !edits.is_empty() {
                    let text_edits: Vec<TextEdit> = edits
                        .into_iter()
                        .map(|(span, new_text)| TextEdit {
                            // These spans come from the formatter's own parse of
                            // the analyzed text, not from the program (S2), and the
                            // staleness gate above means it equals the live text.
                            range: document.line_index.range(&span),
                            new_text,
                        })
                        .collect();
                    let mut changes: HashMap<Url, Vec<TextEdit>> = HashMap::new();
                    changes.insert(uri.clone(), text_edits);
                    actions.push(CodeActionOrCommand::CodeAction(CodeAction {
                        title: "Organize Imports".to_string(),
                        kind: Some(CodeActionKind::SOURCE_ORGANIZE_IMPORTS),
                        edit: Some(WorkspaceEdit {
                            changes: Some(changes),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }));
                }
            }
            // css-block S5 (§7.2's refactor): the first NON-diagnostic-driven
            // action in the server, and the only one that needs no `program` —
            // both spellings are read from a raw parse, since neither survives
            // desugaring.
            if wants_refactor
                && let Some(conversion) =
                    document.css_spelling_conversion(live_span(&document, params.range))
            {
                let mut changes: HashMap<Url, Vec<TextEdit>> = HashMap::new();
                changes.insert(
                    uri.clone(),
                    vec![TextEdit {
                        range: document.line_index.range(&conversion.span),
                        new_text: conversion.replacement,
                    }],
                );
                let edit = Some(WorkspaceEdit {
                    changes: Some(changes),
                    ..Default::default()
                });
                actions.push(CodeActionOrCommand::CodeAction(if conversion.to_chain {
                    CodeAction {
                        title: "Convert to a `style()` chain".to_string(),
                        kind: Some(CodeActionKind::REFACTOR_REWRITE),
                        edit,
                        ..Default::default()
                    }
                } else {
                    CodeAction {
                        title: "Convert to a `css` block".to_string(),
                        kind: Some(CodeActionKind::REFACTOR_REWRITE),
                        edit,
                        ..Default::default()
                    }
                }));
            }
            // E216: the comment run the caret is in, re-filled. A refactor
            // rather than a source action for the css conversions' reason —
            // it is offered on the construct the cursor is in — and, like
            // them, it needs no `program`: a comment is trivia the lexer
            // drops, so this reads the buffer's own text.
            // The fill width is the package's `[fmt] comment_width` (E215),
            // climbed from the buffer's path; the formatter's default for an
            // untitled buffer.
            let comment_width = uri
                .to_file_path()
                .ok()
                .and_then(|path| vilan_core::manifest::fmt_opinions_covering(&path).comment_width)
                .unwrap_or(vilan_core::formatter::DEFAULT_COMMENT_WIDTH);
            if wants_refactor
                && let Some((span, replacement)) =
                    document.comment_reflow(live_span(&document, params.range), comment_width)
            {
                let mut changes: HashMap<Url, Vec<TextEdit>> = HashMap::new();
                changes.insert(
                    uri.clone(),
                    vec![TextEdit {
                        range: document.line_index.range(&span),
                        new_text: replacement,
                    }],
                );
                actions.push(CodeActionOrCommand::CodeAction(CodeAction {
                    title: "Reflow this comment".to_string(),
                    kind: Some(CodeActionKind::REFACTOR_REWRITE),
                    edit: Some(WorkspaceEdit {
                        changes: Some(changes),
                        ..Default::default()
                    }),
                    ..Default::default()
                }));
            }
            // B570 S3: every stale or unfilled `auto` in the file rewritten —
            // nothing while the file has any other error, or while the buffer
            // is ahead of the analysis.
            if wants_auto {
                let edits = document.auto_fix_all();
                if !edits.is_empty() {
                    let text_edits: Vec<TextEdit> = edits
                        .into_iter()
                        .map(|(span, new_text)| TextEdit {
                            range: document.line_index.range(&span),
                            new_text,
                        })
                        .collect();
                    let mut changes: HashMap<Url, Vec<TextEdit>> = HashMap::new();
                    changes.insert(uri.clone(), text_edits);
                    actions.push(CodeActionOrCommand::CodeAction(CodeAction {
                        title: "Keep `auto` types current".to_string(),
                        kind: Some(fix_all_auto_kind()),
                        edit: Some(WorkspaceEdit {
                            changes: Some(changes),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }));
                }
            }
            // E278: "Ascribe this stage" and "Ascribe every stage of this
            // chain", the per-stage hints written into the file.
            if wants_refactor {
                for (title, edits) in document.stage_ascriptions(live_span(&document, params.range))
                {
                    let text_edits: Vec<TextEdit> = edits
                        .into_iter()
                        .map(|(span, new_text)| TextEdit {
                            range: document.line_index.range(&span),
                            new_text,
                        })
                        .collect();
                    let mut changes: HashMap<Url, Vec<TextEdit>> = HashMap::new();
                    changes.insert(uri.clone(), text_edits);
                    actions.push(CodeActionOrCommand::CodeAction(CodeAction {
                        title,
                        kind: Some(CodeActionKind::REFACTOR_REWRITE),
                        edit: Some(WorkspaceEdit {
                            changes: Some(changes),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }));
                }
            }
            if let Some(program) = document.program.as_ref() {
                if wants_quickfix {
                    let range = live_span(&document, params.range);
                    for fix in document.live_quickfixes(program, range) {
                        let mut changes: HashMap<Url, Vec<TextEdit>> = HashMap::new();
                        // E177: a fix may edit ANOTHER file — B318 §4/§5's
                        // "Export `S`" inserts one word in front of a
                        // declaration wherever it lives, which is usually a
                        // sibling module. The target carries its own converted
                        // RANGE, so this document's line index is never asked
                        // about another file's span; a fix whose path has no
                        // URL is dropped rather than applied here.
                        match fix.target {
                            Some(target) => {
                                let Ok(target_uri) = Url::from_file_path(&target.path) else {
                                    continue;
                                };
                                changes.insert(
                                    target_uri,
                                    vec![TextEdit {
                                        range: target.range,
                                        new_text: fix.replacement,
                                    }],
                                );
                            }
                            None => {
                                changes.insert(
                                    uri.clone(),
                                    vec![TextEdit {
                                        range: document.line_index.range(&fix.span),
                                        new_text: fix.replacement,
                                    }],
                                );
                            }
                        }
                        actions.push(CodeActionOrCommand::CodeAction(CodeAction {
                            title: fix.title,
                            kind: Some(CodeActionKind::QUICKFIX),
                            edit: Some(WorkspaceEdit {
                                changes: Some(changes),
                                ..Default::default()
                            }),
                            ..Default::default()
                        }));
                    }
                    // B789: an `auto` rewrite whose type needs an import —
                    // the annotation and the import in ONE action.
                    for (title, edits) in document.live_auto_import_fixes(range) {
                        let text_edits: Vec<TextEdit> = edits
                            .into_iter()
                            .map(|(span, new_text)| TextEdit {
                                range: document.line_index.range(&span),
                                new_text,
                            })
                            .collect();
                        let mut changes: HashMap<Url, Vec<TextEdit>> = HashMap::new();
                        changes.insert(uri.clone(), text_edits);
                        actions.push(CodeActionOrCommand::CodeAction(CodeAction {
                            title,
                            kind: Some(CodeActionKind::QUICKFIX),
                            edit: Some(WorkspaceEdit {
                                changes: Some(changes),
                                ..Default::default()
                            }),
                            ..Default::default()
                        }));
                    }
                }
                if wants_fix_all_imports
                    && let Some((span, new_text)) =
                        document.live_add_all_missing_imports_edit(program)
                {
                    let mut changes: HashMap<Url, Vec<TextEdit>> = HashMap::new();
                    changes.insert(
                        uri.clone(),
                        vec![TextEdit {
                            range: document.line_index.range(&span),
                            new_text,
                        }],
                    );
                    actions.push(CodeActionOrCommand::CodeAction(CodeAction {
                        title: "Add All Missing Imports".to_string(),
                        kind: Some(fix_all_imports_kind()),
                        edit: Some(WorkspaceEdit {
                            changes: Some(changes),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }));
                }
            }
            if actions.is_empty() {
                Ok(None)
            } else {
                Ok(Some(actions))
            }
        })
    }
}

/// The LIVE-space `Span` a code-action request's `range` covers — the same
/// conversion `Document::completion`'s trigger scan uses, just for a `Range`
/// instead of one `Position`.
fn live_span(document: &Document, range: Range) -> Span {
    Span {
        start: document.line_index.offset(range.start),
        end: document.line_index.offset(range.end),
    }
}

/// The "add all missing imports" source action's kind (E54d): a `source.fixAll`
/// sub-kind, following the convention `source.organizeImports` already sets
/// (a specific source action names itself under the general one it refines) —
/// there is no `executeCommand` infrastructure at all, and a source-action
/// kind is what avoids ever needing one.
fn fix_all_imports_kind() -> CodeActionKind {
    CodeActionKind::new("source.fixAll.imports")
}

/// B570 S3 (Q5 RULED): the `auto` rewrites' own source action — what
/// `vilan.autoTypes.onSave` asks for, separate from every other fix.
fn fix_all_auto_kind() -> CodeActionKind {
    CodeActionKind::new("source.fixAll.vilan.auto")
}

/// Whether a code-action request wants `kind` — an unfiltered request (no
/// `only`) always does, and a filtered one does when it lists `kind` itself
/// or an ANCESTOR of it, per the LSP `.`-delimited kind hierarchy (a
/// requested `source` matches `source.organizeImports`; a requested
/// `quickfix` matches a hypothetical `quickfix.something`).
fn action_kind_requested(only: &Option<Vec<CodeActionKind>>, kind: &CodeActionKind) -> bool {
    let Some(kinds) = only else {
        return true;
    };
    kinds.iter().any(|requested| {
        kind == requested
            || kind
                .as_str()
                .strip_prefix(requested.as_str())
                .is_some_and(|rest| rest.starts_with('.'))
    })
}

/// E381: whether a code-action request is one only a save hook (or a
/// `source.*` command) makes — every kind it names sits under `source`. The
/// lightbulb's request names no kind, or `quickfix`/`refactor`, and that one
/// follows the caret.
fn asks_only_for_source_actions(only: &Option<Vec<CodeActionKind>>) -> bool {
    only.as_ref().is_some_and(|kinds| {
        !kinds.is_empty()
            && kinds.iter().all(|kind| {
                kind == &CodeActionKind::SOURCE
                    || kind
                        .as_str()
                        .strip_prefix(CodeActionKind::SOURCE.as_str())
                        .is_some_and(|rest| rest.starts_with('.'))
            })
    })
}

/// Whether a code-action request wants the Organize Imports source action:
/// `source.organizeImports` or an ancestor kind (`source`).
fn organize_imports_requested(only: &Option<Vec<CodeActionKind>>) -> bool {
    action_kind_requested(only, &CodeActionKind::SOURCE_ORGANIZE_IMPORTS)
}

/// B40: request handlers are panic-fenced. A panic used to unwind through
/// the async runtime and abort the whole server — exit 101, five crashes in
/// three minutes and the client stops restarting it. These prove the fence
/// (a panicked handler answers its fallback) and, as important, that the
/// server KEEPS answering afterwards — a poisoned lock would turn the first
/// caught panic into a panic on every later request.
#[cfg(test)]
mod panic_fence_tests {
    use super::snapshot_consistency_tests::{SOURCE, backend, open_with_live_edit, rename_params};
    use super::*;

    thread_local! {
        /// The handler whose next fenced body panics (consumed on fire).
        /// Thread-local: `#[tokio::test]`'s current-thread runtime polls the
        /// handler future on the test's own thread, so an armed injection
        /// cannot leak into a concurrently running test's handler calls.
        static INJECT: std::cell::Cell<Option<&'static str>> =
            const { std::cell::Cell::new(None) };
    }

    /// Called by `Backend::fenced` at the top of every fenced body.
    pub(crate) fn maybe_inject(request: &'static str) {
        INJECT.with(|slot| {
            if slot.get() == Some(request) {
                slot.set(None);
                panic!("test-injected {request} panic");
            }
        });
    }

    fn arm(request: &'static str) {
        INJECT.with(|slot| slot.set(Some(request)));
    }

    fn hover_params(uri: &Url, position: Position) -> HoverParams {
        HoverParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position,
            },
            work_done_progress_params: Default::default(),
        }
    }

    // Read-only queries degrade to their empty answer; the next request runs
    // the normal path — the server, its document map, and its locks all
    // survive the caught panic.
    #[tokio::test]
    async fn a_panicked_query_answers_empty_and_the_server_keeps_serving() {
        let (service, _socket) = backend();
        let backend = service.inner();
        let uri = open_with_live_edit(backend, SOURCE);
        // Line 1, inside `value` — a position that hovers in the normal path.
        let position = Position::new(1, 6);
        arm("hover");
        let fenced = backend.hover(hover_params(&uri, position)).await;
        assert_eq!(fenced.expect("the fallback, not an error"), None);
        let after = backend.hover(hover_params(&uri, position)).await;
        assert!(
            after.expect("a normal answer").is_some(),
            "the request after a caught panic must run the normal path"
        );
    }

    // Edit-producing requests refuse instead: a rename answering `None`
    // would read as "nothing to rename", which a failure is not.
    #[tokio::test]
    async fn a_panicked_rename_refuses_and_the_server_keeps_serving() {
        let (service, _socket) = backend();
        let backend = service.inner();
        let uri = open_with_live_edit(backend, SOURCE);
        let position = Position::new(1, 6);
        arm("rename");
        let refused = backend
            .rename(rename_params(&uri, position))
            .await
            .expect_err("a panicked rename must refuse, not answer");
        assert_eq!(refused.code, ErrorCode::ServerError(-32803));
        assert!(refused.message.contains("vilan-lsp bug"), "{refused:?}");
        let after = backend.rename(rename_params(&uri, position)).await;
        assert!(
            after.expect("a normal answer").is_some(),
            "the rename after a caught panic must run the normal path"
        );
    }
}

#[cfg(test)]
mod snapshot_consistency_tests {
    use super::*;
    use crate::document::tests::std_root;
    use tower_lsp::ClientSocket;

    pub(crate) const SOURCE: &str = "fun main() {\n\tlet value = 1;\n\tlet other = value;\n}\n";
    /// The same program with one character inserted on line 0, so every later
    /// byte shifts: what the buffer looks like mid-keystroke.
    const EDITED: &str = "fun  main() {\n\tlet value = 1;\n\tlet other = value;\n}\n";

    fn document(text: &str) -> Document {
        Document::analyze(text, &std_root(), Path::new("snapshot.vl"))
    }

    fn uri() -> Url {
        Url::parse("file:///snapshot/main.vl").expect("a url")
    }

    /// A real `Backend` (the socket is returned so the client half stays
    /// alive). Only handlers that never talk to the client are driven through
    /// it — the ones this file guards.
    pub(crate) fn backend() -> (LspService<Backend>, ClientSocket) {
        LspService::new(|client| Backend {
            client,
            documents: Arc::new(DashMap::new()),
            semantic_token_cache: Arc::new(DashMap::new()),
            manifests: Arc::new(DashMap::new()),
            publish_state: Arc::new(std::sync::Mutex::new(PublishState::new())),
            schedule: Arc::new(Schedule::default()),
            analyses: Arc::new(session_trace::AnalysisTally::default()),
            line_indices: Arc::new(DashMap::new()),
            config: Arc::new(std::sync::RwLock::new(Config::default())),
            snippet_support: Arc::new(AtomicBool::new(false)),
            revision: Arc::new(AtomicU64::new(0)),
            publish_gate: Arc::new(tokio::sync::Mutex::new(())),
            package_unions: Arc::new(DashMap::new()),
            package_revision: Arc::new(DashMap::new()),
            union_tokens: Arc::new(DashMap::new()),
            entry_legs: Arc::new(DashMap::new()),
            worlds: Arc::new(DashMap::new()),
            reference_worlds: Arc::new(DashMap::new()),
            focus: Arc::new(std::sync::Mutex::new(Vec::new())),
            edited: Arc::new(std::sync::Mutex::new(None)),
            formatting_declines: Arc::new(DashMap::new()),
        })
    }

    /// An open document at [`uri`], analyzed from `SOURCE`, with `live` applied
    /// as an un-analyzed edit.
    pub(crate) fn open_with_live_edit(backend: &Backend, live: &str) -> Url {
        let uri = uri();
        backend.documents.insert(uri.clone(), document(SOURCE));
        backend
            .documents
            .get_mut(&uri)
            .expect("just inserted")
            .set_text(live);
        uri
    }

    pub(crate) fn rename_params(uri: &Url, position: Position) -> RenameParams {
        RenameParams {
            text_document_position: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position,
            },
            new_name: "renamed".to_string(),
            work_done_progress_params: Default::default(),
        }
    }

    fn code_action_params(uri: &Url) -> CodeActionParams {
        CodeActionParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            range: Range::default(),
            context: CodeActionContext {
                diagnostics: Vec::new(),
                only: None,
                trigger_kind: None,
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        }
    }

    // S3, handler 1 of 2: rename returns text edits computed from program
    // spans. Applying them to a buffer that has moved on lands them at the
    // wrong offsets — the one failure mode that corrupts a file rather than
    // merely looking wrong — so it refuses while the snapshots diverge.
    #[tokio::test]
    async fn rename_refuses_while_the_buffer_is_ahead_of_the_analysis() {
        let (service, _socket) = backend();
        let backend = service.inner();
        let uri = open_with_live_edit(backend, EDITED);
        let position = Position::new(1, 6); // inside `value`
        let error = backend
            .rename(rename_params(&uri, position))
            .await
            .expect_err("a stale rename refuses");
        assert_eq!(error.code, ErrorCode::ServerError(-32803));
        assert!(
            error.message.contains("still analyzing"),
            "{}",
            error.message
        );
    }

    // …and it answers normally once the buffer and the analysis agree again —
    // the non-vacuity half, so the refusal can't be a permanent refusal.
    #[tokio::test]
    async fn rename_answers_once_the_snapshots_agree() {
        let (service, _socket) = backend();
        let backend = service.inner();
        let uri = open_with_live_edit(backend, SOURCE);
        let edit = backend
            .rename(rename_params(&uri, Position::new(1, 6)))
            .await
            .expect("a fresh rename answers")
            .expect("`value` is renameable");
        let changes = edit.changes.expect("one file's edits");
        assert_eq!(
            changes[&uri].len(),
            2,
            "the declaration and its use are renamed",
        );
    }

    // E133: `prepare_rename` with the caret at `name|` opens the rename box.
    // A caret at the very end of a word is where it sits the moment the word
    // is finished being typed, and the reference index's containment test was
    // strictly half-open — so `at` answered `None`, `rename_edits` answered
    // `NotAnIdentifier`, and this handler turned that into `Ok(None)`, which
    // VS Code shows as "the element can't be renamed". The pin drives the real
    // handler and asserts the RANGE it hands back, so an answer that merely
    // stopped being `None` without naming the identifier still reds.
    #[tokio::test]
    async fn prepare_rename_answers_with_the_caret_at_the_end_of_the_name() {
        let (service, _socket) = backend();
        let backend = service.inner();
        let uri = open_with_live_edit(backend, SOURCE);
        // `\tlet value = 1;` — the name spans characters 5..10 on line 1.
        let name = Range::new(Position::new(1, 5), Position::new(1, 10));
        for (label, character) in [("inside the name", 7), ("at `value|`", 10)] {
            let answer = backend
                .prepare_rename(TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri: uri.clone() },
                    position: Position::new(1, character),
                })
                .await
                .expect("the handler never errors here")
                .unwrap_or_else(|| panic!("{label}: `value` is renameable"));
            assert_eq!(answer, PrepareRenameResponse::Range(name), "{label}");
        }
        // One byte further on is the space before `=`, and names nothing.
        assert_eq!(
            backend
                .prepare_rename(TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri: uri.clone() },
                    position: Position::new(1, 11),
                })
                .await
                .expect("the handler never errors here"),
            None,
        );
        // And the rename itself agrees from the same caret — the standing rule
        // that rename and find-references read one index, held at the offset
        // that used to divide them.
        let edit = backend
            .rename(rename_params(&uri, Position::new(1, 10)))
            .await
            .expect("a rename from `value|`")
            .expect("`value` is renameable");
        assert_eq!(
            edit.changes.expect("one file's edits")[&uri].len(),
            2,
            "the declaration and its use",
        );
    }

    // E143: the handler carries a rename edit's OWN text. Every edit it emits
    // used to be `new_name`, unconditionally, which is exactly why a
    // struct-init shorthand could not be renamed at all — an expansion is not
    // an identifier. The pin drives the real handler, because the expansion
    // reaching the client is the whole deliverable and the document layer
    // cannot prove it.
    #[tokio::test]
    async fn rename_at_a_shorthand_sends_the_expansion_as_the_edits_text() {
        const SHORTHAND: &str = "struct A { x: i32 }\n\nfun main(): i32 {\n\tlet x = 1;\n\tlet a = A { x };\n\ta.x\n}\n";
        let (service, _socket) = backend();
        let backend = service.inner();
        let uri = uri();
        backend.documents.insert(uri.clone(), document(SHORTHAND));
        // `\tlet x = 1;` is line 3; the binding's name is at character 5.
        let edit = backend
            .rename(rename_params(&uri, Position::new(3, 5)))
            .await
            .expect("a rename at the local")
            .expect("`x` is renameable");
        let mut texts: Vec<String> = edit.changes.expect("one file's edits")[&uri]
            .iter()
            .map(|edit| edit.new_text.clone())
            .collect();
        texts.sort();
        assert_eq!(
            texts,
            vec!["renamed".to_string(), "x = renamed".to_string()],
            "the declaration takes the plain name, the shorthand takes the expansion",
        );
    }

    // S3, handler 2 of 2: Organize Imports also returns text edits, and its
    // prune half reads program data — asked for alone (the on-save hook's
    // request) it refuses while the buffer is ahead; asked for beside other
    // kinds it is left out of the answer and the rest is served (E279). Its
    // refusal is the SILENT spelling —
    // `ContentModified`, which `vscode-languageclient` swallows into the
    // default empty answer — because code actions fire automatically (menu
    // population, the on-save hooks): `RequestFailed` here would pop an error
    // toast on every save inside the debounce window.
    #[tokio::test]
    async fn organize_imports_refuses_while_the_buffer_is_ahead_of_the_analysis() {
        let (service, _socket) = backend();
        let backend = service.inner();
        let uri = open_with_live_edit(backend, EDITED);
        let mut params = code_action_params(&uri);
        params.context.only = Some(vec![CodeActionKind::SOURCE_ORGANIZE_IMPORTS]);
        let error = backend
            .code_action(params)
            .await
            .expect_err("a stale organize refuses");
        assert_eq!(error.code, ErrorCode::ContentModified);
        assert!(
            error.message.contains("still analyzing"),
            "{}",
            error.message
        );
    }

    // A code-action request for a kind we don't offer AT ALL is answered
    // before the staleness gate: refusing there would make every unrelated
    // request fail mid-typing. (`refactor.extract` rather than the bare
    // `refactor` this used to name: css-block S5 registered
    // `refactor.rewrite`, and the bare kind is its ANCESTOR — so it is a kind
    // the server now partly answers, and it belongs with the group below.)
    #[tokio::test]
    async fn a_stale_document_still_answers_an_unoffered_code_action_kind() {
        let (service, _socket) = backend();
        let backend = service.inner();
        let uri = open_with_live_edit(backend, EDITED);
        let mut params = code_action_params(&uri);
        params.context.only = Some(vec![CodeActionKind::REFACTOR_EXTRACT]);
        assert!(
            backend
                .code_action(params)
                .await
                .expect("not a refusal")
                .is_none(),
        );
    }

    // E279 (replacing E54/E58's refusal): QUICKFIX, "add all missing
    // imports" and the refactors are ANSWERED while the buffer is ahead of the
    // analysis — the fixes from the analyzed text, each carried onto the live
    // buffer only where no edit since touched it (`sticky_span_tests` pins the
    // carrying), the refactors from the live text they always read. Only
    // Organize Imports asked for alone still refuses (above).
    #[tokio::test]
    async fn a_stale_document_answers_quickfix_refactor_and_fix_all_requests() {
        for kind in [
            CodeActionKind::QUICKFIX,
            CodeActionKind::REFACTOR_REWRITE,
            CodeActionKind::REFACTOR,
            super::fix_all_imports_kind(),
        ] {
            let (service, _socket) = backend();
            let backend = service.inner();
            let uri = open_with_live_edit(backend, EDITED);
            let mut params = code_action_params(&uri);
            params.context.only = Some(vec![kind.clone()]);
            backend
                .code_action(params)
                .await
                .unwrap_or_else(|error| panic!("{kind:?} is answered, not refused: {error:?}"));
        }
    }

    /// Inserts an already-analyzed multi-file `Document` (built with real
    /// `pkg` siblings on disk, via `document::tests::analyze_workspace`) and
    /// returns its uri plus the full-file `Range` — the coordinates a
    /// `CodeActionParams.range` needs to overlap every diagnostic in it.
    fn open_analyzed(backend: &Backend, document: Document) -> (Url, Range) {
        let uri = Url::parse("file:///quickfix-home/main.vl").expect("a url");
        let range = Range::new(
            document.line_index.position(0),
            document
                .line_index
                .position(document.line_index.text().len()),
        );
        backend.documents.insert(uri.clone(), document);
        (uri, range)
    }

    // E54(a)/(b), end to end: the QUICKFIX kind is registered, routed, and
    // answers a real unresolved-name diagnostic with the add-import fix —
    // through `Backend::code_action` itself, not just the data layer.
    #[tokio::test]
    async fn quickfix_add_import_is_offered_and_carries_its_edit_through_the_real_handler() {
        let (service, _socket) = backend();
        let backend = service.inner();
        let (_dir, document) = crate::document::tests::analyze_workspace(&[
            ("main.vl", "fun main() {\n\thelp_topic();\n}\n"),
            ("topic.vl", "fun help_topic() {}\n"),
        ]);
        let (uri, range) = open_analyzed(backend, document);
        let mut params = code_action_params(&uri);
        params.range = range;
        params.context.only = Some(vec![CodeActionKind::QUICKFIX]);
        let response = backend
            .code_action(params)
            .await
            .expect("not stale")
            .expect("a quickfix is offered");
        assert_eq!(response.len(), 1, "{response:#?}");
        let CodeActionOrCommand::CodeAction(action) = &response[0] else {
            panic!("expected a CodeAction, got {:?}", response[0]);
        };
        assert_eq!(action.kind, Some(CodeActionKind::QUICKFIX));
        assert!(action.title.contains("help_topic"), "{}", action.title);
        assert!(action.title.contains("pkg::topic"), "{}", action.title);
        let edits = action
            .edit
            .as_ref()
            .and_then(|edit| edit.changes.as_ref())
            .and_then(|changes| changes.get(&uri))
            .expect("an edit for this file");
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].new_text, "import pkg::topic::help_topic;\n");
    }

    // B789, end to end: an unfilled `auto` whose type the file must import is
    // ONE quickfix through `Backend::code_action` itself, carrying both
    // edits — the annotation and the import.
    #[tokio::test]
    async fn an_auto_fill_needing_an_import_is_one_action_with_both_edits() {
        let (service, _socket) = backend();
        let backend = service.inner();
        let (_dir, document) = crate::document::tests::analyze_workspace(&[(
            "main.vl",
            "fun main() {\n\tlet numbers: auto = [1, 2].iter();\n\tlet _ = numbers;\n}\n",
        )]);
        let (uri, range) = open_analyzed(backend, document);
        let mut params = code_action_params(&uri);
        params.range = range;
        params.context.only = Some(vec![CodeActionKind::QUICKFIX]);
        let response = backend
            .code_action(params)
            .await
            .expect("not stale")
            .expect("the fill is offered");
        let fill = response
            .iter()
            .find_map(|action| match action {
                CodeActionOrCommand::CodeAction(action)
                    if action.title
                        == "Write `auto ListIterator<i32>` and import `std::iterator::ListIterator`" =>
                {
                    Some(action)
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("no fill with its import: {response:#?}"));
        assert_eq!(fill.kind, Some(CodeActionKind::QUICKFIX));
        let edits = fill
            .edit
            .as_ref()
            .and_then(|edit| edit.changes.as_ref())
            .and_then(|changes| changes.get(&uri))
            .expect("an edit for this file");
        let mut texts: Vec<&str> = edits.iter().map(|edit| edit.new_text.as_str()).collect();
        texts.sort_unstable();
        assert_eq!(
            texts,
            vec![
                "auto ListIterator<i32>",
                "import std::iterator::ListIterator;\n"
            ]
        );
        assert!(
            !response.iter().any(|action| matches!(
                action,
                CodeActionOrCommand::CodeAction(action) if action.title == "Write `auto ListIterator<i32>`"
            )),
            "never the annotation without its import: {response:#?}"
        );
    }

    // E177, end to end: a quickfix whose edit belongs to ANOTHER FILE. Every
    // action the server offered before this one edited the buffer it was
    // invoked in, and the `WorkspaceEdit` it built was one map entry keyed on
    // that buffer's own URI — so B318 §4/§5's "Export `S`" could not be an
    // action at all, however well the paper described it. The claim here is
    // the whole of what E177 changed: the change map is keyed on `a.vl`, not
    // on `main.vl`, and the range in it was converted through `a.vl`'s own line
    // index (which is what the `1` — the second line of `a.vl`, not of the open
    // buffer — is asserting).
    #[tokio::test]
    async fn the_export_quickfix_edits_the_file_that_declares_the_item() {
        let (service, _socket) = backend();
        let backend = service.inner();
        let (dir, document) = crate::document::tests::analyze_workspace(&[
            (
                "main.vl",
                "import pkg::a::hidden;\n\nfun main() {\n\tlet _ = hidden();\n}\n",
            ),
            (
                "a.vl",
                "export fun shown(): i32 { 1 }\nfun hidden(): i32 { 2 }\n",
            ),
        ]);
        let (uri, range) = open_analyzed(backend, document);
        let mut params = code_action_params(&uri);
        params.range = range;
        params.context.only = Some(vec![CodeActionKind::QUICKFIX]);
        let response = backend
            .code_action(params)
            .await
            .expect("not stale")
            .expect("the reach warning's fixes are offered");
        let export = response
            .iter()
            .find_map(|action| match action {
                CodeActionOrCommand::CodeAction(action) if action.title == "Export `hidden`" => {
                    Some(action)
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("no Export action: {response:#?}"));
        assert_eq!(export.kind, Some(CodeActionKind::QUICKFIX));
        let changes = export
            .edit
            .as_ref()
            .and_then(|edit| edit.changes.as_ref())
            .expect("a workspace edit");
        assert_eq!(changes.len(), 1, "one file is edited: {changes:#?}");
        let (edited, edits) = changes.iter().next().expect("the one entry");
        assert_ne!(edited, &uri, "the edit does NOT belong to the open buffer");
        assert!(
            edited.path().ends_with("a.vl"),
            "the edit belongs to the declaring file: {edited}"
        );
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].new_text, "export ");
        assert_eq!(edits[0].range.start, edits[0].range.end, "an insertion");
        assert_eq!(
            edits[0].range.start,
            Position::new(1, 0),
            "line 1 column 0 of `a.vl` — that file's own coordinates"
        );
        // And the same-file fix is still offered beside it, unchanged.
        assert!(
            response.iter().any(|action| matches!(
                action,
                CodeActionOrCommand::CodeAction(action) if action.title == "Import as `#hidden`"
            )),
            "{response:#?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // css-block S5, end to end: the server's first `refactor.rewrite` action
    // is registered, routed, and carries its edit — through
    // `Backend::code_action` itself, and driven by where the CURSOR is rather
    // than by a diagnostic, which is what makes it a new code path rather than
    // a fifth quickfix.
    #[tokio::test]
    async fn the_css_spelling_refactor_is_offered_through_the_real_handler() {
        let (service, _socket) = backend();
        let backend = service.inner();
        let source = "import std::web::style::{ Style, style };\n\nfun card(): Style {\n\tcss {\n\t\tdisplay(\"flex\");\n\t}\n}\n";
        let (_dir, document) = crate::document::tests::analyze_workspace(&[("main.vl", source)]);
        let cursor = document
            .line_index
            .position(source.find("display").expect("the fixture"));
        let (uri, _range) = open_analyzed(backend, document);
        let mut params = code_action_params(&uri);
        params.range = Range::new(cursor, cursor);
        params.context.only = Some(vec![CodeActionKind::REFACTOR_REWRITE]);
        let response = backend
            .code_action(params)
            .await
            .expect("not stale")
            .expect("a refactor is offered");
        let CodeActionOrCommand::CodeAction(action) = &response[0] else {
            panic!("expected a CodeAction, got {:?}", response[0]);
        };
        assert_eq!(action.kind, Some(CodeActionKind::REFACTOR_REWRITE));
        assert_eq!(action.title, "Convert to a `style()` chain");
        let edits = action
            .edit
            .as_ref()
            .and_then(|edit| edit.changes.as_ref())
            .and_then(|changes| changes.get(&uri))
            .expect("an edit for this file");
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].new_text, "style().raw(\"display\", \"flex\")");
    }

    // E54(d), end to end: "Add All Missing Imports" is registered under its
    // own `source.fixAll.imports` kind and returns one edit fixing every
    // unambiguous name.
    #[tokio::test]
    async fn add_all_missing_imports_is_offered_through_the_real_handler() {
        let (service, _socket) = backend();
        let backend = service.inner();
        let (_dir, document) = crate::document::tests::analyze_workspace(&[
            ("main.vl", "fun main() {\n\thelp_topic();\n}\n"),
            ("topic.vl", "fun help_topic() {}\n"),
        ]);
        let (uri, range) = open_analyzed(backend, document);
        let mut params = code_action_params(&uri);
        params.range = range;
        params.context.only = Some(vec![super::fix_all_imports_kind()]);
        let response = backend
            .code_action(params)
            .await
            .expect("not stale")
            .expect("an action is offered");
        assert_eq!(response.len(), 1, "{response:#?}");
        let CodeActionOrCommand::CodeAction(action) = &response[0] else {
            panic!("expected a CodeAction, got {:?}", response[0]);
        };
        assert_eq!(action.kind, Some(super::fix_all_imports_kind()));
        let edits = action
            .edit
            .as_ref()
            .and_then(|edit| edit.changes.as_ref())
            .and_then(|changes| changes.get(&uri))
            .expect("an edit for this file");
        assert_eq!(edits.len(), 1);
        assert!(
            edits[0].new_text.contains("import pkg::topic::help_topic;"),
            "{}",
            edits[0].new_text
        );
    }

    // E58(c), end to end: a misspelled initializer field's closest-name note
    // becomes a QUICKFIX that rewrites exactly the field-name span.
    #[tokio::test]
    async fn quickfix_rewrites_a_misspelled_field_through_the_real_handler() {
        let (service, _socket) = backend();
        let backend = service.inner();
        let (_dir, document) = crate::document::tests::analyze_workspace(&[(
            "main.vl",
            "struct Config {\n\tentries: i32,\n}\n\nfun main() {\n\tlet _ = Config { entires = 5 };\n}\n",
        )]);
        let (uri, range) = open_analyzed(backend, document);
        let mut params = code_action_params(&uri);
        params.range = range;
        params.context.only = Some(vec![CodeActionKind::QUICKFIX]);
        let response = backend
            .code_action(params)
            .await
            .expect("not stale")
            .expect("a quickfix is offered");
        assert_eq!(response.len(), 1, "{response:#?}");
        let CodeActionOrCommand::CodeAction(action) = &response[0] else {
            panic!("expected a CodeAction, got {:?}", response[0]);
        };
        assert_eq!(action.kind, Some(CodeActionKind::QUICKFIX));
        assert_eq!(action.title, "Change to `entries`");
        let edits = action
            .edit
            .as_ref()
            .and_then(|edit| edit.changes.as_ref())
            .and_then(|changes| changes.get(&uri))
            .expect("an edit for this file");
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].new_text, "entries");
    }

    // E61/S2, end to end (editing-dx.md §17.4): the parser's own gap-anchored
    // "expected `;` to end this statement" diagnostic becomes a QUICKFIX that
    // inserts exactly `;` at the gap — a zero-width edit right after the
    // token the `;` was missing from.
    #[tokio::test]
    async fn quickfix_inserts_a_missing_semicolon_through_the_real_handler() {
        let (service, _socket) = backend();
        let backend = service.inner();
        let (_dir, document) = crate::document::tests::analyze_workspace(&[(
            "main.vl",
            "fun main() {\n\tlet x: i32 = 1\n\tx;\n}\n",
        )]);
        let (uri, range) = open_analyzed(backend, document);
        let mut params = code_action_params(&uri);
        params.range = range;
        params.context.only = Some(vec![CodeActionKind::QUICKFIX]);
        let response = backend
            .code_action(params)
            .await
            .expect("not stale")
            .expect("a quickfix is offered");
        assert_eq!(response.len(), 1, "{response:#?}");
        let CodeActionOrCommand::CodeAction(action) = &response[0] else {
            panic!("expected a CodeAction, got {:?}", response[0]);
        };
        assert_eq!(action.kind, Some(CodeActionKind::QUICKFIX));
        assert_eq!(action.title, "Insert `;`");
        let edits = action
            .edit
            .as_ref()
            .and_then(|edit| edit.changes.as_ref())
            .and_then(|changes| changes.get(&uri))
            .expect("an edit for this file");
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].new_text, ";");
        assert_eq!(
            edits[0].range.start, edits[0].range.end,
            "a zero-width insertion, not a replacement"
        );
        // Right after the `1` that ends `let x: i32 = 1` (line 1, 0-based) —
        // the gap `gap_span` anchors, not the head of the next statement.
        assert_eq!(edits[0].range.start, Position::new(1, 15));
    }

    // E61/S3-residual, end to end (editing-dx.md §17.4): regime 1's `;`
    // discards a value" diagnostic — anchored at the callable's closing
    // BRACE, not the `;` itself — becomes a QUICKFIX that removes exactly
    // the `;` it names, located from the program's own last-statement
    // bookkeeping rather than the diagnostic's own span.
    #[tokio::test]
    async fn quickfix_removes_a_discarding_semicolon_through_the_real_handler() {
        let (service, _socket) = backend();
        let backend = service.inner();
        let (_dir, document) = crate::document::tests::analyze_workspace(&[(
            "main.vl",
            "fun total(a: i32, b: i32): i32 {\n\ta + b;\n}\n\nfun main() {\n\ttotal(1, 2);\n}\n",
        )]);
        let (uri, range) = open_analyzed(backend, document);
        let mut params = code_action_params(&uri);
        params.range = range;
        params.context.only = Some(vec![CodeActionKind::QUICKFIX]);
        let response = backend
            .code_action(params)
            .await
            .expect("not stale")
            .expect("a quickfix is offered");
        assert_eq!(response.len(), 1, "{response:#?}");
        let CodeActionOrCommand::CodeAction(action) = &response[0] else {
            panic!("expected a CodeAction, got {:?}", response[0]);
        };
        assert_eq!(action.kind, Some(CodeActionKind::QUICKFIX));
        assert_eq!(action.title, "Remove `;`");
        let edits = action
            .edit
            .as_ref()
            .and_then(|edit| edit.changes.as_ref())
            .and_then(|changes| changes.get(&uri))
            .expect("an edit for this file");
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].new_text, "");
        // The `;` right after `a + b` (line 1, 0-based) — not the closing
        // brace the diagnostic itself anchors at.
        assert_eq!(edits[0].range.start, Position::new(1, 6));
        assert_eq!(edits[0].range.end, Position::new(1, 7));
    }

    // The `;`-locating scan's own edge case: something OTHER than whitespace
    // between the last statement and its `;` (a `//` comment, here) makes it
    // DECLINE rather than guess past it — the diagnostic still fires
    // (unaffected — this is a fix-offering question, not a diagnostic one),
    // but no quickfix is offered for it (B4: no fix beats a wrong one).
    #[tokio::test]
    async fn no_remove_semicolon_quickfix_is_offered_when_a_comment_sits_in_the_gap() {
        let (service, _socket) = backend();
        let backend = service.inner();
        let (_dir, document) = crate::document::tests::analyze_workspace(&[(
            "main.vl",
            "fun total(a: i32, b: i32): i32 {\n\ta + b // trailing comment\n\t;\n}\n\nfun main() {\n\ttotal(1, 2);\n}\n",
        )]);
        let (uri, range) = open_analyzed(backend, document);
        let mut params = code_action_params(&uri);
        params.range = range;
        params.context.only = Some(vec![CodeActionKind::QUICKFIX]);
        let response = backend.code_action(params).await.expect("not stale");
        assert!(
            response.is_none(),
            "expected no quickfix offered when a comment sits in the gap; got {response:#?}"
        );
    }

    // S1/S3: read-only queries never refuse — they answer
    // correctly-for-the-snapshot.
    //
    // **E121 (RULED 2026-09-01) narrows what "the snapshot" means for this one
    // handler, and this pin is rewritten to the narrower rule.** S1's original
    // claim was that the whole token stream comes back byte-identical to the
    // pre-edit answer — the highlighting holds still for the full staleness
    // window, measured at 409 ms on the fast file and 1.1 s on the slow one
    // (`proposal/editor-latency.md` §1.5). Q5 rules that out: *"commenting a
    // line out must read as a comment at once, not keep its semantic colors for
    // the staleness window"*. The keystroke path therefore repaints the EDIT
    // WINDOW from syntax on every keystroke and re-maps everything outside it
    // through the two-sided anchor.
    //
    // So the property this pin now holds is the sharper, true one: **the
    // anchors hold still and the window tracks the buffer.** Nothing is lost,
    // no classification changes, and the only movement is the edited line's own
    // token following the character that was typed in front of it.
    #[tokio::test]
    async fn semantic_tokens_track_the_edit_window_and_anchor_the_rest() {
        let (service, _socket) = backend();
        let backend = service.inner();
        let uri = uri();
        backend.documents.insert(uri.clone(), document(SOURCE));
        let params = SemanticTokensParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        };
        let baseline = backend
            .semantic_tokens_full(params.clone())
            .await
            .expect("tokens");
        backend
            .documents
            .get_mut(&uri)
            .expect("open")
            .set_text(EDITED);
        let mid_edit = backend
            .semantic_tokens_full(params)
            .await
            .expect("tokens while typing");
        // The `result_id` is fresh per response by design (B39b's delta chain),
        // so the comparison names the data.
        let data_of = |answer: Option<SemanticTokensResult>| match answer {
            Some(SemanticTokensResult::Tokens(tokens)) => tokens.data,
            other => panic!("the full provider returns tokens, got {other:?}"),
        };
        let baseline = data_of(baseline);
        let mid_edit = data_of(mid_edit);
        assert!(!baseline.is_empty(), "the fixture must produce tokens");
        assert_eq!(
            baseline.len(),
            mid_edit.len(),
            "no token may be lost mid-keystroke: the window repaints from syntax and the \
             anchors re-map, so the stream keeps its shape",
        );
        // `EDITED` inserts one space on line 0, so `main` — the only token in
        // the edit window — starts one column later, and its CLASS is
        // unchanged because syntax alone decides that an identifier after `fun`
        // is a function declaration.
        assert_eq!(
            (
                mid_edit[0].delta_line,
                mid_edit[0].delta_start,
                mid_edit[0].token_type,
                mid_edit[0].token_modifiers_bitset,
            ),
            (
                baseline[0].delta_line,
                baseline[0].delta_start + 1,
                baseline[0].token_type,
                baseline[0].token_modifiers_bitset,
            ),
            "the token in the edit window must follow the character typed in front of it",
        );
        // Everything below the edited line rode the anchor: the encoding is
        // relative, and byte-identical text at a constant shift encodes
        // identically.
        assert_eq!(
            &baseline[1..],
            &mid_edit[1..],
            "every token outside the edit window sits on byte-identical text, so its answer \
             is exact and unmoved",
        );
    }

    // S1: inlay hints, same property — and the viewport filter is what made
    // them vanish rather than merely shift, so the request asks for the whole
    // file's range exactly as the editor does.
    #[tokio::test]
    async fn inlay_hints_answer_the_analyzed_snapshot_while_typing() {
        let (service, _socket) = backend();
        let backend = service.inner();
        let uri = uri();
        backend.documents.insert(uri.clone(), document(SOURCE));
        let params = InlayHintParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            range: Range::new(Position::new(0, 0), Position::new(100, 0)),
            work_done_progress_params: Default::default(),
        };
        let baseline = backend.inlay_hint(params.clone()).await.expect("hints");
        assert!(
            baseline.as_ref().is_some_and(|hints| !hints.is_empty()),
            "the fixture must produce hints",
        );
        backend
            .documents
            .get_mut(&uri)
            .expect("open")
            .set_text(EDITED);
        let mid_edit = backend
            .inlay_hint(params)
            .await
            .expect("hints while typing");
        assert_eq!(format!("{baseline:?}"), format!("{mid_edit:?}"));
    }

    /// E227 (§4.3): an abbreviated hint carries the full type as its tooltip
    /// and NO `text_edits` — an editor that inserts a hint on double-click
    /// must never write `~Source<..>` into a file — and with
    /// `vilan.inlayHints.abbreviate` off the same request answers the full
    /// type, live, with no re-analysis.
    #[tokio::test]
    async fn an_abbreviated_hint_carries_the_full_type_as_its_tooltip_and_no_edit() {
        let (service, _socket) = backend();
        let backend = service.inner();
        let uri = uri();
        let text = "fun main() {\n\tlet taken = [1, 2, 3].iter().map(|x| x * 2).take(1);\n\
                    \tprint(taken.count());\n}\n";
        backend.documents.insert(uri.clone(), document(text));
        let params = InlayHintParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            range: Range::new(Position::new(0, 0), Position::new(100, 0)),
            work_done_progress_params: Default::default(),
        };
        let taken = |hints: Vec<InlayHint>| {
            hints
                .into_iter()
                .find(|hint| hint.position.line == 1)
                .expect("the hint on `taken`")
        };
        // E301: a label is a string or its parts, read as the text shown; a
        // tooltip is plain or markdown, read as its text.
        let label = |hint: &InlayHint| match &hint.label {
            InlayHintLabel::String(label) => label.clone(),
            InlayHintLabel::LabelParts(parts) => {
                parts.iter().map(|part| part.value.as_str()).collect()
            }
        };
        let tooltip = |hint: &InlayHint| match &hint.tooltip {
            Some(InlayHintTooltip::String(tooltip)) => Some(tooltip.clone()),
            Some(InlayHintTooltip::MarkupContent(content)) => Some(content.value.clone()),
            None => None,
        };
        let hint = taken(backend.inlay_hint(params.clone()).await.unwrap().unwrap());
        assert_eq!(label(&hint), ": ~Iterator<i32>");
        assert_eq!(
            tooltip(&hint).as_deref(),
            Some("Taken<Mapped<ListIterator<i32>, i32, i32>, i32>")
        );
        assert!(hint.text_edits.is_none());
        // E301: resolved, the abbreviation's tooltip is markdown whose first
        // block is the full type (E278's rule), the binding's hover under it.
        let resolved = backend.inlay_hint_resolve(hint.clone()).await.unwrap();
        let markdown = tooltip(&resolved).expect("a resolved tooltip");
        assert!(
            markdown.starts_with(
                "```vilan\nTaken<Mapped<ListIterator<i32>, i32, i32>, i32>\n```\n\n```vilan\nlet taken:"
            ),
            "{markdown}"
        );
        assert!(matches!(
            resolved.tooltip,
            Some(InlayHintTooltip::MarkupContent(_))
        ));
        backend
            .config
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .inlay_hints_abbreviate = false;
        let hint = taken(backend.inlay_hint(params).await.unwrap().unwrap());
        assert_eq!(
            label(&hint),
            ": Taken<Mapped<ListIterator<i32>, i32, i32>, i32>"
        );
        assert!(tooltip(&hint).is_none() && hint.text_edits.is_none());
        // E301: the full label is parts, and its type NAME resolves to the
        // type's definition.
        let InlayHintLabel::LabelParts(parts) = &hint.label else {
            panic!("a full type's label is parts");
        };
        assert_eq!(parts[1].value, "Taken");
        let resolved = backend.inlay_hint_resolve(hint.clone()).await.unwrap();
        let InlayHintLabel::LabelParts(parts) = &resolved.label else {
            panic!("parts, resolved");
        };
        let target = parts[1]
            .location
            .as_ref()
            .expect("the type name's definition");
        assert!(target.uri.path().ends_with("iterator.vl"), "{target:?}");
        assert!(
            tooltip(&resolved)
                .is_some_and(|markdown| markdown.starts_with("```vilan\nlet taken: Taken<"))
        );
    }

    // --- Handler wiring: the S1 index switch, pinned per handler ------------
    //
    // Case 9 pins the inbound mechanism on `Document`; these pin that each
    // HANDLER actually routes through it — reverting any one handler line back
    // to the live index fails its pin. The fixture prepends a line, which
    // changes the LINE every analyzed byte offset converts to through the live
    // index; and the two locals carry different types (`i32` vs `str`), so a
    // wrongly-wired inbound lookup that slides from `other` onto `value`
    // cannot answer an accidentally-identical hover.

    /// `WIRING_SOURCE` with a comment line prepended: every analyzed offset's
    /// live-index conversion moves down a line (or, near the top, onto the
    /// comment's bytes).
    const WIRING_SOURCE: &str = "fun main() {\n\tlet value = 1;\n\tlet other = \"text\";\n}\n";
    const WIRING_EDITED_HEAD: &str = "// a new first line\n";

    /// Apply the prepend to the open document at `uri` as an un-analyzed edit —
    /// with the guard that the edit really skews the inbound conversion at
    /// `position` (otherwise the equality assertions above it prove nothing).
    fn apply_wiring_edit(backend: &Backend, uri: &Url, position: Position) {
        let mut edited = String::from(WIRING_EDITED_HEAD);
        edited.push_str(WIRING_SOURCE);
        backend
            .documents
            .get_mut(uri)
            .expect("open")
            .set_text(&edited);
        let document = backend.documents.get(uri).expect("open");
        assert_ne!(
            document.analyzed_offset(position),
            document.line_index.offset(position),
            "the fixture must skew the inbound conversion at {position:?}",
        );
    }

    /// The `other` declaration in [`WIRING_SOURCE`]: line 2, inside the name.
    fn other_decl() -> Position {
        Position::new(2, 6)
    }

    /// The `Position` of `needle` in `text`, plus `delta` characters — the
    /// `Position` analogue of `document::tests::offset_at`, for the completion
    /// pins below, which drive the `Backend` (positions, not raw offsets).
    /// ASCII-only fixtures throughout, so a byte offset doubles as a UTF-16
    /// `character` count.
    fn position_at(text: &str, needle: &str, delta: usize) -> Position {
        let offset = text
            .find(needle)
            .unwrap_or_else(|| panic!("{needle:?} not found in the pin source"))
            + delta;
        LineIndex::new(text).position(offset)
    }

    /// E279: `position` as it reads after [`apply_wiring_edit`]'s prepended
    /// line — one line down, same column.
    fn below(position: Position) -> Position {
        Position::new(position.line + 1, position.character)
    }

    /// E279: `range` one line down, as [`apply_wiring_edit`] moves its text.
    fn range_below(range: Range) -> Range {
        Range::new(below(range.start), below(range.end))
    }

    // E279 (the ruled contract that replaced S1's "answer the analyzed
    // snapshot at the raw position"): a caret request mid-edit is carried back
    // through the edits since the analysis, so the SAME name, now one line
    // down, answers the same hover — and the raw old position, which now
    // holds `value`, answers `value`'s.
    #[tokio::test]
    async fn hover_follows_its_name_while_typing() {
        let (service, _socket) = backend();
        let backend = service.inner();
        let uri = uri();
        backend
            .documents
            .insert(uri.clone(), document(WIRING_SOURCE));
        let params = |uri: &Url, position: Position| HoverParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position,
            },
            work_done_progress_params: Default::default(),
        };
        let baseline = backend
            .hover(params(&uri, other_decl()))
            .await
            .expect("hover");
        assert!(baseline.is_some(), "the fixture must hover");
        apply_wiring_edit(backend, &uri, other_decl());
        let mid_edit = backend
            .hover(params(&uri, below(other_decl())))
            .await
            .expect("hover mid-edit");
        assert_eq!(format!("{baseline:?}"), format!("{mid_edit:?}"));
        let raw = backend
            .hover(params(&uri, other_decl()))
            .await
            .expect("hover at the old position");
        assert_ne!(
            format!("{baseline:?}"),
            format!("{raw:?}"),
            "the old position now holds another name",
        );
    }

    // The member path (E72): a FIELD hover through the handler answers the
    // house-styled `name: T`, and keeps answering it — at the field's live
    // position (E279) — while an un-analyzed edit is pending: the same wiring
    // pin as above, on the member fallback the format change routed
    // differently.
    #[tokio::test]
    async fn member_hover_answers_the_house_style_while_typing() {
        const MEMBER_SOURCE: &str = "struct Point {\n\tx: i32,\n}\n\nfun main() {\n\tlet p = Point { x = 1 };\n\tlet n = p.x;\n}\n";
        let (service, _socket) = backend();
        let backend = service.inner();
        let uri = uri();
        backend
            .documents
            .insert(uri.clone(), document(MEMBER_SOURCE));
        let field = position_at(MEMBER_SOURCE, "p.x", 2);
        let params = |uri: &Url, position: Position| HoverParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position,
            },
            work_done_progress_params: Default::default(),
        };
        let baseline = backend.hover(params(&uri, field)).await.expect("hover");
        let rendered = format!("{baseline:?}");
        assert!(
            rendered.contains("x: i32"),
            "the field hovers in the house shape: {rendered}"
        );
        // The un-analyzed edit: a prepended comment line skews every
        // conversion below it.
        let mut edited = String::from("// a new first line\n");
        edited.push_str(MEMBER_SOURCE);
        backend
            .documents
            .get_mut(&uri)
            .expect("open")
            .set_text(&edited);
        {
            let document = backend.documents.get(&uri).expect("open");
            assert_ne!(
                document.analyzed_offset(field),
                document.line_index.offset(field),
                "the fixture must skew the inbound conversion",
            );
        }
        let mid_edit = backend
            .hover(params(&uri, below(field)))
            .await
            .expect("hover mid-edit");
        assert_eq!(rendered, format!("{mid_edit:?}"));
    }

    // E279: the same name one line down resolves the same definition, which
    // is answered on the line its text sits on now.
    #[tokio::test]
    async fn goto_definition_follows_its_name_while_typing() {
        let (service, _socket) = backend();
        let backend = service.inner();
        let uri = uri();
        backend
            .documents
            .insert(uri.clone(), document(WIRING_SOURCE));
        let params = |uri: &Url, position: Position| GotoDefinitionParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position,
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        };
        let baseline = backend
            .goto_definition(params(&uri, other_decl()))
            .await
            .expect("def");
        let Some(GotoDefinitionResponse::Scalar(baseline)) = baseline else {
            panic!("the fixture must resolve one definition: {baseline:?}");
        };
        apply_wiring_edit(backend, &uri, other_decl());
        let mid_edit = backend
            .goto_definition(params(&uri, below(other_decl())))
            .await
            .expect("def mid-edit");
        let Some(GotoDefinitionResponse::Scalar(mid_edit)) = mid_edit else {
            panic!("one definition mid-edit: {mid_edit:?}");
        };
        assert_eq!(mid_edit.uri, baseline.uri);
        assert_eq!(mid_edit.range, range_below(baseline.range));
    }

    // E279: every reference of the same name, each on its live line.
    #[tokio::test]
    async fn references_follow_their_name_while_typing() {
        let (service, _socket) = backend();
        let backend = service.inner();
        let uri = uri();
        backend
            .documents
            .insert(uri.clone(), document(WIRING_SOURCE));
        let params = |uri: &Url, position: Position| ReferenceParams {
            text_document_position: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position,
            },
            context: ReferenceContext {
                include_declaration: true,
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        };
        let baseline = backend
            .references(params(&uri, other_decl()))
            .await
            .expect("refs")
            .unwrap_or_default();
        assert!(!baseline.is_empty(), "the fixture must find references");
        apply_wiring_edit(backend, &uri, other_decl());
        let mid_edit = backend
            .references(params(&uri, below(other_decl())))
            .await
            .expect("refs mid-edit")
            .unwrap_or_default();
        let expected: Vec<Location> = baseline
            .into_iter()
            .map(|location| Location {
                range: range_below(location.range),
                ..location
            })
            .collect();
        assert_eq!(mid_edit, expected);
    }

    // E279: the outline follows its text — every range one line down.
    #[tokio::test]
    async fn document_symbols_follow_their_text_while_typing() {
        let (service, _socket) = backend();
        let backend = service.inner();
        let uri = uri();
        backend
            .documents
            .insert(uri.clone(), document(WIRING_SOURCE));
        let params = |uri: &Url| DocumentSymbolParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        };
        let baseline = backend
            .document_symbol(params(&uri))
            .await
            .expect("symbols");
        assert!(baseline.is_some(), "the fixture must outline");
        apply_wiring_edit(backend, &uri, other_decl());
        // The outbound guard: the outline's spans really do convert differently
        // through the two indices after the edit (the prepend moves the
        // function's END line, so the full range differs even though its start
        // does not).
        {
            let document = backend.documents.get(&uri).expect("open");
            let full = document.document_symbols()[0].full;
            assert_ne!(
                document.analyzed_range(&full),
                document.line_index.range(&full),
                "the fixture must skew the outbound conversion",
            );
        }
        let mid_edit = backend
            .document_symbol(params(&uri))
            .await
            .expect("symbols mid-edit");
        let (
            Some(DocumentSymbolResponse::Nested(baseline)),
            Some(DocumentSymbolResponse::Nested(mid_edit)),
        ) = (baseline, mid_edit)
        else {
            panic!("nested outlines");
        };
        assert_eq!(baseline.len(), mid_edit.len());
        for (before, after) in baseline.iter().zip(&mid_edit) {
            assert_eq!(after.name, before.name);
            assert_eq!(after.range, range_below(before.range));
            assert_eq!(after.selection_range, range_below(before.selection_range));
        }
    }

    // E52: completion was the one query left wired to the LIVE index for its
    // scope/entity lookups — every other handler above converts through
    // `analyzed_offset` first. A scope-position completion (no `.`/`::` before
    // the cursor) must resolve the SAME enclosing scope while the buffer is
    // ahead of the analysis.
    //
    // TWO functions, deliberately, rather than `WIRING_SOURCE`'s one: `value`
    // and `other` there share a single scope, so ANY offset near that fixture
    // resolves the same scope-completion set regardless of which byte it names
    // — a pin built on it would stay green even feeding the raw live offset
    // straight into `scope_at` (proven while designing this pin: it did). Two
    // functions means the wrong scope is a different, checkable set of names.
    #[tokio::test]
    async fn completion_answers_the_analyzed_snapshot_while_typing() {
        const SCOPE_SOURCE: &str =
            "fun first() {\n\tlet alpha = 1;\n}\n\nfun second() {\n\tlet beta = 2;\n}\n";
        let (service, _socket) = backend();
        let backend = service.inner();
        let uri = uri();
        backend
            .documents
            .insert(uri.clone(), document(SCOPE_SOURCE));
        // Inside `beta`'s declaration — a scope position, no `.`/`::` before it.
        let position = position_at(SCOPE_SOURCE, "beta", 2);
        let params = |uri: &Url| CompletionParams {
            text_document_position: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position,
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
            context: None,
        };
        let baseline = backend.completion(params(&uri)).await.expect("completion");
        let labels_of = |response: &Option<CompletionResponse>| match response {
            Some(CompletionResponse::Array(items)) => items
                .iter()
                .map(|item| item.label.clone())
                .collect::<Vec<_>>(),
            other => panic!("the array form is expected, got {other:?}"),
        };
        assert!(
            labels_of(&baseline).contains(&"beta".to_string()),
            "the fixture must offer the local: {baseline:?}",
        );
        // Widen the FIRST line by enough bytes that the live offset this
        // `Position` names overruns the whole analyzed text — line/column are
        // unchanged, so the trigger scan still takes the scope-completion
        // branch both times, isolating the divergence to `scope_at`.
        let edited = SCOPE_SOURCE.replacen("fun first", &format!("fun {}first", "x".repeat(80)), 1);
        backend
            .documents
            .get_mut(&uri)
            .expect("open")
            .set_text(&edited);
        {
            let document = backend.documents.get(&uri).expect("open");
            assert_ne!(
                document.analyzed_offset(position),
                document.line_index.offset(position),
                "the fixture must skew the inbound conversion at {position:?}",
            );
        }
        let mid_edit = backend
            .completion(params(&uri))
            .await
            .expect("completion mid-edit");
        assert_eq!(
            labels_of(&baseline),
            labels_of(&mid_edit),
            "the same enclosing scope resolves from the analyzed snapshot",
        );
    }

    // E228, through the real handler: the owner's shape — a module-level
    // `let cell: Shared<Option<..>>`, and `cell.read().` typed on a line the
    // landed analysis has not seen (the request inside the debounce). Before
    // E228 the popup was empty: the live walk declined `read`'s bare `T` and
    // the analyzed arm is gated off on the edited line.
    #[tokio::test]
    async fn e228_completion_after_a_shared_read_typed_since_the_landing() {
        const BASE: &str = "import std::shared::Shared;\n\
             let cell: Shared<Option<i32>> = Shared::new(None);\n\
             fun main() {\n\tlet _n = 1;\n}\n";
        let live = BASE.replace("\tlet _n = 1;\n", "\tcell.read().\n");
        let (service, _socket) = backend();
        let backend = service.inner();
        let uri = uri();
        backend.documents.insert(uri.clone(), document(BASE));
        backend
            .documents
            .get_mut(&uri)
            .expect("open")
            .set_text(&live);
        let response = backend
            .completion(CompletionParams {
                text_document_position: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri: uri.clone() },
                    position: position_at(&live, "cell.read().", "cell.read().".len()),
                },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
                context: None,
            })
            .await
            .expect("completion");
        let labels: Vec<String> = match response {
            Some(CompletionResponse::Array(items)) => {
                items.into_iter().map(|item| item.label).collect()
            }
            other => panic!("the array form is expected, got {other:?}"),
        };
        for member in ["is_some", "map", "unwrap_or"] {
            assert!(
                labels.iter().any(|label| label == member),
                "`cell.read().` must offer Option's `{member}`: {labels:?}"
            );
        }
    }

    // E52, member-completion variant: the RECEIVER's type also resolves
    // through a `program` lookup (`entity_at`, off a complex/chained receiver
    // rather than a bare name — `widget` is a FIELD, not a binding, so
    // `binding_in_scope`/`same_file_variable` cannot resolve it and completion
    // falls all the way to the `entity_at`-only path, which has no
    // scope-search fallback to mask an offset error), and must answer the
    // analyzed snapshot too — the "pre-edit receiver" symptom.
    //
    // Unlike the WIRING fixtures above, this skew widens an EARLY LINE by a
    // few characters rather than prepending a whole one: the receiver's own
    // line/column never move, only its BYTE offset does, so the SAME
    // `Position` is valid before and after — completion's live trigger scan
    // (deliberately untouched by the fix) still finds the same `.` both
    // times, isolating the divergence to the downstream entity lookup.
    #[tokio::test]
    async fn member_completion_answers_the_analyzed_snapshot_while_typing() {
        const MEMBER_SOURCE: &str = "struct Widget {\n\tsize: i32,\n}\n\nstruct Container {\n\twidget: Widget,\n}\n\nfun main() {\n\tlet box = Container { widget = Widget { size = 1 } };\n\tbox.widget.size;\n}\n";
        let (service, _socket) = backend();
        let backend = service.inner();
        let uri = uri();
        backend
            .documents
            .insert(uri.clone(), document(MEMBER_SOURCE));
        // Right after `box.widget.`, before `size` — a member trigger on a
        // chained field access, with no typed prefix.
        let position = position_at(MEMBER_SOURCE, "box.widget.size", 11);
        let params = |uri: &Url| CompletionParams {
            text_document_position: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position,
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
            context: None,
        };
        let baseline = backend.completion(params(&uri)).await.expect("completion");
        let labels_of = |response: &Option<CompletionResponse>| match response {
            Some(CompletionResponse::Array(items)) => items
                .iter()
                .map(|item| item.label.clone())
                .collect::<Vec<_>>(),
            other => panic!("the array form is expected, got {other:?}"),
        };
        assert!(
            labels_of(&baseline).contains(&"size".to_string()),
            "the fixture must offer the field: {baseline:?}",
        );
        // Widen the first struct declaration by one character — every byte
        // from `struct Container` onward shifts, but no line moves.
        let edited = MEMBER_SOURCE.replacen("struct Widget", "struct  Widget", 1);
        backend
            .documents
            .get_mut(&uri)
            .expect("open")
            .set_text(&edited);
        {
            let document = backend.documents.get(&uri).expect("open");
            assert_ne!(
                document.analyzed_offset(position),
                document.line_index.offset(position),
                "the fixture must skew the inbound conversion at {position:?}",
            );
        }
        let mid_edit = backend
            .completion(params(&uri))
            .await
            .expect("completion mid-edit");
        assert_eq!(
            labels_of(&baseline),
            labels_of(&mid_edit),
            "the receiver still resolves to Widget from the analyzed snapshot",
        );
    }

    // E52×E53, the union case: code-position `Name::` completion resolves the
    // left segment through the SCOPE CHAIN (`namespace_in_scope`, E53) — an
    // analyzed-space lookup born on a branch that never saw E52's conversion,
    // so their composition is the one place the live offset could leak back
    // in. The fixture's enum lives inside a `mod`, reachable only through the
    // mod's own scope: a skewed live offset resolves the cursor into (or past)
    // the LAST function's scope via `scope_at`'s nearest-before fallback,
    // where `Palette` is not a name at all and the answer collapses to empty.
    #[tokio::test]
    async fn path_completion_answers_the_analyzed_snapshot_while_typing() {
        const PATH_SOURCE: &str = "mod colors {\n\tenum Palette { Red, Blue }\n\tfun inside(): i32 {\n\t\tlet pick = Palette::Red;\n\t\t1\n\t}\n}\n\nfun outside(): i32 {\n\tlet unrelated = 100;\n\tunrelated\n}\n";
        let (service, _socket) = backend();
        let backend = service.inner();
        let uri = uri();
        backend.documents.insert(uri.clone(), document(PATH_SOURCE));
        // Right after `Palette::`, before `Red` — a path trigger inside the mod.
        let position = position_at(PATH_SOURCE, "Palette::Red", 9);
        let params = |uri: &Url| CompletionParams {
            text_document_position: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position,
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
            context: None,
        };
        let baseline = backend.completion(params(&uri)).await.expect("completion");
        let labels_of = |response: &Option<CompletionResponse>| match response {
            Some(CompletionResponse::Array(items)) => items
                .iter()
                .map(|item| item.label.clone())
                .collect::<Vec<_>>(),
            other => panic!("the array form is expected, got {other:?}"),
        };
        assert!(
            labels_of(&baseline).contains(&"Red".to_string()),
            "the fixture must offer the mod-scoped enum's variants: {baseline:?}",
        );
        // Widen the first line by 80 bytes — the cursor's line/column never
        // move, so the live trigger scan still finds the same `::` and the
        // same `Palette`, isolating the divergence to the scope resolution.
        let edited =
            PATH_SOURCE.replacen("mod colors", &format!("mod {}colors", "x".repeat(80)), 1);
        backend
            .documents
            .get_mut(&uri)
            .expect("open")
            .set_text(&edited);
        {
            let document = backend.documents.get(&uri).expect("open");
            assert_ne!(
                document.analyzed_offset(position),
                document.line_index.offset(position),
                "the fixture must skew the inbound conversion at {position:?}",
            );
        }
        let mid_edit = backend
            .completion(params(&uri))
            .await
            .expect("completion mid-edit");
        assert_eq!(
            labels_of(&baseline),
            labels_of(&mid_edit),
            "the mod-scoped namespace still resolves from the analyzed snapshot",
        );
    }

    // E52: the `.`/`?.`/`::` trigger scan itself must stay LIVE — the fix
    // converts only the downstream scope/entity lookups. A `.` typed on a line
    // that exists ONLY in the live buffer (appended after the last analysis
    // landed) must still be recognized as a member trigger and reach the
    // member path, falling back through `same_file_variable` for the receiver
    // (the salvage path `receiver_nominal_id` documents) rather than silently
    // taking the scope-completion branch.
    #[tokio::test]
    async fn completion_after_a_dot_typed_on_a_live_only_line_still_offers_members() {
        const BASE: &str = "struct Widget {\n\tsize: i32,\n}\n\nfun main() {\n\tlet item = Widget { size = 1 };\n}\n";
        let live = BASE.replacen(
            "\tlet item = Widget { size = 1 };\n}\n",
            "\tlet item = Widget { size = 1 };\n\titem.\n}\n",
            1,
        );
        let (service, _socket) = backend();
        let backend = service.inner();
        let uri = uri();
        backend.documents.insert(uri.clone(), document(BASE));
        backend
            .documents
            .get_mut(&uri)
            .expect("open")
            .set_text(&live);
        let position = position_at(&live, "item.\n", 5);
        {
            let document = backend.documents.get(&uri).expect("open");
            assert!(document.is_stale(), "the buffer is ahead of the analysis");
            assert_ne!(
                document.analyzed_text(),
                document.line_index.text(),
                "the `item.` line must exist only in the live text",
            );
        }
        let response = backend
            .completion(CompletionParams {
                text_document_position: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri: uri.clone() },
                    position,
                },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
                context: None,
            })
            .await
            .expect("completion on a live-only line");
        let labels: Vec<String> = match &response {
            Some(CompletionResponse::Array(items)) => {
                items.iter().map(|item| item.label.clone()).collect()
            }
            other => panic!("the array form is expected, got {other:?}"),
        };
        assert!(
            labels.contains(&"size".to_string()),
            "the trigger scan must still find the `.` in the LIVE text and \
             reach the member path: {labels:?}",
        );
        assert!(
            !labels.contains(&"fun".to_string()),
            "a keyword candidate would mean the dispatch fell through to \
             scope completions instead of the member path: {labels:?}",
        );
    }

    // E66 (editing-dx.md §18), at the protocol layer: the `.` after a CALL's
    // closing paren, typed on a line the analysis has not seen. The trigger
    // scan finds the dot in the live text; the receiver — the call's result,
    // which no `expr_types` entry names — is resolved against the ANALYZED
    // snapshot through `to_analyzed_offset`, so the answer is the result
    // type's members and not the callee's signature.
    #[tokio::test]
    async fn completion_after_a_dot_typed_on_a_call_result_offers_its_members() {
        const BASE: &str = "struct Widget {\n\tsize: i32,\n}\n\n\
             fun build(): Widget { Widget { size = 1 } }\n\n\
             fun main() {\n\tlet _w = build();\n}\n";
        let live = BASE.replacen("\tlet _w = build();\n", "\tlet _w = build().\n", 1);
        let (service, _socket) = backend();
        let backend = service.inner();
        let uri = uri();
        backend.documents.insert(uri.clone(), document(BASE));
        backend
            .documents
            .get_mut(&uri)
            .expect("open")
            .set_text(&live);
        let position = position_at(&live, "build().\n", 8);
        {
            let document = backend.documents.get(&uri).expect("open");
            assert!(document.is_stale(), "the buffer is ahead of the analysis");
        }
        let response = backend
            .completion(CompletionParams {
                text_document_position: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri: uri.clone() },
                    position,
                },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
                context: None,
            })
            .await
            .expect("completion after a call");
        let labels: Vec<String> = match &response {
            Some(CompletionResponse::Array(items)) => {
                items.iter().map(|item| item.label.clone()).collect()
            }
            other => panic!("the array form is expected, got {other:?}"),
        };
        assert!(
            labels.contains(&"size".to_string()),
            "the CALL's result type carries the members: {labels:?}",
        );
        assert!(
            !labels.contains(&"build".to_string()),
            "the callee is not the receiver: {labels:?}",
        );
    }

    // E67 (editing-dx.md §18), at the protocol layer: a `.` typed inside an
    // element's opening tag. The head context is read from a raw parse of the
    // LIVE buffer — element syntax is desugared before analysis, so no element
    // ever reaches `program` and the analyzed snapshot cannot answer this —
    // while the `View` methods themselves come from the analyzed program.
    #[tokio::test]
    async fn completion_after_a_dot_in_an_element_head_offers_the_view_methods() {
        const BASE: &str = "import std::web::ui::view;\n\nfun main() {\n\t<div></div>\n}\n";
        let live = BASE.replacen("\t<div></div>\n", "\t<div .></div>\n", 1);
        let (service, _socket) = backend();
        let backend = service.inner();
        let uri = uri();
        backend.documents.insert(uri.clone(), document(BASE));
        backend
            .documents
            .get_mut(&uri)
            .expect("open")
            .set_text(&live);
        let position = position_at(&live, "<div .>", 6);
        {
            let document = backend.documents.get(&uri).expect("open");
            assert!(document.is_stale(), "the buffer is ahead of the analysis");
        }
        let response = backend
            .completion(CompletionParams {
                text_document_position: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri: uri.clone() },
                    position,
                },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
                context: None,
            })
            .await
            .expect("completion in an element head");
        let labels: Vec<String> = match &response {
            Some(CompletionResponse::Array(items)) => {
                items.iter().map(|item| item.label.clone()).collect()
            }
            other => panic!("the array form is expected, got {other:?}"),
        };
        assert!(
            labels.contains(&"bind_text".to_string()) && labels.contains(&"text".to_string()),
            "the View chain's methods: {labels:?}",
        );
        assert!(
            !labels.contains(&"attributes".to_string()),
            "a View FIELD is not a chain link: {labels:?}",
        );
        assert!(
            !labels.contains(&"fun".to_string()),
            "a keyword candidate would mean the head context was missed: {labels:?}",
        );
    }

    // S4, pin 12: an analysis that finishes AFTER the document was closed is
    // dropped. Re-inserting it would resurrect a closed buffer — diagnostics
    // reappearing with no document behind them and nothing left to clear them,
    // since `did_close` has already run its clear.
    #[test]
    fn an_analysis_that_finishes_after_a_close_is_dropped() {
        let documents: DashMap<Url, Document> = DashMap::new();
        assert!(
            !land(&documents, &uri(), document(SOURCE)),
            "nothing to land onto",
        );
        assert!(
            documents.is_empty(),
            "the closed document is not resurrected"
        );
    }

    // …while an analysis OF the live text lands: the freshest possible answer,
    // adopted.
    #[test]
    fn an_analysis_of_the_live_text_lands() {
        let documents: DashMap<Url, Document> = DashMap::new();
        let uri = uri();
        documents.insert(uri.clone(), document(SOURCE));
        documents.get_mut(&uri).expect("open").set_text(EDITED);
        assert!(land(&documents, &uri, document(EDITED)));
        let document = documents.get(&uri).expect("still open");
        assert_eq!(document.analyzed_text(), EDITED, "the analysis is adopted");
        assert!(!document.is_stale());
    }

    // S4's ordering half: two analyses of one document can be in flight at once
    // (the debounce generation is only checked before an analysis STARTS), and
    // the OLDER one can finish second. Landing it would regress the analyzed
    // snapshot underneath the newer one and leave the document stuck stale —
    // answers in last-keystroke-but-one coordinates and every rename refused —
    // with nothing scheduled to heal it until the next keystroke. So a result
    // for a text that is no longer the live one is dropped: whatever made the
    // live text move on has its own debounced task (or already landed).
    #[test]
    fn a_stale_analysis_finishing_out_of_order_is_dropped() {
        let documents: DashMap<Url, Document> = DashMap::new();
        let uri = uri();
        documents.insert(uri.clone(), document(SOURCE));
        // The user types EDITED; its analysis (the newer one) lands first…
        documents.get_mut(&uri).expect("open").set_text(EDITED);
        assert!(land(&documents, &uri, document(EDITED)));
        // …and the analysis of the ORIGINAL text (started earlier, finished
        // later) arrives afterwards.
        assert!(
            !land(&documents, &uri, document(SOURCE)),
            "an out-of-order result is dropped",
        );
        let document = documents.get(&uri).expect("still open");
        assert_eq!(
            document.analyzed_text(),
            EDITED,
            "the newer snapshot is not regressed",
        );
        assert!(
            !document.is_stale(),
            "the document does not get stuck refusing renames",
        );
    }

    // The mid-burst variant of the same rule: the buffer has already moved past
    // the text this analysis consumed, so it is dropped even though it is newer
    // than the ADOPTED snapshot — the keystroke that moved the buffer has its
    // own debounced task, and adopting here would still leave the document
    // stale. The analyzed snapshot only ever advances to the live text.
    #[test]
    fn an_analysis_the_buffer_has_moved_past_is_dropped() {
        let documents: DashMap<Url, Document> = DashMap::new();
        let uri = uri();
        documents.insert(uri.clone(), document(SOURCE));
        documents
            .get_mut(&uri)
            .expect("open")
            .set_text("fun main() {\n\tlet value = 2;\n}\n");
        assert!(
            !land(&documents, &uri, document(EDITED)),
            "EDITED is not the live text",
        );
        let document = documents.get(&uri).expect("still open");
        assert_eq!(
            document.text, "fun main() {\n\tlet value = 2;\n}\n",
            "the live edit is kept",
        );
        assert_eq!(
            document.analyzed_text(),
            SOURCE,
            "the snapshot stays consistent at the last adopted analysis",
        );
    }

    // E117, the ghost diagnostic. The two guards above are both text
    // comparisons, and text is exactly what a DEPENDENT's buffer does not
    // change: an edit in a module it imports leaves this file byte-identical,
    // so both of its in-flight analyses match the live text and both land — in
    // whichever order they finish. The one that read the module mid-edit could
    // therefore land, and publish, after the one that read it restored, which
    // is the error that flashes back after a comment/uncomment round trip. The
    // world revision each analysis READ is what separates them.
    #[test]
    fn an_analysis_of_an_older_world_is_dropped_though_its_text_still_matches() {
        let documents: DashMap<Url, Document> = DashMap::new();
        let uri = uri();
        documents.insert(uri.clone(), document(SOURCE));
        // The analysis that read the RESTORED world finishes first.
        let mut newer = document(SOURCE);
        newer.stamp_analysis(5);
        assert!(land(&documents, &uri, newer), "the later world lands");
        // The one that read the module mid-edit finishes second.
        let mut older = document(SOURCE);
        older.stamp_analysis(3);
        assert!(
            !land(&documents, &uri, older),
            "an older world is dropped even though the buffer never moved",
        );
        assert_eq!(
            documents.get(&uri).expect("still open").analysis_revision(),
            5,
            "the adopted snapshot is not regressed to the superseded world",
        );
    }

    // …and the ordering is STRICT on older only: two analyses stamped with the
    // same world say the same thing, and a dependents' sweep legitimately
    // re-runs a document within one world. Dropping an equal stamp would make
    // that sweep a no-op and leave the dependent's diagnostics stale.
    #[test]
    fn an_analysis_of_the_same_world_still_lands() {
        let documents: DashMap<Url, Document> = DashMap::new();
        let uri = uri();
        let mut opened = document(SOURCE);
        opened.stamp_analysis(4);
        documents.insert(uri.clone(), opened);
        let mut resweep = document(SOURCE);
        resweep.stamp_analysis(4);
        assert!(land(&documents, &uri, resweep));
    }
}

/// kolt.local 034: the cross-document reach of references and rename at the
/// HANDLER level. The union itself is pinned on `Document` (references.rs);
/// these pin that the handlers actually hand every open document to it — a
/// handler that quietly answers from one program alone reddens here while the
/// document pins stay green.
#[cfg(test)]
mod cross_document_reach_tests {
    use super::*;
    use crate::document::tests::{analyze_workspace, std_root};
    use snapshot_consistency_tests::{backend, rename_params};

    const LIBRARY: &str = "struct Point {\n\tx: i32,\n}\n";
    const APPLICATION: &str =
        "import pkg::library::Point;\n\nfun main(): i32 {\n\tlet p = Point { x = 1 };\n\tp.x\n}\n";

    /// `library.vl` (the definer) and `application.vl` (its importer), both
    /// open on one backend. Returns the temp dir and each file's URI.
    fn open_pair(backend: &Backend) -> (std::path::PathBuf, Url, Url) {
        let (dir, library_document) =
            analyze_workspace(&[("library.vl", LIBRARY), ("application.vl", APPLICATION)]);
        let application_path = dir.join("application.vl");
        let application_document = Document::analyze(APPLICATION, &std_root(), &application_path);
        let library_uri = Url::from_file_path(dir.join("library.vl")).expect("an absolute path");
        let application_uri = Url::from_file_path(&application_path).expect("an absolute path");
        backend
            .documents
            .insert(library_uri.clone(), library_document);
        backend
            .documents
            .insert(application_uri.clone(), application_document);
        (dir, library_uri, application_uri)
    }

    /// Inside `Point` on line 0 of `library.vl` (`struct Point {`).
    fn declaration_position() -> Position {
        Position::new(0, 9)
    }

    #[tokio::test]
    async fn find_references_reaches_the_open_files_that_import_the_definer() {
        let (service, _socket) = backend();
        let backend = service.inner();
        let (dir, library_uri, application_uri) = open_pair(backend);
        let locations = backend
            .references(ReferenceParams {
                text_document_position: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier {
                        uri: library_uri.clone(),
                    },
                    position: declaration_position(),
                },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
                context: ReferenceContext {
                    include_declaration: true,
                },
            })
            .await
            .expect("references answers")
            .expect("an answer for an open document");
        let count = |uri: &Url| {
            locations
                .iter()
                .filter(|location| location.uri == *uri)
                .count()
        };
        assert_eq!(
            count(&library_uri),
            1,
            "the declaration, exactly once: {locations:?}",
        );
        assert_eq!(
            count(&application_uri),
            2,
            "the import leaf and the constructor: {locations:?}",
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rename_at_a_definition_rewrites_the_open_files_that_import_it() {
        let (service, _socket) = backend();
        let backend = service.inner();
        let (dir, library_uri, application_uri) = open_pair(backend);
        let edit = backend
            .rename(rename_params(&library_uri, declaration_position()))
            .await
            .expect("the rename answers")
            .expect("`Point` is renameable");
        let changes = edit.changes.expect("per-file edits");
        assert_eq!(changes[&library_uri].len(), 1, "the declaration");
        assert_eq!(
            changes[&application_uri].len(),
            2,
            "the import leaf and the constructor",
        );
        // Every edit replaces exactly the identifier, in each file's own text.
        for (uri, edits) in &changes {
            let text = if *uri == library_uri {
                LIBRARY
            } else {
                APPLICATION
            };
            let index = LineIndex::new(text);
            for edit in edits {
                let start = index.offset(edit.range.start);
                let end = index.offset(edit.range.end);
                assert_eq!(&text[start..end], "Point", "in {uri}");
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// The retained-world byte budget knob (M24), read once at server start and
/// named beside the other `VILAN_*` instruments (`VILAN_PHASE_TIMING`,
/// `VILAN_LEAK_REPORT`, `VILAN_LEAK_SOAK_WINDOW`): the value is MEBIBYTES,
/// because that is the unit anyone reasoning about a language server's
/// footprint reaches for, and `0` is honoured as "retain nothing but the
/// world just stored" rather than rejected — a legitimate way to take the
/// cache out of a measurement.
///
/// The default lives in the compiler (`BASE_CACHE_DEFAULT_BUDGET`), so a
/// front end that never sets it gets the bound anyway. A value that does not
/// parse is a typo, not a policy: it is reported on stderr and the default
/// stands.
///
/// M50: the number here is MEBIBYTES OF MEMORY, and the cache's own budget is
/// spent in the currency its retained-bytes counter records — 24× smaller.
/// `base_cache_budget_for_resident` is the one conversion between them; before
/// it, this knob set a bound 24× looser than the number it printed.
const BASE_CACHE_BUDGET_ENV: &str = "VILAN_BASE_CACHE_BUDGET_MIB";

fn apply_base_cache_budget_from_env() {
    let Ok(value) = std::env::var(BASE_CACHE_BUDGET_ENV) else {
        return;
    };
    let value = value.trim();
    if value.is_empty() {
        return;
    }
    match value.parse::<usize>() {
        Ok(mebibytes) => {
            let bytes = mebibytes.saturating_mul(1024 * 1024);
            let recorded = vilan_core::analyzer::base_cache_budget_for_resident(bytes);
            vilan_core::analyzer::set_base_cache_budget(recorded);
            eprintln!(
                "[vilan lsp] base-cache budget set to {mebibytes} MiB resident \
                 ({recorded} recorded bytes)"
            );
        }
        Err(_) => eprintln!(
            "[vilan lsp] ignoring {BASE_CACHE_BUDGET_ENV}={value:?}: expected a whole number of \
             mebibytes; the default of {} MiB stands",
            vilan_core::analyzer::BASE_CACHE_RESIDENT_BUDGET / (1024 * 1024),
        ),
    }
}

/// M24: the budget knob is read once, in mebibytes, and a typo does not
/// silently reconfigure the cache.
#[cfg(test)]
mod base_cache_budget_knob {
    /// Sets or clears the knob for the duration of one assertion. The whole
    /// process belongs to this test under nextest, so the environment is not
    /// shared with anything.
    fn with_knob(value: Option<&str>, body: impl FnOnce()) {
        // SAFETY: nextest runs each test in its own process, and nothing else
        // in this one reads the environment concurrently.
        unsafe {
            match value {
                Some(value) => std::env::set_var(super::BASE_CACHE_BUDGET_ENV, value),
                None => std::env::remove_var(super::BASE_CACHE_BUDGET_ENV),
            }
        }
        body();
        // SAFETY: as above.
        unsafe { std::env::remove_var(super::BASE_CACHE_BUDGET_ENV) };
    }

    #[test]
    fn the_budget_knob_reads_mebibytes_and_a_typo_leaves_the_default() {
        let default = vilan_core::analyzer::BASE_CACHE_DEFAULT_BUDGET;
        vilan_core::analyzer::set_base_cache_budget(default);

        with_knob(None, || {
            super::apply_base_cache_budget_from_env();
            assert_eq!(
                vilan_core::analyzer::base_cache_budget(),
                default,
                "an unset knob leaves the compiler's default in force"
            );
        });

        with_knob(Some("7"), || {
            super::apply_base_cache_budget_from_env();
            assert_eq!(
                vilan_core::analyzer::base_cache_budget(),
                vilan_core::analyzer::base_cache_budget_for_resident(7 * 1024 * 1024),
                "the knob is read in MEBIBYTES of memory, and converted into the \
                 currency the budget is spent in (M50)"
            );
        });

        vilan_core::analyzer::set_base_cache_budget(default);
        with_knob(Some("512MiB"), || {
            super::apply_base_cache_budget_from_env();
            assert_eq!(
                vilan_core::analyzer::base_cache_budget(),
                default,
                "a value that does not parse is a typo, not a policy"
            );
        });

        with_knob(Some("0"), || {
            super::apply_base_cache_budget_from_env();
            assert_eq!(
                vilan_core::analyzer::base_cache_budget(),
                0,
                "zero is honoured — a legitimate way to take the cache out of \
                 a measurement"
            );
        });

        vilan_core::analyzer::set_base_cache_budget(default);
    }
}

#[tokio::main]
async fn main() {
    // E229: the one flag. Anything else on the command line is left to the
    // client that spawned the server (VS Code passes `--stdio` to some
    // servers; this one reads stdio regardless).
    if std::env::args()
        .skip(1)
        .any(|argument| argument == "--version")
    {
        println!("{}", version_line());
        return;
    }
    // N176: one malloc arena, not eight per core (glibc only).
    memory::limit_arenas();
    apply_base_cache_budget_from_env();
    // std-prefix P2: a world this server must BUILD (an S1 hot-set or
    // canonical miss — a keystroke in another file, a pause's union leg)
    // takes std from the prefix the session's entries pin, instead of
    // draining it again. `VILAN_STD_PREFIX=off` turns it off.
    vilan_core::incremental::set_std_prefix_layering_default(true);
    // std-prefix P3: the std-only prefix a cold start would build is loaded
    // from `~/.vilan/cache/worlds` when a process already wrote it there, and
    // written there when none has. `VILAN_WORLD_CACHE=off|<dir>` overrides.
    vilan_core::incremental::set_world_cache_default(Some(
        vilan_embedded::default_world_cache_root(),
    ));
    let stdin = tokio::io::stdin();
    let stdout = tokio::io::stdout();
    // E222: the one custom request, beside the standard surface.
    let (service, socket) = LspService::build(|client| Backend {
        client,
        documents: Arc::new(DashMap::new()),
        semantic_token_cache: Arc::new(DashMap::new()),
        manifests: Arc::new(DashMap::new()),
        publish_state: Arc::new(std::sync::Mutex::new(PublishState::new())),
        schedule: Arc::new(Schedule::default()),
        analyses: Arc::new(session_trace::AnalysisTally::default()),
        line_indices: Arc::new(DashMap::new()),
        config: Arc::new(std::sync::RwLock::new(Config::default())),
        snippet_support: Arc::new(AtomicBool::new(false)),
        revision: Arc::new(AtomicU64::new(0)),
        publish_gate: Arc::new(tokio::sync::Mutex::new(())),
        package_unions: Arc::new(DashMap::new()),
        package_revision: Arc::new(DashMap::new()),
        union_tokens: Arc::new(DashMap::new()),
        entry_legs: Arc::new(DashMap::new()),
        worlds: Arc::new(DashMap::new()),
        reference_worlds: Arc::new(DashMap::new()),
        focus: Arc::new(std::sync::Mutex::new(Vec::new())),
        edited: Arc::new(std::sync::Mutex::new(None)),
        formatting_declines: Arc::new(DashMap::new()),
    })
    .custom_method(OPENS_A_GENERIC_LIST, Backend::opens_a_generic_list)
    .custom_method(ANALYSIS_PLATFORM, Backend::analysis_platform)
    .finish();
    Server::new(stdin, stdout, socket).serve(service).await;
}

/// B39b: the delta path's protocol contract — a full answer carries a
/// `result_id`, a delta request echoing it gets EDITS (zero for an unchanged
/// document), and an unknown baseline re-synchronizes with a full stream.
/// E222: a client that pairs `<` itself declares it, and the server then
/// answers the QUESTION and stops placing the `>` — while every other client
/// keeps today's `onTypeFormatting` edit. Driven through the real `Backend`,
/// because the stand-down is the handler's, not the document's.
#[cfg(test)]
mod generic_pairing_tests {
    use super::snapshot_consistency_tests::backend;
    use super::*;
    use crate::document::tests::std_root;

    /// `List<` just typed: the caret one past the `<`, on line 1.
    const TYPED: &str = "fun main() {\n\tlet xs: List<\n}\n";
    /// The caret sits after `\tlet xs: List<` — fourteen characters in.
    const CARET: Position = Position {
        line: 1,
        character: 14,
    };

    fn open(backend: &Backend, text: &str) -> Url {
        let uri = Url::parse("file:///pairing/main.vl").expect("a url");
        backend.documents.insert(
            uri.clone(),
            Document::analyze(text, &std_root(), Path::new("pairing.vl")),
        );
        uri
    }

    fn typed_params(uri: &Url, ch: &str) -> DocumentOnTypeFormattingParams {
        DocumentOnTypeFormattingParams {
            text_document_position: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: CARET,
            },
            ch: ch.to_string(),
            options: FormattingOptions {
                tab_size: 4,
                insert_spaces: false,
                ..Default::default()
            },
        }
    }

    fn declare(backend: &Backend, settings: serde_json::Value) {
        *backend
            .config
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Config::from_settings(&settings);
    }

    #[tokio::test]
    async fn a_client_that_declares_nothing_keeps_the_on_type_edit() {
        let (service, _socket) = backend();
        let backend = service.inner();
        let uri = open(backend, TYPED);
        let edits = backend
            .on_type_formatting(typed_params(&uri, "<"))
            .await
            .expect("answers")
            .expect("the `>` for `List<`");
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].new_text, ">");
        assert_eq!(edits[0].range, Range::new(CARET, CARET));
    }

    #[tokio::test]
    async fn a_client_that_closes_generics_itself_gets_no_on_type_edit() {
        let (service, _socket) = backend();
        let backend = service.inner();
        let uri = open(backend, TYPED);
        declare(
            backend,
            serde_json::json!({ "autoClosing": { "generics": true } }),
        );
        assert_eq!(
            backend
                .on_type_formatting(typed_params(&uri, "<"))
                .await
                .expect("answers"),
            None,
            "the client places the `>` itself; a second one from here is the \
             character it swallows once and the author deletes by hand"
        );
        // …and a client that turns its override OFF (the setting, live) gets
        // the edit back.
        declare(
            backend,
            serde_json::json!({ "vilan": { "autoClosing": { "generics": false } } }),
        );
        assert!(
            backend
                .on_type_formatting(typed_params(&uri, "<"))
                .await
                .expect("answers")
                .is_some()
        );
    }

    /// E214: the server's half of the setting's OFF position — `<` is what
    /// VS Code sends `onTypeFormatting` for, so with the client's override
    /// absent the server still places the `>`.
    #[test]
    fn the_on_type_trigger_is_the_generic_open() {
        let on_type = server_capabilities()
            .document_on_type_formatting_provider
            .expect("onTypeFormatting is advertised");
        assert_eq!(on_type.first_trigger_character, "<");
    }

    #[tokio::test]
    async fn the_question_is_the_on_type_rule() {
        let (service, _socket) = backend();
        let backend = service.inner();
        // Declared or not, the question answers — it is the client's to ask.
        declare(
            backend,
            serde_json::json!({ "autoClosing": { "generics": true } }),
        );
        for (text, position, expected) in [
            (TYPED, CARET, true),
            // The comparison the whole item turns on.
            (
                "fun main() {\n\tlet a = 1;\n\tlet _c = a <\n}\n",
                Position::new(2, 13),
                false,
            ),
            // A declaration's own list, which the program cannot know yet.
            ("struct Pair<\n", Position::new(0, 12), true),
        ] {
            let uri = open(backend, text);
            let answer = backend
                .opens_a_generic_list(TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri },
                    position,
                })
                .await
                .expect("answers");
            assert_eq!(answer, expected, "{text:?}");
        }
    }

    /// F27 R1/R6: the status line's request answers from the document's last
    /// analysis, and `null` for a document the server does not have.
    #[tokio::test]
    async fn the_status_lines_request_names_the_platform_and_why() {
        let (service, _socket) = backend();
        let backend = service.inner();
        let uri = open(
            backend,
            "[platform(\"browser\")] mod self;\n\nfun main() {}\n",
        );
        let answer = backend
            .analysis_platform(TextDocumentIdentifier { uri })
            .await
            .expect("answers")
            .expect("an analysed document");
        assert_eq!(answer["platform"], "browser");
        assert_eq!(answer["kind"], "declared");
        assert_eq!(answer["reason"], "it declares `[platform(\"browser\")]`");
        let nothing = backend
            .analysis_platform(TextDocumentIdentifier {
                uri: Url::parse("file:///nowhere.vl").expect("a url"),
            })
            .await
            .expect("answers");
        assert_eq!(nothing, None);
    }

    #[tokio::test]
    async fn an_unknown_document_answers_no() {
        let (service, _socket) = backend();
        let answer = service
            .inner()
            .opens_a_generic_list(TextDocumentPositionParams {
                text_document: TextDocumentIdentifier {
                    uri: Url::parse("file:///nowhere.vl").expect("a url"),
                },
                position: Position::new(0, 0),
            })
            .await
            .expect("answers");
        assert!(!answer, "no document, no `>`");
    }
}

#[cfg(test)]
mod semantic_token_delta_protocol_tests {
    use super::snapshot_consistency_tests::{SOURCE, backend, open_with_live_edit};
    use super::*;

    fn full_params(uri: &Url) -> SemanticTokensParams {
        SemanticTokensParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        }
    }

    fn delta_params(uri: &Url, previous: &str) -> SemanticTokensDeltaParams {
        SemanticTokensDeltaParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            previous_result_id: previous.to_string(),
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        }
    }

    #[tokio::test]
    async fn a_full_answer_carries_an_id_and_its_delta_is_empty_when_nothing_moved() {
        let (service, _socket) = backend();
        let backend = service.inner();
        let uri = open_with_live_edit(backend, SOURCE);

        let full = backend
            .semantic_tokens_full(full_params(&uri))
            .await
            .unwrap()
            .expect("tokens for an analyzed document");
        let SemanticTokensResult::Tokens(tokens) = full else {
            panic!("expected a token stream");
        };
        assert!(!tokens.data.is_empty(), "the fixture has names to paint");
        let id = tokens.result_id.expect("full now carries a result id");

        let delta = backend
            .semantic_tokens_full_delta(delta_params(&uri, &id))
            .await
            .unwrap()
            .expect("a delta answer");
        match delta {
            SemanticTokensFullDeltaResult::TokensDelta(delta) => {
                assert!(delta.edits.is_empty(), "nothing moved, nothing shipped");
                assert!(delta.result_id.is_some(), "the chain continues");
            }
            other => panic!("expected a delta, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn an_unknown_baseline_resynchronizes_with_a_full_stream() {
        let (service, _socket) = backend();
        let backend = service.inner();
        let uri = open_with_live_edit(backend, SOURCE);

        let answer = backend
            .semantic_tokens_full_delta(delta_params(&uri, "never-issued"))
            .await
            .unwrap()
            .expect("an answer either way");
        match answer {
            SemanticTokensFullDeltaResult::Tokens(tokens) => {
                assert!(!tokens.data.is_empty());
                assert!(tokens.result_id.is_some(), "the resync starts a chain");
            }
            other => panic!("expected a full resync, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_range_request_answers_only_its_lines() {
        let (service, _socket) = backend();
        let backend = service.inner();
        let uri = open_with_live_edit(backend, SOURCE);

        let whole = backend
            .semantic_tokens_range(SemanticTokensRangeParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                range: Range::new(Position::new(0, 0), Position::new(99, 0)),
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            })
            .await
            .unwrap()
            .expect("tokens");
        let SemanticTokensRangeResult::Tokens(whole) = whole else {
            panic!("expected tokens");
        };
        let first_line_only = backend
            .semantic_tokens_range(SemanticTokensRangeParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                range: Range::new(Position::new(0, 0), Position::new(0, 99)),
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            })
            .await
            .unwrap()
            .expect("tokens");
        let SemanticTokensRangeResult::Tokens(first_line_only) = first_line_only else {
            panic!("expected tokens");
        };
        assert!(
            first_line_only.data.len() < whole.data.len(),
            "a one-line window must answer fewer tokens than the document ({} vs {})",
            first_line_only.data.len(),
            whole.data.len()
        );
        assert!(
            first_line_only
                .data
                .iter()
                .all(|token| token.delta_line == 0),
            "everything answered sits on the requested line"
        );
    }
}

/// E122: `semantic_tokens_range` — the request an editor sends most, because it
/// is the VIEWPORT one — used to compute the whole file's token stream and then
/// filter it by line, so twenty visible lines cost exactly what the whole file
/// cost (12.2 ms on kolt's `views.vl`, `proposal/editor-latency.md` §1.6).
///
/// E121's keystroke path moved `full` and the delta onto the analysis's own
/// capture and left THIS request on the walk, so the cost survived the
/// keystroke path intact: on the merged tree, before this fold, the gate below
/// read **0.851×** (20 lines 1752.71 ms, whole file 2059.89 ms of thread CPU
/// over 40 rounds, 12,000 tokens, loadavg 1.29). The request now SLICES E121's
/// capture (`LandedSnapshot::tokens`) through the line index built beside it
/// when the analysis landed — one capture, one invalidation point
/// (`Document::adopt_analysis`), no second memo of the same tokens.
///
/// E125 then moved the request's COORDINATES: it now answers through the same
/// two-sided anchor `full` does, so a viewport is the window of `full`'s own
/// stream instead of a second picture positioned against the analyzed snapshot.
///
/// Four pins over three halves of the claim. The answer did not change:
/// byte-identical to the filter it replaces over every window shape, and
/// byte-identical across an adoption that retains B38's salvage tail — the one
/// shape a single analysis cannot reach, and the one the fold had to repair to
/// serve `full` and `range` from a single capture. The answer FOLLOWS THE
/// BUFFER: a viewport below an unlanded edit is `full`'s window byte for byte,
/// and is not what the pre-E125 mechanism answered. And the cost follows the
/// WINDOW rather than the file.
#[cfg(test)]
mod semantic_token_range_cost_tests {
    use super::snapshot_consistency_tests::backend;
    use super::*;
    use crate::document::tests::std_root;

    /// A module of `functions` four-line functions — the synthetic series
    /// `editor-latency.md` §1.4 scales with, in one file, so the token stream
    /// is large and the viewport is a fixed twenty lines of it.
    fn synthetic_module(functions: usize) -> String {
        let mut text = String::with_capacity(functions * 60);
        for index in 0..functions {
            text.push_str(&format!(
                "fun subject_{index}(input: i32): i32 {{\n\tlet doubled = input + input;\n\tdoubled\n}}\n"
            ));
        }
        text
    }

    fn open(backend: &Backend, text: &str) -> Url {
        let uri = Url::parse("file:///range/subject.vl").expect("a url");
        backend.documents.insert(
            uri.clone(),
            Document::analyze(text, &std_root(), Path::new("subject.vl")),
        );
        uri
    }

    async fn range(backend: &Backend, uri: &Url, first: u32, last: u32) -> Vec<SemanticToken> {
        let answer = backend
            .semantic_tokens_range(SemanticTokensRangeParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                range: Range::new(Position::new(first, 0), Position::new(last, 0)),
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            })
            .await
            .unwrap()
            .expect("a range answer");
        let SemanticTokensRangeResult::Tokens(tokens) = answer else {
            panic!("expected tokens");
        };
        tokens.data
    }

    /// The calling thread's CPU time — the cycles it was actually given, not
    /// the time that passed (backlog M15, `perf_baseline.rs`'s clock). A ratio
    /// on wall clock is a claim about the compiler only on an idle machine, and
    /// this one is gated on a box that runs a dozen lanes at once.
    #[cfg(unix)]
    fn thread_cpu_now() -> Option<Duration> {
        let mut timespec = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `clock_gettime` writes the `timespec` we hand it and reads
        // nothing else; the pointer is to a live local.
        let result = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut timespec) };
        (result == 0).then(|| {
            Duration::new(
                timespec.tv_sec.max(0) as u64,
                timespec.tv_nsec.clamp(0, 999_999_999) as u32,
            )
        })
    }

    /// Every other host: no thread CPU clock, so the gate below says so and
    /// asserts nothing rather than asserting on wall time.
    #[cfg(not(unix))]
    fn thread_cpu_now() -> Option<Duration> {
        None
    }

    fn loadavg_1m() -> String {
        std::fs::read_to_string("/proc/loadavg")
            .ok()
            .and_then(|text| text.split_whitespace().next().map(str::to_string))
            .unwrap_or_else(|| "?".to_string())
    }

    /// Half one: the answer is unchanged. The expected stream is written the
    /// way the handler used to compute it — the WHOLE stream, filtered by the
    /// start line of each token, then encoded — so this compares the slice
    /// against the filter it replaced, byte for byte, over windows that start
    /// mid-file, end past the end, land on a line with no tokens, and cover
    /// everything.
    #[tokio::test]
    async fn a_window_answers_byte_for_byte_what_filtering_the_full_stream_answers() {
        let (service, _socket) = backend();
        let backend = service.inner();
        let text = synthetic_module(40);
        let uri = open(backend, &text);

        for (first, last) in [(0, 0), (0, 19), (7, 7), (12, 31), (100, 400), (0, 100_000)] {
            let sliced = range(backend, &uri, first, last).await;
            let expected = {
                let document = backend.documents.get(&uri).expect("open");
                let index = document.analyzed_index();
                let filtered: Vec<_> = document
                    .semantic_tokens()
                    .into_iter()
                    .filter(|(span, _, _)| {
                        let line = index.range(span).start.line;
                        line >= first && line <= last
                    })
                    .collect();
                encode_semantic_tokens(&filtered, index)
            };
            assert_eq!(
                sliced, expected,
                "lines {first}..={last}: the slice and the filter must answer identically",
            );
        }
        // Non-vacuous: the windows above are not all the same answer.
        let narrow = range(backend, &uri, 0, 3).await;
        let whole = range(backend, &uri, 0, 100_000).await;
        assert!(
            !narrow.is_empty() && narrow.len() < whole.len(),
            "the fixture must have tokens inside AND outside the narrow window \
             ({} vs {})",
            narrow.len(),
            whole.len(),
        );
    }

    /// The same equality through the shape the handler cannot reach by
    /// analyzing once: a document that has ADOPTED a truncating analysis and
    /// is serving B38's salvage tail. The tail is folded into the capture at
    /// adoption (`Document::adopt_analysis`), so the slice covers it; without
    /// that fold the handler would answer nothing below the break while the
    /// filter answered the salvaged tokens.
    #[tokio::test]
    async fn a_window_answers_the_filter_across_a_salvaged_adoption() {
        let (service, _socket) = backend();
        let backend = service.inner();
        let whole = "fun alpha() {\n\tlet a = 1;\n}\nfun omega() {\n\tlet zeta = 9;\n}\n";
        // An unterminated interpolated triple-quoted string: the lexer stops
        // there, so the analysis is truncated to a prefix and the byte-identical
        // tail below it is what B38 retains.
        let broken = "fun alpha() {\n\tlet a = i\"\"\";\n}\nfun omega() {\n\tlet zeta = 9;\n}\n";
        let uri = open(backend, whole);
        {
            let mut document = backend.documents.get_mut(&uri).expect("open");
            document.adopt_analysis(Document::analyze(
                broken,
                &std_root(),
                Path::new("subject.vl"),
            ));
            // The state a server is actually in once that analysis lands: the
            // buffer holds the text it ran on. E125 answers a viewport against
            // the LIVE buffer, so leaving the document with `whole` in it and
            // `broken` analyzed would compare a live answer with an analyzed
            // filter — a difference about the ANCHOR, which is the next pin's
            // subject, not this one's. Here the two coincide and the equality
            // is about the salvage fold alone.
            document.set_text(broken);
        }

        for (first, last) in [(0, 0), (4, 4), (3, 5), (0, 100_000)] {
            let sliced = range(backend, &uri, first, last).await;
            let expected = {
                let document = backend.documents.get(&uri).expect("open");
                let index = document.analyzed_index();
                let filtered: Vec<_> = document
                    .semantic_tokens()
                    .into_iter()
                    .filter(|(span, _, _)| {
                        let line = index.range(span).start.line;
                        line >= first && line <= last
                    })
                    .collect();
                encode_semantic_tokens(&filtered, index)
            };
            assert_eq!(
                sliced, expected,
                "lines {first}..={last}: the slice and the filter must answer \
                 identically across a salvaged adoption",
            );
        }
        // Non-vacuous: line 4 is `let zeta = 9;`, below the break, and it is
        // ANSWERED — that is the salvage this pin is about.
        assert!(
            !range(backend, &uri, 4, 4).await.is_empty(),
            "the salvaged tail line must still be painted, or the equality \
             above holds because both sides are empty",
        );
    }

    /// E125: a viewport answered after an UNLANDED EDIT ABOVE IT agrees with
    /// `semanticTokens/full`'s own window, byte for byte.
    ///
    /// This is the drift the keystroke path exists to remove, on the request an
    /// editor sends most. `full` re-serves the landed capture through the
    /// two-sided anchor, so it is positioned against the buffer on screen;
    /// `range` sliced the same capture by ANALYZED line and encoded it against
    /// the analyzed index, so every token below an inserted line was painted
    /// one line high until the next analysis landed. Two requests, one
    /// capture, two pictures.
    ///
    /// The edit is a whole line inserted inside a function BODY, which is the
    /// shape the anchor is built for: the declaration-shape stamp does not
    /// move, so the verdict is `Exact` and the landed classification below the
    /// edit is still true — it has only moved down a line.
    ///
    /// **Non-vacuous by construction**: the pre-E125 mechanism is computed
    /// beside the answer (the capture sliced by analyzed line, encoded against
    /// the analyzed index) and asserted to DIFFER. If the anchor ever became a
    /// no-op here, that assertion reds before the equality does.
    #[tokio::test]
    async fn a_viewport_follows_an_unlanded_edit_above_it() {
        const FUNCTIONS: usize = 40;
        // The viewport, in LIVE lines — far enough below the edit that every
        // token in it comes from the anchor's TAIL.
        const FIRST: u32 = 100;
        const LAST: u32 = 119;

        let (service, _socket) = backend();
        let backend = service.inner();
        let analyzed = synthetic_module(FUNCTIONS);
        let uri = open(backend, &analyzed);
        // One line typed into the FIRST function's body, above the viewport.
        let live = analyzed.replacen(
            "\tlet doubled = input + input;\n",
            "\tlet doubled = input + input;\n\tlet spare = input;\n",
            1,
        );
        assert_eq!(
            live.lines().count(),
            analyzed.lines().count() + 1,
            "the edit must add exactly one line above the viewport",
        );
        backend
            .documents
            .get_mut(&uri)
            .expect("open")
            .set_text(&live);

        let sliced = range(backend, &uri, FIRST, LAST).await;
        let (full_window, stale_mechanism) = {
            let document = backend.documents.get(&uri).expect("open");
            let live_index = &document.line_index;
            let window: Vec<_> = document
                .keystroke_tokens(false)
                .into_iter()
                .filter(|(span, ..)| {
                    let line = live_index.range(span).start.line;
                    (FIRST..=LAST).contains(&line)
                })
                .collect();
            // The pre-E125 mechanism, written the way its own pins write it:
            // the capture selected by ANALYZED line and encoded against the
            // analyzed index.
            let analyzed_index = document.analyzed_index();
            let stale: Vec<_> = document
                .semantic_tokens()
                .into_iter()
                .filter(|(span, ..)| {
                    let line = analyzed_index.range(span).start.line;
                    (FIRST..=LAST).contains(&line)
                })
                .collect();
            (
                encode_semantic_tokens(&window, live_index),
                encode_semantic_tokens(&stale, analyzed_index),
            )
        };
        assert!(
            !sliced.is_empty(),
            "the viewport must hold tokens, or the equality below is vacuous",
        );
        assert_eq!(
            sliced, full_window,
            "a viewport after an unlanded edit above it must be exactly \
             `full`'s window — one capture, one picture (E125)",
        );
        assert_ne!(
            sliced, stale_mechanism,
            "the pre-E125 mechanism — the capture sliced by ANALYZED line — \
             answered the same bytes here, so this pin proves nothing about \
             the anchor",
        );
    }

    /// Half two: the cost follows the window. Same handler, same document, same
    /// warm stream — only the window differs, and a twenty-line viewport must
    /// cost a small fraction of the whole file.
    ///
    /// Non-vacuous, measured on both sides of the fold on the MERGED tree:
    /// planting the pre-fold mechanism — the walk plus a per-token line
    /// filter, which is what E121's keystroke path left this one request on —
    /// reads **0.851×** (20 lines 1752.71 ms, whole file 2059.89 ms of thread
    /// CPU over 40 rounds, loadavg 1.29), and the slice reads **0.003×**
    /// (0.98 ms vs 286.26 ms). The 0.25 bound sits between two MECHANISMS, not two
    /// tunings: no recompute-then-filter form can get under it, and the slice
    /// has forty times the headroom it needs.
    #[tokio::test]
    async fn a_viewport_costs_the_viewport_and_not_the_file() {
        const FUNCTIONS: usize = 1_500;
        const ROUNDS: usize = 40;
        const BOUND: f64 = 0.25;

        let (service, _socket) = backend();
        let backend = service.inner();
        let text = synthetic_module(FUNCTIONS);
        let lines = text.lines().count() as u32;
        let uri = open(backend, &text);
        // Warm the per-analysis stream, so what follows measures SERVING a
        // window and not building the stream. An editor's first request pays
        // this once per analysis whatever window it asks for; every request
        // after it is what this gate is about.
        let all = range(backend, &uri, 0, lines).await;
        assert!(
            all.len() > FUNCTIONS * 4,
            "the synthetic module must produce a large stream for the ratio to \
             mean anything (got {})",
            all.len(),
        );

        let Some(start) = thread_cpu_now() else {
            println!("PERF-SCALE semantic_tokens_range clock=none: no thread CPU clock, not gated");
            return;
        };
        for _ in 0..ROUNDS {
            let _ = range(backend, &uri, 100, 119).await;
        }
        let viewport = thread_cpu_now().expect("the clock does not disappear") - start;
        let start = thread_cpu_now().expect("the clock does not disappear");
        for _ in 0..ROUNDS {
            let _ = range(backend, &uri, 0, lines).await;
        }
        let file = thread_cpu_now().expect("the clock does not disappear") - start;

        let ratio = viewport.as_secs_f64() / file.as_secs_f64().max(f64::MIN_POSITIVE);
        println!(
            "PERF-SCALE semantic_tokens_range clock=thread load={} \
             {FUNCTIONS} functions / {lines} lines / {} tokens, {ROUNDS} rounds: \
             20 lines = {:.2} ms, whole file = {:.2} ms, ratio {ratio:.3}×",
            loadavg_1m(),
            all.len(),
            viewport.as_secs_f64() * 1000.0,
            file.as_secs_f64() * 1000.0,
        );
        assert!(
            file > Duration::ZERO,
            "the whole-file measurement read zero, so the ratio means nothing",
        );
        assert!(
            ratio <= BOUND,
            "a 20-line viewport cost {ratio:.3}× the whole file ({:.2} ms vs \
             {:.2} ms of thread CPU over {ROUNDS} rounds, loadavg {}), over the \
             {BOUND} bound: the range request is paying for the file again \
             (editor-latency.md §1.6, E122)",
            viewport.as_secs_f64() * 1000.0,
            file.as_secs_f64() * 1000.0,
            loadavg_1m(),
        );
    }
}

/// B39c: incremental sync through the handler — ordered ranged events
/// rebuild the text a full sync would have sent (documents and manifests
/// both), and the inlay viewport filter goes EXACT when the edit map holds:
/// a line inserted above moves the hint's live line, and the filter follows
/// it instead of answering the stale window.
#[cfg(test)]
mod incremental_sync_tests {
    use super::snapshot_consistency_tests::{SOURCE, backend};
    use super::*;

    fn change(line: u32, start: u32, end: u32, text: &str) -> TextDocumentContentChangeEvent {
        TextDocumentContentChangeEvent {
            range: Some(Range::new(
                Position::new(line, start),
                Position::new(line, end),
            )),
            range_length: None,
            text: text.to_string(),
        }
    }

    fn uri() -> Url {
        Url::parse("file:///incremental/main.vl").unwrap()
    }

    #[tokio::test]
    async fn ranged_events_rebuild_the_document_text() {
        let (service, _socket) = backend();
        let backend = service.inner();
        let uri = uri();
        backend.documents.insert(
            uri.clone(),
            crate::document::Document::analyze(
                SOURCE,
                &crate::document::tests::std_root(),
                std::path::Path::new("/incremental/main.vl"),
            ),
        );
        backend
            .did_change(DidChangeTextDocumentParams {
                text_document: VersionedTextDocumentIdentifier {
                    uri: uri.clone(),
                    version: 2,
                },
                content_changes: vec![
                    // `let value = 1;` -> `let value = 9;`, then append a
                    // comment on the next event AGAINST THE EDITED TEXT.
                    change(1, 13, 14, "9"),
                    change(0, 12, 12, " // edited"),
                ],
            })
            .await;
        let text = backend.documents.get(&uri).unwrap().text.clone();
        assert_eq!(
            text,
            SOURCE
                .replace("= 1;", "= 9;")
                .replace("fun main() {", "fun main() { // edited"),
            "ordered ranged events rebuild what full sync would have sent"
        );
    }

    #[tokio::test]
    async fn a_manifest_folds_ranged_events_too() {
        let (service, _socket) = backend();
        let backend = service.inner();
        let uri = Url::parse("file:///incremental/vilan.toml").unwrap();
        backend
            .did_change(DidChangeTextDocumentParams {
                text_document: VersionedTextDocumentIdentifier {
                    uri: uri.clone(),
                    version: 1,
                },
                content_changes: vec![TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: "[package]\nname = \"a\"\n".to_string(),
                }],
            })
            .await;
        backend
            .did_change(DidChangeTextDocumentParams {
                text_document: VersionedTextDocumentIdentifier {
                    uri: uri.clone(),
                    version: 2,
                },
                content_changes: vec![change(1, 8, 9, "b")],
            })
            .await;
        let text = backend.manifests.get(&uri).unwrap().text.clone();
        assert_eq!(text, "[package]\nname = \"b\"\n");
    }

    #[tokio::test]
    async fn the_viewport_filter_follows_a_hint_moved_by_an_edit_above() {
        let (service, _socket) = backend();
        let backend = service.inner();
        let uri = uri();
        let document = crate::document::Document::analyze(
            SOURCE,
            &crate::document::tests::std_root(),
            std::path::Path::new("/incremental/main.vl"),
        );
        backend.documents.insert(uri.clone(), document);

        // The fixture's hints sit on lines 1 and 2 (the two lets). The LAST
        // one makes the pin sharp: no other hint's unmapped position can
        // reach the window below it, so only the real mapping answers.
        let hint_line = {
            let document = backend.documents.get(&uri).unwrap();
            document
                .inlay_hints()
                .into_iter()
                .map(|(offset, _)| document.analyzed_position(offset).line)
                .max()
                .expect("a hint")
        };

        // Insert a whole line above via the handler: the hint's LIVE line is
        // now one greater, with no analysis landed.
        backend
            .did_change(DidChangeTextDocumentParams {
                text_document: VersionedTextDocumentIdentifier {
                    uri: uri.clone(),
                    version: 2,
                },
                content_changes: vec![change(0, 0, 0, "// pushed down\n")],
            })
            .await;

        let ask = |line: u32| InlayHintParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            range: Range::new(Position::new(line, 0), Position::new(line, 999)),
            work_done_progress_params: Default::default(),
        };
        let at_live_line = backend
            .inlay_hint(ask(hint_line + 1))
            .await
            .unwrap()
            .unwrap_or_default();
        assert!(
            !at_live_line.is_empty(),
            "the hint's live line answers it - the exact filter follows the edit"
        );
        let at_stale_line_only = backend
            .inlay_hint(ask(hint_line))
            .await
            .unwrap()
            .unwrap_or_default();
        assert!(
            at_stale_line_only
                .iter()
                .all(|hint| hint.position.line != hint_line + 1),
            "the stale window no longer over-answers the moved hint"
        );
    }
}

/// How long a language-server test may wait for an ANALYSIS to land before it
/// calls the server stuck.
///
/// A LIVENESS bound, not a performance assertion: no pin that reads it claims
/// an analysis is fast, only that it arrives without a restart. So the number
/// only has to be too large for a healthy analysis and finite for a stuck one,
/// and a green run never pays it — every reader polls and returns the moment
/// its condition holds.
///
/// The recolor pins' version of it was 10 s (200 × 50 ms), and 10 s is not too
/// large for a healthy sweep (tracker N46): the recolor is a real re-analysis
/// of a real package on a blocking thread, it costs 13.8 s for the whole pin on
/// an idle box, and two sibling lanes' unions turned it red under ten-lane load
/// while the same pin PASSED at 19.7 s at loadavg ~85 and passes on CI. That is
/// E39/E40's disease exactly — `WATCH_LIVENESS` was raised 20 s → 120 s →
/// 300 s for it, one strike at a time — so this takes 300 s at once, for the
/// same recorded reason: the whole point of the bound is to catch work that
/// never fires, and the machine's speed is not what any of these pins is about.
///
/// It is ONE constant because it is one claim. E123 made `did_open` schedule
/// its first analysis instead of running it on the notification handler, which
/// gave three more pins a wall-clock wait of exactly this shape (an open's own
/// analysis, on a blocking thread, on the same box); giving them their own
/// numbers would have been three more claims about how long an analysis may
/// take, and none of them makes such a claim.
#[cfg(test)]
const ANALYSIS_LIVENESS: Duration = Duration::from_secs(300);

/// E106: the scripted session — an open/edit/close loop driven straight through
/// the server's own handlers, asserting that every retained map comes back to
/// where it started.
///
/// The item asks to MEASURE before designing a reclaim, and the owner's decisive
/// datapoint (a language-server restart that did not help, a VS Code restart
/// that did) put the prime suspicion on the editor side. That does not exonerate
/// the server: it only says a leak here would have been cleared by the restart.
/// This is how the server half is held to it — the session's memory is its maps,
/// so a map that does not return to baseline over a loop of open/edit/close is a
/// leak with a name and a count, which the `session_trace` summary then reports
/// to a live session in the same terms.
///
/// `line_indices` is deliberately EXEMPT from the baseline: it is a by-path
/// cache of files that are NOT open (std, and workspace files reached by
/// cross-file navigation), documented as never invalidated, so it is bounded by
/// the project's file count rather than by the session's length. It is still
/// counted in the trace summary, because "bounded by the project" is a claim a
/// climbing number in a real session would refute.
#[cfg(test)]
mod session_leak_tests {
    use super::snapshot_consistency_tests::backend;
    use super::*;

    const PROGRAM: &str = "fun main() {\n\tlet value = 1;\n\tlet other = value;\n}\n";

    pub(crate) fn open_params(uri: &Url, text: &str) -> DidOpenTextDocumentParams {
        DidOpenTextDocumentParams {
            text_document: TextDocumentItem {
                uri: uri.clone(),
                language_id: "vilan".to_string(),
                version: 1,
                text: text.to_string(),
            },
        }
    }

    pub(crate) fn whole_file_change(
        uri: &Url,
        version: i32,
        text: &str,
    ) -> DidChangeTextDocumentParams {
        DidChangeTextDocumentParams {
            text_document: VersionedTextDocumentIdentifier {
                uri: uri.clone(),
                version,
            },
            content_changes: vec![TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: text.to_string(),
            }],
        }
    }

    /// Waits for an open's analysis to land. E123 made an open SCHEDULE its
    /// first analysis instead of running it on the handler, and without this
    /// the scripted session below would open four files, close them, and
    /// never once run the work whose residue it exists to measure — the pin
    /// went from tens of seconds to 88 ms the day the open stopped blocking,
    /// which is exactly the shape of a gate quietly becoming vacuous.
    async fn analyzed(backend: &Backend, uri: &Url) -> bool {
        let deadline = std::time::Instant::now() + ANALYSIS_LIVENESS;
        while std::time::Instant::now() < deadline {
            if backend
                .documents
                .get(uri)
                .is_some_and(|document| document.analysis_revision() > 0)
            {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        false
    }

    /// Every retained map's cardinality, as one comparable tuple.
    fn sizes(backend: &Backend) -> session_trace::StateSizes {
        session_trace::StateSizes {
            documents: backend.documents.len(),
            programs: backend
                .documents
                .iter()
                .filter(|document| document.value().holds_program())
                .count(),
            semantic_token_cache: backend.semantic_token_cache.len(),
            manifests: backend.manifests.len(),
            pending: backend.schedule.len(),
            line_indices: backend.line_indices.len(),
        }
    }

    /// The scripted session: several files, each opened, edited a few times
    /// (with the semantic-token and inlay-hint requests an editor really sends
    /// after an edit), then closed — the whole loop repeated, so a per-round
    /// residue shows up as a multiple rather than as one ambiguous entry.
    #[tokio::test]
    async fn an_open_edit_close_loop_returns_every_retained_map_to_baseline() {
        let directory = std::env::temp_dir().join(format!(
            "vilan-session-leak-{}-{:?}",
            std::process::id(),
            std::thread::current().id(),
        ));
        std::fs::create_dir_all(&directory).expect("a scratch directory");
        let (service, _socket) = backend();
        let backend = service.inner();

        let baseline = sizes(backend);
        assert_eq!(
            baseline.documents, 0,
            "the session starts holding nothing: {baseline:?}",
        );

        const ROUNDS: usize = 3;
        const FILES: usize = 4;
        for round in 0..ROUNDS {
            let mut open = Vec::new();
            for file in 0..FILES {
                let path = directory.join(format!("session_{file}.vl"));
                std::fs::write(&path, PROGRAM).expect("a source file");
                let uri = Url::from_file_path(&path).expect("a file url");
                backend.did_open(open_params(&uri, PROGRAM)).await;
                assert!(
                    analyzed(backend, &uri).await,
                    "round {round}: the open's analysis lands",
                );
                open.push(uri);
            }
            assert_eq!(
                backend.documents.len(),
                FILES,
                "round {round}: every opened file is held",
            );

            // The requests an editor sends while typing, so the caches an edit
            // fills are actually filled before the close has to reclaim them.
            for (keystroke, uri) in open.iter().enumerate() {
                let edited = format!("{PROGRAM}// edit {keystroke}\n");
                backend
                    .did_change(whole_file_change(uri, 2 + keystroke as i32, &edited))
                    .await;
                let _ = backend
                    .semantic_tokens_full(SemanticTokensParams {
                        text_document: TextDocumentIdentifier { uri: uri.clone() },
                        work_done_progress_params: Default::default(),
                        partial_result_params: Default::default(),
                    })
                    .await;
                let _ = backend
                    .inlay_hint(InlayHintParams {
                        text_document: TextDocumentIdentifier { uri: uri.clone() },
                        range: Range::new(Position::new(0, 0), Position::new(20, 0)),
                        work_done_progress_params: Default::default(),
                    })
                    .await;
            }

            for uri in &open {
                backend
                    .did_close(DidCloseTextDocumentParams {
                        text_document: TextDocumentIdentifier { uri: uri.clone() },
                    })
                    .await;
            }

            let after = sizes(backend);
            assert_eq!(
                (
                    after.documents,
                    after.semantic_token_cache,
                    after.manifests,
                    after.pending,
                ),
                (
                    baseline.documents,
                    baseline.semantic_token_cache,
                    baseline.manifests,
                    baseline.pending,
                ),
                "round {round}: closing every document must give the session's \
                 memory back (baseline {baseline:?}, after {after:?})",
            );
        }

        let _ = std::fs::remove_dir_all(&directory);
    }
}

/// E123: `did_open` used to run `Document::analyze` INLINE on the async
/// handler. That call joins a 128 MiB analysis thread, so opening kolt's
/// `views.vl` parked a tokio worker for the whole 1.1 s first analysis and
/// every other request scheduled on that worker waited behind it — the session
/// trace's "slow request: didOpen took 1112 ms"
/// (`proposal/editor-latency.md` §1.6). The open now inserts the buffer and
/// schedules the analysis the way an edit's is scheduled: `spawn_blocking`,
/// stamped with the world it read (E117), landed only if it is still the newest
/// view.
#[cfg(test)]
mod open_scheduling_tests {
    use super::session_leak_tests::open_params;
    use super::snapshot_consistency_tests::backend;
    use super::*;

    /// Big enough that its analysis is unmistakably work, and wrong, so the
    /// diagnostic the open must still publish is unambiguous.
    fn subject() -> String {
        let mut text = String::from("fun main() {\n\tlet value = undefined_name;\n}\n");
        for index in 0..200 {
            text.push_str(&format!(
                "fun helper_{index}(input: i32): i32 {{\n\tinput + input\n}}\n"
            ));
        }
        text
    }

    fn workspace(name: &str) -> (PathBuf, Url) {
        let directory = std::env::temp_dir().join(format!(
            "vilan-open-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id(),
        ));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).expect("a scratch directory");
        let path = directory.join("opened.vl");
        std::fs::write(&path, subject()).expect("a source file");
        let uri = Url::from_file_path(&path).expect("a file url");
        (directory, uri)
    }

    /// Polls for the open's analysis to land, rather than sleeping a fixed
    /// span: it is real work on a blocking thread and a loaded machine is
    /// exactly when a fixed sleep turns a pin into a flake
    /// (`package_recolor_tests::settled`'s rule).
    async fn landed(backend: &Backend, uri: &Url) -> bool {
        let deadline = std::time::Instant::now() + ANALYSIS_LIVENESS;
        while std::time::Instant::now() < deadline {
            if backend
                .documents
                .get(uri)
                .is_some_and(|document| document.analysis_revision() > 0)
            {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        false
    }

    /// The pin. A request issued while a fresh open's analysis is in flight is
    /// ANSWERED — it does not queue behind the analysis — and the open's
    /// diagnostics still publish once it lands.
    ///
    /// `#[tokio::test]` is a current-thread runtime, which is what makes this
    /// exact rather than statistical: the analysis is spawned, so it cannot
    /// have run before the request below is served, and on the pre-fix tree
    /// `did_open().await` did not return until the analysis had landed —
    /// the "not landed yet" assertion is red there by construction.
    #[tokio::test]
    async fn a_request_during_a_fresh_open_answers_before_the_analysis_lands() {
        let (directory, uri) = workspace("inflight");
        let (service, _socket) = backend();
        let backend = service.inner();

        let opened = std::time::Instant::now();
        backend.did_open(open_params(&uri, &subject())).await;
        let open_wall = opened.elapsed();

        // The buffer is in the map immediately: a query finds the document,
        // which is what `land`'s "a missing entry can only mean closed" rests
        // on, and what the ordering of these two facts is about.
        let document = backend.documents.get(&uri).expect("the open registered");
        assert_eq!(
            document.analysis_revision(),
            0,
            "the open's analysis must still be in flight — an open that has \
             already analyzed blocked its worker to do it (E123)",
        );
        drop(document);

        let answering = std::time::Instant::now();
        let answer = backend
            .semantic_tokens_full(SemanticTokensParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            })
            .await
            .expect("the request is answered, not refused");
        let answer_wall = answering.elapsed();
        assert!(
            answer.is_some(),
            "the handler answers over the open document, empty stream and all",
        );
        assert!(
            backend
                .documents
                .get(&uri)
                .is_some_and(|document| document.analysis_revision() == 0),
            "…and it answered while the analysis was still in flight",
        );

        assert!(landed(backend, &uri).await, "the open's analysis lands");
        let published = backend
            .documents
            .get(&uri)
            .expect("open")
            .published_diagnostics()
            .len();
        assert!(
            published > 0,
            "the open's diagnostics still publish: the subject has an \
             undefined name in it",
        );
        println!(
            "E123 open scheduling: load={} didOpen returned in {:.1} ms, the \
             request answered in {:.1} ms, {published} diagnostics landed after",
            std::fs::read_to_string("/proc/loadavg")
                .ok()
                .and_then(|text| text.split_whitespace().next().map(str::to_string))
                .unwrap_or_else(|| "?".to_string()),
            open_wall.as_secs_f64() * 1000.0,
            answer_wall.as_secs_f64() * 1000.0,
        );
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// The other half of "route it through the same scheduling": an edit that
    /// arrives while the open's analysis is still running wins. Both analyses
    /// are stamped with the world they read (E117) and `land` keeps the newer
    /// one, so the document does not settle on the opened text.
    #[tokio::test]
    async fn an_edit_during_a_fresh_open_is_the_analysis_that_settles() {
        let (directory, uri) = workspace("superseded");
        let (service, _socket) = backend();
        let backend = service.inner();

        backend.did_open(open_params(&uri, &subject())).await;
        let edited = format!("{}\nfun added(): i32 {{\n\t1\n}}\n", subject());
        backend
            .did_change(super::session_leak_tests::whole_file_change(
                &uri, 2, &edited,
            ))
            .await;

        let deadline = std::time::Instant::now() + ANALYSIS_LIVENESS;
        while std::time::Instant::now() < deadline {
            let settled = backend.documents.get(&uri).is_some_and(|document| {
                document.analysis_revision() > 0 && document.analyzed_text() == edited
            });
            if settled {
                let _ = std::fs::remove_dir_all(&directory);
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let _ = std::fs::remove_dir_all(&directory);
        panic!("the edit's analysis never became the analyzed snapshot");
    }
}

/// M26 (`proposal/editor-latency.md` §4.2): a superseded analysis is
/// CANCELLED, not merely dropped when it finishes.
///
/// E117 stamped every analysis with the world revision it read and taught
/// `land` to drop a result the world has moved past. That is the correctness
/// half and it is untouched here — every pin below still passes with every
/// checkpoint removed, more slowly. What the checkpoints buy is the CPU: before
/// them, the superseded analysis ran to the end on its 128 MiB thread, so a
/// keystroke burst paid one WHOLE analysis per debounce window for answers
/// nobody would ever see, and `did_open` (E123) registered no generation at all,
/// so an edit arriving right after an open raced the open's analysis instead of
/// superseding it.
///
/// The scheduler's own decisions are pinned without a server in `schedule.rs`;
/// these are the pins that need the real notification handlers, because what is
/// being pinned is which analyses the server chooses to start and to stop.
#[cfg(test)]
mod cancellation_tests {
    use super::session_leak_tests::{open_params, whole_file_change};
    use super::snapshot_consistency_tests::backend;
    use super::*;

    /// Big enough that one analysis is unmistakably work — the burst pin needs
    /// an analysis that outlives the gap between two keystrokes, or there is
    /// nothing in flight for the next one to cancel — and wrong, so the
    /// diagnostic a landed analysis publishes is unambiguous.
    fn subject(helpers: usize) -> String {
        let mut text = String::from("fun main() {\n\tlet value = undefined_name;\n}\n");
        for index in 0..helpers {
            text.push_str(&format!(
                "fun helper_{index}(input: i32): i32 {{\n\tinput + input\n}}\n"
            ));
        }
        text
    }

    /// The default subject size for the pins that only need "an analysis takes
    /// a moment".
    const HELPERS: usize = 200;

    fn workspace(name: &str) -> (PathBuf, Url) {
        let directory = std::env::temp_dir().join(format!(
            "vilan-cancel-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id(),
        ));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).expect("a scratch directory");
        let path = directory.join("edited.vl");
        std::fs::write(&path, subject(HELPERS)).expect("a source file");
        let uri = Url::from_file_path(&path).expect("a file url");
        (directory, uri)
    }

    /// Polls for an analysis of `uri` to land, rather than sleeping a fixed
    /// span (`package_recolor_tests::settled`'s rule).
    async fn landed(backend: &Backend, uri: &Url) -> bool {
        let deadline = std::time::Instant::now() + ANALYSIS_LIVENESS;
        while std::time::Instant::now() < deadline {
            if backend
                .documents
                .get(uri)
                .is_some_and(|document| document.analysis_revision() > 0)
            {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        false
    }

    /// How long a started analysis is left in flight before the next keystroke
    /// supersedes it - the span the first form of the burst pin got from
    /// `DEBOUNCE_MS + 20` (the analysis starts at the debounce, the keystroke
    /// follows 20 ms later), now counted from the server's own `started`.
    const IN_FLIGHT: Duration = Duration::from_millis(20);

    /// Polls the server's own counter for an analysis to START after `since`
    /// (N164: the burst is paced by the server's clock, not the test's).
    async fn started_beyond(backend: &Backend, since: u64) -> bool {
        let deadline = std::time::Instant::now() + ANALYSIS_LIVENESS;
        while std::time::Instant::now() < deadline {
            if backend.analyses.counts().started > since {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        false
    }

    /// Polls for `uri`'s analyzed snapshot to become `text`.
    async fn settled_on(backend: &Backend, uri: &Url, text: &str) -> bool {
        let deadline = std::time::Instant::now() + ANALYSIS_LIVENESS;
        while std::time::Instant::now() < deadline {
            let settled = backend.documents.get(uri).is_some_and(|document| {
                document.analysis_revision() > 0 && document.analyzed_text() == text
            });
            if settled {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        false
    }

    /// **A cancelled analysis lands nothing and publishes nothing.**
    ///
    /// Exact, with no clock in it: the generation is superseded BEFORE the
    /// analysis registers, so `Schedule::start` hands back an already-cancelled
    /// token and the analysis stops at its first checkpoint whatever the
    /// machine is doing. What the pin asserts is the contract — the outcome is
    /// `Cancelled`, the analyzed snapshot is exactly where it was, and the
    /// published diagnostics are exactly what they were — which is the claim
    /// "cancellation is an optimisation on a correctness mechanism, not a new
    /// way for a wrong answer to reach the editor" reduced to something a test
    /// can check.
    #[tokio::test]
    async fn a_cancelled_analysis_lands_nothing_and_publishes_nothing() {
        let (directory, uri) = workspace("nothing");
        let (service, _socket) = backend();
        let backend = service.inner();
        backend.did_open(open_params(&uri, &subject(HELPERS))).await;
        assert!(landed(backend, &uri).await, "the open's analysis lands");

        let before_text = backend
            .documents
            .get(&uri)
            .expect("open")
            .analyzed_text()
            .to_string();
        let before_revision = backend
            .documents
            .get(&uri)
            .expect("open")
            .analysis_revision();
        let before_published = backend
            .documents
            .get(&uri)
            .expect("open")
            .published_diagnostics()
            .len();
        assert!(
            before_published > 0,
            "the subject has an undefined name in it, so the open published something \
             for the cancelled analysis below to be unable to disturb",
        );
        let before_counts = backend.analyses.counts();

        // The supersession happens first, so the analysis scheduled for the
        // older generation is born cancelled. This is the ordering the debounce
        // makes possible in the shipped server — an edit landing between a
        // pause's decision to analyze and its registration — made deterministic.
        let stale = backend.schedule.supersede(&uri);
        backend.schedule.supersede(&uri);
        let edited = format!("{}\nfun added(): i32 {{\n\t1\n}}\n", subject(HELPERS));
        let outcome = analyze_and_publish(
            &backend.analysis_context(),
            uri.clone(),
            Some(edited),
            stale,
        )
        .await;

        assert_eq!(
            outcome,
            AnalysisOutcome::Cancelled,
            "an analysis registered for a superseded generation stops at its first checkpoint",
        );
        let document = backend.documents.get(&uri).expect("still open");
        assert_eq!(
            document.analyzed_text(),
            before_text,
            "the analyzed snapshot did not move: there was no result to move it",
        );
        assert_eq!(
            document.analysis_revision(),
            before_revision,
            "and nothing re-stamped it",
        );
        assert_eq!(
            document.published_diagnostics().len(),
            before_published,
            "and nothing was published — a cancelled analysis has no diagnostics to publish",
        );
        drop(document);
        let counts = backend.analyses.counts();
        assert_eq!(
            counts.cancelled,
            before_counts.cancelled + 1,
            "the session trace counts it as cancelled",
        );
        assert_eq!(
            counts.landed, before_counts.landed,
            "and not as landed: {counts:?}",
        );
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// **The open-then-edit case.** `did_open` registers its generation, so an
    /// edit arriving before the open's analysis finishes SUPERSEDES it rather
    /// than racing it.
    ///
    /// E123 routed the open through the same scheduling as an edit, but it
    /// registered nothing: both analyses ran to completion side by side and
    /// E117's revision stamp decided which one landed last. The correctness of
    /// that is `an_edit_during_a_fresh_open_is_the_analysis_that_settles`, which
    /// still passes and still must. This pin is about the CPU: exactly one of
    /// the two analyses is allowed to finish.
    #[tokio::test]
    async fn an_edit_right_after_an_open_cancels_the_opens_analysis() {
        let (directory, uri) = workspace("openedit");
        let (service, _socket) = backend();
        let backend = service.inner();

        backend.did_open(open_params(&uri, &subject(HELPERS))).await;
        let edited = format!("{}\nfun added(): i32 {{\n\t1\n}}\n", subject(HELPERS));
        backend
            .did_change(whole_file_change(&uri, 2, &edited))
            .await;

        assert!(
            settled_on(backend, &uri, &edited).await,
            "the edit's analysis is the one that settles",
        );
        let counts = backend.analyses.counts();
        assert!(
            counts.cancelled >= 1,
            "the open's analysis was cancelled by the edit, not left to run to the end \
             and be dropped at `land`: {counts:?}",
        );
        assert_eq!(
            counts.landed, 1,
            "and exactly one analysis landed — the edit's: {counts:?}",
        );
        println!(
            "M26 open-then-edit: load={} {counts:?}",
            crate::keystroke::gate::loadavg_1m(),
        );
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// **A burst of N edits performs ONE complete analysis plus at most one
    /// partial.**
    ///
    /// The edits are spaced a debounce window apart, which is the shape the
    /// item names: closer together and the debounce alone collapses them (that
    /// path is `pause_action`'s and was always cheap); further apart and each
    /// analysis finishes before the next edit, which is a session that is not
    /// behind. In between — typing at about the rate the debounce is tuned for,
    /// on a file whose analysis outlasts the gap — every keystroke used to
    /// start a whole analysis and all but the last were wasted.
    ///
    /// What is asserted is a COUNT, not a duration: of the analyses the burst
    /// started, at most two ran to completion (the one that answers the last
    /// keystroke, plus at most one that outran its own cancellation), and the
    /// rest were cancelled. A slow machine makes MORE of them cancelled, never
    /// fewer, so there is no bound here for load to break.
    ///
    /// **The burst is driven by the server's own counter, not by a sleep**
    /// (N164). The first form slept `DEBOUNCE_MS + 20` between keystrokes and
    /// then asserted that at least two analyses had started, so that the
    /// numbers below were not vacuous. On a stalled hosted runner the test's
    /// sleeps and the server's debounce drifted together, every edit landed
    /// inside one window, ONE analysis started, and the non-vacuity premise
    /// fired before the real claim was read (twice in three CI runs on the
    /// Windows shard). Now each keystroke waits until `started` has moved past
    /// where it was when the keystroke was sent - the server's debounce has
    /// elapsed and its analysis is in flight - and only then, after a fixed
    /// in-flight span measured from the START rather than from the keystroke,
    /// sends the next. A slow host stretches the wait and cannot fold the
    /// burst; "every keystroke started an analysis" is something the loop
    /// guarantees, so the non-vacuity assertion below (`started >=
    /// KEYSTROKES`) holds the loop and the server to it.
    #[tokio::test]
    async fn a_burst_of_edits_performs_one_complete_analysis_plus_at_most_one_partial() {
        const KEYSTROKES: usize = 8;
        let (directory, uri) = workspace("burst");
        let (service, _socket) = backend();
        let backend = service.inner();

        let base = subject(HELPERS);
        backend.did_open(open_params(&uri, &base)).await;
        assert!(landed(backend, &uri).await, "the open's analysis lands");
        let settled_counts = backend.analyses.counts();

        // One keystroke per debounce window, as a person typing does - the
        // window measured by the SERVER: the next keystroke is sent a fixed
        // span after the previous one's analysis started, however long the
        // debounce took on this host (N164).
        let mut last = base.clone();
        for keystroke in 0..KEYSTROKES {
            last = format!("{base}\nfun typed_{keystroke}(): i32 {{\n\t{keystroke}\n}}\n");
            let started_before = backend.analyses.counts().started;
            backend
                .did_change(whole_file_change(&uri, 2 + keystroke as i32, &last))
                .await;
            if keystroke + 1 < KEYSTROKES {
                assert!(
                    started_beyond(backend, started_before).await,
                    "keystroke {keystroke} never started an analysis within the liveness bound",
                );
                tokio::time::sleep(IN_FLIGHT).await;
            }
        }
        assert!(
            settled_on(backend, &uri, &last).await,
            "the last keystroke's analysis lands",
        );

        let counts = backend.analyses.counts();
        let started = counts.started - settled_counts.started;
        let landed_count = counts.landed - settled_counts.landed;
        let cancelled = counts.cancelled - settled_counts.cancelled;
        println!(
            "M26 burst of {KEYSTROKES}: load={} started={started} landed={landed_count} \
             cancelled={cancelled}",
            crate::keystroke::gate::loadavg_1m(),
        );
        assert!(
            started >= KEYSTROKES as u64,
            "the burst must start an analysis per keystroke (the loop above waits for each), \
             or the numbers below are vacuous — {started} started of {KEYSTROKES}",
        );
        assert!(
            landed_count <= 2,
            "a burst of {KEYSTROKES} keystrokes performed {landed_count} complete analyses; \
             the contract is ONE (the last keystroke's) plus at most one partial that outran \
             its own cancellation",
        );
        assert!(
            landed_count >= 1,
            "the burst must still answer the last keystroke",
        );
        assert!(
            started - cancelled <= 2,
            "of the {started} analyses the burst started, {} ran to the end and only \
             {cancelled} were stopped part-way; the contract is at most two complete ones. \
             Before the checkpoints EVERY one of them ran to the end on its 128 MiB thread \
             and all but the last were dropped by `land`'s revision check, which is the \
             number this pin exists to hold down",
            started - cancelled,
        );
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// The dependency fixture: `widget.vl` defines a function, `app.vl` imports
    /// it. An edit to the widget is an edit to a module the app's analysis
    /// loaded, and the app's own buffer never moves.
    const WIDGET: &str = "export fun widget_value(): i32 {\n\t7\n}\n";
    const WIDGET_EDITED: &str = "export fun widget_value(): i32 {\n\t8\n}\n";

    fn dependency_workspace(name: &str) -> (PathBuf, Url, Url) {
        let directory = std::env::temp_dir().join(format!(
            "vilan-cancel-dep-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id(),
        ));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(directory.join("src")).expect("a scratch directory");
        let mut app = String::from(
            "import pkg::widget::widget_value;\n\nfun main() {\n\tlet value = widget_value();\n}\n",
        );
        for index in 0..HELPERS {
            app.push_str(&format!(
                "fun app_helper_{index}(input: i32): i32 {{\n\tinput + input\n}}\n"
            ));
        }
        std::fs::write(directory.join("vilan.toml"), "[package]\nname = \"dep\"\n")
            .expect("a manifest");
        std::fs::write(directory.join("src/widget.vl"), WIDGET).expect("a source file");
        std::fs::write(directory.join("src/app.vl"), &app).expect("a source file");
        let widget = Url::from_file_path(directory.join("src/widget.vl")).expect("a file url");
        let app_uri = Url::from_file_path(directory.join("src/app.vl")).expect("a file url");
        (directory, widget, app_uri)
    }

    /// **The dependency case.** An edit to an imported module cancels the
    /// dependent's in-flight analysis and re-lands it ONCE.
    ///
    /// The dependent's own buffer never moves, so nothing about its generation
    /// changes on its own account and text equality cannot tell "read the
    /// module before the edit" from "read it after" — the same blindness E117's
    /// revision stamp exists for. The sweep therefore supersedes each dependent
    /// explicitly, which cancels whatever it had in flight and schedules the one
    /// replacement.
    ///
    /// A registration stands in for an analysis already in flight: it holds the
    /// scheduler's token exactly as a real one does, which makes the pin exact
    /// about WHAT the sweep stops without having to win a race to observe it.
    /// The edit itself goes through the real notification handler, so the sweep
    /// under test is the shipped one.
    #[tokio::test]
    async fn a_dependency_edit_cancels_the_dependents_analysis_and_relands_it_once() {
        let (directory, widget_uri, app_uri) = dependency_workspace("cancel");
        let (service, _socket) = backend();
        let backend = service.inner();
        let app_text = std::fs::read_to_string(directory.join("src/app.vl")).expect("the app");

        backend.did_open(open_params(&widget_uri, WIDGET)).await;
        backend.did_open(open_params(&app_uri, &app_text)).await;
        assert!(
            landed(backend, &widget_uri).await && landed(backend, &app_uri).await,
            "both opens' analyses land — the settled state this pin edits from",
        );
        assert!(
            backend
                .documents
                .get(&app_uri)
                .expect("open")
                .depends_on(&widget_uri.to_file_path().expect("a path")),
            "the app must actually import the widget, or the sweep below finds nothing \
             and every assertion after it is vacuous",
        );
        assert!(
            !backend.schedule.dependency_moved(&app_uri),
            "nothing has moved under the app yet",
        );

        // A stand-in for an analysis of the app already in flight: it holds the
        // scheduler's registration exactly as a real one does, which is what the
        // sweep has to find and stop.
        let generation = backend
            .schedule
            .generation(&app_uri)
            .expect("the open registered a generation");
        let in_flight = backend.schedule.start(&app_uri, generation);
        assert!(!in_flight.token.is_cancelled(), "it has only just started");

        let before = backend.analyses.counts();
        let app_revision = backend
            .documents
            .get(&app_uri)
            .expect("open")
            .analysis_revision();

        // The widget's edit, through the real handler: its own analysis lands,
        // then the sweep re-analyzes the one open document that imports it.
        std::fs::write(directory.join("src/widget.vl"), WIDGET_EDITED).expect("the edit");
        backend
            .did_change(whole_file_change(&widget_uri, 2, WIDGET_EDITED))
            .await;
        let deadline = std::time::Instant::now() + ANALYSIS_LIVENESS;
        let mut swept = false;
        while std::time::Instant::now() < deadline {
            swept = backend
                .documents
                .get(&app_uri)
                .is_some_and(|document| document.analysis_revision() > app_revision);
            if swept {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            swept,
            "the sweep must re-land the dependent over the edited widget",
        );

        assert!(
            in_flight.token.is_cancelled(),
            "the app's in-flight analysis read the widget before the edit; the sweep \
             stopped it rather than letting it finish and be dropped at `land`",
        );
        let after = backend.analyses.counts();
        assert_eq!(
            after.landed - before.landed,
            2,
            "exactly two analyses landed for this edit — the widget's own, and its one \
             dependent re-analyzed ONCE: {before:?} -> {after:?}",
        );
        assert!(
            !backend.schedule.dependency_moved(&app_uri),
            "the mark is cleared by the re-landing — the app's landed snapshot is built \
             over the edited widget again, so its keystroke answers are current",
        );
        println!(
            "M26 dependency sweep: load={} {before:?} -> {after:?}",
            crate::keystroke::gate::loadavg_1m(),
        );
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// **A dependent edited while its dependency is being swept still settles
    /// on its own live text.**
    ///
    /// The sweep SUPERSEDES each dependent (M26), which is what cancels the
    /// analysis that read the module in its pre-edit state — and which also
    /// takes the dependent's own debounced pause out of the running, because
    /// that pause skips the moment its generation is no longer the latest. So
    /// the sweep inherits an obligation the old one did not have: whatever it
    /// analyzes has to be the buffer as it stands, not as it stood when the
    /// sweep collected its list. It reads each dependent's text after
    /// superseding it, for exactly that reason, and this is the pin that says
    /// the buffer is never left with an analysis nobody is scheduled to make.
    #[tokio::test]
    async fn a_dependent_edited_during_a_sweep_still_settles_on_its_live_text() {
        let (directory, widget_uri, app_uri) = dependency_workspace("starve");
        let (service, _socket) = backend();
        let backend = service.inner();
        let app_text = std::fs::read_to_string(directory.join("src/app.vl")).expect("the app");

        backend.did_open(open_params(&widget_uri, WIDGET)).await;
        backend.did_open(open_params(&app_uri, &app_text)).await;
        assert!(
            landed(backend, &widget_uri).await && landed(backend, &app_uri).await,
            "both opens' analyses land",
        );

        // The dependent is edited, and the dependency is edited right behind it
        // — so the app's own pause and the widget's sweep are both in flight for
        // the app at once, which is the collision the late read exists for.
        let app_edited = format!("{app_text}\nfun app_added(): i32 {{\n\t1\n}}\n");
        backend
            .did_change(whole_file_change(&app_uri, 2, &app_edited))
            .await;
        std::fs::write(directory.join("src/widget.vl"), WIDGET_EDITED).expect("the edit");
        backend
            .did_change(whole_file_change(&widget_uri, 2, WIDGET_EDITED))
            .await;

        assert!(
            settled_on(backend, &app_uri, &app_edited).await,
            "the dependent's own edit must reach an analysis: the sweep either analyzed \
             the live buffer itself or stood aside for the pause that would",
        );
        assert!(
            settled_on(backend, &widget_uri, WIDGET_EDITED).await,
            "and the dependency settles on its own edit",
        );
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// **The `dependency_moved` seam** (§2.1.2's case 4, the keystroke path's
    /// fourth verdict input). The server passed a hard-coded `false` for it
    /// because nothing knew when a dependency had moved; the sweep now does, and
    /// says so for exactly the window between the dependency's edit and the
    /// dependent's re-landing.
    ///
    /// Inside the window the verdict is `Stale`: whole-file syntax-only tokens,
    /// and hints STILL SERVED (Q1's anti-flicker, Q4's "a withheld hint beats a
    /// possibly-wrong one" applying only inside the edit window). Driven at the
    /// scheduler + document seam rather than through a race, so what is pinned
    /// is the rule and not a timing.
    #[tokio::test]
    async fn a_moved_dependency_degrades_the_keystroke_verdict_to_stale() {
        let (directory, widget_uri, app_uri) = dependency_workspace("verdict");
        let (service, _socket) = backend();
        let backend = service.inner();
        let app_text = std::fs::read_to_string(directory.join("src/app.vl")).expect("the app");

        backend.did_open(open_params(&widget_uri, WIDGET)).await;
        backend.did_open(open_params(&app_uri, &app_text)).await;
        assert!(
            landed(backend, &app_uri).await,
            "the app's analysis lands, so there is a snapshot to degrade",
        );

        let exact = backend
            .documents
            .get(&app_uri)
            .expect("open")
            .keystroke_verdict(backend.schedule.dependency_moved(&app_uri));
        assert_eq!(
            exact,
            crate::keystroke::Verdict::Exact,
            "nothing has moved: the buffer is the analyzed text and no dependency was edited",
        );
        let tokens_when_exact = backend
            .documents
            .get(&app_uri)
            .expect("open")
            .keystroke_tokens(false)
            .len();

        backend.schedule.mark_dependency_moved(&app_uri);
        let document = backend.documents.get(&app_uri).expect("open");
        let moved = backend.schedule.dependency_moved(&app_uri);
        assert!(moved, "the sweep marked it");
        assert_eq!(
            document.keystroke_verdict(moved),
            crate::keystroke::Verdict::Stale,
            "an edited dependency is exactly what no amount of local anchoring can repair",
        );
        let stale_tokens = document.keystroke_tokens(moved).len();
        assert!(
            stale_tokens < tokens_when_exact,
            "Stale means the whole file falls back to syntax, which classifies strictly \
             fewer tokens than the landed semantic stream ({stale_tokens} vs \
             {tokens_when_exact})",
        );
        assert!(
            !document.keystroke_hints(moved).is_empty(),
            "…and hints are still served: Q1's anti-flicker ruling — a hint one analysis \
             old is a smaller harm than a display that blinks",
        );
        drop(document);

        backend.schedule.clear_dependency_moved(&app_uri);
        assert_eq!(
            backend
                .documents
                .get(&app_uri)
                .expect("open")
                .keystroke_verdict(backend.schedule.dependency_moved(&app_uri)),
            crate::keystroke::Verdict::Exact,
            "and the window closes when the dependent re-lands",
        );

        // The WIRING, not just the rule: the handlers are what pass the flag,
        // and they used to pass a hard-coded `false`. Asserted through the real
        // request path so a handler that stops asking the scheduler reds here.
        let tokens = |result: Option<SemanticTokensResult>| match result {
            Some(SemanticTokensResult::Tokens(tokens)) => tokens.data.len(),
            _ => 0,
        };
        let request = || SemanticTokensParams {
            text_document: TextDocumentIdentifier {
                uri: app_uri.clone(),
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        };
        let current = tokens(
            backend
                .semantic_tokens_full(request())
                .await
                .expect("the handler answers"),
        );
        backend.schedule.mark_dependency_moved(&app_uri);
        let degraded = tokens(
            backend
                .semantic_tokens_full(request())
                .await
                .expect("the handler answers"),
        );
        assert!(
            degraded < current,
            "`semantic_tokens_full` must ASK the scheduler whether a dependency moved: it \
             answered the same {current} tokens either way, which is the hard-coded `false` \
             the keystroke path shipped with",
        );
        assert!(
            !backend
                .inlay_hint(InlayHintParams {
                    text_document: TextDocumentIdentifier {
                        uri: app_uri.clone(),
                    },
                    range: Range {
                        start: Position::new(0, 0),
                        end: Position::new(u32::MAX, 0),
                    },
                    work_done_progress_params: Default::default(),
                })
                .await
                .expect("the handler answers")
                .unwrap_or_default()
                .is_empty(),
            "…and hints keep coming through it: Q1's anti-flicker ruling reaches the wire, \
             not just the document",
        );
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// The exhibit the latency gate uses, written to a fresh directory: a
    /// generated module of `functions` functions sized like kolt-with-lucide,
    /// plus the app-shaped entry that calls four of them (§6.1, Q6 — kolt is
    /// never integrated into this codebase, so the subject is GENERATED).
    fn exhibit(functions: usize) -> (PathBuf, PathBuf) {
        let directory = std::env::temp_dir().join(format!(
            "vilan-m26-exhibit-{}-{:?}",
            std::process::id(),
            std::thread::current().id(),
        ));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).expect("the exhibit directory");
        std::fs::write(
            directory.join("table.vl"),
            crate::keystroke::gate::exhibit_module(functions),
        )
        .expect("the generated module");
        let entry = directory.join("main.vl");
        std::fs::write(&entry, crate::keystroke::gate::EXHIBIT_ENTRY).expect("the exhibit entry");
        (directory, entry)
    }

    /// One machine-readable row, the shape the gate's `PERF`/`E121` lines have.
    fn row(subject: &str, measure: &str, cpu_ms: Option<f64>, wall_ms: f64, count: usize) {
        println!(
            "M26 {{\"section\":\"cancellation\",\"subject\":\"{subject}\",\
             \"measure\":\"{measure}\",\"profile\":\"{}\",\"load\":\"{}\",\
             \"cpu_ms\":{},\"wall_ms\":{wall_ms:.1},\"count\":{count}}}",
            crate::keystroke::gate::profile(),
            crate::keystroke::gate::loadavg_1m(),
            cpu_ms.map_or_else(|| "null".to_string(), |value| format!("{value:.1}")),
        );
    }

    /// The burst instrument (M26's numbers), over one subject.
    ///
    /// Two numbers, and the second is the one the lane is about:
    ///
    /// - **`warm_analysis`** — one uncancelled analysis of an EDITED buffer,
    ///   after the open's analysis has already warmed the base-world cache
    ///   (M21). This is what every keystroke of a burst used to cost: before
    ///   the checkpoints, a superseded analysis ran to the end and was thrown
    ///   away at `land`, so a burst of N keystrokes a debounce window apart cost
    ///   N of these. The COLD first analysis is recorded beside it as
    ///   `first_analysis` and is deliberately NOT the reference — comparing a
    ///   burst of warm analyses against a cold one would credit cancellation
    ///   with M21's saving.
    /// - **`burst_per_keystroke`** — the same burst driven through the real
    ///   notification handlers, measured in PROCESS CPU (the analyses run on
    ///   their own threads; the calling thread's clock cannot see them) and
    ///   divided by N.
    ///
    /// Plus **`last_keystroke`**: the wall from the final `did_change` to that
    /// keystroke's diagnostics landing — the one latency the user actually
    /// experiences, since the earlier ones' answers are overwritten before they
    /// are read.
    ///
    /// The assertion is the lane's claim reduced to a comparison, and it is
    /// non-vacuous by construction: swap the two operands and it reds on any
    /// machine. Everything else is recorded, not asserted — a burst's wall
    /// clock is the machine's business, and the CPU clocks are load-proof for
    /// the reason M15 gives.
    async fn burst_measurement(name: &str, entry: &Path, entry_text: &str, keystrokes: usize) {
        use crate::keystroke::gate::{loadavg_1m, process_cpu_now};

        let uri = Url::from_file_path(entry).expect("a file url");
        let (service, _socket) = backend();
        let backend = service.inner();

        // The cold first analysis, on its own server so no other scheduling
        // overlaps it. Recorded, not the reference.
        let cpu_before = process_cpu_now();
        let wall_before = std::time::Instant::now();
        backend.did_open(open_params(&uri, entry_text)).await;
        assert!(landed(backend, &uri).await, "the subject analyzes");
        let first_wall = wall_before.elapsed().as_secs_f64() * 1000.0;
        let first_cpu = cpu_before
            .zip(process_cpu_now())
            .map(|(before, after)| after.saturating_sub(before).as_secs_f64() * 1000.0);
        let diagnostics = backend
            .documents
            .get(&uri)
            .expect("open")
            .published_diagnostics()
            .len();
        row(name, "first_analysis", first_cpu, first_wall, diagnostics);

        // ONE keystroke, waited out to its landing: a warm, complete analysis,
        // which is the reference the burst is measured against.
        let warm_text = format!("{entry_text}\n// warm\n");
        let cpu_before = process_cpu_now();
        let wall_before = std::time::Instant::now();
        backend
            .did_change(whole_file_change(&uri, 2, &warm_text))
            .await;
        assert!(
            settled_on(backend, &uri, &warm_text).await,
            "the warm analysis lands",
        );
        let warm_wall = wall_before.elapsed().as_secs_f64() * 1000.0;
        let full_cpu = cpu_before
            .zip(process_cpu_now())
            .map(|(before, after)| after.saturating_sub(before).as_secs_f64() * 1000.0);
        row(name, "warm_analysis", full_cpu, warm_wall, 1);

        // The burst: one keystroke per debounce window, the shape §4.2 names.
        let settled_counts = backend.analyses.counts();
        let cpu_before = process_cpu_now();
        let wall_before = std::time::Instant::now();
        let mut last = warm_text.clone();
        let mut last_edit_at = std::time::Instant::now();
        for keystroke in 0..keystrokes {
            last = format!("{entry_text}\n// keystroke {keystroke}\n");
            last_edit_at = std::time::Instant::now();
            backend
                .did_change(whole_file_change(&uri, 3 + keystroke as i32, &last))
                .await;
            if keystroke + 1 < keystrokes {
                tokio::time::sleep(Duration::from_millis(DEBOUNCE_MS + 20)).await;
            }
        }
        assert!(
            settled_on(backend, &uri, &last).await,
            "the last keystroke's analysis lands",
        );
        let last_keystroke_wall = last_edit_at.elapsed().as_secs_f64() * 1000.0;
        let burst_wall = wall_before.elapsed().as_secs_f64() * 1000.0;
        let burst_cpu = cpu_before
            .zip(process_cpu_now())
            .map(|(before, after)| after.saturating_sub(before).as_secs_f64() * 1000.0);

        let counts = backend.analyses.counts();
        let started = counts.started - settled_counts.started;
        let landed_count = counts.landed - settled_counts.landed;
        let cancelled = counts.cancelled - settled_counts.cancelled;
        row(
            name,
            "burst_per_keystroke",
            burst_cpu.map(|cpu| cpu / keystrokes as f64),
            burst_wall / keystrokes as f64,
            keystrokes,
        );
        row(name, "last_keystroke", None, last_keystroke_wall, 1);
        println!(
            "M26 burst {name}: load={} keystrokes={keystrokes} started={started} \
             landed={landed_count} cancelled={cancelled}",
            loadavg_1m(),
        );

        let (Some(full_cpu), Some(burst_cpu)) = (full_cpu, burst_cpu) else {
            panic!(
                "no process CPU clock on this host, so the instrument cannot say anything \
                 load-proof (M15's rule); wall was {burst_wall:.1} ms at loadavg {}",
                loadavg_1m(),
            );
        };
        let per_keystroke = burst_cpu / keystrokes as f64;
        assert!(
            per_keystroke < full_cpu,
            "a keystroke of the burst cost {per_keystroke:.1} ms of process CPU against \
             {full_cpu:.1} ms for one WARM whole analysis of the same buffer — which is what \
             every keystroke of a burst cost before the checkpoints, so the two being equal \
             means nothing was cancelled (started={started} landed={landed_count} \
             cancelled={cancelled}, loadavg {})",
            loadavg_1m(),
        );
    }

    /// **The cancel latency**: how long after the token is set does the
    /// analysis thread actually stop?
    ///
    /// The checkpoints are placed at the phase boundaries the
    /// `VILAN_PHASE_TIMING` line names and per call site inside the checks that
    /// dominate them, so the answer depends on WHERE in the analysis the cancel
    /// lands — which is why this measures at several points through one
    /// analysis's own duration rather than at one. A cancel that arrives during
    /// the module load waits for the entry tail to begin; one that arrives in
    /// the checks stops within a call site.
    ///
    /// Recorded, and asserted only on the two facts that make the number mean
    /// anything: the analysis really was cancelled (it answered `None`), and it
    /// stopped in less time than it had left to run.
    #[test]
    #[ignore = "E121: the cancel-latency instrument (M26) — a generated 1,791-function exhibit, minutes of analysis; run deliberately (proposal/editor-latency.md §4.2)"]
    fn cancel_latency_on_the_exhibit() {
        use crate::keystroke::gate::loadavg_1m;
        use vilan_core::cancel::CancelToken;

        let (directory, entry) = exhibit(crate::keystroke::gate::GATE_FUNCTIONS);
        let text = crate::keystroke::gate::EXHIBIT_ENTRY;
        let std_dir = crate::document::tests::std_root();

        // The reference: whole analyses, uncancelled, so the fractions below
        // are fractions of something measured on THIS machine — WARM, because
        // that is what the cancelled runs below are, and the FASTEST of three,
        // because the failure mode of an over-long reference is a sleep that
        // outlasts the analysis it was meant to interrupt. That reads as "the
        // cancel did not land" when what happened is that there was nothing
        // left to cancel, so the rows say which (`count` is 1 when the analysis
        // really was stopped) and assert nothing when they missed.
        let mut whole = Duration::MAX;
        for _ in 0..3 {
            let started = std::time::Instant::now();
            let document =
                Document::analyze_cancellable(text, &std_dir, &entry, &CancelToken::new())
                    .expect("an uncancelled analysis answers");
            whole = whole.min(started.elapsed());
            assert!(document.program.is_some(), "the exhibit analyzes");
            drop(document);
        }
        row(
            "syn1791",
            "whole_analysis",
            None,
            whole.as_secs_f64() * 1000.0,
            1,
        );

        for percent in [10u32, 25, 50, 75, 90] {
            let token = CancelToken::new();
            let analysis = {
                let token = token.clone();
                let std_dir = std_dir.clone();
                let entry = entry.clone();
                std::thread::spawn(move || {
                    Document::analyze_cancellable(text, &std_dir, &entry, &token)
                })
            };
            std::thread::sleep(whole.mul_f64(f64::from(percent) / 100.0));
            let cancelled_at = std::time::Instant::now();
            token.cancel();
            let answer = analysis.join().expect("the analysis thread");
            let latency = cancelled_at.elapsed();
            let stopped = answer.is_none();
            row(
                "syn1791",
                &format!("cancel_at_{percent}pct"),
                None,
                latency.as_secs_f64() * 1000.0,
                usize::from(stopped),
            );
            println!(
                "M26 cancel latency: load={} at {percent}% of {:.0} ms the thread stopped \
                 {:.0} ms after the token was set (cancelled={stopped})",
                loadavg_1m(),
                whole.as_secs_f64() * 1000.0,
                latency.as_secs_f64() * 1000.0,
            );
            if stopped {
                assert!(
                    latency < whole,
                    "a cancel at {percent}% took {latency:?} to land, which is longer than the \
                     whole analysis ({whole:?}) — the checkpoints are not where the time is",
                );
            }
        }
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// M26's numbers on the generated exhibit at kolt's size (1,791 functions).
    /// Minutes of analysis — run deliberately, like the latency gate it shares
    /// its subject with.
    #[tokio::test]
    #[ignore = "E121: the cancellation instrument (M26) — a generated 1,791-function exhibit and a ten-keystroke burst, minutes of analysis; run deliberately (proposal/editor-latency.md §4.2)"]
    async fn cancellation_measurement_on_the_exhibit() {
        let (directory, entry) = exhibit(crate::keystroke::gate::GATE_FUNCTIONS);
        burst_measurement("syn1791", &entry, crate::keystroke::gate::EXHIBIT_ENTRY, 10).await;
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// The same instrument over a REAL file, named by `VILAN_M26_SUBJECT`.
    ///
    /// An environment variable rather than a fixture, and that is the point:
    /// the owner's standing rule is that kolt is never integrated into this
    /// codebase — no fixture, no golden, no copy — so the application evidence
    /// is produced by pointing this at a checkout that lives elsewhere and
    /// reading the rows. With the variable unset there is nothing to measure
    /// and the test says so rather than pretending.
    #[tokio::test]
    #[ignore = "E121: the cancellation instrument (M26) over an external subject; set VILAN_M26_SUBJECT to a .vl file in its own package and run deliberately"]
    async fn cancellation_measurement_on_an_external_subject() {
        let Ok(path) = std::env::var("VILAN_M26_SUBJECT") else {
            panic!(
                "VILAN_M26_SUBJECT is unset: this instrument measures a file that lives \
                 outside this repository (the owner's rule — kolt is read-only evidence, \
                 never a fixture here), so there is nothing for it to measure",
            );
        };
        let entry = PathBuf::from(path);
        let text = std::fs::read_to_string(&entry).expect("the subject is readable");
        let name = entry
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or("external")
            .to_string();
        burst_measurement(&name, &entry, &text, 10).await;
    }
}

/// E116: a file's platform color is decided by which ENTRY reaches it, and the
/// reachability walk is per-analysis — so the coloring only moves when the file
/// is re-analyzed, and nothing used to re-analyze a file because SOMEONE ELSE'S
/// import graph changed. The owner's report: an unreferenced file falls back to
/// the process layer (E113's designated-entry rule, correct), then keeps that
/// color after the import that reaches it is written, until the server is
/// restarted.
///
/// Driven through the real notification handlers, because the bug is entirely
/// in which documents the server chooses to re-analyze.
#[cfg(test)]
mod package_recolor_tests {
    use super::session_leak_tests::{open_params, whole_file_change};
    use super::snapshot_consistency_tests::backend;
    use super::*;

    /// The kolt shape: a browser `client`, a node `server`, the process side
    /// designated — so a module NO entry reaches falls back to process.
    const MANIFEST: &str = "[package]\nname = \"app\"\ndefault-entry = \"server\"\n\n\
         [entry.client]\ntarget = \"browser\"\n\n[entry.server]\n";
    /// A module using the BROWSER `View`'s `element` field: clean under
    /// `browser`, "no field 'element'" under any process target.
    const WIDGET: &str = "import std::web::ui::{ View, view };\n\n\
         fun attach(): View {\n\tlet root = view(\"div\");\n\t\
         root.element.set_attribute(\"id\", \"app\");\n\troot\n}\n";
    const CLIENT_WITHOUT_IMPORT: &str =
        "import std::io::print;\n\nfun main() {\n\tprint(\"client\");\n}\n";
    const CLIENT_WITH_IMPORT: &str =
        "import pkg::widget::attach;\n\nfun main() {\n\tattach();\n}\n";
    const SERVER: &str = "import std::io::print;\n\nfun main() {\n\tprint(\"server\");\n}\n";

    /// The fixture package on disk, and the URIs of the two files the editor
    /// opens. Uniquified per test process and per thread, like every other
    /// workspace fixture here.
    fn workspace(name: &str) -> (PathBuf, Url, Url) {
        let directory = std::env::temp_dir().join(format!(
            "vilan-recolor-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id(),
        ));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(directory.join("src")).expect("a scratch directory");
        for (relative, contents) in [
            ("vilan.toml", MANIFEST),
            ("src/widget.vl", WIDGET),
            ("src/client.vl", CLIENT_WITHOUT_IMPORT),
            ("src/server.vl", SERVER),
        ] {
            std::fs::write(directory.join(relative), contents).expect("a source file");
        }
        let widget = Url::from_file_path(directory.join("src/widget.vl")).expect("a file url");
        let client = Url::from_file_path(directory.join("src/client.vl")).expect("a file url");
        (directory, widget, client)
    }

    /// Whether the open document at `uri` is currently publishing the
    /// process-`View` error — the exact squiggle the owner sees on a
    /// browser-only file colored as process.
    fn colored_as_process(backend: &Backend, uri: &Url) -> bool {
        backend
            .documents
            .get(uri)
            .expect("open")
            .published_diagnostics()
            .iter()
            .any(|item| item.message.contains("has no field 'element'"))
    }

    /// Wait for the debounced analysis and the sweep it triggers to settle.
    /// Polls rather than sleeping a fixed span: the analysis is real work on a
    /// blocking thread, and a loaded machine is exactly when a fixed sleep
    /// turns a pin into a flake.
    async fn settled(backend: &Backend, uri: &Url, expected: bool) -> bool {
        let deadline = std::time::Instant::now() + ANALYSIS_LIVENESS;
        while std::time::Instant::now() < deadline {
            if colored_as_process(backend, uri) == expected {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        false
    }

    /// Waits for an OPEN's own analysis to land (E123: it is scheduled, not
    /// run on the notification handler). Distinct from [`settled`], which polls
    /// a diagnostic: "no error yet" and "no analysis yet" look the same from
    /// there, and the premise assertions below would be vacuous.
    async fn analyzed(backend: &Backend, uri: &Url) -> bool {
        // The file's one `ANALYSIS_LIVENESS`, like [`settled`]: this waits for
        // the same kind of work on the same box — two whole analyses of a
        // two-file package, now started CONCURRENTLY because each open
        // schedules its own (E123).
        let deadline = std::time::Instant::now() + ANALYSIS_LIVENESS;
        while std::time::Instant::now() < deadline {
            if backend
                .documents
                .get(uri)
                .is_some_and(|document| document.analysis_revision() > 0)
            {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        false
    }

    #[tokio::test]
    async fn a_package_import_edit_recolors_the_open_file_it_reaches() {
        let (directory, widget_uri, client_uri) = workspace("import");
        let (service, _socket) = backend();
        let backend = service.inner();
        backend.did_open(open_params(&widget_uri, WIDGET)).await;
        backend
            .did_open(open_params(&client_uri, CLIENT_WITHOUT_IMPORT))
            .await;
        assert!(
            analyzed(backend, &widget_uri).await && analyzed(backend, &client_uri).await,
            "both opens' analyses land (they are scheduled, not inline — E123), \
             which is the settled starting state this pin edits from",
        );
        assert!(
            colored_as_process(backend, &widget_uri),
            "no entry reaches the widget yet, so `default-entry = \"server\"` colors it process \
             — E113's fallback, and the premise of this pin",
        );

        // The entry gains the import that reaches it. The widget's own buffer
        // does not move, and it does not depend on the entry — the entry
        // depends on IT — so the dependency-edge sweep finds nothing to do.
        backend
            .did_change(whole_file_change(&client_uri, 2, CLIENT_WITH_IMPORT))
            .await;
        assert!(
            settled(backend, &widget_uri, false).await,
            "the error must clear without a restart: the widget is now reached by the browser \
             entry, so it analyzes as browser",
        );
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[tokio::test]
    async fn removing_the_import_colors_the_file_back() {
        // The mirror, so the sweep is not one-way: deleting the import makes
        // the widget unreached again and the process fallback returns. A fix
        // that only ever re-colored TOWARD browser would pass the first pin
        // and fail this one.
        let (directory, widget_uri, client_uri) = workspace("removal");
        std::fs::write(directory.join("src/client.vl"), CLIENT_WITH_IMPORT).expect("a source file");
        let (service, _socket) = backend();
        let backend = service.inner();
        backend.did_open(open_params(&widget_uri, WIDGET)).await;
        backend
            .did_open(open_params(&client_uri, CLIENT_WITH_IMPORT))
            .await;
        assert!(
            analyzed(backend, &widget_uri).await && analyzed(backend, &client_uri).await,
            "both opens' analyses land (they are scheduled, not inline — E123), \
             which is the settled starting state this pin edits from",
        );
        assert!(
            !colored_as_process(backend, &widget_uri),
            "the browser entry reaches it, so it starts clean",
        );
        backend
            .did_change(whole_file_change(&client_uri, 2, CLIENT_WITHOUT_IMPORT))
            .await;
        assert!(
            settled(backend, &widget_uri, true).await,
            "unreached again: the designated process entry colors it once more",
        );
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// The decision itself, without a server. An ordinary body edit leaves the
    /// `pkg::` graph exactly where it was, so it must NOT drag every open file
    /// in the package through a re-analysis — the sweep is the expensive half
    /// of a typing pause, and widening it unconditionally would undo B39a.
    #[test]
    fn an_edit_that_does_not_move_the_graph_recolors_nothing() {
        let root = PathBuf::from("/pkg/src");
        assert_eq!(
            recolored_package(Some((7, root.clone())), Some((7, root.clone()))),
            None,
            "same package, same reach",
        );
        assert_eq!(
            recolored_package(Some((7, root.clone())), Some((9, root.clone()))),
            Some(root.clone()),
            "the reach moved: the whole package is re-colored",
        );
        assert_eq!(
            recolored_package(None, Some((7, root.clone()))),
            Some(root.clone()),
            "a file that had no package and now has one re-colors it",
        );
        assert_eq!(
            recolored_package(Some((7, root)), None),
            None,
            "a file with no package of its own sweeps nobody",
        );
    }
}

/// E112: `line_indices` is a by-path cache of files that are on disk and not
/// buffered, and it had no invalidation — documented as safe because it was
/// "written for `std`, whose files do not change". Stability was never a
/// property of the key. A workspace file is exempt only while a buffer is
/// registered for it, so a file cached before it was ever opened kept its
/// pre-edit index across the whole open/edit/save/close cycle, and every later
/// cross-file reference into it converted spans through the wrong line breaks.
/// Correctness, not perf — a wrong position, published.
#[cfg(test)]
mod line_index_cache_tests {
    use super::snapshot_consistency_tests::backend;
    use super::*;

    /// A scratch file with `contents`, in a directory unique to this test.
    fn scratch(name: &str, contents: &str) -> (PathBuf, PathBuf) {
        let directory = std::env::temp_dir().join(format!(
            "vilan-line-index-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id(),
        ));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).expect("a scratch directory");
        let path = directory.join("module.vl");
        std::fs::write(&path, contents).expect("a source file");
        (directory, path)
    }

    #[test]
    fn a_file_that_changed_on_disk_is_re_indexed() {
        // One line, then three: the line breaks the index converts through move,
        // which is exactly what a stale entry gets wrong.
        let (directory, path) = scratch("stale", "fun answer(): i32 { 1 }\n");
        let (service, _socket) = backend();
        let backend = service.inner();
        let first = backend.line_index_for(&path).expect("readable");
        assert_eq!(
            first.position(20).line,
            0,
            "the one-line file puts every offset on line 0",
        );
        // The file is rewritten under the server — a save from another window,
        // a `git checkout`, a generator. Nothing notifies it.
        std::fs::write(&path, "fun answer(): i32 {\n\t1\n}\n").expect("a rewrite");
        let second = backend.line_index_for(&path).expect("readable");
        assert_eq!(
            second.position(21).line,
            1,
            "the index must describe the file that is there now, not the one that was",
        );
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn an_unchanged_file_still_answers_from_the_cache() {
        // The other half: the validation must not turn the cache off. An
        // unchanged file answers with the very same `Arc` — no re-read, no
        // re-index, which is the whole reason the map exists.
        let (directory, path) = scratch("cached", "fun answer(): i32 { 1 }\n");
        let (service, _socket) = backend();
        let backend = service.inner();
        let first = backend.line_index_for(&path).expect("readable");
        let second = backend.line_index_for(&path).expect("readable");
        assert!(
            Arc::ptr_eq(&first, &second),
            "an unchanged file is served from the cache",
        );
        assert_eq!(backend.line_indices.len(), 1, "one entry, not two");
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_buffered_file_is_never_cached() {
        // Unchanged from before, and re-pinned here because the stamp must not
        // become an excuse to start caching a buffer: its text is one keystroke
        // old on disk, and the overlay is the truth.
        let (directory, path) = scratch("buffered", "fun answer(): i32 { 1 }\n");
        let (service, _socket) = backend();
        let backend = service.inner();
        vilan_core::analyzer::set_document_overlay(&path, Some("fun answer(): i32 { 2 }\n".into()));
        let first = backend.line_index_for(&path).expect("readable");
        let second = backend.line_index_for(&path).expect("readable");
        assert!(!Arc::ptr_eq(&first, &second), "indexed fresh every time");
        assert!(backend.line_indices.is_empty(), "and never stored");
        vilan_core::analyzer::set_document_overlay(&path, None);
        let _ = std::fs::remove_dir_all(&directory);
    }
}

/// E132: `linkedEditingRange` answers in LIVE coordinates, so the pair the
/// client mirrors keystrokes between names the tags the user is looking at.
///
/// This is the one handler whose answer the client turns into EDITS without
/// asking again: VS Code accepts the pair when a returned range contains the
/// caret and then types every keystroke into both. Answered in the analyzed
/// snapshot's coordinates — a raw parse of `analyzed_text()`, converted through
/// `analyzed_offset`/`analyzed_range` — the pair named where the tags SAT when
/// the last analysis ran, and during the debounce (150 ms plus the analysis)
/// that is a pair of live lines with no tag on them. The owner's report was
/// "editing under element syntax deletes unrelated text"; the repro is one line
/// typed above an element and then typing where the tag used to be.
///
/// The three pins are the two halves of the claim plus its non-vacuity: the
/// answer follows the buffer during an unlanded edit, the caret that used to be
/// armed on unrelated code is not armed any more, and the control after the
/// analysis lands is unchanged.
#[cfg(test)]
mod linked_editing_range_tests {
    use super::snapshot_consistency_tests::backend;
    use super::*;
    use crate::document::tests::std_root;

    /// An element with a real statement line available to insert above it, so
    /// the stale answer has live CODE to land on rather than blank space.
    const VIEW: &str = "import std::web::ui::{ view, View };\n\nfun page(): View {\n\t<div>\n\t\t\"hello world\"\n\t</div>\n}\n";

    fn open(backend: &Backend, text: &str) -> Url {
        let uri = Url::parse("file:///linked/page.vl").expect("a url");
        backend.documents.insert(
            uri.clone(),
            Document::analyze(text, &std_root(), Path::new("page.vl")),
        );
        uri
    }

    async fn ranges(backend: &Backend, uri: &Url, position: Position) -> Option<Vec<Range>> {
        backend
            .linked_editing_range(LinkedEditingRangeParams {
                text_document_position_params: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri: uri.clone() },
                    position,
                },
                work_done_progress_params: Default::default(),
            })
            .await
            .expect("the handler never errors")
            .map(|answer| answer.ranges)
    }

    /// The live text a returned range covers — what the client would actually
    /// be typing into.
    fn live_text(backend: &Backend, uri: &Url, range: Range) -> String {
        let document = backend.documents.get(uri).expect("open");
        let start = document.line_index.offset(range.start);
        let end = document.line_index.offset(range.end);
        document.text[start.min(document.text.len())..end.min(document.text.len())].to_string()
    }

    /// Half one: with an unlanded insert above the element, the caret ON THE
    /// TAG (where it now is) gets the pair, and both ranges cover the live
    /// `section` tags. Before E132 this answered `None` — the feature was dead
    /// during exactly the typing it exists for.
    #[tokio::test]
    async fn the_mirrored_pair_lands_on_the_tags_in_live_text() {
        let (service, _socket) = backend();
        let backend = service.inner();
        let uri = open(backend, VIEW);
        // One line typed above the element; the analysis has not landed.
        let live = VIEW.replacen("\t<div>", "\tlet counter = 1;\n\t<div>", 1);
        backend
            .documents
            .get_mut(&uri)
            .expect("open")
            .set_text(&live);
        assert!(
            backend.documents.get(&uri).expect("open").is_stale(),
            "the pin needs the debounce window it describes",
        );
        // The open tag now sits on live line 4.
        let answer = ranges(backend, &uri, Position::new(4, 3))
            .await
            .expect("a pair for the caret on the tag");
        assert_eq!(answer.len(), 2);
        assert_eq!(live_text(backend, &uri, answer[0]), "div");
        assert_eq!(live_text(backend, &uri, answer[1]), "div");
    }

    /// Half two, the corrupting half: the caret on the line the tag OCCUPIED
    /// when the analysis ran — live line 3, now `let counter = 1;` — gets no
    /// pair. This is the assertion that reds on the shipped code: it answered
    /// open=3:2–3:9 close=5:3–5:10 there, the open range contains the caret, so
    /// the client accepted the pair and mirrored keystrokes into two lines of
    /// unrelated live code.
    #[tokio::test]
    async fn a_caret_on_the_tags_old_line_is_not_armed() {
        let (service, _socket) = backend();
        let backend = service.inner();
        let uri = open(backend, VIEW);
        let live = VIEW.replacen("\t<div>", "\tlet counter = 1;\n\t<div>", 1);
        backend
            .documents
            .get_mut(&uri)
            .expect("open")
            .set_text(&live);
        let caret = Position::new(3, 4);
        assert_eq!(
            live_text(
                backend,
                &uri,
                Range::new(Position::new(3, 1), Position::new(3, 17))
            ),
            "let counter = 1;",
            "the pin needs the caret to be on the inserted line, not a tag",
        );
        assert_eq!(
            ranges(backend, &uri, caret).await,
            None,
            "there is no tag under the caret, so nothing may be mirrored",
        );
    }

    /// The control: once the analysis lands, the answer is the same pair it
    /// always was. The live parse is not a licence for the feature to change
    /// its answer on a settled buffer.
    #[tokio::test]
    async fn the_pair_is_unchanged_once_the_analysis_lands() {
        let (service, _socket) = backend();
        let backend = service.inner();
        let live = VIEW.replacen("\t<div>", "\tlet counter = 1;\n\t<div>", 1);
        let uri = open(backend, &live);
        assert!(!backend.documents.get(&uri).expect("open").is_stale());
        for (label, position) in [
            ("the open tag", Position::new(4, 3)),
            ("the close tag", Position::new(6, 4)),
        ] {
            let answer = ranges(backend, &uri, position)
                .await
                .unwrap_or_else(|| panic!("a pair from {label}"));
            assert_eq!(live_text(backend, &uri, answer[0]), "div", "{label}");
            assert_eq!(live_text(backend, &uri, answer[1]), "div", "{label}");
        }
        assert_eq!(
            ranges(backend, &uri, Position::new(3, 4)).await,
            None,
            "and a caret on a plain statement is still not a tag",
        );
    }
}

/// E127: a file that appears on disk is offered by the next completion, with
/// no edit to the open buffer.
///
/// The client has always sent `workspace/didChangeWatchedFiles`; the server
/// registered no handler and `tower-lsp` dropped them. The consequence is not
/// a wrong answer but a LATE one: `modules_in_root` is a `read_dir` the
/// analyzer performs, captured per analysis (M25), so a module written by a
/// generator or arriving with a `git checkout` is offered only once something
/// else happens to re-analyze — an edit to an unrelated buffer, or a restart.
///
/// Driven through the real notification handler against a real directory,
/// because every part of the claim is about the server's own choice of what to
/// re-analyze. Non-vacuous by construction: the same completion is asked
/// BEFORE the file exists and asserted not to offer it, so a pin that passed
/// because the module was always there would red on its first half.
#[cfg(test)]
mod watched_files_tests {
    use super::session_leak_tests::open_params;
    use super::snapshot_consistency_tests::backend;
    use super::*;

    const MANIFEST: &str = "[package]\nname = \"app\"\n";
    /// An import path with nothing after `pkg::` — the completion that reads
    /// the package's module listing, and the one the B4 import steer is built
    /// on. The buffer is never edited after the open.
    const ENTRY: &str = "import pkg::\n\nfun main() {\n}\n";
    const ARRIVING: &str = "fun helper(): i32 {\n\t1\n}\n";

    fn workspace(name: &str) -> (PathBuf, Url) {
        let directory = std::env::temp_dir().join(format!(
            "vilan-watched-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id(),
        ));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(directory.join("src")).expect("a scratch directory");
        std::fs::write(directory.join("vilan.toml"), MANIFEST).expect("a manifest");
        std::fs::write(directory.join("src/main.vl"), ENTRY).expect("an entry");
        let entry = Url::from_file_path(directory.join("src/main.vl")).expect("a file url");
        (directory, entry)
    }

    /// The module names `import pkg::|` offers on line 0.
    async fn module_completions(backend: &Backend, uri: &Url) -> Vec<String> {
        let response = backend
            .completion(CompletionParams {
                text_document_position: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri: uri.clone() },
                    position: Position::new(0, 12),
                },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
                context: None,
            })
            .await
            .expect("completion answers");
        match response {
            Some(CompletionResponse::Array(items)) => {
                items.into_iter().map(|item| item.label).collect()
            }
            None => Vec::new(),
            other => panic!("the array form is expected, got {other:?}"),
        }
    }

    /// Waits for an open's scheduled analysis to land (E123).
    async fn analyzed(backend: &Backend, uri: &Url) -> bool {
        let deadline = std::time::Instant::now() + ANALYSIS_LIVENESS;
        while std::time::Instant::now() < deadline {
            if backend
                .documents
                .get(uri)
                .is_some_and(|document| document.analysis_revision() > 0)
            {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        false
    }

    /// Waits for the completion to offer `name`. Polls rather than sleeping:
    /// the sweep the notification starts is a real analysis on a blocking
    /// thread, and a fixed sleep is what turns a pin like this into a flake on
    /// a loaded box.
    async fn offers(backend: &Backend, uri: &Url, name: &str) -> bool {
        let deadline = std::time::Instant::now() + ANALYSIS_LIVENESS;
        while std::time::Instant::now() < deadline {
            if module_completions(backend, uri)
                .await
                .iter()
                .any(|label| label == name)
            {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        false
    }

    fn created(path: &std::path::Path) -> DidChangeWatchedFilesParams {
        DidChangeWatchedFilesParams {
            changes: vec![FileEvent {
                uri: Url::from_file_path(path).expect("a file url"),
                typ: FileChangeType::CREATED,
            }],
        }
    }

    #[tokio::test]
    async fn a_module_that_appears_on_disk_is_offered_by_the_next_completion() {
        let (directory, entry_uri) = workspace("created");
        let (service, _socket) = backend();
        let backend = service.inner();
        backend.did_open(open_params(&entry_uri, ENTRY)).await;
        assert!(
            analyzed(backend, &entry_uri).await,
            "the open's analysis lands (it is scheduled, not inline — E123), \
             which is the settled starting state this pin changes the disk from",
        );
        let before = module_completions(backend, &entry_uri).await;
        assert!(
            !before.contains(&"helper".to_string()),
            "the module does not exist yet — the premise of this pin: {before:?}",
        );

        // Something that is not the editor writes a new package module. The
        // open buffer is untouched, and stays untouched for the rest of this
        // test.
        let arrived = directory.join("src/helper.vl");
        std::fs::write(&arrived, ARRIVING).expect("a new module");
        backend.did_change_watched_files(created(&arrived)).await;

        assert!(
            offers(backend, &entry_uri, "helper").await,
            "the notification must re-analyze the package, so the module \
             listing the completion reads includes the new file",
        );
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// The other direction, so the sweep is not one-way: a module DELETED off
    /// disk stops being offered. A handler that only ever swept on creation
    /// would pass the pin above and fail this one.
    #[tokio::test]
    async fn a_module_deleted_off_disk_stops_being_offered() {
        let (directory, entry_uri) = workspace("deleted");
        let doomed = directory.join("src/spare.vl");
        std::fs::write(&doomed, ARRIVING).expect("a module to delete");
        let (service, _socket) = backend();
        let backend = service.inner();
        backend.did_open(open_params(&entry_uri, ENTRY)).await;
        assert!(analyzed(backend, &entry_uri).await);
        assert!(
            module_completions(backend, &entry_uri)
                .await
                .contains(&"spare".to_string()),
            "the module is offered while it exists — the premise of this pin",
        );

        std::fs::remove_file(&doomed).expect("the module goes away");
        backend
            .did_change_watched_files(DidChangeWatchedFilesParams {
                changes: vec![FileEvent {
                    uri: Url::from_file_path(&doomed).expect("a file url"),
                    typ: FileChangeType::DELETED,
                }],
            })
            .await;

        let deadline = std::time::Instant::now() + ANALYSIS_LIVENESS;
        let mut gone = false;
        while std::time::Instant::now() < deadline {
            if !module_completions(backend, &entry_uri)
                .await
                .contains(&"spare".to_string())
            {
                gone = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(gone, "a deleted module must stop being offered");
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// The manifest arm, and the shape of the sweep the notification widens
    /// to. A `vilan.toml` stands for its own DIRECTORY — it is in no program's
    /// `canonical_sources`, so the dependency edge finds nothing to sweep for
    /// it, exactly as a manifest SAVE found nothing before E116 gave it the
    /// same treatment. A source file stands for the package root of the open
    /// document that contains it, which is the set a creation is invisible to.
    #[tokio::test]
    async fn a_watched_event_names_the_root_its_sweep_covers() {
        let (directory, entry_uri) = workspace("root");
        let (service, _socket) = backend();
        let backend = service.inner();
        backend.did_open(open_params(&entry_uri, ENTRY)).await;
        assert!(analyzed(backend, &entry_uri).await);
        let manifest_directory = vilan_core::util::canonical_path(&directory);
        // The package root the analysis resolved is the SOURCE root, one level
        // below the manifest — which the manifest's own directory contains, so
        // both answers sweep the same open documents.
        let source_root = vilan_core::util::canonical_path(directory.join("src"));
        assert!(source_root.starts_with(&manifest_directory));
        let manifest = Url::from_file_path(directory.join("vilan.toml")).expect("a file url");
        assert_eq!(
            backend.watched_sweep_root(&manifest),
            Some(manifest_directory),
            "a manifest stands for its own directory",
        );
        let arriving = Url::from_file_path(directory.join("src/helper.vl")).expect("a file url");
        assert_eq!(
            backend.watched_sweep_root(&arriving),
            Some(source_root),
            "a source file stands for the package root that contains it",
        );
        let elsewhere = Url::from_file_path(std::env::temp_dir().join("unrelated-vilan-file.vl"))
            .expect("a file url");
        assert_eq!(
            backend.watched_sweep_root(&elsewhere),
            None,
            "a file no open package contains widens nothing — the dependency \
             edge alone is the right gate there",
        );
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// An event on a file the editor has OPEN is ignored: the buffer is the
    /// truth there, `did_change`/`did_save` own that path, and acting on the
    /// disk copy would schedule an analysis of text the user has typed past.
    /// Pinned through the observable consequence — the world revision, which
    /// every other arm of this handler moves.
    #[tokio::test]
    async fn an_event_on_an_open_buffer_is_ignored() {
        let (directory, entry_uri) = workspace("buffered");
        let (service, _socket) = backend();
        let backend = service.inner();
        backend.did_open(open_params(&entry_uri, ENTRY)).await;
        assert!(analyzed(backend, &entry_uri).await);
        let before = backend.revision.load(Ordering::SeqCst);
        backend
            .did_change_watched_files(created(&directory.join("src/main.vl")))
            .await;
        assert_eq!(
            backend.revision.load(Ordering::SeqCst),
            before,
            "the open buffer's own file moves nothing",
        );
        // …and neither does a file this server has no business with.
        std::fs::write(directory.join("notes.md"), "not vilan\n").expect("a stray file");
        backend
            .did_change_watched_files(created(&directory.join("notes.md")))
            .await;
        assert_eq!(backend.revision.load(Ordering::SeqCst), before);
        let _ = std::fs::remove_dir_all(&directory);
    }
}

/// E124's clock, driven through the real notification handlers: **the paint is
/// withdrawn the moment a change arrives and returns only when the package
/// union lands again** (`proposal/dead-code-paint.md` §3.2, determination 8).
///
/// The rule is asymmetric and the asymmetry is the whole design. A stale gray
/// on an item the user has just started calling from ANOTHER file says "dead"
/// about live code, and the response a gray asks for is deletion — that is the
/// worst outcome paint has. A missing gray on an item that has just become
/// unused is merely late. So: downgraded on edit, upgraded on land.
///
/// A wall-clock pin (it waits for the debounced analysis and then for the
/// package clock's idle timer), so it joins the `wall-clock-waits` group in
/// `.config/nextest.toml` beside `package_recolor_tests`, whose shape it is.
#[cfg(test)]
mod dead_item_clock_tests {
    use super::session_leak_tests::{open_params, whole_file_change};
    use super::snapshot_consistency_tests::backend;
    use super::*;

    const MANIFEST: &str = "[package]\nname = \"app\"\ndefault-entry = \"server\"\n\n[entry.client]\n\n[entry.server]\n";
    const CLIENT: &str =
        "import pkg::shared::used_by_client;\n\nfun main() {\n\tused_by_client();\n}\n";
    const SERVER: &str = "import std::io::print;\n\nfun main() {\n\tprint(\"s\");\n}\n";
    const SHARED: &str = "import std::io::print;\n\n\
         fun used_by_client() {\n\tprint(\"c\");\n}\n\n\
         fun used_by_nobody() {\n\tprint(\"n\");\n}\n";

    fn workspace() -> (PathBuf, Url) {
        let directory = std::env::temp_dir().join(format!(
            "vilan-e124-clock-{}-{:?}",
            std::process::id(),
            std::thread::current().id(),
        ));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(directory.join("src")).expect("a scratch directory");
        for (relative, contents) in [
            ("vilan.toml", MANIFEST),
            ("src/client.vl", CLIENT),
            ("src/server.vl", SERVER),
            ("src/shared.vl", SHARED),
        ] {
            std::fs::write(directory.join(relative), contents).expect("a source file");
        }
        let shared = Url::from_file_path(directory.join("src/shared.vl")).expect("a file url");
        (directory, shared)
    }

    /// How many top-level items the server is currently fading in `uri` — read
    /// off the open document, which is where `publish_document` leaves the
    /// union it served the last publish from.
    fn grays(backend: &Backend, uri: &Url) -> usize {
        backend
            .documents
            .get(uri)
            .map(|document| document.dead_item_spans().len())
            .unwrap_or(0)
    }

    async fn wait_for_grays(backend: &Backend, uri: &Url, wanted: bool) -> bool {
        let deadline = std::time::Instant::now() + ANALYSIS_LIVENESS;
        while std::time::Instant::now() < deadline {
            if (grays(backend, uri) > 0) == wanted {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        false
    }

    /// E294: the server declares its package's ENTRIES to the base cache, so
    /// the budget is sized by the worlds the clock's legs are served from —
    /// and withdraws them when the package's last document closes. Only
    /// `shared.vl` is open: neither entry is live (M67's exemption cannot
    /// reach them), which is the shape that evicted kolt's server world on 4
    /// of 6 pauses.
    #[tokio::test]
    async fn the_packages_entries_size_the_base_cache_while_a_document_is_open() {
        let (directory, shared) = workspace();
        let (service, _socket) = backend();
        let server = service.inner();
        assert_eq!(
            vilan_core::analyzer::base_cache_session_entries(),
            (0, 0),
            "nothing declared before a document opens",
        );

        server.did_open(open_params(&shared, SHARED)).await;
        assert!(
            wait_for_grays(server, &shared, true).await,
            "the package clock lands a union — both entries' legs analyzed",
        );
        assert_eq!(
            vilan_core::analyzer::base_cache_session_entries(),
            (2, 2),
            "the package's two declared entries are the session's, and each \
             leg's admission taught the cache its key",
        );

        server
            .did_close(DidCloseTextDocumentParams {
                text_document: TextDocumentIdentifier {
                    uri: shared.clone(),
                },
            })
            .await;
        assert_eq!(
            vilan_core::analyzer::base_cache_session_entries(),
            (0, 0),
            "the package's last document closed: its entries stop sizing the \
             budget in the same breath",
        );
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// std-prefix P2 (E294's pinned half): **a world the session must rebuild
    /// takes std from the prefix its entries pin.** The package clock's union
    /// analyzes both declared entries; with the prefix layered under the
    /// world build, the client's world (std + `shared.vl`) is built over the
    /// std-only prefix and the entry PINS it (sized into the budget, never its
    /// victim; the server's std-only world is std itself, built and stored as
    /// before). An edit to `shared.vl` stales the client's world, and the
    /// union that lands again rebuilt it over the pinned prefix — std was not
    /// drained a second time. The pins go with the package's last document.
    /// std-prefix P3: a server starting COLD — no world in its base cache, no
    /// prefix pinned — takes std from the persisted prefix file a previous
    /// process wrote, instead of building it. The first open of this
    /// session's package builds the std-only prefix and writes the file (the
    /// world cache pointed at a scratch directory); the in-process caches are
    /// then cleared, which is what a fresh process starts with, and the next
    /// world build loads the file (the counters say so) and lands the same
    /// paint.
    #[tokio::test]
    async fn a_cold_start_loads_the_std_prefix_from_its_file() {
        vilan_core::incremental::set_std_prefix_layering(Some(true));
        let cache = std::env::temp_dir().join(format!(
            "vilan-lsp-world-cache-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&cache);
        vilan_core::incremental::set_world_cache(Some(Some(cache.clone())));
        let (directory, shared) = workspace();
        let (service, _socket) = backend();
        let server = service.inner();

        let (loads_before, writes_before, _) = vilan_core::analyzer::prefix_file_counts();
        server.did_open(open_params(&shared, SHARED)).await;
        assert!(
            wait_for_grays(server, &shared, true).await,
            "the package clock lands a union — both entries' legs analyzed",
        );
        let (_, writes_after_open, _) = vilan_core::analyzer::prefix_file_counts();
        assert!(
            writes_after_open > writes_before,
            "the first layered build of this process built the std prefix and wrote its \
             file: {writes_before} -> {writes_after_open} writes",
        );

        // A cold start, in this process: nothing remembered of worlds or files.
        vilan_core::analyzer::base_cache_clear();
        vilan_core::analyzer::prefix_files_forget();
        server
            .did_change(whole_file_change(
                &shared,
                2,
                &format!("{SHARED}\nfun just_typed() {{\n\tprint(\"t\");\n}}\n"),
            ))
            .await;
        assert!(
            wait_for_grays(server, &shared, false).await,
            "the edit withdraws the paint",
        );
        assert!(
            wait_for_grays(server, &shared, true).await,
            "and the union lands again",
        );
        let (loads_after, _, _) = vilan_core::analyzer::prefix_file_counts();
        assert!(
            loads_after > loads_before,
            "the rebuild after the cold start took std from the prefix FILE: \
             {loads_before} -> {loads_after} loads",
        );

        server
            .did_close(DidCloseTextDocumentParams {
                text_document: TextDocumentIdentifier {
                    uri: shared.clone(),
                },
            })
            .await;
        vilan_core::incremental::set_world_cache(None);
        vilan_core::incremental::set_std_prefix_layering(None);
        let _ = std::fs::remove_dir_all(&cache);
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[tokio::test]
    async fn a_world_rebuilt_after_an_edit_takes_std_from_the_pinned_prefix() {
        vilan_core::incremental::set_std_prefix_layering(Some(true));
        let (directory, shared) = workspace();
        let (service, _socket) = backend();
        let server = service.inner();

        server.did_open(open_params(&shared, SHARED)).await;
        assert!(
            wait_for_grays(server, &shared, true).await,
            "the package clock lands a union — both entries' legs analyzed",
        );
        let (pinned, held) = vilan_core::analyzer::base_cache_pinned_prefixes();
        assert!(
            pinned >= 1 && held == pinned,
            "the entries pin the prefix their worlds were built over: {pinned} pinned, \
             {held} held",
        );
        let (builds_before, hits_before) = vilan_core::analyzer::base_cache_prefix_stats();
        assert!(
            builds_before >= 1,
            "the client leg (std + `shared.vl`) was a layered build: {builds_before}"
        );

        server
            .did_change(whole_file_change(
                &shared,
                2,
                &format!("{SHARED}\nfun just_typed() {{\n\tprint(\"t\");\n}}\n"),
            ))
            .await;
        assert!(
            wait_for_grays(server, &shared, false).await,
            "the edit withdraws the paint",
        );
        assert!(
            wait_for_grays(server, &shared, true).await,
            "and the union lands again",
        );
        let (builds_after, hits_after) = vilan_core::analyzer::base_cache_prefix_stats();
        assert!(
            builds_after > builds_before && hits_after > hits_before,
            "the entries' worlds, stale after the edit, were rebuilt over the pinned \
             prefix: builds {builds_before} -> {builds_after}, prefix hits {hits_before} \
             -> {hits_after}",
        );

        server
            .did_close(DidCloseTextDocumentParams {
                text_document: TextDocumentIdentifier {
                    uri: shared.clone(),
                },
            })
            .await;
        assert_eq!(
            vilan_core::analyzer::base_cache_pinned_prefixes().0,
            0,
            "the package's last document closed: its entries unpin their prefixes",
        );
        vilan_core::incremental::set_std_prefix_layering(None);
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// E140: **the withdrawal is the cone, not the package.** An edit to a file
    /// no entry loads cannot move a term of the union, so the paint stays up.
    /// The first cut dropped the whole package's grays on any keystroke
    /// anywhere in it, which in a package of any size means the grays are off
    /// essentially all the time.
    ///
    /// The orphan is opened as its own document, which is what puts it in the
    /// package and gives `withdraw_package_grays_for` something to resolve; it
    /// is in no entry's closure, so it is outside the union's `sources`.
    #[tokio::test]
    async fn an_edit_outside_the_unions_cone_leaves_the_paint_up() {
        let (directory, shared) = workspace();
        std::fs::write(
            directory.join("src/orphan.vl"),
            "import std::io::print;\n\nfun nobody_loads_this() {\n\tprint(\"o\");\n}\n",
        )
        .expect("the orphan module");
        let orphan = Url::from_file_path(directory.join("src/orphan.vl")).expect("a file url");
        let (service, _socket) = backend();
        let server = service.inner();

        // The orphan is opened FIRST and waited for: `withdraw_package_grays_for`
        // resolves a document's package off its landed analysis, so an orphan
        // whose analysis has not landed resolves to no package at all and the
        // withdrawal never reaches the cone test. Waiting for it is what makes
        // this pin able to fail.
        let orphan_text =
            "import std::io::print;\n\nfun nobody_loads_this() {\n\tprint(\"o\");\n}\n";
        server.did_open(open_params(&orphan, orphan_text)).await;
        let deadline = std::time::Instant::now() + ANALYSIS_LIVENESS;
        while std::time::Instant::now() < deadline
            && server
                .documents
                .get(&orphan)
                .and_then(|document| document.manifest_dir().map(Path::to_path_buf))
                .is_none()
        {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(
            server
                .documents
                .get(&orphan)
                .and_then(|document| document.manifest_dir().map(Path::to_path_buf)),
            Some(vilan_core::util::canonical_path(&directory)),
            "the orphan resolves to the package, which is the premise",
        );

        server.did_open(open_params(&shared, SHARED)).await;
        assert!(
            wait_for_grays(server, &shared, true).await,
            "the package clock lands a union and `used_by_nobody` fades",
        );
        let union_before = server
            .package_unions
            .iter()
            .next()
            .map(|entry| entry.value().revision)
            .expect("a union");

        server
            .did_change(whole_file_change(
                &orphan,
                2,
                &format!("{orphan_text}\nfun also_nobodys() {{\n\tprint(\"a\");\n}}\n"),
            ))
            .await;
        assert!(
            !server.package_unions.is_empty(),
            "an edit outside the union's cone leaves it standing",
        );
        assert_eq!(
            server
                .package_unions
                .iter()
                .next()
                .map(|entry| entry.value().revision),
            Some(union_before),
            "and does not bump the package revision either",
        );
        assert_eq!(
            grays(server, &shared),
            1,
            "so the paint on the file the user is NOT editing stays up",
        );

        // The control: an edit INSIDE the cone still withdraws, so the
        // narrowing is about the relation rather than about withdrawal
        // having quietly stopped.
        server
            .did_change(whole_file_change(
                &shared,
                3,
                &format!("{SHARED}\nfun just_typed() {{\n\tprint(\"t\");\n}}\n"),
            ))
            .await;
        assert!(
            server.package_unions.is_empty(),
            "an edit to a file the entries DO load withdraws, as it always did",
        );
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// M104: **an open entry's landed analysis answers its own union leg.**
    ///
    /// The server analyzes an open file as the entry, so with `client.vl` open
    /// the dependency sweep re-lands the client's analysis after an edit to
    /// `shared.vl` — and the package clock, 600 ms later, analyzed the client
    /// AGAIN for its leg: the same `analyze_cancellable` over the same text,
    /// std and path, ~2 s of CPU per typing pause on kolt. The clock now takes
    /// the leg off the landed analysis when nothing has moved since it started,
    /// and analyzes only the entry that is not open (`server.vl`). The union it
    /// lands is the one it landed before: the paint is identical.
    #[tokio::test]
    async fn an_open_entrys_landed_analysis_answers_its_union_leg() {
        let (directory, shared) = workspace();
        let client = Url::from_file_path(directory.join("src/client.vl")).expect("a file url");
        open_entry_leg_is_reused(&client, &shared).await;
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// The same claim with the package opened through a SPELLING of its
    /// directory that is not the canonical one — a symlink here; on Windows
    /// the temp root's 8.3 short name (`RUNNER~1`), or an editor's
    /// lower-case, percent-encoded drive (`file:///c%3A/…`). The clock knows
    /// an entry by the manifest's canonical path and the documents map by the
    /// client's URI; it rebuilt a URI from the first and looked it up in the
    /// second, missed, and analyzed the open entry again (`(2, 0)`, red on
    /// `windows-latest` for the pin above). It resolves the entry to the open
    /// document's own URI now, canonical against canonical.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_open_entry_reached_by_another_spelling_still_answers_its_union_leg() {
        let (directory, _) = workspace();
        let spelled = directory.with_file_name(format!(
            "{}-link",
            directory
                .file_name()
                .expect("a scratch directory name")
                .to_string_lossy()
        ));
        let _ = std::fs::remove_file(&spelled);
        std::os::unix::fs::symlink(&directory, &spelled).expect("a symlinked spelling");
        let client = Url::from_file_path(spelled.join("src/client.vl")).expect("a file url");
        let shared = Url::from_file_path(spelled.join("src/shared.vl")).expect("a file url");
        open_entry_leg_is_reused(&client, &shared).await;
        let _ = std::fs::remove_file(&spelled);
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// M104's claim over `client` (an open entry) and `shared` (the module
    /// both entries' union paints): after an edit to `shared`, the clock
    /// analyzes only the entry that is NOT open and takes the open one's leg
    /// from its landed analysis.
    async fn open_entry_leg_is_reused(client: &Url, shared: &Url) {
        let (service, _socket) = backend();
        let server = service.inner();

        server.did_open(open_params(client, CLIENT)).await;
        server.did_open(open_params(shared, SHARED)).await;
        assert!(
            wait_for_grays(server, shared, true).await,
            "the package clock lands a union and `used_by_nobody` fades",
        );
        let before = server.analyses.union_legs();

        let edited = format!("{SHARED}\nfun just_typed() {{\n\tprint(\"t\");\n}}\n");
        server
            .did_change(whole_file_change(shared, 2, &edited))
            .await;
        assert!(
            wait_for_grays(server, shared, false).await,
            "the edit withdraws the paint",
        );
        assert!(
            wait_for_grays(server, shared, true).await,
            "the editor came to rest, the union recomputed, and the gray is back",
        );
        assert_eq!(
            grays(server, shared),
            2,
            "the same union as an analyzed leg gives: `used_by_nobody` and the \
             just-typed `just_typed`, both reached by no entry",
        );
        let after = server.analyses.union_legs();
        assert_eq!(
            (after.0 - before.0, after.1 - before.1),
            (1, 1),
            "the clock analyzed ONE entry (`server.vl`, not open) and took the open \
             `client.vl`'s leg from the analysis the dependency sweep had just landed \
             — {before:?} -> {after:?} (analyzed, reused)",
        );
    }

    #[tokio::test]
    async fn an_edit_withdraws_the_packages_grays_and_the_clock_brings_them_back() {
        let (directory, shared) = workspace();
        let (service, _socket) = backend();
        let server = service.inner();

        server.did_open(open_params(&shared, SHARED)).await;
        assert!(
            wait_for_grays(server, &shared, true).await,
            "the package clock lands a union and `used_by_nobody` fades",
        );
        assert_eq!(
            grays(server, &shared),
            1,
            "exactly the item no entry reaches — `used_by_client` is reached by \
             the `client` entry and must not fade",
        );

        // The edit. Withdrawal is synchronous and needs no analysis: the union
        // is gone before `did_change` returns.
        let edited = format!("{SHARED}\nfun just_typed() {{\n\tprint(\"t\");\n}}\n");
        server
            .did_change(whole_file_change(&shared, 2, &edited))
            .await;
        assert!(
            server.package_unions.is_empty(),
            "the union is dropped by the edit itself, before any analysis runs",
        );
        assert!(
            wait_for_grays(server, &shared, false).await,
            "and the first publish after the edit carries no top-level gray",
        );

        // The settle. The clock recomputes and the paint returns.
        assert!(
            wait_for_grays(server, &shared, true).await,
            "the editor came to rest, the union recomputed, and the gray is back",
        );
        println!(
            "E124 clock: load={} grays={}",
            crate::keystroke::gate::loadavg_1m(),
            grays(server, &shared),
        );
        let _ = std::fs::remove_dir_all(&directory);
    }
}

/// M50: the knob's number is MEMORY, and the cache's budget is not counted in
/// memory — so the conversion between them is a thing the knob can get wrong
/// silently, in the loose direction, which is the direction that matters.
#[cfg(test)]
mod base_cache_budget_denomination {
    /// The two constants are the same bound in two currencies, and `0` is the
    /// one value that must survive the conversion unchanged.
    #[test]
    fn the_resident_budget_and_the_recorded_budget_are_one_bound() {
        assert_eq!(
            vilan_core::analyzer::base_cache_budget_for_resident(
                vilan_core::analyzer::BASE_CACHE_RESIDENT_BUDGET
            ),
            vilan_core::analyzer::BASE_CACHE_DEFAULT_BUDGET,
            "the default budget must be the resident bound, converted — not a \
             second number that happens to be near it"
        );
        assert_eq!(
            vilan_core::analyzer::base_cache_budget_for_resident(0),
            0,
            "`0` means retain nothing but the world just stored (M24); the \
             conversion must not turn it into something else"
        );
        let resident = vilan_core::analyzer::BASE_CACHE_RESIDENT_BUDGET;
        assert!(
            vilan_core::analyzer::base_cache_budget_for_resident(resident) < resident,
            "a world weighs MORE than the counter records, so the budget in the \
             counter's currency must be the SMALLER of the two — this reds if \
             the factor is ever inverted"
        );
    }
}

/// E174: the session summary on demand.
///
/// E166 put the numbers that locate a leak — RSS, the heap in-use/retained-free
/// split, `programs=` — on the server's session summary, and left them
/// unreachable until the 500-request tick came round: `Vilan: Show Language
/// Server Status` printed the CLIENT's tally and opened the channel the
/// server's page would eventually arrive on. A page nobody can ask for is a
/// page that is read after the session it was meant to describe.
///
/// The handler is pinned through [`Backend::execute_command_log`], which is the
/// handler minus the send — the summary is a LOG line, not a return value, so
/// what is worth asserting is the text and the level it goes out at.
#[cfg(test)]
mod execute_command_tests {
    use super::snapshot_consistency_tests::backend;
    use super::*;
    use crate::document::tests::std_root;

    #[test]
    fn the_declared_command_answers_the_session_summary() {
        let (service, _socket) = backend();
        let server = service.inner();
        server.documents.insert(
            Url::parse("file:///summary/main.vl").expect("a url"),
            Document::analyze("fun main() {}\n", &std_root(), Path::new("main.vl")),
        );
        let (level, text) = server.execute_command_log(LOG_SESSION_SUMMARY);
        assert_eq!(level, MessageType::INFO, "{text}");
        // E166's page, whole: the trace's own head, the retained-state line
        // carrying the document just opened, and the memory reading that is the
        // entire reason for asking on demand.
        assert!(
            text.starts_with("session trace after "),
            "not the summary: {text}"
        );
        assert!(
            text.contains("retained state: documents=1 "),
            "the open document is not on the page: {text}"
        );
        assert!(
            text.contains("\n  memory: rss="),
            "E166's memory line is the payload: {text}"
        );
        // E179: the ANALYZER's base cache, sampled live by the server rather
        // than passed in by a test — the numbers are the process's own and
        // cannot be asserted (the cache is process-global and this runner is
        // parallel), so what is pinned is that the page NAMES all three, in
        // this order, on the retained-state line. The analysis above is what
        // makes them non-vacuous: a world was stored to reach this point.
        let retained = text
            .lines()
            .find(|line| line.trim_start().starts_with("retained state: "))
            .unwrap_or_else(|| panic!("no retained-state line: {text}"));
        for field in [
            "base_cache_worlds=",
            "base_cache_weight=",
            "base_cache_budget=",
        ] {
            assert!(
                retained.contains(field),
                "the base cache is the largest thing the server retains and \
                 `{field}` is not on its line: {retained}"
            );
        }
        assert!(
            retained.contains(" MiB"),
            "the two byte figures are rendered in the memory line's own unit: {retained}"
        );
        assert!(
            text.contains("analyses: started="),
            "the analysis counts are part of the page: {text}"
        );
    }

    #[test]
    fn the_command_the_extension_sends_is_the_one_the_server_declares() {
        let declared = server_capabilities()
            .execute_command_provider
            .expect("the server declares `workspace/executeCommand`")
            .commands;
        assert_eq!(declared, vec![LOG_SESSION_SUMMARY.to_string()]);
    }

    // A command this server does not own is a CLIENT bug, and it is named
    // rather than turned into a protocol error the editor reports as a failed
    // action — the user did nothing wrong, and a warning naming both spellings
    // is what the next bug report needs.
    #[test]
    fn an_undeclared_command_is_named_at_warning_level() {
        let (service, _socket) = backend();
        let (level, text) = service.inner().execute_command_log("vilan.notACommand");
        assert_eq!(level, MessageType::WARNING);
        assert!(text.contains("vilan.notACommand"), "{text}");
        assert!(text.contains(LOG_SESSION_SUMMARY), "{text}");
    }

    // And the handler itself: fenced, timed, and answering `null` — the payload
    // went to the channel, not to the caller.
    #[tokio::test]
    async fn the_handler_answers_null_and_logs() {
        let (service, _socket) = backend();
        let answer = service
            .inner()
            .execute_command(ExecuteCommandParams {
                command: LOG_SESSION_SUMMARY.to_string(),
                arguments: Vec::new(),
                work_done_progress_params: Default::default(),
            })
            .await
            .expect("the command is answered");
        assert_eq!(answer, None, "the summary is a log line, not a result");
    }
}

/// E216: the language server reads the package's own `[fmt]` knobs — the half
/// E205 left undone, where `vilan fmt` honoured the key and format-on-save did
/// not — and offers the reflow of ONE comment run as a refactor.
#[cfg(test)]
mod fmt_options_tests {
    use super::snapshot_consistency_tests::backend;
    use super::*;
    use crate::document::tests::std_root;

    /// A scratch package on disk: the manifest climb reads real files, so the
    /// fixture has to be one. Returns the directory and the file's URI.
    fn package(tag: &str, manifest: &str, source: &str) -> (PathBuf, Url) {
        use std::sync::atomic::{AtomicU32, Ordering};
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("vilan_e216_{tag}_{}_{unique}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).expect("create the scratch package");
        std::fs::write(dir.join("vilan.toml"), manifest).expect("write the manifest");
        let file = dir.join("src/main.vl");
        std::fs::write(&file, source).expect("write the source");
        let uri = Url::from_file_path(&file).expect("a file url");
        (dir, uri)
    }

    /// One comment, well past the code width, over a canonical program.
    const LONG_COMMENT: &str = "// the formatter has laid code out to a width since the day it existed and left every comment exactly as typed\nfun main() {}\n";

    fn formatting_params(uri: &Url) -> DocumentFormattingParams {
        DocumentFormattingParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            options: FormattingOptions {
                tab_size: 4,
                insert_spaces: false,
                ..Default::default()
            },
            work_done_progress_params: Default::default(),
        }
    }

    async fn formatted(manifest: &str, tag: &str) -> (PathBuf, Option<Vec<TextEdit>>) {
        let (dir, uri) = package(tag, manifest, LONG_COMMENT);
        let (service, _socket) = backend();
        let server = service.inner();
        server.documents.insert(
            uri.clone(),
            Document::analyze(
                LONG_COMMENT,
                &std_root(),
                &uri.to_file_path().expect("a path"),
            ),
        );
        let edits = server
            .formatting(formatting_params(&uri))
            .await
            .expect("the formatting request is answered");
        (dir, edits)
    }

    #[tokio::test]
    async fn format_on_save_wraps_for_an_opted_in_package() {
        let (dir, edits) = formatted(
            "[package]\nname = \"wrapprobe\"\n\n[fmt]\nwrap_comments = true\n",
            "optedin",
        )
        .await;
        let edits = edits.expect("the opted-in package's comment is re-filled");
        assert_eq!(edits.len(), 1, "{edits:?}");
        assert!(
            edits[0].new_text.starts_with(
                "// the formatter has laid code out to a width since the day it existed and left \
                 every comment\n// exactly as typed\n"
            ),
            "the key must reach `reprint_with`: {:?}",
            edits[0].new_text
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn format_on_save_leaves_a_silent_packages_comment_alone() {
        // The other direction, and the one that makes the first mean something:
        // with no key the file is already canonical, so there is nothing to
        // edit at all.
        let (dir, edits) = formatted("[package]\nname = \"wrapprobe\"\n", "silent").await;
        assert_eq!(
            edits, None,
            "a package that declared nothing keeps today's formatter"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The actions the server offers with the caret on line 0, column 4.
    async fn actions_at_the_first_comment(
        manifest: &str,
        source: &'static str,
        tag: &str,
    ) -> (PathBuf, Url, Vec<CodeActionOrCommand>) {
        let (dir, uri) = package(tag, manifest, source);
        let (service, _socket) = backend();
        let server = service.inner();
        server.documents.insert(
            uri.clone(),
            Document::analyze(source, &std_root(), &uri.to_file_path().expect("a path")),
        );
        let actions = server
            .code_action(CodeActionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                range: Range::new(Position::new(0, 4), Position::new(0, 4)),
                context: CodeActionContext {
                    diagnostics: Vec::new(),
                    only: None,
                    trigger_kind: None,
                },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            })
            .await
            .expect("the code-action request is answered")
            .unwrap_or_default();
        (dir, uri, actions)
    }

    fn reflow_edit(actions: &[CodeActionOrCommand], uri: &Url) -> Option<String> {
        actions.iter().find_map(|action| match action {
            CodeActionOrCommand::CodeAction(action) if action.title == "Reflow this comment" => {
                Some(action.edit.clone()?.changes?[uri][0].new_text.clone())
            }
            _ => None,
        })
    }

    #[tokio::test]
    async fn the_reflow_refactor_is_not_offered_away_from_a_comment() {
        // The action is about the run the caret is in, so the caret has to be
        // in one — and this is also what keeps the two reprints off every
        // other code-action request.
        const RUN: &str = "// the formatter has laid code out to a width since the day it existed and left every comment exactly as typed\nfun main() {}\n";
        let (dir, uri) = package("awayfromcomment", "[package]\nname = \"wrapprobe\"\n", RUN);
        let (service, _socket) = backend();
        let server = service.inner();
        server.documents.insert(
            uri.clone(),
            Document::analyze(RUN, &std_root(), &uri.to_file_path().expect("a path")),
        );
        let actions = server
            .code_action(CodeActionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                // Line 1 is `fun main() {}` — code, not a comment.
                range: Range::new(Position::new(1, 2), Position::new(1, 2)),
                context: CodeActionContext {
                    diagnostics: Vec::new(),
                    only: None,
                    trigger_kind: None,
                },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            })
            .await
            .expect("the code-action request is answered")
            .unwrap_or_default();
        assert_eq!(reflow_edit(&actions, &uri), None, "{actions:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn the_reflow_refactor_declines_a_never_reflow_class() {
        // E205's ten classes are the filler's own, and this is the action
        // asking the same function: a table row is structure, not prose, and
        // is over the budget besides.
        const TABLE: &str = "// | a column whose header runs well past the hundred-column budget all by itself | and a second one |
fun main() {}
";
        let (dir, uri, actions) =
            actions_at_the_first_comment("[package]\nname = \"wrapprobe\"\n", TABLE, "table").await;
        assert_eq!(
            reflow_edit(&actions, &uri),
            None,
            "a table row is never reflowed"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn the_reflow_refactor_is_offered_on_an_over_budget_run() {
        let (dir, uri) = package("action", "[package]\nname = \"wrapprobe\"\n", LONG_COMMENT);
        let (service, _socket) = backend();
        let server = service.inner();
        server.documents.insert(
            uri.clone(),
            Document::analyze(
                LONG_COMMENT,
                &std_root(),
                &uri.to_file_path().expect("a path"),
            ),
        );
        let actions = server
            .code_action(CodeActionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                range: Range::new(Position::new(0, 4), Position::new(0, 4)),
                context: CodeActionContext {
                    diagnostics: Vec::new(),
                    only: None,
                    trigger_kind: None,
                },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            })
            .await
            .expect("the code-action request is answered")
            .expect("a comment over the budget has one");
        let reflow = actions
            .iter()
            .find_map(|action| match action {
                CodeActionOrCommand::CodeAction(action)
                    if action.title == "Reflow this comment" =>
                {
                    Some(action.clone())
                }
                _ => None,
            })
            .expect("`Reflow this comment` is offered");
        // The action applies the FILLER, whatever the package's opt-in says —
        // an explicit action is consent where a save is not. This package
        // declares nothing, and the edit still arrives. The edit is the whole
        // buffer, re-printed with the wrap forced on: the formatter has no
        // public paragraph entry, and asking it the question it already
        // answers is what keeps the action and format-on-save agreeing.
        let changes = reflow.edit.expect("an edit").changes.expect("one file's");
        let edits = &changes[&uri];
        assert_eq!(edits.len(), 1, "{edits:?}");
        assert!(
            edits[0].new_text.starts_with(
                "// the formatter has laid code out to a width since the day it existed and left \
                 every comment\n// exactly as typed\n"
            ),
            "{:?}",
            edits[0].new_text
        );
        assert!(
            edits[0].new_text.contains("fun main() {}"),
            "the rest of the buffer rides with it: {:?}",
            edits[0].new_text
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// E229: the server names its version, so the extension can name a gap
/// between the two — the ONE notification an extension a release behind its
/// server shows (`editors/vscode/src/extension.ts`, `checkServerVersion`).
#[cfg(test)]
mod server_version_tests {
    use super::snapshot_consistency_tests::backend;
    use super::*;

    /// `initialize` answers `serverInfo.version` = `<version> (<sha>)` (E231):
    /// the crate version, which `bump-version.sh` keeps equal to the
    /// extension's (the `vscode_extension` pin
    /// `the_extension_version_is_the_toolchain_version` holds that half), and
    /// the commit the build was stamped with — the same stamp `vilan
    /// --version` prints, from the same `build_stamp.rs`. Before E229 the
    /// field was `None`; before E231 it was the bare version, so a dev build
    /// between releases compared equal to a stale extension of that version.
    #[tokio::test]
    async fn initialize_reports_the_toolchain_version_and_its_commit() {
        let (service, _socket) = backend();
        let result = service
            .inner()
            .initialize(InitializeParams::default())
            .await
            .expect("initialize answers");
        let info = result.server_info.expect("serverInfo is present");
        assert_eq!(info.name, "vilan-lsp");
        assert_eq!(
            info.version.as_deref(),
            Some(
                format!(
                    "{} ({})",
                    env!("CARGO_PKG_VERSION"),
                    env!("VILAN_BUILD_SHA")
                )
                .as_str()
            )
        );
    }

    /// The stamp is a short sha (with `-dirty` on a modified tree) or
    /// `unknown` outside git — never empty, and never parenthesized twice.
    #[test]
    fn the_stamp_is_a_sha_or_unknown() {
        let stamp = env!("VILAN_BUILD_SHA");
        let sha = stamp.strip_suffix("-dirty").unwrap_or(stamp);
        assert!(
            sha == "unknown"
                || (sha.len() >= 7 && sha.chars().all(|character| character.is_ascii_hexdigit())),
            "{stamp:?}"
        );
    }

    /// `vilan-lsp --version` prints one line, `vilan-lsp <version> (<sha>)`
    /// — `vilan --version`'s shape (E231).
    #[test]
    fn the_version_line_names_the_binary_the_version_and_the_commit() {
        assert_eq!(
            version_line(),
            format!(
                "vilan-lsp {} ({})",
                env!("CARGO_PKG_VERSION"),
                env!("VILAN_BUILD_SHA")
            )
        );
    }
}
