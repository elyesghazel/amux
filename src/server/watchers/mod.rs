//! Watchers (#30): a source of events, a filter, an agent action, a gate,
//! limits and a result.
//!
//! What a watcher reads is written by other people, so it is treated as
//! hostile: sources with authors need an allowlist, items wait for approval
//! unless the watcher says otherwise, the prompt shown at approval is exactly
//! the one sent, the agent runs under the same preset, folder, trust and
//! approval rules as any agent (never Auto or Bypass), and nothing is
//! published without a second approval unless the watcher turns that off.

use std::collections::{HashMap, HashSet};
use std::process::{Command as ProcessCommand, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::thread;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::layout::{PaneId, inner};
use crate::proto::{
    ItemMeta, ItemStatus, Request, ResultKind, ServerMsg, WatcherGate, WatcherLimits, WatcherMeta,
    WatcherSource, WatcherSpec, WorktreeMeta, WorktreeSpec,
};

use super::cron::Cron;
use super::state::Server;
use super::{ClientId, ServerEvent, agent, worktree};

mod mcp;
mod prompt;
mod publish;
mod source;
#[cfg(test)]
mod tests;

use source::{Event, Refused};

const MAX_WATCHERS: usize = 50;
/// Items of one watcher waiting for a person or a slot. Events beyond it are
/// left for a later poll.
const MAX_WAITING: usize = 20;
/// Ended items kept per watcher.
const KEEP_ENDED: usize = 100;
const SENT_ITEMS: usize = 30;
/// Event keys remembered per watcher; more than a file watcher can list.
const MAX_SEEN: usize = 12_000;
const MAX_NAME: usize = 80;
const MAX_TEMPLATE: usize = 16 * 1024;
const MAX_SUMMARY: usize = 4000;
const CLIPPED: usize = 200;
/// A webhook body at most.
pub const MAX_HOOK_BODY: usize = 64 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Watcher {
    spec: WatcherSpec,
    /// The webhook secret.
    #[serde(default)]
    secret: Option<String>,
    /// Keys of events already taken (or refused for their author), oldest
    /// first.
    #[serde(default)]
    seen: Vec<String>,
    /// The events there at the first poll were noted; only newer ones count.
    #[serde(default)]
    primed: bool,
    #[serde(default)]
    ignored: u64,
    #[serde(default)]
    last_ignored: Option<String>,
    /// Schedule source: every slot up to here (Unix seconds) was handled.
    #[serde(default)]
    checked: i64,
    #[serde(skip)]
    last_poll: Option<u64>,
    #[serde(skip)]
    next_poll: u64,
    /// The revision a poll is running for.
    #[serde(skip)]
    polling: Option<u64>,
    #[serde(skip)]
    error: Option<String>,
}

impl Watcher {
    fn id(&self) -> u64 {
        self.spec.id.unwrap_or_default()
    }

    fn remember(&mut self, keys: &[String]) {
        let new: HashSet<&String> = keys.iter().collect();
        // Seen again moves to the back, so what is still listed stays.
        self.seen.retain(|k| !new.contains(k));
        self.seen.extend(keys.iter().cloned());
        let extra = self.seen.len().saturating_sub(MAX_SEEN);
        self.seen.drain(..extra);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Item {
    meta: ItemMeta,
    #[serde(default)]
    keys: Vec<String>,
    #[serde(default)]
    worktree: Option<WorktreeMeta>,
    /// Sub-agents its agent started.
    #[serde(default)]
    spawned: u32,
}

#[derive(Default)]
pub struct Watchers {
    pub(super) hooks: Arc<HookAdmission>,
    list: Vec<Watcher>,
    /// Oldest first.
    items: Vec<Item>,
    pub subscribers: HashSet<ClientId>,
    /// Panes to close at the next tick (an item over a limit).
    stop: Vec<PaneId>,
    last_check: u64,
    next_watcher: u64,
    next_item: u64,
}

impl Watchers {
    /// Enabled watchers, and items waiting for a person, keep the daemon up.
    pub fn keeps_daemon(&self) -> bool {
        self.list.iter().any(|w| w.spec.enabled)
            || self
                .items
                .iter()
                .any(|i| matches!(i.meta.status, ItemStatus::Pending | ItemStatus::Review))
    }
}

/// Authenticated webhook requests that may wait for the daemon at once.
const MAX_PENDING_HOOKS: usize = 4;

/// A listener-side copy of enabled webhook credentials. Its permits bound
/// authenticated requests queued for the daemon, including timed-out clients.
#[derive(Default)]
pub(super) struct HookAdmission {
    secrets: RwLock<HashMap<u64, String>>,
    pending: AtomicUsize,
}

impl HookAdmission {
    fn set(&self, id: u64, secret: Option<&str>) {
        let mut secrets = self.secrets.write().unwrap_or_else(|p| p.into_inner());
        if let Some(secret) = secret {
            secrets.insert(id, secret.to_string());
        } else {
            secrets.remove(&id);
        }
    }

    pub(super) fn admit(self: &Arc<Self>, hook: &Hook) -> Result<HookPermit, u16> {
        let secrets = self.secrets.read().unwrap_or_else(|p| p.into_inner());
        if !secrets
            .get(&hook.id)
            .is_some_and(|secret| authentic(hook, secret))
        {
            return Err(401);
        }
        // Dropping the permit gives the slot back, also on refusal.
        let waiting = self.pending.fetch_add(1, Ordering::AcqRel);
        let permit = HookPermit(Arc::clone(self));
        if waiting >= MAX_PENDING_HOOKS {
            return Err(503);
        }
        Ok(permit)
    }
}

pub(super) struct HookPermit(Arc<HookAdmission>);

impl Drop for HookPermit {
    fn drop(&mut self) {
        self.0.pending.fetch_sub(1, Ordering::Release);
    }
}

/// Claude's own flags for a run's limits, so the provider applies them
/// before it spends or starts a sub-agent. What perch counts afterwards
/// stays as the second check. One argument each: `=` ends the tool list.
fn limit_args(limits: &WatcherLimits) -> Vec<String> {
    let mut args = Vec::new();
    if let Some(cents) = limits.max_cost_cents {
        args.push(format!(
            "--max-budget-usd={}.{:02}",
            cents / 100,
            cents % 100
        ));
    }
    if limits.max_subagents == 0 {
        args.push("--disallowedTools=Task,Agent".into());
    }
    args
}

/// A webhook request, still unverified.
pub struct Hook {
    pub id: u64,
    pub authorization: Option<String>,
    pub signature: Option<String>,
    pub body: Vec<u8>,
}

/// A step a worker thread finished.
pub enum Job {
    Polled {
        watcher: u64,
        rev: u64,
        result: Result<Vec<Event>, String>,
    },
    Worktree {
        item: u64,
        result: Box<Result<worktree::Created, String>>,
    },
    Inspected {
        item: u64,
        result: Result<String, String>,
    },
    Published {
        item: u64,
        result: Result<Option<String>, String>,
    },
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn random_hex(len: usize) -> Result<String, String> {
    let mut bytes = vec![0u8; len];
    getrandom::fill(&mut bytes).map_err(|e| format!("no randomness: {e}"))?;
    Ok(hex(&bytes))
}

fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    let mut block = [0u8; 64];
    if key.len() > 64 {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let pad = |x: u8| block.map(|b| b ^ x);
    let first = Sha256::new()
        .chain_update(pad(0x36))
        .chain_update(message)
        .finalize();
    Sha256::new()
        .chain_update(pad(0x5c))
        .chain_update(first)
        .finalize()
        .into()
}

fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && bool::from(a.as_bytes().ct_eq(b.as_bytes()))
}

fn authentic(hook: &Hook, secret: &str) -> bool {
    let bearer = hook
        .authorization
        .as_deref()
        .and_then(|a| a.strip_prefix("Bearer "))
        .is_some_and(|token| same(token, secret));
    let signed = hook.signature.as_deref().is_some_and(|given| {
        let want = format!(
            "sha256={}",
            hex(&hmac_sha256(secret.as_bytes(), &hook.body))
        );
        same(given, &want)
    });
    bearer || signed
}

fn clip_chars(text: &mut String, max: usize) -> bool {
    match text.char_indices().nth(max) {
        Some((cut, _)) => {
            text.truncate(cut);
            true
        }
        None => false,
    }
}

impl Server {
    pub(super) fn load_watchers(&mut self) {
        let Some(store) = self.store.as_mut() else {
            return;
        };
        self.watchers.list = store
            .watchers()
            .iter()
            .filter_map(|b| serde_json::from_str(b).ok())
            .collect();
        self.watchers.items = store
            .watch_items()
            .iter()
            .filter_map(|b| serde_json::from_str(b).ok())
            .collect();
        for watcher in &self.watchers.list {
            self.watchers.hooks.set(
                watcher.id(),
                watcher.secret.as_deref().filter(|_| watcher.spec.enabled),
            );
        }
        self.watchers.next_watcher = store.counter("next_watcher_id");
        self.watchers.next_item = store.counter("next_watch_item_id");
        let cut: Vec<(u64, &str)> = self
            .watchers
            .items
            .iter()
            .filter(|i| i.meta.status.holds_slot())
            .map(|i| {
                let why = match i.meta.status {
                    ItemStatus::Publishing => {
                        "perch restarted while publishing; check what arrived"
                    }
                    _ => "perch restarted during the run",
                };
                (i.meta.id, why)
            })
            .collect();
        for (id, why) in cut {
            self.item_end(id, ItemStatus::Failed, Some(why.into()));
        }
    }

    fn save_watcher(&mut self, id: u64) {
        let Some(w) = self.watchers.list.iter().find(|w| w.id() == id) else {
            return;
        };
        self.watchers
            .hooks
            .set(id, w.secret.as_deref().filter(|_| w.spec.enabled));
        if let (Some(store), Ok(body)) = (self.store.as_mut(), serde_json::to_string(w)) {
            store.save_watcher(id, &body);
        }
    }

    fn watcher(&self, id: u64) -> Option<&Watcher> {
        self.watchers.list.iter().find(|w| w.id() == id)
    }

    fn watcher_mut(&mut self, id: u64) -> Option<&mut Watcher> {
        self.watchers.list.iter_mut().find(|w| w.id() == id)
    }

    fn item(&self, id: u64) -> Option<&Item> {
        self.watchers.items.iter().find(|i| i.meta.id == id)
    }

    /// Change item `id`, store it and tell subscribers.
    fn item_edit(&mut self, id: u64, edit: impl FnOnce(&mut Item)) {
        let Some(item) = self.watchers.items.iter_mut().find(|i| i.meta.id == id) else {
            return;
        };
        edit(item);
        let mut stored = item.clone();
        stored.meta.pane = None;
        if let (Some(store), Ok(body)) = (self.store.as_mut(), serde_json::to_string(&stored)) {
            store.save_watch_item(id, stored.meta.watcher, &body);
        }
        self.publish_watchers();
    }

    fn item_end(&mut self, id: u64, status: ItemStatus, reason: Option<String>) {
        let now = self.wall_ms();
        let Some(watcher) = self.item(id).map(|i| i.meta.watcher) else {
            return;
        };
        let ran = self.item(id).is_some_and(|i| i.meta.status.holds_slot());
        self.item_edit(id, |i| {
            i.meta.status = status;
            i.meta.ended_ms = Some(now);
            if reason.is_some() {
                i.meta.reason = reason;
            }
        });
        // What the run itself changed in a watched folder doesn't start the
        // next one.
        if ran
            && let Some(w) = self.watcher_mut(watcher)
            && matches!(w.spec.source, WatcherSource::Files { .. })
        {
            w.primed = false;
            w.next_poll = 0;
            self.save_watcher(watcher);
        }
        self.prune_items(watcher);
    }

    fn prune_items(&mut self, watcher: u64) {
        let ended: Vec<u64> = self
            .watchers
            .items
            .iter()
            .filter(|i| i.meta.watcher == watcher && i.meta.status.ended())
            .map(|i| i.meta.id)
            .collect();
        for &id in &ended[..ended.len().saturating_sub(KEEP_ENDED)] {
            self.watchers.items.retain(|i| i.meta.id != id);
            if let Some(store) = self.store.as_mut() {
                store.delete_watch_item(id);
            }
        }
    }

    fn watcher_metas(&self) -> Vec<WatcherMeta> {
        self.watchers
            .list
            .iter()
            .map(|w| {
                let mut spec = w.spec.clone();
                let prompt_clipped = clip_chars(&mut spec.action.prompt, CLIPPED);
                let waiting = |s| matches!(s, ItemStatus::Pending | ItemStatus::Review);
                let mine = || {
                    self.watchers
                        .items
                        .iter()
                        .rev()
                        .filter(|i| i.meta.watcher == w.id())
                };
                // Everything waiting for a person, then the newest others.
                let items = mine()
                    .filter(|i| waiting(i.meta.status))
                    .chain(mine().filter(|i| !waiting(i.meta.status)).take(SENT_ITEMS))
                    .map(|i| {
                        let mut meta = i.meta.clone();
                        meta.prompt.clear();
                        meta.summary = None;
                        meta.pane = meta.agent.as_deref().and_then(|a| self.pane_of(a));
                        meta
                    })
                    .collect();
                WatcherMeta {
                    spec,
                    last_poll: w.last_poll,
                    error: w.error.clone(),
                    ignored: w.ignored,
                    last_ignored: w.last_ignored.clone(),
                    prompt_clipped,
                    items,
                }
            })
            .collect()
    }

    fn publish_watchers(&mut self) {
        if self.watchers.subscribers.is_empty() {
            return;
        }
        let watchers = self.watcher_metas();
        let clients: Vec<ClientId> = self.watchers.subscribers.iter().copied().collect();
        for client in clients {
            if self.has_client(client) {
                let watchers = watchers.clone();
                self.send_to(client, ServerMsg::Watchers { watchers });
            } else {
                self.watchers.subscribers.remove(&client);
            }
        }
    }

    pub fn watcher_subscribe(&mut self, client: ClientId) {
        if self.client_in_pane(client) {
            return;
        }
        self.watchers.subscribers.insert(client);
        let watchers = self.watcher_metas();
        self.send_to(client, ServerMsg::Watchers { watchers });
    }

    /// Answer a watcher request. The caller checked the scope and, for
    /// changes, that it comes from outside every pane.
    pub(super) fn watcher_request(&mut self, req: Request) -> Value {
        let result = match req {
            Request::WatcherGet { id } => self
                .watcher(id)
                .map(|w| json!({"watcher": w.spec}))
                .ok_or_else(|| format!("no watcher {id}")),
            Request::WatcherItemGet { item } => self
                .item(item)
                .map(|i| json!({"item": i.meta}))
                .ok_or_else(|| format!("no watcher item {item}")),
            Request::WatcherSave {
                watcher,
                new_secret,
            } => self.watcher_save(*watcher, new_secret),
            Request::WatcherEnable { id, enabled, rev } => {
                self.watcher_enable(id, enabled, rev).map(|()| json!({}))
            }
            Request::WatcherDelete { id, rev } => self.watcher_delete(id, rev).map(|()| json!({})),
            Request::WatcherPoll { id } => self.watcher_poll(id).map(|()| json!({})),
            Request::WatcherDecide {
                item,
                status,
                approve,
            } => self
                .watcher_decide(item, status, approve)
                .map(|()| json!({})),
            Request::WatcherDraft { text, cwd } => {
                if text.trim().is_empty() || text.len() > MAX_TEMPLATE / 2 {
                    Err("describe the watcher in a few sentences".to_string())
                } else {
                    let preset = self
                        .cfg
                        .presets
                        .iter()
                        .find(|p| self.schedule_preset(&p.name).is_ok())
                        .map_or_else(|| "claude-agent".to_string(), |p| p.name.clone());
                    let (spec, missing) = prompt::draft(&text, &preset, cwd);
                    Ok(json!({ "watcher": spec, "missing": missing }))
                }
            }
            _ => Err("not a watcher request".into()),
        };
        match result {
            Ok(mut v) => {
                v["ok"] = true.into();
                v
            }
            Err(error) => json!({ "ok": false, "error": error }),
        }
    }

    fn watcher_rev(&self, id: u64, rev: Option<u64>) -> Result<(), String> {
        let w = self.watcher(id).ok_or_else(|| format!("no watcher {id}"))?;
        match rev {
            Some(rev) if rev != w.spec.rev => Err(format!(
                "watcher {id} changed since it was loaded (revision {rev}, now {}); reload and \
                 try again",
                w.spec.rev
            )),
            _ => Ok(()),
        }
    }

    /// Check and tidy a spec before it is stored.
    fn check_watcher(&self, spec: &mut WatcherSpec) -> Result<(), String> {
        spec.name = spec.name.trim().to_string();
        if spec.name.is_empty()
            || spec.name.chars().count() > MAX_NAME
            || spec.name.chars().any(char::is_control)
        {
            return Err(format!(
                "a watcher needs a name of 1 to {MAX_NAME} characters"
            ));
        }
        match &mut spec.source {
            WatcherSource::GithubIssues { repo }
            | WatcherSource::GithubReviewComments { repo }
            | WatcherSource::GithubCi { repo } => {
                if !source::valid_repo(repo) {
                    return Err(format!("'{repo}' is not a repository (owner/name)"));
                }
            }
            WatcherSource::Mail { dir } | WatcherSource::Files { dir, .. } => {
                Self::check_folder(dir)?;
                *dir =
                    std::fs::canonicalize(&*dir).map_err(|e| format!("{}: {e}", dir.display()))?;
            }
            WatcherSource::Schedule { cron } => {
                *cron = cron.trim().to_string();
                let now = (self.wall_ms() / 1000) as i64;
                if Cron::parse(cron)?.next_after(now, self.zone).is_none() {
                    return Err(format!("'{cron}' never runs"));
                }
            }
            WatcherSource::Webhook | WatcherSource::Mcp => {}
        }
        let filter = &mut spec.filter;
        for author in filter.authors.iter_mut() {
            *author = author.trim().trim_start_matches('@').to_string();
        }
        filter.authors.retain(|a| !a.is_empty());
        for label in filter.labels.iter_mut() {
            *label = label.trim().to_string();
        }
        filter.labels.retain(|l| !l.is_empty());
        filter.contains = filter.contains.take().filter(|c| !c.trim().is_empty());
        if filter.authors.len() > 50
            || filter.labels.len() > 10
            || filter
                .authors
                .iter()
                .chain(&filter.labels)
                .chain(&filter.contains)
                .any(|s| s.len() > 200 || s.chars().any(char::is_control))
            || filter.labels.iter().any(|l| l.contains(','))
        {
            return Err("the filter has too many or malformed entries".into());
        }
        if source::has_authors(&spec.source) && filter.authors.is_empty() {
            return Err(
                "list who may trigger this watcher: events from anyone else are ignored".into(),
            );
        }
        if spec.gate == WatcherGate::Auto && source::requires_approval(&spec.source) {
            return Err(
                "this source always asks first because the author of the text cannot be verified"
                    .into(),
            );
        }
        let provider = self.schedule_preset(&spec.action.preset)?;
        if spec.action.prompt.trim().is_empty() || spec.action.prompt.len() > MAX_TEMPLATE {
            return Err(format!(
                "a watcher needs a prompt of at most {MAX_TEMPLATE} bytes"
            ));
        }
        Self::check_folder(&spec.action.cwd)?;
        spec.action.cwd = std::fs::canonicalize(&spec.action.cwd)
            .map_err(|e| format!("{}: {e}", spec.action.cwd.display()))?;
        let limits = &spec.limits;
        if !(1..=5).contains(&limits.max_concurrent)
            || !(1..=1440).contains(&limits.max_minutes)
            || limits.max_subagents > 50
            || limits.max_cost_cents == Some(0)
        {
            return Err(
                "limits: 1-5 at once, 1-1440 minutes, up to 50 sub-agents, a cost above 0".into(),
            );
        }
        if limits.max_cost_cents.is_some() && provider != "claude" {
            return Err(format!(
                "{provider} reports no cost, so a cost limit can't be kept"
            ));
        }
        match spec.result.kind {
            ResultKind::Comment
                if !matches!(
                    spec.source,
                    WatcherSource::GithubIssues { .. } | WatcherSource::GithubReviewComments { .. }
                ) =>
            {
                Err("a comment needs GitHub issues or review comments as the source".into())
            }
            ResultKind::Pr if source::repo(&spec.source).is_none() || !spec.action.worktree => {
                Err("a pull request needs a GitHub source and a worktree per item".into())
            }
            _ => Ok(()),
        }
    }

    fn watcher_save(&mut self, mut spec: WatcherSpec, new_secret: bool) -> Result<Value, String> {
        self.check_watcher(&mut spec)?;
        let now = (self.wall_ms() / 1000) as i64;
        let webhook = spec.source == WatcherSource::Webhook;
        let fresh = random_hex(32)?;
        let mut secret = None;
        let id = match spec.id {
            Some(id) => {
                self.watcher_rev(id, Some(spec.rev))?;
                // What waits was made under the old rules.
                self.drop_waiting(id, "the watcher changed");
                let w = self.watcher_mut(id).ok_or("no such watcher")?;
                spec.rev = w.spec.rev + 1;
                if w.spec.source != spec.source {
                    w.seen.clear();
                    w.primed = false;
                    w.checked = now;
                } else if spec.enabled && !w.spec.enabled {
                    w.primed = false;
                    w.checked = now;
                }
                if !webhook {
                    w.secret = None;
                } else if w.secret.is_none() || new_secret {
                    w.secret = Some(fresh.clone());
                    secret = Some(fresh);
                }
                w.spec = spec;
                w.next_poll = 0;
                w.error = None;
                id
            }
            None => {
                if self.watchers.list.len() >= MAX_WATCHERS {
                    return Err(format!("at most {MAX_WATCHERS} watchers"));
                }
                let floor = self
                    .watchers
                    .list
                    .iter()
                    .map(Watcher::id)
                    .max()
                    .unwrap_or(0)
                    + 1;
                let id = self.watchers.next_watcher.max(floor);
                self.watchers.next_watcher = id + 1;
                if let Some(store) = self.store.as_mut() {
                    store.set_counter("next_watcher_id", id + 1);
                }
                spec.id = Some(id);
                spec.rev = 1;
                secret = webhook.then_some(fresh);
                self.watchers.list.push(Watcher {
                    spec,
                    secret: secret.clone(),
                    seen: Vec::new(),
                    primed: false,
                    ignored: 0,
                    last_ignored: None,
                    checked: now,
                    last_poll: None,
                    next_poll: 0,
                    polling: None,
                    error: None,
                });
                id
            }
        };
        self.save_watcher(id);
        self.publish_watchers();
        let mut reply = json!({ "watcher": self.watcher(id).map(|w| &w.spec) });
        if webhook {
            reply["hook"] = format!("/hook/{id}").into();
        }
        if let Some(secret) = secret {
            reply["secret"] = secret.into();
        }
        Ok(reply)
    }

    /// Items not started, and results not published, don't outlive a change.
    /// Their events may count again.
    fn drop_waiting(&mut self, watcher: u64, why: &str) {
        let waiting: Vec<(u64, ItemStatus, Vec<String>)> = self
            .watchers
            .items
            .iter()
            .filter(|i| i.meta.watcher == watcher)
            .filter(|i| {
                matches!(
                    i.meta.status,
                    ItemStatus::Pending
                        | ItemStatus::Queued
                        | ItemStatus::Finishing
                        | ItemStatus::Review
                )
            })
            .map(|i| (i.meta.id, i.meta.status, i.keys.clone()))
            .collect();
        for (id, status, keys) in waiting {
            if matches!(status, ItemStatus::Pending | ItemStatus::Queued)
                && let Some(w) = self.watcher_mut(watcher)
            {
                w.seen.retain(|k| !keys.contains(k));
            }
            self.item_end(id, ItemStatus::Rejected, Some(why.into()));
        }
    }

    fn watcher_enable(&mut self, id: u64, enabled: bool, rev: u64) -> Result<(), String> {
        self.watcher_rev(id, Some(rev))?;
        let now = (self.wall_ms() / 1000) as i64;
        let w = self.watcher_mut(id).ok_or("no such watcher")?;
        if w.spec.enabled == enabled {
            return Ok(());
        }
        w.spec.enabled = enabled;
        w.spec.rev += 1;
        if enabled {
            // Only what happens from now on.
            w.primed = false;
            w.checked = now;
            w.next_poll = 0;
        }
        let new = w.spec.rev;
        self.save_watcher(id);
        // The rules didn't change: its items stay valid.
        let items: Vec<u64> = self
            .watchers
            .items
            .iter()
            .filter(|i| i.meta.watcher == id && i.meta.rev == rev)
            .map(|i| i.meta.id)
            .collect();
        for item in items {
            self.item_edit(item, |i| i.meta.rev = new);
        }
        self.publish_watchers();
        Ok(())
    }

    /// Delete a watcher and its history. A run still going keeps its pane.
    fn watcher_delete(&mut self, id: u64, rev: Option<u64>) -> Result<(), String> {
        self.watcher_rev(id, rev)?;
        self.watchers.hooks.set(id, None);
        self.watchers.list.retain(|w| w.id() != id);
        self.watchers.items.retain(|i| i.meta.watcher != id);
        if let Some(store) = self.store.as_mut() {
            store.delete_watcher(id);
        }
        self.publish_watchers();
        Ok(())
    }

    fn watcher_poll(&mut self, id: u64) -> Result<(), String> {
        let w = self
            .watcher_mut(id)
            .ok_or_else(|| format!("no watcher {id}"))?;
        if !w.spec.enabled {
            return Err("the watcher is off".into());
        }
        if matches!(
            w.spec.source,
            WatcherSource::Webhook | WatcherSource::Schedule { .. } | WatcherSource::Mcp
        ) {
            return Err("this source is not polled".into());
        }
        w.next_poll = 0;
        self.watchers.last_check = 0;
        Ok(())
    }

    fn watcher_decide(&mut self, id: u64, shown: ItemStatus, approve: bool) -> Result<(), String> {
        let item = self.item(id).ok_or_else(|| format!("no item {id}"))?;
        let (status, watcher, rev) = (item.meta.status, item.meta.watcher, item.meta.rev);
        if status != shown || !matches!(status, ItemStatus::Pending | ItemStatus::Review) {
            return Err(format!("item {id} is no longer waiting for that answer"));
        }
        if approve {
            let w = self.watcher(watcher).ok_or("its watcher is gone")?;
            if w.spec.rev != rev {
                return Err("the watcher changed since this item was made".into());
            }
        }
        match (status, approve) {
            (ItemStatus::Pending, true) => {
                self.item_edit(id, |i| i.meta.status = ItemStatus::Queued);
                self.watchers.last_check = 0;
            }
            (ItemStatus::Pending, false) => self.item_end(id, ItemStatus::Rejected, None),
            (_, true) => self.item_publish(id),
            (_, false) => self.item_end(
                id,
                ItemStatus::Done,
                Some("the result was not published".into()),
            ),
        }
        Ok(())
    }

    fn watcher_job(&self, work: impl FnOnce() -> Job + Send + 'static) {
        let events = self.events.clone();
        thread::spawn(move || {
            let _ = events.send(ServerEvent::Watcher(Box::new(work())));
        });
    }

    /// Poll what is due, start what is queued and end what ran over. Called
    /// every tick; does most of its work once per second.
    pub(super) fn watchers_due(&mut self) {
        for pane in std::mem::take(&mut self.watchers.stop) {
            if self.panes.contains_key(&pane) {
                self.close_pane(pane);
            }
        }
        let now = self.wall_ms();
        if now / 1000 == self.watchers.last_check {
            return;
        }
        self.watchers.last_check = now / 1000;
        self.items_sweep();
        let ids: Vec<u64> = self
            .watchers
            .list
            .iter()
            .filter(|w| w.spec.enabled)
            .map(Watcher::id)
            .collect();
        for id in ids {
            self.watcher_check(id, now);
        }
        self.items_start();
    }

    fn watcher_check(&mut self, id: u64, now: u64) {
        let running = self
            .watchers
            .items
            .iter()
            .any(|i| i.meta.watcher == id && i.meta.status.holds_slot());
        let zone = self.zone;
        let gh = self.cfg.watchers.gh.clone();
        let Some(w) = self.watcher_mut(id) else {
            return;
        };
        match &w.spec.source {
            WatcherSource::Webhook | WatcherSource::Mcp => {}
            WatcherSource::Schedule { cron } => {
                let secs = (now / 1000) as i64;
                // The clock went back: start from now.
                if w.checked > secs + 120 {
                    w.checked = secs;
                    self.save_watcher(id);
                    return;
                }
                let slot = Cron::parse(cron)
                    .ok()
                    .and_then(|c| c.next_after(w.checked, zone))
                    .filter(|&t| t <= secs);
                // Missed slots become one item.
                if let Some(slot) = slot {
                    w.checked = secs;
                    let event = Event {
                        keys: vec![format!("slot:{slot}")],
                        title: "Scheduled".into(),
                        ..Event::default()
                    };
                    self.take_event(id, event);
                    self.save_watcher(id);
                }
            }
            source => {
                // While a run works in a watched folder, its changes would
                // trigger the next.
                let busy = running && matches!(source, WatcherSource::Files { .. });
                if busy || w.polling == Some(w.spec.rev) || now < w.next_poll {
                    return;
                }
                let (rev, source, filter) =
                    (w.spec.rev, w.spec.source.clone(), w.spec.filter.clone());
                w.polling = Some(rev);
                w.next_poll = now + source::interval(&source, w.spec.interval_secs) * 1000;
                self.watcher_job(move || Job::Polled {
                    watcher: id,
                    rev,
                    result: source::fetch(&source, &filter, &gh),
                });
            }
        }
    }

    fn polled(&mut self, id: u64, rev: u64, result: Result<Vec<Event>, String>) {
        let now = self.wall_ms();
        let running = self
            .watchers
            .items
            .iter()
            .any(|i| i.meta.watcher == id && i.meta.status.holds_slot());
        let Some(w) = self.watcher_mut(id) else {
            return;
        };
        if w.polling == Some(rev) {
            w.polling = None;
        }
        // Read under rules that no longer hold.
        if w.spec.rev != rev || !w.spec.enabled {
            return;
        }
        w.last_poll = Some(now);
        let events = match result {
            Ok(events) => events,
            Err(error) => {
                w.error = Some(error);
                self.publish_watchers();
                return;
            }
        };
        w.error = None;
        let files = matches!(w.spec.source, WatcherSource::Files { .. });
        if files && running {
            return;
        }
        let seen: HashSet<&String> = w.seen.iter().collect();
        let (old, new): (Vec<Event>, Vec<Event>) = events
            .into_iter()
            .partition(|e| e.keys.iter().all(|k| seen.contains(k)));
        let old: Vec<String> = old.into_iter().flat_map(|e| e.keys).collect();
        let before = w.seen.len();
        if !w.primed {
            let new: Vec<String> = new.into_iter().flat_map(|e| e.keys).collect();
            w.remember(&old);
            w.remember(&new);
            w.primed = true;
            self.save_watcher(id);
        } else if !new.is_empty() {
            // What is still listed is the last to be forgotten.
            w.remember(&old);
            match files {
                true => {
                    if let Some(event) = source::batch(new) {
                        self.take_event(id, event);
                    }
                }
                false => {
                    for event in new {
                        self.take_event(id, event);
                    }
                }
            }
            if self.watcher(id).is_some_and(|w| w.seen.len() != before) {
                self.save_watcher(id);
            }
        }
        self.publish_watchers();
        self.items_start();
    }

    /// Filter a new event and make its item. False when it must wait because
    /// too much already does.
    fn take_event(&mut self, id: u64, event: Event) -> bool {
        let Some(w) = self.watcher(id) else {
            return true;
        };
        match source::accept(&w.spec.filter, &w.spec.source, &event) {
            Err(Refused::Filtered) => return true,
            Err(Refused::Author(why)) => {
                let w = self.watcher_mut(id).unwrap();
                w.remember(&event.keys);
                w.ignored += 1;
                w.last_ignored = Some(why);
                self.save_watcher(id);
                self.publish_watchers();
                return true;
            }
            Ok(()) => {}
        }
        let waiting = self
            .watchers
            .items
            .iter()
            .filter(|i| i.meta.watcher == id && !i.meta.status.ended())
            .count();
        if waiting >= MAX_WAITING {
            return false;
        }
        let w = self.watcher(id).unwrap();
        let (name, rev) = (w.spec.name.clone(), w.spec.rev);
        let gate = if source::requires_approval(&w.spec.source) {
            WatcherGate::Ask
        } else {
            w.spec.gate
        };
        let floor = self
            .watchers
            .items
            .iter()
            .map(|i| i.meta.id)
            .max()
            .unwrap_or(0)
            + 1;
        let item = self.watchers.next_item.max(floor);
        let nonce = random_hex(8).unwrap_or_else(|_| format!("{:016x}", self.wall_ms()));
        let text = prompt::render(&w.spec.action.prompt, &event, &nonce, w.spec.result.kind);
        let too_long = text.len() > agent::MAX_PROMPT;
        self.watchers.next_item = item + 1;
        if let Some(store) = self.store.as_mut() {
            store.set_counter("next_watch_item_id", item + 1);
        }
        let status = match gate {
            WatcherGate::Ask => ItemStatus::Pending,
            WatcherGate::Auto => ItemStatus::Queued,
        };
        let meta = ItemMeta {
            id: item,
            watcher: id,
            rev,
            status,
            title: agent::clip(&agent::visible(&event.title), 200),
            author: (!event.authors.is_empty()).then(|| event.authors.join(", ")),
            url: event.url.clone(),
            number: event.number,
            prompt: if too_long { String::new() } else { text },
            prompt_clipped: false,
            created_ms: self.wall_ms(),
            started_ms: None,
            ended_ms: None,
            reason: None,
            agent: None,
            pane: None,
            branch: None,
            summary: None,
            commit: None,
            result_url: None,
        };
        let title = meta.title.clone();
        self.watchers.items.push(Item {
            meta,
            keys: event.keys.clone(),
            worktree: None,
            spawned: 0,
        });
        self.watcher_mut(id).unwrap().remember(&event.keys);
        self.save_watcher(id);
        self.item_edit(item, |_| {});
        if too_long {
            self.item_end(
                item,
                ItemStatus::Failed,
                Some("the prompt is too long".into()),
            );
        } else if status == ItemStatus::Pending {
            self.watch_notify(&name, &format!("waits for approval: {title}"));
        }
        true
    }

    /// Start queued items while their watcher and the daemon have room.
    fn items_start(&mut self) {
        loop {
            let mut busy: HashMap<u64, u32> = HashMap::new();
            for i in self
                .watchers
                .items
                .iter()
                .filter(|i| i.meta.status.holds_slot())
            {
                *busy.entry(i.meta.watcher).or_default() += 1;
            }
            if busy.values().sum::<u32>() as usize >= self.cfg.watchers.max_concurrent {
                return;
            }
            let next = self.watchers.items.iter().find(|i| {
                i.meta.status == ItemStatus::Queued
                    && self.watcher(i.meta.watcher).is_some_and(|w| {
                        w.spec.enabled
                            && w.spec.rev == i.meta.rev
                            && busy.get(&i.meta.watcher).copied().unwrap_or(0)
                                < w.spec.limits.max_concurrent
                    })
            });
            let Some(id) = next.map(|i| i.meta.id) else {
                return;
            };
            self.item_start(id);
        }
    }

    fn item_start(&mut self, id: u64) {
        let Some(item) = self.item(id) else { return };
        let Some(w) = self.watcher(item.meta.watcher) else {
            return;
        };
        let (action, name) = (w.spec.action.clone(), w.spec.name.clone());
        let now = self.wall_ms();
        let real = Self::check_folder(&action.cwd).and_then(|()| {
            std::fs::canonicalize(&action.cwd).map_err(|e| format!("{}: {e}", action.cwd.display()))
        });
        match real {
            Err(e) => return self.item_end(id, ItemStatus::Failed, Some(e)),
            Ok(real) if real != action.cwd => {
                let e = format!(
                    "{} now resolves to {}; save the watcher again to run there",
                    action.cwd.display(),
                    real.display()
                );
                return self.item_end(id, ItemStatus::Failed, Some(e));
            }
            Ok(_) => {}
        }
        if !action.worktree {
            self.item_edit(id, |i| {
                i.meta.status = ItemStatus::Starting;
                i.meta.started_ms = Some(now);
            });
            return self.item_agent(id);
        }
        let branch = prompt::branch(&name, id);
        // A restart must not make the same branch name again.
        let branch = format!("{branch}-{}", random_hex(3).unwrap_or_else(|_| "x".into()));
        self.item_edit(id, |i| {
            i.meta.status = ItemStatus::Starting;
            i.meta.started_ms = Some(now);
            i.meta.branch = Some(branch.clone());
        });
        self.trust.reload();
        let trust = self.trust.clone();
        let configured = self.cfg.worktrees.dir.clone();
        let spec = WorktreeSpec {
            branch,
            base: None,
            path: None,
        };
        self.watcher_job(move || Job::Worktree {
            item: id,
            result: Box::new(worktree::create(
                &action.cwd,
                &spec,
                configured.as_deref(),
                &trust,
            )),
        });
    }

    fn item_worktree(&mut self, id: u64, result: Result<worktree::Created, String>) {
        let created = match result {
            Ok(created) => created,
            Err(e) => return self.item_end(id, ItemStatus::Failed, Some(e)),
        };
        // Deleted meanwhile: the worktree stays for its owner to remove.
        if self
            .item(id)
            .is_none_or(|i| i.meta.status != ItemStatus::Starting)
        {
            return;
        }
        if created.inherit
            && let Err(e) = self
                .trust
                .trust_worktree(&created.meta.path, &created.meta.repo)
        {
            return self.item_end(id, ItemStatus::Failed, Some(e));
        }
        self.item_edit(id, |i| i.worktree = Some(created.meta));
        self.item_agent(id);
    }

    /// Open the agent pane of a starting item.
    fn item_agent(&mut self, id: u64) {
        match self.item_launch(id) {
            Ok((pane, agent)) => self.item_edit(id, |i| {
                i.meta.status = ItemStatus::Running;
                i.meta.agent = Some(agent);
                i.meta.pane = Some(pane);
            }),
            Err(e) => self.item_end(id, ItemStatus::Failed, Some(agent::clip(&e, 300))),
        }
    }

    fn item_launch(&mut self, id: u64) -> Result<(PaneId, String), String> {
        let item = self.item(id).ok_or("no such item")?;
        let (prompt, worktree) = (item.meta.prompt.clone(), item.worktree.clone());
        let w = self
            .watcher(item.meta.watcher)
            .ok_or("its watcher is gone")?;
        if w.spec.rev != item.meta.rev {
            return Err("the watcher changed while the item was starting".into());
        }
        let (action, name) = (w.spec.action.clone(), w.spec.name.clone());
        let run_args = limit_args(&w.spec.limits);
        let provider = self.schedule_preset(&action.preset)?;
        let cwd = worktree
            .as_ref()
            .map_or(action.cwd.clone(), |w| w.path.clone());
        let (label, agent) =
            self.resolve_agent(Some(provider), Some(action.preset), Some(cwd), None)?;
        let area = self.nominal(0);
        let r = inner(area);
        let pane = self.spawn_limited(
            &label,
            agent,
            r.height.max(10),
            r.width.max(20),
            None,
            Some(&prompt),
            Some(run_args),
        )?;
        let wi = self.add_workspace(pane, Some(format!("{name} #{id}")), area);
        self.workspaces[wi].worktree = worktree;
        self.spawned(pane, wi, false, false);
        let agent = self.panes[&pane].agent.as_deref().unwrap().id.clone();
        Ok((pane, agent))
    }

    /// Fail an item and stop its agent.
    fn item_stop(&mut self, id: u64, pane: Option<PaneId>, why: String) {
        if let Some(pane) = pane {
            if let Ok(agent) = self.agent_mut(pane) {
                agent.kill();
            }
            self.watchers.stop.push(pane);
        }
        self.item_end(id, ItemStatus::Failed, Some(why));
    }

    /// Items whose pane closed, whose agent stopped, or that ran too long.
    fn items_sweep(&mut self) {
        let now = self.wall_ms();
        let running: Vec<(u64, Option<PaneId>, u64, u32)> = self
            .watchers
            .items
            .iter()
            .filter(|i| matches!(i.meta.status, ItemStatus::Running | ItemStatus::NeedsYou))
            .map(|i| {
                let pane = i.meta.agent.as_deref().and_then(|a| self.pane_of(a));
                let max = self
                    .watcher(i.meta.watcher)
                    .map_or(60, |w| w.spec.limits.max_minutes);
                (i.meta.id, pane, i.meta.started_ms.unwrap_or(now), max)
            })
            .collect();
        for (id, pane, started, max) in running {
            let state = pane
                .and_then(|p| self.panes[&p].agent.as_deref())
                .map(|a| a.running() || a.busy || a.limit.is_some());
            match state {
                None => self.item_end(id, ItemStatus::Failed, Some("the pane was closed".into())),
                Some(false) => {
                    self.item_end(id, ItemStatus::Failed, Some("the agent stopped".into()))
                }
                Some(true) if now.saturating_sub(started) >= u64::from(max) * 60_000 => {
                    self.item_stop(id, pane, format!("ran longer than {max} minutes"))
                }
                Some(true) => {}
            }
        }
    }

    /// Whether agent `id` runs (or ran) a watcher item.
    pub(super) fn watcher_agent(&self, id: &str) -> bool {
        self.watchers
            .items
            .iter()
            .any(|i| i.meta.agent.as_deref() == Some(id))
    }

    /// Follow an item's agent.
    pub(super) fn watch_observe(&mut self, pane: PaneId, events: &[Value]) {
        let Some(agent) = self.panes.get(&pane).and_then(|p| p.agent.as_deref()) else {
            return;
        };
        let Some(item) = self.watchers.items.iter().find(|i| {
            i.meta.agent.as_deref() == Some(agent.id.as_str())
                && matches!(i.meta.status, ItemStatus::Running | ItemStatus::NeedsYou)
        }) else {
            return;
        };
        let (id, status, spawned) = (item.meta.id, item.meta.status, item.spawned);
        let limits = self
            .watcher(item.meta.watcher)
            .map(|w| w.spec.limits.clone())
            .unwrap_or_default();
        let more = events
            .iter()
            .filter(|e| e["kind"] == "tool_use" && (e["name"] == "Task" || e["name"] == "Agent"))
            .count() as u32;
        let pending = !agent.pending.is_empty();
        let cost = agent.meters.cost.as_ref().map(|c| c.micro_usd);
        if more > 0 {
            self.item_edit(id, |i| i.spawned += more);
        }
        if spawned + more > limits.max_subagents {
            let why = format!("started more than {} sub-agents", limits.max_subagents);
            return self.item_stop(id, Some(pane), why);
        }
        if let (Some(max), Some(cost)) = (limits.max_cost_cents, cost)
            && cost > max.saturating_mul(10_000)
        {
            let why = format!(
                "cost ${:.2}, over the limit of ${:.2}",
                cost as f64 / 1e6,
                max as f64 / 100.0
            );
            return self.item_stop(id, Some(pane), why);
        }
        let end = events.iter().rev().find(|e| e["kind"] == "turn_end");
        let limited = events.iter().any(|e| e["kind"] == "limit");
        if pending {
            if status != ItemStatus::NeedsYou {
                self.item_edit(id, |i| i.meta.status = ItemStatus::NeedsYou);
            }
        } else if let Some(end) = end.filter(|_| !limited) {
            if end["is_error"] == true {
                let why = agent::clip(end["text"].as_str().unwrap_or("").trim(), 300);
                self.item_end(id, ItemStatus::Failed, Some(why));
            } else {
                self.item_finished(id, pane);
            }
        } else if status == ItemStatus::NeedsYou {
            self.item_edit(id, |i| i.meta.status = ItemStatus::Running);
        }
    }

    /// The agent's turn ended well: on to the result.
    fn item_finished(&mut self, id: u64, pane: PaneId) {
        let summary = self.panes[&pane].agent.as_deref().and_then(|a| {
            let after = a.oldest_in_memory()?.saturating_sub(1);
            a.in_memory(after, agent::MEMORY_EVENTS)?
                .iter()
                .rev()
                .filter_map(|(_, json)| serde_json::from_str::<Value>(json).ok())
                .find(|e| e["kind"] == "text")
                .and_then(|e| {
                    e["text"]
                        .as_str()
                        .map(|t| agent::clip(t.trim(), MAX_SUMMARY))
                })
        });
        self.item_edit(id, |i| {
            i.meta.summary = summary;
            i.meta.status = ItemStatus::Finishing;
        });
        let Some(item) = self.item(id) else { return };
        let (rev, title, text) = (
            item.meta.rev,
            item.meta.title.clone(),
            item.meta.summary.clone(),
        );
        let worktree = item.worktree.clone();
        let Some(w) = self.watcher(item.meta.watcher) else {
            return self.item_end(id, ItemStatus::Done, None);
        };
        let (kind, name) = (w.spec.result.kind, w.spec.name.clone());
        if w.spec.rev != rev {
            let why = "the watcher changed during the run: no result was published";
            return self.item_end(id, ItemStatus::Done, Some(why.into()));
        }
        match kind {
            ResultKind::None => self.item_end(id, ItemStatus::Done, None),
            ResultKind::Notify => {
                self.item_end(id, ItemStatus::Done, None);
                self.watch_notify(&name, &format!("finished: {title}"));
            }
            ResultKind::Comment => match text.filter(|t| !t.is_empty()) {
                Some(_) => self.item_ready(id),
                None => self.item_end(
                    id,
                    ItemStatus::Failed,
                    Some("the agent wrote nothing to post".into()),
                ),
            },
            ResultKind::Pr => {
                let Some(wt) = worktree else {
                    return self.item_end(id, ItemStatus::Failed, Some("no worktree".into()));
                };
                self.trust.reload();
                if !self.trust.contains(&wt.repo) {
                    let why = format!(
                        "perch only pushes from a trusted repository: open an agent in {} and \
                         press Trust folder; the work is on branch {}",
                        wt.repo.display(),
                        wt.branch
                    );
                    return self.item_end(id, ItemStatus::Failed, Some(why));
                }
                self.watcher_job(move || Job::Inspected {
                    item: id,
                    result: publish::inspect(&wt.repo, &wt.branch, &wt.base),
                });
            }
        }
    }

    /// The result is complete: wait for approval or publish it.
    fn item_ready(&mut self, id: u64) {
        let Some(item) = self.item(id) else { return };
        let title = item.meta.title.clone();
        let Some(w) = self.watcher(item.meta.watcher) else {
            return;
        };
        if w.spec.rev != item.meta.rev {
            return self.item_end(id, ItemStatus::Rejected, Some("the watcher changed".into()));
        }
        let (review, name) = (w.spec.result.review, w.spec.name.clone());
        if review {
            self.item_edit(id, |i| i.meta.status = ItemStatus::Review);
            self.watch_notify(&name, &format!("result waits for approval: {title}"));
        } else {
            self.item_publish(id);
        }
    }

    fn item_publish(&mut self, id: u64) {
        let Some(item) = self.item(id).cloned() else {
            return;
        };
        let Some(w) = self.watcher(item.meta.watcher) else {
            return;
        };
        if w.spec.rev != item.meta.rev {
            return self.item_end(id, ItemStatus::Rejected, Some("the watcher changed".into()));
        }
        let kind = w.spec.result.kind;
        let issues = matches!(w.spec.source, WatcherSource::GithubIssues { .. });
        let Some(repo) = source::repo(&w.spec.source).map(str::to_string) else {
            return;
        };
        let gh = self.cfg.watchers.gh.clone();
        let summary = item.meta.summary.clone().unwrap_or_default();
        self.item_edit(id, |i| i.meta.status = ItemStatus::Publishing);
        match (kind, item.meta.number, item.worktree, item.meta.commit) {
            (ResultKind::Comment, Some(number), _, _) if !summary.is_empty() => {
                self.watcher_job(move || Job::Published {
                    item: id,
                    result: publish::comment(&gh, &repo, number, &summary),
                });
            }
            (ResultKind::Pr, number, Some(wt), Some(commit)) => {
                self.trust.reload();
                if !self.trust.contains(&wt.repo) {
                    let why = "the repository is no longer trusted: nothing pushed";
                    return self.item_end(id, ItemStatus::Failed, Some(why.into()));
                }
                let mut body = summary;
                if let Some(number) = number.filter(|_| issues) {
                    body.push_str(&format!("\n\nCloses #{number}"));
                }
                let pr = publish::PullRequest {
                    gh,
                    repo,
                    root: wt.repo,
                    branch: wt.branch,
                    commit,
                    title: item.meta.title,
                    body,
                };
                self.watcher_job(move || Job::Published {
                    item: id,
                    result: publish::pull_request(&pr),
                });
            }
            _ => self.item_end(id, ItemStatus::Failed, Some("nothing to publish".into())),
        }
    }

    pub(super) fn watcher_done(&mut self, job: Job) {
        let status = |s: &Server, id| s.item(id).map(|i| i.meta.status);
        match job {
            Job::Polled {
                watcher,
                rev,
                result,
            } => self.polled(watcher, rev, result),
            Job::Worktree { item, result } => self.item_worktree(item, *result),
            Job::Inspected { item, result } => {
                if status(self, item) != Some(ItemStatus::Finishing) {
                    return;
                }
                match result {
                    Ok(commit) => {
                        self.item_edit(item, |i| i.meta.commit = Some(commit));
                        self.item_ready(item);
                    }
                    Err(e) => self.item_end(item, ItemStatus::Failed, Some(e)),
                }
            }
            Job::Published { item, result } => {
                if status(self, item) != Some(ItemStatus::Publishing) {
                    return;
                }
                match result {
                    Ok(url) => {
                        self.item_edit(item, |i| i.meta.result_url = url);
                        self.item_end(item, ItemStatus::Done, None);
                    }
                    Err(e) => self.item_end(item, ItemStatus::Failed, Some(e)),
                }
            }
        }
        self.items_start();
    }

    /// Check a webhook request and take its event. Returns the HTTP status.
    /// An unknown watcher and a wrong secret look the same.
    pub(super) fn webhook(&mut self, hook: Hook) -> u16 {
        let known = self.watcher(hook.id).is_some_and(|w| {
            w.spec.enabled
                && w.spec.source == WatcherSource::Webhook
                && w.secret.as_deref().is_some_and(|s| authentic(&hook, s))
        });
        if !known {
            return 401;
        }
        let Ok(body) = serde_json::from_slice::<Value>(&hook.body) else {
            return 400;
        };
        // Over the body, which the signature covers: a replay is seen.
        let key = format!("hook:{}", hex(&Sha256::digest(&hook.body)[..16]));
        if self.watcher(hook.id).is_some_and(|w| w.seen.contains(&key)) {
            return 202;
        }
        if !self.take_event(hook.id, source::webhook(key, &body)) {
            return 429;
        }
        self.items_start();
        202
    }

    /// Run `notify.command` for something that has no pane.
    fn watch_notify(&mut self, watcher: &str, message: &str) {
        let cmd = self.cfg.notify.command.trim();
        if cmd.is_empty() {
            return;
        }
        let mut command = ProcessCommand::new("sh");
        command
            .arg("-c")
            .arg(cmd)
            .env("PERCH_TITLE", format!("perch · {watcher}"))
            .env("PERCH_MESSAGE", message)
            .env("PERCH_RING_KIND", "attention")
            .env_remove("PERCH_PANE")
            .env_remove("PERCH_WORKSPACE")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let _ = thread::Builder::new()
            .spawn(move || super::state::run_notification(command, Duration::from_secs(10)));
    }

    /// History was purged: what agents wrote goes from the items too.
    pub(super) fn watch_forget(&mut self, agents: Option<&[String]>) {
        let forget: Vec<u64> = self
            .watchers
            .items
            .iter()
            .filter(|i| i.meta.summary.is_some() || i.meta.reason.is_some())
            .filter(|i| {
                agents.is_none_or(|a| i.meta.agent.as_ref().is_some_and(|id| a.contains(id)))
            })
            .map(|i| i.meta.id)
            .collect();
        for id in forget {
            // A result waiting for review has nothing left to publish.
            if self
                .item(id)
                .is_some_and(|i| i.meta.status == ItemStatus::Review)
            {
                self.item_end(id, ItemStatus::Done, None);
            }
            self.item_edit(id, |i| {
                i.meta.summary = None;
                if i.meta.agent.is_some() && i.meta.reason.is_some() {
                    i.meta.reason = Some("details purged with the history".into());
                }
            });
        }
    }
}
