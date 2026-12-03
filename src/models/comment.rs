use super::user::User;
use chrono::{DateTime, FixedOffset, Utc};
use serde::Serialize;
use uuid::Uuid;

#[derive(Serialize)]
pub struct CommentResponse {
    pub id: Uuid,
    pub post_id: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_comment_id: Option<Uuid>,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user: Option<User>,
    pub created_at: Option<DateTime<Utc>>,
    pub updated_at: Option<DateTime<Utc>>,
}

fn to_utc(value: Option<DateTime<FixedOffset>>) -> Option<DateTime<Utc>> {
    value.map(|dt| dt.with_timezone(&Utc))
}

impl CommentResponse {
    pub fn from_entity(comment: crate::entities::post_comments::Model, user: Option<User>) -> Self {
        Self {
            id: comment.id,
            post_id: comment.post_id,
            parent_comment_id: comment.parent_comment_id,
            text: comment.text,
            user,
            created_at: to_utc(comment.created_at),
            updated_at: to_utc(comment.updated_at),
        }
    }
}

/// The post a managed comment belongs to (dashboard listing).
#[derive(Serialize, Clone)]
pub struct CommentPostSummary {
    pub id: Uuid,
    pub title: String,
    pub slug: String,
}

/// A comment as seen by the post owner (or an admin) in the dashboard:
/// the public shape plus its moderation state and post. Unlike
/// [`CommentResponse`], hidden and spam comments are included.
#[derive(Serialize)]
pub struct ManagedCommentResponse {
    #[serde(flatten)]
    pub comment: CommentResponse,
    /// `visible`, `hidden` or `spam`.
    pub status: String,
    pub moderated_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub post: Option<CommentPostSummary>,
    /// Pending reports on this comment.
    pub reports: CommentReportSummary,
}

/// Pending reports of one comment, for the dashboard row.
#[derive(Serialize, Default, Debug, Clone, PartialEq, Eq)]
pub struct CommentReportSummary {
    /// Number of `pending` reports.
    pub pending: i64,
    /// Distinct reasons of the pending reports, most frequent first.
    pub reasons: Vec<String>,
}

/// One report of a comment, as shown to the post owner. The reporter is not
/// disclosed.
#[derive(Serialize)]
pub struct CommentReportResponse {
    pub id: Uuid,
    pub comment_id: Uuid,
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<String>,
    /// `pending`, `reviewed` or `dismissed`.
    pub status: String,
    pub created_at: DateTime<Utc>,
    pub reviewed_at: Option<DateTime<Utc>>,
}

impl From<crate::entities::comment_reports::Model> for CommentReportResponse {
    fn from(r: crate::entities::comment_reports::Model) -> Self {
        Self {
            id: r.id,
            comment_id: r.comment_id,
            reason: r.reason,
            details: r.details,
            status: r.status,
            created_at: r.created_at.with_timezone(&Utc),
            reviewed_at: to_utc(r.reviewed_at),
        }
    }
}

/// Result of resolving the pending reports of a comment.
#[derive(Serialize)]
pub struct ResolvedCommentReports {
    pub comment_id: Uuid,
    /// `reviewed` or `dismissed`.
    pub status: String,
    /// How many pending reports were resolved.
    pub resolved: u64,
}

impl ManagedCommentResponse {
    pub fn from_entity(
        comment: crate::entities::post_comments::Model,
        user: Option<User>,
        post: Option<CommentPostSummary>,
        reports: CommentReportSummary,
    ) -> Self {
        let status = comment.status.clone();
        let moderated_at = to_utc(comment.moderated_at);
        Self {
            comment: CommentResponse::from_entity(comment, user),
            status,
            moderated_at,
            post,
            reports,
        }
    }
}

/// Live comments on the caller's posts per moderation status
/// (`GET /api/posts/me/comments/counts`). `all` is the sum of the status
/// buckets; `reported` (comments with a pending report, any status) overlaps
/// them and is not part of `all`.
#[derive(Serialize, Debug, Default, PartialEq, Eq)]
pub struct CommentStatusCounts {
    pub all: i64,
    pub visible: i64,
    pub hidden: i64,
    pub spam: i64,
    pub reported: i64,
}

impl CommentStatusCounts {
    /// From `(status, count)` rows; unknown statuses only count toward `all`.
    pub fn from_rows(rows: impl IntoIterator<Item = (String, i64)>) -> Self {
        let mut counts = Self::default();
        for (status, count) in rows {
            counts.all += count;
            match status.as_str() {
                "visible" => counts.visible += count,
                "hidden" => counts.hidden += count,
                "spam" => counts.spam += count,
                _ => {}
            }
        }
        counts
    }
}
