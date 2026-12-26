//! Usage/cost accounting traits + helpers.

use std::hash::BuildHasher;

use super::provider::{compute_cost, Usage};

/// Where usage rows land. Implemented over the ai_logs repository in api;
/// tests use an in-memory recorder.
pub trait AiUsageSink: Send + Sync {
    /// Records a successful structured completion (cost computed from the
    /// provider's cost table).
    fn log_success(
        &self,
        provider: &str,
        model: &str,
        purpose: &str,
        prompt_tokens: u32,
        completion_tokens: u32,
    );

    /// How much of the prompt of the success or spend just logged was
    /// written to and read from the provider's prompt cache (both are part of its prompt
    /// tokens). Default is to ignore: only a recorder that prices the cache
    /// apart needs it.
    fn log_cache(&self, _provider: &str, _model: &str, _purpose: &str, _written: u32, _read: u32) {}

    /// Records one billed reply with its prompt-cache split in one call:
    /// a usable reply as [`log_success`](Self::log_success), an unusable one
    /// as [`log_spend`](Self::log_spend), each followed by
    /// [`log_cache`](Self::log_cache). The default does exactly that; a sink
    /// that writes one priced row per reply overrides it, so the row's cost
    /// already knows which tokens the cache wrote or read.
    fn log_billed(&self, provider: &str, model: &str, purpose: &str, billed: Billed, usable: bool) {
        if usable {
            self.log_success(provider, model, purpose, billed.prompt, billed.completion);
        } else {
            self.log_spend(provider, model, purpose, billed.prompt, billed.completion);
        }
        self.log_cache(
            provider,
            model,
            purpose,
            billed.cache_written,
            billed.cache_read,
        );
    }

    /// Records a failed/invalid attempt (zero tokens).
    fn log_failure(&self, provider: &str, model: &str, purpose: &str, error: &str);

    /// Records tokens a provider charged for a reply that was not usable.
    ///
    /// A structured-output attempt that fails validation still cost what
    /// the provider billed; recording it as a zero-token failure made the
    /// month's spend read lower than the invoice. Default is to ignore,
    /// so a recorder that only cares about outcomes need not change.
    fn log_spend(
        &self,
        _provider: &str,
        _model: &str,
        _purpose: &str,
        _prompt_tokens: u32,
        _completion_tokens: u32,
    ) {
    }
}

/// The tokens of one billed reply.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Billed {
    /// Every input token, including those the cache wrote or read.
    pub prompt: u32,
    /// Output tokens.
    pub completion: u32,
    /// The part of `prompt` written to the provider's prompt cache.
    pub cache_written: u32,
    /// The part of `prompt` read from the provider's prompt cache.
    pub cache_read: u32,
}

/// What `provider` charges for a cache write and a cache read, as a
/// multiple of its input price: Anthropic's 5-minute cache is 1.25x to
/// write and 0.1x to read. Other providers' cached-input discounts differ
/// by model and are not in the cost table, so their cache tokens stay at
/// the full input price: a row may overstate their bill, never understate.
#[must_use]
pub fn cache_multipliers(provider: &str) -> (f64, f64) {
    match provider {
        "anthropic" => (1.25, 0.1),
        _ => (1.0, 1.0),
    }
}

/// USD cost of one billed reply against `table`, pricing the tokens the
/// prompt cache wrote and read at `provider`'s cache rates
/// ([`cache_multipliers`]); unknown models price at zero.
#[must_use]
pub fn billed_cost<S: BuildHasher>(
    table: &std::collections::HashMap<String, super::provider::ModelCost, S>,
    provider: &str,
    model: &str,
    billed: Billed,
) -> f64 {
    let Some(cost) = table.get(model) else {
        return 0.0;
    };
    let (write, read) = cache_multipliers(provider);
    // The split can only be part of the prompt; a provider that reports
    // more is held to the prompt it billed.
    let read_tokens = billed.cache_read.min(billed.prompt);
    let written = billed.cache_written.min(billed.prompt - read_tokens);
    let plain = billed.prompt - read_tokens - written;
    let per = cost.input_per_mtok / 1_000_000.0;
    f64::from(plain) * per
        + f64::from(written) * per * write
        + f64::from(read_tokens) * per * read
        + f64::from(billed.completion) / 1_000_000.0 * cost.output_per_mtok
}

/// Computes USD cost for one completion against `table`.
#[must_use]
pub fn cost_usd<S: BuildHasher>(
    table: &std::collections::HashMap<String, super::provider::ModelCost, S>,
    model: &str,
    usage: Usage,
) -> f64 {
    compute_cost(table, model, usage)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::provider::ModelCost;

    fn table() -> HashMap<String, ModelCost> {
        HashMap::from([(
            "m".to_owned(),
            ModelCost {
                input_per_mtok: 10.0,
                output_per_mtok: 50.0,
            },
        )])
    }

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-12
    }

    #[test]
    fn anthropic_cache_reads_cost_a_tenth_and_writes_a_quarter_more() {
        let t = table();
        let uncached = Billed {
            prompt: 1_000_000,
            completion: 100_000,
            ..Billed::default()
        };
        // 10 input + 5 output.
        assert!(close(billed_cost(&t, "anthropic", "m", uncached), 15.0));
        let cached = Billed {
            cache_written: 200_000,
            cache_read: 600_000,
            ..uncached
        };
        // 0.2M plain = 2, 0.2M written = 2.5, 0.6M read = 0.6, output 5.
        assert!(close(billed_cost(&t, "anthropic", "m", cached), 10.1));
        assert!(
            billed_cost(&t, "anthropic", "m", cached) < billed_cost(&t, "anthropic", "m", uncached)
        );
    }

    #[test]
    fn other_providers_keep_cache_tokens_at_the_input_price() {
        let t = table();
        let b = Billed {
            prompt: 1_000_000,
            completion: 0,
            cache_written: 0,
            cache_read: 900_000,
        };
        assert!(close(billed_cost(&t, "openai", "m", b), 10.0));
        assert!(close(billed_cost(&t, "anthropic", "unknown", b), 0.0));
    }

    #[test]
    fn a_split_larger_than_the_prompt_is_held_to_the_prompt() {
        let t = table();
        let b = Billed {
            prompt: 1_000_000,
            completion: 0,
            cache_written: 1_000_000,
            cache_read: 3_000_000,
        };
        // All of it read, nothing left to write or bill plain.
        assert!(close(billed_cost(&t, "anthropic", "m", b), 1.0));
    }

    #[derive(Default)]
    struct Calls(std::sync::Mutex<Vec<String>>);
    impl AiUsageSink for Calls {
        fn log_success(&self, _: &str, _: &str, _: &str, p: u32, c: u32) {
            self.0.lock().unwrap().push(format!("success {p} {c}"));
        }
        fn log_cache(&self, _: &str, _: &str, _: &str, w: u32, r: u32) {
            self.0.lock().unwrap().push(format!("cache {w} {r}"));
        }
        fn log_failure(&self, _: &str, _: &str, _: &str, _: &str) {}
        fn log_spend(&self, _: &str, _: &str, _: &str, p: u32, c: u32) {
            self.0.lock().unwrap().push(format!("spend {p} {c}"));
        }
    }

    #[test]
    fn the_default_log_billed_is_the_old_pair_of_calls() {
        let sink = Calls::default();
        let b = Billed {
            prompt: 9,
            completion: 2,
            cache_written: 3,
            cache_read: 4,
        };
        sink.log_billed("p", "m", "u", b, true);
        sink.log_billed("p", "m", "u", b, false);
        assert_eq!(
            *sink.0.lock().unwrap(),
            ["success 9 2", "cache 3 4", "spend 9 2", "cache 3 4"]
        );
    }
}
