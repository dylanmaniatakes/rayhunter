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
    /// Brief confirmation after a Menu triple-press toggled the WiFi radio:
    /// `Some(true)` = just enabled, `Some(false)` = just disabled.
    pub wifi_notice: Option<bool>,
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

    // Bottom line: WiFi on/off confirmation right after a triple-press, else the clock.
    match view.wifi_notice {
        Some(enabled) => {
            let (text, color) = if enabled {
                ("WIFI ON", if hv { BLACK } else { GREEN })
            } else {
                ("WIFI OFF", if hv { BLACK } else { YELLOW })
            };
            c.text_centered(112, text, color, 1);
        }
        None => c.text_centered(
            112,
            &view.now.format("%H:%M:%S").to_string(),
            if hv { BLACK } else { GREY },
            1,
        ),
    }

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

/// The Orbic also runs the stock Qt UI (`qt_daemon`) on the same framebuffer.
/// It redraws only on events (menu button, status changes) — so before
/// painting we read the framebuffer back and, when the stock UI has drawn
/// something large over our frame, leave the screen to it until it goes quiet
/// again. A status-bar overlay only touches a few hundred pixels and is
/// ignored so the dashboard does not blink.
const FB_PATH: &str = "/dev/fb0";
const FB_BYTES: usize = (WIDTH * HEIGHT * 2) as usize;
/// Pixel diff above which the frame on screen is not ours (the stock UI's
/// status bar alone is ~540 pixels; a stock menu/dialog is thousands).
const FOREIGN_PIXEL_THRESHOLD: usize = 1200;
/// Poll interval while the stock UI owns the screen.
const VENDOR_POLL: Duration = Duration::from_millis(250);

/// 16x16 luminance grid of the stock Orbic idle page ("NO SIM CARD /
/// Retrieving data usage info"). The page keeps spinning after the menu is
/// closed, so "the stock UI went quiet" never happens; instead we recognise
/// this page and take the screen back. Captured from an RC400L.
const STOCK_HOME_SIG: [u8; 256] = [
    0, 0, 29, 0, 0, 0, 0, 33, 28, 0, 0, 0, 0, 31, 31, 15, 22, 96, 126, 0, 0, 0, 12, 124, 177, 34,
    0, 0, 67, 31, 0, 31, 66, 91, 89, 42, 42, 42, 42, 59, 126, 51, 42, 42, 42, 81, 74, 61, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    80, 80, 45, 69, 64, 101, 41, 42, 83, 71, 79, 51, 0, 0, 0, 0, 32, 38, 21, 31, 31, 22, 11, 36,
    28, 26, 39, 28, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 55, 69, 26, 85, 75, 41, 62, 52, 53, 47, 25, 60, 49, 58, 24, 0, 55,
    32, 50, 19, 26, 18, 24, 21, 17, 30, 25, 27, 27, 29, 12, 0, 27, 50, 2, 48, 57, 70, 64, 29, 62,
    73, 53, 0, 0, 0, 0, 0, 0, 0, 0, 16, 18, 23, 30, 12, 8, 8, 14, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0,
];
/// Maximum mean luminance difference (0..255) for a frame to count as the
/// stock idle page. The spinner moves it 0-2; any stock menu screen is >15.
const STOCK_HOME_MAX_ERROR: u32 = 8;

/// 16x16 average-luminance signature of a raw RGB565 frame.
pub fn frame_signature(frame: &[u8]) -> Option<[u8; 256]> {
    if frame.len() != FB_BYTES {
        return None;
    }
    const CELLS: u32 = 16;
    const CELL_W: u32 = WIDTH / CELLS;
    const CELL_H: u32 = HEIGHT / CELLS;
    let mut sig = [0u8; 256];
    for cy in 0..CELLS {
        for cx in 0..CELLS {
            let mut sum = 0u32;
            for y in cy * CELL_H..(cy + 1) * CELL_H {
                for x in cx * CELL_W..(cx + 1) * CELL_W {
                    let i = ((y * WIDTH + x) * 2) as usize;
                    let v = u16::from_le_bytes([frame[i], frame[i + 1]]);
                    let r = ((v >> 11) & 0x1f) as u32 * 255 / 31;
                    let g = ((v >> 5) & 0x3f) as u32 * 255 / 63;
                    let b = (v & 0x1f) as u32 * 255 / 31;
                    sum += (r * 299 + g * 587 + b * 114) / 1000;
                }
            }
            sig[(cy * CELLS + cx) as usize] = (sum / (CELL_W * CELL_H)) as u8;
        }
    }
    Some(sig)
}

/// Mean absolute difference (0..255) between two signatures.
pub fn sig_error(a: &[u8; 256], b: &[u8; 256]) -> u32 {
    a.iter()
        .zip(b.iter())
        .map(|(x, y)| x.abs_diff(*y) as u32)
        .sum::<u32>()
        / 256
}

/// True when every pixel is the same colour (screen off / cleared).
fn is_uniform(frame: &[u8]) -> bool {
    frame.chunks_exact(2).all(|p| p == &frame[0..2])
}

/// Pack pixels the same way `display::orbic::Framebuffer` writes them, so we
/// can compare what we painted against what is on the screen.
pub fn to_rgb565(pixels: &[Rgb]) -> Vec<u8> {
    let mut raw = Vec::with_capacity(pixels.len() * 2);
    for (r, g, b) in pixels {
        let mut rgb565: u16 = (*r as u16 & 0b11111000) << 8;
        rgb565 |= (*g as u16 & 0b11111100) << 3;
        rgb565 |= (*b as u16) >> 3;
        raw.extend(rgb565.to_le_bytes());
    }
    raw
}

/// Number of pixels that differ between two RGB565 frames.
pub fn pixel_diff(a: &[u8], b: &[u8]) -> usize {
    a.chunks_exact(2)
        .zip(b.chunks_exact(2))
        .filter(|(x, y)| x != y)
        .count()
}

/// Height of the dashboard header band (see `render`).
const HEADER_ROWS: u32 = 20;

/// True when the stock UI covered most of the header band.
///
/// Full-screen stock pages (the menu dialogs, the "NO SIM CARD / Retrieving
/// data usage info" idle page) wipe our header. Smaller transparent overlays
/// — the status bar, or the post-boot "NO SIM CARD" notice that is drawn
/// transparently over whatever is on screen — leave the header intact and
/// must not stop the dashboard from repainting.
pub fn header_overwritten(current: &[u8], expected: &[u8]) -> bool {
    let bytes = (HEADER_ROWS * WIDTH * 2) as usize;
    if current.len() < bytes || expected.len() < bytes {
        return false;
    }
    let changed = pixel_diff(&current[..bytes], &expected[..bytes]);
    changed * 2 > (HEADER_ROWS * WIDTH) as usize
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
        // RGB565 of the last frame we painted, to spot the stock UI drawing over us.
        let mut expected: Option<Vec<u8>> = None;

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

            // Has the stock Qt UI drawn something substantial over our frame?
            let current = tokio::fs::read(FB_PATH).await.unwrap_or_default();
            let foreign = expected.as_ref().is_some_and(|exp| {
                current.len() == FB_BYTES
                    && exp.len() == FB_BYTES
                    && pixel_diff(&current, exp) > FOREIGN_PIXEL_THRESHOLD
                    && header_overwritten(&current, exp)
            });
            if foreign {
                // The stock Qt UI drew over us. Leave menu/dialog pages alone,
                // but paint over its idle page (and a blank screen): the idle
                // page spins forever after the menu is closed, so waiting for
                // it to go quiet would keep Rayhunter off the screen.
                let stock_idle = frame_signature(&current)
                    .map(|sig| sig_error(&sig, &STOCK_HOME_SIG) <= STOCK_HOME_MAX_ERROR)
                    .unwrap_or(false);
                if !(stock_idle || is_uniform(&current)) {
                    tokio::time::sleep(VENDOR_POLL).await;
                    continue;
                }
            }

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
                wifi_notice: crate::wlan::latest_toggle_notice(),
            };
            let frame = render(&view);
            expected = Some(to_rgb565(&frame));
            fb.write_buffer(frame).await;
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
            wifi_notice: None,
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

    #[test]
    fn rgb565_round_trip_and_diff() {
        let px = render(&view(DisplayState::Recording));
        let frame = to_rgb565(&px);
        assert_eq!(frame.len(), FB_BYTES);
        assert_eq!(pixel_diff(&frame, &frame), 0);
        // an all-black frame differs from the dashboard in most pixels
        let black = vec![0u8; FB_BYTES];
        assert!(pixel_diff(&frame, &black) > FOREIGN_PIXEL_THRESHOLD);
    }

    #[test]
    fn dashboard_does_not_look_like_the_stock_idle_page() {
        let frame = to_rgb565(&render(&view(DisplayState::Recording)));
        let sig = frame_signature(&frame).unwrap();
        assert!(sig_error(&sig, &STOCK_HOME_SIG) > STOCK_HOME_MAX_ERROR);
        assert_eq!(sig_error(&STOCK_HOME_SIG, &STOCK_HOME_SIG), 0);
    }

    #[test]
    fn header_overwritten_detects_fullscreen_stock_pages() {
        let frame = to_rgb565(&render(&view(DisplayState::Recording)));
        let header_bytes = (HEADER_ROWS * WIDTH * 2) as usize;
        // untouched: header intact
        assert!(!header_overwritten(&frame, &frame));
        // status-bar overlay: a handful of pixels changed in the header
        let mut small = frame.clone();
        for px in 0..100 {
            small[px * 2] ^= 0xff;
        }
        assert!(!header_overwritten(&small, &frame));
        // opaque stock page: whole header replaced
        let mut page = frame.clone();
        for b in page[..header_bytes].iter_mut() {
            *b = 0;
        }
        assert!(header_overwritten(&page, &frame));
    }

    #[test]
    fn wifi_notice_replaces_the_clock_line() {
        let mut v = view(DisplayState::Recording);
        let clock_frame = render(&v);
        v.wifi_notice = Some(false);
        let off_frame = render(&v);
        v.wifi_notice = Some(true);
        let on_frame = render(&v);
        assert_ne!(clock_frame, off_frame);
        assert_ne!(off_frame, on_frame);
        // yellow "WIFI OFF" is drawn on the bottom line
        assert!(off_frame.iter().any(|p| *p == YELLOW));
    }

    #[test]
    fn uniform_frame_is_detected() {
        assert!(is_uniform(&vec![0u8; FB_BYTES]));
        assert!(!is_uniform(&to_rgb565(&render(&view(
            DisplayState::Recording
        )))));
    }
}
