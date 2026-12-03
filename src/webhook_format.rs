use crate::{Error, failure};
use serde::Serialize;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Serialize)]
#[serde(untagged)]
pub(crate) enum Payload {
    Legacy {
        worktree: PathBuf,
        event: &'static str,
        time: u64,
    },
    Session(SessionPayload),
}

#[derive(Serialize)]
pub(crate) struct SessionPayload {
    pub(crate) v: u8,
    pub(crate) bot: String,
    pub(crate) event: &'static str,
    pub(crate) repo: String,
    pub(crate) worktree: PathBuf,
    pub(crate) herdr_pane: Option<String>,
    pub(crate) herdr_workspace: Option<String>,
    pub(crate) session_id: Option<String>,
    pub(crate) turn_id: Option<String>,
    pub(crate) exit_code: Option<u8>,
    pub(crate) time: u64,
}

pub(crate) struct Encoded {
    pub(crate) authorization: String,
    pub(crate) body: Vec<u8>,
    pub(crate) timeout: std::time::Duration,
    pub(crate) expected_status: Option<u16>,
}

pub(crate) fn timestamp() -> Result<u64, Error> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .map_err(|_| failure("clock is unavailable"))
}

impl Payload {
    pub(crate) fn encode(&self, token: &str) -> Result<Encoded, Error> {
        if token.is_empty() || !token.bytes().all(|byte| byte.is_ascii_graphic()) {
            return Err(failure("invalid webhook token"));
        }
        let body = serde_json::to_vec(self).map_err(|_| failure("payload encoding failed"))?;
        if matches!(self, Self::Session(_)) && body.len() > 1024 {
            return Err(failure("webhook payload is too large"));
        }
        Ok(Encoded {
            authorization: format!("Bearer {token}"),
            body,
            timeout: std::time::Duration::from_secs(if matches!(self, Self::Session(_)) {
                2
            } else {
                3
            }),
            expected_status: matches!(self, Self::Session(_)).then_some(200),
        })
    }
}
