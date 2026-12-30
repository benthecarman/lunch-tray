//! The GitHub sync: one pass over the configured searches. The
//! caller decides when to run a pass and where the store lives, through
//! `SyncHost`.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::activity::{
    ActivityActor, ActivityComment, ActivityCommit, ActivityDetail, ActivityFilter, ActivityReview,
    evaluate_activity,
};
use crate::http::{Request, Response, StatusError, Transport, Unreachable, is_transient};
use crate::is_excluded;
use crate::model::{
    Checks, MergeState, OnClose, Provider, QUERY_MISSES_TO_LEAVE, RemoteItem, RemoteKind,
    RemoteRef, RemoteState, Store, SyncEvent, TaskState,
};

const USER_AGENT: &str = concat!("lunch-tray/", env!("CARGO_PKG_VERSION"));
const MAX_PAGES: usize = 5;
/// Pull requests per GraphQL request. GitHub gives a query about ten
/// seconds; bigger batches across many repositories time out with a 502.
const GRAPHQL_BATCH: usize = 15;
/// Targets per Stage-2 activity detail GraphQL request.
const ACTIVITY_BATCH: usize = 10;
/// Maximum GraphQL requests per `fetch_activity` call, so a batch failure
/// never exhausts Cloudflare Workers' 50-subrequest Free-plan limit.
const MAX_ACTIVITY_REQUESTS: usize = 4;
/// Tries per request when the first fails in a way that may pass.
const ATTEMPTS: usize = 2;

/// Result of a Stage-2 batched activity fetch.
#[derive(Clone, Debug, Default)]
pub struct ActivityBatch {
    pub details: HashMap<String, ActivityDetail>,
    /// Keys confirmed missing (`NOT_FOUND`) on the forge.
    pub missing: HashSet<String>,
    /// Authenticated user's login (`viewer { login }`), when resolved.
    pub viewer_login: Option<String>,
}

#[async_trait(?Send)]
pub trait Forge {
    fn provider(&self) -> Provider;
    fn host(&self) -> String;
    /// Every open item that matches the configured queries.
    async fn fetch_open(&self) -> Result<Vec<RemoteItem>>;
    /// One item by number, whatever its state.
    async fn fetch_one(&self, owner: &str, repo: &str, number: u64) -> Result<RemoteItem>;
    /// Repository patterns to ignore.
    fn exclude(&self) -> &[String];
    /// True when the host's quota is nearly spent; optional work waits.
    fn quota_low(&self) -> bool {
        false
    }
    /// What the host said about its rate limits, to keep across restarts.
    fn limits(&self) -> Limits {
        Limits::default()
    }
    /// Take back limits from an earlier `limits()`.
    fn restore_limits(&self, _limits: Limits) {}
    /// CI and merge state for these open pull requests. Items the forge
    /// cannot answer for are simply left out.
    async fn fetch_checks(&self, prs: &[RemoteRef]) -> Result<Vec<(String, Checks)>>;
    /// Stage-2 activity details (comments, reviews, review threads, commits)
    /// for items whose `updatedAt` or head SHA moved since the last poll.
    /// `need_viewer` asks the forge to include `viewer { login }` when no
    /// explicit `self_login` override is configured.
    async fn fetch_activity(&self, items: &[RemoteRef], need_viewer: bool)
    -> Result<ActivityBatch>;
}

/// Count CI contexts as passed, failed, and pending, plus the total.
/// Skipped, neutral, and cancelled jobs are left out of the total.
fn tally(states: impl IntoIterator<Item = CheckOutcome>) -> (u32, u32, u32, u32) {
    let (mut passed, mut failed, mut pending) = (0, 0, 0);
    for s in states {
        match s {
            CheckOutcome::Passed => passed += 1,
            CheckOutcome::Failed => failed += 1,
            CheckOutcome::Pending => pending += 1,
            CheckOutcome::Skipped => {}
        }
    }
    (passed, failed, pending, passed + failed + pending)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CheckOutcome {
    Passed,
    Failed,
    Pending,
    /// Skipped, neutral, or cancelled.
    Skipped,
}

/// One HTTP client per account, keeping GitHub's ETags and rate limits.
pub struct Http {
    transport: Box<dyn Transport>,
    /// ETag and body of the last answer per GET URL. A matching `304`
    /// costs nothing against GitHub's rate limit.
    etags: Mutex<HashMap<String, (String, String)>>,
    /// GitHub's own count per quota, read from the latest answer's headers.
    quotas: Mutex<HashMap<String, Quota>>,
    /// Set when the host said to stop; nothing is sent before it.
    paused_until: Mutex<Option<DateTime<Utc>>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Quota {
    limit: u64,
    remaining: u64,
    reset: DateTime<Utc>,
}

/// A host's rate limits as last heard: the quota per resource, and when
/// it said to stop until. Held in memory; the Worker, which restarts often,
/// saves it between passes.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Limits {
    #[serde(default)]
    quotas: HashMap<String, Quota>,
    #[serde(default)]
    paused_until: Option<DateTime<Utc>>,
}

/// GitHub's rate-limit headers, when present.
fn parse_quota(resp: &Response) -> Option<(String, Quota)> {
    let get = |k: &str| resp.header(k);
    let resource = get("x-ratelimit-resource").unwrap_or("core").to_string();
    let limit: u64 = get("x-ratelimit-limit")?.parse().ok()?;
    let remaining: u64 = get("x-ratelimit-remaining")?.parse().ok()?;
    let reset: i64 = get("x-ratelimit-reset")?.parse().ok()?;
    let reset = DateTime::from_timestamp(reset, 0)?;
    Some((
        resource,
        Quota {
            limit,
            remaining,
            reset,
        },
    ))
}

impl Http {
    pub fn new(transport: Box<dyn Transport>) -> Self {
        Http {
            transport,
            etags: Mutex::new(HashMap::new()),
            quotas: Mutex::new(HashMap::new()),
            paused_until: Mutex::new(None),
        }
    }

    /// True while the host asked us to back off.
    fn paused(&self) -> Option<DateTime<Utc>> {
        let mut p = self.paused_until.lock().unwrap_or_else(|e| e.into_inner());
        match *p {
            Some(until) if until > Utc::now() => Some(until),
            Some(_) => {
                *p = None;
                None
            }
            None => None,
        }
    }

    fn limits(&self) -> Limits {
        Limits {
            quotas: self
                .quotas
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone(),
            paused_until: self.paused(),
        }
    }

    fn restore_limits(&self, limits: Limits) {
        *self.quotas.lock().unwrap_or_else(|e| e.into_inner()) = limits.quotas;
        *self.paused_until.lock().unwrap_or_else(|e| e.into_inner()) = limits.paused_until;
    }

    fn pause_until(&self, until: DateTime<Utc>) {
        *self.paused_until.lock().unwrap_or_else(|e| e.into_inner()) = Some(until);
    }

    /// Reset timestamp of the `graphql` quota if GitHub already reported one
    /// in the future; otherwise `None`.
    fn graphql_reset(&self) -> Option<DateTime<Utc>> {
        let now = Utc::now();
        self.quotas
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get("graphql")
            .filter(|q| q.reset > now)
            .map(|q| q.reset)
    }

    /// True when any quota is in its last tenth. Background work waits
    /// for the reset so the searches that keep the list current still fit.
    fn quota_low(&self) -> bool {
        let now = Utc::now();
        self.quotas
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .any(|q| q.reset > now && q.remaining * 10 < q.limit)
    }

    /// GET `url` with `headers` and decode JSON.
    async fn get_json<T: serde::de::DeserializeOwned>(
        &self,
        url: &str,
        headers: &[(&str, String)],
    ) -> Result<T> {
        self.request_json(url, headers, None).await
    }

    /// POST a JSON body and decode the JSON reply.
    async fn post_json<T: serde::de::DeserializeOwned>(
        &self,
        url: &str,
        headers: &[(&str, String)],
        body: &serde_json::Value,
    ) -> Result<T> {
        self.request_json(url, headers, Some(body)).await
    }

    async fn request_json<T: serde::de::DeserializeOwned>(
        &self,
        url: &str,
        headers: &[(&str, String)],
        body: Option<&serde_json::Value>,
    ) -> Result<T> {
        if let Some(until) = self.paused() {
            bail!(
                "rate limited until {}",
                until.with_timezone(&chrono::Local).format("%H:%M")
            );
        }
        let method = if body.is_some() { "POST" } else { "GET" };
        let cached = if body.is_none() {
            self.etags
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(url)
                .cloned()
        } else {
            None
        };
        let mut req_headers: Vec<(String, String)> = headers
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect();
        req_headers.push(("User-Agent".into(), USER_AGENT.into()));
        if let Some((etag, _)) = &cached {
            req_headers.push(("If-None-Match".into(), etag.clone()));
        }
        if body.is_some() {
            req_headers.push(("Content-Type".into(), "application/json".into()));
        }
        let req = Request {
            method,
            url: url.to_string(),
            headers: req_headers,
            body: body.map(|b| b.to_string()),
        };
        // Every request here only reads, so a second try is safe. One is
        // enough to get past most of GitHub's and Cloudflare's hiccups
        // without using much of the Worker's subrequest budget.
        let mut tries = 0;
        let resp = loop {
            tries += 1;
            let sent = self.transport.send(req.clone()).await;
            let transient = match &sent {
                Ok(r) => StatusError(r.status).is_transient(),
                Err(_) => true,
            };
            if transient && tries < ATTEMPTS {
                match &sent {
                    Ok(r) => log::info!("{method} {url}: {}, trying again", r.status),
                    Err(e) => log::info!("{method} {url}: {e:#}, trying again"),
                }
                continue;
            }
            break sent
                .map_err(|e| e.context(Unreachable))
                .with_context(|| format!("{method} {url}"))?;
        };
        let status = resp.status;
        if let Some((resource, quota)) = parse_quota(&resp) {
            log::trace!("{resource} quota: {}/{}", quota.remaining, quota.limit);
            self.quotas
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(resource, quota);
        }
        if status == 304
            && let Some((_, text)) = cached
        {
            log::debug!("unchanged: {url}");
            return serde_json::from_str::<T>(&text).with_context(|| format!("decode {url}"));
        }
        if status == 403 || status == 429 {
            // GitHub says 403 for its primary limit and 403 or 429 for
            // the secondary one, with a Retry-After. Stop until then.
            let retry_after = resp
                .header("retry-after")
                .and_then(|v| v.parse::<i64>().ok());
            let exhausted = parse_quota(&resp)
                .filter(|(_, q)| q.remaining == 0)
                .map(|(_, q)| q.reset);
            let message = serde_json::from_str::<serde_json::Value>(&resp.body)
                .ok()
                .and_then(|v| v.get("message").and_then(|m| m.as_str()).map(String::from))
                .unwrap_or_default();
            let until = match (retry_after, exhausted) {
                (Some(secs), _) => Some(Utc::now() + chrono::Duration::seconds(secs.max(1))),
                (None, Some(reset)) => Some(reset),
                (None, None) if message.to_lowercase().contains("rate limit") => {
                    Some(Utc::now() + chrono::Duration::seconds(60))
                }
                _ => None,
            };
            if let Some(until) = until {
                log::warn!("{method} {url}: {status}, backing off until {until}: {message}");
                self.pause_until(until);
                bail!(
                    "rate limited until {}",
                    until.with_timezone(&chrono::Local).format("%H:%M")
                );
            }
            return Err(StatusError(status)).with_context(|| format!("{method} {url}: {message}"));
        }
        if status >= 400 {
            return Err(StatusError(status)).with_context(|| format!("{method} {url}"));
        }
        if body.is_none()
            && let Some(etag) = resp.header("etag")
        {
            self.etags
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(url.to_string(), (etag.to_string(), resp.body.clone()));
        }
        serde_json::from_str::<T>(&resp.body).with_context(|| format!("decode {url}"))
    }
}

fn parse_time(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s)
        .map(|d| d.with_timezone(&Utc))
        .unwrap_or_else(|_| Utc::now())
}

// ----- GitHub ---------------------------------------------------------------

pub struct GitHub {
    api_url: String,
    host: String,
    token: String,
    queries: Vec<String>,
    exclude: Vec<String>,
    http: Http,
}

impl GitHub {
    /// The GraphQL endpoint next to the REST one.
    fn graphql_url(&self) -> String {
        match self.api_url.strip_suffix("/api/v3") {
            Some(base) => format!("{base}/api/graphql"),
            None => format!("{}/graphql", self.api_url),
        }
    }

    async fn checks_batch(&self, batch: &[RemoteRef]) -> Result<Vec<(String, Checks)>> {
        let mut query = String::from("query {");
        for (i, r) in batch.iter().enumerate() {
            query.push_str(&format!(
                " p{i}: repository(owner: {owner}, name: {repo}) {{ pullRequest(number: {n}) {{ ...pr }} }}",
                owner = serde_json::to_string(&r.owner)?,
                repo = serde_json::to_string(&r.repo)?,
                n = r.number
            ));
        }
        query.push_str(
            " } fragment pr on PullRequest { headRefOid mergeable mergeStateStatus \
             commits(last: 1) { nodes { commit { statusCheckRollup { state \
             contexts(first: 100) { nodes { __typename \
             ... on CheckRun { databaseId name status conclusion startedAt completedAt \
             checkSuite { workflowRun { databaseId workflow { name } } } } \
             ... on StatusContext { context state createdAt } } } } } } } }",
        );
        let reply: GqlReply = self
            .http
            .post_json(
                &self.graphql_url(),
                &[("Authorization", format!("Bearer {}", self.token))],
                &serde_json::json!({ "query": query }),
            )
            .await?;
        if let Some(errors) = &reply.errors {
            for e in errors {
                log::debug!("graphql: {}", e.message);
            }
        }
        let mut out = Vec::new();
        let Some(data) = reply.data else {
            bail!("graphql reply carried no data");
        };
        let now = Utc::now();
        for (i, r) in batch.iter().enumerate() {
            let node = data
                .get(format!("p{i}"))
                .and_then(|v| v.get("pullRequest"))
                .cloned()
                .filter(|v| !v.is_null());
            let Some(node) = node else {
                continue;
            };
            match serde_json::from_value::<GqlPr>(node) {
                Ok(pr) => out.push((r.key(), pr.into_checks(now))),
                Err(e) => log::warn!("checks for {}: {e}", r.label()),
            }
        }
        Ok(out)
    }

    async fn activity_batch(
        &self,
        batch: &[RemoteRef],
        need_viewer: bool,
    ) -> Result<ActivityBatch> {
        // Group targets by repository so same-repo items share one lookup.
        let mut repo_order: Vec<(&str, &str)> = Vec::new();
        let mut repo_members: HashMap<(&str, &str), Vec<(usize, &RemoteRef)>> = HashMap::new();
        for (i, r) in batch.iter().enumerate() {
            let repo_key = (r.owner.as_str(), r.repo.as_str());
            if !repo_members.contains_key(&repo_key) {
                repo_order.push(repo_key);
            }
            repo_members.entry(repo_key).or_default().push((i, r));
        }

        let mut has_pr = false;
        let mut has_issue = false;
        let mut query = String::from("query {");
        if need_viewer {
            query.push_str(" viewer { login }");
        }
        for (ri, (owner, repo)) in repo_order.iter().enumerate() {
            query.push_str(&format!(
                " r{ri}: repository(owner: {owner}, name: {repo}) {{",
                owner = serde_json::to_string(owner)?,
                repo = serde_json::to_string(repo)?,
            ));
            for (i, r) in &repo_members[&(*owner, *repo)] {
                match r.kind {
                    RemoteKind::PullRequest => {
                        has_pr = true;
                        query.push_str(&format!(
                            " d{i}: pullRequest(number: {}) {{ ...prActivity }}",
                            r.number
                        ));
                    }
                    RemoteKind::Issue => {
                        has_issue = true;
                        query.push_str(&format!(
                            " d{i}: issue(number: {}) {{ ...issueActivity }}",
                            r.number
                        ));
                    }
                }
            }
            query.push_str(" }");
        }
        query.push_str(" }");
        if has_pr {
            query.push_str(
                " fragment prActivity on PullRequest { updatedAt headRefOid \
                 comments(last: 10) { nodes { id createdAt author { __typename login } } } \
                 reviews(last: 15) { nodes { state submittedAt author { __typename login } \
                 comments(last: 10) { nodes { id createdAt author { __typename login } } } } } \
                 reviewThreads(last: 15) { nodes { comments(last: 5) { \
                 nodes { id createdAt author { __typename login } } } } } \
                 commits(last: 5) { nodes { commit { oid committedDate \
                 author { name email user { __typename login } } \
                 committer { email user { __typename login } } } } } }",
            );
        }
        if has_issue {
            query.push_str(
                " fragment issueActivity on Issue { updatedAt \
                 comments(last: 10) { nodes { id createdAt author { __typename login } } } }",
            );
        }

        let reply: GqlReply = self
            .http
            .post_json(
                &self.graphql_url(),
                &[("Authorization", format!("Bearer {}", self.token))],
                &serde_json::json!({ "query": query }),
            )
            .await?;
        let errors = reply.errors.unwrap_or_default();
        for e in &errors {
            log::warn!("activity graphql: {}", e.message);
            if e.error_type.as_deref() == Some("RATE_LIMITED") {
                let until = self
                    .http
                    .graphql_reset()
                    .unwrap_or_else(|| Utc::now() + chrono::Duration::seconds(60));
                self.http.pause_until(until);
                bail!("rate limited by GraphQL: {}", e.message);
            }
        }
        let has_unscoped_error = errors.iter().any(|e| {
            e.path
                .as_deref()
                .is_none_or(<[serde_json::Value]>::is_empty)
        });
        let Some(serde_json::Value::Object(mut data)) = reply.data else {
            bail!("activity graphql reply carried no data");
        };

        let mut out = ActivityBatch::default();
        if let Some(login) = data
            .get("viewer")
            .and_then(|v| v.get("login"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            out.viewer_login = Some(login.to_ascii_lowercase());
        }

        for (ri, (owner, repo)) in repo_order.iter().enumerate() {
            let repo_alias = format!("r{ri}");
            let mut repo_obj = match data.remove(&repo_alias) {
                Some(serde_json::Value::Object(map)) => Some(map),
                _ => None,
            };
            for (i, r) in &repo_members[&(*owner, *repo)] {
                let member_alias = format!("d{i}");
                let matching_errors: Vec<&GqlError> = errors
                    .iter()
                    .filter(|e| error_matches_target(e, &repo_alias, &member_alias))
                    .collect();
                let node = repo_obj
                    .as_mut()
                    .and_then(|map| map.remove(&member_alias))
                    .filter(|v| !v.is_null());
                let Some(node) = node else {
                    // Only confirm missing on an explicit NOT_FOUND error for
                    // this target (with no unscoped error). Any other null
                    // reply stays out of `details` and `missing` so it defers.
                    let confirmed_missing = !has_unscoped_error
                        && !matching_errors.is_empty()
                        && matching_errors
                            .iter()
                            .all(|e| e.error_type.as_deref() == Some("NOT_FOUND"));
                    if confirmed_missing {
                        out.missing.insert(r.key());
                    }
                    continue;
                };
                // A partial GraphQL error on a nested field (or an unscoped
                // error) means the detail may be incomplete; defer and retry.
                if has_unscoped_error || !matching_errors.is_empty() {
                    continue;
                }
                match r.kind {
                    RemoteKind::PullRequest => {
                        match serde_json::from_value::<GqlPrActivity>(node) {
                            Ok(pr) => match pr.into_detail() {
                                Some(detail) => {
                                    out.details.insert(r.key(), detail);
                                }
                                None => {
                                    log::warn!("activity for {}: incomplete PR detail", r.label())
                                }
                            },
                            Err(e) => log::warn!("activity for {}: {e}", r.label()),
                        }
                    }
                    RemoteKind::Issue => match serde_json::from_value::<GqlIssueActivity>(node) {
                        Ok(issue) => match issue.into_detail() {
                            Some(detail) => {
                                out.details.insert(r.key(), detail);
                            }
                            None => {
                                log::warn!("activity for {}: incomplete issue detail", r.label())
                            }
                        },
                        Err(e) => log::warn!("activity for {}: {e}", r.label()),
                    },
                }
            }
        }
        Ok(out)
    }

    pub fn new(
        api_url: &str,
        token: String,
        queries: Vec<String>,
        exclude: Vec<String>,
        transport: Box<dyn Transport>,
    ) -> Self {
        GitHub {
            api_url: api_url.trim_end_matches('/').to_string(),
            host: github_host(api_url),
            token,
            queries,
            exclude,
            http: Http::new(transport),
        }
    }

    async fn get<T: serde::de::DeserializeOwned>(&self, url: &str) -> Result<T> {
        self.http
            .get_json(
                url,
                &[
                    ("Authorization", format!("Bearer {}", self.token)),
                    ("Accept", "application/vnd.github+json".to_string()),
                    ("X-GitHub-Api-Version", "2022-11-28".to_string()),
                ],
            )
            .await
    }

    fn convert(&self, it: GhIssue) -> Option<RemoteItem> {
        // repository_url looks like https://api.github.com/repos/owner/repo
        let mut parts = it.repository_url.rsplit('/');
        let repo = parts.next()?.to_string();
        let owner = parts.next()?.to_string();
        let (kind, state) = match &it.pull_request {
            Some(pr) => (
                RemoteKind::PullRequest,
                if it.state == "open" {
                    RemoteState::Open
                } else if pr.merged_at.is_some() {
                    RemoteState::Merged
                } else {
                    RemoteState::Closed
                },
            ),
            None => (
                RemoteKind::Issue,
                if it.state == "open" {
                    RemoteState::Open
                } else {
                    RemoteState::Closed
                },
            ),
        };
        Some(RemoteItem {
            r: RemoteRef {
                provider: Provider::GitHub,
                host: self.host.clone(),
                owner,
                repo,
                number: it.number,
                kind,
                url: it.html_url,
                author: it.user.map(|u| u.login).unwrap_or_default(),
                state,
                draft: it.draft,
                remote_updated_at: parse_time(&it.updated_at),
                in_queries: true,
                query_misses: 0,
                checks: None,
                head_sha: None,
                activity_at: None,
            },
            title: it.title,
            activity: None,
            activity_deferred: false,
        })
    }
}

impl GitHub {
    fn convert_node(&self, node: GqlSearchNode) -> Option<RemoteItem> {
        let (kind, state, draft, head_sha, c) = match node {
            GqlSearchNode::PullRequest {
                is_draft,
                head_ref_oid,
                common,
            } => {
                let state = match common.state.as_str() {
                    "OPEN" => RemoteState::Open,
                    "MERGED" => RemoteState::Merged,
                    _ => RemoteState::Closed,
                };
                (
                    RemoteKind::PullRequest,
                    state,
                    is_draft,
                    head_ref_oid,
                    common,
                )
            }
            GqlSearchNode::Issue { common } => {
                let state = if common.state == "OPEN" {
                    RemoteState::Open
                } else {
                    RemoteState::Closed
                };
                (RemoteKind::Issue, state, false, None, common)
            }
            GqlSearchNode::Other => return None,
        };
        let (owner, repo) = c.repository.name_with_owner.split_once('/')?;
        Some(RemoteItem {
            r: RemoteRef {
                provider: Provider::GitHub,
                host: self.host.clone(),
                owner: owner.to_string(),
                repo: repo.to_string(),
                number: c.number,
                kind,
                url: c.url,
                author: c.author.map(|a| a.login).unwrap_or_default(),
                state,
                draft,
                remote_updated_at: parse_time(&c.updated_at),
                in_queries: true,
                query_misses: 0,
                checks: None,
                head_sha,
                activity_at: None,
            },
            title: c.title,
            activity: None,
            activity_deferred: false,
        })
    }
}

#[derive(Deserialize)]
struct GqlSearchPage {
    #[serde(rename = "pageInfo")]
    page_info: GqlPageInfo,
    nodes: Vec<GqlSearchNode>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GqlPageInfo {
    has_next_page: bool,
    end_cursor: Option<String>,
}

#[derive(Deserialize)]
#[serde(tag = "__typename")]
enum GqlSearchNode {
    PullRequest {
        #[serde(rename = "isDraft")]
        is_draft: bool,
        #[serde(default, rename = "headRefOid")]
        head_ref_oid: Option<String>,
        #[serde(flatten)]
        common: GqlSearchCommon,
    },
    Issue {
        #[serde(flatten)]
        common: GqlSearchCommon,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GqlSearchCommon {
    number: u64,
    title: String,
    url: String,
    state: String,
    updated_at: String,
    author: Option<GqlLogin>,
    repository: GqlRepoName,
}

#[derive(Deserialize)]
struct GqlLogin {
    login: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GqlRepoName {
    name_with_owner: String,
}

#[derive(Deserialize)]
struct GhIssue {
    number: u64,
    title: String,
    html_url: String,
    state: String,
    updated_at: String,
    repository_url: String,
    user: Option<GhUser>,
    pull_request: Option<GhPullRef>,
    #[serde(default)]
    draft: bool,
}

#[derive(Deserialize)]
struct GhUser {
    login: String,
}

#[derive(Deserialize)]
struct GhPullRef {
    merged_at: Option<String>,
}

/// Host name used in task ids and labels: `github.com` for the public API,
/// else the host of `api_url`.
pub fn github_host(api_url: &str) -> String {
    let trimmed = api_url
        .trim_start_matches("https://")
        .trim_start_matches("http://");
    let host = trimmed.split('/').next().unwrap_or(trimmed);
    if host == "api.github.com" {
        "github.com".to_string()
    } else {
        host.to_string()
    }
}

/// Default GitHub searches: your pull requests, the ones waiting for your
/// review, and whatever is assigned to you.
pub fn default_github_queries() -> Vec<String> {
    vec![
        "is:open is:pr author:@me archived:false".into(),
        "is:open is:pr review-requested:@me archived:false".into(),
        "is:open assignee:@me archived:false".into(),
    ]
}

#[async_trait(?Send)]
impl Forge for GitHub {
    fn provider(&self) -> Provider {
        Provider::GitHub
    }

    fn host(&self) -> String {
        self.host.clone()
    }

    fn exclude(&self) -> &[String] {
        &self.exclude
    }

    fn quota_low(&self) -> bool {
        self.http.quota_low()
    }

    fn limits(&self) -> Limits {
        self.http.limits()
    }

    fn restore_limits(&self, limits: Limits) {
        self.http.restore_limits(limits);
    }

    /// Batches of `GRAPHQL_BATCH` pull requests per GraphQL request: each
    /// alias asks for the merge state and the check rollup of the head
    /// commit. A batch that fails is split in half and retried, down to
    /// single pull requests, so one slow repository cannot stall the rest.
    async fn fetch_checks(&self, prs: &[RemoteRef]) -> Result<Vec<(String, Checks)>> {
        let mut out = Vec::new();
        let mut queue: std::collections::VecDeque<&[RemoteRef]> =
            prs.chunks(GRAPHQL_BATCH).collect();
        while let Some(batch) = queue.pop_front() {
            match self.checks_batch(batch).await {
                Ok(found) => out.extend(found),
                Err(e) if is_auth_error(&e) => return Err(e),
                Err(e) if batch.len() > 1 => {
                    log::debug!("checks batch of {} failed, splitting: {e:#}", batch.len());
                    let (a, b) = batch.split_at(batch.len() / 2);
                    queue.push_front(b);
                    queue.push_front(a);
                }
                Err(e) => log::warn!("checks for {}: {e:#}", batch[0].label()),
            }
        }
        Ok(out)
    }

    async fn fetch_activity(
        &self,
        items: &[RemoteRef],
        need_viewer: bool,
    ) -> Result<ActivityBatch> {
        let mut combined = ActivityBatch::default();
        let mut queue: std::collections::VecDeque<&[RemoteRef]> =
            items.chunks(ACTIVITY_BATCH).collect();
        let mut requests = 0usize;
        while let Some(batch) = queue.pop_front() {
            if requests >= MAX_ACTIVITY_REQUESTS || self.http.paused().is_some() {
                break;
            }
            requests += 1;
            let ask_viewer = need_viewer && combined.viewer_login.is_none();
            match self.activity_batch(batch, ask_viewer).await {
                Ok(found) => {
                    if found.viewer_login.is_some() {
                        combined.viewer_login = found.viewer_login;
                    }
                    combined.details.extend(found.details);
                    combined.missing.extend(found.missing);
                }
                Err(e) if is_auth_error(&e) => return Err(e),
                // Stop immediately on rate limits or unreachable network; allow
                // splitting on HTTP 5xx (such as a heavy-batch 502) while under
                // MAX_ACTIVITY_REQUESTS.
                Err(e) if self.http.paused().is_some() || e.is::<Unreachable>() => {
                    log::warn!(
                        "activity batch failed ({} items deferred): {e:#}",
                        batch.len()
                    );
                    break;
                }
                Err(e) if batch.len() > 1 && requests + 1 < MAX_ACTIVITY_REQUESTS => {
                    log::debug!("activity batch of {} failed, splitting: {e:#}", batch.len());
                    let (a, b) = batch.split_at(batch.len() / 2);
                    queue.push_front(b);
                    queue.push_front(a);
                }
                Err(e) => log::warn!("activity for {} items: {e:#}", batch.len()),
            }
        }
        Ok(combined)
    }

    /// The configured searches through GraphQL: one point of the hourly
    /// budget per page, rather than one of the 30-a-minute REST search
    /// quota. The query syntax is the same.
    async fn fetch_open(&self) -> Result<Vec<RemoteItem>> {
        const QUERY: &str = "query($q: String!, $after: String) { \
            search(query: $q, type: ISSUE, first: 100, after: $after) { \
            pageInfo { hasNextPage endCursor } nodes { __typename \
            ... on PullRequest { number title url state updatedAt isDraft headRefOid \
            author { login } repository { nameWithOwner } } \
            ... on Issue { number title url state updatedAt \
            author { login } repository { nameWithOwner } } } } }";
        let mut out = Vec::new();
        for q in &self.queries {
            let mut after: Option<String> = None;
            for _ in 0..MAX_PAGES {
                let reply: GqlReply = self
                    .http
                    .post_json(
                        &self.graphql_url(),
                        &[("Authorization", format!("Bearer {}", self.token))],
                        &serde_json::json!({ "query": QUERY, "variables": { "q": q, "after": after } }),
                    )
                    .await?;
                let page: GqlSearchPage = match reply.data.and_then(|d| d.get("search").cloned()) {
                    Some(v) if !v.is_null() => {
                        serde_json::from_value(v).context("decode search")?
                    }
                    _ => {
                        let why = reply
                            .errors
                            .and_then(|e| e.into_iter().next())
                            .map(|e| e.message)
                            .unwrap_or_else(|| "no data".into());
                        bail!("search {q:?}: {why}");
                    }
                };
                out.extend(page.nodes.into_iter().filter_map(|n| self.convert_node(n)));
                if page.page_info.has_next_page && page.page_info.end_cursor.is_some() {
                    after = page.page_info.end_cursor;
                } else {
                    break;
                }
            }
        }
        Ok(out)
    }

    async fn fetch_one(&self, owner: &str, repo: &str, number: u64) -> Result<RemoteItem> {
        let url = format!("{}/repos/{owner}/{repo}/issues/{number}", self.api_url);
        let it: GhIssue = self.get(&url).await?;
        self.convert(it).context("unexpected item shape")
    }
}

#[derive(Deserialize)]
struct GqlReply {
    data: Option<serde_json::Value>,
    errors: Option<Vec<GqlError>>,
}

#[derive(Deserialize)]
struct GqlError {
    message: String,
    #[serde(default, rename = "type")]
    error_type: Option<String>,
    #[serde(default)]
    path: Option<Vec<serde_json::Value>>,
}

/// True when a GraphQL error applies to the given repository or target alias
/// (or a nested field beneath it).
fn error_matches_target(err: &GqlError, repo_alias: &str, member_alias: &str) -> bool {
    let Some(path) = err.path.as_deref() else {
        return false;
    };
    let Some(first) = path.first().and_then(|v| v.as_str()) else {
        return false;
    };
    if first != repo_alias {
        return false;
    }
    match path.get(1).and_then(|v| v.as_str()) {
        None => true,
        Some(second) => second == member_alias,
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GqlPr {
    head_ref_oid: String,
    mergeable: String,
    merge_state_status: Option<String>,
    commits: GqlCommits,
}

#[derive(Deserialize)]
struct GqlCommits {
    nodes: Vec<GqlCommitNode>,
}

#[derive(Deserialize)]
struct GqlCommitNode {
    commit: GqlCommit,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GqlCommit {
    status_check_rollup: Option<GqlRollup>,
}

#[derive(Deserialize)]
struct GqlRollup {
    contexts: GqlContexts,
}

#[derive(Deserialize)]
struct GqlContexts {
    nodes: Vec<GqlContext>,
}

#[derive(Deserialize)]
#[serde(tag = "__typename")]
enum GqlContext {
    #[serde(rename_all = "camelCase")]
    CheckRun {
        database_id: Option<i64>,
        name: String,
        status: String,
        conclusion: Option<String>,
        started_at: Option<String>,
        completed_at: Option<String>,
        check_suite: Option<GqlCheckSuite>,
    },
    #[serde(rename_all = "camelCase")]
    StatusContext {
        context: String,
        state: String,
        created_at: Option<String>,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GqlCheckSuite {
    workflow_run: Option<GqlWorkflowRun>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GqlWorkflowRun {
    database_id: Option<i64>,
    workflow: GqlWorkflow,
}

#[derive(Deserialize)]
struct GqlWorkflow {
    name: String,
}

/// A workflow contributes only its newest run, so jobs removed from a newer
/// run do not linger from an older one. A re-run keeps its workflow run id,
/// so the newest check run breaks the tie for each job. Jobs are told apart
/// by workflow and name, since two workflows can both have a job called
/// `build`.
fn latest_per_name(nodes: &[GqlContext]) -> Vec<&GqlContext> {
    let mut newest_runs: HashMap<&str, i64> = HashMap::new();
    for node in nodes {
        let GqlContext::CheckRun { check_suite, .. } = node else {
            continue;
        };
        let Some(run) = check_suite.as_ref().and_then(|c| c.workflow_run.as_ref()) else {
            continue;
        };
        if let Some(id) = run.database_id {
            newest_runs
                .entry(run.workflow.name.as_str())
                .and_modify(|newest| *newest = (*newest).max(id))
                .or_insert(id);
        }
    }

    let millis = |s: &Option<String>| {
        s.as_deref()
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map_or(0, |t| t.timestamp_millis())
    };
    let mut latest: std::collections::BTreeMap<String, ((i64, i64), &GqlContext)> =
        std::collections::BTreeMap::new();
    for node in nodes {
        let (name, recency) = match node {
            GqlContext::CheckRun {
                database_id,
                name,
                started_at,
                completed_at,
                check_suite,
                ..
            } => {
                let run = check_suite.as_ref().and_then(|c| c.workflow_run.as_ref());
                let workflow = run.map(|w| w.workflow.name.as_str()).unwrap_or("");
                if run.is_some_and(|run| {
                    run.database_id
                        .is_some_and(|id| newest_runs.get(workflow) != Some(&id))
                }) {
                    continue;
                }
                let first = run.and_then(|w| w.database_id).unwrap_or_else(|| {
                    millis(if completed_at.is_some() {
                        completed_at
                    } else {
                        started_at
                    })
                });
                (
                    format!("{workflow} / {name}"),
                    (first, database_id.unwrap_or(0)),
                )
            }
            GqlContext::StatusContext {
                context,
                created_at,
                ..
            } => (context.clone(), (millis(created_at), 0)),
            GqlContext::Other => continue,
        };
        match latest.get(&name) {
            Some((seen, _)) if *seen >= recency => {}
            _ => {
                latest.insert(name, (recency, node));
            }
        }
    }
    latest.into_values().map(|(_, node)| node).collect()
}

impl GqlContext {
    fn outcome(&self) -> CheckOutcome {
        match self {
            GqlContext::CheckRun {
                status, conclusion, ..
            } => {
                if status != "COMPLETED" {
                    return CheckOutcome::Pending;
                }
                // As Paseo maps them. A conclusion not listed here, such as
                // STALE or STARTUP_FAILURE, stays pending.
                match conclusion.as_deref() {
                    Some("SUCCESS") => CheckOutcome::Passed,
                    Some("FAILURE" | "TIMED_OUT" | "ACTION_REQUIRED") => CheckOutcome::Failed,
                    Some("CANCELLED" | "SKIPPED" | "NEUTRAL") => CheckOutcome::Skipped,
                    _ => CheckOutcome::Pending,
                }
            }
            GqlContext::StatusContext { state, .. } => match state.as_str() {
                "SUCCESS" => CheckOutcome::Passed,
                "FAILURE" | "ERROR" => CheckOutcome::Failed,
                _ => CheckOutcome::Pending,
            },
            GqlContext::Other => CheckOutcome::Passed,
        }
    }
}

impl GqlPr {
    fn into_checks(self, now: chrono::DateTime<Utc>) -> Checks {
        let merge = match (
            self.mergeable.as_str(),
            self.merge_state_status.as_deref().unwrap_or("UNKNOWN"),
        ) {
            ("CONFLICTING", _) | (_, "DIRTY") => MergeState::Conflicting,
            ("UNKNOWN", _) | (_, "UNKNOWN") => MergeState::Unknown,
            (_, "BEHIND") => MergeState::Behind,
            (_, "BLOCKED") => MergeState::Blocked,
            (_, "UNSTABLE") => MergeState::Unstable,
            _ => MergeState::Clean,
        };
        let rollup = self
            .commits
            .nodes
            .into_iter()
            .next()
            .and_then(|n| n.commit.status_check_rollup);
        let (passed, failed, pending, total) = match rollup {
            Some(r) => {
                let runs = latest_per_name(&r.contexts.nodes);
                tally(runs.iter().map(|c| c.outcome()))
            }
            None => (0, 0, 0, 0),
        };
        Checks {
            passed,
            failed,
            pending,
            total,
            merge,
            head_sha: self.head_ref_oid,
            checked_at: now,
        }
    }
}

#[derive(Deserialize)]
struct GqlActor {
    #[serde(rename = "__typename", default)]
    typename: String,
    login: Option<String>,
}

impl GqlActor {
    fn into_actor(self) -> ActivityActor {
        let is_bot = self.typename == "Bot"
            || self
                .login
                .as_deref()
                .is_some_and(|l| l.to_ascii_lowercase().ends_with("[bot]"));
        ActivityActor {
            login: self.login,
            is_bot,
            email: None,
        }
    }
}

#[derive(Deserialize)]
struct GqlCommitAuthor {
    #[serde(default)]
    name: Option<String>,
    email: Option<String>,
    user: Option<GqlActor>,
}

impl GqlCommitAuthor {
    fn into_actor(self) -> ActivityActor {
        let email = self
            .email
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase);
        match self.user {
            Some(user) => {
                let mut actor = user.into_actor();
                actor.email = email;
                actor
            }
            None => {
                // Unlinked bot commits can arrive with `user: null` and their
                // `[bot]` handle in `name`; handle both linked and unlinked
                // bot commits.
                let bot_name = self
                    .name
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| s.to_ascii_lowercase().ends_with("[bot]"))
                    .map(str::to_string);
                ActivityActor {
                    is_bot: bot_name.is_some(),
                    login: bot_name,
                    email,
                }
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GqlCommentNode {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    created_at: Option<String>,
    author: Option<GqlActor>,
}

impl GqlCommentNode {
    fn into_comment(self) -> Option<ActivityComment> {
        let id = self.id.filter(|s| !s.is_empty())?;
        let created_at = DateTime::parse_from_rfc3339(self.created_at.as_deref()?)
            .ok()?
            .with_timezone(&Utc);
        Some(ActivityComment {
            id,
            created_at,
            actor: self.author.map(GqlActor::into_actor).unwrap_or_default(),
        })
    }
}

#[derive(Deserialize)]
struct GqlCommentList {
    #[serde(default)]
    nodes: Vec<Option<GqlCommentNode>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GqlReviewNode {
    #[serde(default)]
    state: Option<String>,
    submitted_at: Option<String>,
    author: Option<GqlActor>,
    comments: Option<GqlCommentList>,
}

#[derive(Deserialize)]
struct GqlReviewList {
    #[serde(default)]
    nodes: Vec<Option<GqlReviewNode>>,
}

#[derive(Deserialize)]
struct GqlThreadNode {
    comments: Option<GqlCommentList>,
}

#[derive(Deserialize)]
struct GqlThreadList {
    #[serde(default)]
    nodes: Vec<Option<GqlThreadNode>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GqlActivityCommitInner {
    #[serde(default)]
    oid: Option<String>,
    #[serde(default)]
    committed_date: Option<String>,
    author: Option<GqlCommitAuthor>,
    committer: Option<GqlCommitAuthor>,
}

#[derive(Deserialize)]
struct GqlActivityCommitNode {
    commit: Option<GqlActivityCommitInner>,
}

#[derive(Deserialize)]
struct GqlActivityCommitList {
    #[serde(default)]
    nodes: Vec<Option<GqlActivityCommitNode>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GqlPrActivity {
    updated_at: Option<String>,
    head_ref_oid: Option<String>,
    comments: Option<GqlCommentList>,
    reviews: Option<GqlReviewList>,
    review_threads: Option<GqlThreadList>,
    commits: Option<GqlActivityCommitList>,
}

impl GqlPrActivity {
    fn into_detail(self) -> Option<ActivityDetail> {
        // Every requested connection must be non-null; a null connection
        // indicates a partial GraphQL failure and must be retried.
        let pr_comments = self.comments?;
        let pr_reviews = self.reviews?;
        let pr_threads = self.review_threads?;
        let pr_commits = self.commits?;

        let mut comments = Vec::new();
        let mut seen_comment_ids = HashSet::new();

        for node in pr_comments.nodes.into_iter().flatten() {
            if let Some(comment) = node.into_comment()
                && seen_comment_ids.insert(comment.id.clone())
            {
                comments.push(comment);
            }
        }

        for thread in pr_threads.nodes.into_iter().flatten() {
            if let Some(list) = thread.comments {
                for node in list.nodes.into_iter().flatten() {
                    if let Some(comment) = node.into_comment()
                        && seen_comment_ids.insert(comment.id.clone())
                    {
                        comments.push(comment);
                    }
                }
            }
        }

        let mut reviews = Vec::new();
        for r in pr_reviews.nodes.into_iter().flatten() {
            let Some(submitted_at) = r
                .submitted_at
                .as_deref()
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .map(|d| d.with_timezone(&Utc))
            else {
                continue;
            };
            let state = r
                .state
                .unwrap_or_else(|| "COMMENTED".into())
                .to_ascii_uppercase();
            reviews.push(ActivityReview {
                state: state.clone(),
                submitted_at,
                actor: r.author.map(GqlActor::into_actor).unwrap_or_default(),
            });
            // Review threads are ordered by thread creation time in GitHub
            // GraphQL, so `reviewThreads(last: N)` misses follow-up replies
            // on older threads. Pull comments from submitted reviews too.
            if state == "PENDING" || state == "DISMISSED" {
                continue;
            }
            if let Some(r_comments) = r.comments {
                for node in r_comments.nodes.into_iter().flatten() {
                    if let Some(comment) = node.into_comment()
                        && seen_comment_ids.insert(comment.id.clone())
                    {
                        comments.push(comment);
                    }
                }
            }
        }

        let mut commits = Vec::new();
        for edge in pr_commits.nodes.into_iter().flatten() {
            let Some(commit) = edge.commit else {
                continue;
            };
            let Some(oid) = commit.oid.filter(|s| !s.is_empty()) else {
                continue;
            };
            let Some(committed_date) = commit
                .committed_date
                .as_deref()
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .map(|d| d.with_timezone(&Utc))
            else {
                continue;
            };
            commits.push(ActivityCommit {
                oid,
                committed_date,
                actor: commit
                    .author
                    .map(GqlCommitAuthor::into_actor)
                    .unwrap_or_default(),
                committer: commit.committer.map(GqlCommitAuthor::into_actor),
            });
        }

        let updated_at = self
            .updated_at
            .as_deref()
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|d| d.with_timezone(&Utc));

        Some(ActivityDetail {
            updated_at,
            head_sha: self.head_ref_oid,
            comments,
            reviews,
            commits,
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GqlIssueActivity {
    updated_at: Option<String>,
    comments: Option<GqlCommentList>,
}

impl GqlIssueActivity {
    fn into_detail(self) -> Option<ActivityDetail> {
        let list = self.comments?;
        let mut comments = Vec::new();
        let mut seen = HashSet::new();
        for node in list.nodes.into_iter().flatten() {
            if let Some(comment) = node.into_comment()
                && seen.insert(comment.id.clone())
            {
                comments.push(comment);
            }
        }
        let updated_at = self
            .updated_at
            .as_deref()
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|d| d.with_timezone(&Utc));
        Some(ActivityDetail {
            updated_at,
            head_sha: None,
            comments,
            reviews: Vec::new(),
            commits: Vec::new(),
        })
    }
}

/// How the last passes went, for the window, the tray, and the MCP tools.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncStatus {
    pub in_progress: bool,
    pub last_finished: Option<DateTime<Utc>>,
    pub errors: Vec<String>,
}

/// Where a sync pass reads and writes tasks. The desktop app keeps the
/// store behind a mutex; the Worker keeps it in a Durable Object. A pass
/// never holds the store across a network call, so other changes can come
/// in meanwhile.
pub trait SyncHost {
    fn with_store<R>(&self, f: impl FnOnce(&mut Store) -> R) -> R;
    /// Persist the store after the pass changed it.
    fn save(&self);
    /// Something visible changed.
    fn changed(&self);
    /// A message for the user.
    fn notice(&self, error: bool, text: String);
}

#[derive(Clone, Debug)]
pub struct SyncOptions {
    pub on_close: OnClose,
    /// Fetch CI results and merge state.
    pub checks: bool,
    /// Tracked open items the searches left out are fetched one by one,
    /// at most this many per pass, in turns.
    pub max_individual_checks: usize,
    /// Maximum items inspected via Stage-2 activity detail per pass; overflow
    /// defers cleanly to the next poll so a burst never exhausts subrequests.
    pub max_activity_checks: usize,
    /// Filtering rules for deciding whether an `updatedAt` or head change
    /// counts as qualifying activity (waking settled/archived tasks or
    /// lighting the unread pip).
    pub activity: ActivityFilter,
}

/// Second phase: CI and merge state for the open pull requests that are
/// due, see `Store::checks_due`.
async fn sync_checks<H: SyncHost>(forge: &dyn Forge, host: &H) -> Result<()> {
    let due = host.with_store(|s| s.checks_due(forge.provider(), &forge.host(), Utc::now()));
    if due.is_empty() {
        return Ok(());
    }
    log::debug!("checking CI state of {} pull requests", due.len());
    let results = forge.fetch_checks(&due).await?;
    let changed = host.with_store(|s| {
        let mut changed = false;
        for (key, checks) in results {
            changed |= s.set_checks(&key, checks);
        }
        changed
    });
    // Always save: checked_at moved even when the numbers did not.
    host.save();
    if changed {
        host.changed();
    }
    Ok(())
}

/// A 401 or 403: the token is the problem, not the request.
fn is_auth_error(e: &anyhow::Error) -> bool {
    matches!(
        e.downcast_ref::<StatusError>(),
        Some(StatusError(401 | 403))
    )
}

/// A 404 or 410 from an individual fetch.
fn is_gone(e: &anyhow::Error) -> bool {
    matches!(
        e.downcast_ref::<StatusError>(),
        Some(StatusError(404 | 410))
    )
}

/// A forge whose pass failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    pub text: String,
    /// The failure may pass on its own, such as a timeout or a 5xx from
    /// GitHub or Cloudflare, so the caller can wait for the next pass
    /// before it tells the user.
    pub transient: bool,
}

/// One pass over every forge. Returns one failure per forge that failed;
/// the caller shows them and keeps the sync status.
///
/// `round` rotates which tracked items get an individual check when there
/// are more than `max_individual_checks` of them.
pub async fn sync_once<H: SyncHost>(
    forges: &[Box<dyn Forge>],
    host: &H,
    opts: &SyncOptions,
    round: usize,
) -> Vec<Failure> {
    let mut errors = Vec::new();
    for forge in forges {
        if let Err(e) = sync_forge(forge.as_ref(), host, opts, round).await {
            let text = format!("{} {}: {e:#}", forge.provider().label(), forge.host());
            log::warn!("{text}");
            errors.push(Failure {
                text,
                transient: is_transient(&e),
            });
        }
        if opts.checks && forge.quota_low() {
            log::info!(
                "{} quota is low, skipping CI checks this poll",
                forge.host()
            );
        } else if opts.checks
            && let Err(e) = sync_checks(forge.as_ref(), host).await
        {
            log::warn!(
                "{} {} checks: {e:#}",
                forge.provider().label(),
                forge.host()
            );
        }
    }
    errors
}

async fn sync_forge<H: SyncHost>(
    forge: &dyn Forge,
    host: &H,
    opts: &SyncOptions,
    round: usize,
) -> Result<()> {
    let mut items = forge.fetch_open().await?;
    let excluded = |r: &RemoteRef| is_excluded(forge.exclude(), &r.owner, &r.repo);
    items.retain(|i| !excluded(&i.r));
    // Multiple queries can match the same item; keep one entry per key.
    let mut seen: HashSet<String> = HashSet::with_capacity(items.len());
    items.retain(|i| seen.insert(i.r.key()));

    // Tracked open items that the queries no longer return: check each one
    // so we notice closes and merges.
    let mut to_check: Vec<(RemoteRef, String)> = host.with_store(|s| {
        s.tasks()
            .iter()
            .filter_map(|t| t.remote().map(|r| (r.clone(), t.title.clone())))
            .filter(|(r, _)| {
                r.provider == forge.provider()
                    && r.host == forge.host()
                    && r.state == RemoteState::Open
                    && !seen.contains(&r.key())
                    && !excluded(r)
            })
            .collect()
    });
    if !to_check.is_empty() && forge.quota_low() {
        log::info!(
            "{} quota is low, skipping {} individual checks",
            forge.host(),
            to_check.len()
        );
        to_check.clear();
    }
    let max = opts.max_individual_checks;
    if to_check.len() > max {
        let start = if max > 0 {
            round.wrapping_mul(max) % to_check.len()
        } else {
            0
        };
        to_check.rotate_left(start);
        to_check.truncate(max);
    }
    for (r, title) in to_check {
        match forge.fetch_one(&r.owner, &r.repo, r.number).await {
            Ok(mut item) => {
                item.r.in_queries = false;
                items.push(item);
            }
            Err(e) if is_gone(&e) => {
                // The item, repo, or access is gone. Treat it as closed so the
                // task can settle and be archived.
                log::info!("{} is gone on {}", r.label(), r.host);
                items.push(RemoteItem {
                    r: RemoteRef {
                        state: RemoteState::Closed,
                        in_queries: false,
                        ..r
                    },
                    title,
                    activity: None,
                    activity_deferred: false,
                });
            }
            Err(e) => log::warn!("check {}: {e:#}", r.label()),
        }
    }

    // Stage 2: inspect comments, reviews, and commits only for tracked open
    // items whose `updatedAt` or head SHA moved, so self activity, bots, and
    // metadata edits do not wake tasks or light the unread pip.
    struct ActivityCandidate {
        index: usize,
        key: String,
        floor: DateTime<Utc>,
        seen_at: Option<DateTime<Utc>>,
        baseline_head_sha: Option<String>,
    }
    let mut candidates: Vec<ActivityCandidate> = host.with_store(|s| {
        items
            .iter()
            .enumerate()
            .filter_map(|(index, item)| {
                if item.r.state != RemoteState::Open {
                    return None;
                }
                let key = item.r.key();
                let task = s.get(&key)?;
                let old = task.remote()?;
                if old.state != RemoteState::Open {
                    return None;
                }
                // Re-entering queries wakes on its own; releasing settles on
                // its own; an active task that is already unseen already has
                // its pip lit.
                if !old.in_queries && item.r.in_queries && task.state != TaskState::Active {
                    return None;
                }
                if old.in_queries
                    && !item.r.in_queries
                    && old.query_misses + 1 >= QUERY_MISSES_TO_LEAVE
                    && task.state == TaskState::Active
                    && !task.pinned
                {
                    return None;
                }
                if task.state == TaskState::Active && task.unseen {
                    return None;
                }
                // Only use the directly observed `head_sha` (never a stale
                // `checks.head_sha`), so pre-upgrade tasks backfill silently.
                let baseline_head_sha = old.head_sha.clone();
                let updated_moved = item.r.remote_updated_at > old.remote_updated_at;
                let head_moved = baseline_head_sha.is_some()
                    && item.r.head_sha.is_some()
                    && baseline_head_sha != item.r.head_sha;
                if !updated_moved && !head_moved {
                    return None;
                }
                let floor = old
                    .remote_updated_at
                    .max(task.seen_at.unwrap_or(DateTime::<Utc>::MIN_UTC));
                Some(ActivityCandidate {
                    index,
                    key,
                    floor,
                    seen_at: task.seen_at,
                    baseline_head_sha,
                })
            })
            .collect()
    });

    if !candidates.is_empty() {
        // Rotate candidates on every pass (even when under the cap) so one
        // chronically slow PR cannot stall the same batch on every poll.
        let max_activity = opts.max_activity_checks;
        let step = if candidates.len() > max_activity {
            max_activity.max(1)
        } else {
            1
        };
        let start = round.wrapping_mul(step) % candidates.len();
        candidates.rotate_left(start);
        if candidates.len() > max_activity {
            for overflow in candidates.drain(max_activity..) {
                items[overflow.index].activity_deferred = true;
            }
        }
    }

    if !candidates.is_empty() {
        if forge.quota_low() {
            log::info!(
                "{} quota is low, deferring {} activity checks",
                forge.host(),
                candidates.len()
            );
            for c in &candidates {
                items[c.index].activity_deferred = true;
            }
        } else {
            let refs: Vec<RemoteRef> = candidates
                .iter()
                .map(|c| items[c.index].r.clone())
                .collect();
            let need_viewer = opts.activity.self_login.is_none();
            match forge.fetch_activity(&refs, need_viewer).await {
                Ok(batch) => {
                    let mut filter = opts.activity.clone();
                    if filter.self_login.is_none() {
                        filter.self_login = batch.viewer_login;
                    }
                    if filter.self_login.is_none() {
                        // Fail closed: without knowing the authenticated user,
                        // own comments and pushes would wake tasks.
                        log::warn!(
                            "{} activity check: viewer login unavailable, deferring {} items",
                            forge.host(),
                            candidates.len()
                        );
                        for c in &candidates {
                            items[c.index].activity_deferred = true;
                        }
                    } else {
                        for c in &candidates {
                            if let Some(detail) = batch.details.get(&c.key) {
                                if let Some(updated_at) = detail.updated_at {
                                    items[c.index].r.remote_updated_at =
                                        items[c.index].r.remote_updated_at.max(updated_at);
                                }
                                if let Some(sha) = &detail.head_sha {
                                    items[c.index].r.head_sha = Some(sha.clone());
                                }
                                if let Some(summary) = evaluate_activity(
                                    items[c.index].r.kind,
                                    detail,
                                    c.floor,
                                    c.seen_at,
                                    c.baseline_head_sha.as_deref(),
                                    &filter,
                                ) {
                                    items[c.index].activity = Some(summary);
                                }
                            } else if !batch.missing.contains(&c.key) {
                                items[c.index].activity_deferred = true;
                            }
                        }
                    }
                }
                Err(e) => {
                    log::warn!("{} activity check: {e:#}", forge.host());
                    for c in &candidates {
                        items[c.index].activity_deferred = true;
                    }
                }
            }
        }
    }

    let (any_changed, put_away, events) = host.with_store(|s| {
        // Tasks from repositories that are now excluded go to the archive.
        let put_away = s.archive_matching(|t| {
            t.remote().is_some_and(|r| {
                r.provider == forge.provider() && r.host == forge.host() && excluded(r)
            })
        });
        let (any_changed, events) = s.apply_remote_checked(opts.on_close, &items);
        (any_changed, put_away, events)
    });
    if any_changed || !put_away.is_empty() {
        host.save();
    }
    if !events.is_empty() || !put_away.is_empty() {
        host.changed();
    }
    for label in put_away {
        host.notice(false, format!("Excluded repository: {label}"));
    }
    for ev in events {
        host.notice(false, event_text(&ev));
    }
    Ok(())
}

/// The notice for a sync event.
pub fn event_text(ev: &SyncEvent) -> String {
    match ev {
        SyncEvent::New { label, .. } => format!("New: {label}"),
        SyncEvent::Closed {
            label,
            merged: true,
            ..
        } => format!("Merged: {label}"),
        SyncEvent::Closed {
            label,
            merged: false,
            ..
        } => format!("Closed: {label}"),
        SyncEvent::ReopenedRemotely { label, .. } => format!("Reopened: {label}"),
        SyncEvent::Woken { label, summary, .. } => format!("{label}: {summary}"),
        SyncEvent::Released { label, .. } => format!("Not waiting on you: {label}"),
        SyncEvent::Requested { label, .. } => format!("Needs you: {label}"),
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    struct NoNet;

    #[async_trait(?Send)]
    impl Transport for NoNet {
        async fn send(&self, _: Request) -> Result<Response> {
            bail!("no network in tests")
        }
    }

    /// Answers GraphQL searches with one open pull request, and check
    /// queries with a passing run.
    struct FakeGitHub {
        sent: RefCell<Vec<String>>,
    }

    #[async_trait(?Send)]
    impl Transport for FakeGitHub {
        async fn send(&self, req: Request) -> Result<Response> {
            let body = req.body.unwrap_or_default();
            assert!(req.headers.iter().any(|(k, _)| k == "User-Agent"));
            self.sent.borrow_mut().push(body.clone());
            let json = if body.contains("search(") {
                r#"{"data": {"search": {"pageInfo": {"hasNextPage": false, "endCursor": null}, "nodes": [
                    {"__typename": "PullRequest", "number": 5, "title": "Add MCP", "url": "https://github.com/o/r/pull/5",
                     "state": "OPEN", "updatedAt": "2026-01-02T03:04:05Z", "isDraft": false,
                     "author": {"login": "me"}, "repository": {"nameWithOwner": "o/r"}}]}}}"#
            } else {
                r#"{"data": {"p0": {"pullRequest": {"headRefOid": "abc", "mergeable": "MERGEABLE",
                    "mergeStateStatus": "CLEAN", "commits": {"nodes": [{"commit": {"statusCheckRollup": {
                    "state": "SUCCESS", "contexts": {"nodes": [{"__typename": "CheckRun", "databaseId": 1,
                    "name": "ci", "status": "COMPLETED", "conclusion": "SUCCESS"}]}}}}]}}}}}"#
            };
            Ok(Response {
                status: 200,
                headers: vec![("Content-Type".into(), "application/json".into())],
                body: json.into(),
            })
        }
    }

    struct TestHost {
        store: RefCell<Store>,
        saves: RefCell<usize>,
        notices: RefCell<Vec<String>>,
    }

    impl SyncHost for TestHost {
        fn with_store<R>(&self, f: impl FnOnce(&mut Store) -> R) -> R {
            f(&mut self.store.borrow_mut())
        }
        fn save(&self) {
            *self.saves.borrow_mut() += 1;
        }
        fn changed(&self) {}
        fn notice(&self, _error: bool, text: String) {
            self.notices.borrow_mut().push(text);
        }
    }

    #[test]
    fn a_pass_adds_new_items_and_their_checks() {
        let gh = GitHub::new(
            "https://api.github.com",
            "t".into(),
            vec!["is:open is:pr author:@me".into()],
            vec![],
            Box::new(FakeGitHub {
                sent: RefCell::new(Vec::new()),
            }),
        );
        let forges: Vec<Box<dyn Forge>> = vec![Box::new(gh)];
        let host = TestHost {
            store: RefCell::new(Store::in_memory()),
            saves: RefCell::new(0),
            notices: RefCell::new(Vec::new()),
        };
        let opts = SyncOptions {
            on_close: OnClose::Settle,
            checks: true,
            max_individual_checks: 10,
            max_activity_checks: 20,
            activity: ActivityFilter::default(),
        };
        let errors = pollster::block_on(sync_once(&forges, &host, &opts, 0));
        assert!(errors.is_empty(), "{errors:?}");
        let store = host.store.borrow();
        let task = store.get("github:github.com/o/r#5").expect("task added");
        assert_eq!(task.title, "Add MCP");
        let checks = task
            .remote()
            .unwrap()
            .checks
            .as_ref()
            .expect("checks fetched");
        assert_eq!((checks.passed, checks.total), (1, 1));
        assert_eq!(host.notices.borrow().as_slice(), ["New: o/r #5"]);
        assert!(*host.saves.borrow() >= 2);
    }

    #[test]
    fn github_search_item_converts() {
        let gh = GitHub {
            api_url: "https://api.github.com".into(),
            host: "github.com".into(),
            token: String::new(),
            queries: vec![],
            exclude: vec![],
            http: Http::new(Box::new(NoNet)),
        };
        let json = r#"{"number": 7, "title": "Fix it", "html_url": "https://github.com/o/r/pull/7",
            "state": "closed", "updated_at": "2026-02-03T04:05:06Z",
            "repository_url": "https://api.github.com/repos/o/r",
            "user": {"login": "ben"}, "pull_request": {"merged_at": "2026-02-03T04:05:06Z"},
            "draft": true}"#;
        let it: GhIssue = serde_json::from_str(json).unwrap();
        let item = gh.convert(it).unwrap();
        assert!(item.r.draft);
        assert_eq!(item.r.owner, "o");
        assert_eq!(item.r.repo, "r");
        assert_eq!(item.r.kind, RemoteKind::PullRequest);
        assert_eq!(item.r.state, RemoteState::Merged);
        assert_eq!(item.r.key(), "github:github.com/o/r#7");
    }

    #[test]
    fn graphql_search_nodes_convert() {
        let gh = GitHub {
            api_url: "https://api.github.com".into(),
            host: "github.com".into(),
            token: String::new(),
            queries: vec![],
            exclude: vec![],
            http: Http::new(Box::new(NoNet)),
        };
        let json = r#"{"pageInfo": {"hasNextPage": false, "endCursor": null}, "nodes": [
            {"__typename": "PullRequest", "number": 7, "title": "Fix it", "url": "https://github.com/o/r/pull/7",
             "state": "MERGED", "updatedAt": "2026-02-03T04:05:06Z", "isDraft": true,
             "author": {"login": "ben"}, "repository": {"nameWithOwner": "o/r"}},
            {"__typename": "Issue", "number": 9, "title": "Bug", "url": "https://github.com/o/r/issues/9",
             "state": "OPEN", "updatedAt": "2026-02-03T04:05:06Z",
             "author": null, "repository": {"nameWithOwner": "o/r"}},
            {"__typename": "Discussion"}]}"#;
        let page: GqlSearchPage = serde_json::from_str(json).unwrap();
        let items: Vec<RemoteItem> = page
            .nodes
            .into_iter()
            .filter_map(|n| gh.convert_node(n))
            .collect();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].r.kind, RemoteKind::PullRequest);
        assert_eq!(items[0].r.state, RemoteState::Merged);
        assert!(items[0].r.draft);
        assert_eq!(items[0].r.key(), "github:github.com/o/r#7");
        assert_eq!(items[1].r.kind, RemoteKind::Issue);
        assert_eq!(items[1].r.author, "");
        assert!(items[1].r.in_queries);
    }

    #[test]
    fn graphql_reply_becomes_checks() {
        let json = r#"{"headRefOid": "abc123", "mergeable": "MERGEABLE", "mergeStateStatus": "BLOCKED",
            "commits": {"nodes": [{"commit": {"statusCheckRollup": {"state": "PENDING",
            "contexts": {"totalCount": 4, "nodes": [
                {"__typename": "CheckRun", "name": "build", "status": "COMPLETED", "conclusion": "SUCCESS", "startedAt": "2026-09-29T10:00:00Z"},
                {"__typename": "CheckRun", "name": "lint", "status": "COMPLETED", "conclusion": "FAILURE", "startedAt": "2026-09-29T10:00:00Z"},
                {"__typename": "CheckRun", "name": "test", "status": "IN_PROGRESS", "conclusion": null, "startedAt": "2026-09-29T10:00:00Z"},
                {"__typename": "StatusContext", "context": "ci/external", "state": "SUCCESS", "createdAt": "2026-09-29T10:00:00Z"}]}}}}]}}"#;
        let pr: GqlPr = serde_json::from_str(json).unwrap();
        let c = pr.into_checks(Utc::now());
        assert_eq!((c.passed, c.failed, c.pending, c.total), (2, 1, 1, 4));
        assert_eq!(c.merge, MergeState::Blocked);
        assert_eq!(c.head_sha, "abc123");
        assert!(c.unsettled());

        let json = r#"{"headRefOid": "def", "mergeable": "CONFLICTING", "mergeStateStatus": "DIRTY",
            "commits": {"nodes": [{"commit": {"statusCheckRollup": null}}]}}"#;
        let c: Checks = serde_json::from_str::<GqlPr>(json)
            .unwrap()
            .into_checks(Utc::now());
        assert_eq!(c.merge, MergeState::Conflicting);
        assert_eq!(c.total, 0);
        assert!(!c.unsettled());
    }

    #[test]
    fn rerun_checks_count_once_with_the_latest_result() {
        let json = r#"{"headRefOid": "abc", "mergeable": "MERGEABLE", "mergeStateStatus": "CLEAN",
            "commits": {"nodes": [{"commit": {"statusCheckRollup": {"state": "SUCCESS",
            "contexts": {"totalCount": 5, "nodes": [
                {"__typename": "CheckRun", "name": "build", "status": "COMPLETED", "conclusion": "FAILURE", "startedAt": "2026-09-29T09:00:00Z"},
                {"__typename": "CheckRun", "name": "build", "status": "COMPLETED", "conclusion": "SUCCESS", "startedAt": "2026-09-29T10:00:00Z"},
                {"__typename": "CheckRun", "name": "test", "status": "COMPLETED", "conclusion": "SUCCESS", "startedAt": "2026-09-29T09:00:00Z"},
                {"__typename": "CheckRun", "name": "test", "status": "COMPLETED", "conclusion": "SUCCESS", "startedAt": "2026-09-29T10:00:00Z"},
                {"__typename": "CheckRun", "name": "build-and-test", "status": "COMPLETED", "conclusion": "SUCCESS", "startedAt": "2026-09-29T10:00:00Z",
                 "checkSuite": {"workflowRun": {"workflow": {"name": "PostgreSQL Tests"}}}},
                {"__typename": "CheckRun", "name": "build-and-test", "status": "COMPLETED", "conclusion": "CANCELLED", "startedAt": "2026-09-29T10:00:00Z",
                 "checkSuite": {"workflowRun": {"workflow": {"name": "0FC Tests"}}}},
                {"__typename": "StatusContext", "context": "ci/external", "state": "SUCCESS", "createdAt": "2026-09-29T09:00:00Z"}]}}}}]}}"#;
        let c = serde_json::from_str::<GqlPr>(json)
            .unwrap()
            .into_checks(Utc::now());
        // Two workflows share a job name and stay apart; the cancelled one
        // is left out of the total.
        assert_eq!((c.passed, c.failed, c.pending, c.total), (4, 0, 0, 4));
    }

    #[test]
    fn jobs_absent_from_the_latest_workflow_run_do_not_count() {
        let json = r#"{"headRefOid": "abc", "mergeable": "MERGEABLE", "mergeStateStatus": "CLEAN",
            "commits": {"nodes": [{"commit": {"statusCheckRollup": {"state": "SUCCESS",
            "contexts": {"nodes": [
                {"__typename": "CheckRun", "databaseId": 11, "name": "build", "status": "COMPLETED", "conclusion": "FAILURE",
                 "checkSuite": {"workflowRun": {"databaseId": 7, "workflow": {"name": "CI"}}}},
                {"__typename": "CheckRun", "databaseId": 12, "name": "release", "status": "COMPLETED", "conclusion": "SUCCESS",
                 "checkSuite": {"workflowRun": {"databaseId": 7, "workflow": {"name": "CI"}}}},
                {"__typename": "CheckRun", "databaseId": 13, "name": "build", "status": "COMPLETED", "conclusion": "SUCCESS",
                 "checkSuite": {"workflowRun": {"databaseId": 8, "workflow": {"name": "CI"}}}}]}}}}]}}"#;
        let c = serde_json::from_str::<GqlPr>(json)
            .unwrap()
            .into_checks(Utc::now());
        assert_eq!((c.passed, c.failed, c.pending, c.total), (1, 0, 0, 1));
    }

    #[test]
    fn a_queued_rerun_replaces_the_failed_run() {
        // A re-run keeps its workflow run id and has no start time while
        // queued. The newer check run id still makes it the latest.
        let json = r#"{"headRefOid": "abc", "mergeable": "MERGEABLE", "mergeStateStatus": "CLEAN",
            "commits": {"nodes": [{"commit": {"statusCheckRollup": {"state": "PENDING",
            "contexts": {"nodes": [
                {"__typename": "CheckRun", "databaseId": 11, "name": "build", "status": "COMPLETED", "conclusion": "FAILURE",
                 "startedAt": "2026-10-22T10:00:00Z", "completedAt": "2026-10-22T10:05:00Z",
                 "checkSuite": {"workflowRun": {"databaseId": 7, "workflow": {"name": "CI"}}}},
                {"__typename": "CheckRun", "databaseId": 12, "name": "build", "status": "QUEUED", "conclusion": null,
                 "startedAt": null, "completedAt": null,
                 "checkSuite": {"workflowRun": {"databaseId": 7, "workflow": {"name": "CI"}}}}]}}}}]}}"#;
        let c = serde_json::from_str::<GqlPr>(json)
            .unwrap()
            .into_checks(Utc::now());
        assert_eq!((c.passed, c.failed, c.pending, c.total), (0, 0, 1, 1));
    }

    #[test]
    fn conclusions_map_as_in_paseo() {
        let run = |conclusion: &str| GqlContext::CheckRun {
            database_id: None,
            name: "x".into(),
            status: "COMPLETED".into(),
            conclusion: Some(conclusion.into()),
            started_at: None,
            completed_at: None,
            check_suite: None,
        };
        use CheckOutcome::*;
        for (conclusion, outcome) in [
            ("SUCCESS", Passed),
            ("FAILURE", Failed),
            ("TIMED_OUT", Failed),
            ("ACTION_REQUIRED", Failed),
            ("CANCELLED", Skipped),
            ("SKIPPED", Skipped),
            ("NEUTRAL", Skipped),
            ("STALE", Pending),
            ("STARTUP_FAILURE", Pending),
        ] {
            assert_eq!(run(conclusion).outcome(), outcome, "{conclusion}");
        }
        let status = |state: &str| GqlContext::StatusContext {
            context: "x".into(),
            state: state.into(),
            created_at: None,
        };
        assert_eq!(status("ERROR").outcome(), Failed);
        assert_eq!(status("EXPECTED").outcome(), Pending);
    }

    #[test]
    fn skipped_jobs_do_not_count() {
        let (p, f, pe, total) = tally([
            CheckOutcome::Passed,
            CheckOutcome::Skipped,
            CheckOutcome::Failed,
            CheckOutcome::Skipped,
            CheckOutcome::Pending,
        ]);
        assert_eq!((p, f, pe, total), (1, 1, 1, 3));
        let json = r#"{"headRefOid": "abc", "mergeable": "MERGEABLE", "mergeStateStatus": "CLEAN",
            "commits": {"nodes": [{"commit": {"statusCheckRollup": {"state": "SUCCESS",
            "contexts": {"nodes": [
                {"__typename": "CheckRun", "name": "build", "status": "COMPLETED", "conclusion": "SUCCESS", "startedAt": "2026-10-06T10:00:00Z"},
                {"__typename": "CheckRun", "name": "notify-failure", "status": "COMPLETED", "conclusion": "SKIPPED", "startedAt": "2026-10-06T10:00:00Z"}]}}}}]}}"#;
        let c = serde_json::from_str::<GqlPr>(json)
            .unwrap()
            .into_checks(Utc::now());
        assert_eq!((c.passed, c.failed, c.pending, c.total), (1, 0, 0, 1));
    }

    #[test]
    fn rate_limit_headers_are_read() {
        let headers = [
            ("X-RateLimit-Resource", "search"),
            ("x-ratelimit-limit", "30"),
            ("x-ratelimit-remaining", "2"),
            ("x-ratelimit-reset", "1800000000"),
        ];
        let resp = Response {
            status: 200,
            headers: headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            body: String::new(),
        };
        let (resource, q) = parse_quota(&resp).unwrap();
        assert_eq!(resource, "search");
        assert_eq!((q.limit, q.remaining), (30, 2));
        assert_eq!(q.reset.timestamp(), 1_800_000_000);
        let empty = Response {
            status: 200,
            headers: vec![],
            body: String::new(),
        };
        assert!(parse_quota(&empty).is_none());

        let http = Http::new(Box::new(NoNet));
        assert!(!http.quota_low());
        http.quotas.lock().unwrap().insert(
            "core".into(),
            Quota {
                limit: 5000,
                remaining: 400,
                reset: Utc::now() + chrono::Duration::minutes(10),
            },
        );
        assert!(http.quota_low());
        assert!(http.paused().is_none());
        http.pause_until(Utc::now() + chrono::Duration::minutes(1));
        assert!(http.paused().is_some());

        // Saved and restored, as the Worker does across restarts.
        let saved = serde_json::to_string(&http.limits()).unwrap();
        let fresh = Http::new(Box::new(NoNet));
        fresh.restore_limits(serde_json::from_str(&saved).unwrap());
        assert!(fresh.quota_low());
        assert!(fresh.paused().is_some());
    }

    #[test]
    fn graphql_url_sits_next_to_the_rest_api() {
        let mut gh = GitHub {
            api_url: "https://api.github.com".into(),
            host: "github.com".into(),
            token: String::new(),
            queries: vec![],
            exclude: vec![],
            http: Http::new(Box::new(NoNet)),
        };
        assert_eq!(gh.graphql_url(), "https://api.github.com/graphql");
        gh.api_url = "https://ghe.example.com/api/v3".into();
        assert_eq!(gh.graphql_url(), "https://ghe.example.com/api/graphql");
    }

    /// Answers each request with the next status in the list, then 200.
    struct Statuses(RefCell<Vec<u16>>);

    #[async_trait(?Send)]
    impl Transport for Statuses {
        async fn send(&self, _: Request) -> Result<Response> {
            let mut left = self.0.borrow_mut();
            let status = if left.is_empty() { 200 } else { left.remove(0) };
            Ok(Response {
                status,
                headers: vec![],
                body: "{}".into(),
            })
        }
    }

    #[test]
    fn a_transient_status_is_tried_once_more() {
        let http = Http::new(Box::new(Statuses(RefCell::new(vec![520]))));
        let got = pollster::block_on(http.get_json::<serde_json::Value>("https://h/x", &[]));
        assert!(got.is_ok(), "{got:?}");

        let http = Http::new(Box::new(Statuses(RefCell::new(vec![499, 525]))));
        let e =
            pollster::block_on(http.get_json::<serde_json::Value>("https://h/x", &[])).unwrap_err();
        assert!(is_transient(&e), "{e:#}");
        assert_eq!(format!("{e:#}"), "GET https://h/x: http status 525");

        let http = Http::new(Box::new(Statuses(RefCell::new(vec![404, 200]))));
        let e =
            pollster::block_on(http.get_json::<serde_json::Value>("https://h/x", &[])).unwrap_err();
        assert!(!is_transient(&e) && is_gone(&e), "{e:#}");
    }

    #[test]
    fn no_answer_is_transient_and_a_bad_token_is_not() {
        let http = Http::new(Box::new(NoNet));
        let e =
            pollster::block_on(http.get_json::<serde_json::Value>("https://h/x", &[])).unwrap_err();
        assert!(is_transient(&e), "{e:#}");

        let http = Http::new(Box::new(Statuses(RefCell::new(vec![401]))));
        let e =
            pollster::block_on(http.get_json::<serde_json::Value>("https://h/x", &[])).unwrap_err();
        assert!(!is_transient(&e) && is_auth_error(&e), "{e:#}");
    }

    /// Scripted GitHub GraphQL transport: serves search and activity replies
    /// from shared cells so tests can step across multiple sync passes.
    struct ScriptedGitHub {
        search_json: RefCell<String>,
        activity_json: RefCell<Option<String>>,
        activity_calls: RefCell<usize>,
    }

    struct SharedTransport(std::rc::Rc<ScriptedGitHub>);

    #[async_trait(?Send)]
    impl Transport for SharedTransport {
        async fn send(&self, req: Request) -> Result<Response> {
            let body = req.body.unwrap_or_default();
            if body.contains("search(") {
                Ok(Response {
                    status: 200,
                    headers: vec![("Content-Type".into(), "application/json".into())],
                    body: self.0.search_json.borrow().clone(),
                })
            } else if body.contains("prActivity") || body.contains("issueActivity") {
                *self.0.activity_calls.borrow_mut() += 1;
                let Some(reply) = self.0.activity_json.borrow().clone() else {
                    return Ok(Response {
                        status: 502,
                        headers: vec![],
                        body: "bad gateway".into(),
                    });
                };
                Ok(Response {
                    status: 200,
                    headers: vec![("Content-Type".into(), "application/json".into())],
                    body: reply,
                })
            } else {
                bail!("unexpected request: {body}");
            }
        }
    }

    fn scripted_harness(
        initial_updated: &str,
        initial_sha: &str,
    ) -> (
        std::rc::Rc<ScriptedGitHub>,
        Vec<Box<dyn Forge>>,
        TestHost,
        SyncOptions,
    ) {
        let transport = std::rc::Rc::new(ScriptedGitHub {
            search_json: RefCell::new(search_pr(initial_updated, initial_sha)),
            activity_json: RefCell::new(None),
            activity_calls: RefCell::new(0),
        });
        let gh = GitHub::new(
            "https://api.github.com",
            "t".into(),
            vec!["is:open is:pr author:@me".into()],
            vec![],
            Box::new(SharedTransport(transport.clone())),
        );
        let forges: Vec<Box<dyn Forge>> = vec![Box::new(gh)];
        let host = TestHost {
            store: RefCell::new(Store::in_memory()),
            saves: RefCell::new(0),
            notices: RefCell::new(Vec::new()),
        };
        let opts = SyncOptions {
            on_close: OnClose::Settle,
            checks: false,
            max_individual_checks: 10,
            max_activity_checks: 20,
            activity: ActivityFilter::default(),
        };
        (transport, forges, host, opts)
    }

    fn search_pr(updated_at: &str, head_sha: &str) -> String {
        format!(
            r#"{{"data": {{"search": {{"pageInfo": {{"hasNextPage": false, "endCursor": null}}, "nodes": [
                {{"__typename": "PullRequest", "number": 5, "title": "Fix it", "url": "https://github.com/o/r/pull/5",
                  "state": "OPEN", "updatedAt": "{updated_at}", "isDraft": false, "headRefOid": "{head_sha}",
                  "author": {{"login": "ben"}}, "repository": {{"nameWithOwner": "o/r"}}}}]}}}}}}"#
        )
    }

    #[test]
    fn self_activity_bots_and_label_edits_do_not_wake_or_light_pip() {
        let base = Utc::now();
        let at = |secs: i64| (base + chrono::Duration::seconds(secs)).to_rfc3339();
        let (transport, forges, host, opts) = scripted_harness(&at(-60), "sha-1");

        // Pass 1: PR appears, settle it at ~base.
        assert!(pollster::block_on(sync_once(&forges, &host, &opts, 0)).is_empty());
        let id = "github:github.com/o/r#5";
        host.store.borrow_mut().settle(id).unwrap();
        host.notices.borrow_mut().clear();

        // Pass 2: Ben pushes, comments, and dependabot comments + pushes a bot commit.
        *transport.search_json.borrow_mut() = search_pr(&at(300), "sha-3");
        *transport.activity_json.borrow_mut() = Some(format!(
            r#"{{"data": {{
                "viewer": {{"login": "ben"}},
                "r0": {{"d0": {{
                    "updatedAt": "{t300}",
                    "headRefOid": "sha-3",
                    "comments": {{"nodes": [
                        {{"id": "c1", "createdAt": "{t240}", "author": {{"__typename": "User", "login": "ben"}}}},
                        {{"id": "c2", "createdAt": "{t300}", "author": {{"__typename": "Bot", "login": "dependabot"}}}}
                    ]}},
                    "reviews": {{"nodes": []}},
                    "reviewThreads": {{"nodes": []}},
                    "commits": {{"nodes": [
                        {{"commit": {{"oid": "sha-1", "committedDate": "{t_old}", "author": {{"name": "Ben", "email": null, "user": {{"__typename": "User", "login": "ben"}}}}, "committer": null}}}},
                        {{"commit": {{"oid": "sha-2", "committedDate": "{t180}", "author": {{"name": "Ben", "email": null, "user": {{"__typename": "User", "login": "ben"}}}}, "committer": null}}}},
                        {{"commit": {{"oid": "sha-3", "committedDate": "{t200}", "author": {{"name": "dependabot[bot]", "email": "49699333+dependabot[bot]@users.noreply.github.com", "user": null}}, "committer": null}}}}
                    ]}}
                }}}}
            }}}}"#,
            t_old = at(-120),
            t180 = at(180),
            t200 = at(200),
            t240 = at(240),
            t300 = at(300),
        ));
        assert!(pollster::block_on(sync_once(&forges, &host, &opts, 1)).is_empty());
        assert_eq!(*transport.activity_calls.borrow(), 1);
        {
            let store = host.store.borrow();
            let t = store.get(id).unwrap();
            assert_eq!(t.state, TaskState::Settled);
            assert!(!t.unseen);
            assert_eq!(t.remote().unwrap().head_sha.as_deref(), Some("sha-3"));
            // Ignored events do not bump activity_at (sort order stays put).
            assert_eq!(t.remote().unwrap().activity_at, Some(parse_time(&at(-60))));
        }
        assert!(host.notices.borrow().is_empty());

        // Pass 3: Label edit bumps updatedAt with no new comments/reviews/commits.
        *transport.search_json.borrow_mut() = search_pr(&at(420), "sha-3");
        assert!(pollster::block_on(sync_once(&forges, &host, &opts, 2)).is_empty());
        assert_eq!(*transport.activity_calls.borrow(), 2);
        assert_eq!(
            host.store.borrow().get(id).unwrap().state,
            TaskState::Settled
        );
        assert!(host.notices.borrow().is_empty());

        // Pass 4: Bob requests changes -> wakes to Active with unread pip and summary.
        // Also verify detail.updatedAt (at 610) advances remote_updated_at past search (at 600).
        *transport.search_json.borrow_mut() = search_pr(&at(600), "sha-3");
        *transport.activity_json.borrow_mut() = Some(format!(
            r#"{{"data": {{
                "viewer": {{"login": "ben"}},
                "r0": {{"d0": {{
                    "updatedAt": "{t610}",
                    "headRefOid": "sha-3",
                    "comments": {{"nodes": []}},
                    "reviews": {{"nodes": [
                        {{"state": "CHANGES_REQUESTED", "submittedAt": "{t610}",
                         "author": {{"__typename": "User", "login": "bob"}}, "comments": {{"nodes": []}}}}
                    ]}},
                    "reviewThreads": {{"nodes": []}},
                    "commits": {{"nodes": []}}
                }}}}
            }}}}"#,
            t610 = at(610),
        ));
        assert!(pollster::block_on(sync_once(&forges, &host, &opts, 3)).is_empty());
        {
            let store = host.store.borrow();
            let t = store.get(id).unwrap();
            assert_eq!(t.state, TaskState::Active);
            assert!(t.unseen);
            assert_eq!(t.remote().unwrap().remote_updated_at, parse_time(&at(610)));
            assert_eq!(t.remote().unwrap().activity_at, Some(parse_time(&at(610))));
        }
        assert_eq!(
            host.notices.borrow().as_slice(),
            ["o/r #5: Changes requested by @bob"]
        );

        // Pass 5: Mark seen in Active. Ben replies -> no pip. Alice submits a
        // review with an inline comment -> pip lights up via review.comments.
        host.store.borrow_mut().mark_seen(id);
        host.notices.borrow_mut().clear();
        *transport.search_json.borrow_mut() = search_pr(&at(720), "sha-3");
        *transport.activity_json.borrow_mut() = Some(format!(
            r#"{{"data": {{
                "viewer": {{"login": "ben"}},
                "r0": {{"d0": {{
                    "updatedAt": "{t720}",
                    "headRefOid": "sha-3",
                    "comments": {{"nodes": [
                        {{"id": "c3", "createdAt": "{t720}", "author": {{"__typename": "User", "login": "ben"}}}}
                    ]}},
                    "reviews": {{"nodes": []}},
                    "reviewThreads": {{"nodes": []}},
                    "commits": {{"nodes": []}}
                }}}}
            }}}}"#,
            t720 = at(720),
        ));
        assert!(pollster::block_on(sync_once(&forges, &host, &opts, 4)).is_empty());
        assert!(!host.store.borrow().get(id).unwrap().unseen);

        *transport.search_json.borrow_mut() = search_pr(&at(900), "sha-3");
        *transport.activity_json.borrow_mut() = Some(format!(
            r#"{{"data": {{
                "viewer": {{"login": "ben"}},
                "r0": {{"d0": {{
                    "updatedAt": "{t900}",
                    "headRefOid": "sha-3",
                    "comments": {{"nodes": []}},
                    "reviews": {{"nodes": [
                        {{"state": "COMMENTED", "submittedAt": "{t900}",
                         "author": {{"__typename": "User", "login": "alice"}},
                         "comments": {{"nodes": [
                             {{"id": "rc1", "createdAt": "{t900}", "author": {{"__typename": "User", "login": "alice"}}}}
                         ]}}}}
                    ]}},
                    "reviewThreads": {{"nodes": []}},
                    "commits": {{"nodes": []}}
                }}}}
            }}}}"#,
            t900 = at(900),
        ));
        assert!(pollster::block_on(sync_once(&forges, &host, &opts, 5)).is_empty());
        assert!(host.store.borrow().get(id).unwrap().unseen);
        assert_eq!(
            host.notices.borrow().as_slice(),
            ["o/r #5: Comment from @alice"]
        );
    }

    #[test]
    fn stage2_defers_on_502_partial_errors_and_null_connections() {
        let base = Utc::now();
        let at = |secs: i64| (base + chrono::Duration::seconds(secs)).to_rfc3339();
        let (transport, forges, host, opts) = scripted_harness(&at(-60), "sha-1");

        assert!(pollster::block_on(sync_once(&forges, &host, &opts, 0)).is_empty());
        let id = "github:github.com/o/r#5";
        host.store.borrow_mut().settle(id).unwrap();

        // 1. 502 error -> defers (remote_updated_at stays at -60s).
        *transport.search_json.borrow_mut() = search_pr(&at(600), "sha-1");
        assert!(pollster::block_on(sync_once(&forges, &host, &opts, 1)).is_empty());
        assert_eq!(
            host.store
                .borrow()
                .get(id)
                .unwrap()
                .remote()
                .unwrap()
                .remote_updated_at,
            parse_time(&at(-60))
        );

        // 2. Partial GraphQL INTERNAL error with null node -> defers (not dropped as missing).
        *transport.activity_json.borrow_mut() = Some(
            r#"{"data": {"viewer": {"login": "ben"}, "r0": {"d0": null}},
                "errors": [{"type": "INTERNAL", "path": ["r0", "d0"], "message": "timeout"}]}"#
                .into(),
        );
        assert!(pollster::block_on(sync_once(&forges, &host, &opts, 2)).is_empty());
        assert_eq!(
            host.store
                .borrow()
                .get(id)
                .unwrap()
                .remote()
                .unwrap()
                .remote_updated_at,
            parse_time(&at(-60))
        );

        // 3. Pathless GraphQL error with null node -> defers (not dropped as missing).
        *transport.activity_json.borrow_mut() = Some(
            r#"{"data": {"viewer": {"login": "ben"}, "r0": {"d0": null}},
                "errors": [{"message": "Something went wrong"}]}"#
                .into(),
        );
        assert!(pollster::block_on(sync_once(&forges, &host, &opts, 3)).is_empty());
        assert_eq!(
            host.store
                .borrow()
                .get(id)
                .unwrap()
                .remote()
                .unwrap()
                .remote_updated_at,
            parse_time(&at(-60))
        );

        // 4. Null nested connection (reviewThreads: null) -> defers instead of empty list.
        *transport.activity_json.borrow_mut() = Some(format!(
            r#"{{"data": {{
                "viewer": {{"login": "ben"}},
                "r0": {{"d0": {{
                    "updatedAt": "{t600}",
                    "headRefOid": "sha-1",
                    "comments": {{"nodes": []}},
                    "reviews": {{"nodes": []}},
                    "reviewThreads": null,
                    "commits": {{"nodes": []}}
                }}}}
            }}}}"#,
            t600 = at(600),
        ));
        assert!(pollster::block_on(sync_once(&forges, &host, &opts, 4)).is_empty());
        assert_eq!(
            host.store
                .borrow()
                .get(id)
                .unwrap()
                .remote()
                .unwrap()
                .remote_updated_at,
            parse_time(&at(-60))
        );

        // 5. Recovery returns Alice's comment -> wakes!
        *transport.activity_json.borrow_mut() = Some(format!(
            r#"{{"data": {{
                "viewer": {{"login": "ben"}},
                "r0": {{"d0": {{
                    "updatedAt": "{t600}",
                    "headRefOid": "sha-1",
                    "comments": {{"nodes": [
                        {{"id": "c1", "createdAt": "{t600}", "author": {{"__typename": "User", "login": "alice"}}}}
                    ]}},
                    "reviews": {{"nodes": []}},
                    "reviewThreads": {{"nodes": []}},
                    "commits": {{"nodes": []}}
                }}}}
            }}}}"#,
            t600 = at(600),
        ));
        assert!(pollster::block_on(sync_once(&forges, &host, &opts, 5)).is_empty());
        assert_eq!(
            host.store.borrow().get(id).unwrap().state,
            TaskState::Active
        );
        assert!(host.store.borrow().get(id).unwrap().unseen);
    }

    #[test]
    fn missing_viewer_login_fails_closed_and_seen_at_blocks_earlier_comments() {
        let base = Utc::now();
        let at = |secs: i64| (base + chrono::Duration::seconds(secs)).to_rfc3339();
        let (transport, forges, host, opts) = scripted_harness(&at(-120), "sha-1");

        assert!(pollster::block_on(sync_once(&forges, &host, &opts, 0)).is_empty());
        let id = "github:github.com/o/r#5";
        // User settles right now (~base); Alice's comment at base - 30s happened
        // before settle and must not re-wake on the next poll.
        host.store.borrow_mut().settle(id).unwrap();

        // Missing viewer login -> defers instead of waking on self comment!
        *transport.search_json.borrow_mut() = search_pr(&at(-30), "sha-1");
        *transport.activity_json.borrow_mut() = Some(format!(
            r#"{{"data": {{
                "viewer": null,
                "r0": {{"d0": {{
                    "updatedAt": "{t}",
                    "headRefOid": "sha-1",
                    "comments": {{"nodes": [
                        {{"id": "c1", "createdAt": "{t}", "author": {{"__typename": "User", "login": "ben"}}}}
                    ]}},
                    "reviews": {{"nodes": []}},
                    "reviewThreads": {{"nodes": []}},
                    "commits": {{"nodes": []}}
                }}}}
            }}}}"#,
            t = at(-30),
        ));
        assert!(pollster::block_on(sync_once(&forges, &host, &opts, 1)).is_empty());
        assert_eq!(
            host.store.borrow().get(id).unwrap().state,
            TaskState::Settled
        );
        assert_eq!(
            host.store
                .borrow()
                .get(id)
                .unwrap()
                .remote()
                .unwrap()
                .remote_updated_at,
            parse_time(&at(-120))
        );

        // Viewer login resolves, and Alice's comment at base - 30s is BEFORE seen_at (~base) -> stays Settled!
        *transport.activity_json.borrow_mut() = Some(format!(
            r#"{{"data": {{
                "viewer": {{"login": "ben"}},
                "r0": {{"d0": {{
                    "updatedAt": "{t}",
                    "headRefOid": "sha-1",
                    "comments": {{"nodes": [
                        {{"id": "c1", "createdAt": "{t}", "author": {{"__typename": "User", "login": "alice"}}}}
                    ]}},
                    "reviews": {{"nodes": []}},
                    "reviewThreads": {{"nodes": []}},
                    "commits": {{"nodes": []}}
                }}}}
            }}}}"#,
            t = at(-30),
        ));
        assert!(pollster::block_on(sync_once(&forges, &host, &opts, 2)).is_empty());
        assert_eq!(
            host.store.borrow().get(id).unwrap().state,
            TaskState::Settled
        );
        assert_eq!(
            host.store
                .borrow()
                .get(id)
                .unwrap()
                .remote()
                .unwrap()
                .remote_updated_at,
            parse_time(&at(-30))
        );
    }

    #[test]
    fn quiet_pass_skips_host_save() {
        let base = Utc::now();
        let at = |secs: i64| (base + chrono::Duration::seconds(secs)).to_rfc3339();
        let (_transport, forges, host, opts) = scripted_harness(&at(-60), "sha-1");

        assert!(pollster::block_on(sync_once(&forges, &host, &opts, 0)).is_empty());
        let saves_after_first = *host.saves.borrow();
        assert_eq!(saves_after_first, 1);

        // Nothing changed on pass 2: host.save() is not called.
        assert!(pollster::block_on(sync_once(&forges, &host, &opts, 1)).is_empty());
        assert_eq!(*host.saves.borrow(), saves_after_first);
    }

    #[test]
    fn deferred_push_is_not_overwritten_by_ci_checks_and_wakes_on_retry() {
        let base = Utc::now();
        let at = |secs: i64| (base + chrono::Duration::seconds(secs)).to_rfc3339();
        let (transport, forges, host, mut opts) = scripted_harness(&at(-60), "sha-1");

        assert!(pollster::block_on(sync_once(&forges, &host, &opts, 0)).is_empty());
        let id = "github:github.com/o/r#5";
        host.store.borrow_mut().mark_seen(id);
        // Set pending checks so checks_due is true even when activity defers.
        host.store.borrow_mut().set_checks(
            id,
            Checks {
                passed: 0,
                failed: 0,
                pending: 1,
                total: 1,
                merge: MergeState::Clean,
                head_sha: "sha-1".into(),
                checked_at: base - chrono::Duration::seconds(30),
            },
        );

        // Pass 1: Alice pushes sha-2, Stage 2 is deferred via max_activity_checks = 0,
        // and set_checks updates CI to sha-2. `r.head_sha` MUST stay sha-1!
        *transport.search_json.borrow_mut() = search_pr(&at(300), "sha-2");
        opts.max_activity_checks = 0;
        assert!(pollster::block_on(sync_once(&forges, &host, &opts, 1)).is_empty());
        host.store.borrow_mut().set_checks(
            id,
            Checks {
                passed: 1,
                failed: 0,
                pending: 0,
                total: 1,
                merge: MergeState::Clean,
                head_sha: "sha-2".into(),
                checked_at: base,
            },
        );
        assert_eq!(
            host.store
                .borrow()
                .get(id)
                .unwrap()
                .remote()
                .unwrap()
                .head_sha
                .as_deref(),
            Some("sha-1")
        );

        // Pass 2: Stage 2 runs with budget restored and catches Alice's push!
        opts.max_activity_checks = 20;
        *transport.activity_json.borrow_mut() = Some(format!(
            r#"{{"data": {{
                "viewer": {{"login": "ben"}},
                "r0": {{"d0": {{
                    "updatedAt": "{t300}",
                    "headRefOid": "sha-2",
                    "comments": {{"nodes": []}},
                    "reviews": {{"nodes": []}},
                    "reviewThreads": {{"nodes": []}},
                    "commits": {{"nodes": [
                        {{"commit": {{"oid": "sha-1", "committedDate": "{t_old}", "author": {{"name": "Ben", "email": null, "user": {{"__typename": "User", "login": "ben"}}}}, "committer": null}}}},
                        {{"commit": {{"oid": "sha-2", "committedDate": "{t300}", "author": {{"name": "Alice", "email": null, "user": {{"__typename": "User", "login": "alice"}}}}, "committer": null}}}}
                    ]}}
                }}}}
            }}}}"#,
            t_old = at(-120),
            t300 = at(300),
        ));
        assert!(pollster::block_on(sync_once(&forges, &host, &opts, 2)).is_empty());
        assert!(host.store.borrow().get(id).unwrap().unseen);
        assert_eq!(
            host.notices.borrow().last().map(String::as_str),
            Some("o/r #5: New commit by @alice")
        );
    }
}
