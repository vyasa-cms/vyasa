//! "Sync now" and the sync status line shown on the plugin's settings page.

use serde_json::{json, Value};

use crate::sync::{Report, NEAR_LIMIT_PERCENT};

/// Where the last status is kept.
pub const STATUS_KEY: &str = "sync/status";

/// Remembers that a `sync_now` request was already acted on, so a setting
/// that stays ticked does not restart the import on every deploy.
pub const NOW_SEEN_KEY: &str = "cfg/sync-now-seen";

/// Refused pages named in the status line; the rest are counted.
const SHOWN_PROBLEMS: usize = 5;

/// What the last sync run did.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Status {
    /// When the run happened (ms since the epoch); 0 for never.
    pub at_ms: u64,
    /// Pages imported by the last finished run.
    pub pages: u64,
    /// The last run applied everything.
    pub complete: bool,
    /// The last run's error; empty when it had none.
    pub error: String,
    /// Pages the host refused, as "path: what happened (why)".
    pub problems: Vec<String>,
    /// More pages were refused than `problems` holds.
    pub more_problems: bool,
    /// Documents the last run that listed the repository found; 0 for never.
    pub documents: u64,
    /// The "Maximum docs pages" limit that run had; 0 for never.
    pub max_pages: u64,
}

impl Status {
    /// Reads the stored form; anything unreadable is "never synced".
    #[must_use]
    pub fn parse(text: Option<&str>) -> Self {
        let v: Value = text
            .and_then(|t| serde_json::from_str(t).ok())
            .unwrap_or(Value::Null);
        Self {
            at_ms: v["at_ms"].as_u64().unwrap_or(0),
            pages: v["pages"].as_u64().unwrap_or(0),
            complete: v["complete"].as_bool().unwrap_or(false),
            error: v["error"].as_str().unwrap_or("").to_owned(),
            problems: v["problems"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default(),
            more_problems: v["more_problems"].as_bool().unwrap_or(false),
            documents: v["documents"].as_u64().unwrap_or(0),
            max_pages: v["max_pages"].as_u64().unwrap_or(0),
        }
    }

    /// The last listing reached [`NEAR_LIMIT_PERCENT`] of the limit.
    #[must_use]
    pub fn near_limit(&self) -> bool {
        self.max_pages > 0
            && self.documents.saturating_mul(100)
                >= self.max_pages.saturating_mul(NEAR_LIMIT_PERCENT as u64)
    }

    /// The stored form.
    #[must_use]
    pub fn to_json(&self) -> String {
        json!({"at_ms": self.at_ms, "pages": self.pages, "complete": self.complete, "error": self.error, "problems": self.problems, "more_problems": self.more_problems, "documents": self.documents, "max_pages": self.max_pages})
            .to_string()
    }

    /// The status after a run. A paused run keeps the page count of the last
    /// finished one; a failed run keeps everything and records the error.
    #[must_use]
    pub fn after(prev: &Self, now_ms: u64, outcome: Result<&Report, &str>) -> Self {
        match outcome {
            Ok(r) => Self {
                at_ms: now_ms,
                pages: if r.finished {
                    u64::from(r.created) + u64::from(r.updated) + u64::from(r.unchanged)
                } else {
                    prev.pages
                },
                complete: r.finished,
                error: String::new(),
                // A run that looked at no page (up to date, or stopped
                // before phase B) keeps the last list.
                problems: r.problems.clone().unwrap_or_else(|| prev.problems.clone()),
                more_problems: if r.problems.is_some() {
                    r.more_problems
                } else {
                    prev.more_problems
                },
                // A run that listed nothing keeps the last count, but the
                // limit is the one in force now.
                documents: r.documents.map_or(prev.documents, u64::from),
                max_pages: if r.max_pages > 0 {
                    u64::from(r.max_pages)
                } else {
                    prev.max_pages
                },
            },
            Err(e) => Self {
                at_ms: now_ms,
                pages: prev.pages,
                complete: false,
                error: e.chars().take(300).collect(),
                problems: prev.problems.clone(),
                more_problems: prev.more_problems,
                documents: prev.documents,
                max_pages: prev.max_pages,
            },
        }
    }

    /// The line the operator reads.
    #[must_use]
    pub fn line(&self, now_ms: u64) -> String {
        let when = if self.at_ms == 0 {
            "never".to_owned()
        } else {
            let secs = now_ms.saturating_sub(self.at_ms) / 1000;
            match secs {
                0..=59 => format!("{secs} s ago"),
                60..=3599 => format!("{} min ago", secs / 60),
                3600..=86399 => format!("{} h ago", secs / 3600),
                _ => format!("{} days ago", secs / 86400),
            }
        };
        let error = if self.error.is_empty() {
            "none".to_owned()
        } else {
            self.error.clone()
        };
        let mut line = format!(
            "Last sync: {when}. Pages imported: {}. Sync complete: {}. Last error: {error}.",
            self.pages,
            if self.complete { "yes" } else { "no" },
        );
        if self.near_limit() {
            line.push_str(&format!(
                " Warning: the repository holds {} documents, {}% of the {} allowed; raise \"Maximum docs pages\" before a sync stops at the limit.",
                self.documents,
                self.documents.saturating_mul(100) / self.max_pages,
                self.max_pages,
            ));
        }
        if !self.problems.is_empty() {
            let shown = self.problems.iter().take(SHOWN_PROBLEMS);
            let more = self.problems.len().saturating_sub(SHOWN_PROBLEMS);
            line.push_str(&format!(
                " Pages the site refused: {}{}: {}{}.",
                self.problems.len(),
                if self.more_problems { " or more" } else { "" },
                shown.cloned().collect::<Vec<_>>().join("; "),
                if more > 0 {
                    format!("; and {more} more")
                } else {
                    String::new()
                },
            ));
        }
        line
    }

    /// The public, secret-free view served at `GET status`.
    #[must_use]
    pub fn public_json(&self) -> String {
        json!({"last_sync_ms": self.at_ms, "pages": self.pages, "complete": self.complete, "ok": self.error.is_empty(), "refused_pages": self.problems.len(), "documents": self.documents, "max_pages": self.max_pages, "near_limit": self.near_limit()})
            .to_string()
    }
}

/// What `init` does about the `sync_now` setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NowAction {
    /// Nothing to do.
    Nothing,
    /// Start a full import and remember that this request was served.
    Trigger,
    /// The box was unticked: forget the served request.
    Rearm,
}

/// Decides from the setting and the remembered mark.
#[must_use]
pub fn now_action(requested: bool, seen: Option<&str>) -> NowAction {
    match (requested, seen == Some("1")) {
        (true, false) => NowAction::Trigger,
        (false, true) => NowAction::Rearm,
        _ => NowAction::Nothing,
    }
}

/// Whether the saved settings ask for a sync now.
#[must_use]
pub fn requested(config_json: &str) -> bool {
    let v: Value = serde_json::from_str(config_json).unwrap_or(Value::Null);
    match &v["sync_now"] {
        Value::Bool(b) => *b,
        Value::String(s) => matches!(s.as_str(), "true" | "1" | "on"),
        _ => false,
    }
}

/// The settings field, with the status in its help text.
#[must_use]
pub fn field(status_line: &str) -> Value {
    json!({
        "key": "sync_now", "label": "Sync now", "type": "boolean", "default": false,
        "help": format!("Tick and save to import everything again within a minute; untick it afterwards. {status_line} The numbers refresh when this page is saved; GET /api/v1/plugin/vyasa-docs/status shows them live."),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(finished: bool) -> Report {
        Report {
            created: 2,
            updated: 3,
            unchanged: 5,
            finished,
            ..Report::default()
        }
    }

    #[test]
    fn a_finished_run_counts_pages_and_clears_the_error() {
        let prev = Status {
            error: "boom".into(),
            pages: 1,
            ..Status::default()
        };
        let s = Status::after(&prev, 9, Ok(&report(true)));
        assert_eq!(
            (s.pages, s.complete, s.error.as_str(), s.at_ms),
            (10, true, "", 9)
        );
    }

    #[test]
    fn a_paused_run_keeps_the_last_count_and_is_not_complete() {
        let prev = Status {
            pages: 7,
            complete: true,
            ..Status::default()
        };
        let s = Status::after(&prev, 9, Ok(&report(false)));
        assert_eq!((s.pages, s.complete), (7, false));
    }

    #[test]
    fn a_failed_run_records_the_error_and_keeps_the_count() {
        let prev = Status {
            pages: 7,
            complete: true,
            ..Status::default()
        };
        let s = Status::after(&prev, 9, Err("GitHub said 403"));
        assert_eq!(
            (s.pages, s.complete, s.error.as_str()),
            (7, false, "GitHub said 403")
        );
        assert!(s.line(9).contains("Last error: GitHub said 403"));
    }

    #[test]
    fn the_status_round_trips_and_unreadable_text_is_never() {
        let s = Status {
            at_ms: 5,
            pages: 4,
            complete: true,
            error: "x".into(),
            problems: vec!["a.md: imported as plain text (why)".into()],
            more_problems: true,
            documents: 3,
            max_pages: 100,
        };
        assert_eq!(Status::parse(Some(&s.to_json())), s);
        assert_eq!(Status::parse(Some("not json")), Status::default());
        assert!(Status::parse(None).line(1).starts_with("Last sync: never."));
    }

    #[test]
    fn the_status_warns_at_eighty_percent_of_the_limit() {
        let listed = |documents: Option<u32>, max_pages: u32| Report {
            documents,
            max_pages,
            ..report(true)
        };
        let s = Status::after(&Status::default(), 9, Ok(&listed(Some(3_999), 5_000)));
        assert!(!s.near_limit());
        assert!(!s.line(9).contains("Maximum docs pages"));
        assert!(s.public_json().contains("\"near_limit\":false"));
        let s = Status::after(&s, 10, Ok(&listed(Some(4_000), 5_000)));
        assert!(s.near_limit());
        let line = s.line(10);
        assert!(
            line.contains("4000 documents, 80% of the 5000 allowed")
                && line.contains("raise \"Maximum docs pages\""),
            "{line}"
        );
        let public = s.public_json();
        assert!(
            public.contains("\"documents\":4000")
                && public.contains("\"max_pages\":5000")
                && public.contains("\"near_limit\":true"),
            "{public}"
        );
        // An up-to-date run lists nothing: the count stays, the limit is the new one.
        let s = Status::after(&s, 11, Ok(&listed(None, 10_000)));
        assert_eq!(
            (s.documents, s.max_pages, s.near_limit()),
            (4_000, 10_000, false)
        );
        // A failed run keeps both.
        let f = Status::after(&s, 12, Err("boom"));
        assert_eq!((f.documents, f.max_pages), (4_000, 10_000));
        // Never synced: no limit known, no warning.
        assert!(!Status::default().near_limit());
    }

    #[test]
    fn the_line_names_all_four_facts() {
        let s = Status {
            at_ms: 1_000,
            pages: 629,
            complete: false,
            error: String::new(),
            problems: Vec::new(),
            more_problems: false,
            documents: 629,
            max_pages: 5_000,
        };
        assert_eq!(
            s.line(1_000 + 120_000),
            "Last sync: 2 min ago. Pages imported: 629. Sync complete: no. Last error: none."
        );
    }

    #[test]
    fn refused_pages_are_named_in_the_line_and_counted_publicly() {
        let problems: Vec<String> = (0..7)
            .map(|i| format!("p{i}.md: not imported (x)"))
            .collect();
        let r = Report {
            problems: Some(problems.clone()),
            ..report(true)
        };
        let s = Status::after(&Status::default(), 9, Ok(&r));
        assert_eq!(s.problems, problems);
        let line = s.line(9);
        assert!(
            line.ends_with(
                " Pages the site refused: 7: p0.md: not imported (x); p1.md: not imported (x); \
                 p2.md: not imported (x); p3.md: not imported (x); p4.md: not imported (x); and 2 more."
            ),
            "{line}"
        );
        assert!(s.public_json().contains("\"refused_pages\":7"));
        assert!(!s.public_json().contains("p0.md"));
        // A failed run keeps the list of the last one.
        let failed = Status::after(&s, 10, Err("boom"));
        assert_eq!(failed.problems, problems);
        // So does a run that stopped before it looked at the pages.
        let paused = Status::after(&s, 11, Ok(&report(false)));
        assert_eq!(paused.problems, problems);
        // A full list says so.
        let full = Report {
            problems: Some(problems.clone()),
            more_problems: true,
            ..report(true)
        };
        let s = Status::after(&Status::default(), 12, Ok(&full));
        assert!(
            s.line(12).contains(" Pages the site refused: 7 or more: "),
            "{}",
            s.line(12)
        );
        assert!(Status::after(&s, 13, Ok(&report(false))).more_problems);
    }

    #[test]
    fn the_public_view_has_no_error_text() {
        let s = Status {
            error: "secret path".into(),
            ..Status::default()
        };
        assert!(!s.public_json().contains("secret"));
        assert!(s.public_json().contains("\"ok\":false"));
    }

    #[test]
    fn a_ticked_box_triggers_once_and_rearms_when_unticked() {
        assert_eq!(now_action(true, None), NowAction::Trigger);
        assert_eq!(now_action(true, Some("1")), NowAction::Nothing);
        assert_eq!(now_action(false, Some("1")), NowAction::Rearm);
        assert_eq!(now_action(false, None), NowAction::Nothing);
    }

    #[test]
    fn the_setting_reads_as_a_bool_or_a_string() {
        assert!(requested(r#"{"sync_now":true}"#));
        assert!(requested(r#"{"sync_now":"on"}"#));
        assert!(!requested(r#"{"sync_now":false}"#));
        assert!(!requested("{}"));
    }

    #[test]
    fn the_field_is_a_boolean_carrying_the_status() {
        let f = field("Last sync: never.");
        assert_eq!(f["type"], "boolean");
        assert!(f["help"]
            .as_str()
            .is_some_and(|h| h.contains("Last sync: never.")));
    }
}
