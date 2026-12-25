//! Comment reports (PIL-38): readers report a comment, the post owner (or a
//! super admin) reviews them from the dashboard. Hiding, marking spam or
//! deleting a comment settles its pending reports as `reviewed`.

use crate::entities::{comment_reports, post_comments, posts};
use crate::models::comment::{CommentReportResponse, CommentReportSummary, ResolvedCommentReports};
use crate::services::comment::{
    CommentError, CommentStatus, can_moderate, find_live_comment, interactable_post,
};
use chrono::Utc;
use sea_orm::sea_query::{Expr, Func, Query};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseConnection, DbBackend, DbErr, EntityTrait,
    FromQueryResult, QueryFilter, QueryOrder, QuerySelect, Statement,
};
use std::collections::HashMap;
use uuid::Uuid;

/// `comment_reports.status` of a report awaiting review.
pub const PENDING: &str = "pending";

/// How the post owner settles pending reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReportReview {
    /// The report was acted on (or the comment was hidden/spam/deleted).
    Reviewed,
    /// The report was rejected; the comment stays as it is.
    Dismissed,
}

impl ReportReview {
    pub const CHOICES: [&'static str; 2] = ["reviewed", "dismissed"];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Reviewed => "reviewed",
            Self::Dismissed => "dismissed",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "reviewed" => Some(Self::Reviewed),
            "dismissed" => Some(Self::Dismissed),
            _ => None,
        }
    }
}

/// `EXISTS (pending report on post_comments.id)`, for `?status=reported`.
pub(crate) fn has_pending_reports() -> Expr {
    use sea_orm::sea_query::ExprTrait;
    Expr::exists(
        Query::select()
            .expr(Expr::val(1))
            .from(comment_reports::Entity)
            .and_where(
                Expr::col((comment_reports::Entity, comment_reports::Column::CommentId))
                    .equals((post_comments::Entity, post_comments::Column::Id)),
            )
            .and_where(
                Expr::col((comment_reports::Entity, comment_reports::Column::Status)).eq(PENDING),
            )
            .to_owned(),
    )
}

/// Marks every pending report of `comment_id` as `review`, returning how many
/// changed.
pub(crate) async fn review_pending<C: ConnectionTrait>(
    conn: &C,
    comment_id: Uuid,
    reviewer_id: Uuid,
    review: ReportReview,
) -> Result<u64, DbErr> {
    let result = comment_reports::Entity::update_many()
        .col_expr(comment_reports::Column::Status, Expr::val(review.as_str()))
        .col_expr(
            comment_reports::Column::ReviewedAt,
            Expr::val(Utc::now().fixed_offset()),
        )
        .col_expr(comment_reports::Column::ReviewedBy, Expr::val(reviewer_id))
        .filter(comment_reports::Column::CommentId.eq(comment_id))
        .filter(comment_reports::Column::Status.eq(PENDING))
        .exec(conn)
        .await?;
    Ok(result.rows_affected)
}

#[derive(FromQueryResult)]
struct ReasonCountRow {
    comment_id: Uuid,
    reason: String,
    count: i64,
}

/// Pending-report summaries of `comment_ids` (comments without pending
/// reports are absent). No query when `comment_ids` is empty.
pub(crate) async fn pending_summaries(
    db: &DatabaseConnection,
    comment_ids: &[Uuid],
) -> Result<HashMap<Uuid, CommentReportSummary>, DbErr> {
    if comment_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = comment_reports::Entity::find()
        .select_only()
        .column(comment_reports::Column::CommentId)
        .column(comment_reports::Column::Reason)
        .column_as(
            Expr::from(Func::count(Expr::col((
                comment_reports::Entity,
                comment_reports::Column::Id,
            )))),
            "count",
        )
        .filter(comment_reports::Column::CommentId.is_in(comment_ids.iter().copied()))
        .filter(comment_reports::Column::Status.eq(PENDING))
        .group_by(comment_reports::Column::CommentId)
        .group_by(comment_reports::Column::Reason)
        .into_model::<ReasonCountRow>()
        .all(db)
        .await?;
    Ok(summarize(
        rows.into_iter().map(|r| (r.comment_id, r.reason, r.count)),
    ))
}

/// Folds `(comment_id, reason, count)` rows into per-comment summaries,
/// reasons ordered by count (desc) then name.
fn summarize(
    rows: impl IntoIterator<Item = (Uuid, String, i64)>,
) -> HashMap<Uuid, CommentReportSummary> {
    let mut by_comment: HashMap<Uuid, Vec<(String, i64)>> = HashMap::new();
    for (comment_id, reason, count) in rows {
        by_comment
            .entry(comment_id)
            .or_default()
            .push((reason, count));
    }
    by_comment
        .into_iter()
        .map(|(comment_id, mut reasons)| {
            reasons.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            let summary = CommentReportSummary {
                pending: reasons.iter().map(|(_, c)| c).sum(),
                reasons: reasons.into_iter().map(|(r, _)| r).collect(),
            };
            (comment_id, summary)
        })
        .collect()
}

/// `POST /api/posts/{id}/comments/{comment_id}/reports`. Like post reports,
/// a repeat report by the same user is silently ignored (always 201), so the
/// response never reveals whether the comment was already reported. Only
/// visible comments on interactable posts can be reported; reporting your
/// own comment is a 400.
pub async fn report_comment(
    db: &DatabaseConnection,
    post_id: Uuid,
    comment_id: Uuid,
    reporter_id: Uuid,
    reason: &str,
    details: Option<String>,
) -> Result<(), CommentError> {
    if interactable_post(db, post_id).await?.is_none() {
        return Err(CommentError::PostNotFound);
    }
    let comment = find_live_comment(db, post_id, comment_id).await?;
    if comment.status != CommentStatus::Visible.as_str() {
        return Err(CommentError::CommentNotFound);
    }
    if comment.created_by == reporter_id {
        return Err(CommentError::CannotReportOwnComment);
    }
    let details = details.filter(|d| !d.trim().is_empty());
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        "INSERT INTO comment_reports (id, comment_id, reporter_id, reason, details, status, created_at) \
         VALUES ($1, $2, $3, $4, $5, 'pending', $6) \
         ON CONFLICT (comment_id, reporter_id) DO NOTHING",
        vec![
            Uuid::now_v7().into(),
            comment_id.into(),
            reporter_id.into(),
            reason.into(),
            details.into(),
            Utc::now().into(),
        ],
    );
    db.execute_raw(stmt).await?;
    Ok(())
}

/// The comment and its post, once `user_id` is allowed to moderate it.
async fn moderated_comment(
    db: &DatabaseConnection,
    post_id: Uuid,
    comment_id: Uuid,
    user_id: Uuid,
    is_admin: bool,
) -> Result<post_comments::Model, CommentError> {
    let comment = find_live_comment(db, post_id, comment_id).await?;
    let Some(post) = posts::Entity::find_by_id(post_id).one(db).await? else {
        return Err(CommentError::PostNotFound);
    };
    if !can_moderate(user_id, post.created_by, is_admin) {
        return Err(CommentError::NotOwner);
    }
    Ok(comment)
}

/// Maximum reports returned for one comment.
const MAX_LISTED_REPORTS: u64 = 100;

/// `GET /api/posts/{id}/comments/{comment_id}/reports`: the comment's reports
/// (pending first, then newest), for the post owner or a super admin.
pub async fn list_comment_reports(
    db: &DatabaseConnection,
    post_id: Uuid,
    comment_id: Uuid,
    user_id: Uuid,
    is_admin: bool,
) -> Result<Vec<CommentReportResponse>, CommentError> {
    moderated_comment(db, post_id, comment_id, user_id, is_admin).await?;
    let pending_first = {
        use sea_orm::sea_query::ExprTrait;
        Expr::col((comment_reports::Entity, comment_reports::Column::Status)).eq(PENDING)
    };
    let reports = comment_reports::Entity::find()
        .filter(comment_reports::Column::CommentId.eq(comment_id))
        .order_by(pending_first, sea_orm::Order::Desc)
        .order_by_desc(comment_reports::Column::CreatedAt)
        .limit(MAX_LISTED_REPORTS)
        .all(db)
        .await?;
    Ok(reports.into_iter().map(Into::into).collect())
}

/// `PATCH /api/posts/{id}/comments/{comment_id}/reports`: marks every pending
/// report `reviewed` or `dismissed` (post owner or super admin). 409 when
/// there is nothing pending.
pub async fn resolve_comment_reports(
    db: &DatabaseConnection,
    post_id: Uuid,
    comment_id: Uuid,
    review: ReportReview,
    user_id: Uuid,
    is_admin: bool,
) -> Result<ResolvedCommentReports, CommentError> {
    moderated_comment(db, post_id, comment_id, user_id, is_admin).await?;
    let resolved = review_pending(db, comment_id, user_id, review).await?;
    if resolved == 0 {
        return Err(CommentError::NoPendingReports);
    }
    Ok(ResolvedCommentReports {
        comment_id,
        status: review.as_str().to_string(),
        resolved,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult};

    const OWNER: &str = "0190a000-0000-7000-8000-00000000000a";
    const AUTHOR: &str = "0190a000-0000-7000-8000-00000000000b";
    const READER: &str = "0190a000-0000-7000-8000-00000000000c";
    const POST: &str = "0190a000-0000-7000-8000-0000000000a1";
    const COMMENT: &str = "0190a000-0000-7000-8000-0000000000c1";

    fn id(raw: &str) -> Uuid {
        Uuid::parse_str(raw).unwrap()
    }

    fn post_row() -> posts::Model {
        posts::Model {
            id: id(POST),
            created_at: None,
            updated_at: None,
            title: "My post".into(),
            created_by: id(OWNER),
            body: None,
            slug: "my-post".into(),
            photo_url: None,
            published: Some(true),
            published_at: None,
            hidden_at: None,
            view_count: None,
            like_count: None,
            bookmark_count: None,
            guild_id: None,
        }
    }

    fn comment_row(status: CommentStatus) -> post_comments::Model {
        post_comments::Model {
            id: id(COMMENT),
            created_at: None,
            updated_at: None,
            deleted_at: None,
            text: "buy cheap followers".into(),
            post_id: id(POST),
            parent_comment_id: None,
            created_by: id(AUTHOR),
            status: status.as_str().into(),
            moderated_at: None,
            moderated_by: None,
        }
    }

    fn report_row(status: &str) -> comment_reports::Model {
        comment_reports::Model {
            id: Uuid::now_v7(),
            comment_id: id(COMMENT),
            reporter_id: Some(id(READER)),
            reason: "spam".into(),
            details: Some("ads".into()),
            status: status.into(),
            created_at: Utc::now().fixed_offset(),
            reviewed_at: None,
            reviewed_by: None,
        }
    }

    fn exec(rows: u64) -> MockExecResult {
        MockExecResult {
            last_insert_id: 0,
            rows_affected: rows,
        }
    }

    fn statements(db: DatabaseConnection) -> Vec<String> {
        db.into_transaction_log()
            .iter()
            .flat_map(|t| t.statements().iter().map(|s| s.to_string()))
            .collect()
    }

    /// `find_active_post`, then the comment.
    fn reportable(status: CommentStatus) -> MockDatabase {
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![post_row()]])
            .append_query_results([vec![comment_row(status)]])
    }

    #[tokio::test]
    async fn reader_reports_a_visible_comment() {
        let db = reportable(CommentStatus::Visible)
            .append_exec_results([exec(1)])
            .into_connection();
        report_comment(
            &db,
            id(POST),
            id(COMMENT),
            id(READER),
            "spam",
            Some(" ".into()),
        )
        .await
        .expect("reader may report");
        let log = statements(db);
        let insert = log.iter().find(|s| s.starts_with("INSERT")).unwrap();
        assert!(
            insert.contains("ON CONFLICT (comment_id, reporter_id) DO NOTHING"),
            "{insert}"
        );
        assert!(insert.contains(&format!("'{READER}'")), "{insert}");
        assert!(
            insert.contains("NULL"),
            "blank details stored as NULL: {insert}"
        );
    }

    #[tokio::test]
    async fn own_and_hidden_comments_cannot_be_reported() {
        let db = reportable(CommentStatus::Visible).into_connection();
        let err = report_comment(&db, id(POST), id(COMMENT), id(AUTHOR), "spam", None)
            .await
            .unwrap_err();
        assert!(
            matches!(err, CommentError::CannotReportOwnComment),
            "{err:?}"
        );

        for status in [CommentStatus::Hidden, CommentStatus::Spam] {
            let db = reportable(status).into_connection();
            let err = report_comment(&db, id(POST), id(COMMENT), id(READER), "spam", None)
                .await
                .unwrap_err();
            assert!(matches!(err, CommentError::CommentNotFound), "{err:?}");
            assert!(!statements(db).iter().any(|s| s.starts_with("INSERT")));
        }
    }

    #[tokio::test]
    async fn post_owner_resolves_pending_reports() {
        for review in [ReportReview::Reviewed, ReportReview::Dismissed] {
            let db = MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![comment_row(CommentStatus::Visible)]])
                .append_query_results([vec![post_row()]])
                .append_exec_results([exec(3)])
                .into_connection();
            let res = resolve_comment_reports(&db, id(POST), id(COMMENT), review, id(OWNER), false)
                .await
                .expect("post owner may resolve");
            assert_eq!(res.resolved, 3);
            assert_eq!(res.status, review.as_str());
            let log = statements(db);
            let update = log.iter().find(|s| s.starts_with("UPDATE")).unwrap();
            assert!(
                update.contains(&format!("\"status\" = '{}'", review.as_str())),
                "{update}"
            );
            assert!(update.contains("\"status\" = 'pending'"), "{update}");
            assert!(
                update.contains(&format!("\"reviewed_by\" = '{OWNER}'")),
                "{update}"
            );
        }
    }

    #[tokio::test]
    async fn resolving_without_pending_reports_conflicts() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![comment_row(CommentStatus::Visible)]])
            .append_query_results([vec![post_row()]])
            .append_exec_results([exec(0)])
            .into_connection();
        let err = resolve_comment_reports(
            &db,
            id(POST),
            id(COMMENT),
            ReportReview::Dismissed,
            id(OWNER),
            false,
        )
        .await
        .err()
        .expect("expected an error");
        assert!(matches!(err, CommentError::NoPendingReports), "{err:?}");
    }

    #[tokio::test]
    async fn only_post_owner_or_admin_reviews_reports() {
        // The comment author and other readers are refused, for both the
        // resolve and the list endpoint, without touching the reports.
        for user in [AUTHOR, READER] {
            let db = MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![comment_row(CommentStatus::Visible)]])
                .append_query_results([vec![post_row()]])
                .into_connection();
            let err = resolve_comment_reports(
                &db,
                id(POST),
                id(COMMENT),
                ReportReview::Dismissed,
                id(user),
                false,
            )
            .await
            .err()
            .expect("expected an error");
            assert!(matches!(err, CommentError::NotOwner), "{user}: {err:?}");
            assert!(!statements(db).iter().any(|s| s.starts_with("UPDATE")));

            let db = MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![comment_row(CommentStatus::Visible)]])
                .append_query_results([vec![post_row()]])
                .into_connection();
            let err = list_comment_reports(&db, id(POST), id(COMMENT), id(user), false)
                .await
                .err()
                .expect("expected an error");
            assert!(matches!(err, CommentError::NotOwner), "{user}: {err:?}");
            assert!(
                !statements(db)
                    .iter()
                    .any(|s| s.contains("FROM \"comment_reports\""))
            );
        }

        // A super admin may list reports on anyone's post.
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![comment_row(CommentStatus::Visible)]])
            .append_query_results([vec![post_row()]])
            .append_query_results([vec![report_row("pending"), report_row("dismissed")]])
            .into_connection();
        let reports = list_comment_reports(&db, id(POST), id(COMMENT), id(READER), true)
            .await
            .expect("admin may list");
        assert_eq!(reports.len(), 2);
        let json = serde_json::to_value(&reports[0]).unwrap();
        assert_eq!(json["reason"], "spam");
        assert_eq!(json["status"], "pending");
        assert!(json.get("reporter_id").is_none(), "reporter not disclosed");
    }

    #[tokio::test]
    async fn post_owner_lists_reports_pending_first() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![comment_row(CommentStatus::Visible)]])
            .append_query_results([vec![post_row()]])
            .append_query_results([vec![report_row("pending")]])
            .into_connection();
        list_comment_reports(&db, id(POST), id(COMMENT), id(OWNER), false)
            .await
            .expect("owner may list");
        let log = statements(db);
        let select = log
            .iter()
            .find(|s| s.contains("FROM \"comment_reports\""))
            .unwrap();
        assert!(
            select.contains("ORDER BY \"comment_reports\".\"status\" = 'pending' DESC"),
            "{select}"
        );
        assert!(select.contains("LIMIT 100"), "{select}");
    }

    #[test]
    fn summaries_order_reasons_by_count() {
        let a = id(COMMENT);
        let b = id(POST);
        let map = summarize([
            (a, "other".to_string(), 1),
            (a, "spam".to_string(), 4),
            (a, "hate".to_string(), 1),
            (b, "nsfw".to_string(), 2),
        ]);
        assert_eq!(map[&a].pending, 6);
        assert_eq!(map[&a].reasons, vec!["spam", "hate", "other"]);
        assert_eq!(map[&b].pending, 2);
        assert_eq!(ReportReview::parse("pending"), None);
    }
}
