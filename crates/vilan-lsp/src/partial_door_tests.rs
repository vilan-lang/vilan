//! B711 S3c (`struct-keys.md` §3.4, §3.5): field syntax through a PARTIAL
//! door — a `[field_syntax]` method taking a `MaybeKey` — in the editor.

use std::path::Path;

use super::Document;
use super::tests::{on_big_stack, std_root};

const LENS: &str = "import std::shared::Shared;\n\n\
     struct Device {\n\t/// The label.\n\tlabel: str,\n}\n\n\
     enum Presence {\n\t/// Online, on a device.\n\tOnline(Device),\n\tAway(str, i32),\n}\n\n\
     struct Profile {\n\t/// The nick.\n\tnick: Option<str>,\n\tpresence: Presence,\n}\n\n\
     struct Lens<S, T> {\n\troot: Shared<S>,\n\tkey: MaybeKey<S, T>,\n}\n\n\
     impl Lens<type S, type T> {\n\
     \tfun peek(self): Option<T> {\n\t\tself.key.get(&self.root.read())\n\t}\n\n\
     \t[field_syntax]\n\tfun at<U>(self, key: Key<T, U>): Lens<S, U> {\n\
     \t\tLens { root = self.root, key = self.key.then(key.maybe()) }\n\t}\n\n\
     \t[field_syntax]\n\tfun maybe<U>(self, key: MaybeKey<T, U>): Lens<S, U> {\n\
     \t\tLens { root = self.root, key = self.key.then(key) }\n\t}\n}\n\n\
     struct Root<S> {\n\tstate: Shared<S>,\n}\n\n\
     impl Root<type S> {\n\
     \t[field_syntax]\n\tfun at<U>(self, key: Key<S, U>): Lens<S, U> {\n\
     \t\tLens { root = self.state, key = key.maybe() }\n\t}\n\n\
     \t[field_syntax]\n\tfun maybe<U>(self, key: MaybeKey<S, U>): Lens<S, U> {\n\
     \t\tLens { root = self.state, key }\n\t}\n}\n\n\
     fun main() {\n\
     \tlet r = Root { state = Shared::new(Profile { nick = Some(\"n\"), presence = Presence::Away(\"a\", 1) }) };\n\
     \tprint(r.nick::Some.peek());\n\
     \tprint(r.presence::Online.label.peek());\n\
     \tprint(r.presence::Away.1.peek());\n\
     }\n";

fn analyzed(text: &str) -> Document {
    Document::analyze(text, &std_root(), Path::new("test.vl"))
}

fn messages(document: &Document) -> Vec<String> {
    document
        .diagnostics
        .iter()
        .map(|diagnostic| diagnostic.msg.clone())
        .collect()
}

/// `text` with the rename at `at` to `to` applied, as the editor applies it.
fn renamed(document: &Document, text: &str, at: usize, to: &str) -> String {
    let edits = document
        .rename_edits(at, to)
        .unwrap_or_else(|refusal| panic!("{}", refusal.message()));
    let mut spans: Vec<(usize, usize)> = edits
        .iter()
        .map(|(_, span, _)| (span.start, span.end))
        .collect();
    spans.sort_unstable();
    let mut renamed = text.to_string();
    for (start, end) in spans.into_iter().rev() {
        renamed.replace_range(start..end, to);
    }
    renamed
}

#[test]
fn partial_door_files_analyze_clean() {
    on_big_stack(|| {
        let document = analyzed(LENS);
        assert!(document.diagnostics.is_empty(), "{:?}", messages(&document));
    });
}

/// After `r.presence::`: the variants of the field's enum that hold a value,
/// each a variant step — the steps the partial door's key takes there.
#[test]
fn partial_door_completion_after_a_members_double_colon_offers_its_variants() {
    on_big_stack(|| {
        let text = LENS.replace("print(r.nick::Some.peek());", "print(r.presence::);");
        let at = text.find("r.presence::").expect("the step") + "r.presence::".len();
        let document = analyzed(&text);
        let labels: Vec<String> = document
            .completion(at)
            .iter()
            .map(|candidate| candidate.label.clone())
            .collect();
        assert_eq!(labels, ["Online", "Away"], "{labels:?}");
        // An `Option` field offers `Some`.
        let text = LENS.replace("print(r.nick::Some.peek());", "print(r.nick::);");
        let at = text.find("r.nick::").expect("the step") + "r.nick::".len();
        let document = analyzed(&text);
        let labels: Vec<String> = document
            .completion(at)
            .iter()
            .map(|candidate| candidate.label.clone())
            .collect();
        assert_eq!(labels, ["Some"], "{labels:?}");
        // And after the step, the payload's fields through the total door.
        let text = LENS.replace("print(r.nick::Some.peek());", "print(r.presence::Online.);");
        let at = text.find("r.presence::Online.").expect("the step") + "r.presence::Online.".len();
        let document = analyzed(&text);
        let label = document
            .completion(at)
            .into_iter()
            .find(|candidate| candidate.label == "label")
            .expect("`label` offered");
        assert_eq!(label.detail.as_deref(), Some("Lens<Profile, str>"));
    });
}

/// Hover on a variant step through the partial door: the step at the type the
/// read answers, the call it is, then the variant's `///`; on the member
/// before it, the field it names. Go to definition lands on the variant and on
/// the field.
#[test]
fn partial_door_hover_and_definition_answer_for_the_step() {
    on_big_stack(|| {
        let document = analyzed(LENS);
        let step = LENS.find("::Online.label").expect("the step") + "::On".len();
        let hover = document.hover(step).expect("a hover on the step");
        assert!(hover.contains("Online: Lens<Profile, Device>"), "{hover}");
        assert!(
            hover.contains(".maybe(Profile.presence::Online)"),
            "{hover}"
        );
        assert!(hover.contains("Online, on a device."), "{hover}");
        let (_, variant) = document.definition(step).expect("the variant");
        assert_eq!(
            variant.start,
            LENS.find("Online(Device)").expect("the variant")
        );
        let slot = LENS.find("::Away.1").expect("the step") + "::Aw".len();
        let hover = document.hover(slot).expect("a hover on the step");
        assert!(
            hover.contains(".maybe(Profile.presence::Away.1)"),
            "{hover}"
        );
        let member = LENS.find("r.nick::").expect("the member") + "r.ni".len();
        let hover = document.hover(member).expect("a hover on the member");
        assert!(hover.contains("nick: Option<str>"), "{hover}");
        assert!(hover.contains("The nick."), "{hover}");
        let (_, field) = document.definition(member).expect("the field");
        assert_eq!(field.start, LENS.find("nick: Option").expect("the field"));
    });
}

/// A field's and a variant's references list their reads through a partial
/// step, and a rename rewrites them; the file checks clean after.
#[test]
fn partial_door_references_and_rename_reach_through_the_step() {
    on_big_stack(|| {
        let document = analyzed(LENS);
        let field = LENS.find("presence: Presence").expect("the field");
        let read = LENS.find("r.presence::Online").expect("the read") + "r.".len();
        let starts: Vec<usize> = document
            .references(field)
            .into_iter()
            .map(|(_, span)| span.start)
            .collect();
        assert!(starts.contains(&read), "{starts:?}");
        let after = renamed(&document, LENS, field, "status");
        assert!(after.contains("r.status::Online.label"), "{after}");
        assert!(after.contains("r.status::Away.1"), "{after}");
        let checked = analyzed(&after);
        assert!(checked.diagnostics.is_empty(), "{:?}", messages(&checked));
        let variant = LENS.find("Online(Device)").expect("the variant");
        let step = LENS.find("::Online.label").expect("the step") + "::".len();
        let starts: Vec<usize> = document
            .references(variant)
            .into_iter()
            .map(|(_, span)| span.start)
            .collect();
        assert!(starts.contains(&step), "{starts:?}");
        let after = renamed(&document, LENS, variant, "Here");
        assert!(after.contains("r.presence::Here.label"), "{after}");
        let checked = analyzed(&after);
        assert!(checked.diagnostics.is_empty(), "{:?}", messages(&checked));
    });
}

/// std's store: `app.home::Some` hovers through the store's partial door,
/// `reach`, and lands on `Option::Some`; the member before it is the field.
#[test]
fn partial_door_a_store_read_hovers_through_reach() {
    on_big_stack(|| {
        let text = "import std::reactive::store::{ Storable, Store };\n\n\
             [derive(Storable)]\nstruct Address {\n\tcity: str,\n}\n\n\
             [derive(Storable)]\nstruct App {\n\t/// Where they live.\n\thome: Option<Address>,\n}\n\n\
             fun main() {\n\tlet store = Store::new(App { home = None });\n\
             \tprint(store.home::Some.city.get());\n}\n";
        let document = analyzed(text);
        assert!(document.diagnostics.is_empty(), "{:?}", messages(&document));
        let step = text.find("::Some.city").expect("the step") + "::So".len();
        let hover = document.hover(step).expect("a hover on the step");
        assert!(hover.contains("Some: StoreSome<Address>"), "{hover}");
        assert!(hover.contains(".reach(App.home::Some)"), "{hover}");
        let member = text.find("store.home").expect("the member") + "store.ho".len();
        let hover = document.hover(member).expect("a hover on the member");
        assert!(hover.contains("home: Option<Address>"), "{hover}");
        assert!(hover.contains("Where they live."), "{hover}");
        let field = text.find("home: Option").expect("the field");
        let starts: Vec<usize> = document
            .references(field)
            .into_iter()
            .map(|(_, span)| span.start)
            .collect();
        assert!(starts.contains(&(member - 2)), "{starts:?}");
    });
}
