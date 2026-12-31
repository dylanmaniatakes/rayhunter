use log::{error, info};
use std::time::{Duration, Instant};
use tokio::fs::File;
use tokio::io::AsyncReadExt;
use tokio::sync::mpsc::Sender;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::config::{self, KeyInputMode};
use crate::diag::DiagDeviceCtrlMessage;
use crate::wlan;

#[derive(Debug)]
enum Event {
    KeyDown,
    KeyUp,
}

const INPUT_EVENT_SIZE: usize = 32;

/// The vendor's "wps_reset" input device (event1) carries the physical Menu
/// button on the Orbic RC400L; it reports key code 10.
const MENU_EVENT_DEVICE: &str = "/dev/input/event1";
const MENU_KEY_CODE: u16 = 10;
/// Maximum time between consecutive Menu presses that still count as a
/// multi-press (measured on the device: ~0.5-1.3 s between presses).
const TRIPLE_PRESS_MAX_GAP: Duration = Duration::from_millis(1500);

/// Detects three Menu-button presses in quick succession.
#[derive(Default)]
struct TriplePress {
    count: u32,
    last: Option<Instant>,
}

impl TriplePress {
    /// Record a key-down at `now`; returns true once the third press lands.
    fn press(&mut self, now: Instant) -> bool {
        let count = match self.last {
            Some(prev) if now.duration_since(prev) <= TRIPLE_PRESS_MAX_GAP => self.count + 1,
            _ => 1,
        };
        if count >= 3 {
            self.count = 0;
            self.last = None;
            true
        } else {
            self.count = count;
            self.last = Some(now);
            false
        }
    }
}

pub fn run_key_input_thread(
    task_tracker: &TaskTracker,
    config: &config::Config,
    diag_tx: Sender<DiagDeviceCtrlMessage>,
    cancellation_token: CancellationToken,
) {
    if config.key_input_mode == KeyInputMode::Disabled {
        return;
    }

    let is_orbic = matches!(config.device, rayhunter::Device::Orbic);

    // Power button (event0): double-tap restarts recording.
    {
        let cancellation_token = cancellation_token.clone();
        task_tracker.spawn(async move {
            // Open the input device
            let mut file = match File::open("/dev/input/event0").await {
                Ok(file) => file,
                Err(e) => {
                    error!("Failed to open /dev/input/event0: {e}");
                    return;
                }
            };

            let mut buffer = [0u8; INPUT_EVENT_SIZE];
            let mut last_keyup: Option<Instant> = None;
            let mut last_event_time: Option<Instant> = None;

            loop {
                tokio::select! {
                   _ = cancellation_token.cancelled() => {
                        info!("received key input shutdown");
                        return;
                    }
                    result = file.read_exact(&mut buffer) => {
                        if let Err(e) = result {
                            error!("failed to read key input: {e}");
                            return;
                        }
                    }
                }

                let event = parse_event(buffer);

                let now = Instant::now();

                // On orbic it was observed that pressing the power button can trigger many successive
                // events. Drop events that are too close together.
                if let Some(last_time) = last_event_time
                    && now.duration_since(last_time) < Duration::from_millis(50)
                {
                    last_event_time = Some(now);
                    continue;
                }
                last_event_time = Some(now);

                match event {
                    Event::KeyUp => {
                        if let Some(last_keyup_instant) = last_keyup {
                            let elapsed = now.duration_since(last_keyup_instant);

                            if elapsed >= Duration::from_millis(100)
                                && elapsed <= Duration::from_millis(800)
                            {
                                if let Err(e) =
                                    diag_tx.send(DiagDeviceCtrlMessage::StopRecording).await
                                {
                                    error!("Failed to send StopRecording: {e}");
                                }
                                if let Err(e) = diag_tx
                                    .send(DiagDeviceCtrlMessage::StartRecording {
                                        response_tx: None,
                                    })
                                    .await
                                {
                                    error!("Failed to send StartRecording: {e}");
                                }
                                last_keyup = None;
                                continue;
                            }
                        }

                        last_keyup = Some(now);
                    }
                    Event::KeyDown => {}
                }
            }
        });
    }

    // Menu button (event1, Orbic only): triple-press toggles the WiFi radio.
    if is_orbic {
        task_tracker.spawn(async move {
            let mut file = match File::open(MENU_EVENT_DEVICE).await {
                Ok(file) => file,
                Err(e) => {
                    error!("Failed to open {MENU_EVENT_DEVICE}: {e}");
                    return;
                }
            };

            let mut buffer = [0u8; INPUT_EVENT_SIZE];
            let mut triple = TriplePress::default();

            loop {
                tokio::select! {
                    _ = cancellation_token.cancelled() => {
                        info!("received menu key input shutdown");
                        return;
                    }
                    result = file.read_exact(&mut buffer) => {
                        if let Err(e) = result {
                            error!("failed to read menu key input: {e}");
                            return;
                        }
                    }
                }

                let ev = parse_key_event(buffer);
                if ev.event_type == EV_KEY
                    && ev.code == MENU_KEY_CODE
                    && ev.value == 1
                    && triple.press(Instant::now())
                {
                    match wlan::toggle_wifi_radio(wlan::WLAN_CONF_PATH).await {
                        Ok(enabled) => info!(
                            "menu triple-press: WiFi radio {}",
                            if enabled { "enabled" } else { "disabled" }
                        ),
                        Err(e) => error!("menu triple-press: failed to toggle WiFi radio: {e}"),
                    }
                }
            }
        });
    }
}

const EV_KEY: u16 = 1;

struct KeyEvent {
    event_type: u16,
    code: u16,
    value: i32,
}

/// Decode the parts of a 32-bit ARM `struct input_event` we care about.
fn parse_key_event(input: [u8; INPUT_EVENT_SIZE]) -> KeyEvent {
    KeyEvent {
        event_type: u16::from_le_bytes([input[8], input[9]]),
        code: u16::from_le_bytes([input[10], input[11]]),
        value: i32::from_le_bytes([input[12], input[13], input[14], input[15]]),
    }
}

fn parse_event(input: [u8; INPUT_EVENT_SIZE]) -> Event {
    if input[12] == 0 {
        Event::KeyUp
    } else {
        Event::KeyDown
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_event_keydown_m7350_v5() {
        let input = [
            0x57, 0x6c, 0x09, 0x00, 0x7c, 0xfb, 0x03, 0x00, 0x01, 0x00, 0x74, 0x00, 0x01, 0x00,
            0x00, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        ];
        assert!(matches!(parse_event(input), Event::KeyDown));
        let ev = parse_key_event(input);
        assert_eq!(ev.event_type, EV_KEY);
        assert_eq!(ev.code, 116);
        assert_eq!(ev.value, 1);
    }

    #[test]
    fn test_parse_event_keyup_m7350_v5() {
        let input = [
            0x57, 0x6c, 0x09, 0x00, 0x1b, 0x15, 0x05, 0x00, 0x01, 0x00, 0x74, 0x00, 0x00, 0x00,
            0x00, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        ];
        assert!(matches!(parse_event(input), Event::KeyUp));
        let ev = parse_key_event(input);
        assert_eq!(ev.value, 0);
    }

    #[test]
    fn triple_press_fires_on_third_quick_press() {
        let t0 = Instant::now();
        let mut tp = TriplePress::default();
        assert!(!tp.press(t0));
        assert!(!tp.press(t0 + Duration::from_millis(600)));
        assert!(tp.press(t0 + Duration::from_millis(1300)));
        // resets after firing
        assert!(!tp.press(t0 + Duration::from_millis(1900)));
    }

    #[test]
    fn slow_presses_do_not_count_together() {
        let t0 = Instant::now();
        let mut tp = TriplePress::default();
        assert!(!tp.press(t0));
        assert!(!tp.press(t0 + Duration::from_millis(2000)));
        assert!(!tp.press(t0 + Duration::from_millis(4000)));
        assert!(!tp.press(t0 + Duration::from_millis(4500)));
        assert!(tp.press(t0 + Duration::from_millis(5000)));
    }
}
