//! Defaults for an isolated loopback server backed by a test directory.

use flick_remote::server::{STREAM_WAIT, ServerConfig, Sources};
use std::path::Path;

pub fn config(name: &str, token: &str, state: &Path, sources: Sources) -> ServerConfig {
    ServerConfig {
        bind: "127.0.0.1:0".parse().unwrap(),
        token: token.to_owned(),
        name: name.into(),
        sources,
        poster_cache: None,
        state_dir: state.to_owned(),
        ffmpeg: Some(state.join("no-ffmpeg")),
        max_transcodes: 1,
        transfers: None,
        stream_wait: STREAM_WAIT,
        pairing: None,
        advertise_hardware: true,
        web: None,
        https: None,
    }
}
