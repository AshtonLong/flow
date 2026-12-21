//! Shows the tray icon with a sample menu for a while (paused for the second
//! half) and prints what is chosen and what the tray logs.
//!
//! `cargo run -p flow-shell --example tray_demo [-- seconds]` (default 10)

use std::sync::Arc;
use std::time::Duration;

use flow_shell::{Tray, TrayModel, TrayState};

struct Print;

impl log::Log for Print {
    fn enabled(&self, _: &log::Metadata) -> bool {
        true
    }
    fn log(&self, record: &log::Record) {
        if record.target() == "tray" {
            println!("{} [tray] {}", record.level(), record.args());
        }
    }
    fn flush(&self) {}
}

fn main() {
    if log::set_logger(&Print).is_ok() {
        log::set_max_level(log::LevelFilter::Debug);
    }
    let seconds = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(10.0f64).clamp(0.0, 3600.0);
    let tray = Tray::create(Arc::new(|action| println!("chose {action:?}")));
    let model = |id: &str, name: &str, cloud| TrayModel { id: id.into(), name: name.into(), cloud };
    let state = TrayState {
        active_model_id: "parakeet".into(),
        models: vec![model("parakeet", "Parakeet TDT 0.6B v2", false), model("groq", "Groq Whisper Turbo", true)],
        has_last: true,
        ..TrayState::default()
    };
    tray.update(state.clone());
    std::thread::sleep(Duration::from_secs_f64(seconds / 2.0));
    println!("paused");
    tray.update(TrayState { paused: true, ..state });
    std::thread::sleep(Duration::from_secs_f64(seconds / 2.0));
    tray.destroy();
    println!("done");
}
