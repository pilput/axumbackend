use crate::dto::validation::{parse_canonical_uuid, parse_pagination, required};
use crate::services::comment::{CommentListStatus, CommentStatus};
use crate::services::comment_report::ReportReview;
use garde::Validate;
use serde::Deserialize;
use uuid::Uuid;

fn comment_status<T: AsRef<str>>(value: &T, _: &()) -> garde::Result {
    let value = value.as_ref();
    if value.is_empty() {
        return Err(garde::Error::new("required"));
    }
    if CommentStatus::parse(value).is_some() {
        Ok(())
    } else {
        Err(garde::Error::new(format!(
            "oneof:{}",
            CommentStatus::CHOICES.join(" ")
        )))
    }
}

/// An optional status filter: empty or `all` means no filter, `reported`
/// means "has a pending report".
fn comment_status_filter<T: AsRef<str>>(value: &T, _: &()) -> garde::Result {
    let value = value.as_ref();
    if value.is_empty() || value == "all" || CommentListStatus::parse(value).is_some() {
        Ok(())
    } else {
        Err(garde::Error::new(format!(
            "oneof:all {} reported",
            CommentStatus::CHOICES.join(" ")
        )))
    }
}

fn report_review<T: AsRef<str>>(value: &T, _: &()) -> garde::Result {
    let value = value.as_ref();
    if value.is_empty() {
        return Err(garde::Error::new("required"));
    }
    if ReportReview::parse(value).is_some() {
        Ok(())
    } else {
        Err(garde::Error::new(format!(
            "oneof:{}",
            ReportReview::CHOICES.join(" ")
        )))
    }
}

/// `POST /api/posts/{id}/comments/{comment_id}/reports` body, validated like
/// echobackend's `CreatePostReportRequest`.
#[derive(Deserialize, Validate, Default)]
pub struct CommentReportRequest {
    #[serde(default)]
    #[garde(custom(crate::dto::post_report::report_reason))]
    pub reason: String,
    #[garde(inner(length(chars, max = 1000)))]
    pub details: Option<String>,
}

/// `PATCH /api/posts/{id}/comments/{comment_id}/reports` body.
#[derive(Deserialize, Validate, Default)]
#[serde(default)]
pub struct ResolveCommentReportsRequest {
    #[garde(custom(report_review))]
    pub status: String,
}

impl ResolveCommentReportsRequest {
    /// The validated review (call after validation).
    pub fn review(&self) -> ReportReview {
        ReportReview::parse(&self.status).unwrap_or(ReportReview::Reviewed)
    }
}

fn optional_uuid<T: AsRef<str>>(value: &T, _: &()) -> garde::Result {
    let value = value.as_ref();
    if value.is_empty() || parse_canonical_uuid(value).is_some() {
        Ok(())
    } else {
        Err(garde::Error::new("uuid"))
    }
}

/// echobackend `CreateCommentRequest`: `text` `required,min=1,max=1000`. A
/// missing `text` defaults to empty so it is a 422 `required`.
#[derive(Deserialize, Validate, Default)]
#[serde(default)]
pub struct CommentRequest {
    #[garde(custom(required), length(chars, min = 1, max = 1000))]
    pub text: String,
}

/// `/api/posts/{id}/comments`: the id is taken raw like echobackend's
/// `c.Param("id")`, so a malformed id is a 404 "post not found" (echobackend's
/// `GetPostByID` failure) instead of a 400 path rejection, and is reported
/// only after the body has been validated.
#[derive(Deserialize, Validate)]
pub struct CommentPostPath {
    #[garde(skip)]
    pub id: String,
}

/// `PATCH /api/posts/{id}/comments/{comment_id}/status` body.
#[derive(Deserialize, Validate, Default)]
#[serde(default)]
pub struct CommentStatusRequest {
    #[garde(custom(comment_status))]
    pub status: String,
}

impl CommentStatusRequest {
    /// The validated status (call after validation).
    pub fn status(&self) -> CommentStatus {
        CommentStatus::parse(&self.status).unwrap_or(CommentStatus::Visible)
    }
}

/// `GET /api/posts/me/comments` query. `limit`/`offset` are lenient like every
/// list endpoint (default limit 20, max 100); `post_id` must be a canonical
/// UUID and `status` one of `all|visible|hidden|spam|reported` (422
/// otherwise; `reported` = has a pending report);
/// `search` matches the comment text (`ILIKE`).
#[derive(Deserialize, Validate, Default)]
pub struct MyPostCommentsQuery {
    #[garde(skip)]
    pub offset: Option<String>,
    #[garde(skip)]
    pub limit: Option<String>,
    #[garde(inner(custom(optional_uuid)))]
    pub post_id: Option<String>,
    #[garde(inner(custom(comment_status_filter)))]
    pub status: Option<String>,
    #[garde(inner(length(chars, max = 200)))]
    pub search: Option<String>,
}

impl MyPostCommentsQuery {
    /// Returns `(limit, offset)`.
    pub fn resolve(&self) -> (i64, i64) {
        parse_pagination(self.offset.as_deref(), self.limit.as_deref(), 20)
    }

    pub fn post_id(&self) -> Option<Uuid> {
        self.post_id.as_deref().and_then(parse_canonical_uuid)
    }

    pub fn status(&self) -> Option<CommentListStatus> {
        self.status.as_deref().and_then(CommentListStatus::parse)
    }

    pub fn search(&self) -> Option<&str> {
        self.search
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dto::validation::failing_tags;

    #[test]
    fn status_request_requires_a_known_status() {
        let missing: CommentStatusRequest = serde_json::from_str("{}").unwrap();
        assert_eq!(
            failing_tags(&missing),
            vec![("Status".to_string(), "required".to_string())]
        );
        let bad = CommentStatusRequest {
            status: "deleted".into(),
        };
        assert_eq!(failing_tags(&bad)[0].1, "oneof");
        for ok in ["visible", "hidden", "spam"] {
            let req = CommentStatusRequest { status: ok.into() };
            assert!(failing_tags(&req).is_empty());
            assert_eq!(req.status().as_str(), ok);
        }
    }

    #[test]
    fn my_post_comments_query_filters() {
        let q = MyPostCommentsQuery::default();
        assert!(failing_tags(&q).is_empty());
        assert_eq!(q.resolve(), (20, 0));
        assert_eq!(q.post_id(), None);
        assert!(q.status().is_none());
        assert_eq!(q.search(), None);

        let q = MyPostCommentsQuery {
            offset: Some("40".into()),
            limit: Some("500".into()),
            post_id: Some("0190a8f2-1c3e-7b4a-9d6e-2f1a3b4c5d6e".into()),
            status: Some("spam".into()),
            search: Some("  buy now ".into()),
        };
        assert!(failing_tags(&q).is_empty());
        assert_eq!(q.resolve(), (100, 40));
        assert!(q.post_id().is_some());
        assert_eq!(q.status(), Some(CommentListStatus::Is(CommentStatus::Spam)));
        let reported = MyPostCommentsQuery {
            status: Some("reported".into()),
            ..Default::default()
        };
        assert!(failing_tags(&reported).is_empty());
        assert_eq!(reported.status(), Some(CommentListStatus::Reported));
        assert_eq!(q.search(), Some("buy now"));

        let all = MyPostCommentsQuery {
            status: Some("all".into()),
            ..Default::default()
        };
        assert!(failing_tags(&all).is_empty());
        assert!(all.status().is_none());

        let bad = MyPostCommentsQuery {
            post_id: Some("nope".into()),
            status: Some("deleted".into()),
            ..Default::default()
        };
        let tags = failing_tags(&bad);
        assert_eq!(tags[0], ("PostID".to_string(), "uuid".to_string()));
        assert_eq!(tags[1].0, "Status");
    }

    #[test]
    fn comment_text_is_required() {
        let missing: CommentRequest = serde_json::from_str("{}").unwrap();
        assert_eq!(
            failing_tags(&missing),
            vec![("Text".to_string(), "required".to_string())]
        );
        let long = CommentRequest {
            text: "x".repeat(1001),
        };
        assert_eq!(
            failing_tags(&long),
            vec![("Text".to_string(), "max".to_string())]
        );
        assert!(failing_tags(&CommentRequest { text: "ok".into() }).is_empty());
    }

    #[test]
    fn report_bodies_validate_like_post_reports() {
        let missing: CommentReportRequest = serde_json::from_str("{}").unwrap();
        assert_eq!(
            failing_tags(&missing),
            vec![("Reason".to_string(), "required".to_string())]
        );
        let bad = CommentReportRequest {
            reason: "boring".into(),
            details: None,
        };
        assert_eq!(failing_tags(&bad)[0].1, "oneof");
        let long = CommentReportRequest {
            reason: "spam".into(),
            details: Some("x".repeat(1001)),
        };
        assert_eq!(failing_tags(&long)[0].0, "Details");
        let ok = CommentReportRequest {
            reason: "harassment".into(),
            details: Some("rude".into()),
        };
        assert!(failing_tags(&ok).is_empty());

        let missing: ResolveCommentReportsRequest = serde_json::from_str("{}").unwrap();
        assert_eq!(failing_tags(&missing)[0].1, "required");
        let bad = ResolveCommentReportsRequest {
            status: "pending".into(),
        };
        assert_eq!(failing_tags(&bad)[0].1, "oneof");
        for (raw, review) in [
            ("reviewed", ReportReview::Reviewed),
            ("dismissed", ReportReview::Dismissed),
        ] {
            let req = ResolveCommentReportsRequest { status: raw.into() };
            assert!(failing_tags(&req).is_empty());
            assert_eq!(req.review(), review);
        }
    }
}
