use crate::entities::tags;
use crate::infra::cache;
use crate::models::tag::{SitemapTag, Tag, TrendingTag};
use chrono::Utc;
use sea_orm::sea_query::{Expr, Func, SimpleExpr};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseConnection, DbErr, EntityTrait, FromQueryResult,
    IntoActiveModel, PaginatorTrait, QueryFilter, QueryOrder, Set,
};

/// `LOWER(name) IN (...)`: tags named like any of `names`, ignoring case.
pub(crate) fn name_in_ignoring_case(names: &[String]) -> SimpleExpr {
    // Scoped: at module level its `max` clashes with `Ord::max`.
    use sea_orm::sea_query::ExprTrait;
    Expr::expr(Func::lower(Expr::col((tags::Entity, tags::Column::Name))))
        .is_in(names.iter().map(|name| name.to_lowercase()))
}

/// Whether a tag other than `except_id` already has this name, ignoring case.
pub async fn tag_name_taken(
    db: &DatabaseConnection,
    name: &str,
    except_id: Option<i32>,
) -> Result<bool, DbErr> {
    let mut query = tags::Entity::find().filter(name_in_ignoring_case(&[name.to_string()]));
    if let Some(id) = except_id {
        query = query.filter(tags::Column::Id.ne(id));
    }
    Ok(query.count(db).await? > 0)
}

pub async fn get_tag_by_id(db: &DatabaseConnection, id: i32) -> Result<Option<Tag>, DbErr> {
    let tag = tags::Entity::find_by_id(id).one(db).await?;
    Ok(tag.map(Into::into))
}

pub async fn get_tags_for_sitemap(
    db: &DatabaseConnection,
    limit: i64,
) -> Result<Vec<SitemapTag>, DbErr> {
    #[derive(FromQueryResult)]
    struct Row {
        name: String,
        created_at: Option<chrono::DateTime<chrono::FixedOffset>>,
    }

    let rows: Vec<Row> = Row::find_by_statement(sea_orm::Statement::from_sql_and_values(
        sea_orm::DbBackend::Postgres,
        r#"
        SELECT t.name, t.created_at
        FROM tags t
        INNER JOIN posts_to_tags ptt ON ptt.tag_id = t.id
        INNER JOIN posts p ON p.id = ptt.post_id
        INNER JOIN users u ON u.id = p.created_by AND u.deleted_at IS NULL
        WHERE p.published = true AND p.hidden_at IS NULL
        GROUP BY t.id, t.name, t.created_at
        ORDER BY t.name ASC
        LIMIT $1
        "#,
        vec![limit.max(0).into()],
    ))
    .all(db)
    .await?;

    Ok(rows
        .into_iter()
        .map(|row| SitemapTag {
            name: row.name,
            created_at: row.created_at.map(|dt| dt.with_timezone(&Utc)),
        })
        .collect())
}

pub async fn get_all_tags(db: &DatabaseConnection) -> Result<Vec<Tag>, DbErr> {
    let tag_models = tags::Entity::find()
        .order_by_asc(tags::Column::Name)
        .all(db)
        .await?;

    Ok(tag_models.into_iter().map(Into::into).collect())
}

pub async fn create_tag(db: &DatabaseConnection, name: String) -> Result<Tag, DbErr> {
    let tag = tags::ActiveModel {
        name: Set(name),
        created_at: Set(Some(Utc::now().into())),
        ..Default::default()
    }
    .insert(db)
    .await?;

    Ok(tag.into())
}

pub async fn update_tag(
    db: &DatabaseConnection,
    id: i32,
    name: String,
) -> Result<Option<Tag>, DbErr> {
    let Some(tag) = tags::Entity::find_by_id(id).one(db).await? else {
        return Ok(None);
    };

    let mut active = tag.into_active_model();
    active.name = Set(name);
    let tag = active.update(db).await?;

    Ok(Some(tag.into()))
}

pub async fn delete_tag(db: &DatabaseConnection, id: i32) -> Result<bool, DbErr> {
    let result = tags::Entity::delete_by_id(id).exec(db).await?;
    Ok(result.rows_affected > 0)
}

/// Redis key and TTL shared with echobackend's `GetTrendingTags`
/// (`<prefix>:tags:trending`, a JSON array of `TrendingTag`, no limit in the key).
const TRENDING_TAGS_CACHE_KEY: [&str; 2] = ["tags", "trending"];
const TRENDING_TAGS_TTL: std::time::Duration = std::time::Duration::from_secs(30 * 60);

/// Top tags by the engagement of their visible posts (published, not hidden
/// by moderation, author not deleted). Cached for 30 minutes when Redis is on.
pub async fn get_trending_tags(
    db: &DatabaseConnection,
    limit: i64,
) -> Result<Vec<TrendingTag>, DbErr> {
    if let Some(tags) = cache::read_json::<Vec<TrendingTag>>(&TRENDING_TAGS_CACHE_KEY).await {
        return Ok(tags);
    }
    let tags = query_trending_tags(db, limit).await?;
    cache::write_json(&TRENDING_TAGS_CACHE_KEY, &tags, TRENDING_TAGS_TTL).await;
    Ok(tags)
}

async fn query_trending_tags(
    db: &DatabaseConnection,
    limit: i64,
) -> Result<Vec<TrendingTag>, DbErr> {
    #[derive(FromQueryResult)]
    struct Row {
        id: i32,
        name: String,
        total_views: i64,
        total_likes: i64,
        trending_score: i64,
    }

    let rows: Vec<Row> = Row::find_by_statement(sea_orm::Statement::from_sql_and_values(
        sea_orm::DbBackend::Postgres,
        r#"
        SELECT t.id,
               t.name,
               COALESCE(SUM(p.view_count), 0)::bigint AS total_views,
               COALESCE(SUM(p.like_count), 0)::bigint AS total_likes,
               COALESCE(SUM(p.like_count * 2 + p.bookmark_count * 2 + p.view_count), 0)::bigint AS trending_score,
               COUNT(ptt.post_id)::bigint AS post_count
        FROM tags t
        INNER JOIN posts_to_tags ptt ON ptt.tag_id = t.id
        INNER JOIN posts p ON p.id = ptt.post_id
        INNER JOIN users u ON u.id = p.created_by AND u.deleted_at IS NULL
        WHERE p.published = true AND p.hidden_at IS NULL
        GROUP BY t.id, t.name
        ORDER BY trending_score DESC, post_count DESC, t.name ASC
        LIMIT $1
        "#,
        vec![limit.max(0).into()],
    ))
    .all(db)
    .await?;

    Ok(rows
        .into_iter()
        .map(|row| TrendingTag {
            id: row.id,
            name: row.name,
            total_views: row.total_views,
            total_likes: row.total_likes,
            trending_score: row.trending_score,
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{DbBackend, QueryTrait};

    #[test]
    fn name_filter_ignores_case() {
        let sql = tags::Entity::find()
            .filter(name_in_ignoring_case(&["React".into(), "Rust".into()]))
            .build(DbBackend::Postgres)
            .to_string();
        assert!(
            sql.ends_with(r#"WHERE LOWER("tags"."name") IN ('react', 'rust')"#),
            "{sql}"
        );
    }
}
