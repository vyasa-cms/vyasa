//! The model ladder Theme Studio runs by default: a first run on the
//! registry's cheaper model, and a second from the unchanged draft on the
//! default (stronger) one only when the first's result fails the site's own
//! rules or changes nothing without saying the site already does it.
//!
//! The rungs come from the registry's chain for the job's kind: the strong
//! rung is the chain's first model (the default), the cheap rung the
//! enabled model whose input price is lowest and below the default's. A
//! chain with one model, or no cheaper priced one, runs as before (no
//! ladder). The `ai_ladder` option turns the ladder off. Sarathi phase B,
//! PB4.

use serde_json::Value;

use crate::agent::AgentOutcome;
use crate::theme_studio::{NoChange, NoChangeKind};

/// The option that turns the ladder off.
pub const OPTION_KEY: &str = "ai_ladder";

/// Whether the ladder is on: unless the option is set to `false`.
#[must_use]
pub fn enabled(value: Option<&Value>) -> bool {
    value.and_then(Value::as_bool).unwrap_or(true)
}

/// The cheap rung's index in `input_costs` (the chain's models' input
/// prices per million tokens, the strong rung first): the lowest known
/// price strictly below the first model's. `None` when the chain has one
/// model, the first's price is unknown, or none is cheaper.
#[must_use]
pub fn cheap_rung(input_costs: &[Option<f64>]) -> Option<usize> {
    let strong = (*input_costs.first()?)?;
    input_costs
        .iter()
        .enumerate()
        .skip(1)
        .filter_map(|(i, c)| c.filter(|c| c.is_finite() && *c < strong).map(|c| (i, c)))
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(i, _)| i)
}

/// Whether the first rung's run goes up to the strong rung: it failed, it
/// stopped on its limits, its edits leave a draft that breaks a site rule
/// (`site_failure`), or it changed nothing without declaring the request
/// already met.
#[must_use]
pub fn escalates(
    outcome: Option<&AgentOutcome>,
    edited: bool,
    site_failure: bool,
    no_change: Option<&NoChange>,
) -> bool {
    let Some(outcome) = outcome else {
        return true;
    };
    if outcome.ran_out {
        return true;
    }
    if edited {
        return site_failure;
    }
    !matches!(
        no_change,
        Some(NoChange {
            kind: NoChangeKind::AlreadyMet,
            ..
        })
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn done() -> AgentOutcome {
        AgentOutcome {
            reply: "Done.".into(),
            steps: Vec::new(),
            ran_out: false,
        }
    }

    #[test]
    fn the_option_turns_it_off_only_when_false() {
        assert!(enabled(None));
        assert!(enabled(Some(&Value::Bool(true))));
        assert!(enabled(Some(&Value::String("yes".into()))));
        assert!(!enabled(Some(&Value::Bool(false))));
    }

    #[test]
    fn the_cheap_rung_is_the_lowest_price_below_the_default() {
        assert_eq!(cheap_rung(&[Some(3.0), Some(0.8), Some(1.0)]), Some(1));
        assert_eq!(cheap_rung(&[Some(3.0), None, Some(1.0)]), Some(2));
        assert_eq!(cheap_rung(&[Some(3.0)]), None);
        assert_eq!(cheap_rung(&[]), None);
        assert_eq!(cheap_rung(&[None, Some(0.8)]), None);
        assert_eq!(cheap_rung(&[Some(0.8), Some(3.0), Some(0.8)]), None);
        assert_eq!(cheap_rung(&[Some(3.0), Some(f64::NAN)]), None);
    }

    #[test]
    fn a_rung_escalates_on_failure_a_broken_rule_or_an_unexplained_no_op() {
        let met = NoChange {
            kind: NoChangeKind::AlreadyMet,
            reason: "It is already blue.".into(),
        };
        let declined = NoChange {
            kind: NoChangeKind::Declined,
            reason: "No.".into(),
        };
        let out = done();
        assert!(escalates(None, false, false, None));
        assert!(escalates(
            Some(&AgentOutcome {
                ran_out: true,
                ..done()
            }),
            true,
            false,
            None
        ));
        assert!(!escalates(Some(&out), true, false, None));
        assert!(escalates(Some(&out), true, true, None));
        assert!(!escalates(Some(&out), false, false, Some(&met)));
        assert!(escalates(Some(&out), false, false, Some(&declined)));
        assert!(escalates(Some(&out), false, false, None));
    }
}
