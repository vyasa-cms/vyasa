#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use chrono::NaiveDate;

use super::*;

const ALL: Rights = Rights {
    publish: true,
    manage_terms: true,
    moderate: true,
};

fn utc(day: u32, hour: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2027, 3, day, hour, 0, 0).unwrap()
}

fn local(month: u32, day: u32, hour: u32, minute: u32) -> NaiveDateTime {
    NaiveDate::from_ymd_opt(2027, month, day)
        .unwrap()
        .and_hms_opt(hour, minute, 0)
        .unwrap()
}

fn post(title: &str, status: PostStatus) -> PostItem {
    PostItem {
        post_type: PostType::Post,
        title: title.to_owned(),
        slug: vyasa_common::slugify(title),
        status,
        sticky: false,
        scheduled_for: (status == PostStatus::Scheduled).then(|| utc(20, 9)),
        terms: BTreeSet::new(),
        managed: None,
        missing_fields: None,
        slug_taken: false,
    }
}

fn term(name: &str, kind: Kind, parent: Option<i64>, posts: i64) -> TermItem {
    TermItem {
        name: name.to_owned(),
        slug: vyasa_common::slugify(name),
        kind,
        parent: parent.map(TermRef::Id),
        posts,
    }
}

fn comment(text: &str, status: CommentStatus) -> CommentItem {
    CommentItem {
        author: "Mira".to_owned(),
        text: text.to_owned(),
        status,
    }
}

/// Entries 1 to 5, one of each status; page 6; categories 10 to 13, of which
/// 11 is under 10 and 12 under 11; tags 20 and 21; comments 30 and 31.
fn site() -> Site {
    let mut posts = BTreeMap::from([
        (1, post("Draft one", PostStatus::Draft)),
        (2, post("Live two", PostStatus::Published)),
        (3, post("Later three", PostStatus::Scheduled)),
        (4, post("Private four", PostStatus::Private)),
        (5, post("Trashed five", PostStatus::Trash)),
        (6, post("Page six", PostStatus::Draft)),
    ]);
    posts.get_mut(&6).unwrap().post_type = PostType::Page;
    posts.get_mut(&2).unwrap().terms = BTreeSet::from([TermRef::Id(10), TermRef::Id(20)]);
    Site {
        posts,
        forbidden_posts: BTreeSet::new(),
        terms: BTreeMap::from([
            (10, term("News", Kind::Category, None, 7)),
            (11, term("Local", Kind::Category, Some(10), 2)),
            (12, term("Sport", Kind::Category, Some(11), 0)),
            (13, term("Archive", Kind::Category, None, 3)),
            (20, term("red", Kind::Tag, None, 1)),
            (21, term("blue", Kind::Tag, None, 0)),
        ]),
        comments: BTreeMap::from([
            (30, comment("Nice work", CommentStatus::Pending)),
            (31, comment("Buy now", CommentStatus::Spam)),
        ]),
        rights: ALL,
        now: utc(10, 12),
        zone: chrono_tz::Europe::Berlin,
    }
}

fn plan(site: &Site, steps: &[Action]) -> Plan {
    match check(site, steps).unwrap() {
        Checked::Plan(plan) => plan,
        Checked::Nothing => panic!("nothing to change"),
    }
}

fn no(site: &Site, steps: &[Action]) -> Refusal {
    check(site, steps).unwrap_err()
}

fn publish(posts: &[i64]) -> Action {
    Action::Publish {
        posts: posts.to_vec(),
    }
}

fn draft(posts: &[i64]) -> Action {
    Action::Draft {
        posts: posts.to_vec(),
    }
}

fn trash(posts: &[i64]) -> Action {
    Action::Trash {
        posts: posts.to_vec(),
    }
}

fn restore(posts: &[i64]) -> Action {
    Action::Restore {
        posts: posts.to_vec(),
    }
}

fn pin(posts: &[i64]) -> Action {
    Action::Pin {
        posts: posts.to_vec(),
    }
}

fn unpin(posts: &[i64]) -> Action {
    Action::Unpin {
        posts: posts.to_vec(),
    }
}

fn schedule(posts: &[i64], at: NaiveDateTime) -> Action {
    Action::Schedule {
        posts: posts.to_vec(),
        at,
    }
}

fn add(posts: &[i64], terms: &[TermRef]) -> Action {
    Action::AddTerms {
        posts: posts.to_vec(),
        terms: terms.to_vec(),
    }
}

fn remove(posts: &[i64], terms: &[TermRef]) -> Action {
    Action::RemoveTerms {
        posts: posts.to_vec(),
        terms: terms.to_vec(),
    }
}

fn create(name: &str, kind: Kind) -> Action {
    Action::CreateTerm {
        name: name.to_owned(),
        kind,
    }
}

fn rename(term: TermRef, name: &str) -> Action {
    Action::RenameTerm {
        term,
        name: name.to_owned(),
    }
}

fn merge(term: i64, into: i64) -> Action {
    Action::MergeTerms {
        term: TermRef::Id(term),
        into: TermRef::Id(into),
    }
}

/// `(item, now, will be)` of each line.
fn lines(plan: &Plan) -> Vec<(Item, &str, &str)> {
    plan.preview
        .iter()
        .map(|line| (line.item, line.now.as_str(), line.will_be.as_str()))
        .collect()
}

/// Every action that names entries, on entry `id`.
fn on_post(id: i64) -> Vec<Action> {
    vec![
        publish(&[id]),
        schedule(&[id], local(3, 20, 9, 0)),
        draft(&[id]),
        trash(&[id]),
        restore(&[id]),
        pin(&[id]),
        unpin(&[id]),
        add(&[id], &[TermRef::Id(13)]),
        remove(&[id], &[TermRef::Id(13)]),
    ]
}

// ------------------------------------------------------------------- rights

#[test]
fn one_forbidden_item_refuses_the_whole_plan() {
    let mut site = site();
    site.posts.remove(&2);
    site.forbidden_posts.insert(2);
    for action in on_post(2) {
        let refusal = no(&site, &[publish(&[1]), action.clone()]);
        assert_eq!(refusal.kind, RefusalKind::Right, "{action:?}");
        assert_eq!(refusal.step, Some(2));
        assert_eq!(refusal.reason, "you may not edit entry 2");
    }
}

#[test]
fn a_missing_right_comes_before_every_other_reason() {
    let mut site = site();
    site.rights.moderate = false;
    // Step 1 would be refused for its status, step 2 for the right.
    let spam = Action::Spam { comments: vec![31] };
    let refusal = no(&site, &[publish(&[5]), spam]);
    assert_eq!(
        (refusal.step, refusal.kind),
        (Some(2), RefusalKind::Right),
        "{refusal}"
    );
}

#[test]
fn a_right_is_needed_only_for_its_own_actions() {
    let publishing = [publish(&[1]), schedule(&[1], local(3, 20, 9, 0))];
    let terms = [
        create("Food", Kind::Tag),
        rename(TermRef::Id(10), "Reports"),
        merge(13, 10),
    ];
    let comments = [
        Action::Approve { comments: vec![30] },
        Action::Spam { comments: vec![30] },
        Action::TrashComment { comments: vec![30] },
    ];
    let free = [
        draft(&[2]),
        trash(&[2]),
        restore(&[5]),
        pin(&[1]),
        add(&[1], &[TermRef::Id(10)]),
        remove(&[2], &[TermRef::Id(10)]),
    ];
    let mut site = site();
    for (publish, manage_terms, moderate) in [
        (true, false, false),
        (false, true, false),
        (false, false, true),
    ] {
        site.rights = Rights {
            publish,
            manage_terms,
            moderate,
        };
        let groups: [(&[Action], bool); 4] = [
            (&publishing, publish),
            (&terms, manage_terms),
            (&comments, moderate),
            (&free, true),
        ];
        for (actions, may) in groups {
            for action in actions {
                let answer = check(&site, std::slice::from_ref(action));
                match answer {
                    Ok(_) => assert!(may, "{action:?} went through"),
                    Err(refusal) => {
                        assert!(!may, "{action:?}: {refusal}");
                        assert_eq!(refusal.kind, RefusalKind::Right);
                    }
                }
            }
        }
    }
}

// ------------------------------------------------------------------- limits

#[test]
fn a_plan_that_is_too_long_is_refused_with_the_number() {
    let site = site();
    let steps = vec![pin(&[1]); STEPS_MAX + 1];
    let refusal = no(&site, &steps);
    assert_eq!(refusal.kind, RefusalKind::TooLong);
    assert!(refusal.reason.contains("21 steps"), "{refusal}");
    check(&site, &steps[1..]).unwrap();

    let ids: Vec<i64> = (1001..=1199).collect();
    // 199 entries, each named twice, and a term: 200 items.
    let mut steps = vec![pin(&ids), unpin(&ids), create("Food", Kind::Tag)];
    limits(&steps).unwrap();
    steps.push(Action::Spam { comments: vec![30] });
    let refusal = no(&site, &steps);
    assert_eq!(refusal.kind, RefusalKind::TooLong);
    assert!(refusal.reason.contains("201 items"), "{refusal}");

    // The terms given to an entry are items too, each once; one made in the
    // plan is counted where it is made.
    let give = |last: i64| Action::AddTerms {
        posts: vec![1],
        terms: (1001..=last)
            .map(TermRef::Id)
            .chain([TermRef::Step(1)])
            .collect(),
    };
    let mut steps = vec![create("Food", Kind::Tag), give(1198), give(1198)];
    limits(&steps).unwrap();
    // Neither a rename nor a merge of such a term makes it another item.
    steps.extend([
        rename(TermRef::Id(1001), "A"),
        rename(TermRef::Id(1001), "B"),
        rename(TermRef::Step(1), "C"),
        merge(1002, 1003),
    ]);
    limits(&steps).unwrap();
    for one_more in [
        give(1199),
        rename(TermRef::Id(1199), "D"),
        merge(1199, 1001),
        merge(1001, 1199),
        create("Drink", Kind::Tag),
    ] {
        let mut steps = steps.clone();
        steps.push(one_more);
        let refusal = limits(&steps).unwrap_err();
        assert!(refusal.reason.contains("201 items"), "{refusal}");
    }
}

// ------------------------------------------------------------------ preview

#[test]
fn a_preview_names_every_item_that_changes_and_no_other() {
    let site = site();
    let plan = plan(
        &site,
        &[
            publish(&[1, 2]),
            pin(&[2, 1]),
            Action::Approve { comments: vec![30] },
            Action::Spam { comments: vec![31] },
            rename(TermRef::Id(20), "crimson"),
        ],
    );
    assert_eq!(
        lines(&plan),
        [
            (Item::Post(1), "draft; not pinned", "published; pinned"),
            (Item::Post(2), "not pinned", "pinned"),
            (Item::Comment(30), "waiting for approval", "approved"),
            (Item::Term(TermRef::Id(20)), "red", "crimson"),
        ]
    );
    assert_eq!(plan.preview[0].title, "Draft one");
    assert_eq!(plan.preview[2].title, "Mira: Nice work");
    assert!(plan.preview.iter().all(|line| !line.cannot_be_undone));
}

#[test]
fn a_step_without_effect_is_left_out() {
    let site = site();
    let made = plan(
        &site,
        &[
            publish(&[2]),
            draft(&[1, 2, 2]),
            unpin(&[1]),
            add(&[2], &[TermRef::Id(10), TermRef::Id(13), TermRef::Id(13)]),
            add(&[1], &[]),
            restore(&[1]),
        ],
    );
    let left = [
        Step {
            number: 2,
            action: draft(&[2]),
        },
        Step {
            number: 4,
            action: add(&[2], &[TermRef::Id(13)]),
        },
    ];
    assert_eq!(made.steps, left);

    let idle = [
        publish(&[2]),
        schedule(&[3], local(3, 20, 10, 0)),
        draft(&[1]),
        trash(&[5]),
        restore(&[1]),
        unpin(&[1]),
        add(&[2], &[TermRef::Id(10)]),
        remove(&[1], &[TermRef::Id(10)]),
        rename(TermRef::Id(10), " News "),
        Action::Spam { comments: vec![31] },
    ];
    assert_eq!(check(&site, &idle), Ok(Checked::Nothing));
    assert_eq!(check(&site, &[]), Ok(Checked::Nothing));
}

#[test]
fn an_item_that_ends_as_it_began_is_left_out() {
    let site = site();
    let there_and_back = [
        pin(&[1, 2]),
        rename(TermRef::Id(10), "Reports"),
        unpin(&[1]),
        rename(TermRef::Id(10), "News"),
    ];
    let made = plan(&site, &there_and_back);
    let left = [Step {
        number: 1,
        action: pin(&[2]),
    }];
    assert_eq!(made.steps, left);
    assert_eq!(lines(&made), [(Item::Post(2), "not pinned", "pinned")]);
    assert_eq!(
        check(&site, &[trash(&[1]), restore(&[1])]),
        Ok(Checked::Nothing)
    );
}

#[test]
fn an_item_that_another_step_needs_on_the_way_stays() {
    let mut site = site();
    site.posts.get_mut(&1).unwrap().slug = "trashed-five".to_owned();
    // Entry 5 can only be restored while entry 1 is in the trash.
    let steps = [
        trash(&[1]),
        restore(&[5]),
        pin(&[5]),
        trash(&[5]),
        restore(&[1]),
    ];
    let made = plan(&site, &steps);
    let kept: Vec<Action> = made.steps.iter().map(|step| step.action.clone()).collect();
    assert_eq!(kept, steps);
    assert_eq!(
        lines(&made),
        [
            (Item::Post(1), "draft", "draft"),
            (Item::Post(5), "not pinned", "pinned"),
        ]
    );
    let note = made.preview[0].note.as_deref();
    assert_eq!(note, Some("changes on the way and ends as it is now"));
    assert_eq!(made.preview[1].note, None);
}

#[test]
fn a_comment_is_shown_short_and_on_one_line() {
    let mut site = site();
    let text = format!("a\n b {}", "é".repeat(100));
    site.comments
        .insert(30, comment(&text, CommentStatus::Pending));
    let plan = plan(&site, &[Action::TrashComment { comments: vec![30] }]);
    let title = format!("Mira: a b {}…", "é".repeat(76));
    assert_eq!(plan.preview[0].title, title);
    assert_eq!(plan.preview[0].will_be, "in the trash");
}

// ------------------------------------------------------------------- status

#[test]
fn a_scheduled_post_needs_draft_before_publish() {
    let site = site();
    let refusal = no(&site, &[publish(&[3])]);
    assert_eq!(refusal.kind, RefusalKind::State);
    assert!(
        refusal.reason.contains("move it to draft first"),
        "{refusal}"
    );

    let plan = plan(&site, &[draft(&[3]), publish(&[3])]);
    assert_eq!(plan.steps.len(), 2);
    assert_eq!(
        lines(&plan),
        [(
            Item::Post(3),
            "scheduled for 2027-03-20 10:00 (Europe/Berlin)",
            "published"
        )]
    );
}

#[test]
fn a_trashed_post_is_restored_and_not_drafted() {
    let site = site();
    let refusal = no(&site, &[draft(&[5])]);
    assert_eq!(refusal.kind, RefusalKind::State);
    assert!(refusal.reason.contains("restore it"), "{refusal}");
    let restored = plan(&site, &[restore(&[5])]);
    assert_eq!(lines(&restored), [(Item::Post(5), "in the trash", "draft")]);

    for action in on_post(5) {
        let works = matches!(action, Action::Trash { .. } | Action::Restore { .. });
        match check(&site, std::slice::from_ref(&action)) {
            Ok(_) => assert!(works, "{action:?}"),
            Err(refusal) => {
                assert!(!works, "{action:?}: {refusal}");
                assert_eq!(refusal.kind, RefusalKind::State);
            }
        }
    }
}

#[test]
fn only_a_draft_or_a_scheduled_post_is_scheduled() {
    let site = site();
    let at = local(3, 25, 8, 30);
    for id in [2, 4, 5] {
        assert_eq!(no(&site, &[schedule(&[id], at)]).kind, RefusalKind::State);
    }
    let plan = plan(&site, &[schedule(&[1, 3], at)]);
    let then = "scheduled for 2027-03-25 08:30 (Europe/Berlin)";
    assert_eq!(plan.preview[0].will_be, then);
    assert_eq!(plan.preview[1].will_be, then);
}

#[test]
fn a_restored_post_needs_its_address() {
    let mut site = site();
    site.posts.get_mut(&5).unwrap().slug_taken = true;
    assert_eq!(no(&site, &[restore(&[5])]).kind, RefusalKind::State);

    // Taken by an entry of the plan, which may give it up first.
    site.posts.get_mut(&5).unwrap().slug_taken = false;
    site.posts.get_mut(&2).unwrap().slug = "trashed-five".to_owned();
    assert_eq!(no(&site, &[restore(&[5])]).kind, RefusalKind::State);
    plan(&site, &[trash(&[2]), restore(&[5])]);

    // Nor may two pages; a post and a page may share it.
    site.posts.get_mut(&5).unwrap().post_type = PostType::Page;
    plan(&site, &[restore(&[5])]);
    site.posts.get_mut(&2).unwrap().post_type = PostType::Page;
    assert_eq!(no(&site, &[restore(&[5])]).kind, RefusalKind::State);
}

#[test]
fn a_managed_entry_is_refused_for_every_post_action() {
    let mut site = site();
    for id in 1..=5 {
        site.posts.get_mut(&id).unwrap().managed = Some("it is synced".to_owned());
        for action in on_post(id) {
            let refusal = no(&site, std::slice::from_ref(&action));
            assert_eq!(refusal.kind, RefusalKind::Managed, "{action:?}");
            assert!(refusal.reason.contains("it is synced"), "{refusal}");
        }
    }
}

#[test]
fn a_missing_required_field_shows_in_the_preview() {
    let mut site = site();
    for id in [1, 2, 4] {
        site.posts.get_mut(&id).unwrap().missing_fields = Some("Price is required".to_owned());
    }
    let at = local(3, 25, 8, 30);
    for action in [publish(&[1]), publish(&[4]), schedule(&[1], at)] {
        let refusal = no(&site, &[action]);
        assert_eq!(refusal.kind, RefusalKind::Fields);
        assert!(refusal.reason.contains("Price is required"), "{refusal}");
    }
    // Already public: nothing is asked of it.
    plan(&site, &[publish(&[2]), pin(&[2])]);
}

#[test]
fn an_action_refuses_the_types_it_is_not_for() {
    let mut site = site();
    for action in on_post(6) {
        let for_pages = !matches!(
            action,
            Action::Pin { .. }
                | Action::Unpin { .. }
                | Action::AddTerms { .. }
                | Action::RemoveTerms { .. }
        );
        match check(&site, std::slice::from_ref(&action)) {
            Ok(_) => assert!(for_pages, "{action:?}"),
            Err(refusal) => {
                assert!(!for_pages, "{action:?}: {refusal}");
                assert_eq!(refusal.kind, RefusalKind::Type);
            }
        }
    }
    for other in [PostType::Block, PostType::Custom("recipe")] {
        site.posts.get_mut(&6).unwrap().post_type = other;
        for action in on_post(6) {
            assert_eq!(no(&site, &[action]).kind, RefusalKind::Type);
        }
    }
}

#[test]
fn an_item_that_does_not_exist_is_refused() {
    let site = site();
    for action in on_post(99) {
        assert_eq!(no(&site, &[action]).kind, RefusalKind::Missing);
    }
    for action in [
        Action::Approve { comments: vec![99] },
        add(&[1], &[TermRef::Id(99)]),
        rename(TermRef::Id(99), "x"),
        merge(99, 10),
        merge(10, 99),
    ] {
        assert_eq!(no(&site, &[action]).kind, RefusalKind::Missing);
    }
}

// --------------------------------------------------------------------- time

#[test]
fn a_time_in_the_past_is_refused() {
    let site = site();
    // It is 13:00 in Berlin.
    let refusal = no(&site, &[schedule(&[1], local(3, 10, 13, 0))]);
    assert_eq!(refusal.kind, RefusalKind::Time);
    assert!(refusal.reason.contains("in the past"), "{refusal}");
    plan(&site, &[schedule(&[1], local(3, 10, 13, 1))]);
}

#[test]
fn a_time_is_read_in_the_sites_zone() {
    let mut site = site();
    let at = local(3, 10, 12, 30);
    // 12:30 is over in Berlin, and still to come in New York.
    assert_eq!(no(&site, &[schedule(&[1], at)]).kind, RefusalKind::Time);
    site.zone = chrono_tz::America::New_York;
    let made = plan(&site, &[schedule(&[1], at)]);
    assert_eq!(
        made.preview[0].will_be,
        "scheduled for 2027-03-10 12:30 (America/New_York)"
    );

    // The clocks in Berlin go from 02:00 to 03:00 on 28 March 2027.
    site.zone = chrono_tz::Europe::Berlin;
    let refusal = no(&site, &[schedule(&[1], local(3, 28, 2, 30))]);
    assert_eq!(refusal.kind, RefusalKind::Time);
    assert!(refusal.reason.contains("clocks skip it"), "{refusal}");

    // On 31 October 02:30 comes twice; the first one is 00:30 UTC.
    let run = Run::new(&site);
    let first = run.instant(1, local(10, 31, 2, 30)).unwrap();
    assert_eq!(first, Utc.with_ymd_and_hms(2027, 10, 31, 0, 30, 0).unwrap());
}

#[test]
fn two_times_that_differ_are_shown_differently() {
    let mut site = site();
    let at = |millis| local(3, 20, 9, 0) + chrono::TimeDelta::milliseconds(millis);
    let steps = [schedule(&[1], at(10_000)), schedule(&[2], at(50_500))];
    site.posts.get_mut(&2).unwrap().status = PostStatus::Draft;
    let made = plan(&site, &steps);
    let shown: Vec<&str> = made.preview.iter().map(|l| l.will_be.as_str()).collect();
    assert_eq!(
        shown,
        [
            "scheduled for 2027-03-20 09:00:10 (Europe/Berlin)",
            "scheduled for 2027-03-20 09:00:50.500 (Europe/Berlin)",
        ]
    );

    // 02:30 comes twice on 31 October: entry 3 moves from the second to the first.
    site.posts.get_mut(&3).unwrap().scheduled_for =
        Some(Utc.with_ymd_and_hms(2027, 10, 31, 1, 30, 0).unwrap());
    let made = plan(&site, &[schedule(&[3], local(10, 31, 2, 30))]);
    assert_eq!(
        lines(&made),
        [(
            Item::Post(3),
            "scheduled for 2027-10-31 02:30 (Europe/Berlin, +01:00)",
            "scheduled for 2027-10-31 02:30 (Europe/Berlin, +02:00)"
        )]
    );
}

// -------------------------------------------------------------------- terms

#[test]
fn a_term_made_in_the_plan_can_be_used_by_a_later_step() {
    let site = site();
    let food = TermRef::Step(2);
    let made = plan(
        &site,
        &[
            publish(&[2]),
            create(" Food & Drink ", Kind::Category),
            add(&[1, 2], &[food]),
            rename(food, "Food"),
        ],
    );
    // The step without effect is gone; the number still finds the term.
    let numbers: Vec<usize> = made.steps.iter().map(|step| step.number).collect();
    assert_eq!(numbers, [2, 3, 4]);
    assert_eq!(
        lines(&made),
        [
            (
                Item::Term(food),
                "does not exist",
                "new category “Food” with the address “food-drink”"
            ),
            (Item::Post(1), "categories: none", "categories: Food"),
            (Item::Post(2), "categories: News", "categories: Food, News"),
        ]
    );

    for wrong in [
        vec![add(&[1], &[food]), create("Food", Kind::Category)],
        vec![publish(&[1]), add(&[1], &[TermRef::Step(1)])],
    ] {
        assert_eq!(no(&site, &wrong).kind, RefusalKind::Missing);
    }
}

#[test]
fn a_new_term_needs_a_name_and_a_free_address() {
    let site = site();
    for name in ["", "  ", "!!!", "news", "NEWS!"] {
        let refusal = no(&site, &[create(name, Kind::Category)]);
        assert_eq!(refusal.kind, RefusalKind::Terms, "{name:?}");
    }
    // Categories and tags have addresses of their own.
    plan(&site, &[create("News", Kind::Tag)]);
    let twice = [create("Food", Kind::Tag), create("food", Kind::Tag)];
    assert_eq!(no(&site, &twice).step, Some(2));
    // A renamed term keeps its address, a merged one gives it up.
    let renamed = [
        rename(TermRef::Id(13), "Old"),
        create("Archive", Kind::Category),
    ];
    assert_eq!(no(&site, &renamed).kind, RefusalKind::Terms);
    plan(&site, &[merge(13, 10), create("Archive", Kind::Category)]);
    assert_eq!(
        no(&site, &[rename(TermRef::Id(10), " ")]).kind,
        RefusalKind::Terms
    );
}

#[test]
fn a_merge_says_it_cannot_be_undone_and_names_the_child_terms() {
    let site = site();
    let made = plan(&site, &[merge(10, 13)]);
    let line = &made.preview[0];
    assert_eq!(line.title, "News");
    assert_eq!(line.will_be, "merged into “Archive” and deleted");
    assert!(line.cannot_be_undone);
    assert_eq!(
        line.note.as_deref(),
        Some(
            "7 entries will move to “Archive”, and so will the categories under it: “Local”. \
             This cannot be undone."
        )
    );
}

#[test]
fn a_second_merge_counts_what_the_first_one_moved() {
    let mut site = site();
    site.terms
        .insert(14, term("Notes", Kind::Category, None, 1));
    let made = plan(&site, &[merge(10, 13), merge(13, 14)]);
    let note = made.preview[1].note.as_deref().unwrap();
    // Three of the seven may be the same entries.
    assert!(note.starts_with("up to 10 entries will move"), "{note}");
    assert!(note.contains("“Local”"), "{note}");
    // One that had no entries leaves the number exact.
    let made = plan(&site, &[merge(12, 13), merge(13, 14)]);
    let note = made.preview[1].note.as_deref().unwrap();
    assert!(note.starts_with("3 entries will move"), "{note}");
}

#[test]
fn a_merge_that_makes_no_sense_is_refused() {
    let site = site();
    for (term, into) in [(10, 10), (10, 20), (10, 11), (10, 12)] {
        let refusal = no(&site, &[merge(term, into)]);
        assert_eq!(refusal.kind, RefusalKind::Terms, "{term} into {into}");
    }
    // A child may go into its parent.
    plan(&site, &[merge(12, 10)]);
    // The merged term is gone for the steps after it.
    for next in [
        add(&[1], &[TermRef::Id(10)]),
        rename(TermRef::Id(10), "x"),
        merge(10, 13),
        merge(13, 10),
    ] {
        let refusal = no(&site, &[merge(10, 13), next]);
        assert_eq!(refusal.kind, RefusalKind::Terms);
        assert!(
            refusal.reason.contains("merged away in step 1"),
            "{refusal}"
        );
    }
}

#[test]
fn a_circle_of_parents_does_not_hang_the_check() {
    let mut site = site();
    site.terms.get_mut(&10).unwrap().parent = Some(TermRef::Id(12));
    plan(&site, &[merge(13, 10)]);
}

#[test]
fn a_post_moves_with_a_merged_term() {
    let site = site();
    // Post 2 has News; once News is Archive, adding Archive does nothing.
    let made = plan(
        &site,
        &[merge(10, 13), add(&[2], &[TermRef::Id(13)]), pin(&[2])],
    );
    let numbers: Vec<usize> = made.steps.iter().map(|step| step.number).collect();
    assert_eq!(numbers, [1, 3]);
    assert_eq!(
        lines(&made)[1],
        (
            Item::Post(2),
            "not pinned; categories: News",
            "pinned; categories: Archive"
        )
    );
}

#[test]
fn terms_with_the_same_name_are_told_apart() {
    let site = site();
    let made = plan(
        &site,
        &[
            rename(TermRef::Id(21), "red"),
            add(&[2], &[TermRef::Id(21)]),
        ],
    );
    assert_eq!(
        lines(&made)[1],
        (
            Item::Post(2),
            "tags: red (red)",
            "tags: red (blue), red (red)"
        )
    );
}
