//! Remote library over Tailscale: one Flick serves its library, another plays
//! from it. See `docs/REMOTE.md`.
//!
//! The crate is independent of GPUI and libmpv.
//!
//! - `protocol`, `bind` and `auth::token_matches` define the shared contract.
//! - `ids`, `auth`, `library`, `server` are the server core.
//! - `transcode`, `hls` are the quality tiers.
//! - `pairing` holds six-digit pairing codes and the rate limit of the
//!   routes without a token; `hardware` reads this machine's Wake-on-LAN
//!   addresses; `cache` caps what the state folder keeps.
//! - `web` lets pages on allowed origins use the server from a browser
//!   (CORS and watch tickets); `tls` adds HTTPS on the same port for them.

/// The computer's friendly name on macOS, else the host name.
pub fn computer_name() -> String {
    let run = |program: &str, args: &[&str]| {
        std::process::Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .ok()
            .filter(|output| output.status.success())
            .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
            .filter(|name| !name.is_empty())
    };
    let name = if cfg!(target_os = "macos") {
        run("scutil", &["--get", "ComputerName"])
    } else {
        None
    };
    name.or_else(|| run("hostname", &[]))
        .or_else(|| std::env::var("HOSTNAME").ok())
        .or_else(|| std::env::var("COMPUTERNAME").ok())
        .unwrap_or_else(|| "Flick".to_owned())
}

pub mod auth;
pub mod bind;
pub mod cache;
pub mod hardware;
pub mod hls;
pub mod ids;
pub mod library;
pub mod pairing;
pub mod protocol;
pub mod server;
pub mod tls;
pub mod transcode;
pub mod transfers;
pub mod web;
