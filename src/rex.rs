//! Claude Code sessions running in Rex terminal panes, found through the `rex` CLI. Claude reports
//! its state to Rex (OSC 7501) and a resume command (OSC 7577), which name the session.

use std::path::{Path, PathBuf};
use std::time::Duration;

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

#[derive(Deserialize, Default, Clone)]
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

#[derive(Deserialize, Default)]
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

/// Every pane whose program reports itself as claude-code. Errs only when Rex can't be reached.
pub async fn scan(rex: &Path) -> Result<Vec<Session>> {
    let list: SessionList = call(rex, &["ls", "--json"]).await?;
    let panes = futures::future::join_all(list.sessions.iter().map(|s| session_panes(rex, &s.session_id))).await;
    let mut out: Vec<Session> = panes.into_iter().flatten().collect();
    out.sort_by_key(|s| std::cmp::Reverse(s.finished_at));
    Ok(out)
}

async fn session_panes(rex: &Path, session: &str) -> Vec<Session> {
    let Ok(list) = call::<BlockList>(rex, &["block", "ls", "-s", session, "--json"]).await else { return vec![] };
    let found = futures::future::join_all(
        list.blocks.iter().filter(|b| b.creator_name.contains("terminal")).map(|b| pane(rex, session, &b.block_id)),
    )
    .await;
    found.into_iter().flatten().collect()
}

async fn pane(rex: &Path, session: &str, block: &str) -> Option<Session> {
    let base = ["block", "call", "-s", session, "-b", block];
    let with = |m: &'static str| [&base[..], &[m]].concat();
    let status: Statuses = call(rex, &with("program_status")).await.ok()?;
    let status = claude_status(&status.records)?;
    let (title_args, resume_args) = (with("title"), with("program_resume_records"));
    let (title, resumes) = futures::join!(call::<Title>(rex, &title_args), call::<Resumes>(rex, &resume_args));
    let mut s = session_from(
        Pane { session: session.to_string(), block: block.to_string() },
        status,
        title.unwrap_or_default().title,
        resumes.unwrap_or_default().records,
    );
    if s.cwd.is_empty()
        && let Ok(p) = call::<Process>(rex, &with("process")).await
    {
        s.cwd = p.foreground.map(|f| f.cwd).unwrap_or_default();
    }
    Some(s)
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
    let detail = [s.kind.clone(), s.msg.clone()].into_iter().flatten().filter(|d| !d.is_empty()).collect::<Vec<_>>().join(": ");
    Session {
        id: claude_id.unwrap_or_else(|| pane.block.clone()),
        title: if title.is_empty() || title == "Claude Code" { "(untitled)".into() } else { title },
        cwd: resume.map(|r| r.cwd.clone()).unwrap_or_default(),
        finished_at,
        unseen: finished_at > 0,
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
