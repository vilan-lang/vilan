//! M104: entry-world analysis, driven through the real `Backend` — what one
//! keystroke analyses, which world each open document is served from, and
//! that no document ever shows diagnostics from a world older than its
//! buffer.
//!
//! **How these hold on Windows.** Nothing here reads a clock to decide an
//! outcome: every wait polls COUNTS (analyses started against analyses
//! finished) and E117 REVISIONS until the server is at rest, with a liveness
//! deadline that only bounds a hang. Every path is compared canonical on both
//! sides (`util::canonical_path`), which is what spells a temp root's 8.3
//! short name and its long one as one file.

use super::session_leak_tests::{open_params, whole_file_change};
use super::snapshot_consistency_tests::backend;
use super::*;

const MANIFEST: &str = "[package]\nname = \"app\"\ndefault-entry = \"server\"\n\n\
     [entry.client]\ntarget = \"browser\"\n\n[entry.server]\n";
const CLIENT: &str = "import pkg::model::{ Model, total };\nimport pkg::views::page;\nimport pkg::channel::listen;\n\n\
     fun main() {\n\tlet model = Model { count = 1 };\n\tlet _ = total(model);\n\tpage();\n\tlisten();\n}\n";
const VIEWS: &str = "import pkg::model::{ Model, total };\n\n\
     export fun page(): i32 {\n\ttotal(Model { count = 2 })\n}\n";
const CHANNEL: &str = "import pkg::model::{ Model, total };\n\n\
     export fun listen(): i32 {\n\ttotal(Model { count = 3 })\n}\n";
const MODEL: &str = "export struct Model {\n\tcount: i32,\n}\n\n\
     export fun total(model: Model): i32 {\n\tlet doubled = model.count * 2;\n\tdoubled\n}\n";
const SERVER: &str = "fun main() {}\n";
const ORPHAN: &str = "fun nobody(): i32 {\n\t4\n}\n";

struct Package {
    directory: PathBuf,
}

impl Package {
    fn new(tag: &str) -> Package {
        let directory = std::env::temp_dir().join(format!(
            "vilan-m104-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id(),
        ));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(directory.join("src")).expect("a scratch package");
        for (relative, contents) in [
            ("vilan.toml", MANIFEST),
            ("src/client.vl", CLIENT),
            ("src/views.vl", VIEWS),
            ("src/channel.vl", CHANNEL),
            ("src/model.vl", MODEL),
            ("src/server.vl", SERVER),
            ("src/orphan.vl", ORPHAN),
        ] {
            std::fs::write(directory.join(relative), contents).expect("a source file");
        }
        Package { directory }
    }

    fn uri(&self, name: &str) -> Url {
        Url::from_file_path(self.directory.join("src").join(name)).expect("a file url")
    }

    fn canonical(&self, name: &str) -> PathBuf {
        vilan_core::util::canonical_path(self.directory.join("src").join(name))
    }
}

impl Drop for Package {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

/// The server at rest: every analysis it started has finished (landed,
/// dropped or cancelled), none is in flight, and every open document's
/// analyzed text is its live text — held over several consecutive polls,
/// which is what steps over the debounce window and the instant between one
/// analysis landing and the dependency sweep starting the next. Counts and
/// texts, never a fixed sleep deciding an outcome.
async fn at_rest(server: &Backend) {
    let deadline = std::time::Instant::now() + ANALYSIS_LIVENESS;
    let mut quiet = 0;
    while quiet < 6 {
        if std::time::Instant::now() >= deadline {
            panic!(
                "the server never came to rest: {:?} dropped {} running {}",
                server.analyses.counts(),
                server.analyses.dropped(),
                server.schedule.running(),
            );
        }
        let counts = server.analyses.counts();
        let finished = counts.landed + counts.cancelled + server.analyses.dropped();
        let current = server
            .documents
            .iter()
            .all(|document| document.analysis_revision() > 0 && !document.is_stale());
        if counts.started == finished && server.schedule.running() == 0 && current {
            quiet += 1;
        } else {
            quiet = 0;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn open_all(server: &Backend, package: &Package, names: &[(&str, &str)]) {
    for (name, text) in names {
        server.did_open(open_params(&package.uri(name), text)).await;
        at_rest(server).await;
    }
}

async fn edit(server: &Backend, uri: &Url, version: i32, text: &str) {
    server
        .did_change(whole_file_change(uri, version, text))
        .await;
}

/// What the editor shows for `uri` right now: the planner's merged view —
/// every owner's group for the file, which is exactly what was last sent.
fn shown(server: &Backend, uri: &Url) -> Vec<Diagnostic> {
    server
        .publish_state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .republish(uri)
        .1
}

fn errors(diagnostics: &[Diagnostic]) -> Vec<String> {
    diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.severity == Some(DiagnosticSeverity::ERROR))
        .map(|diagnostic| diagnostic.message.clone())
        .collect()
}

/// THE CASE (the owner's): `model.vl` edited with the three files that import
/// it open. It used to run four analyses — the module's own world, then one
/// per open importer — and now runs ONE: the client entry's world, which
/// every one of the four documents is served from.
#[tokio::test]
async fn m104_a_keystroke_in_a_module_analyses_its_entrys_world_once() {
    let package = Package::new("once");
    let (service, _socket) = backend();
    let server = service.inner();
    open_all(
        server,
        &package,
        &[
            ("client.vl", CLIENT),
            ("views.vl", VIEWS),
            ("channel.vl", CHANNEL),
            ("model.vl", MODEL),
        ],
    )
    .await;
    let before = server.analyses.counts().started;
    let edited = MODEL.replace("model.count * 2", "model.count * 3");
    edit(server, &package.uri("model.vl"), 2, &edited).await;
    at_rest(server).await;
    assert_eq!(
        server.analyses.counts().started - before,
        1,
        "one analysis of the client world serves all four open documents",
    );
    let client = package.canonical("client.vl");
    for name in ["model.vl", "views.vl", "channel.vl"] {
        let document = server.documents.get(&package.uri(name)).expect("open");
        assert_eq!(
            document.world_root(),
            Some(client.as_path()),
            "{name} is served from the client entry's world",
        );
    }
    assert_eq!(
        server
            .documents
            .get(&package.uri("client.vl"))
            .expect("open")
            .world_root(),
        None,
        "the entry is its own world",
    );
    let revisions: Vec<u64> = ["client.vl", "views.vl", "channel.vl", "model.vl"]
        .iter()
        .map(|name| {
            server
                .documents
                .get(&package.uri(name))
                .expect("open")
                .analysis_revision()
        })
        .collect();
    assert!(
        revisions.iter().all(|landed| *landed == revisions[0]),
        "every document landed the SAME analysis: {revisions:?}",
    );
}

/// The entry need not be open for the count to hold: a keystroke in a module
/// whose entry is CLOSED (two of its modules open) analyzes the entry's world
/// once — the dependency sweep does not analyze the kept world a second time
/// because it, too, read the edited module.
#[tokio::test]
async fn m104_a_keystroke_in_a_module_whose_entry_is_closed_analyses_once() {
    let package = Package::new("closed-once");
    let (service, _socket) = backend();
    let server = service.inner();
    open_all(
        server,
        &package,
        &[("views.vl", VIEWS), ("model.vl", MODEL)],
    )
    .await;
    assert_eq!(
        server
            .documents
            .get(&package.uri("model.vl"))
            .expect("open")
            .world_root(),
        Some(package.canonical("client.vl").as_path()),
        "two open documents of the world: the world serves them",
    );
    let before = server.analyses.counts().started;
    edit(
        server,
        &package.uri("model.vl"),
        2,
        &MODEL.replace("model.count * 2", "model.count * 3"),
    )
    .await;
    at_rest(server).await;
    assert_eq!(server.analyses.counts().started - before, 1);
}

/// Opening a file of a world another open document already holds serves it
/// from that world: no analysis — the open costs the file's own tables. And
/// the guard: a buffer that differs from what the held world read (the disk,
/// here) is a world to redo, and the open analyzes.
#[tokio::test]
async fn m104_opening_a_file_of_a_held_world_analyses_nothing() {
    let package = Package::new("held");
    let (service, _socket) = backend();
    let server = service.inner();
    open_all(
        server,
        &package,
        &[("client.vl", CLIENT), ("model.vl", MODEL)],
    )
    .await;
    let before = server.analyses.counts().started;
    open_all(server, &package, &[("views.vl", VIEWS)]).await;
    assert_eq!(
        server.analyses.counts().started - before,
        0,
        "views.vl is served from the client world model.vl's open already holds",
    );
    let views = server
        .documents
        .get(&package.uri("views.vl"))
        .expect("open");
    assert_eq!(
        views.world_root(),
        Some(package.canonical("client.vl").as_path())
    );
    assert!(views.holds_program());
    drop(views);

    let edited = CHANNEL.replace("count = 3", "count = 4");
    open_all(server, &package, &[("channel.vl", &edited)]).await;
    assert_eq!(
        server.analyses.counts().started - before,
        1,
        "a buffer the held world did not read is analyzed",
    );
}

/// A file shows diagnostics as its entry sees them: the module's error is
/// published by the client world's analysis, and the module's own document
/// owns none of it.
#[tokio::test]
async fn m104_a_module_shows_its_diagnostics_as_its_entry_sees_them() {
    let package = Package::new("attribution");
    let (service, _socket) = backend();
    let server = service.inner();
    open_all(
        server,
        &package,
        &[("views.vl", VIEWS), ("model.vl", MODEL)],
    )
    .await;
    let broken = MODEL.replace(
        "let doubled = model.count * 2;",
        "let doubled: i32 = \"text\";",
    );
    edit(server, &package.uri("model.vl"), 2, &broken).await;
    at_rest(server).await;
    assert!(
        !errors(&shown(server, &package.uri("model.vl"))).is_empty(),
        "the module's error is shown",
    );
    let state = server
        .publish_state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    assert!(
        errors(&state.owned_by(&package.uri("model.vl"), &package.uri("model.vl"))).is_empty(),
        "and it is the WORLD's: the module's own document publishes only its paint",
    );
    assert!(
        !errors(&state.owned_by(
            &Url::from_file_path(package.canonical("client.vl")).expect("a file url"),
            &package.uri("model.vl"),
        ))
        .is_empty(),
        "the client entry's analysis owns it — the entry is not even open, two of its modules are",
    );
}

/// The acceptance's second half: no document ever shows diagnostics from a
/// stale world. An analysis that read `model.vl` mid-edit (the error) and
/// finishes after the fix has been typed is a view of a world that no longer
/// exists; it lands on NO document of the world and publishes nothing.
#[tokio::test]
async fn m104_no_document_shows_diagnostics_from_a_stale_world() {
    let package = Package::new("stale");
    let (service, _socket) = backend();
    let server = service.inner();
    open_all(
        server,
        &package,
        &[
            ("client.vl", CLIENT),
            ("views.vl", VIEWS),
            ("model.vl", MODEL),
        ],
    )
    .await;
    let broken = MODEL.replace(
        "let doubled = model.count * 2;",
        "let doubled: i32 = \"text\";",
    );
    edit(server, &package.uri("model.vl"), 2, &broken).await;
    at_rest(server).await;
    assert!(!errors(&shown(server, &package.uri("model.vl"))).is_empty());

    // Break again and fix at once: whatever analysis runs between the two
    // read one text or the other, and only the one that read the fix may
    // reach the editor.
    for round in 0..3 {
        edit(server, &package.uri("model.vl"), 3 + 2 * round, &broken).await;
        edit(server, &package.uri("model.vl"), 4 + 2 * round, MODEL).await;
        at_rest(server).await;
        for name in ["client.vl", "views.vl", "model.vl"] {
            assert_eq!(
                errors(&shown(server, &package.uri(name))),
                Vec::<String>::new(),
                "round {round}: {name} shows only what the CURRENT world says",
            );
        }
    }
}

/// The same guarantee, made DETERMINISTIC: a world analysis that read
/// `model.vl` at the broken text — the overlay is live, so this is what an
/// analysis started mid-edit sees — is handed to the landing after the buffer
/// is back to the fixed text. The entry's own buffer never moved, so its
/// document would accept the analysis on text equality alone, and publish the
/// module's error from a world that no longer exists. The world is refused
/// whole: nothing lands, nothing is published, every revision stands.
#[tokio::test]
async fn m104_a_world_that_read_a_buffer_since_moved_lands_nowhere() {
    let package = Package::new("refused");
    let (service, _socket) = backend();
    let server = service.inner();
    open_all(
        server,
        &package,
        &[
            ("client.vl", CLIENT),
            ("views.vl", VIEWS),
            ("model.vl", MODEL),
        ],
    )
    .await;
    let revisions = |server: &Backend| -> Vec<u64> {
        ["client.vl", "views.vl", "model.vl"]
            .iter()
            .map(|name| {
                server
                    .documents
                    .get(&package.uri(name))
                    .expect("open")
                    .analysis_revision()
            })
            .collect()
    };
    let before = revisions(server);
    let model_path = package.directory.join("src/model.vl");
    let client_path = package.directory.join("src/client.vl");
    let broken = MODEL.replace(
        "let doubled = model.count * 2;",
        "let doubled: i32 = \"text\";",
    );
    // The analysis reads the module mid-edit…
    vilan_core::analyzer::set_document_overlay(&model_path, Some(broken.clone()));
    let open: Vec<(Url, PathBuf)> = ["client.vl", "views.vl", "model.vl"]
        .iter()
        .map(|name| (package.uri(name), package.directory.join("src").join(name)))
        .collect();
    let std_dir = discover_std_dir(&client_path);
    // The module being typed into is the hot seed, as `did_change` makes it.
    let edited = Some(vilan_core::util::canonical_path(&model_path));
    let analysis = tokio::task::spawn_blocking(move || {
        analyze_world(
            &client_path,
            Some(CLIENT.to_string()),
            &std_dir,
            &open,
            edited,
            &CancelToken::new(),
        )
    })
    .await
    .expect("the analysis thread")
    .expect("an uncancelled analysis");
    assert!(
        analysis.root.published_diagnostics().iter().any(|item| item
            .path
            .as_deref()
            .is_some_and(|path| path.ends_with("model.vl"))),
        "the premise: the analysis saw the broken module",
    );
    // …and the fix is back in the buffer before it lands.
    vilan_core::analyzer::set_document_overlay(&model_path, Some(MODEL.to_string()));
    let started_at = server.revision.load(Ordering::SeqCst);
    let outcome = land_world(
        &server.analysis_context(),
        analysis,
        started_at,
        discover_std_dir(&model_path),
    )
    .await;
    assert_eq!(outcome.outcome, AnalysisOutcome::Dropped);
    assert!(outcome.landed.is_empty());
    assert_eq!(
        revisions(server),
        before,
        "no document adopted the stale world"
    );
    for name in ["client.vl", "views.vl", "model.vl"] {
        assert_eq!(
            errors(&shown(server, &package.uri(name))),
            Vec::<String>::new(),
            "{name} never shows the stale world's error",
        );
    }
}

/// The ruling's third clause: a module no entry reaches keeps its own
/// analysis.
#[tokio::test]
async fn m104_a_module_no_entry_reaches_keeps_its_own_analysis() {
    let package = Package::new("orphan");
    let (service, _socket) = backend();
    let server = service.inner();
    open_all(server, &package, &[("orphan.vl", ORPHAN)]).await;
    let document = server
        .documents
        .get(&package.uri("orphan.vl"))
        .expect("open");
    assert_eq!(document.world_root(), None);
    assert!(document.holds_program());
}

/// A world lives while two of its documents are open; the survivor of a close
/// goes back to its own analysis (M104's hybrid), and nothing either published
/// stays behind.
#[tokio::test]
async fn m104_a_world_lives_while_a_document_it_serves_is_open() {
    let package = Package::new("lifetime");
    let (service, _socket) = backend();
    let server = service.inner();
    open_all(
        server,
        &package,
        &[("client.vl", CLIENT), ("model.vl", MODEL)],
    )
    .await;
    let broken = MODEL.replace(
        "let doubled = model.count * 2;",
        "let doubled: i32 = \"text\";",
    );
    edit(server, &package.uri("model.vl"), 2, &broken).await;
    at_rest(server).await;

    // The entry closes and the module is left ALONE (M104's hybrid): it goes
    // back to its own analysis, the world it no longer reads retires, and
    // its error is still shown — now its own analysis's — then a fix lands.
    server
        .did_close(DidCloseTextDocumentParams {
            text_document: TextDocumentIdentifier {
                uri: package.uri("client.vl"),
            },
        })
        .await;
    at_rest(server).await;
    let lone = |server: &Backend| {
        let document = server
            .documents
            .get(&package.uri("model.vl"))
            .expect("open");
        (
            document.world_root().map(Path::to_path_buf),
            document.lone_world().map(Path::to_path_buf),
        )
    };
    assert_eq!(lone(server), (None, Some(package.canonical("client.vl"))));
    assert!(
        server.worlds.is_empty(),
        "the world it stopped reading retired"
    );
    assert!(
        !errors(&shown(server, &package.uri("model.vl"))).is_empty(),
        "the module's error stays on it, from its own analysis",
    );
    edit(server, &package.uri("model.vl"), 3, MODEL).await;
    at_rest(server).await;
    assert_eq!(
        errors(&shown(server, &package.uri("model.vl"))),
        Vec::<String>::new()
    );

    // The last document closes: nothing it published stays behind.
    server
        .did_close(DidCloseTextDocumentParams {
            text_document: TextDocumentIdentifier {
                uri: package.uri("model.vl"),
            },
        })
        .await;
    assert!(server.worlds.is_empty(), "no world outlives its documents");
    assert!(
        errors(&shown(server, &package.uri("model.vl"))).is_empty(),
        "nothing published stays behind"
    );
}

/// E113 survives the move: a module BOTH platforms compile is served from the
/// browser entry's world and reported by the node entry's too — here the
/// browser `View`'s `element` field, clean under the browser leg and "no
/// field" under the node leg. Alone, the module's own analysis carries both
/// legs; beside its browser entry, the node entry's kept world does.
#[tokio::test]
async fn m104_a_module_both_entries_reach_reports_both_legs() {
    const WIDGET: &str = "import std::web::ui::{ View, view };\n\n\
         export fun attach(): View {\n\tlet root = view(\"div\");\n\t\
         root.element.set_attribute(\"id\", \"app\");\n\troot\n}\n";
    const REACHES: &str = "import pkg::widget::attach;\n\nfun main() {\n\tattach();\n}\n";
    let package = Package::new("legs");
    for (name, text) in [
        ("widget.vl", WIDGET),
        ("client.vl", REACHES),
        ("server.vl", REACHES),
    ] {
        std::fs::write(package.directory.join("src").join(name), text).expect("a source");
    }
    let (service, _socket) = backend();
    let server = service.inner();
    // Alone, the module keeps its own analysis — and E113's node leg with it.
    open_all(server, &package, &[("widget.vl", WIDGET)]).await;
    let alone = errors(&shown(server, &package.uri("widget.vl")));
    assert!(
        alone.iter().any(|message| message.contains("element")),
        "a lone module's own analysis reports the node leg: {alone:?}",
    );
    // With the browser entry open beside it, the entry's world serves it.
    open_all(server, &package, &[("client.vl", REACHES)]).await;
    let document = server
        .documents
        .get(&package.uri("widget.vl"))
        .expect("open");
    assert_eq!(
        document.world_root(),
        Some(package.canonical("client.vl").as_path()),
        "the browser leg serves it",
    );
    assert_eq!(document.further_worlds(), &[package.canonical("server.vl")]);
    drop(document);
    let shown = errors(&shown(server, &package.uri("widget.vl")));
    assert!(
        shown.iter().any(|message| message.contains("element")),
        "the node leg's error reaches the module: {shown:?}",
    );
    assert!(
        server.worlds.contains_key(&package.canonical("server.vl")),
        "the node entry's world is kept while the module is open",
    );
}

/// E280: the same module, opened the OTHER way round. `m104_a_module_both_
/// entries_reach_reports_both_legs` opens the module first and the browser entry
/// second, so the module's own analysis and the entry's open sweep both run. Here
/// the browser entry is open and settled FIRST, and the module's open is served
/// from its held world with no analysis at all - which used to return before the
/// sweep that analyzes the node entry's further world, so the module showed only
/// the browser leg's verdict until its next edit. The served open must owe the
/// node leg the same answer, and must not re-analyze the world it was served
/// from to deliver it.
#[tokio::test]
async fn e280_a_module_served_from_a_held_world_still_gets_its_further_world() {
    const WIDGET: &str = "import std::web::ui::{ View, view };\n\n\
         export fun attach(): View {\n\tlet root = view(\"div\");\n\t\
         root.element.set_attribute(\"id\", \"app\");\n\troot\n}\n";
    const REACHES: &str = "import pkg::widget::attach;\n\nfun main() {\n\tattach();\n}\n";
    let package = Package::new("legs-held");
    for (name, text) in [
        ("widget.vl", WIDGET),
        ("client.vl", REACHES),
        ("server.vl", REACHES),
    ] {
        std::fs::write(package.directory.join("src").join(name), text).expect("a source");
    }
    let (service, _socket) = backend();
    let server = service.inner();
    open_all(server, &package, &[("client.vl", REACHES)]).await;
    assert!(
        !server.worlds.contains_key(&package.canonical("server.vl")),
        "nothing has asked for the node entry's world yet"
    );
    let before = server.analyses.counts().started;
    open_all(server, &package, &[("widget.vl", WIDGET)]).await;
    let document = server
        .documents
        .get(&package.uri("widget.vl"))
        .expect("open");
    assert_eq!(
        document.world_root(),
        Some(package.canonical("client.vl").as_path()),
        "the browser leg serves it, from the held world",
    );
    assert_eq!(document.further_worlds(), &[package.canonical("server.vl")]);
    drop(document);
    assert_eq!(
        server.analyses.counts().started - before,
        1,
        "exactly one analysis: the node entry's world, and not the held client world again",
    );
    assert!(
        server.worlds.contains_key(&package.canonical("server.vl")),
        "the node entry's world is analyzed and kept while the module is open",
    );
    let shown = errors(&shown(server, &package.uri("widget.vl")));
    assert!(
        shown.iter().any(|message| message.contains("element")),
        "the node leg's error reaches the module: {shown:?}",
    );
}

/// E247: the status bar's menu asks `vilan/analysisPlatform`, and the answer
/// names the entry whose world the file is analyzed in — `null` for a file
/// that is its own entry — and the analysis's size in COUNTS. A released
/// document (M63: not one of the focused few) still answers.
#[tokio::test]
async fn e247_the_platform_answer_names_the_world_and_the_work_counts() {
    let package = Package::new("status");
    let (service, _socket) = backend();
    let server = service.inner();
    open_all(
        server,
        &package,
        &[
            ("client.vl", CLIENT),
            ("views.vl", VIEWS),
            ("model.vl", MODEL),
        ],
    )
    .await;
    let model = answer(server, &package.uri("model.vl"))
        .await
        .expect("an answer for the module");
    assert_eq!(
        model["world"].as_str().map(PathBuf::from),
        Some(package.canonical("client.vl")),
        "{model}"
    );
    assert!(
        model["work"]["files"]
            .as_u64()
            .is_some_and(|files| files > 3),
        "{model}"
    );
    assert!(
        model["work"]["entities"]
            .as_u64()
            .is_some_and(|count| count > 0),
        "{model}"
    );
    assert_eq!(model["platform"], "browser");
    let client = answer(server, &package.uri("client.vl"))
        .await
        .expect("an answer for the entry");
    assert!(
        client["world"].is_null(),
        "the entry is its own world: {client}"
    );
    // `client.vl` was opened first and has since fallen out of the focused
    // two, so it answers from what it captured before its program went.
    assert!(
        !server
            .documents
            .get(&package.uri("client.vl"))
            .expect("open")
            .holds_program(),
        "the premise: the entry's document was released"
    );
    assert!(
        client["work"]["files"]
            .as_u64()
            .is_some_and(|files| files > 3)
    );
}

async fn answer(server: &Backend, uri: &Url) -> Option<serde_json::Value> {
    server
        .analysis_platform(TextDocumentIdentifier { uri: uri.clone() })
        .await
        .expect("the request answers")
}

// --- M104's hybrid (the owner's ruling on editor-46's report) ----------------

fn reference_params(uri: &Url, position: Position) -> ReferenceParams {
    ReferenceParams {
        text_document_position: TextDocumentPositionParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            position,
        },
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
        context: ReferenceContext {
            include_declaration: true,
        },
    }
}

fn position_of(text: &str, needle: &str, delta: usize) -> Position {
    let offset = text.find(needle).expect("the fixture") + delta;
    let line = text[..offset].matches('\n').count() as u32;
    let line_start = text[..offset].rfind('\n').map_or(0, |at| at + 1);
    Position {
        line,
        character: (offset - line_start) as u32,
    }
}

/// The files Find References answers in, by name.
async fn referencing_files(server: &Backend, uri: &Url, position: Position) -> Vec<String> {
    let mut files: Vec<String> = server
        .references(reference_params(uri, position))
        .await
        .expect("the request answers")
        .unwrap_or_default()
        .into_iter()
        .filter_map(|location| location.uri.path().rsplit('/').next().map(str::to_string))
        .collect();
    files.sort();
    files.dedup();
    files
}

/// A file open ALONE keeps its own cheap analysis for its keystrokes, as on
/// v0.43.0 — one analysis, of the module's own world, which does not load the
/// entry — and remembers the world it belongs to.
#[tokio::test]
async fn m104_a_lone_module_keeps_its_own_cheap_analysis() {
    let package = Package::new("lone");
    let (service, _socket) = backend();
    let server = service.inner();
    open_all(server, &package, &[("model.vl", MODEL)]).await;
    let before = server.analyses.counts().started;
    edit(
        server,
        &package.uri("model.vl"),
        2,
        &MODEL.replace("model.count * 2", "model.count * 3"),
    )
    .await;
    at_rest(server).await;
    assert_eq!(server.analyses.counts().started - before, 1);
    let document = server
        .documents
        .get(&package.uri("model.vl"))
        .expect("open");
    assert_eq!(document.world_root(), None, "not served from the world");
    assert_eq!(
        document.lone_world(),
        Some(package.canonical("client.vl").as_path())
    );
    assert!(
        !document.loads(&package.canonical("client.vl")),
        "its own analysis: the entry's world is not paid for a keystroke"
    );
    assert!(server.worlds.is_empty());
}

/// M159 (door (a), the owner's ruling): a file open ALONE is its own
/// analysis's entry and that analysis is SEEDED with its own path, so the
/// post passes' record (the context rewrite's replayed graph, S3b's async
/// cold seed) is filed and read on the editor's common row, as on the
/// world-mode path. Unseeded, the lone keystroke read none of it.
#[tokio::test]
async fn m159_a_lone_modules_keystroke_analysis_is_seeded() {
    let package = Package::new("lone-seeded");
    let (service, _socket) = backend();
    let server = service.inner();
    open_all(server, &package, &[("views.vl", VIEWS)]).await;
    edit(
        server,
        &package.uri("views.vl"),
        2,
        &VIEWS.replace("count = 2", "count = 4"),
    )
    .await;
    at_rest(server).await;
    let document = server
        .documents
        .get(&package.uri("views.vl"))
        .expect("open");
    assert_eq!(document.world_root(), None, "the lone path, not a world");
    assert!(document.holds_program());
    assert!(
        document.post_seam_seeded(),
        "the lone document's analysis is seeded with its own path"
    );
}

/// THE CONDITION: Find References on a lone module's exported name returns
/// its uses in files that are NOT open — the entry's whole world, built on
/// demand — before an edit and after it. Rename answers the same set.
#[tokio::test]
async fn m104_find_references_on_a_lone_module_reaches_files_that_are_not_open() {
    let package = Package::new("lone-references");
    let (service, _socket) = backend();
    let server = service.inner();
    open_all(server, &package, &[("model.vl", MODEL)]).await;
    let uri = package.uri("model.vl");
    let at = position_of(MODEL, "fun total", 5);
    let everywhere = vec![
        "channel.vl".to_string(),
        "client.vl".to_string(),
        "model.vl".to_string(),
        "views.vl".to_string(),
    ];
    assert_eq!(referencing_files(server, &uri, at).await, everywhere);
    assert_eq!(
        server.reference_worlds.len(),
        1,
        "the world built on demand is kept"
    );
    let started = server.analyses.counts().started;
    assert_eq!(
        referencing_files(server, &uri, at).await,
        everywhere,
        "and answered from again"
    );
    assert_eq!(
        server.analyses.counts().started,
        started,
        "a second request builds nothing (the world is not a scheduled analysis either way)"
    );

    // An edit stales the world; the next request rebuilds it.
    let edited = MODEL.replace("model.count * 2", "model.count * 5");
    edit(server, &uri, 2, &edited).await;
    at_rest(server).await;
    assert!(
        server.reference_worlds.is_empty(),
        "an edit drops the stale world"
    );
    assert_eq!(
        referencing_files(server, &uri, position_of(&edited, "fun total", 5)).await,
        everywhere,
        "after the edit, every use again"
    );

    let renamed = server
        .rename(RenameParams {
            text_document_position: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: position_of(&edited, "fun total", 5),
            },
            new_name: "sum".to_string(),
            work_done_progress_params: Default::default(),
        })
        .await
        .expect("the rename answers")
        .expect("edits");
    let mut files: Vec<String> = renamed
        .changes
        .expect("changes")
        .keys()
        .filter_map(|uri| uri.path().rsplit('/').next().map(str::to_string))
        .collect();
    files.sort();
    assert_eq!(files, everywhere, "rename rewrites every use too");
}

/// The switch, both ways, with no stale diagnostics: a lone module's own
/// analysis owns its error; a second document of the world opening hands it
/// to the world (and the module's own group carries none); the second
/// closing hands it back, and the world retires.
#[tokio::test]
async fn m104_the_switch_both_ways_leaves_no_stale_diagnostics() {
    let package = Package::new("switch");
    let (service, _socket) = backend();
    let server = service.inner();
    let broken = MODEL.replace(
        "let doubled = model.count * 2;",
        "let doubled: i32 = \"text\";",
    );
    let model = package.uri("model.vl");
    let client_owner = Url::from_file_path(package.canonical("client.vl")).expect("a file url");
    open_all(server, &package, &[("model.vl", &broken)]).await;
    let owned = |server: &Backend, owner: &Url| {
        errors(
            &server
                .publish_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .owned_by(owner, &model),
        )
    };
    assert!(
        !owned(server, &model).is_empty(),
        "lone: its own analysis owns the error"
    );
    assert!(owned(server, &client_owner).is_empty());

    open_all(server, &package, &[("views.vl", VIEWS)]).await;
    assert!(
        owned(server, &model).is_empty(),
        "served: the module's own group is paint only"
    );
    assert!(
        !owned(server, &client_owner).is_empty(),
        "the world owns it now"
    );
    assert_eq!(errors(&shown(server, &model)).len(), 1, "shown once");

    edit(server, &model, 2, MODEL).await;
    at_rest(server).await;
    for name in ["model.vl", "views.vl"] {
        assert_eq!(
            errors(&shown(server, &package.uri(name))),
            Vec::<String>::new(),
            "{name}"
        );
    }

    edit(server, &model, 3, &broken).await;
    at_rest(server).await;
    server
        .did_close(DidCloseTextDocumentParams {
            text_document: TextDocumentIdentifier {
                uri: package.uri("views.vl"),
            },
        })
        .await;
    at_rest(server).await;
    assert!(server.worlds.is_empty(), "the world retires");
    assert!(
        owned(server, &client_owner).is_empty(),
        "nothing of the world stays on the module"
    );
    assert!(
        !owned(server, &model).is_empty(),
        "lone again: its own analysis owns the error"
    );
    assert_eq!(errors(&shown(server, &model)).len(), 1, "shown once");
    edit(server, &model, 4, MODEL).await;
    at_rest(server).await;
    assert_eq!(errors(&shown(server, &model)), Vec::<String>::new());
}

// --- E254: a file carrying platform-fenced twins is served from the worlds --

const TWIN_MANIFEST: &str = "[package]\nname = \"app\"\ndefault-entry = \"server\"\n\n\
     [entry.client]\ntarget = \"browser\"\n\n[entry.server]\n";
const TWIN_CLIENT: &str = "import pkg::place::place;\n\nfun main() {\n\tlet _ = place();\n}\n";
const TWIN_SERVER: &str = "import pkg::place::place;\n\nfun main() {\n\tlet _ = place();\n}\n";
/// Both entries reach it; the browser entry (first in build order) serves
/// it, and the `@process` twin is the one its world fences out.
const TWIN_PLACE: &str = "[platform(\"browser\")]\n\
     export fun place(): str {\n\tlet spot = \"browser\";\n\tspot\n}\n\n\
     [platform(\"@process\")]\n\
     export fun place(): str {\n\tlet count = 7;\n\ti\"process {count}\"\n}\n";

fn twin_package(tag: &str, place: &str) -> Package {
    let directory = std::env::temp_dir().join(format!(
        "vilan-e254-{tag}-{}-{:?}",
        std::process::id(),
        std::thread::current().id(),
    ));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(directory.join("src")).expect("a scratch package");
    for (relative, contents) in [
        ("vilan.toml", TWIN_MANIFEST),
        ("src/client.vl", TWIN_CLIENT),
        ("src/server.vl", TWIN_SERVER),
        ("src/place.vl", place),
    ] {
        std::fs::write(directory.join(relative), contents).expect("a source file");
    }
    Package { directory }
}

/// E254: with the browser entry open beside it, the twin file is a VIEW of
/// the browser world — it kept its own analysis (and its own worlds' cost)
/// before — and the `@process` twin that world fences out is answered by a
/// leg from the server world: hover inside it, and the colour and hints.
#[tokio::test]
async fn e254_a_twin_file_is_served_from_the_world_that_admits_each_twin() {
    let package = twin_package("served", TWIN_PLACE);
    let (service, _socket) = backend();
    let server = service.inner();
    open_all(
        server,
        &package,
        &[("place.vl", TWIN_PLACE), ("client.vl", TWIN_CLIENT)],
    )
    .await;
    let place = package.uri("place.vl");
    let document = server.documents.get(&place).expect("open");
    assert_eq!(
        document.world_root(),
        Some(package.canonical("client.vl").as_path()),
        "served from the browser entry's world"
    );
    assert_eq!(
        document.further_worlds(),
        [package.canonical("server.vl")],
        "the server entry reaches it too"
    );
    // The browser twin is the world's own.
    let spot = TWIN_PLACE.find("spot =").expect("the browser local") + 1;
    assert!(
        document
            .hover(spot)
            .is_some_and(|hover| hover.contains("let spot: str")),
        "{:?}",
        document.hover(spot)
    );
    // The process twin is the server world's, through its leg.
    let count = TWIN_PLACE.find("count =").expect("the process local") + 1;
    assert_eq!(
        document.hover(count),
        None,
        "the browser world never collected it"
    );
    let answered = document.answering(count).hover(count).unwrap_or_default();
    assert!(answered.contains("let count: i32"), "{answered:?}");
    let count_end = TWIN_PLACE.find("count =").expect("the local") + "count".len();
    assert!(
        document
            .keystroke_hints(false)
            .iter()
            .any(|(offset, label)| *offset == count_end && label == ": i32"),
        "the process twin's binding is hinted from its leg: {:?}",
        document.keystroke_hints(false)
    );
}

/// E254's other half: a twin NO reaching entry's platform admits (a
/// `deno` twin in a package with a browser and a node server entry) has no
/// world to be served from, so the file keeps its own analysis and its kept
/// legs, as before.
#[tokio::test]
async fn e254_a_twin_no_entry_admits_keeps_the_files_own_analysis() {
    let place = TWIN_PLACE.replace("[platform(\"@process\")]", "[platform(\"deno\")]");
    let package = twin_package("own", &place);
    let (service, _socket) = backend();
    let server = service.inner();
    open_all(
        server,
        &package,
        &[("client.vl", TWIN_CLIENT), ("place.vl", &place)],
    )
    .await;
    let document = server
        .documents
        .get(&package.uri("place.vl"))
        .expect("open");
    assert_eq!(document.world_root(), None, "its own analysis");
}

/// E278 under reuse: a per-stage hint is still served for a module the
/// session REUSES rather than re-walks — an edit in another file, then the
/// hint request on the untouched module. `stage_hints` is built for every id
/// on every analysis (it takes no part in a per-module label record), and
/// the shape the C3 merge gate caught for hovers is held here for stages.
#[tokio::test]
async fn e278_a_stage_hint_is_served_on_a_module_reused_after_an_edit_elsewhere() {
    const STAGED: &str = "import pkg::model::{ Model, total };\n\n\
         export fun page(): i32 {\n\tlet words = [\"a\", \"bb\"];\n\tlet count = words\n\
         \t\t.map(|word| word.len())\n\t\t.len();\n\ttotal(Model { count = count.as_i32() })\n}\n";
    let package = Package::new("stage-reused");
    std::fs::write(package.directory.join("src/views.vl"), STAGED).expect("a source");
    let (service, _socket) = backend();
    let server = service.inner();
    open_all(
        server,
        &package,
        &[
            ("client.vl", CLIENT),
            ("views.vl", STAGED),
            ("channel.vl", CHANNEL),
        ],
    )
    .await;
    let edited = CHANNEL.replace("count = 3", "count = 4");
    edit(server, &package.uri("channel.vl"), 2, &edited).await;
    at_rest(server).await;
    let document = server
        .documents
        .get(&package.uri("views.vl"))
        .expect("open");
    let stages: Vec<String> = document
        .keystroke_hints_served(false, true)
        .into_iter()
        .map(|hint| hint.label)
        .filter(|label| label.starts_with(" as "))
        .collect();
    assert_eq!(
        stages,
        vec![" as List<str>", " as List<usize>", " as usize"],
        "the reused module's head and both stages still hint",
    );
}

/// E380 (the owner's report): a name the ENTRY imports is not in scope in a
/// module that does not import it — and the world's re-analysis after an edit
/// in that module must say so, as the build does. `page` is imported by
/// `client.vl` alone; `channel.vl` starts using it without an import.
#[tokio::test]
async fn e380_a_name_only_the_entry_imports_is_not_in_scope_in_an_edited_module() {
    let package = Package::new("entry-import");
    let (service, _socket) = backend();
    let server = service.inner();
    open_all(
        server,
        &package,
        &[("client.vl", CLIENT), ("channel.vl", CHANNEL)],
    )
    .await;
    assert_eq!(
        errors(&shown(server, &package.uri("channel.vl"))),
        Vec::<String>::new()
    );
    let edited = CHANNEL.replace(
        "\ttotal(Model { count = 3 })",
        "\tlet _ = page();\n\ttotal(Model { count = 3 })",
    );
    assert_ne!(edited, CHANNEL);
    edit(server, &package.uri("channel.vl"), 2, &edited).await;
    at_rest(server).await;
    let shown_errors = errors(&shown(server, &package.uri("channel.vl")));
    assert!(
        shown_errors
            .iter()
            .any(|message| message.contains("cannot find 'page'")),
        "the edited module uses a name it never imported: {shown_errors:?}",
    );
}

/// E380, the entry's own declarations: a function and a struct the entry
/// DECLARES (not imports) are as private to it as its imports are. The server
/// entry here is the declared default, so `orphan.vl` is no part of this; the
/// client entry's world is the one under edit.
#[tokio::test]
async fn e380_the_entrys_own_function_and_type_are_not_in_scope_in_an_edited_module() {
    let package = Package::new("entry-declares");
    let (service, _socket) = backend();
    let server = service.inner();
    let client = CLIENT.replace(
        "fun main() {",
        "struct Hidden {\n\tn: i32,\n}\n\nfun secret(): i32 {\n\tHidden { n = 1 }.n\n}\n\nfun main() {\n\tlet _ = secret();",
    );
    assert_ne!(client, CLIENT);
    open_all(
        server,
        &package,
        &[("client.vl", &client), ("channel.vl", CHANNEL)],
    )
    .await;
    assert_eq!(
        errors(&shown(server, &package.uri("client.vl"))),
        Vec::<String>::new()
    );
    assert_eq!(
        errors(&shown(server, &package.uri("channel.vl"))),
        Vec::<String>::new()
    );
    let edited = CHANNEL.replace(
        "\ttotal(Model { count = 3 })",
        "\tlet _ = secret();\n\tlet _ = Hidden { n = 2 };\n\ttotal(Model { count = 3 })",
    );
    assert_ne!(edited, CHANNEL);
    edit(server, &package.uri("channel.vl"), 2, &edited).await;
    at_rest(server).await;
    let shown_errors = errors(&shown(server, &package.uri("channel.vl")));
    assert!(
        shown_errors
            .iter()
            .any(|message| message.contains("cannot find 'secret'")),
        "the entry's private function: {shown_errors:?}",
    );
    assert!(
        shown_errors
            .iter()
            .any(|message| message.contains("Hidden")),
        "the entry's private struct: {shown_errors:?}",
    );
}

/// The on-save source action for `uri`, asked the way the editor's save hook
/// asks it: by kind alone, for the whole file. Answers the replacement texts
/// of the one action offered — empty when none is.
async fn on_save_action(server: &Backend, uri: &Url, kind: CodeActionKind) -> Vec<String> {
    let answer = server
        .code_action(CodeActionParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            range: Range::default(),
            context: CodeActionContext {
                diagnostics: Vec::new(),
                only: Some(vec![kind]),
                trigger_kind: None,
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .await
        .expect("an on-save action request is answered");
    answer
        .unwrap_or_default()
        .into_iter()
        .filter_map(|action| match action {
            CodeActionOrCommand::CodeAction(action) => action.edit?.changes,
            CodeActionOrCommand::Command(_) => None,
        })
        .flat_map(|changes| changes.into_values().flatten())
        .map(|edit| edit.new_text)
        .collect()
}

fn retained(server: &Backend) -> Vec<Url> {
    server
        .focus
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// E381 (the owner's report): Save All prunes the unused imports of EVERY
/// file it saves, not only of the two whose programs the server still holds.
///
/// Four documents open, each carrying one import nothing uses, and
/// [`RETAINED_PROGRAMS`] is two — so two of the four have dropped to their
/// editor tables (M63). The save hook asks each for Organize Imports, one
/// after another with nothing between them. Before the fix a released
/// document had no program to judge its imports by and answered sort-only,
/// which for an already sorted file is no action at all: the import stayed,
/// silently, in every file but the last two the user had touched.
#[tokio::test]
async fn e381_save_all_prunes_the_imports_of_every_open_file() {
    let package = Package::new("save-all");
    let (service, _socket) = backend();
    let server = service.inner();
    let names = ["client.vl", "views.vl", "channel.vl", "model.vl"];
    let texts =
        [CLIENT, VIEWS, CHANNEL, MODEL].map(|text| format!("import std::math::minmax;\n{text}"));
    let opened: Vec<(&str, &str)> = names
        .iter()
        .copied()
        .zip(texts.iter().map(String::as_str))
        .collect();
    open_all(server, &package, &opened).await;
    for name in names {
        assert_eq!(
            errors(&shown(server, &package.uri(name))),
            Vec::<String>::new(),
            "{name} is clean, so its imports may be pruned",
        );
    }
    let held = |server: &Backend| {
        names
            .iter()
            .filter(|name| {
                server
                    .documents
                    .get(&package.uri(name))
                    .is_some_and(|document| document.holds_program())
            })
            .count()
    };
    // The premise: more documents open than programs kept.
    assert_eq!(held(server), crate::document::RETAINED_PROGRAMS);
    let before = retained(server);
    for name in names {
        let replacements = on_save_action(
            server,
            &package.uri(name),
            CodeActionKind::SOURCE_ORGANIZE_IMPORTS,
        )
        .await;
        assert!(
            !replacements.is_empty(),
            "{name}: Organize Imports offers the prune",
        );
        assert!(
            replacements.iter().all(|text| !text.contains("minmax")),
            "{name}: the unused import is pruned: {replacements:?}",
        );
    }
    // A save is not the caret: it neither moved the retained pair nor took a
    // program back for a file the user is not in.
    assert_eq!(retained(server), before);
    at_rest(server).await;
    assert_eq!(held(server), crate::document::RETAINED_PROGRAMS);
}

/// E381's other on-save action: a file the user is not in still has its
/// `auto` types kept current by a save (`vilan.autoTypes.onSave`).
#[tokio::test]
async fn e381_save_all_keeps_the_auto_types_of_a_released_file_current() {
    let package = Package::new("save-all-auto");
    let (service, _socket) = backend();
    let server = service.inner();
    let views = VIEWS.replace("fun page(): i32 {", "fun page(): auto {");
    assert_ne!(views, VIEWS);
    open_all(
        server,
        &package,
        &[
            ("views.vl", &views),
            ("client.vl", CLIENT),
            ("channel.vl", CHANNEL),
            ("model.vl", MODEL),
        ],
    )
    .await;
    assert!(
        !server
            .documents
            .get(&package.uri("views.vl"))
            .expect("open")
            .holds_program(),
        "the premise: views.vl has dropped to its tables",
    );
    let replacements = on_save_action(
        server,
        &package.uri("views.vl"),
        CodeActionKind::new("source.fixAll.vilan.auto"),
    )
    .await;
    assert!(
        replacements.iter().any(|text| text.contains("i32")),
        "the bare `auto` is filled: {replacements:?}",
    );
}
