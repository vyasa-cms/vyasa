//! The rules between the agents, step by step.
#![allow(clippy::unwrap_used)]

use vyasa_plugin_agent_newsroom::{
    Actor, Assignment, Draft, HandoffError, Role, Settings, State, StopReason, TopicCheck, Verdict,
};

const EDITOR: Actor = Actor::Agent(Role::Editor);
const RESEARCHER: Actor = Actor::Agent(Role::Researcher);
const CHECKER: Actor = Actor::Agent(Role::FactChecker);
const PERSON: Actor = Actor::Person(7);

fn on() -> Settings {
    Settings {
        enabled: true,
        agents: Role::ALL.into(),
        ..Settings::default()
    }
}

fn draft(body: &str) -> Draft {
    Draft {
        title: "Title".into(),
        body: body.into(),
        sources: vec!["https://example.com/a".into()],
    }
}

fn verdict(body: &str, failed: u32) -> Verdict {
    Verdict {
        text_hash: draft(body).text_hash(),
        claims_checked: 5,
        claims_verified: 5 - failed,
        claims_failed: failed,
        dead_links: 0,
    }
}

fn assigned() -> Assignment {
    Assignment::new("topic", TopicCheck::Clear, EDITOR, &on()).unwrap()
}

fn drafted() -> Assignment {
    let mut a = assigned();
    a.submit_draft(RESEARCHER, 1, draft("one"), &on()).unwrap();
    a
}

fn checked() -> Assignment {
    let mut a = drafted();
    a.record_verdict(CHECKER, 1, verdict("one", 0), &on())
        .unwrap();
    a
}

fn proposed() -> Assignment {
    let mut a = checked();
    a.propose(EDITOR, 1, TopicCheck::Clear, &on()).unwrap();
    a
}

/// Tries every step on `a` and returns the names of those that worked.
fn possible(a: &Assignment) -> Vec<&'static str> {
    let round = a.round();
    let on = on();
    let mut out = Vec::new();
    let mut each = |name, step: &dyn Fn(&mut Assignment) -> bool| {
        let mut copy = a.clone();
        if step(&mut copy) {
            out.push(name);
        } else {
            assert_eq!(&copy, a, "a refused step changed the assignment: {name}");
        }
    };
    each("draft", &|a| {
        a.submit_draft(RESEARCHER, round, draft("one"), &on).is_ok()
    });
    each("verdict", &|a| {
        a.record_verdict(CHECKER, round, verdict("one", 0), &on)
            .is_ok()
    });
    each("propose", &|a| {
        a.propose(EDITOR, round, TopicCheck::Clear, &on).is_ok()
    });
    each("approve", &|a| {
        a.approve(PERSON, &draft("one").text_hash(), 0, &on).is_ok()
    });
    each("edit", &|a| a.edit(PERSON, draft("two"), &on).is_ok());
    each("reject", &|a| a.reject(PERSON, &on).is_ok());
    out
}

#[test]
fn no_step_can_be_skipped() {
    assert_eq!(possible(&assigned()), ["draft", "reject"]);
    assert_eq!(possible(&drafted()), ["verdict", "edit", "reject"]);
    assert_eq!(possible(&checked()), ["propose", "edit", "reject"]);
    assert_eq!(possible(&proposed()), ["approve", "edit", "reject"]);

    let mut released = proposed();
    let release = released
        .approve(PERSON, &draft("one").text_hash(), 0, &on())
        .unwrap();
    assert_eq!(release.approved_by, 7);
    assert_eq!(release.text_hash, draft("one").text_hash());
    assert_eq!(released.state(), State::Released);
    assert!(possible(&released).is_empty());

    let mut stopped = assigned();
    stopped.reject(EDITOR, &on()).unwrap();
    assert_eq!(stopped.state(), State::Stopped(StopReason::Rejected));
    assert!(possible(&stopped).is_empty());
}

#[test]
fn no_agent_can_take_the_step_of_another() {
    let on = on();
    let hash = draft("one").text_hash();
    for role in Role::ALL {
        let actor = Actor::Agent(role);
        let refused = Err(HandoffError::NotAllowed(actor));
        if role != Role::Researcher {
            assert_eq!(
                assigned().submit_draft(actor, 1, draft("one"), &on),
                refused
            );
        }
        if role != Role::FactChecker {
            assert_eq!(
                drafted().record_verdict(actor, 1, verdict("one", 0), &on),
                refused
            );
        }
        if role != Role::Editor {
            assert_eq!(checked().propose(actor, 1, TopicCheck::Clear, &on), refused);
            assert_eq!(checked().edit(actor, draft("two"), &on), refused);
            assert_eq!(checked().reject(actor, &on), refused);
            assert_eq!(
                Assignment::new("topic", TopicCheck::Clear, actor, &on).unwrap_err(),
                HandoffError::NotAllowed(actor)
            );
        }
        assert_eq!(
            proposed().approve(actor, &hash, 0, &on).unwrap_err(),
            HandoffError::NotAllowed(actor)
        );
    }
}

#[test]
fn any_edit_needs_a_new_check() {
    for (mut a, actor) in [
        (drafted(), EDITOR),
        (checked(), EDITOR),
        (proposed(), EDITOR),
        (proposed(), PERSON),
    ] {
        a.edit(actor, draft("two"), &on()).unwrap();
        assert_eq!((a.state(), a.round()), (State::Drafted, 2));
        assert!(a.verdict().is_none());
        // A verdict on the old text does not count for the new one.
        assert_eq!(
            a.record_verdict(CHECKER, 2, verdict("one", 0), &on()),
            Err(HandoffError::OtherText)
        );
        a.record_verdict(CHECKER, 2, verdict("two", 0), &on())
            .unwrap();
        a.propose(EDITOR, 2, TopicCheck::Clear, &on()).unwrap();
        // Nor can a person release the text they saw before the edit.
        assert_eq!(
            a.approve(PERSON, &draft("one").text_hash(), 0, &on())
                .unwrap_err(),
            HandoffError::OtherText
        );
        a.approve(PERSON, &draft("two").text_hash(), 0, &on())
            .unwrap();
    }
}

#[test]
fn a_failed_check_allows_one_revision_by_default() {
    let mut a = drafted();
    a.record_verdict(CHECKER, 1, verdict("one", 1), &on())
        .unwrap();
    assert_eq!((a.state(), a.round()), (State::Assigned, 2));
    a.submit_draft(RESEARCHER, 2, draft("two"), &on()).unwrap();
    assert!(a.verdict().is_none());
    a.record_verdict(CHECKER, 2, verdict("two", 1), &on())
        .unwrap();
    assert_eq!(a.state(), State::Stopped(StopReason::FactCheck));
}

#[test]
fn the_editor_shares_the_revisions_and_a_person_does_not() {
    let mut a = drafted();
    a.edit(EDITOR, draft("two"), &on()).unwrap();
    let before = a.clone();
    assert_eq!(
        a.edit(EDITOR, draft("three"), &on()),
        Err(HandoffError::NoRevisionLeft)
    );
    assert_eq!(a, before);
    a.edit(PERSON, draft("three"), &on()).unwrap();
    a.edit(PERSON, draft("four"), &on()).unwrap();
    assert_eq!((a.state(), a.round()), (State::Drafted, 4));
}

#[test]
fn a_check_that_looked_at_nothing_or_met_a_dead_link_fails() {
    let good = verdict("one", 0);
    assert!(good.passed());
    assert!(!Verdict {
        claims_checked: 0,
        ..good.clone()
    }
    .passed());
    assert!(!Verdict {
        dead_links: 1,
        ..good
    }
    .passed());
}

#[test]
fn a_repeated_job_changes_nothing() {
    let mut a = drafted();
    assert_eq!(
        a.submit_draft(RESEARCHER, 1, draft("again"), &on()),
        Err(HandoffError::WrongState(State::Drafted))
    );
    a.record_verdict(CHECKER, 1, verdict("one", 1), &on())
        .unwrap();
    // The job of round 1 runs again while round 2 waits for its draft.
    let before = a.clone();
    assert_eq!(
        a.submit_draft(RESEARCHER, 1, draft("again"), &on()),
        Err(HandoffError::WrongRound { current: 2, got: 1 })
    );
    assert_eq!(a, before);
}

#[test]
fn a_topic_for_a_person_stops_at_the_start_and_before_the_proposal() {
    let a = Assignment::new("topic", TopicCheck::NeedsPerson, EDITOR, &on()).unwrap();
    assert_eq!(a.state(), State::Stopped(StopReason::Topic));
    let mut a = checked();
    a.propose(EDITOR, 1, TopicCheck::NeedsPerson, &on())
        .unwrap();
    assert_eq!(a.state(), State::Stopped(StopReason::Topic));
}

#[test]
fn the_daily_limit_holds_and_the_proposal_stays() {
    let mut a = proposed();
    let hash = draft("one").text_hash();
    assert_eq!(
        a.approve(PERSON, &hash, 1, &on()).unwrap_err(),
        HandoffError::DailyLimit(1)
    );
    assert_eq!(a.state(), State::Proposed);
    a.approve(PERSON, &hash, 0, &on()).unwrap();
}

#[test]
fn switched_off_means_no_step_except_a_persons_rejection() {
    let off = Settings::default();
    let refused = Err(HandoffError::SwitchedOff);
    assert!(Assignment::new("topic", TopicCheck::Clear, PERSON, &off).is_err());
    assert_eq!(
        assigned().submit_draft(RESEARCHER, 1, draft("one"), &off),
        refused
    );
    assert_eq!(
        drafted().record_verdict(CHECKER, 1, verdict("one", 0), &off),
        refused
    );
    assert_eq!(
        checked().propose(EDITOR, 1, TopicCheck::Clear, &off),
        refused
    );
    assert_eq!(checked().edit(PERSON, draft("two"), &off), refused);
    assert_eq!(
        proposed()
            .approve(PERSON, &draft("one").text_hash(), 0, &off)
            .unwrap_err(),
        HandoffError::SwitchedOff
    );
    assert_eq!(
        assigned().reserve(Role::Researcher, 1, &off),
        Err(HandoffError::SwitchedOff)
    );
    assert_eq!(assigned().reject(EDITOR, &off), refused);
    assert!(assigned().reject(PERSON, &off).is_ok());
}

#[test]
fn reservations_keep_two_calls_at_once_under_the_limit() {
    let settings = Settings {
        post_cost_cap_micros: 100,
        ..on()
    };
    let mut a = assigned();
    assert_eq!(a.reserve(Role::Researcher, 60, &settings), Ok(true));
    a.settle(60, 40);
    assert_eq!(a.spent_micros(), 40);
    assert_eq!(a.reserve(Role::Researcher, 60, &settings), Ok(true));
    // 40 spent and 60 reserved: a second call at the same time is refused.
    assert_eq!(a.reserve(Role::Researcher, 1, &settings), Ok(false));
    assert_eq!(a.state(), State::Stopped(StopReason::Cost));
    // The first call still ends and is counted.
    a.settle(60, 55);
    assert_eq!(a.spent_micros(), 95);
}

#[test]
fn an_assignment_survives_storage() {
    for a in [assigned(), drafted(), checked(), proposed()] {
        let json = serde_json::to_string(&a).unwrap();
        assert_eq!(serde_json::from_str::<Assignment>(&json).unwrap(), a);
    }
}

#[test]
fn an_agent_that_is_switched_off_takes_no_step() {
    let without = |role| {
        let mut settings = on();
        settings.agents.remove(&role);
        settings
    };
    let refused = Err(HandoffError::SwitchedOff);
    let off = without(Role::Researcher);
    assert_eq!(
        assigned().submit_draft(RESEARCHER, 1, draft("one"), &off),
        refused
    );
    assert_eq!(
        assigned().reserve(Role::Researcher, 1, &off),
        Err(HandoffError::SwitchedOff)
    );
    let off = without(Role::FactChecker);
    assert_eq!(
        drafted().record_verdict(CHECKER, 1, verdict("one", 0), &off),
        refused
    );
    let off = without(Role::Editor);
    assert!(Assignment::new("topic", TopicCheck::Clear, EDITOR, &off).is_err());
    assert_eq!(
        checked().propose(EDITOR, 1, TopicCheck::Clear, &off),
        refused
    );
    assert_eq!(checked().edit(EDITOR, draft("two"), &off), refused);
    assert_eq!(checked().reject(EDITOR, &off), refused);
}

#[test]
fn settings_that_skipped_validation_cannot_lift_the_limits() {
    let settings = Settings {
        daily_posts: 99,
        revisions: u32::MAX,
        ..on()
    };
    let hash = draft("one").text_hash();
    assert_eq!(
        proposed().approve(PERSON, &hash, 3, &settings).unwrap_err(),
        HandoffError::DailyLimit(3)
    );
    assert!(proposed().approve(PERSON, &hash, 2, &settings).is_ok());

    let mut a = assigned();
    for round in 1..=4 {
        assert_eq!(a.state(), State::Assigned);
        a.submit_draft(RESEARCHER, round, draft("one"), &settings)
            .unwrap();
        a.record_verdict(CHECKER, round, verdict("one", 1), &settings)
            .unwrap();
    }
    assert_eq!(a.state(), State::Stopped(StopReason::FactCheck));

    let mut a = drafted();
    for _ in 0..3 {
        a.edit(EDITOR, draft("two"), &settings).unwrap();
    }
    assert_eq!(
        a.edit(EDITOR, draft("two"), &settings),
        Err(HandoffError::NoRevisionLeft)
    );
}

#[test]
fn a_draft_needs_a_title_a_body_and_sources() {
    let good = draft("one");
    let with_sources = |sources: &[&str]| Draft {
        sources: sources.iter().map(|s| (*s).into()).collect(),
        ..good.clone()
    };
    for bad in [
        Draft {
            title: " ".into(),
            ..good.clone()
        },
        Draft {
            body: "\n".into(),
            ..good.clone()
        },
        with_sources(&[]),
        with_sources(&["https://example.com/a", ""]),
    ] {
        let mut a = assigned();
        assert_eq!(
            a.submit_draft(RESEARCHER, 1, bad.clone(), &on()),
            Err(HandoffError::IncompleteDraft)
        );
        assert_eq!(a, assigned());
        let mut a = checked();
        assert_eq!(
            a.edit(PERSON, bad, &on()),
            Err(HandoffError::IncompleteDraft)
        );
        assert_eq!(a, checked());
    }
}

#[test]
fn a_claim_that_is_neither_verified_nor_failed_does_not_pass() {
    let open = Verdict {
        claims_verified: 4,
        ..verdict("one", 0)
    };
    assert!(!open.passed());
}

#[test]
fn only_the_agent_with_work_can_reserve() {
    for (a, working) in [
        (assigned(), &[Role::Researcher][..]),
        (drafted(), &[Role::Editor, Role::FactChecker][..]),
        (checked(), &[Role::Editor][..]),
        (proposed(), &[Role::Editor][..]),
    ] {
        for role in Role::ALL {
            let expected = if working.contains(&role) {
                Ok(true)
            } else {
                Err(HandoffError::NotAllowed(Actor::Agent(role)))
            };
            assert_eq!(a.clone().reserve(role, 1, &on()), expected);
        }
    }
}

#[test]
fn a_refused_reservation_does_not_discard_a_proposal() {
    let mut a = proposed();
    let before = a.clone();
    assert_eq!(a.reserve(Role::Editor, u64::MAX, &on()), Ok(false));
    assert_eq!(a, before);
    let mut a = checked();
    assert_eq!(a.reserve(Role::Editor, u64::MAX, &on()), Ok(false));
    assert_eq!(a.state(), State::Stopped(StopReason::Cost));
}

#[test]
fn the_manifest_never_asks_to_publish_or_to_fetch() {
    let manifest: toml::Table = toml::from_str(include_str!("../manifest.toml")).unwrap();
    for capability in manifest["capabilities"].as_array().unwrap() {
        let name = capability.as_str().unwrap();
        assert!(
            !name.starts_with("db:publish") && !name.starts_with("net:"),
            "{name}"
        );
    }
}
