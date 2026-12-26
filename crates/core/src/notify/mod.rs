//! Transactional email: templated, queued, provider-flexible.

mod email;
pub mod newsletter;

pub use email::{render_template, EmailService, RenderedEmail};
pub use newsletter::NewsletterText;
