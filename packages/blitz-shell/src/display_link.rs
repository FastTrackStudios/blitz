//! FTS (iOS): the screen's own clock. A `CADisplayLink` ticks at each
//! refresh (120 Hz on ProMotion, asked for with `preferredFrameRateRange`;
//! the app's Info.plist must hold `CADisableMinimumFrameDurationOnPhone`),
//! and a window that wants a frame draws it at the tick: a scroll, a fling,
//! a page update land one frame per refresh, in step with the screen. A
//! sleeping thread's timer drifted against the refresh (frames 9 or 12 ms
//! apart on an 8.3 ms screen: a scroll stuttered however cheap its frames),
//! and every touch a refresh brought drew a frame of its own.
//!
//! The tick only says so: it marks `ticked` and sends the window a redraw
//! through the event loop, where the window draws if it wants a frame. With
//! nothing wanted for a while the link is paused, and woken by the next want.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use objc2::rc::Retained;
use objc2::runtime::NSObject;
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_foundation::{NSRunLoop, NSRunLoopCommonModes};
use objc2_quartz_core::{CADisplayLink, CAFrameRateRange};

pub(crate) struct TickerIvars {
    on_tick: Box<dyn Fn()>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements; the class has no Drop
    // concerns beyond its ivars.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "BlitzDisplayLinkTicker"]
    #[ivars = TickerIvars]
    pub(crate) struct Ticker;

    impl Ticker {
        #[unsafe(method(tick:))]
        fn tick(&self, _link: &CADisplayLink) {
            (self.ivars().on_tick)();
        }
    }
);

impl Ticker {
    fn new(mtm: MainThreadMarker, on_tick: Box<dyn Fn()>) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(TickerIvars { on_tick });
        unsafe { msg_send![super(this), init] }
    }
}

/// How many ticks with no frame wanted before the link sleeps.
const IDLE_TICKS: u32 = 30;

pub(crate) struct DisplayLink {
    link: Retained<CADisplayLink>,
    _ticker: Retained<Ticker>,
    /// Set by a tick, taken by the window's next redraw request.
    ticked: Arc<AtomicBool>,
    idle_ticks: u32,
}

impl DisplayLink {
    /// A link that calls `on_tick` (after marking the tick) each refresh;
    /// none off the main thread.
    pub fn new(on_tick: impl Fn() + 'static) -> Option<DisplayLink> {
        let mtm = MainThreadMarker::new()?;
        let ticked = Arc::new(AtomicBool::new(false));
        let mark = Arc::clone(&ticked);
        let ticker = Ticker::new(
            mtm,
            Box::new(move || {
                mark.store(true, Ordering::Release);
                on_tick();
            }),
        );
        // SAFETY: `tick:` is defined on `Ticker` above with the signature a
        // display link calls; the link retains its target.
        let link = unsafe { CADisplayLink::displayLinkWithTarget_selector(&ticker, sel!(tick:)) };
        link.setPreferredFrameRateRange(CAFrameRateRange {
            minimum: 80.0,
            maximum: 120.0,
            preferred: 120.0,
        });
        // SAFETY: the main run loop, on the main thread. Common modes, so a
        // tracking touch (UITrackingRunLoopMode) doesn't stop the ticks.
        unsafe {
            let run_loop = NSRunLoop::mainRunLoop();
            link.addToRunLoop_forMode(&run_loop, NSRunLoopCommonModes);
        }
        link.setPaused(true);
        Some(DisplayLink {
            link,
            _ticker: ticker,
            ticked,
            idle_ticks: 0,
        })
    }

    /// A frame is wanted: the link runs (if it slept).
    pub fn want(&mut self) {
        self.idle_ticks = 0;
        if self.link.isPaused() {
            self.link.setPaused(false);
        }
    }

    /// Whether a tick came since the last call.
    pub fn take_tick(&self) -> bool {
        self.ticked.swap(false, Ordering::AcqRel)
    }

    /// A tick with no frame wanted: after a while, the link sleeps.
    pub fn idle(&mut self) {
        self.idle_ticks += 1;
        if self.idle_ticks >= IDLE_TICKS {
            self.link.setPaused(true);
        }
    }
}

impl Drop for DisplayLink {
    fn drop(&mut self) {
        self.link.invalidate();
    }
}
