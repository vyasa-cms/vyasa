//! A plan of changes to a site, checked before anything is written.
//!
//! A plan is a list of [`Action`]s. [`check`] takes them in order against a
//! copy of the entries, terms and comments they name ([`Site`]), and answers
//! with one of three things: the plan and what each item will be afterwards,
//! that there is nothing to change, or why the plan is refused. One item that
//! may not be changed refuses the whole plan.
//!
//! Nothing here reads or writes the database: whoever calls [`check`] loads
//! the [`Site`] first.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use chrono::{DateTime, LocalResult, NaiveDateTime, TimeZone, Timelike, Utc};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use vyasa_db::content_models::{CommentStatus, PostStatus, PostType};

use crate::post::status::ensure_transition;

mod preview;

#[cfg(test)]
mod tests;

/// The most steps a plan may have.
pub const STEPS_MAX: usize = 20;

/// The most entries, comments, categories and tags a plan may name together.
pub const ITEMS_MAX: usize = 200;

// ------------------------------------------------------------------- the plan

/// A category or a tag: one the site has, or one an earlier step makes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TermRef {
    /// The id of a term the site has.
    Id(i64),
    /// The number of the step that makes the term. Steps count from 1.
    Step(usize),
}

/// The two kinds of term a plan may change.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// A category.
    Category,
    /// A tag.
    Tag,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Self::Category => "category",
            Self::Tag => "tag",
        }
    }

    fn plural(self) -> &'static str {
        match self {
            Self::Category => "categories",
            Self::Tag => "tags",
        }
    }
}

/// One step of a plan. A step names items by id, never by search words.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    /// Makes drafts and private entries public.
    Publish {
        /// Posts and pages.
        posts: Vec<i64>,
    },
    /// Sets the time at which entries become public.
    Schedule {
        /// Posts and pages.
        posts: Vec<i64>,
        /// Date and time in the site's time zone.
        at: NaiveDateTime,
    },
    /// Takes entries back to draft.
    Draft {
        /// Posts and pages.
        posts: Vec<i64>,
    },
    /// Moves entries to the trash.
    Trash {
        /// Posts and pages.
        posts: Vec<i64>,
    },
    /// Takes entries out of the trash, as drafts.
    Restore {
        /// Posts and pages.
        posts: Vec<i64>,
    },
    /// Keeps posts at the top of the list.
    Pin {
        /// Posts.
        posts: Vec<i64>,
    },
    /// Lets posts take their place in the list again.
    Unpin {
        /// Posts.
        posts: Vec<i64>,
    },
    /// Files posts under more categories and tags.
    AddTerms {
        /// Posts.
        posts: Vec<i64>,
        /// Categories and tags.
        terms: Vec<TermRef>,
    },
    /// Takes posts out of categories and tags.
    RemoveTerms {
        /// Posts.
        posts: Vec<i64>,
        /// Categories and tags.
        terms: Vec<TermRef>,
    },
    /// Makes a category or a tag.
    CreateTerm {
        /// Its name.
        name: String,
        /// Category or tag.
        kind: Kind,
    },
    /// Gives a term another name. Its address stays.
    RenameTerm {
        /// The term.
        term: TermRef,
        /// The new name.
        name: String,
    },
    /// Moves the posts and child terms of a term to another one, and deletes
    /// it. The only step that cannot be undone.
    MergeTerms {
        /// The term that goes.
        term: TermRef,
        /// The term that stays.
        into: TermRef,
    },
    /// Approves comments.
    Approve {
        /// Comments.
        comments: Vec<i64>,
    },
    /// Marks comments as spam.
    Spam {
        /// Comments.
        comments: Vec<i64>,
    },
    /// Moves comments to the trash.
    TrashComment {
        /// Comments.
        comments: Vec<i64>,
    },
}

// ------------------------------------------------------------------- the site

/// What the person behind the plan may do, apart from the entries they may
/// not edit ([`Site::forbidden_posts`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rights {
    /// Publish and schedule entries.
    pub publish: bool,
    /// Make, rename and merge categories and tags.
    pub manage_terms: bool,
    /// Moderate comments.
    pub moderate: bool,
}

/// An entry as it is now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PostItem {
    /// Its type.
    pub post_type: PostType,
    /// Its title.
    pub title: String,
    /// The last part of its address.
    pub slug: String,
    /// Its status.
    pub status: PostStatus,
    /// Whether it is pinned.
    pub sticky: bool,
    /// When it becomes public, if it is scheduled.
    pub scheduled_for: Option<DateTime<Utc>>,
    /// Its categories and tags. Other terms are left out.
    pub terms: BTreeSet<TermRef>,
    /// Why it cannot be edited here, when a plugin manages it.
    pub managed: Option<String>,
    /// What is missing before it can be published. Only needed for entries
    /// that a plan publishes or schedules.
    pub missing_fields: Option<String>,
    /// Whether an entry that is not in [`Site::posts`] uses its address. Only
    /// needed for entries in the trash.
    pub slug_taken: bool,
}

/// A category or tag as it is now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TermItem {
    /// Its name.
    pub name: String,
    /// The last part of its address.
    pub slug: String,
    /// Category or tag.
    pub kind: Kind,
    /// The term it belongs under.
    pub parent: Option<TermRef>,
    /// How many entries have it.
    pub posts: i64,
}

/// A comment as it is now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommentItem {
    /// The name its author gave.
    pub author: String,
    /// Its text.
    pub text: String,
    /// Its status.
    pub status: CommentStatus,
}

/// Everything a plan is checked against.
#[derive(Clone, Debug)]
pub struct Site {
    /// The entries the plan names that exist and may be edited.
    pub posts: BTreeMap<i64, PostItem>,
    /// The entries the plan names that may not be edited.
    pub forbidden_posts: BTreeSet<i64>,
    /// All categories and tags of the site.
    pub terms: BTreeMap<i64, TermItem>,
    /// The comments the plan names that exist.
    pub comments: BTreeMap<i64, CommentItem>,
    /// What the person may do.
    pub rights: Rights,
    /// The time of the check.
    pub now: DateTime<Utc>,
    /// The site's time zone.
    pub zone: Tz,
}

// ----------------------------------------------------------------- the answer

/// Why a plan is refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal {
    /// The number of the step, from 1. `None` when it is the plan as a whole.
    pub step: Option<usize>,
    /// What sort of reason it is.
    pub kind: RefusalKind,
    /// The reason in words.
    pub reason: String,
}

/// The sorts of reason to refuse a plan.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefusalKind {
    /// Too many steps or items.
    TooLong,
    /// The person may not do this.
    Right,
    /// An item does not exist.
    Missing,
    /// The action is not for this type of entry.
    Type,
    /// A plugin manages the entry.
    Managed,
    /// The status of the entry does not allow it.
    State,
    /// A required field is empty.
    Fields,
    /// The time cannot be used.
    Time,
    /// The name, address or place of a term does not allow it.
    Terms,
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.step {
            Some(step) => write!(f, "step {step}: {}", self.reason),
            None => f.write_str(&self.reason),
        }
    }
}

impl std::error::Error for Refusal {}

fn refused(step: usize, kind: RefusalKind, reason: impl Into<String>) -> Refusal {
    Refusal {
        step: Some(step),
        kind,
        reason: reason.into(),
    }
}

/// The answer to a plan that is not refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Checked {
    /// The site already is what the plan asks for.
    Nothing,
    /// The plan can run.
    Plan(Plan),
}

/// A plan that can run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    /// The steps that change something, with only the items they change.
    pub steps: Vec<Step>,
    /// One line for each item that will be different.
    pub preview: Vec<Line>,
    /// The time zone the site had at the check, in which its times are meant.
    pub zone: Tz,
}

/// A step of a checked plan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Step {
    /// Its number in the plan as it was asked for, which [`TermRef::Step`]
    /// refers to. Steps that were left out leave a gap.
    pub number: usize,
    /// What it does.
    pub action: Action,
}

/// Something a plan changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Item {
    /// An entry.
    Post(i64),
    /// A category or tag.
    Term(TermRef),
    /// A comment.
    Comment(i64),
}

/// One line of the preview. All of it is plain text, and titles, names and
/// comments in it were written by others: never show it as HTML.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Line {
    /// The item.
    pub item: Item,
    /// What people know it by.
    pub title: String,
    /// The part that changes, as it is now.
    pub now: String,
    /// The same part after the plan.
    pub will_be: String,
    /// What else there is to know.
    pub note: Option<String>,
    /// Whether this change is for good.
    pub cannot_be_undone: bool,
}

// ------------------------------------------------------------------ the check

/// Refuses a plan that is too long. [`check`] does this as well; it stands
/// alone so that nothing has to be loaded for such a plan.
///
/// # Errors
/// A [`Refusal`] with the number of steps or items.
pub fn limits(steps: &[Action]) -> Result<(), Refusal> {
    let too_long = |reason| {
        Err(Refusal {
            step: None,
            kind: RefusalKind::TooLong,
            reason,
        })
    };
    if steps.len() > STEPS_MAX {
        return too_long(format!(
            "the plan has {} steps; at most {STEPS_MAX} are allowed",
            steps.len()
        ));
    }
    let mut made = 0;
    let mut terms = BTreeSet::new();
    for step in steps {
        match step {
            Action::AddTerms { terms: given, .. } | Action::RemoveTerms { terms: given, .. } => {
                terms.extend(given.iter().copied());
            }
            Action::RenameTerm { term, .. } => {
                terms.insert(*term);
            }
            Action::MergeTerms { term, into } => {
                terms.extend([*term, *into]);
            }
            Action::CreateTerm { .. } => made += 1,
            Action::Publish { .. }
            | Action::Schedule { .. }
            | Action::Draft { .. }
            | Action::Trash { .. }
            | Action::Restore { .. }
            | Action::Pin { .. }
            | Action::Unpin { .. }
            | Action::Approve { .. }
            | Action::Spam { .. }
            | Action::TrashComment { .. } => {}
        }
    }
    // A term made in the plan is counted where it is made.
    terms.retain(|term| matches!(term, TermRef::Id(_)));
    let items = post_ids(steps).len() + comment_ids(steps).len() + terms.len() + made;
    if items > ITEMS_MAX {
        return too_long(format!(
            "the plan names {items} items; at most {ITEMS_MAX} are allowed"
        ));
    }
    Ok(())
}

/// The entries that `steps` name, each once.
#[must_use]
pub fn post_ids(steps: &[Action]) -> BTreeSet<i64> {
    steps
        .iter()
        .flat_map(Action::posts)
        .copied()
        .collect::<BTreeSet<_>>()
}

/// The comments that `steps` name, each once.
#[must_use]
pub fn comment_ids(steps: &[Action]) -> BTreeSet<i64> {
    steps
        .iter()
        .flat_map(Action::comments)
        .copied()
        .collect::<BTreeSet<_>>()
}

/// The categories and tags of the site that `steps` name, each once.
#[must_use]
pub fn term_ids(steps: &[Action]) -> BTreeSet<i64> {
    steps
        .iter()
        .flat_map(Action::terms)
        .filter_map(|term| match term {
            TermRef::Id(id) => Some(id),
            TermRef::Step(_) => None,
        })
        .collect()
}

/// The moment that `at` is in `zone`. A time that a clock change repeats is
/// the first of the two; `None` is a time that a clock change skips.
#[must_use]
pub fn instant(zone: Tz, at: NaiveDateTime) -> Option<DateTime<Utc>> {
    match zone.from_local_datetime(&at) {
        LocalResult::Single(time) | LocalResult::Ambiguous(time, _) => Some(time.to_utc()),
        LocalResult::None => None,
    }
}

impl Action {
    /// The terms this step names.
    #[must_use]
    pub fn terms(&self) -> Vec<TermRef> {
        match self {
            Self::AddTerms { terms, .. } | Self::RemoveTerms { terms, .. } => terms.clone(),
            Self::RenameTerm { term, .. } => vec![*term],
            Self::MergeTerms { term, into } => vec![*term, *into],
            Self::Publish { .. }
            | Self::Schedule { .. }
            | Self::Draft { .. }
            | Self::Trash { .. }
            | Self::Restore { .. }
            | Self::Pin { .. }
            | Self::Unpin { .. }
            | Self::CreateTerm { .. }
            | Self::Approve { .. }
            | Self::Spam { .. }
            | Self::TrashComment { .. } => Vec::new(),
        }
    }

    /// The entries this step names.
    #[must_use]
    pub fn posts(&self) -> &[i64] {
        match self {
            Self::Publish { posts }
            | Self::Schedule { posts, .. }
            | Self::Draft { posts }
            | Self::Trash { posts }
            | Self::Restore { posts }
            | Self::Pin { posts }
            | Self::Unpin { posts }
            | Self::AddTerms { posts, .. }
            | Self::RemoveTerms { posts, .. } => posts,
            Self::CreateTerm { .. }
            | Self::RenameTerm { .. }
            | Self::MergeTerms { .. }
            | Self::Approve { .. }
            | Self::Spam { .. }
            | Self::TrashComment { .. } => &[],
        }
    }

    /// The comments this step names.
    #[must_use]
    pub fn comments(&self) -> &[i64] {
        match self {
            Self::Approve { comments }
            | Self::Spam { comments }
            | Self::TrashComment { comments } => comments,
            Self::Publish { .. }
            | Self::Schedule { .. }
            | Self::Draft { .. }
            | Self::Trash { .. }
            | Self::Restore { .. }
            | Self::Pin { .. }
            | Self::Unpin { .. }
            | Self::AddTerms { .. }
            | Self::RemoveTerms { .. }
            | Self::CreateTerm { .. }
            | Self::RenameTerm { .. }
            | Self::MergeTerms { .. } => &[],
        }
    }

    /// Whether this step makes an entry public, now or later, and so needs
    /// its required fields.
    #[must_use]
    pub fn makes_public(&self) -> bool {
        match self {
            Self::Publish { .. } | Self::Schedule { .. } => true,
            Self::Draft { .. }
            | Self::Trash { .. }
            | Self::Restore { .. }
            | Self::Pin { .. }
            | Self::Unpin { .. }
            | Self::AddTerms { .. }
            | Self::RemoveTerms { .. }
            | Self::CreateTerm { .. }
            | Self::RenameTerm { .. }
            | Self::MergeTerms { .. }
            | Self::Approve { .. }
            | Self::Spam { .. }
            | Self::TrashComment { .. } => false,
        }
    }

    /// The right this step needs besides editing the entries it names.
    fn right(&self, rights: Rights) -> Result<(), &'static str> {
        let (has, refusal) = match self {
            Self::Publish { .. } | Self::Schedule { .. } => {
                (rights.publish, "you may not publish or schedule entries")
            }
            Self::CreateTerm { .. } | Self::RenameTerm { .. } | Self::MergeTerms { .. } => (
                rights.manage_terms,
                "you may not make, rename or merge categories and tags",
            ),
            Self::Approve { .. } | Self::Spam { .. } | Self::TrashComment { .. } => {
                (rights.moderate, "you may not moderate comments")
            }
            Self::Draft { .. }
            | Self::Trash { .. }
            | Self::Restore { .. }
            | Self::Pin { .. }
            | Self::Unpin { .. }
            | Self::AddTerms { .. }
            | Self::RemoveTerms { .. } => (true, ""),
        };
        if has {
            Ok(())
        } else {
            Err(refusal)
        }
    }
}

/// Checks `steps` against `site`.
///
/// Rights come first, over all steps: a plan with one forbidden item is
/// refused as forbidden, whatever else is wrong with it, and also when that
/// item would not change. Then the steps run in order on a copy of `site`, so
/// that a step sees what the ones before it did.
///
/// Items that end as they began are left out of the steps and the preview,
/// unless another step needs what they do on the way. The preview then says
/// that they end as they are now.
///
/// # Errors
/// A [`Refusal`] that names the step and the reason.
pub fn check(site: &Site, steps: &[Action]) -> Result<Checked, Refusal> {
    limits(steps)?;
    for (index, action) in steps.iter().enumerate() {
        let number = index + 1;
        action
            .right(site.rights)
            .map_err(|reason| refused(number, RefusalKind::Right, reason))?;
        for id in action.posts() {
            if site.forbidden_posts.contains(id) {
                let reason = format!("you may not edit entry {id}");
                return Err(refused(number, RefusalKind::Right, reason));
            }
        }
    }

    let steps = steps.iter().enumerate().map(|(index, action)| Step {
        number: index + 1,
        action: action.clone(),
    });
    let (mut run, mut kept) = Run::of(site, steps)?;
    // Leaving an item out can only make the plan shorter, so this ends.
    loop {
        if kept.is_empty() {
            return Ok(Checked::Nothing);
        }
        let idle = run.back_where_they_began();
        if !idle.is_empty() {
            let fewer = kept.iter().cloned().filter_map(|step| without(step, &idle));
            // Another step may need what such an item does on the way: an
            // entry in the trash gives its address free. Then all steps stay.
            if let Ok(shorter) = Run::of(site, fewer) {
                (run, kept) = shorter;
                continue;
            }
        }
        let preview = run.preview(&idle);
        return Ok(Checked::Plan(Plan {
            steps: kept,
            preview,
            zone: site.zone,
        }));
    }
}

/// `step` without the items in `idle`; `None` when no item is left.
fn without(mut step: Step, idle: &BTreeSet<Item>) -> Option<Step> {
    let left = match &mut step.action {
        Action::Publish { posts }
        | Action::Schedule { posts, .. }
        | Action::Draft { posts }
        | Action::Trash { posts }
        | Action::Restore { posts }
        | Action::Pin { posts }
        | Action::Unpin { posts }
        | Action::AddTerms { posts, .. }
        | Action::RemoveTerms { posts, .. } => {
            posts.retain(|id| !idle.contains(&Item::Post(*id)));
            !posts.is_empty()
        }
        Action::Approve { comments }
        | Action::Spam { comments }
        | Action::TrashComment { comments } => {
            comments.retain(|id| !idle.contains(&Item::Comment(*id)));
            !comments.is_empty()
        }
        Action::RenameTerm { term, .. } => !idle.contains(&Item::Term(*term)),
        Action::CreateTerm { .. } | Action::MergeTerms { .. } => true,
    };
    left.then_some(step)
}

// -------------------------------------------------------------------- the run

/// A term during the run.
#[derive(Clone, Debug)]
struct Term {
    item: TermItem,
    /// Whether `item.posts` is the exact number. After a merge it is the most
    /// it can be, since a post may have had both terms.
    exact: bool,
}

/// What a merge did, for the preview.
#[derive(Clone, Debug)]
struct Merge {
    step: usize,
    into: TermRef,
    posts: i64,
    exact: bool,
    children: Vec<TermRef>,
}

/// The site during the run, and what happened to it.
struct Run<'a> {
    site: &'a Site,
    posts: BTreeMap<i64, PostItem>,
    comments: BTreeMap<i64, CommentItem>,
    /// Terms that a merge deleted stay here, for their names.
    terms: BTreeMap<TermRef, Term>,
    merged: BTreeMap<TermRef, Merge>,
    /// The items that steps changed, in the order of their first change.
    touched: Vec<Item>,
}

/// The posts and the terms that a change of a post's terms changed.
type Filed = (Vec<i64>, Vec<TermRef>);

impl<'a> Run<'a> {
    fn new(site: &'a Site) -> Self {
        Self {
            site,
            posts: site.posts.clone(),
            comments: site.comments.clone(),
            terms: site
                .terms
                .iter()
                .map(|(id, item)| {
                    let term = Term {
                        item: item.clone(),
                        exact: true,
                    };
                    (TermRef::Id(*id), term)
                })
                .collect(),
            merged: BTreeMap::new(),
            touched: Vec::new(),
        }
    }

    /// Runs `steps` in order. Returns the run, and the steps with only the
    /// items they changed.
    fn of(
        site: &'a Site,
        steps: impl IntoIterator<Item = Step>,
    ) -> Result<(Self, Vec<Step>), Refusal> {
        let mut run = Self::new(site);
        let mut kept = Vec::new();
        for Step { number, action } in steps {
            if let Some(action) = run.step(number, &action)? {
                kept.push(Step { number, action });
            }
        }
        Ok((run, kept))
    }

    fn touch(&mut self, item: Item) {
        if !self.touched.contains(&item) {
            self.touched.push(item);
        }
    }

    /// Runs one step. Returns it with only the items it changed, or `None`
    /// when it changed nothing.
    fn step(&mut self, number: usize, action: &Action) -> Result<Option<Action>, Refusal> {
        Ok(match action {
            Action::Publish { posts } => {
                let posts = self.each_entry(number, posts, |run, id| run.publish(number, id))?;
                some(posts).map(|posts| Action::Publish { posts })
            }
            Action::Schedule { posts, at } => {
                let time = self.instant(number, *at)?;
                let posts =
                    self.each_entry(number, posts, |run, id| run.schedule(number, id, time))?;
                some(posts).map(|posts| Action::Schedule { posts, at: *at })
            }
            Action::Draft { posts } => {
                let posts = self.each_entry(number, posts, |run, id| run.draft(number, id))?;
                some(posts).map(|posts| Action::Draft { posts })
            }
            Action::Trash { posts } => {
                let posts = self.each_entry(number, posts, |run, id| {
                    run.set_status(number, id, PostStatus::Trash, None)
                })?;
                some(posts).map(|posts| Action::Trash { posts })
            }
            Action::Restore { posts } => {
                let posts = self.each_entry(number, posts, |run, id| run.restore(number, id))?;
                some(posts).map(|posts| Action::Restore { posts })
            }
            Action::Pin { posts } => {
                let posts = self.each_post(number, posts, |run, id| Ok(run.pin(id, true)))?;
                some(posts).map(|posts| Action::Pin { posts })
            }
            Action::Unpin { posts } => {
                let posts = self.each_post(number, posts, |run, id| Ok(run.pin(id, false)))?;
                some(posts).map(|posts| Action::Unpin { posts })
            }
            Action::AddTerms { posts, terms } => self
                .file(number, posts, terms, true)?
                .map(|(posts, terms)| Action::AddTerms { posts, terms }),
            Action::RemoveTerms { posts, terms } => self
                .file(number, posts, terms, false)?
                .map(|(posts, terms)| Action::RemoveTerms { posts, terms }),
            Action::CreateTerm { name, kind } => Some(self.create_term(number, name, *kind)?),
            Action::RenameTerm { term, name } => self.rename_term(number, *term, name)?,
            Action::MergeTerms { term, into } => Some(self.merge_terms(number, *term, *into)?),
            Action::Approve { comments } => {
                let comments = self.moderate(number, comments, CommentStatus::Approved)?;
                some(comments).map(|comments| Action::Approve { comments })
            }
            Action::Spam { comments } => {
                let comments = self.moderate(number, comments, CommentStatus::Spam)?;
                some(comments).map(|comments| Action::Spam { comments })
            }
            Action::TrashComment { comments } => {
                let comments = self.moderate(number, comments, CommentStatus::Trash)?;
                some(comments).map(|comments| Action::TrashComment { comments })
            }
        })
    }

    // ------------------------------------------------------------- entries

    /// Runs `change` on each of the posts and pages `ids`, once. Returns the
    /// ones it changed.
    fn each_entry(
        &mut self,
        number: usize,
        ids: &[i64],
        change: impl FnMut(&mut Self, i64) -> Result<bool, Refusal>,
    ) -> Result<Vec<i64>, Refusal> {
        self.each(number, ids, &[PostType::Post, PostType::Page], change)
    }

    /// Runs `change` on each of the posts `ids`, once. Posts in the trash are
    /// refused. Returns the ones it changed.
    fn each_post(
        &mut self,
        number: usize,
        ids: &[i64],
        mut change: impl FnMut(&mut Self, i64) -> Result<bool, Refusal>,
    ) -> Result<Vec<i64>, Refusal> {
        self.each(number, ids, &[PostType::Post], |run, id| {
            let post = run.post(number, id)?;
            if post.status == PostStatus::Trash {
                let reason = format!("“{}” is in the trash; restore it first", post.title);
                return Err(refused(number, RefusalKind::State, reason));
            }
            change(run, id)
        })
    }

    fn each(
        &mut self,
        number: usize,
        ids: &[i64],
        types: &[PostType],
        mut change: impl FnMut(&mut Self, i64) -> Result<bool, Refusal>,
    ) -> Result<Vec<i64>, Refusal> {
        let mut changed = Vec::new();
        for id in once(ids) {
            let post = self.post(number, id)?;
            if !types.contains(&post.post_type) {
                let only = if types.contains(&PostType::Page) {
                    "posts and pages"
                } else {
                    "posts"
                };
                let reason = format!("“{}” cannot be used here: this is for {only}", post.title);
                return Err(refused(number, RefusalKind::Type, reason));
            }
            if let Some(why) = &post.managed {
                let reason = format!("“{}” cannot be changed: {why}", post.title);
                return Err(refused(number, RefusalKind::Managed, reason));
            }
            if change(self, id)? {
                self.touch(Item::Post(id));
                changed.push(id);
            }
        }
        Ok(changed)
    }

    fn post(&self, number: usize, id: i64) -> Result<&PostItem, Refusal> {
        self.posts.get(&id).ok_or_else(|| {
            let reason = format!("there is no entry {id}");
            refused(number, RefusalKind::Missing, reason)
        })
    }

    fn publish(&mut self, number: usize, id: i64) -> Result<bool, Refusal> {
        let post = self.post(number, id)?;
        let first = match post.status {
            PostStatus::Published => return Ok(false),
            PostStatus::Draft | PostStatus::Private => None,
            PostStatus::Scheduled => Some("is scheduled; move it to draft first"),
            PostStatus::Trash => Some("is in the trash; restore it first"),
        };
        if let Some(first) = first {
            let reason = format!("“{}” {first}", post.title);
            return Err(refused(number, RefusalKind::State, reason));
        }
        self.fields(number, id)?;
        self.set_status(number, id, PostStatus::Published, None)
    }

    fn schedule(&mut self, number: usize, id: i64, at: DateTime<Utc>) -> Result<bool, Refusal> {
        let post = self.post(number, id)?;
        let first = match post.status {
            PostStatus::Scheduled if post.scheduled_for == Some(at) => return Ok(false),
            PostStatus::Draft | PostStatus::Scheduled => None,
            PostStatus::Published => Some("is published; move it to draft first"),
            PostStatus::Private => Some("is private; move it to draft first"),
            PostStatus::Trash => Some("is in the trash; restore it first"),
        };
        if let Some(first) = first {
            let reason = format!("“{}” {first}", post.title);
            return Err(refused(number, RefusalKind::State, reason));
        }
        self.fields(number, id)?;
        self.set_status(number, id, PostStatus::Scheduled, Some(at))
    }

    fn draft(&mut self, number: usize, id: i64) -> Result<bool, Refusal> {
        let post = self.post(number, id)?;
        if post.status == PostStatus::Trash {
            let reason = format!("“{}” is in the trash; restore it instead", post.title);
            return Err(refused(number, RefusalKind::State, reason));
        }
        self.set_status(number, id, PostStatus::Draft, None)
    }

    fn restore(&mut self, number: usize, id: i64) -> Result<bool, Refusal> {
        let post = self.post(number, id)?;
        if post.status != PostStatus::Trash {
            return Ok(false);
        }
        let taken = post.slug_taken
            || self.posts.iter().any(|(other_id, other)| {
                *other_id != id
                    && other.post_type == post.post_type
                    && other.slug == post.slug
                    && other.status != PostStatus::Trash
            });
        if taken {
            let reason = format!(
                "“{}” cannot be restored: another entry uses its address “{}”",
                post.title, post.slug
            );
            return Err(refused(number, RefusalKind::State, reason));
        }
        self.set_status(number, id, PostStatus::Draft, None)
    }

    /// Refuses an entry with an empty required field.
    fn fields(&self, number: usize, id: i64) -> Result<(), Refusal> {
        let post = self.post(number, id)?;
        match &post.missing_fields {
            Some(missing) => {
                let reason = format!("“{}” is not complete: {missing}", post.title);
                Err(refused(number, RefusalKind::Fields, reason))
            }
            None => Ok(()),
        }
    }

    fn set_status(
        &mut self,
        number: usize,
        id: i64,
        status: PostStatus,
        scheduled_for: Option<DateTime<Utc>>,
    ) -> Result<bool, Refusal> {
        let post = self.post(number, id)?;
        let same_time = status != PostStatus::Scheduled || post.scheduled_for == scheduled_for;
        if post.status == status && same_time {
            return Ok(false);
        }
        ensure_transition(post.status, status)
            .map_err(|e| refused(number, RefusalKind::State, format!("“{}”: {e}", post.title)))?;
        if let Some(post) = self.posts.get_mut(&id) {
            post.status = status;
            post.scheduled_for = scheduled_for;
        }
        Ok(true)
    }

    fn pin(&mut self, id: i64, sticky: bool) -> bool {
        match self.posts.get_mut(&id) {
            Some(post) if post.sticky != sticky => {
                post.sticky = sticky;
                true
            }
            _ => false,
        }
    }

    /// `at` in the site's zone, if it is a time to come.
    fn instant(&self, number: usize, at: NaiveDateTime) -> Result<DateTime<Utc>, Refusal> {
        let shown = clock(at);
        let zone = self.site.zone;
        let time = instant(zone, at).ok_or_else(|| {
            let reason = format!("{shown} does not exist in {zone}: the clocks skip it");
            refused(number, RefusalKind::Time, reason)
        })?;
        if time <= self.site.now {
            let reason = format!("{shown} ({zone}) is in the past");
            return Err(refused(number, RefusalKind::Time, reason));
        }
        Ok(time)
    }

    // --------------------------------------------------------------- terms

    /// The term `term`, if it exists at this point of the plan.
    fn term(&self, number: usize, term: TermRef) -> Result<&TermItem, Refusal> {
        let found = self.terms.get(&term).ok_or_else(|| {
            let reason = match term {
                TermRef::Id(id) => format!("there is no category or tag {id}"),
                TermRef::Step(step) => {
                    format!("step {step} makes no category or tag before this step")
                }
            };
            refused(number, RefusalKind::Missing, reason)
        })?;
        if let Some(merge) = self.merged.get(&term) {
            let reason = format!(
                "“{}” is merged away in step {}",
                found.item.name, merge.step
            );
            return Err(refused(number, RefusalKind::Terms, reason));
        }
        Ok(&found.item)
    }

    /// Adds posts to terms, or takes them out. Returns the posts and terms
    /// where that changed something.
    fn file(
        &mut self,
        number: usize,
        posts: &[i64],
        terms: &[TermRef],
        add: bool,
    ) -> Result<Option<Filed>, Refusal> {
        let terms = once(terms);
        for term in &terms {
            self.term(number, *term)?;
        }
        let mut used = BTreeSet::new();
        let posts = self.each_post(number, posts, |run, id| {
            let mut changed = false;
            for term in &terms {
                if run.file_one(id, *term, add) {
                    used.insert(*term);
                    changed = true;
                }
            }
            Ok(changed)
        })?;
        let terms = terms.into_iter().filter(|t| used.contains(t)).collect();
        Ok(some(posts).map(|posts| (posts, terms)))
    }

    fn file_one(&mut self, id: i64, term: TermRef, add: bool) -> bool {
        let Some(post) = self.posts.get_mut(&id) else {
            return false;
        };
        let changed = if add {
            post.terms.insert(term)
        } else {
            post.terms.remove(&term)
        };
        if changed {
            if let Some(term) = self.terms.get_mut(&term) {
                term.item.posts += if add { 1 } else { -1 };
            }
        }
        changed
    }

    fn create_term(&mut self, number: usize, name: &str, kind: Kind) -> Result<Action, Refusal> {
        let name = given_name(number, name)?;
        let slug = vyasa_common::slugify(&name);
        if slug.is_empty() {
            let reason = format!("“{name}” has no letter or digit to make an address from");
            return Err(refused(number, RefusalKind::Terms, reason));
        }
        let holder = self.terms.iter().find(|(key, term)| {
            !self.merged.contains_key(key) && term.item.kind == kind && term.item.slug == slug
        });
        if let Some((_, holder)) = holder {
            let reason = format!(
                "the {} “{}” already has the address “{slug}”",
                kind.name(),
                holder.item.name
            );
            return Err(refused(number, RefusalKind::Terms, reason));
        }
        let key = TermRef::Step(number);
        let item = TermItem {
            name: name.clone(),
            slug,
            kind,
            parent: None,
            posts: 0,
        };
        self.terms.insert(key, Term { item, exact: true });
        self.touch(Item::Term(key));
        Ok(Action::CreateTerm { name, kind })
    }

    fn rename_term(
        &mut self,
        number: usize,
        term: TermRef,
        name: &str,
    ) -> Result<Option<Action>, Refusal> {
        let name = given_name(number, name)?;
        if self.term(number, term)?.name == name {
            return Ok(None);
        }
        if let Some(found) = self.terms.get_mut(&term) {
            found.item.name.clone_from(&name);
        }
        self.touch(Item::Term(term));
        Ok(Some(Action::RenameTerm { term, name }))
    }

    fn merge_terms(
        &mut self,
        number: usize,
        term: TermRef,
        into: TermRef,
    ) -> Result<Action, Refusal> {
        let from = self.term(number, term)?;
        let to = self.term(number, into)?;
        let no = if term == into {
            Some(format!("“{}” cannot be merged into itself", from.name))
        } else if from.kind != to.kind {
            Some(format!(
                "the {} “{}” cannot be merged into the {} “{}”",
                from.kind.name(),
                from.name,
                to.kind.name(),
                to.name
            ))
        } else if self.is_under(into, term) {
            Some(format!(
                "“{}” cannot be merged into “{}”, which is under it",
                from.name, to.name
            ))
        } else {
            None
        };
        if let Some(reason) = no {
            return Err(refused(number, RefusalKind::Terms, reason));
        }

        for post in self.posts.values_mut() {
            if post.terms.remove(&term) {
                post.terms.insert(into);
            }
        }
        let mut children = Vec::new();
        for (key, child) in &mut self.terms {
            if child.item.parent == Some(term) && !self.merged.contains_key(key) {
                child.item.parent = Some(into);
                children.push(*key);
            }
        }
        let (posts, exact) = self
            .terms
            .get(&term)
            .map_or((0, true), |from| (from.item.posts, from.exact));
        if let Some(to) = self.terms.get_mut(&into) {
            // A post with both terms is counted twice here.
            let both_have_posts = posts > 0 && to.item.posts > 0;
            to.exact = to.exact && exact && !both_have_posts;
            to.item.posts += posts;
        }
        let merge = Merge {
            step: number,
            into,
            posts,
            exact,
            children,
        };
        self.merged.insert(term, merge);
        self.touch(Item::Term(term));
        Ok(Action::MergeTerms { term, into })
    }

    /// Whether `term` is somewhere under `top`.
    fn is_under(&self, term: TermRef, top: TermRef) -> bool {
        let mut seen = BTreeSet::new();
        let mut at = term;
        // `seen` ends the walk if the stored parents form a circle.
        while seen.insert(at) {
            match self.terms.get(&at).and_then(|t| t.item.parent) {
                Some(parent) if parent == top => return true,
                Some(parent) => at = parent,
                None => return false,
            }
        }
        false
    }

    // ------------------------------------------------------------ comments

    fn moderate(
        &mut self,
        number: usize,
        ids: &[i64],
        status: CommentStatus,
    ) -> Result<Vec<i64>, Refusal> {
        let mut changed = Vec::new();
        for id in once(ids) {
            let comment = self.comments.get_mut(&id).ok_or_else(|| {
                let reason = format!("there is no comment {id}");
                refused(number, RefusalKind::Missing, reason)
            })?;
            if comment.status != status {
                comment.status = status;
                self.touch(Item::Comment(id));
                changed.push(id);
            }
        }
        Ok(changed)
    }

    // ----------------------------------------------------------- the result

    /// The items that steps changed and later steps changed back.
    fn back_where_they_began(&self) -> BTreeSet<Item> {
        self.touched
            .iter()
            .copied()
            .filter(|item| match item {
                Item::Post(id) => self.posts.get(id) == self.site.posts.get(id),
                Item::Comment(id) => self.comments.get(id) == self.site.comments.get(id),
                Item::Term(TermRef::Step(_)) => false,
                Item::Term(term @ TermRef::Id(id)) => {
                    let name = self.terms.get(term).map(|t| &t.item.name);
                    !self.merged.contains_key(term)
                        && name == self.site.terms.get(id).map(|t| &t.name)
                }
            })
            .collect()
    }
}

/// A date and time to the minute, or as exact as it is.
fn clock(at: NaiveDateTime) -> String {
    let whole_minute = at.second() == 0 && at.nanosecond() == 0;
    let format = if whole_minute {
        "%Y-%m-%d %H:%M"
    } else {
        "%Y-%m-%d %H:%M:%S%.f"
    };
    at.format(format).to_string()
}

/// A name without the space around it.
fn given_name(number: usize, name: &str) -> Result<String, Refusal> {
    let name = name.trim();
    if name.is_empty() {
        let reason = "a category or tag needs a name";
        return Err(refused(number, RefusalKind::Terms, reason));
    }
    Ok(name.to_owned())
}

/// `values` in their order, each once.
fn once<T: Copy + Ord>(values: &[T]) -> Vec<T> {
    let mut seen = BTreeSet::new();
    values.iter().copied().filter(|v| seen.insert(*v)).collect()
}

/// `None` for an empty list.
fn some<T>(values: Vec<T>) -> Option<Vec<T>> {
    (!values.is_empty()).then_some(values)
}
