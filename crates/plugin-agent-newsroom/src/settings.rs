//! Switches and limits. The defaults leave everything off.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::agents::Role;

/// Most posts a site may allow per day.
pub const MAX_DAILY_POSTS: u32 = 3;
/// Most revisions a site may allow after a failed fact-check.
pub const MAX_REVISIONS: u32 = 3;

/// Settings of the newsroom. Money is in millionths of a US dollar.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    /// Switch for the whole newsroom. Off by default.
    pub enabled: bool,
    /// Agents that are switched on. None by default.
    pub agents: BTreeSet<Role>,
    /// Posts that may be released per day, at most [`MAX_DAILY_POSTS`].
    pub daily_posts: u32,
    /// Revisions after a failed fact-check, at most [`MAX_REVISIONS`].
    pub revisions: u32,
    /// Limit for all model calls of one post together.
    pub post_cost_cap_micros: u64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: false,
            agents: BTreeSet::new(),
            daily_posts: 1,
            revisions: 1,
            post_cost_cap_micros: 1_000_000,
        }
    }
}

/// Settings that cannot be saved.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SettingsError {
    /// Too many posts per day.
    #[error("at most {MAX_DAILY_POSTS} posts per day are possible, not {0}")]
    DailyPosts(u32),
    /// Too many revisions.
    #[error("at most {MAX_REVISIONS} revisions are possible, not {0}")]
    Revisions(u32),
}

impl Settings {
    /// Whether `role` may work now.
    #[must_use]
    pub fn allows(&self, role: Role) -> bool {
        self.enabled && self.agents.contains(&role)
    }

    /// Posts that may be released per day. Never above [`MAX_DAILY_POSTS`],
    /// also when the settings were stored without [`Settings::validate`].
    #[must_use]
    pub fn daily_limit(&self) -> u32 {
        self.daily_posts.min(MAX_DAILY_POSTS)
    }

    /// Revisions after a failed fact-check. Never above [`MAX_REVISIONS`],
    /// also when the settings were stored without [`Settings::validate`].
    #[must_use]
    pub fn revision_limit(&self) -> u32 {
        self.revisions.min(MAX_REVISIONS)
    }

    /// Checks the limits before saving.
    ///
    /// # Errors
    /// When a limit is above what the newsroom supports.
    pub fn validate(&self) -> Result<(), SettingsError> {
        if self.daily_posts > MAX_DAILY_POSTS {
            return Err(SettingsError::DailyPosts(self.daily_posts));
        }
        if self.revisions > MAX_REVISIONS {
            return Err(SettingsError::Revisions(self.revisions));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn everything_is_off_by_default() {
        let settings: Settings = serde_json::from_str("{}").unwrap();
        assert_eq!(settings, Settings::default());
        assert!(Role::ALL.into_iter().all(|r| !settings.allows(r)));
    }

    #[test]
    fn both_switches_are_needed() {
        let mut settings = Settings {
            agents: [Role::Curator].into(),
            ..Settings::default()
        };
        assert!(!settings.allows(Role::Curator));
        settings.enabled = true;
        assert!(settings.allows(Role::Curator));
        assert!(!settings.allows(Role::Editor));
    }

    #[test]
    fn limits_and_unknown_fields_are_refused() {
        let with = |json| serde_json::from_str::<Settings>(json);
        assert_eq!(
            with(r#"{"daily_posts":4}"#).unwrap().validate(),
            Err(SettingsError::DailyPosts(4))
        );
        assert_eq!(
            with(r#"{"revisions":4}"#).unwrap().validate(),
            Err(SettingsError::Revisions(4))
        );
        assert!(Settings::default().validate().is_ok());
        assert!(with(r#"{"auto_publish":true}"#).is_err());
    }
}
