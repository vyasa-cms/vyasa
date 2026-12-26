//! Verifying a GitHub webhook delivery.
//!
//! GitHub signs the raw body with HMAC-SHA256 under the secret the
//! operator typed into both places, and sends `X-Hub-Signature-256:
//! sha256=<hex>`. The check is constant-time (`verify_slice`), runs before
//! the body is parsed, and a delivery without a configured secret is
//! always refused: an unauthenticated "sync now" endpoint is a free way to
//! make someone's site spend its fetch quota.

use hmac::{Hmac, Mac};
use sha2::Sha256;

/// Whether `header` is the signature of `body` under `secret`.
#[must_use]
pub fn verify(secret: &str, body: &[u8], header: &str) -> bool {
    if secret.is_empty() {
        return false;
    }
    let Some(hex) = header.trim().strip_prefix("sha256=") else {
        return false;
    };
    let Some(expected) = decode_hex(hex) else {
        return false;
    };
    let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(secret.as_bytes()) else {
        return false;
    };
    mac.update(body);
    mac.verify_slice(&expected).is_ok()
}

/// The signature GitHub would send, for tests and for the docs.
#[must_use]
pub fn sign(secret: &str, body: &[u8]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes())
        .unwrap_or_else(|_| unreachable!("HMAC takes any key length"));
    mac.update(body);
    let bytes = mac.finalize().into_bytes();
    let mut out = String::from("sha256=");
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn decode_hex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) || s.is_empty() {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

/// What a push delivery says, reduced to what a sync needs.
#[derive(Debug, PartialEq, Eq)]
pub enum Delivery {
    /// A push to this branch, now at this commit.
    Push {
        /// The commit the branch points at.
        sha: String,
    },
    /// A push to another branch or tag a version is read from: sync, with no
    /// commit hint.
    Refresh,
    /// GitHub's "ping" on creating the hook.
    Ping,
    /// Anything else: acknowledged and ignored.
    Ignored,
}

/// The two fields of a push event the sync needs; the rest of the body is
/// skipped without being kept.
#[derive(serde::Deserialize)]
struct PushRepo<'a> {
    #[serde(borrow, default)]
    full_name: Option<std::borrow::Cow<'a, str>>,
}

#[derive(serde::Deserialize)]
struct PushBody<'a> {
    #[serde(borrow, default)]
    r#ref: Option<std::borrow::Cow<'a, str>>,
    #[serde(borrow, default)]
    after: Option<std::borrow::Cow<'a, str>>,
    #[serde(borrow, default)]
    repository: Option<PushRepo<'a>>,
}

/// One repository and its primary/secondary refs accepted by the webhook.
#[derive(Debug, Clone)]
pub struct Target<'a> {
    /// Repository `owner/name` (when `None`, matches payloads that omit `repository`).
    pub repo: Option<&'a str>,
    /// Branch or tag configured for this target.
    pub branch: &'a str,
    /// Additional branches or tags that queue a plain refresh.
    pub others: &'a [String],
    /// When true, pushes to `refs/heads/{branch}` carry a direct commit SHA hint;
    /// when false, matching pushes to `branch` (head or tag) queue `refresh`.
    pub direct_hint: bool,
}

/// Interprets a verified delivery for one branch, whichever repository it names.
#[must_use]
pub fn interpret(event: &str, body: &str, branch: &str, others: &[String]) -> Delivery {
    let pushed: Option<PushBody<'_>> = serde_json::from_str(body).ok();
    let target = Target {
        repo: pushed
            .as_ref()
            .and_then(|p| p.repository.as_ref())
            .and_then(|r| r.full_name.as_deref()),
        branch,
        others,
        direct_hint: true,
    };
    interpret_targets(event, body, &[target]).0
}

/// Interprets a verified delivery across configured repositories and refs,
/// returning the delivery plus the hint to keep for the sync task.
#[must_use]
pub fn interpret_targets(
    event: &str,
    body: &str,
    targets: &[Target<'_>],
) -> (Delivery, Option<String>) {
    match event {
        "ping" => (Delivery::Ping, None),
        "push" => {
            // Only `ref`, `after`, and `repository.full_name`: a push of
            // thousands of files is megabytes, and keeping a whole tree blows
            // the guest's 64 MiB limit.
            let Ok(v) = serde_json::from_str::<PushBody<'_>>(body) else {
                return (Delivery::Ignored, None);
            };
            let pushed: &str = v.r#ref.as_deref().unwrap_or("");
            let pushed_repo = v
                .repository
                .as_ref()
                .and_then(|r| r.full_name.as_deref())
                .filter(|r| !r.is_empty());
            let sha_opt = v.after.as_deref().filter(|sha| {
                sha.len() >= 7
                    && sha.chars().all(|c| c.is_ascii_hexdigit())
                    && !sha.chars().all(|c| c == '0')
            });
            let named =
                |r: &str| pushed == format!("refs/heads/{r}") || pushed == format!("refs/tags/{r}");

            let matched: Vec<&Target<'_>> = match pushed_repo {
                Some(repo_name) => targets
                    .iter()
                    .filter(|t| t.repo.is_some_and(|tr| tr.eq_ignore_ascii_case(repo_name)))
                    .collect(),
                None => targets.iter().collect(),
            };
            if matched.is_empty() {
                return (Delivery::Ignored, None);
            }

            let mut matched_direct = false;
            let mut matched_refresh = false;
            for t in &matched {
                if t.direct_hint {
                    if pushed == format!("refs/heads/{}", t.branch) {
                        matched_direct = true;
                        break;
                    }
                    if t.others.iter().any(|r| named(r)) {
                        matched_refresh = true;
                    }
                } else if named(t.branch) || t.others.iter().any(|r| named(r)) {
                    matched_refresh = true;
                }
            }

            if matched_direct {
                return match sha_opt {
                    Some(sha) => (
                        Delivery::Push {
                            sha: sha.to_owned(),
                        },
                        Some(sha.to_owned()),
                    ),
                    None => (Delivery::Ignored, None),
                };
            }
            if matched_refresh {
                return (Delivery::Refresh, Some("refresh".to_owned()));
            }
            (Delivery::Ignored, None)
        }
        _ => (Delivery::Ignored, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_good_signature_verifies() {
        let body = br#"{"zen":"Keep it logically awesome."}"#;
        let header = sign("s3cret", body);
        assert!(verify("s3cret", body, &header));
    }

    #[test]
    fn known_vector_from_github_docs() {
        // The worked example in GitHub's "Validating webhook deliveries".
        let header = "sha256=757107ea0eb2509fc211221cce984b8a37570b6d7586c22c46f4379c8b043e17";
        assert!(verify(
            "It's a Secret to Everybody",
            b"Hello, World!",
            header
        ));
    }

    #[test]
    fn wrong_secret_body_or_shape_is_refused() {
        let body = b"{}";
        let header = sign("a", body);
        assert!(!verify("b", body, &header));
        assert!(!verify("a", b"{ }", &header));
        assert!(!verify("a", body, "sha1=abcd"));
        assert!(!verify("a", body, "sha256=zz"));
        assert!(!verify("a", body, "sha256="));
        assert!(!verify("a", body, ""));
    }

    #[test]
    fn no_configured_secret_refuses_everything() {
        let header = sign("", b"x");
        assert!(!verify("", b"x", &header));
    }

    #[test]
    fn push_events_on_the_branch_carry_the_commit() {
        let body =
            r#"{"ref":"refs/heads/main","after":"0123456789abcdef0123456789abcdef01234567"}"#;
        assert_eq!(
            interpret("push", body, "main", &[]),
            Delivery::Push {
                sha: "0123456789abcdef0123456789abcdef01234567".into()
            }
        );
        assert_eq!(interpret("push", body, "dev", &[]), Delivery::Ignored);
        assert_eq!(interpret("ping", "{}", "main", &[]), Delivery::Ping);
        assert_eq!(interpret("issues", "{}", "main", &[]), Delivery::Ignored);
        let deleted =
            r#"{"ref":"refs/heads/main","after":"0000000000000000000000000000000000000000"}"#;
        assert_eq!(interpret("push", deleted, "main", &[]), Delivery::Ignored);
        assert_eq!(
            interpret("push", "not json", "main", &[]),
            Delivery::Ignored
        );
    }

    #[test]
    fn a_push_that_names_its_repository_is_read_too() {
        let body = r#"{"ref":"refs/heads/main","after":"0123456789abcdef0123456789abcdef01234567","repository":{"full_name":"acme/docs"}}"#;
        assert_eq!(
            interpret("push", body, "main", &[]),
            Delivery::Push {
                sha: "0123456789abcdef0123456789abcdef01234567".into()
            }
        );
        // A target list still ignores a repository it does not name.
        for repo in [None, Some("acme/other")] {
            let target = Target {
                repo,
                branch: "main",
                others: &[],
                direct_hint: true,
            };
            assert_eq!(
                interpret_targets("push", body, &[target]),
                (Delivery::Ignored, None)
            );
        }
    }

    #[test]
    fn a_push_to_a_ref_a_version_reads_queues_a_sync_without_a_hint() {
        let body = r#"{"ref":"refs/heads/dev","after":"0123456789abcdef0123456789abcdef01234567"}"#;
        let others = ["dev".to_owned()];
        assert_eq!(interpret("push", body, "main", &others), Delivery::Refresh);
        let tag = r#"{"ref":"refs/tags/v2","after":"0123456789abcdef0123456789abcdef01234567"}"#;
        assert_eq!(
            interpret("push", tag, "main", &["v2".to_owned()]),
            Delivery::Refresh
        );
        assert_eq!(interpret("push", body, "main", &[]), Delivery::Ignored);
    }

    #[test]
    fn a_push_of_megabytes_is_read_without_a_tree_of_it() {
        let files: Vec<String> = (0..25_000)
            .map(|i| format!("\"docs/reference/area-{}/page-{i}.md\"", i % 40))
            .collect();
        let body = format!(
            "{{\"ref\":\"refs/heads/main\",\"after\":\"{}\",\"commits\":[{{\"id\":\"x\",\"added\":[{}],\"modified\":[]}}]}}",
            "a".repeat(40),
            files.join(",")
        );
        assert!(body.len() > 900_000, "{}", body.len());
        let (d, peak) = crate::memtest::peak_during(|| interpret("push", &body, "main", &[]));
        assert!(matches!(d, Delivery::Push { .. }));
        assert!(
            peak < 64 * 1024,
            "held {} KiB for a {} KiB body",
            peak / 1024,
            body.len() / 1024
        );
    }
}
