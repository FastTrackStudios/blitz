use crate::BlitzShellProvider;
use crate::convert_events::{
    button_source_to_blitz, color_scheme_to_theme, pointer_kind_to_blitz, pointer_source_to_blitz,
    pointer_source_to_blitz_details, theme_to_color_scheme, winit_ime_to_blitz,
    winit_key_event_to_blitz, winit_modifiers_to_kbt_modifiers,
};
use crate::event::{BlitzShellEvent, BlitzShellProxy, create_waker};
use anyrender::WindowRenderer;
use blitz_dom::Document;
use blitz_paint::paint_scene;
use blitz_traits::events::{
    BlitzPointerEvent, BlitzPointerId, BlitzWheelDelta, BlitzWheelEvent, MouseEventButton,
    MouseEventButtons, PointerCoords, PointerDetails, UiEvent,
};
use blitz_traits::shell::Viewport;
use winit::dpi::{LogicalPosition, PhysicalInsets, PhysicalPosition};
use winit::keyboard::PhysicalKey;

use atomic_refcell::AtomicRefCell;
use std::any::Any;
use std::sync::Arc;
use std::task::Waker;
use std::time::Duration;
use web_time::Instant;
use winit::event::{ButtonSource, ElementState, MouseButton};
use winit::event_loop::ActiveEventLoop;
use winit::window::{Theme, WindowAttributes, WindowId};
use winit::{event::Modifiers, event::WindowEvent, keyboard::KeyCode, window::Window};

#[cfg(feature = "accessibility")]
use crate::accessibility::AccessibilityState;

// Ignore safe_area_insets on macOS because we don't want to avoid
// drawing in the titlebar.
#[cfg(target_os = "macos")]
fn get_safe_area_insets(_window: &dyn Window) -> PhysicalInsets<u32> {
    Default::default()
}
/// The insets the page is laid out inside: the safe area, less what the
/// page minds itself:
/// - `BLITZ_SAFE_AREA_SIDES=0`: the page drawn to the left and right edges
///   (a phone on its side reports the camera housing's width on both sides,
///   though only one side has it, and only mid-height).
/// - `BLITZ_SAFE_AREA_BOTTOM=0`: drawn to the bottom edge, under the home
///   indicator (a bar whose background should reach the edge, its controls
///   kept clear by the page).
/// - `BLITZ_SAFE_AREA=0`: none of it — the page is the whole window and
///   minds what it needs to itself. (On a phone the view's safe area can
///   also be wrong: an app that rotated at launch kept portrait's insets
///   on a landscape window.)
#[cfg(not(target_os = "macos"))]
fn get_safe_area_insets(window: &dyn Window) -> PhysicalInsets<u32> {
    static KEEP: std::sync::OnceLock<(bool, bool, bool)> = std::sync::OnceLock::new();
    let (any, sides, bottom) = *KEEP.get_or_init(|| {
        let keep = |var: &str| std::env::var(var).map_or(true, |v| v != "0");
        (
            keep("BLITZ_SAFE_AREA"),
            keep("BLITZ_SAFE_AREA_SIDES"),
            keep("BLITZ_SAFE_AREA_BOTTOM"),
        )
    });
    if !any {
        return PhysicalInsets::default();
    }
    let mut insets = window.safe_area();
    if !sides {
        insets.left = 0;
        insets.right = 0;
    }
    if !bottom {
        insets.bottom = 0;
    }
    insets
}

/// FTS: a span round what follows to the end of the block, named for what
/// a window's frame spends its time on (style and layout, paint, render, an
/// event), so a watcher of the window's thread can say which ran long.
macro_rules! frame_span {
    ($name:literal) => {
        #[cfg(feature = "tracing")]
        let _frame_span = tracing::info_span!($name).entered();
    };
}

pub struct WindowConfig<Rend: WindowRenderer> {
    doc: Box<dyn Document>,
    pub(crate) attributes: WindowAttributes,
    renderer: Rend,
}

impl<Rend: WindowRenderer> WindowConfig<Rend> {
    pub fn new(doc: Box<dyn Document>, renderer: Rend) -> Self {
        Self::with_attributes(doc, renderer, WindowAttributes::default())
    }

    pub fn with_attributes(
        doc: Box<dyn Document>,
        renderer: Rend,
        attributes: WindowAttributes,
    ) -> Self {
        WindowConfig {
            doc,
            attributes,
            renderer,
        }
    }
}

pub struct View<Rend: WindowRenderer> {
    pub doc: Box<dyn Document>,

    pub renderer: Rend,
    pub waker: Option<Waker>,

    pub proxy: BlitzShellProxy,
    pub window: Arc<dyn Window>,

    /// The state of the keyboard modifiers (ctrl, shift, etc). Winit/Tao don't track these for us so we
    /// need to store them in order to have access to them when processing keypress events
    pub theme_override: Option<Theme>,
    pub keyboard_modifiers: Modifiers,
    pub buttons: MouseEventButtons,
    pub pointer_pos: PhysicalPosition<f64>,
    /// FTS: a drag holding the pointer locked (`data-pointer-lock`): where it
    /// was pressed (the cursor, hidden, is put back there after each move)
    /// and where it would be by now (what the page is told).
    pointer_lock: Option<(PhysicalPosition<f64>, PhysicalPosition<f64>)>,
    /// FTS: whether the mouse pointer is over the window (moved in it since
    /// it last left).
    pointer_in: bool,
    /// The non-mouse pointers (touch/pen) that are currently pressed, in the
    /// order they were pressed.
    ///
    /// This serves two purposes:
    /// - Multi-touch: it is cloned (cheaply, via [`Arc`]) into every dispatched
    ///   [`BlitzPointerEvent`] so that touch events can report all concurrent
    ///   touches via their `touches` list.
    /// - Cancellation detection: winit signals a cancelled touch with a
    ///   [`WindowEvent::PointerLeft`] that is *not* preceded by a
    ///   [`WindowEvent::PointerButton`] with [`ElementState::Released`]. If a
    ///   pointer is still in this list when it leaves, it was cancelled.
    ///
    /// The events stored here always have an empty `active_pointers` list to
    /// avoid a reference cycle.
    pub active_events: Arc<AtomicRefCell<Vec<BlitzPointerEvent>>>,
    pub animation_timer: Option<Instant>,
    /// FTS: redraw pacing for document updates (see `request_paced_redraw`).
    pacing: Pacing,
    /// FTS: the next frame must paint the page, not just its layers: the
    /// DOM changed, or an event may have changed what the page shows.
    paint_page: bool,
    pub is_visible: bool,
    pub safe_area_insets: PhysicalInsets<u32>,
    /// FTS: `FTS_BENCH`'s finger script, played a step a frame.
    bench: Option<crate::bench::Bench>,
    /// FTS: inside a frame, playing the bench's step: the frame under way
    /// draws what it does (no frame drawn inside it).
    in_bench_step: bool,
    /// Frames left to re-read the safe area after a resize: on iOS a
    /// rotation resizes the surface before UIKit updates the insets, so
    /// the insets read at the resize are the old orientation's (a phone on
    /// its side kept its upright top and bottom bands). A few frames after
    /// it, the new ones have landed.
    inset_checks: u32,

    #[cfg(target_arch = "wasm32")]
    pending_resize: Option<winit::dpi::PhysicalSize<u32>>,
    #[cfg(target_arch = "wasm32")]
    last_resize_at: Option<web_time::Instant>,
    /// True iff a setTimeout has been scheduled and not yet observed by
    /// `apply_pending_resize_if_settled`. Prevents the timer storm that would
    /// otherwise allocate a fresh `Closure` per resize event during a drag.
    #[cfg(target_arch = "wasm32")]
    resize_timer_scheduled: bool,

    #[cfg(feature = "accessibility")]
    /// Accessibility adapter for `accesskit`.
    pub accessibility: AccessibilityState,

    // Calling request_redraw within a WindowEvent doesn't work on iOS. So on iOS we track the state
    // with a boolean and call request_redraw in about_to_wait
    //
    // See https://github.com/rust-windowing/winit/issues/3406
    #[cfg(target_os = "ios")]
    pub ios_request_redraw: std::cell::Cell<bool>,
    /// FTS (iOS): the screen's clock frames are drawn at (see
    /// `display_link`); made at the first frame wanted.
    #[cfg(target_os = "ios")]
    vsync: Option<crate::display_link::DisplayLink>,
    /// FTS (iOS): a frame is wanted at the next tick.
    #[cfg(target_os = "ios")]
    frame_wanted: bool,
}

impl<Rend: WindowRenderer> Drop for View<Rend> {
    fn drop(&mut self) {
        // Release the renderer's window surface before the window is dropped.
        // The renderer may be shared (e.g. provided as a context to user code),
        // in which case it can outlive the `View`. A GPU surface must not
        // outlive the window/display it is attached to: dropping it after the
        // event loop has shut down segfaults on Wayland.
        self.renderer.suspend();
    }
}

impl<Rend: WindowRenderer> View<Rend> {
    pub fn init(
        config: WindowConfig<Rend>,
        event_loop: &dyn ActiveEventLoop,
        proxy: &BlitzShellProxy,
    ) -> Self {
        // We create window as invisble and then later make window visible
        // after AccessKit has initialised to avoid AccessKit panics
        let is_visible = config.attributes.visible;
        // Capture the requested surface size before consuming `attributes`, so we can
        // seed the viewport on platforms (winit-web) that report `surface_size() == 0×0`
        // until a layout pass fires.
        let requested_surface_size = config.attributes.surface_size;
        let attrs = config.attributes.with_visible(false);

        let winit_window: Arc<dyn Window> = Arc::from(event_loop.create_window(attrs).unwrap());
        #[cfg(feature = "accessibility")]
        let accessibility = AccessibilityState::new(&*winit_window, proxy.clone());

        if is_visible {
            winit_window.set_visible(true);
        }

        // Create viewport
        let scale = winit_window.scale_factor() as f32;
        let mut size = winit_window.surface_size();
        if (size.width == 0 || size.height == 0)
            && let Some(requested) = requested_surface_size
        {
            size = requested.to_physical(scale as f64);
        }
        // On wasm, when the embedder didn't call `with_surface_size`, winit-web's
        // initial `surface_size()` is 0×0 — its ResizeObserver hasn't fired yet.
        // Resuming the renderer at 0×0 trips a wgpu swapchain-size-0 error, so
        // seed from the canvas element's CSS layout box (host-stylesheet result).
        #[cfg(target_arch = "wasm32")]
        if size.width == 0 || size.height == 0 {
            use winit::platform::web::WindowExtWeb;
            if let Some(canvas) = winit_window.canvas() {
                let css_w = canvas.offset_width().max(0) as u32;
                let css_h = canvas.offset_height().max(0) as u32;
                if css_w > 0 && css_h > 0 {
                    size = winit::dpi::LogicalSize::new(css_w, css_h).to_physical(scale as f64);
                }
            }
        }
        let safe_area_insets = get_safe_area_insets(&*winit_window);
        let theme = winit_window.theme().unwrap_or(Theme::Light);
        let color_scheme = theme_to_color_scheme(theme);
        // The viewport is the window surface minus the safe area insets
        let viewport_width = size
            .width
            .saturating_sub(safe_area_insets.left + safe_area_insets.right);
        let viewport_height = size
            .height
            .saturating_sub(safe_area_insets.top + safe_area_insets.bottom);
        let viewport = Viewport::new(viewport_width, viewport_height, scale, color_scheme);

        // Create shell provider
        let shell_provider =
            BlitzShellProvider::new(winit_window.clone(), proxy.clone(), config.doc.id());

        let mut doc = config.doc;
        let mut inner = doc.inner_mut();
        inner.set_viewport(viewport);
        inner.set_shell_provider(Arc::new(shell_provider));

        // If the document title is set prior to the window being created then it will
        // have been sent to a dummy ShellProvider and won't get picked up.
        // So we look for it here and set it if present.
        let title = inner.find_title_node().map(|node| node.text_content());
        if let Some(title) = title {
            winit_window.set_title(&title);
        }

        drop(inner);

        Self {
            renderer: config.renderer,
            waker: None,
            animation_timer: None,
            keyboard_modifiers: Default::default(),
            proxy: proxy.clone(),
            window: winit_window.clone(),
            doc,
            theme_override: None,
            buttons: MouseEventButtons::None,
            active_events: Arc::new(AtomicRefCell::new(Vec::new())),
            safe_area_insets,
            inset_checks: 0,
            bench: crate::bench::Bench::from_env(),
            in_bench_step: false,
            #[cfg(target_arch = "wasm32")]
            pending_resize: None,
            #[cfg(target_arch = "wasm32")]
            last_resize_at: None,
            #[cfg(target_arch = "wasm32")]
            resize_timer_scheduled: false,
            pointer_pos: Default::default(),
            pointer_lock: None,
            pointer_in: false,
            pacing: Pacing::from_env(
                winit_window
                    .current_monitor()
                    .and_then(|m| m.current_video_mode())
                    .and_then(|v| v.refresh_rate_millihertz())
                    .map(|mhz| mhz.get() / 1000),
            ),
            paint_page: true,
            is_visible: winit_window.is_visible().unwrap_or(true),
            #[cfg(feature = "accessibility")]
            accessibility,

            #[cfg(target_os = "ios")]
            ios_request_redraw: std::cell::Cell::new(false),
            #[cfg(target_os = "ios")]
            vsync: None,
            #[cfg(target_os = "ios")]
            frame_wanted: false,
        }
    }

    pub fn replace_document(&mut self, new_doc: Box<dyn Document>, retain_scroll_position: bool) {
        let inner = self.doc.inner();
        let scroll = inner.viewport_scroll();
        let viewport = inner.viewport().clone();
        let shell_provider = inner.shell_provider.clone();
        drop(inner);

        self.doc = new_doc;

        let mut inner = self.doc.inner_mut();
        inner.set_viewport(viewport);
        inner.set_shell_provider(shell_provider);
        drop(inner);

        self.poll();
        self.request_redraw();

        if retain_scroll_position {
            self.doc.inner_mut().set_viewport_scroll(scroll);
        }
    }

    pub fn theme_override(&self) -> Option<Theme> {
        self.theme_override
    }

    pub fn current_theme(&self) -> Theme {
        color_scheme_to_theme(self.doc.inner().viewport().color_scheme)
    }

    pub fn set_theme_override(&mut self, theme: Option<Theme>) {
        self.theme_override = theme;
        let theme = theme.or(self.window.theme()).unwrap_or(Theme::Light);
        self.with_viewport(|v| v.color_scheme = theme_to_color_scheme(theme));
    }

    pub fn downcast_doc_mut<T: 'static>(&mut self) -> &mut T {
        (&mut *self.doc as &mut dyn Any)
            .downcast_mut::<T>()
            .unwrap()
    }

    pub fn current_animation_time(&mut self) -> f64 {
        match &self.animation_timer {
            Some(start) => Instant::now().duration_since(*start).as_secs_f64(),
            None => {
                self.animation_timer = Some(Instant::now());
                0.0
            }
        }
    }
}

impl<Rend: WindowRenderer> View<Rend> {
    /// Start resuming the renderer. Dispatches [`BlitzShellEvent::ResumeReady`]
    /// when initialization completes — synchronously on native, asynchronously
    /// on wasm32. The embedder must call [`complete_resume`](Self::complete_resume)
    /// in response.
    pub fn resume(&mut self) {
        let window_id = self.window_id();
        let animation_time = self.current_animation_time();

        let (width, height) = {
            let mut inner = self.doc.inner_mut();
            inner.resolve(animation_time);
            inner.viewport().window_size
        };

        // The render surface covers the entire window, including the safe area
        let insets = self.safe_area_insets;
        let width = width + insets.left + insets.right;
        let height = height + insets.top + insets.bottom;

        let proxy = self.proxy.clone();
        self.renderer
            .resume(Arc::new(self.window.clone()), width, height, move || {
                proxy.send_event(BlitzShellEvent::ResumeReady { window_id });
            });
    }

    /// Finalize a previously-started resume. Should be called in response to a
    /// [`BlitzShellEvent::ResumeReady`] event. Paints the first frame and
    /// installs the doc poll waker. Returns `true` if the renderer is now active.
    pub fn complete_resume(&mut self) -> bool {
        if !self.renderer.complete_resume() {
            return false;
        }

        let window_id = self.window_id();

        // Resync the renderer to the current viewport. Resize/scale events that
        // arrived while the renderer was Pending were no-ops on the renderer
        // (its `set_size` only matches Active), so the surface created during
        // resume could be at a stale size by the time we get here.
        let animation_time = self.current_animation_time();
        let mut inner = self.doc.inner_mut();
        inner.resolve(animation_time);
        let (width, height) = inner.viewport().window_size;
        let scale = inner.viewport().scale_f64();
        let insets = self.safe_area_insets;

        #[cfg(feature = "custom-widget")]
        inner.can_create_surfaces(&mut self.renderer as _);

        // The render surface covers the entire window, including the safe area
        self.renderer.set_size(
            width + insets.left + insets.right,
            height + insets.top + insets.bottom,
        );

        self.renderer.render(|scene| {
            paint_scene(
                scene,
                &mut inner,
                scale,
                width,
                height,
                insets.left,
                insets.top,
            )
        });

        self.waker = Some(create_waker(&self.proxy, window_id));
        true
    }

    pub fn suspend(&mut self) {
        self.waker = None;
        self.renderer.suspend();

        #[cfg(feature = "custom-widget")]
        self.doc.inner_mut().destroy_surfaces();
    }

    pub fn poll(&mut self) -> bool {
        // FTS: timed, and marked as the main thread being busy, like a
        // frame: building a page (opening its faces) happens here, and a
        // slow one froze the screen without showing in the frame times.
        let started = Instant::now();
        crate::frame_stats::frame_began();
        let polled = self.poll_inner();
        if let Some(bench) = self.bench.as_mut() {
            bench.poll += started.elapsed();
        }
        crate::frame_stats::frame_ended();
        crate::frame_stats::update_took(started.elapsed().as_micros() as u64);
        polled
    }

    fn poll_inner(&mut self) -> bool {
        let Some(waker) = self.waker.clone() else {
            return false;
        };
        // FTS: poll until the runtime is waiting again. A poll that finds
        // work runs it and returns without leaving a waker behind; only a
        // poll that comes back pending arms the next wake-up. Stopping after
        // one worked only while every redraw's window event polled again
        // (so the window never stopped redrawing); a window that goes quiet
        // would never hear its timers. Bounded, and continued through the
        // event loop, so a runtime that is always busy can't starve it.
        let mut worked = false;
        let mut rounds = 0;
        loop {
            let cx = std::task::Context::from_waker(&waker);
            if !self.doc.poll(Some(cx)) {
                break;
            }
            worked = true;
            rounds += 1;
            if rounds == 8 {
                let window_id = self.window.id();
                self.proxy.send_event(BlitzShellEvent::Poll { window_id });
                break;
            }
        }
        if !worked {
            return false;
        }

        #[cfg(feature = "accessibility")]
        {
            let inner = self.doc.inner();
            if inner.has_changes() {
                self.accessibility.refresh(&inner, Instant::now());
            } else {
                self.accessibility.catch_up(&inner, Instant::now());
            }
        }

        // FTS: a poll is often just a timer or a stream waking the runtime
        // and changing nothing; only a mutation or a widget with something
        // new to draw is worth a frame.
        let (mutated, widgets) = {
            let mut inner = self.doc.inner_mut();
            (inner.take_mutated(), inner.widgets_need_redraw())
        };
        self.paint_page |= mutated;
        let wanted = mutated | widgets;
        if wanted {
            self.request_paced_redraw();
        }
        true
    }

    /// A redraw for a document update, paced to `FTS_MAX_FPS` (unpaced
    /// unless set; on iOS the screen's own rate, 120 on ProMotion; 0 =
    /// unpaced). Clocks that each update the document at their own
    /// rate (meters, visualisers, lamps) would otherwise interleave into a
    /// redraw at every vsync, each one painting the whole window. Input
    /// still redraws at once: it asks the window directly.
    fn request_paced_redraw(&mut self) {
        // iOS: at the screen's next refresh.
        #[cfg(target_os = "ios")]
        if self.want_vsync_frame() {
            return;
        }
        let Some(min) = self.pacing.min_frame else {
            self.frame_now();
            return;
        };
        // iOS: the short idle of a document animation, not a clock's 8 ms.
        // A page update (a fader dragged, a tab opened) is input's answer;
        // 8 ms after every frame held it to `1 / (cost + 8 ms)`, under
        // 120 Hz however cheap the frame. The idle still grows with the
        // frame (half its cost), so slow frames leave touches their turn.
        let wait = self.pacing.wait_for_next(min, Duration::ZERO, IDLE_PAGE);
        if wait.is_zero() {
            self.frame_now();
            return;
        }
        self.send_timer_redraw(wait);
    }

    /// FTS (iOS): the next frame of an animation, after the pace's wait
    /// (at least a few ms) and always through the event loop. `display`: a
    /// document animation (a scroll coasting), drawn at the screen's rate
    /// with a short idle between frames; else a clock (a face, a meter),
    /// at the pace with the longer idle that keeps touches answered.
    #[cfg(target_os = "ios")]
    fn request_timed_redraw(&mut self, display: bool) {
        // A document animation (a scroll coasting, a transition): at the
        // screen's next refresh, however long this frame took; the run loop
        // has its turn for touches between refreshes.
        if display && self.want_vsync_frame() {
            return;
        }
        let (min, idle) = if display {
            (self.pacing.display_frame, IDLE_DISPLAY)
        } else {
            (
                self.pacing.min_frame.unwrap_or(Duration::from_millis(16)),
                IDLE_CLOCK,
            )
        };
        let wait = self.pacing.wait_for_next(
            min,
            Duration::from_millis(if display { 1 } else { 4 }),
            idle,
        );
        // An animation's next frame (a face's lamps, a spring) waits at
        // least as long as the last frame took: animating, the main thread
        // is at most half busy, whatever a frame costs — three amp faces
        // moving at 30 fps on a slow renderer left touches no turn at all.
        let since_end = self
            .pacing
            .last_frame
            .elapsed()
            .saturating_sub(self.pacing.last_cost);
        let wait = wait.max(self.pacing.last_cost.saturating_sub(since_end));
        self.send_timer_redraw(wait);
    }

    /// A `RequestRedraw` sent after `wait` by the pacer thread; one at a time.
    fn send_timer_redraw(&mut self, wait: Duration) {
        if self
            .pacing
            .pending
            .swap(true, std::sync::atomic::Ordering::AcqRel)
        {
            return;
        }
        let doc_id = self.doc.id();
        let tx = self.pacing.timer.get_or_insert_with(|| {
            let (tx, rx) = std::sync::mpsc::channel::<(Duration, usize)>();
            let proxy = self.proxy.clone();
            let pending = Arc::clone(&self.pacing.pending);
            std::thread::Builder::new()
                .name("blitz-redraw-pacer".into())
                .spawn(move || {
                    while let Ok((wait, doc_id)) = rx.recv() {
                        std::thread::sleep(wait);
                        // The paced frame is due: from here a document's
                        // own redraw request draws (see
                        // `frame_now_unless_paced`), so this one must too.
                        pending.store(false, std::sync::atomic::Ordering::Release);
                        proxy.send_event(BlitzShellEvent::RequestRedraw { doc_id });
                    }
                })
                .expect("spawn redraw pacer");
            tx
        });
        let _ = tx.send((wait, doc_id));
    }

    /// FTS: a frame for a document update or a paced tick — drawn now on
    /// iOS, asked for elsewhere. winit-uikit decides whether a view is
    /// Metal-backed by asking if the *view* is a `CAMetalLayer`, which a
    /// UIView never is, so every redraw it is asked for becomes
    /// `setNeedsDisplay` — and UIKit only turns that into a frame while it
    /// is handling a touch. A poll or a timer asking for one waited for the
    /// next touch: every tap showed the frame before it, and nothing that
    /// moves on its own (a meter, the tuner) moved.
    /// FTS: a document's own redraw request (`ShellProvider::request_redraw`,
    /// which upstream also sends after every DOM mutation batch, #580): a
    /// frame now, unless a paced frame is already on its way. Mutations a
    /// poll makes are paced to `FTS_MAX_FPS` (see `View::poll`); without
    /// this the mutator's own request drew each of them at once.
    pub fn frame_now_unless_paced(&mut self) {
        // iOS: a tick draws the frame wanted; any other request wants one.
        #[cfg(target_os = "ios")]
        if self.vsync_request() {
            return;
        }
        if self
            .pacing
            .pending
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return;
        }
        self.frame_now();
    }

    pub fn frame_now(&mut self) {
        if self.in_bench_step {
            return;
        }
        #[cfg(target_os = "ios")]
        if self.renderer.is_active() {
            if self.vsync_request() {
                return;
            }
            self.redraw();
            return;
        }
        self.request_redraw();
    }

    /// FTS (iOS): the display link, made the first time it's needed: each
    /// tick sends this window a redraw request (`frame_now_unless_paced`).
    #[cfg(target_os = "ios")]
    fn vsync_link(&mut self) -> Option<&mut crate::display_link::DisplayLink> {
        if self.vsync.is_none() && std::env::var_os("FTS_NO_VSYNC").is_none() {
            let proxy = self.proxy.clone();
            let doc_id = self.doc.id();
            self.vsync = crate::display_link::DisplayLink::new(move || {
                proxy.send_event(BlitzShellEvent::RequestRedraw { doc_id });
            });
        }
        self.vsync.as_mut()
    }

    /// FTS (iOS): a frame wanted at the next refresh; false without a link.
    #[cfg(target_os = "ios")]
    fn want_vsync_frame(&mut self) -> bool {
        let Some(link) = self.vsync_link() else {
            return false;
        };
        link.want();
        self.frame_wanted = true;
        true
    }

    /// FTS (iOS): a redraw request: at a tick, the frame wanted drawn (or
    /// the link let idle); otherwise a frame wanted at the next tick. False
    /// without a link (the old way then).
    #[cfg(target_os = "ios")]
    fn vsync_request(&mut self) -> bool {
        if self.in_bench_step {
            return true;
        }
        let wanted = self.frame_wanted;
        let Some(link) = self.vsync_link() else {
            return false;
        };
        if !link.take_tick() {
            return self.want_vsync_frame();
        }
        if !wanted {
            link.idle();
            return true;
        }
        self.frame_wanted = false;
        if self.renderer.is_active() {
            self.redraw();
        }
        true
    }

    pub fn request_redraw(&self) {
        if self.renderer.is_active() {
            self.window.request_redraw();
            #[cfg(target_os = "ios")]
            self.ios_request_redraw.set(true);
        }
    }

    /// Read the safe area again, and when it has changed since the last
    /// resize, lay the page out in the new one: every frame (it is a
    /// field read), and for a few frames after a resize, asking for them.
    fn recheck_safe_area(&mut self) {
        let now = get_safe_area_insets(&*self.window);
        if now != self.safe_area_insets {
            self.safe_area_insets = now;
            let size = self.window.surface_size();
            let width = size.width.saturating_sub(now.left + now.right);
            let height = size.height.saturating_sub(now.top + now.bottom);
            self.with_viewport(|v| v.window_size = (width, height));
            self.next_frame();
        }
        if self.inset_checks > 0 {
            self.inset_checks -= 1;
            self.next_frame();
        }
    }

    /// Another frame after this one: on iOS through the pacer (a request to
    /// winit outside a touch is never drawn), elsewhere asked of the window.
    fn next_frame(&mut self) {
        #[cfg(target_os = "ios")]
        self.request_timed_redraw(false);
        #[cfg(not(target_os = "ios"))]
        self.request_redraw();
    }

    pub fn redraw(&mut self) {
        // Every frame, however it was asked for: on iOS most are drawn
        // directly (`frame_now`), not through `RedrawRequested`, and a phone
        // that rotated kept the insets it launched with — portrait's notch
        // and home-indicator bands over a landscape page.
        self.recheck_safe_area();
        // FTS: `FTS_BENCH`'s finger, this frame's step of it.
        if let Some(mut bench) = self.bench.take() {
            let scale = self.window.scale_factor();
            self.in_bench_step = true;
            let events = {
                let inner = self.doc.inner();
                let top = f64::from(self.safe_area_insets.top) / scale;
                bench.step(scale, |selector| {
                    let id = inner.query_selector(selector).ok()??;
                    let r = inner.get_client_bounding_rect(id)?;
                    Some((r.x + r.width / 2.0, r.y + r.height / 2.0 + top))
                })
            };
            for event in events {
                self.handle_winit_event(event);
            }
            // Its document updates (a tap's), as a frame would see them.
            self.bench = Some(bench);
            let _ = self.poll();
            self.in_bench_step = false;
        }
        let frame_started = std::time::Instant::now();
        let bench_resolve: Duration;
        let mut bench_paint = Duration::ZERO;
        let mut bench_render = Duration::ZERO;
        crate::frame_stats::frame_began();
        self.pacing.last_frame = frame_started;
        self.pacing
            .pending
            .store(false, std::sync::atomic::Ordering::Release);
        #[cfg(target_os = "ios")]
        self.ios_request_redraw.set(false);
        let animation_time = self.current_animation_time();
        let is_visible = self.is_visible;

        {
            frame_span!("blitz.resolve");
            let at = Instant::now();
            let mut inner = self.doc.inner_mut();
            inner.resolve(animation_time);
            drop(inner);
            // FTS: elements told of the size this layout gave them (their
            // `onresize`), and what that changed laid out, before anything
            // is painted. Bounded, as sizes that keep answering each other
            // would never settle: the next frame goes on with those.
            for _ in 0..RESIZE_ROUNDS {
                if !self.doc.layout_done() {
                    break;
                }
                self.poll_inner();
                self.doc.inner_mut().resolve(animation_time);
            }
            bench_resolve = at.elapsed();
        }
        let mut inner = self.doc.inner_mut();
        // FTS: the element under the pointer restyled (a cursor that follows
        // a held key): the cursor it asks for now, if it differs.
        inner.update_cursor();

        // Unregister resources (e.g. textures) from dropped custom widget nodes
        #[cfg(feature = "custom-widget")]
        for id in inner.take_pending_resource_deallocations() {
            self.renderer.unregister_resource(id);
        }

        let (width, height) = inner.viewport().window_size;
        let scale = inner.viewport().scale_f64();
        let is_blocked = inner.has_pending_critical_resources();
        // Whether anything animates going in, for painting only the layers
        // (the redraw request below asks again, after painting).
        #[cfg(feature = "custom-widget")]
        // FTS: a layer moving doesn't make the page animate (it repaints
        // itself over the page kept).
        let animating_before = inner.page_is_animating();
        // FTS: a scroll moved the page's content: paint the page.
        self.paint_page |= inner.take_scrolled();
        let insets = self.safe_area_insets;

        if !is_blocked && is_visible {
            // FTS: paint and present, timed apart from `resolve`, which
            // has a phase timer of its own. Without this the two are one
            // number and a slow frame says nothing about which half.
            let started = std::time::Instant::now();
            let mut encoded = std::time::Duration::ZERO;
            // FTS: nothing changed but widgets drawn as layers: paint just
            // those, and let the renderer put them over the page it kept.
            #[cfg(feature = "custom-widget")]
            {
                let layers_only = anyrender::composite::supported()
                    && !self.paint_page
                    && !animating_before
                    && !inner.resolve_damaged()
                    && !inner.composite.unsettled.get()
                    && !inner.composite.placed.borrow().is_empty()
                    && !inner.page_widgets_need_redraw();
                // FTS: `FTS_LAYERS_LOG=1` says why a frame painted the page
                // rather than reusing it (each condition), for whoever is
                // finding what keeps a window from compositing.
                if !layers_only && std::env::var_os("FTS_LAYERS_LOG").is_some() {
                    eprintln!(
                        "layers: page painted (supported {}, page changed {}, animating {}, restyled {}, unsettled {}, layers {}, page widgets redraw {}) {:?}",
                        anyrender::composite::supported(),
                        self.paint_page,
                        animating_before,
                        inner.resolve_damaged(),
                        inner.composite.unsettled.get(),
                        inner.composite.placed.borrow().len(),
                        inner.page_widgets_need_redraw(),
                        inner.page_widgets_redrawing()
                    );
                }
                // Half the time the display gives a frame is the widgets',
                // the rest the renderer's and the document's.
                let share = self.pacing.display_frame / 2;
                let mut room = |cost| started.elapsed() + cost < share;
                let reuse = layers_only
                    && blitz_paint::paint_composited_widgets(
                        &mut inner,
                        &mut self.renderer,
                        scale,
                        &mut room,
                    );
                let layers = if reuse {
                    inner.composite.layers.borrow().clone()
                } else {
                    Vec::new()
                };
                anyrender::composite::begin(reuse, layers);
            }
            self.paint_page = false;
            frame_span!("blitz.render");
            self.renderer.render(|scene| {
                frame_span!("blitz.paint");
                let at = std::time::Instant::now();
                paint_scene(
                    scene,
                    &mut inner,
                    scale,
                    width,
                    height,
                    insets.left,
                    insets.top,
                );
                encoded = at.elapsed();
            });
            let whole = started.elapsed();
            bench_paint = encoded;
            bench_render = whole.saturating_sub(encoded);
            // Recorded, not printed: a println on the render path costs
            // more than the frames it is measuring, and only says
            // anything to whoever is watching the terminal. The
            // application reads these beside `LAST_FRAME_MICROS` and can
            // draw them into the frame they describe.
            let micros = |d: std::time::Duration| u64::try_from(d.as_micros()).unwrap_or(u64::MAX);
            blitz_traits::LAST_ENCODE_MICROS
                .store(micros(encoded), core::sync::atomic::Ordering::Relaxed);
            blitz_traits::LAST_PRESENT_MICROS.store(
                micros(whole.saturating_sub(encoded)),
                core::sync::atomic::Ordering::Relaxed,
            );
        }

        // FTS: asked after painting, not before. A widget's paint clears
        // its own "changed" and sets it again when it goes on moving (a
        // fling, a playhead): asked before, the answer is the last frame's.
        let is_animating = inner.is_animating();
        #[cfg(feature = "accessibility")]
        self.accessibility.refresh(&inner, Instant::now());
        drop(inner);

        blitz_traits::LAST_FRAME_MICROS.store(
            u64::try_from(frame_started.elapsed().as_micros()).unwrap_or(u64::MAX),
            core::sync::atomic::Ordering::Relaxed,
        );
        #[cfg(feature = "custom-widget")]
        let (layers_only, layers) = (
            anyrender::composite::reused(),
            self.doc.inner().composite.placed.borrow().len(),
        );
        #[cfg(not(feature = "custom-widget"))]
        let (layers_only, layers) = (false, 0);
        self.pacing.last_cost = frame_started.elapsed();
        crate::frame_stats::frame_ended();
        if let Some(bench) = self.bench.as_mut() {
            let interval = bench.interval(frame_started);
            let record = crate::bench::FrameRecord {
                phase: bench.phase().to_owned(),
                total: self.pacing.last_cost,
                resolve: bench_resolve,
                paint: bench_paint,
                render: bench_render,
                poll: std::mem::take(&mut bench.poll),
                interval,
                page_painted: !layers_only,
            };
            bench.records.push(record);
            if bench.quit {
                bench.finish();
                std::process::exit(0);
            }
        }
        self.pacing
            .log_frame(self.pacing.last_cost, layers_only, layers);

        // FTS: `FTS_FORCE_REDRAW=1` keeps asking for the next frame
        // whether or not the document thinks it is animating, which is
        // what makes a window measurable: a render loop that runs at the
        // machine's own pace, rather than one that only advances when
        // somebody moves a mouse over it.
        // FTS: the last paint changed which widgets are layers: once more,
        // so they are drawn as the new set says.
        #[cfg(feature = "custom-widget")]
        if self.doc.inner().composite.unsettled.get() {
            crate::frame_stats::asked_again(crate::frame_stats::Why::Unsettled);
            self.paint_page = true;
            #[cfg(target_os = "ios")]
            self.request_timed_redraw(false);
            #[cfg(not(target_os = "ios"))]
            self.request_paced_redraw();
        }

        let forced = std::env::var_os("FTS_FORCE_REDRAW").is_some() || self.bench.is_some();
        if !is_blocked && is_visible && (is_animating || forced) {
            crate::frame_stats::asked_again(crate::frame_stats::Why::Animating);
            // iOS: from inside a frame the next one comes back through the
            // event loop, always after a wait (`frame_now` draws at once): a
            // frame slower than the pace would otherwise draw the next inside
            // itself, and the run loop — touches with it — never got a turn.
            #[cfg(target_os = "ios")]
            self.request_timed_redraw(true);
            #[cfg(not(target_os = "ios"))]
            self.request_redraw();
        } else if !is_blocked && is_visible && self.doc.inner().widgets_need_redraw() {
            crate::frame_stats::asked_again(crate::frame_stats::Why::Widgets);
            // FTS: a widget still moving (a face's spring settling, an LFO
            // lamp) asks for the next frame, at the paced rate. A still one
            // doesn't, and the window sleeps. (iOS: never inside this frame —
            // see the branch above.)
            #[cfg(target_os = "ios")]
            self.request_timed_redraw(false);
            #[cfg(not(target_os = "ios"))]
            self.request_paced_redraw();
        }
    }

    pub fn pointer_coords(&self, position: PhysicalPosition<f64>) -> PointerCoords {
        let inner = self.doc.inner();
        let scale = inner.viewport().scale_f64();
        let LogicalPosition::<f32> {
            x: screen_x,
            y: screen_y,
        } = position.to_logical(scale);
        let viewport_scroll_offset = inner.viewport_scroll();
        let client_x = screen_x - (self.safe_area_insets.left as f64 / scale) as f32;
        let client_y = screen_y - (self.safe_area_insets.top as f64 / scale) as f32;
        let page_x = client_x + viewport_scroll_offset.x as f32;
        let page_y = client_y + viewport_scroll_offset.y as f32;

        PointerCoords {
            screen_x,
            screen_y,
            client_x,
            client_y,
            page_x,
            page_y,
        }
    }

    pub fn window_id(&self) -> WindowId {
        self.window.id()
    }

    /// Store `event` as an active pointer, replacing any existing entry with the
    /// same id. The stored event has an empty `active_pointers` list to avoid a
    /// reference cycle.
    fn set_active_pointer(&self, event: &BlitzPointerEvent) {
        let mut stored = event.clone();
        stored.active_pointers = Default::default();

        let mut active = self.active_events.borrow_mut();
        if let Some(existing) = active.iter_mut().find(|e| e.id == stored.id) {
            *existing = stored;
        } else {
            active.push(stored);
        }
    }

    /// Update the stored position/state of an already-active pointer. Does
    /// nothing if the pointer is not currently active (e.g. a hovering pen).
    fn update_active_pointer(&self, event: &BlitzPointerEvent) {
        let mut active = self.active_events.borrow_mut();
        if let Some(existing) = active.iter_mut().find(|e| e.id == event.id) {
            let mut stored = event.clone();
            stored.active_pointers = Default::default();
            *existing = stored;
        }
    }

    /// Remove an active pointer by id. Returns `true` if it was present.
    fn remove_active_pointer(&self, id: BlitzPointerId) -> bool {
        let mut active = self.active_events.borrow_mut();
        let len_before = active.len();
        active.retain(|e| e.id != id);
        active.len() != len_before
    }

    #[inline]
    pub fn with_viewport(&mut self, cb: impl FnOnce(&mut Viewport)) {
        let mut inner = self.doc.inner_mut();
        let mut viewport = inner.viewport_mut();
        cb(&mut viewport);
        let (width, height) = viewport.window_size;
        drop(viewport);
        drop(inner);
        if width > 0 && height > 0 {
            let insets = self.safe_area_insets;
            self.renderer.set_size(
                width + insets.left + insets.right,
                height + insets.top + insets.bottom,
            );
            self.request_redraw();
        }
    }

    #[cfg(feature = "accessibility")]
    pub fn build_accessibility_tree(&mut self) {
        let inner = self.doc.inner();
        self.accessibility.update_tree(&inner);
    }

    /// FTS: do what an accessibility client (a screen reader, an
    /// automation tool) asked of a node. A click is a real press and
    /// release at the node's middle, through the same path as the mouse,
    /// so it reaches whatever a person's click would, a custom widget's
    /// gestures included.
    #[cfg(feature = "accessibility")]
    pub fn handle_accessibility_action(&mut self, request: &accesskit::ActionRequest) {
        use accesskit::Action;
        use blitz_dom::AccessibilityTarget;

        let Some(target) = self.doc.inner().accessibility_target(request.target_node) else {
            return; // gone since the client read the tree
        };
        let focusable = match target {
            AccessibilityTarget::Element(node) => node,
            AccessibilityTarget::Drawn { widget, .. } => widget,
        };
        match request.action {
            Action::Click => self.click_accessibility_target(target, MouseButton::Left),
            Action::ShowContextMenu => self.click_accessibility_target(target, MouseButton::Right),
            Action::Focus => {
                self.doc.inner_mut().set_focus_to(focusable);
            }
            Action::ScrollIntoView => {
                self.doc.inner_mut().scroll_node_into_view(focusable);
            }
            _ => return, // not offered on any node
        }
        self.request_redraw();
    }

    #[cfg(feature = "accessibility")]
    fn click_accessibility_target(
        &mut self,
        target: blitz_dom::AccessibilityTarget,
        button: MouseButton,
    ) {
        let Some(position) = self.accessibility_target_middle(target) else {
            return; // no layout yet
        };
        for state in [ElementState::Pressed, ElementState::Released] {
            if state == ElementState::Pressed {
                self.handle_winit_event(WindowEvent::PointerMoved {
                    device_id: None,
                    position,
                    primary: true,
                    source: winit::event::PointerSource::Mouse,
                });
            }
            self.handle_winit_event(WindowEvent::PointerButton {
                device_id: None,
                state,
                position,
                primary: true,
                button: ButtonSource::Mouse(button),
                is_macos_activation_click: false,
            });
        }
    }

    /// The middle of `target` in the surface's pixels, where a pointer
    /// event is measured.
    #[cfg(feature = "accessibility")]
    fn accessibility_target_middle(
        &self,
        target: blitz_dom::AccessibilityTarget,
    ) -> Option<PhysicalPosition<f64>> {
        let inner = self.doc.inner();
        let (x, y) = match target {
            blitz_dom::AccessibilityTarget::Element(node) => {
                let r = inner.get_client_bounding_rect(node)?;
                (r.x + r.width / 2.0, r.y + r.height / 2.0)
            }
            blitz_dom::AccessibilityTarget::Drawn { bounds, .. } => (
                bounds.x + bounds.width / 2.0,
                bounds.y + bounds.height / 2.0,
            ),
        };
        let scale = inner.viewport().scale_f64();
        Some(PhysicalPosition::new(
            x * scale + f64::from(self.safe_area_insets.left),
            y * scale + f64::from(self.safe_area_insets.top),
        ))
    }

    #[cfg(target_arch = "wasm32")]
    const RESIZE_DEBOUNCE_MS: u32 = 100;

    #[cfg(target_arch = "wasm32")]
    fn schedule_resize_settle_check(&mut self, delay_ms: u32) {
        use wasm_bindgen::JsCast;
        use wasm_bindgen::closure::Closure;

        let proxy = self.proxy.clone();
        let window_id = self.window_id();
        let cb = Closure::once_into_js(move || {
            proxy.send_event(BlitzShellEvent::ResizeSettleCheck { window_id });
        });
        if let Some(win) = web_sys::window() {
            let _ = win.set_timeout_with_callback_and_timeout_and_arguments_0(
                cb.unchecked_ref(),
                delay_ms as i32,
            );
            self.resize_timer_scheduled = true;
        }
    }

    /// Applies the pending resize iff motion has been quiet for the debounce
    /// window; otherwise re-arms the timer for the remaining time. Called
    /// when a previously scheduled timer fires.
    #[cfg(target_arch = "wasm32")]
    pub fn apply_pending_resize_if_settled(&mut self) {
        self.resize_timer_scheduled = false;
        let Some(last) = self.last_resize_at else {
            return;
        };
        let debounce = std::time::Duration::from_millis(Self::RESIZE_DEBOUNCE_MS as u64);
        let elapsed = web_time::Instant::now().saturating_duration_since(last);
        if elapsed < debounce {
            // Motion ongoing — wait out the rest of the window before re-checking.
            let remaining_ms = (debounce - elapsed).as_millis() as u32;
            self.schedule_resize_settle_check(remaining_ms);
            return;
        }
        let Some(size) = self.pending_resize.take() else {
            return;
        };
        self.last_resize_at = None;

        let insets = self.safe_area_insets;
        let width = size.width.saturating_sub(insets.left + insets.right);
        let height = size.height.saturating_sub(insets.top + insets.bottom);
        self.with_viewport(|v| v.window_size = (width, height));
        self.request_redraw();
    }

    #[cfg(target_os = "macos")]
    pub fn handle_apple_standard_keybinding(&mut self, command: &str) {
        use blitz_traits::SmolStr;
        let event = UiEvent::AppleStandardKeybinding(SmolStr::new(command));
        self.doc.handle_ui_event(event);
    }

    pub fn handle_winit_event(&mut self, event: WindowEvent) {
        frame_span!("blitz.event");
        // Update accessibility focus and window size state in response to a Winit WindowEvent
        #[cfg(feature = "accessibility")]
        self.accessibility
            .process_window_event(&*self.window, &event);

        // FTS: an event may change what the page shows without the DOM
        // changing (a selection, a scroll, a focus ring): paint the page.
        // Moving the pointer with no button held only restyles (hover),
        // which `resolve` sees; dragging over a layer (a face's knob) only
        // changes the layer.
        match &event {
            WindowEvent::RedrawRequested
            | WindowEvent::Moved(_)
            | WindowEvent::ActivationTokenDone { .. } => {}
            // FTS: a wheel changes the page only through what it causes: a
            // scroll (`take_scrolled`, painted then), or the document
            // changing (a mutation, painted then). A wheel that only moves a
            // layer's picture (a canvas scrolled by its own view) repaints
            // that layer alone.
            WindowEvent::MouseWheel { .. } => {}
            WindowEvent::PointerMoved { .. } => {
                if self.buttons != MouseEventButtons::None {
                    #[cfg(feature = "custom-widget")]
                    let over_layer = {
                        let inner = self.doc.inner();
                        inner
                            .hovered_node_id()
                            .is_some_and(|id| inner.composite.placed.borrow().contains_key(&id))
                    };
                    #[cfg(not(feature = "custom-widget"))]
                    let over_layer = false;
                    self.paint_page |= !over_layer;
                }
            }
            _ => self.paint_page = true,
        }

        match event {
            WindowEvent::Destroyed => {}
            WindowEvent::ActivationTokenDone { .. } => {},
            WindowEvent::CloseRequested => {
                // Currently handled at the level above in application.rs
            }
            WindowEvent::RedrawRequested => {
                self.redraw();
            }
            WindowEvent::Moved(_) => {}
            WindowEvent::Occluded(is_occluded) => {
                self.is_visible = !is_occluded;
                if self.is_visible {
                    self.request_redraw();
                }
            },
            WindowEvent::SurfaceResized(physical_size) => {
                self.safe_area_insets = get_safe_area_insets(&*self.window);
                // Half a second of frames to catch the insets UIKit sets
                // after the resize (see `inset_checks`).
                self.inset_checks = 30;
                // On WASM, defer the apply: wgpu's surface.configure clears the canvas,
                // so running it every frame flickers during a drag. The browser stretches
                // the stale backing store until the debounce timer settles.
                #[cfg(target_arch = "wasm32")]
                {
                    self.pending_resize = Some(physical_size);
                    self.last_resize_at = Some(web_time::Instant::now());
                    if !self.resize_timer_scheduled {
                        self.schedule_resize_settle_check(Self::RESIZE_DEBOUNCE_MS);
                    }
                }
                #[cfg(not(target_arch = "wasm32"))]
                {
                    let insets = self.safe_area_insets;
                    let width = physical_size.width - insets.left - insets.right;
                    let height = physical_size.height - insets.top - insets.bottom;
                    self.with_viewport(|v| v.window_size = (width, height));
                    self.request_redraw();
                }
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                self.with_viewport(|v| v.set_hidpi_scale(scale_factor as f32));
                self.request_redraw();
            }
            WindowEvent::ThemeChanged(theme) => {
                let color_scheme = theme_to_color_scheme(self.theme_override.unwrap_or(theme));
                let mut inner = self.doc.inner_mut();
                inner.viewport_mut().color_scheme = color_scheme;
            }
            WindowEvent::Ime(ime_event) => {
                self.doc.handle_ui_event(UiEvent::Ime(winit_ime_to_blitz(ime_event)));
                self.request_redraw();
            },
            WindowEvent::ModifiersChanged(new_state) => {
                // Store new keyboard modifier (ctrl, shift, etc) state for later use
                let changed = new_state.state() != self.keyboard_modifiers.state();
                self.keyboard_modifiers = new_state;
                // FTS: the pointer "moves" where it is, with the keys held now:
                // what follows the keys under it (a tool, its cursor) changes
                // the moment Ctrl goes down, as in any desktop app, whatever
                // has the keyboard's focus.
                if changed && self.pointer_in {
                    let event = BlitzPointerEvent {
                        id: BlitzPointerId::Mouse,
                        is_primary: true,
                        coords: self.pointer_coords(self.pointer_pos),
                        button: Default::default(),
                        buttons: self.buttons,
                        mods: winit_modifiers_to_kbt_modifiers(self.keyboard_modifiers.state()),
                        details: PointerDetails::default(),
                        element: Default::default(),
                        active_pointers: Arc::clone(&self.active_events),
                    };
                    self.doc.handle_ui_event(UiEvent::PointerMove(event));
                    self.request_redraw();
                }
            }
            WindowEvent::KeyboardInput { event, .. } => {
                if let PhysicalKey::Code(key_code) = event.physical_key && event.state.is_pressed() {
                        let ctrl = self.keyboard_modifiers.state().control_key();
                        let meta = self.keyboard_modifiers.state().meta_key();
                        let alt = self.keyboard_modifiers.state().alt_key();

                        // Ctrl/Super keyboard shortcuts
                        if ctrl | meta {
                            match key_code {
                                KeyCode::Equal => {
                                    self.doc.inner_mut().viewport_mut().zoom_by(0.1);
                                },
                                KeyCode::Minus => {
                                    self.doc.inner_mut().viewport_mut().zoom_by(-0.1);
                                },
                                KeyCode::Digit0 => {
                                    self.doc.inner_mut().viewport_mut().set_zoom(1.0);
                                }
                                _ => {}
                            };
                        }

                        // Alt keyboard shortcuts
                        if alt {
                            match key_code {
                                KeyCode::KeyD => {
                                    let mut inner = self.doc.inner_mut();
                                    inner.devtools_mut().toggle_show_layout();
                                    drop(inner);
                                    self.request_redraw();
                                }
                                KeyCode::KeyH => {
                                    let mut inner = self.doc.inner_mut();
                                    inner.devtools_mut().toggle_highlight_hover();
                                    drop(inner);
                                    self.request_redraw();
                                }
                                KeyCode::KeyT => self.doc.inner_mut().print_taffy_tree(),
                                _ => {}
                            };
                        }

                }

                // Unmodified keypresses
                let key_event_data = winit_key_event_to_blitz(&event, self.keyboard_modifiers.state());
                let event = if event.state.is_pressed() {
                    UiEvent::KeyDown(key_event_data)
                } else {
                    UiEvent::KeyUp(key_event_data)
                };

                self.doc.handle_ui_event(event);
            }
            WindowEvent::PointerEntered { /*device_id*/.. } => {}
            WindowEvent::PointerLeft { position, primary, kind, .. } => {
                if matches!(kind, winit::event::PointerKind::Mouse) {
                    self.pointer_in = false;
                }
                let id = pointer_kind_to_blitz(&kind);

                // A `PointerLeft` for a non-mouse pointer that is still pressed
                // (i.e. we never saw a `PointerButton` with `Released` for it)
                // means the system cancelled tracking of this touch/pen. Emit a
                // pointercancel in that case. A mouse simply leaving the window,
                // or a touch that was already released, is not a cancellation.
                // Remove from the active list first so the cancelled pointer is
                // excluded from this event's `touches`. `remove_active_pointer`
                // reports whether the pointer was actually active.
                if id != BlitzPointerId::Mouse && self.remove_active_pointer(id) {
                    let position = position.unwrap_or(self.pointer_pos);
                    self.pointer_pos = position;

                    // The pointer is no longer pressed.
                    self.buttons ^= MouseEventButton::Main.into();

                    let event = BlitzPointerEvent {
                        id,
                        is_primary: primary,
                        coords: self.pointer_coords(position),
                        button: MouseEventButton::Main,
                        buttons: self.buttons,
                        mods: winit_modifiers_to_kbt_modifiers(self.keyboard_modifiers.state()),
                        details: PointerDetails::default(),
                        element: Default::default(),
                        active_pointers: Arc::clone(&self.active_events),
                    };

                    self.doc.handle_ui_event(UiEvent::PointerCancel(event));
                }

                // The pointer left the window: end hover
                let position = position.unwrap_or(self.pointer_pos);
                let event = BlitzPointerEvent {
                    id,
                    is_primary: primary,
                    coords: self.pointer_coords(position),
                    button: Default::default(),
                    buttons: self.buttons,
                    mods: winit_modifiers_to_kbt_modifiers(self.keyboard_modifiers.state()),
                    details: PointerDetails::default(),
                    element: Default::default(),
                    active_pointers: Arc::clone(&self.active_events),
                };

                self.doc.handle_ui_event(UiEvent::PointerLeave(event));
                self.request_redraw();
            }
            WindowEvent::PointerMoved { position, source, primary, .. } => {
                // FTS: locked, the cursor stays where it was pressed (put back
                // after each move) and the page hears how far it would have
                // gone: a drag never stops at the screen's edge.
                let position = match self.pointer_lock {
                    Some((anchor, at)) if matches!(source, winit::event::PointerSource::Mouse) => {
                        let (dx, dy) = (position.x - anchor.x, position.y - anchor.y);
                        if dx.abs() < 0.5 && dy.abs() < 0.5 {
                            // The put-back's own move.
                            return;
                        }
                        let at = PhysicalPosition::new(at.x + dx, at.y + dy);
                        self.pointer_lock = Some((anchor, at));
                        let _ = self.window.set_cursor_position(anchor.into());
                        self.window.set_cursor_visible(false);
                        at
                    }
                    _ => position,
                };
                self.pointer_pos = position;
                self.pointer_in = true;
                let id = pointer_source_to_blitz(&source);
                let event = BlitzPointerEvent {
                    id,
                    is_primary: primary,
                    coords: self.pointer_coords(position),
                    button: Default::default(),
                    buttons: self.buttons,
                    mods: winit_modifiers_to_kbt_modifiers(self.keyboard_modifiers.state()),
                    details: pointer_source_to_blitz_details(&source),
                    element: Default::default(),
                    active_pointers: Arc::clone(&self.active_events),
                };
                // Keep multi-touch positions current (no-op for non-active pointers).
                if id != BlitzPointerId::Mouse {
                    self.update_active_pointer(&event);
                }
                self.doc.handle_ui_event(UiEvent::PointerMove(event));
            }
            WindowEvent::PointerButton { button, state, primary, position, .. } => {
                let id = button_source_to_blitz(&button);
                // FTS: a locked drag lets go where it had got to.
                let position = match self.pointer_lock {
                    Some((_, at)) if state == ElementState::Released => at,
                    _ => position,
                };
                let coords = self.pointer_coords(position);
                self.pointer_pos = position;
                let button = match &button {
                    ButtonSource::Mouse(mouse_button) => match mouse_button {
                        MouseButton::Left => MouseEventButton::Main,
                        MouseButton::Right => MouseEventButton::Secondary,
                        MouseButton::Middle => MouseEventButton::Auxiliary,
                        // TODO: handle other button types
                        _ => MouseEventButton::Auxiliary,
                    }
                    _ => MouseEventButton::Main,
                };

                match state {
                    ElementState::Pressed => self.buttons |= button.into(),
                    ElementState::Released => self.buttons ^= button.into(),
                }

                let pointer_event = BlitzPointerEvent {
                    id,
                    is_primary: primary,
                    coords,
                    button,
                    buttons: self.buttons,
                    mods: winit_modifiers_to_kbt_modifiers(self.keyboard_modifiers.state()),

                    // TODO: details for pointer up/down events
                    details: PointerDetails::default(),
                    element: Default::default(),
                    active_pointers: Arc::clone(&self.active_events),
                };

                // Maintain the list of active (pressed) non-mouse pointers. A
                // press adds the pointer *before* dispatch (so touchstart's
                // `touches` includes it). A release is handled after the
                // synthetic move below so the move still sees it, but before the
                // pointerup so touchend's `touches` excludes it.
                if id != BlitzPointerId::Mouse && state == ElementState::Pressed {
                    self.set_active_pointer(&pointer_event);
                }

                // Touch input doesn't emit a `PointerMoved` before the button
                // event the way a mouse does, so synthesise a move to update the
                // hover/hit position to the touch location.
                //
                // On a press, the move is the finger arriving, not dragging:
                // it carries no held button. With the button already held,
                // the document measured it from the *previous* press's
                // position, took any tap somewhere new for a pan, and sent
                // no click on release — every other tap was lost.
                if id != BlitzPointerId::Mouse {
                    let buttons = match state {
                        ElementState::Pressed => self.buttons ^ button.into(),
                        ElementState::Released => self.buttons,
                    };
                    let event = BlitzPointerEvent {
                        id,
                        is_primary: primary,
                        coords,
                        button: Default::default(),
                        buttons,
                        mods: winit_modifiers_to_kbt_modifiers(self.keyboard_modifiers.state()),
                        details: PointerDetails::default(),
                        element: Default::default(),
                        active_pointers: Arc::clone(&self.active_events),
                    };
                    self.doc.handle_ui_event(UiEvent::PointerMove(event));
                }

                if id != BlitzPointerId::Mouse && state == ElementState::Released {
                    self.remove_active_pointer(id);
                }

                let event = pointer_event;

                let pressed = state == ElementState::Pressed;
                let event = match state {
                    ElementState::Pressed => UiEvent::PointerDown(event),
                    ElementState::Released => UiEvent::PointerUp(event),
                };

                self.doc.handle_ui_event(event);
                // FTS: a press that asked for the pointer locked hides the
                // cursor and keeps it where it was pressed; letting go shows
                // it there again.
                if id == BlitzPointerId::Mouse {
                    if pressed && self.pointer_lock.is_none() && self.doc.inner().pointer_lock_wanted() {
                        self.pointer_lock = Some((position, position));
                        self.window.set_cursor_visible(false);
                    } else if !pressed && let Some((anchor, _)) = self.pointer_lock.take() {
                        self.pointer_pos = anchor;
                        let _ = self.window.set_cursor_position(anchor.into());
                        self.window.set_cursor_visible(true);
                    }
                }
                self.request_redraw();
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let blitz_delta = match delta {
                    winit::event::MouseScrollDelta::LineDelta(x, y) => BlitzWheelDelta::Lines(x as f64, y as f64),
                    winit::event::MouseScrollDelta::PixelDelta(pos) => BlitzWheelDelta::Pixels(pos.x, pos.y),
                    _ =>  {
                        #[cfg(feature = "tracing")]
                        tracing::error!("unsupported MouseScrollDelta variant: {delta:?}");
                        BlitzWheelDelta::Pixels(0., 0.)
                    }
                };

                let event = BlitzWheelEvent {
                    delta: blitz_delta,
                    coords: self.pointer_coords(self.pointer_pos),
                    buttons: self.buttons,
                    mods: winit_modifiers_to_kbt_modifiers(self.keyboard_modifiers.state()),
                    element: Default::default()
                };

                self.doc.handle_ui_event(UiEvent::Wheel(event));
            }
            WindowEvent::Focused(_) => {}
            WindowEvent::TouchpadPressure { .. } => {}
            // FTS: a trackpad's pinch, handed on as a browser does: a wheel
            // turn with Ctrl held, up to zoom in (Chrome and Safari on
            // macOS), so a page's Ctrl+wheel zoom answers it as it does in
            // a browser. `delta` is the magnification's change since the
            // last (positive: fingers apart). In winit's sense, as the
            // wheel's pixels above are: content moved down is a turn up.
            WindowEvent::PinchGesture { delta, .. } => {
                let mut mods = winit_modifiers_to_kbt_modifiers(self.keyboard_modifiers.state());
                mods.insert(keyboard_types::Modifiers::CONTROL);
                let event = BlitzWheelEvent {
                    delta: BlitzWheelDelta::Pixels(0.0, delta * PINCH_PX),
                    coords: self.pointer_coords(self.pointer_pos),
                    buttons: self.buttons,
                    mods,
                    element: Default::default(),
                };
                self.doc.handle_ui_event(UiEvent::Wheel(event));
            }
            WindowEvent::PanGesture { .. } => {},
            WindowEvent::DoubleTapGesture { .. } => {},
            WindowEvent::RotationGesture { .. } => {},
            WindowEvent::DragEntered { .. } => {},
            WindowEvent::DragDropped { .. } => {},
            WindowEvent::DragLeft { .. } => {},
            _ => {}
        }
    }
}

/// FTS: how often one frame lays out again for what `resize` listeners changed.
const RESIZE_ROUNDS: usize = 4;

/// FTS: the wheel pixels a pinch's magnification of 1 (twice as big) turns.
const PINCH_PX: f64 = 150.0;

/// FTS (iOS): the least idle after a frame before the next — the run loop's
/// turn for touches. A clock's frames (faces, meters) leave more; a document
/// animation at the screen's rate (120 Hz: 8.3 ms a frame) cannot afford it.
#[cfg_attr(not(target_os = "ios"), allow(dead_code))]
const IDLE_CLOCK: Duration = Duration::from_millis(8);
const IDLE_DISPLAY: Duration = Duration::from_millis(2);
/// FTS (iOS): the least idle after a page-update frame: a document
/// animation's, so a frame costing up to ~5.5 ms (idle = half of it) keeps
/// pace with a 120 Hz screen. See `request_paced_redraw`.
const IDLE_PAGE: Duration = IDLE_DISPLAY;

/// FTS: when the window last drew, and the one deferred redraw queued for
/// a document update that came too soon after it.
struct Pacing {
    min_frame: Option<Duration>,
    /// FTS: the screen's own frame (120 Hz on ProMotion, else 60): what a
    /// document animation — a scroll coasting, a transition — is drawn at.
    /// `min_frame` paces the clocks (meters, faces) that would otherwise
    /// each repaint the window at every vsync. Read only on iOS.
    #[cfg_attr(not(target_os = "ios"), allow(dead_code))]
    display_frame: Duration,
    last_frame: Instant,
    /// How long the last frame took to draw, start to end.
    last_cost: Duration,
    pending: Arc<std::sync::atomic::AtomicBool>,
    timer: Option<std::sync::mpsc::Sender<(Duration, usize)>>,
    /// `FTS_FPS_LOG=1`: frames and their mean and worst cost, each second.
    log: Option<FrameLog>,
}

struct FrameLog {
    since: Instant,
    frames: u32,
    /// Frames that only drew layers over the kept page.
    layers_only: u32,
    layers: usize,
    busy: Duration,
    worst: Duration,
}

impl Pacing {
    /// How long to wait before the next frame: the pace (`min` from the last
    /// frame's start), and — on iOS, where frames are drawn on the main
    /// thread inside event handling — an idle stretch after the last frame
    /// ended, half its cost and at least `idle_floor`. A frame slower than the pace
    /// otherwise drew the next straight after it, and touches (the rail, a
    /// tab) waited for the frames to stop: the screen looked frozen while a
    /// meter moved. `floor`: the least wait in any case.
    fn wait_for_next(&self, min: Duration, floor: Duration, idle_floor: Duration) -> Duration {
        wait_after(
            self.last_frame.elapsed(),
            self.last_cost,
            min,
            floor,
            cfg!(target_os = "ios").then_some(idle_floor),
        )
    }

    fn from_env(display_hz: Option<u32>) -> Self {
        // FTS: unpaced unless `FTS_MAX_FPS` says (0 = unpaced): a document
        // update asks the window for a frame, and the window draws it at the
        // display's next refresh. A 30 fps default held every window to 30
        // however cheap its frames were. iOS keeps a pace: its frames are
        // drawn on the main thread inside event handling (see
        // `wait_for_next`).
        // iOS paces to the screen's own rate (120 on ProMotion, read from
        // the monitor's video mode, i.e. `maximumFramesPerSecond`): its old
        // 30 held a drag to 30 fps on a 120 Hz phone, and apps set
        // `FTS_MAX_FPS=120` to undo it. An explicit `FTS_MAX_FPS` still wins.
        let display_hz = display_rate(display_hz);
        let fps = max_fps(
            std::env::var("FTS_MAX_FPS").ok().as_deref(),
            display_hz,
            cfg!(target_os = "ios"),
        );
        // No threads to pace with in a browser; it paces itself.
        let fps = if cfg!(target_arch = "wasm32") { 0 } else { fps };
        Self {
            min_frame: (fps > 0).then(|| Duration::from_secs_f64(1.0 / f64::from(fps))),
            display_frame: Duration::from_secs_f64(1.0 / f64::from(display_hz)),
            last_frame: Instant::now(),
            last_cost: Duration::ZERO,
            pending: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            timer: None,
            // Always kept (it feeds `frame_stats`); printed with FTS_FPS_LOG.
            log: Some(FrameLog {
                since: Instant::now(),
                frames: 0,
                layers_only: 0,
                layers: 0,
                busy: Duration::ZERO,
                worst: Duration::ZERO,
            }),
        }
    }

    fn log_frame(&mut self, took: Duration, layers_only: bool, layers: usize) {
        let Some(log) = self.log.as_mut() else { return };
        log.frames += 1;
        log.layers_only += u32::from(layers_only);
        log.layers = layers;
        log.busy += took;
        log.worst = log.worst.max(took);
        if log.since.elapsed() < Duration::from_secs(1) {
            return;
        }
        let mean_us = log.busy.as_micros() as u64 / u64::from(log.frames.max(1));
        crate::frame_stats::publish(
            log.frames,
            u32::try_from(mean_us).unwrap_or(u32::MAX),
            u32::try_from(log.worst.as_micros()).unwrap_or(u32::MAX),
            u32::try_from(log.layers).unwrap_or(u32::MAX),
        );
        if std::env::var_os("FTS_FPS_LOG").is_some() {
            eprintln!(
                "fps {:>3} ({:>3} layers only, {} layers)  frame {:>5.2} ms mean  {:>5.2} ms worst",
                log.frames,
                log.layers_only,
                log.layers,
                log.busy.as_secs_f64() * 1000.0 / f64::from(log.frames.max(1)),
                log.worst.as_secs_f64() * 1000.0,
            );
        }
        *log = FrameLog {
            since: Instant::now(),
            frames: 0,
            layers_only: 0,
            layers: 0,
            busy: Duration::ZERO,
            worst: Duration::ZERO,
        };
    }
}

/// FTS: the screen's refresh rate in Hz, 60 when it's unknown or implausible.
fn display_rate(reported_hz: Option<u32>) -> u32 {
    reported_hz.filter(|hz| *hz >= 30).unwrap_or(60)
}

/// FTS: the pace for document updates (0 = unpaced): `FTS_MAX_FPS` when it
/// parses; else the screen's rate on iOS, unpaced elsewhere.
fn max_fps(env: Option<&str>, display_hz: u32, ios: bool) -> u32 {
    env.and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(if ios { display_hz } else { 0 })
}

/// FTS: the wait before the next frame, `since` the last one started and
/// `cost` what it took: the pace (`min` from its start), with `idle` (iOS
/// only) an idle stretch after it ended of half its cost and at least `idle`,
/// and never under `floor`.
fn wait_after(
    since: Duration,
    cost: Duration,
    min: Duration,
    floor: Duration,
    idle: Option<Duration>,
) -> Duration {
    let mut wait = min.saturating_sub(since);
    if let Some(idle_floor) = idle {
        let idle = (cost / 2).max(idle_floor);
        let since_end = since.saturating_sub(cost);
        wait = wait.max(idle.saturating_sub(since_end));
    }
    wait.max(floor)
}

#[cfg(test)]
mod pacing_tests {
    use super::*;

    const HZ120: Duration = Duration::from_nanos(8_333_333);

    #[test]
    fn ios_defaults_to_the_screen_rate() {
        assert_eq!(max_fps(None, display_rate(Some(120)), true), 120);
        assert_eq!(max_fps(None, display_rate(Some(60)), true), 60);
        assert_eq!(max_fps(None, display_rate(None), true), 60);
    }

    #[test]
    fn an_explicit_override_wins() {
        assert_eq!(max_fps(Some("120"), 60, true), 120);
        assert_eq!(max_fps(Some("30"), 120, true), 30);
        assert_eq!(max_fps(Some("0"), 120, true), 0);
        assert_eq!(max_fps(Some("nonsense"), 120, true), 120);
    }

    #[test]
    fn desktop_stays_unpaced_by_default() {
        assert_eq!(max_fps(None, 144, false), 0);
        assert_eq!(max_fps(Some("60"), 144, false), 60);
    }

    /// The frame after a cheap one is due by the next 120 Hz refresh with
    /// the page idle; the old 8 ms idle pushed it past it.
    #[test]
    fn a_cheap_page_frame_keeps_120_hz() {
        let cost = Duration::from_millis(4);
        let at = |idle| HZ120 + wait_after(HZ120, cost, HZ120, Duration::ZERO, Some(idle));
        assert!(at(IDLE_PAGE) <= HZ120 + Duration::from_micros(1));
        assert!(at(IDLE_CLOCK) > HZ120 + Duration::from_millis(3));
        // Asked for right after the frame: due at the refresh, not later.
        let wait = wait_after(cost, cost, HZ120, Duration::ZERO, Some(IDLE_PAGE));
        assert!(cost + wait <= HZ120);
    }

    /// A slow frame still leaves the main thread idle for half its cost.
    #[test]
    fn a_slow_frame_leaves_touches_a_turn() {
        let cost = Duration::from_millis(20);
        let wait = wait_after(cost, cost, HZ120, Duration::ZERO, Some(IDLE_PAGE));
        assert_eq!(wait, Duration::from_millis(10));
    }

    #[test]
    fn without_idle_only_the_pace_counts() {
        let cost = Duration::from_millis(20);
        assert_eq!(
            wait_after(cost, cost, HZ120, Duration::ZERO, None),
            Duration::ZERO
        );
    }
}
