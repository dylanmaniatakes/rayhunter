//! Renders the Orbic dashboard for a few states to PNG files so it can be
//! previewed on a host without the device:
//!
//! ```sh
//! cargo run -p rayhunter-daemon --example orbic_preview -- /tmp/orbic-preview
//! ```

use std::time::Duration;

use chrono::Local;
use rayhunter::analysis::analyzer::EventType;
use rayhunter_daemon::display::DisplayState;
use rayhunter_daemon::display::orbic_dashboard::Rgb;
use rayhunter_daemon::display::orbic_dashboard::{DashboardView, HEIGHT, WIDTH, render};

fn save(name: &str, dir: &str, pixels: &[Rgb]) {
    let buf: Vec<u8> = pixels.iter().flat_map(|p| [p.0, p.1, p.2]).collect();
    let img = image::RgbImage::from_raw(WIDTH, HEIGHT, buf).expect("frame size mismatch");
    let path = format!("{dir}/{name}.png");
    img.save(&path).expect("failed to save png");
    println!("wrote {path}");
}

fn main() {
    let dir = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "orbic-preview".into());
    std::fs::create_dir_all(&dir).expect("failed to create output dir");

    let now = Local::now();
    let base = |state| DashboardView {
        state,
        recording_elapsed: Some(Duration::from_secs(3725)),
        warning_total: 0,
        warning_last_time: None,
        battery: Some((75, true)),
        free_mb: Some(1234),
        now,
        blink_on: true,
        colorblind: false,
        high_visibility: false,
        wifi_notice: None,
    };

    save(
        "recording-clear",
        &dir,
        &render(&base(DisplayState::Recording)),
    );

    let mut warning = base(DisplayState::WarningDetected {
        event_type: EventType::High,
    });
    warning.warning_total = 3;
    warning.warning_last_time = Some(now);
    warning.battery = Some((42, false));
    save("warning-high", &dir, &render(&warning));

    let mut low = base(DisplayState::WarningDetected {
        event_type: EventType::Low,
    });
    low.warning_total = 1;
    low.warning_last_time = Some(now);
    save("warning-low", &dir, &render(&low));

    save("paused", &dir, &render(&base(DisplayState::Paused)));

    let mut hv = base(DisplayState::WarningDetected {
        event_type: EventType::High,
    });
    hv.high_visibility = true;
    hv.warning_total = 3;
    hv.warning_last_time = Some(now);
    save("warning-high-visibility", &dir, &render(&hv));
}
