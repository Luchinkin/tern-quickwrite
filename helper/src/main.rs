//! Quick write helper: a system-wide hold-to-talk overlay for Windows.
//!
//! Hold Right Ctrl and say what you want written ("a description of …", "reply that
//! Thursday works"): the model (omp's `smol` role by default) writes it, researching your
//! project, memory or the web when needed, and the draft is inserted after review. Hold
//! Right Ctrl + Right Shift for plain dictation. Asking sends a screenshot of the focused
//! window along with the request. Speech-to-text and the model calls go through a warm
//! `omp --mode rpc` agent. When run by the Tern plugin, stdin/stdout carry the plugin
//! bridge (insertion into Tern panes, the focused pane's project and terminal context).
#![windows_subsystem = "windows"]

mod controller;
mod hook;
mod omp;
mod prompts;
mod shot;
mod tern;
mod ui;
mod win;

use std::sync::mpsc;
use std::sync::Arc;

pub use controller::Ev;

pub struct Config {
    pub omp: String,
    pub model: String,
    pub cleanup: bool,
    pub trigger: hook::Trigger,
    /// Not run by the plugin: stdin is not a bridge and tern.exe is pasted into like any app.
    pub standalone: bool,
    /// Print the models that can read screenshots as JSON and exit (the plugin's model picker).
    pub list_models: bool,
}

impl Config {
    fn parse() -> Config {
        let mut cfg = Config {
            omp: "omp".into(),
            // omp's `smol` role: the user's fast model, as configured in omp.
            model: "smol".into(),
            cleanup: true,
            trigger: hook::TRIGGERS[0],
            standalone: false,
            list_models: false,
        };
        let mut args = std::env::args().skip(1);
        while let Some(a) = args.next() {
            match a.as_str() {
                "--omp" => cfg.omp = args.next().unwrap_or(cfg.omp),
                "--model" => cfg.model = args.next().unwrap_or(cfg.model),
                "--trigger" => {
                    let name = args.next().unwrap_or_default();
                    match hook::trigger(&name) {
                        Some(trigger) => cfg.trigger = trigger,
                        None => log(&format!("unknown --trigger {name:?}; keeping {}", cfg.trigger.name)),
                    }
                }
                "--no-cleanup" => cfg.cleanup = false,
                "--standalone" => cfg.standalone = true,
                "--list-models" => cfg.list_models = true,
                other => log(&format!("ignoring unknown argument {other}")),
            }
        }
        cfg
    }
}

/// Diagnostics go to stderr; the plugin forwards them to Tern's log.
pub fn log(msg: &str) {
    eprintln!("{msg}");
}

/// Exit status the plugin treats as "another helper already owns the hotkey".
const EXIT_ALREADY_RUNNING: i32 = 3;

fn main() {
    let cfg = Config::parse();
    if cfg.list_models {
        std::process::exit(match omp::list_vision_models(&cfg.omp) {
            Ok(json) => {
                println!("{json}");
                0
            }
            Err(e) => {
                log(&e);
                1
            }
        });
    }
    if !win::claim_single_instance() {
        log("another quickwrite helper is already running");
        std::process::exit(EXIT_ALREADY_RUNNING);
    }

    let (tx, rx) = mpsc::channel::<Ev>();
    let shared = Arc::new(ui::Shared::default());
    let bridge = tern::Bridge::start(cfg.standalone);
    let omp = match omp::Omp::spawn(&cfg, tx.clone()) {
        Ok(omp) => Some(omp),
        Err(e) => {
            log(&format!("could not start `{} --mode rpc`: {e}", cfg.omp));
            None
        }
    };
    hook::start(tx.clone(), cfg.trigger);

    let ctl_shared = shared.clone();
    let ctl_tx = tx.clone();
    std::thread::Builder::new()
        .name("controller".into())
        .spawn(move || controller::Controller::new(cfg, ctl_shared, omp, bridge, ctl_tx).run(rx))
        .expect("spawn controller");

    if let Err(e) = ui::run(shared, tx) {
        log(&format!("overlay window failed: {e}"));
        std::process::exit(1);
    }
}
