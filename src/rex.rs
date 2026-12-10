//! Claude Code sessions running in Rex terminal panes, found through the `rex` CLI. Claude reports
//! its state to Rex (OSC 7501) and a resume command (OSC 7577), which name the session. `watch`
//! follows Rex's event stream rather than polling every pane.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncReadExt};

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde::de::DeserializeOwned;

use crate::claude::{Pane, Session};

/// Where the Rex app installs its CLI on macOS, which launchd's PATH doesn't include.
const MAC_CLI: &str = "~/Library/Application Support/com.superlogical.rex/RexServer/Versions/Current/Rex Server.app/Contents/MacOS/rex";

/// The `rex` binary: the `rex_path` setting, else `rex` on PATH, else the macOS app's copy, else
/// None when Rex isn't installed.
pub fn cli(setting: &str) -> Option<PathBuf> {
    if !setting.trim().is_empty() {
        return Some(crate::checkout::expand_home(setting.trim()));
    }
    let on_path = std::env::var_os("PATH")
        .into_iter()
        .flat_map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
        .map(|d| d.join("rex"))
        .find(|p| p.is_file());
    on_path.or_else(|| Some(crate::checkout::expand_home(MAC_CLI)).filter(|p| p.is_file()))
}

async fn call<T: DeserializeOwned>(rex: &Path, args: &[&str]) -> Result<T> {
    let out = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::process::Command::new(rex)
            .args(["--autostart=false", "--timeout", "3s"])
            .args(args)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .context("rex timed out")?
    .with_context(|| format!("running {}", rex.display()))?;
    if !out.status.success() {
        bail!("rex {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(serde_json::from_slice(&out.stdout)?)
}

#[derive(Deserialize)]
struct SessionList {
    sessions: Vec<RexSession>,
}

#[derive(Deserialize)]
struct RexSession {
    session_id: String,
    #[serde(default)]
    label: Option<String>,
}

#[derive(Deserialize)]
struct BlockList {
    blocks: Vec<Block>,
}

#[derive(Deserialize)]
struct Block {
    block_id: String,
    #[serde(default)]
    creator_name: String,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Statuses {
    records: Vec<Status>,
}

#[derive(Deserialize, Default, Clone, Debug, PartialEq)]
#[serde(default)]
struct Status {
    id: Option<String>,
    state: String,
    kind: Option<String>,
    effective_app: Option<String>,
    msg: Option<String>,
    updated_at: String,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Resumes {
    records: Vec<Resume>,
}

#[derive(Deserialize, Default, Clone)]
#[serde(default)]
struct Resume {
    program: String,
    cwd: String,
    chosen: bool,
    command: Vec<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Process {
    foreground: Option<Proc>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Proc {
    cwd: String,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Title {
    title: String,
}

/// What Rex has said about one Claude pane; events update it piece by piece.
#[derive(Clone)]
struct Raw {
    pane: Pane,
    status: Status,
    title: String,
    resumes: Vec<Resume>,
    /// The foreground process's cwd, for when there's no resume record yet.
    cwd: String,
}

impl Raw {
    fn session(&self) -> Session {
        let mut s = session_from(self.pane.clone(), self.status.clone(), self.title.clone(), self.resumes.clone());
        if s.cwd.is_empty() {
            s.cwd = self.cwd.clone();
        }
        s
    }
}

fn sessions(panes: &HashMap<String, Raw>) -> Vec<Session> {
    let mut out: Vec<Session> = panes.values().map(Raw::session).collect();
    out.sort_by(|a, b| b.finished_at.cmp(&a.finished_at).then_with(|| a.id.cmp(&b.id)));
    out
}

/// Every pane whose program reports itself as claude-code, keyed by block. Errs only when Rex
/// can't be reached.
async fn scan(rex: &Path) -> Result<HashMap<String, Raw>> {
    let list: SessionList = call(rex, &["ls", "--json"]).await?;
    let panes = futures::future::join_all(list.sessions.iter().map(|s| session_panes(rex, &s.session_id))).await;
    Ok(panes.into_iter().flatten().map(|r| (r.pane.block.clone(), r)).collect())
}

async fn session_panes(rex: &Path, session: &str) -> Vec<Raw> {
    let Ok(list) = call::<BlockList>(rex, &["block", "ls", "-s", session, "--json"]).await else { return vec![] };
    let found = futures::future::join_all(
        list.blocks.iter().filter(|b| b.creator_name.contains("terminal")).map(|b| pane(rex, session, &b.block_id, None)),
    )
    .await;
    found.into_iter().flatten().collect()
}

fn block_args<'a>(session: &'a str, block: &'a str, method: &'a str) -> [&'a str; 7] {
    ["block", "call", "-s", session, "-b", block, method]
}

/// Reads a pane, or None if it isn't running Claude. `status` skips asking for it again.
async fn pane(rex: &Path, session: &str, block: &str, status: Option<Status>) -> Option<Raw> {
    let status = match status {
        Some(s) => s,
        None => claude_status(&call::<Statuses>(rex, &block_args(session, block, "program_status")).await.ok()?.records)?,
    };
    let (title_args, resume_args) = (block_args(session, block, "title"), block_args(session, block, "program_resume_records"));
    let (title, resumes) = futures::join!(call::<Title>(rex, &title_args), call::<Resumes>(rex, &resume_args));
    let mut raw = Raw {
        pane: Pane { session: session.to_string(), block: block.to_string() },
        status,
        title: title.unwrap_or_default().title,
        resumes: resumes.unwrap_or_default().records,
        cwd: String::new(),
    };
    if raw.session().cwd.is_empty()
        && let Ok(p) = call::<Process>(rex, &block_args(session, block, "process")).await
    {
        raw.cwd = p.foreground.map(|f| f.cwd).unwrap_or_default();
    }
    Some(raw)
}

/// What one line of `rex events --all --json` means for the Claude panes.
#[derive(Debug, PartialEq)]
enum Update {
    /// A pane's root status changed; None when it's no longer Claude's.
    Status { session: String, block: String, status: Option<Box<Status>> },
    Gone { block: String },
    Title { block: String, title: String },
    /// The resume record changed; the event leaves out the command, so it's read again.
    Resume { session: String, block: String },
    /// Something that may add or remove panes wholesale, such as a session ending.
    Resync,
    Nothing,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Event {
    #[serde(rename = "type")]
    kind: String,
    payload: serde_json::Value,
}

fn parse_event(line: &str) -> Update {
    let Ok(ev) = serde_json::from_str::<Event>(line) else { return Update::Nothing };
    let str_at = |v: &serde_json::Value, k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or_default().to_string();
    match ev.kind.as_str() {
        "session_event" => {}
        k if k.starts_with("client_") => return Update::Nothing,
        _ => return Update::Resync,
    }
    let session = str_at(&ev.payload, "session_id");
    let inner = ev.payload.get("event").cloned().unwrap_or_default();
    let p = inner.get("payload").cloned().unwrap_or_default();
    let block = str_at(&p, "block_id");
    match inner.get("type").and_then(|t| t.as_str()).unwrap_or_default() {
        "block_closed" => Update::Gone { block },
        "block_event" => {
            let data = p.get("payload").cloned().unwrap_or_default();
            match p.get("name").and_then(|n| n.as_str()).unwrap_or_default() {
                // Only the root record (id "") is Claude's own status.
                "program_status_changed" if str_at(&data, "id").is_empty() => {
                    let record = serde_json::from_value::<Status>(data.get("record").cloned().unwrap_or_default()).ok();
                    let status = record.and_then(|r| claude_status(&[r])).map(Box::new);
                    Update::Status { session, block, status }
                }
                "program_status_removed" => {
                    let root = data.get("ids").and_then(|i| i.as_array()).is_some_and(|ids| ids.iter().any(|i| i.as_str() == Some("")));
                    if root { Update::Gone { block } } else { Update::Nothing }
                }
                "title_changed" => Update::Title { block, title: str_at(&data, "title") },
                "program_resume_changed" => Update::Resume { session, block },
                _ => Update::Nothing,
            }
        }
        _ => Update::Nothing,
    }
}

/// Applies an update, reading from Rex only what the event leaves out. Says whether anything changed.
async fn apply(rex: &Path, panes: &mut HashMap<String, Raw>, u: Update) -> Result<bool> {
    Ok(match u {
        Update::Nothing => false,
        Update::Resync => {
            *panes = scan(rex).await?;
            true
        }
        Update::Gone { block } | Update::Status { block, status: None, .. } => panes.remove(&block).is_some(),
        Update::Status { session, block, status: Some(status) } => match panes.get_mut(&block) {
            Some(raw) => {
                raw.status = *status;
                true
            }
            None => match pane(rex, &session, &block, Some(*status)).await {
                Some(raw) => panes.insert(block, raw).is_none(),
                None => false,
            },
        },
        Update::Title { block, title } => match panes.get_mut(&block) {
            Some(raw) if raw.title != title => {
                raw.title = title;
                true
            }
            _ => false,
        },
        Update::Resume { session, block } => match panes.get_mut(&block) {
            Some(raw) => {
                let r = call::<Resumes>(rex, &block_args(&session, &block, "program_resume_records")).await;
                raw.resumes = r.unwrap_or_default().records;
                true
            }
            None => false,
        },
    })
}

/// Follows Rex's events, calling `publish` with every pane running Claude whenever that changes,
/// and rereads every pane every `resync` in case an event was missed. Returns only on failure,
/// such as Rex not running or quitting.
pub async fn watch(rex: &Path, resync: Duration, mut publish: impl FnMut(Vec<Session>)) -> Result<()> {
    let mut child = tokio::process::Command::new(rex)
        .args(["--autostart=false", "events", "--all", "--json"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("running {}", rex.display()))?;
    let mut lines = tokio::io::BufReader::new(child.stdout.take().context("no stdout")?).lines();
    // Subscribed first, so nothing between the scan and the first event is lost.
    let mut panes = scan(rex).await?;
    let mut last = sessions(&panes);
    publish(last.clone());
    let mut timer = tokio::time::interval_at(tokio::time::Instant::now() + resync, resync);
    loop {
        let changed = tokio::select! {
            line = lines.next_line() => {
                let Some(line) = line? else {
                    let mut err = String::new();
                    if let Some(mut e) = child.stderr.take() {
                        let _ = e.read_to_string(&mut err).await;
                    }
                    bail!("rex events ended: {}", err.trim());
                };
                apply(rex, &mut panes, parse_event(&line)).await?
            }
            _ = timer.tick() => {
                panes = scan(rex).await?;
                true
            }
        };
        if changed {
            let now = sessions(&panes);
            if now != last {
                publish(now.clone());
                last = now;
            }
        }
    }
}

/// The root record Claude reports, if the pane runs Claude.
fn claude_status(records: &[Status]) -> Option<Status> {
    records.iter().find(|r| r.id.is_none() && r.effective_app.as_deref() == Some("claude-code")).cloned()
}

fn session_from(pane: Pane, s: Status, title: String, resumes: Vec<Resume>) -> Session {
    let resume = resumes.iter().filter(|r| r.program == "claude").max_by_key(|r| r.chosen);
    let claude_id = resume.and_then(|r| {
        let i = r.command.iter().position(|a| a == "--resume" || a == "-r")?;
        r.command.get(i + 1).cloned()
    });
    let updated = chrono::DateTime::parse_from_rfc3339(&s.updated_at).map(|t| t.timestamp_millis()).unwrap_or(0);
    // Idle is a fresh prompt and working is mid-turn; the rest wait on you.
    let finished_at = match s.state.as_str() {
        "done" | "blocked" | "error" => updated,
        _ => 0,
    };
    // Only shown once it waits on you, so mid-turn progress doesn't churn the inbox.
    let detail = if finished_at > 0 {
        [s.kind.clone(), s.msg.clone()].into_iter().flatten().filter(|d| !d.is_empty()).collect::<Vec<_>>().join(": ")
    } else {
        String::new()
    };
    // Claude prefixes a spinner glyph while it works.
    let title = title.trim_start_matches(|c: char| !c.is_ascii() && !c.is_alphanumeric()).trim();
    Session {
        id: claude_id.unwrap_or_else(|| pane.block.clone()),
        title: if title.is_empty() || title == "Claude Code" { "(untitled)".into() } else { title.to_string() },
        cwd: resume.map(|r| r.cwd.clone()).unwrap_or_default(),
        finished_at,
        unseen: finished_at > 0,
        working: s.state == "working",
        status: s.state,
        detail,
        prs: vec![],
        pane: Some(pane),
    }
}

#[derive(Deserialize)]
struct ClientList {
    clients: Vec<Client>,
}

#[derive(Deserialize)]
struct Client {
    client_id: String,
    #[serde(default)]
    info: ClientInfo,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ClientInfo {
    kind: String,
    platform: String,
}

async fn run(rex: &Path, args: &[&str]) -> Result<()> {
    let out = tokio::process::Command::new(rex).args(["--autostart=false", "--timeout", "3s"]).args(args).output().await?;
    if !out.status.success() {
        bail!("rex {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

/// Focuses the pane, switches this computer's Rex app to its session, and raises the app.
pub async fn focus(rex: &Path, pane: &Pane) -> Result<()> {
    run(rex, &["focus", "-s", &pane.session, &pane.block]).await?;
    // Switching sessions is a client action, which needs Remote Control on in Rex's settings.
    let clients: ClientList = call(rex, &["api", "call", "client.list"]).await?;
    let platform = if cfg!(target_os = "macos") { "macos" } else { std::env::consts::OS };
    for c in clients.clients.iter().filter(|c| c.info.kind == "app" && c.info.platform == platform) {
        let arg = format!("session_id={}", pane.session);
        if let Err(e) = run(rex, &["-C", &c.client_id, "do", "session.select", &arg]).await {
            tracing::info!("switching Rex session: {e:#}");
        }
    }
    if cfg!(target_os = "macos") {
        tokio::process::Command::new("open").args(["-a", "Rex"]).status().await?;
    }
    Ok(())
}

/// Fills a `review_prompt` template's {repo}, {number}, {path} and {url}.
pub fn review_prompt(template: &str, repo: &str, number: i64, path: &Path) -> String {
    template
        .replace("{repo}", repo)
        .replace("{number}", &number.to_string())
        .replace("{path}", &path.to_string_lossy())
        .replace("{url}", &format!("https://github.com/{repo}/pull/{number}"))
}

/// Fills a `review_cmd` template: {prompt} becomes the filled, shell-quoted `review_prompt`, and
/// {repo}, {number}, {path} and {url} are shell-quoted too.
pub fn review_command(cmd: &str, prompt: &str, repo: &str, number: i64, path: &Path) -> String {
    let q = crate::checkout::shell_quote;
    cmd.replace("{prompt}", &q(&review_prompt(prompt, repo, number, path)))
        .replace("{repo}", &q(repo))
        .replace("{number}", &number.to_string())
        .replace("{path}", &q(&path.to_string_lossy()))
        .replace("{url}", &q(&format!("https://github.com/{repo}/pull/{number}")))
}

/// Opens a `pr-<number>` tab running `command` (a filled `review_cmd`) in the worktree, in the
/// Rex session named for the repo (created if missing), without changing which window is active.
pub async fn start_review(rex: &Path, repo: &str, number: i64, path: &Path, command: &str) -> Result<()> {
    let name = repo.rsplit('/').next().unwrap_or(repo);
    let window = format!("pr-{number}");
    let cwd = path.to_string_lossy().to_string();
    let list: SessionList = call(rex, &["ls", "--json"]).await?;
    // --interactive reads the shell's startup files, which put claude on PATH.
    let opts = ["-c", &cwd, "--interactive", "--keep-open"];
    let cmd = ["--", "sh", "-c", command];
    if let Some(s) = list.sessions.iter().find(|s| s.label.as_deref() == Some(name)) {
        let args = [&["window", "new", &window, "-s", &s.session_id][..], &opts, &["--focus=false"], &cmd].concat();
        run(rex, &args).await
    } else {
        let args = [&["new", name, "--window", &window][..], &opts, &cmd].concat();
        run(rex, &args).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(json: &str) -> Option<Status> {
        claude_status(&serde_json::from_str::<Statuses>(json).unwrap().records)
    }

    #[test]
    fn parse() {
        let s = status(
            r#"{"records":[{"state":"blocked","kind":"permission","app":"claude-code","effective_app":"claude-code",
            "msg":"Bash","updated_at":"2026-12-09T10:31:29.555834-07:00","owner":{"pid":1,"name":"x"}}]}"#,
        )
        .unwrap();
        let resumes: Resumes = serde_json::from_str(
            r#"{"records":[{"program":"claude","cwd":"/c/pebble/.ghimby/worktrees/pr-4","chosen":true,
            "command":["claude","--resume","abc-123","--model","haiku"]}]}"#,
        )
        .unwrap();
        let pane = Pane { session: "session:s".into(), block: "block:b".into() };
        let got = session_from(pane, s, "Fix it".into(), resumes.records);
        assert_eq!((got.id.as_str(), got.title.as_str(), got.project()), ("abc-123", "Fix it", "pebble"));
        assert_eq!((got.status.as_str(), got.detail.as_str()), ("blocked", "permission: Bash"));
        assert_eq!(got.finished_at, 1796837489555);
        assert!(got.unseen);
    }

    #[test]
    fn prompt() {
        let got = review_prompt("{repo}#{number} at {path}: {url}", "o/r", 7, Path::new("/w/pr-7"));
        assert_eq!(got, "o/r#7 at /w/pr-7: https://github.com/o/r/pull/7");
        let got = review_command("claude --model x {prompt}", "it's {repo}", "o/r", 7, Path::new("/w"));
        assert_eq!(got, r"claude --model x 'it'\''s o/r'");
    }

    fn block_event(name: &str, payload: &str) -> String {
        format!(
            r#"{{"type":"session_event","payload":{{"session_id":"session:s","event":{{"type":"block_event","payload":{{"block_id":"block:b","creator_name":"com.superlogical.terminal","name":"{name}","payload":{payload}}}}}}}}}"#
        )
    }

    #[test]
    fn events() {
        let ids = || ("session:s".to_string(), "block:b".to_string());
        let status = |state: &str, app: &str| {
            block_event(
                "program_status_changed",
                &format!(r#"{{"id":"","record":{{"state":"{state}","app":"{app}","effective_app":"{app}","updated_at":"2026-12-09T12:41:30.9117-07:00","owner":{{"pid":1,"name":"x"}}}},"reason":"report"}}"#),
            )
        };
        let Update::Status { session, block, status: Some(st) } = parse_event(&status("done", "claude-code")) else { panic!() };
        assert_eq!((session, block, st.state.as_str()), (ids().0, ids().1, "done"));
        // Another program reporting in the pane means Claude has gone.
        assert_eq!(parse_event(&status("working", "cargo")), Update::Status { session: ids().0, block: ids().1, status: None });
        // Child records aren't Claude's own status.
        let child = block_event("program_status_changed", r#"{"id":"build","record":{"state":"working","effective_app":"claude-code"}}"#);
        assert_eq!(parse_event(&child), Update::Nothing);
        assert_eq!(parse_event(&block_event("program_status_removed", r#"{"ids":[""],"reason":"clear"}"#)), Update::Gone { block: ids().1 });
        assert_eq!(parse_event(&block_event("program_status_removed", r#"{"ids":["build"]}"#)), Update::Nothing);
        assert_eq!(
            parse_event(&block_event("title_changed", r#"{"title":"Greeting exchange","owner":{"pid":1,"name":"x"}}"#)),
            Update::Title { block: ids().1, title: "Greeting exchange".into() }
        );
        assert_eq!(parse_event(&block_event("program_resume_changed", r#"{"records":[],"reason":"owner_exited"}"#)), Update::Resume { session: ids().0, block: ids().1 });
        assert_eq!(parse_event(&block_event("ports_changed", r#"{"status":"ok","ports":[]}"#)), Update::Nothing);
        let closed = r#"{"type":"session_event","payload":{"session_id":"session:s","event":{"type":"block_closed","payload":{"block_id":"block:b"}}}}"#;
        assert_eq!(parse_event(closed), Update::Gone { block: ids().1 });
        assert_eq!(parse_event(r#"{"type":"client_joined","payload":{}}"#), Update::Nothing);
        assert_eq!(parse_event(r#"{"type":"session_removed","payload":{"session_id":"session:s"}}"#), Update::Resync);
        assert_eq!(parse_event("not json"), Update::Nothing);
    }

    #[test]
    fn spinner_title() {
        let pane = Pane { session: "s".into(), block: "block:b".into() };
        let st = Status { state: "working".into(), ..Default::default() };
        assert_eq!(session_from(pane.clone(), st.clone(), "✳ Fix the bug".into(), vec![]).title, "Fix the bug");
        assert_eq!(session_from(pane, st, "✳ Claude Code".into(), vec![]).title, "(untitled)");
    }

    #[test]
    fn states() {
        let pane = || Pane { session: "s".into(), block: "block:b".into() };
        let at = r#""updated_at":"2026-12-09T10:00:00Z""#;
        for (state, waiting) in [("idle", false), ("working", false), ("done", true), ("blocked", true), ("error", true)] {
            let s = status(&format!(r#"{{"records":[{{"state":"{state}","effective_app":"claude-code",{at}}}]}}"#)).unwrap();
            let got = session_from(pane(), s, String::new(), vec![]);
            assert_eq!(got.unseen, waiting, "{state}");
            // No resume record yet: the pane names the session.
            assert_eq!(got.id, "block:b");
        }
        assert!(status(&format!(r#"{{"records":[{{"state":"done","effective_app":"cargo",{at}}}]}}"#)).is_none());
    }
}
