# agent-session-hook

Wake the bot that launched a Codex session when a turn ends, approval is requested,
the session closes, or Codex exits abnormally. Requires macOS Keychain credentials.
Existing Claude Code and legacy Herdr events remain supported. Ported from arnes
commit `5621346`.

## Install and configure

From this checkout, with Rust 1.98.1 and a C toolchain for ring:

```sh
cargo install --locked --path .
```

Launch the session with `AGENT_SESSION_HOOK_WEBHOOK=semctx`. This selects a secret
by name, never by value. Absent or empty means no input processing, configuration
read, Keychain lookup, cache access or HTTP request. Names contain 1–64 ASCII
letters, digits, `_` or `-`.

Store references in `$HOME/.config/agent-session-hook/webhooks.toml` (`HOME` must
be absolute):

```toml
[webhooks.semctx]
source = "keychain"
service = "agent-session-hook-semctx"
account = "webhook"
```

Create the corresponding macOS generic-password item locally:

```sh
security add-generic-password -U -s agent-session-hook-semctx -a webhook -w
```

At the password prompt, enter the JSON value
`{"url":"https://your-endpoint.example/callback","token":"your-token"}`.
Keep values out of shell arguments, history, repositories and hook configuration.
The binary reads the item through `/usr/bin/security`, with a one-second deadline.
Keychain access and runner isolation are deployment responsibilities. Declared
hooks fail explicitly on platforms without macOS Keychain support.

## Codex hooks

Merge these entries into `~/.codex/hooks.json`, preserving existing hooks. Commands
use an absolute path because a pane may have a minimal `PATH`:

```json
{
  "hooks": {
    "Stop": [{"hooks": [{
      "type": "command",
      "command": "/Users/sebastien/.cargo/bin/agent-session-hook end --source codex",
      "async": true
    }]}],
    "PermissionRequest": [{"hooks": [{
      "type": "command",
      "command": "/Users/sebastien/.cargo/bin/agent-session-hook end --source codex",
      "async": true
    }]}],
    "SessionEnd": [{"hooks": [{
      "type": "command",
      "command": "/Users/sebastien/.cargo/bin/agent-session-hook end --source codex",
      "timeout": 3
    }]}]
  }
}
```

Review and trust the new definitions through Codex `/hooks`; untrusted hooks are
skipped. `Stop` covers both completion and questions ending a turn. It does not
identify which occurred. `PermissionRequest` covers tool approvals when the launcher's
approval policy permits them. `SessionEnd` covers orderly closure, not process kills.
This asynchronous wiring targets interactive Codex. A one-shot `codex exec` can
exit before an asynchronous `Stop` handler runs; for that launcher, use a synchronous
`Stop` handler with `"timeout": 3` instead. Do not replace an existing `notify`
command used by another integration.

Codex hooks receive JSON on stdin. The legacy `agent-turn-complete` notify argument
is also accepted and maps to `turn_ended`; avoid installing both routes for the
same event. See the [Codex hook reference](https://developers.openai.com/codex/hooks).

## Herdr launch and crash detection

Set the bot name in the pane before starting Codex, for example when splitting:

```sh
herdr pane split --env AGENT_SESSION_HOOK_WEBHOOK=semctx
```

In an existing fish pane, use `set -gx AGENT_SESSION_HOOK_WEBHOOK semctx`.
Start Codex with `--no-daemon` so its hooks inherit that pane's environment rather
than a shared daemon's environment. Keep the pane in the session's Git worktree.
Use the launcher's argument forwarding for `--no-daemon`, or run `codex --no-daemon`
directly in that pane.

Install this fish function through your dotfiles, for example in
`~/.config/fish/conf.d/agent-session-hook.fish`:

```fish
function agent_session_hook_postexec --on-event fish_postexec
    set -l exit_code $status
    test -n "$AGENT_SESSION_HOOK_WEBHOOK"; or return
    test $exit_code -ne 0; or return
    string match --quiet --regex '^\s*(command\s+)?(\S*/)?codex(\s|$)' -- "$argv[1]"; or return
    /Users/sebastien/.cargo/bin/agent-session-hook end --source herdr --event exited --exit-code $exit_code --worktree "$PWD" </dev/null >/dev/null &
    disown $last_pid
end
```

This detects nonzero status from a direct `codex` command, optionally prefixed by
`command` or an executable path. Use a single command in the target pane directory:
wrappers, pipelines, compound shell commands and `codex --cd` are not covered by
this snippet. A normal exit emits no crash event. A killed fish or Herdr process
cannot report its own failure. This does not wrap Codex or change `herdr agent start`.

The webhook routine must treat its body as untrusted data, validate the pane and
bot, then inspect `herdr agent get` and `herdr agent read`. Ignore a wakeup if the
agent is already working: another `Stop` hook may have continued the turn.
Keep polling until a real bot session verifies turn completion, normal closure,
`kill -9`, routing and environment inheritance. Remove its polling routines only
after a week without missed wakeups. Routine creation, hook deployment and polling
removal belong to the launcher/bot configuration, outside this crate.

## Payload and delivery

Codex hooks and `herdr --event exited --exit-code N` use payload v1:

```json
{"v":1,"bot":"semctx","event":"turn_ended","repo":"semctx","worktree":"/canonical/semctx-worktree","herdr_pane":"w85:p1","herdr_workspace":"w85","session_id":"session-id","turn_id":"turn-id","exit_code":null,"time":1792920000}
```

| Source | Event |
| --- | --- |
| Codex `Stop` or notify | `turn_ended` |
| Codex `PermissionRequest` | `approval_requested` |
| Codex `SessionEnd` | `session_ended` |
| Herdr `exited`, status 1–255 | `crashed` |
| Herdr `exited`, status 0 | No request |

`worktree` is the canonical nearest Git root, including linked worktrees and
submodules. For linked worktrees, `repo` comes from the `.git` file's repository
path; ordinary checkouts and submodules use their root directory name. No Git
process is invoked and `GIT_DIR` overrides are ignored. Outside a Git worktree,
the hook fails without sending. `herdr_pane` and `herdr_workspace` come from
`HERDR_PANE_ID` and `HERDR_WORKSPACE_ID`. Missing or empty metadata is `null`;
identifiers are limited to 128 bytes without control characters. Crash events
have no session or turn ID. `time` is UTC Unix seconds.

The body is limited to 1 KiB. Only the fields shown above are sent: no prompt,
assistant message, tool input, transcript path, credential or environment dump.
An oversized payload fails rather than truncating a path or identifier.

Each request uses `Authorization: Bearer <token>` and `Content-Type: application/json`.
HTTPS is required except for literal loopback HTTP (`127.0.0.1` or `[::1]`).
Userinfo and fragments are rejected. Redirects, environment proxies and automatic
retries are disabled. HTTP uses ureq, rustls, ring and bundled webpki roots.
Only HTTP 200 counts as a bot run started. Credential lookup and HTTP, including
response-body reads, share a two-second delivery budget after input parsing.
Failures exit 1 with a generic stderr diagnostic; successful hooks emit nothing.
Hook failures never use exit 2 or request another Codex turn.

Successful v1 deliveries are debounced for 60 seconds by
`(bot, session_id or worktree, event)` in `~/Library/Caches/agent-session-hook/`.
A different turn in the same session and window is also suppressed. Crash events
always bypass this cache. A per-key file lock prevents concurrent sends; contention
fails immediately. Failed attempts do not advance the window. Cache errors fail
explicitly; clearing this directory resets the debounce history. Cache files retain
routing identifiers, paths and timestamps until removed; they contain no session
text or credentials. Locks must stay in place while hooks are running.
There is no delivery guarantee, retry queue or atomicity between HTTP success and
cache publication: process death in that gap can allow a later duplicate.

## Existing Claude Code and Herdr callers

For Claude Code, register `agent-session-hook end --source claude` for `Stop` and
`Notification` in `~/.claude/settings.json`, passing native JSON on stdin.
Legacy Herdr invocations remain accepted:

```sh
agent-session-hook end --source herdr --event done --worktree /absolute/session/cwd
agent-session-hook end --source herdr --event exited --worktree /absolute/session/cwd
```

These callers retain the three-field payload
`{"worktree":"/canonical/git/root","event":"Stop","time":1792920000}`,
with events `Stop`, `Notification`, `done` or `exited`, no debounce, a three-second
delivery budget, and any 2xx status accepted.

Run `cargo fmt --check`, `cargo clippy --locked --all-targets -- -D warnings` and
`cargo test --locked`. Tests exercise Git discovery, event mapping, filesystem
locking, local HTTP delivery and a substituted Keychain process. Actual bot
wakeups, Keychain provisioning and launcher deployment require deployment checks.

BSD-2-Clause; see [LICENSE](LICENSE).
