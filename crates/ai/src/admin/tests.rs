#![allow(clippy::expect_used)]
use std::collections::VecDeque;

use super::*;
use crate::agent::tests::{NullSink, Scripted};

/// A site that hands out fixed rows and verdicts, and counts what it is asked.
#[derive(Default)]
pub(crate) struct FakeHost {
    pub(crate) posts: Vec<(i64, &'static str)>,
    pub(crate) note: Option<&'static str>,
    pub(crate) verdicts: Mutex<VecDeque<Verdict>>,
    pub(crate) checked: Mutex<Vec<Vec<Action>>>,
    pub(crate) searches: Mutex<Vec<String>>,
}

impl FakeHost {
    pub(crate) fn with_posts(posts: &[(i64, &'static str)]) -> Self {
        Self {
            posts: posts.to_vec(),
            ..Self::default()
        }
    }

    fn verdicts(self, verdicts: impl IntoIterator<Item = Verdict>) -> Self {
        *self.verdicts.lock().expect("lock") = verdicts.into_iter().collect();
        self
    }

    fn checks(&self) -> usize {
        self.checked.lock().expect("lock").len()
    }
}

impl AdminHost for FakeHost {
    async fn find_posts(&self, query: &PostQuery) -> Result<Found<FoundPost>, AppError> {
        self.searches
            .lock()
            .expect("lock")
            .push(format!("posts {query:?}"));
        Ok(Found {
            total: i64::try_from(self.posts.len()).expect("few rows"),
            rows: self
                .posts
                .iter()
                .skip(query.skip as usize)
                .map(|(id, title)| FoundPost {
                    id: *id,
                    title: (*title).to_owned(),
                    kind: "post".into(),
                    status: "draft".into(),
                    author: "Asha".into(),
                    date: "2026-12-01T09:00".into(),
                    pinned: false,
                })
                .collect(),
            note: None,
        })
    }

    async fn find_terms(&self, _: &TermQuery) -> Result<Found<FoundTerm>, AppError> {
        Ok(Found {
            total: 1,
            rows: vec![FoundTerm {
                id: 31,
                name: "Travel".into(),
                kind: Kind::Category,
                posts: 2,
            }],
            note: None,
        })
    }

    async fn find_comments(&self, _: &CommentQuery) -> Result<Found<FoundComment>, AppError> {
        Ok(Found {
            total: 0,
            rows: Vec::new(),
            note: self.note,
        })
    }

    async fn check(&self, steps: &[Action]) -> Result<Verdict, AppError> {
        self.checked.lock().expect("lock").push(steps.to_vec());
        Ok(self
            .verdicts
            .lock()
            .expect("lock")
            .pop_front()
            .unwrap_or(Verdict::Ready))
    }
}

pub(crate) fn request() -> AdminRequest {
    AdminRequest {
        request: "Make my two drafts public".into(),
        user_name: "Asha".into(),
        role: "editor".into(),
        now: "2026-12-23T12:00 Europe/Berlin".into(),
    }
}

/// A model reply that calls one tool.
fn call(tool: &str, input: &Value) -> String {
    json!({"thought": "", "tool": tool, "input": input, "reply": ""}).to_string()
}

fn trash(id: i64) -> Value {
    json!({"steps": [{"action": "trash", "posts": [id]}]})
}

async fn play(host: &FakeHost, replies: &[String]) -> Result<AdminOutcome, AppError> {
    let replies: Vec<&str> = replies.iter().map(String::as_str).collect();
    run(
        Harness::Vyasa,
        &Scripted::new(&replies),
        None,
        &NullSink,
        "scripted",
        &request(),
        host,
    )
    .await
}

/// Calls a tool that is expected to answer.
async fn told(toolbox: &mut AdminToolbox<'_, FakeHost>, tool: &str, input: Value) -> String {
    match toolbox
        .answer(tool, &input)
        .await
        .expect("the site answers")
    {
        Next::Tell(Ok(text) | Err(text)) => text,
        Next::End(outcome) => unreachable!("the run ended with {outcome:?}"),
    }
}

#[test]
fn the_run_has_only_the_six_tools() {
    let host = FakeHost::default();
    let names: Vec<_> = AdminToolbox::new(&host)
        .tools()
        .iter()
        .map(|tool| tool.name)
        .collect();
    assert_eq!(
        names,
        [
            "find_posts",
            "find_terms",
            "find_comments",
            "propose",
            "ask",
            "refuse"
        ]
    );
}

#[test]
fn the_schema_offers_exactly_the_actions_a_step_can_have() {
    for name in ACTION_NAMES {
        // Without fields, the error names what is missing, not the action.
        let bare = serde_json::from_value::<Action>(json!({"action": name}))
            .expect_err("every action needs a field")
            .to_string();
        assert!(bare.contains("missing field"), "{name}: {bare}");
        assert!(ACTIONS.contains(name), "the first message lists {name}");
    }
    let unknown = serde_json::from_value::<Action>(json!({"action": "delete_user"}))
        .expect_err("no such action")
        .to_string();
    let known = unknown.matches('`').count() / 2 - 1;
    assert_eq!(known, ACTION_NAMES.len(), "{unknown}");
    let schema = propose_tool(&json!({"type": "string"})).input_schema;
    let fields = schema["properties"]["steps"]["items"]["properties"]
        .as_object()
        .expect("fields");
    for field in [
        "posts", "comments", "terms", "term", "into", "name", "kind", "at",
    ] {
        assert!(fields.contains_key(field), "{field}");
    }
}

#[test]
fn an_empty_or_too_long_request_is_refused() {
    let with = |request: String| AdminRequest {
        request,
        ..self::request()
    };
    assert!(with("  \n".into()).validate().is_err());
    assert!(with("ä".repeat(MAX_REQUEST_CHARS)).validate().is_ok());
    assert!(with("ä".repeat(MAX_REQUEST_CHARS + 1)).validate().is_err());
}

#[test]
fn the_first_message_says_who_asks_what_and_when() {
    let task = request().task();
    for part in [
        "Make my two drafts public",
        "Asha",
        "editor",
        "2026-12-23T12:00 Europe/Berlin",
        "merge_terms",
    ] {
        assert!(task.contains(part), "{part}");
    }
}

#[tokio::test]
async fn steps_with_ids_the_run_looked_up_become_a_plan() {
    let host = FakeHost::with_posts(&[(7, "One"), (8, "Two")]);
    let out = play(
        &host,
        &[
            call("find_posts", &json!({"status": "draft"})),
            call(
                "propose",
                &json!({"steps": [{"action": "publish", "posts": [7, 8]}]}),
            ),
        ],
    )
    .await
    .expect("runs");
    assert_eq!(
        out,
        AdminOutcome::Plan(vec![Action::Publish { posts: vec![7, 8] }])
    );
    assert_eq!(host.checks(), 1);
}

#[tokio::test]
async fn steps_that_change_nothing_are_told_apart_from_a_plan() {
    let host = FakeHost::with_posts(&[(7, "One")]).verdicts([Verdict::Nothing]);
    let out = play(
        &host,
        &[call("find_posts", &json!({})), call("propose", &trash(7))],
    )
    .await
    .expect("runs");
    assert_eq!(
        out,
        AdminOutcome::Nothing(vec![Action::Trash { posts: vec![7] }])
    );
}

#[tokio::test]
async fn a_step_with_an_id_no_tool_gave_is_refused() {
    let host = FakeHost::with_posts(&[(7, "One")]);
    let out = play(
        &host,
        &[
            call("find_posts", &json!({})),
            call("propose", &trash(9)),
            call("propose", &trash(9)),
        ],
    )
    .await
    .expect("runs");
    assert!(matches!(out, AdminOutcome::Refused { .. }), "{out:?}");
    assert_eq!(host.checks(), 0, "such steps never reach the check");

    // The id of a post is no id of a term or a comment.
    for step in [
        json!({"action": "approve", "comments": [7]}),
        json!({"action": "rename_term", "term": {"id": 7}, "name": "x"}),
        json!({"action": "add_terms", "posts": [7], "terms": [{"id": 7}]}),
    ] {
        let mut toolbox = AdminToolbox::new(&host);
        told(&mut toolbox, "find_posts", json!({})).await;
        let answer = told(&mut toolbox, "propose", json!({"steps": [step]})).await;
        assert!(
            answer.contains(" 7 is not an id a find tool gave"),
            "{answer}"
        );
    }
    assert_eq!(host.checks(), 0);
}

#[tokio::test]
async fn steps_that_fail_the_check_go_back_once() {
    let no = |reason: &str| Verdict::Refused {
        right: false,
        reason: reason.into(),
    };
    let twice = [
        call("find_posts", &json!({})),
        call("propose", &trash(7)),
        call("propose", &trash(7)),
        call("propose", &trash(7)),
    ];
    let host = FakeHost::with_posts(&[(7, "One")]).verdicts([no("first"), no("second")]);
    let out = play(&host, &twice).await.expect("runs");
    assert_eq!(
        out,
        AdminOutcome::Refused {
            reason: "second".into()
        }
    );
    assert_eq!(host.checks(), 2);

    let host = FakeHost::with_posts(&[(7, "One")]).verdicts([no("first"), Verdict::Ready]);
    let out = play(&host, &twice).await.expect("runs");
    assert_eq!(
        out,
        AdminOutcome::Plan(vec![Action::Trash { posts: vec![7] }])
    );
}

#[tokio::test]
async fn a_missing_right_ends_the_run_as_a_refusal() {
    let host = FakeHost::with_posts(&[(7, "One")]).verdicts([Verdict::Refused {
        right: true,
        reason: "You may not do this.".into(),
    }]);
    let out = play(
        &host,
        &[
            call("find_posts", &json!({})),
            call("propose", &trash(7)),
            call("propose", &trash(7)),
        ],
    )
    .await
    .expect("runs");
    assert_eq!(
        out,
        AdminOutcome::Refused {
            reason: "You may not do this.".into()
        }
    );
    assert_eq!(host.checks(), 1, "the model gets no second try");
}

#[tokio::test]
async fn two_answers_are_not_accepted() {
    let host = FakeHost::with_posts(&[(7, "One")]);
    let out = play(
        &host,
        &[
            call("find_posts", &json!({})),
            call("refuse", &json!({"reason": "There is no such page."})),
            call("propose", &trash(7)),
        ],
    )
    .await
    .expect("runs");
    assert_eq!(
        out,
        AdminOutcome::Refused {
            reason: "There is no such page.".into()
        }
    );
    assert_eq!(host.checks(), 0, "nothing runs after the first answer");
}

#[tokio::test]
async fn a_question_has_two_to_five_readings() {
    let host = FakeHost::default();
    let mut toolbox = AdminToolbox::new(&host);
    for readings in [
        json!([]),
        json!(["one"]),
        json!(["a", "b", "c", "d", "e", "f"]),
    ] {
        let input = json!({"question": "Which?", "readings": readings});
        let answer = told(&mut toolbox, "ask", input).await;
        assert!(answer.contains("2 to 5"), "{answer}");
    }
    let out = play(
        &host,
        &[call(
            "ask",
            &json!({"question": " Which Anna? ", "readings": ["Anna B.", "Anna K."]}),
        )],
    )
    .await
    .expect("runs");
    assert_eq!(
        out,
        AdminOutcome::Question {
            question: "Which Anna?".into(),
            readings: vec!["Anna B.".into(), "Anna K.".into()],
        }
    );
}

#[tokio::test]
async fn a_run_without_an_answer_is_not_a_refusal() {
    let host = FakeHost::default();
    let done = play(&host, &[call("done", &json!({}))])
        .await
        .expect("runs");
    assert_eq!(done, AdminOutcome::Stopped);

    let turns = vec![call("find_posts", &json!({})); MAX_STEPS + 2];
    let capped = play(&host, &turns).await.expect("runs");
    assert_eq!(capped, AdminOutcome::Stopped);
    assert_eq!(host.searches.lock().expect("lock").len(), MAX_STEPS);

    // The provider goes away after the first turn.
    let host = FakeHost::with_posts(&[(7, "One")]);
    let gone = play(&host, &[call("find_posts", &json!({}))]).await;
    assert!(gone.is_err(), "{gone:?}");
}

#[tokio::test]
async fn find_gives_the_total_when_rows_are_cut() {
    let many: Vec<_> = (1..=130).map(|id| (id, "Short")).collect();
    let host = FakeHost::with_posts(&many);
    let mut toolbox = AdminToolbox::new(&host);
    let first = told(&mut toolbox, "find_posts", json!({})).await;
    let shown = first.lines().count() - 1;
    assert!((1..=MAX_ROWS).contains(&shown));
    assert_eq!(
        first.lines().next(),
        Some(format!("total 130, shown {shown}; for more, call again with skip {shown}").as_str())
    );
    assert_eq!(toolbox.posts.len(), shown, "only shown ids count");

    let last = told(&mut toolbox, "find_posts", json!({"skip": 129})).await;
    assert!(
        last.starts_with("total 130, shown 1 after the first 129\n"),
        "{last}"
    );
    assert!(toolbox.posts.contains(&130));
}

#[tokio::test]
async fn long_titles_never_cut_a_row_in_half() {
    let title: &'static str = "\"\n".repeat(200).leak();
    let many: Vec<_> = (0..60).map(|id| (900_000_000_000 + id, title)).collect();
    let host = FakeHost::with_posts(&many);
    let mut toolbox = AdminToolbox::new(&host);
    let answer = told(&mut toolbox, "find_posts", json!({})).await;
    assert!(answer.chars().count() < 6_000, "{}", answer.chars().count());
    let rows: Vec<Value> = answer
        .lines()
        .skip(1)
        .map(|line| serde_json::from_str(line).expect("a whole row"))
        .collect();
    assert_eq!(rows.len(), toolbox.posts.len());
    assert!(!rows.is_empty());
}

#[tokio::test]
async fn a_note_of_the_site_reaches_the_model() {
    let host = FakeHost {
        note: Some("this person may not moderate comments"),
        ..FakeHost::default()
    };
    let answer = told(
        &mut AdminToolbox::new(&host),
        "find_comments",
        json!({"status": "spam"}),
    )
    .await;
    assert_eq!(
        answer,
        "total 0, shown 0\nnote: this person may not moderate comments"
    );
}

#[tokio::test]
async fn a_field_that_does_not_exist_is_told_not_ignored() {
    let host = FakeHost::with_posts(&[(7, "One")]);
    let answer = told(
        &mut AdminToolbox::new(&host),
        "find_posts",
        json!({"category": "Travel"}),
    )
    .await;
    assert!(answer.contains("does not fit"), "{answer}");
    assert!(host.searches.lock().expect("lock").is_empty());
}
