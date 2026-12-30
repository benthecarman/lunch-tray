//! Task model, persistence, and the state machine.
//!
//! A task has one `state` field with three values: `Active`, `Settled`, and
//! `Archived`. Deleted tasks are removed from the store. `pinned` is a view
//! flag. Every section sorts by the task's last activity, newest first.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

pub const LOCAL_PROJECT: &str = "Local";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskState {
    Active,
    Settled,
    Archived,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    GitHub,
    /// No longer synced; kept so older tasks still load.
    Forgejo,
}

impl Provider {
    pub fn label(self) -> &'static str {
        match self {
            Provider::GitHub => "GitHub",
            Provider::Forgejo => "Forgejo",
        }
    }

    fn slug(self) -> &'static str {
        match self {
            Provider::GitHub => "github",
            Provider::Forgejo => "forgejo",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RemoteKind {
    PullRequest,
    Issue,
}

impl RemoteKind {
    pub fn label(self) -> &'static str {
        match self {
            RemoteKind::PullRequest => "PR",
            RemoteKind::Issue => "Issue",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RemoteState {
    Open,
    Closed,
    Merged,
}

/// Where a task goes when its remote item is closed or merged.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum OnClose {
    #[default]
    Settle,
    Archive,
}

/// Whether a pull request can merge as it stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum MergeState {
    #[default]
    Unknown,
    Clean,
    /// Conflicts with the base branch: needs a rebase.
    Conflicting,
    /// Behind the base branch.
    Behind,
    /// Blocked by a rule such as a missing review.
    Blocked,
    /// Checks are failing.
    Unstable,
}

/// CI and merge state of a pull request's head, as last fetched.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checks {
    pub passed: u32,
    pub failed: u32,
    pub pending: u32,
    pub total: u32,
    pub merge: MergeState,
    pub head_sha: String,
    pub checked_at: DateTime<Utc>,
}

impl Checks {
    /// True while a run is still going or the merge state is not known yet,
    /// so the next poll should look again.
    pub fn unsettled(&self) -> bool {
        self.pending > 0 || self.merge == MergeState::Unknown
    }
}

/// How long a settled check result is trusted before it is refreshed, so
/// conflicts caused by other merges still surface.
pub const CHECKS_MAX_AGE: chrono::Duration = chrono::Duration::minutes(30);

/// GitHub search sometimes returns a short result without an error, for one
/// or two polls. An item must be missing this many polls in a row before it
/// leaves the queries, so such a gap does not settle it and then mark it new.
pub const QUERY_MISSES_TO_LEAVE: u32 = 3;

/// A pull request or issue on a remote forge.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteRef {
    pub provider: Provider,
    pub host: String,
    pub owner: String,
    pub repo: String,
    pub number: u64,
    pub kind: RemoteKind,
    pub url: String,
    pub author: String,
    pub state: RemoteState,
    /// A draft pull request. Rendered muted, since it is not ready yet.
    #[serde(default)]
    pub draft: bool,
    pub remote_updated_at: DateTime<Utc>,
    /// True while one of the configured queries returns the item. An open
    /// item that leaves the queries no longer needs you.
    #[serde(default = "default_true")]
    pub in_queries: bool,
    /// Polls in a row that the queries left out this item while it was
    /// still in them. See `QUERY_MISSES_TO_LEAVE`.
    #[serde(default)]
    pub query_misses: u32,
    /// CI and merge state, kept across syncs and refreshed only when due.
    #[serde(default)]
    pub checks: Option<Checks>,
    /// Head commit SHA of a pull request as last observed, for detecting pushes.
    #[serde(default)]
    pub head_sha: Option<String>,
    /// Timestamp of the last qualifying activity or state change, used for
    /// section sorting and display so ignored `updatedAt` bumps do not jump a
    /// task to the top of its section.
    #[serde(default)]
    pub activity_at: Option<DateTime<Utc>>,
}

fn default_true() -> bool {
    true
}

impl RemoteRef {
    /// Stable task id for this remote item.
    pub fn key(&self) -> String {
        format!(
            "{}:{}/{}/{}#{}",
            self.provider.slug(),
            self.host,
            self.owner,
            self.repo,
            self.number
        )
    }

    pub fn project(&self) -> String {
        format!("{}/{}", self.owner, self.repo)
    }

    pub fn label(&self) -> String {
        format!("{}/{} #{}", self.owner, self.repo, self.number)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
#[allow(clippy::large_enum_variant)]
pub enum Origin {
    Manual,
    Remote(RemoteRef),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Task {
    pub id: String,
    pub title: String,
    /// Title as last seen on the remote. Used to keep a user rename.
    #[serde(default)]
    pub remote_title: Option<String>,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub link: Option<String>,
    pub project: String,
    pub state: TaskState,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub unseen: bool,
    /// When the user last acknowledged this task (settled, archived, or marked
    /// seen). Acts as a floor for activity evaluation alongside
    /// `remote_updated_at`, without being overwritten by sync updates.
    #[serde(default)]
    pub seen_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub origin: Origin,
}

impl Task {
    pub fn remote(&self) -> Option<&RemoteRef> {
        match &self.origin {
            Origin::Remote(r) => Some(r),
            Origin::Manual => None,
        }
    }

    /// A task is "running" while its remote item is open. The store refuses
    /// to delete a running task, because the next sync would bring it back.
    /// Archiving is fine: the task comes back to Active on new activity.
    pub fn is_running(&self) -> bool {
        matches!(&self.origin, Origin::Remote(r) if r.state == RemoteState::Open)
    }

    pub fn url(&self) -> Option<&str> {
        match &self.origin {
            Origin::Remote(r) => Some(r.url.as_str()),
            Origin::Manual => self.link.as_deref().filter(|s| !s.is_empty()),
        }
    }

    /// Every whitespace-separated word of `query` must match the title, the
    /// owner, the repository, or the number. Case does not matter, and a
    /// leading `#` on a number is fine.
    pub fn matches(&self, query: &str) -> bool {
        let title = self.title.to_lowercase();
        let (owner, repo, number) = match &self.origin {
            Origin::Remote(r) => (
                r.owner.to_lowercase(),
                r.repo.to_lowercase(),
                r.number.to_string(),
            ),
            Origin::Manual => (String::new(), String::new(), String::new()),
        };
        query.split_whitespace().map(|w| w.to_lowercase()).all(|w| {
            let n = w.trim_start_matches('#');
            title.contains(&w)
                || owner.contains(&w)
                || repo.contains(&w)
                || (!n.is_empty() && number == n)
        })
    }

    pub fn rung(&self) -> Rung {
        // Evaluated in order: archived, then pinned, then the state field.
        match self.state {
            TaskState::Archived => Rung::Archived,
            TaskState::Active => Rung::Active,
            TaskState::Settled if self.pinned => Rung::Active,
            TaskState::Settled => Rung::Settled,
        }
    }

    /// Where settling sends this task. Pull requests wait in Settled until
    /// they close or wake; issues and manual tasks have no merge to wait for,
    /// so they go straight to Archived.
    pub fn settle_state(&self) -> TaskState {
        match &self.origin {
            Origin::Manual => TaskState::Archived,
            Origin::Remote(r) if r.kind == RemoteKind::Issue => TaskState::Archived,
            Origin::Remote(_) => TaskState::Settled,
        }
    }
}

/// Where a task sits. Derived, never stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rung {
    Active,
    Settled,
    Archived,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ThemePref {
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Settings {
    #[serde(default)]
    pub theme: ThemePref,
    #[serde(default)]
    pub show_archived: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
struct StoreData {
    #[serde(default)]
    tasks: Vec<Task>,
    #[serde(default)]
    next_manual_id: u64,
    #[serde(default)]
    settings: Settings,
}

/// The tasks visible in each section, already sorted.
#[derive(Default)]
pub struct Sections {
    pub pinned: Vec<Task>,
    pub active: Vec<Task>,
    pub settled: Vec<Task>,
    pub archived: Vec<Task>,
}

/// A remote item as returned by a provider sync.
#[derive(Clone, Debug)]
pub struct RemoteItem {
    pub r: RemoteRef,
    pub title: String,
    /// Qualifying activity (comment, review, or commit from another
    /// non-ignored actor) found since the last poll, if any.
    pub activity: Option<String>,
    /// True when the activity check could not finish (for example due to a
    /// transient error or low quota), so `remote_updated_at` and `head_sha`
    /// stay at their previous values and the next poll tries again.
    pub activity_deferred: bool,
}

/// What changed during a remote sync, for notices.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SyncEvent {
    New {
        id: String,
        label: String,
    },
    /// Still open, but no longer in any of your queries.
    Released {
        id: String,
        label: String,
    },
    /// Back in your queries after being out of them.
    Requested {
        id: String,
        label: String,
    },
    Closed {
        id: String,
        label: String,
        merged: bool,
    },
    ReopenedRemotely {
        id: String,
        label: String,
    },
    Woken {
        id: String,
        label: String,
        summary: String,
    },
}

/// The part of the store a remote copy shares: the tasks and the counter
/// for manual task ids. Settings stay on each device.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    pub tasks: Vec<Task>,
    pub next_manual_id: u64,
}

pub struct Store {
    data: StoreData,
    path: Option<PathBuf>,
}

impl Store {
    /// A store that is never written to disk.
    pub fn in_memory() -> Self {
        Store {
            data: StoreData::default(),
            path: None,
        }
    }

    pub fn load(path: &Path) -> Result<Self> {
        let data = if path.exists() {
            let text = std::fs::read_to_string(path)
                .with_context(|| format!("read {}", path.display()))?;
            serde_json::from_str(&text).with_context(|| format!("parse {}", path.display()))?
        } else {
            StoreData::default()
        };
        Ok(Store {
            data,
            path: Some(path.to_path_buf()),
        })
    }

    pub fn save(&self) -> Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_string_pretty(&self.data)?)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    /// The same store, saved to `path` from now on.
    pub fn with_path(mut self, path: PathBuf) -> Self {
        self.path = Some(path);
        self
    }

    /// A store with no file, from shared parts.
    pub fn from_snapshot(snap: Snapshot) -> Self {
        Store {
            data: StoreData {
                tasks: snap.tasks,
                next_manual_id: snap.next_manual_id,
                settings: Settings::default(),
            },
            path: None,
        }
    }

    pub fn snapshot(&self) -> Snapshot {
        Snapshot {
            tasks: self.data.tasks.clone(),
            next_manual_id: self.data.next_manual_id,
        }
    }

    /// Take the tasks of another copy, keeping this device's settings.
    pub fn replace_with(&mut self, snap: Snapshot) {
        self.data.tasks = snap.tasks;
        self.data.next_manual_id = snap.next_manual_id;
    }

    /// Patch in a remote copy's changes: drop `removed`, then add or
    /// replace `changed` by id. Settings stay.
    pub fn apply_delta(&mut self, changed: Vec<Task>, removed: &[String], next_manual_id: u64) {
        if !removed.is_empty() {
            self.data.tasks.retain(|t| !removed.contains(&t.id));
        }
        for task in changed {
            match self.data.tasks.iter_mut().find(|t| t.id == task.id) {
                Some(t) => *t = task,
                None => self.data.tasks.push(task),
            }
        }
        self.data.next_manual_id = next_manual_id;
    }

    pub fn next_manual_id(&self) -> u64 {
        self.data.next_manual_id
    }

    pub fn settings(&self) -> &Settings {
        &self.data.settings
    }

    pub fn settings_mut(&mut self) -> &mut Settings {
        &mut self.data.settings
    }

    pub fn tasks(&self) -> &[Task] {
        &self.data.tasks
    }

    pub fn get(&self, id: &str) -> Option<&Task> {
        self.data.tasks.iter().find(|t| t.id == id)
    }

    fn get_mut(&mut self, id: &str) -> Option<&mut Task> {
        self.data.tasks.iter_mut().find(|t| t.id == id)
    }

    pub fn sections(&self) -> Sections {
        let mut s = Sections::default();
        for t in &self.data.tasks {
            match t.rung() {
                Rung::Archived => s.archived.push(t.clone()),
                Rung::Active if t.pinned => s.pinned.push(t.clone()),
                Rung::Active => s.active.push(t.clone()),
                Rung::Settled => s.settled.push(t.clone()),
            }
        }
        let newest = |a: &Task, b: &Task| Self::last_activity(b).cmp(&Self::last_activity(a));
        s.pinned.sort_by(newest);
        s.active.sort_by(newest);
        s.settled.sort_by(newest);
        s.archived.sort_by(newest);
        s
    }

    pub fn count_unseen(&self) -> usize {
        self.data
            .tasks
            .iter()
            .filter(|t| t.unseen && t.state == TaskState::Active)
            .count()
    }

    /// Open pull requests on active tasks for `provider`/`host` whose check
    /// state should be fetched now: none saved, the item moved since the
    /// last fetch, the last result was still pending, or it is older than
    /// `CHECKS_MAX_AGE`. Settled and archived tasks are left alone until
    /// they come back. Most recently updated first.
    pub fn checks_due(&self, provider: Provider, host: &str, now: DateTime<Utc>) -> Vec<RemoteRef> {
        let mut due: Vec<RemoteRef> = self
            .data
            .tasks
            .iter()
            .filter(|t| t.state == TaskState::Active)
            .filter_map(|t| t.remote())
            .filter(|r| {
                r.provider == provider
                    && r.host == host
                    && r.kind == RemoteKind::PullRequest
                    && r.state == RemoteState::Open
                    && match &r.checks {
                        None => true,
                        Some(c) => {
                            r.remote_updated_at > c.checked_at
                                || c.unsettled()
                                || now - c.checked_at > CHECKS_MAX_AGE
                        }
                    }
            })
            .cloned()
            .collect();
        due.sort_by_key(|r| std::cmp::Reverse(r.remote_updated_at));
        due
    }

    /// Store a fetched check state. Returns true when it changed.
    pub fn set_checks(&mut self, key: &str, checks: Checks) -> bool {
        let Some(t) = self.get_mut(key) else {
            return false;
        };
        let Origin::Remote(r) = &mut t.origin else {
            return false;
        };
        let same = r.checks.as_ref().is_some_and(|c| {
            (c.passed, c.failed, c.pending, c.total, c.merge, &c.head_sha)
                == (
                    checks.passed,
                    checks.failed,
                    checks.pending,
                    checks.total,
                    checks.merge,
                    &checks.head_sha,
                )
        });
        r.checks = Some(checks);
        !same
    }

    /// When the task last had qualifying activity: `activity_at` (falling back
    /// to `remote_updated_at` for older records), or the task's own update
    /// time for manual ones.
    pub fn last_activity(t: &Task) -> DateTime<Utc> {
        match &t.origin {
            Origin::Remote(r) => r.activity_at.unwrap_or(r.remote_updated_at),
            Origin::Manual => t.updated_at,
        }
    }

    /// Unarchived, unpinned tasks whose remote item (or manual task) has not
    /// moved since `cutoff`. Uses `remote_updated_at` so active work with
    /// recent self-pushes is not archived.
    pub fn stale_ids(&self, cutoff: DateTime<Utc>) -> Vec<String> {
        self.data
            .tasks
            .iter()
            .filter(|t| {
                let touched = match &t.origin {
                    Origin::Remote(r) => r.remote_updated_at,
                    Origin::Manual => t.updated_at,
                };
                t.state != TaskState::Archived && !t.pinned && touched < cutoff
            })
            .map(|t| t.id.clone())
            .collect()
    }

    /// Archive each id. Returns how many changed.
    pub fn archive_many(&mut self, ids: &[String]) -> usize {
        ids.iter()
            .filter(|id| self.archive(id).unwrap_or(false))
            .count()
    }

    /// Archive every unarchived task that `pred` selects. Returns their labels.
    pub fn archive_matching(&mut self, pred: impl Fn(&Task) -> bool) -> Vec<String> {
        let ids: Vec<(String, String)> = self
            .data
            .tasks
            .iter()
            .filter(|t| t.state != TaskState::Archived && pred(t))
            .map(|t| {
                let label = t
                    .remote()
                    .map(|r| r.label())
                    .unwrap_or_else(|| t.title.clone());
                (t.id.clone(), label)
            })
            .collect();
        ids.into_iter()
            .filter(|(id, _)| self.archive(id).unwrap_or(false))
            .map(|(_, label)| label)
            .collect()
    }

    // ----- transitions ------------------------------------------------------
    // Every transition returns Ok(true) when something changed, Ok(false) for
    // a no-op, and Err(message) when the store refuses.

    pub fn add_manual(&mut self, title: &str, notes: &str, link: Option<String>) -> String {
        self.data.next_manual_id += 1;
        let id = format!("manual:{}", self.data.next_manual_id);
        let now = Utc::now();
        self.data.tasks.push(Task {
            id: id.clone(),
            title: title.trim().to_string(),
            remote_title: None,
            notes: notes.trim().to_string(),
            link: link.map(|l| l.trim().to_string()).filter(|l| !l.is_empty()),
            project: LOCAL_PROJECT.to_string(),
            state: TaskState::Active,
            pinned: false,
            unseen: false,
            seen_at: None,
            created_at: now,
            updated_at: now,
            origin: Origin::Manual,
        });
        id
    }

    pub fn rename(&mut self, id: &str, title: &str) -> Result<bool, String> {
        let title = title.trim();
        if title.is_empty() {
            return Err("A task needs a title.".into());
        }
        let Some(t) = self.get_mut(id) else {
            return Ok(false);
        };
        if t.title == title {
            return Ok(false);
        }
        t.title = title.to_string();
        t.updated_at = Utc::now();
        Ok(true)
    }

    pub fn edit_manual(
        &mut self,
        id: &str,
        notes: &str,
        link: Option<String>,
    ) -> Result<bool, String> {
        let Some(t) = self.get_mut(id) else {
            return Ok(false);
        };
        if t.origin != Origin::Manual {
            return Err("Only manual tasks have editable notes.".into());
        }
        let link = link.map(|l| l.trim().to_string()).filter(|l| !l.is_empty());
        if t.notes == notes.trim() && t.link == link {
            return Ok(false);
        }
        t.notes = notes.trim().to_string();
        t.link = link;
        t.updated_at = Utc::now();
        Ok(true)
    }

    /// Clear the new-activity marker everywhere. Returns how many changed.
    pub fn mark_all_seen(&mut self) -> usize {
        let seen = whole_second(Utc::now());
        self.data
            .tasks
            .iter_mut()
            .filter(|t| t.unseen)
            .map(|t| {
                t.unseen = false;
                t.seen_at = Some(seen);
            })
            .count()
    }

    pub fn mark_seen(&mut self, id: &str) -> bool {
        match self.get_mut(id) {
            Some(t) if t.unseen => {
                t.unseen = false;
                t.seen_at = Some(whole_second(Utc::now()));
                true
            }
            _ => false,
        }
    }

    /// Pin or unpin. Only tasks on the Active rung can be pinned.
    pub fn set_pinned(&mut self, id: &str, pinned: bool) -> Result<bool, String> {
        let Some(t) = self.get_mut(id) else {
            return Ok(false);
        };
        if t.state != TaskState::Active {
            return Err("Only active tasks can be pinned.".into());
        }
        if t.pinned == pinned {
            return Ok(false);
        }
        t.pinned = pinned;
        Ok(true)
    }

    /// Active -> Settled, or Archived for issues and manual tasks. Drops the pin.
    pub fn settle(&mut self, id: &str) -> Result<bool, String> {
        let Some(t) = self.get_mut(id) else {
            return Ok(false);
        };
        if t.state != TaskState::Active {
            return Ok(false);
        }
        let now = Utc::now();
        t.state = t.settle_state();
        t.pinned = false;
        t.unseen = false;
        t.seen_at = Some(whole_second(now));
        t.updated_at = now;
        Ok(true)
    }

    /// Settled or Archived -> Active. The task never comes back pinned.
    pub fn reopen(&mut self, id: &str) -> Result<bool, String> {
        let Some(t) = self.get_mut(id) else {
            return Ok(false);
        };
        if t.state == TaskState::Active {
            return Ok(false);
        }
        t.state = TaskState::Active;
        t.pinned = false;
        t.updated_at = Utc::now();
        stale_checks(t);
        Ok(true)
    }

    /// Any rung -> Archived. Works for open remote items too, so a stale pull
    /// request can be put away until something happens on it.
    pub fn archive(&mut self, id: &str) -> Result<bool, String> {
        let Some(t) = self.get_mut(id) else {
            return Ok(false);
        };
        if t.state == TaskState::Archived {
            return Ok(false);
        }
        let now = Utc::now();
        t.state = TaskState::Archived;
        t.seen_at = Some(whole_second(now));
        t.updated_at = now;
        Ok(true)
    }

    /// Remove the task. Refused while the remote item is open.
    pub fn delete(&mut self, id: &str) -> Result<bool, String> {
        let Some(t) = self.get(id) else {
            return Ok(false);
        };
        if t.is_running() {
            return Err(running_message(t, "delete"));
        }
        self.data.tasks.retain(|t| t.id != id);
        Ok(true)
    }

    // ----- remote sync ------------------------------------------------------

    /// Upsert remote items. Open items that are not tracked yet become new
    /// Active tasks. Tracked items follow their remote state:
    ///
    /// * open -> closed or merged: an Active task settles, or archives when
    ///   `on_close` says so on its own
    /// * closed -> open: a Settled or Archived task reopens at the top of Active
    /// * open with qualifying activity: a Settled or Archived task wakes into
    ///   Active, and an already-read Active task gets the unread pip
    ///
    /// Archived tasks wake like settled ones, so archiving a stale open item
    /// puts it away only until something happens on it.
    pub fn apply_remote(&mut self, on_close: OnClose, items: &[RemoteItem]) -> Vec<SyncEvent> {
        self.apply_remote_checked(on_close, items).1
    }

    /// Like `apply_remote`, and also reports whether any task changed (so the
    /// caller can skip persisting on completely quiet sync passes).
    pub fn apply_remote_checked(
        &mut self,
        on_close: OnClose,
        items: &[RemoteItem],
    ) -> (bool, Vec<SyncEvent>) {
        let mut any_changed = false;
        let mut events = Vec::new();
        let now = Utc::now();
        for item in items {
            let key = item.r.key();
            let Some(t) = self.get_mut(&key) else {
                if item.r.state == RemoteState::Open {
                    let mut r = item.r.clone();
                    r.activity_at = Some(r.remote_updated_at);
                    self.data.tasks.push(Task {
                        id: key.clone(),
                        title: item.title.clone(),
                        remote_title: Some(item.title.clone()),
                        notes: String::new(),
                        link: None,
                        project: r.project(),
                        state: TaskState::Active,
                        pinned: false,
                        unseen: true,
                        seen_at: None,
                        created_at: now,
                        updated_at: now,
                        origin: Origin::Remote(r),
                    });
                    any_changed = true;
                    events.push(SyncEvent::New {
                        id: key,
                        label: item.r.label(),
                    });
                }
                continue;
            };
            let Origin::Remote(old) = t.origin.clone() else {
                continue;
            };
            let mut changed = false;
            if t.remote_title.as_deref() != Some(item.title.as_str()) {
                if t.remote_title.as_deref() == Some(t.title.as_str()) || t.remote_title.is_none() {
                    t.title = item.title.clone();
                }
                t.remote_title = Some(item.title.clone());
                changed = true;
            }
            // Sync results carry no check state; keep what we have.
            let mut fresh = item.r.clone();
            fresh.checks = old.checks.clone();
            // Never let the poll watermark move backwards.
            fresh.remote_updated_at = fresh.remote_updated_at.max(old.remote_updated_at);
            // Keep the previous qualifying activity timestamp until a real
            // state change or qualifying activity occurs below.
            fresh.activity_at = old.activity_at.or(Some(old.remote_updated_at));
            if fresh.head_sha.is_none() {
                // If an out-of-query REST fetch saw updatedAt move without a
                // head SHA, drop the stale head SHA instead of keeping it.
                if fresh.remote_updated_at <= old.remote_updated_at {
                    fresh.head_sha = old.head_sha.clone();
                }
            }
            if item.activity_deferred {
                fresh.remote_updated_at = old.remote_updated_at;
                fresh.head_sha = old.head_sha.clone();
            }
            if fresh.state == RemoteState::Open && old.in_queries && !fresh.in_queries {
                let misses = old.query_misses + 1;
                if misses < QUERY_MISSES_TO_LEAVE {
                    fresh.in_queries = true;
                    fresh.query_misses = misses;
                }
            }
            let in_queries = fresh.in_queries;
            let was_open = old.state == RemoteState::Open;
            let is_open = item.r.state == RemoteState::Open;
            let label = item.r.label();
            let mut bumped_activity = false;
            if !was_open && is_open {
                bumped_activity = true;
                match t.state {
                    TaskState::Settled | TaskState::Archived => {
                        t.state = TaskState::Active;
                        t.pinned = false;
                        t.unseen = true;
                        changed = true;
                        events.push(SyncEvent::ReopenedRemotely { id: key, label });
                    }
                    TaskState::Active => {
                        // Reopened by hand already: keep its place and pin.
                        t.unseen = true;
                        changed = true;
                        events.push(SyncEvent::ReopenedRemotely { id: key, label });
                    }
                }
            } else if was_open && !is_open {
                bumped_activity = true;
                let target = match on_close {
                    OnClose::Settle => t.settle_state(),
                    OnClose::Archive => TaskState::Archived,
                };
                let moves = t.state == TaskState::Active
                    || (target == TaskState::Archived && t.state == TaskState::Settled);
                if moves {
                    t.state = target;
                    t.pinned = false;
                    changed = true;
                }
                t.unseen = false;
                events.push(SyncEvent::Closed {
                    id: key,
                    label,
                    merged: item.r.state == RemoteState::Merged,
                });
            } else if is_open
                && old.in_queries
                && !in_queries
                && t.state == TaskState::Active
                && !t.pinned
            {
                // Left your queries, for example after you submitted the
                // review. Pinned tasks are yours to settle.
                t.state = t.settle_state();
                t.unseen = false;
                changed = true;
                events.push(SyncEvent::Released { id: key, label });
            } else if is_open && !old.in_queries && in_queries && t.state != TaskState::Active {
                bumped_activity = true;
                t.state = TaskState::Active;
                t.unseen = true;
                changed = true;
                stale_remote_checks(&mut fresh);
                events.push(SyncEvent::Requested { id: key, label });
            } else if is_open && let Some(summary) = item.activity.clone() {
                bumped_activity = true;
                if t.state != TaskState::Active {
                    t.state = TaskState::Active;
                    t.unseen = true;
                    changed = true;
                    stale_remote_checks(&mut fresh);
                    events.push(SyncEvent::Woken {
                        id: key,
                        label,
                        summary,
                    });
                } else if !t.unseen {
                    t.unseen = true;
                    changed = true;
                    stale_remote_checks(&mut fresh);
                    events.push(SyncEvent::Woken {
                        id: key,
                        label,
                        summary,
                    });
                }
            }
            if bumped_activity {
                fresh.activity_at = Some(fresh.remote_updated_at);
            }
            if old != fresh {
                t.origin = Origin::Remote(fresh);
                changed = true;
            }
            if changed {
                t.updated_at = now;
                any_changed = true;
            }
        }
        (any_changed, events)
    }
}

/// Truncate to whole seconds to match GitHub's second-resolution timestamps.
fn whole_second(t: DateTime<Utc>) -> DateTime<Utc> {
    DateTime::from_timestamp(t.timestamp(), 0).unwrap_or(t)
}

/// Make a remote item's check result due on the next sync.
fn stale_remote_checks(r: &mut RemoteRef) {
    if let Some(c) = &mut r.checks {
        c.checked_at = DateTime::<Utc>::MIN_UTC;
    }
}

/// Make a task's check result due on the next sync, for when it comes back
/// to Active without its remote item having moved.
fn stale_checks(t: &mut Task) {
    if let Origin::Remote(r) = &mut t.origin {
        stale_remote_checks(r);
    }
}

fn running_message(t: &Task, verb: &str) -> String {
    let r = t.remote().expect("running tasks have a remote");
    format!(
        "Cannot {verb} {}: the {} is still open on {}. Settle it instead.",
        r.label(),
        r.kind.label(),
        r.provider.label()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    #[test]
    fn a_delta_patches_the_copy() {
        let mut s = Store::in_memory();
        let a = s.add_manual("a", "", None);
        let b = s.add_manual("b", "", None);
        let mut source = Store::from_snapshot(s.snapshot());
        source.rename(&a, "a2").unwrap();
        source.delete(&b).unwrap();
        let c = source.add_manual("c", "", None);
        let changed: Vec<Task> = [&a, &c]
            .iter()
            .map(|id| source.get(id).unwrap().clone())
            .collect();
        s.apply_delta(changed, std::slice::from_ref(&b), source.next_manual_id());
        assert_eq!(s.snapshot(), source.snapshot());
        // A removal and a re-add in the same delta leave the task there.
        let again = s.get(&a).unwrap().clone();
        s.apply_delta(vec![again], std::slice::from_ref(&a), 3);
        assert!(s.get(&a).is_some());
    }

    fn remote(number: u64, state: RemoteState, updated: DateTime<Utc>) -> RemoteItem {
        RemoteItem {
            r: RemoteRef {
                provider: Provider::GitHub,
                host: "github.com".into(),
                owner: "octo".into(),
                repo: "cat".into(),
                number,
                kind: RemoteKind::PullRequest,
                url: format!("https://github.com/octo/cat/pull/{number}"),
                author: "me".into(),
                state,
                draft: false,
                remote_updated_at: updated,
                in_queries: true,
                query_misses: 0,
                checks: None,
                head_sha: None,
                activity_at: None,
            },
            title: format!("PR {number}"),
            activity: None,
            activity_deferred: false,
        }
    }

    fn with_activity(mut item: RemoteItem, summary: &str) -> RemoteItem {
        item.activity = Some(summary.into());
        item
    }

    fn remote_issue(number: u64, state: RemoteState, updated: DateTime<Utc>) -> RemoteItem {
        let mut item = remote(number, state, updated);
        item.r.kind = RemoteKind::Issue;
        item.r.url = format!("https://github.com/octo/cat/issues/{number}");
        item.title = format!("Issue {number}");
        item
    }

    fn t0() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    #[test]
    fn manual_task_settles_straight_to_archive() {
        let mut s = Store::in_memory();
        let id = s.add_manual("Buy milk", "", None);
        assert_eq!(s.get(&id).unwrap().rung(), Rung::Active);
        assert_eq!(s.settle(&id), Ok(true));
        assert_eq!(s.get(&id).unwrap().rung(), Rung::Archived);
        assert_eq!(s.archive(&id), Ok(false));
        assert_eq!(s.delete(&id), Ok(true));
        assert!(s.get(&id).is_none());
    }

    #[test]
    fn issue_settles_straight_to_archive_and_still_wakes() {
        let mut s = Store::in_memory();
        s.apply_remote(OnClose::Settle, &[remote_issue(1, RemoteState::Open, t0())]);
        let id = s.tasks()[0].id.clone();
        s.set_pinned(&id, true).unwrap();
        assert_eq!(s.settle(&id), Ok(true));
        let t = s.get(&id).unwrap();
        assert_eq!(t.rung(), Rung::Archived);
        assert!(!t.pinned);
        assert!(!t.unseen);
        // Still wakes on qualifying activity like any archived open item.
        let ev = s.apply_remote(
            OnClose::Settle,
            &[with_activity(
                remote_issue(1, RemoteState::Open, t0() + Duration::minutes(1)),
                "Comment from @alice",
            )],
        );
        assert!(matches!(ev.as_slice(), [SyncEvent::Woken { .. }]));
        assert_eq!(s.get(&id).unwrap().rung(), Rung::Active);
        // Leaving queries also archives an issue instead of leaving it in Settled.
        let mut dropped_issue = remote_issue(1, RemoteState::Open, t0() + Duration::minutes(1));
        dropped_issue.r.in_queries = false;
        let mut ev = Vec::new();
        for _ in 0..QUERY_MISSES_TO_LEAVE {
            ev = s.apply_remote(OnClose::Settle, std::slice::from_ref(&dropped_issue));
        }
        assert!(matches!(ev.as_slice(), [SyncEvent::Released { .. }]));
        assert_eq!(s.get(&id).unwrap().rung(), Rung::Archived);
    }

    #[test]
    fn closed_issue_archives_even_with_on_close_settle() {
        let mut s = Store::in_memory();
        s.apply_remote(OnClose::Settle, &[remote_issue(1, RemoteState::Open, t0())]);
        let id = s.tasks()[0].id.clone();
        s.apply_remote(
            OnClose::Settle,
            &[remote_issue(1, RemoteState::Closed, t0())],
        );
        assert_eq!(s.get(&id).unwrap().rung(), Rung::Archived);
    }

    #[test]
    fn pull_request_walks_the_rungs() {
        let mut s = Store::in_memory();
        s.apply_remote(OnClose::Settle, &[remote(1, RemoteState::Open, t0())]);
        let id = s.tasks()[0].id.clone();
        assert_eq!(s.get(&id).unwrap().rung(), Rung::Active);
        assert_eq!(s.settle(&id), Ok(true));
        assert_eq!(s.get(&id).unwrap().rung(), Rung::Settled);
        assert_eq!(s.archive(&id), Ok(true));
        assert_eq!(s.get(&id).unwrap().rung(), Rung::Archived);
    }

    #[test]
    fn settling_a_settled_task_and_archiving_an_archived_task_are_noops() {
        let mut s = Store::in_memory();
        s.apply_remote(OnClose::Settle, &[remote(1, RemoteState::Open, t0())]);
        let id = s.tasks()[0].id.clone();
        assert_eq!(s.settle(&id), Ok(true));
        let before = s.get(&id).unwrap().clone();
        assert_eq!(s.settle(&id), Ok(false));
        assert_eq!(s.get(&id).unwrap(), &before);
        assert_eq!(s.archive(&id), Ok(true));
        let before = s.get(&id).unwrap().clone();
        assert_eq!(s.archive(&id), Ok(false));
        assert_eq!(s.get(&id).unwrap(), &before);
    }

    #[test]
    fn settle_never_touches_an_archived_task() {
        let mut s = Store::in_memory();
        let id = s.add_manual("x", "", None);
        s.archive(&id).unwrap();
        assert_eq!(s.settle(&id), Ok(false));
        assert_eq!(s.get(&id).unwrap().state, TaskState::Archived);
        assert_eq!(s.reopen(&id), Ok(true));
        assert_eq!(s.get(&id).unwrap().rung(), Rung::Active);
    }

    #[test]
    fn settling_a_pinned_task_drops_the_pin() {
        let mut s = Store::in_memory();
        s.apply_remote(OnClose::Settle, &[remote(1, RemoteState::Open, t0())]);
        let pr = s.tasks()[0].id.clone();
        assert_eq!(s.set_pinned(&pr, true), Ok(true));
        assert!(s.sections().pinned.iter().any(|t| t.id == pr));
        assert_eq!(s.settle(&pr), Ok(true));
        let t = s.get(&pr).unwrap();
        assert!(!t.pinned);
        assert_eq!(t.rung(), Rung::Settled);
        assert!(s.sections().settled.iter().any(|t| t.id == pr));

        let manual = s.add_manual("x", "", None);
        assert_eq!(s.set_pinned(&manual, true), Ok(true));
        assert_eq!(s.settle(&manual), Ok(true));
        let t = s.get(&manual).unwrap();
        assert!(!t.pinned);
        assert_eq!(t.rung(), Rung::Archived);
        assert!(s.sections().archived.iter().any(|t| t.id == manual));
    }

    #[test]
    fn reopen_does_not_repin() {
        let mut s = Store::in_memory();
        let id = s.add_manual("x", "", None);
        s.set_pinned(&id, true).unwrap();
        s.settle(&id).unwrap();
        s.reopen(&id).unwrap();
        assert!(!s.get(&id).unwrap().pinned);

        let id2 = s.add_manual("y", "", None);
        s.set_pinned(&id2, true).unwrap();
        s.archive(&id2).unwrap();
        s.reopen(&id2).unwrap();
        assert!(!s.get(&id2).unwrap().pinned);
    }

    #[test]
    fn pinning_is_only_for_active_tasks() {
        let mut s = Store::in_memory();
        let id = s.add_manual("x", "", None);
        s.settle(&id).unwrap();
        assert!(s.set_pinned(&id, true).is_err());
    }

    #[test]
    fn every_section_sorts_by_last_activity() {
        let mut s = Store::in_memory();
        s.apply_remote(
            OnClose::Settle,
            &[
                remote(1, RemoteState::Open, t0() + Duration::hours(1)),
                remote(2, RemoteState::Open, t0() + Duration::hours(3)),
                remote(3, RemoteState::Open, t0() + Duration::hours(2)),
            ],
        );
        let ids: Vec<String> = s.tasks().iter().map(|t| t.id.clone()).collect();
        let order = |s: &Store| -> Vec<String> {
            s.sections().active.iter().map(|t| t.id.clone()).collect()
        };
        assert_eq!(
            order(&s),
            vec![ids[1].clone(), ids[2].clone(), ids[0].clone()]
        );
        // Settling and reopening does not move a task; qualifying activity does,
        // while an ignored updated_at bump leaves section order alone.
        s.settle(&ids[1]).unwrap();
        s.reopen(&ids[1]).unwrap();
        assert_eq!(
            order(&s),
            vec![ids[1].clone(), ids[2].clone(), ids[0].clone()]
        );
        s.apply_remote(
            OnClose::Settle,
            &[remote(1, RemoteState::Open, t0() + Duration::hours(4))],
        );
        assert_eq!(
            order(&s),
            vec![ids[1].clone(), ids[2].clone(), ids[0].clone()]
        );
        s.apply_remote(
            OnClose::Settle,
            &[with_activity(
                remote(1, RemoteState::Open, t0() + Duration::hours(5)),
                "Comment from @alice",
            )],
        );
        assert_eq!(
            order(&s),
            vec![ids[0].clone(), ids[1].clone(), ids[2].clone()]
        );
        // Settled sorts the same way.
        s.settle(&ids[0]).unwrap();
        s.settle(&ids[2]).unwrap();
        let settled: Vec<String> = s.sections().settled.iter().map(|t| t.id.clone()).collect();
        assert_eq!(settled, vec![ids[0].clone(), ids[2].clone()]);
    }

    #[test]
    fn store_refuses_to_delete_an_open_remote_item() {
        let mut s = Store::in_memory();
        let ev = s.apply_remote(OnClose::Settle, &[remote(1, RemoteState::Open, t0())]);
        assert!(matches!(ev.as_slice(), [SyncEvent::New { .. }]));
        let id = s.tasks()[0].id.clone();
        assert!(s.delete(&id).is_err());
        assert_eq!(s.settle(&id), Ok(true));
        assert!(s.delete(&id).is_err());
        s.apply_remote(OnClose::Settle, &[remote(1, RemoteState::Merged, t0())]);
        assert_eq!(s.delete(&id), Ok(true));
    }

    #[test]
    fn a_stale_open_item_can_be_archived_until_it_moves_again() {
        let mut s = Store::in_memory();
        s.apply_remote(OnClose::Settle, &[remote(1, RemoteState::Open, t0())]);
        let id = s.tasks()[0].id.clone();
        assert_eq!(s.archive(&id), Ok(true));
        assert_eq!(s.get(&id).unwrap().rung(), Rung::Archived);
        // No activity: stays archived, even after leaving the queries.
        let mut quiet = remote(1, RemoteState::Open, t0());
        quiet.r.in_queries = false;
        assert!(s.apply_remote(OnClose::Settle, &[quiet.clone()]).is_empty());
        assert!(s.apply_remote(OnClose::Settle, &[quiet]).is_empty());
        assert_eq!(s.get(&id).unwrap().rung(), Rung::Archived);
        // Still cannot delete while open.
        assert!(s.delete(&id).is_err());
        // Someone pushes: it comes back to the top of Active.
        let mut pushed = with_activity(
            remote(1, RemoteState::Open, t0() + Duration::minutes(1)),
            "New commit by @alice",
        );
        pushed.r.in_queries = false;
        let ev = s.apply_remote(OnClose::Settle, &[pushed]);
        assert!(matches!(ev.as_slice(), [SyncEvent::Woken { .. }]));
        let t = s.get(&id).unwrap();
        assert_eq!(t.rung(), Rung::Active);
        assert!(t.unseen);
    }

    #[test]
    fn a_review_requested_again_wakes_an_archived_task() {
        let mut s = Store::in_memory();
        s.apply_remote(OnClose::Settle, &[remote(1, RemoteState::Open, t0())]);
        let id = s.tasks()[0].id.clone();
        leave_queries(&mut s, 1, t0());
        s.archive(&id).unwrap();
        let ev = s.apply_remote(OnClose::Settle, &[remote(1, RemoteState::Open, t0())]);
        assert!(matches!(ev.as_slice(), [SyncEvent::Requested { .. }]));
        assert_eq!(s.get(&id).unwrap().rung(), Rung::Active);
    }

    #[test]
    fn closed_remote_item_settles_an_active_task() {
        let mut s = Store::in_memory();
        s.apply_remote(OnClose::Settle, &[remote(1, RemoteState::Open, t0())]);
        let id = s.tasks()[0].id.clone();
        s.set_pinned(&id, true).unwrap();
        let ev = s.apply_remote(OnClose::Settle, &[remote(1, RemoteState::Merged, t0())]);
        assert!(matches!(
            ev.as_slice(),
            [SyncEvent::Closed { merged: true, .. }]
        ));
        let t = s.get(&id).unwrap();
        assert_eq!(t.rung(), Rung::Settled);
        assert!(!t.pinned);
    }

    #[test]
    fn remote_activity_wakes_settled_and_archived_tasks() {
        let mut s = Store::in_memory();
        s.apply_remote(OnClose::Settle, &[remote(1, RemoteState::Open, t0())]);
        let id = s.tasks()[0].id.clone();
        s.settle(&id).unwrap();
        // A bare updated_at bump (such as your own comment or push, a bot, or
        // a label edit) without qualifying activity stays quiet.
        let ev = s.apply_remote(
            OnClose::Settle,
            &[remote(1, RemoteState::Open, t0() + Duration::seconds(30))],
        );
        assert!(ev.is_empty());
        assert_eq!(s.get(&id).unwrap().rung(), Rung::Settled);
        assert!(!s.get(&id).unwrap().unseen);

        // Qualifying activity wakes it into Active with the unread pip.
        let ev = s.apply_remote(
            OnClose::Settle,
            &[with_activity(
                remote(1, RemoteState::Open, t0() + Duration::minutes(1)),
                "Comment from @alice",
            )],
        );
        assert!(matches!(ev.as_slice(), [SyncEvent::Woken { .. }]));
        let t = s.get(&id).unwrap();
        assert_eq!(t.rung(), Rung::Active);
        assert!(t.unseen);

        // On an Active task that was marked read, qualifying activity lights
        // the unread pip again; non-qualifying bumps do not.
        s.mark_seen(&id);
        assert!(
            s.apply_remote(
                OnClose::Settle,
                &[remote(1, RemoteState::Open, t0() + Duration::seconds(70))],
            )
            .is_empty()
        );
        assert!(!s.get(&id).unwrap().unseen);
        let ev = s.apply_remote(
            OnClose::Settle,
            &[with_activity(
                remote(1, RemoteState::Open, t0() + Duration::seconds(80)),
                "Changes requested by @bob",
            )],
        );
        assert!(matches!(ev.as_slice(), [SyncEvent::Woken { .. }]));
        assert!(s.get(&id).unwrap().unseen);

        // Same timestamp without activity: no wake.
        s.settle(&id).unwrap();
        let ev = s.apply_remote(
            OnClose::Settle,
            &[remote(1, RemoteState::Open, t0() + Duration::seconds(80))],
        );
        assert!(ev.is_empty());
        assert_eq!(s.get(&id).unwrap().rung(), Rung::Settled);

        // An archived task comes back when the item is reopened.
        s.apply_remote(
            OnClose::Settle,
            &[remote(1, RemoteState::Closed, t0() + Duration::minutes(2))],
        );
        s.archive(&id).unwrap();
        let ev = s.apply_remote(
            OnClose::Settle,
            &[remote(1, RemoteState::Open, t0() + Duration::minutes(3))],
        );
        assert!(matches!(
            ev.as_slice(),
            [SyncEvent::ReopenedRemotely { .. }]
        ));
        assert_eq!(s.get(&id).unwrap().rung(), Rung::Active);
    }

    #[test]
    fn remotely_reopened_item_becomes_active_again() {
        let mut s = Store::in_memory();
        s.apply_remote(OnClose::Settle, &[remote(1, RemoteState::Open, t0())]);
        let id = s.tasks()[0].id.clone();
        s.apply_remote(OnClose::Settle, &[remote(1, RemoteState::Closed, t0())]);
        assert_eq!(s.get(&id).unwrap().rung(), Rung::Settled);
        let ev = s.apply_remote(
            OnClose::Settle,
            &[remote(1, RemoteState::Open, t0() + Duration::minutes(1))],
        );
        assert!(matches!(
            ev.as_slice(),
            [SyncEvent::ReopenedRemotely { .. }]
        ));
        assert_eq!(s.get(&id).unwrap().rung(), Rung::Active);
    }

    #[test]
    fn remote_reopen_keeps_the_pin_of_a_task_reopened_by_hand() {
        let mut s = Store::in_memory();
        s.apply_remote(OnClose::Settle, &[remote(1, RemoteState::Open, t0())]);
        let id = s.tasks()[0].id.clone();
        s.apply_remote(OnClose::Settle, &[remote(1, RemoteState::Closed, t0())]);
        s.reopen(&id).unwrap();
        s.set_pinned(&id, true).unwrap();
        let ev = s.apply_remote(
            OnClose::Settle,
            &[remote(1, RemoteState::Open, t0() + Duration::minutes(1))],
        );
        assert!(matches!(
            ev.as_slice(),
            [SyncEvent::ReopenedRemotely { .. }]
        ));
        let t = s.get(&id).unwrap();
        assert!(t.pinned);
        assert_eq!(t.rung(), Rung::Active);
        assert!(t.unseen);
    }

    #[test]
    fn unseen_only_counts_active_tasks_and_clears_on_settle() {
        let mut s = Store::in_memory();
        s.apply_remote(
            OnClose::Settle,
            &[
                remote(1, RemoteState::Open, t0()),
                remote(2, RemoteState::Open, t0()),
            ],
        );
        assert_eq!(s.count_unseen(), 2);
        let a = s.tasks()[0].id.clone();
        s.settle(&a).unwrap();
        assert!(!s.get(&a).unwrap().unseen);
        assert_eq!(s.count_unseen(), 1);
        s.apply_remote(OnClose::Settle, &[remote(2, RemoteState::Merged, t0())]);
        assert_eq!(s.count_unseen(), 0);
    }

    fn dropped(number: u64, updated: DateTime<Utc>) -> RemoteItem {
        let mut item = remote(number, RemoteState::Open, updated);
        item.r.in_queries = false;
        item
    }

    /// Drop an item from the queries for enough polls that it leaves them.
    fn leave_queries(s: &mut Store, number: u64, updated: DateTime<Utc>) -> Vec<SyncEvent> {
        let mut ev = Vec::new();
        for _ in 0..QUERY_MISSES_TO_LEAVE {
            ev = s.apply_remote(OnClose::Settle, &[dropped(number, updated)]);
        }
        ev
    }

    #[test]
    fn a_short_gap_in_the_queries_changes_nothing() {
        let mut s = Store::in_memory();
        s.apply_remote(OnClose::Settle, &[remote(1, RemoteState::Open, t0())]);
        let id = s.tasks()[0].id.clone();
        s.mark_seen(&id);
        for _ in 1..QUERY_MISSES_TO_LEAVE {
            assert!(
                s.apply_remote(OnClose::Settle, &[dropped(1, t0())])
                    .is_empty()
            );
        }
        assert!(
            s.apply_remote(OnClose::Settle, &[remote(1, RemoteState::Open, t0())])
                .is_empty()
        );
        let t = s.get(&id).unwrap();
        assert_eq!(t.rung(), Rung::Active);
        assert!(!t.unseen);
        // The count starts again once the search returns the item.
        let ev = leave_queries(&mut s, 1, t0());
        assert!(matches!(ev.as_slice(), [SyncEvent::Released { .. }]));
    }

    #[test]
    fn a_settled_task_stays_quiet_through_a_short_gap() {
        let mut s = Store::in_memory();
        s.apply_remote(OnClose::Settle, &[remote(1, RemoteState::Open, t0())]);
        let id = s.tasks()[0].id.clone();
        s.settle(&id).unwrap();
        s.apply_remote(OnClose::Settle, &[dropped(1, t0())]);
        assert!(
            s.apply_remote(OnClose::Settle, &[remote(1, RemoteState::Open, t0())])
                .is_empty()
        );
        let t = s.get(&id).unwrap();
        assert_eq!(t.rung(), Rung::Settled);
        assert!(!t.unseen);
    }

    #[test]
    fn leaving_the_queries_settles_an_active_task_once() {
        let mut s = Store::in_memory();
        s.apply_remote(OnClose::Settle, &[remote(1, RemoteState::Open, t0())]);
        let id = s.tasks()[0].id.clone();
        // You reviewed it: the review request is gone, the PR is still open.
        let ev = leave_queries(&mut s, 1, t0());
        assert!(matches!(ev.as_slice(), [SyncEvent::Released { .. }]));
        assert_eq!(s.get(&id).unwrap().rung(), Rung::Settled);
        // Still out of the queries, no activity: nothing happens.
        assert!(
            s.apply_remote(OnClose::Settle, &[dropped(1, t0())])
                .is_empty()
        );
        // The author pushes: it wakes, and stays awake on the next poll.
        let ev = s.apply_remote(
            OnClose::Settle,
            &[with_activity(
                dropped(1, t0() + Duration::minutes(1)),
                "New commit by @alice",
            )],
        );
        assert!(matches!(ev.as_slice(), [SyncEvent::Woken { .. }]));
        assert!(
            s.apply_remote(OnClose::Settle, &[dropped(1, t0() + Duration::minutes(1))])
                .is_empty()
        );
        assert_eq!(s.get(&id).unwrap().rung(), Rung::Active);
    }

    #[test]
    fn re_entering_the_queries_wakes_a_settled_task() {
        let mut s = Store::in_memory();
        s.apply_remote(OnClose::Settle, &[remote(1, RemoteState::Open, t0())]);
        let id = s.tasks()[0].id.clone();
        s.set_checks(&id, checks(0, MergeState::Clean, t0()));
        leave_queries(&mut s, 1, t0());
        assert_eq!(s.get(&id).unwrap().rung(), Rung::Settled);
        // Review requested again: wakes and marks checks stale for refresh.
        let ev = s.apply_remote(OnClose::Settle, &[remote(1, RemoteState::Open, t0())]);
        assert!(matches!(ev.as_slice(), [SyncEvent::Requested { .. }]));
        let t = s.get(&id).unwrap();
        assert_eq!(t.rung(), Rung::Active);
        assert!(t.unseen);
        assert_eq!(
            t.remote().unwrap().checks.as_ref().unwrap().checked_at,
            DateTime::<Utc>::MIN_UTC
        );
    }

    #[test]
    fn leaving_the_queries_leaves_pinned_tasks_alone() {
        let mut s = Store::in_memory();
        s.apply_remote(OnClose::Settle, &[remote(1, RemoteState::Open, t0())]);
        let id = s.tasks()[0].id.clone();
        s.set_pinned(&id, true).unwrap();
        assert!(leave_queries(&mut s, 1, t0()).is_empty());
        assert_eq!(s.get(&id).unwrap().rung(), Rung::Active);
        assert!(s.get(&id).unwrap().pinned);
    }

    #[test]
    fn stale_tasks_are_the_unpinned_ones_without_recent_activity() {
        let mut s = Store::in_memory();
        let now = Utc::now();
        let cutoff = now - Duration::days(365);
        let old = now - Duration::days(400);
        s.apply_remote(
            OnClose::Settle,
            &[
                remote(1, RemoteState::Open, old),
                remote(2, RemoteState::Open, now - Duration::days(1)),
                remote(3, RemoteState::Open, old),
                remote(4, RemoteState::Open, old),
            ],
        );
        let ids: Vec<String> = s.tasks().iter().map(|t| t.id.clone()).collect();
        s.set_pinned(&ids[2], true).unwrap();
        s.archive(&ids[3]).unwrap();
        let fresh_manual = s.add_manual("today", "", None);
        let stale = s.stale_ids(cutoff);
        assert_eq!(stale, vec![ids[0].clone()]);
        // An ignored self-push still bumps remote_updated_at, keeping an old
        // PR out of the 1-year archive list even when activity_at stays old.
        s.apply_remote(
            OnClose::Settle,
            &[remote(1, RemoteState::Open, now - Duration::days(1))],
        );
        assert!(s.stale_ids(cutoff).is_empty());
        let mut s2 = Store::in_memory();
        s2.apply_remote(OnClose::Settle, &[remote(1, RemoteState::Open, old)]);
        let stale2 = s2.stale_ids(cutoff);
        assert_eq!(s2.archive_many(&stale2), 1);
        assert_eq!(s2.get(&stale2[0]).unwrap().rung(), Rung::Archived);
        assert_eq!(s.get(&ids[1]).unwrap().rung(), Rung::Active);
        assert!(s.get(&ids[2]).unwrap().pinned);
        assert_eq!(s.get(&fresh_manual).unwrap().rung(), Rung::Active);
        // Archiving the same set again changes nothing.
        assert_eq!(s2.archive_many(&stale2), 0);
    }

    #[test]
    fn on_close_archive_sends_closed_items_to_the_archive() {
        let mut s = Store::in_memory();
        s.apply_remote(
            OnClose::Archive,
            &[
                remote(1, RemoteState::Open, t0()),
                remote(2, RemoteState::Open, t0()),
            ],
        );
        let ids: Vec<String> = s.tasks().iter().map(|t| t.id.clone()).collect();
        s.set_pinned(&ids[0], true).unwrap();
        s.settle(&ids[1]).unwrap();
        let ev = s.apply_remote(
            OnClose::Archive,
            &[
                remote(1, RemoteState::Merged, t0()),
                remote(2, RemoteState::Closed, t0()),
            ],
        );
        assert_eq!(ev.len(), 2);
        for id in &ids {
            let t = s.get(id).unwrap();
            assert_eq!(t.rung(), Rung::Archived);
            assert!(!t.pinned);
        }
        // Reopened remotely: back to Active, like any archived task.
        s.apply_remote(
            OnClose::Archive,
            &[remote(2, RemoteState::Open, t0() + Duration::minutes(1))],
        );
        assert_eq!(s.get(&ids[1]).unwrap().rung(), Rung::Active);
    }

    #[test]
    fn search_matches_title_owner_repo_and_number() {
        let mut s = Store::in_memory();
        let mut item = remote(989, RemoteState::Open, t0());
        item.title = "Give sidebar tasks one ladder".into();
        s.apply_remote(OnClose::Settle, &[item]);
        let note = s.add_manual("Write the README", "", None);
        let pr = s.tasks()[0].clone();
        let note = s.get(&note).unwrap().clone();
        assert!(pr.matches("ladder"));
        assert!(pr.matches("Octo"));
        assert!(pr.matches("cat 989"));
        assert!(pr.matches("#989"));
        assert!(!pr.matches("98"));
        assert!(!pr.matches("readme"));
        assert!(note.matches("readme"));
        assert!(!note.matches("octo"));
        assert!(pr.matches(""));
    }

    fn checks(pending: u32, merge: MergeState, at: DateTime<Utc>) -> Checks {
        Checks {
            passed: 3,
            failed: 0,
            pending,
            total: 3 + pending,
            merge,
            head_sha: "abc".into(),
            checked_at: at,
        }
    }

    #[test]
    fn check_state_survives_a_sync_and_is_fetched_only_when_due() {
        let mut s = Store::in_memory();
        let now = t0() + Duration::hours(1);
        s.apply_remote(OnClose::Settle, &[remote(1, RemoteState::Open, t0())]);
        let id = s.tasks()[0].id.clone();
        // Missing: due.
        assert_eq!(s.checks_due(Provider::GitHub, "github.com", now).len(), 1);
        assert!(s.set_checks(&id, checks(0, MergeState::Clean, now)));
        assert!(!s.set_checks(&id, checks(0, MergeState::Clean, now)));
        // Fresh and settled: not due, and a sync keeps it.
        assert!(s.checks_due(Provider::GitHub, "github.com", now).is_empty());
        s.apply_remote(OnClose::Settle, &[remote(1, RemoteState::Open, t0())]);
        assert!(s.get(&id).unwrap().remote().unwrap().checks.is_some());
        // The PR moved after the check: due again.
        s.apply_remote(
            OnClose::Settle,
            &[remote(1, RemoteState::Open, now + Duration::minutes(1))],
        );
        assert_eq!(
            s.checks_due(Provider::GitHub, "github.com", now + Duration::minutes(2))
                .len(),
            1
        );
        // Pending results are polled until they settle.
        s.set_checks(
            &id,
            checks(2, MergeState::Clean, now + Duration::minutes(2)),
        );
        assert_eq!(
            s.checks_due(Provider::GitHub, "github.com", now + Duration::minutes(3))
                .len(),
            1
        );
        s.set_checks(
            &id,
            checks(0, MergeState::Clean, now + Duration::minutes(3)),
        );
        assert!(
            s.checks_due(Provider::GitHub, "github.com", now + Duration::minutes(4))
                .is_empty()
        );
        // Old results are refreshed.
        assert_eq!(
            s.checks_due(Provider::GitHub, "github.com", now + Duration::hours(2))
                .len(),
            1
        );
        // Other hosts and closed PRs are never due.
        assert!(
            s.checks_due(Provider::Forgejo, "codeberg.org", now + Duration::hours(2))
                .is_empty()
        );
        s.apply_remote(
            OnClose::Settle,
            &[remote(1, RemoteState::Merged, now + Duration::hours(2))],
        );
        assert!(
            s.checks_due(Provider::GitHub, "github.com", now + Duration::hours(3))
                .is_empty()
        );
    }

    #[test]
    fn only_active_tasks_have_their_checks_polled() {
        let mut s = Store::in_memory();
        let now = Utc::now();
        s.apply_remote(OnClose::Settle, &[remote(1, RemoteState::Open, t0())]);
        let id = s.tasks()[0].id.clone();
        s.set_checks(&id, checks(0, MergeState::Clean, now - Duration::hours(2)));
        assert_eq!(s.checks_due(Provider::GitHub, "github.com", now).len(), 1);
        s.settle(&id).unwrap();
        assert!(s.checks_due(Provider::GitHub, "github.com", now).is_empty());
        s.archive(&id).unwrap();
        assert!(s.checks_due(Provider::GitHub, "github.com", now).is_empty());
        // Coming back makes it due at once, even with a fresh result.
        s.reopen(&id).unwrap();
        s.set_checks(&id, checks(0, MergeState::Clean, now));
        s.settle(&id).unwrap();
        s.reopen(&id).unwrap();
        assert_eq!(s.checks_due(Provider::GitHub, "github.com", now).len(), 1);
    }

    #[test]
    fn mark_all_seen_clears_every_marker() {
        let mut s = Store::in_memory();
        s.apply_remote(
            OnClose::Settle,
            &[
                remote(1, RemoteState::Open, t0()),
                remote(2, RemoteState::Open, t0()),
            ],
        );
        assert_eq!(s.count_unseen(), 2);
        assert_eq!(s.mark_all_seen(), 2);
        assert_eq!(s.count_unseen(), 0);
        assert_eq!(s.mark_all_seen(), 0);
    }

    #[test]
    fn untracked_closed_items_are_ignored() {
        let mut s = Store::in_memory();
        let ev = s.apply_remote(OnClose::Settle, &[remote(9, RemoteState::Closed, t0())]);
        assert!(ev.is_empty());
        assert!(s.tasks().is_empty());
    }

    #[test]
    fn user_rename_survives_sync_until_remote_title_changes() {
        let mut s = Store::in_memory();
        s.apply_remote(OnClose::Settle, &[remote(1, RemoteState::Open, t0())]);
        let id = s.tasks()[0].id.clone();
        s.rename(&id, "My name").unwrap();
        s.apply_remote(OnClose::Settle, &[remote(1, RemoteState::Open, t0())]);
        assert_eq!(s.get(&id).unwrap().title, "My name");
        let mut item = remote(1, RemoteState::Open, t0());
        item.title = "Renamed upstream".into();
        s.apply_remote(OnClose::Settle, &[item]);
        assert_eq!(s.get(&id).unwrap().title, "My name");
        assert_eq!(
            s.get(&id).unwrap().remote_title.as_deref(),
            Some("Renamed upstream")
        );
    }

    #[test]
    fn roundtrips_through_json() {
        let mut s = Store::in_memory();
        s.add_manual("m", "notes", Some("https://example.com".into()));
        s.apply_remote(OnClose::Settle, &[remote(1, RemoteState::Open, t0())]);
        let text = serde_json::to_string(&s.data).unwrap();
        let back: StoreData = serde_json::from_str(&text).unwrap();
        assert_eq!(back.tasks, s.data.tasks);
    }
}
