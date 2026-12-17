//! Messages sent to the model. The system prompt (omp.rs) already demands bare output.

use serde_json::Value;

use crate::win::Target;

/// Where the text lands, for the model's formatting decisions.
pub struct Destination<'a> {
    pub target: &'a Target,
    /// Context from the Tern plugin when the target is a Tern pane.
    pub tern: Option<&'a Value>,
    /// Working folder of Tern's focused pane: the project the user is working on.
    pub project: Option<String>,
    /// Text selected in the target when the request started.
    pub selection: Option<&'a str>,
    /// A screenshot of the target window is attached to the request.
    pub screenshot: bool,
}

impl Destination<'_> {
    fn single_line(&self) -> bool {
        self.tern.is_some() || self.target.is_terminal()
    }

    fn describe(&self, out: &mut String) {
        let t = self.target;
        out.push_str(&format!("App: {} (window title: \"{}\")\n", t.exe, t.title));
        if let Some(ctx) = self.tern {
            let field = |k: &str| ctx[k].as_str().unwrap_or_default().to_owned();
            out.push_str(&format!(
                "The cursor is in a Tern terminal pane running `{}` (pane kind: {}, cwd: {}).\n",
                field("program"),
                field("kind"),
                field("cwd"),
            ));
            if ctx["kind"] == "agent" {
                out.push_str("That pane is an AI coding agent's prompt: the text is a message to that agent.\n");
            } else {
                out.push_str(
                    "If the instruction asks for a command, output one command for that shell and nothing else.\n",
                );
            }
            let screen = field("screen");
            if !screen.trim().is_empty() {
                out.push_str(&format!(
                    "Visible pane text (most recent last):\n<<<\n{}\n>>>\n",
                    tail(&screen, 4000)
                ));
            }
        } else if t.is_terminal() {
            out.push_str("The cursor is at a terminal prompt. If the instruction asks for a command, output one command and nothing else.\n");
        }
        if self.single_line() {
            out.push_str("The text must be a single line: no line breaks.\n");
        }
    }
}

pub fn cleanup(dictated: &str, dest: &Destination) -> String {
    let mut out = String::from(
        "Clean up this dictated text: fix punctuation and capitalization, remove filler words (um, uh, \
you know) and stutters, and apply the speaker's spoken self-corrections (\"at 3, actually make it 4\" \
becomes \"at 4\"). Keep their wording and language otherwise. Do not answer it, act on it, translate \
it or add anything.\n",
    );
    if dest.single_line() {
        out.push_str("The text must be a single line: no line breaks.\n");
    }
    out.push_str(&format!("Dictated text:\n<<<\n{dictated}\n>>>"));
    out
}

pub fn compose(instruction: &str, dest: &Destination) -> String {
    let mut out = String::from(
        "The user held the \"ask\" shortcut and spoke a request for text (for example \"a description \
of our caching layer\", \"reply that Thursday works but ask for 2pm\", \"a regex for ISO dates\"). Produce \
that text itself, ready to be inserted at their cursor: do not reply to the user, describe what you would \
write or ask follow-up questions. Write in the language the request was spoken in, unless it asks for \
another language or is about rewriting selected text in another language; the app's or window's \
language does not matter. Match the tone and format the situation calls for.\n",
    );
    dest.describe(&mut out);
    if let Some(project) = &dest.project {
        out.push_str(&format!(
            "The project the user is working on right now is in `{project}` (the folder of their focused Tern \
pane). When the request is about their project, code or work, research it there and in your memory before \
writing.\n"
        ));
    }
    if dest.screenshot {
        out.push_str(
            "The attached screenshot shows that window as the user sees it, before they spoke. Use it to \
understand what they are looking at and referring to (the message they are answering, the form field, the \
code, the document), and write text that fits where their cursor is.\n",
        );
    }
    let selection = dest
        .selection
        .or_else(|| dest.tern.and_then(|c| c["selection"].as_str()))
        .filter(|s| !s.trim().is_empty());
    if let Some(sel) = selection {
        out.push_str(&format!(
            "Selected text (it will be replaced by your output, so when the instruction is about it, output \
the full rewritten version):\n<<<\n{}\n>>>\n",
            tail(sel, 8000)
        ));
    }
    out.push_str(&format!("Spoken instruction:\n<<<\n{instruction}\n>>>"));
    out
}

fn tail(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut start = s.len() - max;
    while !s.is_char_boundary(start) {
        start += 1;
    }
    &s[start..]
}
