//! FTS: a widget in a window that floats over a canvas is a layer of its
//! own, over that window's ground, and what the window paints over the
//! widget is over it too: while it moves, only it is painted.

use anyrender::ResourceId;
use anyrender::composite::Layer;
use blitz_dom::{DocumentConfig, Widget};
use blitz_html::{HtmlDocument, HtmlProvider};
use blitz_traits::shell::{ColorScheme, Viewport};
use std::sync::Arc;

struct Face(ResourceId);
impl Widget for Face {
    fn composite_texture(&self) -> Option<ResourceId> {
        Some(self.0)
    }
}

#[test]
fn a_widget_in_a_window_floating_over_a_canvas_is_a_layer() {
    let mut doc = HtmlDocument::from_html(
        r#"<html><body style="margin:0;">
            <div style="position:relative;">
              <canvas id="canvas" width="400" height="400" style="display:block;"></canvas>
              <div style="position:absolute; top:50px; left:50px; width:200px; height:200px; background:red;">
                <canvas id="face" width="100" height="100" style="display:block;"></canvas>
                <div style="position:absolute; top:10px; left:10px; width:20px; height:20px; background:blue;"></div>
              </div>
            </div>
        </body></html>"#,
        DocumentConfig {
            viewport: Some(Viewport::new(400, 800, 1.0, ColorScheme::Dark)),
            html_parser_provider: Some(Arc::new(HtmlProvider) as _),
            ..Default::default()
        },
    );
    let faces = ["canvas", "face"].map(|name| {
        let (node, texture) = (
            doc.query_selector(&format!("#{name}"))
                .unwrap()
                .expect(name),
            ResourceId::new(),
        );
        doc.mutate()
            .set_custom_widget(node, Box::new(Face(texture)));
        texture
    });
    doc.resolve(0.0);
    anyrender::composite::set_supported(true);
    // The first paint finds the widgets that can be layers.
    for _ in 0..2 {
        let mut scene = anyrender::Scene::new();
        blitz_paint::paint_scene(&mut scene, &mut doc, 1.0, 400, 800, 0, 0);
    }
    anyrender::composite::set_supported(false);

    let layers = doc.composite.layers.borrow();
    let [
        Layer::Texture {
            resource: canvas, ..
        },
        Layer::Overlay { rect: window, .. },
        Layer::Texture {
            resource: face,
            rect,
            ..
        },
        Layer::Overlay { rect: badge, .. },
    ] = &layers[..]
    else {
        panic!(
            "the canvas, the window, its face, its badge: {} layers",
            layers.len()
        );
    };
    assert_eq!([*canvas, *face], faces);
    assert_eq!((window.x0, window.width()), (50.0, 200.0));
    assert_eq!((rect.x0, rect.width()), (50.0, 100.0));
    assert_eq!((badge.x0, badge.width()), (60.0, 20.0));
}
