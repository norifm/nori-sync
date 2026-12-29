//! The server's settings, from environment variables.

use std::net::IpAddr;
use std::path::PathBuf;
use std::time::Duration;

use nori_sync_room::{Access, Limits};

pub struct Config {
    pub bind: IpAddr,
    pub port: u16,
    /// Where rooms with something stored keep their file.
    pub data: PathBuf,
    /// Behind a reverse proxy: the client's address is the last `X-Forwarded-For` entry.
    pub trust_proxy: bool,
    pub app_link_fingerprints: Vec<String>,
    /// The Android apps app links open; none: nori's.
    pub app_link_packages: Vec<String>,
    /// Writes a line for each event a room handles, for the conformance suite.
    pub debug_events: bool,
    pub limits: Limits,
    pub jam_writer_limits: Limits,
    pub access: Access,
    pub jam_audio: bool,
    pub music: Option<std::sync::Arc<crate::music::Music>>,
    /// How long a jam's member may be silent before the server asks whether it is still there.
    pub quiet: Duration,
    /// Frames larger than this end the connection before a room sees them.
    pub max_websocket_message: usize,
}

impl Config {
    pub fn from_env(var: impl Fn(&str) -> Option<String>) -> Result<Config, String> {
        let parse = |name: &str, default: &str| var(name).unwrap_or_else(|| default.to_string());
        let switch = |name: &str| matches!(var(name).as_deref(), Some("1" | "true" | "yes"));
        let limits = Limits::from_vars(&var)?;
        let access = Access::from_vars(&var)?;
        let jam_audio = var("NORI_SYNC_JAM_AUDIO").as_deref() == Some("true");
        if jam_audio && !matches!(access, Access::Key(_)) {
            return Err("NORI_SYNC_JAM_AUDIO=true requires NORI_SYNC_AUTH_HASH".into());
        }
        // Each listener needs its own sealed reply for each 256 KiB range.
        // Leave an explicit operator limit and unauthenticated listeners alone.
        let mut jam_writer_limits = limits.clone();
        if jam_audio && var("NORI_SYNC_FRAMES_PER_MINUTE").is_none() {
            jam_writer_limits.frames_per_minute = 2_400;
        }
        let quiet = parse("NORI_SYNC_QUIET_SECONDS", "100").trim().parse().ok().filter(|s| (1..=86_400).contains(s));
        Ok(Config {
            bind: parse("NORI_SYNC_BIND", "0.0.0.0").parse().map_err(|_| "NORI_SYNC_BIND is not an IP address")?,
            port: parse("NORI_SYNC_PORT", "8080").parse().map_err(|_| "NORI_SYNC_PORT is not a port")?,
            data: PathBuf::from(parse("NORI_SYNC_DATA", "data")),
            trust_proxy: switch("NORI_SYNC_TRUST_PROXY"),
            app_link_fingerprints: nori_sync_room::setting_list(&parse("NORI_SYNC_APP_LINK_FINGERPRINTS", "")),
            app_link_packages: nori_sync_room::setting_list(&parse("NORI_SYNC_APP_LINK_PACKAGES", "")),
            debug_events: switch("NORI_SYNC_DEBUG_EVENTS"),
            quiet: Duration::from_secs(quiet.ok_or("NORI_SYNC_QUIET_SECONDS is not a number of seconds from 1 to 86400")?),
            max_websocket_message: limits.largest_frame().max(1 << 20),
            limits,
            jam_writer_limits,
            access,
            jam_audio,
            music: if jam_audio { crate::music::Music::from_env(&var)?.map(std::sync::Arc::new) } else { None },
        })
    }
}
