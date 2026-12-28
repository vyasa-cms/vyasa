//! Repositories: data access with sqlx. Domain rules live in
//! `vyasa-core`; these types only move rows.

pub mod admin_find;
pub mod admin_plans;
pub mod ai_data;
pub mod ai_models;
pub mod api_keys;
pub mod assistant_requests;
pub mod audience;
pub mod audit;
pub mod comments;
pub mod content_fields;
pub mod content_proposals;
pub mod content_types;
pub mod docs_bundles;
pub mod docs_syncs;
pub mod imported_sources;
pub mod managed;
pub mod media;
pub mod menus;
pub mod newsroom_feeds;
pub mod options;
pub mod plugins;
pub mod posts;
pub mod revisions;
pub mod roles;
pub mod sessions;
pub mod site_audits;
pub mod terms;
pub mod theme_drafts;
pub mod themes;
pub mod tokens;
pub mod translations;
pub mod users;
pub mod webhooks;

pub use admin_find::{
    AdminFindRepo, CommentFilter, CommentHit, EntryFilter, EntryHit, Eye, Hits, TermHit,
};
pub use admin_plans::{AdminPlanEnd, AdminPlanRow, AdminPlansRepo, NewAdminPlan};
pub use ai_data::{AiDataRepo, EmbeddingRow, PostAudioRow};
pub use ai_logs::AiLogRepo;
pub use ai_models::{AiModelRow, AiModelUpdate, AiModelsRepo, AiProviderRow, NewAiModel};
pub use api_keys::ApiKeysRepo;
pub use assistant_requests::{AssistantRequestRow, AssistantRequestsRepo, NewAssistantRequest};
pub use audience::{AudienceRepo, FormSubmissionRow, SubscriberRow, ViewRow};
pub use audit::{AuditRepo, AuditRow};
pub use comments::{CommentsRepo, NewComment};
pub use content_fields::{ContentFieldRow, ContentFieldUpdate, ContentFieldsRepo, NewContentField};
pub use content_proposals::{
    ContentProposalRow, ContentProposalsRepo, NewContentProposal, ProposalGuard,
};
pub use content_types::{
    ContentTypeRow, ContentTypeUpdate, ContentTypesRepo, NewContentType, TypeDeletion,
};
pub use docs_bundles::{
    Activation, ActivationGate, ChannelSettings, DocsBundleRow, DocsBundlesRepo, DocsChannelRow,
    ImportLock, NewDocsBundle,
};
pub use docs_syncs::{DocsSyncFindingRow, DocsSyncRow, DocsSyncsRepo, NewDocsSyncFinding};
pub use imported_sources::{ImportedSourceRow, ImportedSourcesRepo};
pub use managed::{ManagedInfoRow, ManagedKeyLock, ManagedPostSnapshot, ManagedRepo, ManagedRow};
pub use media::{MediaFilter, MediaRepo, MediaStats, NewMedia};
pub use menus::{MenuItemPatch, MenuItemRow, MenuRow, MenusRepo, NewMenuItem};
pub use newsroom_feeds::{
    FeedSourceRow, FeedSuggestionRow, NewFeedSource, NewFeedSuggestion, NewsroomFeedsRepo,
};
pub use options::OptionsRepo;
pub use plugins::{PluginAuditRow, PluginRow, PluginsRepo};
pub use posts::{
    BoundQuery, NewPost, PluginPostPatch, PluginPostPrior, PostFilter, PostPrior, PostSort,
    PostUpdate, PostsRepo, TreeChange, TreePathPrior, TreeRow, TreeSnapshot, UpdatedPost,
};
pub use revisions::{NewRevision, RevisionsRepo};
pub use roles::{NewRole, RoleUpdate, RolesRepo};
pub use sessions::SessionsRepo;
pub use site_audits::{NewSiteAuditFinding, SiteAuditFindingRow, SiteAuditRow, SiteAuditsRepo};
pub use terms::{NewTerm, TermUpdate, TermWithCount, TermsRepo};
pub use theme_drafts::{
    DraftDocuments, ThemeDraftMessageRow, ThemeDraftRevisionRow, ThemeDraftRow, ThemeDraftsRepo,
};
pub use themes::{ThemeFileInput, ThemeFileMeta, ThemeFileRow, ThemesRepo};
pub use tokens::TokensRepo;
pub use translations::{AlternateRow, TranslationRow, TranslationsRepo};
pub use users::{ConfirmPassword, NewUser, ResetRedeemed, UnconfirmedInsertError, UsersRepo};
pub use webhooks::{DeliveryRow, LastDelivery, WebhookRow, WebhooksRepo};

/// AI usage log repository (phase 37).
pub mod ai_logs;
