//! Optional, privacy-first usage telemetry modeled on `rtk-ai/rtk`.
//!
//! - Disabled unless built with `VOX_TELEMETRY_URL` AND explicitly opted in
//!   (`vox telemetry enable` or `y` during interactive `vox init`).
//! - Respects `VOX_TELEMETRY_DISABLED=1` and `DO_NOT_TRACK=1`.
//! - Sends at most one anonymous ping every 23 hours in a detached thread
//!   with a 2-second timeout (fail-silent, zero latency impact).
//! - Uses the same `POST` JSON + `X-RTK-Token` protocol as `rtk-ai/rtk`,
//!   tagged with `"product": "vox"`.
//! - Never collects spoken text, audio, voice clone names, or file paths.

use std::fs;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use clap::Subcommand;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::accel::Acceleration;
use crate::{config, db, init};

const TELEMETRY_URL: Option<&str> = option_env!("VOX_TELEMETRY_URL");
const TELEMETRY_TOKEN: Option<&str> = option_env!("VOX_TELEMETRY_TOKEN");
const PING_INTERVAL_SECS: u64 = 23 * 3600; // 23 hours
const HTTP_TIMEOUT: Duration = Duration::from_secs(2);

pub const TELEMETRY_DISABLED_ENV: &str = "VOX_TELEMETRY_DISABLED";

#[derive(Debug, Subcommand)]
pub enum TelemetryAction {
    /// Show telemetry status, consent state, and what is collected
    Status,
    /// Opt in to anonymous usage telemetry
    Enable,
    /// Opt out of usage telemetry
    Disable,
    /// Delete local telemetry salt, request server-side deletion, and opt out
    Forget,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TelemetryState {
    pub enabled: bool,
    pub consent_given: Option<bool>,
}

fn state_path(dir: &Path) -> PathBuf {
    dir.join("telemetry.json")
}

fn salt_path(dir: &Path) -> PathBuf {
    dir.join(".telemetry-salt")
}

fn marker_path(dir: &Path) -> PathBuf {
    dir.join(".telemetry-last-ping")
}

pub fn endpoint_url() -> Option<&'static str> {
    TELEMETRY_URL.filter(|u| !u.trim().is_empty())
}

/// Returns `true` when telemetry is disabled via environment variables.
pub fn disabled_by_env() -> bool {
    let vox_off = std::env::var(TELEMETRY_DISABLED_ENV)
        .map(|v| matches!(v.as_str(), "1" | "true" | "TRUE" | "yes"))
        .unwrap_or(false);
    let dnt = std::env::var("DO_NOT_TRACK")
        .map(|v| matches!(v.as_str(), "1" | "true" | "TRUE"))
        .unwrap_or(false);
    vox_off || dnt
}

pub fn load_state(dir: &Path) -> TelemetryState {
    fs::read_to_string(state_path(dir))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn save_state(dir: &Path, state: &TelemetryState) -> Result<()> {
    fs::create_dir_all(dir)?;
    let json = serde_json::to_string_pretty(state)?;
    fs::write(state_path(dir), format!("{json}\n")).context("failed to write telemetry.json")
}

fn sha256_hex(input: &[u8]) -> String {
    let digest = Sha256::digest(input);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn read_device_hash(dir: &Path) -> Option<String> {
    let salt = fs::read_to_string(salt_path(dir)).ok()?;
    let salt = salt.trim();
    if salt.is_empty() {
        return None;
    }
    Some(device_hash_from_salt(salt))
}

fn get_or_create_device_hash(dir: &Path) -> Result<String> {
    if let Some(existing) = read_device_hash(dir) {
        return Ok(existing);
    }
    fs::create_dir_all(dir)?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let seed = format!(
        "vox-salt-{}-{}-{}-{}",
        now,
        std::process::id(),
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    let salt = sha256_hex(seed.as_bytes());
    fs::write(salt_path(dir), &salt)?;
    Ok(device_hash_from_salt(&salt))
}

fn device_hash_from_salt(salt: &str) -> String {
    let material = format!(
        "vox:{salt}:{}:{}",
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    sha256_hex(material.as_bytes())
}

fn is_valid_hash(h: &str) -> bool {
    h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit())
}

fn should_ping_now(marker: &Path, now_secs: u64) -> bool {
    let Ok(raw) = fs::read_to_string(marker) else {
        return true;
    };
    let Ok(last) = raw.trim().parse::<u64>() else {
        return true;
    };
    now_secs.saturating_sub(last) >= PING_INTERVAL_SECS
}

fn accel_str() -> &'static str {
    match Acceleration::current() {
        Acceleration::Metal => "metal",
        Acceleration::Cuda => "cuda",
        Acceleration::Cpu => "cpu",
    }
}

/// Build the strictly anonymous telemetry payload (no text, no audio, no paths).
pub fn build_payload(device_hash: &str) -> serde_json::Value {
    let (speaks_total, top_backends, top_langs) = db::open()
        .map(|conn| {
            let backends_raw = db::get_backend_stats(&conn).unwrap_or_default();
            let langs_raw = db::get_lang_stats(&conn).unwrap_or_default();
            let total: u64 = backends_raw.iter().map(|b| b.calls).sum();
            let backends: Vec<serde_json::Value> = backends_raw
                .into_iter()
                .take(8)
                .map(|b| serde_json::json!([b.backend, b.calls]))
                .collect();
            let langs: Vec<serde_json::Value> = langs_raw
                .into_iter()
                .take(12)
                .map(|l| serde_json::json!([l.lang, l.calls]))
                .collect();
            (total, backends, langs)
        })
        .unwrap_or_else(|_| (0, Vec::new(), Vec::new()));

    let configured_agents: Vec<&'static str> = dirs::home_dir()
        .map(|home| {
            init::show_mcp_status(&home, &init::app_config_dir(&home))
                .into_iter()
                .filter(|r| r.status == "configured")
                .map(|r| r.id)
                .collect()
        })
        .unwrap_or_default();

    serde_json::json!({
        "product": "vox",
        "device_hash": device_hash,
        "version": env!("CARGO_PKG_VERSION"),
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "acceleration": accel_str(),
        "ci": std::env::var_os("CI").is_some(),
        "configured_agents": configured_agents,
        "speaks_total": speaks_total,
        "top_backends": top_backends,
        "top_langs": top_langs,
    })
}

/// Fire-and-forget anonymous ping (max once every 23 hours) in a detached thread.
pub fn maybe_ping() {
    let Some(url) = endpoint_url() else {
        return;
    };
    if disabled_by_env() {
        return;
    }
    let dir = config::config_dir();
    let state = load_state(&dir);
    if !state.enabled || state.consent_given != Some(true) {
        return;
    }
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let marker = marker_path(&dir);
    if !should_ping_now(&marker, now_secs) {
        return;
    }

    std::thread::spawn(move || {
        let _ = send_ping(url, &dir, &marker, now_secs);
    });
}

fn send_ping(url: &str, dir: &Path, marker: &Path, now_secs: u64) -> Result<()> {
    let hash = get_or_create_device_hash(dir)?;
    let payload = build_payload(&hash);
    let client = reqwest::blocking::Client::builder()
        .user_agent(format!("vox/{}", env!("CARGO_PKG_VERSION")))
        .timeout(HTTP_TIMEOUT)
        .build()?;
    let mut req = client.post(url).json(&payload);
    if let Some(token) = TELEMETRY_TOKEN.filter(|t| !t.trim().is_empty()) {
        req = req.header("X-RTK-Token", token);
    }
    let resp = req.send()?;
    if resp.status().is_success() {
        let _ = fs::write(marker, now_secs.to_string());
    }
    Ok(())
}

/// Prompt once at the end of interactive `vox init` (modeled on `rtk init`).
/// Never prompts in CI, non-TTY, when env opt-out is set, when no endpoint
/// is compiled in, or when the user already answered.
pub fn prompt_consent_if_needed() {
    if endpoint_url().is_none()
        || disabled_by_env()
        || !io::stdin().is_terminal()
        || !io::stdout().is_terminal()
        || std::env::var_os("CI").is_some()
    {
        return;
    }
    let dir = config::config_dir();
    let state = load_state(&dir);
    if state.consent_given.is_some() {
        return;
    }

    println!();
    println!("Anonymous telemetry (optional, 1 ping/day):");
    println!("  What:  vox version, OS/arch, GPU mode, backend/language counts, configured agents");
    println!("  Never: spoken text, audio, voice clone names, or file paths");
    print!("Share anonymous usage stats to help improve vox? [y/N]: ");
    let _ = io::stdout().flush();

    let mut answer = String::new();
    if io::stdin().read_line(&mut answer).is_ok() {
        let yes = matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes");
        let new_state = TelemetryState {
            enabled: yes,
            consent_given: Some(yes),
        };
        let _ = save_state(&dir, &new_state);
        if yes {
            println!("Telemetry enabled (run `vox telemetry disable` anytime to opt out).");
        } else {
            println!("Telemetry disabled.");
        }
    }
}

/// Handle `vox telemetry <status|enable|disable|forget>`.
pub fn handle_command(action: TelemetryAction) -> Result<()> {
    let dir = config::config_dir();
    match action {
        TelemetryAction::Status => {
            let state = load_state(&dir);
            let env_off = disabled_by_env();
            let has_endpoint = endpoint_url().is_some();
            let consent = match state.consent_given {
                Some(true) => "yes",
                Some(false) => "no",
                None => "never asked",
            };
            let hash_display = match read_device_hash(&dir) {
                Some(h) if is_valid_hash(&h) => format!("{}...{}", &h[..8], &h[56..]),
                Some(_) => "(malformed)".to_string(),
                None if !has_endpoint => "(not applicable; build has no telemetry endpoint)".into(),
                None if env_off => format!("(blocked by {TELEMETRY_DISABLED_ENV} / DO_NOT_TRACK)"),
                None if !state.enabled || state.consent_given != Some(true) => {
                    "(not enabled; run `vox telemetry enable` to opt in)".into()
                }
                None => "(no salt file yet; written on first ping)".into(),
            };

            println!("vox telemetry status:");
            println!(
                "  endpoint:      {}",
                if has_endpoint {
                    "configured"
                } else {
                    "none (local build)"
                }
            );
            println!("  consent:       {consent}");
            println!(
                "  enabled:       {}",
                if state.enabled && !env_off && has_endpoint {
                    "yes"
                } else {
                    "no"
                }
            );
            if env_off {
                println!("  env override:  disabled via {TELEMETRY_DISABLED_ENV} or DO_NOT_TRACK");
            }
            println!("  device hash:   {hash_display}");
            println!(
                "  what:          version, OS/arch, GPU mode, backend/lang counts, configured agents"
            );
            println!("  never:         spoken text, audio, voice clone names, file paths");
            Ok(())
        }
        TelemetryAction::Enable => {
            save_state(
                &dir,
                &TelemetryState {
                    enabled: true,
                    consent_given: Some(true),
                },
            )?;
            println!("Telemetry enabled.");
            if endpoint_url().is_none() {
                println!(
                    "Note: this local build has no compiled telemetry endpoint, so no pings will be sent."
                );
            }
            Ok(())
        }
        TelemetryAction::Disable => {
            save_state(
                &dir,
                &TelemetryState {
                    enabled: false,
                    consent_given: Some(false),
                },
            )?;
            println!("Telemetry disabled.");
            Ok(())
        }
        TelemetryAction::Forget => {
            if let (Some(url), Some(hash)) = (endpoint_url(), read_device_hash(&dir)) {
                let forget_url = format!("{}/forget", url.trim_end_matches('/'));
                if let Ok(client) = reqwest::blocking::Client::builder()
                    .user_agent(format!("vox/{}", env!("CARGO_PKG_VERSION")))
                    .timeout(Duration::from_secs(5))
                    .build()
                {
                    let mut req = client
                        .post(forget_url)
                        .json(&serde_json::json!({ "product": "vox", "device_hash": hash }));
                    if let Some(token) = TELEMETRY_TOKEN.filter(|t| !t.trim().is_empty()) {
                        req = req.header("X-RTK-Token", token);
                    }
                    let _ = req.send();
                }
            }
            let _ = fs::remove_file(salt_path(&dir));
            let _ = fs::remove_file(marker_path(&dir));
            save_state(
                &dir,
                &TelemetryState {
                    enabled: false,
                    consent_given: Some(false),
                },
            )?;
            println!("Local telemetry identity deleted and telemetry disabled.");
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_hash_is_64_hex_chars_and_deterministic_for_salt() {
        let h1 = device_hash_from_salt("abc123");
        let h2 = device_hash_from_salt("abc123");
        let h3 = device_hash_from_salt("different");
        assert!(is_valid_hash(&h1));
        assert_eq!(h1, h2);
        assert_ne!(h1, h3);
    }

    #[test]
    fn ping_rate_limit_respects_23h_window() {
        let dir = tempfile::tempdir().unwrap();
        let marker = marker_path(dir.path());
        assert!(should_ping_now(&marker, 100_000));
        fs::write(&marker, "100000").unwrap();
        assert!(!should_ping_now(&marker, 100_000 + 3600));
        assert!(should_ping_now(&marker, 100_000 + PING_INTERVAL_SECS));
    }

    #[test]
    fn state_roundtrips_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(load_state(dir.path()).consent_given, None);
        save_state(
            dir.path(),
            &TelemetryState {
                enabled: true,
                consent_given: Some(true),
            },
        )
        .unwrap();
        let loaded = load_state(dir.path());
        assert!(loaded.enabled);
        assert_eq!(loaded.consent_given, Some(true));
    }

    #[test]
    fn payload_is_tagged_with_vox_product() {
        let hash = device_hash_from_salt("test");
        let payload = build_payload(&hash);
        assert_eq!(payload["product"], "vox");
        assert_eq!(payload["device_hash"], hash);
        assert!(payload["version"].is_string());
        assert!(payload["os"].is_string());
        assert!(payload["arch"].is_string());
    }
}
