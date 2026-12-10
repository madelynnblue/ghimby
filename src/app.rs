//! Shared state and the background sync loop.

use std::collections::HashSet;
use std::sync::atomic::{AtomicI64, Ordering::Relaxed};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use anyhow::{Result, bail};
use futures::StreamExt;
use tokio::sync::{Notify, watch};

use crate::changes::Changes;
use crate::checkout::{self, Checkouts};
use crate::item::{Item, Value};
use crate::source::github::GitHub;
use crate::rules::{self, Compiled, FieldDoc, Schema};
use crate::source::{Source, Status};
use crate::prpage::{self, PrPage};
use crate::source::set_message;
use crate::store::{Mark, Store, now};

/// Fields the app sets on every item, whatever its source.
const APP_FIELDS: &[FieldDoc] = &[
    FieldDoc {
        name: "ignored",
        help: "You clicked Ignore, and no human has named you since (mention, review request, assignment)",
    },
    FieldDoc {
        name: "dismissed",
        help: "You clicked Dismiss, and no other human has commented, reviewed or pushed since",
    },
];

/// Sets `ignored` and `dismissed` from the item's mark, if it's still in force.
fn apply_mark(it: &mut Item, mark: Option<&(Mark, i64)>) {
    let after = |field: &str, at: i64| matches!(it.get(field), Value::Time(t) if *t > at);
    let (ignored, dismissed) = match mark {
        Some(&(Mark::Ignore, at)) => (!after("last_named_me", at), false),
        // Items without PR or issue details only have the notification time to go on.
        Some(&(Mark::Dismiss, at)) => match it.get("last_activity") {
            Value::Null => (false, !after("updated", at)),
            _ => (false, !after("last_others_activity", at)),
        },
        None => (false, false),
    };
    it.set("ignored", Value::Bool(ignored));
    it.set("dismissed", Value::Bool(dismissed));
}

pub struct App {
    pub store: Store,
    pub sources: Vec<Arc<dyn Source>>,
    pub items: RwLock<Arc<Vec<Item>>>,
    pub status: Status,
    pub kick: Notify,
    pub github: Arc<GitHub>,
    pub checkouts: Checkouts,
    pub changes: Changes,
    /// Inbox tabs open and visible; background syncing waits for one.
    pub viewers: watch::Sender<usize>,
    pub synced_at: AtomicI64,
    /// Open Claude sessions, re-read every few seconds while an inbox tab is visible.
    pub claude: RwLock<Arc<Vec<crate::claude::Session>>>,
    /// The latest from the Rex watcher.
    pub rex: RwLock<RexState>,
    /// Restarts the Rex watcher, as after a settings change.
    pub rex_kick: Notify,
    /// Holds off idle sleep while sessions work and `no_sleep` is on.
    pub awake: crate::awake::Awake,
}

/// Claude panes in Rex, as the watcher last saw them.
#[derive(Default)]
pub struct RexState {
    pub sessions: Vec<crate::claude::Session>,
    /// The watcher is connected; false while Rex isn't running or isn't a source.
    pub ok: bool,
    /// Why the watcher failed, when Rex was chosen explicitly.
    pub error: String,
}

/// How often to reread every Rex pane, in case an event was missed.
const REX_RESYNC: Duration = Duration::from_secs(300);

/// Without a visible inbox tab, sync only this often, so auto-update and checkout cleanup still run.
const IDLE_SECS: i64 = 86400;

/// Counts as a viewer until dropped.
pub struct Viewer(Arc<App>);

impl Drop for Viewer {
    fn drop(&mut self) {
        self.0.viewers.send_modify(|n| *n -= 1);
    }
}

impl App {
    pub fn schema(&self) -> Schema {
        let mut s = Schema::default();
        s.extend(APP_FIELDS);
        for src in &self.sources {
            s.extend(src.fields());
        }
        s
    }

    pub fn compile(&self, text: &str) -> Result<Compiled, Vec<(usize, String)>> {
        rules::compile(text, &self.schema())
    }

    pub fn current_rules(&self) -> Result<String> {
        Ok(self.store.rules()?.unwrap_or_default())
    }

    pub fn rebuild_items(&self) -> Result<()> {
        let mut all = Vec::new();
        for src in &self.sources {
            all.extend(src.items()?);
        }
        let marks = self.store.marks()?;
        for it in &mut all {
            apply_mark(it, marks.get(&it.url));
        }
        let mut items = self.items.write().unwrap();
        if **items != all {
            *items = Arc::new(all);
            self.changes.bump();
        }
        Ok(())
    }

    /// Records an Ignore or Dismiss click and updates items in place, avoiding a full rebuild.
    pub fn set_mark(&self, url: &str, label: &str, mark: Option<Mark>) -> Result<()> {
        self.store.set_mark(url, label, mark)?;
        let marks = self.store.marks()?;
        let mut items = self.items.write().unwrap();
        let mut next = (**items).clone();
        for it in next.iter_mut().filter(|it| it.url == url) {
            apply_mark(it, marks.get(url));
        }
        *items = Arc::new(next);
        self.changes.bump();
        Ok(())
    }

    pub fn items(&self) -> Arc<Vec<Item>> {
        self.items.read().unwrap().clone()
    }

    async fn sync_once(&self) {
        {
            let mut s = self.status.lock().unwrap();
            s.running = true;
            s.message = "starting".into();
        }
        let before = (format!("{:?}", self.store.checkouts().ok()), self.status.lock().unwrap().last_error.clone());
        let mut err = None;
        for src in &self.sources {
            if let Err(e) = src.sync(&self.status).await {
                err = Some(format!("{}: {e:#}", src.name()));
            }
        }
        if let Err(e) = self.rebuild_items() {
            err.get_or_insert(format!("building items: {e:#}"));
        }
        if let Err(e) = self.refresh_pr_pages().await {
            err.get_or_insert(format!("fetching PR pages: {e:#}"));
        }
        if let Err(e) = self.sweep_checkouts().await {
            err.get_or_insert(format!("cleaning up checkouts: {e:#}"));
        }
        {
            let mut s = self.status.lock().unwrap();
            s.running = false;
            s.message.clear();
            match err {
                Some(e) => {
                    tracing::warn!("sync failed: {e}");
                    s.last_error = Some(e);
                }
                None => {
                    s.last_error = None;
                    s.last_ok = Some(now());
                }
            }
        }
        // Item changes bump on rebuild; also reload pages for sync errors and checkout cleanup.
        let after = (format!("{:?}", self.store.checkouts().ok()), self.status.lock().unwrap().last_error.clone());
        if before != after {
            self.changes.bump();
        }
        if let Err(e) = crate::update::maybe_update(self).await {
            tracing::warn!("auto-update: {e:#}");
        }
    }

    /// Fetches uncached or stale pages of shown PRs, and drops pages of PRs no longer in the inbox.
    async fn refresh_pr_pages(&self) -> Result<()> {
        let items = self.items();
        let compiled = self.compile(&self.current_rules()?).ok();
        let times = self.store.pr_page_times()?;
        let now = now();
        let mut want = Vec::new();
        let mut keep = HashSet::new();
        for it in items.iter() {
            let Some(key) = prpage::item_key(it) else { continue };
            if !keep.insert(key.clone()) {
                continue;
            }
            // Hidden PRs are fetched on click by pr_page instead.
            let shown = compiled.as_ref().is_some_and(|c| c.decide(it, now).show);
            if shown && times.get(&key).is_none_or(|t| prpage::stale(*t, it)) {
                let (Value::Str(repo), Value::Int(n)) = (it.get("repo"), it.get("number")) else { continue };
                want.push((repo.clone(), *n));
            }
        }
        for key in times.keys().filter(|k| !keep.contains(*k)) {
            self.store.delete_pr_page(key)?;
        }
        let total = want.len();
        let mut done = 0;
        let mut errors = Vec::new();
        let mut stream = futures::stream::iter(want)
            .map(|(repo, n)| async move {
                prpage::fetch_and_store(&self.github, &self.store, &repo, n).await.map_err(|e| format!("{repo}#{n}: {e:#}"))
            })
            .buffer_unordered(4);
        while let Some(r) = stream.next().await {
            done += 1;
            if let Err(e) = r {
                errors.push(e);
            }
            set_message(&self.status, format!("fetched PR pages {done}/{total}"));
        }
        if let Some(e) = errors.first() {
            bail!("{} of {total} failed, first: {e}", errors.len());
        }
        Ok(())
    }

    /// The cached page for a PR, re-fetched first if `force` or the inbox knows of newer changes.
    pub async fn pr_page(&self, repo: &str, number: i64, force: bool) -> (Option<PrPage>, Option<String>) {
        let key = prpage::key(repo, number);
        let cached = prpage::load(&self.store, &key);
        let items = self.items();
        let item = items.iter().find(|it| prpage::item_key(it).as_deref() == Some(key.as_str()));
        let fresh = cached.as_ref().is_some_and(|p| item.is_none_or(|it| !prpage::stale((p.updated, p.fetched_at), it)));
        if fresh && !force {
            return (cached, None);
        }
        match prpage::fetch_and_store(&self.github, &self.store, repo, number).await {
            Ok(p) => (Some(p), None),
            Err(e) => (cached, Some(format!("{e:#}"))),
        }
    }

    /// Cleanup isn't urgent, so it checks GitHub at most hourly.
    async fn sweep_checkouts(&self) -> Result<()> {
        const KEY: &str = "checkouts_swept_at";
        if now() - self.store.setting(KEY)?.parse::<i64>().unwrap_or(0) < 3600 {
            return Ok(());
        }
        let prs: Vec<(String, i64)> = self
            .store
            .checkouts()?
            .into_iter()
            .filter(|c| !c.clone.is_empty())
            .map(|c| (c.repo, c.number))
            .collect();
        let states = self.github.pr_states(&prs).await?;
        checkout::sweep(&self.store, &states).await?;
        self.store.set_setting(KEY, &now().to_string())
    }

    /// Clears every source's synced data and starts a fresh sync.
    pub fn reset_sync(&self) -> Result<()> {
        for src in &self.sources {
            src.reset_sync()?;
        }
        self.rebuild_items()?;
        self.kick.notify_one();
        Ok(())
    }

    /// Registers a visible inbox tab, syncing now if the last sync is older than `stale_secs`.
    pub fn viewer(self: &Arc<Self>) -> Viewer {
        let stale = self.store.setting_i64("stale_secs").unwrap_or(120);
        if now() - self.synced_at.load(Relaxed) >= stale && !self.status.lock().unwrap().running {
            self.kick.notify_one();
        }
        self.viewers.send_modify(|n| *n += 1);
        Viewer(self.clone())
    }

    pub fn claude_sessions(&self) -> Arc<Vec<crate::claude::Session>> {
        self.claude.read().unwrap().clone()
    }

    pub fn claude_enabled(&self) -> bool {
        self.store.setting("claude_section").is_ok_and(|v| v.trim() != "false")
    }

    /// Which of the desktop app and Rex to read Claude sessions from. `auto` uses each that's
    /// installed; the third value says a source was named, so its failures are shown.
    fn claude_sources(&self) -> (bool, bool, bool) {
        if !self.claude_enabled() {
            return (false, false, false);
        }
        match self.store.setting("claude_source").unwrap_or_default().trim() {
            "rex" => (false, true, true),
            "desktop" => (true, false, true),
            "both" => (true, true, true),
            _ => (self.claude_dir().is_some_and(|d| d.is_dir()), self.rex_cli().is_some(), false),
        }
    }

    fn claude_dir(&self) -> Option<std::path::PathBuf> {
        let dir = self.store.setting("claude_sessions_dir").unwrap_or_default();
        Some(checkout::expand_home(dir.trim())).filter(|_| !dir.trim().is_empty())
    }

    /// Some source of Claude sessions is on and installed.
    pub fn claude_active(&self) -> bool {
        let (desktop, rex, _) = self.claude_sources();
        desktop || rex
    }

    /// Claude sessions are read from Rex, so reviews can start there.
    pub fn rex_enabled(&self) -> bool {
        self.claude_sources().1
    }

    /// The Rex CLI, for finding and focusing Claude panes; None when Rex isn't installed.
    pub fn rex_cli(&self) -> Option<std::path::PathBuf> {
        crate::rex::cli(&self.store.setting("rex_path").unwrap_or_default())
    }

    /// Merges the desktop app's sessions, read now, with the latest Rex panes, bumping the change
    /// counter if they differ.
    pub fn refresh_claude(&self) {
        let (desktop, rex, _) = self.claude_sources();
        let mut sessions = vec![];
        if desktop && let Some(dir) = self.claude_dir() {
            sessions.extend(crate::claude::scan(&dir));
        }
        let rex_ok = !rex || self.rex.read().unwrap().ok;
        if rex {
            sessions.extend(self.rex.read().unwrap().sessions.iter().cloned());
        }
        sessions.sort_by_key(|s| std::cmp::Reverse(s.finished_at));
        crate::claude::apply_dismissed(&mut sessions, &self.store.claude_dismissed().unwrap_or_default());
        // An empty or failed scan may be transient; keep dismissals until sessions show up.
        if rex_ok && !sessions.is_empty() {
            let open: Vec<&str> = sessions.iter().map(|s| s.id.as_str()).collect();
            if let Err(e) = self.store.prune_claude_dismissed(&open) {
                tracing::warn!("pruning Claude dismissals: {e:#}");
            }
        }
        let awake_changed = self.awake.set(self.no_sleep() && sessions.iter().any(|s| s.working));
        let mut cur = self.claude.write().unwrap();
        if **cur != sessions || awake_changed {
            *cur = Arc::new(sessions);
            self.changes.bump();
        }
    }

    /// Keep the machine awake while sessions work.
    pub fn no_sleep(&self) -> bool {
        crate::awake::SUPPORTED && self.claude_active() && self.store.setting("no_sleep").is_ok_and(|v| v.trim() == "true")
    }

    /// Records what the Rex watcher last saw, or why it failed.
    fn set_rex(&self, state: RexState) {
        let shown_changed = {
            let mut cur = self.rex.write().unwrap();
            let changed = cur.error != state.error;
            if changed && !state.error.is_empty() {
                tracing::warn!("listing Claude sessions in Rex: {}", state.error);
            }
            *cur = state;
            changed
        };
        if shown_changed {
            self.changes.bump();
        }
        self.refresh_claude();
    }

    /// Follows Rex's events while Rex is a Claude source, reconnecting with backoff when Rex isn't
    /// running. `rex_kick` restarts it after a settings change.
    pub async fn rex_loop(self: Arc<Self>) {
        let mut backoff = Duration::from_secs(1);
        loop {
            let (_, rex, named) = self.claude_sources();
            let Some(cli) = self.rex_cli().filter(|_| rex) else {
                self.set_rex(RexState::default());
                tokio::select! {
                    _ = self.rex_kick.notified() => {}
                    _ = tokio::time::sleep(Duration::from_secs(60)) => {}
                }
                continue;
            };
            let started = tokio::time::Instant::now();
            let app = self.clone();
            let publish = move |sessions| app.set_rex(RexState { sessions, ok: true, error: String::new() });
            let err = tokio::select! {
                r = crate::rex::watch(&cli, REX_RESYNC, publish) => r.err().unwrap_or_else(|| anyhow::anyhow!("stopped")),
                _ = self.rex_kick.notified() => continue,
            };
            // With auto, an installed Rex that isn't running is normal.
            let error = if named { format!("{err:#}") } else { String::new() };
            tracing::debug!("Rex watcher: {err:#}");
            self.set_rex(RexState { sessions: vec![], ok: false, error });
            backoff = if started.elapsed() > Duration::from_secs(60) { Duration::from_secs(1) } else { (backoff * 2).min(Duration::from_secs(60)) };
            tokio::select! {
                _ = self.rex_kick.notified() => {}
                _ = tokio::time::sleep(backoff) => {}
            }
        }
    }

    /// Why the Rex watcher last failed, or empty.
    pub fn claude_error(&self) -> String {
        self.rex.read().unwrap().error.clone()
    }

    /// Hides a session until its next turn ends, without waiting for a rescan.
    pub fn mark_claude_seen(&self, id: &str, finished_at: i64) -> Result<()> {
        self.store.dismiss_claude(id, finished_at)?;
        let mut cur = self.claude.write().unwrap();
        let mut sessions = (**cur).clone();
        crate::claude::apply_dismissed(&mut sessions, &[(id.to_string(), finished_at)].into());
        if **cur != sessions {
            *cur = Arc::new(sessions);
            self.changes.bump();
        }
        Ok(())
    }

    /// Re-reads the desktop app's files every few seconds while an inbox tab is visible or
    /// `no_sleep` is on; Rex panes arrive through `rex_loop` instead.
    pub async fn claude_loop(self: Arc<Self>) {
        let mut viewers = self.viewers.subscribe();
        loop {
            self.refresh_claude();
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                _ = viewers.changed() => {}
            }
            // Keeping awake needs to notice the desktop app's turns ending even with no tab open.
            while *viewers.borrow_and_update() == 0 && !self.no_sleep() {
                if viewers.changed().await.is_err() {
                    return;
                }
            }
        }
    }

    pub async fn sync_loop(self: Arc<Self>) {
        let mut viewers = self.viewers.subscribe();
        loop {
            self.sync_once().await;
            self.synced_at.store(now(), Relaxed);
            loop {
                let every = if *viewers.borrow_and_update() > 0 {
                    self.store.setting_i64("poll_secs").unwrap_or(300).max(60)
                } else {
                    IDLE_SECS
                };
                let wait = (self.synced_at.load(Relaxed) + every - now()).max(0) as u64;
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(wait)) => break,
                    _ = self.kick.notified() => break,
                    // A tab appeared or went away: recompute the deadline.
                    _ = viewers.changed() => {}
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(fields: &[(&str, Value)]) -> Item {
        let mut it = Item { id: "1".into(), url: "u".into(), title: "t".into(), label: "l".into(), fields: Default::default() };
        for (k, v) in fields {
            it.set(k, v.clone());
        }
        it
    }

    fn marked(it: &mut Item, m: Option<(Mark, i64)>) -> (bool, bool) {
        apply_mark(it, m.as_ref());
        (it.get("ignored") == &Value::Bool(true), it.get("dismissed") == &Value::Bool(true))
    }

    #[test]
    fn marks() {
        let pr = |others: i64, named: i64| item(&[
            ("last_activity", Value::Time(500)),
            ("last_others_activity", Value::Time(others)),
            ("last_named_me", Value::Time(named)),
        ]);
        assert_eq!(marked(&mut pr(200, 50), None), (false, false));
        // Others acting doesn't lift an ignore; being named does.
        assert_eq!(marked(&mut pr(200, 50), Some((Mark::Ignore, 100))), (true, false));
        assert_eq!(marked(&mut pr(200, 150), Some((Mark::Ignore, 100))), (false, false));
        assert_eq!(marked(&mut pr(50, 50), Some((Mark::Dismiss, 100))), (false, true));
        assert_eq!(marked(&mut pr(200, 50), Some((Mark::Dismiss, 100))), (false, false));
        // No subject details: dismiss falls back to the notification time.
        let mut rel = item(&[("updated", Value::Time(200))]);
        assert_eq!(marked(&mut rel, Some((Mark::Dismiss, 100))), (false, false));
        assert_eq!(marked(&mut rel, Some((Mark::Dismiss, 300))), (false, true));
    }

    #[test]
    fn default_rules_compile() {
        let mut s = rules::Schema::default();
        s.extend(APP_FIELDS);
        s.extend(crate::source::github::FIELDS);
        if let Err(errs) = rules::compile(crate::store::DEFAULT_RULES, &s) {
            panic!("{errs:?}");
        }
    }
}
