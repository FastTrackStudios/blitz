//! FTS: widgets drawn as layers take turns when a frame has no time for all
//! of them: the longest waiting first, those of one element together, and
//! none left out for good.

use anyrender::{RenderContext, ResourceId, Scene};
use blitz_dom::node::ComputedStyles;
use blitz_dom::{DocumentConfig, Widget};
use blitz_html::{HtmlDocument, HtmlProvider};
use blitz_traits::shell::{ColorScheme, Viewport};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

type Painted = Rc<RefCell<Vec<&'static str>>>;

/// A picture that moves all the time, and writes down when it is painted.
struct Moving(&'static str, ResourceId, Painted);
impl Widget for Moving {
    fn composite_texture(&self) -> Option<ResourceId> {
        Some(self.1)
    }
    fn needs_redraw(&self) -> bool {
        true
    }
    fn paint(
        &mut self,
        _: &mut dyn RenderContext,
        _: &ComputedStyles,
        _: u32,
        _: u32,
        _: f64,
    ) -> Scene {
        self.2.borrow_mut().push(self.0);
        Scene::new()
    }
}

#[test]
fn layers_there_is_no_time_for_go_first_in_the_next_frame() {
    let mut doc = HtmlDocument::from_html(
        r#"<html><body style="margin:0;">
            <div><canvas id="a" width="20" height="20"></canvas></div>
            <div><canvas id="b" width="20" height="20"></canvas></div>
            <div><canvas id="c1" width="20" height="20"></canvas><canvas id="c2" width="20" height="20"></canvas></div>
        </body></html>"#,
        DocumentConfig {
            viewport: Some(Viewport::new(400, 800, 1.0, ColorScheme::Dark)),
            html_parser_provider: Some(Arc::new(HtmlProvider) as _),
            ..Default::default()
        },
    );
    let painted = Painted::default();
    for name in ["a", "b", "c1", "c2"] {
        let node = doc
            .query_selector(&format!("#{name}"))
            .unwrap()
            .expect(name);
        let widget = Moving(name, ResourceId::new(), painted.clone());
        doc.mutate().set_custom_widget(node, Box::new(widget));
    }
    doc.resolve(0.0);
    anyrender::composite::set_supported(true);
    let mut scene = Scene::new();
    for _ in 0..2 {
        blitz_paint::paint_scene(&mut scene, &mut doc, 1.0, 400, 800, 0, 0);
    }
    anyrender::composite::set_supported(false);

    let mut frame = |rooms: usize| {
        painted.borrow_mut().clear();
        let mut left = rooms;
        let mut room = || {
            left = left.saturating_sub(1);
            left > 0
        };
        assert!(blitz_paint::paint_composited_widgets(
            &mut doc, &mut scene, 1.0, &mut room
        ));
        let mut names = painted.borrow().clone();
        names.sort_unstable();
        names
    };
    // No time at all: one picture a frame, each once in three.
    let three: Vec<_> = (0..3).map(|_| frame(0)).collect();
    let mut all = three.concat();
    all.sort_unstable();
    assert_eq!(all, ["a", "b", "c1", "c2"], "each had its turn: {three:?}");
    assert!(
        three.contains(&vec!["c1", "c2"]),
        "one element's go together: {three:?}"
    );
    // The first to go is the first to go again.
    assert_eq!(frame(0), three[0]);
    // Two of the three, then the one left out.
    let two = frame(2);
    let mut rest = [three[1].clone(), three[2].clone()].concat();
    rest.sort_unstable();
    assert_eq!(two, rest);
    // Time enough: all of them.
    assert_eq!(frame(9), ["a", "b", "c1", "c2"]);
}
