//! FTS: a finger's script played into the window, for measuring frames
//! where nobody can touch the screen (a build machine's desktop window, the
//! simulator). `FTS_BENCH` holds the script, steps split by `;`:
//!
//! - `wait N`: N frames with nothing done
//! - `down X Y`: a finger pressed at X, Y (logical pixels)
//! - `move DX DY N`: the finger moved by DX, DY each frame, N frames
//! - `up`: the finger lifted (a pan let go flings)
//! - `tap X Y`: down and up at once
//! - `tapsel SELECTOR`: a tap in the middle of the first element it matches
//! - `downsel SELECTOR`: a finger pressed in the middle of it
//! - `mark NAME`: the frames from here are NAME's
//! - `quit`: the summary written, the process ended
//!
//! Every frame while it plays is recorded (its phase, its cost split into
//! style and layout, paint and render, the document updates before it, and
//! the time since the last one started); `FTS_BENCH_OUT` names a CSV file
//! they are written to, and the summary per phase (p50, p95, max) goes to
//! stderr. The window draws continuously while a script plays.

use std::time::{Duration, Instant};

use winit::dpi::PhysicalPosition;
use winit::event::{ButtonSource, ElementState, FingerId, PointerSource, WindowEvent};

#[derive(Debug, Clone)]
enum Step {
    Wait(u32),
    Down(f64, f64),
    Move(f64, f64, u32),
    Up,
    Tap(f64, f64),
    TapSel(String),
    DownSel(String),
    Mark(String),
    Quit,
}

fn parse(script: &str) -> Vec<Step> {
    script
        .split(';')
        .filter_map(|step| {
            let mut words = step.split_whitespace();
            let verb = words.next()?;
            let mut num = || {
                words
                    .next()
                    .and_then(|w| w.parse::<f64>().ok())
                    .unwrap_or(0.0)
            };
            Some(match verb {
                "wait" => Step::Wait(num() as u32),
                "down" => Step::Down(num(), num()),
                "move" => Step::Move(num(), num(), num() as u32),
                "up" => Step::Up,
                "tap" => Step::Tap(num(), num()),
                "tapsel" => {
                    Step::TapSel(step.trim().trim_start_matches("tapsel").trim().to_owned())
                }
                "downsel" => {
                    Step::DownSel(step.trim().trim_start_matches("downsel").trim().to_owned())
                }
                "mark" => Step::Mark(step.trim().trim_start_matches("mark").trim().to_owned()),
                "quit" => Step::Quit,
                _ => return None,
            })
        })
        .collect()
}

/// One frame's record.
#[derive(Debug, Clone)]
pub(crate) struct FrameRecord {
    pub phase: String,
    pub total: Duration,
    pub resolve: Duration,
    pub paint: Duration,
    pub render: Duration,
    pub poll: Duration,
    pub interval: Duration,
    pub page_painted: bool,
}

pub(crate) struct Bench {
    steps: Vec<Step>,
    at: usize,
    /// Frames left in the step under way (wait, move).
    left: u32,
    finger: PhysicalPosition<f64>,
    phase: String,
    pub records: Vec<FrameRecord>,
    last_start: Option<Instant>,
    /// Document updates (polls) since the last frame.
    pub poll: Duration,
    pub quit: bool,
}

impl Bench {
    pub fn from_env() -> Option<Bench> {
        let script = std::env::var("FTS_BENCH").ok()?;
        let steps = parse(&script);
        if steps.is_empty() {
            return None;
        }
        Some(Bench {
            steps,
            at: 0,
            left: 0,
            finger: PhysicalPosition::new(0.0, 0.0),
            phase: "start".to_owned(),
            records: Vec::new(),
            last_start: None,
            poll: Duration::ZERO,
            quit: false,
        })
    }

    pub fn phase(&self) -> &str {
        &self.phase
    }

    /// Since the last frame started (zero for the first).
    pub fn interval(&mut self, now: Instant) -> Duration {
        let since = self.last_start.map_or(Duration::ZERO, |last| now - last);
        self.last_start = Some(now);
        since
    }

    /// What the finger does this frame, as the window's own events.
    /// `find`: the middle of the first element a selector matches, logical px.
    pub fn step(
        &mut self,
        scale: f64,
        find: impl Fn(&str) -> Option<(f64, f64)>,
    ) -> Vec<WindowEvent> {
        let mut out = Vec::new();
        while let Some(step) = self.steps.get(self.at).cloned() {
            match step {
                Step::Wait(n) => {
                    if self.left == 0 && n > 0 {
                        self.left = n;
                    }
                    if self.left > 0 {
                        self.left -= 1;
                        if self.left == 0 {
                            self.at += 1;
                        }
                        return out;
                    }
                    self.at += 1;
                }
                Step::Down(x, y) => {
                    self.finger = PhysicalPosition::new(x * scale, y * scale);
                    out.push(button(self.finger, ElementState::Pressed));
                    self.at += 1;
                    return out;
                }
                Step::Move(dx, dy, n) => {
                    if self.left == 0 && n > 0 {
                        self.left = n;
                    }
                    if self.left > 0 {
                        self.finger.x += dx * scale;
                        self.finger.y += dy * scale;
                        out.push(moved(self.finger));
                        self.left -= 1;
                        if self.left == 0 {
                            self.at += 1;
                        }
                        return out;
                    }
                    self.at += 1;
                }
                Step::Up => {
                    out.push(button(self.finger, ElementState::Released));
                    self.at += 1;
                    return out;
                }
                Step::Tap(x, y) => {
                    self.finger = PhysicalPosition::new(x * scale, y * scale);
                    out.push(button(self.finger, ElementState::Pressed));
                    out.push(button(self.finger, ElementState::Released));
                    self.at += 1;
                    return out;
                }
                Step::TapSel(selector) | Step::DownSel(selector) => {
                    let tap = matches!(self.steps[self.at], Step::TapSel(_));
                    self.at += 1;
                    let Some((x, y)) = find(&selector) else {
                        eprintln!("bench: nothing matches {selector}");
                        continue;
                    };
                    self.finger = PhysicalPosition::new(x * scale, y * scale);
                    out.push(button(self.finger, ElementState::Pressed));
                    if tap {
                        out.push(button(self.finger, ElementState::Released));
                    }
                    return out;
                }
                Step::Mark(name) => {
                    self.phase = name;
                    self.at += 1;
                }
                Step::Quit => {
                    self.quit = true;
                    return out;
                }
            }
        }
        self.quit = true;
        out
    }

    /// The records written (`FTS_BENCH_OUT`) and summed up on stderr.
    pub fn finish(&self) {
        if let Some(path) = std::env::var_os("FTS_BENCH_OUT") {
            let mut csv = String::from(
                "phase,total_us,resolve_us,paint_us,render_us,poll_us,interval_us,page\n",
            );
            for r in &self.records {
                csv.push_str(&format!(
                    "{},{},{},{},{},{},{},{}\n",
                    r.phase,
                    r.total.as_micros(),
                    r.resolve.as_micros(),
                    r.paint.as_micros(),
                    r.render.as_micros(),
                    r.poll.as_micros(),
                    r.interval.as_micros(),
                    u8::from(r.page_painted)
                ));
            }
            let _ = std::fs::write(path, csv);
        }
        let mut phases: Vec<&str> = Vec::new();
        for r in &self.records {
            if !phases.contains(&r.phase.as_str()) {
                phases.push(&r.phase);
            }
        }
        for phase in phases {
            let of = |f: &dyn Fn(&FrameRecord) -> Duration| {
                let mut v: Vec<f64> = self
                    .records
                    .iter()
                    .filter(|r| r.phase == phase)
                    .map(|r| f(r).as_secs_f64() * 1000.0)
                    .collect();
                v.sort_by(f64::total_cmp);
                let at = |p: f64| v[((v.len() as f64 - 1.0) * p).round() as usize];
                (v.len(), at(0.5), at(0.95), at(1.0))
            };
            let (n, t50, t95, tmax) = of(&|r| r.total + r.poll);
            let (_, r50, r95, _) = of(&|r| r.resolve);
            let (_, p50, p95, _) = of(&|r| r.paint);
            let (_, g50, g95, _) = of(&|r| r.render);
            let (_, q50, q95, qmax) = of(&|r| r.poll);
            eprintln!(
                "bench {phase:>12}: {n:>4} frames  cost p50 {t50:6.2} p95 {t95:6.2} max {tmax:6.2} ms  (resolve {r50:.2}/{r95:.2}  paint {p50:.2}/{p95:.2}  render {g50:.2}/{g95:.2}  update {q50:.2}/{q95:.2}/{qmax:.2})"
            );
        }
    }
}

fn finger() -> FingerId {
    FingerId::from_raw(7)
}

fn button(position: PhysicalPosition<f64>, state: ElementState) -> WindowEvent {
    WindowEvent::PointerButton {
        device_id: None,
        state,
        position,
        primary: true,
        button: ButtonSource::Touch {
            finger_id: finger(),
            force: None,
        },
        is_macos_activation_click: false,
    }
}

fn moved(position: PhysicalPosition<f64>) -> WindowEvent {
    WindowEvent::PointerMoved {
        device_id: None,
        position,
        primary: true,
        source: PointerSource::Touch {
            finger_id: finger(),
            force: None,
        },
    }
}
