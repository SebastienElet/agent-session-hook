use crate::{Error, failure, webhook_format::SessionPayload};
use serde::{Deserialize, Serialize};
use std::collections::hash_map::DefaultHasher;
use std::fs::{File, OpenOptions};
use std::hash::{Hash, Hasher};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

#[derive(Deserialize, Serialize, PartialEq)]
struct Key {
    bot: String,
    session: String,
    event: String,
}

#[derive(Deserialize, Serialize)]
struct State {
    key: Key,
    time: u64,
}

struct LockedFile(File);

impl Drop for LockedFile {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

pub(crate) struct Pending {
    _lock: LockedFile,
    path: PathBuf,
    key: Key,
}

pub(crate) fn acquire(
    directory: &Path,
    payload: &SessionPayload,
) -> Result<Option<Pending>, Error> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(directory)
        .map_err(|_| failure("debounce cache is unavailable"))?;
    let key = Key {
        bot: payload.bot.clone(),
        session: match &payload.session_id {
            Some(id) => format!("session:{id}"),
            None => format!("worktree:{}", payload.worktree.display()),
        },
        event: payload.event.to_owned(),
    };
    let mut hash = DefaultHasher::new();
    (&key.bot, &key.session, &key.event).hash(&mut hash);
    let path = directory.join(format!("{:016x}.json", hash.finish()));
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path.with_extension("lock"))
        .map_err(|_| failure("debounce cache is unavailable"))?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => {
            return Err(failure("webhook delivery is already in progress"));
        }
        Err(_) => return Err(failure("debounce lock is unavailable")),
    }
    let lock = LockedFile(lock);
    match File::open(&path) {
        Ok(file) => {
            let mut bytes = Vec::new();
            file.take(8193)
                .read_to_end(&mut bytes)
                .map_err(|_| failure("debounce state is unavailable"))?;
            if bytes.len() > 8192 {
                return Err(failure("invalid debounce state"));
            }
            let state: State =
                serde_json::from_slice(&bytes).map_err(|_| failure("invalid debounce state"))?;
            if state.key != key {
                return Err(failure("debounce identity mismatch"));
            }
            if payload
                .time
                .checked_sub(state.time)
                .is_some_and(|elapsed| elapsed < 60)
            {
                return Ok(None);
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(failure("debounce state is unavailable")),
    }
    Ok(Some(Pending {
        _lock: lock,
        path,
        key,
    }))
}

impl Pending {
    pub(crate) fn sent(self, time: u64) -> Result<(), Error> {
        let bytes = serde_json::to_vec(&State {
            key: self.key,
            time,
        })
        .map_err(|_| failure("debounce encoding failed"))?;
        let pending = self.path.with_extension("pending");
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&pending)
            .map_err(|_| failure("debounce state is unavailable"))?;
        file.write_all(&bytes)
            .and_then(|()| std::fs::rename(pending, self.path))
            .map_err(|_| failure("debounce state could not be saved"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn payload() -> SessionPayload {
        SessionPayload {
            v: 1,
            bot: "semctx".into(),
            event: "turn_ended",
            repo: "repo".into(),
            worktree: "/repo/worktree".into(),
            herdr_pane: None,
            herdr_workspace: None,
            session_id: Some("session-1".into()),
            turn_id: None,
            exit_code: None,
            time: 100,
        }
    }

    #[test]
    fn expiry_is_not_extended_by_duplicates_and_clock_rollback_allows_delivery() -> TestResult {
        let cache = tempfile::tempdir()?;
        let mut event = payload();
        acquire(cache.path(), &event)?
            .ok_or("first event suppressed")?
            .sent(100)?;
        event.time = 159;
        assert!(acquire(cache.path(), &event)?.is_none());
        event.time = 160;
        assert!(acquire(cache.path(), &event)?.is_some());
        event.time = 99;
        assert!(acquire(cache.path(), &event)?.is_some());
        Ok(())
    }

    #[test]
    fn bot_session_event_and_worktree_fallback_are_isolated() -> TestResult {
        let cache = tempfile::tempdir()?;
        let event = payload();
        acquire(cache.path(), &event)?
            .ok_or("first event suppressed")?
            .sent(100)?;
        for variant in [
            SessionPayload {
                bot: "tooling".into(),
                ..payload()
            },
            SessionPayload {
                session_id: Some("session-2".into()),
                ..payload()
            },
            SessionPayload {
                event: "session_ended",
                ..payload()
            },
            SessionPayload {
                event: "approval_requested",
                ..payload()
            },
            SessionPayload {
                session_id: None,
                ..payload()
            },
        ] {
            acquire(cache.path(), &variant)?
                .ok_or("distinct event suppressed")?
                .sent(100)?;
        }
        let fallback = SessionPayload {
            session_id: None,
            ..payload()
        };
        assert!(acquire(cache.path(), &fallback)?.is_none());
        let other_worktree = SessionPayload {
            worktree: "/repo/other".into(),
            ..fallback
        };
        assert!(acquire(cache.path(), &other_worktree)?.is_some());
        Ok(())
    }

    #[test]
    fn interrupted_attempts_release_the_lock_without_suppressing_the_next_attempt() -> TestResult {
        let cache = tempfile::tempdir()?;
        let pending = acquire(cache.path(), &payload())?.ok_or("first event suppressed")?;
        assert!(acquire(cache.path(), &payload()).is_err());
        drop(pending);
        assert!(acquire(cache.path(), &payload())?.is_some());
        Ok(())
    }

    #[test]
    fn unavailable_corrupt_and_mismatched_state_fail_explicitly() -> TestResult {
        let cache = tempfile::tempdir()?;
        let unavailable = cache.path().join("file");
        std::fs::write(&unavailable, "fixture")?;
        assert!(acquire(&unavailable, &payload()).is_err());
        acquire(cache.path(), &payload())?
            .ok_or("first event suppressed")?
            .sent(100)?;
        let state = std::fs::read_dir(cache.path())?
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .find(|path| path.extension().is_some_and(|ext| ext == "json"))
            .ok_or("missing state")?;
        for contents in [
            "invalid state".to_owned(),
            "x".repeat(8193),
            serde_json::json!({"key":{"bot":"tooling","session":"session:session-1","event":"turn_ended"},"time":100}).to_string(),
        ] {
            std::fs::write(&state, contents)?;
            assert!(acquire(cache.path(), &payload()).is_err());
        }
        Ok(())
    }

    #[test]
    fn locks_and_successful_state_survive_process_boundaries() -> TestResult {
        const CACHE_ENV: &str = "AGENT_SESSION_HOOK_TEST_CACHE";
        if let Some(cache) = std::env::var_os(CACHE_ENV) {
            if std::env::var_os("AGENT_SESSION_HOOK_TEST_LOCKED").is_some() {
                assert!(acquire(Path::new(&cache), &payload()).is_err());
            } else {
                acquire(Path::new(&cache), &payload())?
                    .ok_or("event suppressed")?
                    .sent(100)?;
            }
            return Ok(());
        }
        let cache = tempfile::tempdir()?;
        let pending = acquire(cache.path(), &payload())?.ok_or("first event suppressed")?;
        let child = |locked| -> TestResult {
            let mut command = std::process::Command::new(std::env::current_exe()?);
            command
                .args([
                    "--exact",
                    "debounce::tests::locks_and_successful_state_survive_process_boundaries",
                ])
                .env(CACHE_ENV, cache.path());
            if locked {
                command.env("AGENT_SESSION_HOOK_TEST_LOCKED", "1");
            }
            let output = command.output()?;
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stdout)
            );
            Ok(())
        };
        child(true)?;
        drop(pending);
        child(false)?;
        assert!(acquire(cache.path(), &payload())?.is_none());
        Ok(())
    }
    #[test]
    fn releasing_a_reservation_unlocks_even_when_a_descriptor_was_inherited() -> TestResult {
        let cache = tempfile::tempdir()?;
        let pending = acquire(cache.path(), &payload())?.ok_or("event suppressed")?;
        let inherited = pending._lock.0.try_clone()?;
        drop(pending);
        assert!(acquire(cache.path(), &payload())?.is_some());
        drop(inherited);
        Ok(())
    }
}
