//! Server-rendered web UI.

use std::collections::{BTreeMap, HashMap};
use std::convert::Infallible;
use std::sync::Arc;

use axum::extract::{Path, Query, Request, State};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Form, Router};
use futures::StreamExt;
use maud::{DOCTYPE, Markup, PreEscaped, html};
use serde::Deserialize;

use crate::app::App;
use crate::checkout::{self, key};
use crate::claude::Session;
use crate::store::Checkout;
use crate::item::{Item, Value};
use crate::rules::{self, Action, Compiled, Decision, FUNCTIONS};
use crate::store::{Mark, SETTINGS, now};

mod pr;

type S = State<Arc<App>>;

/// `port` is the one we listen on; requests naming any other host are refused.
pub fn router(app: Arc<App>, port: u16) -> Router {
    Router::new()
        .route("/", get(inbox))
        .route("/favicon.svg", get(favicon))
        .route("/favicon.ico", get(|| async { Redirect::permanent("/favicon.svg") }))
        .route("/sync", post(sync))
        .route("/events", get(events))
        .route("/item/{id}", get(item_page))
        .route("/rules", get(rules_page).post(rules_text))
        .route("/rules/form", post(rules_form))
        .route("/settings", get(settings_page).post(settings_save))
        .route("/settings/reset-sync", post(reset_sync))
        .route("/settings/rescan", post(rescan))
        .route("/item/{id}/open", post(open_item))
        .route("/item/{id}/review", post(review_item))
        .route("/item/{id}/ignore", post(ignore_item))
        .route("/checkouts/remove", post(remove_checkout))
        .route("/claude/dismiss", post(dismiss_claude))
        .route("/claude/focus", post(focus_claude))
        .route("/claude/no-sleep", post(no_sleep))
        .route("/pr/{owner}/{repo}/{number}", get(pr::show))
        .route("/pr/{owner}/{repo}/{number}/refresh", post(pr::refresh))
        .route("/pr/{owner}/{repo}/{number}/approve", post(pr::approve))
        .route("/pr/{owner}/{repo}/{number}/open", post(pr::open))
        .route("/pr/{owner}/{repo}/{number}/review", post(pr::review))
        .route("/js/{name}", get(js))
        .layer(middleware::from_fn_with_state(port, guard))
        .with_state(app)
}

async fn favicon() -> impl IntoResponse {
    (
        [
            (axum::http::header::CONTENT_TYPE, "image/svg+xml"),
            (axum::http::header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        include_str!("favicon.svg"),
    )
}

async fn js(Path(name): Path<String>) -> Response {
    let body = match name.as_str() {
        "confirm.js" => CONFIRM_JS,
        "live.js" => LIVE_JS,
        "sort.js" => SORT_JS,
        "drag.js" => DRAG_JS,
        _ => return axum::http::StatusCode::NOT_FOUND.into_response(),
    };
    ([(axum::http::header::CONTENT_TYPE, "text/javascript")], body).into_response()
}

/// Scripts load from /js so the CSP can forbid inline ones; GitHub's HTML gets no script at all.
const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self' 'unsafe-inline'; \
    img-src * data:; media-src *; connect-src 'self'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'";

/// Whether a request may proceed. The Host check defeats DNS rebinding; the Origin check stops other
/// sites' POSTs, which run commands on this machine.
fn allowed(post: bool, host: &str, origin: &str, port: u16) -> bool {
    let ok_host = [format!("127.0.0.1:{port}"), format!("localhost:{port}"), format!("[::1]:{port}")]
        .iter()
        .any(|h| h == host);
    ok_host && (!post || origin.is_empty() || origin == format!("http://{host}"))
}

async fn guard(State(port): State<u16>, req: Request, next: Next) -> Response {
    let ok = {
        let header = |n: &str| req.headers().get(n).and_then(|v| v.to_str().ok()).unwrap_or("");
        allowed(req.method() == axum::http::Method::POST, header("host"), header("origin"), port)
    };
    if !ok {
        return (axum::http::StatusCode::FORBIDDEN, "request from another site rejected").into_response();
    }
    let mut resp = next.run(req).await;
    let h = resp.headers_mut();
    use axum::http::HeaderValue;
    h.insert("content-security-policy", HeaderValue::from_static(CSP));
    h.insert("x-frame-options", HeaderValue::from_static("DENY"));
    // Not no-referrer: that makes browsers send "Origin: null" on form posts, failing the check above.
    h.insert("referrer-policy", HeaderValue::from_static("same-origin"));
    h.insert("x-content-type-options", HeaderValue::from_static("nosniff"));
    resp
}

/// Asks before submitting forms marked data-confirm (inline onsubmit is blocked by the CSP).
const CONFIRM_JS: &str = r#"
document.addEventListener("submit", e => {
  const m = e.target.dataset.confirm;
  if (m && !confirm(m)) e.preventDefault();
});
"#;

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::{Local, allowed, open_cell, tag_class, valid_repo};
    use crate::store::Checkout;

    #[test]
    fn host_and_origin() {
        assert!(allowed(false, "127.0.0.1:7880", "", 7880));
        assert!(allowed(false, "localhost:7880", "", 7880));
        assert!(allowed(true, "[::1]:7880", "http://[::1]:7880", 7880));
        // DNS rebinding: the attacker's name resolves here, so Origin and Host agree but Host is foreign.
        assert!(!allowed(true, "evil.com:7880", "http://evil.com:7880", 7880));
        assert!(!allowed(false, "evil.com:7880", "", 7880));
        assert!(!allowed(false, "127.0.0.1:7878", "", 7880));
        assert!(!allowed(true, "127.0.0.1:7880", "http://evil.com", 7880));
        assert!(!allowed(true, "127.0.0.1:7880", "null", 7880));
    }

    #[test]
    fn repo_names() {
        assert!(valid_repo("temporalio", "saas-temporal"));
        assert!(valid_repo("a_b", "x.y"));
        assert!(!valid_repo("..", "x"));
        assert!(!valid_repo("a", ".git"));
        assert!(!valid_repo("a", "x/y"));
        assert!(!valid_repo("", "x"));
    }

    #[test]
    fn one_class_attribute() {
        let c = |status: &str| Checkout {
            repo: "o/r".into(),
            number: 1,
            clone: String::new(),
            path: "/p".into(),
            branch: String::new(),
            head_oid: String::new(),
            status: status.into(),
            closed_seen_at: None,
            updated_at: 0,
        };
        let cell = |status: &str| {
            let local = Local { checkouts: HashMap::from([("o/r#1".into(), c(status))]), running: HashMap::new(), claude: HashMap::new(), rex: false };
            open_cell("o/r#1", "/x", &local).into_string()
        };
        assert!(cell("error: boom").contains(r#"<div class="muted small bad" title="/p">error: boom</div>"#));
        assert!(cell("not updated: dirty").contains(r#"<div class="muted small" title="/p">"#));
        let review = |rex: bool, action: &str| {
            let local = Local { checkouts: HashMap::new(), running: HashMap::new(), claude: HashMap::new(), rex };
            open_cell("o/r#1", action, &local).into_string()
        };
        assert!(review(true, "/item/x/open").contains(r#"action="/item/x/review""#));
        assert!(!review(false, "/item/x/open").contains("Review"));
        assert_eq!(tag_class("failed"), "tag bad");
        assert_eq!(tag_class("running"), "tag");
    }
}

/// Checkout records, in-progress jobs and Claude sessions, keyed by "owner/repo#N".
struct Local {
    checkouts: HashMap<String, Checkout>,
    running: HashMap<String, String>,
    claude: HashMap<String, Vec<Session>>,
    /// Claude sessions come from Rex, so PRs get a Review button.
    rex: bool,
}

impl Local {
    fn load(app: &App) -> Local {
        let checkouts: HashMap<String, Checkout> =
            app.store.checkouts().unwrap_or_default().into_iter().map(|c| (key(&c.repo, c.number), c)).collect();
        // A session belongs to a PR the app linked it to, or whose ghimby checkout it runs in.
        let mut claude: HashMap<String, Vec<Session>> = HashMap::new();
        for s in app.claude_sessions().iter() {
            let in_checkout = checkouts.iter().filter(|(_, c)| !c.path.is_empty() && std::path::Path::new(&s.cwd).starts_with(&c.path)).map(|(k, _)| k);
            let mut keys: Vec<&String> = s.prs.iter().chain(in_checkout).collect();
            keys.sort();
            keys.dedup();
            for k in keys {
                claude.entry(k.clone()).or_default().push(s.clone());
            }
        }
        Local { checkouts, running: app.checkouts.running.lock().unwrap().clone(), claude, rex: app.rex_enabled() }
    }
}

/// Links a PR row to its Claude sessions; a dot marks one that finished since you last opened it.
fn claude_badges(it: &Item, local: &Local) -> Markup {
    let Some(k) = crate::prpage::item_key(it) else { return html! {} };
    html! {
        @for s in local.claude.get(&k).into_iter().flatten() {
            (claude_link(s, "tag", html! { @if s.unseen { "● " } "Claude" }))
        }
    }
}

/// Opens a session: a claude:// link for the desktop app, or a post that focuses its Rex pane.
fn claude_link(s: &Session, class: &str, body: Markup) -> Markup {
    let title = format!("Open Claude session: {}", s.title);
    html! {
        @if let Some(href) = s.link() {
            a class=(class) href=(href) title=(title) { (body) }
        } @else {
            form.inline method="post" action="/claude/focus" {
                input type="hidden" name="id" value=(s.id);
                button class=(format!("{class} link").trim()) title=(title) { (body) }
            }
        }
    }
}

/// Sessions whose last turn ended after you last opened them.
fn claude_section(app: &App, now: i64) -> Markup {
    if !app.claude_active() {
        return html! {};
    }
    let all = app.claude_sessions();
    let unseen = all.iter().filter(|s| s.unseen).count();
    let working = all.iter().filter(|s| s.working).count();
    let mut rows: Vec<&Session> = all.iter().filter(|s| s.unseen || s.working).collect();
    rows.sort_by_key(|s| !s.working);
    let error = app.claude_error();
    html! {
        h2 title="Claude sessions that are working, waiting on you, or whose last turn ended after you last opened them" {
            "Claude " span.muted { "(" (unseen) " waiting, " (working) " working, " (all.len()) " open)" }
            " " (no_sleep_toggle(app, &all))
        }
        @if !error.is_empty() {
            p.muted.small.bad { "Couldn't list Rex panes: " (error) }
        }
        @if !rows.is_empty() {
            table data-sort-key="ghimby-sort-claude" data-sort-default="finished" data-sort-desc="finished" {
                tr {
                    th data-sort="session" { "Session" } th data-sort="project" { "Project" } th data-sort="status" { "Status" }
                    th data-sort="finished" { "Finished" } th { "" }
                }
                @for s in rows {
                    tr {
                        td data-v=(s.title.to_lowercase()) { (claude_link(s, "", html! { (s.title) })) }
                        td.nowrap.muted title=(s.cwd) { (s.project()) }
                        td data-v=(format!("{} {}", s.status, s.detail).to_lowercase()) {
                            @if !s.status.is_empty() { span class=(tag_class(&s.status)) { (s.status.replace('_', " ")) } } (s.detail)
                        }
                        @if s.working {
                            // Sorts as finishing after everything else.
                            td.nowrap.muted data-v=(i64::MAX) { "" }
                        } @else {
                            td.nowrap.muted data-v=(s.finished_at) { (ago(now - s.finished_at / 1000)) }
                        }
                        td {
                            @if !s.working {
                                form method="post" action="/claude/dismiss" style="display:inline" {
                                    input type="hidden" name="id" value=(s.id);
                                    input type="hidden" name="finished_at" value=(s.finished_at);
                                    button title="Hide until this session finishes another turn or needs you again." { "Dismiss" }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Turns `no_sleep` on or off, saying whether it's holding the machine awake now.
fn no_sleep_toggle(app: &App, all: &[Session]) -> Markup {
    if !crate::awake::SUPPORTED {
        return html! {};
    }
    let on = app.no_sleep();
    let working = all.iter().filter(|s| s.working).count();
    let error = app.awake.error();
    let note = if !on {
        String::new()
    } else if !error.is_empty() {
        format!("couldn't keep awake: {error}")
    } else if app.awake.held() {
        format!("keeping awake: {working} working")
    } else {
        "nothing working".into()
    };
    html! {
        form.inline method="post" action="/claude/no-sleep" {
            input type="hidden" name="on" value=(if on { "false" } else { "true" });
            button class=(if on { "tag good" } else { "tag" }) title="Keep the machine from idle-sleeping while a Claude session is working." {
                "No sleep: " (if on { "on" } else { "off" })
            }
        }
        @if !note.is_empty() {
            " " span class=(if error.is_empty() { "muted small" } else { "small bad" }) { (note) }
        }
    }
}

/// One class attribute: maud emits `span.tag class=[..]` as two, and browsers drop the second.
fn tag_class(status: &str) -> String {
    match status_class(status) {
        Some(c) => format!("tag {c}"),
        None => "tag".into(),
    }
}

fn status_class(status: &str) -> Option<&'static str> {
    match status {
        "completed" | "review_ready" | "done" => Some("good"),
        "blocked" | "failed" | "error" => Some("bad"),
        _ => None,
    }
}

fn local_cell(it: &Item, local: &Local) -> Markup {
    let Some(k) = crate::prpage::item_key(it) else { return html! {} };
    open_cell(&k, &format!("/item/{}/open", it.id), local)
}

/// The Open button, posting to `action`, with the checkout's progress or problem for key `k`.
fn open_cell(k: &str, action: &str, local: &Local) -> Markup {
    let checkout = local.checkouts.get(k);
    html! {
        form method="post" action=(action) style="display:inline" {
            button title="Check out in a worktree and open the editor" { "Open" }
        }
        @if local.rex && let Some(review) = action.strip_suffix("/open") {
            " "
            form method="post" action=(format!("{review}/review")) style="display:inline" {
                button title="Open, then start a Claude review in a Rex tab, or go to the one already running there" { "Review" }
            }
        }
        @if let Some(msg) = local.running.get(k) {
            div.muted { (msg) "…" }
        } @else if let Some(c) = checkout.filter(|c| !matches!(c.status.as_str(), "" | "created" | "updated" | "up to date")) {
            // Only problems are worth showing; a successful Open speaks for itself.
            div.muted.small.bad[c.status.starts_with("error")] title=(c.path) { (c.status) }
        }
    }
}

/// Sorts PRs with a local checkout first.
fn local_sort(it: &Item, local: &Local) -> &'static str {
    match crate::prpage::item_key(it) {
        Some(k) if local.checkouts.contains_key(&k) || local.running.contains_key(&k) => "0",
        _ => "1",
    }
}

/// A pill for a PR's current approval or requested changes, naming who in the tooltip.
fn review_badge(it: &Item) -> Markup {
    let who = |f: &str| match it.get(f) {
        Value::List(xs) => xs.iter().filter_map(|x| if let Value::Str(s) = x { Some(s.as_str()) } else { None }).collect::<Vec<_>>().join(", "),
        _ => String::new(),
    };
    match str_field(it, "review_decision") {
        "approved" => html! { span.tag.good title=(format!("Approved by {}", who("approved_by"))) { "✓ approved" } },
        "changes_requested" => {
            html! { span.tag.bad title=(format!("Changes requested by {}", who("changes_requested_by"))) { "✗ changes requested" } }
        }
        _ => html! {},
    }
}

/// Dismiss and Ignore buttons, or the one undo button when either is in force.
/// Marking returns to the inbox; clearing returns to `back`, a local path.
fn ignore_button(it: &Item, back: &str) -> Markup {
    let on = |f| matches!(it.get(f), Value::Bool(true));
    let action = format!("/item/{}/ignore", it.id);
    let clear = |label: &str, title: &str| html! {
        form method="post" action=(action) style="display:inline" {
            input type="hidden" name="back" value=(back);
            button title=(title) { (label) }
        }
    };
    let mark = |kind: &str, label: &str, title: &str| html! {
        form method="post" action=(action) style="display:inline" {
            input type="hidden" name="mark" value=(kind);
            button title=(title) { (label) }
        }
    };
    html! {
        @if on("ignored") {
            (clear("Unignore", "Stop setting the ignored field on this item"))
        } @else if on("dismissed") {
            (clear("Undismiss", "Stop setting the dismissed field on this item"))
        } @else {
            (mark("dismiss", "Dismiss", "Set the dismissed field until another human comments, reviews or pushes"))
            " "
            (mark("ignore", "Ignore", "Set the ignored field until a human mentions you, requests your review or assigns you"))
        }
    }
}

const CSS: &str = r#"
th[data-sort] { cursor: pointer; user-select: none; white-space: nowrap; }
th[data-sort]:hover { text-decoration: underline; }
th.asc::after { content: " ▲"; font-size: 0.8em; }
th.desc::after { content: " ▼"; font-size: 0.8em; }
:root { --fg:#1f2328; --muted:#656d76; --bg:#fff; --card:#f6f8fa; --border:#d0d7de; --accent:#0969da; --bad:#cf222e; --good:#1a7f37; }
@media (prefers-color-scheme: dark) { :root { --fg:#e6edf3; --muted:#8d96a0; --bg:#0d1117; --card:#161b22; --border:#30363d; --accent:#4493f8; --bad:#f85149; --good:#3fb950; } }
* { box-sizing: border-box; }
body { font: 14px/1.5 -apple-system, system-ui, sans-serif; color: var(--fg); background: var(--bg); margin: 0 auto; padding: 16px; max-width: 1200px; }
a { color: var(--accent); text-decoration: none; } a:hover { text-decoration: underline; }
nav { display: flex; gap: 16px; align-items: center; border-bottom: 1px solid var(--border); padding-bottom: 8px; margin-bottom: 16px; }
nav .gh { margin-left: auto; color: var(--muted); }
table { border-collapse: collapse; width: 100%; }
td, th { text-align: left; padding: 4px 8px; border-bottom: 1px solid var(--border); vertical-align: top; }
th { color: var(--muted); font-weight: 500; }
.muted { color: var(--muted); } .bad { color: var(--bad); } .good { color: var(--good); }
.tag.good { border-color: var(--good); } .tag.bad { border-color: var(--bad); }
.tag { display: inline-block; font-size: 12px; padding: 0 6px; border: 1px solid var(--border); border-radius: 10px; margin-right: 4px; }
form.inline { display: inline; }
button.link { background: none; color: var(--accent); } button.link:not(.tag) { border: none; padding: 0; text-align: left; }
button.link:hover { text-decoration: underline; }
.card { background: var(--card); border: 1px solid var(--border); border-radius: 6px; padding: 8px 12px; margin: 8px 0; }
details > summary { cursor: pointer; padding: 4px 0; }
textarea, input[type=text], input[type=password], select { font: 13px ui-monospace, monospace; color: var(--fg); background: var(--bg); border: 1px solid var(--border); border-radius: 4px; padding: 4px 6px; }
textarea { width: 100%; min-height: 260px; }
button { font: inherit; padding: 4px 12px; border: 1px solid var(--border); border-radius: 6px; background: var(--card); color: var(--fg); cursor: pointer; }
code { font: 12px ui-monospace, monospace; }
.nowrap { white-space: nowrap; }
.small { font-size: 12px; }
.handle { cursor: grab; border: none; background: none; padding: 0 4px; color: var(--muted); font-size: 16px; }
tr.dragging { opacity: 0.4; }
:root { --add:#e6ffec; --del:#ffebe9; --merged:#8250df; }
@media (prefers-color-scheme: dark) { :root { --add:rgba(46,160,67,0.15); --del:rgba(248,81,73,0.15); --merged:#ab7df8; } }
.merged { color: var(--merged); }
.md img { max-width: 100%; }
.md pre, pre.hunk { background: var(--card); padding: 8px; overflow: auto; border-radius: 6px; font: 12px ui-monospace, monospace; }
.md blockquote { color: var(--muted); border-left: 3px solid var(--border); margin: 0; padding-left: 8px; }
.md table td, .md table th { border: 1px solid var(--border); }
details.file { border: 1px solid var(--border); border-radius: 6px; margin: 12px 0; }
details.file > summary { background: var(--card); padding: 6px 8px; position: sticky; top: 0; z-index: 1; }
table.diff { font: 12px/1.45 ui-monospace, monospace; }
table.diff td { border: none; padding: 0 6px; }
table.diff td.code { white-space: pre-wrap; word-break: break-all; width: 100%; }
table.diff td.ln { color: var(--muted); text-align: right; user-select: none; white-space: nowrap; }
table.diff tr.add td { background: var(--add); }
table.diff tr.del td { background: var(--del); }
table.diff tr.hunk td { color: var(--muted); background: var(--card); }
.thread { margin: 6px 0; padding: 4px 10px; border: 1px solid var(--border); border-radius: 6px; background: var(--bg); font: 14px/1.5 -apple-system, system-ui, sans-serif; white-space: normal; word-break: normal; }
.comment + .comment { border-top: 1px solid var(--border); margin-top: 6px; padding-top: 6px; }
"#;

fn page(title: &str, body: Markup) -> Markup {
    html! {
        (DOCTYPE)
        html {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1";
                title { (title) " · ghimby" }
                link rel="icon" type="image/svg+xml" href="/favicon.svg";
                style { (PreEscaped(CSS)) }
                script src="/js/confirm.js" {}
            }
            body {
                nav {
                    a href="/" { "Inbox" }
                    a href="/rules" { "Rules" }
                    a href="/settings" { "Settings" }
                    a.gh href=(crate::update::REPO_URL) target="_blank" rel="noopener" { "ghimby " (crate::update::VERSION) }
                }
                (body)
            }
        }
    }
}

fn ago(secs: i64) -> String {
    let s = secs.max(0);
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m", s / 60),
        3600..86400 => format!("{}h", s / 3600),
        _ => format!("{}d", s / 86400),
    }
}

fn fmt_value(v: &Value, now: i64) -> String {
    match v {
        Value::Null => "null".into(),
        Value::Bool(b) => b.to_string(),
        Value::Int(n) => n.to_string(),
        Value::Str(s) => rules::quote(s),
        Value::Time(t) => format!("{} ({} ago)", chrono::DateTime::from_timestamp(*t, 0).map(|d| d.to_rfc3339()).unwrap_or_default(), ago(now - t)),
        Value::Duration(d) => ago(*d),
        Value::List(xs) => format!("[{}]", xs.iter().map(|x| fmt_value(x, now)).collect::<Vec<_>>().join(", ")),
        Value::Sets(sets) => {
            let mut counts: BTreeMap<String, usize> = BTreeMap::new();
            for s in sets {
                *counts.entry(s.join(" ")).or_default() += 1;
            }
            counts
                .iter()
                .map(|(k, n)| format!("{n} file(s): {}", if k.is_empty() { "(no owners)" } else { k }))
                .collect::<Vec<_>>()
                .join("\n")
        }
    }
}

fn updated(it: &Item) -> i64 {
    match it.get("updated") {
        Value::Time(t) => *t,
        _ => 0,
    }
}

/// "+a −d" for PRs, sorting by total lines changed.
fn size_cell(it: &Item) -> Markup {
    let int = |f: &str| match it.get(f) {
        Value::Int(n) => Some(*n),
        _ => None,
    };
    match (int("additions"), int("deletions")) {
        (Some(a), Some(d)) => html! {
            td.nowrap.small data-v=(a + d) title=[int("changed_files").map(|n| format!("{n} files"))] {
                span.good { "+" (a) } " " span.bad { "−" (d) }
            }
        },
        _ => html! { td data-v="" {} },
    }
}

fn str_field<'a>(it: &'a Item, f: &str) -> &'a str {
    match it.get(f) {
        Value::Str(s) => s,
        _ => "",
    }
}

fn item_rows(items: &[(&Item, Decision)], limit: usize, now: i64, local: &Local) -> Markup {
    html! {
        table.items {
            tr {
                th data-sort="pr" { "PR" } th data-sort="title" { "Title" } th data-sort="author" { "Author" }
                th data-sort="size" title="Lines added and removed" { "Size" } th data-sort="rule" { "Rule" } th data-sort="updated" { "Updated" } th data-sort="local" { "Local" } th { "" }
            }
            @for (it, d) in items.iter().take(limit) {
                tr {
                    td.nowrap { a href=(it.url) target="_blank" { (it.label) } }
                    td data-v=(it.title.to_lowercase()) {
                        @match (crate::prpage::item_key(it), it.get("repo"), it.get("number")) {
                            (Some(_), Value::Str(r), Value::Int(n)) => a href=(pr::href(r, *n)) { (it.title) },
                            _ => (it.title),
                        }
                        " "
                        (review_badge(it))
                        (claude_badges(it, local))
                        @for t in &d.tags { span.tag { (t) } }
                        @if !d.errors.is_empty() { span.tag.bad title=(d.errors.join("\n")) { "rule error" } }
                    }
                    td.nowrap.muted {
                        @match (it.get("repo"), str_field(it, "author")) {
                            (Value::Str(r), a) if !a.is_empty() => a href=(pr::author_prs(r, a)) target="_blank" { (a) },
                            (_, a) => (a),
                        }
                    }
                    (size_cell(it))
                    td.nowrap.muted title=(format!("GitHub reason: {}", str_field(it, "reason"))) { (d.rule) }
                    td.nowrap.muted data-v=(updated(it)) { a href=(format!("/item/{}", it.id)) title="Why?" { (ago(now - updated(it))) } }
                    td style="max-width:220px" data-v=(local_sort(it, local)) { (local_cell(it, local)) }
                    td.nowrap { (ignore_button(it, "/")) }
                }
            }
        }
        @if items.len() > limit { p.muted { "…and " (items.len() - limit) " more" } }
    }
}

fn status_bar(app: &App) -> Markup {
    let s = app.status.lock().unwrap().clone();
    let now = now();
    html! {
        div.card #status {
            form method="post" action="/sync" style="display:inline" { button { "Sync now" } }
            " "
            @if s.running { span { "Syncing: " (s.message) } }
            @else if let Some(t) = s.last_ok { span.muted { "Last synced " (ago(now - t)) " ago" } }
            @else { span.muted { "Not synced yet" } }
            @if let Some(e) = &s.last_error { div.bad { "Last sync failed: " (e) } }
        }
    }
}

fn compile_current(app: &App) -> Result<Compiled, Markup> {
    let text = app.current_rules().unwrap_or_default();
    app.compile(&text).map_err(|errs| {
        html! { div.card.bad { "Saved rules don't compile; everything is shown. " a href="/rules" { "Fix them" } ul { @for (l, e) in errs { li { "line " (l) ": " (e) } } } } }
    })
}

async fn inbox(State(app): S) -> Markup {
    let now = now();
    // Read before the items so a change in between still triggers a reload.
    let version = app.changes.version();
    let local = Local::load(&app);
    let items = app.items();
    let compiled = compile_current(&app);
    let decided: Vec<(&Item, Decision)> = items
        .iter()
        .map(|it| {
            let d = match &compiled {
                Ok(c) => c.decide(it, now),
                Err(_) => Decision { show: true, rule: "default".into(), tags: vec![], errors: vec![] },
            };
            (it, d)
        })
        .collect();
    let mut shown = Vec::new();
    let mut hidden: BTreeMap<String, Vec<(&Item, Decision)>> = BTreeMap::new();
    for (it, d) in decided {
        if d.show {
            shown.push((it, d));
        } else {
            hidden.entry(d.rule.clone()).or_default().push((it, d));
        }
    }
    shown.sort_by_key(|(it, _)| -updated(it));
    let mut hidden: Vec<_> = hidden.into_iter().collect();
    hidden.sort_by_key(|(_, v)| std::cmp::Reverse(v.len()));
    let errored = shown.iter().chain(hidden.iter().flat_map(|(_, v)| v)).filter(|(_, d)| !d.errors.is_empty()).count();
    page(
        "Inbox",
        html! {
            (status_bar(&app))
            @if let Err(m) = &compiled { (m) }
            @if errored > 0 { div.card.bad { (errored) " item(s) hit rule errors; hover the \"rule error\" tag for details." } }
            (claude_section(&app, now))
            h2 { "Shown " span.muted { "(" (shown.len()) ")" } }
            (item_rows(&shown, usize::MAX, now, &local))
            h2 { "Hidden " span.muted { "(" (hidden.iter().map(|(_, v)| v.len()).sum::<usize>()) ")" } }
            @for (rule, v) in &hidden {
                details data-k=(rule) {
                    summary { "by " b { (rule) } " " span.muted { "(" (v.len()) ")" } }
                    (item_rows(v, 300, now, &local))
                }
            }
            script src="/js/live.js" data-version=(version) {}
            script src="/js/sort.js" {}
        },
    )
}

/// Pushes "version" when the inbox changes and "status" when the sync status line changes.
/// An open stream means a visible inbox tab, which keeps background syncing going.
async fn events(State(app): S) -> impl IntoResponse {
    let viewer = app.viewer();
    let rx = app.changes.subscribe();
    let tick = tokio::time::interval(std::time::Duration::from_secs(1));
    let stream = futures::stream::unfold((app, rx, tick, None::<u64>, String::new()), |(app, mut rx, mut tick, sent, status)| async move {
        loop {
            let v = *rx.borrow_and_update();
            if sent != Some(v) {
                let ev = Event::default().event("version").data(v.to_string());
                return Some((Ok::<_, Infallible>(ev), (app, rx, tick, Some(v), status)));
            }
            let now_status = status_bar(&app).into_string().replace('\n', " ");
            if now_status != status {
                let ev = Event::default().event("status").data(now_status.clone());
                return Some((Ok(ev), (app, rx, tick, sent, now_status)));
            }
            tokio::select! {
                r = rx.changed() => r.ok()?,
                _ = tick.tick() => {}
            }
        }
    });
    let stream = stream.map(move |ev| {
        let _ = &viewer;
        ev
    });
    Sse::new(stream).keep_alive(KeepAlive::default())
}

/// Reloads the inbox when it changes, but only while the window is in the background, right as it
/// regains focus, or soon after the tab shows, never while the pointer is on a link or button. Keeps
/// scroll and open groups. Listens only while visible, since that's what keeps the server syncing.
const LIVE_JS: &str = r#"
(() => {
  const KEY = "ghimby-inbox";
  let restored = false;
  try {
    const s = JSON.parse(sessionStorage.getItem(KEY) || "null");
    sessionStorage.removeItem(KEY);
    if (s) {
      restored = true;
      document.querySelectorAll("details[data-k]").forEach(d => { if (s.open.includes(d.dataset.k)) d.open = true; });
      window.scrollTo(0, s.y);
    }
  } catch (e) {}
  const version = document.currentScript.dataset.version;
  let stale = false, overLink = false;
  const interactive = "a, button, summary, input, select, textarea, label";
  document.addEventListener("mouseover", e => { overLink = !!e.target.closest(interactive); maybe(false); });
  document.documentElement.addEventListener("mouseleave", () => { overLink = false; maybe(false); });
  function reload() {
    try {
      const open = [...document.querySelectorAll("details[data-k]")].filter(d => d.open).map(d => d.dataset.k);
      sessionStorage.setItem(KEY, JSON.stringify({ open, y: window.scrollY }));
    } catch (e) {}
    location.reload();
  }
  // Showing the tab may start a sync; let its result reload the page for a short while after.
  const GRACE = 30000;
  let shown = restored ? 0 : Date.now();
  // focusing: the window just came forward, the one moment a focused page may reload.
  function maybe(focusing) {
    if (!stale) return;
    if (document.hidden) return reload();
    if (overLink) return;
    if (focusing || !document.hasFocus() || Date.now() - shown < GRACE) reload();
  }
  let es = null;
  function listen() {
    if (document.hidden) {
      if (es) es.close();
      es = null;
      return;
    }
    if (es) return;
    es = new EventSource("/events");
    es.addEventListener("version", e => { if (e.data !== version) { stale = true; maybe(false); } });
    es.addEventListener("status", e => {
      const el = document.getElementById("status");
      if (!el || el.matches(":hover")) return;
      const t = document.createElement("template");
      t.innerHTML = e.data;
      const next = t.content.firstElementChild;
      if (next && next.innerHTML !== el.innerHTML) el.innerHTML = next.innerHTML;
    });
  }
  window.addEventListener("focus", () => maybe(true));
  document.addEventListener("visibilitychange", () => {
    if (!document.hidden) shown = Date.now();
    listen();
    maybe(!document.hidden);
  });
  listen();
})();
"#;

/// Click a column title to sort a table by it; click again to reverse. Each table's sort is
/// remembered per browser under its `data-sort-key`, and item tables share one. Cells sort by
/// `data-v` when present, else their text; numbers compare numerically. Columns listed in
/// `data-sort-desc` start newest first.
const SORT_JS: &str = r#"
(() => {
  const tables = () => document.querySelectorAll("table.items, table[data-sort-key]");
  const key = t => t.dataset.sortKey || "ghimby-sort";
  const desc = t => (t.dataset.sortDesc || "updated").split(" ");
  const state = t => {
    let s = null;
    try { s = JSON.parse(localStorage.getItem(key(t))); } catch (e) {}
    return s || { col: t.dataset.sortDefault || "updated", dir: -1 };
  };
  const val = td => td.dataset.v ?? td.textContent.trim().toLowerCase();
  const cmp = (x, y) => {
    const nx = Number(x), ny = Number(y);
    if (x !== "" && y !== "" && !isNaN(nx) && !isNaN(ny)) return nx - ny;
    return x.localeCompare(y, undefined, { numeric: true });
  };
  function apply() {
    tables().forEach(t => {
      const s = state(t);
      const head = [...t.rows[0].cells];
      head.forEach(th => {
        th.classList.toggle("asc", th.dataset.sort === s.col && s.dir > 0);
        th.classList.toggle("desc", th.dataset.sort === s.col && s.dir < 0);
      });
      const i = head.findIndex(th => th.dataset.sort === s.col);
      if (i < 0) return;
      const rows = [...t.rows].slice(1);
      rows.sort((a, b) => cmp(val(a.cells[i]), val(b.cells[i])) * s.dir);
      rows.forEach(r => r.parentNode.appendChild(r));
    });
  }
  document.addEventListener("click", e => {
    const th = e.target.closest("th[data-sort]");
    const t = th && th.closest("table.items, table[data-sort-key]");
    if (!t) return;
    const col = th.dataset.sort, s = state(t);
    const next = s.col === col ? { col, dir: -s.dir } : { col, dir: desc(t).includes(col) ? -1 : 1 };
    try { localStorage.setItem(key(t), JSON.stringify(next)); } catch (e) {}
    apply();
  });
  apply();
})();
"#;

async fn sync(State(app): S) -> Redirect {
    app.kick.notify_one();
    Redirect::to("/")
}

async fn item_page(State(app): S, Path(id): Path<String>) -> Response {
    let now = now();
    let items = app.items();
    let Some(it) = items.iter().find(|it| it.id == id) else {
        return (axum::http::StatusCode::NOT_FOUND, "no such item").into_response();
    };
    let decision = compile_current(&app).ok().map(|c| c.decide(it, now));
    page(
        &it.label,
        html! {
            h2 { a href=(it.url) target="_blank" { (it.label) } " " (it.title) }
            @if let Some(d) = decision {
                div.card {
                    @if d.show { span.good { "Shown" } } @else { span.bad { "Hidden" } }
                    " by rule " b { (d.rule) }
                    @if !d.tags.is_empty() { ", tags: " @for t in &d.tags { span.tag { (t) } } }
                    @for e in &d.errors { div.bad { (e) } }
                }
            }
            p.muted { "Fields available to rules:" }
            table {
                @for (k, v) in &it.fields {
                    tr { td { code { (k) } } td { pre style="margin:0;white-space:pre-wrap" { code { (fmt_value(v, now)) } } } }
                }
            }
        },
    )
    .into_response()
}

struct Preview {
    errors: Vec<(usize, String)>,
    before_shown: usize,
    after_shown: usize,
    changed: Vec<(Item, Decision, Decision)>,
}

fn preview(app: &App, text: &str) -> Preview {
    let now = now();
    let new = match app.compile(text) {
        Ok(c) => c,
        Err(errors) => return Preview { errors, before_shown: 0, after_shown: 0, changed: vec![] },
    };
    let old = compile_current(app).ok();
    let mut p = Preview { errors: vec![], before_shown: 0, after_shown: 0, changed: vec![] };
    for it in app.items().iter() {
        let a = old.as_ref().map(|c| c.decide(it, now));
        let b = new.decide(it, now);
        let a_show = a.as_ref().is_none_or(|a| a.show);
        p.before_shown += a_show as usize;
        p.after_shown += b.show as usize;
        if let Some(a) = a
            && (a.show != b.show || a.tags != b.tags)
        {
            p.changed.push((it.clone(), a, b));
        }
    }
    p
}

fn rules_editor(app: &App, text: &str, pv: Option<Preview>, saved: bool) -> Markup {
    let parsed = app.compile(text).ok();
    let blank_rows = 2;
    html! {
        @if saved { div.card.good { "Saved." } }
        @if let Some(p) = &pv {
            @if !p.errors.is_empty() {
                div.card.bad { "Not saved, the rules have errors:" ul { @for (l, e) in &p.errors { li { "line " (l) ": " (e) } } } }
            } @else {
                div.card {
                    b { "Preview: " } (p.before_shown) " shown now → " (p.after_shown) " shown with these rules. "
                    (p.changed.len()) " item(s) change."
                    @if !p.changed.is_empty() {
                        table {
                            tr { th { "" } th { "Title" } th { "Now" } th { "With these rules" } }
                            @for (it, a, b) in p.changed.iter().take(300) {
                                tr {
                                    td.nowrap { a href=(it.url) target="_blank" { (it.label) } }
                                    td { (it.title) }
                                    td.nowrap { (if a.show { "shown" } else { "hidden" }) " by " (a.rule) @for t in &a.tags { " " span.tag { (t) } } }
                                    td.nowrap { (if b.show { "shown" } else { "hidden" }) " by " (b.rule) @for t in &b.tags { " " span.tag { (t) } } }
                                }
                            }
                        }
                    }
                }
            }
        }
        h2 { "Rules as text" }
        p.muted { "One rule per line: " code { "show|hide|tag \"name\" if <condition>" } ", then " code { "default show|hide" } ". The first show or hide that matches decides; tags accumulate. " code { "#" } " starts a comment." }
        form method="post" action="/rules" {
            textarea name="text" spellcheck="false" { (text) }
            p { button name="op" value="preview" { "Preview" } " " button name="op" value="save" { "Save" } }
        }
        @if let Some(c) = &parsed {
            h2 { "Rules as a form" }
            p.muted { "Same rules, edited row by row. Drag the handle to reorder (or focus it and use the arrow keys). Saving from here drops comments." }
            form #rule-form method="post" action="/rules/form" {
                table {
                    thead { tr { th { "" } th { "Action" } th { "Name" } th { "Condition" } th { "Delete" } } }
                    tbody #rule-rows {
                        @for (i, r) in c.program.rules.iter().enumerate() {
                            (form_row(i, Some(r.action), &r.name, &r.cond_src))
                        }
                        @for j in 0..blank_rows {
                            (form_row(c.program.rules.len() + j, None, "", ""))
                        }
                    }
                    tfoot { tr {
                        td {} td { "default" }
                        td colspan="3" {
                            select name="default" {
                                option value="show" selected[c.program.default == Action::Show] { "show" }
                                option value="hide" selected[c.program.default == Action::Hide] { "hide" }
                            }
                        }
                    } }
                }
                p { button name="op" value="preview" { "Preview" } " " button name="op" value="save" { "Save" } }
            }
            script src="/js/drag.js" {}
        }
        h2 { "Reference" }
        details {
            summary { "Fields" }
            table { @for f in app.schema().fields { tr { td { code { (f.name) } } td.muted { (f.help) } } } }
        }
        details {
            summary { "Functions and operators" }
            table { @for f in FUNCTIONS { tr { td { code { (f.name) } } td.muted { (f.help) } } } }
            p.muted {
                "Operators: " code { "== != < > <= >= in contains matches and or not" } ". "
                "Literals: " code { "\"string\" 42 true [\"a\", \"b\"] 14d 3h 30m" } ". "
                "Globs: " code { "*" } " stays within a path segment, " code { "**" } " crosses them. "
                "A comparison involving a field the item doesn't have is false."
            }
        }
    }
}

/// Reorders rule rows by dragging the handle; positions are written into hidden inputs on submit.
const DRAG_JS: &str = r#"
(() => {
  const form = document.getElementById('rule-form');
  const tb = document.getElementById('rule-rows');
  let dragged = null;
  tb.addEventListener('mousedown', e => {
    const h = e.target.closest('.handle');
    if (h) h.closest('tr').draggable = true;
  });
  tb.addEventListener('dragstart', e => {
    dragged = e.target.closest('tr');
    dragged.classList.add('dragging');
    e.dataTransfer.effectAllowed = 'move';
    e.dataTransfer.setData('text/plain', '');
  });
  tb.addEventListener('dragover', e => {
    if (!dragged) return;
    e.preventDefault();
    const tr = e.target.closest('tr');
    if (!tr || tr === dragged) return;
    const r = tr.getBoundingClientRect();
    tb.insertBefore(dragged, e.clientY > r.top + r.height / 2 ? tr.nextSibling : tr);
  });
  tb.addEventListener('dragend', () => {
    if (!dragged) return;
    dragged.classList.remove('dragging');
    dragged.draggable = false;
    dragged = null;
  });
  tb.addEventListener('keydown', e => {
    const h = e.target.closest('.handle');
    if (!h || (e.key !== 'ArrowUp' && e.key !== 'ArrowDown')) return;
    e.preventDefault();
    const tr = h.closest('tr');
    if (e.key === 'ArrowUp' && tr.previousElementSibling) tb.insertBefore(tr, tr.previousElementSibling);
    if (e.key === 'ArrowDown' && tr.nextElementSibling) tb.insertBefore(tr.nextElementSibling, tr);
    h.focus();
  });
  form.addEventListener('submit', () => {
    [...tb.rows].forEach((tr, i) => { tr.querySelector('input.pos').value = i; });
  });
})();
"#;

fn form_row(i: usize, action: Option<Action>, name: &str, cond: &str) -> Markup {
    html! {
        tr {
            td {
                button.handle type="button" title="Drag to reorder" aria-label="Reorder rule" { "⠿" }
                input.pos type="hidden" name=(format!("pos.{i}")) value=(i);
            }
            td {
                select name=(format!("action.{i}")) {
                    @for a in [Action::Show, Action::Hide, Action::Tag] {
                        option value=(a.as_str()) selected[action == Some(a)] { (a.as_str()) }
                    }
                }
            }
            td { input type="text" name=(format!("name.{i}")) value=(name) size="18"; }
            td style="width:60%" { input type="text" name=(format!("cond.{i}")) value=(cond) style="width:100%" placeholder=(if cond.is_empty() { "new rule condition" } else { "" }); }
            td { input type="checkbox" name=(format!("del.{i}")); }
        }
    }
}

#[derive(Deserialize)]
struct SavedQuery {
    saved: Option<String>,
}

async fn rules_page(State(app): S, Query(q): Query<SavedQuery>) -> Markup {
    let text = app.current_rules().unwrap_or_default();
    page("Rules", rules_editor(&app, &text, None, q.saved.is_some()))
}

fn submit_rules(app: &App, text: String, op: &str) -> Response {
    let pv = preview(app, &text);
    if op == "save" && pv.errors.is_empty() {
        if let Err(e) = app.store.save_rules(&text) {
            return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response();
        }
        app.changes.bump();
        return Redirect::to("/rules?saved=1").into_response();
    }
    page("Rules", rules_editor(app, &text, Some(pv), false)).into_response()
}

#[derive(Deserialize)]
struct RulesText {
    text: String,
    op: String,
}

async fn rules_text(State(app): S, Form(f): Form<RulesText>) -> Response {
    submit_rules(&app, f.text.replace("\r\n", "\n"), &f.op)
}

async fn rules_form(State(app): S, Form(fields): Form<Vec<(String, String)>>) -> Response {
    let mut op = String::new();
    let mut default = "show".to_string();
    let mut rows: BTreeMap<usize, BTreeMap<String, String>> = BTreeMap::new();
    for (k, v) in fields {
        match k.split_once('.') {
            Some((f, i)) => {
                if let Ok(i) = i.parse() {
                    rows.entry(i).or_default().insert(f.to_string(), v);
                }
            }
            None if k == "op" => op = v,
            None if k == "default" => default = v,
            None => {}
        }
    }
    let mut rows: Vec<_> = rows
        .into_values()
        .filter(|r| !r.contains_key("del") && r.get("cond").is_some_and(|c| !c.trim().is_empty()))
        .collect();
    rows.sort_by_key(|r| r.get("pos").and_then(|p| p.trim().parse::<i64>().ok()).unwrap_or(i64::MAX));
    let mut text = String::new();
    for (n, r) in rows.iter().enumerate() {
        let action = r.get("action").and_then(|a| Action::parse(a)).unwrap_or(Action::Show);
        let name = r.get("name").map(|s| s.trim()).filter(|s| !s.is_empty()).map(String::from).unwrap_or_else(|| format!("rule {}", n + 1));
        text += &rules::format_rule(action, &name, r.get("cond").map_or("", |s| s.as_str()));
        text.push('\n');
    }
    text += &format!("default {default}\n");
    submit_rules(&app, text, &op)
}

async fn settings_page(State(app): S) -> Markup {
    page(
        "Settings",
        html! {
            form method="post" action="/settings" {
                table {
                    @for s in SETTINGS {
                        @let v = app.store.setting(s.key).unwrap_or_default();
                        tr {
                            td { code { (s.key) } }
                            td {
                                @if s.key == "github_token" {
                                    input type="password" name=(s.key) value="" placeholder=(if v.is_empty() { "not set" } else { "set (leave empty to keep)" }) size="40";
                                    " " label { input type="checkbox" name="clear_token"; " clear" }
                                } @else if s.is_bool() {
                                    // Unchecked boxes aren't submitted, so the hidden false comes first and a checked true wins.
                                    input type="hidden" name=(s.key) value="false";
                                    input type="checkbox" name=(s.key) value="true" checked[v.trim() != "false"];
                                } @else if s.multiline {
                                    textarea name=(s.key) rows="3" style="min-height:0" { (v) }
                                } @else {
                                    input type="text" name=(s.key) value=(v) size="40";
                                }
                            }
                            td.muted { (s.help) }
                        }
                    }
                }
                p { button { "Save" } }
            }
            p.muted { "Signed in as " code { (app.store.setting("github.login").unwrap_or_default()) } }
            h2 { "Reset sync" }
            p.muted { "Forget synced notifications and re-fetch everything updated in the last " code { "sync_days" } " days. Cached PR details and CODEOWNERS are kept." }
            form method="post" action="/settings/reset-sync" data-confirm="Clear synced notifications and re-sync?" {
                button { "Reset sync" }
            }
            h2 { "PR checkouts" }
            p.muted { "Worktrees made by the Open button. Merged or closed PRs are removed automatically after " code { "checkout_cleanup_days" } " unless they have local changes." }
            @let checkouts = app.store.checkouts().unwrap_or_default();
            @if checkouts.is_empty() { p.muted { "None yet." } }
            table {
                @for c in &checkouts {
                    tr {
                        td.nowrap { (c.repo) "#" (c.number) }
                        td { code.small { (c.path) } }
                        td class=[(c.status.starts_with("error") || c.status.contains("kept")).then_some("bad")] { (c.status) }
                        td.nowrap {
                            form method="post" action="/checkouts/remove" style="display:inline" data-confirm="Remove this worktree?" {
                                input type="hidden" name="repo" value=(c.repo);
                                input type="hidden" name="number" value=(c.number);
                                button { "Remove" }
                            }
                            " "
                            form method="post" action="/checkouts/remove" style="display:inline" data-confirm="Remove this worktree and its branch even if it has local changes?" {
                                input type="hidden" name="repo" value=(c.repo);
                                input type="hidden" name="number" value=(c.number);
                                input type="hidden" name="force" value="1";
                                button { "Force remove" }
                            }
                        }
                    }
                }
            }
            h2 { "Local clones" }
            p.muted { "Found by scanning " code { "repo_roots" } ", plus " code { "repo_paths" } " overrides." }
            form method="post" action="/settings/rescan" { button { "Rescan" } }
            table {
                @for r in app.store.local_repos().unwrap_or_default() {
                    tr {
                        td.nowrap { (r.repo) }
                        td { code.small { (r.path) } }
                        td.muted.small { @if !r.others.is_empty() { "also at: " (r.others.join(", ")) } }
                    }
                }
            }
        },
    )
}

async fn rescan(State(app): S) -> Response {
    match checkout::scan(&app.store) {
        Ok(_) => Redirect::to("/settings").into_response(),
        Err(e) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn open_item(State(app): S, Path(id): Path<String>) -> Response {
    let items = app.items();
    let Some(it) = items.iter().find(|it| it.id == id) else {
        return (axum::http::StatusCode::NOT_FOUND, "no such item").into_response();
    };
    let (Value::Str(repo), Value::Int(number)) = (it.get("repo").clone(), it.get("number").clone()) else {
        return (axum::http::StatusCode::BAD_REQUEST, "not a pull request").into_response();
    };
    start_open(&app, repo, number);
    Redirect::to("/").into_response()
}

/// Checks out `repo`#`number` in a worktree and opens the editor, in the background.
fn start_open(app: &Arc<App>, repo: String, number: i64) {
    start_checkout(app, repo, number, checkout::Then::Editor);
}

fn start_checkout(app: &Arc<App>, repo: String, number: i64, then: checkout::Then) {
    // Show progress right away, before the task gets scheduled.
    app.checkouts.running.lock().unwrap().insert(key(&repo, number), "starting".into());
    let app = app.clone();
    tokio::spawn(async move { app.checkouts.open(&app.store, &repo, number, then).await });
}

/// Does what Open does, and focuses a Rex Claude pane already running in the PR's checkout or
/// else starts a review there, in the background.
async fn start_review(app: &Arc<App>, repo: String, number: i64) -> Result<(), String> {
    let path = app.store.checkout(&repo, number).ok().flatten().map(|c| c.path).filter(|p| !p.is_empty());
    let sessions = app.claude_sessions();
    let running = path.as_ref().and_then(|p| {
        sessions.iter().find(|s| s.pane.is_some() && !s.cwd.is_empty() && std::path::Path::new(&s.cwd).starts_with(p))
    });
    if let Some(s) = running {
        let rex = app.rex_cli().ok_or("rex not found; set rex_path")?;
        let (s, pane) = (s.clone(), s.pane.clone().unwrap());
        app.checkouts.running.lock().unwrap().insert(key(&repo, number), "starting".into());
        let app = app.clone();
        // Focused after Open, so the editor doesn't come up over the pane.
        tokio::spawn(async move {
            app.checkouts.open(&app.store, &repo, number, checkout::Then::Editor).await;
            if let Err(e) = crate::rex::focus(&rex, &pane).await {
                tracing::warn!("focusing Rex pane: {e:#}");
            } else if s.finished_at > 0 {
                let _ = app.mark_claude_seen(&s.id, s.finished_at);
            }
        });
        return Ok(());
    }
    let rex = app.rex_cli().ok_or("rex not found; set rex_path")?;
    let prompt = app.store.setting("review_prompt").unwrap_or_default();
    let command = app.store.setting("review_cmd").unwrap_or_default();
    start_checkout(app, repo, number, checkout::Then::Review { rex, command, prompt });
    Ok(())
}

async fn review_item(State(app): S, Path(id): Path<String>) -> Response {
    let items = app.items();
    let Some(it) = items.iter().find(|it| it.id == id) else {
        return (axum::http::StatusCode::NOT_FOUND, "no such item").into_response();
    };
    let (Value::Str(repo), Value::Int(number)) = (it.get("repo").clone(), it.get("number").clone()) else {
        return (axum::http::StatusCode::BAD_REQUEST, "not a pull request").into_response();
    };
    match start_review(&app, repo, number).await {
        Ok(()) => Redirect::to("/").into_response(),
        Err(e) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
    }
}

/// GitHub owner and repo names; anything else could escape clone_path.
fn valid_repo(owner: &str, name: &str) -> bool {
    let ok = |s: &str| !s.is_empty() && !s.starts_with('.') && s.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c));
    ok(owner) && ok(name)
}

#[derive(Deserialize)]
struct IgnoreForm {
    /// "ignore" or "dismiss"; absent clears the mark.
    mark: Option<String>,
    back: Option<String>,
}

async fn ignore_item(State(app): S, Path(id): Path<String>, Form(f): Form<IgnoreForm>) -> Response {
    let items = app.items();
    let Some(it) = items.iter().find(|it| it.id == id) else {
        return (axum::http::StatusCode::NOT_FOUND, "no such item").into_response();
    };
    let mark = match f.mark.as_deref() {
        None => None,
        Some("ignore") => Some(Mark::Ignore),
        Some("dismiss") => Some(Mark::Dismiss),
        Some(_) => return (axum::http::StatusCode::BAD_REQUEST, "bad mark").into_response(),
    };
    match app.set_mark(&it.url, &it.label, mark) {
        Ok(()) => {
            // Only same-site paths, so the form can't redirect elsewhere.
            let back = f.back.filter(|b| b.starts_with('/') && !b.starts_with("//"));
            Redirect::to(back.as_deref().unwrap_or("/")).into_response()
        }
        Err(e) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

#[derive(Deserialize)]
struct DismissForm {
    id: String,
    /// The turn end the button was rendered for, so a newer turn still shows.
    finished_at: i64,
}

async fn dismiss_claude(State(app): S, Form(f): Form<DismissForm>) -> Response {
    if !valid_claude_id(&f.id) {
        return (axum::http::StatusCode::BAD_REQUEST, "not a session id").into_response();
    }
    if let Err(e) = app.mark_claude_seen(&f.id, f.finished_at) {
        return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response();
    }
    Redirect::to("/").into_response()
}

/// Desktop `local_<uuid>`, a Claude session uuid, or a Rex `block:<uuid>`.
fn valid_claude_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 100 && id.chars().all(|c| c.is_ascii_alphanumeric() || "-_:".contains(c))
}

#[derive(Deserialize)]
struct FocusForm {
    id: String,
}

/// Brings a session's Rex pane to the front and counts its last turn as seen.
async fn focus_claude(State(app): S, Form(f): Form<FocusForm>) -> Response {
    let sessions = app.claude_sessions();
    let Some((s, pane)) = sessions.iter().find(|s| s.id == f.id).and_then(|s| Some((s, s.pane.as_ref()?))) else {
        return (axum::http::StatusCode::NOT_FOUND, "no such Rex pane; it may have closed").into_response();
    };
    let Some(rex) = app.rex_cli() else {
        return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "rex not found; set rex_path").into_response();
    };
    if let Err(e) = crate::rex::focus(&rex, pane).await {
        return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")).into_response();
    }
    if s.finished_at > 0
        && let Err(e) = app.mark_claude_seen(&s.id, s.finished_at)
    {
        tracing::warn!("marking Claude session seen: {e:#}");
    }
    Redirect::to("/").into_response()
}

#[derive(Deserialize)]
struct NoSleepForm {
    on: bool,
}

async fn no_sleep(State(app): S, Form(f): Form<NoSleepForm>) -> Response {
    if let Err(e) = app.store.set_setting("no_sleep", if f.on { "true" } else { "false" }) {
        return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response();
    }
    app.refresh_claude();
    Redirect::to("/").into_response()
}

#[derive(Deserialize)]
struct RemoveForm {
    repo: String,
    number: i64,
    force: Option<String>,
}

async fn remove_checkout(State(app): S, Form(f): Form<RemoveForm>) -> Response {
    let Ok(Some(c)) = app.store.checkout(&f.repo, f.number) else {
        return Redirect::to("/settings").into_response();
    };
    if let Err(e) = checkout::remove(&app.store, &c, f.force.is_some()).await {
        let mut c = c;
        c.status = format!("not removed: {e:#}");
        let _ = app.store.put_checkout(&c);
    }
    app.changes.bump();
    Redirect::to("/settings").into_response()
}

async fn reset_sync(State(app): S) -> Response {
    match app.reset_sync() {
        Ok(()) => Redirect::to("/").into_response(),
        Err(e) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn settings_save(State(app): S, Form(fields): Form<Vec<(String, String)>>) -> Response {
    let clear = fields.iter().any(|(k, _)| k == "clear_token");
    for (k, v) in &fields {
        let Some(s) = SETTINGS.iter().find(|s| s.key == k) else { continue };
        if s.key == "github_token" && v.is_empty() && !clear {
            continue;
        }
        let v = v.replace("\r\n", "\n");
        if let Err(e) = app.store.set_setting(s.key, v.trim()) {
            return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response();
        }
    }
    if clear {
        let _ = app.store.set_setting("github_token", "");
    }
    app.refresh_claude();
    app.rex_kick.notify_one();
    app.kick.notify_one();
    Redirect::to("/settings").into_response()
}
