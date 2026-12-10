//! FTS: a composited layer under a safe area's top inset (a phone's status
//! bar) is clipped where it is placed. The page is painted shifted by the
//! inset; a layer's rect and its clip must both be in that shifted space, or
//! the layer shows cut one inset short (the black bars on the phone's stage
//! page), and content lifted over it is clipped short too.

use anyrender::composite::Layer;
use anyrender::ResourceId;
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

const TOP: u32 = 59;

fn layers(html: &str) -> Vec<Layer> {
    let mut doc = HtmlDocument::from_html(
        html,
        DocumentConfig {
            viewport: Some(Viewport::new(400, 800, 1.0, ColorScheme::Dark)),
            html_parser_provider: Some(Arc::new(HtmlProvider) as _),
            ..Default::default()
        },
    );
    let node_id = doc.query_selector("#face").unwrap().expect("#face");
    doc.mutate().set_custom_widget(node_id, Box::new(Face(ResourceId::new())));
    doc.resolve(0.0);
    anyrender::composite::set_supported(true);
    // The first paint finds the widgets that can be layers; the second
    // draws them as layers.
    for _ in 0..2 {
        let mut scene = anyrender::Scene::new();
        blitz_paint::paint_scene(&mut scene, &mut doc, 1.0, 400, 800, 0, TOP);
    }
    anyrender::composite::set_supported(false);
    doc.composite.layers.borrow().clone()
}

#[test]
fn a_layer_under_a_top_inset_is_clipped_where_it_is_placed() {
    let layers = layers(
        r#"<html><body style="margin:0;">
            <div style="height:120px; overflow:hidden;">
              <canvas id="face" width="200" height="200" style="display:block;"></canvas>
            </div>
        </body></html>"#,
    );
    let Some(Layer::Texture { rect, clip, .. }) = layers.first() else {
        panic!("no texture layer ({} layers)", layers.len());
    };
    assert_eq!(rect.y0, f64::from(TOP), "placed below the inset");
    assert_eq!(clip.y0, f64::from(TOP), "clipped from the same top");
    assert_eq!(clip.y1, f64::from(TOP) + 120.0, "its box's clip, offset as it is");
}

#[test]
fn content_lifted_over_a_layer_under_a_top_inset_is_offset_too() {
    let layers = layers(
        r#"<html><body style="margin:0;">
            <div style="position:relative;">
              <canvas id="face" width="200" height="200" style="display:block;"></canvas>
              <div style="position:absolute; top:10px; left:10px; width:40px; height:20px; background:red;"></div>
            </div>
        </body></html>"#,
    );
    let overlay = layers.iter().find_map(|l| match l {
        Layer::Overlay { rect, .. } => Some(*rect),
        _ => None,
    });
    let Some(rect) = overlay else { panic!("no overlay ({} layers)", layers.len()) };
    assert_eq!(rect.y0, f64::from(TOP) + 10.0, "the badge, below the inset as the layer is");
    assert_eq!(rect.y1, f64::from(TOP) + 30.0);
}
