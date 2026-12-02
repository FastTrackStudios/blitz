//! FTS: a node outside the document (made and never inserted, as Dioxus
//! keeps its templates to clone from) is never laid out, so its damage is
//! never cleared. It must not count as the document being restyled, or
//! every frame after it reports damage and a window can never reuse its
//! page (blitz-shell's `layers_only`).

use std::sync::Arc;

use blitz_dom::{DocumentConfig, LocalName, QualName, ns};
use blitz_html::{HtmlDocument, HtmlProvider};

fn qname(local: &str) -> QualName {
    QualName {
        prefix: None,
        ns: ns!(html),
        local: LocalName::from(local),
    }
}

#[test]
fn a_detached_nodes_damage_is_not_the_documents() {
    let mut doc = HtmlDocument::from_html(
        r#"<!doctype html><html><body><div id="shown">shown</div></body></html>"#,
        DocumentConfig {
            html_parser_provider: Some(Arc::new(HtmlProvider)),
            ..Default::default()
        },
    );
    doc.resolve(0.0);

    // An element made with a style and never put in the document.
    let mut mutator = doc.mutate();
    let held = mutator.create_element(qname("div"), Vec::new());
    mutator.set_attribute(held, qname("style"), "position:absolute; left:10px;");
    let text = mutator.create_text_node("held");
    mutator.append_children(held, &[text]);
    drop(mutator);
    doc.resolve(0.0);

    // Nothing changed since: nothing was restyled.
    doc.resolve(0.0);
    assert!(
        !doc.resolve_damaged(),
        "a frame with no change reports damage from a node outside the document"
    );
}
