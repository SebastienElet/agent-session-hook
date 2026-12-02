use crate::{Error, failure, webhook_format::SessionPayload};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};

pub(crate) struct Pending(PathBuf);

pub(crate) fn pending(
    directory: &Path,
    payload: &SessionPayload,
) -> Result<Option<Pending>, Error> {
    let session = match &payload.session_id {
        Some(id) => format!("session:{id}"),
        None => format!("worktree:{}", payload.worktree.display()),
    };
    let mut hash = DefaultHasher::new();
    (&payload.bot, session, payload.event, &payload.turn_id).hash(&mut hash);
    let path = directory.join(format!("{:016x}.sent", hash.finish()));
    std::fs::create_dir_all(directory).map_err(|_| failure("debounce cache is unavailable"))?;
    match std::fs::read_to_string(&path) {
        Ok(text) => {
            let time = text
                .parse::<u64>()
                .map_err(|_| failure("invalid debounce state"))?;
            if payload
                .time
                .checked_sub(time)
                .is_some_and(|elapsed| elapsed < 60)
            {
                return Ok(None);
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(failure("debounce state is unavailable")),
    }
    Ok(Some(Pending(path)))
}

impl Pending {
    pub(crate) fn sent(self, time: u64) -> Result<(), Error> {
        let temporary = self
            .0
            .with_extension(format!("{}.pending", std::process::id()));
        std::fs::write(&temporary, time.to_string())
            .and_then(|()| std::fs::rename(temporary, self.0))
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
        pending(cache.path(), &event)?
            .ok_or("first event suppressed")?
            .sent(100)?;
        event.time = 159;
        assert!(pending(cache.path(), &event)?.is_none());
        event.time = 160;
        assert!(pending(cache.path(), &event)?.is_some());
        event.time = 99;
        assert!(pending(cache.path(), &event)?.is_some());
        Ok(())
    }

    #[test]
    fn bot_session_event_and_worktree_fallback_are_isolated() -> TestResult {
        let cache = tempfile::tempdir()?;
        pending(cache.path(), &payload())?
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
                session_id: None,
                ..payload()
            },
        ] {
            pending(cache.path(), &variant)?
                .ok_or("distinct event suppressed")?
                .sent(100)?;
        }
        let fallback = SessionPayload {
            session_id: None,
            ..payload()
        };
        assert!(pending(cache.path(), &fallback)?.is_none());
        let other_worktree = SessionPayload {
            worktree: "/repo/other".into(),
            ..fallback
        };
        assert!(pending(cache.path(), &other_worktree)?.is_some());
        Ok(())
    }

    #[test]
    fn unavailable_and_invalid_state_fail_explicitly() -> TestResult {
        let cache = tempfile::tempdir()?;
        let unavailable = cache.path().join("file");
        std::fs::write(&unavailable, "fixture")?;
        assert!(pending(&unavailable, &payload()).is_err());
        let entry = pending(cache.path(), &payload())?.ok_or("first event suppressed")?;
        std::fs::write(&entry.0, "invalid state")?;
        assert_eq!(
            pending(cache.path(), &payload())
                .err()
                .ok_or("invalid state accepted")?
                .to_string(),
            "session-end: invalid debounce state"
        );
        Ok(())
    }

    #[test]
    fn failed_cache_writes_do_not_record_success() -> TestResult {
        let cache = tempfile::tempdir()?;
        let entry = pending(cache.path(), &payload())?.ok_or("first event suppressed")?;
        let path = entry.0.clone();
        std::fs::create_dir(&path)?;
        assert_eq!(
            entry
                .sent(100)
                .err()
                .ok_or("cache write unexpectedly succeeded")?
                .to_string(),
            "session-end: debounce state could not be saved"
        );
        std::fs::remove_dir(path)?;
        assert!(pending(cache.path(), &payload())?.is_some());
        Ok(())
    }
    #[test]
    fn failed_timestamp_publication_preserves_the_previous_success() -> TestResult {
        let cache = tempfile::tempdir()?;
        let mut event = payload();
        pending(cache.path(), &event)?
            .ok_or("first event suppressed")?
            .sent(100)?;
        event.time = 160;
        let entry = pending(cache.path(), &event)?.ok_or("expired event suppressed")?;
        let temporary = entry
            .0
            .with_extension(format!("{}.pending", std::process::id()));
        std::fs::create_dir(temporary)?;
        assert!(entry.sent(160).is_err());
        event.time = 159;
        assert!(pending(cache.path(), &event)?.is_none());
        event.time = 160;
        assert!(pending(cache.path(), &event)?.is_some());
        Ok(())
    }
}
