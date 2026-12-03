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
}

impl ManagedCommentResponse {
    pub fn from_entity(
        comment: crate::entities::post_comments::Model,
        user: Option<User>,
        post: Option<CommentPostSummary>,
    ) -> Self {
        let status = comment.status.clone();
        let moderated_at = to_utc(comment.moderated_at);
        Self {
            comment: CommentResponse::from_entity(comment, user),
            status,
            moderated_at,
            post,
        }
    }
}

/// Live comments on the caller's posts per moderation status
/// (`GET /api/posts/me/comments/counts`). `all` is the sum of the buckets.
#[derive(Serialize, Debug, Default, PartialEq, Eq)]
pub struct CommentStatusCounts {
    pub all: i64,
    pub visible: i64,
    pub hidden: i64,
    pub spam: i64,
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
