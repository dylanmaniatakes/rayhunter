//! Turning the Orbic RC400L WiFi radio (hotspot) on and off at runtime.
//!
//! The vendor's `wland` daemon reads `<wlan><Feature><state>` from
//! `/usrdata/data/usr/wlan/wlan_conf_6174.xml` when it starts, and
//! `cpe_daemon` respawns `wland` when it exits. Flipping that state and
//! killing `wland` therefore powers the AP up or down without a reboot
//! (`state` 1 = on, 0 = off; the file's two `Basic_*` blocks only select the
//! 2.4 GHz / 5 GHz band settings, not whether WiFi is on).

use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use log::{info, warn};
use tokio::process::Command;

/// How long the dashboard shows the WiFi on/off confirmation.
/// The Menu button also opens the stock Qt menu, which covers the dashboard
/// until the user dismisses it, so keep the notice around long enough to be
/// seen after the stock page goes away.
const TOGGLE_NOTICE: Duration = Duration::from_secs(20);

static LAST_TOGGLE: OnceLock<Mutex<Option<(bool, Instant)>>> = OnceLock::new();

/// Remember the last toggle so the on-device display can confirm it.
fn remember_toggle(enabled: bool) {
    let lock = LAST_TOGGLE.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = lock.lock() {
        *guard = Some((enabled, Instant::now()));
    }
}

/// The most recent WiFi toggle if it happened within the notice window:
/// `Some(enabled)` with `enabled == true` meaning the radio was turned on.
pub fn latest_toggle_notice() -> Option<bool> {
    let lock = LAST_TOGGLE.get_or_init(|| Mutex::new(None));
    let guard = lock.lock().ok()?;
    let (enabled, at) = (*guard)?;
    if at.elapsed() <= TOGGLE_NOTICE {
        Some(enabled)
    } else {
        None
    }
}

/// Config file read by the vendor's WiFi daemon on the Orbic.
pub const WLAN_CONF_PATH: &str = "/usrdata/data/usr/wlan/wlan_conf_6174.xml";

/// Flip `<wlan><Feature><state>0|1</state>` in `xml`.
///
/// Returns the edited XML and the new state (`true` = radio enabled), or
/// `None` if the feature block is missing or malformed.
pub fn toggle_feature_state(xml: &str) -> Option<(String, bool)> {
    const MARKER: &str = "<wlan><Feature><state>";
    let start = xml.find(MARKER)? + MARKER.len();
    let rest = &xml[start..];
    let end = rest.find("</state>")?;
    let (new, enabled) = match rest[..end].trim() {
        "1" => ("0", false),
        "0" => ("1", true),
        _ => return None,
    };
    let mut out = String::with_capacity(xml.len());
    out.push_str(&xml[..start]);
    out.push_str(new);
    out.push_str(&xml[start + end..]);
    Some((out, enabled))
}

/// Toggle the WiFi radio by rewriting the config and restarting `wland`.
/// Returns the new state (`true` = radio enabled).
pub async fn toggle_wifi_radio(path: &str) -> Result<bool, String> {
    let xml = tokio::fs::read_to_string(path)
        .await
        .map_err(|e| format!("read {path}: {e}"))?;
    let (new_xml, enabled) =
        toggle_feature_state(&xml).ok_or_else(|| format!("no <wlan><Feature><state> in {path}"))?;

    let tmp = format!("{path}.tmp");
    tokio::fs::write(&tmp, new_xml.as_bytes())
        .await
        .map_err(|e| format!("write {tmp}: {e}"))?;
    tokio::fs::rename(&tmp, path)
        .await
        .map_err(|e| format!("rename {tmp}: {e}"))?;

    // cpe_daemon respawns wland, which re-reads the config and starts/stops the AP.
    // If wland is mid-restart killall may not find it, so retry briefly.
    let mut signalled = false;
    for _ in 0..5 {
        match Command::new("killall").arg("wland").status().await {
            Ok(status) if status.success() => {
                signalled = true;
                break;
            }
            Ok(_) | Err(_) => tokio::time::sleep(Duration::from_millis(300)).await,
        }
    }
    if signalled {
        info!("WiFi radio toggled: enabled={enabled}");
    } else {
        warn!("could not signal wland to restart; config now enabled={enabled}");
    }
    remember_toggle(enabled);
    Ok(enabled)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "<wlan><Feature><state>1</state><work_mode>3</work_mode></Feature>\
<Basic_0><state>0</state></Basic_0><Basic_1><state>1</state></Basic_1></wlan>";

    #[test]
    fn toggles_feature_state_only() {
        let (off, enabled) = toggle_feature_state(SAMPLE).unwrap();
        assert!(!enabled);
        assert!(off.contains("<wlan><Feature><state>0</state><work_mode>3</work_mode>"));
        // band states untouched
        assert!(off.contains("<Basic_1><state>1</state></Basic_1>"));
        let (on, enabled) = toggle_feature_state(&off).unwrap();
        assert!(enabled);
        assert_eq!(on, SAMPLE);
    }

    #[test]
    fn rejects_missing_block() {
        assert!(toggle_feature_state("<wlan><Basic_0><state>0</state></Basic_0></wlan>").is_none());
    }
}
