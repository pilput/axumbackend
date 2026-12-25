//! Posts published under a guild (echobackend `post_guild_service.go` and
//! `post_guild_repository.go`). Choosing the guild at creation time is part of
//! `write::create_post`.

use super::active_posts;
use super::read::hydrate_posts;
use crate::entities::posts;
use crate::models::post::Post;
use crate::services::guild_access;
use crate::services::pagination::paginate;
use chrono::Utc;
use sea_orm::sea_query::{Expr, SimpleExpr};
use sea_orm::{ColumnTrait, DatabaseConnection, DbErr, EntityTrait, QueryFilter, QueryOrder};
use uuid::Uuid;

#[derive(Debug)]
pub enum PostGuildError {
    /// No such post in the scope of the write (owner or guild).
    PostNotFound,
    /// Missing, or hidden from this viewer.
    GuildNotFound,
    PublishForbidden,
    ManageForbidden,
    Db(DbErr),
}

impl std::fmt::Display for PostGuildError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let message = match self {
            Self::Db(err) => return write!(f, "{err}"),
            Self::PostNotFound => "post not found",
            Self::GuildNotFound => "guild not found",
            Self::PublishForbidden => PUBLISH_FORBIDDEN_MESSAGE,
            Self::ManageForbidden => "only guild owners and admins can remove posts from the guild",
        };
        f.write_str(message)
    }
}

impl From<DbErr> for PostGuildError {
    fn from(err: DbErr) -> Self {
        Self::Db(err)
    }
}

/// echobackend `ErrGuildPublishForbidden`, also answered by the post writes.
pub const PUBLISH_FORBIDDEN_MESSAGE: &str = "only owners and admins of a public guild can publish as it; remove the post from the guild to edit it on your own";

/// Whether `user_id` may put content under the guild's name. A missing or
/// private guild answers like a missing permission, so the response does not
/// reveal which guild ids exist.
pub(super) async fn can_publish(
    db: &DatabaseConnection,
    guild_id: Uuid,
    user_id: Uuid,
) -> Result<bool, DbErr> {
    Ok(guild_access::access_by_id(db, guild_id, Some(user_id))
        .await?
        .can_publish)
}

/// The guild's publicly visible posts, newest first, bodies truncated.
pub async fn list_guild_posts(
    db: &DatabaseConnection,
    guild_slug: &str,
    offset: i64,
    limit: i64,
) -> Result<(Vec<Post>, i64), PostGuildError> {
    let access = guild_access::access_by_slug(db, guild_slug, None).await?;
    if !access.is_public {
        return Err(PostGuildError::GuildNotFound);
    }

    let query = active_posts()
        .filter(posts::Column::GuildId.eq(access.guild_id))
        .filter(posts::Column::Published.eq(true))
        .filter(posts::Column::HiddenAt.is_null())
        .order_by_desc(posts::Column::CreatedAt);
    let (models, total) = paginate(
        db,
        query,
        Ord::max(offset, 0) as u64,
        Ord::max(limit, 0) as u64,
    )
    .await?;

    Ok((hydrate_posts(db, models, true).await?, total as i64))
}

/// Writes `guild_id` on the post matched by `scope`, which also carries the
/// authorization, so check and write are one statement.
async fn update_guild(
    db: &DatabaseConnection,
    post_id: Uuid,
    scope: SimpleExpr,
    guild_id: Option<Uuid>,
) -> Result<(), PostGuildError> {
    let result = posts::Entity::update_many()
        .col_expr(posts::Column::GuildId, Expr::value(guild_id))
        .col_expr(posts::Column::UpdatedAt, Expr::value(Utc::now()))
        .filter(posts::Column::Id.eq(post_id))
        .filter(scope)
        .exec(db)
        .await?;
    if result.rows_affected == 0 {
        return Err(PostGuildError::PostNotFound);
    }
    Ok(())
}

/// Puts the author's own post under a guild.
pub async fn publish_to_guild(
    db: &DatabaseConnection,
    post_id: Uuid,
    user_id: Uuid,
    guild_id: Uuid,
) -> Result<(), PostGuildError> {
    if !can_publish(db, guild_id, user_id).await? {
        return Err(PostGuildError::PublishForbidden);
    }
    let own = posts::Column::CreatedBy.eq(user_id);
    update_guild(db, post_id, own, Some(guild_id)).await
}

/// Makes the author's own post personal again. It needs no guild permission:
/// authors can always take their writing back.
pub async fn withdraw_from_guild(
    db: &DatabaseConnection,
    post_id: Uuid,
    user_id: Uuid,
) -> Result<(), PostGuildError> {
    let own = posts::Column::CreatedBy.eq(user_id);
    update_guild(db, post_id, own, None).await
}

/// Lets a guild's managers take a post off the guild. The post itself stays
/// with its author.
pub async fn remove_from_guild(
    db: &DatabaseConnection,
    guild_slug: &str,
    post_id: Uuid,
    user_id: Uuid,
) -> Result<(), PostGuildError> {
    let access = guild_access::access_by_slug(db, guild_slug, Some(user_id)).await?;
    if !access.is_visible() {
        return Err(PostGuildError::GuildNotFound);
    }
    if !access.can_manage_posts {
        return Err(PostGuildError::ManageForbidden);
    }
    let in_guild = posts::Column::GuildId.eq(access.guild_id);
    update_guild(db, post_id, in_guild, None).await
}
