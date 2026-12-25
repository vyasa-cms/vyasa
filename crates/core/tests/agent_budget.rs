//! The switch and the caps of agent accounts.

#![allow(clippy::unwrap_used, clippy::float_cmp)]

use sqlx::PgPool;
use vyasa_core::agents::{AgentBudget, AgentRuns, Call, Gate, Reserved, StopReason, Tokens};
use vyasa_testkit::TestDb;

const PERSON: i64 = 1;
const AGENT: i64 = 2;

/// An enabled agent with a 1 USD cap on a site with a 10 USD cap, and a
/// model at 1 USD per Mtok in, 2 out.
async fn seed(pool: &PgPool) {
    for sql in [
        "INSERT INTO users (id, email, username, display_name, role) VALUES (1, 'p@x.test', 'p', 'P', 'admin')",
        "INSERT INTO users (id, email, username, display_name, role, account_kind) \
         VALUES (2, 'a@agents.invalid', 'a', 'A', 'subscriber', 'agent')",
        "INSERT INTO agent_accounts (user_id, responsible_user_id, enabled, daily_cap_usd) \
         VALUES (2, 1, true, 1)",
        "INSERT INTO options (key, value) VALUES ('agents_daily_cost_cap_usd', '10')",
        "INSERT INTO ai_providers (provider) VALUES ('openai')",
        "INSERT INTO ai_models (id, provider, model, kind, label, input_cost_per_mtok, \
         output_cost_per_mtok) VALUES (1, 'openai', 'm', 'text', 'M', 1, 2)",
    ] {
        sqlx::query(sql).execute(pool).await.unwrap();
    }
}

fn call(run_id: i64, prompt: u32) -> Call<'static> {
    Call {
        agent_user_id: AGENT,
        run_id,
        provider: "openai",
        model: "m",
        purpose: "test",
        max_prompt_tokens: prompt,
        max_output_tokens: 0,
    }
}

async fn spent(pool: &PgPool) -> f64 {
    sqlx::query_scalar("SELECT COALESCE(SUM(cost_usd), 0)::float8 FROM ai_logs")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn every_switch_stops_the_agent() {
    let db = TestDb::new().await;
    seed(db.pool()).await;
    let budget = AgentBudget::new(db.pool().clone());
    assert_eq!(budget.may_go_on(AGENT).await.unwrap(), Gate::Go);
    assert_eq!(
        budget.may_go_on(PERSON).await.unwrap(),
        Gate::Stop(StopReason::NotAnAgent)
    );
    for (sql, undo, reason) in [
        (
            "UPDATE agent_accounts SET enabled = false",
            "UPDATE agent_accounts SET enabled = true",
            StopReason::AgentOff,
        ),
        (
            "UPDATE users SET suspended_at = now() WHERE id = 1",
            "UPDATE users SET suspended_at = NULL WHERE id = 1",
            StopReason::NoResponsiblePerson,
        ),
        (
            "INSERT INTO options (key, value) VALUES ('agents_global_paused', 'true')",
            "DELETE FROM options WHERE key = 'agents_global_paused'",
            StopReason::SiteOff,
        ),
        (
            "UPDATE options SET value = '0' WHERE key = 'agents_daily_cost_cap_usd'",
            "UPDATE options SET value = '10' WHERE key = 'agents_daily_cost_cap_usd'",
            StopReason::SiteCap,
        ),
        (
            "UPDATE options SET value = 'null' WHERE key = 'agents_daily_cost_cap_usd'",
            "UPDATE options SET value = '10' WHERE key = 'agents_daily_cost_cap_usd'",
            StopReason::SiteCap,
        ),
        (
            "UPDATE agent_accounts SET daily_cap_usd = 0",
            "UPDATE agent_accounts SET daily_cap_usd = 1",
            StopReason::AgentCap,
        ),
    ] {
        sqlx::query(sql).execute(db.pool()).await.unwrap();
        assert_eq!(budget.may_go_on(AGENT).await.unwrap(), Gate::Stop(reason));
        assert_eq!(
            budget.reserve(&call(1, 1)).await.unwrap(),
            Reserved::Refused(reason)
        );
        sqlx::query(undo).execute(db.pool()).await.unwrap();
    }
    assert_eq!(spent(db.pool()).await, 0.0);
}

#[tokio::test]
async fn parallel_runs_cannot_pass_the_cap() {
    let db = TestDb::new().await;
    seed(db.pool()).await;
    let budget = AgentBudget::new(db.pool().clone());
    // Each call holds 0.4 USD: two fit under 1 USD.
    let one = call(1, 400_000);
    let (a, b, c) = tokio::join!(
        budget.reserve(&one),
        budget.reserve(&one),
        budget.reserve(&one)
    );
    let answers = [a.unwrap(), b.unwrap(), c.unwrap()];
    let held = answers
        .iter()
        .filter(|r| matches!(r, Reserved::Held(_)))
        .count();
    assert_eq!(held, 2);
    assert!(answers.contains(&Reserved::Refused(StopReason::AgentCap)));
}

#[tokio::test]
async fn settle_writes_the_bill_once() {
    let db = TestDb::new().await;
    seed(db.pool()).await;
    let budget = AgentBudget::new(db.pool().clone());
    let run = AgentRuns::new(db.pool().clone())
        .allocate(AGENT)
        .await
        .unwrap();
    let Reserved::Held(hold) = budget.reserve(&call(run, 500_000)).await.unwrap() else {
        panic!("refused");
    };
    assert_eq!(hold.held_usd, 0.5);
    // A price edit does not change a call already reserved.
    sqlx::query("UPDATE ai_models SET input_cost_per_mtok = 9, output_cost_per_mtok = 9")
        .execute(db.pool())
        .await
        .unwrap();
    let billed = Tokens {
        prompt: 100_000,
        completion: 50_000,
        ..Tokens::default()
    };
    budget.settle(hold.id, billed).await.unwrap();
    assert_eq!(spent(db.pool()).await, 0.2);
    budget.settle(hold.id, Tokens::default()).await.unwrap();
    assert_eq!(spent(db.pool()).await, 0.2);
}

#[tokio::test]
async fn a_model_without_a_price_is_refused() {
    let db = TestDb::new().await;
    seed(db.pool()).await;
    sqlx::query("UPDATE ai_models SET output_cost_per_mtok = NULL")
        .execute(db.pool())
        .await
        .unwrap();
    let budget = AgentBudget::new(db.pool().clone());
    assert_eq!(
        budget.reserve(&call(1, 1)).await.unwrap(),
        Reserved::Refused(StopReason::UnpricedModel)
    );
}
