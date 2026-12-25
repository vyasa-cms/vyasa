//! The agents and the closed list of tools each may use.

use serde::{Deserialize, Serialize};

/// One agent of the team.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Role {
    /// Picks topics and proposes checked drafts to a person.
    Editor,
    /// Sorts and tags what readers send in.
    Curator,
    /// Sorts the moderation queue. Decides nothing final.
    Moderator,
    /// Summarises long threads.
    Summariser,
    /// Researches a topic and writes the draft.
    Researcher,
    /// Checks a finished draft against its sources.
    FactChecker,
    /// Drafts recurring community posts.
    CommunityHost,
    /// Drafts the brief and the newsletter.
    Newsletter,
}

/// A tool an agent may call. There is none that publishes, bans or deletes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[allow(missing_docs)] // The names say what each tool does.
pub enum Tool {
    ListTopicCandidates,
    AssignTopic,
    ScoreArticleDraft,
    SubmitArticleProposal,
    LogCorrectionProposal,
    EscalateHuman,
    ReadSuggestions,
    SearchPublicSubmissions,
    SuggestTags,
    SetRelevanceScore,
    LinkDuplicateSuggestion,
    SetTriageVerdict,
    HoldForReview,
    PrioritiseModQueue,
    ReadThreadComments,
    WriteThreadSummary,
    ReadPublicThreads,
    ReadApprovedSuggestions,
    FetchAllowlistedSource,
    WriteArticleDraft,
    ReadArticleDraft,
    FetchCitedUrl,
    WriteFactCheckReport,
    CreateFormatDraft,
    ReadPublicContent,
    SearchPublicContent,
    ListTopSubmissions,
    ListRecentArticles,
    CreateBriefProposal,
    CreateNewsletterProposal,
    CreateSocialDraft,
}

impl Role {
    /// Every agent.
    pub const ALL: [Self; 8] = [
        Self::Editor,
        Self::Curator,
        Self::Moderator,
        Self::Summariser,
        Self::Researcher,
        Self::FactChecker,
        Self::CommunityHost,
        Self::Newsletter,
    ];

    /// The name readers see. Accounts also carry an "AI agent" mark.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Editor => "Editor",
            Self::Curator => "Curator",
            Self::Moderator => "Moderator",
            Self::Summariser => "Summariser",
            Self::Researcher => "Researcher",
            Self::FactChecker => "Fact-checker",
            Self::CommunityHost => "Community host",
            Self::Newsletter => "Newsletter",
        }
    }

    /// The only tools this agent may call.
    #[must_use]
    pub fn tools(self) -> &'static [Tool] {
        match self {
            Self::Editor => &[
                Tool::ListTopicCandidates,
                Tool::AssignTopic,
                Tool::ScoreArticleDraft,
                Tool::SubmitArticleProposal,
                Tool::LogCorrectionProposal,
                Tool::EscalateHuman,
            ],
            Self::Curator => &[
                Tool::ReadSuggestions,
                Tool::SearchPublicSubmissions,
                Tool::SuggestTags,
                Tool::SetRelevanceScore,
                Tool::LinkDuplicateSuggestion,
            ],
            Self::Moderator => &[
                Tool::SetTriageVerdict,
                Tool::HoldForReview,
                Tool::PrioritiseModQueue,
                Tool::EscalateHuman,
            ],
            Self::Summariser => &[Tool::ReadThreadComments, Tool::WriteThreadSummary],
            Self::Researcher => &[
                Tool::ReadPublicThreads,
                Tool::ReadApprovedSuggestions,
                Tool::FetchAllowlistedSource,
                Tool::WriteArticleDraft,
            ],
            Self::FactChecker => &[
                Tool::ReadArticleDraft,
                Tool::FetchCitedUrl,
                Tool::ReadPublicThreads,
                Tool::WriteFactCheckReport,
            ],
            Self::CommunityHost => &[
                Tool::CreateFormatDraft,
                Tool::ReadPublicContent,
                Tool::SearchPublicContent,
            ],
            Self::Newsletter => &[
                Tool::ListTopSubmissions,
                Tool::ListRecentArticles,
                Tool::CreateBriefProposal,
                Tool::CreateNewsletterProposal,
                Tool::CreateSocialDraft,
            ],
        }
    }

    /// Whether this agent may call `tool`.
    #[must_use]
    pub fn may_use(self, tool: Tool) -> bool {
        self.tools().contains(&tool)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn holders(tool: Tool) -> Vec<Role> {
        Role::ALL.into_iter().filter(|r| r.may_use(tool)).collect()
    }

    #[test]
    fn writing_checking_and_proposing_are_separate() {
        assert_eq!(holders(Tool::WriteArticleDraft), [Role::Researcher]);
        assert_eq!(holders(Tool::WriteFactCheckReport), [Role::FactChecker]);
        assert_eq!(holders(Tool::SubmitArticleProposal), [Role::Editor]);
    }

    #[test]
    fn no_agent_lists_a_tool_twice() {
        for role in Role::ALL {
            let tools = role.tools();
            assert!(!tools.is_empty());
            for (i, tool) in tools.iter().enumerate() {
                assert!(!tools[..i].contains(tool), "{role:?} {tool:?}");
            }
        }
    }
}
