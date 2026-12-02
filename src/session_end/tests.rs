use super::{SessionEndArgs, Source};
use crate::{Error, secrets::Credentials};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

type TestError = Box<dyn std::error::Error + Send + Sync>;
type TestResult = Result<(), TestError>;
type Received = (String, Value);
const TOKEN: &str = "fixture-private-token";

fn args(source: Source, notification: Option<String>) -> SessionEndArgs {
    SessionEndArgs {
        source,
        event: None,
        worktree: None,
        exit_code: None,
        notification,
    }
}

fn deliver(
    args: SessionEndArgs,
    input: impl Read,
    credentials: impl FnOnce() -> Result<Credentials, Error>,
) -> Result<(), Error> {
    let cache = tempfile::tempdir().map_err(|_| crate::failure("fixture failed"))?;
    super::deliver(
        args,
        input,
        &super::Routing {
            bot: "routine".to_owned(),
            herdr_pane: None,
            herdr_workspace: None,
            cache: cache.path().to_path_buf(),
        },
        credentials,
    )
}

fn repository() -> std::io::Result<tempfile::TempDir> {
    let temporary = tempfile::tempdir()?;
    std::fs::create_dir(temporary.path().join(".git"))?;
    Ok(temporary)
}

fn request(
    stream: TcpStream,
    status: &str,
) -> Result<(String, Value), Box<dyn std::error::Error + Send + Sync>> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut reader = BufReader::new(stream);
    let mut headers = String::new();
    let mut length = 0;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            return Err("incomplete HTTP headers".into());
        }
        if line == "\r\n" {
            break;
        }
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = value.trim().parse::<usize>()?;
        }
        headers.push_str(&line);
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    if status == "silent-body" {
        write!(
            reader.get_mut(),
            "HTTP/1.1 200 OK\r\nContent-Length: 1\r\nConnection: close\r\n\r\n"
        )?;
    }
    if status == "silent" || status == "silent-body" {
        let mut remaining = Vec::new();
        reader.read_to_end(&mut remaining)?;
        return Ok((headers, serde_json::from_slice(&body)?));
    }
    write!(
        reader.get_mut(),
        "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    )?;
    Ok((headers, serde_json::from_slice(&body)?))
}

fn exchange(
    listener: &TcpListener,
    args: SessionEndArgs,
    input: Vec<u8>,
    credentials: Credentials,
    status: &str,
) -> Result<(Result<(), Error>, Option<Received>), TestError> {
    let cache = tempfile::tempdir()?;
    exchange_routed(
        listener,
        args,
        input,
        credentials,
        status,
        super::Routing {
            bot: "routine".into(),
            herdr_pane: None,
            herdr_workspace: None,
            cache: cache.path().into(),
        },
    )
}

fn exchange_routed(
    listener: &TcpListener,
    args: SessionEndArgs,
    input: Vec<u8>,
    credentials: Credentials,
    status: &str,
    routing: super::Routing,
) -> Result<(Result<(), Error>, Option<Received>), TestError> {
    listener.set_nonblocking(true)?;
    let thread = std::thread::spawn(move || {
        super::deliver(args, input.as_slice(), &routing, || Ok(credentials))
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(8);
    let received = loop {
        match listener.accept() {
            Ok((stream, _)) => break Some(request(stream, status)?),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                if thread.is_finished() {
                    break None;
                }
                if std::time::Instant::now() >= deadline {
                    return Err("delivery did not terminate".into());
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => return Err(error.into()),
        }
    };
    let result = thread.join().map_err(|_| "delivery panicked")?;
    assert_eq!(
        listener.accept().err().ok_or("duplicate webhook")?.kind(),
        std::io::ErrorKind::WouldBlock
    );
    Ok((result, received))
}

fn credentials(listener: &TcpListener) -> std::io::Result<Credentials> {
    Ok(Credentials {
        url: format!("http://{}/private-fixture-url", listener.local_addr()?),
        token: TOKEN.to_owned(),
    })
}

#[test]
fn native_sources_and_herdr_post_only_git_root_event_and_time() -> TestResult {
    for (source, event, notify) in [
        (Source::Codex, "Stop", true),
        (Source::Codex, "Stop", false),
        (Source::Claude, "Stop", false),
        (Source::Claude, "Notification", false),
        (Source::Herdr, "done", false),
        (Source::Herdr, "exited", false),
    ] {
        let repository = repository()?;
        let nested = repository.path().join("nested");
        std::fs::create_dir(&nested)?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let before = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        let input = if notify {
            json!({"type":"agent-turn-complete","cwd":nested,"last-assistant-message":"private session"})
        } else {
            json!({"hook_event_name":event,"cwd":nested,"message":"private notification","last_assistant_message":"private session","transcript_path":"/private/transcript"})
        }.to_string();
        let mut args = args(source, notify.then_some(input.clone()));
        if matches!(source, Source::Herdr) {
            args.event = Some(event.to_owned());
            args.worktree = Some(nested);
        }
        let (result, received) = exchange(
            &listener,
            args,
            input.into_bytes(),
            credentials(&listener)?,
            if matches!(source, Source::Codex) {
                "200 OK"
            } else {
                "204 No Content"
            },
        )?;
        result?;
        let (headers, body) = received.ok_or("webhook was not received")?;
        assert!(headers.starts_with("POST /private-fixture-url HTTP/1.1\r\n"));
        let headers = headers.to_ascii_lowercase();
        assert!(headers.contains(&format!("authorization: bearer {TOKEN}\r\n")));
        assert!(headers.contains("content-type: application/json\r\n"));
        let timestamp = body
            .get("time")
            .and_then(Value::as_u64)
            .ok_or("missing timestamp")?;
        assert!(
            timestamp >= before
                && timestamp <= SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs()
        );
        let expected = if matches!(source, Source::Codex) {
            json!({"v":1,"bot":"routine","repo":repository.path().file_name().ok_or("missing name")?.to_str(),
                "worktree":repository.path().canonicalize()?,"event":"turn_ended","time":timestamp,
                "herdr_pane":null,"herdr_workspace":null,"session_id":null,"turn_id":null,"exit_code":null})
        } else {
            json!({"worktree":repository.path().canonicalize()?,"event":event,"time":timestamp})
        };
        assert_eq!(body, expected);
    }
    Ok(())
}

#[test]
fn invalid_input_and_credentials_do_not_send_or_leak() -> TestResult {
    for case in [
        "empty-token",
        "header-injection",
        "insecure-url",
        "invalid-url",
        "fragment",
        "userinfo",
        "malformed-input",
        "unsupported-event",
        "relative-worktree",
        "missing-worktree",
        "non-repository",
        "wrong-shape",
        "oversized-input",
        "claude-notify",
        "native-flags",
        "herdr-missing-event",
        "herdr-missing-worktree",
        "herdr-notify",
    ] {
        let repository = repository()?;
        let outside = tempfile::tempdir()?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let mut credentials = credentials(&listener)?;
        let mut input = json!({"hook_event_name":"Stop","cwd":repository.path()}).to_string();
        let mut args = args(Source::Codex, None);
        match case {
            "empty-token" => credentials.token.clear(),
            "header-injection" => credentials.token = "private\r\nInjected: credential".to_owned(),
            "insecure-url" => credentials.url = "http://example.invalid/private".to_owned(),
            "invalid-url" => credentials.url = "private-invalid-url".to_owned(),
            "fragment" => credentials.url.push_str("#private"),
            "userinfo" => credentials.url = format!("http://private@{}/", listener.local_addr()?),
            "malformed-input" => input = "private malformed input".to_owned(),
            "unsupported-event" => {
                input = json!({"hook_event_name":"PreToolUse","cwd":repository.path()}).to_string()
            }
            "relative-worktree" => {
                input = json!({"hook_event_name":"Stop","cwd":"relative"}).to_string()
            }
            "missing-worktree" => {
                input = json!({"hook_event_name":"Stop","cwd":repository.path().join("missing")})
                    .to_string()
            }
            "non-repository" => {
                input = json!({"hook_event_name":"Stop","cwd":outside.path()}).to_string()
            }
            "wrong-shape" => {
                input = json!({"hook_event_name":{},"cwd":repository.path()}).to_string()
            }
            "oversized-input" => input = "x".repeat(1_048_577),
            "claude-notify" => {
                args.source = Source::Claude;
                args.notification = Some(input.clone());
            }
            "native-flags" => args.event = Some("Stop".to_owned()),
            "herdr-missing-event" => {
                args.source = Source::Herdr;
                args.worktree = Some(repository.path().to_path_buf());
            }
            "herdr-missing-worktree" => {
                args.source = Source::Herdr;
                args.event = Some("done".to_owned());
            }
            "herdr-notify" => {
                args.source = Source::Herdr;
                args.notification = Some(input.clone());
            }
            _ => return Err("unknown case".into()),
        }
        let (result, received) = exchange(
            &listener,
            args,
            input.into_bytes(),
            credentials,
            "204 No Content",
        )?;
        let error = result.err().ok_or(format!("accepted {case}"))?.to_string();
        assert!(received.is_none(), "sent {case}");
        assert!(error.starts_with("session-end:"));
        assert!(!error.contains("private"));
        assert!(!error.contains(TOKEN));
    }
    Ok(())
}

#[test]
fn credential_failure_is_reported_before_delivery() -> TestResult {
    let repository = repository()?;
    let input = json!({"hook_event_name":"Stop","cwd":repository.path()}).to_string();
    let result = deliver(args(Source::Codex, Some(input)), std::io::empty(), || {
        Err(crate::failure("keychain lookup failed"))
    });
    assert_eq!(
        result.err().ok_or("missing error")?.to_string(),
        "session-end: keychain lookup failed"
    );
    Ok(())
}

#[test]
fn http_errors_and_redirects_are_private_without_retries() -> TestResult {
    for status in [
        "401 Unauthorized",
        "429 Too Many Requests",
        "500 Internal Server Error",
        "302 Found",
    ] {
        let repository = repository()?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let target = TcpListener::bind("127.0.0.1:0")?;
        target.set_nonblocking(true)?;
        let status = format!(
            "{status}\r\nLocation: http://{}/private-redirect",
            target.local_addr()?
        );
        let input = json!({"hook_event_name":"Stop","cwd":repository.path()}).to_string();
        let (result, received) = exchange(
            &listener,
            args(Source::Codex, Some(input)),
            Vec::new(),
            credentials(&listener)?,
            &status,
        )?;
        assert!(received.is_some());
        let error = result.err().ok_or("HTTP failure accepted")?.to_string();
        assert_eq!(error, "session-end: webhook rejected delivery");
        assert_eq!(
            target.accept().err().ok_or("redirect followed")?.kind(),
            std::io::ErrorKind::WouldBlock
        );
    }
    Ok(())
}

#[test]
fn stalled_and_unavailable_http_fail_privately() -> TestResult {
    let repository = repository()?;
    let input = json!({"hook_event_name":"Stop","cwd":repository.path()}).to_string();
    for status in ["silent", "silent-body"] {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let started = std::time::Instant::now();
        let (result, received) = exchange(
            &listener,
            args(Source::Codex, Some(input.clone())),
            Vec::new(),
            credentials(&listener)?,
            status,
        )?;
        assert!(received.is_some());
        assert_eq!(
            result.err().ok_or("stall accepted")?.to_string(),
            "session-end: webhook delivery failed"
        );
        assert!(started.elapsed() >= Duration::from_millis(1800));
        assert!(started.elapsed() < Duration::from_secs(3));
        let credentials = credentials(&listener)?;
        drop(listener);
        let result = deliver(
            args(Source::Codex, Some(input.clone())),
            std::io::empty(),
            || Ok(credentials),
        );
        assert_eq!(
            result.err().ok_or("unavailable HTTP accepted")?.to_string(),
            "session-end: webhook delivery failed"
        );
    }
    Ok(())
}

#[test]
fn environment_proxies_do_not_receive_webhooks() -> TestResult {
    if std::env::var_os("AGENT_SESSION_HOOK_PROXY_TEST").is_some() {
        let repository = repository()?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let input = json!({"hook_event_name":"Stop","cwd":repository.path()}).to_string();
        let (result, received) = exchange(
            &listener,
            args(Source::Codex, Some(input)),
            Vec::new(),
            credentials(&listener)?,
            "200 OK",
        )?;
        result?;
        assert!(received.is_some());
        return Ok(());
    }
    let proxy = TcpListener::bind("127.0.0.1:0")?;
    proxy.set_nonblocking(true)?;
    let proxy_url = format!("http://{}", proxy.local_addr()?);
    let output = std::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "session_end::tests::environment_proxies_do_not_receive_webhooks",
        ])
        .env("AGENT_SESSION_HOOK_PROXY_TEST", "1")
        .env("http_proxy", &proxy_url)
        .env("https_proxy", &proxy_url)
        .env("HTTP_PROXY", &proxy_url)
        .env("HTTPS_PROXY", &proxy_url)
        .env("ALL_PROXY", &proxy_url)
        .env("all_proxy", &proxy_url)
        .env("NO_PROXY", "")
        .env("no_proxy", "")
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert_eq!(
        proxy.accept().err().ok_or("proxy received webhook")?.kind(),
        std::io::ErrorKind::WouldBlock
    );
    Ok(())
}

#[test]
fn codex_stop_posts_versioned_metadata_without_session_text() -> TestResult {
    let repository = repository()?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let input = json!({
        "hook_event_name":"Stop", "cwd":repository.path(),
        "session_id":"session-1", "turn_id":"turn-1",
        "prompt":"private prompt", "last_assistant_message":"private session",
        "tool_input":{"secret":"private input"}, "transcript_path":"/private/transcript"
    });
    let (result, received) = exchange(
        &listener,
        args(Source::Codex, None),
        input.to_string().into_bytes(),
        credentials(&listener)?,
        "200 OK",
    )?;
    result?;
    let (_, body) = received.ok_or("webhook was not received")?;
    assert_eq!(body["event"], "turn_ended");
    assert_eq!(body["v"], 1);
    assert_eq!(body["bot"], "routine");
    assert_eq!(body["session_id"], "session-1");
    assert_eq!(body["turn_id"], "turn-1");
    assert!(body["exit_code"].is_null());
    assert!(body.to_string().len() <= 1024);
    assert!(!body.to_string().contains("private session"));
    assert!(!body.to_string().contains("private prompt"));
    assert_eq!(body.as_object().ok_or("invalid payload")?.len(), 11);
    Ok(())
}

#[test]
fn codex_lifecycle_and_crashes_have_distinct_events() -> TestResult {
    let repository = repository()?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let input = json!({"hook_event_name":"SessionEnd","cwd":repository.path()});
    let (result, received) = exchange(
        &listener,
        args(Source::Codex, None),
        input.to_string().into_bytes(),
        credentials(&listener)?,
        "200 OK",
    )?;
    result?;
    assert_eq!(
        received.ok_or("missing lifecycle event")?.1["event"],
        "session_ended"
    );
    for exit_code in [0, 1, 137] {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let mut arguments = args(Source::Herdr, None);
        arguments.event = Some("exited".into());
        arguments.worktree = Some(repository.path().to_path_buf());
        arguments.exit_code = Some(exit_code);
        let (result, received) = exchange(
            &listener,
            arguments,
            Vec::new(),
            credentials(&listener)?,
            "200 OK",
        )?;
        result?;
        if exit_code == 0 {
            assert!(received.is_none());
        } else {
            let body = received.ok_or("missing crash")?.1;
            assert_eq!(body["event"], "crashed");
            assert_eq!(body["exit_code"], exit_code);
        }
    }
    Ok(())
}

#[test]
fn duplicate_stops_do_not_resolve_credentials_or_send_again() -> TestResult {
    let repository = repository()?;
    let cache = tempfile::tempdir()?;
    let routing = super::Routing {
        bot: "routine".into(),
        herdr_pane: Some("w85:p1".into()),
        herdr_workspace: Some("w85".into()),
        cache: cache.path().to_path_buf(),
    };
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let input = json!({"hook_event_name":"Stop","cwd":repository.path(),"session_id":"session-1"})
        .to_string();
    let (result, received) = exchange_routed(
        &listener,
        args(Source::Codex, None),
        input.clone().into_bytes(),
        credentials(&listener)?,
        "200 OK",
        super::Routing {
            bot: routing.bot.clone(),
            herdr_pane: routing.herdr_pane.clone(),
            herdr_workspace: routing.herdr_workspace.clone(),
            cache: routing.cache.clone(),
        },
    )?;
    result?;
    let (_, body) = received.ok_or("missing first event")?;
    assert_eq!(body["herdr_pane"], "w85:p1");
    assert_eq!(body["herdr_workspace"], "w85");
    super::deliver(
        args(Source::Codex, Some(input)),
        std::io::empty(),
        &routing,
        || Err(crate::failure("duplicate resolved credentials")),
    )?;
    listener.set_nonblocking(true)?;
    assert!(listener.accept().is_err());
    Ok(())
}

#[test]
fn codex_requires_run_started_status_and_a_two_second_timeout() -> TestResult {
    let repository = repository()?;
    let input = json!({"hook_event_name":"Stop","cwd":repository.path()}).to_string();
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let (result, _) = exchange(
        &listener,
        args(Source::Codex, Some(input.clone())),
        Vec::new(),
        credentials(&listener)?,
        "204 No Content",
    )?;
    assert!(result.is_err(), "only HTTP 200 starts a bot run");
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let started = std::time::Instant::now();
    let (result, _) = exchange(
        &listener,
        args(Source::Codex, Some(input)),
        Vec::new(),
        credentials(&listener)?,
        "silent",
    )?;
    assert!(result.is_err());
    assert!(started.elapsed() < Duration::from_secs(3));
    Ok(())
}

#[test]
fn failed_requests_can_be_attempted_again_and_crashes_always_send() -> TestResult {
    let repository = repository()?;
    let cache = tempfile::tempdir()?;
    let unavailable_cache = cache.path().join("file");
    std::fs::write(&unavailable_cache, "fixture")?;
    for (event, status, expected_success, expected_request) in [
        ("Stop", "401 Unauthorized", false, true),
        ("Stop", "200 OK", true, true),
        ("Stop", "200 OK", true, false),
        ("SessionEnd", "200 OK", true, true),
        ("crashed", "200 OK", true, true),
        ("crashed", "200 OK", true, true),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let routing = super::Routing {
            bot: "routine".into(),
            herdr_pane: None,
            herdr_workspace: None,
            cache: if event == "crashed" {
                unavailable_cache.clone()
            } else {
                cache.path().into()
            },
        };
        let mut arguments = args(Source::Codex, None);
        if event == "crashed" {
            arguments.source = Source::Herdr;
            arguments.event = Some("exited".into());
            arguments.worktree = Some(repository.path().into());
            arguments.exit_code = Some(137);
        }
        let input =
            json!({"hook_event_name":event,"cwd":repository.path(),"session_id":"session-1"})
                .to_string()
                .into_bytes();
        let (result, received) = exchange_routed(
            &listener,
            arguments,
            input,
            credentials(&listener)?,
            status,
            routing,
        )?;
        assert_eq!(result.is_ok(), expected_success, "{event}");
        assert_eq!(received.is_some(), expected_request, "{event}");
    }
    Ok(())
}

#[test]
fn large_payloads_and_invalid_cache_do_not_send_or_leak() -> TestResult {
    let repository = repository()?;
    let cache = tempfile::tempdir()?;
    let invalid_cache = cache.path().join("file");
    std::fs::write(&invalid_cache, "fixture")?;
    let long_worktree = repository
        .path()
        .join("r".repeat(200))
        .join("r".repeat(200))
        .join("r".repeat(200))
        .join("r".repeat(200));
    std::fs::create_dir_all(long_worktree.join(".git"))?;
    for (session_id, cache, worktree, expected_error) in [
        (
            "private".repeat(200),
            cache.path(),
            repository.path(),
            "session-end: invalid session metadata",
        ),
        (
            "session-1".into(),
            invalid_cache.as_path(),
            repository.path(),
            "session-end: debounce cache is unavailable",
        ),
        (
            "s".repeat(128),
            cache.path(),
            long_worktree.as_path(),
            "session-end: webhook payload is too large",
        ),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let input = json!({"hook_event_name":"Stop","cwd":worktree,"session_id":session_id});
        let routing = super::Routing {
            bot: "routine".into(),
            herdr_pane: None,
            herdr_workspace: None,
            cache: cache.into(),
        };
        let (result, received) = exchange_routed(
            &listener,
            args(Source::Codex, None),
            input.to_string().into_bytes(),
            credentials(&listener)?,
            "200 OK",
            routing,
        )?;
        assert!(received.is_none());
        assert_eq!(
            result.err().ok_or("invalid request accepted")?.to_string(),
            expected_error
        );
    }
    Ok(())
}

#[test]
fn successive_turns_send_once_each_within_the_same_session() -> TestResult {
    let repository = repository()?;
    let cache = tempfile::tempdir()?;
    for (turn_id, expected_request) in [
        ("turn-1", true),
        ("turn-1", false),
        ("turn-2", true),
        ("turn-2", false),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let input = json!({
            "hook_event_name":"Stop", "cwd":repository.path(),
            "session_id":"session-1", "turn_id":turn_id,
        });
        let routing = super::Routing {
            bot: "routine".into(),
            herdr_pane: None,
            herdr_workspace: None,
            cache: cache.path().into(),
        };
        let (result, received) = exchange_routed(
            &listener,
            args(Source::Codex, None),
            input.to_string().into_bytes(),
            credentials(&listener)?,
            "200 OK",
            routing,
        )?;
        result?;
        assert_eq!(received.is_some(), expected_request, "{turn_id}");
        if let Some((_, body)) = received {
            assert_eq!(body["turn_id"], turn_id);
        }
    }
    Ok(())
}
