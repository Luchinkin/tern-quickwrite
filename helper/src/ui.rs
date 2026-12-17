//! The overlay: one borderless, transparent, topmost egui window that the controller
//! shows, resizes and hides through Win32 (it never takes focus except while editing).

use std::sync::atomic::{AtomicIsize, Ordering::SeqCst};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use eframe::egui::{
    self, pos2, vec2, Align, Align2, Color32, FontData, FontDefinitions, FontFamily, FontId, Key, Label, Layout,
    Modifiers, Rect, RichText, ScrollArea, Stroke, StrokeKind, TextEdit, UiBuilder,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

use crate::controller::UiAction;
use crate::Ev;

#[derive(Clone, Default, PartialEq)]
pub enum View {
    #[default]
    Hidden,
    /// `model`: display name of the model asked, once omp reported it.
    Listening {
        compose: bool,
        preview: String,
        model: Option<String>,
    },
    Working {
        label: String,
    },
    Review {
        text: String,
        editing: bool,
    },
    Toast {
        text: String,
        sub: Option<String>,
    },
    Error {
        text: String,
    },
}

pub const WIDTH: f32 = 540.0;
const BAR_HEIGHT: f32 = 52.0;
/// Approximate characters per wrapped line of the review text at WIDTH (first frame only;
/// the UI then sizes the window to the laid-out text).
const CHARS_PER_LINE: usize = 62;
const LINE_HEIGHT: f32 = 21.0;
/// Review layout: padding around the pill's contents, gap above the button row, its height.
const PAD_X: f32 = 18.0;
const PAD_TOP: f32 = 14.0;
const PAD_BOTTOM: f32 = 12.0;
const ROW_GAP: f32 = 10.0;
const ROW_HEIGHT: f32 = 32.0;
/// Longer drafts scroll.
const MAX_BODY: f32 = 10.0 * LINE_HEIGHT;
/// Live transcript: header row (dot + hint) above the newest lines of what was heard.
const HEADER: f32 = 18.0;
const HEADER_GAP: f32 = 6.0;
const PREVIEW_LINES: usize = 3;

impl View {
    /// Both views size themselves to their content once shown, so updating one with the
    /// other must not reset the window to the first-frame guess.
    pub fn same_shape(&self, other: &View) -> bool {
        matches!(
            (self, other),
            (View::Listening { .. }, View::Listening { .. }) | (View::Review { .. }, View::Review { .. })
        )
    }

    /// Logical window size, `None` when hidden.
    pub fn size(&self) -> Option<(f32, f32)> {
        Some(match self {
            View::Hidden => return None,
            View::Listening { .. } | View::Working { .. } | View::Error { .. } => (WIDTH, BAR_HEIGHT),
            View::Toast { .. } => (290.0, 44.0),
            View::Review { text, editing } => {
                let lines: usize = text
                    .lines()
                    .map(|l| l.chars().count().div_ceil(CHARS_PER_LINE).max(1))
                    .sum();
                let mut body = (lines as f32 * LINE_HEIGHT).min(MAX_BODY);
                if *editing {
                    body = body.max(3.0 * LINE_HEIGHT);
                }
                (WIDTH, review_height(body))
            }
        })
    }
}

fn review_height(body: f32) -> f32 {
    PAD_TOP + body + ROW_GAP + ROW_HEIGHT + PAD_BOTTOM
}

#[derive(Default)]
pub struct Shared {
    view: Mutex<View>,
    hwnd: AtomicIsize,
    ctx: OnceLock<egui::Context>,
}

impl Shared {
    pub fn hwnd(&self) -> isize {
        self.hwnd.load(SeqCst)
    }

    pub fn view(&self) -> View {
        self.view.lock().unwrap().clone()
    }

    pub fn set_view(&self, view: View) {
        *self.view.lock().unwrap() = view;
        if let Some(ctx) = self.ctx.get() {
            ctx.request_repaint();
        }
    }
}

const BG: Color32 = Color32::from_rgb(28, 28, 31);
const BORDER: Color32 = Color32::from_rgb(58, 58, 64);
const FG: Color32 = Color32::from_rgb(236, 236, 241);
const MUTED: Color32 = Color32::from_rgb(150, 150, 160);
const RED: Color32 = Color32::from_rgb(239, 68, 68);
const GREEN: Color32 = Color32::from_rgb(74, 222, 128);
const AMBER: Color32 = Color32::from_rgb(251, 191, 36);
/// Corner radius, also the radius of the window region the controller clips the overlay to.
pub const RADIUS: f32 = 18.0;
const TEXT_SIZE: f32 = 15.5;

pub fn run(shared: Arc<Shared>, tx: Sender<Ev>) -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Quick write")
            // Opaque and clipped to a rounded window region: Windows 10 composites per-pixel
            // alpha from GL windows wrongly (grey fill, ghost rectangle around the corners).
            .with_decorations(false)
            .with_always_on_top()
            .with_taskbar(false)
            .with_resizable(false)
            .with_active(false)
            // Off-screen until the controller places it; init_overlay hides it on creation.
            .with_position([-32000.0, -32000.0])
            .with_inner_size([WIDTH, BAR_HEIGHT]),
        ..Default::default()
    };
    eframe::run_native(
        "tern-quickwrite",
        options,
        Box::new(move |cc| Ok(Box::new(App::new(cc, shared, tx)))),
    )
}

struct App {
    shared: Arc<Shared>,
    tx: Sender<Ev>,
    edit: String,
    was_editing: bool,
    focus_editor: bool,
    /// Height last asked of the controller, and the window height it was asked at.
    requested: Option<(f32, f32)>,
    /// Kind of the view drawn last frame; a new kind forgets `requested`.
    kind: Option<std::mem::Discriminant<View>>,
    /// The last visible view, still drawn while the overlay fades out after a hide.
    last: View,
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>, shared: Arc<Shared>, tx: Sender<Ev>) -> App {
        if let Ok(handle) = cc.window_handle() {
            if let RawWindowHandle::Win32(win32) = handle.as_raw() {
                let hwnd = win32.hwnd.get();
                crate::win::init_overlay(hwnd);
                shared.hwnd.store(hwnd, SeqCst);
            }
        }
        install_fonts(&cc.egui_ctx);
        cc.egui_ctx.set_visuals(egui::Visuals::dark());
        let _ = shared.ctx.set(cc.egui_ctx.clone());
        App {
            shared,
            tx,
            edit: String::new(),
            was_editing: false,
            focus_editor: false,
            requested: None,
            kind: None,
            last: View::Hidden,
        }
    }

    fn send(&self, action: UiAction) {
        let _ = self.tx.send(Ev::Ui(action));
    }

    /// Asks the controller once for a window `wanted` points tall when it is `current` tall.
    fn fit(&mut self, wanted: f32, current: f32) {
        let (wanted, current) = (wanted.round(), current.round());
        if self.requested.is_some_and(|(_, at)| at != current) {
            self.requested = None;
        }
        if wanted != current && self.requested.is_none() {
            self.requested = Some((wanted, current));
            self.send(UiAction::Resize(wanted));
        }
    }

    /// `rect` is the whole pill. Without a transcript yet: one bar. Then a header row and
    /// the newest PREVIEW_LINES lines of the transcript, so the latest words stay in view.
    fn listening(
        &mut self,
        ui: &mut egui::Ui,
        rect: Rect,
        compose: bool,
        preview: &str,
        model: Option<&str>,
        live: bool,
    ) {
        let t = ui.input(|i| i.time) as f32;
        let dot = RED.gamma_multiply(0.55 + 0.45 * (0.5 + 0.5 * (t * 5.0).sin()));
        let hint = if compose {
            format!("Ask {} · release to write", model.unwrap_or("AI"))
        } else {
            "Dictation · release to insert".to_owned()
        };
        let (x0, x1) = (rect.min.x + PAD_X, rect.max.x - PAD_X);
        let painter = ui.painter().clone();
        if preview.is_empty() {
            let y = rect.center().y;
            let placeholder = if compose {
                "Listening… say what to write"
            } else {
                "Listening…"
            };
            painter.circle_filled(pos2(x0 + 5.0, y), 5.0, dot);
            painter.text(
                pos2(x0 + 18.0, y),
                Align2::LEFT_CENTER,
                placeholder,
                FontId::proportional(TEXT_SIZE),
                MUTED,
            );
            painter.text(
                pos2(x1, y),
                Align2::RIGHT_CENTER,
                &hint,
                FontId::proportional(12.5),
                MUTED,
            );
            self.fit(BAR_HEIGHT, rect.height());
        } else {
            let y = rect.min.y + PAD_TOP + HEADER / 2.0;
            painter.circle_filled(pos2(x0 + 5.0, y), 5.0, dot);
            painter.text(
                pos2(x0 + 18.0, y),
                Align2::LEFT_CENTER,
                &hint,
                FontId::proportional(12.5),
                MUTED,
            );
            let galley = painter.layout(preview.to_owned(), FontId::proportional(TEXT_SIZE), FG, x1 - x0);
            let rows = galley.rows.len().max(1);
            let row_height = galley.size().y / rows as f32;
            let body_height = row_height * rows.min(PREVIEW_LINES) as f32;
            let body = Rect::from_min_max(
                pos2(x0, rect.max.y - PAD_BOTTOM - body_height),
                pos2(x1, rect.max.y - PAD_BOTTOM),
            );
            // Bottom-anchored and clipped: older lines scroll off the top.
            let top = body.max.y - galley.size().y;
            painter.with_clip_rect(body).galley(pos2(x0, top), galley, FG);
            self.fit(PAD_TOP + HEADER + HEADER_GAP + body_height + PAD_BOTTOM, rect.height());
        }
        // The pulsing dot; a fading-out copy needs no more frames.
        if live {
            ui.ctx().request_repaint_after(Duration::from_millis(33));
        }
    }

    fn contents(&mut self, ui: &mut egui::Ui, view: &View) {
        match view {
            View::Hidden => {}
            View::Working { label } => {
                ui.horizontal_centered(|ui| {
                    ui.add(egui::Spinner::new().size(15.0).color(MUTED));
                    ui.add_space(4.0);
                    let hint = "Esc to cancel";
                    let hint_width = ui
                        .painter()
                        .layout_no_wrap(hint.into(), FontId::proportional(12.5), MUTED)
                        .size()
                        .x;
                    let width = (ui.available_width() - hint_width - 16.0).max(40.0);
                    ui.allocate_ui_with_layout(
                        vec2(width, ui.available_height()),
                        Layout::left_to_right(Align::Center),
                        |ui| ui.add(Label::new(RichText::new(label).size(TEXT_SIZE).color(FG)).truncate()),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(RichText::new(hint).size(12.5).color(MUTED));
                    });
                });
            }
            View::Toast { text, sub } => {
                ui.horizontal_centered(|ui| {
                    ui.label(RichText::new("✓").size(TEXT_SIZE).color(GREEN));
                    ui.label(RichText::new(text).size(TEXT_SIZE).color(FG));
                    if let Some(sub) = sub {
                        ui.add_space(6.0);
                        ui.label(RichText::new(sub).size(12.5).color(MUTED));
                    }
                });
            }
            View::Error { text } => {
                ui.horizontal_centered(|ui| {
                    ui.label(RichText::new("⚠").size(TEXT_SIZE).color(AMBER));
                    ui.add(Label::new(RichText::new(text).size(14.0).color(FG)).truncate());
                });
            }
            View::Listening { .. } | View::Review { .. } => unreachable!("laid out by App::ui"),
        }
    }

    /// `rect` is the whole pill.
    fn review(&mut self, ui: &mut egui::Ui, rect: Rect, text: &str, editing: bool) {
        if editing && !self.was_editing {
            self.edit = text.to_owned();
            self.focus_editor = true;
        }
        let mut submit = false;
        let mut cancel = false;
        if editing {
            submit = ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter));
            cancel = ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape));
        }

        // Size the window to the laid-out text (the controller's first guess counts characters).
        let width = rect.width() - 2.0 * PAD_X;
        let shown = if editing { self.edit.as_str() } else { text };
        let laid_out = ui
            .painter()
            .layout(shown.to_owned(), FontId::proportional(TEXT_SIZE), FG, width)
            .size()
            .y;
        let mut body = laid_out.clamp(LINE_HEIGHT, MAX_BODY);
        if editing {
            body = body.max(3.0 * LINE_HEIGHT);
        }
        self.fit(review_height(body), rect.height());

        let body_rect = Rect::from_min_max(
            pos2(rect.min.x + PAD_X, rect.min.y + PAD_TOP),
            pos2(rect.max.x - PAD_X, rect.max.y - PAD_BOTTOM - ROW_HEIGHT - ROW_GAP),
        );
        let row_rect = Rect::from_min_max(
            pos2(rect.min.x + PAD_X - 6.0, rect.max.y - PAD_BOTTOM - ROW_HEIGHT),
            pos2(rect.max.x - PAD_X + 4.0, rect.max.y - PAD_BOTTOM),
        );
        let mut body_ui = ui.new_child(UiBuilder::new().max_rect(body_rect));
        ScrollArea::vertical()
            .max_height(body_rect.height())
            .auto_shrink([false, true])
            .show(&mut body_ui, |ui| {
                if editing {
                    let response = ui.add(
                        TextEdit::multiline(&mut self.edit)
                            .desired_width(f32::INFINITY)
                            .desired_rows(3)
                            .frame(egui::Frame::NONE)
                            .font(FontId::proportional(TEXT_SIZE))
                            .text_color(FG),
                    );
                    if self.focus_editor {
                        response.request_focus();
                        self.focus_editor = false;
                    }
                } else {
                    ui.add(Label::new(RichText::new(text).size(TEXT_SIZE).color(FG)).wrap());
                }
            });
        let mut row = ui.new_child(
            UiBuilder::new()
                .max_rect(row_rect)
                .layout(Layout::left_to_right(Align::Center)),
        );
        if icon_button(&mut row, "✕", "Discard (Esc)").clicked() {
            cancel = true;
        }
        row.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let insert = egui::Button::new(
                RichText::new("Insert")
                    .size(14.5)
                    .strong()
                    .color(Color32::from_rgb(18, 18, 20)),
            )
            .fill(Color32::from_rgb(240, 240, 243))
            .corner_radius(15.0)
            .min_size(vec2(80.0, ROW_HEIGHT - 2.0));
            if ui.add(insert).on_hover_text("Insert (Enter)").clicked() {
                submit = true;
            }
            ui.add_space(2.0);
            if !editing && icon_button(ui, "✎", "Edit").clicked() {
                self.send(UiAction::Edit);
            }
        });
        if submit {
            self.send(UiAction::Insert(if editing {
                self.edit.clone()
            } else {
                text.to_owned()
            }));
        } else if cancel {
            self.send(UiAction::Cancel);
        }
    }
}

impl eframe::App for App {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        BG.to_normalized_gamma_f32()
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let current = self.shared.view();
        let live = current != View::Hidden;
        let view = if live {
            self.last = current.clone();
            current
        } else {
            self.last.clone()
        };
        let kind = std::mem::discriminant(&view);
        if self.kind != Some(kind) {
            self.kind = Some(kind);
            self.requested = None;
        }
        if view != View::Hidden {
            let rect = ui.max_rect();
            ui.painter().rect_filled(rect, RADIUS, BG);
            // Inset so the window region's unsmoothed edge never cuts through the outline.
            let outline = rect.shrink(1.5);
            ui.painter()
                .rect_stroke(outline, RADIUS - 1.5, Stroke::new(1.0, BORDER), StrokeKind::Inside);
            match &view {
                View::Review { text, editing } => self.review(ui, rect, text, *editing),
                View::Listening {
                    compose,
                    preview,
                    model,
                } => self.listening(ui, rect, *compose, preview, model.as_deref(), live),
                _ => {
                    let inner = rect.shrink2(vec2(PAD_X, 9.0));
                    ui.scope_builder(UiBuilder::new().max_rect(inner), |ui| self.contents(ui, &view));
                }
            }
        }
        self.was_editing = live && matches!(view, View::Review { editing: true, .. });
    }
}

/// A quiet, fixed-size icon button so ✕ and ✎ line up with each other and the Insert pill.
fn icon_button(ui: &mut egui::Ui, icon: &str, hint: &str) -> egui::Response {
    let button = egui::Button::new(RichText::new(icon).size(16.0).color(MUTED))
        .frame(false)
        .min_size(vec2(28.0, 28.0));
    ui.add(button).on_hover_text(hint)
}

/// Segoe UI for text, Segoe UI Symbol for ✓ ✕ ✎ ⚠; egui's bundled fonts stay as fallbacks.
fn install_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    let mut front = Vec::new();
    for (name, file) in [("segoe-ui", "segoeui.ttf"), ("segoe-ui-symbol", "seguisym.ttf")] {
        if let Ok(bytes) = std::fs::read(format!("C:\\Windows\\Fonts\\{file}")) {
            fonts
                .font_data
                .insert(name.to_owned(), Arc::new(FontData::from_owned(bytes)));
            front.push(name.to_owned());
        }
    }
    if let Some(family) = fonts.families.get_mut(&FontFamily::Proportional) {
        for (i, name) in front.into_iter().enumerate() {
            family.insert(i, name);
        }
    }
    ctx.set_fonts(fonts);
}
