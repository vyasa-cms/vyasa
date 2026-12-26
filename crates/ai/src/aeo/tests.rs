use super::*;

const ANSWER: &str = "Bake the loaf at 230 degrees for 35 minutes in a covered pot, then take \
the lid off and bake it for 10 minutes more so that the crust turns dark brown and the inside \
stays soft, and let it cool on a rack before you cut the first slice.";
const LINE: &str = "How to bake a loaf in a covered pot: oven heat, time, resting and storage.";

fn para(text: &str) -> Value {
    json!({"kind": "paragraph", "attrs": {"text": text}})
}

fn document(blocks: Value) -> BlockDocument {
    let mut document = json!({"schema_version": 1});
    document["blocks"] = blocks;
    BlockDocument::from_json(document).expect("test blocks")
}

fn request(blocks: Value) -> AeoRequest {
    AeoRequest {
        site_name: "Kitchen Notes".into(),
        site_description: String::new(),
        title: "How long to bake a loaf of bread".into(),
        content: document(blocks),
        meta: json!({"seo_title": "Bread"}),
        has_faq: false,
        request: None,
    }
}

fn post() -> Value {
    json!([
        para(
            "Heat the oven to 230 degrees. Bake the loaf in a covered pot for 35 minutes, \
             then for 10 minutes without the lid."
        ),
        para("Let the bread cool on a rack for 2 hours before you cut it."),
        para("Keep it in a paper bag for 3 days, or freeze it in slices."),
    ])
}

async fn call(toolbox: &mut AeoToolbox<'_>, tool: &str, input: Value) -> Result<String, String> {
    toolbox.call(tool, &input).await
}

async fn answer(toolbox: &mut AeoToolbox<'_>) -> Result<String, String> {
    call(
        toolbox,
        "set_answer",
        json!({"text": ANSWER, "blocks": [1, 2]}),
    )
    .await
}

async fn question(toolbox: &mut AeoToolbox<'_>, n: usize) -> Result<String, String> {
    let (question, answer, block) = match n {
        1 => (
            "How hot should the oven be?",
            "Heat the oven to 230 degrees before the loaf goes in the pot.",
            1,
        ),
        2 => (
            "How long should the bread cool?",
            "Let the bread cool on a rack for 2 hours before you cut it.",
            2,
        ),
        _ => (
            "How long does the bread keep?",
            "It keeps for 3 days in a paper bag, or longer when frozen in slices.",
            3,
        ),
    };
    let input = json!({"question": question, "answer": answer, "block": block});
    call(toolbox, "add_question", input).await
}

async fn leave(
    toolbox: &mut AeoToolbox<'_>,
    part: &str,
    case: &str,
    reason: &str,
) -> Result<String, String> {
    call(
        toolbox,
        "leave",
        json!({"part": part, "case": case, "reason": reason}),
    )
    .await
}

fn changed(toolbox: AeoToolbox<'_>) -> (AeoChange, Vec<String>) {
    match toolbox.finish() {
        (AeoOutcome::Changed(change), left) => (*change, left),
        other => panic!("nothing proposed: {other:?}"),
    }
}

#[tokio::test]
async fn all_three_parts_become_one_change_and_keep_the_post() {
    let request = request(post());
    let mut toolbox = AeoToolbox::new(&request);
    answer(&mut toolbox).await.expect("answer");
    for n in 1..=3 {
        question(&mut toolbox, n).await.expect("question");
    }
    call(
        &mut toolbox,
        "set_llms_text",
        json!({"text": LINE, "blocks": [3, 1, 3]}),
    )
    .await
    .expect("line");
    assert_eq!((toolbox.total_ops, toolbox.valid_ops), (5, 5));

    let (change, left) = changed(toolbox);
    assert!(left.is_empty(), "{left:?}");
    let blocks = &change.content.blocks;
    assert_eq!(blocks.len(), 5);
    assert_eq!(blocks[0], paragraph(ANSWER));
    assert_eq!(blocks[1..4], request.content.blocks[..]);
    assert_eq!(blocks[4].attrs, json!({"role": "faq"}));
    assert_eq!(blocks[4].children.len(), 4);
    assert_eq!(
        change.meta,
        json!({"seo_title": "Bread", "llms_text": LINE})
    );
    assert_eq!(change.entry_text.expect("line").blocks, [1, 3]);
    assert_eq!(change.questions[2].block, 3);
}

#[tokio::test]
async fn a_text_that_fails_a_check_goes_back_to_the_model() {
    let request = request(post());
    let mut toolbox = AeoToolbox::new(&request);
    let short = json!({"text": "Bake it for 45 minutes.", "blocks": [1]});
    assert!(call(&mut toolbox, "set_answer", short).await.is_err());
    // The number stands in block 1, not in the block that was named.
    let elsewhere = json!({
        "question": "How hot should the oven be?",
        "answer": "Heat the oven to 230 degrees before the loaf goes in the pot.",
        "block": 2
    });
    let why = call(&mut toolbox, "add_question", elsewhere)
        .await
        .expect_err("wrong block");
    assert!(why.contains("230"), "{why}");
    assert_eq!((toolbox.total_ops, toolbox.valid_ops), (2, 0));
    let (outcome, left) = toolbox.finish();
    assert_eq!(outcome, AeoOutcome::Nothing);
    assert_eq!(left.len(), 3);
    assert!(left[0].starts_with("Direct answer: no text passed the checks"));
    assert!(left[1].contains("230"), "{left:?}");
    assert_eq!(left[2], "Line for llms.txt: the run ended without it");
}

#[tokio::test]
async fn block_numbers_count_from_one_and_must_exist() {
    let request = request(post());
    let mut toolbox = AeoToolbox::new(&request);
    for blocks in [json!([0]), json!([4]), json!([]), json!(["1"]), json!(1)] {
        let input = json!({"text": ANSWER, "blocks": blocks});
        assert!(
            call(&mut toolbox, "set_answer", input).await.is_err(),
            "{blocks}"
        );
    }
    let input = json!({
        "question": "How long should the bread cool?",
        "answer": "Let the bread cool on a rack for 2 hours before you cut it.",
        "block": 9
    });
    let why = call(&mut toolbox, "add_question", input)
        .await
        .expect_err("no such block");
    assert!(why.contains("block must be the number"), "{why}");
}

#[tokio::test]
async fn fewer_than_three_questions_are_dropped_and_named() {
    let request = request(post());
    let mut toolbox = AeoToolbox::new(&request);
    answer(&mut toolbox).await.expect("answer");
    question(&mut toolbox, 1).await.expect("question");
    question(&mut toolbox, 2).await.expect("question");
    let (change, left) = changed(toolbox);
    assert!(change.questions.is_empty());
    assert_eq!(change.content.blocks.len(), 4);
    assert_eq!(change.meta, request.meta);
    assert!(left[0].contains("only 2 of the 3 questions"), "{left:?}");
}

#[tokio::test]
async fn the_same_question_again_replaces_its_answer() {
    let request = request(post());
    let mut toolbox = AeoToolbox::new(&request);
    question(&mut toolbox, 1).await.expect("question");
    let again = json!({
        "question": "how hot should the oven be?",
        "answer": "Set the oven to 230 degrees and wait until it is hot.",
        "block": 1
    });
    call(&mut toolbox, "add_question", again)
        .await
        .expect("replaced");
    assert_eq!(toolbox.questions.len(), 1);
    assert!(toolbox.questions[0].answer.starts_with("Set the oven"));
}

#[tokio::test]
async fn a_sixth_question_is_refused() {
    let request = request(post());
    let mut toolbox = AeoToolbox::new(&request);
    for n in 0..6 {
        let words = ["cool", "rest", "wait", "stand", "sit", "stay"][n];
        let input = json!({
            "question": format!("How long should the bread {words}?"),
            "answer": "Let the bread cool on a rack for 2 hours before you cut it.",
            "block": 2
        });
        assert_eq!(
            call(&mut toolbox, "add_question", input).await.is_ok(),
            n < 5
        );
    }
}

#[tokio::test]
async fn a_post_that_does_not_answer_its_title_gets_no_proposal() {
    let request = request(post());
    let mut toolbox = AeoToolbox::new(&request);
    for n in 1..=3 {
        question(&mut toolbox, n).await.expect("question");
    }
    leave(&mut toolbox, "answer", "not_in_post", "It gives no time.")
        .await
        .expect("noted");
    let reason = "It gives no time.".to_owned();
    assert_eq!(
        toolbox.finish(),
        (AeoOutcome::NoAnswer { reason }, Vec::new())
    );
}

#[tokio::test]
async fn an_answer_takes_back_an_earlier_leave() {
    let request = request(post());
    let mut toolbox = AeoToolbox::new(&request);
    leave(&mut toolbox, "answer", "not_in_post", "It gives no time.")
        .await
        .expect("noted");
    answer(&mut toolbox).await.expect("answer");
    assert!(changed(toolbox).0.answer.is_some());
}

#[tokio::test]
async fn already_there_is_checked_against_the_post() {
    let request = request(post());
    let mut toolbox = AeoToolbox::new(&request);
    for part in ["answer", "faq", "llms_text"] {
        assert!(leave(&mut toolbox, part, "already_there", "It is there.")
            .await
            .is_err());
    }
    assert!(leave(&mut toolbox, "title", "not_in_post", "No.")
        .await
        .is_err());
    assert!(leave(&mut toolbox, "faq", "maybe", "No.").await.is_err());
    assert!(leave(&mut toolbox, "faq", "not_in_post", " ")
        .await
        .is_err());
}

#[tokio::test]
async fn a_post_with_both_parts_needs_no_change() {
    let mut request = request(json!([para(ANSWER), para("Let it cool for 2 hours.")]));
    request.has_faq = true;
    let mut toolbox = AeoToolbox::new(&request);
    assert!(question(&mut toolbox, 2).await.is_err());
    // A line alone is no reason for a proposal.
    call(
        &mut toolbox,
        "set_llms_text",
        json!({"text": LINE, "blocks": [1]}),
    )
    .await
    .expect("line");
    let reason = "Block 1 answers it.".to_owned();
    leave(&mut toolbox, "answer", "already_there", &reason)
        .await
        .expect("noted");
    assert_eq!(
        toolbox.finish(),
        (AeoOutcome::NoChange { reason }, Vec::new())
    );
}

#[tokio::test]
async fn an_existing_line_is_never_replaced() {
    let mut request = request(post());
    request.meta = json!({"llms_text": "Our own line."});
    let mut toolbox = AeoToolbox::new(&request);
    let input = json!({"text": LINE, "blocks": [1]});
    assert!(call(&mut toolbox, "set_llms_text", input).await.is_err());
    answer(&mut toolbox).await.expect("answer");
    let (change, left) = changed(toolbox);
    assert_eq!(change.meta, request.meta);
    assert_eq!(left.len(), 1, "only the questions are missing: {left:?}");
}

#[tokio::test]
async fn texts_are_stored_as_text_and_tags_are_refused() {
    let request = request(json!([para(
        "Mix flour &amp; water, then let the dough rest for 2 hours in a bowl."
    )]));
    let mut toolbox = AeoToolbox::new(&request);
    let ask = |answer: &str| json!({"question": "How long should the dough rest?", "answer": answer, "block": 1});
    let tagged = ask("Mix flour and water, then let the <b>dough</b> rest for 2 hours.");
    let why = call(&mut toolbox, "add_question", tagged)
        .await
        .expect_err("a tag in the answer");
    assert!(why.contains("answer must be plain text"), "{why}");
    let mut tagged = ask("Mix flour and water, then let the dough rest for 2 hours.");
    tagged["question"] = json!("How long should the <i>dough</i> rest?");
    assert!(call(&mut toolbox, "add_question", tagged).await.is_err());
    let tagged = json!({"text": "Let the <b>dough</b> rest for 2 hours.", "blocks": [1]});
    for tool in ["set_answer", "set_llms_text"] {
        let why = call(&mut toolbox, tool, tagged.clone())
            .await
            .expect_err("a tag in the text");
        assert!(why.contains("text must be plain text"), "{tool}: {why}");
    }
    let plain = ask("Mix flour & water, then let the dough rest for 2 hours.");
    call(&mut toolbox, "add_question", plain)
        .await
        .expect("question");
    let group = faq_group(&toolbox.questions);
    assert_eq!(
        group.children[1].children[0].attrs["text"],
        "Mix flour &amp; water, then let the dough rest for 2 hours."
    );
}

#[test]
fn a_request_no_run_could_answer_is_refused() {
    let mut long = request(post());
    long.request = Some("a".repeat(MAX_REQUEST_CHARS + 1));
    assert!(long.validate().is_err());
    assert!(request(json!([])).validate().is_err());
    assert!(
        request(json!([para("パンは二百三十度のオーブンで焼きます。")]))
            .validate()
            .is_err()
    );
    assert!(request(post()).validate().is_ok());
}

#[test]
fn the_task_numbers_the_blocks_and_hides_plugin_data() {
    let mut request = request(json!([
        para("Heat the oven."),
        {"kind": "acme/map", "attrs": {"text": "hidden-token"}},
    ]));
    request.request = Some(" Keep it simple. ".into());
    let task = request.task();
    assert!(task.contains("[1] paragraph\n    Heat the oven."), "{task}");
    assert!(task.contains("[2] acme/map"), "{task}");
    assert!(!task.contains("hidden-token"), "{task}");
    assert!(task.ends_with("The writer also says: Keep it simple."));
}
