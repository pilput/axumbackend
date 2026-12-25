use super::guild::can_publish;
use super::read::hydrate_post;
use super::{find_active_post, get_post_by_id};
use crate::entities::{posts, posts_to_tags, tags};
use crate::models::post::Post;
use chrono::Utc;
use sea_orm::sea_query::{Expr, OnConflict};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseConnection, DbErr, EntityTrait,
    QueryFilter, QuerySelect, Set, TransactionTrait,
};
use std::collections::HashSet;

/// Trims names, drops empty ones and keeps the first of names that differ only
/// by case ("React", "react").
fn normalize_tag_names(tag_names: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    tag_names
        .iter()
        .map(|tag| tag.trim())
        .filter(|tag| !tag.is_empty() && seen.insert(tag.to_lowercase()))
        .map(str::to_string)
        .collect()
}

/// The existing tag a requested name refers to: the exact name if there is
/// one, else the oldest tag that differs only by case.
fn match_existing_tag<'a>(existing: &'a [tags::Model], name: &str) -> Option<&'a tags::Model> {
    let lower = name.to_lowercase();
    existing.iter().find(|tag| tag.name == name).or_else(|| {
        existing
            .iter()
            .filter(|tag| tag.name.to_lowercase() == lower)
            .min_by_key(|tag| tag.id)
    })
}

/// Replaces a post's tag set with a fixed number of queries, whatever the
/// tag count. Existing tags are read first and reused ignoring case (unlike
/// echobackend's exact `FindOrCreateByName`), so "React" doesn't create a twin
/// of "react". Missing ones are inserted with `ON CONFLICT (name) DO NOTHING`,
/// so a tag introduced by two requests at once doesn't hit the unique index
/// `idx_tags_name`. Run it in the same transaction as the post write.
async fn replace_post_tags<C: ConnectionTrait>(
    db: &C,
    post_id: uuid::Uuid,
    tag_names: &[String],
) -> Result<(), DbErr> {
    posts_to_tags::Entity::delete_many()
        .filter(posts_to_tags::Column::PostId.eq(post_id))
        .exec(db)
        .await?;

    let names = normalize_tag_names(tag_names);
    if names.is_empty() {
        return Ok(());
    }

    let existing = tags::Entity::find()
        .filter(crate::services::tag::name_in_ignoring_case(&names))
        .all(db)
        .await?;
    let mut tag_ids = Vec::with_capacity(names.len());
    let mut missing = Vec::new();
    for name in &names {
        match match_existing_tag(&existing, name) {
            Some(tag) => tag_ids.push(tag.id),
            None => missing.push(name.clone()),
        }
    }
    // A fixed insert order keeps two transactions creating the same new tags
    // from deadlocking on the unique index.
    missing.sort_unstable();

    if !missing.is_empty() {
        let now = Utc::now();
        tags::Entity::insert_many(missing.iter().map(|name| tags::ActiveModel {
            name: Set(name.clone()),
            created_at: Set(Some(now.into())),
            ..Default::default()
        }))
        .on_conflict(
            OnConflict::column(tags::Column::Name)
                .do_nothing()
                .to_owned(),
        )
        .exec_without_returning(db)
        .await?;
        // Either our insert or a concurrent winner's row is there now.
        let created = tags::Entity::find()
            .filter(tags::Column::Name.is_in(missing))
            .all(db)
            .await?;
        tag_ids.extend(created.iter().map(|tag| tag.id));
    }
    if tag_ids.len() != names.len() {
        return Err(DbErr::RecordNotFound(format!(
            "expected {} tags, found {}",
            names.len(),
            tag_ids.len()
        )));
    }

    posts_to_tags::Entity::insert_many(tag_ids.iter().map(|tag_id| posts_to_tags::ActiveModel {
        post_id: Set(post_id),
        tag_id: Set(*tag_id),
    }))
    .on_conflict_do_nothing_on([posts_to_tags::Column::PostId, posts_to_tags::Column::TagId])
    .exec_without_returning(db)
    .await?;

    Ok(())
}

pub struct CreatePostInput {
    pub title: String,
    pub photo_url: Option<String>,
    pub slug: String,
    pub body: String,
    pub published: bool,
    pub tags: Vec<String>,
    /// Publishes the post under a guild; `None` makes a personal post.
    pub guild_id: Option<uuid::Uuid>,
}

pub struct UpdatePostInput {
    pub title: Option<String>,
    pub photo_url: Option<String>,
    pub slug: Option<String>,
    pub body: Option<String>,
    pub published: Option<bool>,
    pub tags: Option<Vec<String>>,
}

/// Writing a post can fail for a policy reason, not just a database error.
#[derive(Debug)]
pub enum PostWriteError {
    /// Content tripped the anti-spam guard (`crate::domain::antispam`); carries the
    /// user-facing reason surfaced through the 422 envelope.
    SpamRejected(String),
    /// The post is missing, its author is soft-deleted, or (owner-scoped
    /// writes) it belongs to someone else (echobackend `ErrPostNotFound`).
    NotFound,
    /// No-op owner update on someone else's post (echobackend `ErrNotAuthor`).
    NotAuthor,
    /// The author may not publish under the post's guild.
    GuildPublishForbidden,
    Db(DbErr),
}

impl From<DbErr> for PostWriteError {
    fn from(err: DbErr) -> Self {
        Self::Db(err)
    }
}

pub async fn create_post(
    db: &DatabaseConnection,
    input: CreatePostInput,
    creator_id: uuid::Uuid,
) -> Result<Post, PostWriteError> {
    // Proactive spam guard: marketing spam is rejected with a 422 that tells
    // the author the rule, instead of polluting feeds until someone reports it.
    if let Some(reason) =
        crate::domain::antispam::post_reject_reason(&input.title, &input.body, &input.tags)
    {
        return Err(PostWriteError::SpamRejected(reason));
    }
    // Checked before anything is written, tags included.
    if let Some(guild_id) = input.guild_id
        && !can_publish(db, guild_id, creator_id).await?
    {
        return Err(PostWriteError::GuildPublishForbidden);
    }

    let now = Utc::now();
    let txn = db.begin().await?;
    let post = posts::ActiveModel {
        id: Set(uuid::Uuid::now_v7()),
        title: Set(input.title),
        created_by: Set(creator_id),
        body: Set(Some(input.body)),
        slug: Set(input.slug),
        photo_url: Set(Some(input.photo_url.unwrap_or_default())),
        published: Set(Some(input.published)),
        created_at: Set(Some(now.into())),
        updated_at: Set(Some(now.into())),
        view_count: Set(Some(0)),
        like_count: Set(Some(0)),
        bookmark_count: Set(Some(0)),
        guild_id: Set(input.guild_id),
        ..Default::default()
    }
    .insert(&txn)
    .await?;

    replace_post_tags(&txn, post.id, &input.tags).await?;
    txn.commit().await?;
    Ok(hydrate_post(db, post).await?)
}

/// echobackend `IsAuthor`: `None` when the post is missing or its author is
/// soft-deleted (`GetPostByID`), otherwise whether `user_id` wrote it.
pub async fn is_author(
    db: &DatabaseConnection,
    post_id: uuid::Uuid,
    user_id: uuid::Uuid,
) -> Result<Option<bool>, DbErr> {
    let post = find_active_post(db, post_id).await?;

    Ok(post.map(|post| post.created_by == user_id))
}

/// The scalar columns an update writes, mirroring echobackend's `updates`
/// map: `title`, `body`, `slug` and `photo_url` only when present and not the
/// exact empty string (whitespace-only values are written, `""` never clears
/// a field), `published` whenever present.
#[derive(Debug, Default, PartialEq)]
struct PostColumnUpdates {
    title: Option<String>,
    body: Option<String>,
    slug: Option<String>,
    photo_url: Option<String>,
    published: Option<bool>,
}

impl PostColumnUpdates {
    fn from_input(input: &UpdatePostInput) -> Self {
        let non_empty = |value: &Option<String>| value.clone().filter(|v| !v.is_empty());
        Self {
            title: non_empty(&input.title),
            body: non_empty(&input.body),
            slug: non_empty(&input.slug),
            photo_url: non_empty(&input.photo_url),
            published: input.published,
        }
    }

    fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// Same guard as creation; only submitted fields are checked (absent fields
/// behave as empty strings, which never trigger any rule).
fn check_update_spam(input: &UpdatePostInput) -> Result<(), PostWriteError> {
    match crate::domain::antispam::post_reject_reason(
        input.title.as_deref().unwrap_or(""),
        input.body.as_deref().unwrap_or(""),
        input.tags.as_deref().unwrap_or_default(),
    ) {
        Some(reason) => Err(PostWriteError::SpamRejected(reason)),
        None => Ok(()),
    }
}

/// Whether the update changes what readers see. Unpublishing alone does not.
fn changes_content(input: &UpdatePostInput) -> bool {
    let updates = PostColumnUpdates::from_input(input);
    updates.title.is_some()
        || updates.body.is_some()
        || updates.slug.is_some()
        || updates.photo_url.is_some()
        || updates.published == Some(true)
        || input.tags.is_some()
}

/// Stops an author who lost the right to publish as a guild from changing what
/// appears under its name (echobackend `ensureGuildEditAllowed`).
async fn ensure_guild_edit_allowed(
    db: &DatabaseConnection,
    post_id: uuid::Uuid,
    user_id: uuid::Uuid,
    input: &UpdatePostInput,
) -> Result<(), PostWriteError> {
    if !changes_content(input) {
        return Ok(());
    }
    // Someone else's post is left to the owner-scoped update to reject.
    let guild_id = find_active_post(db, post_id)
        .await?
        .filter(|post| post.created_by == user_id)
        .and_then(|post| post.guild_id);
    if let Some(guild_id) = guild_id
        && !can_publish(db, guild_id, user_id).await?
    {
        return Err(PostWriteError::GuildPublishForbidden);
    }
    Ok(())
}

/// Updates a post, mirroring echobackend's `UpdatePost` (`owner: None`, admin
/// `PUT /api/posts/{id}`) and `UpdateMyPost` (`owner: Some(user)`, `PUT
/// /api/posts/me/{id}`):
/// 1. the anti-spam guard runs first (422), before any DB access;
/// 2. with no column to write and no `tags`, the current post is returned
///    untouched (`updated_at` is not bumped): missing post (or soft-deleted
///    author) → `NotFound`, someone else's post → `NotAuthor`;
/// 3. otherwise `UPDATE .. WHERE id = ? [AND created_by = ?]` sets the columns
///    plus `updated_at` (only when a column changes, like GORM `Updates`);
///    0 rows → `NotFound`, so a non-owner gets 404, not 403;
/// 4. the post is reloaded (owner-scoped for `UpdateMyPost`) and `tags`
///    `Some(..)`, even empty, replaces the whole association set.
pub async fn update_post(
    db: &DatabaseConnection,
    post_id: uuid::Uuid,
    owner: Option<uuid::Uuid>,
    input: UpdatePostInput,
) -> Result<Post, PostWriteError> {
    check_update_spam(&input)?;
    if let Some(owner) = owner {
        ensure_guild_edit_allowed(db, post_id, owner, &input).await?;
    }

    let updates = PostColumnUpdates::from_input(&input);
    if updates.is_empty() && input.tags.is_none() {
        let post = get_post_by_id(db, post_id)
            .await?
            .ok_or(PostWriteError::NotFound)?;
        if owner.is_some_and(|owner| post.created_by != owner) {
            return Err(PostWriteError::NotAuthor);
        }
        return Ok(post);
    }

    // The column update and the tag replacement land together or not at all.
    let txn = db.begin().await?;
    if !updates.is_empty() {
        let mut update = posts::Entity::update_many()
            .col_expr(posts::Column::UpdatedAt, Expr::value(Utc::now()))
            .filter(posts::Column::Id.eq(post_id));
        if let Some(owner) = owner {
            update = update.filter(posts::Column::CreatedBy.eq(owner));
        }
        if let Some(title) = updates.title {
            update = update.col_expr(posts::Column::Title, Expr::value(title));
        }
        if let Some(body) = updates.body {
            update = update.col_expr(posts::Column::Body, Expr::value(body));
        }
        if let Some(slug) = updates.slug {
            update = update.col_expr(posts::Column::Slug, Expr::value(slug));
        }
        if let Some(photo_url) = updates.photo_url {
            update = update.col_expr(posts::Column::PhotoUrl, Expr::value(photo_url));
        }
        if let Some(published) = updates.published {
            update = update.col_expr(posts::Column::Published, Expr::value(published));
        }
        if update.exec(&txn).await?.rows_affected == 0 {
            return Err(PostWriteError::NotFound);
        }
    }

    let mut reload = posts::Entity::find_by_id(post_id);
    if let Some(owner) = owner {
        reload = reload.filter(posts::Column::CreatedBy.eq(owner));
    }
    // FOR UPDATE serialises concurrent tag replacements on the same post.
    let post = reload
        .lock_exclusive()
        .one(&txn)
        .await?
        .ok_or(PostWriteError::NotFound)?;

    if let Some(tag_names) = &input.tags {
        replace_post_tags(&txn, post.id, tag_names).await?;
    }
    txn.commit().await?;

    Ok(hydrate_post(db, post).await?)
}

/// Hard delete (echobackend `DeletePostByID` / `DeletePostByOwner`; child rows
/// go through `ON DELETE CASCADE`). With `owner` the delete is scoped to that
/// author, so a non-owner gets `false` (404) rather than 403.
pub async fn delete_post(
    db: &DatabaseConnection,
    post_id: uuid::Uuid,
    owner: Option<uuid::Uuid>,
) -> Result<bool, DbErr> {
    let mut delete = posts::Entity::delete_many().filter(posts::Column::Id.eq(post_id));
    if let Some(owner) = owner {
        delete = delete.filter(posts::Column::CreatedBy.eq(owner));
    }
    Ok(delete.exec(db).await?.rows_affected > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_tag_names_trims_filters_empty_and_deduplicates() {
        let input = vec![
            " rust ".to_string(),
            "".to_string(),
            "axum".to_string(),
            "rust".to_string(),
            "   ".to_string(),
            "sea-orm".to_string(),
        ];

        let normalized = normalize_tag_names(&input);

        assert_eq!(normalized, vec!["rust", "axum", "sea-orm"]);
    }

    #[test]
    fn normalize_tag_names_ignores_case() {
        let input = ["React", "react", "REACT", "Rust"].map(str::to_string);
        assert_eq!(normalize_tag_names(&input), vec!["React", "Rust"]);
    }

    #[test]
    fn existing_tag_prefers_exact_name_then_oldest_case_variant() {
        let tag = |id, name: &str| tags::Model {
            id,
            name: name.to_string(),
            created_at: None,
        };
        let existing = [tag(9, "REACT"), tag(4, "react"), tag(6, "React")];
        let id_of = |name| match_existing_tag(&existing, name).map(|tag| tag.id);

        assert_eq!(id_of("React"), Some(6));
        assert_eq!(id_of("rEact"), Some(4));
        assert_eq!(id_of("reac"), None);
    }

    fn update_input() -> UpdatePostInput {
        UpdatePostInput {
            title: None,
            photo_url: None,
            slug: None,
            body: None,
            published: None,
            tags: None,
        }
    }

    #[test]
    fn unpublishing_is_not_a_content_change() {
        let with = |change: fn(&mut UpdatePostInput)| {
            let mut input = update_input();
            change(&mut input);
            changes_content(&input)
        };
        assert!(!with(|_| {}));
        assert!(!with(|input| input.published = Some(false)));
        assert!(!with(|input| input.title = Some(String::new())));
        assert!(with(|input| input.published = Some(true)));
        assert!(with(|input| input.title = Some("A new title".into())));
        assert!(with(|input| input.tags = Some(Vec::new())));
    }

    #[test]
    fn update_columns_follow_echobackend_rules() {
        // Nothing sent: a no-op (no UPDATE, updated_at untouched).
        assert!(PostColumnUpdates::from_input(&update_input()).is_empty());

        // Exact "" is ignored (photo_url can never be cleared)...
        let input = UpdatePostInput {
            title: Some(String::new()),
            photo_url: Some(String::new()),
            ..update_input()
        };
        assert!(PostColumnUpdates::from_input(&input).is_empty());

        // ...while whitespace-only values are written, and `published` counts.
        let input = UpdatePostInput {
            title: Some("  ".into()),
            published: Some(false),
            ..update_input()
        };
        let updates = PostColumnUpdates::from_input(&input);
        assert_eq!(updates.title.as_deref(), Some("  "));
        assert_eq!(updates.published, Some(false));
        assert!(!updates.is_empty());
    }
}
