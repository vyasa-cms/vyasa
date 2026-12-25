use serde_json::json;
use vyasa_ai::AiUsageSink;
use vyasa_core::ai_models::ProviderId;
use vyasa_db::repo::AiModelRow;

use super::*;

fn model(
    provider: ProviderId,
    name: &str,
    input: Option<f64>,
    output: Option<f64>,
) -> ResolvedModel {
    ResolvedModel {
        row: AiModelRow {
            id: 1,
            provider: provider.as_str().to_owned(),
            model: name.to_owned(),
            kind: "text".to_owned(),
            label: name.to_owned(),
            enabled: true,
            is_default: true,
            settings: json!({}),
            input_cost_per_mtok: input,
            output_cost_per_mtok: output,
            sort_order: 0,
            last_probe_ok: None,
            last_probe_detail: String::new(),
            last_probe_at: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        },
        provider,
        api_key: "k".to_owned(),
        base_url: "http://127.0.0.1:9".to_owned(),
    }
}

fn anthropic(name: &str, input: Option<f64>, output: Option<f64>) -> ResolvedModel {
    model(ProviderId::Anthropic, name, input, output)
}

fn names(run: &Run) -> (&str, Option<&str>) {
    (
        &run.first.model,
        run.strong.as_ref().map(|m| m.model.as_str()),
    )
}

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() < 1e-9
}

#[test]
fn a_model_without_a_price_does_not_run() {
    assert!(Run::from_chain(&[], true).is_none());
    assert!(Run::from_chain(&[anthropic("mystery", None, None)], true).is_none());
    // Half a price is none.
    assert!(Run::from_chain(&[anthropic("mystery", Some(1.0), None)], true).is_none());
    assert!(Run::from_chain(&[anthropic("mystery", Some(-1.0), Some(1.0))], true).is_none());
    assert!(Run::from_chain(&[anthropic("mystery", Some(f64::NAN), Some(1.0))], true).is_none());
    // A model someone runs at home costs nothing, and says so.
    assert!(Run::from_chain(&[anthropic("mystery", Some(0.0), Some(0.0))], true).is_some());
}

#[test]
fn the_built_in_price_counts_when_the_models_page_has_none() {
    let table = vyasa_ai::default_cost_table();
    let (name, cost) = table.iter().next().expect("a built-in price");
    let run = Run::from_chain(&[anthropic(name, None, None)], false).expect("a run");
    assert!(close(run.costs[name].output_per_mtok, cost.output_per_mtok));
}

#[test]
fn the_cheaper_model_goes_first_only_with_the_ladder_on() {
    let chain = [
        anthropic("main", Some(3.0), Some(15.0)),
        anthropic("small", Some(0.5), Some(2.0)),
    ];
    let run = Run::from_chain(&chain, true).expect("a run");
    assert_eq!(names(&run), ("small", Some("main")));
    let run = Run::from_chain(&chain, false).expect("a run");
    assert_eq!(names(&run), ("main", None));
}

#[test]
fn a_strong_model_without_a_price_is_left_out() {
    let chain = [
        anthropic("main", Some(3.0), None),
        anthropic("small", Some(0.5), Some(2.0)),
    ];
    let run = Run::from_chain(&chain, true).expect("a run");
    assert_eq!(names(&run), ("small", None));
}

#[test]
fn one_name_at_two_providers_costs_the_dearer_price() {
    let chain = [
        anthropic("same", Some(3.0), Some(15.0)),
        model(ProviderId::OpenAi, "same", Some(0.5), Some(20.0)),
    ];
    let run = Run::from_chain(&chain, true).expect("a run");
    let cost = run.costs["same"];
    assert!(close(cost.input_per_mtok, 3.0) && close(cost.output_per_mtok, 20.0));
}

#[test]
fn a_call_without_usage_counts_at_the_most_it_can_have_cost() {
    let chain = [
        anthropic("main", Some(3.0), Some(15.0)),
        anthropic("small", Some(0.5), Some(2.0)),
    ];
    let run = Run::from_chain(&chain, true).expect("a run");
    let row = run.unreported();
    assert_eq!(row.model, "main");
    assert_eq!(row.prompt, UNREPORTED_PROMPT);
    let most = f64::from(run.first.max_tokens) * 15.0 / 1_000_000.0 + 0.15;
    assert!(close(row.cost, most), "{} is not {most}", row.cost);
}

#[test]
fn a_run_that_panicked_keeps_its_rows_and_adds_an_estimate() {
    let run = Run::from_chain(&[anthropic("main", Some(3.0), Some(15.0))], false).expect("a run");
    let usage = || {
        let usage = Usage::new(run.costs.clone());
        let billed = Billed {
            prompt: 1_000,
            completion: 100,
            ..Billed::default()
        };
        usage.log_billed("anthropic", "main", PURPOSE, billed, false);
        usage
    };
    // Four calls and one of the strong model: one is known, four are not.
    let rows = run.rows::<()>(usage(), None);
    assert_eq!(rows.len(), 5);
    assert_eq!((rows[0].prompt, rows[0].completion), (1_000, 100));
    assert!(rows[1..].iter().all(|row| *row == run.unreported()));

    let reply = Reply {
        outcome: Outcome::<()>::Unavailable(Unavailable::Provider),
        results: Vec::new(),
        calls: 3,
        billed: 1,
    };
    assert_eq!(run.rows(usage(), Some(&reply)).len(), 3);
}

#[test]
fn a_reply_is_one_row_with_its_price() {
    let cost = ModelCost {
        input_per_mtok: 10.0,
        output_per_mtok: 100.0,
    };
    let usage = Usage::new(HashMap::from([("known".to_owned(), cost)]));
    let billed = Billed {
        prompt: 1_000,
        completion: 100,
        ..Billed::default()
    };
    usage.log_billed("anthropic", "known", PURPOSE, billed, false);
    // A name the run does not know is priced as its dearest model, not free.
    usage.log_billed("anthropic", "other", PURPOSE, billed, true);
    usage.log_failure("anthropic", "known", PURPOSE, "refused");
    let rows = usage.into_rows();
    assert_eq!(rows.len(), 2);
    for row in rows {
        assert_eq!((row.prompt, row.completion), (1_000, 100));
        assert!(close(row.cost, 0.02), "{}", row.cost);
    }
}

#[test]
fn only_a_page_of_this_site_asks() {
    let from = |pairs: &[(&str, &str)]| {
        let mut headers = HeaderMap::new();
        for (name, value) in pairs {
            headers.insert(
                axum::http::HeaderName::try_from(*name).expect("name"),
                HeaderValue::from_str(value).expect("value"),
            );
        }
        from_this_site(&headers)
    };
    assert!(from(&[("host", "a.example")]));
    assert!(from(&[
        ("host", "a.example"),
        ("origin", "https://a.example")
    ]));
    assert!(!from(&[
        ("host", "a.example"),
        ("origin", "https://b.example")
    ]));
    assert!(!from(&[("host", "a.example"), ("origin", "null")]));
    assert!(!from(&[("origin", "https://a.example")]));
}

#[test]
fn a_day_starts_at_midnight_utc() {
    let now = "2026-12-31T23:59:59Z".parse().expect("time");
    assert_eq!(day_start(now).to_rfc3339(), "2026-12-31T00:00:00+00:00");
}

#[test]
fn a_paused_answer_says_so_without_an_amount() {
    let page = Source {
        page: PageRef::Entry(1),
        title: "T".to_owned(),
        url: "/t".to_owned(),
        version: None,
    };
    let reply = respond(Outcome::Unavailable(Unavailable::NoModel), vec![page], true);
    assert_eq!(
        reply.text,
        "Answers are paused for now. These pages may help."
    );
    assert_eq!(reply.results[0].path, "/t");
    let reply = respond(
        Outcome::Unavailable(Unavailable::NoModel),
        Vec::new(),
        false,
    );
    assert_eq!(reply.text, "There is no answer right now.");
}

#[test]
fn an_address_has_its_questions_for_the_day() {
    // The limits of the server, with a minute that lets the day fill up.
    let limits = rate_limit::DEFAULT_LIMITS
        .into_iter()
        .map(|(bucket, max, window)| match bucket {
            rate_limit::ASK_SITE => (bucket, 1_000, window),
            _ => (bucket, max, window),
        })
        .collect();
    let limiter = rate_limit::RateLimiter::new(limits);
    for i in 0..30 {
        assert!(over_a_limit(&limiter, "198.51.100.1").is_none(), "{i}");
    }
    let refusal = over_a_limit(&limiter, "198.51.100.1").unwrap();
    assert_eq!(refusal.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(over_a_limit(&limiter, "198.51.100.2").is_none());
}

#[test]
fn the_limit_of_a_day_says_when_it_is_over() {
    // A "day" of a minute, so that what is left is not a whole day.
    let limits = vec![
        (rate_limit::ASK_SITE, 9, 60),
        (rate_limit::ASK_SITE_DAY, 1, 60),
    ];
    let limiter = rate_limit::RateLimiter::new(limits);
    assert!(over_a_limit(&limiter, "198.51.100.1").is_none());
    let refusal = over_a_limit(&limiter, "198.51.100.1").unwrap();
    let wait: u64 = refusal.headers()[header::RETRY_AFTER]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!((1..=60).contains(&wait), "{wait}");

    let header = |wait| too_many_today(wait).headers()[header::RETRY_AFTER].clone();
    assert_eq!(header(Duration::from_millis(41_200)), "42");
    assert_eq!(header(Duration::ZERO), "1");
}

#[tokio::test]
async fn a_run_that_panics_gives_nothing_and_goes_no_further() {
    assert_eq!(unless_it_panics(async { 1 }).await, Some(1));
    let panics = async {
        tokio::task::yield_now().await;
        panic!("in the run");
    };
    assert_eq!(unless_it_panics::<()>(panics).await, None);
}
