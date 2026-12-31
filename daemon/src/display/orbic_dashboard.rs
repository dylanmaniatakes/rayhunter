//! Rich on-device dashboard for the Orbic RC400L's 128x128 colour LCD.
//!
//! Replaces the single coloured status line with a small status screen:
//! recording state and elapsed time in the header, the current alert level
//! (with a blinking border while a warning is active), the time of the last
//! warning, a session warning count, battery level / charging state, free
//! storage and a clock.
//!
//! The rendering itself is pure (`render`), so it can be unit-tested and
//! previewed on a host without the device.

use std::time::{Duration, Instant};

use chrono::{DateTime, Local};
use log::info;
use rayhunter::analysis::analyzer::EventType;
use tokio::sync::mpsc::Receiver;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::battery::get_battery_status;
use crate::config::{self, UiLevel};
use crate::display::DisplayState;
use crate::display::font8x8::FONT8X8;
use crate::display::generic_framebuffer::{self, GenericFramebuffer};
use crate::stats::DiskStats;

pub const WIDTH: u32 = 128;
pub const HEIGHT: u32 = 128;

pub type Rgb = (u8, u8, u8);

const BLACK: Rgb = (0, 0, 0);
const WHITE: Rgb = (240, 240, 240);
const GREY: Rgb = (120, 120, 120);
const GREEN: Rgb = (0, 190, 90);
const BLUE: Rgb = (0, 120, 255);
const YELLOW: Rgb = (255, 200, 0);
const ORANGE: Rgb = (255, 120, 0);
const RED: Rgb = (235, 40, 40);

/// Colour used for the alert level (borders, big word, header band).
pub fn severity_color(event_type: EventType) -> Rgb {
    match event_type {
        EventType::Low => YELLOW,
        EventType::Medium => ORANGE,
        EventType::High => RED,
        EventType::Informational => GREEN,
    }
}

/// Colour of the header band for the current display state.
pub fn state_color(state: DisplayState, colorblind: bool) -> Rgb {
    match state {
        DisplayState::Paused => WHITE,
        DisplayState::Recording => {
            if colorblind {
                BLUE
            } else {
                GREEN
            }
        }
        DisplayState::WarningDetected { event_type } => match event_type {
            EventType::Informational => {
                if colorblind {
                    BLUE
                } else {
                    GREEN
                }
            }
            other => severity_color(other),
        },
    }
}

/// A tiny RGB canvas with just enough drawing to build the dashboard.
pub struct Canvas {
    pixels: Vec<Rgb>,
}

impl Canvas {
    pub fn new(bg: Rgb) -> Self {
        Self {
            pixels: vec![bg; (WIDTH * HEIGHT) as usize],
        }
    }

    pub fn fill_rect(&mut self, x: i32, y: i32, w: i32, h: i32, color: Rgb) {
        for py in y.max(0)..(y + h).min(HEIGHT as i32) {
            for px in x.max(0)..(x + w).min(WIDTH as i32) {
                self.pixels[(py as u32 * WIDTH + px as u32) as usize] = color;
            }
        }
    }

    /// Draw `text` with its top-left corner at (x, y); each glyph is 8x8
    /// pixels multiplied by `scale`.
    pub fn text(&mut self, x: i32, y: i32, text: &str, color: Rgb, scale: u32) {
        let s = scale as i32;
        for (i, ch) in text.chars().enumerate() {
            let idx = (ch as usize).min(127);
            let glyph = &FONT8X8[idx];
            let gx = x + i as i32 * 8 * s;
            for (row, bits) in glyph.iter().enumerate() {
                for col in 0..8 {
                    if (bits >> col) & 1 == 1 {
                        self.fill_rect(gx + col as i32 * s, y + row as i32 * s, s, s, color);
                    }
                }
            }
        }
    }

    pub fn text_width(text: &str, scale: u32) -> i32 {
        text.chars().count() as i32 * 8 * scale as i32
    }

    pub fn text_centered(&mut self, y: i32, text: &str, color: Rgb, scale: u32) {
        let x = (WIDTH as i32 - Self::text_width(text, scale)) / 2;
        self.text(x.max(0), y, text, color, scale);
    }

    pub fn into_pixels(self) -> Vec<Rgb> {
        self.pixels
    }
}

/// Everything the dashboard draws. Pure data: no device access.
pub struct DashboardView {
    pub state: DisplayState,
    pub recording_elapsed: Option<Duration>,
    pub warning_total: u32,
    pub warning_last_time: Option<DateTime<Local>>,
    pub battery: Option<(u8, bool)>,
    pub free_mb: Option<u64>,
    pub now: DateTime<Local>,
    pub blink_on: bool,
    pub colorblind: bool,
    pub high_visibility: bool,
}

pub fn fmt_elapsed(d: Duration) -> String {
    let secs = d.as_secs();
    format!(
        "{:02}:{:02}:{:02}",
        secs / 3600,
        (secs / 60) % 60,
        secs % 60
    )
}

/// Render one frame of the dashboard (WIDTH * HEIGHT RGB pixels, row-wise).
pub fn render(view: &DashboardView) -> Vec<Rgb> {
    let sev = match view.state {
        DisplayState::WarningDetected { event_type } if event_type > EventType::Informational => {
            Some(event_type)
        }
        _ => None,
    };
    let accent = state_color(view.state, view.colorblind);
    let hv = view.high_visibility;
    let bg = if hv { accent } else { BLACK };
    let body = if hv { BLACK } else { WHITE };

    let mut c = Canvas::new(bg);

    // Header band: state label on the left, clock / timer on the right.
    c.fill_rect(0, 0, WIDTH as i32, 20, accent);
    let (left, right) = match view.state {
        DisplayState::Recording => (
            "REC".to_string(),
            view.recording_elapsed
                .map(fmt_elapsed)
                .unwrap_or_else(|| "--:--:--".to_string()),
        ),
        DisplayState::Paused => (
            "PAUSED".to_string(),
            view.now.format("%H:%M:%S").to_string(),
        ),
        DisplayState::WarningDetected { .. } => {
            ("ALERT".to_string(), view.now.format("%H:%M:%S").to_string())
        }
    };
    c.text(4, 6, &left, BLACK, 1);
    let rx = WIDTH as i32 - 4 - Canvas::text_width(&right, 1);
    c.text(rx, 6, &right, BLACK, 1);

    // Big line: alert level, or CLEAR / IDLE.
    let (word, word_color) = match (sev, &view.state) {
        (Some(s), _) => (
            match s {
                EventType::Low => "LOW",
                EventType::Medium => "MEDIUM",
                EventType::High => "HIGH",
                EventType::Informational => "CLEAR",
            },
            if hv { BLACK } else { severity_color(s) },
        ),
        (None, DisplayState::Paused) => ("IDLE", if hv { BLACK } else { GREY }),
        (None, _) => ("CLEAR", if hv { BLACK } else { GREEN }),
    };
    c.text_centered(30, word, word_color, 2);

    // Last warning time and session count.
    let last = match view.warning_last_time {
        Some(t) => format!("LAST {}", t.format("%H:%M:%S")),
        None => "LAST --:--:--".to_string(),
    };
    c.text_centered(54, &last, if hv { BLACK } else { GREY }, 1);
    let count = format!("WARN {}", view.warning_total);
    c.text_centered(66, &count, body, 1);

    // Divider.
    c.fill_rect(8, 78, (WIDTH - 16) as i32, 1, if hv { BLACK } else { GREY });

    // Battery.
    let (bat_text, bat_color) = match view.battery {
        Some((level, charging)) => {
            let text = if charging {
                format!("BAT {}% CHG", level)
            } else {
                format!("BAT {}%", level)
            };
            let color = if level <= 10 && !charging {
                if hv { BLACK } else { RED }
            } else {
                body
            };
            (text, color)
        }
        None => ("BAT --".to_string(), body),
    };
    c.text(8, 86, &bat_text, bat_color, 1);

    // Free storage.
    let free = match view.free_mb {
        Some(mb) => format!("FREE {}MB", mb),
        None => "FREE --".to_string(),
    };
    c.text(8, 98, &free, body, 1);

    // Clock.
    c.text_centered(
        112,
        &view.now.format("%H:%M:%S").to_string(),
        if hv { BLACK } else { GREY },
        1,
    );

    // Blinking border while a warning is active.
    if sev.is_some() && view.blink_on {
        let border = if hv { BLACK } else { accent };
        let bw = 2;
        c.fill_rect(0, 0, WIDTH as i32, bw, border);
        c.fill_rect(0, HEIGHT as i32 - bw, WIDTH as i32, bw, border);
        c.fill_rect(0, 0, bw, HEIGHT as i32, border);
        c.fill_rect(WIDTH as i32 - bw, 0, bw, HEIGHT as i32, border);
    }

    c.into_pixels()
}

/// Spawn the Orbic dashboard task.
///
/// Invisible/Demo/EffLogo/TransFlag keep their existing behaviour (they are
/// delegated to the generic framebuffer renderer); Subtle and HighVisibility
/// use the new dashboard.
pub fn update_ui(
    task_tracker: &TaskTracker,
    config: &config::Config,
    fb: impl GenericFramebuffer,
    shutdown_token: CancellationToken,
    ui_update_rx: Receiver<DisplayState>,
) {
    let display_level = config.ui_level;
    if display_level == UiLevel::Invisible {
        info!("Invisible mode, not spawning UI.");
        return;
    }
    if !matches!(display_level, UiLevel::Subtle | UiLevel::HighVisibility) {
        generic_framebuffer::update_ui(task_tracker, config, fb, shutdown_token, ui_update_rx);
        return;
    }

    let colorblind = config.colorblind_mode;
    let high_visibility = display_level == UiLevel::HighVisibility;
    let qmdl_path = config.qmdl_store_path.clone();
    let device = config.device.clone();
    let mut fb = fb;
    let mut ui_update_rx = ui_update_rx;

    task_tracker.spawn(async move {
        let mut state = DisplayState::Paused;
        let mut recording_started: Option<Instant> = None;
        let mut warning_total: u32 = 0;
        let mut warning_last_time: Option<DateTime<Local>> = None;
        let mut battery: Option<(u8, bool)> = None;
        let mut free_mb: Option<u64> = None;
        let mut blink_on = true;
        let mut tick: u32 = 0;

        loop {
            if shutdown_token.is_cancelled() {
                info!("received UI shutdown");
                break;
            }
            while let Ok(new_state) = ui_update_rx.try_recv() {
                match new_state {
                    DisplayState::Recording => {
                        if !matches!(state, DisplayState::Recording) {
                            recording_started = Some(Instant::now());
                            warning_total = 0;
                            warning_last_time = None;
                        }
                    }
                    DisplayState::Paused => {
                        recording_started = None;
                    }
                    DisplayState::WarningDetected { event_type } => {
                        if event_type > EventType::Informational {
                            warning_total = warning_total.saturating_add(1);
                            warning_last_time = Some(Local::now());
                        }
                    }
                }
                state = new_state;
            }

            // Battery and storage change slowly: refresh them every 10 s.
            if tick % 10 == 0 {
                battery = get_battery_status(&device)
                    .await
                    .ok()
                    .map(|b| (b.level(), b.is_plugged_in()));
                free_mb = DiskStats::new(&qmdl_path)
                    .ok()
                    .and_then(|d| d.available_bytes)
                    .map(|b| b / (1024 * 1024));
            }
            tick = tick.wrapping_add(1);

            let view = DashboardView {
                state,
                recording_elapsed: recording_started.map(|s| s.elapsed()),
                warning_total,
                warning_last_time,
                battery,
                free_mb,
                now: Local::now(),
                blink_on,
                colorblind,
                high_visibility,
            };
            fb.write_buffer(render(&view)).await;
            blink_on = !blink_on;
            tokio::time::sleep(Duration::from_millis(1000)).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn view(state: DisplayState) -> DashboardView {
        let now = Local.with_ymd_and_hms(2026, 12, 31, 14, 3, 5).unwrap();
        DashboardView {
            state,
            recording_elapsed: Some(Duration::from_secs(3725)),
            warning_total: 2,
            warning_last_time: Some(now),
            battery: Some((75, true)),
            free_mb: Some(1234),
            now,
            blink_on: true,
            colorblind: false,
            high_visibility: false,
        }
    }

    #[test]
    fn render_produces_full_frame() {
        let px = render(&view(DisplayState::Recording));
        assert_eq!(px.len(), (WIDTH * HEIGHT) as usize);
    }

    #[test]
    fn header_uses_state_color() {
        let px = render(&view(DisplayState::Recording));
        assert_eq!(px[0], GREEN);
        let px = render(&view(DisplayState::WarningDetected {
            event_type: EventType::High,
        }));
        assert_eq!(px[0], RED);
        let px = render(&view(DisplayState::Paused));
        assert_eq!(px[0], WHITE);
    }

    #[test]
    fn colorblind_recording_is_blue() {
        let mut v = view(DisplayState::Recording);
        v.colorblind = true;
        assert_eq!(render(&v)[0], BLUE);
    }

    #[test]
    fn warning_blinks_border() {
        let mut v = view(DisplayState::WarningDetected {
            event_type: EventType::Medium,
        });
        v.blink_on = true;
        // bottom-right corner carries the border while blinking
        assert_eq!(render(&v)[(HEIGHT * WIDTH - 1) as usize], ORANGE);
        v.blink_on = false;
        assert_eq!(render(&v)[(HEIGHT * WIDTH - 1) as usize], BLACK);
    }

    #[test]
    fn high_visibility_fills_with_state_color() {
        let mut v = view(DisplayState::Recording);
        v.high_visibility = true;
        let px = render(&v);
        assert_eq!(px[0], GREEN);
        // a pixel in the lower right corner (outside text areas) is still the state colour
        assert_eq!(px[(HEIGHT * WIDTH - 1) as usize], GREEN);
    }

    #[test]
    fn fmt_elapsed_formats_hms() {
        assert_eq!(fmt_elapsed(Duration::from_secs(3725)), "01:02:05");
    }
}
