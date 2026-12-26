//! The site as the administration assistant sees it: what the person who asks
//! may see, and nothing else.

use chrono::{DateTime, Duration, NaiveDate, NaiveTime, Utc};
use chrono_tz::Tz;
use vyasa_ai::admin::{
    AdminHost, CommentQuery, Found, FoundComment, FoundPost, FoundTerm, PostQuery, TermQuery,
    Verdict, MAX_ROWS,
};
use vyasa_common::AppError;
use vyasa_core::admin_plan::{instant, Action, Checked, Kind, RefusalKind};
use vyasa_core::user::Capability;
use vyasa_db::repo::admin_find::{AdminFindRepo, CommentFilter, EntryFilter, Eye};

use crate::error::ApiError;
use crate::middleware::Principal;
use crate::state::AppState;

/// Told instead of comments to a person who may not moderate them.
const NO_COMMENTS: &str = "This person may not moderate comments, so none are shown.";
/// Shown for the title of an entry the person may not open.
const HIDDEN_ENTRY: &str = "(an entry this person may not open)";

/// Answers the assistant for one person.
pub(super) struct Host<'a> {
    state: &'a AppState,
    principal: &'a Principal,
    zone: Tz,
    repo: AdminFindRepo,
}

impl<'a> Host<'a> {
    pub(super) fn new(state: &'a AppState, principal: &'a Principal, zone: Tz) -> Self {
        Self {
            state,
            principal,
            zone,
            repo: AdminFindRepo::new(state.pool.clone()),
        }
    }

    /// The entries the person sees: the rule of `policy::sees_post`.
    fn eye(&self) -> Eye {
        let holds = |cap| self.principal.ensure(cap).is_ok();
        Eye {
            all: holds(Capability::EditOthers),
            own: holds(Capability::EditPosts).then(|| self.principal.user().id),
        }
    }

    fn shown(&self, at: DateTime<Utc>) -> String {
        at.with_timezone(&self.zone)
            .format("%Y-%m-%d %H:%M")
            .to_string()
    }
}

/// The first moment of `day` in `zone`. Where the clocks skip midnight, or
/// the whole day, it is the next time there is.
fn day_start(zone: Tz, day: NaiveDate) -> Option<DateTime<Utc>> {
    let midnight = day.and_time(NaiveTime::MIN);
    (0..=100).find_map(|quarters| {
        let at = midnight.checked_add_signed(Duration::minutes(15 * quarters))?;
        instant(zone, at)
    })
}

/// The first moment of `from` and the first after `to`. Days the database
/// cannot hold are moved to the nearest one it can.
fn bounds(
    zone: Tz,
    from: Option<NaiveDate>,
    to: Option<NaiveDate>,
) -> (Option<DateTime<Utc>>, Option<DateTime<Utc>>) {
    let first = NaiveDate::from_ymd_opt(1, 1, 2).unwrap_or(NaiveDate::MIN);
    let last = NaiveDate::from_ymd_opt(9999, 12, 30).unwrap_or(NaiveDate::MAX);
    let held = |day: NaiveDate| day.clamp(first, last);
    (
        from.and_then(|day| day_start(zone, held(day))),
        to.and_then(|day| day_start(zone, held(day).succ_opt()?)),
    )
}

fn words(text: Option<&str>) -> Vec<String> {
    text.unwrap_or_default()
        .split_whitespace()
        .map(str::to_owned)
        .collect()
}

/// `text` without the space around it, if anything is left.
fn trimmed(text: Option<&str>) -> Option<String> {
    let text = text?.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

const fn taxonomy(kind: Kind) -> &'static str {
    match kind {
        Kind::Category => "category",
        Kind::Tag => "tag",
    }
}

fn limit() -> u32 {
    u32::try_from(MAX_ROWS).unwrap_or(u32::MAX)
}

impl AdminHost for Host<'_> {
    async fn find_posts(&self, query: &PostQuery) -> Result<Found<FoundPost>, AppError> {
        let (from, until) = bounds(self.zone, query.from, query.to);
        let filter = EntryFilter {
            words: words(query.text.as_deref()),
            status: query.status.map(vyasa_ai::admin::PostState::as_str),
            kind: trimmed(query.kind.as_deref()),
            term: query.term,
            without: query.without.map(taxonomy),
            author: trimmed(query.author.as_deref()),
            from,
            until,
            pinned: query.pinned,
        };
        let hits = self
            .repo
            .entries(self.eye(), &filter, query.skip, limit())
            .await?;
        let rows = hits.rows.into_iter().map(|row| FoundPost {
            id: row.id,
            title: row.title,
            kind: row.kind,
            status: row.status,
            author: row.author,
            date: self.shown(row.date),
            pinned: row.pinned,
        });
        Ok(Found {
            total: hits.total,
            rows: rows.collect(),
            note: None,
        })
    }

    async fn find_terms(&self, query: &TermQuery) -> Result<Found<FoundTerm>, AppError> {
        // One word: "New York" is not every term with "new" and "york" in it.
        let name: Vec<String> = trimmed(query.text.as_deref()).into_iter().collect();
        let hits = self
            .repo
            .terms(
                self.eye(),
                &name,
                query.kind.map(taxonomy),
                query.skip,
                limit(),
            )
            .await?;
        let rows = hits.rows.into_iter().map(|row| FoundTerm {
            id: row.id,
            name: row.name,
            kind: if row.taxonomy == taxonomy(Kind::Tag) {
                Kind::Tag
            } else {
                Kind::Category
            },
            posts: row.posts,
        });
        Ok(Found {
            total: hits.total,
            rows: rows.collect(),
            note: None,
        })
    }

    async fn find_comments(&self, query: &CommentQuery) -> Result<Found<FoundComment>, AppError> {
        if self.principal.ensure(Capability::ModerateComments).is_err() {
            return Ok(Found {
                total: 0,
                rows: Vec::new(),
                note: Some(NO_COMMENTS),
            });
        }
        let (from, until) = bounds(self.zone, query.from, query.to);
        let filter = CommentFilter {
            words: words(query.text.as_deref()),
            status: query.status.map(vyasa_ai::admin::CommentState::as_str),
            author: trimmed(query.author.as_deref()),
            post: query.post,
            from,
            until,
        };
        let hits = self
            .repo
            .comments(self.eye(), &filter, query.skip, limit())
            .await?;
        let rows = hits.rows.into_iter().map(|row| FoundComment {
            id: row.id,
            author: row.author,
            text: row.text,
            status: row.status,
            date: self.shown(row.date),
            post: row.post.unwrap_or_else(|| HIDDEN_ENTRY.to_owned()),
        });
        Ok(Found {
            total: hits.total,
            rows: rows.collect(),
            note: None,
        })
    }

    async fn check(&self, steps: &[Action]) -> Result<Verdict, AppError> {
        let checked = super::check(self.state, self.principal, steps)
            .await
            .map_err(|ApiError(err)| err)?;
        Ok(match checked {
            Ok(Checked::Plan(_)) => Verdict::Ready,
            Ok(Checked::Nothing) => Verdict::Nothing,
            Err(refusal) => Verdict::Refused {
                right: refusal.kind == RefusalKind::Right,
                reason: refusal.to_string(),
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn day(text: &str) -> NaiveDate {
        text.parse().expect("a date")
    }

    fn at(text: &str) -> DateTime<Utc> {
        text.parse().expect("a time")
    }

    #[test]
    fn a_day_is_a_day_of_the_site() {
        let zone = chrono_tz::Europe::Berlin;
        let (from, until) = bounds(zone, Some(day("2026-03-29")), Some(day("2026-03-29")));
        assert_eq!(from, Some(at("2026-03-28T23:00:00Z")));
        // The clocks go forward that day, so it has 23 hours.
        assert_eq!(until, Some(at("2026-03-29T22:00:00Z")));
    }

    #[test]
    fn a_midnight_the_clocks_skip_moves_on() {
        // Beirut skips 00:00 to 01:00; Apia skipped the whole of that day.
        assert_eq!(
            day_start(chrono_tz::Asia::Beirut, day("2022-03-27")),
            Some(at("2022-03-26T22:00:00Z"))
        );
        assert_eq!(
            day_start(chrono_tz::Pacific::Apia, day("2011-12-30")),
            day_start(chrono_tz::Pacific::Apia, day("2011-12-31"))
        );
    }

    #[test]
    fn a_day_out_of_reach_is_moved_into_it() {
        let (from, until) = bounds(Tz::UTC, Some(NaiveDate::MIN), Some(NaiveDate::MAX));
        assert_eq!(from, Some(at("0001-01-02T00:00:00Z")));
        assert_eq!(until, Some(at("9999-12-31T00:00:00Z")));
    }

    #[test]
    fn spaces_are_not_a_filter() {
        assert_eq!(trimmed(Some("  ")), None);
        assert_eq!(trimmed(Some(" Ann ")).as_deref(), Some("Ann"));
        assert_eq!(words(Some(" two  words ")), ["two", "words"]);
        assert!(words(None).is_empty());
    }
}
