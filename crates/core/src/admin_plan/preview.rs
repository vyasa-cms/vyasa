//! What a plan changes, in words: one line for each item.

use std::collections::BTreeSet;

use chrono::{DateTime, LocalResult, TimeZone, Utc};
use vyasa_db::content_models::{CommentStatus, PostStatus};

use super::{clock, Item, Kind, Line, PostItem, Run, TermItem, TermRef};

/// How much of a comment its line shows, in characters.
const COMMENT_SHOWN: usize = 80;

impl Run<'_> {
    /// A line for each item the plan changed, in the order of the plan. The
    /// items in `idle` end as they began.
    pub(super) fn preview(&self, idle: &BTreeSet<Item>) -> Vec<Line> {
        self.touched
            .iter()
            .filter_map(|item| match item {
                Item::Post(id) => self.post_line(*id),
                Item::Term(term) => self.term_line(*term),
                Item::Comment(id) => self.comment_line(*id),
            })
            .map(|mut line| {
                if idle.contains(&line.item) {
                    line.note = Some("changes on the way and ends as it is now".to_owned());
                }
                line
            })
            .collect()
    }

    fn post_line(&self, id: i64) -> Option<Line> {
        let before = self.site.posts.get(&id)?;
        let after = self.posts.get(&id)?;
        let mut now = Vec::new();
        let mut will_be = Vec::new();
        let mut part = |old: String, new: String| {
            now.push(old);
            will_be.push(new);
        };
        if (before.status, before.scheduled_for) != (after.status, after.scheduled_for) {
            part(self.status(before), self.status(after));
        }
        if before.sticky != after.sticky {
            part(pinned(before).to_owned(), pinned(after).to_owned());
        }
        for kind in [Kind::Category, Kind::Tag] {
            let old = self.of_kind(before, kind);
            let new = self.of_kind(after, kind);
            if old != new {
                part(
                    self.list(kind, &old, Run::name_before),
                    self.list(kind, &new, Run::name_after),
                );
            }
        }
        if now.is_empty() {
            now.push(self.status(before));
            will_be.push(self.status(after));
        }
        Some(Line {
            item: Item::Post(id),
            title: before.title.clone(),
            now: now.join("; "),
            will_be: will_be.join("; "),
            note: None,
            cannot_be_undone: false,
        })
    }

    fn term_line(&self, term: TermRef) -> Option<Line> {
        let after = &self.terms.get(&term)?.item;
        let before = self.before(term);
        let kind = after.kind;
        let line = |now: String, will_be: String| Line {
            item: Item::Term(term),
            title: before.unwrap_or(after).name.clone(),
            now,
            will_be,
            note: None,
            cannot_be_undone: false,
        };
        let Some(merge) = self.merged.get(&term) else {
            return Some(match before {
                Some(before) => line(before.name.clone(), after.name.clone()),
                None => line(
                    "does not exist".to_owned(),
                    format!(
                        "new {} “{}” with the address “{}”",
                        kind.name(),
                        after.name,
                        after.slug
                    ),
                ),
            });
        };

        let into = self.name_after(merge.into);
        let up_to = if merge.exact { "" } else { "up to " };
        let entries = if merge.posts == 1 { "entry" } else { "entries" };
        let mut note = format!("{up_to}{} {entries} will move to “{into}”", merge.posts);
        if !merge.children.is_empty() {
            let children: Vec<String> = merge
                .children
                .iter()
                .map(|child| format!("“{}”", self.name_after(*child)))
                .collect();
            note.push_str(", and so will the ");
            note.push_str(kind.plural());
            note.push_str(" under it: ");
            note.push_str(&children.join(", "));
        }
        note.push_str(". This cannot be undone.");
        let now = match before {
            Some(_) => kind.name().to_owned(),
            None => "does not exist".to_owned(),
        };
        Some(Line {
            note: Some(note),
            cannot_be_undone: true,
            ..line(now, format!("merged into “{into}” and deleted"))
        })
    }

    fn comment_line(&self, id: i64) -> Option<Line> {
        let before = self.site.comments.get(&id)?;
        let after = self.comments.get(&id)?;
        let text = before.text.split_whitespace().collect::<Vec<_>>().join(" ");
        let mut shown: String = text.chars().take(COMMENT_SHOWN).collect();
        if shown.len() < text.len() {
            shown.push('…');
        }
        Some(Line {
            item: Item::Comment(id),
            title: format!("{}: {shown}", before.author),
            now: comment_status(before.status).to_owned(),
            will_be: comment_status(after.status).to_owned(),
            note: None,
            cannot_be_undone: false,
        })
    }

    // --------------------------------------------------------------- words

    fn status(&self, post: &PostItem) -> String {
        match post.status {
            PostStatus::Draft => "draft".to_owned(),
            PostStatus::Published => "published".to_owned(),
            PostStatus::Private => "private".to_owned(),
            PostStatus::Trash => "in the trash".to_owned(),
            PostStatus::Scheduled => post.scheduled_for.map_or_else(
                || "scheduled".to_owned(),
                |at| format!("scheduled for {}", self.time(at)),
            ),
        }
    }

    fn time(&self, at: DateTime<Utc>) -> String {
        let zone = self.site.zone;
        let local = at.with_timezone(&zone);
        let shown = clock(local.naive_local());
        // When the clocks go back, an hour comes twice.
        match zone.from_local_datetime(&local.naive_local()) {
            LocalResult::Ambiguous(..) => format!("{shown} ({zone}, {})", local.format("%:z")),
            _ => format!("{shown} ({zone})"),
        }
    }

    fn of_kind(&self, post: &PostItem, kind: Kind) -> BTreeSet<TermRef> {
        post.terms
            .iter()
            .copied()
            .filter(|term| self.terms.get(term).is_some_and(|t| t.item.kind == kind))
            .collect()
    }

    fn list(
        &self,
        kind: Kind,
        terms: &BTreeSet<TermRef>,
        name: impl Fn(&Self, TermRef) -> String,
    ) -> String {
        let mut names: Vec<String> = terms.iter().map(|term| name(self, *term)).collect();
        names.sort();
        let names = if names.is_empty() {
            "none".to_owned()
        } else {
            names.join(", ")
        };
        format!("{}: {names}", kind.plural())
    }

    fn before(&self, term: TermRef) -> Option<&TermItem> {
        match term {
            TermRef::Id(id) => self.site.terms.get(&id),
            TermRef::Step(_) => None,
        }
    }

    fn name_before(&self, term: TermRef) -> String {
        self.before(term)
            .map_or_else(String::new, |item| self.told_apart(term, item))
    }

    fn name_after(&self, term: TermRef) -> String {
        self.terms
            .get(&term)
            .map_or_else(String::new, |t| self.told_apart(term, &t.item))
    }

    /// The name of a term, with its address when another term of its kind has
    /// the same name before or after the plan.
    fn told_apart(&self, term: TermRef, item: &TermItem) -> String {
        let same = |other: &TermItem| other.kind == item.kind && other.name == item.name;
        let shared = self
            .terms
            .iter()
            .any(|(key, other)| *key != term && same(&other.item))
            || self
                .site
                .terms
                .iter()
                .any(|(id, other)| TermRef::Id(*id) != term && same(other));
        if shared {
            format!("{} ({})", item.name, item.slug)
        } else {
            item.name.clone()
        }
    }
}

fn pinned(post: &PostItem) -> &'static str {
    if post.sticky {
        "pinned"
    } else {
        "not pinned"
    }
}

fn comment_status(status: CommentStatus) -> &'static str {
    match status {
        CommentStatus::Pending => "waiting for approval",
        CommentStatus::Approved => "approved",
        CommentStatus::Spam => "spam",
        CommentStatus::Trash => "in the trash",
    }
}
