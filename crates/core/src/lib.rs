//! Domain logic for Vyasa: users/auth/RBAC, posts, blocks, taxonomies,
//! media rules, comments, and domain events.
//! Pure and testable; must not depend on HTTP or GraphQL layers.

pub mod admin_plan;
pub mod ai_models;
pub mod antispam;
pub mod block;
pub mod comment;
pub mod content;
pub mod docs_bundles;
pub mod events;
pub mod freshness;
pub mod health;
pub mod media;
pub mod menu;
pub mod notify;
pub mod options;
pub mod post;
pub mod proposal;
pub mod social_card;
pub mod taxonomy;
pub mod user;
pub mod webhooks;

pub use block::{Block, BlockDocument, BlockKind};
pub use events::{Event, OptionChanged};
pub use menu::MenuService;
pub use options::{sanitize_custom_css, CustomCss, OptionsService, PermalinkPattern};
pub use post::{CreatePost, PostService, UpdatePost};
pub use user::{AuthService, AuthSession, Capability, SESSION_TTL};

/// Whether `ch` is a Unicode combining, spacing, or enclosing mark (`\p{M}`).
#[must_use]
pub fn is_unicode_mark(ch: char) -> bool {
    use unicode_general_category::{get_general_category, GeneralCategory};
    matches!(
        get_general_category(ch),
        GeneralCategory::NonspacingMark
            | GeneralCategory::SpacingMark
            | GeneralCategory::EnclosingMark
    )
}
