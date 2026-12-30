//! GitHub activity filtering and evaluation, modeled on Paseo's Better Sidebar.
//!
//! Instead of waking tasks or showing an unread pip on every `updatedAt` bump
//! (which includes your own comments and pushes, bots, labels, title edits,
//! and CI updates), this module inspects the actual comments, reviews, and
//! commits since the last seen timestamp and wakes only on qualifying activity
//! from other non-ignored actors.

use chrono::{DateTime, Duration, Utc};

use crate::model::RemoteKind;

/// Bots ignored by default when `ignore_bots` is enabled.
pub const DEFAULT_IGNORED_ACTORS: &[&str] =
    &["dependabot[bot]", "renovate[bot]", "github-actions[bot]"];

/// Clock-skew tolerance for commit timestamps when the previous head SHA is no
/// longer in the tail commit list (for example after a force-push or rebase).
const COMMIT_SKEW_SECS: i64 = 60;

/// Who performed a comment, review, or commit.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ActivityActor {
    pub login: Option<String>,
    pub is_bot: bool,
    pub email: Option<String>,
}

/// An issue comment, PR conversation comment, or inline review thread comment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActivityComment {
    pub id: String,
    pub created_at: DateTime<Utc>,
    pub actor: ActivityActor,
}

/// A submitted pull request review.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActivityReview {
    /// Uppercase GitHub review state: `CHANGES_REQUESTED`, `APPROVED`,
    /// `COMMENTED`, `PENDING`, `DISMISSED`.
    pub state: String,
    pub submitted_at: DateTime<Utc>,
    pub actor: ActivityActor,
}

/// A commit on a pull request branch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActivityCommit {
    pub oid: String,
    pub committed_date: DateTime<Utc>,
    pub actor: ActivityActor,
    /// Git committer (distinct from `actor`/author on a rebase). If you rebase
    /// and push someone else's commits, your committer identity still filters
    /// them out.
    pub committer: Option<ActivityActor>,
}

/// Stage-2 detail snapshot for one pull request or issue.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ActivityDetail {
    pub updated_at: Option<DateTime<Utc>>,
    pub head_sha: Option<String>,
    pub comments: Vec<ActivityComment>,
    pub reviews: Vec<ActivityReview>,
    pub commits: Vec<ActivityCommit>,
}

/// Configuration for filtering GitHub activity actors.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActivityFilter {
    pub self_login: Option<String>,
    pub self_emails: Vec<String>,
    pub ignore_bots: bool,
    pub ignore_all_bots: bool,
    pub ignored_actors: Vec<String>,
}

impl Default for ActivityFilter {
    fn default() -> Self {
        Self {
            self_login: None,
            self_emails: Vec::new(),
            ignore_bots: true,
            ignore_all_bots: false,
            ignored_actors: DEFAULT_IGNORED_ACTORS
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
        }
    }
}

/// True when `actor` matches the authenticated user by login or email.
fn is_self_actor(actor: &ActivityActor, filter: &ActivityFilter) -> bool {
    let login = actor
        .login
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if let (Some(login), Some(self_login)) = (login, filter.self_login.as_deref()) {
        let self_login = self_login.trim();
        if !self_login.is_empty() && login.eq_ignore_ascii_case(self_login) {
            return true;
        }
    }

    if login.is_none()
        && let Some(email) = actor
            .email
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        && filter
            .self_emails
            .iter()
            .any(|e| e.trim().eq_ignore_ascii_case(email))
    {
        return true;
    }

    false
}

/// True when `actor` is the authenticated user or an ignored bot/actor.
pub fn is_actor_ignored(actor: &ActivityActor, filter: &ActivityFilter) -> bool {
    if is_self_actor(actor, filter) {
        return true;
    }

    let login = actor
        .login
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);

    let is_bot = actor.is_bot || login.as_deref().is_some_and(|l| l.ends_with("[bot]"));
    if filter.ignore_all_bots && is_bot {
        return true;
    }

    if filter.ignore_bots
        && let Some(login) = login.as_deref()
    {
        let login_base = login.strip_suffix("[bot]").unwrap_or(login);
        let ignored = filter.ignored_actors.iter().any(|entry| {
            let entry = entry.trim().to_ascii_lowercase();
            if entry.is_empty() {
                return false;
            }
            // GitHub GraphQL returns `Bot.login` without the `[bot]` suffix
            // (for example `"dependabot"` instead of `"dependabot[bot]"`),
            // while REST and git author names include `[bot]`.
            let entry_base = entry.strip_suffix("[bot]").unwrap_or(&entry);
            entry == login || (is_bot && login_base == entry_base)
        });
        if ignored {
            return true;
        }
    }

    false
}

fn actor_handle(actor: &ActivityActor) -> String {
    match actor
        .login
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(login) => format!("@{login}"),
        None => "someone".to_string(),
    }
}

/// Evaluate Stage-2 detail against the previous `floor` timestamp, optional
/// user acknowledgement time `seen_at`, and optional `baseline_head_sha`,
/// returning the highest-signal wake summary if any.
///
/// Priority matches Paseo's Better Sidebar:
/// `CHANGES_REQUESTED` > `APPROVED` > comments / review thread replies >
/// other submitted reviews (`COMMENTED`) > new commits pushed by others.
///
/// `PENDING` and `DISMISSED` reviews are intentionally excluded (dismissing an
/// older review is not new review feedback).
pub fn evaluate_activity(
    kind: RemoteKind,
    detail: &ActivityDetail,
    floor: DateTime<Utc>,
    seen_at: Option<DateTime<Utc>>,
    baseline_head_sha: Option<&str>,
    filter: &ActivityFilter,
) -> Option<String> {
    let is_pr = kind == RemoteKind::PullRequest;

    // 1. Fresh PR reviews (excluding PENDING and DISMISSED).
    let mut fresh_reviews: Vec<&ActivityReview> = if is_pr {
        detail
            .reviews
            .iter()
            .filter(|r| {
                r.submitted_at > floor
                    && !r.state.eq_ignore_ascii_case("PENDING")
                    && !r.state.eq_ignore_ascii_case("DISMISSED")
                    && !is_actor_ignored(&r.actor, filter)
            })
            .collect()
    } else {
        Vec::new()
    };
    fresh_reviews.sort_by_key(|r| std::cmp::Reverse(r.submitted_at));

    // 2. Fresh issue, PR, and review-thread comments.
    let mut fresh_comments: Vec<&ActivityComment> = detail
        .comments
        .iter()
        .filter(|c| c.created_at > floor && !is_actor_ignored(&c.actor, filter))
        .collect();
    fresh_comments.sort_by_key(|c| std::cmp::Reverse(c.created_at));

    if let Some(changes_req) = fresh_reviews
        .iter()
        .find(|r| r.state.eq_ignore_ascii_case("CHANGES_REQUESTED"))
    {
        return Some(format!(
            "Changes requested by {}",
            actor_handle(&changes_req.actor)
        ));
    }

    if let Some(approved) = fresh_reviews
        .iter()
        .find(|r| r.state.eq_ignore_ascii_case("APPROVED"))
    {
        return Some(format!("Approved by {}", actor_handle(&approved.actor)));
    }

    if let Some(latest) = fresh_comments.first() {
        return Some(if fresh_comments.len() == 1 {
            format!("Comment from {}", actor_handle(&latest.actor))
        } else {
            format!(
                "{} comments (latest {})",
                fresh_comments.len(),
                actor_handle(&latest.actor)
            )
        });
    }

    if let Some(review) = fresh_reviews.first() {
        return Some(format!("Review from {}", actor_handle(&review.actor)));
    }

    // 3. New commits pushed to the PR branch by others.
    if is_pr
        && let Some(head_sha) = detail.head_sha.as_deref()
        && baseline_head_sha != Some(head_sha)
    {
        // If the push already landed before the user acknowledged (settled,
        // archived, or marked seen) the task, do not re-wake on it.
        let pushed_before_seen = match (seen_at, detail.updated_at) {
            (Some(seen), Some(updated)) => updated <= seen,
            _ => false,
        };
        if pushed_before_seen {
            return None;
        }
        let skew_floor = floor - Duration::seconds(COMMIT_SKEW_SECS);
        let candidates: Vec<&ActivityCommit> = match baseline_head_sha {
            Some(base) => {
                if let Some(idx) = detail.commits.iter().rposition(|c| c.oid == base) {
                    // When `detail.updated_at` is present and newer than `seen_at`,
                    // take commits after `base` so locally authored commits pushed
                    // after acknowledgement still wake (a rare CI/metadata bump in
                    // the 2-minute window between a pre-settle push and the next
                    // poll is an accepted tradeoff because GitHub does not expose
                    // per-commit push timestamps on this query). Without
                    // `updated_at`, fall back to the timestamp floor.
                    if detail.updated_at.is_some() {
                        detail.commits[idx + 1..].iter().collect()
                    } else {
                        detail.commits[idx + 1..]
                            .iter()
                            .filter(|c| c.committed_date >= skew_floor)
                            .collect()
                    }
                } else {
                    detail
                        .commits
                        .iter()
                        .filter(|c| c.oid != base && c.committed_date >= skew_floor)
                        .collect()
                }
            }
            None => detail
                .commits
                .iter()
                .filter(|c| c.committed_date > floor)
                .collect(),
        };
        let mut fresh_commits: Vec<&ActivityCommit> = candidates
            .into_iter()
            .filter(|c| {
                !is_actor_ignored(&c.actor, filter)
                    && !c
                        .committer
                        .as_ref()
                        .is_some_and(|cm| is_self_actor(cm, filter))
            })
            .collect();
        fresh_commits.sort_by_key(|c| std::cmp::Reverse(c.committed_date));

        if let Some(latest) = fresh_commits.first() {
            return Some(if fresh_commits.len() == 1 {
                format!("New commit by {}", actor_handle(&latest.actor))
            } else {
                format!(
                    "{} new commits (latest {})",
                    fresh_commits.len(),
                    actor_handle(&latest.actor)
                )
            });
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    fn user(login: &str) -> ActivityActor {
        ActivityActor {
            login: Some(login.into()),
            is_bot: false,
            email: None,
        }
    }

    fn bot(login: &str) -> ActivityActor {
        ActivityActor {
            login: Some(login.into()),
            is_bot: true,
            email: None,
        }
    }

    fn filter(self_login: &str) -> ActivityFilter {
        ActivityFilter {
            self_login: Some(self_login.into()),
            ..Default::default()
        }
    }

    #[test]
    fn ignores_self_and_configured_bots_including_graphql_bot_logins() {
        let f = filter("benthecarman");
        assert!(is_actor_ignored(&user("BenTheCarman"), &f));
        assert!(is_actor_ignored(&bot("dependabot[bot]"), &f));
        // GraphQL returns Bot.login without the `[bot]` suffix.
        assert!(is_actor_ignored(&bot("dependabot"), &f));
        assert!(is_actor_ignored(&bot("github-actions"), &f));
        assert!(is_actor_ignored(&bot("renovate"), &f));
        // Non-ignored review bots still wake unless ignore_all_bots is set.
        assert!(!is_actor_ignored(&bot("coderabbitai"), &f));
        assert!(!is_actor_ignored(&bot("coderabbitai[bot]"), &f));
        // A human account does not match a `[bot]` entry.
        assert!(!is_actor_ignored(&user("dependabot"), &f));

        let mut all_bots = f.clone();
        all_bots.ignore_all_bots = true;
        assert!(is_actor_ignored(&bot("coderabbitai"), &all_bots));
        assert!(is_actor_ignored(&user("some-app[bot]"), &all_bots));
    }

    #[test]
    fn ignores_unlinked_commit_matching_self_email() {
        let mut f = filter("benthecarman");
        f.self_emails = vec!["ben@example.com".into()];
        let commit_actor = ActivityActor {
            login: None,
            is_bot: false,
            email: Some("Ben@Example.com".into()),
        };
        assert!(is_actor_ignored(&commit_actor, &f));

        let other_email = ActivityActor {
            login: None,
            is_bot: false,
            email: Some("alice@example.com".into()),
        };
        assert!(!is_actor_ignored(&other_email, &f));
    }

    #[test]
    fn changes_requested_outranks_approved_comments_and_commits() {
        let floor = ts("2026-12-05T15:00:00Z");
        let detail = ActivityDetail {
            updated_at: Some(ts("2026-12-05T15:10:00Z")),
            head_sha: Some("sha-2".into()),
            comments: vec![ActivityComment {
                id: "c1".into(),
                created_at: ts("2026-12-05T15:09:00Z"),
                actor: user("alice"),
            }],
            reviews: vec![
                ActivityReview {
                    state: "APPROVED".into(),
                    submitted_at: ts("2026-12-05T15:08:00Z"),
                    actor: user("carol"),
                },
                ActivityReview {
                    state: "CHANGES_REQUESTED".into(),
                    submitted_at: ts("2026-12-05T15:10:00Z"),
                    actor: user("bob"),
                },
            ],
            commits: vec![ActivityCommit {
                oid: "sha-2".into(),
                committed_date: ts("2026-12-05T15:05:00Z"),
                actor: user("dave"),
                committer: None,
            }],
        };

        let got = evaluate_activity(
            RemoteKind::PullRequest,
            &detail,
            floor,
            None,
            Some("sha-1"),
            &filter("benthecarman"),
        );
        assert_eq!(got.as_deref(), Some("Changes requested by @bob"));
    }

    #[test]
    fn self_comments_reviews_pushes_and_rebases_do_not_wake() {
        let floor = ts("2026-12-05T15:00:00Z");
        let detail = ActivityDetail {
            updated_at: Some(ts("2026-12-05T15:06:00Z")),
            head_sha: Some("sha-3".into()),
            comments: vec![
                ActivityComment {
                    id: "c1".into(),
                    created_at: ts("2026-12-05T15:05:00Z"),
                    actor: user("benthecarman"),
                },
                ActivityComment {
                    id: "c2".into(),
                    created_at: ts("2026-12-05T15:06:00Z"),
                    actor: bot("github-actions"),
                },
            ],
            reviews: vec![ActivityReview {
                state: "COMMENTED".into(),
                submitted_at: ts("2026-12-05T15:05:00Z"),
                actor: user("benthecarman"),
            }],
            commits: vec![
                ActivityCommit {
                    oid: "sha-1".into(),
                    committed_date: ts("2026-12-05T14:00:00Z"),
                    actor: user("alice"),
                    committer: None,
                },
                ActivityCommit {
                    oid: "sha-2".into(),
                    committed_date: ts("2026-12-05T15:04:00Z"),
                    actor: user("benthecarman"),
                    committer: Some(user("benthecarman")),
                },
                // Alice's commit rebased and pushed by Ben (committer is Ben).
                ActivityCommit {
                    oid: "sha-3".into(),
                    committed_date: ts("2026-12-05T15:05:00Z"),
                    actor: user("alice"),
                    committer: Some(user("benthecarman")),
                },
            ],
        };

        assert_eq!(
            evaluate_activity(
                RemoteKind::PullRequest,
                &detail,
                floor,
                None,
                Some("sha-1"),
                &filter("benthecarman"),
            ),
            None
        );
    }

    #[test]
    fn other_commits_wake_including_locally_authored_commit_pushed_after_base() {
        let floor = ts("2026-12-05T15:00:00Z");
        let detail = ActivityDetail {
            updated_at: Some(ts("2026-12-05T15:02:00Z")),
            head_sha: Some("sha-2".into()),
            comments: vec![],
            reviews: vec![],
            commits: vec![
                ActivityCommit {
                    oid: "sha-1".into(),
                    committed_date: ts("2026-12-05T14:00:00Z"),
                    actor: user("benthecarman"),
                    committer: None,
                },
                ActivityCommit {
                    oid: "sha-2".into(),
                    committed_date: ts("2026-12-05T14:50:00Z"),
                    actor: user("carol"),
                    committer: Some(user("carol")),
                },
            ],
        };

        let got = evaluate_activity(
            RemoteKind::PullRequest,
            &detail,
            floor,
            None,
            Some("sha-1"),
            &filter("benthecarman"),
        );
        assert_eq!(got.as_deref(), Some("New commit by @carol"));

        // If the user acknowledged/settled the task after the push landed,
        // the commit does not re-wake it even when `sha-1` is in the tail.
        assert_eq!(
            evaluate_activity(
                RemoteKind::PullRequest,
                &detail,
                ts("2026-12-05T15:03:00Z"),
                Some(ts("2026-12-05T15:03:00Z")),
                Some("sha-1"),
                &filter("benthecarman"),
            ),
            None
        );
    }

    #[test]
    fn pending_and_dismissed_reviews_are_ignored() {
        let floor = ts("2026-12-05T15:00:00Z");
        let detail = ActivityDetail {
            updated_at: Some(ts("2026-12-05T15:06:00Z")),
            head_sha: Some("sha-1".into()),
            comments: vec![],
            reviews: vec![
                ActivityReview {
                    state: "PENDING".into(),
                    submitted_at: ts("2026-12-05T15:05:00Z"),
                    actor: user("bob"),
                },
                ActivityReview {
                    state: "DISMISSED".into(),
                    submitted_at: ts("2026-12-05T15:06:00Z"),
                    actor: user("carol"),
                },
            ],
            commits: vec![],
        };
        assert_eq!(
            evaluate_activity(
                RemoteKind::PullRequest,
                &detail,
                floor,
                None,
                Some("sha-1"),
                &filter("benthecarman"),
            ),
            None
        );
    }
}
