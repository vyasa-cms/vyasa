//! Typed application configuration.
//!
//! Sources, lowest to highest precedence:
//! 1. built-in defaults (see [`Default`] impls),
//! 2. optional `vyasa.toml` file in the working directory,
//! 3. `VYASA_*` environment variables (`__` separates nesting, e.g.
//!    `VYASA_LOG__LEVEL=debug`).
//!
//! Secrets ([`Secret`]) never leak through `Debug` or `Display`.

use std::fmt;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::str::FromStr;

use serde::Deserialize;

/// A string whose value is redacted from `Debug` and `Display` output.
///
/// Use this for database URLs, API keys, SMTP passwords, and anything else
/// that must never reach logs.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    /// Wraps `value` as a secret.
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Reveals the secret value. Only call this where the value is
    /// actually needed (opening a connection, sending a request).
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Secret").field("value", &"***").finish()
    }
}

impl fmt::Display for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("***")
    }
}

impl<'de> Deserialize<'de> for Secret {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        String::deserialize(deserializer).map(Secret::new)
    }
}

/// Log output format.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum LogFormat {
    /// Human-readable output (development default).
    #[default]
    Pretty,
    /// Structured JSON lines (production/ingestion).
    Json,
}

/// Tracing/logging settings.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct LogConfig {
    /// Log level or filter directive, e.g. `"info"` or `"vyasa=debug"`.
    pub level: String,
    /// Output format.
    pub format: LogFormat,
}

impl Default for LogConfig {
    fn default() -> Self {
        Self {
            level: "info".to_string(),
            format: LogFormat::default(),
        }
    }
}

/// Background job settings.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct JobsConfig {
    /// Number of queue worker tasks (1..=64).
    pub workers: u32,
}

impl Default for JobsConfig {
    fn default() -> Self {
        Self { workers: 2 }
    }
}

/// Where packages or releases come from, as the operator configures it.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct SourceConfig {
    /// False turns the source off entirely.
    pub enabled: bool,
    /// Another https address serving the same signed document. Keys stay
    /// the official ones, so a mirror can serve nothing they did not sign.
    pub mirror_url: String,
}

impl Default for SourceConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            mirror_url: String::new(),
        }
    }
}

/// Public sandbox mode (`VYASA_DEMO__ENABLED=true`).
///
/// Visitors sign in with the shared account below and may edit freely,
/// but nothing that runs code, sends mail, reaches other servers, stores
/// credentials or locks the next visitor out is allowed. Every such
/// refusal is decided in the API's `policy` module.
#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub struct DemoConfig {
    /// Whether this install is a public demo.
    pub enabled: bool,
    /// The shared account's email (what the sign-in form asks for), shown
    /// on every page of the demo.
    pub email: String,
    /// The shared account's password, shown on the sign-in page. Not a
    /// secret: the whole point is that everyone has it.
    pub password: String,
}

impl Default for DemoConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            email: "demo@vyasa.site".to_string(),
            password: "vyasademo".to_string(),
        }
    }
}

/// Cloud AI provider settings (keys optional until the AI features run).
#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub struct AiConfig {
    /// Anthropic API key (primary provider).
    pub anthropic_key: Option<Secret>,
    /// OpenAI API key (fallback provider).
    pub openai_key: Option<Secret>,
    /// Total monthly AI spend cap in USD; AI features degrade gracefully
    /// when exceeded.
    pub monthly_budget_usd: f64,
}

impl Default for AiConfig {
    fn default() -> Self {
        Self {
            anthropic_key: None,
            openai_key: None,
            monthly_budget_usd: 25.0,
        }
    }
}

/// Object storage for media; `None` keeps files on local disk.
///
/// Any S3-compatible service: AWS S3, Cloudflare R2, Backblaze B2, MinIO.
/// Local disk is the default and is correct for one server; it is the
/// wrong answer for several, because each would hold different files.
#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub struct StorageConfig {
    /// `local` or `s3`.
    pub provider: String,
    /// Bucket name.
    pub bucket: String,
    /// Region; `auto` suits R2 and most MinIO deployments.
    pub region: String,
    /// Service endpoint, e.g. `https://s3.eu-west-1.amazonaws.com` or an
    /// R2/MinIO address. Required: guessing it from the region would only
    /// ever be right for AWS.
    pub endpoint: String,
    /// Access key id.
    pub access_key_id: String,
    /// Secret access key.
    pub secret_access_key: Option<Secret>,
    /// Address objects as `{endpoint}/{bucket}/{key}` rather than as a
    /// virtual host. MinIO needs this; R2 and S3 accept it.
    pub path_style: bool,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            provider: String::from("local"),
            bucket: String::new(),
            region: String::from("auto"),
            endpoint: String::new(),
            access_key_id: String::new(),
            secret_access_key: None,
            path_style: true,
        }
    }
}

impl StorageConfig {
    /// Whether this asks for object storage and has everything it needs.
    #[must_use]
    pub fn is_s3(&self) -> bool {
        self.provider == "s3"
            && !self.bucket.is_empty()
            && !self.endpoint.is_empty()
            && !self.access_key_id.is_empty()
            && self.secret_access_key.is_some()
    }
}

/// CDN purge settings; `None` leaves the edge alone.
///
/// Only meaningful alongside a positive `edge_cache_seconds` site option:
/// caching HTML at an edge without a way to purge it means a published
/// correction sits behind a stale copy until the TTL runs out.
#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub struct CdnConfig {
    /// Provider name; `cloudflare` is the only one implemented.
    pub provider: String,
    /// Cloudflare zone id.
    pub zone_id: String,
    /// API token with the *Cache Purge* permission and nothing else.
    pub api_token: Option<Secret>,
}

impl Default for CdnConfig {
    fn default() -> Self {
        Self {
            provider: String::from("cloudflare"),
            zone_id: String::new(),
            api_token: None,
        }
    }
}

impl CdnConfig {
    /// Whether this is complete enough to purge with.
    #[must_use]
    pub fn is_configured(&self) -> bool {
        !self.zone_id.is_empty() && self.api_token.is_some()
    }
}

/// SMTP relay settings; `None` disables outbound email.
#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub struct SmtpConfig {
    /// Relay hostname.
    pub host: String,
    /// Relay port (e.g. 587).
    pub port: u16,
    /// Username (if the relay requires auth).
    pub username: Option<String>,
    /// Password (if the relay requires auth).
    pub password: Option<Secret>,
    /// Envelope-from address.
    pub from: String,
}

impl Default for SmtpConfig {
    fn default() -> Self {
        Self {
            host: "localhost".to_string(),
            port: 587,
            username: None,
            password: None,
            from: "vyasa@localhost".to_string(),
        }
    }
}

/// Database pool settings.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct DbConfig {
    /// Maximum pool connections (1..=1000).
    pub max_connections: u32,
    /// Seconds to wait when acquiring a connection (includes establishing
    /// new connections) before failing.
    pub acquire_timeout_secs: u64,
    /// Seconds one SQL statement may run before PostgreSQL cancels it
    /// (`statement_timeout` on every pooled connection); `0` turns it off.
    /// Migrations run without it. Default 30: a stuck or runaway query
    /// frees its connection instead of holding one of the pool's few.
    ///
    /// It is sent as a startup parameter after any `options=` in the
    /// database URL, so it wins over a `-c statement_timeout` there. A
    /// pooler that refuses it (PgBouncer, Neon's pooled endpoint) gets a
    /// warning and a pool without it: set
    /// `ALTER ROLE <role> SET statement_timeout = '30s'` there. The longest
    /// single request statement today is a full export's read of every
    /// comment of one status (up to 100,000 rows), seconds on a large site.
    pub statement_timeout_secs: u64,
}

impl Default for DbConfig {
    fn default() -> Self {
        Self {
            max_connections: 10,
            acquire_timeout_secs: 5,
            statement_timeout_secs: 30,
        }
    }
}

/// The complete, validated application configuration.
///
/// `Debug` output is safe to log: every secret field redacts itself.
#[derive(Clone, Debug, Deserialize)]
#[allow(clippy::struct_excessive_bools)] // each flag is one independent switch of the site
pub struct VyasaConfig {
    /// PostgreSQL connection string (required).
    pub database_url: Secret,
    /// HTTP listen address, default `0.0.0.0:3000`.
    pub bind_addr: String,
    /// Directory for uploaded media files, default `./media`.
    pub media_dir: PathBuf,
    /// Directory for the search index, default `./index`.
    pub index_dir: PathBuf,
    /// Directory a self-hosted marketplace is served from, default
    /// `./registry`. Nothing is served unless the files exist, so an
    /// install that hosts no marketplace gains no public surface.
    pub registry_dir: PathBuf,
    /// Where the server writes the setup token on first boot. A container
    /// puts it on a writable tmpfs.
    pub run_dir: PathBuf,
    /// Whether the playground and other dev-only endpoints are enabled.
    #[serde(default)]
    pub debug: bool,
    /// Hex ed25519 public keys trusted for manually uploaded plugins and
    /// scripted themes (`plugin_trusted_keys` is accepted as an alias).
    #[serde(default)]
    pub package_trusted_keys: Vec<String>,
    /// The marketplace: on by default, mirrorable, switchable off.
    pub marketplace: SourceConfig,
    /// The update channel: on by default, mirrorable, switchable off.
    pub updates: SourceConfig,
    /// Database pool settings.
    pub db: DbConfig,
    /// Logging settings.
    pub log: LogConfig,
    /// Background job settings.
    pub jobs: JobsConfig,
    /// AI provider settings.
    pub ai: AiConfig,
    /// SMTP settings; `None` disables outbound email.
    pub smtp: Option<SmtpConfig>,
    /// CDN purge settings, when an edge cache is in front of the site.
    pub cdn: Option<CdnConfig>,
    /// Where media bytes live; local disk unless told otherwise.
    pub storage: Option<StorageConfig>,
    /// Long-lived server secret (`VYASA_SECRET_KEY`). Signs preview and
    /// private-post tokens so they survive a restart, and encrypts stored
    /// AI provider keys at rest. Without it tokens are signed with a
    /// per-boot random key and provider keys are stored plain.
    pub secret_key: Option<Secret>,
    /// Reverse proxies whose forwarding headers are believed
    /// (`VYASA_TRUSTED_PROXIES`, comma-separated addresses or CIDR blocks,
    /// e.g. `127.0.0.1,::1`). Empty by default: the socket peer is the
    /// client, and `X-Forwarded-For` from anyone is ignored. From a listed
    /// peer the rightmost `X-Forwarded-For` entry that is not itself a
    /// listed proxy is the client.
    #[serde(default)]
    pub trusted_proxies: Vec<ProxyNet>,
    /// Believe `CF-Connecting-IP` when it arrives from a trusted proxy
    /// (`VYASA_TRUST_CF_CONNECTING_IP=true`). Only for a Cloudflare tunnel
    /// or edge in front of the site: Cloudflare overwrites the header, but
    /// anything else passes a client's own value straight through. A
    /// cloudflared tunnel to this host wants
    /// `VYASA_TRUSTED_PROXIES=127.0.0.1,::1` plus this.
    #[serde(default)]
    pub trust_cf_connecting_ip: bool,
    /// Let `script-src` also allow `https://static.cloudflareinsights.com`
    /// (`VYASA_CSP_CLOUDFLARE_WEB_ANALYTICS=true`), the origin of Cloudflare's
    /// Web Analytics beacon. Off by default: `script-src` stays `'self'`.
    /// Covers Cloudflare's automatic (edge-injected) setup only, whose reports
    /// go to `/cdn-cgi/rum` on the site's own origin; the manual snippet
    /// reports to `cloudflareinsights.com`, which `default-src 'self'` blocks.
    #[serde(default)]
    pub csp_cloudflare_web_analytics: bool,
    /// Public sandbox mode; off unless configured.
    pub demo: DemoConfig,
    /// The memory the social card cache may hold, in bytes
    /// (`VYASA_SOCIAL_CARD_CACHE_BYTES`, default 32 MiB, at least 1 MiB).
    #[serde(default = "default_social_card_cache_bytes")]
    pub social_card_cache_bytes: u64,
    /// Operator overrides of plugin quotas (`VYASA_PLUGIN_QUOTAS`, e.g.
    /// `vyasa-docs:task_reads=20000`); see [`crate::plugin_quota`].
    #[serde(default)]
    pub plugin_quotas: Vec<crate::plugin_quota::PluginQuotaOverride>,
    /// Serve `/docs/<product>/<version>/…` from docs bundles
    /// (`VYASA_DOCS_BUNDLES=true`): the folder they are unpacked in
    /// (`VYASA_DOCS_CACHE_DIR`, default `./docs-cache`; node-local, a new
    /// node re-creates it from the media storage). `None`, the default:
    /// the routes are not registered, and those addresses stay the site's
    /// own.
    pub docs_bundles: Option<PathBuf>,
    /// Where `vyasa docs import` and `POST /api/v1/docs/bundles` may fetch a
    /// bundle from (`VYASA_DOCS_RELEASE_PREFIXES`, comma-separated
    /// `https://<host>/<path>/` prefixes, e.g.
    /// `https://github.com/<org>/<repo>/releases/download/`). Empty, the
    /// default: every import is refused.
    pub docs_release_prefixes: Vec<String>,
    /// The content assistant (`VYASA_CMS_ASSISTANT=true`): asking a model
    /// to change a post, as a proposal a person reviews, or for a change of
    /// the site in plain words, as a plan a person accepts. Off by default:
    /// its routes answer `404`.
    #[serde(default)]
    pub cms_assistant: bool,
    /// Content freshness (`VYASA_CMS_FRESHNESS=true`): comparing a post
    /// with the facts sheet, with corrections as a proposal. Off by
    /// default: its route answers `404`.
    #[serde(default)]
    pub cms_freshness: bool,
    /// Import cleanup (`VYASA_CMS_IMPORT_CLEANUP=true`): repairing an
    /// imported post, as a proposal. Off by default: its route answers
    /// `404`.
    #[serde(default)]
    pub cms_import_cleanup: bool,
}

/// Default [`VyasaConfig::social_card_cache_bytes`]: 32 MiB.
pub const DEFAULT_SOCIAL_CARD_CACHE_BYTES: u64 = 32 * 1024 * 1024;

fn default_social_card_cache_bytes() -> u64 {
    DEFAULT_SOCIAL_CARD_CACHE_BYTES
}

/// One trusted proxy: an address (`127.0.0.1`) or a CIDR block
/// (`10.0.0.0/8`, `fd00::/8`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProxyNet {
    addr: IpAddr,
    prefix: u8,
}

impl ProxyNet {
    /// Whether `ip` falls inside this block. IPv4-mapped IPv6 addresses
    /// (`::ffff:127.0.0.1`) are compared as the IPv4 address they carry.
    #[must_use]
    pub fn contains(&self, ip: IpAddr) -> bool {
        match (self.addr.to_canonical(), ip.to_canonical()) {
            (IpAddr::V4(net), IpAddr::V4(ip)) => {
                let mask = u32::MAX
                    .checked_shl(32 - u32::from(self.prefix))
                    .unwrap_or(0);
                u32::from(net) & mask == u32::from(ip) & mask
            }
            (IpAddr::V6(net), IpAddr::V6(ip)) => {
                let mask = u128::MAX
                    .checked_shl(128 - u32::from(self.prefix))
                    .unwrap_or(0);
                u128::from(net) & mask == u128::from(ip) & mask
            }
            _ => false,
        }
    }
}

impl FromStr for ProxyNet {
    type Err = crate::AppError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let bad = || crate::AppError::validation(format!("invalid trusted proxy: {s:?}"));
        let s = s.trim();
        let (addr, prefix) = match s.split_once('/') {
            Some((a, p)) => (a, Some(p.parse::<u8>().map_err(|_| bad())?)),
            None => (s, None),
        };
        let addr = IpAddr::from_str(addr).map_err(|_| bad())?.to_canonical();
        let max = if addr.is_ipv4() { 32 } else { 128 };
        let prefix = prefix.unwrap_or(max);
        if prefix > max {
            return Err(bad());
        }
        Ok(Self { addr, prefix })
    }
}

impl<'de> Deserialize<'de> for ProxyNet {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

/// Intermediate, everything-optional representation used while merging
/// configuration sources.
#[derive(Deserialize, Default)]
#[serde(default)]
struct RawConfig {
    database_url: Option<String>,
    bind_addr: Option<String>,
    media_dir: Option<PathBuf>,
    index_dir: Option<PathBuf>,
    registry_dir: Option<PathBuf>,
    run_dir: Option<PathBuf>,
    debug: Option<bool>,
    plugin_trusted_keys: Option<Vec<String>>,
    package_trusted_keys: Option<Vec<String>>,
    marketplace: Option<SourceConfig>,
    updates: Option<SourceConfig>,
    db: Option<DbConfig>,
    log: Option<LogConfig>,
    jobs: Option<JobsConfig>,
    ai: Option<AiConfig>,
    smtp: Option<SmtpConfig>,
    cdn: Option<CdnConfig>,
    storage: Option<StorageConfig>,
    secret_key: Option<String>,
    trusted_proxies: Option<Vec<String>>,
    trust_cf_connecting_ip: Option<bool>,
    csp_cloudflare_web_analytics: Option<bool>,
    demo: Option<DemoConfig>,
    social_card_cache_bytes: Option<u64>,
    plugin_quotas: Option<String>,
    docs_bundles: Option<bool>,
    docs_cache_dir: Option<PathBuf>,
    docs_release_prefixes: Option<Vec<String>>,
    cms_assistant: Option<bool>,
    cms_freshness: Option<bool>,
    cms_import_cleanup: Option<bool>,
}

impl TryFrom<RawConfig> for VyasaConfig {
    type Error = crate::AppError;

    fn try_from(mut raw: RawConfig) -> Result<Self, Self::Error> {
        let database_url = raw.database_url.ok_or_else(|| {
            crate::AppError::validation(
                "missing required configuration: database_url \
                 (set VYASA_DATABASE_URL — or DATABASE_URL — or database_url in vyasa.toml)",
            )
        })?;
        let bind_addr = raw.bind_addr.unwrap_or_else(|| "0.0.0.0:3000".to_string());
        SocketAddr::from_str(&bind_addr)
            .map_err(|_| crate::AppError::validation(format!("invalid bind_addr: {bind_addr}")))?;
        let jobs = raw.jobs.unwrap_or_default();
        if !(1..=64).contains(&jobs.workers) {
            return Err(crate::AppError::validation(format!(
                "jobs.workers must be between 1 and 64, got {}",
                jobs.workers
            )));
        }
        for (name, source) in [("marketplace", &raw.marketplace), ("updates", &raw.updates)] {
            if let Some(s) = source {
                let m = s.mirror_url.trim();
                if !m.is_empty() && !m.starts_with("https://") {
                    return Err(crate::AppError::validation(format!(
                        "{name}.mirror_url must be an https URL"
                    )));
                }
            }
        }
        let mut package_trusted_keys = raw.package_trusted_keys.clone().unwrap_or_default();
        package_trusted_keys.extend(raw.plugin_trusted_keys.clone().unwrap_or_default());
        let db = raw.db.unwrap_or_default();
        if !(1..=1000).contains(&db.max_connections) {
            return Err(crate::AppError::validation(format!(
                "db.max_connections must be between 1 and 1000, got {}",
                db.max_connections
            )));
        }
        if db.acquire_timeout_secs == 0 {
            return Err(crate::AppError::validation(
                "db.acquire_timeout_secs must be at least 1",
            ));
        }
        let social_card_cache_bytes = raw
            .social_card_cache_bytes
            .unwrap_or(DEFAULT_SOCIAL_CARD_CACHE_BYTES);
        if social_card_cache_bytes < 1024 * 1024 {
            return Err(crate::AppError::validation(format!(
                "social_card_cache_bytes must be at least 1048576 (1 MiB), got {social_card_cache_bytes}"
            )));
        }
        let plugin_quotas =
            crate::plugin_quota::parse_plugin_quotas(raw.plugin_quotas.as_deref().unwrap_or(""))
                .map_err(crate::AppError::validation)?;
        let docs_release_prefixes = release_prefixes(raw.docs_release_prefixes.take())?;
        let trusted_proxies = raw
            .trusted_proxies
            .unwrap_or_default()
            .iter()
            .filter(|s| !s.trim().is_empty())
            .map(|s| s.parse())
            .collect::<Result<Vec<ProxyNet>, _>>()?;
        Ok(Self {
            database_url: Secret::new(database_url),
            bind_addr,
            media_dir: raw.media_dir.unwrap_or_else(|| PathBuf::from("media")),
            index_dir: raw.index_dir.unwrap_or_else(|| PathBuf::from("index")),
            registry_dir: raw
                .registry_dir
                .unwrap_or_else(|| PathBuf::from("registry")),
            run_dir: raw.run_dir.unwrap_or_else(|| PathBuf::from(".run")),
            debug: raw.debug.unwrap_or(false),
            package_trusted_keys,
            marketplace: raw.marketplace.unwrap_or_default(),
            updates: raw.updates.unwrap_or_default(),
            db,
            log: raw.log.unwrap_or_default(),
            jobs,
            ai: raw.ai.unwrap_or_default(),
            smtp: raw.smtp,
            cdn: raw.cdn,
            storage: raw.storage,
            secret_key: raw
                .secret_key
                .filter(|s| !s.trim().is_empty())
                .map(Secret::new),
            trusted_proxies,
            trust_cf_connecting_ip: raw.trust_cf_connecting_ip.unwrap_or(false),
            csp_cloudflare_web_analytics: raw.csp_cloudflare_web_analytics.unwrap_or(false),
            social_card_cache_bytes,
            plugin_quotas,
            demo: raw.demo.unwrap_or_default(),
            docs_bundles: raw.docs_bundles.unwrap_or(false).then(|| {
                raw.docs_cache_dir
                    .unwrap_or_else(|| PathBuf::from("docs-cache"))
            }),
            docs_release_prefixes,
            cms_assistant: raw.cms_assistant.unwrap_or(false),
            cms_freshness: raw.cms_freshness.unwrap_or(false),
            cms_import_cleanup: raw.cms_import_cleanup.unwrap_or(false),
        })
    }
}

/// The configured docs release prefixes, trimmed, blanks dropped, each checked.
fn release_prefixes(raw: Option<Vec<String>>) -> Result<Vec<String>, crate::AppError> {
    let prefixes: Vec<String> = raw
        .unwrap_or_default()
        .into_iter()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect();
    for prefix in &prefixes {
        check_release_prefix(prefix)?;
    }
    Ok(prefixes)
}

/// Checks a docs release prefix: `https://<host>/<path>/`, ending in `/`,
/// with no query, fragment, user, escape or dot segment.
fn check_release_prefix(prefix: &str) -> Result<(), crate::AppError> {
    let bad = |why: &str| {
        crate::AppError::validation(format!(
            "VYASA_DOCS_RELEASE_PREFIXES: {prefix:?} {why} (want https://<host>/<path>/)"
        ))
    };
    let rest = prefix
        .strip_prefix("https://")
        .ok_or_else(|| bad("is not https://"))?;
    let host = rest.split('/').next().unwrap_or_default();
    if host.is_empty() || !prefix.ends_with('/') || rest.len() == host.len() + 1 {
        return Err(bad("is not a path below a host ending in /"));
    }
    if prefix.contains(['?', '#', '@', '%', '\\'])
        || prefix.contains("/../")
        || prefix.contains("/./")
    {
        return Err(bad("has a character it may not have"));
    }
    Ok(())
}

impl VyasaConfig {
    /// The port the server binds, for building its own address.
    #[must_use]
    pub fn bind_addr_port(&self) -> u16 {
        self.bind_addr
            .parse::<SocketAddr>()
            .map_or(3000, |a| a.port())
    }

    /// Loads configuration from an optional `vyasa.toml` in the
    /// current directory plus `VYASA_*` environment overrides.
    ///
    /// # Errors
    ///
    /// Returns [`crate::AppError::Validation`] when required fields are
    /// missing or values are invalid.
    pub fn load() -> Result<Self, crate::AppError> {
        Self::load_from_file("vyasa.toml")
    }

    /// Loads configuration from the file at `path` (if it exists) plus
    /// `VYASA_*` environment overrides.
    ///
    /// # Errors
    ///
    /// Returns [`crate::AppError::Validation`] when required fields are
    /// missing or values are invalid.
    pub fn load_from_file(path: &str) -> Result<Self, crate::AppError> {
        Self::load_from_file_with_env(path, &|name| std::env::var(name).ok())
    }

    /// [`Self::load_from_file`] with the platform variables (`PORT`,
    /// `DATABASE_URL`) read through `platform_env`, so tests need not
    /// touch the process environment.
    ///
    /// # Errors
    /// As [`Self::load_from_file`].
    pub fn load_from_file_with_env(
        path: &str,
        platform_env: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Self, crate::AppError> {
        let merged = config::Config::builder()
            .add_source(config::File::with_name(path).required(false))
            .add_source(
                config::Environment::with_prefix("VYASA")
                    // Required: without an explicit prefix separator it
                    // would default to the `separator` value ("__") and
                    // stop recognizing `VYASA_*` variables.
                    .prefix_separator("_")
                    .separator("__")
                    .try_parsing(true)
                    // Without a list separator a `Vec<String>` field can
                    // never be built from the environment, so
                    // `VYASA_PLUGIN_TRUSTED_KEYS` was silently unusable
                    // and trusted keys could only come from a config file
                    // — one this project does not ship.
                    .list_separator(",")
                    .with_list_parse_key("plugin_trusted_keys")
                    .with_list_parse_key("package_trusted_keys")
                    .with_list_parse_key("trusted_proxies")
                    .with_list_parse_key("docs_release_prefixes"),
            )
            .build()
            .map_err(|err| {
                crate::AppError::validation(format!("failed to load configuration: {err}"))
            })?;
        let mut raw: RawConfig = merged
            .try_deserialize()
            .map_err(|err| crate::AppError::validation(format!("invalid configuration: {err}")))?;
        // Platforms hand out DATABASE_URL and PORT; Vyasa's own names win.
        if raw.database_url.is_none() {
            raw.database_url = platform_env("DATABASE_URL").filter(|s| !s.trim().is_empty());
        }
        if raw.bind_addr.is_none() {
            if let Some(port) = platform_env("PORT").filter(|s| !s.trim().is_empty()) {
                let number: u16 = port.trim().parse().map_err(|_| {
                    crate::AppError::validation(format!("PORT={port} is not a port number"))
                })?;
                raw.bind_addr = Some(format!("0.0.0.0:{number}"));
            }
        }
        raw.try_into()
    }
}

#[cfg(test)]
mod tests {
    use super::{LogFormat, VyasaConfig};

    /// Loading reads `VYASA_*` from the process environment, and one test
    /// mutates it; every load in this module holds this lock so the tests
    /// never race on the environment.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn env_lock() -> std::sync::MutexGuard<'static, ()> {
        ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    use crate::AppError;

    fn config_from(toml: &str, tag: &str) -> Result<VyasaConfig, AppError> {
        let path = std::env::temp_dir()
            .join(format!("vyasa-config-{tag}-{}.toml", std::process::id()))
            .to_string_lossy()
            .into_owned();
        std::fs::write(
            &path,
            format!("database_url = \"postgres://u:p@localhost/x\"\n{toml}"),
        )
        .expect("write config");
        let _env = env_lock();
        VyasaConfig::load_from_file(&path)
    }

    #[test]
    fn the_content_assistant_is_off_by_default() {
        let cfg = config_from("", "assistant-off").expect("load");
        assert!(!cfg.cms_assistant);
        let cfg = config_from("cms_assistant = true\n", "assistant-on").expect("load");
        assert!(cfg.cms_assistant);
    }

    #[test]
    fn docs_bundles_are_off_by_default_and_switch_on() {
        let cfg = config_from("", "docs-default").expect("load");
        assert_eq!(cfg.docs_bundles, None);
        let cfg = config_from("docs_bundles = true\n", "docs-dir-default").expect("load");
        assert_eq!(
            cfg.docs_bundles,
            Some(std::path::PathBuf::from("docs-cache"))
        );
        let cfg = config_from(
            "docs_bundles = true\ndocs_cache_dir = \"/data/docs\"\n",
            "docs-on",
        )
        .expect("load");
        assert_eq!(
            cfg.docs_bundles,
            Some(std::path::PathBuf::from("/data/docs"))
        );
    }

    #[test]
    fn docs_release_prefixes_are_checked_https_paths() {
        let cfg = config_from("", "docs-prefix-default").expect("load");
        assert!(cfg.docs_release_prefixes.is_empty());
        let cfg = config_from(
            "docs_release_prefixes = [\"https://github.com/o/r/releases/download/\", \" \"]\n",
            "docs-prefix-on",
        )
        .expect("load");
        assert_eq!(
            cfg.docs_release_prefixes,
            vec!["https://github.com/o/r/releases/download/".to_owned()]
        );
        for bad in [
            "http://github.com/o/",
            "https://github.com/o",
            "https://github.com/",
            "https://u@github.com/o/",
            "https://github.com/o/../x/",
            "https://github.com/o/?x/",
        ] {
            let toml = format!("docs_release_prefixes = [\"{bad}\"]\n");
            assert!(config_from(&toml, "docs-prefix-bad").is_err(), "{bad}");
        }
    }

    #[test]
    fn marketplace_and_updates_default_to_on_without_a_mirror() {
        let cfg = config_from("", "defaults").expect("load");
        assert!(cfg.marketplace.enabled && cfg.marketplace.mirror_url.is_empty());
        assert!(cfg.updates.enabled && cfg.updates.mirror_url.is_empty());
    }

    #[test]
    fn a_plain_http_mirror_is_refused() {
        let err = config_from(
            "[marketplace]\nmirror_url = \"http://mirror.example/index.json\"\n",
            "http-mirror",
        )
        .expect_err("http mirror");
        assert!(
            err.to_string()
                .contains("marketplace.mirror_url must be an https URL"),
            "{err}"
        );
    }

    #[test]
    fn both_names_for_package_keys_are_merged() {
        let cfg = config_from(
            &format!(
                "plugin_trusted_keys = [\"{}\"]\npackage_trusted_keys = [\"{}\"]\n",
                "a".repeat(64),
                "b".repeat(64)
            ),
            "key-names",
        )
        .expect("load");
        assert_eq!(
            cfg.package_trusted_keys,
            vec!["b".repeat(64), "a".repeat(64)]
        );
    }

    fn temp_path(tag: &str) -> String {
        std::env::temp_dir()
            .join(format!("vyasa-config-{tag}-{}.toml", std::process::id()))
            .to_string_lossy()
            .into_owned()
    }

    /// Loads `toml` (plus a database_url) with the given platform variables.
    fn config_with_env(
        toml: &str,
        tag: &str,
        env: &[(&str, &str)],
    ) -> Result<VyasaConfig, AppError> {
        let path = temp_path(tag);
        std::fs::write(
            &path,
            format!("database_url = \"postgres://u:p@localhost/x\"\n{toml}"),
        )
        .expect("write config");
        let lookup = |name: &str| {
            env.iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| (*v).to_owned())
        };
        let _env = env_lock();
        VyasaConfig::load_from_file_with_env(&path, &lookup)
    }

    #[test]
    fn port_is_used_when_bind_addr_is_unset() {
        let cfg = config_with_env("", "port", &[("PORT", "8080")]).expect("load");
        assert_eq!(cfg.bind_addr, "0.0.0.0:8080");
    }

    #[test]
    fn vyasa_bind_addr_wins_over_port() {
        let cfg = config_with_env(
            "bind_addr = \"127.0.0.1:3100\"\n",
            "port-wins",
            &[("PORT", "8080")],
        )
        .expect("load");
        assert_eq!(cfg.bind_addr, "127.0.0.1:3100");
    }

    #[test]
    fn a_bad_port_is_refused() {
        let err = config_with_env("", "bad-port", &[("PORT", "http")]).expect_err("refused");
        assert!(err.to_string().contains("PORT=http"), "{err}");
    }

    #[test]
    fn database_url_is_a_fallback() {
        let path = temp_path("dburl");
        std::fs::write(&path, "").expect("write");
        let lookup = |name: &str| {
            (name == "DATABASE_URL")
                .then(|| "postgres://u:p@db.example/x?sslmode=require".to_owned())
        };
        let _env = env_lock();
        let cfg = VyasaConfig::load_from_file_with_env(&path, &lookup).expect("load");
        assert_eq!(
            cfg.database_url.expose(),
            "postgres://u:p@db.example/x?sslmode=require"
        );
    }

    #[test]
    fn run_dir_defaults_and_overrides() {
        assert_eq!(
            config_from("", "run-default").expect("load").run_dir,
            std::path::PathBuf::from(".run")
        );
        assert_eq!(
            config_from("run_dir = \"/var/run/vyasa\"\n", "run-set")
                .expect("load")
                .run_dir,
            std::path::PathBuf::from("/var/run/vyasa")
        );
    }

    fn temp_config_path() -> String {
        std::env::temp_dir()
            .join(format!("vyasa-config-test-{}.toml", std::process::id()))
            .to_string_lossy()
            .into_owned()
    }

    /// All environment-mutating assertions live in this single test so
    /// parallel tests never race on the process environment.
    #[test]
    fn config_load_defaults_file_and_env_precedence() {
        let _env = env_lock();
        let path = temp_config_path();
        // 1. Nothing set at all: missing database_url is a validation error.
        std::env::remove_var("VYASA_DATABASE_URL");
        std::env::remove_var("VYASA_BIND_ADDR");
        std::env::remove_var("VYASA_LOG__LEVEL");
        std::env::remove_var("VYASA_JOBS__WORKERS");
        std::env::remove_var("VYASA_DB__MAX_CONNECTIONS");
        let missing = VyasaConfig::load_from_file(&path);
        assert!(
            matches!(missing, Err(AppError::Validation { .. })),
            "{missing:?}"
        );
        let message = missing.err().map_or(String::new(), |e| e.to_string());
        assert!(message.contains("database_url"), "message: {message}");

        // 2. File provides values; defaults fill the rest.
        std::fs::write(
            &path,
            "database_url = \"postgres://user:secretpw@localhost/rp\"\n\
             bind_addr = \"127.0.0.1:9999\"\n",
        )
        .expect("write temp config");
        let cfg = VyasaConfig::load_from_file(&path).expect("load from file");
        assert_eq!(
            cfg.database_url.expose(),
            "postgres://user:secretpw@localhost/rp"
        );
        assert!(cfg.package_trusted_keys.is_empty(), "none configured");

        // 2b. A list-valued field from the environment. Without an
        // explicit list separator this field is unbuildable from env at
        // all, so trusted plugin keys could only come from a config file
        // — and installing a plugin needs at least one trusted key.
        std::env::set_var("VYASA_PLUGIN_TRUSTED_KEYS", "aa11,bb22");
        let keyed = VyasaConfig::load_from_file(&path).expect("load with keys");
        assert_eq!(keyed.package_trusted_keys, vec!["aa11", "bb22"]);
        std::env::remove_var("VYASA_PLUGIN_TRUSTED_KEYS");
        assert!(cfg.plugin_quotas.is_empty(), "no overrides by default");
        // Plugin quota overrides from the environment, validated at load.
        std::env::set_var(
            "VYASA_PLUGIN_QUOTAS",
            "vyasa-docs:task_reads=20000,reads=1200",
        );
        let quotas = VyasaConfig::load_from_file(&path).expect("load with quotas");
        assert_eq!(quotas.plugin_quotas.len(), 2);
        assert_eq!(quotas.plugin_quotas[0].plugin, "vyasa-docs");
        assert!(quotas.plugin_quotas[0].task);
        assert_eq!(quotas.plugin_quotas[0].value, 20000);
        std::env::set_var("VYASA_PLUGIN_QUOTAS", "vyasa-docs:speed=1");
        assert!(
            VyasaConfig::load_from_file(&path).is_err(),
            "unknown limit refused"
        );
        std::env::remove_var("VYASA_PLUGIN_QUOTAS");
        assert_eq!(cfg.bind_addr, "127.0.0.1:9999");
        assert_eq!(cfg.media_dir, std::path::PathBuf::from("media"));
        assert_eq!(cfg.index_dir, std::path::PathBuf::from("index"));
        assert_eq!(cfg.registry_dir, std::path::PathBuf::from("registry"));
        assert_eq!(cfg.log.level, "info");
        assert_eq!(cfg.log.format, LogFormat::Pretty);
        assert_eq!(cfg.jobs.workers, 2);
        assert_eq!(cfg.db.max_connections, 10);
        assert_eq!(cfg.db.acquire_timeout_secs, 5);
        assert_eq!(cfg.db.statement_timeout_secs, 30);
        assert!((cfg.ai.monthly_budget_usd - 25.0).abs() < 1e-9);
        assert!(cfg.smtp.is_none());
        assert!(!cfg.demo.enabled, "demo mode is off unless asked for");

        // 2c. Demo mode from the environment, with the default account.
        std::env::set_var("VYASA_DEMO__ENABLED", "true");
        let demo = VyasaConfig::load_from_file(&path).expect("load with demo");
        assert!(demo.demo.enabled);
        assert_eq!(demo.demo.email, "demo@vyasa.site");
        assert_eq!(demo.demo.password, "vyasademo");
        std::env::remove_var("VYASA_DEMO__ENABLED");

        // 3. Environment overrides the file; `__` reaches nested fields.
        std::env::set_var("VYASA_BIND_ADDR", "0.0.0.0:1");
        std::env::set_var("VYASA_LOG__LEVEL", "debug");
        std::env::set_var("VYASA_JOBS__WORKERS", "4");
        std::env::set_var("VYASA_DB__MAX_CONNECTIONS", "32");
        let cfg = VyasaConfig::load_from_file(&path).expect("load with env overrides");
        assert_eq!(cfg.bind_addr, "0.0.0.0:1");
        assert_eq!(cfg.log.level, "debug");
        assert_eq!(cfg.jobs.workers, 4);
        assert_eq!(cfg.db.max_connections, 32);

        // 4. Debug output never leaks secrets.
        let debug = format!("{cfg:?}");
        assert!(debug.contains("Secret"), "debug: {debug}");
        assert!(!debug.contains("secretpw"), "debug: {debug}");

        // 5. Invalid values fail fast with a validation error.
        std::env::set_var("VYASA_BIND_ADDR", "not-an-addr");
        let invalid = VyasaConfig::load_from_file(&path);
        assert!(
            matches!(invalid, Err(AppError::Validation { .. })),
            "{invalid:?}"
        );
        std::env::set_var("VYASA_BIND_ADDR", "0.0.0.0:2");
        std::env::set_var("VYASA_DB__MAX_CONNECTIONS", "0");
        let invalid = VyasaConfig::load_from_file(&path);
        assert!(
            matches!(invalid, Err(AppError::Validation { .. })),
            "{invalid:?}"
        );

        // Cleanup.
        std::env::remove_var("VYASA_BIND_ADDR");
        std::env::remove_var("VYASA_LOG__LEVEL");
        std::env::remove_var("VYASA_JOBS__WORKERS");
        std::env::remove_var("VYASA_DB__MAX_CONNECTIONS");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn secret_display_is_redacted() {
        let secret = crate::config::Secret::new("hunter2");
        assert_eq!(format!("{secret}"), "***");
        assert_eq!(format!("{secret:?}"), "Secret { value: \"***\" }");
    }
    #[test]
    fn trusted_proxy_blocks_match_what_they_cover() {
        use super::ProxyNet;
        use std::net::IpAddr;
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        let one: ProxyNet = "127.0.0.1".parse().unwrap();
        assert!(one.contains(ip("127.0.0.1")));
        assert!(one.contains(ip("::ffff:127.0.0.1")), "mapped v4 is v4");
        assert!(!one.contains(ip("127.0.0.2")));
        let block: ProxyNet = "10.0.0.0/8".parse().unwrap();
        assert!(block.contains(ip("10.200.3.4")));
        assert!(!block.contains(ip("11.0.0.1")));
        let v6: ProxyNet = "::1".parse().unwrap();
        assert!(v6.contains(ip("::1")));
        assert!(!v6.contains(ip("127.0.0.1")));
        let all: ProxyNet = "0.0.0.0/0".parse().unwrap();
        assert!(all.contains(ip("203.0.113.9")));
        for bad in ["", "localhost", "10.0.0.0/33", "::1/129", "1.2.3.4/x"] {
            assert!(bad.parse::<ProxyNet>().is_err(), "{bad}");
        }
    }
}
