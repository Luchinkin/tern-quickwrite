//! The state machine: hold → record → transcribe → (clean up | draft for review) → insert.
//! Slow steps run on worker threads and report back with the request generation, so a
//! cancelled or superseded request can never insert anything.

use std::sync::atomic::Ordering::SeqCst;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_SHIFT;

use crate::hook::{Key, ESCAPE_CANCELS, REVIEW_KEYS};
use crate::omp::Omp;
use crate::prompts::{self, Destination};
use crate::shot::{self, Shot};
use crate::tern::Bridge;
use crate::ui::{Shared, View};
use crate::win::{self, Target};
use crate::Config;

pub enum Ev {
    Key(Key),
    /// Live transcript of the capture so far.
    Preview {
        capture_id: String,
        text: String,
    },
    /// The microphone could not start.
    StartFailed {
        generation: u64,
        error: String,
    },
    /// A worker moved on to its next step.
    Progress {
        generation: u64,
        label: &'static str,
    },
    /// The model started a tool (reading a file, checking memory, searching the web).
    Activity(String),
    Done {
        generation: u64,
        outcome: Outcome,
    },
    Ui(UiAction),
    OmpExited,
}

pub enum UiAction {
    Cancel,
    Edit,
    Insert(String),
    /// The review pill's laid-out height (logical px) differs from the window's.
    Resize(f32),
}

pub enum Outcome {
    Nothing,
    Insert(String),
    Review(String),
    Failed(String),
}

/// Holding the key shorter than this is a tap or the start of a chord, not a request.
const ARM_DELAY: Duration = Duration::from_millis(160);
/// Another key this soon after recording started means the user was typing a Ctrl chord.
const CHORD_GRACE: Duration = Duration::from_millis(400);
/// The microphone stays open this long after the key is released: people let go while
/// still finishing the last word, and omp stops capturing the moment it is told to.
const RELEASE_TAIL: Duration = Duration::from_millis(350);
const TOAST_FOR: Duration = Duration::from_millis(1800);
const ERROR_FOR: Duration = Duration::from_secs(5);
const TERN_CONTEXT_TIMEOUT: Duration = Duration::from_millis(1500);

#[derive(Default)]
enum St {
    #[default]
    Idle,
    Armed {
        since: Instant,
        compose: bool,
        target: Target,
    },
    /// `release_at`: the key was released; recording ends at that moment (RELEASE_TAIL).
    Recording {
        since: Instant,
        compose: bool,
        target: Target,
        shot: Option<Shot>,
        release_at: Option<Instant>,
    },
    Working {
        target: Target,
    },
    Review {
        target: Target,
        text: String,
        editing: bool,
    },
}

pub struct Controller {
    cfg: Config,
    shared: Arc<Shared>,
    omp: Option<Arc<Omp>>,
    bridge: Arc<Bridge>,
    tx: Sender<Ev>,
    st: St,
    generation: u64,
    /// The window whose monitor the overlay shows on.
    near: isize,
    hide_at: Option<Instant>,
}

impl Controller {
    pub fn new(cfg: Config, shared: Arc<Shared>, omp: Option<Arc<Omp>>, bridge: Arc<Bridge>, tx: Sender<Ev>) -> Self {
        Controller {
            cfg,
            shared,
            omp,
            bridge,
            tx,
            st: St::Idle,
            generation: 0,
            near: 0,
            hide_at: None,
        }
    }

    pub fn run(mut self, rx: Receiver<Ev>) {
        loop {
            let deadline = match &self.st {
                St::Armed { since, .. } => Some(*since + ARM_DELAY),
                St::Recording {
                    release_at: Some(at), ..
                } => Some(*at),
                _ => self.hide_at,
            };
            let ev = match deadline {
                Some(at) => match rx.recv_timeout(at.saturating_duration_since(Instant::now())) {
                    Ok(ev) => Some(ev),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => return,
                },
                None => match rx.recv() {
                    Ok(ev) => Some(ev),
                    Err(_) => return,
                },
            };
            match ev {
                Some(ev) => self.on(ev),
                None => self.tick(),
            }
        }
    }

    fn tick(&mut self) {
        let now = Instant::now();
        if let St::Armed { since, .. } = &self.st {
            if now >= *since + ARM_DELAY {
                self.begin_recording();
            }
            return;
        }
        if let St::Recording {
            release_at: Some(at), ..
        } = &self.st
        {
            if now >= *at {
                self.stop_recording();
            }
            return;
        }
        if self.hide_at.is_some_and(|at| now >= at) {
            self.hide_at = None;
            if matches!(self.st, St::Idle) {
                self.set_view(View::Hidden);
            }
        }
    }

    fn capture_id(&self) -> String {
        format!("quickwrite-{}", self.generation)
    }

    fn listening(&self, compose: bool, preview: String) -> View {
        View::Listening {
            compose,
            preview,
            model: self.omp.as_ref().and_then(|omp| omp.model_name()),
        }
    }

    fn on(&mut self, ev: Ev) {
        match ev {
            Ev::Key(key) => self.on_key(key),
            Ev::Preview { capture_id, text } => {
                if let St::Recording { compose, .. } = self.st {
                    if capture_id == self.capture_id() {
                        self.set_view(self.listening(compose, text));
                    }
                }
            }
            Ev::StartFailed { generation, error } => {
                if generation == self.generation && matches!(self.st, St::Recording { .. }) {
                    self.fail(&format!("Microphone: {error}"));
                }
            }
            Ev::Progress { generation, label } => {
                if generation == self.generation && matches!(self.st, St::Working { .. }) {
                    self.set_view(View::Working { label: label.into() });
                }
            }
            Ev::Activity(label) => {
                if matches!(self.st, St::Working { .. }) {
                    self.set_view(View::Working {
                        label: format!("{label}…"),
                    });
                }
            }
            Ev::Done { generation, outcome } => {
                if generation == self.generation {
                    self.finish(outcome);
                }
            }
            Ev::Ui(action) => self.on_ui(action),
            Ev::OmpExited => {
                crate::log("omp exited; it restarts on the next request");
                self.omp = None;
                if matches!(self.st, St::Recording { .. } | St::Working { .. }) {
                    self.fail("omp stopped");
                }
            }
        }
    }

    fn on_key(&mut self, key: Key) {
        match (key, &mut self.st) {
            (Key::TriggerDown, St::Idle | St::Review { editing: false, .. }) => {
                let target = win::foreground();
                if target.hwnd == self.shared.hwnd() {
                    return;
                }
                if matches!(self.st, St::Review { .. }) {
                    self.cancel();
                }
                self.near = target.hwnd;
                self.st = St::Armed {
                    since: Instant::now(),
                    compose: !win::key_down(VK_SHIFT),
                    target,
                };
            }
            (Key::DictateDown, St::Armed { compose, .. }) => *compose = false,
            (Key::DictateDown, St::Recording { compose, .. }) => {
                *compose = false;
                if let View::Listening { preview, .. } = self.shared.view() {
                    self.set_view(self.listening(false, preview));
                }
            }
            (Key::Other | Key::TriggerUp, St::Armed { .. }) => self.st = St::Idle,
            (
                Key::Other,
                St::Recording {
                    since,
                    release_at: None,
                    ..
                },
            ) if since.elapsed() < CHORD_GRACE => self.cancel(),
            (Key::TriggerUp, St::Recording { release_at, .. }) => *release_at = Some(Instant::now() + RELEASE_TAIL),
            // Pressed again within the tail: keep talking.
            (Key::TriggerDown, St::Recording { release_at, .. }) => *release_at = None,
            (
                Key::Enter,
                St::Review {
                    editing: false, text, ..
                },
            ) => {
                let text = text.clone();
                self.on_ui(UiAction::Insert(text));
            }
            (Key::Escape, St::Review { .. } | St::Working { .. }) => self.cancel(),
            _ => {}
        }
    }

    fn omp(&mut self) -> Option<Arc<Omp>> {
        if self.omp.is_none() {
            match Omp::spawn(&self.cfg, self.tx.clone()) {
                Ok(omp) => self.omp = Some(omp),
                Err(e) => crate::log(&format!("could not start `{} --mode rpc`: {e}", self.cfg.omp)),
            }
        }
        self.omp.clone()
    }

    fn begin_recording(&mut self) {
        let St::Armed { compose, target, .. } = std::mem::take(&mut self.st) else {
            return;
        };
        let Some(omp) = self.omp() else {
            self.fail("Could not start omp (see the Tern log)");
            return;
        };
        // Before the overlay shows, so it is not in the picture. Dictation never sends one.
        let shot = if compose { shot::capture(target.hwnd) } else { None };
        self.generation += 1;
        let (generation, capture_id, tx) = (self.generation, self.capture_id(), self.tx.clone());
        self.st = St::Recording {
            since: Instant::now(),
            compose,
            target,
            shot,
            release_at: None,
        };
        self.hide_at = None;
        self.set_view(self.listening(compose, String::new()));
        std::thread::spawn(move || {
            if let Err(error) = omp.dictation_start(&capture_id) {
                let _ = tx.send(Ev::StartFailed { generation, error });
            }
        });
    }

    fn stop_recording(&mut self) {
        let St::Recording {
            compose, target, shot, ..
        } = std::mem::take(&mut self.st)
        else {
            return;
        };
        let Some(omp) = self.omp.clone() else { return };
        self.st = St::Working { target: target.clone() };
        self.set_view(View::Working {
            label: "Transcribing…".into(),
        });

        let (generation, tx, bridge, cleanup) =
            (self.generation, self.tx.clone(), self.bridge.clone(), self.cfg.cleanup);
        std::thread::spawn(move || {
            let progress = |label| {
                let _ = tx.send(Ev::Progress { generation, label });
            };
            let outcome = process(
                &omp,
                &bridge,
                &target,
                compose.then_some(shot).flatten(),
                compose,
                cleanup,
                progress,
            );
            let _ = tx.send(Ev::Done { generation, outcome });
        });
    }

    fn finish(&mut self, outcome: Outcome) {
        let St::Working { target } = std::mem::take(&mut self.st) else {
            return;
        };
        match outcome {
            Outcome::Nothing => self.set_view(View::Hidden),
            Outcome::Insert(text) => self.insert(&target, &text),
            Outcome::Review(text) => {
                REVIEW_KEYS.store(true, SeqCst);
                self.set_view(View::Review {
                    text: text.clone(),
                    editing: false,
                });
                self.st = St::Review {
                    target,
                    text,
                    editing: false,
                };
            }
            Outcome::Failed(error) => self.fail(&error),
        }
    }

    fn on_ui(&mut self, action: UiAction) {
        match action {
            UiAction::Cancel => self.cancel(),
            UiAction::Resize(height) => {
                if matches!(self.st, St::Review { .. } | St::Recording { .. }) {
                    win::show_overlay(
                        self.shared.hwnd(),
                        self.near,
                        crate::ui::WIDTH,
                        height,
                        crate::ui::RADIUS,
                    );
                }
            }
            UiAction::Edit => {
                if let St::Review { text, editing, .. } = &mut self.st {
                    *editing = true;
                    REVIEW_KEYS.store(false, SeqCst);
                    let text = text.clone();
                    self.set_view(View::Review { text, editing: true });
                    win::set_activatable(self.shared.hwnd(), true);
                }
            }
            UiAction::Insert(text) => {
                let St::Review { target, editing, .. } = std::mem::take(&mut self.st) else {
                    return;
                };
                REVIEW_KEYS.store(false, SeqCst);
                if editing {
                    win::set_activatable(self.shared.hwnd(), false);
                }
                self.insert(&target, &text);
            }
        }
    }

    /// Drops whatever is in flight; a worker's late result no longer matches the generation.
    fn cancel(&mut self) {
        match std::mem::take(&mut self.st) {
            St::Recording { .. } => {
                if let Some(omp) = self.omp.clone() {
                    std::thread::spawn(move || drop(omp.dictation_stop()));
                }
            }
            St::Working { .. } => {
                if let Some(omp) = &self.omp {
                    omp.abort();
                }
            }
            St::Review {
                target, editing: true, ..
            } => {
                win::set_activatable(self.shared.hwnd(), false);
                self.set_view(View::Hidden);
                win::focus(target.hwnd);
            }
            _ => {}
        }
        self.generation += 1;
        REVIEW_KEYS.store(false, SeqCst);
        self.set_view(View::Hidden);
    }

    fn insert(&mut self, target: &Target, text: &str) {
        self.set_view(View::Hidden);
        let text = if target.is_terminal() {
            text.split_whitespace().collect::<Vec<_>>().join(" ")
        } else {
            text.to_owned()
        };
        if target.is_tern() && self.bridge.enabled {
            win::focus(target.hwnd);
            self.bridge.insert(&text);
            self.toast("Inserted", None);
            return;
        }
        match win::paste(target, &text) {
            Ok(()) => self.toast("Inserted", (!target.is_terminal()).then_some("Ctrl+Z to undo")),
            Err(e) => self.fail(&e),
        }
    }

    fn toast(&mut self, text: &str, sub: Option<&str>) {
        self.set_view(View::Toast {
            text: text.into(),
            sub: sub.map(Into::into),
        });
        self.hide_at = Some(Instant::now() + TOAST_FOR);
    }

    fn fail(&mut self, error: &str) {
        crate::log(error);
        self.st = St::Idle;
        REVIEW_KEYS.store(false, SeqCst);
        self.set_view(View::Error { text: error.into() });
        self.hide_at = Some(Instant::now() + ERROR_FOR);
    }

    fn set_view(&mut self, view: View) {
        let overlay = self.shared.hwnd();
        ESCAPE_CANCELS.store(matches!(view, View::Working { .. }), SeqCst);
        match view.size() {
            // The UI keeps it fitted to its content (UiAction::Resize).
            Some(_) if self.shared.view().same_shape(&view) => self.shared.set_view(view),
            Some((w, h)) => {
                win::show_overlay(overlay, self.near, w, h, crate::ui::RADIUS);
                self.shared.set_view(view);
            }
            None => {
                self.shared.set_view(view);
                win::hide_overlay(overlay);
            }
        }
    }
}

/// Worker: transcribe, then clean up (dictation) or draft (compose).
fn process(
    omp: &Omp,
    bridge: &Bridge,
    target: &Target,
    shot: Option<Shot>,
    compose: bool,
    cleanup: bool,
    progress: impl Fn(&'static str),
) -> Outcome {
    let heard = match omp.dictation_stop() {
        Ok(text) => text,
        Err(e) => return Outcome::Failed(format!("Transcription: {e}")),
    };
    if heard.is_empty() {
        return Outcome::Nothing;
    }
    if !compose {
        if !cleanup {
            return Outcome::Insert(heard);
        }
        progress("Cleaning up…");
        let dest = Destination {
            target,
            tern: None,
            project: None,
            selection: None,
            screenshot: false,
        };
        return match omp.complete(&prompts::cleanup(&heard, &dest), None) {
            Ok(text) => Outcome::Insert(text),
            Err(e) => {
                crate::log(&format!("cleanup failed, inserting the raw transcript: {e}"));
                Outcome::Insert(heard)
            }
        };
    }
    // Tern's focused pane names the project the user is working on, whatever app the
    // request came from; its selection and screen text only matter when Tern is the target.
    let tern = bridge.enabled.then(|| bridge.context(TERN_CONTEXT_TIMEOUT)).flatten();
    let project = tern
        .as_ref()
        .and_then(|c| c["cwd"].as_str())
        .filter(|cwd| !cwd.is_empty())
        .map(str::to_owned);
    // Ctrl+C would interrupt a terminal; Tern's selection comes from the plugin instead.
    let selection = (!target.is_terminal()).then(win::copy_selection).flatten();
    progress("Thinking…");
    let image = shot.and_then(|s| s.to_jpeg_base64());
    let dest = Destination {
        target,
        tern: tern.as_ref().filter(|_| target.is_tern()),
        project,
        selection: selection.as_deref(),
        screenshot: image.is_some(),
    };
    match omp.complete(&prompts::compose(&heard, &dest), image) {
        Ok(text) => Outcome::Review(text),
        Err(e) => Outcome::Failed(format!("Couldn't write it: {e}")),
    }
}
