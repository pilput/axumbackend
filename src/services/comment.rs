use crate::entities::{post_comments, posts};
use crate::models::comment::{
    CommentPostSummary, CommentResponse, CommentStatusCounts, ManagedCommentResponse,
};
use crate::models::user::User;
use crate::services::comment_report::{self, ReportReview};
use crate::services::user_hydration;
use chrono::Utc;
use sea_orm::sea_query::{Expr, Func};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseConnection, DbErr, EntityTrait, IntoActiveModel,
    JoinType, PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, RelationTrait, Select, Set,
    TransactionTrait,
};
use std::collections::HashMap;
use uuid::Uuid;

/// `post_comments.status`. Only [`CommentStatus::Visible`] comments are served
/// by the public endpoints; hidden and spam ones stay listed for the post
/// owner in the dashboard (`GET /api/posts/me/comments`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommentStatus {
    Visible,
    Hidden,
    Spam,
}

impl CommentStatus {
    pub const CHOICES: [&'static str; 3] = ["visible", "hidden", "spam"];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Visible => "visible",
            Self::Hidden => "hidden",
            Self::Spam => "spam",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "visible" => Some(Self::Visible),
            "hidden" => Some(Self::Hidden),
            "spam" => Some(Self::Spam),
            _ => None,
        }
    }
}

#[derive(Debug)]
pub enum CommentError {
    Db(DbErr),
    PostNotFound,
    CommentNotFound,
    NotOwner,
    /// Text tripped the anti-spam guard (`crate::domain::antispam`); carries the
    /// user-facing reason surfaced through the 422 envelope.
    SpamRejected(String),
    /// A user reported their own comment (400).
    CannotReportOwnComment,
    /// Resolving reports on a comment that has none pending (409).
    NoPendingReports,
}

/// Runs before any database access so rejected text never costs a query.
fn reject_spam(text: &str) -> Result<(), CommentError> {
    match crate::domain::antispam::text_reject_reason(&[text]) {
        Some(reason) => Err(CommentError::SpamRejected(reason)),
        None => Ok(()),
    }
}

impl From<DbErr> for CommentError {
    fn from(err: DbErr) -> Self {
        Self::Db(err)
    }
}

/// echobackend `GetPostByID` + `ensurePostInteractable`: the post, unless it
/// is missing, hidden or written by a soft-deleted author (all reported as
/// "post not found" so engagement endpoints do not confirm it exists).
pub(crate) async fn interactable_post(
    db: &DatabaseConnection,
    post_id: Uuid,
) -> Result<Option<posts::Model>, DbErr> {
    Ok(crate::services::post::find_active_post(db, post_id)
        .await?
        .filter(|post| post.hidden_at.is_none()))
}

/// `notifications.data` for a new comment. Keys are in alphabetical order,
/// matching Go's map marshaling in echobackend.
fn comment_notification_data(actor_id: Uuid, comment_id: Uuid, post_id: Uuid) -> serde_json::Value {
    serde_json::json!({
        "actor_id": actor_id,
        "comment_id": comment_id,
        "post_id": post_id,
    })
}

/// echobackend `CreateComment`: tells the post author someone commented.
/// Best-effort, like echobackend (`_, _ = CreateNotification(..)`): a failure
/// is logged and never fails the comment.
async fn notify_post_author(
    db: &DatabaseConnection,
    post: &posts::Model,
    comment: &post_comments::Model,
) {
    if post.created_by == comment.created_by {
        return;
    }
    let data = comment_notification_data(comment.created_by, comment.id, post.id);
    if let Err(err) = crate::services::notification::create_notification(
        db,
        post.created_by,
        "comment",
        "New comment",
        Some("Someone commented on your post".to_string()),
        Some(data),
    )
    .await
    {
        tracing::warn!(error = %err, post_id = %post.id, "failed to create comment notification");
    }
}

fn hydrate_comment(
    comment: post_comments::Model,
    users_by_id: &HashMap<Uuid, User>,
) -> CommentResponse {
    let user = users_by_id.get(&comment.created_by).cloned();
    CommentResponse::from_entity(comment, user)
}

async fn load_comment_user_map(
    db: &DatabaseConnection,
    comments: &[post_comments::Model],
) -> Result<HashMap<Uuid, User>, DbErr> {
    user_hydration::load_user_brief_map(db, comments.iter().map(|comment| comment.created_by)).await
}

pub async fn create_comment(
    db: &DatabaseConnection,
    post_id: Uuid,
    text: String,
    created_by: Uuid,
) -> Result<CommentResponse, CommentError> {
    reject_spam(&text)?;
    let Some(post) = interactable_post(db, post_id).await? else {
        return Err(CommentError::PostNotFound);
    };

    let now = Utc::now();
    let comment = post_comments::ActiveModel {
        id: Set(Uuid::now_v7()),
        post_id: Set(post_id),
        text: Set(text),
        created_by: Set(created_by),
        parent_comment_id: Set(None),
        created_at: Set(Some(now.into())),
        updated_at: Set(Some(now.into())),
        deleted_at: Set(None),
        status: Set(CommentStatus::Visible.as_str().to_string()),
        moderated_at: Set(None),
        moderated_by: Set(None),
    }
    .insert(db)
    .await?;

    let users_by_id = load_comment_user_map(db, std::slice::from_ref(&comment)).await?;
    notify_post_author(db, &post, &comment).await;
    Ok(hydrate_comment(comment, &users_by_id))
}

pub async fn get_comments_by_post_id(
    db: &DatabaseConnection,
    post_id: Uuid,
) -> Result<Vec<CommentResponse>, CommentError> {
    if interactable_post(db, post_id).await?.is_none() {
        return Err(CommentError::PostNotFound);
    }

    let comments = post_comments::Entity::find()
        .filter(post_comments::Column::PostId.eq(post_id))
        .filter(post_comments::Column::DeletedAt.is_null())
        .filter(post_comments::Column::Status.eq(CommentStatus::Visible.as_str()))
        .order_by_desc(post_comments::Column::CreatedAt)
        .all(db)
        .await?;

    let users_by_id = load_comment_user_map(db, &comments).await?;
    let responses = comments
        .into_iter()
        .map(|comment| hydrate_comment(comment, &users_by_id))
        .collect();
    Ok(responses)
}

pub async fn update_comment(
    db: &DatabaseConnection,
    post_id: Uuid,
    comment_id: Uuid,
    text: String,
    user_id: Uuid,
) -> Result<CommentResponse, CommentError> {
    reject_spam(&text)?;
    let Some(comment) = post_comments::Entity::find_by_id(comment_id)
        .filter(post_comments::Column::PostId.eq(post_id))
        .filter(post_comments::Column::DeletedAt.is_null())
        .one(db)
        .await?
    else {
        return Err(CommentError::CommentNotFound);
    };

    if comment.created_by != user_id {
        return Err(CommentError::NotOwner);
    }

    let mut active = comment.into_active_model();
    active.text = Set(text);
    active.updated_at = Set(Some(Utc::now().into()));
    let updated = active.update(db).await?;

    let users_by_id = load_comment_user_map(db, std::slice::from_ref(&updated)).await?;
    Ok(hydrate_comment(updated, &users_by_id))
}

/// Who may soft-delete a comment: its author, the author of the post it is
/// on, or a DB-verified super admin (echobackend `DeleteComment(.., isAdmin)`).
fn can_delete(
    user_id: Uuid,
    comment_author: Uuid,
    post_owner: Option<Uuid>,
    is_admin: bool,
) -> bool {
    is_admin || comment_author == user_id || post_owner == Some(user_id)
}

/// Who may hide / mark spam / restore a comment: the post owner or a super
/// admin. The comment author cannot change its own moderation state.
pub(crate) fn can_moderate(user_id: Uuid, post_owner: Uuid, is_admin: bool) -> bool {
    is_admin || post_owner == user_id
}

/// The live (not soft-deleted) comment `comment_id` on post `post_id`.
pub(crate) async fn find_live_comment(
    db: &DatabaseConnection,
    post_id: Uuid,
    comment_id: Uuid,
) -> Result<post_comments::Model, CommentError> {
    post_comments::Entity::find_by_id(comment_id)
        .filter(post_comments::Column::PostId.eq(post_id))
        .filter(post_comments::Column::DeletedAt.is_null())
        .one(db)
        .await?
        .ok_or(CommentError::CommentNotFound)
}

/// Soft-deletes a comment. Allowed for its author, the owner of the post it
/// is on, or `is_admin` (see [`can_delete`]); anyone else gets `NotOwner`.
pub async fn delete_comment(
    db: &DatabaseConnection,
    post_id: Uuid,
    comment_id: Uuid,
    user_id: Uuid,
    is_admin: bool,
) -> Result<(), CommentError> {
    let comment = find_live_comment(db, post_id, comment_id).await?;

    // The post is only loaded when the author/admin shortcut does not apply.
    let allowed = can_delete(user_id, comment.created_by, None, is_admin) || {
        let post_owner = posts::Entity::find_by_id(post_id)
            .one(db)
            .await?
            .map(|post| post.created_by);
        can_delete(user_id, comment.created_by, post_owner, is_admin)
    };
    if !allowed {
        return Err(CommentError::NotOwner);
    }

    // Deleting a comment settles its pending reports (`reviewed`).
    let txn = db.begin().await?;
    let mut active = comment.into_active_model();
    active.deleted_at = Set(Some(Utc::now().into()));
    active.updated_at = Set(Some(Utc::now().into()));
    active.update(&txn).await?;
    comment_report::review_pending(&txn, comment_id, user_id, ReportReview::Reviewed).await?;
    txn.commit().await?;
    Ok(())
}

fn post_summary(post: &posts::Model) -> CommentPostSummary {
    CommentPostSummary {
        id: post.id,
        title: post.title.clone(),
        slug: post.slug.clone(),
    }
}

/// Hides, marks as spam or restores (`visible`) a comment. Only the owner of
/// the post (or `is_admin`) may do it; a hidden or spam comment disappears
/// from `GET /api/posts/{id}/comments`.
pub async fn set_comment_status(
    db: &DatabaseConnection,
    post_id: Uuid,
    comment_id: Uuid,
    status: CommentStatus,
    user_id: Uuid,
    is_admin: bool,
) -> Result<ManagedCommentResponse, CommentError> {
    let comment = find_live_comment(db, post_id, comment_id).await?;
    let Some(post) = posts::Entity::find_by_id(post_id).one(db).await? else {
        return Err(CommentError::PostNotFound);
    };
    if !can_moderate(user_id, post.created_by, is_admin) {
        return Err(CommentError::NotOwner);
    }

    let now = Utc::now();
    let txn = db.begin().await?;
    let mut active = comment.into_active_model();
    active.status = Set(status.as_str().to_string());
    active.moderated_at = Set(Some(now.into()));
    active.moderated_by = Set(Some(user_id));
    active.updated_at = Set(Some(now.into()));
    let updated = active.update(&txn).await?;
    // Hiding or marking spam acts on the reports: pending ones become
    // `reviewed`. Restoring (`visible`) leaves them pending.
    if status != CommentStatus::Visible {
        comment_report::review_pending(&txn, comment_id, user_id, ReportReview::Reviewed).await?;
    }
    txn.commit().await?;

    let users_by_id = load_comment_user_map(db, std::slice::from_ref(&updated)).await?;
    let user = users_by_id.get(&updated.created_by).cloned();
    let mut summaries = comment_report::pending_summaries(db, &[updated.id]).await?;
    let reports = summaries.remove(&updated.id).unwrap_or_default();
    Ok(ManagedCommentResponse::from_entity(
        updated,
        user,
        Some(post_summary(&post)),
        reports,
    ))
}

/// The `status` filter of `GET /api/posts/me/comments`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommentListStatus {
    /// `post_comments.status` equals this.
    Is(CommentStatus),
    /// Any status, with at least one `pending` report.
    Reported,
}

impl CommentListStatus {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "reported" => Some(Self::Reported),
            other => CommentStatus::parse(other).map(Self::Is),
        }
    }
}

/// Filters of `GET /api/posts/me/comments`.
#[derive(Debug, Default, Clone, Copy)]
pub struct OwnerCommentFilter<'a> {
    pub post_id: Option<Uuid>,
    /// `None` lists every status.
    pub status: Option<CommentListStatus>,
    /// Case-insensitive substring of the comment text.
    pub search: Option<&'a str>,
}

/// Escapes `LIKE` wildcards so `search` matches literally (PostgreSQL's
/// default escape character is `\`).
pub(crate) fn like_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        if matches!(ch, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// Live comments on every post written by `owner_id`, newest first.
pub(crate) fn owner_comments_query(
    owner_id: Uuid,
    filter: OwnerCommentFilter<'_>,
) -> Select<post_comments::Entity> {
    owner_comments_base(owner_id, filter)
        .order_by_desc(post_comments::Column::CreatedAt)
        .order_by_desc(post_comments::Column::Id)
}

/// [`owner_comments_query`] without ordering (usable with `GROUP BY`).
fn owner_comments_base(
    owner_id: Uuid,
    filter: OwnerCommentFilter<'_>,
) -> Select<post_comments::Entity> {
    let mut query = post_comments::Entity::find()
        .join(JoinType::InnerJoin, post_comments::Relation::Posts.def())
        .filter(posts::Column::CreatedBy.eq(owner_id))
        .filter(post_comments::Column::DeletedAt.is_null());
    if let Some(post_id) = filter.post_id {
        query = query.filter(post_comments::Column::PostId.eq(post_id));
    }
    match filter.status {
        Some(CommentListStatus::Is(status)) => {
            query = query.filter(post_comments::Column::Status.eq(status.as_str()));
        }
        Some(CommentListStatus::Reported) => {
            query = query.filter(comment_report::has_pending_reports());
        }
        None => {}
    }
    if let Some(search) = filter.search.filter(|s| !s.is_empty()) {
        // Scoped: `PgExpr::contains` would shadow `str::contains` module-wide.
        use sea_orm::sea_query::extension::postgres::PgExpr;
        query = query.filter(
            Expr::col((post_comments::Entity, post_comments::Column::Text))
                .ilike(format!("%{}%", like_escape(search))),
        );
    }
    query
}

/// `SELECT status, COUNT(*) ... GROUP BY status` over the owner's live
/// comments (the `status` filter is ignored: every bucket is counted).
pub(crate) fn owner_comment_counts_query(
    owner_id: Uuid,
    filter: OwnerCommentFilter<'_>,
) -> Select<post_comments::Entity> {
    let filter = OwnerCommentFilter {
        status: None,
        ..filter
    };
    owner_comments_base(owner_id, filter)
        .select_only()
        .column(post_comments::Column::Status)
        .column_as(
            Expr::from(Func::count(Expr::col((
                post_comments::Entity,
                post_comments::Column::Id,
            )))),
            "count",
        )
        .group_by(post_comments::Column::Status)
}

#[derive(sea_orm::FromQueryResult)]
struct StatusCountRow {
    status: String,
    count: i64,
}

/// `GET /api/posts/me/comments/counts`: live comments on the caller's posts
/// per status (honours `post_id` / `search`, not `status`).
pub async fn count_comments_on_owner_posts(
    db: &DatabaseConnection,
    owner_id: Uuid,
    filter: OwnerCommentFilter<'_>,
) -> Result<CommentStatusCounts, CommentError> {
    let rows = owner_comment_counts_query(owner_id, filter)
        .into_model::<StatusCountRow>()
        .all(db)
        .await?;
    let mut counts =
        CommentStatusCounts::from_rows(rows.into_iter().map(|row| (row.status, row.count)));
    let reported = OwnerCommentFilter {
        status: Some(CommentListStatus::Reported),
        ..filter
    };
    counts.reported = owner_comments_base(owner_id, reported).count(db).await? as i64;
    Ok(counts)
}

/// `GET /api/posts/me/comments`: one page of the comments on the caller's
/// posts (every status unless filtered) and the total match count.
pub async fn list_comments_on_owner_posts(
    db: &DatabaseConnection,
    owner_id: Uuid,
    filter: OwnerCommentFilter<'_>,
    offset: u64,
    limit: u64,
) -> Result<(Vec<ManagedCommentResponse>, u64), CommentError> {
    let (comments, total) = crate::services::pagination::paginate(
        db,
        owner_comments_query(owner_id, filter),
        offset,
        limit,
    )
    .await?;
    if comments.is_empty() {
        return Ok((Vec::new(), total));
    }

    let post_ids: std::collections::HashSet<Uuid> = comments.iter().map(|c| c.post_id).collect();
    let posts_by_id: HashMap<Uuid, CommentPostSummary> = posts::Entity::find()
        .filter(posts::Column::Id.is_in(post_ids))
        .all(db)
        .await?
        .iter()
        .map(|post| (post.id, post_summary(post)))
        .collect();
    let users_by_id = load_comment_user_map(db, &comments).await?;
    let comment_ids: Vec<Uuid> = comments.iter().map(|c| c.id).collect();
    let mut reports = comment_report::pending_summaries(db, &comment_ids).await?;

    let items = comments
        .into_iter()
        .map(|comment| {
            let user = users_by_id.get(&comment.created_by).cloned();
            let post = posts_by_id.get(&comment.post_id).cloned();
            let summary = reports.remove(&comment.id).unwrap_or_default();
            ManagedCommentResponse::from_entity(comment, user, post, summary)
        })
        .collect();
    Ok((items, total))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notification_data_matches_echobackend_json() {
        let actor = Uuid::parse_str("0190a000-0000-7000-8000-000000000001").unwrap();
        let comment = Uuid::parse_str("0190a000-0000-7000-8000-000000000002").unwrap();
        let post = Uuid::parse_str("0190a000-0000-7000-8000-000000000003").unwrap();
        assert_eq!(
            comment_notification_data(actor, comment, post).to_string(),
            "{\"actor_id\":\"0190a000-0000-7000-8000-000000000001\",\
             \"comment_id\":\"0190a000-0000-7000-8000-000000000002\",\
             \"post_id\":\"0190a000-0000-7000-8000-000000000003\"}"
        );
    }

    // ---- PIL-38: post owner moderation (MockDatabase, no PostgreSQL) ----

    use crate::entities::users;
    use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult, Transaction, Value};
    use std::collections::BTreeMap;

    const OWNER: &str = "0190a000-0000-7000-8000-00000000000a";
    const AUTHOR: &str = "0190a000-0000-7000-8000-00000000000b";
    const STRANGER: &str = "0190a000-0000-7000-8000-00000000000c";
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

    fn no_users() -> Vec<users::Model> {
        Vec::new()
    }

    /// An `UPDATE ... comment_reports` result touching `rows` reports.
    fn exec(rows: u64) -> MockExecResult {
        MockExecResult {
            last_insert_id: 0,
            rows_affected: rows,
        }
    }

    fn reason_row(comment: &str, reason: &str, count: i64) -> BTreeMap<&'static str, Value> {
        [
            ("comment_id", Value::Uuid(Some(id(comment)))),
            ("reason", Value::String(Some(reason.into()))),
            ("count", Value::BigInt(Some(count))),
        ]
        .into()
    }

    /// Empty pending-report summary rows.
    fn no_reasons() -> Vec<BTreeMap<&'static str, Value>> {
        Vec::new()
    }

    /// The `UPDATE comment_reports` statement marking pending reports
    /// reviewed, if any.
    fn report_review(log: &[String]) -> Option<&String> {
        log.iter()
            .find(|s| s.starts_with("UPDATE \"comment_reports\""))
    }

    fn statements(log: &[Transaction]) -> Vec<String> {
        log.iter()
            .flat_map(|t| t.statements().iter().map(|s| s.to_string()))
            .collect()
    }

    fn has_update(log: &[Transaction]) -> bool {
        statements(log).iter().any(|s| s.starts_with("UPDATE"))
    }

    #[test]
    fn delete_and_moderate_permissions() {
        let (owner, author, stranger) = (id(OWNER), id(AUTHOR), id(STRANGER));
        // Delete: comment author, post owner, admin; nobody else.
        assert!(can_delete(author, author, Some(owner), false));
        assert!(can_delete(owner, author, Some(owner), false));
        assert!(can_delete(stranger, author, Some(owner), true));
        assert!(!can_delete(stranger, author, Some(owner), false));
        assert!(!can_delete(stranger, author, None, false));
        // Hide / spam: post owner and admin only, not the comment author.
        assert!(can_moderate(owner, owner, false));
        assert!(can_moderate(stranger, owner, true));
        assert!(!can_moderate(author, owner, false));
        assert!(!can_moderate(stranger, owner, false));
    }

    #[test]
    fn comment_status_round_trips() {
        for raw in CommentStatus::CHOICES {
            assert_eq!(CommentStatus::parse(raw).unwrap().as_str(), raw);
        }
        assert_eq!(CommentStatus::parse("Hidden"), None);
        assert_eq!(CommentStatus::parse(""), None);
    }

    #[tokio::test]
    async fn post_owner_can_delete_comment_on_own_post() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![comment_row(CommentStatus::Visible)]])
            .append_query_results([vec![post_row()]])
            .append_query_results([vec![comment_row(CommentStatus::Visible)]])
            .append_exec_results([exec(2)])
            .into_connection();
        delete_comment(&db, id(POST), id(COMMENT), id(OWNER), false)
            .await
            .expect("post owner may delete");
        let log = db.into_transaction_log();
        assert!(has_update(&log), "{:?}", statements(&log));
        let log = statements(&log);
        assert!(log.iter().any(|s| s.contains("\"deleted_at\" =")));
        // Pending reports are settled by the delete.
        let review = report_review(&log).expect("reports reviewed");
        assert!(review.contains("\"status\" = 'reviewed'"), "{review}");
        assert!(review.contains("\"status\" = 'pending'"), "{review}");
        assert!(
            review.contains(&format!("\"reviewed_by\" = '{OWNER}'")),
            "{review}"
        );
    }

    #[tokio::test]
    async fn other_user_cannot_delete_comment() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![comment_row(CommentStatus::Visible)]])
            .append_query_results([vec![post_row()]])
            .into_connection();
        let err = delete_comment(&db, id(POST), id(COMMENT), id(STRANGER), false)
            .await
            .unwrap_err();
        assert!(matches!(err, CommentError::NotOwner), "{err:?}");
        assert!(!has_update(&db.into_transaction_log()));
    }

    #[tokio::test]
    async fn comment_author_still_deletes_without_post_lookup() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![comment_row(CommentStatus::Visible)]])
            .append_query_results([vec![comment_row(CommentStatus::Visible)]])
            .append_exec_results([exec(0)])
            .into_connection();
        delete_comment(&db, id(POST), id(COMMENT), id(AUTHOR), false)
            .await
            .expect("author may delete");
        let log = statements(&db.into_transaction_log());
        assert!(!log.iter().any(|s| s.contains("FROM \"posts\"")), "{log:?}");
    }

    #[tokio::test]
    async fn post_owner_can_hide_and_mark_spam() {
        for status in [
            CommentStatus::Hidden,
            CommentStatus::Spam,
            CommentStatus::Visible,
        ] {
            let db = MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![comment_row(CommentStatus::Visible)]])
                .append_query_results([vec![post_row()]])
                .append_query_results([vec![comment_row(status)]])
                .append_exec_results([exec(1)])
                .append_query_results([no_users()])
                .append_query_results([no_reasons()])
                .into_connection();
            let res = set_comment_status(&db, id(POST), id(COMMENT), status, id(OWNER), false)
                .await
                .expect("post owner may moderate");
            assert_eq!(res.status, status.as_str());
            assert_eq!(res.post.as_ref().unwrap().slug, "my-post");
            let log = statements(&db.into_transaction_log());
            let update = log.iter().find(|s| s.starts_with("UPDATE")).unwrap();
            assert!(
                update.contains(&format!("\"status\" = '{}'", status.as_str())),
                "{update}"
            );
            assert!(
                update.contains(&format!("\"moderated_by\" = '{OWNER}'")),
                "{update}"
            );
            // Hide / spam settle pending reports; restoring leaves them.
            assert_eq!(
                report_review(&log).is_some(),
                status != CommentStatus::Visible,
                "{status:?}: {log:?}"
            );
            assert_eq!(res.reports.pending, 0);
        }
    }

    #[tokio::test]
    async fn non_owners_cannot_change_status() {
        // Neither a stranger nor the comment's own author.
        for user in [STRANGER, AUTHOR] {
            let db = MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![comment_row(CommentStatus::Visible)]])
                .append_query_results([vec![post_row()]])
                .into_connection();
            let err = set_comment_status(
                &db,
                id(POST),
                id(COMMENT),
                CommentStatus::Hidden,
                id(user),
                false,
            )
            .await
            .err()
            .expect("expected an error");
            assert!(matches!(err, CommentError::NotOwner), "{user}: {err:?}");
            assert!(!has_update(&db.into_transaction_log()));
        }
    }

    #[tokio::test]
    async fn admin_can_change_status_on_any_post() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![comment_row(CommentStatus::Visible)]])
            .append_query_results([vec![post_row()]])
            .append_query_results([vec![comment_row(CommentStatus::Spam)]])
            .append_exec_results([exec(0)])
            .append_query_results([no_users()])
            .append_query_results([no_reasons()])
            .into_connection();
        let res = set_comment_status(
            &db,
            id(POST),
            id(COMMENT),
            CommentStatus::Spam,
            id(STRANGER),
            true,
        )
        .await
        .expect("admin may moderate");
        assert_eq!(res.status, "spam");
    }

    #[tokio::test]
    async fn missing_comment_is_not_found() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([Vec::<post_comments::Model>::new()])
            .into_connection();
        let err = set_comment_status(
            &db,
            id(POST),
            id(COMMENT),
            CommentStatus::Hidden,
            id(OWNER),
            false,
        )
        .await
        .err()
        .expect("expected an error");
        assert!(matches!(err, CommentError::CommentNotFound), "{err:?}");
    }

    #[tokio::test]
    async fn public_listing_only_returns_visible_comments() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![post_row()]])
            .append_query_results([Vec::<post_comments::Model>::new()])
            .into_connection();
        get_comments_by_post_id(&db, id(POST)).await.unwrap();
        let log = statements(&db.into_transaction_log());
        let select = log
            .iter()
            .find(|s| s.contains("FROM \"post_comments\""))
            .unwrap();
        assert!(
            select.contains("\"post_comments\".\"status\" = 'visible'"),
            "{select}"
        );
    }

    #[test]
    fn owner_query_is_scoped_to_owner_posts() {
        let sql = sea_orm::QueryTrait::build(
            &owner_comments_query(id(OWNER), OwnerCommentFilter::default()),
            DatabaseBackend::Postgres,
        )
        .to_string();
        assert!(sql.contains("INNER JOIN \"posts\""), "{sql}");
        assert!(
            sql.contains(&format!("\"posts\".\"created_by\" = '{OWNER}'")),
            "{sql}"
        );
        assert!(
            sql.contains("\"post_comments\".\"deleted_at\" IS NULL"),
            "{sql}"
        );
        assert!(
            !sql.contains("\"status\" ="),
            "no status filter by default: {sql}"
        );
        assert!(!sql.contains("ILIKE"), "{sql}");
        assert!(
            sql.contains("ORDER BY \"post_comments\".\"created_at\" DESC"),
            "{sql}"
        );
    }

    #[test]
    fn owner_query_applies_filters() {
        let filter = OwnerCommentFilter {
            post_id: Some(id(POST)),
            status: Some(CommentListStatus::Is(CommentStatus::Spam)),
            search: Some("100%_off"),
        };
        let sql = sea_orm::QueryTrait::build(
            &owner_comments_query(id(OWNER), filter),
            DatabaseBackend::Postgres,
        )
        .to_string();
        assert!(
            sql.contains(&format!("\"post_comments\".\"post_id\" = '{POST}'")),
            "{sql}"
        );
        assert!(
            sql.contains("\"post_comments\".\"status\" = 'spam'"),
            "{sql}"
        );
        assert!(sql.contains("ILIKE"), "{sql}");
        assert!(sql.contains(r"100\\%\\_off"), "{sql}");
    }

    #[tokio::test]
    async fn owner_listing_paginates_and_hydrates_posts() {
        let count_row: BTreeMap<&str, Value> = [("num_items", Value::BigInt(Some(3)))].into();
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![count_row]])
            .append_query_results([vec![
                comment_row(CommentStatus::Hidden),
                comment_row(CommentStatus::Spam),
            ]])
            .append_query_results([vec![post_row()]])
            .append_query_results([no_users()])
            .append_query_results([vec![
                reason_row(COMMENT, "other", 1),
                reason_row(COMMENT, "spam", 2),
            ]])
            .into_connection();
        let (items, total) =
            list_comments_on_owner_posts(&db, id(OWNER), OwnerCommentFilter::default(), 2, 2)
                .await
                .unwrap();
        assert_eq!(total, 3);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].status, "hidden");
        assert_eq!(items[1].status, "spam");
        assert_eq!(items[0].post.as_ref().unwrap().title, "My post");

        let json = serde_json::to_value(&items[0]).unwrap();
        assert_eq!(json["id"], COMMENT);
        assert_eq!(json["post_id"], POST);
        assert_eq!(json["status"], "hidden");
        assert_eq!(json["post"]["slug"], "my-post");
        assert_eq!(
            json["reports"],
            serde_json::json!({"pending": 3, "reasons": ["spam", "other"]})
        );
        assert_eq!(items[1].reports.pending, 0);

        let log = statements(&db.into_transaction_log());
        let page = log.iter().find(|s| s.contains("LIMIT")).unwrap();
        assert!(page.contains("LIMIT 2 OFFSET 2"), "{page}");
        assert!(
            page.contains(&format!("\"posts\".\"created_by\" = '{OWNER}'")),
            "{page}"
        );
    }

    #[tokio::test]
    async fn owner_listing_empty_page_skips_hydration() {
        let count_row: BTreeMap<&str, Value> = [("num_items", Value::BigInt(Some(0)))].into();
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![count_row]])
            .append_query_results([Vec::<post_comments::Model>::new()])
            .into_connection();
        let (items, total) =
            list_comments_on_owner_posts(&db, id(STRANGER), OwnerCommentFilter::default(), 0, 20)
                .await
                .unwrap();
        assert!(items.is_empty());
        assert_eq!(total, 0);
        assert_eq!(db.into_transaction_log().len(), 2);
    }

    #[test]
    fn counts_query_groups_by_status_without_order() {
        let filter = OwnerCommentFilter {
            post_id: Some(id(POST)),
            status: Some(CommentListStatus::Is(CommentStatus::Spam)),
            search: None,
        };
        let sql = sea_orm::QueryTrait::build(
            &owner_comment_counts_query(id(OWNER), filter),
            DatabaseBackend::Postgres,
        )
        .to_string();
        assert!(
            sql.contains("COUNT(\"post_comments\".\"id\") AS \"count\""),
            "{sql}"
        );
        assert!(
            sql.contains("GROUP BY \"post_comments\".\"status\""),
            "{sql}"
        );
        assert!(
            sql.contains(&format!("\"posts\".\"created_by\" = '{OWNER}'")),
            "{sql}"
        );
        assert!(
            sql.contains(&format!("\"post_comments\".\"post_id\" = '{POST}'")),
            "{sql}"
        );
        assert!(
            !sql.contains("\"status\" = 'spam'"),
            "status filter ignored: {sql}"
        );
        assert!(!sql.contains("ORDER BY"), "{sql}");
    }

    #[tokio::test]
    async fn counts_fill_every_bucket() {
        let rows: Vec<BTreeMap<&str, Value>> = vec![
            [
                ("status", Value::String(Some("visible".into()))),
                ("count", Value::BigInt(Some(5))),
            ]
            .into(),
            [
                ("status", Value::String(Some("spam".into()))),
                ("count", Value::BigInt(Some(2))),
            ]
            .into(),
        ];
        let reported: BTreeMap<&str, Value> = [("num_items", Value::BigInt(Some(1)))].into();
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([rows])
            .append_query_results([vec![reported]])
            .into_connection();
        let counts = count_comments_on_owner_posts(&db, id(OWNER), OwnerCommentFilter::default())
            .await
            .unwrap();
        assert_eq!(
            serde_json::to_value(&counts).unwrap(),
            serde_json::json!({"all": 7, "visible": 5, "hidden": 0, "spam": 2, "reported": 1})
        );
        let log = statements(&db.into_transaction_log());
        assert!(log[1].contains("EXISTS"), "{}", log[1]);
        assert!(log[1].contains("'pending'"), "{}", log[1]);
    }

    #[test]
    fn reported_filter_requires_a_pending_report() {
        let filter = OwnerCommentFilter {
            status: Some(CommentListStatus::Reported),
            ..Default::default()
        };
        let sql = sea_orm::QueryTrait::build(
            &owner_comments_query(id(OWNER), filter),
            DatabaseBackend::Postgres,
        )
        .to_string();
        assert!(
            sql.contains("EXISTS(SELECT 1 FROM \"comment_reports\""),
            "{sql}"
        );
        assert!(
            sql.contains("\"comment_reports\".\"comment_id\" = \"post_comments\".\"id\""),
            "{sql}"
        );
        assert!(
            sql.contains("\"comment_reports\".\"status\" = 'pending'"),
            "{sql}"
        );
        assert!(!sql.contains("\"post_comments\".\"status\" ="), "{sql}");
        assert_eq!(
            CommentListStatus::parse("reported"),
            Some(CommentListStatus::Reported)
        );
        assert_eq!(
            CommentListStatus::parse("hidden"),
            Some(CommentListStatus::Is(CommentStatus::Hidden))
        );
        assert_eq!(CommentListStatus::parse("pending"), None);
    }
}
