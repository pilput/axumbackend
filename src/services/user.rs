use crate::dto::user::{UserDeletedFilter, UserRoleFilter};
use crate::entities::users;
use crate::models::user::{SitemapUser, UserResponse, UserView};
use crate::services::auth::{email_matches, is_unique_violation, normalize_email};
use crate::services::comment::like_escape;
use crate::services::pagination::paginate;
use crate::services::user_hydration;
use chrono::Utc;
use sea_orm::sea_query::Expr;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, Condition, DatabaseConnection, DbErr, EntityTrait,
    FromQueryResult, IntoActiveModel, QueryFilter, QueryOrder, Select, Set,
};
use uuid::Uuid;

async fn hydrate_user(
    db: &DatabaseConnection,
    user: users::Model,
    view: UserView,
) -> Result<UserResponse, DbErr> {
    let users_by_id = user_hydration::load_user_response_map(db, [user.id], view).await?;
    Ok(users_by_id
        .get(&user.id)
        .cloned()
        .unwrap_or_else(|| UserResponse::from_entity_with_view(user, None, None, view)))
}

pub async fn get_by_id(db: &DatabaseConnection, id: Uuid) -> Result<Option<UserResponse>, DbErr> {
    let user = users::Entity::find_by_id(id)
        .filter(users::Column::DeletedAt.is_null())
        .one(db)
        .await?;

    match user {
        Some(user) => Ok(Some(hydrate_user(db, user, UserView::General).await?)),
        None => Ok(None),
    }
}

/// Current user viewing themselves — exposes email + super-admin
/// (echobackend `CurrentUserResponse`).
pub async fn get_current_user(
    db: &DatabaseConnection,
    id: Uuid,
) -> Result<Option<UserResponse>, DbErr> {
    let user = users::Entity::find_by_id(id)
        .filter(users::Column::DeletedAt.is_null())
        .one(db)
        .await?;

    match user {
        Some(user) => Ok(Some(hydrate_user(db, user, UserView::Current).await?)),
        None => Ok(None),
    }
}

/// Admin view of a user — exposes email + super-admin + last-login + deletion
/// info (echobackend `UserToAdminResponse`), with `is_following` populated
/// relative to `current_user_id` (echobackend `GetUserWithFollowStatus`).
pub async fn get_admin_by_id(
    db: &DatabaseConnection,
    id: Uuid,
    current_user_id: Option<Uuid>,
) -> Result<Option<UserResponse>, DbErr> {
    let user = users::Entity::find_by_id(id)
        .filter(users::Column::DeletedAt.is_null())
        .one(db)
        .await?;

    match user {
        Some(user) => {
            let mut response = hydrate_user(db, user, UserView::Admin).await?;
            if let Some(current_user_id) = current_user_id
                && current_user_id != id
            {
                response.is_following = Some(
                    crate::services::user_follow::is_following(db, current_user_id, id).await?,
                );
            }
            Ok(Some(response))
        }
        None => Ok(None),
    }
}

/// Admin view of a *soft-deleted* user only (echobackend `GetAdminByID(id, deletedOnly=true)`).
pub async fn get_admin_by_id_deleted_only(
    db: &DatabaseConnection,
    id: Uuid,
) -> Result<Option<UserResponse>, DbErr> {
    let user = users::Entity::find_by_id(id)
        .filter(users::Column::DeletedAt.is_not_null())
        .one(db)
        .await?;

    match user {
        Some(user) => Ok(Some(hydrate_user(db, user, UserView::Admin).await?)),
        None => Ok(None),
    }
}

pub async fn get_by_username(
    db: &DatabaseConnection,
    username: &str,
) -> Result<Option<UserResponse>, DbErr> {
    let user = users::Entity::find()
        .filter(users::Column::Username.eq(username))
        .filter(users::Column::DeletedAt.is_null())
        .one(db)
        .await?;

    match user {
        Some(user) => Ok(Some(hydrate_user(db, user, UserView::General).await?)),
        None => Ok(None),
    }
}

/// Filters of the admin user list (`GET /api/users`).
#[derive(Debug, Clone, Copy, Default)]
pub struct UserListFilter<'a> {
    pub deleted: UserDeletedFilter,
    pub role: UserRoleFilter,
    /// Trimmed search text; empty means no search.
    pub search: Option<&'a str>,
}

/// The filtered, ordered `SELECT` behind [`get_users`].
fn users_list_query(
    filter: UserListFilter<'_>,
    order_by: Option<&str>,
    order_desc: bool,
) -> Select<users::Entity> {
    let mut query = users::Entity::find().filter(match filter.deleted {
        UserDeletedFilter::Active => Condition::all().add(users::Column::DeletedAt.is_null()),
        UserDeletedFilter::Only => Condition::all().add(users::Column::DeletedAt.is_not_null()),
        UserDeletedFilter::All => Condition::all(),
    });
    match filter.role {
        UserRoleFilter::All => {}
        UserRoleFilter::Admin => query = query.filter(users::Column::IsSuperAdmin.eq(true)),
        // `is_super_admin` is nullable: NULL counts as a regular user.
        UserRoleFilter::User => {
            query = query.filter(
                Condition::any()
                    .add(users::Column::IsSuperAdmin.eq(false))
                    .add(users::Column::IsSuperAdmin.is_null()),
            )
        }
    }
    if let Some(search) = filter.search.filter(|s| !s.is_empty()) {
        // Scoped: `PgExpr::contains` would shadow `str::contains` module-wide.
        use sea_orm::sea_query::extension::postgres::PgExpr;
        let pattern = format!("%{}%", like_escape(search));
        let col = |c: users::Column| Expr::col((users::Entity, c)).ilike(pattern.clone());
        query = query.filter(
            Condition::any()
                .add(col(users::Column::Username))
                .add(col(users::Column::Email))
                .add(col(users::Column::FirstName))
                .add(col(users::Column::LastName)),
        );
    }
    let deleted_filter = filter.deleted;
    let order_column = match order_by {
        Some("last_logged_at") => users::Column::LastLoggedAt,
        Some("username") => users::Column::Username,
        Some("email") => users::Column::Email,
        _ => users::Column::CreatedAt,
    };
    // NULLS LAST so users who never logged in stay at the bottom
    // regardless of asc/desc (Postgres defaults to NULLS FIRST on DESC).
    let nulls = sea_orm::sea_query::NullOrdering::Last;
    let default_order = !matches!(order_by, Some("last_logged_at" | "username" | "email"));
    if default_order && deleted_filter == UserDeletedFilter::Only {
        // echobackend: the trash view's default order is the deletion time,
        // newest first, whatever `order_direction` says (no NULLS LAST).
        query.order_by(users::Column::DeletedAt, sea_orm::Order::Desc)
    } else if order_desc {
        query.order_by_with_nulls(order_column, sea_orm::Order::Desc, nulls)
    } else {
        query.order_by_with_nulls(order_column, sea_orm::Order::Asc, nulls)
    }
}

/// Writers for the public sitemap: only users with at least one visible post,
/// so accounts that never published are not enumerable. `updated_at` also
/// moves when a new post is published, since the profile page lists posts.
pub async fn get_users_for_sitemap(
    db: &DatabaseConnection,
    limit: i64,
) -> Result<Vec<SitemapUser>, DbErr> {
    #[derive(FromQueryResult)]
    struct Row {
        username: String,
        created_at: Option<chrono::DateTime<chrono::FixedOffset>>,
        updated_at: Option<chrono::DateTime<chrono::FixedOffset>>,
    }

    let rows: Vec<Row> = Row::find_by_statement(sea_orm::Statement::from_sql_and_values(
        sea_orm::DbBackend::Postgres,
        r#"
        SELECT
            u.username,
            u.created_at,
            GREATEST(u.updated_at, MAX(p.created_at)) AS updated_at
        FROM users u
        INNER JOIN posts p ON p.created_by = u.id
        WHERE u.deleted_at IS NULL
            AND u.username IS NOT NULL AND u.username <> ''
            AND p.published = true AND p.hidden_at IS NULL
        GROUP BY u.id, u.username, u.created_at, u.updated_at
        ORDER BY u.username ASC
        LIMIT $1
        "#,
        vec![limit.max(0).into()],
    ))
    .all(db)
    .await?;

    Ok(rows
        .into_iter()
        .map(|row| SitemapUser {
            username: row.username,
            created_at: row.created_at.map(|dt| dt.with_timezone(&Utc)),
            updated_at: row.updated_at.map(|dt| dt.with_timezone(&Utc)),
        })
        .collect())
}

pub async fn get_users(
    db: &DatabaseConnection,
    offset: i64,
    limit: i64,
    filter: UserListFilter<'_>,
    order_by: Option<&str>,
    order_desc: bool,
) -> Result<(Vec<UserResponse>, i64), DbErr> {
    let query = users_list_query(filter, order_by, order_desc);
    let (user_models, total) =
        paginate(db, query, offset.max(0) as u64, limit.max(0) as u64).await?;

    let responses = user_models
        .into_iter()
        .map(|user| UserResponse::from_entity_with_view(user, None, None, UserView::Admin))
        .collect();

    Ok((responses, total as i64))
}

pub async fn soft_delete(db: &DatabaseConnection, id: Uuid) -> Result<bool, DbErr> {
    let Some(user) = users::Entity::find_by_id(id)
        .filter(users::Column::DeletedAt.is_null())
        .one(db)
        .await?
    else {
        return Ok(false);
    };

    let mut active = user.into_active_model();
    active.deleted_at = Set(Some(Utc::now().into()));
    active.updated_at = Set(Some(Utc::now().into()));
    active.update(db).await?;

    Ok(true)
}

#[derive(Debug)]
pub enum RestoreError {
    Db(DbErr),
    NotFound,
    Conflict,
}

impl From<DbErr> for RestoreError {
    fn from(err: DbErr) -> Self {
        Self::Db(err)
    }
}

/// Restores a soft-deleted user, mirroring echobackend's `RestoreByID`
/// (`internal/repository/user_repository.go`): rejects the restore with a
/// conflict if another *active* user holds the same email (case-insensitive)
/// or username (exact).
pub async fn restore(db: &DatabaseConnection, id: Uuid) -> Result<UserResponse, RestoreError> {
    let Some(user) = users::Entity::find_by_id(id)
        .filter(users::Column::DeletedAt.is_not_null())
        .one(db)
        .await?
    else {
        return Err(RestoreError::NotFound);
    };

    let email_taken = users::Entity::find()
        .filter(email_matches(&user.email))
        .filter(users::Column::Id.ne(id))
        .filter(users::Column::DeletedAt.is_null())
        .one(db)
        .await?
        .is_some();
    if email_taken {
        return Err(RestoreError::Conflict);
    }

    if let Some(username) = user.username.clone().filter(|u| !u.is_empty()) {
        let username_taken = users::Entity::find()
            .filter(users::Column::Username.eq(username))
            .filter(users::Column::Id.ne(id))
            .filter(users::Column::DeletedAt.is_null())
            .one(db)
            .await?
            .is_some();
        if username_taken {
            return Err(RestoreError::Conflict);
        }
    }

    let mut active = user.into_active_model();
    active.deleted_at = Set(None);
    active.updated_at = Set(Some(Utc::now().into()));
    let restored_user = active.update(db).await?;

    Ok(hydrate_user(db, restored_user, UserView::Admin).await?)
}

#[derive(Debug)]
pub enum UserError {
    Db(DbErr),
    NotFound,
    UserExists,
    InvalidData(String),
}

impl From<DbErr> for UserError {
    fn from(err: DbErr) -> Self {
        Self::Db(err)
    }
}

pub async fn create_user(
    db: &DatabaseConnection,
    req: crate::dto::user::CreateUserRequest,
) -> Result<UserResponse, UserError> {
    // echobackend `CreateUser`: normalized email; both checks only consider
    // active users (email case-insensitive, username exact).
    let email = normalize_email(&req.email);
    let email_exists = users::Entity::find()
        .filter(email_matches(&email))
        .filter(users::Column::DeletedAt.is_null())
        .one(db)
        .await?
        .is_some();
    if email_exists {
        return Err(UserError::UserExists);
    }

    let username_exists = users::Entity::find()
        .filter(users::Column::Username.eq(&req.username))
        .filter(users::Column::DeletedAt.is_null())
        .one(db)
        .await?
        .is_some();
    if username_exists {
        return Err(UserError::UserExists);
    }

    let hashed = crate::services::auth::hash_password_async(&req.password)
        .await
        .map_err(|e| UserError::InvalidData(format!("{e:?}")))?;

    let inserted = users::ActiveModel {
        id: Set(Uuid::now_v7()),
        email: Set(email),
        username: Set(Some(req.username)),
        password: Set(Some(hashed)),
        // Empty names are stored as NULL, like echobackend.
        first_name: Set(req.first_name.filter(|name| !name.is_empty())),
        last_name: Set(req.last_name.filter(|name| !name.is_empty())),
        created_at: Set(Some(Utc::now().into())),
        updated_at: Set(Some(Utc::now().into())),
        ..Default::default()
    }
    .insert(db)
    .await;
    let new_user = match inserted {
        Ok(user) => user,
        Err(err) if is_unique_violation(&err) => return Err(UserError::UserExists),
        Err(err) => return Err(err.into()),
    };

    Ok(hydrate_user(db, new_user, UserView::Admin).await?)
}

/// Points the user's profile image at an uploaded object key.
pub async fn set_image(db: &DatabaseConnection, id: Uuid, image: &str) -> Result<(), UserError> {
    let user = users::Entity::find_by_id(id)
        .filter(users::Column::DeletedAt.is_null())
        .one(db)
        .await?
        .ok_or(UserError::NotFound)?;

    let mut active = user.into_active_model();
    active.image = Set(Some(image.to_string()));
    active.updated_at = Set(Some(Utc::now().into()));
    active.update(db).await?;
    Ok(())
}

pub async fn update_user(
    db: &DatabaseConnection,
    id: Uuid,
    req: crate::dto::user::UpdateUserRequest,
) -> Result<UserResponse, UserError> {
    let user = users::Entity::find_by_id(id)
        .filter(users::Column::DeletedAt.is_null())
        .one(db)
        .await?
        .ok_or(UserError::NotFound)?;

    // echobackend `UpdateUser`: normalized email; conflicts are other active
    // users (email case-insensitive, username exact).
    let email = normalize_email(&req.email);
    if user.email != email {
        let email_taken = users::Entity::find()
            .filter(email_matches(&email))
            .filter(users::Column::Id.ne(id))
            .filter(users::Column::DeletedAt.is_null())
            .one(db)
            .await?
            .is_some();
        if email_taken {
            return Err(UserError::UserExists);
        }
    }

    if user.username.as_deref() != Some(&req.username) {
        let username_taken = users::Entity::find()
            .filter(users::Column::Username.eq(&req.username))
            .filter(users::Column::Id.ne(id))
            .filter(users::Column::DeletedAt.is_null())
            .one(db)
            .await?
            .is_some();
        if username_taken {
            return Err(UserError::UserExists);
        }
    }

    let mut active = user.into_active_model();
    active.email = Set(email);
    active.username = Set(Some(req.username));
    active.first_name = Set(req.first_name);
    active.last_name = Set(req.last_name);
    if let Some(is_super_admin) = req.is_super_admin {
        active.is_super_admin = Set(Some(is_super_admin));
    }
    active.updated_at = Set(Some(Utc::now().into()));
    let updated = active.update(db).await?;

    Ok(hydrate_user(db, updated, UserView::Admin).await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{DatabaseBackend, QueryTrait};

    fn sql(filter: UserListFilter<'_>) -> String {
        users_list_query(filter, Some("last_logged_at"), true)
            .build(DatabaseBackend::Postgres)
            .to_string()
    }

    #[test]
    fn list_query_without_filters_only_hides_deleted() {
        let sql = sql(UserListFilter::default());
        assert!(sql.contains("\"users\".\"deleted_at\" IS NULL"), "{sql}");
        assert!(!sql.contains("ILIKE"), "{sql}");
        assert!(!sql.contains("\"is_super_admin\" ="), "{sql}");
        assert!(
            sql.contains("ORDER BY \"users\".\"last_logged_at\" DESC NULLS LAST"),
            "{sql}"
        );
    }

    #[test]
    fn list_query_searches_name_and_email_escaped() {
        let sql = sql(UserListFilter {
            search: Some("100%_x"),
            ..Default::default()
        });
        for col in ["username", "email", "first_name", "last_name"] {
            assert!(sql.contains(&format!("\"users\".\"{col}\" ILIKE")), "{sql}");
        }
        assert!(sql.contains(r"100\\%\\_x"), "{sql}");
    }

    #[test]
    fn list_query_empty_search_is_ignored() {
        let sql = sql(UserListFilter {
            search: Some(""),
            ..Default::default()
        });
        assert!(!sql.contains("ILIKE"), "{sql}");
    }

    #[test]
    fn list_query_role_filters() {
        let admin = sql(UserListFilter {
            role: UserRoleFilter::Admin,
            ..Default::default()
        });
        assert!(
            admin.contains("\"users\".\"is_super_admin\" = TRUE"),
            "{admin}"
        );

        let user = sql(UserListFilter {
            role: UserRoleFilter::User,
            ..Default::default()
        });
        assert!(
            user.contains(
                "(\"users\".\"is_super_admin\" = FALSE OR \"users\".\"is_super_admin\" IS NULL)"
            ),
            "{user}"
        );
    }
}
