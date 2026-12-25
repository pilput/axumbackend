//! What a user may do in a guild (echobackend `guilds/guild_access.go`). This
//! is the only place that turns roles into permissions for other domains, so a
//! new role or a per-guild publishing setting is a change to `access_for`.

use crate::entities::{guild_members, guilds};
use crate::models::guild::{GuildBrief, is_guild_manager};
use crate::services::guild::lookup_membership;
use sea_orm::{ColumnTrait, DatabaseConnection, DbErr, EntityTrait, QueryFilter};
use std::collections::HashMap;
use uuid::Uuid;

/// One user's rights in one guild. The default value stands for a guild that
/// does not exist: nothing is visible and nothing is allowed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GuildAccess {
    pub guild_id: Uuid,
    pub is_public: bool,
    pub is_member: bool,
    /// May put a post under the guild's name.
    pub can_publish: bool,
    /// May remove other people's posts from the guild.
    pub can_manage_posts: bool,
}

impl GuildAccess {
    /// Whether the user may know the guild exists.
    pub fn is_visible(&self) -> bool {
        self.is_public || self.is_member
    }
}

/// The permission policy. `member` is `None` for non-members.
fn access_for(guild: &guilds::Model, member: Option<&guild_members::Model>) -> GuildAccess {
    let manages = member.is_some_and(|member| is_guild_manager(&member.role));
    GuildAccess {
        guild_id: guild.id,
        is_public: guild.is_public,
        is_member: member.is_some(),
        // Anyone can join a public guild, so membership alone must not be
        // enough to speak in its name. Private guilds publish nothing.
        can_publish: guild.is_public && manages,
        can_manage_posts: manages,
    }
}

async fn access_of(
    db: &DatabaseConnection,
    guild: Option<guilds::Model>,
    user_id: Option<Uuid>,
) -> Result<GuildAccess, DbErr> {
    let Some(guild) = guild else {
        return Ok(GuildAccess::default());
    };
    let member = lookup_membership(db, guild.id, user_id).await?;
    Ok(access_for(&guild, member.as_ref()))
}

/// `user_id` is `None` for an anonymous viewer. A missing guild yields the
/// default access, not an error.
pub async fn access_by_id(
    db: &DatabaseConnection,
    guild_id: Uuid,
    user_id: Option<Uuid>,
) -> Result<GuildAccess, DbErr> {
    let guild = guilds::Entity::find_by_id(guild_id).one(db).await?;
    access_of(db, guild, user_id).await
}

/// [`access_by_id`] for a guild addressed by its slug.
pub async fn access_by_slug(
    db: &DatabaseConnection,
    guild_slug: &str,
    user_id: Option<Uuid>,
) -> Result<GuildAccess, DbErr> {
    let guild = guilds::Entity::find()
        .filter(guilds::Column::Slug.eq(guild_slug))
        .one(db)
        .await?;
    access_of(db, guild, user_id).await
}

/// The labels of the public guilds among `ids`, keyed by guild id. Private
/// guilds are left out so post content never reveals them.
pub async fn load_public_guild_briefs(
    db: &DatabaseConnection,
    ids: impl IntoIterator<Item = Uuid>,
) -> Result<HashMap<Uuid, GuildBrief>, DbErr> {
    let ids: Vec<Uuid> = ids.into_iter().collect();
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    Ok(guilds::Entity::find()
        .filter(guilds::Column::Id.is_in(ids))
        .filter(guilds::Column::IsPublic.eq(true))
        .all(db)
        .await?
        .into_iter()
        .map(|guild| (guild.id, guild.into()))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::guild::{GUILD_ROLE_ADMIN, GUILD_ROLE_MEMBER, GUILD_ROLE_OWNER};

    fn guild(is_public: bool) -> guilds::Model {
        guilds::Model {
            id: Uuid::now_v7(),
            owner_id: Uuid::now_v7(),
            name: "Guild".into(),
            slug: "guild".into(),
            description: None,
            avatar_url: None,
            is_public,
            member_count: 1,
            created_at: None,
            updated_at: None,
        }
    }

    fn member(role: &str) -> guild_members::Model {
        guild_members::Model {
            id: Uuid::now_v7(),
            guild_id: Uuid::now_v7(),
            user_id: Uuid::now_v7(),
            role: role.into(),
            created_at: None,
            updated_at: None,
        }
    }

    #[test]
    fn access_policy() {
        // (public, role, publish, manage, visible)
        let cases = [
            (true, None, false, false, true),
            (true, Some(GUILD_ROLE_MEMBER), false, false, true),
            (true, Some(GUILD_ROLE_ADMIN), true, true, true),
            (true, Some(GUILD_ROLE_OWNER), true, true, true),
            (false, None, false, false, false),
            (false, Some(GUILD_ROLE_MEMBER), false, false, true),
            (false, Some(GUILD_ROLE_OWNER), false, true, true),
        ];
        for (is_public, role, publish, manage, visible) in cases {
            let member = role.map(member);
            let access = access_for(&guild(is_public), member.as_ref());
            assert_eq!(
                (
                    access.can_publish,
                    access.can_manage_posts,
                    access.is_visible()
                ),
                (publish, manage, visible),
                "public={is_public} role={role:?}"
            );
        }

        let none = GuildAccess::default();
        assert!(!none.is_visible() && !none.can_publish && !none.can_manage_posts);
    }
}
