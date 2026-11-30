use crate::webhook_format::{Payload, SessionPayload, timestamp};
use crate::{Error, failure};
use clap::{Args, ValueEnum};
use serde::Deserialize;
use std::io::Read;
use std::path::PathBuf;

#[derive(Clone, Copy, ValueEnum)]
pub enum Source {
    Codex,
    Claude,
    Herdr,
}

#[derive(Args)]
pub struct SessionEndArgs {
    #[arg(long, value_enum)]
    pub source: Source,
    #[arg(long)]
    pub event: Option<String>,
    #[arg(long)]
    pub worktree: Option<PathBuf>,
    #[arg(long)]
    pub exit_code: Option<u8>,
    pub notification: Option<String>,
}

#[derive(Deserialize)]
struct NativeEvent {
    cwd: PathBuf,
    hook_event_name: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    session_id: Option<serde_json::Value>,
    turn_id: Option<serde_json::Value>,
}

struct Routing {
    bot: String,
    cache: PathBuf,
    herdr_pane: Option<String>,
    herdr_workspace: Option<String>,
}

pub(crate) fn run(args: SessionEndArgs) -> Result<(), Error> {
    let Some(name) = std::env::var_os("AGENT_SESSION_HOOK_WEBHOOK") else {
        return Ok(());
    };
    if name.is_empty() {
        return Ok(());
    }
    let name = name
        .to_str()
        .ok_or_else(|| failure("invalid webhook name"))?;
    let source = crate::secrets::configured_source(name)?;
    let versioned = matches!(args.source, Source::Codex)
        || (matches!(args.source, Source::Herdr)
            && args.event.as_deref() == Some("exited")
            && args.exit_code.is_some_and(|code| code != 0));
    let environment = |key| -> Result<Option<String>, Error> {
        if !versioned {
            return Ok(None);
        }
        match std::env::var(key) {
            Ok(value) => metadata(Some(value)),
            Err(std::env::VarError::NotPresent) => Ok(None),
            Err(_) => Err(failure("invalid session metadata")),
        }
    };
    let routing = Routing {
        bot: name.to_owned(),
        cache: PathBuf::from(
            std::env::var_os("HOME").ok_or_else(|| failure("absolute HOME is required"))?,
        )
        .join("Library/Caches/agent-session-hook"),
        herdr_pane: environment("HERDR_PANE_ID")?,
        herdr_workspace: environment("HERDR_WORKSPACE_ID")?,
    };
    deliver(args, std::io::stdin(), &routing, || source.resolve())
}

fn deliver(
    args: SessionEndArgs,
    input: impl Read,
    routing: &Routing,
    credentials: impl FnOnce() -> Result<crate::secrets::Credentials, Error>,
) -> Result<(), Error> {
    let started = std::time::Instant::now();
    let Some(payload) = payload(args, input, routing)? else {
        return Ok(());
    };
    let pending = match &payload {
        Payload::Session(session) if session.event != "crashed" => {
            let Some(pending) = crate::debounce::acquire(&routing.cache, session)? else {
                return Ok(());
            };
            Some(pending)
        }
        _ => None,
    };
    let credentials = credentials()?;
    let mut request = payload.encode(&credentials.token)?;
    request.timeout = request.timeout.saturating_sub(started.elapsed());
    if request.timeout.is_zero() {
        return Err(failure("webhook delivery deadline exceeded"));
    }
    crate::http_client::send(&credentials.url, &request)?;
    if let Some(pending) = pending {
        pending.sent(timestamp()?)?;
    }
    Ok(())
}

fn payload(
    args: SessionEndArgs,
    input: impl Read,
    routing: &Routing,
) -> Result<Option<Payload>, Error> {
    let (worktree, event, session_id, turn_id, versioned) = match args.source {
        Source::Herdr => {
            if args.notification.is_some() {
                return Err(failure("unexpected herdr input"));
            }
            let event = match (args.event.as_deref(), args.exit_code) {
                (Some("done"), None) => "done",
                (Some("exited"), None) => "exited",
                (Some("exited"), Some(0)) => return Ok(None),
                (Some("exited"), Some(_)) => "crashed",
                _ => {
                    return Err(failure(
                        "herdr requires done or exited with a valid exit code",
                    ));
                }
            };
            (
                args.worktree
                    .ok_or_else(|| failure("herdr requires a worktree"))?,
                event,
                None,
                None,
                event == "crashed",
            )
        }
        Source::Codex | Source::Claude => {
            if args.event.is_some() || args.worktree.is_some() || args.exit_code.is_some() {
                return Err(failure("native hooks require their original input"));
            }
            let native: NativeEvent = if let Some(input) = args.notification {
                if !matches!(args.source, Source::Codex) {
                    return Err(failure("Claude requires stdin input"));
                }
                if input.len() > 1_048_576 {
                    return Err(failure("hook input is too large"));
                }
                serde_json::from_str(&input).map_err(|_| failure("invalid hook input"))?
            } else {
                NativeEvent::deserialize(&mut serde_json::Deserializer::from_reader(
                    input.take(1_048_576),
                ))
                .map_err(|_| failure("invalid hook input"))?
            };
            let event = match (
                args.source,
                native.hook_event_name.as_deref(),
                native.kind.as_deref(),
            ) {
                (Source::Codex, Some("Stop"), None)
                | (Source::Codex, None, Some("agent-turn-complete")) => "turn_ended",
                (Source::Codex, Some("SessionEnd"), None) => "session_ended",
                (Source::Codex, Some("PermissionRequest"), None) => "approval_requested",
                (Source::Claude, Some("Stop"), None) => "Stop",
                (Source::Claude, Some("Notification"), None) => "Notification",
                _ => return Err(failure("unsupported hook event")),
            };
            (
                native.cwd,
                event,
                if matches!(args.source, Source::Codex) {
                    identifier(native.session_id)?
                } else {
                    None
                },
                if matches!(args.source, Source::Codex) {
                    identifier(native.turn_id)?
                } else {
                    None
                },
                matches!(args.source, Source::Codex),
            )
        }
    };
    let worktree = crate::worktree::resolve(worktree)?;
    let time = timestamp()?;
    if !versioned {
        return Ok(Some(Payload::Legacy {
            worktree,
            event,
            time,
        }));
    }
    Ok(Some(Payload::Session(SessionPayload {
        v: 1,
        bot: routing.bot.clone(),
        event,
        repo: crate::worktree::repository_name(&worktree)?,
        worktree,
        herdr_pane: routing.herdr_pane.clone(),
        herdr_workspace: routing.herdr_workspace.clone(),
        session_id: metadata(session_id)?,
        turn_id: metadata(turn_id)?,
        exit_code: args.exit_code,
        time,
    })))
}

fn identifier(value: Option<serde_json::Value>) -> Result<Option<String>, Error> {
    serde_json::from_value(value.unwrap_or(serde_json::Value::Null))
        .map_err(|_| failure("invalid session metadata"))
}

fn metadata(value: Option<String>) -> Result<Option<String>, Error> {
    match value.filter(|value| !value.is_empty()) {
        Some(value) if value.len() > 128 || value.chars().any(char::is_control) => {
            Err(failure("invalid session metadata"))
        }
        value => Ok(value),
    }
}

#[cfg(test)]
mod tests;
