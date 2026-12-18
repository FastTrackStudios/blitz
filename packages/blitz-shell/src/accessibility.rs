use crate::{BlitzShellEvent, event::BlitzShellProxy};
use accesskit::Rect;
use accesskit_xplat::{Adapter, EventHandler, WindowEvent as AccessKitEvent};
use blitz_dom::BaseDocument;
use std::sync::Arc;
use std::time::Duration;
use web_time::Instant;
use winit::{
    event::WindowEvent,
    raw_window_handle::HasWindowHandle,
    window::{Window, WindowId},
};

/// State of the accessibility node tree and platform adapter.
pub struct AccessibilityState {
    // /// Adapter to connect to the [`EventLoop`](`winit::event_loop::EventLoop`).
    adapter: Adapter,
    /// FTS: when the tree was last sent, and whether something has moved
    /// since that was not sent for being too soon.
    sent: Option<Instant>,
    behind: bool,
}

/// FTS: the most often a frame sends the tree. A scroll or a widget's own
/// picture moves what a client sees without changing the document, so
/// the tree follows frames, not mutations; a playing playhead draws sixty
/// a second, and a client needs a tenth of that.
const REFRESH: Duration = Duration::from_millis(100);

struct Handler {
    window_id: WindowId,
    proxy: BlitzShellProxy,
}
impl EventHandler for Handler {
    fn handle_accesskit_event(&self, event: AccessKitEvent) {
        self.proxy.send_event(BlitzShellEvent::Accessibility {
            window_id: self.window_id,
            data: Arc::new(event),
        });
    }
}

impl AccessibilityState {
    pub fn new(window: &dyn Window, proxy: BlitzShellProxy) -> Self {
        let window_id = window.id();
        Self {
            adapter: Adapter::with_combined_handler(
                #[cfg(target_os = "android")]
                &crate::current_android_app(),
                #[cfg(not(target_os = "android"))]
                window.window_handle().unwrap().as_raw(),
                Arc::new(Handler { window_id, proxy }),
            ),
            sent: None,
            behind: false,
        }
    }
    pub fn update_tree(&mut self, doc: &BaseDocument) {
        self.sent = Some(Instant::now());
        self.behind = false;
        self.adapter
            .update_if_active(|| doc.build_accessibility_tree());
    }

    /// FTS: after something that may have moved what a client sees (a
    /// frame, a mutation): send the tree, or note that it is behind when
    /// one went out less than [`REFRESH`] ago.
    pub fn refresh(&mut self, doc: &BaseDocument, now: Instant) {
        if self
            .sent
            .is_some_and(|sent| now.duration_since(sent) < REFRESH)
        {
            self.behind = true;
            return;
        }
        self.update_tree(doc);
    }

    /// FTS: send the tree if a refresh was held back and has waited long
    /// enough: called whenever the window wakes, so the last frame of a
    /// burst is not left out.
    pub fn catch_up(&mut self, doc: &BaseDocument, now: Instant) {
        if self.behind {
            self.refresh(doc, now);
        }
    }

    /// Allows reacting to window events.
    ///
    /// This must be called whenever a new window event is received
    /// and before it is handled by the application.
    pub fn process_window_event(&mut self, window: &dyn Window, event: &WindowEvent) {
        match event {
            WindowEvent::Focused(is_focused) => {
                self.adapter.set_focus(*is_focused);
            }
            WindowEvent::Moved(_) | WindowEvent::SurfaceResized(_) => {
                let outer_position: (_, _) = window
                    .outer_position()
                    .unwrap_or_default()
                    .cast::<f64>()
                    .into();
                let outer_size: (_, _) = window.outer_size().cast::<f64>().into();
                let inner_position: (_, _) = window.surface_position().cast::<f64>().into();
                let inner_size: (_, _) = window.surface_size().cast::<f64>().into();

                self.adapter.set_window_bounds(
                    Rect::from_origin_size(outer_position, outer_size),
                    Rect::from_origin_size(inner_position, inner_size),
                )
            }
            _ => (),
        }
    }
}
