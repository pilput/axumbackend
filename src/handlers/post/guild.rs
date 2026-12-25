//! Endpoints linking posts and guilds (echobackend `post_guild_handler.go`).

use super::PostIdParam;
use crate::dto::guild::GuildSlugPath;
use crate::dto::post::{PostPaginationQuery, SetPostGuildRequest};
use crate::http::auth::AuthUser;
use crate::http::error::AppError;
use crate::http::extract::{VBind, VPath, VQuery, bind_message};
use crate::http::response::ApiResponse;
use crate::infra::database::DbPool;
use crate::models::post::Post;
use crate::services::post::PostGuildError;
use axum::{Json, extract::State};

/// echobackend `PostGuildHandler.respondError`: not-found keeps the endpoint
/// `message`, a refusal is explained by the error itself.
fn map_error(message: &'static str) -> impl FnOnce(PostGuildError) -> AppError {
    move |err| match err {
        PostGuildError::Db(err) => AppError::from(err).context(message),
        PostGuildError::PostNotFound | PostGuildError::GuildNotFound => {
            AppError::not_found(message, Some(err.to_string()))
        }
        PostGuildError::PublishForbidden | PostGuildError::ManageForbidden => {
            AppError::Forbidden(err.to_string())
        }
    }
}

pub async fn list_guild_posts(
    State(pool): State<DbPool>,
    VPath(path): VPath<GuildSlugPath>,
    VQuery(query): VQuery<PostPaginationQuery>,
) -> Result<Json<ApiResponse<Vec<Post>>>, AppError> {
    let (limit, offset) = query.resolve(10);
    let (posts, total) = crate::services::post::list_guild_posts(&pool, &path.slug, offset, limit)
        .await
        .map_err(map_error("Failed to get guild posts"))?;
    Ok(Json(ApiResponse::with_meta_message(
        "Successfully retrieved guild posts",
        posts,
        total,
        limit,
        offset,
    )))
}

pub async fn publish_to_guild(
    State(pool): State<DbPool>,
    auth_user: AuthUser,
    PostIdParam(post_id): PostIdParam,
    body: Result<VBind<SetPostGuildRequest>, AppError>,
) -> Result<Json<ApiResponse<()>>, AppError> {
    let VBind(req) = body.map_err(bind_message("Failed to publish post to guild"))?;
    crate::services::post::publish_to_guild(&pool, post_id, auth_user.id, req.guild_id())
        .await
        .map_err(map_error("Failed to publish post to guild"))?;
    Ok(Json(ApiResponse::message(
        "Successfully published post to guild",
    )))
}

pub async fn withdraw_from_guild(
    State(pool): State<DbPool>,
    auth_user: AuthUser,
    PostIdParam(post_id): PostIdParam,
) -> Result<Json<ApiResponse<()>>, AppError> {
    crate::services::post::withdraw_from_guild(&pool, post_id, auth_user.id)
        .await
        .map_err(map_error("Failed to withdraw post from guild"))?;
    Ok(Json(ApiResponse::message(
        "Successfully withdrew post from guild",
    )))
}

pub async fn remove_from_guild(
    State(pool): State<DbPool>,
    auth_user: AuthUser,
    VPath(path): VPath<GuildSlugPath>,
    PostIdParam(post_id): PostIdParam,
) -> Result<Json<ApiResponse<()>>, AppError> {
    crate::services::post::remove_from_guild(&pool, &path.slug, post_id, auth_user.id)
        .await
        .map_err(map_error("Failed to remove post from guild"))?;
    Ok(Json(ApiResponse::message(
        "Successfully removed post from guild",
    )))
}
