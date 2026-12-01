//! Corporate-actions calendar service (dividend, RUPS & right issue).
//!
//! Ports echobackend's `corporateActionService`: results are persisted in
//! Postgres (`corporate_actions` table). If the requested month already has
//! stored rows they are served directly (`cached: true`); otherwise the IDX
//! API (RapidAPI) is queried, the results are upserted, and the stored rows
//! are returned. External API errors are swallowed (fail-open) so a partial
//! result is always returned.
//!
//! Right issues are synced separately (see `sync_right_issues`): their endpoint
//! ignores the date range, so one call covers every month. Their rows never
//! mark a month as stored, or that month's dividends and RUPS would be skipped.

use crate::clients::corporate_action as idx;
use crate::config::MarketConfig;
use crate::entities::corporate_actions;
use crate::models::corporate_action::{CorporateActionCalendarResponse, CorporateActionResponse};
use chrono::{Datelike, NaiveDate, Utc};
use sea_orm::prelude::Decimal;
use sea_orm::sea_query::OnConflict;
use sea_orm::{
    ColumnTrait, DatabaseConnection, DbErr, EntityTrait, PaginatorTrait, QueryFilter, QueryOrder,
    Set,
};
use std::collections::HashMap;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

const DATE_FORMAT: &str = "%Y-%m-%d";
const RIGHT_ISSUE: &str = "right_issue";
const RIGHT_ISSUE_SYNC_INTERVAL: Duration = Duration::from_secs(12 * 60 * 60);
const RIGHT_ISSUE_RETRY_INTERVAL: Duration = Duration::from_secs(15 * 60);

/// When this process may next sync right issues. Held during a sync so that
/// concurrent requests share it.
static NEXT_RIGHT_ISSUE_SYNC: Mutex<Option<Instant>> = Mutex::const_new(None);

#[derive(Debug, Clone)]
struct CorporateAction {
    symbol: String,
    name: String,
    action_type: String,
    date: NaiveDate,
    cum_date: Option<NaiveDate>,
    rec_date: Option<NaiveDate>,
    pay_date: Option<NaiveDate>,
    amount: Option<f64>,
    currency: Option<String>,
    note: Option<String>,
    market: String,
}

/// Add `months` calendar months to `date`, clamping the day to the last valid
/// day of the target month (e.g. Jan 31 + 1 month -> Feb 28/29).
fn add_months(date: NaiveDate, months: i64) -> NaiveDate {
    let total = date.year() as i64 * 12 + (date.month() as i64 - 1) + months;
    let new_year = total.div_euclid(12) as i32;
    let new_month = total.rem_euclid(12) as u32 + 1;
    (1..=date.day())
        .rev()
        .find_map(|d| NaiveDate::from_ymd_opt(new_year, new_month, d))
        .expect("a valid day always exists within any month")
}

/// Returns the corporate-actions calendar for one month, mirroring
/// echobackend's `CorporateActionService.GetCalendar`.
pub async fn get_calendar(
    db: &DatabaseConnection,
    year: i32,
    month: i32,
) -> CorporateActionCalendarResponse {
    // echobackend: an invalid month falls back to the current one.
    let month = if (1..=12).contains(&month) {
        month as u32
    } else {
        Utc::now().month()
    };
    let from = NaiveDate::from_ymd_opt(year, month, 1).unwrap_or_else(|| {
        let now = Utc::now().date_naive();
        NaiveDate::from_ymd_opt(now.year(), now.month(), 1).expect("first day of month is valid")
    });
    let to = add_months(from, 1) - chrono::Duration::days(1);

    let api_key = &MarketConfig::get().rapidapi_idx_key;
    sync_right_issues(db, api_key).await;

    // Dividends/RUPS already stored for this month are served straight from Postgres
    // (`cached: true`), without calling IDX again.
    let cached = corporate_actions::Entity::find()
        .filter(corporate_actions::Column::EventDate.between(from, to))
        .filter(corporate_actions::Column::Type.ne(RIGHT_ISSUE))
        .count(db)
        .await
        .map(|count| count > 0)
        .unwrap_or(false);

    if !cached && !api_key.is_empty() {
        let actions = fetch_corporate_actions(api_key, from, to).await;
        if let Err(err) = upsert_actions(db, actions).await {
            tracing::warn!(?err, "failed to upsert corporate actions");
        }
    }

    let stored = corporate_actions::Entity::find()
        .filter(corporate_actions::Column::EventDate.between(from, to))
        .order_by_asc(corporate_actions::Column::EventDate)
        .all(db)
        .await
        .unwrap_or_default();

    let actions: Vec<CorporateActionResponse> = stored.into_iter().map(to_response).collect();
    CorporateActionCalendarResponse {
        from: from.format(DATE_FORMAT).to_string(),
        to: to.format(DATE_FORMAT).to_string(),
        total: actions.len(),
        cached,
        actions,
    }
}

/// Refreshes all right issues at most once per interval (sooner after a
/// failure). Fail-open: errors are logged and stored rows are still served.
async fn sync_right_issues(db: &DatabaseConnection, api_key: &str) {
    if api_key.is_empty() {
        return;
    }
    let mut next_sync = NEXT_RIGHT_ISSUE_SYNC.lock().await;
    if next_sync.is_some_and(|at| Instant::now() < at) {
        return;
    }

    let today = Utc::now().date_naive();
    let (from, to) = (add_months(today, -12), add_months(today, 12));
    let result = match idx::fetch_right_issues(api_key, from, to).await {
        Ok(items) => {
            let actions = items.into_iter().filter_map(map_right_issue).collect();
            upsert_actions(db, actions)
                .await
                .map_err(|err| err.to_string())
        }
        Err(err) => Err(err),
    };
    let interval = match result {
        Ok(()) => RIGHT_ISSUE_SYNC_INTERVAL,
        Err(err) => {
            tracing::warn!(%err, "right issue sync failed; will retry later");
            RIGHT_ISSUE_RETRY_INTERVAL
        }
    };
    *next_sync = Some(Instant::now() + interval);
}

/// Maps a right issue to its ex-date; `amount` is the exercise price.
fn map_right_issue(item: idx::RapidApiRightIssueItem) -> Option<CorporateAction> {
    let symbol = normalize_idx_symbol(&item.company_symbol);
    if symbol.is_empty() {
        return None;
    }
    let date = parse_date(&item.rightissue_exdate)?;

    let mut notes = Vec::new();
    if !item.rightissue_ratio.is_empty() {
        notes.push(format!("Rasio (lama : baru): {}", item.rightissue_ratio));
    }
    if !item.rightissue_trading_start.is_empty() && !item.rightissue_trading_end.is_empty() {
        notes.push(format!(
            "Perdagangan HMETD: {} s/d {}",
            item.rightissue_trading_start, item.rightissue_trading_end
        ));
    }

    Some(CorporateAction {
        name: symbol.clone(),
        symbol,
        action_type: RIGHT_ISSUE.to_string(),
        date,
        cum_date: parse_date(&item.rightissue_cumdate),
        rec_date: parse_date(&item.rightissue_recdate),
        pay_date: None,
        amount: item.rightissue_price.filter(|price| *price > 0.0),
        currency: Some("IDR".to_string()),
        note: (!notes.is_empty()).then(|| notes.join("; ")),
        market: "IDX".to_string(),
    })
}

/// Upserts actions on (symbol, type, event_date).
async fn upsert_actions(
    db: &DatabaseConnection,
    actions: Vec<CorporateAction>,
) -> Result<(), DbErr> {
    let models = dedupe_actions(actions)
        .into_iter()
        .map(|action| corporate_actions::ActiveModel {
            symbol: Set(action.symbol),
            name: Set(if action.name.is_empty() {
                None
            } else {
                Some(action.name)
            }),
            r#type: Set(action.action_type),
            event_date: Set(action.date),
            cum_date: Set(action.cum_date),
            rec_date: Set(action.rec_date),
            pay_date: Set(action.pay_date),
            amount: Set(action.amount.and_then(Decimal::from_f64_retain)),
            currency: Set(action.currency.filter(|value| !value.is_empty())),
            note: Set(action.note.filter(|value| !value.is_empty())),
            market: Set(action.market),
            ..Default::default()
        })
        .collect::<Vec<_>>();
    if models.is_empty() {
        return Ok(());
    }
    corporate_actions::Entity::insert_many(models)
        .on_conflict(
            OnConflict::columns([
                corporate_actions::Column::Symbol,
                corporate_actions::Column::Type,
                corporate_actions::Column::EventDate,
            ])
            .update_columns([
                corporate_actions::Column::Name,
                corporate_actions::Column::CumDate,
                corporate_actions::Column::RecDate,
                corporate_actions::Column::PayDate,
                corporate_actions::Column::Amount,
                corporate_actions::Column::Currency,
                corporate_actions::Column::Note,
                corporate_actions::Column::Market,
                corporate_actions::Column::UpdatedAt,
            ])
            .to_owned(),
        )
        .exec(db)
        .await?;
    Ok(())
}

fn to_response(row: corporate_actions::Model) -> CorporateActionResponse {
    CorporateActionResponse {
        symbol: row.symbol,
        name: row.name.filter(|value| !value.is_empty()),
        action_type: row.r#type,
        date: row.event_date.format(DATE_FORMAT).to_string(),
        cum_date: row
            .cum_date
            .map(|date| date.format(DATE_FORMAT).to_string()),
        rec_date: row
            .rec_date
            .map(|date| date.format(DATE_FORMAT).to_string()),
        pay_date: row
            .pay_date
            .map(|date| date.format(DATE_FORMAT).to_string()),
        amount: row
            .amount
            .and_then(|value| value.to_string().parse::<f64>().ok()),
        currency: row.currency.filter(|value| !value.is_empty()),
        note: row.note.filter(|value| !value.is_empty()),
        market: row.market,
    }
}

/// Collapses rows sharing (symbol, type, event_date) — the unique constraint
/// target — into one, mirroring echobackend's `dedupeCorporateActions`:
/// distinct notes are concatenated, and missing amount/pay_date are filled.
fn dedupe_actions(actions: Vec<CorporateAction>) -> Vec<CorporateAction> {
    let mut order: Vec<(String, String, NaiveDate)> = Vec::new();
    let mut merged: HashMap<(String, String, NaiveDate), CorporateAction> = HashMap::new();

    for mut action in actions {
        let key = (
            action.symbol.clone(),
            action.action_type.clone(),
            action.date,
        );
        let Some(existing) = merged.get_mut(&key) else {
            order.push(key.clone());
            merged.insert(key, action);
            continue;
        };
        let existing_note = existing.note.take().unwrap_or_default();
        let action_note = action.note.take().unwrap_or_default();
        if existing_note != action_note
            && !action_note.is_empty()
            && !existing_note.contains(&action_note)
        {
            existing.note = Some(if existing_note.is_empty() {
                action_note
            } else {
                format!("{existing_note}; {action_note}")
            });
        } else {
            existing.note = if existing_note.is_empty() {
                None
            } else {
                Some(existing_note)
            };
        }
        if existing.amount.is_none() {
            existing.amount = action.amount;
        }
        if existing.cum_date.is_none() {
            existing.cum_date = action.cum_date;
        }
        if existing.rec_date.is_none() {
            existing.rec_date = action.rec_date;
        }
        if existing.pay_date.is_none() {
            existing.pay_date = action.pay_date;
        }
    }

    order
        .into_iter()
        .filter_map(|key| merged.remove(&key))
        .collect()
}

/// Fetches dividend + RUPS calendars from the IDX API. Individual API errors
/// are swallowed (fail-open) so a partial result is always returned.
async fn fetch_corporate_actions(
    api_key: &str,
    from: NaiveDate,
    to: NaiveDate,
) -> Vec<CorporateAction> {
    if api_key.is_empty() {
        return Vec::new();
    }
    let mut actions = Vec::new();

    match idx::fetch_dividends(api_key, from, to).await {
        Ok(dividends) => {
            for d in dividends {
                if d.company_symbol.is_empty() {
                    continue;
                }
                let sym = normalize_idx_symbol(&d.company_symbol);
                let Some(ex_date) = parse_date(&d.dividend_exdate) else {
                    continue;
                };
                actions.push(CorporateAction {
                    symbol: sym.clone(),
                    name: sym,
                    action_type: "dividend".to_string(),
                    date: ex_date,
                    cum_date: parse_date(&d.dividend_cumdate),
                    rec_date: parse_date(&d.dividend_recdate),
                    pay_date: parse_date(&d.dividend_paydate),
                    amount: d
                        .dividend_value
                        .parse::<f64>()
                        .ok()
                        .filter(|value| *value > 0.0),
                    currency: Some(normalize_currency(&d.dividend_currency)),
                    note: None,
                    market: "IDX".to_string(),
                });
            }
        }
        Err(err) => tracing::warn!(?err, "rapidapi idx dividend fetch failed; skipping"),
    }

    match idx::fetch_rups(api_key, from, to).await {
        Ok(rups_list) => {
            for r in rups_list {
                if r.company_symbol.is_empty() {
                    continue;
                }
                let sym = normalize_idx_symbol(&r.company_symbol);
                let Some(meeting_date) = parse_date(&r.rups_date) else {
                    continue;
                };
                let name = if r.company_name.is_empty() {
                    sym.clone()
                } else {
                    r.company_name
                };
                let note = if !r.rups_venue.is_empty() {
                    if !r.rups_time.is_empty() {
                        Some(format!("Waktu: {}, Tempat: {}", r.rups_time, r.rups_venue))
                    } else {
                        Some(format!("Tempat: {}", r.rups_venue))
                    }
                } else {
                    None
                };
                actions.push(CorporateAction {
                    symbol: sym,
                    name,
                    action_type: "rups".to_string(),
                    date: meeting_date,
                    cum_date: None,
                    rec_date: None,
                    pay_date: None,
                    amount: None,
                    currency: None,
                    note,
                    market: "IDX".to_string(),
                });
            }
        }
        Err(err) => tracing::warn!(?err, "rapidapi idx rups fetch failed; skipping"),
    }

    actions
}

fn parse_date(s: &str) -> Option<NaiveDate> {
    if s.is_empty() {
        return None;
    }
    NaiveDate::parse_from_str(s, DATE_FORMAT).ok()
}

/// Uppercase, trim, and strip the Yahoo Finance `.JK` suffix from an IDX ticker.
fn normalize_idx_symbol(s: &str) -> String {
    let s = s.trim().to_uppercase();
    s.strip_suffix(".JK").unwrap_or(&s).to_string()
}

/// Normalise a currency code: uppercase, strip the `CURRENCY_` prefix, default
/// to `IDR` when empty.
fn normalize_currency(c: &str) -> String {
    let c = c.trim().to_uppercase();
    let c = c.strip_prefix("CURRENCY_").unwrap_or(&c);
    if c.is_empty() {
        "IDR".to_string()
    } else {
        c.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_date_treats_empty_and_invalid_as_missing() {
        assert_eq!(
            parse_date("2025-07-14"),
            NaiveDate::from_ymd_opt(2025, 7, 14)
        );
        assert_eq!(parse_date(""), None);
        assert_eq!(parse_date("14/07/2025"), None);
    }

    #[test]
    fn right_issue_maps_to_ex_date_with_price_and_note() {
        let item = |exdate: &str| {
            serde_json::from_value::<idx::RapidApiRightIssueItem>(serde_json::json!({
                "company_symbol": "BMAS",
                "rightissue_cumdate": "2026-11-23",
                "rightissue_exdate": exdate,
                "rightissue_recdate": "2026-11-25",
                "rightissue_trading_start": "2026-11-27",
                "rightissue_trading_end": "2026-12-03",
                "rightissue_ratio": "655 : 104",
                "rightissue_price": 350
            }))
            .unwrap()
        };

        let action = map_right_issue(item("2026-11-24")).unwrap();
        assert_eq!(action.action_type, "right_issue");
        assert_eq!(Some(action.date), NaiveDate::from_ymd_opt(2026, 11, 24));
        assert_eq!(action.cum_date, NaiveDate::from_ymd_opt(2026, 11, 23));
        assert_eq!(action.amount, Some(350.0));
        assert_eq!(
            action.note.as_deref(),
            Some("Rasio (lama : baru): 655 : 104; Perdagangan HMETD: 2026-11-27 s/d 2026-12-03")
        );
        assert!(map_right_issue(item("")).is_none());
    }
}
