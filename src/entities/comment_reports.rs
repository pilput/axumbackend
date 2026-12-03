//! `comment_reports` (PIL-38). The table is created by echobackend's
//! migrations, not in this repo.

use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "comment_reports")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: Uuid,
    pub comment_id: Uuid,
    /// NULL once the reporter's account is hard-deleted.
    pub reporter_id: Option<Uuid>,
    /// One of `crate::services::post_report::REASON_CHOICES`.
    pub reason: String,
    pub details: Option<String>,
    /// `pending` (default), `reviewed` or `dismissed`.
    pub status: String,
    pub created_at: DateTimeWithTimeZone,
    pub reviewed_at: Option<DateTimeWithTimeZone>,
    pub reviewed_by: Option<Uuid>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::post_comments::Entity",
        from = "Column::CommentId",
        to = "super::post_comments::Column::Id",
        on_update = "NoAction",
        on_delete = "Cascade"
    )]
    PostComments,
}

impl Related<super::post_comments::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::PostComments.def()
    }
}

impl ActiveModelBehavior for ActiveModel {}
