//! Bridge to the Tern plugin over the helper's stdin/stdout (one JSON object per line).
//!
//! helper → plugin: `{"t":"insert","text":…}`, `{"t":"context","id":n}`
//! plugin → helper: `{"t":"context","id":n,"data":{…}}`
//! The plugin closing stdin (reload, window gone) ends the helper.

use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};

pub struct Bridge {
    pub enabled: bool,
    pending: Mutex<HashMap<u64, Sender<Value>>>,
    next_id: AtomicU64,
}

impl Bridge {
    pub fn start(standalone: bool) -> Arc<Bridge> {
        let bridge = Arc::new(Bridge {
            enabled: !standalone,
            pending: Mutex::default(),
            next_id: AtomicU64::new(1),
        });
        if standalone {
            return bridge;
        }
        let reader = bridge.clone();
        std::thread::Builder::new()
            .name("tern-bridge".into())
            .spawn(move || {
                for line in std::io::stdin().lock().lines() {
                    let Ok(line) = line else { break };
                    let Ok(msg) = serde_json::from_str::<Value>(&line) else {
                        continue;
                    };
                    if msg["t"] == "context" {
                        if let Some(waiter) = msg["id"]
                            .as_u64()
                            .and_then(|id| reader.pending.lock().unwrap().remove(&id))
                        {
                            let _ = waiter.send(msg["data"].clone());
                        }
                    }
                }
                // The plugin let go of us; the job object takes omp down with this process.
                std::process::exit(0);
            })
            .expect("spawn tern bridge");
        bridge
    }

    fn send(&self, msg: &Value) {
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "{msg}").and_then(|_| out.flush());
    }

    /// Types `text` into Tern's focused pane through the plugin.
    pub fn insert(&self, text: &str) {
        self.send(&json!({ "t": "insert", "text": text }));
    }

    /// The focused pane's program, cwd, kind, selection and visible text.
    pub fn context(&self, timeout: Duration) -> Option<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        self.pending.lock().unwrap().insert(id, tx);
        self.send(&json!({ "t": "context", "id": id }));
        let reply = rx.recv_timeout(timeout).ok();
        self.pending.lock().unwrap().remove(&id);
        reply
    }
}
