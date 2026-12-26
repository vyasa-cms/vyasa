//! What Theme Studio's acceptance check judges a draft on: the validator's
//! errors, the home sections the run started with and has, and the contrast
//! of the text colour pairs, as a Sarathi [`Proposal`]. The studio's `check`
//! tool and the eval harness build it here, so both judge with one code path.

use std::collections::BTreeMap;

use sarathi_eval::structural::{Contrast, Proposal, Rejection, Structural, PROPOSAL_VERSION};
use vyasa_themes::{
    builtin_registry, contrast_ratio, validate_layout, validate_token_set, DraftState,
    DynBlockRegistry, Section, TemplateType,
};

/// The home page's sections as `kind` (`kind#2` for the second of a kind),
/// nested ones included.
fn home_sections(draft: &DraftState) -> Vec<String> {
    fn walk(sections: &[Section], seen: &mut BTreeMap<String, usize>, out: &mut Vec<String>) {
        for s in sections {
            let n = seen.entry(s.kind.clone()).or_default();
            *n += 1;
            out.push(if *n == 1 {
                s.kind.clone()
            } else {
                format!("{}#{n}", s.kind)
            });
            walk(&s.children, seen, out);
        }
    }
    let mut out = Vec::new();
    walk(
        draft.layout.for_template(TemplateType::Index),
        &mut BTreeMap::new(),
        &mut out,
    );
    out
}

/// What the structural check judges: the validator's errors on the finished
/// draft, the home sections it had and has, the contrast of the text colour
/// pairs the token validator warns about, and the final token set a brief's
/// `token` rules point into.
/// The layout is validated against the built-in blocks; [`proposal_in`]
/// takes a site's live registry.
#[must_use]
pub fn proposal(before: &DraftState, after: &DraftState) -> Proposal {
    proposal_in(before, after, &builtin_registry())
}

/// [`proposal`], validating the layout against `registry` (a site's live
/// one, so plugin sections count).
#[must_use]
pub fn proposal_in(
    before: &DraftState,
    after: &DraftState,
    registry: &DynBlockRegistry,
) -> Proposal {
    let errors = validate_token_set(&after.tokens)
        .into_iter()
        .chain(validate_layout(&after.layout, registry))
        .filter(vyasa_themes::TokenDiagnostic::is_error)
        .map(|d| d.to_string())
        .collect();
    let c = &after.tokens.colors;
    let pairs = [
        ("text on bg", &c.text, &c.bg),
        ("text on surface", &c.text, &c.surface),
        ("text_muted on surface", &c.text_muted, &c.surface),
        ("on_primary on primary", &c.on_primary, &c.primary),
    ];
    let mut contrast = Vec::new();
    for (mode, dark) in [("light", false), ("dark", true)] {
        for (name, fg, bg) in pairs {
            let pick = |slot: &vyasa_themes::ColorSlot| {
                let dark_value = slot.dark.as_ref().filter(|_| dark);
                dark_value.unwrap_or(&slot.light).clone()
            };
            contrast.push(Contrast {
                pair: format!("{mode} {name}"),
                ratio: contrast_ratio(&pick(fg), &pick(bg)),
            });
        }
    }
    Proposal {
        proposal: PROPOSAL_VERSION,
        errors,
        required_sections: home_sections(before),
        sections: home_sections(after),
        contrast,
        no_change_reason: None,
        tokens: tokens_json(&after.tokens),
        no_change_kind: None,
    }
}

/// The token set as the JSON Vyasa stores, read back: through text, so an
/// `f32` such as 16.1 reads as 16.1 rather than its widened `f64`
/// (16.100000381469727), which a brief's `equals` would not match.
fn tokens_json(tokens: &vyasa_themes::TokenSet) -> Option<serde_json::Value> {
    serde_json::to_string(tokens)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
}

/// The site's own rules on `after` (validation, the home sections `before`
/// had, text contrast at AA): Sarathi's [`Structural::check_site`], which
/// reads no brief. `Ok` when the draft passes, else the first rule broken.
///
/// # Errors
/// The first [`Rejection`] that applies.
pub fn check_site(
    before: &DraftState,
    after: &DraftState,
    registry: &DynBlockRegistry,
) -> Result<(), Rejection> {
    Structural::default().check_site(&proposal_in(before, after, registry))
}
